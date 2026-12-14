//! Layout blocks on the canvas, and their card: the derived border and its
//! name, the level of detail a block is drawn at, the drag of a whole block
//! (one `block.board_move`) and Make block.
//!
//! The level of detail only changes what is drawn (and so what a click
//! takes): a border, its parts, or its pads and copper too. Parts outside
//! blocks are always drawn, and so is what is selected. While a tool is
//! armed everything is drawn.
use super::floorplan_paint::{DragPreview, ear_clip_triangulate, paint_block_edit_handles};
use super::group::{Group, GroupDrag};
use super::hold_mark::{self, Hold};
use super::{BoardView, Field, PAD_NUMBER_CAP, PcbEditor, Tool, body_polygon, snap};
use crate::kit::severity::Level;
use crate::kit::{self, ItemRow, RowAction};
use crate::refusal::{self, Origin};
use egui::{Align2, Color32, Mesh, Pos2, Shape, Stroke, Ui, epaint::Vertex};
use sparksmith_core::geometry::{polygon_contains, segment_distance};
use sparksmith_core::instances::blocks::{self as inst_blocks, BlockCommand};
use sparksmith_core::layout::blocks::{self, BlockArrangeRequest, BlockMove, WorldBlockBlueprint};
use sparksmith_core::model::Block;
use sparksmith_core::model::block::BlueprintRouteKind;
use sparksmith_core::units::PointNm;
use sparksmith_core::{Id, Layer, Operation, Point, Project};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button, type_face};
use std::collections::{BTreeMap, BTreeSet};

/// Why a locked block's Rotate 90° and Flip are disabled.
const LOCKED: &str = "Unlock the block to move it";
/// The border's line: a dash, a gap, a dot, a gap, in points.
const DASHES: [f32; 2] = [8.0, 2.0];
const GAPS: [f32; 2] = [3.0, 3.0];
/// A block drawn as its border alone is tinted inside this much.
const BODY_SHADE: f32 = 0.12;

/// How much of a block is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Detail {
    Border,
    Parts,
    Copper,
}

/// The level of detail the person chose.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Choice {
    /// By the zoom: the border until a part is large enough for its
    /// designator, the parts until every part is, then everything.
    #[default]
    Auto,
    Fixed(Detail),
}

impl Choice {
    const ALL: [Self; 4] = [
        Self::Auto,
        Self::Fixed(Detail::Border),
        Self::Fixed(Detail::Parts),
        Self::Fixed(Detail::Copper),
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto by zoom",
            Self::Fixed(Detail::Border) => "Border",
            Self::Fixed(Detail::Parts) => "Parts",
            Self::Fixed(Detail::Copper) => "Pads and copper",
        }
    }

    fn options() -> [(Self, String); 4] {
        Self::ALL.map(|c| (c, c.label().to_owned()))
    }

    pub(super) fn next(self) -> Self {
        let at = Self::ALL.iter().position(|c| *c == self).unwrap_or(0);
        Self::ALL.get(at + 1).copied().unwrap_or(Self::Auto)
    }
}

/// What the canvas leaves out of the blocks drawn with less than all.
#[derive(Debug, Default)]
struct Hidden {
    /// Parts of which nothing is drawn.
    parts: BTreeSet<Id>,
    /// Parts whose pads are not drawn.
    pads: BTreeSet<Id>,
    tracks: BTreeSet<Id>,
    vias: BTreeSet<Id>,
}

/// Screen reach of a block outline vertex or edge-midpoint handle, points.
const OUTLINE_HANDLE_REACH_PX: f32 = 8.0;

/// Which handle of a block's explicit complex `outline` is grabbed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OutlineHandle {
    Vertex(usize),
    Mid(usize),
}

/// Active interactive drag of a block's complex `outline` polygon vertex or midpoint.
#[derive(Clone, Debug)]
pub(super) struct BlockOutlineDrag {
    pub block: Id,
    pub handle: OutlineHandle,
    pub orig_outline: Vec<PointNm>,
    pub current_mm: Vec<Point>,
    pub last_valid: Vec<PointNm>,
    pub blocked: bool,
}

/// The editor's side of the blocks.
#[derive(Debug, Default)]
pub(super) struct Blocks {
    /// The level of detail chosen; the canvas's, for every project.
    pub choice: Choice,
    /// Every placed block's border, per revision.
    borders: Vec<(Id, Vec<Point>)>,
    /// How much of each block this frame draws, and what that hides.
    detail: BTreeMap<Id, Detail>,
    hidden: Hidden,
    hidden_for: Option<(u64, BTreeMap<Id, Detail>)>,
    /// The card's Name row: the block, its name last seen and the text
    /// being edited.
    name: (Option<Id>, String, String),
    /// Every part of the card's list instead of the first eight.
    all: bool,
    /// Block whose complex polygon `outline` is currently being vertex-edited.
    pub editing_outline: Option<Id>,
    /// Active drag on a vertex or edge midpoint of `editing_outline`.
    pub outline_drag: Option<BlockOutlineDrag>,
    /// Smart parametric blueprint inspector state (parameters, slots, checks, suggestions).
    pub blueprint_ui: crate::block_blueprint_ui::BlueprintUiState,
}

impl Blocks {
    /// What outlives the document.
    pub fn kept(&self) -> Self {
        Self {
            choice: self.choice,
            ..Default::default()
        }
    }

    /// The document changed.
    pub fn cache(&mut self, project: &Project) {
        self.borders = blocks::borders(project);
    }

    fn border(&self, id: Id) -> Option<&[Point]> {
        self.borders
            .iter()
            .find(|(of, _)| *of == id)
            .map(|(_, ring)| ring.as_slice())
    }
}

/// "5 parts".
fn parts(count: usize) -> String {
    match count {
        1 => "1 part".to_owned(),
        n => format!("{n} parts"),
    }
}

impl PcbEditor {
    /// Select a block.
    pub fn select_block(&mut self, id: Id) {
        self.set_selection(None, None, None);
        self.block = Some(id);
    }

    /// Select a block and bring it into view (its Browser row).
    pub fn show_block(&mut self, id: Id, project: &Project) {
        self.select_block(id);
        let ring = blocks::borders(project)
            .into_iter()
            .find(|(of, _)| *of == id)
            .map(|(_, ring)| ring)
            .unwrap_or_default();
        self.table.reveal = centre(&ring);
    }

    pub fn selected_block(&self) -> Option<Id> {
        self.block
    }

    /// Block currently in complex-polygon outline vertex-edit mode, if any.
    #[cfg(test)]
    pub fn editing_block_outline(&self) -> Option<Id> {
        self.blocks.editing_outline
    }

    /// Toggle outline-edit mode for `block_id`. When turning ON for a block
    /// whose `outline` is empty, initializes `block.outline` from its current
    /// border hull (`BlockCommand::SetOutline`) so vertices are immediately
    /// draggable in both Layout and Floorplan views.
    pub fn toggle_block_outline_edit(
        &mut self,
        project: &Project,
        block_id: Id,
    ) -> Option<Operation> {
        if self.blocks.editing_outline == Some(block_id) {
            self.blocks.editing_outline = None;
            self.blocks.outline_drag = None;
            return None;
        }
        let block = project.block(block_id)?;
        if block.locked {
            return None;
        }
        self.blocks.editing_outline = Some(block_id);
        self.blocks.outline_drag = None;
        if block.outline.len() >= 3 {
            return None;
        }
        let hull_mm = self
            .blocks
            .border(block_id)
            .map(|r| r.to_vec())
            .or_else(|| {
                blocks::borders(project)
                    .into_iter()
                    .find(|(id, _)| *id == block_id)
                    .map(|(_, r)| r)
            })
            .unwrap_or_default();
        if hull_mm.len() < 3 {
            return None;
        }
        let outline: Option<Vec<PointNm>> = hull_mm
            .into_iter()
            .map(|p| PointNm::from_mm_f64_rounded(p).ok())
            .collect();
        let outline = outline?;
        if outline.len() < 3 {
            return None;
        }
        Some(Operation::Block(BlockCommand::SetOutline {
            id: block_id,
            outline,
        }))
    }

    /// Hit-test vertices (first) and edge midpoints (second) of the block
    /// currently in outline-edit mode.
    pub(super) fn block_outline_handle_at(
        &self,
        project: &Project,
        view: BoardView,
        pointer: Pos2,
    ) -> Option<(Id, OutlineHandle)> {
        let block_id = self.blocks.editing_outline?;
        let block = project.block(block_id)?;
        if block.locked || block.outline.len() < 3 {
            return None;
        }
        let screen: Vec<Pos2> = block
            .outline
            .iter()
            .map(|p| view.screen(p.to_mm_f64()))
            .collect();
        let mut best_v: Option<(f32, usize)> = None;
        for (i, &p) in screen.iter().enumerate() {
            let d = p.distance(pointer);
            if d <= OUTLINE_HANDLE_REACH_PX && best_v.is_none_or(|(bd, _)| d < bd) {
                best_v = Some((d, i));
            }
        }
        if let Some((_, i)) = best_v {
            return Some((block_id, OutlineHandle::Vertex(i)));
        }
        let n = screen.len();
        let mut best_m: Option<(f32, usize)> = None;
        for i in 0..n {
            let a = screen[i];
            let b = screen[(i + 1) % n];
            if a.distance(b) < 20.0 {
                continue;
            }
            let mid = egui::pos2((a.x + b.x) * 0.5, (a.y + b.y) * 0.5);
            let d = mid.distance(pointer);
            if d <= OUTLINE_HANDLE_REACH_PX && best_m.is_none_or(|(bd, _)| d < bd) {
                best_m = Some((d, i));
            }
        }
        best_m.map(|(_, i)| (block_id, OutlineHandle::Mid(i)))
    }

    /// Start dragging a vertex or edge midpoint of `block_id`'s complex `outline`.
    pub(super) fn start_block_outline_drag(
        &mut self,
        project: &Project,
        block_id: Id,
        handle: OutlineHandle,
    ) {
        let Some(block) = project.block(block_id) else {
            return;
        };
        if block.locked || block.outline.len() < 3 {
            return;
        }
        let current_mm: Vec<Point> = block.outline.iter().map(|p| p.to_mm_f64()).collect();
        self.blocks.outline_drag = Some(BlockOutlineDrag {
            block: block_id,
            handle,
            orig_outline: block.outline.clone(),
            current_mm,
            last_valid: block.outline.clone(),
            blocked: false,
        });
    }

    /// Update an in-progress block outline vertex/midpoint drag, validating
    /// against simple-polygon invariants via `instances::blocks::set_outline`.
    pub(super) fn update_block_outline_drag(&mut self, project: &Project, at: Point) {
        let Some(drag) = self.blocks.outline_drag.as_mut() else {
            return;
        };
        let snapped = snap(at);
        let Ok(snapped_nm) = PointNm::from_mm_f64_rounded(snapped) else {
            drag.blocked = true;
            return;
        };
        let mut next_nm = drag.orig_outline.clone();
        match drag.handle {
            OutlineHandle::Vertex(i) => {
                if let Some(slot) = next_nm.get_mut(i) {
                    *slot = snapped_nm;
                } else {
                    drag.blocked = true;
                    return;
                }
            }
            OutlineHandle::Mid(i) => {
                if i < next_nm.len() {
                    next_nm.insert(i + 1, snapped_nm);
                } else {
                    drag.blocked = true;
                    return;
                }
            }
        }
        drag.current_mm = next_nm.iter().map(|p| p.to_mm_f64()).collect();
        let mut candidate = project.clone();
        if inst_blocks::set_outline(&mut candidate, drag.block, next_nm.clone()).is_ok() {
            drag.last_valid = next_nm;
            drag.blocked = false;
        } else {
            drag.blocked = true;
        }
    }

    /// Commit an active block outline drag as ONE `BlockCommand::SetOutline`.
    pub(super) fn finish_block_outline_drag(&mut self) -> Option<Operation> {
        let drag = self.blocks.outline_drag.take()?;
        if drag.last_valid == drag.orig_outline {
            return None;
        }
        Some(Operation::Block(BlockCommand::SetOutline {
            id: drag.block,
            outline: drag.last_valid,
        }))
    }

    /// Double-clicking a vertex of a custom block outline removes it (when `> 3` pts).
    pub(super) fn remove_block_outline_vertex(
        &mut self,
        project: &Project,
        block_id: Id,
        index: usize,
    ) -> Option<Operation> {
        let block = project.block(block_id)?;
        if block.locked || block.outline.len() <= 3 || index >= block.outline.len() {
            return None;
        }
        let mut next_nm = block.outline.clone();
        next_nm.remove(index);
        let mut candidate = project.clone();
        inst_blocks::set_outline(&mut candidate, block_id, next_nm.clone()).ok()?;
        Some(Operation::Block(BlockCommand::SetOutline {
            id: block_id,
            outline: next_nm,
        }))
    }

    /// Cancel an active outline drag or exit outline-edit mode on Escape.
    pub(super) fn cancel_block_outline_edit(&mut self) -> bool {
        if self.blocks.outline_drag.take().is_some() {
            return true;
        }
        self.blocks.editing_outline.take().is_some()
    }

    /// Live drag preview for Floorplan 2D painter when dragging a block or
    /// editing a block's complex polygon vertices.
    pub(super) fn block_drag_preview(&self) -> Option<DragPreview> {
        if let Some(drag) = &self.blocks.outline_drag {
            return Some(DragPreview::BlockOutline {
                block: drag.block,
                outline_mm: drag.current_mm.clone(),
                blocked: drag.blocked,
            });
        }
        if let Some(drag) = &self.group_drag
            && let Some(id) = drag.block
        {
            return Some(DragPreview::BlockMove {
                block: id,
                by_mm: drag.by,
            });
        }
        None
    }

    pub(super) fn block_selected(&self, id: Id) -> bool {
        self.block == Some(id) || self.group.blocks.contains(&id)
    }

    /// The parts a drag of the group moves: its own and its blocks'.
    pub(super) fn group_parts(&self, project: &Project) -> BTreeSet<Id> {
        let mut out = self.group.parts.clone();
        for block in self.group.blocks.iter().filter_map(|id| project.block(*id)) {
            out.extend(blocks::placed_members(project, block));
        }
        out
    }

    /// A block of the selected parts; `Err` says why not.
    pub fn make_block(&self) -> Result<Operation, String> {
        if self.view_3d {
            return Err("Switch to the Layout view to use it".into());
        }
        let parts: Vec<Id> = self.selected().parts.into_iter().collect();
        if parts.is_empty() {
            return Err("Select the block's parts".into());
        }
        Ok(Operation::Block(BlockCommand::Add { parts, name: None }))
    }

    /// The selected parts taken into the one selected block.
    pub(super) fn add_to_block(&self) -> Option<(Id, Operation)> {
        let mut blocks = self.group.blocks.iter();
        let (Some(&id), None) = (blocks.next(), blocks.next()) else {
            return None;
        };
        let add: Vec<Id> = self.group.parts.iter().copied().collect();
        (!add.is_empty()).then_some((
            id,
            Operation::Block(BlockCommand::Members {
                id,
                add,
                remove: Vec::new(),
            }),
        ))
    }

    /// Start dragging block `id` from board point `at`, as a group of its
    /// parts; `Err` says why it does not move.
    pub(super) fn start_block_drag(
        &mut self,
        project: &Project,
        id: Id,
        at: Point,
    ) -> Result<(), String> {
        let Some(block) = project.block(id) else {
            return Ok(());
        };
        if let Some(error) = blocks::move_refusal(project, block, "move", self.shape.evaluator) {
            return Err(format!(
                "Can't move the block {}: {}",
                block.name,
                refusal::shown_error(&error)
            ));
        }
        self.group_drag = Some(GroupDrag {
            parts: blocks::placed_members(project, block)
                .into_iter()
                .filter_map(|id| project.placement_of(id).cloned())
                .collect(),
            block: Some(id),
            grab: at,
            by: [0.0, 0.0],
        });
        Ok(())
    }

    /// How far a drag has moved the block's border: a drag of all its parts.
    fn border_delta(&self, project: &Project, block: &Block) -> Point {
        match &self.group_drag {
            Some(drag)
                if block.members.iter().all(|id| {
                    project.placement_of(*id).is_none()
                        || drag.parts.iter().any(|p| p.instance == *id)
                }) =>
            {
                drag.by
            }
            _ => [0.0, 0.0],
        }
    }

    /// How much of each block this frame draws, at `view`'s zoom.
    pub(super) fn block_details(
        &mut self,
        painter: &egui::Painter,
        view: BoardView,
        project: &Project,
        revision: u64,
    ) {
        let detail: BTreeMap<Id, Detail> = if self.tool == Tool::Select {
            project
                .blocks
                .iter()
                .map(|b| {
                    let detail = match self.blocks.choice {
                        Choice::Auto => readable(painter, view, project, b),
                        Choice::Fixed(detail) => detail,
                    };
                    (b.id, detail)
                })
                .collect()
        } else {
            BTreeMap::new()
        };
        let key = Some((revision, detail));
        if self.blocks.hidden_for != key {
            let hidden = match &key {
                Some((_, detail)) => self.hidden(project, detail),
                None => Hidden::default(),
            };
            self.blocks.hidden = hidden;
            self.blocks.hidden_for = key;
        }
        if let Some((_, detail)) = &self.blocks.hidden_for
            && self.blocks.detail != *detail
        {
            self.blocks.detail = detail.clone();
        }
    }

    /// What blocks drawn at `detail` leave out. The copper left out is what
    /// lies inside the border on a net of a part of the block: other nets'
    /// copper there is not the block's and stays.
    fn hidden(&self, project: &Project, detail: &BTreeMap<Id, Detail>) -> Hidden {
        let mut out = Hidden::default();
        for block in project.blocks.iter() {
            let detail = detail.get(&block.id).copied().unwrap_or(Detail::Copper);
            let Some(ring) = self.blocks.border(block.id) else {
                continue;
            };
            if detail == Detail::Copper {
                continue;
            }
            out.pads.extend(block.members.iter().copied());
            if detail == Detail::Border {
                out.parts.extend(block.members.iter().copied());
            }
            let nets: BTreeSet<Id> = self
                .board_pads
                .iter()
                .filter(|p| block.members.binary_search(&p.placed.instance).is_ok())
                .filter_map(|p| p.placed.net)
                .collect();
            let inside = |p: Point| polygon_contains(ring, p);
            out.tracks.extend(
                project
                    .tracks
                    .iter()
                    .filter(|t| nets.contains(&t.net) && inside(t.start_mm()) && inside(t.end_mm()))
                    .map(|t| t.id),
            );
            out.vias.extend(
                project
                    .vias
                    .iter()
                    .filter(|v| nets.contains(&v.net) && inside(v.position_mm()))
                    .map(|v| v.id),
            );
        }
        out
    }

    /// Whether nothing of the part is drawn: its block is its border alone.
    pub(super) fn part_hidden(&self, instance: Id) -> bool {
        self.blocks.hidden.parts.contains(&instance) && !self.is_selected(instance)
    }

    /// Whether the part's pads are not drawn.
    pub(super) fn pads_hidden(&self, instance: Id) -> bool {
        self.blocks.hidden.pads.contains(&instance) && !self.is_selected(instance)
    }

    pub(super) fn track_hidden(&self, id: Id) -> bool {
        self.blocks.hidden.tracks.contains(&id)
            && self.track != Some(id)
            && !self.group.tracks.contains(&id)
    }

    pub(super) fn via_hidden(&self, id: Id) -> bool {
        self.blocks.hidden.vias.contains(&id)
            && self.via != Some(id)
            && !self.group.vias.contains(&id)
    }

    /// Whether the block is drawn as its border alone.
    pub(super) fn border_only(&self, id: Id) -> bool {
        self.blocks.detail.get(&id) == Some(&Detail::Border)
    }

    /// The block whose border is under `at`, or which is drawn as its border
    /// alone and holds `at`; the last made first.
    pub(super) fn pick_block(&self, at: Point, tolerance: f64) -> Option<Id> {
        self.blocks
            .borders
            .iter()
            .rev()
            .find(|(id, ring)| {
                (self.border_only(*id) && polygon_contains(ring, at))
                    || edges(ring).any(|(a, b)| segment_distance(at, a, b) <= tolerance)
            })
            .map(|(id, _)| *id)
    }

    /// The blocks the rectangle or ⌘A takes as blocks: those drawn as their
    /// border alone, and all of them while the filter leaves parts out;
    /// elsewhere their parts are taken. `takes` says what the rectangle does.
    pub(super) fn blocks_taken(&self, takes: impl Fn(&[Point]) -> bool) -> BTreeSet<Id> {
        if !self.filter.blocks {
            return BTreeSet::new();
        }
        self.blocks
            .borders
            .iter()
            .filter(|(id, _)| self.border_only(*id) || !self.filter.parts)
            .filter(|(_, ring)| takes(ring))
            .map(|(id, _)| *id)
            .collect()
    }

    /// Every block's border, optional selected-block blueprint guide overlay,
    /// outline edit handles, and name over the 2D Layout board.
    ///
    /// In Floorplan mode, `floorplan_paint.rs` renders blocks cleanly across
    /// its underlay (translucent concave tint under parts), overlay (dash-dot
    /// border + vertex handles), and top-most clamped label pill passes.
    pub(super) fn paint_blocks(&self, painter: &egui::Painter, view: BoardView, project: &Project) {
        if self.is_floorplan() {
            return;
        }
        let t = Tokens::get();
        for (id, ring) in &self.blocks.borders {
            let Some(block) = project.block(*id) else {
                continue;
            };
            let by = self.border_delta(project, block);
            let (live_ring_mm, outline_blocked): (Vec<Point>, bool) =
                match &self.blocks.outline_drag {
                    Some(drag) if drag.block == *id => (drag.current_mm.clone(), drag.blocked),
                    _ => (
                        ring.iter().map(|p| [p[0] + by[0], p[1] + by[1]]).collect(),
                        false,
                    ),
                };
            let screen_ring: Vec<Pos2> = live_ring_mm.iter().map(|&p| view.screen(p)).collect();
            let Some(first) = screen_ring.first().copied() else {
                continue;
            };
            let selected = self.block_selected(*id);
            let editing = self.blocks.editing_outline == Some(*id);
            let color = if outline_blocked {
                t.form_error
            } else if selected || editing {
                t.body_selected
            } else {
                t.text_dim
            };
            let border = self.border_only(*id);
            if border && live_ring_mm.len() >= 3 {
                paint_concave_fill(
                    painter,
                    &live_ring_mm,
                    &screen_ring,
                    color.gamma_multiply(BODY_SHADE),
                );
            }
            if selected && let Some(wb) = blocks::resolve_world_blueprint(project, block) {
                paint_blueprint_preview(painter, view, &wb, by, &t);
            }
            let bounds = egui::Rect::from_points(&screen_ring);
            let mut closed = screen_ring.clone();
            closed.push(first);
            painter.extend(Shape::dashed_line_with_offset(
                &closed,
                Stroke::new(if selected || editing { 2.0 } else { 1.5 }, color),
                &DASHES,
                &GAPS,
                0.0,
            ));
            if editing {
                paint_block_edit_handles(painter, &screen_ring, color, &t);
            }
            let font = type_face::semibold(t.font_label);
            let name = painter.layout_no_wrap(block.name.clone(), font, color);
            let mark = if block.locked {
                hold_mark::GLYPH + t.space_4
            } else {
                0.0
            };
            let width = name.size().x + mark;
            // Under the border, in its middle where nothing else is drawn.
            let at = egui::pos2(
                bounds.center().x - width / 2.0,
                if border {
                    bounds.center().y - name.size().y
                } else {
                    bounds.bottom() + t.space_2
                },
            );
            if block.locked {
                let glyph = egui::pos2(at.x + hold_mark::GLYPH / 2.0, at.y + name.size().y / 2.0);
                hold_mark::paint_glyph(painter, glyph, hold_mark::GLYPH, Hold::Locked);
            }
            let below = at.y + name.size().y;
            painter.galley(egui::pos2(at.x + mark, at.y), name, color);
            if border {
                painter.text(
                    egui::pos2(bounds.center().x, below),
                    Align2::CENTER_TOP,
                    parts(block.members.len()),
                    egui::FontId::proportional(t.font_small),
                    color,
                );
            }
        }
    }

    /// The view popover's row: how much of the blocks is drawn.
    pub(super) fn block_detail_row(&mut self, ui: &mut Ui) {
        let key = crate::keys::shown(ui.ctx(), "pcb.block-detail");
        kit::keyed(ui, key, |ui| {
            kit::choice_row(ui, "Blocks", &mut self.blocks.choice, &Choice::options())
        });
    }

    /// BLOCK: its name, lock, complex polygon shape, blueprint controls, and parts.
    pub(super) fn block_section(
        &mut self,
        ui: &mut Ui,
        project: &Project,
        block: &Block,
    ) -> Option<Operation> {
        if (self.blocks.name.0, self.blocks.name.1.as_str())
            != (Some(block.id), block.name.as_str())
        {
            self.blocks.name = (Some(block.id), block.name.clone(), block.name.clone());
        }
        let mut action: Option<(Operation, Origin)> = None;
        let mut toggle_outline = false;
        let mut run_arrange = false;

        kit::section(ui, "pcb-block", "Block", true, None, |ui| {
            let error = self.errors.0.get(&Field::BlockName).cloned();
            let name =
                kit::checked_text_row(ui, "Name", &mut self.blocks.name.2, "", error.is_some());
            if let Some(error) = &error {
                kit::field_error(ui, &name, error, true);
            }
            if name.changed() {
                self.errors.0.remove(&Field::BlockName);
            }
            if name.lost_focus() && self.blocks.name.2.trim() != block.name {
                self.errors.0.remove(&Field::BlockName);
                action = Some((
                    Operation::Block(BlockCommand::Rename {
                        id: block.id,
                        name: self.blocks.name.2.clone(),
                    }),
                    Origin::Field(Field::BlockName.id()),
                ));
            }
            let mut locked = block.locked;
            let lock = ui.scope(|ui| kit::check_row(ui, "Locked", &mut locked));
            crate::app::help_sheet::region(ui, lock.response.rect, "entry/block.board_lock", 3);
            if lock.inner {
                action = Some((
                    Operation::Block(BlockCommand::BoardLock {
                        ids: vec![block.id],
                        locked,
                    }),
                    Origin::Command,
                ));
            }

            // Shape row: Derived hull vs Custom polygon ({N} pts) + Edit outline / Reset to hull
            let has_custom = block.outline.len() >= 3;
            let editing = self.blocks.editing_outline == Some(block.id);
            let shape_text = if has_custom {
                format!("Custom polygon ({} pts)", block.outline.len())
            } else {
                "Derived hull".to_owned()
            };
            kit::value_row(ui, "Shape", &shape_text);
            ui.horizontal_wrapped(|ui| {
                let edit_style = if editing {
                    Button::SmallSelected
                } else {
                    Button::Enabled(!block.locked)
                };
                if ui_kit::button(ui, "Edit outline", edit_style)
                    .on_hover_text(if editing {
                        "Stop editing block outline vertices"
                    } else {
                        "Edit complex polygon vertices on the canvas (L-shapes, notches, concave outlines)"
                    })
                    .on_disabled_hover_text(LOCKED)
                    .clicked()
                    && !block.locked
                {
                    toggle_outline = true;
                }
                if has_custom
                    && ui_kit::button(ui, "Reset to hull", Button::Enabled(!block.locked))
                        .on_hover_text("Clear custom polygon and revert to derived courtyard hull")
                        .on_disabled_hover_text(LOCKED)
                        .clicked()
                    && !block.locked
                {
                    self.blocks.editing_outline = None;
                    self.blocks.outline_drag = None;
                    action = Some((
                        Operation::Block(BlockCommand::SetOutline {
                            id: block.id,
                            outline: Vec::new(),
                        }),
                        Origin::Command,
                    ));
                }
            });
            if editing {
                kit::hint(
                    ui,
                    "Drag vertices to reshape, drag edge midpoints to insert a vertex, double-click a vertex to remove.",
                    "",
                );
            }
        });

        // Blueprint section: status + Capture / Apply / Sync instances / Arrange / Clear
        let resolved_world_bp = blocks::resolve_world_blueprint(project, block);
        let has_linked_instances = project.blocks.iter().any(|other| {
            other.id != block.id
                && other
                    .template
                    .as_ref()
                    .is_some_and(|link| link.template_block == block.id)
        });
        kit::section(ui, "pcb-block-blueprint", "Blueprint", true, None, |ui| {
            if let Some(bp) = &block.blueprint {
                let status = format!(
                    "Own blueprint · {} poses · {} internal routes · {} vias",
                    bp.placements.len(),
                    bp.routes.len(),
                    bp.vias.len()
                );
                kit::value_row(ui, "Status", &status);
                if let Some(source) = bp.source.as_deref().filter(|s| !s.trim().is_empty()) {
                    kit::value_row(ui, "Source", source);
                }
            } else if let Some(link) = &block.template {
                let tmpl_name = project
                    .block(link.template_block)
                    .map_or("Template", |b| b.name.as_str());
                kit::value_row(ui, "Status", &format!("Instance of {tmpl_name}"));
                kit::value_row(
                    ui,
                    "Auto-sync",
                    if link.auto_sync { "Enabled" } else { "Off" },
                );
                if let Some(tbp) = project
                    .block(link.template_block)
                    .and_then(|b| b.blueprint.as_ref())
                {
                    kit::note_line(
                        ui,
                        &format!(
                            "{} poses · {} internal routes · {} vias",
                            tbp.placements.len(),
                            tbp.routes.len(),
                            tbp.vias.len()
                        ),
                    );
                }
            } else {
                kit::value_row(ui, "Status", "None");
            }

            ui.horizontal_wrapped(|ui| {
                if ui_kit::button(ui, "Capture blueprint", Button::Normal)
                    .on_hover_text(
                        "Capture relative member poses and strictly internal copper/vias into this block's blueprint",
                    )
                    .clicked()
                {
                    action = Some((
                        Operation::Block(BlockCommand::CaptureBlueprint {
                            id: block.id,
                            source: Some("Captured from board".into()),
                            sync_instances: true,
                        }),
                        Origin::Command,
                    ));
                }

                let can_apply = resolved_world_bp.is_some() && !block.locked;
                if ui_kit::button(ui, "Apply blueprint", Button::Enabled(can_apply))
                    .on_hover_text(
                        "Apply poses and internal reference routes/vias at this block's live location",
                    )
                    .on_disabled_hover_text(if block.locked {
                        LOCKED
                    } else {
                        "Capture or link a blueprint first"
                    })
                    .clicked()
                    && can_apply
                {
                    // Queued with its toast, so the change is said and can
                    // be undone from it (Beta.2 QA BUG-S3-05).
                    self.floorplan.pending_batch = Some((
                        format!("Applied the blueprint to {}", block.name),
                        vec![Operation::Block(BlockCommand::ApplyBlueprint {
                            id: block.id,
                            apply_routes: true,
                        })],
                    ));
                }

                if has_linked_instances
                    && ui_kit::button(ui, "Sync instances", Button::Normal)
                        .on_hover_text(
                            "Propagate this block's blueprint poses and internal copper to all linked instances",
                        )
                        .clicked()
                {
                    action = Some((
                        Operation::Block(BlockCommand::CaptureBlueprint {
                            id: block.id,
                            source: block.blueprint.as_ref().and_then(|b| b.source.clone()),
                            sync_instances: true,
                        }),
                        Origin::Command,
                    ));
                }

                if ui_kit::button(ui, "Arrange", Button::Enabled(!block.locked))
                    .on_hover_text(
                        "Arrange block parts cleanly by connectivity and blueprint poses in one undo step",
                    )
                    .on_disabled_hover_text(LOCKED)
                    .clicked()
                    && !block.locked
                {
                    run_arrange = true;
                }

                if block.blueprint.is_some()
                    && ui_kit::button(ui, "Clear", Button::Small)
                        .on_hover_text("Remove this block's stored blueprint")
                        .clicked()
                {
                    action = Some((
                        Operation::Block(BlockCommand::SetBlueprint {
                            id: block.id,
                            blueprint: None,
                        }),
                        Origin::Command,
                    ));
                }
            });
        });

        if let Some(op) = crate::block_blueprint_ui::smart_blueprint_sections(
            ui,
            "pcb",
            &mut self.blocks.blueprint_ui,
            project,
            block,
        ) {
            action = Some((op, Origin::Command));
        }

        let count = block.members.len();
        let mut select = None;
        kit::section(ui, "pcb-block-parts", "Parts", true, Some(count), |ui| {
            let sides: Vec<&str> = block
                .members
                .iter()
                .map(|id| match project.placement_of(*id).map(|p| p.layer) {
                    Some(Layer::Top) => "Top",
                    Some(Layer::Bottom) => "Bottom",
                    None => "",
                })
                .collect();
            let column = kit::value_column(ui, &sides);
            let max = if self.blocks.all {
                count
            } else {
                kit::LIST_MAX_ROWS
            };
            let list = kit::list_frame(ui, count, max, |ui, index| {
                let (Some(&id), Some(side)) = (block.members.get(index), sides.get(index)) else {
                    return;
                };
                let designator = project.instance(id).map_or("", |i| i.designator.as_str());
                let take = format!("Take {designator} out of the block");
                let name = [designator];
                let mut row = ItemRow::new(&name, column);
                row.selectable = true;
                row.badge = match project.placement_of(id) {
                    None => Some((Level::ToDo, "Not on the board")),
                    Some(p) if p.locked => Some((Level::Info, "Locked")),
                    Some(_) => None,
                };
                // The last part leaves with the block.
                row.action = (count > 1).then_some(RowAction {
                    icon: "close",
                    label: &take,
                    tip: "",
                });
                let (response, ()) = kit::item_row(ui, &row, |ui| {
                    ui.label(*side);
                });
                if response.action {
                    action = Some((
                        Operation::Block(BlockCommand::Members {
                            id: block.id,
                            add: Vec::new(),
                            remove: vec![id],
                        }),
                        Origin::Command,
                    ));
                } else if response.clicked {
                    select = Some(id);
                }
            });
            if list.show_all {
                self.blocks.all = true;
            }
        });
        if let Some(id) = select {
            self.set_selection(Some(id), None, None);
        }
        if toggle_outline && let Some(op) = self.toggle_block_outline_edit(project, block.id) {
            action = Some((op, Origin::Command));
        }
        if run_arrange {
            match blocks::arrange_block(
                project,
                &BlockArrangeRequest {
                    block: block.id,
                    anchor: None,
                    dry_run: false,
                },
            ) {
                Ok(plan) if plan.operations.is_empty() => {
                    kit::toast::post(
                        ui.ctx(),
                        Level::Info,
                        format!("{} parts are already arranged", block.name),
                        Vec::new(),
                    );
                }
                Ok(plan) => {
                    let mut ops: Vec<Operation> =
                        plan.operations.into_iter().map(Operation::Layout).collect();
                    if ops.len() == 1
                        && let Some(single) = ops.pop()
                    {
                        action = Some((single, Origin::Command));
                    } else if !ops.is_empty() {
                        self.floorplan.pending_batch = Some((
                            format!("Arranged {} parts in {}", plan.arranged.len(), block.name),
                            ops,
                        ));
                    }
                }
                Err(err) => {
                    kit::toast::post(
                        ui.ctx(),
                        Level::Warning,
                        refusal::shown_error(&err),
                        Vec::new(),
                    );
                }
            }
        }
        let (operation, origin) = action?;
        refusal::mark(ui.ctx(), origin);
        Some(operation)
    }

    /// The card's footer: Delete, Rotate 90° and Flip of the whole block.
    pub(super) fn block_footer(
        &mut self,
        ui: &mut Ui,
        project: &Project,
        block: &Block,
    ) -> Option<Operation> {
        let mut action = None;
        if ui_kit::button(ui, "Delete", Button::Normal)
            .on_hover_text("Delete the block; its parts stay as they are")
            .clicked()
        {
            action = Some(BlockCommand::Delete {
                ids: vec![block.id],
            });
        }
        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
            for (label, tip, how) in [
                ("Rotate 90°", "Turn it about its middle", turn()),
                ("Flip", "Mirror it onto the other side", flip()),
            ] {
                if ui_kit::button(ui, label, Button::Enabled(!block.locked))
                    .on_hover_text(tip)
                    .on_disabled_hover_text(LOCKED)
                    .clicked()
                    && !block.locked
                {
                    name_move(ui.ctx(), project, block.id, &how);
                    action = Some(how.command(block.id));
                }
            }
        });
        action.map(Operation::Block)
    }

    /// The Placement card's row: the block the part is in, which it selects.
    pub(super) fn part_block_row(&mut self, ui: &mut Ui, project: &Project, instance: Id) {
        let Some(block) = blocks::block_of(project, instance) else {
            return;
        };
        let clicked = kit::row(ui, "Block", |ui| {
            ui_kit::button(ui, block.name.as_str(), Button::Small)
                .on_hover_text("Select this block")
                .clicked()
        });
        if clicked {
            self.select_block(block.id);
        }
    }
}

/// Triangulate and fill any simple (convex or concave) polygon ring cleanly.
fn paint_concave_fill(
    painter: &egui::Painter,
    ring_mm: &[Point],
    screen_ring: &[Pos2],
    fill: Color32,
) {
    let tris = ear_clip_triangulate(ring_mm);
    if tris.is_empty() {
        return;
    }
    let mut mesh = Mesh::default();
    for [a, b, c] in tris {
        if let (Some(&pa), Some(&pb), Some(&pc)) =
            (screen_ring.get(a), screen_ring.get(b), screen_ring.get(c))
        {
            let base = mesh.vertices.len() as u32;
            for pos in [pa, pb, pc] {
                mesh.vertices.push(Vertex {
                    pos,
                    uv: egui::epaint::WHITE_UV,
                    color: fill,
                });
            }
            mesh.indices.extend_from_slice(&[base, base + 1, base + 2]);
        }
    }
    if !mesh.indices.is_empty() {
        painter.add(Shape::mesh(mesh));
    }
}

/// Paint subtle dashed guide overlays inside a selected block on the 2D Layout
/// canvas showing its resolved world-space internal blueprint tracks, pours,
/// keepouts, and vias.
fn paint_blueprint_preview(
    painter: &egui::Painter,
    view: BoardView,
    wb: &WorldBlockBlueprint,
    by: Point,
    t: &Tokens,
) {
    let guide_color = Color32::from_rgba_unmultiplied(
        t.form_primary.r(),
        t.form_primary.g(),
        t.form_primary.b(),
        145,
    );
    let pour_fill = Color32::from_rgba_unmultiplied(
        t.form_primary.r(),
        t.form_primary.g(),
        t.form_primary.b(),
        32,
    );
    let keepout_color =
        Color32::from_rgba_unmultiplied(t.form_error.r(), t.form_error.g(), t.form_error.b(), 165);

    for route in &wb.routes {
        let shifted_mm: Vec<Point> = route
            .points
            .iter()
            .map(|p| [p[0] + by[0], p[1] + by[1]])
            .collect();
        let screen: Vec<Pos2> = shifted_mm.iter().map(|&p| view.screen(p)).collect();
        match route.kind {
            BlueprintRouteKind::Track => {
                if screen.len() < 2 {
                    continue;
                }
                let width_px = (route.width_mm as f32 * view.view.scale).clamp(1.5, 6.0);
                painter.extend(Shape::dashed_line(
                    &screen,
                    Stroke::new(width_px, guide_color),
                    6.0,
                    4.0,
                ));
            }
            BlueprintRouteKind::Pour => {
                if screen.len() < 3 {
                    continue;
                }
                paint_concave_fill(painter, &shifted_mm, &screen, pour_fill);
                let mut closed = screen;
                closed.push(closed[0]);
                painter.extend(Shape::dashed_line(
                    &closed,
                    Stroke::new(1.25, guide_color),
                    5.0,
                    3.0,
                ));
            }
            BlueprintRouteKind::Keepout => {
                if screen.len() < 3 {
                    continue;
                }
                let mut closed = screen;
                closed.push(closed[0]);
                painter.extend(Shape::dashed_line(
                    &closed,
                    Stroke::new(1.35, keepout_color),
                    4.0,
                    3.0,
                ));
            }
        }
    }

    for via in &wb.vias {
        let center = view.screen([via.position[0] + by[0], via.position[1] + by[1]]);
        let outer_r = (via.diameter_mm as f32 * 0.5 * view.view.scale).clamp(3.0, 14.0);
        let drill_r = (via.drill_mm as f32 * 0.5 * view.view.scale).clamp(1.2, outer_r - 1.0);
        painter.circle_stroke(center, outer_r, Stroke::new(1.4, guide_color));
        painter.circle_stroke(center, drill_r, Stroke::new(1.0, guide_color));
    }
}

/// A refusal's toast names the action and the block ("Can't flip the block
/// Converter: …").
pub(super) fn name_move(ctx: &egui::Context, project: &Project, id: Id, how: &BlockMove) {
    let Some(block) = project.block(id) else {
        return;
    };
    let verb = if how.flip { "flip" } else { "rotate" };
    refusal::name_action(ctx, format!("{verb} the block {}", block.name));
}

pub(super) fn turn() -> BlockMove {
    BlockMove {
        turn_deg: 90.0,
        ..Default::default()
    }
}

pub(super) fn flip() -> BlockMove {
    BlockMove {
        flip: true,
        ..Default::default()
    }
}

/// How much of a block reads at this zoom: its parts once a designator fits
/// on one, its pads and copper once every part's does.
fn readable(painter: &egui::Painter, view: BoardView, project: &Project, block: &Block) -> Detail {
    let t = Tokens::get();
    let (mut any, mut all) = (false, true);
    for id in &block.members {
        let Some((instance, polygon)) = project.instance(*id).and_then(|i| {
            let placement = project.placement_of(*id)?;
            Some((i, body_polygon(project, placement)?))
        }) else {
            continue;
        };
        let body = egui::Rect::from_points(&polygon.map(|p| view.screen(p)));
        let font = type_face::semibold(t.font_label);
        let text = painter.layout_no_wrap(instance.designator.clone(), font, t.text);
        let fits = text.size().x <= body.width() && t.font_label * PAD_NUMBER_CAP <= body.height();
        any |= fits;
        all &= fits;
    }
    match (any, all) {
        (_, true) => Detail::Copper,
        (true, false) => Detail::Parts,
        (false, false) => Detail::Border,
    }
}

fn edges(ring: &[Point]) -> impl Iterator<Item = (Point, Point)> + '_ {
    let next = ring.iter().skip(1).chain(ring.first());
    ring.iter().copied().zip(next.copied())
}

/// The middle of the ring's bounding box.
fn centre(ring: &[Point]) -> Option<Point> {
    let first = *ring.first()?;
    let (lo, hi) = ring.iter().fold((first, first), |(lo, hi), p| {
        (
            [lo[0].min(p[0]), lo[1].min(p[1])],
            [hi[0].max(p[0]), hi[1].max(p[1])],
        )
    });
    Some([(lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0])
}

impl Group {
    /// Whether it holds nothing a Flip of its parts would leave half done:
    /// blocks flip as blocks, one at a time.
    pub(super) fn flips_by_part(&self) -> bool {
        self.blocks.is_empty()
    }
}

#[cfg(test)]
#[path = "block_tests.rs"]
mod tests;
