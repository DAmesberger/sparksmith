//! Floorplan overlay canvas painter and hit-tester for both 2D Layout
//! (`BoardView`) and 3D peeling view (`Viewport`), unified through
//! [`super::dimensions::Surface`] (`docs/design/autorouter.md` §3.5, Slice P3b).
//!
//! Zero geometry rebuilds: every function reads `&Project` and emits pure
//! `egui::Painter` shapes directly on the active canvas. Concave area polygons
//! are filled seamlessly via ear-clipping triangulation into a single
//! `egui::Mesh` (and holed areas via `sparksmith_ui::fill::triangulate`).
#![allow(dead_code)]

use super::dimensions::Surface;
use super::floorplan_colors::{
    AREA_FILL_ALPHA, AreaPalette, FloorplanColorMode, PEEL_FILL_ALPHA, area_lightness_steps,
    area_palette_for_area, format_area_title, function_spec, hatch_angle_deg,
    is_keep_clear_function, layer_accent, reference_corridor_accent,
};
use super::hold_mark::{self, Hold};
use egui::{Align2, Color32, FontId, Mesh, Pos2, Rect, Shape, Stroke, epaint::Vertex, pos2, vec2};
use sparksmith_core::layout::blocks as layout_blocks;
use sparksmith_core::model::Block;
use sparksmith_core::model::assembly_link::ClearanceEnvelope;
use sparksmith_core::model::board::SolvedBoard;
use sparksmith_core::model::floorplan::{
    AreaUse, CorridorNetGroup, Floorplan, LayerMap, PlanArea, PlanCorridor, PlanEdge, PlanProposal,
    PowerBranch, PowerCarrier, PowerRailPlan, ProposalOp, RoughPosition,
};
use sparksmith_core::plan::diff::{self, PlanChangeKind, PlanElementKind};
use sparksmith_core::plan::geometry::{
    edge_polyline_on_board, interior_point, loop_polygon_on_board, polygon_area_mm2,
    resolve_corner_on_board,
};
use sparksmith_core::{CopperLayer, Id, Layer, Project, instances};
use sparksmith_ui::theme::{self, Tokens};
use sparksmith_ui::ui_kit::type_face;
use std::collections::BTreeSet;

/// Screen spacing between diagonal hatch lines in 3D peeling view (points).
const PEEL_HATCH_PX: f32 = 8.0;
/// Screen spacing between red diagonal hatch lines inside `AreaUse::KeepClear` zones (points).
const KEEP_CLEAR_HATCH_PX: f32 = 7.0;
/// Screen spacing between subtle ghost hatch lines on secondary 2D layers (points).
const SECONDARY_GHOST_HATCH_PX: f32 = 12.0;
/// Minimum screen margin (points) kept between any clamped label pill and `canvas_clear`.
pub const LABEL_VIEWPORT_MARGIN_PX: f32 = 6.0;
/// Padding (points) enforced between placed label pills during collision avoidance.
const LABEL_COLLISION_PAD_PX: f32 = 2.0;
/// Maximum hatch lines per area to keep pathological zoom cheap.
const MAX_HATCH_LINES: usize = 512;
/// Default rough-part half-extents (mm) when an instance has no footprint bounds yet.
const DEFAULT_ROUGH_HALF_MM: [f64; 2] = [2.0, 1.5];

/// Visual weight used when rendering a floorplan layer in 2D or 3D.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FloorplanRenderStyle {
    /// Full translucent area fills + crisp borders + corridors + interactive handles
    /// (active layer in 2D Floorplan mode, and 3D peeling view).
    #[default]
    Full,
    /// Non-active layer explicitly toggled on in 2D Floorplan mode: crisp dashed
    /// outline + subtle ghost hatch ONLY (NEVER solid stacked fills!).
    SecondaryGhost,
    /// Layout-view reference mode (Outlines): lightweight dashed area outlines &
    /// zone labels with zero opaque fill so copper remains 100% unobstructed.
    ReferenceOutlines,
    /// Layout-view reference mode (Corridors): lightweight dashed area outlines +
    /// subtle corridor / fast-lane guide ribbons & labels with zero area fill.
    ReferenceCorridors,
}

/// Which floorplan element a pointer hit resolved to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FloorplanHit {
    Corner { layer: CopperLayer, id: Id },
    RoughPart { instance: Id },
    Edge { layer: CopperLayer, id: Id },
    Corridor { layer: CopperLayer, id: Id },
    Block { id: Id },
    Area { layer: CopperLayer, id: Id },
}

/// Interactive drag-in-progress preview drawn purely over the canvas.
#[derive(Clone, Debug, PartialEq)]
pub enum DragPreview {
    Corner {
        layer: CopperLayer,
        corner: Id,
        to_mm: [f64; 2],
        blocked: bool,
    },
    Edge {
        layer: CopperLayer,
        edge: Id,
        bends_mm: Vec<[f64; 2]>,
        blocked: bool,
    },
    Corridor {
        layer: CopperLayer,
        corridor: Id,
        spine_mm: Vec<[f64; 2]>,
        width_mm: f64,
    },
    RoughPart {
        instance: Id,
        side: Layer,
        to_mm: [f64; 2],
        rotation_deg: f64,
    },
    BlockMove {
        block: Id,
        by_mm: [f64; 2],
    },
    BlockOutline {
        block: Id,
        outline_mm: Vec<[f64; 2]>,
        blocked: bool,
    },
}

/// Preview of a moved part in a [`ProposalPreview`].
#[derive(Clone, Debug, PartialEq)]
pub struct MovedPartPreview {
    pub instance: Id,
    pub side: Layer,
    pub from_mm: [f64; 2],
    pub to_mm: [f64; 2],
    pub new_rotation_deg: f64,
    pub designator: String,
}

/// Preview of a reshaped or moved edge in a [`ProposalPreview`].
#[derive(Clone, Debug, PartialEq)]
pub struct MovedEdgePreview {
    pub layer: CopperLayer,
    pub edge: Id,
    pub old_polyline_mm: Vec<[f64; 2]>,
    pub new_polyline_mm: Vec<[f64; 2]>,
}

/// Preview of a reshaped or moved corridor in a [`ProposalPreview`].
#[derive(Clone, Debug, PartialEq)]
pub struct MovedCorridorPreview {
    pub layer: CopperLayer,
    pub corridor: Id,
    pub old_spine_mm: Vec<[f64; 2]>,
    pub new_spine_mm: Vec<[f64; 2]>,
    pub width_mm: f64,
}

/// Visual diff overlay for an open [`PlanProposal`]: unchanged elements draw
/// normally, added elements draw in preview-add accent style, removed elements
/// draw as dashed ghosts, and moved elements draw an arrow from old → new.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProposalPreview {
    pub added: BTreeSet<Id>,
    pub removed: BTreeSet<Id>,
    pub moved_parts: Vec<MovedPartPreview>,
    pub moved_edges: Vec<MovedEdgePreview>,
    pub moved_corridors: Vec<MovedCorridorPreview>,
    /// Optional proposed floorplan snapshot (e.g. from a forked project) so
    /// added areas/edges/corridors render directly in preview-add style.
    pub proposed_floorplan: Option<Floorplan>,
}

impl ProposalPreview {
    /// Build a [`ProposalPreview`] directly from a [`PlanProposal`]'s typed
    /// operations without mutating `project`.
    pub fn from_proposal(project: &Project, proposal: &PlanProposal) -> Self {
        let mut preview = Self::default();
        let board = project.board();
        let fp = &*project.floorplan;

        for op in &proposal.operations {
            match op {
                ProposalOp::MovePart {
                    instance,
                    position,
                    rotation_mdeg,
                    side,
                } => {
                    let from_mm = project
                        .placement_of(*instance)
                        .map(|p| p.position_mm())
                        .or_else(|| {
                            fp.rough_positions
                                .iter()
                                .find(|r| r.instance == *instance)
                                .map(|r| r.position.to_mm_f64())
                        });
                    if let Some(from_mm) = from_mm {
                        let designator = project
                            .instance(*instance)
                            .map_or_else(|| format!("#{instance}"), |i| i.designator.clone());
                        preview.moved_parts.push(MovedPartPreview {
                            instance: *instance,
                            side: *side,
                            from_mm,
                            to_mm: position.to_mm_f64(),
                            new_rotation_deg: f64::from(rotation_mdeg.millidegrees()) / 1000.0,
                            designator,
                        });
                    } else {
                        preview.added.insert(*instance);
                    }
                }
                ProposalOp::ReshapeEdge { layer, edge, bends } => {
                    if let Some(lm) = fp.layer(*layer)
                        && let Some(e) = lm.edge(*edge)
                        && let Some(old_pts) = edge_polyline_on_board(&board, lm, e)
                    {
                        let old_mm: Vec<[f64; 2]> = old_pts.iter().map(|p| p.to_mm_f64()).collect();
                        let mut new_mm = Vec::with_capacity(bends.len() + 2);
                        if let Some(&first) = old_mm.first() {
                            new_mm.push(first);
                        }
                        new_mm.extend(bends.iter().map(|b| b.to_mm_f64()));
                        if let Some(&last) = old_mm.last() {
                            new_mm.push(last);
                        }
                        preview.moved_edges.push(MovedEdgePreview {
                            layer: *layer,
                            edge: *edge,
                            old_polyline_mm: old_mm,
                            new_polyline_mm: new_mm,
                        });
                    }
                }
                ProposalOp::MoveCorner {
                    layer,
                    corner,
                    position,
                } => {
                    if let Some(lm) = fp.layer(*layer)
                        && let Some(new_pt) = resolve_corner_on_board(&board, position)
                    {
                        let new_mm_pt = new_pt.to_mm_f64();
                        for e in &lm.edges {
                            if (e.start == *corner || e.end == *corner)
                                && let Some(old_pts) = edge_polyline_on_board(&board, lm, e)
                            {
                                let old_mm: Vec<[f64; 2]> =
                                    old_pts.iter().map(|p| p.to_mm_f64()).collect();
                                let mut new_mm = old_mm.clone();
                                if e.start == *corner
                                    && let Some(first) = new_mm.first_mut()
                                {
                                    *first = new_mm_pt;
                                }
                                if e.end == *corner
                                    && let Some(last) = new_mm.last_mut()
                                {
                                    *last = new_mm_pt;
                                }
                                preview.moved_edges.push(MovedEdgePreview {
                                    layer: *layer,
                                    edge: e.id,
                                    old_polyline_mm: old_mm,
                                    new_polyline_mm: new_mm,
                                });
                            }
                        }
                    }
                }
                ProposalOp::ReshapeCorridor {
                    layer,
                    corridor,
                    spine,
                    width_nm,
                } => {
                    if let Some(lm) = fp.layer(*layer)
                        && let Some(c) = lm.corridor(*corridor)
                    {
                        preview.moved_corridors.push(MovedCorridorPreview {
                            layer: *layer,
                            corridor: *corridor,
                            old_spine_mm: c.spine.iter().map(|p| p.to_mm_f64()).collect(),
                            new_spine_mm: spine.iter().map(|p| p.to_mm_f64()).collect(),
                            width_mm: width_nm.unwrap_or(c.width_nm).to_mm_f64(),
                        });
                    }
                }
                ProposalOp::ChangeCorridorLayer {
                    from_layer,
                    to_layer,
                    corridor,
                } => {
                    if from_layer != to_layer {
                        preview.removed.insert(*corridor);
                        preview.added.insert(*corridor);
                    }
                }
                ProposalOp::SetPowerBranchCarrier { .. } | ProposalOp::SetIntent { .. } => {}
            }
        }

        preview
    }

    /// Build a [`ProposalPreview`] by diffing `before` against a forked `after`
    /// project using `sparksmith_core::plan::diff`.
    pub fn from_diff(before: &Project, after: &Project) -> Self {
        let mut preview = Self::default();
        let plan_diff = diff::diff(before, after);
        let before_board = before.board();
        let after_board = after.board();

        for row in &plan_diff.rows {
            let Some(id) = row.id else {
                continue;
            };
            match row.change {
                PlanChangeKind::Added => {
                    preview.added.insert(id);
                }
                PlanChangeKind::Removed => {
                    preview.removed.insert(id);
                }
                PlanChangeKind::Modified => match row.element {
                    PlanElementKind::Edge => {
                        if let Some(layer) = row.layer
                            && let (Some(bm), Some(am)) =
                                (before.floorplan.layer(layer), after.floorplan.layer(layer))
                            && let (Some(be), Some(ae)) = (bm.edge(id), am.edge(id))
                            && let (Some(bp), Some(ap)) = (
                                edge_polyline_on_board(&before_board, bm, be),
                                edge_polyline_on_board(&after_board, am, ae),
                            )
                        {
                            preview.moved_edges.push(MovedEdgePreview {
                                layer,
                                edge: id,
                                old_polyline_mm: bp.iter().map(|p| p.to_mm_f64()).collect(),
                                new_polyline_mm: ap.iter().map(|p| p.to_mm_f64()).collect(),
                            });
                        }
                    }
                    PlanElementKind::Corridor => {
                        if let Some(layer) = row.layer
                            && let (Some(bm), Some(am)) =
                                (before.floorplan.layer(layer), after.floorplan.layer(layer))
                            && let (Some(bc), Some(ac)) = (bm.corridor(id), am.corridor(id))
                        {
                            preview.moved_corridors.push(MovedCorridorPreview {
                                layer,
                                corridor: id,
                                old_spine_mm: bc.spine.iter().map(|p| p.to_mm_f64()).collect(),
                                new_spine_mm: ac.spine.iter().map(|p| p.to_mm_f64()).collect(),
                                width_mm: ac.width_nm.to_mm_f64(),
                            });
                        }
                    }
                    PlanElementKind::RoughPosition => {
                        if let (Some(br), Some(ar)) = (
                            before
                                .floorplan
                                .rough_positions
                                .iter()
                                .find(|r| r.instance == id),
                            after
                                .floorplan
                                .rough_positions
                                .iter()
                                .find(|r| r.instance == id),
                        ) {
                            let designator = after
                                .instance(id)
                                .map_or_else(|| format!("#{id}"), |i| i.designator.clone());
                            preview.moved_parts.push(MovedPartPreview {
                                instance: id,
                                side: ar.side,
                                from_mm: br.position.to_mm_f64(),
                                to_mm: ar.position.to_mm_f64(),
                                new_rotation_deg: f64::from(ar.rotation_mdeg.millidegrees())
                                    / 1000.0,
                                designator,
                            });
                        }
                    }
                    _ => {}
                },
            }
        }

        preview.proposed_floorplan = Some((*after.floorplan).clone());
        preview
    }
}

/// Pure painting context shared by 2D Layout (`BoardView`) and 3D peeling view
/// (`Viewport`).
pub struct FloorplanPaintCtx<'a> {
    pub surface: &'a dyn Surface,
    pub painter: &'a egui::Painter,
    /// Height (mm) of the layer plane being drawn (0.0 in 2D, peeled layer Z in 3D).
    pub z_mm: f64,
    pub color_mode: FloorplanColorMode,
    /// Visual weight (active layer full fill vs secondary ghost vs Layout reference).
    pub render_style: FloorplanRenderStyle,
    /// Draw per-layer directional hatch lines over areas (3D peeling view).
    pub peel_hatch: bool,
    /// Draw corner and selected-edge bend drag handles (active in Floorplan mode).
    pub show_handles: bool,
    /// Draw power-tree branches and pills belonging to this layer.
    pub show_power_tree: bool,
    /// Draw unplaced rough part outlines belonging to this outer layer.
    pub show_rough_parts: bool,
    pub hovered: Option<Id>,
    pub selected: Option<Id>,
    /// Currently selected layout block (highlighted in Floorplan 2D & 3D Peel).
    pub selected_block: Option<Id>,
    /// Block currently in complex-polygon outline vertex-edit mode.
    pub editing_block_outline: Option<Id>,
    /// Selected power-rail net ID (shows that rail's branches/pills even when
    /// `show_power_tree` is off).
    pub selected_power_rail: Option<Id>,
    /// Screen-space viewport rect (`canvas_clear`) used to clamp label pills.
    pub label_bounds: Option<Rect>,
    pub drag_preview: Option<&'a DragPreview>,
    pub proposal_preview: Option<&'a ProposalPreview>,
}

impl<'a> FloorplanPaintCtx<'a> {
    pub fn new(surface: &'a dyn Surface, painter: &'a egui::Painter, z_mm: f64) -> Self {
        Self {
            surface,
            painter,
            z_mm,
            color_mode: FloorplanColorMode::Function,
            render_style: FloorplanRenderStyle::Full,
            peel_hatch: false,
            show_handles: true,
            show_power_tree: false,
            show_rough_parts: true,
            hovered: None,
            selected: None,
            selected_block: None,
            editing_block_outline: None,
            selected_power_rail: None,
            label_bounds: None,
            drag_preview: None,
            proposal_preview: None,
        }
    }

    fn to_screen(&self, p: [f64; 2]) -> Option<Pos2> {
        self.surface.to_screen([p[0], p[1], self.z_mm])
    }

    fn px_per_mm_at(&self, p: [f64; 2]) -> f32 {
        px_per_mm_on(self.surface, p, self.z_mm)
    }

    fn effective_label_bounds(&self) -> Rect {
        let clip = self.painter.clip_rect();
        match self.label_bounds {
            Some(bounds) if bounds.width() > 24.0 && bounds.height() > 24.0 => {
                let inter = bounds.intersect(clip);
                if inter.width() > 24.0 && inter.height() > 24.0 {
                    inter
                } else {
                    bounds
                }
            }
            _ => clip,
        }
    }

    fn base_fill_alpha(&self) -> u8 {
        if self.peel_hatch {
            PEEL_FILL_ALPHA
        } else {
            AREA_FILL_ALPHA
        }
    }
}

/// Paint one copper layer's complete floorplan overlay onto `ctx.painter`
/// (used by 3D peeling view and single-pass callers).
pub fn paint_floorplan_layer(project: &Project, layer: CopperLayer, ctx: &FloorplanPaintCtx<'_>) {
    paint_floorplan_layer_underlay(project, layer, ctx);
    paint_floorplan_layer_overlay(project, layer, ctx);
    let mut placed_labels = Vec::new();
    paint_floorplan_layer_labels(project, layer, ctx, &mut placed_labels);
}

/// **Pass 1 (Underlay):** Paint translucent area fills, `KeepClear` red diagonal
/// hatches, optional 3D peel hatches, and corridor lane ribbons BEFORE board
/// copper, pads, silkscreen, and placed part bodies so placed parts stay
/// unmistakably legible on top without hover.
pub fn paint_floorplan_layer_underlay(
    project: &Project,
    layer: CopperLayer,
    ctx: &FloorplanPaintCtx<'_>,
) {
    let fp = &*project.floorplan;
    let board = project.board();
    let t = Tokens::get();

    if let Some(layer_map) = fp.layer(layer) {
        let steps = area_lightness_steps(layer_map);

        // 1. Area fills / hatches (skipped completely in Layout reference modes
        // so copper stays 100% unobstructed).
        if !matches!(
            ctx.render_style,
            FloorplanRenderStyle::ReferenceOutlines | FloorplanRenderStyle::ReferenceCorridors
        ) {
            for area in &layer_map.areas {
                let step = steps.get(&area.id).copied().unwrap_or(0);
                let palette = area_palette_for_area(layer, area, step, ctx.color_mode);
                let is_removed = ctx
                    .proposal_preview
                    .is_some_and(|p| p.removed.contains(&area.id));
                let is_added = ctx
                    .proposal_preview
                    .is_some_and(|p| p.added.contains(&area.id));
                paint_area_underlay(
                    ctx, &board, layer_map, area, palette, is_removed, is_added, &t,
                );
            }

            // 1b. Proposal-added areas that only exist in `proposed_floorplan`.
            if ctx.render_style == FloorplanRenderStyle::Full
                && let Some(preview) = ctx.proposal_preview
                && let Some(proposed_fp) = &preview.proposed_floorplan
                && let Some(prop_map) = proposed_fp.layer(layer)
            {
                let prop_steps = area_lightness_steps(prop_map);
                for area in &prop_map.areas {
                    if preview.added.contains(&area.id) && layer_map.area(area.id).is_none() {
                        let step = prop_steps.get(&area.id).copied().unwrap_or(0);
                        let palette = area_palette_for_area(layer, area, step, ctx.color_mode);
                        paint_area_underlay(ctx, &board, prop_map, area, palette, false, true, &t);
                    }
                }
            }
        }

        // 2. Corridor & fast-lane translucent ribbons (drawn under parts in Full
        // and ReferenceCorridors modes; skipped in ReferenceOutlines).
        if matches!(
            ctx.render_style,
            FloorplanRenderStyle::Full | FloorplanRenderStyle::ReferenceCorridors
        ) {
            for corridor in &layer_map.corridors {
                let is_removed = ctx
                    .proposal_preview
                    .is_some_and(|p| p.removed.contains(&corridor.id));
                let is_added = ctx
                    .proposal_preview
                    .is_some_and(|p| p.added.contains(&corridor.id));
                paint_corridor_ribbon(ctx, layer, corridor, is_removed, is_added, &t);
            }

            if ctx.render_style == FloorplanRenderStyle::Full
                && let Some(preview) = ctx.proposal_preview
                && let Some(proposed_fp) = &preview.proposed_floorplan
                && let Some(prop_map) = proposed_fp.layer(layer)
            {
                for corridor in &prop_map.corridors {
                    if preview.added.contains(&corridor.id)
                        && layer_map.corridor(corridor.id).is_none()
                    {
                        paint_corridor_ribbon(ctx, layer, corridor, false, true, &t);
                    }
                }
            }
        }
    }

    // 3. Complex-polygon layout block translucent tints UNDER placed parts.
    if ctx.render_style == FloorplanRenderStyle::Full && !project.blocks.is_empty() {
        paint_blocks_underlay(project, layer, ctx, &t);
    }
}

/// **Pass 2 (Overlay geometry):** Paint crisp area borders, corridor spines /
/// arrows, shared editable walls (with lock glyphs), corner handles, unplaced
/// rough part ghosts, active power-tree lines, proposal move arrows, drag
/// previews, and 3D clearance hulls AFTER placed parts.
pub fn paint_floorplan_layer_overlay(
    project: &Project,
    layer: CopperLayer,
    ctx: &FloorplanPaintCtx<'_>,
) {
    let fp = &*project.floorplan;
    let board = project.board();
    let t = Tokens::get();
    let dark = theme::is_dark();
    let is_full = ctx.render_style == FloorplanRenderStyle::Full;

    if let Some(layer_map) = fp.layer(layer) {
        let steps = area_lightness_steps(layer_map);
        let locked_corners = locked_corner_ids(layer_map);

        // 1. Crisp area borders (solid for Full, red dashed for KeepClear,
        // dashed ghost for SecondaryGhost / Reference modes).
        for area in &layer_map.areas {
            let step = steps.get(&area.id).copied().unwrap_or(0);
            let palette = area_palette_for_area(layer, area, step, ctx.color_mode);
            let is_removed = ctx
                .proposal_preview
                .is_some_and(|p| p.removed.contains(&area.id));
            let is_added = ctx
                .proposal_preview
                .is_some_and(|p| p.added.contains(&area.id));
            paint_area_border(
                ctx, &board, layer_map, area, palette, is_removed, is_added, &t,
            );
        }

        if is_full
            && let Some(preview) = ctx.proposal_preview
            && let Some(proposed_fp) = &preview.proposed_floorplan
            && let Some(prop_map) = proposed_fp.layer(layer)
        {
            let prop_steps = area_lightness_steps(prop_map);
            for area in &prop_map.areas {
                if preview.added.contains(&area.id) && layer_map.area(area.id).is_none() {
                    let step = prop_steps.get(&area.id).copied().unwrap_or(0);
                    let palette = area_palette_for_area(layer, area, step, ctx.color_mode);
                    paint_area_border(ctx, &board, prop_map, area, palette, false, true, &t);
                }
            }
        }

        // 2. Corridor centrelines, double-edge fast-lane rails, arrows & handles.
        if ctx.render_style != FloorplanRenderStyle::ReferenceOutlines {
            for corridor in &layer_map.corridors {
                let is_removed = ctx
                    .proposal_preview
                    .is_some_and(|p| p.removed.contains(&corridor.id));
                let is_added = ctx
                    .proposal_preview
                    .is_some_and(|p| p.added.contains(&corridor.id));
                paint_corridor_lines(ctx, layer, corridor, is_removed, is_added, &t);
            }
            if is_full
                && let Some(preview) = ctx.proposal_preview
                && let Some(proposed_fp) = &preview.proposed_floorplan
                && let Some(prop_map) = proposed_fp.layer(layer)
            {
                for corridor in &prop_map.corridors {
                    if preview.added.contains(&corridor.id)
                        && layer_map.corridor(corridor.id).is_none()
                    {
                        paint_corridor_lines(ctx, layer, corridor, false, true, &t);
                    }
                }
            }
        }

        // 3. Shared edges & corner handles (interactive Floorplan full layer only).
        if is_full {
            for edge in &layer_map.edges {
                let is_removed = ctx
                    .proposal_preview
                    .is_some_and(|p| p.removed.contains(&edge.id));
                let is_added = ctx
                    .proposal_preview
                    .is_some_and(|p| p.added.contains(&edge.id));
                paint_edge(ctx, &board, layer_map, edge, is_removed, is_added, &t, dark);
            }

            if ctx.show_handles {
                for corner in &layer_map.corners {
                    let held = locked_corners.contains(&corner.id);
                    if let Some(pt_nm) = resolve_corner_on_board(&board, &corner.position)
                        && let Some(sp) = ctx.to_screen(pt_nm.to_mm_f64())
                    {
                        let hot = ctx.selected == Some(corner.id) || ctx.hovered == Some(corner.id);
                        paint_corner_handle(ctx.painter, sp, hot, held, &t);
                    }
                }
            }
        }
    }

    // 4. Power distribution tree lines (ONLY when toggled on or a rail is active).
    if is_full && !fp.power.is_empty() {
        paint_power_tree_lines(project, ctx, layer, dark);
    }

    // 5. Rough positions for unplaced parts on outer layers (Decision 33).
    if is_full && ctx.show_rough_parts && !fp.rough_positions.is_empty() {
        paint_rough_positions(project, ctx, layer, &t, dark);
    }

    // 6. Proposal diff move arrows / ghosts.
    if is_full && let Some(preview) = ctx.proposal_preview {
        paint_proposal_moves(project, ctx, layer, preview, &t);
    }

    // 7. Active drag preview rubber-band.
    if is_full && let Some(drag) = ctx.drag_preview {
        paint_drag_preview(project, ctx, &board, layer, drag, &t);
    }

    // 7b. Complex-polygon layout block dash-dot borders & vertex edit handles.
    if is_full && !project.blocks.is_empty() {
        paint_blocks_overlay(project, layer, ctx, &t);
    }

    // 8. 3D Floorplan translucent clearance hulls from the linked design
    // (zero geometry rebuild; toggles automatically with the Floorplan overlay).
    if ctx.peel_hatch
        && let Some(side) = layer.side()
        && let Some(clearance) = project
            .assembly_links
            .first()
            .and_then(|link| link.clearance.as_ref())
    {
        paint_clearance_hulls(ctx, side, clearance, &t, dark);
    }
}

/// **Pass 2b (Unified top-most label pass):** Paint area labels, corridor /
/// fast-lane pills, and visible power-branch pills for `layer` using a shared
/// `placed_rects` screen-space collision avoidance list and `canvas_clear`
/// clamping so labels NEVER clip off the viewport or stack on top of each other.
pub fn paint_floorplan_layer_labels(
    project: &Project,
    layer: CopperLayer,
    ctx: &FloorplanPaintCtx<'_>,
    placed_rects: &mut Vec<Rect>,
) {
    let fp = &*project.floorplan;
    let board = project.board();
    let t = Tokens::get();
    let dark = theme::is_dark();
    let bounds = ctx.effective_label_bounds();

    if let Some(layer_map) = fp.layer(layer) {
        let steps = area_lightness_steps(layer_map);

        // 1. Corridor / fast-lane pills first (narrow lanes need their anchor).
        if matches!(
            ctx.render_style,
            FloorplanRenderStyle::Full | FloorplanRenderStyle::ReferenceCorridors
        ) {
            for corridor in &layer_map.corridors {
                let is_removed = ctx
                    .proposal_preview
                    .is_some_and(|p| p.removed.contains(&corridor.id));
                let is_hot = ctx.selected == Some(corridor.id) || ctx.hovered == Some(corridor.id);
                let reference = ctx.render_style == FloorplanRenderStyle::ReferenceCorridors;
                if (corridor.fast_lane || is_hot || reference) && !is_removed {
                    paint_corridor_label(project, ctx, layer, corridor, bounds, placed_rects, &t);
                }
            }
        }

        // 2. Area labels: hovered/selected areas get first claim, then largest
        // visible areas first so major zones stay crisp and uncrowded.
        let mut area_order: Vec<(bool, f64, &PlanArea)> = layer_map
            .areas
            .iter()
            .map(|area| {
                let hot = ctx.selected == Some(area.id) || ctx.hovered == Some(area.id);
                let mm2 = loop_polygon_on_board(&board, layer_map, &area.boundary)
                    .map_or(0.0, |ring| polygon_area_mm2(&ring));
                (hot, mm2, area)
            })
            .collect();
        area_order.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.total_cmp(&a.1))
                .then_with(|| a.2.id.cmp(&b.2.id))
        });

        for (_, _, area) in area_order {
            let step = steps.get(&area.id).copied().unwrap_or(0);
            let palette = area_palette_for_area(layer, area, step, ctx.color_mode);
            paint_area_label(
                ctx,
                &board,
                layer_map,
                area,
                palette,
                bounds,
                placed_rects,
                &t,
                dark,
            );
        }
    }

    // 3. Power-branch pills (ONLY when power tree is toggled on or rail hovered/selected).
    if ctx.render_style == FloorplanRenderStyle::Full && !fp.power.is_empty() {
        paint_power_tree_labels(project, ctx, layer, bounds, placed_rects, &t, dark);
    }

    // 4. Layout block clamped pill labels (`{name} · {N} parts` + `"Blueprint"` badge).
    if ctx.render_style == FloorplanRenderStyle::Full && !project.blocks.is_empty() {
        paint_blocks_labels(project, layer, ctx, bounds, placed_rects, &t, dark);
    }
}

// ---------------------------------------------------------------------------
// 3D Linked-design translucent clearance hulls (zero geometry rebuild)
// ---------------------------------------------------------------------------

/// Maximum merged clearance hulls painted per layer to keep dense grids instant.
const MAX_CLEARANCE_HULLS: usize = 256;
/// Quantization bucket (nm) for merging adjacent clearance cells (0.1 mm).
const CLEARANCE_BUCKET_NM: i64 = 100_000;
/// Threshold (mm) below which a clearance ceiling renders in warm warning tint.
const LOW_CLEARANCE_WARN_MM: f64 = 3.0;

#[derive(Clone, Copy, Debug, PartialEq)]
struct ClearanceHullRect {
    min_mm: [f64; 2],
    max_mm: [f64; 2],
    clearance_mm: f64,
}

/// Merge adjacent cells on `side` sharing the same quantized clearance height
/// into maximal axis-aligned rectangles for crisp, low-overdraw 3D hull prisms.
fn merge_clearance_hulls(clearance: &ClearanceEnvelope, side: Layer) -> Vec<ClearanceHullRect> {
    let grid = &clearance.grid;
    if !grid.is_valid() {
        return Vec::new();
    }
    let cols = grid.cols as usize;
    let rows = grid.rows as usize;
    let slice = grid.side_slice(side);
    let ox = grid.origin.x_nm.to_mm_f64();
    let oy = grid.origin.y_nm.to_mm_f64();
    let step = grid.step_nm.to_mm_f64();

    let mut visited = vec![false; cols.saturating_mul(rows)];
    let mut hulls = Vec::new();

    for row in 0..rows {
        for col in 0..cols {
            let idx = row * cols + col;
            if visited[idx] {
                continue;
            }
            let Some(val_nm) = slice.get(idx).copied().flatten() else {
                continue;
            };
            let bucket = val_nm.get() / CLEARANCE_BUCKET_NM;
            let mut min_nm = val_nm.get();

            // Grow right across matching cells in this row.
            let mut end_col = col + 1;
            while end_col < cols {
                let nidx = row * cols + end_col;
                if visited[nidx] {
                    break;
                }
                let Some(next_nm) = slice.get(nidx).copied().flatten() else {
                    break;
                };
                if next_nm.get() / CLEARANCE_BUCKET_NM != bucket {
                    break;
                }
                min_nm = min_nm.min(next_nm.get());
                end_col += 1;
            }

            // Grow upward across rows where the entire `[col..end_col)` span matches.
            let mut end_row = row + 1;
            while end_row < rows {
                let mut row_matches = true;
                let mut row_min = min_nm;
                for c in col..end_col {
                    let nidx = end_row * cols + c;
                    if visited[nidx] {
                        row_matches = false;
                        break;
                    }
                    let Some(next_nm) = slice.get(nidx).copied().flatten() else {
                        row_matches = false;
                        break;
                    };
                    if next_nm.get() / CLEARANCE_BUCKET_NM != bucket {
                        row_matches = false;
                        break;
                    }
                    row_min = row_min.min(next_nm.get());
                }
                if !row_matches {
                    break;
                }
                min_nm = row_min;
                end_row += 1;
            }

            for r in row..end_row {
                for c in col..end_col {
                    visited[r * cols + c] = true;
                }
            }

            hulls.push(ClearanceHullRect {
                min_mm: [ox + col as f64 * step, oy + row as f64 * step],
                max_mm: [ox + end_col as f64 * step, oy + end_row as f64 * step],
                clearance_mm: min_nm as f64 / 1_000_000.0,
            });
            if hulls.len() >= MAX_CLEARANCE_HULLS {
                return hulls;
            }
        }
    }

    hulls
}

/// Paint translucent extruded 3D clearance hulls for constrained regions of
/// `clearance` on `side` directly via screen projection (zero mesh rebuild).
pub fn paint_clearance_hulls(
    ctx: &FloorplanPaintCtx<'_>,
    side: Layer,
    clearance: &ClearanceEnvelope,
    t: &Tokens,
    dark: bool,
) {
    let hulls = merge_clearance_hulls(clearance, side);
    if hulls.is_empty() {
        return;
    }

    for hull in hulls {
        let z_base = ctx.z_mm;
        let z_cap = match side {
            Layer::Top => z_base + hull.clearance_mm,
            Layer::Bottom => z_base - hull.clearance_mm,
        };
        let corners_xy = [
            [hull.min_mm[0], hull.min_mm[1]],
            [hull.max_mm[0], hull.min_mm[1]],
            [hull.max_mm[0], hull.max_mm[1]],
            [hull.min_mm[0], hull.max_mm[1]],
        ];

        let mut base_s = [Pos2::ZERO; 4];
        let mut cap_s = [Pos2::ZERO; 4];
        let mut all_visible = true;
        for i in 0..4 {
            let (Some(b), Some(c)) = (
                ctx.surface
                    .to_screen([corners_xy[i][0], corners_xy[i][1], z_base]),
                ctx.surface
                    .to_screen([corners_xy[i][0], corners_xy[i][1], z_cap]),
            ) else {
                all_visible = false;
                break;
            };
            base_s[i] = b;
            cap_s[i] = c;
        }
        if !all_visible {
            continue;
        }

        let (r, g, b) = if hull.clearance_mm <= LOW_CLEARANCE_WARN_MM {
            if dark {
                (224u8, 112u8, 64u8)
            } else {
                (198u8, 78u8, 36u8)
            }
        } else if dark {
            (110u8, 178u8, 214u8)
        } else {
            (56u8, 126u8, 168u8)
        };
        let cap_fill = Color32::from_rgba_unmultiplied(r, g, b, 44);
        let wall_fill = Color32::from_rgba_unmultiplied(r, g, b, 24);
        let cap_stroke = Stroke::new(1.3, Color32::from_rgba_unmultiplied(r, g, b, 165));
        let post_stroke = Stroke::new(1.0, Color32::from_rgba_unmultiplied(r, g, b, 95));

        let mut mesh = Mesh::default();
        let push_quad = |mesh: &mut Mesh, q: [Pos2; 4], color: Color32| {
            let base = mesh.vertices.len() as u32;
            for pos in q {
                mesh.vertices.push(Vertex {
                    pos,
                    uv: egui::epaint::WHITE_UV,
                    color,
                });
            }
            mesh.indices
                .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        };

        // Extruded translucent side walls when ceiling is above the board face.
        if hull.clearance_mm > 1e-3 {
            for i in 0..4 {
                let next = (i + 1) % 4;
                push_quad(
                    &mut mesh,
                    [base_s[i], base_s[next], cap_s[next], cap_s[i]],
                    wall_fill,
                );
            }
        }
        // Translucent ceiling cap.
        push_quad(&mut mesh, cap_s, cap_fill);
        ctx.painter.add(Shape::mesh(mesh));

        // Crisp ceiling contour + vertical posts.
        let cap_loop = vec![cap_s[0], cap_s[1], cap_s[2], cap_s[3], cap_s[0]];
        ctx.painter.add(Shape::line(cap_loop, cap_stroke));
        if hull.clearance_mm > 1e-3 {
            for i in 0..4 {
                ctx.painter.line_segment([base_s[i], cap_s[i]], post_stroke);
            }
        }

        // Subtle ceiling height label when projected cap is large enough.
        let bbox = Rect::from_points(&cap_s);
        if bbox.width() >= 44.0 && bbox.height() >= 20.0 {
            let center_xy = [
                0.5 * (hull.min_mm[0] + hull.max_mm[0]),
                0.5 * (hull.min_mm[1] + hull.max_mm[1]),
            ];
            if let Some(anchor) = ctx.surface.to_screen([center_xy[0], center_xy[1], z_cap]) {
                let text = if hull.clearance_mm <= 1e-3 {
                    "blocked 0.0 mm".to_owned()
                } else {
                    format!("max {:.1} mm", hull.clearance_mm)
                };
                let ink = Color32::from_rgba_unmultiplied(r, g, b, 230);
                let galley =
                    ctx.painter
                        .layout_no_wrap(text, type_face::semibold(t.font_small - 0.5), ink);
                let pad = vec2(4.0, 2.0);
                let pill = Rect::from_center_size(anchor, galley.size() + pad * 2.0);
                let backing = if dark {
                    Color32::from_rgba_unmultiplied(24, 28, 36, 165)
                } else {
                    Color32::from_rgba_unmultiplied(250, 251, 252, 180)
                };
                ctx.painter.rect_filled(pill, t.radius_sm, backing);
                ctx.painter.galley(pill.min + pad, galley, ink);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Areas: ear-clipping triangulation, holes, peeling hatch & labels
// ---------------------------------------------------------------------------

fn with_alpha(color: Color32, alpha: u8) -> Color32 {
    let [r, g, b, _] = color.to_srgba_unmultiplied();
    Color32::from_rgba_unmultiplied(r, g, b, alpha)
}

/// Compute the effective area fill colour from unpremultiplied `palette.fill_opaque`
/// so hover, selection, and removed states NEVER double-premultiply alpha.
pub fn area_fill_color(
    palette: AreaPalette,
    is_removed: bool,
    is_added: bool,
    is_hot: bool,
    primary: Color32,
    base_alpha: u8,
) -> Color32 {
    if is_removed {
        with_alpha(palette.fill_opaque, 28)
    } else if is_added {
        with_alpha(primary, 96)
    } else if is_hot {
        with_alpha(palette.fill_opaque, base_alpha.saturating_add(30))
    } else {
        with_alpha(palette.fill_opaque, base_alpha)
    }
}

fn is_keep_clear_area(area: &PlanArea) -> bool {
    area.uses.contains(&AreaUse::KeepClear) || is_keep_clear_function(area.function.as_deref())
}

#[allow(clippy::too_many_arguments)]
fn paint_area_underlay(
    ctx: &FloorplanPaintCtx<'_>,
    board: &SolvedBoard,
    layer_map: &LayerMap,
    area: &PlanArea,
    palette: AreaPalette,
    is_removed: bool,
    is_added: bool,
    t: &Tokens,
) {
    let Some(outer_nm) = loop_polygon_on_board(board, layer_map, &area.boundary) else {
        return;
    };
    let outer_mm: Vec<[f64; 2]> = outer_nm.iter().map(|p| p.to_mm_f64()).collect();
    let holes_mm: Vec<Vec<[f64; 2]>> = area
        .holes
        .iter()
        .filter_map(|h| loop_polygon_on_board(board, layer_map, h))
        .map(|ring| ring.iter().map(|p| p.to_mm_f64()).collect())
        .collect();

    let is_hot = ctx.selected == Some(area.id) || ctx.hovered == Some(area.id);
    let keep_clear = is_keep_clear_area(area);

    // Secondary non-active layers explicitly toggled on in 2D Floorplan view:
    // NEVER paint solid fills stacking on top of each other — only subtle sparse
    // directional hatch lines so the active layer and placed parts stay crisp.
    if ctx.render_style == FloorplanRenderStyle::SecondaryGhost {
        if !is_removed {
            let angle = hatch_angle_deg(layer_map.layer);
            let center = polygon_bbox_center(&outer_mm);
            let px_per_mm = ctx.px_per_mm_at(center).max(0.25);
            let spacing_mm =
                (f64::from(SECONDARY_GHOST_HATCH_PX) / f64::from(px_per_mm)).clamp(0.6, 30.0);
            let segs = hatch_polygon_clipped(&outer_mm, &holes_mm, angle, spacing_mm);
            let accent = if keep_clear {
                palette.border
            } else {
                layer_accent(layer_map.layer)
            };
            let hatch_stroke = Stroke::new(0.85, with_alpha(accent, 46));
            for [a, b] in segs {
                if let (Some(pa), Some(pb)) = (ctx.to_screen(a), ctx.to_screen(b)) {
                    ctx.painter.line_segment([pa, pb], hatch_stroke);
                }
            }
        }
        return;
    }

    // KeepClear exclusion zones: crisp red diagonal hatch + ZERO muddy fill!
    // (Only a whisper-light red wash when hovered/selected for clear feedback.)
    if keep_clear {
        if is_hot && !is_removed {
            let wash = with_alpha(palette.fill_opaque, 26);
            paint_polygon_mesh(ctx, &outer_mm, &holes_mm, wash);
        }
        if !is_removed {
            let center = polygon_bbox_center(&outer_mm);
            let px_per_mm = ctx.px_per_mm_at(center).max(0.25);
            let spacing_mm =
                (f64::from(KEEP_CLEAR_HATCH_PX) / f64::from(px_per_mm)).clamp(0.4, 24.0);
            let segs = hatch_polygon_clipped(&outer_mm, &holes_mm, 45.0, spacing_mm);
            let hatch_stroke = Stroke::new(if is_hot { 1.35 } else { 1.05 }, palette.hatch);
            for [a, b] in segs {
                if let (Some(pa), Some(pb)) = (ctx.to_screen(a), ctx.to_screen(b)) {
                    ctx.painter.line_segment([pa, pb], hatch_stroke);
                }
            }
        }
        return;
    }

    let fill_color = area_fill_color(
        palette,
        is_removed,
        is_added,
        is_hot,
        t.form_primary,
        ctx.base_fill_alpha(),
    );
    paint_polygon_mesh(ctx, &outer_mm, &holes_mm, fill_color);

    // 3D peeling view directional hatch clipped to outer minus holes.
    if ctx.peel_hatch && !is_removed {
        let angle = hatch_angle_deg(layer_map.layer);
        let center = polygon_bbox_center(&outer_mm);
        let px_per_mm = ctx.px_per_mm_at(center).max(0.25);
        let spacing_mm = (f64::from(PEEL_HATCH_PX) / f64::from(px_per_mm)).clamp(0.4, 25.0);
        let segs = hatch_polygon_clipped(&outer_mm, &holes_mm, angle, spacing_mm);
        let hatch_stroke = Stroke::new(1.0, palette.hatch);
        for [a, b] in segs {
            if let (Some(pa), Some(pb)) = (ctx.to_screen(a), ctx.to_screen(b)) {
                ctx.painter.line_segment([pa, pb], hatch_stroke);
            }
        }
    }
}

fn paint_polygon_mesh(
    ctx: &FloorplanPaintCtx<'_>,
    outer_mm: &[[f64; 2]],
    holes_mm: &[Vec<[f64; 2]>],
    fill_color: Color32,
) {
    // Triangulate into a single seamless `egui::Mesh`:
    // - Simple polygons (convex or concave) use ear-clipping (`ear_clip_triangulate`).
    // - Polygons with holes use `sparksmith_ui::fill::triangulate` (CDT).
    let mut mesh = Mesh::default();
    if holes_mm.is_empty() {
        let tris = ear_clip_triangulate(outer_mm);
        let screen_pts: Vec<Option<Pos2>> = outer_mm.iter().map(|&p| ctx.to_screen(p)).collect();
        for [a, b, c] in tris {
            if let (Some(pa), Some(pb), Some(pc)) = (screen_pts[a], screen_pts[b], screen_pts[c]) {
                let base = mesh.vertices.len() as u32;
                for pos in [pa, pb, pc] {
                    mesh.vertices.push(Vertex {
                        pos,
                        uv: egui::epaint::WHITE_UV,
                        color: fill_color,
                    });
                }
                mesh.indices.extend_from_slice(&[base, base + 1, base + 2]);
            }
        }
    } else {
        let mut rings = Vec::with_capacity(1 + holes_mm.len());
        rings.push(outer_mm.to_vec());
        rings.extend(holes_mm.iter().cloned());
        let (verts, tris) = sparksmith_ui::fill::triangulate(&rings);
        let screen_pts: Vec<Option<Pos2>> = verts.iter().map(|&p| ctx.to_screen(p)).collect();
        for [a, b, c] in tris {
            let (ia, ib, ic) = (a as usize, b as usize, c as usize);
            if let (Some(Some(pa)), Some(Some(pb)), Some(Some(pc))) =
                (screen_pts.get(ia), screen_pts.get(ib), screen_pts.get(ic))
            {
                let base = mesh.vertices.len() as u32;
                for pos in [*pa, *pb, *pc] {
                    mesh.vertices.push(Vertex {
                        pos,
                        uv: egui::epaint::WHITE_UV,
                        color: fill_color,
                    });
                }
                mesh.indices.extend_from_slice(&[base, base + 1, base + 2]);
            }
        }
    }

    if !mesh.indices.is_empty() {
        ctx.painter.add(Shape::mesh(mesh));
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_area_border(
    ctx: &FloorplanPaintCtx<'_>,
    board: &SolvedBoard,
    layer_map: &LayerMap,
    area: &PlanArea,
    palette: AreaPalette,
    is_removed: bool,
    is_added: bool,
    t: &Tokens,
) {
    let Some(outer_nm) = loop_polygon_on_board(board, layer_map, &area.boundary) else {
        return;
    };
    let outer_mm: Vec<[f64; 2]> = outer_nm.iter().map(|p| p.to_mm_f64()).collect();
    let mut ring_screen: Vec<Pos2> = outer_mm.iter().filter_map(|&p| ctx.to_screen(p)).collect();
    if ring_screen.len() < 3 {
        return;
    }
    ring_screen.push(ring_screen[0]);

    let keep_clear = is_keep_clear_area(area);
    let selected = ctx.selected == Some(area.id);
    let hovered = ctx.hovered == Some(area.id);

    if is_removed {
        let stroke = Stroke::new(1.2, t.form_dim.gamma_multiply(0.8));
        ctx.painter
            .extend(Shape::dashed_line(&ring_screen, stroke, 5.0, 4.0));
        return;
    }
    if is_added {
        let stroke = Stroke::new(2.0, t.form_primary);
        ctx.painter.add(Shape::line(ring_screen, stroke));
        return;
    }

    match ctx.render_style {
        FloorplanRenderStyle::SecondaryGhost => {
            let accent = if keep_clear {
                palette.border
            } else {
                layer_accent(layer_map.layer)
            };
            let stroke = Stroke::new(
                if selected || hovered { 1.6 } else { 1.1 },
                with_alpha(accent, 165),
            );
            ctx.painter
                .extend(Shape::dashed_line(&ring_screen, stroke, 5.0, 4.0));
        }
        FloorplanRenderStyle::ReferenceOutlines | FloorplanRenderStyle::ReferenceCorridors => {
            let stroke = Stroke::new(1.25, with_alpha(palette.border, 195));
            ctx.painter
                .extend(Shape::dashed_line(&ring_screen, stroke, 6.0, 4.0));
        }
        FloorplanRenderStyle::Full => {
            if keep_clear {
                let (w, col) = if selected {
                    (2.2, t.form_primary)
                } else if hovered {
                    (2.0, palette.border)
                } else {
                    (1.55, palette.border)
                };
                ctx.painter.extend(Shape::dashed_line(
                    &ring_screen,
                    Stroke::new(w, col),
                    6.0,
                    4.0,
                ));
            } else {
                let stroke = if selected {
                    Stroke::new(2.2, t.form_primary)
                } else if hovered {
                    Stroke::new(1.9, palette.border)
                } else {
                    Stroke::new(1.3, palette.border)
                };
                ctx.painter.add(Shape::line(ring_screen, stroke));
            }
        }
    }
}

/// Clamp a label pill rectangle inside `bounds` with at least `margin` px clearance
/// on every edge so NO label ever clips off the viewport edge.
pub fn clamp_label_rect(rect: Rect, bounds: Rect, margin: f32) -> Rect {
    if !bounds.is_finite() || bounds.width() <= 0.0 || bounds.height() <= 0.0 {
        return rect;
    }
    let inner = bounds.shrink(margin);
    let size = rect.size();
    let x = if inner.width() >= size.x {
        rect.min.x.clamp(inner.min.x, inner.max.x - size.x)
    } else {
        bounds.min.x + (bounds.width() - size.x).max(0.0) * 0.5
    };
    let y = if inner.height() >= size.y {
        rect.min.y.clamp(inner.min.y, inner.max.y - size.y)
    } else {
        bounds.min.y + (bounds.height() - size.y).max(0.0) * 0.5
    };
    Rect::from_min_size(pos2(x, y), size)
}

/// Find a non-overlapping, viewport-clamped position for `desired` against
/// `placed` label rects, pushing the resolved rect into `placed` on success.
pub fn place_label_non_overlapping(
    desired: Rect,
    bounds: Rect,
    margin: f32,
    placed: &mut Vec<Rect>,
) -> Option<Rect> {
    let base = clamp_label_rect(desired, bounds, margin);
    let collides = |cand: Rect, placed: &[Rect]| -> bool {
        let padded = cand.expand(LABEL_COLLISION_PAD_PX);
        placed.iter().any(|r| r.intersects(padded))
    };

    if !collides(base, placed) {
        placed.push(base);
        return Some(base);
    }

    let step_y = base.height() + LABEL_COLLISION_PAD_PX * 2.0;
    let step_x = (base.width() * 0.55).max(36.0);
    let offsets = [
        vec2(0.0, step_y),
        vec2(0.0, -step_y),
        vec2(0.0, step_y * 2.0),
        vec2(0.0, -step_y * 2.0),
        vec2(step_x, 0.0),
        vec2(-step_x, 0.0),
        vec2(step_x, step_y),
        vec2(-step_x, step_y),
        vec2(step_x, -step_y),
        vec2(-step_x, -step_y),
        vec2(0.0, step_y * 3.0),
        vec2(0.0, -step_y * 3.0),
    ];

    for delta in offsets {
        let shifted = Rect::from_min_size(base.min + delta, base.size());
        let cand = clamp_label_rect(shifted, bounds, margin);
        if cand.center().distance(base.center()) <= 180.0 && !collides(cand, placed) {
            placed.push(cand);
            return Some(cand);
        }
    }

    None
}

#[allow(clippy::too_many_arguments)]
fn paint_area_label(
    ctx: &FloorplanPaintCtx<'_>,
    board: &SolvedBoard,
    layer_map: &LayerMap,
    area: &PlanArea,
    palette: AreaPalette,
    bounds: Rect,
    placed_rects: &mut Vec<Rect>,
    t: &Tokens,
    dark: bool,
) {
    let Some(outer_nm) = loop_polygon_on_board(board, layer_map, &area.boundary) else {
        return;
    };
    let holes_nm: Vec<Vec<_>> = area
        .holes
        .iter()
        .filter_map(|h| loop_polygon_on_board(board, layer_map, h))
        .collect();
    let outer_mm: Vec<[f64; 2]> = outer_nm.iter().map(|p| p.to_mm_f64()).collect();
    let holes_mm: Vec<Vec<[f64; 2]>> = holes_nm
        .iter()
        .map(|r| r.iter().map(|p| p.to_mm_f64()).collect())
        .collect();

    // Estimate projected screen extent so tiny or off-screen areas don't clutter the canvas.
    let screen_pts: Vec<Pos2> = outer_mm.iter().filter_map(|&p| ctx.to_screen(p)).collect();
    if screen_pts.len() < 3 {
        return;
    }
    let bbox = Rect::from_points(&screen_pts);
    if bbox.width() < 34.0 || bbox.height() < 18.0 || !bbox.intersects(bounds) {
        return;
    }

    let anchor_mm = label_anchor_inside(&outer_mm, &holes_mm)
        .or_else(|| interior_point(&outer_nm, &holes_nm).map(|p| p.to_mm_f64()))
        .unwrap_or_else(|| polygon_bbox_center(&outer_mm));
    let Some(raw_center) = ctx.to_screen(anchor_mm) else {
        return;
    };
    // Keep anchor inside the visible intersection of the area bbox and viewport.
    let visible_bbox = bbox.intersect(bounds);
    let center = pos2(
        raw_center
            .x
            .clamp(visible_bbox.left(), visible_bbox.right()),
        raw_center
            .y
            .clamp(visible_bbox.top(), visible_bbox.bottom()),
    );

    let is_ghost = matches!(
        ctx.render_style,
        FloorplanRenderStyle::SecondaryGhost
            | FloorplanRenderStyle::ReferenceOutlines
            | FloorplanRenderStyle::ReferenceCorridors
    );
    let raw_title = format_area_title(&area.name, area.function.as_deref());
    let display_title = if ctx.render_style == FloorplanRenderStyle::SecondaryGhost {
        format!(
            "{} ({})",
            raw_title,
            copper_layer_short_name(layer_map.layer)
        )
    } else {
        raw_title
    };
    let spec = function_spec(area.function.as_deref());
    let keep_clear = is_keep_clear_area(area);

    // Budget pill width to fit narrow areas and the viewport cleanly.
    let max_pill_w = (bbox.width() - 8.0)
        .max(72.0)
        .min((bounds.width() - LABEL_VIEWPORT_MARGIN_PX * 2.0 - 8.0).max(72.0));
    let show_badge = !is_ghost && !keep_clear && spec.badge.is_some() && max_pill_w >= 118.0;

    let pad = vec2(6.0, 3.0);
    let dot_r = 3.0_f32;
    let dot_space = dot_r * 2.0 + 5.0;

    let badge_galley = if show_badge && let Some(tag) = spec.badge {
        Some(ctx.painter.layout_no_wrap(
            tag.to_owned(),
            type_face::semibold((t.font_small - 1.5).max(8.5)),
            palette.border,
        ))
    } else {
        None
    };
    let badge_w = badge_galley.as_ref().map_or(0.0, |g| g.size().x + 12.0);
    let max_title_w = (max_pill_w - pad.x * 2.0 - dot_space - badge_w).max(40.0);

    let title_font = type_face::semibold(t.font_small);
    let title_ink = if is_ghost {
        palette.ink.gamma_multiply(0.85)
    } else {
        palette.ink
    };
    let title_text =
        truncate_to_width(ctx.painter, &display_title, title_font.clone(), max_title_w);
    let title_galley = ctx
        .painter
        .layout_no_wrap(title_text, title_font, title_ink);

    let area_cm2 = polygon_area_mm2(&outer_nm) / 100.0;
    let show_detail = !is_ghost && bbox.width() >= 96.0 && bbox.height() >= 42.0;
    let detail_galley = if show_detail {
        let detail_raw = if area.purpose.trim().is_empty() {
            format!("{area_cm2:.1} cm²")
        } else {
            format!("{} · {area_cm2:.1} cm²", area.purpose.trim())
        };
        let detail_font = FontId::proportional((t.font_small - 1.0).max(9.0));
        let detail_text = truncate_to_width(
            ctx.painter,
            &detail_raw,
            detail_font.clone(),
            (max_pill_w - pad.x * 2.0).max(48.0),
        );
        let dim_ink = palette.ink.gamma_multiply(0.76);
        Some(
            ctx.painter
                .layout_no_wrap(detail_text, detail_font, dim_ink),
        )
    } else {
        None
    };

    let row_w = dot_space + badge_w + title_galley.size().x;
    let total_w = row_w.max(detail_galley.as_ref().map_or(0.0, |g| g.size().x));
    let total_h = title_galley.size().y + detail_galley.as_ref().map_or(0.0, |g| g.size().y + 2.0);
    let desired = Rect::from_center_size(center, vec2(total_w, total_h) + pad * 2.0);

    let Some(pill) =
        place_label_non_overlapping(desired, bounds, LABEL_VIEWPORT_MARGIN_PX, placed_rects)
    else {
        return;
    };

    let backing = if dark {
        Color32::from_rgba_unmultiplied(20, 24, 32, if is_ghost { 165 } else { 205 })
    } else {
        Color32::from_rgba_unmultiplied(252, 253, 255, if is_ghost { 180 } else { 215 })
    };
    ctx.painter.rect_filled(pill, t.radius_sm, backing);
    ctx.painter.rect_stroke(
        pill,
        t.radius_sm,
        Stroke::new(
            1.0,
            with_alpha(palette.border, if is_ghost { 130 } else { 190 }),
        ),
        egui::StrokeKind::Inside,
    );

    let row_x = pill.left() + pad.x + (total_w - row_w) * 0.5;
    let row_top = pill.top() + pad.y;
    let dot_center = pos2(row_x + dot_r, row_top + title_galley.size().y * 0.5);
    let dot_color = if ctx.render_style == FloorplanRenderStyle::SecondaryGhost {
        layer_accent(layer_map.layer)
    } else {
        palette.border
    };
    ctx.painter.circle_filled(dot_center, dot_r, dot_color);

    let mut cursor_x = row_x + dot_space;
    if let Some(bg) = badge_galley {
        let chip_size = vec2(bg.size().x + 6.0, bg.size().y + 1.0);
        let chip_y = row_top + (title_galley.size().y - chip_size.y) * 0.5;
        let chip_rect = Rect::from_min_size(pos2(cursor_x, chip_y), chip_size);
        ctx.painter
            .rect_filled(chip_rect, 3.0, with_alpha(palette.border, 38));
        ctx.painter
            .galley(chip_rect.min + vec2(3.0, 0.5), bg, palette.border);
        cursor_x += chip_size.x + 6.0;
    }

    ctx.painter
        .galley(pos2(cursor_x, row_top), title_galley, title_ink);
    if let Some(detail) = detail_galley {
        let detail_pos = pos2(
            pill.center().x - detail.size().x * 0.5,
            pill.bottom() - pad.y - detail.size().y,
        );
        ctx.painter
            .galley(detail_pos, detail, palette.ink.gamma_multiply(0.76));
    }
}

fn truncate_to_width(painter: &egui::Painter, text: &str, font: FontId, max_width: f32) -> String {
    if painter
        .layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE)
        .size()
        .x
        <= max_width
    {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= 2 {
        return text.to_owned();
    }
    let mut lo = 1usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let mut cand: String = chars[..mid].iter().collect();
        cand.push('…');
        let w = painter
            .layout_no_wrap(cand, font.clone(), Color32::WHITE)
            .size()
            .x;
        if w <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut out: String = chars[..lo].iter().collect();
    out.push('…');
    out
}

// ---------------------------------------------------------------------------
// Shared edges, geometric padlock glyph & corner handles
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn paint_edge(
    ctx: &FloorplanPaintCtx<'_>,
    board: &SolvedBoard,
    layer_map: &LayerMap,
    edge: &PlanEdge,
    is_removed: bool,
    is_added: bool,
    t: &Tokens,
    dark: bool,
) {
    let Some(pts_nm) = edge_polyline_on_board(board, layer_map, edge) else {
        return;
    };
    let screen: Vec<Pos2> = pts_nm
        .iter()
        .filter_map(|p| ctx.to_screen(p.to_mm_f64()))
        .collect();
    if screen.len() < 2 {
        return;
    }

    let selected = ctx.selected == Some(edge.id);
    let hovered = ctx.hovered == Some(edge.id);
    let base_ink = if dark {
        Color32::from_rgba_unmultiplied(222, 226, 232, 200)
    } else {
        Color32::from_rgba_unmultiplied(38, 42, 50, 195)
    };

    if is_removed {
        let stroke = Stroke::new(1.5, t.form_dim.gamma_multiply(0.8));
        ctx.painter
            .extend(Shape::dashed_line(&screen, stroke, 4.0, 4.0));
        return;
    }

    let (color, width) = if is_added {
        (t.form_primary, 2.4)
    } else if selected {
        (t.form_primary, 2.8)
    } else if hovered {
        (t.form_primary, 2.2)
    } else if edge.locked {
        (base_ink, 2.2)
    } else {
        (base_ink, 1.4)
    };

    if edge.locked {
        // Dotted stroke + geometric padlock glyph so lock never relies on colour.
        ctx.painter.extend(Shape::dashed_line(
            &screen,
            Stroke::new(width, color),
            2.0,
            4.0,
        ));
        let mid = polyline_screen_midpoint(&screen);
        paint_lock_glyph(ctx.painter, mid, color, t.panel);
    } else {
        ctx.painter
            .add(Shape::line(screen.clone(), Stroke::new(width, color)));
    }

    // Show bend handles on the selected unlocked edge in Floorplan mode.
    if ctx.show_handles && selected && !edge.locked {
        for bend in &edge.bends {
            if let Some(sp) = ctx.to_screen(bend.to_mm_f64()) {
                let rect = Rect::from_center_size(sp, vec2(7.0, 7.0));
                ctx.painter.rect_filled(rect, 1.5, t.form_primary);
                ctx.painter.rect_stroke(
                    rect,
                    1.5,
                    Stroke::new(1.0, t.panel),
                    egui::StrokeKind::Outside,
                );
            }
        }
    }
}

/// Draw a small geometric padlock glyph centered at `at` (body rectangle +
/// semicircular shackle polyline) so locked edges never rely on colour alone.
pub fn paint_lock_glyph(painter: &egui::Painter, at: Pos2, ink: Color32, backing: Color32) {
    // Subtle backing halo for contrast over any area pastel.
    painter.circle_filled(at, 7.0, backing.gamma_multiply(0.85));

    // Lock body rectangle.
    let body = Rect::from_center_size(at + vec2(0.0, 1.6), vec2(7.2, 5.4));
    painter.rect_filled(body, 1.2, ink);

    // Semicircular shackle above the body.
    let shackle_center = at + vec2(0.0, -1.0);
    let r = 2.3_f32;
    let shackle_pts: Vec<Pos2> = (0..=8)
        .map(|i| {
            let theta = std::f32::consts::PI * (1.0 + i as f32 / 8.0);
            shackle_center + vec2(r * theta.cos(), r * theta.sin())
        })
        .collect();
    painter.add(Shape::line(shackle_pts, Stroke::new(1.4, ink)));
}

fn paint_corner_handle(
    painter: &egui::Painter,
    at: Pos2,
    hot: bool,
    held_by_lock: bool,
    t: &Tokens,
) {
    let radius = if hot { 5.0 } else { 3.8 };
    let (fill, stroke_color) = if hot {
        (t.form_primary, t.panel)
    } else if held_by_lock {
        (t.form_dim, t.form_ink)
    } else {
        (t.panel, t.form_ink)
    };
    painter.circle_filled(at, radius, fill);
    painter.circle_stroke(at, radius, Stroke::new(1.3, stroke_color));
}

fn locked_corner_ids(layer_map: &LayerMap) -> BTreeSet<Id> {
    let mut locked = BTreeSet::new();
    for e in &layer_map.edges {
        if e.locked {
            locked.insert(e.start);
            locked.insert(e.end);
        }
    }
    locked
}

// ---------------------------------------------------------------------------
// Corridors & Fast lanes
// ---------------------------------------------------------------------------

fn corridor_accent(
    ctx: &FloorplanPaintCtx<'_>,
    layer: CopperLayer,
    corridor: &PlanCorridor,
    is_removed: bool,
    is_added: bool,
    t: &Tokens,
) -> Color32 {
    if is_added || ctx.selected == Some(corridor.id) || ctx.hovered == Some(corridor.id) {
        t.form_primary
    } else if is_removed {
        t.form_dim
    } else if corridor.fast_lane && ctx.color_mode == FloorplanColorMode::Function {
        if theme::is_dark() {
            Color32::from_rgb(76, 198, 212)
        } else {
            Color32::from_rgb(20, 134, 152)
        }
    } else if ctx.render_style == FloorplanRenderStyle::ReferenceCorridors {
        reference_corridor_accent(layer, theme::is_dark())
    } else {
        layer_accent(layer)
    }
}

fn paint_corridor_ribbon(
    ctx: &FloorplanPaintCtx<'_>,
    layer: CopperLayer,
    corridor: &PlanCorridor,
    is_removed: bool,
    is_added: bool,
    t: &Tokens,
) {
    if corridor.spine.len() < 2 {
        return;
    }
    let spine_mm: Vec<[f64; 2]> = corridor.spine.iter().map(|p| p.to_mm_f64()).collect();
    let width_mm = corridor.width_nm.to_mm_f64().max(0.2);
    let accent = corridor_accent(ctx, layer, corridor, is_removed, is_added, t);

    // Planned-width translucent ribbon drawn in Pass 1 (under parts & copper).
    let ribbon_alpha = if is_removed {
        28
    } else if ctx.render_style == FloorplanRenderStyle::ReferenceCorridors {
        if corridor.fast_lane { 54 } else { 38 }
    } else if corridor.fast_lane {
        76
    } else {
        56
    };
    let ribbon_color = with_alpha(accent, ribbon_alpha);
    paint_ribbon_strip(ctx, &spine_mm, width_mm, ribbon_color);
}

fn paint_corridor_lines(
    ctx: &FloorplanPaintCtx<'_>,
    layer: CopperLayer,
    corridor: &PlanCorridor,
    is_removed: bool,
    is_added: bool,
    t: &Tokens,
) {
    if corridor.spine.len() < 2 {
        return;
    }
    let spine_mm: Vec<[f64; 2]> = corridor.spine.iter().map(|p| p.to_mm_f64()).collect();
    let width_mm = corridor.width_nm.to_mm_f64().max(0.2);
    let accent = corridor_accent(ctx, layer, corridor, is_removed, is_added, t);
    let ghost = ctx.render_style == FloorplanRenderStyle::SecondaryGhost;
    let line_color = if ghost {
        with_alpha(accent, 130)
    } else {
        accent
    };

    // Over Layout's copper the underlay ribbon is hidden by pours, so the
    // reference shows the planned width as two dashed rails above it.
    if ctx.render_style == FloorplanRenderStyle::ReferenceCorridors
        && !corridor.fast_lane
        && !is_removed
    {
        let (left_edge, right_edge) = offset_polyline_edges(&spine_mm, width_mm * 0.5);
        let edge_stroke = Stroke::new(1.0, with_alpha(line_color, 170));
        for side in [&left_edge, &right_edge] {
            let pts: Vec<Pos2> = side.iter().filter_map(|&p| ctx.to_screen(p)).collect();
            if pts.len() >= 2 {
                ctx.painter
                    .extend(Shape::dashed_line(&pts, edge_stroke, 3.0, 3.0));
            }
        }
    }

    // Fast lane distinct double-edge border along both sides of the ribbon.
    if corridor.fast_lane && !is_removed && !ghost {
        let (left_edge, right_edge) = offset_polyline_edges(&spine_mm, width_mm * 0.5);
        let edge_stroke = Stroke::new(1.3, with_alpha(line_color, 195));
        for side in [&left_edge, &right_edge] {
            let pts: Vec<Pos2> = side.iter().filter_map(|&p| ctx.to_screen(p)).collect();
            if pts.len() >= 2 {
                ctx.painter.add(Shape::line(pts, edge_stroke));
            }
        }
    }

    // Spine centreline (solid for fast lane, dashed for standard corridor / ghost).
    let spine_screen: Vec<Pos2> = spine_mm.iter().filter_map(|&p| ctx.to_screen(p)).collect();
    if spine_screen.len() >= 2 {
        let center_w = if ctx.selected == Some(corridor.id) {
            2.4
        } else if corridor.fast_lane {
            1.7
        } else {
            1.3
        };
        let stroke = Stroke::new(center_w, line_color);
        if corridor.fast_lane && !is_removed && !ghost {
            ctx.painter.add(Shape::line(spine_screen.clone(), stroke));
        } else {
            ctx.painter
                .extend(Shape::dashed_line(&spine_screen, stroke, 6.0, 4.0));
        }

        // Flow arrowhead at the end of the spine.
        let n = spine_screen.len();
        paint_arrowhead(
            ctx.painter,
            spine_screen[n - 1],
            spine_screen[n - 2],
            line_color,
            8.5,
            3.8,
        );

        // Spine handles when selected in Floorplan mode.
        if ctx.show_handles && ctx.selected == Some(corridor.id) && !is_removed && !ghost {
            for &pt in &spine_screen {
                ctx.painter.circle_filled(pt, 4.2, t.form_primary);
                ctx.painter
                    .circle_stroke(pt, 4.2, Stroke::new(1.2, t.panel));
            }
        }
    }
}

fn paint_corridor_label(
    project: &Project,
    ctx: &FloorplanPaintCtx<'_>,
    layer: CopperLayer,
    corridor: &PlanCorridor,
    bounds: Rect,
    placed_rects: &mut Vec<Rect>,
    t: &Tokens,
) {
    if corridor.spine.len() < 2 {
        return;
    }
    let spine_screen: Vec<Pos2> = corridor
        .spine
        .iter()
        .filter_map(|p| ctx.to_screen(p.to_mm_f64()))
        .collect();
    if spine_screen.len() < 2 {
        return;
    }
    let bbox = Rect::from_points(&spine_screen);
    if !bbox.intersects(bounds) {
        return;
    }
    let accent = corridor_accent(ctx, layer, corridor, false, false, t);
    let mid = polyline_screen_midpoint(&spine_screen);
    let label = fast_lane_pill_label(project, layer, corridor);
    paint_pill_label_clamped(
        ctx.painter,
        mid - vec2(0.0, 12.0),
        &label,
        accent,
        bounds,
        placed_rects,
        t,
    );
}

/// Format a fast lane's pill label: `"{layer} · {ohms} Ω"` when a diff-pair or
/// net-class impedance target exists, otherwise `"{layer} · {name}"`.
pub fn fast_lane_pill_label(
    project: &Project,
    layer: CopperLayer,
    corridor: &PlanCorridor,
) -> String {
    let layer_name = copper_layer_short_name(layer);
    if let Some(ohms) = corridor_impedance_ohms(project, corridor) {
        if (ohms - ohms.round()).abs() < 0.05 {
            format!("{layer_name} · {:.0} Ω", ohms.round())
        } else {
            format!("{layer_name} · {ohms:.1} Ω")
        }
    } else if !corridor.name.trim().is_empty() {
        format!("{layer_name} · {}", corridor.name.trim())
    } else {
        layer_name
    }
}

fn corridor_impedance_ohms(project: &Project, corridor: &PlanCorridor) -> Option<f64> {
    for group in &corridor.net_groups {
        match group {
            CorridorNetGroup::DiffPair { pair } => {
                if let Some(dp) = project.rules.diff_pair(*pair)
                    && let Some(target) = &dp.target
                {
                    return Some(target.ohms);
                }
            }
            CorridorNetGroup::NetClass { class } => {
                if let Some(nc) = project.rules.net_classes.iter().find(|c| c.id == *class)
                    && let Some(ohms) = nc.signal.diff_impedance.or(nc.signal.impedance)
                {
                    return Some(ohms);
                }
            }
            _ => {}
        }
    }
    None
}

fn copper_layer_short_name(layer: CopperLayer) -> String {
    match layer {
        CopperLayer::Top => "Top".into(),
        CopperLayer::Bottom => "Bottom".into(),
        CopperLayer::Inner(n) => format!("Inner {n}"),
    }
}

// ---------------------------------------------------------------------------
// Power distribution tree
// ---------------------------------------------------------------------------

/// Format a branch or load current in microamps.
///
/// Never formats `"0 A"`: both `None` and `Some(0)` render as `"current unknown"`.
pub fn format_power_current(current_ua: Option<u32>) -> String {
    match current_ua {
        None | Some(0) => "current unknown".into(),
        Some(ua) if ua >= 100_000 => {
            let amps = f64::from(ua) / 1_000_000.0;
            if (amps - amps.round()).abs() < 1e-4 {
                format!("{:.0} A", amps.round())
            } else {
                format!("{amps:.1} A")
            }
        }
        Some(ua) if ua >= 1_000 => {
            let ma = f64::from(ua) / 1_000.0;
            if (ma - ma.round()).abs() < 1e-4 {
                format!("{:.0} mA", ma.round())
            } else {
                format!("{ma:.1} mA")
            }
        }
        Some(ua) => format!("{ua} µA"),
    }
}

/// Short carrier tag shown on power-tree branch labels (`track` / `pour` / `plane`).
pub fn power_carrier_label(carrier: &PowerCarrier) -> &'static str {
    match carrier {
        PowerCarrier::Track { .. } => "track",
        PowerCarrier::Pour { .. } => "pour",
        PowerCarrier::Plane { .. } => "plane",
    }
}

/// Format a power-branch pill label that ALWAYS includes the rail net name and
/// NEVER emits `"current unknown"` (e.g. `"VBUS · pour"` or `"3V3 · 600 mA"`).
pub fn format_power_branch_label(
    rail_name: &str,
    current_ua: Option<u32>,
    carrier: &PowerCarrier,
) -> String {
    let rail = rail_name.trim();
    let rail = if rail.is_empty() { "Power" } else { rail };
    match current_ua {
        Some(ua) if ua > 0 => {
            let current = format_branch_current_short(ua);
            format!("{rail} · {current}")
        }
        _ => format!("{rail} · {}", power_carrier_label(carrier)),
    }
}

fn format_branch_current_short(ua: u32) -> String {
    if ua >= 1_000_000 {
        let amps = f64::from(ua) / 1_000_000.0;
        if (amps - amps.round()).abs() < 1e-4 {
            format!("{:.0} A", amps.round())
        } else {
            format!("{amps:.1} A")
        }
    } else if ua >= 1_000 {
        let ma = f64::from(ua) / 1_000.0;
        if (ma - ma.round()).abs() < 1e-4 {
            format!("{:.0} mA", ma.round())
        } else {
            format!("{ma:.1} mA")
        }
    } else {
        format!("{ua} µA")
    }
}

fn rail_is_visible(ctx: &FloorplanPaintCtx<'_>, rail: &PowerRailPlan) -> bool {
    ctx.show_power_tree
        || ctx.selected_power_rail == Some(rail.net)
        || ctx.selected == Some(rail.net)
        || ctx.hovered == Some(rail.net)
}

/// Primary outer copper layer for a fallback source->load star rail so Top and
/// Bottom never print duplicate fallback lines or pills.
fn fallback_star_layer(project: &Project, rail: &PowerRailPlan) -> CopperLayer {
    if let Some(src_id) = rail.source_instance {
        if let Some(p) = project.placement_of(src_id) {
            return CopperLayer::from(p.layer);
        }
        if let Some(rp) = project
            .floorplan
            .rough_positions
            .iter()
            .find(|r| r.instance == src_id)
        {
            return CopperLayer::from(rp.side);
        }
    }
    CopperLayer::Top
}

fn power_tree_color(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(240, 174, 88)
    } else {
        Color32::from_rgb(184, 96, 18)
    }
}

fn paint_power_tree_lines(
    project: &Project,
    ctx: &FloorplanPaintCtx<'_>,
    layer: CopperLayer,
    dark: bool,
) {
    let board = project.board();
    let power_color = power_tree_color(dark);

    for rail in &project.floorplan.power {
        if !rail_is_visible(ctx, rail) {
            continue;
        }
        if !rail.branches.is_empty() {
            for branch in &rail.branches {
                if !branch_matches_layer(project, branch, layer) {
                    continue;
                }
                let Some(from_mm) = resolve_power_node(project, &board, layer, rail, &branch.from)
                else {
                    continue;
                };
                let Some(to_mm) = resolve_power_node(project, &board, layer, rail, &branch.to)
                else {
                    continue;
                };
                paint_power_branch_line(ctx, from_mm, to_mm, branch, power_color);
            }
        } else if layer == fallback_star_layer(project, rail) {
            // Fallback: direct source -> load star lines on the source's primary layer only
            // (deduplicated so Top + Bottom never paint duplicate lines or pills).
            let Some(src_id) = rail.source_instance else {
                continue;
            };
            let Some(src_mm) = instance_board_pos(project, src_id) else {
                continue;
            };
            for load in &rail.loads {
                let Some(dst_mm) = instance_board_pos(project, load.instance) else {
                    continue;
                };
                let (Some(a), Some(b)) = (ctx.to_screen(src_mm), ctx.to_screen(dst_mm)) else {
                    continue;
                };
                ctx.painter
                    .line_segment([a, b], Stroke::new(2.2, power_color));
                paint_arrowhead(ctx.painter, b, a, power_color, 7.0, 3.5);
            }
        }
    }
}

fn paint_power_tree_labels(
    project: &Project,
    ctx: &FloorplanPaintCtx<'_>,
    layer: CopperLayer,
    bounds: Rect,
    placed_rects: &mut Vec<Rect>,
    t: &Tokens,
    dark: bool,
) {
    let board = project.board();
    let power_color = power_tree_color(dark);

    for rail in &project.floorplan.power {
        if !rail_is_visible(ctx, rail) {
            continue;
        }
        let rail_name = project.net_name(rail.net);
        if !rail.branches.is_empty() {
            for branch in &rail.branches {
                if !branch_matches_layer(project, branch, layer) {
                    continue;
                }
                let Some(from_mm) = resolve_power_node(project, &board, layer, rail, &branch.from)
                else {
                    continue;
                };
                let Some(to_mm) = resolve_power_node(project, &board, layer, rail, &branch.to)
                else {
                    continue;
                };
                let (Some(a), Some(b)) = (ctx.to_screen(from_mm), ctx.to_screen(to_mm)) else {
                    continue;
                };
                let label =
                    format_power_branch_label(rail_name, branch.current_ua, &branch.carrier);
                paint_pill_label_clamped(
                    ctx.painter,
                    a.lerp(b, 0.5),
                    &label,
                    power_color,
                    bounds,
                    placed_rects,
                    t,
                );
            }
        } else if layer == fallback_star_layer(project, rail) {
            let Some(src_id) = rail.source_instance else {
                continue;
            };
            let Some(src_mm) = instance_board_pos(project, src_id) else {
                continue;
            };
            let track_carrier = PowerCarrier::Track {
                width_nm: sparksmith_core::units::Nm::ZERO,
                layer,
            };
            for load in &rail.loads {
                let Some(dst_mm) = instance_board_pos(project, load.instance) else {
                    continue;
                };
                let (Some(a), Some(b)) = (ctx.to_screen(src_mm), ctx.to_screen(dst_mm)) else {
                    continue;
                };
                let label = format_power_branch_label(rail_name, load.current_ua, &track_carrier);
                paint_pill_label_clamped(
                    ctx.painter,
                    a.lerp(b, 0.5),
                    &label,
                    power_color,
                    bounds,
                    placed_rects,
                    t,
                );
            }
        }
    }
}

fn paint_power_branch_line(
    ctx: &FloorplanPaintCtx<'_>,
    from_mm: [f64; 2],
    to_mm: [f64; 2],
    branch: &PowerBranch,
    color: Color32,
) {
    let (Some(a), Some(b)) = (ctx.to_screen(from_mm), ctx.to_screen(to_mm)) else {
        return;
    };
    let mid_mm = [(from_mm[0] + to_mm[0]) * 0.5, (from_mm[1] + to_mm[1]) * 0.5];
    let px_per_mm = ctx.px_per_mm_at(mid_mm).max(0.5);

    let line_w = match branch.carrier {
        PowerCarrier::Track { width_nm, .. } => {
            ((width_nm.to_mm_f64() as f32) * px_per_mm).clamp(2.0, 12.0)
        }
        PowerCarrier::Pour { .. } => 4.5,
        PowerCarrier::Plane { .. } => 3.0,
    };

    match branch.carrier {
        PowerCarrier::Plane { .. } => {
            ctx.painter.extend(Shape::dashed_line(
                &[a, b],
                Stroke::new(line_w, color),
                7.0,
                4.0,
            ));
        }
        PowerCarrier::Pour { .. } => {
            let halo = with_alpha(color, 85);
            ctx.painter
                .line_segment([a, b], Stroke::new(line_w + 4.0, halo));
            ctx.painter.line_segment([a, b], Stroke::new(2.0, color));
        }
        PowerCarrier::Track { .. } => {
            ctx.painter.line_segment([a, b], Stroke::new(line_w, color));
        }
    }

    paint_arrowhead(ctx.painter, b, a, color, 8.0, 3.8);
}

fn branch_matches_layer(project: &Project, branch: &PowerBranch, layer: CopperLayer) -> bool {
    match branch.carrier {
        PowerCarrier::Track { layer: l, .. } | PowerCarrier::Plane { layer: l } => l == layer,
        PowerCarrier::Pour { area } => project
            .floorplan
            .layer(layer)
            .is_some_and(|lm| lm.area(area).is_some()),
    }
}

fn resolve_power_node(
    project: &Project,
    board: &SolvedBoard,
    layer: CopperLayer,
    rail: &PowerRailPlan,
    name: &str,
) -> Option<[f64; 2]> {
    if let Some(inst) = project.instance_by_designator(name)
        && let Some(pos) = instance_board_pos(project, inst.id)
    {
        return Some(pos);
    }
    // Check if `name` names a floorplan area on this layer (or any layer).
    if let Some(lm) = project.floorplan.layer(layer)
        && let Some(area) = lm.areas.iter().find(|a| a.name.eq_ignore_ascii_case(name))
        && let Some(ring) = loop_polygon_on_board(board, lm, &area.boundary)
    {
        let mm: Vec<[f64; 2]> = ring.iter().map(|p| p.to_mm_f64()).collect();
        return Some(polygon_bbox_center(&mm));
    }
    if name.eq_ignore_ascii_case("source")
        && let Some(src) = rail.source_instance
    {
        return instance_board_pos(project, src);
    }
    None
}

fn instance_board_pos(project: &Project, instance: Id) -> Option<[f64; 2]> {
    if let Some(p) = project.placement_of(instance) {
        return Some(p.position_mm());
    }
    project
        .floorplan
        .rough_positions
        .iter()
        .find(|r| r.instance == instance)
        .map(|r| r.position.to_mm_f64())
}

// ---------------------------------------------------------------------------
// Rough positions (Decision 33: only unplaced parts)
// ---------------------------------------------------------------------------

fn paint_rough_positions(
    project: &Project,
    ctx: &FloorplanPaintCtx<'_>,
    layer: CopperLayer,
    t: &Tokens,
    dark: bool,
) {
    let Some(side) = outer_side(layer) else {
        return;
    };
    let ink = if dark {
        Color32::from_rgb(224, 228, 236)
    } else {
        Color32::from_rgb(38, 42, 50)
    };
    let base_fill_opaque = if dark {
        Color32::from_rgb(45, 50, 62)
    } else {
        Color32::from_rgb(250, 251, 252)
    };
    let base_fill = with_alpha(base_fill_opaque, if dark { 135 } else { 150 });

    for rp in &project.floorplan.rough_positions {
        if rp.side != side {
            continue;
        }
        // Decision 33: a placed part is shown where it is, never as a rough outline.
        if project.placement_of(rp.instance).is_some() {
            continue;
        }
        let is_removed = ctx
            .proposal_preview
            .is_some_and(|p| p.removed.contains(&rp.instance));
        let is_added = ctx
            .proposal_preview
            .is_some_and(|p| p.added.contains(&rp.instance));
        let hot = ctx.selected == Some(rp.instance) || ctx.hovered == Some(rp.instance);

        let corners_mm = rough_part_corners_mm(project, rp);
        let designator = project
            .instance(rp.instance)
            .map_or_else(|| format!("#{}", rp.instance), |i| i.designator.clone());

        let (fill, stroke_col, stroke_w) = if is_removed {
            (with_alpha(base_fill_opaque, 50), t.form_dim, 1.1)
        } else if is_added || hot {
            (with_alpha(t.form_primary, 75), t.form_primary, 2.0)
        } else {
            (base_fill, ink, 1.3)
        };

        paint_rough_part_box(
            ctx,
            &corners_mm,
            &designator,
            fill,
            Stroke::new(stroke_w, stroke_col),
            ink,
            t,
        );
    }
}

fn paint_rough_part_box(
    ctx: &FloorplanPaintCtx<'_>,
    corners_mm: &[[f64; 2]; 4],
    designator: &str,
    fill: Color32,
    stroke: Stroke,
    ink: Color32,
    t: &Tokens,
) {
    let screen: Vec<Pos2> = corners_mm
        .iter()
        .filter_map(|&p| ctx.to_screen(p))
        .collect();
    if screen.len() < 4 {
        return;
    }
    ctx.painter
        .add(Shape::convex_polygon(screen.clone(), fill, Stroke::NONE));

    let mut closed = screen.clone();
    closed.push(screen[0]);
    ctx.painter
        .extend(Shape::dashed_line(&closed, stroke, 5.0, 3.0));

    let center = pos2(
        screen.iter().map(|p| p.x).sum::<f32>() * 0.25,
        screen.iter().map(|p| p.y).sum::<f32>() * 0.25,
    );
    let bbox = Rect::from_points(&screen);
    if bbox.width() >= 14.0 && bbox.height() >= 10.0 {
        ctx.painter.text(
            center,
            Align2::CENTER_CENTER,
            designator,
            type_face::semibold((t.font_small).min(bbox.height() * 0.7).max(9.0)),
            ink,
        );
    }
}

fn rough_part_corners_mm(project: &Project, rp: &RoughPosition) -> [[f64; 2]; 4] {
    let rotation_deg = f64::from(rp.rotation_mdeg.millidegrees()) / 1000.0;
    part_box_corners_mm(project, rp.instance, rp.position.to_mm_f64(), rotation_deg)
}

fn part_box_corners_mm(
    project: &Project,
    instance: Id,
    center_mm: [f64; 2],
    rotation_deg: f64,
) -> [[f64; 2]; 4] {
    let (min, max) = instance_local_bounds_mm(project, instance);
    let local = [
        [min[0], min[1]],
        [max[0], min[1]],
        [max[0], max[1]],
        [min[0], max[1]],
    ];
    let (sin, cos) = rotation_deg.to_radians().sin_cos();
    local.map(|[lx, ly]| {
        [
            center_mm[0] + lx * cos - ly * sin,
            center_mm[1] + lx * sin + ly * cos,
        ]
    })
}

fn instance_local_bounds_mm(project: &Project, instance: Id) -> ([f64; 2], [f64; 2]) {
    if let Some(inst) = project.instance(instance)
        && let Some(choice) = inst.physical
        && let Some(comp) = project.library.component(inst.component)
        && let Ok(phys) = instances::resolve_physical(&project.library, &comp.definition, choice)
    {
        let mut min = [f64::INFINITY; 2];
        let mut max = [f64::NEG_INFINITY; 2];
        for pad in &phys.footprint.definition.pads {
            let b = pad.bounds();
            min[0] = min[0].min(b.min[0]);
            min[1] = min[1].min(b.min[1]);
            max[0] = max[0].max(b.max[0]);
            max[1] = max[1].max(b.max[1]);
        }
        let w = max[0] - min[0];
        let h = max[1] - min[1];
        if w > 0.05 && h > 0.05 && w.is_finite() && h.is_finite() {
            return (min, max);
        }
    }
    (
        [-DEFAULT_ROUGH_HALF_MM[0], -DEFAULT_ROUGH_HALF_MM[1]],
        [DEFAULT_ROUGH_HALF_MM[0], DEFAULT_ROUGH_HALF_MM[1]],
    )
}

fn outer_side(layer: CopperLayer) -> Option<Layer> {
    match layer {
        CopperLayer::Top => Some(Layer::Top),
        CopperLayer::Bottom => Some(Layer::Bottom),
        CopperLayer::Inner(_) => None,
    }
}

// ---------------------------------------------------------------------------
// Proposal diff moves & interactive drag previews
// ---------------------------------------------------------------------------

fn paint_proposal_moves(
    project: &Project,
    ctx: &FloorplanPaintCtx<'_>,
    layer: CopperLayer,
    preview: &ProposalPreview,
    t: &Tokens,
) {
    let accent = t.form_primary;
    let ghost_stroke = Stroke::new(1.3, t.form_dim.gamma_multiply(0.85));
    let add_fill = Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 75);

    // Moved parts: dashed ghost at old -> accent box at new + arrow.
    if let Some(side) = outer_side(layer) {
        for mp in &preview.moved_parts {
            if mp.side != side {
                continue;
            }
            let old_corners = part_box_corners_mm(project, mp.instance, mp.from_mm, 0.0);
            let new_corners =
                part_box_corners_mm(project, mp.instance, mp.to_mm, mp.new_rotation_deg);

            // Old ghost outline.
            let old_s: Vec<Pos2> = old_corners
                .iter()
                .filter_map(|&p| ctx.to_screen(p))
                .collect();
            if old_s.len() == 4 {
                let mut closed = old_s;
                closed.push(closed[0]);
                ctx.painter
                    .extend(Shape::dashed_line(&closed, ghost_stroke, 4.0, 4.0));
            }

            // New target box in preview-add accent style.
            paint_rough_part_box(
                ctx,
                &new_corners,
                &mp.designator,
                add_fill,
                Stroke::new(2.0, accent),
                accent,
                t,
            );

            // Arrow old -> new.
            if let (Some(from_s), Some(to_s)) = (ctx.to_screen(mp.from_mm), ctx.to_screen(mp.to_mm))
                && from_s.distance(to_s) > 2.0
            {
                ctx.painter.extend(Shape::dashed_line(
                    &[from_s, to_s],
                    Stroke::new(1.8, accent),
                    5.0,
                    3.0,
                ));
                paint_arrowhead(ctx.painter, to_s, from_s, accent, 9.0, 4.2);
            }
        }
    }

    // Moved / reshaped edges: old dashed ghost + new accent + arrow between midpoints.
    for me in &preview.moved_edges {
        if me.layer != layer {
            continue;
        }
        let old_s: Vec<Pos2> = me
            .old_polyline_mm
            .iter()
            .filter_map(|&p| ctx.to_screen(p))
            .collect();
        let new_s: Vec<Pos2> = me
            .new_polyline_mm
            .iter()
            .filter_map(|&p| ctx.to_screen(p))
            .collect();
        if old_s.len() >= 2 {
            ctx.painter
                .extend(Shape::dashed_line(&old_s, ghost_stroke, 4.0, 4.0));
        }
        if new_s.len() >= 2 {
            ctx.painter
                .add(Shape::line(new_s.clone(), Stroke::new(2.4, accent)));
        }
        if old_s.len() >= 2 && new_s.len() >= 2 {
            let a = polyline_screen_midpoint(&old_s);
            let b = polyline_screen_midpoint(&new_s);
            if a.distance(b) > 2.0 {
                ctx.painter.line_segment([a, b], Stroke::new(1.6, accent));
                paint_arrowhead(ctx.painter, b, a, accent, 8.0, 3.8);
            }
        }
    }

    // Moved / reshaped corridors: old dashed ghost + new accent ribbon + arrow.
    for mc in &preview.moved_corridors {
        if mc.layer != layer {
            continue;
        }
        let old_s: Vec<Pos2> = mc
            .old_spine_mm
            .iter()
            .filter_map(|&p| ctx.to_screen(p))
            .collect();
        let new_s: Vec<Pos2> = mc
            .new_spine_mm
            .iter()
            .filter_map(|&p| ctx.to_screen(p))
            .collect();
        if old_s.len() >= 2 {
            ctx.painter
                .extend(Shape::dashed_line(&old_s, ghost_stroke, 4.0, 4.0));
        }
        if mc.new_spine_mm.len() >= 2 {
            paint_ribbon_strip(ctx, &mc.new_spine_mm, mc.width_mm.max(0.2), add_fill);
        }
        if new_s.len() >= 2 {
            ctx.painter
                .add(Shape::line(new_s.clone(), Stroke::new(2.2, accent)));
        }
        if old_s.len() >= 2 && new_s.len() >= 2 {
            let a = polyline_screen_midpoint(&old_s);
            let b = polyline_screen_midpoint(&new_s);
            if a.distance(b) > 2.0 {
                ctx.painter.line_segment([a, b], Stroke::new(1.6, accent));
                paint_arrowhead(ctx.painter, b, a, accent, 8.0, 3.8);
            }
        }
    }
}

fn paint_drag_preview(
    project: &Project,
    ctx: &FloorplanPaintCtx<'_>,
    board: &SolvedBoard,
    layer: CopperLayer,
    drag: &DragPreview,
    t: &Tokens,
) {
    match drag {
        DragPreview::Corner {
            layer: dl,
            corner,
            to_mm,
            blocked,
        } if *dl == layer => {
            let color = if *blocked {
                t.form_error
            } else {
                t.form_primary
            };
            if let Some(lm) = project.floorplan.layer(layer) {
                for e in &lm.edges {
                    if (e.start == *corner || e.end == *corner)
                        && let Some(pts) = edge_polyline_on_board(board, lm, e)
                    {
                        let mut mm: Vec<[f64; 2]> = pts.iter().map(|p| p.to_mm_f64()).collect();
                        if e.start == *corner
                            && let Some(f) = mm.first_mut()
                        {
                            *f = *to_mm;
                        }
                        if e.end == *corner
                            && let Some(l) = mm.last_mut()
                        {
                            *l = *to_mm;
                        }
                        let screen: Vec<Pos2> =
                            mm.iter().filter_map(|&p| ctx.to_screen(p)).collect();
                        if screen.len() >= 2 {
                            ctx.painter.extend(Shape::dashed_line(
                                &screen,
                                Stroke::new(2.2, color),
                                6.0,
                                3.0,
                            ));
                        }
                    }
                }
            }
            if let Some(sp) = ctx.to_screen(*to_mm) {
                ctx.painter.circle_filled(sp, 5.5, color);
                ctx.painter
                    .circle_stroke(sp, 5.5, Stroke::new(1.5, t.panel));
            }
        }
        DragPreview::Edge {
            layer: dl,
            edge,
            bends_mm,
            blocked,
        } if *dl == layer => {
            let color = if *blocked {
                t.form_error
            } else {
                t.form_primary
            };
            if let Some(lm) = project.floorplan.layer(layer)
                && let Some(e) = lm.edge(*edge)
                && let (Some(s), Some(t_end)) = (
                    lm.corner(e.start)
                        .and_then(|c| resolve_corner_on_board(board, &c.position)),
                    lm.corner(e.end)
                        .and_then(|c| resolve_corner_on_board(board, &c.position)),
                )
            {
                let mut mm = Vec::with_capacity(bends_mm.len() + 2);
                mm.push(s.to_mm_f64());
                mm.extend_from_slice(bends_mm);
                mm.push(t_end.to_mm_f64());
                let screen: Vec<Pos2> = mm.iter().filter_map(|&p| ctx.to_screen(p)).collect();
                if screen.len() >= 2 {
                    ctx.painter.extend(Shape::dashed_line(
                        &screen,
                        Stroke::new(2.4, color),
                        6.0,
                        3.0,
                    ));
                }
            }
        }
        DragPreview::Corridor {
            layer: dl,
            spine_mm,
            width_mm,
            ..
        } if *dl == layer => {
            let fill = Color32::from_rgba_unmultiplied(
                t.form_primary.r(),
                t.form_primary.g(),
                t.form_primary.b(),
                75,
            );
            paint_ribbon_strip(ctx, spine_mm, width_mm.max(0.2), fill);
            let screen: Vec<Pos2> = spine_mm.iter().filter_map(|&p| ctx.to_screen(p)).collect();
            if screen.len() >= 2 {
                ctx.painter.extend(Shape::dashed_line(
                    &screen,
                    Stroke::new(2.2, t.form_primary),
                    6.0,
                    3.0,
                ));
            }
        }
        DragPreview::RoughPart {
            instance,
            side,
            to_mm,
            rotation_deg,
        } if outer_side(layer) == Some(*side) => {
            let corners = part_box_corners_mm(project, *instance, *to_mm, *rotation_deg);
            let designator = project
                .instance(*instance)
                .map_or_else(|| format!("#{instance}"), |i| i.designator.clone());
            let fill = Color32::from_rgba_unmultiplied(
                t.form_primary.r(),
                t.form_primary.g(),
                t.form_primary.b(),
                80,
            );
            paint_rough_part_box(
                ctx,
                &corners,
                &designator,
                fill,
                Stroke::new(2.0, t.form_primary),
                t.form_primary,
                t,
            );
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Complex-polygon layout blocks in Floorplan 2D & 3D Peel
// ---------------------------------------------------------------------------

/// Dash-dot pattern for layout block borders (matches `blocks.rs`).
const BLOCK_DASHES: [f32; 2] = [8.0, 2.0];
const BLOCK_GAPS: [f32; 2] = [3.0, 3.0];

/// Primary outer copper layer on which `block` sits in 3D Peel view:
/// `Bottom` when all placed members are on the bottom side, else `Top`.
fn block_surface_layer(project: &Project, block: &Block) -> CopperLayer {
    let mut saw_top = false;
    let mut saw_bottom = false;
    for &m in &block.members {
        if let Some(pl) = project.placement_of(m) {
            match pl.layer {
                Layer::Top => saw_top = true,
                Layer::Bottom => saw_bottom = true,
            }
        }
    }
    if saw_bottom && !saw_top {
        CopperLayer::Bottom
    } else {
        CopperLayer::Top
    }
}

fn should_paint_block_on_layer(
    project: &Project,
    block: &Block,
    layer: CopperLayer,
    ctx: &FloorplanPaintCtx<'_>,
) -> bool {
    !ctx.peel_hatch || block_surface_layer(project, block) == layer
}

/// Resolve a block's live polygon ring (mm), applying any active drag or
/// outline-vertex edit preview. Returns `(ring_mm, blocked)`.
fn live_block_ring_mm(
    block: &Block,
    base_ring: &[[f64; 2]],
    ctx: &FloorplanPaintCtx<'_>,
) -> (Vec<[f64; 2]>, bool) {
    if let Some(drag) = ctx.drag_preview {
        match drag {
            DragPreview::BlockMove { block: id, by_mm } if *id == block.id => {
                let shifted = base_ring
                    .iter()
                    .map(|p| [p[0] + by_mm[0], p[1] + by_mm[1]])
                    .collect();
                return (shifted, false);
            }
            DragPreview::BlockOutline {
                block: id,
                outline_mm,
                blocked,
            } if *id == block.id => {
                return (outline_mm.clone(), *blocked);
            }
            _ => {}
        }
    }
    (base_ring.to_vec(), false)
}

fn block_parts_label(count: usize) -> String {
    match count {
        1 => "1 part".to_owned(),
        n => format!("{n} parts"),
    }
}

/// Pass 1 (Underlay): paint subtle translucent complex-polygon fills for every
/// layout block UNDER placed parts using ear-clip triangulation so L-shapes,
/// notches, and concave outlines fill cleanly in both 2D and 3D Peel.
fn paint_blocks_underlay(
    project: &Project,
    layer: CopperLayer,
    ctx: &FloorplanPaintCtx<'_>,
    t: &Tokens,
) {
    let borders = layout_blocks::borders(project);
    for (id, base_ring) in borders {
        let Some(block) = project.block(id) else {
            continue;
        };
        if !should_paint_block_on_layer(project, block, layer, ctx) {
            continue;
        }
        let (ring_mm, blocked) = live_block_ring_mm(block, &base_ring, ctx);
        if ring_mm.len() < 3 {
            continue;
        }
        let selected = ctx.selected_block == Some(id) || ctx.selected == Some(id);
        let hovered = ctx.hovered == Some(id);
        let base_color = if blocked {
            t.form_error
        } else if selected {
            t.body_selected
        } else {
            t.form_primary
        };
        let alpha = if ctx.peel_hatch {
            if selected { 52 } else { 34 }
        } else if selected {
            40
        } else if hovered {
            32
        } else {
            24
        };
        let fill = with_alpha(base_color, alpha);
        paint_polygon_mesh(ctx, &ring_mm, &[], fill);
    }
}

/// Pass 2 (Overlay): paint crisp dash-dot borders for every layout block
/// (supporting complex concave polygons) plus interactive vertex & edge-midpoint
/// handles when outline-edit mode is active for that block.
fn paint_blocks_overlay(
    project: &Project,
    layer: CopperLayer,
    ctx: &FloorplanPaintCtx<'_>,
    t: &Tokens,
) {
    let borders = layout_blocks::borders(project);
    for (id, base_ring) in borders {
        let Some(block) = project.block(id) else {
            continue;
        };
        if !should_paint_block_on_layer(project, block, layer, ctx) {
            continue;
        }
        let (ring_mm, blocked) = live_block_ring_mm(block, &base_ring, ctx);
        if ring_mm.len() < 3 {
            continue;
        }
        let screen: Vec<Pos2> = ring_mm.iter().filter_map(|&p| ctx.to_screen(p)).collect();
        let Some(first) = screen.first().copied() else {
            continue;
        };
        let selected = ctx.selected_block == Some(id) || ctx.selected == Some(id);
        let hovered = ctx.hovered == Some(id);
        let editing = ctx.editing_block_outline == Some(id);
        let color = if blocked {
            t.form_error
        } else if selected || editing {
            t.body_selected
        } else if hovered {
            t.form_primary
        } else {
            t.text
        };
        let stroke_w = if selected || editing {
            2.2
        } else if hovered {
            1.9
        } else {
            1.65
        };
        let mut closed = screen.clone();
        closed.push(first);
        ctx.painter.extend(Shape::dashed_line_with_offset(
            &closed,
            Stroke::new(stroke_w, color),
            &BLOCK_DASHES,
            &BLOCK_GAPS,
            0.0,
        ));

        if editing && ctx.show_handles {
            paint_block_edit_handles(ctx.painter, &screen, color, t);
        }
    }
}

/// Paint draggable corner vertex handles and edge-midpoint insert handles for
/// a block whose complex `outline` is being edited.
pub(super) fn paint_block_edit_handles(
    painter: &egui::Painter,
    screen: &[Pos2],
    accent: Color32,
    t: &Tokens,
) {
    let n = screen.len();
    if n < 3 {
        return;
    }
    // Edge midpoints (small diamonds to drag and insert a new vertex).
    for i in 0..n {
        let a = screen[i];
        let b = screen[(i + 1) % n];
        if a.distance(b) < 20.0 {
            continue;
        }
        let mid = pos2((a.x + b.x) * 0.5, (a.y + b.y) * 0.5);
        let r = 3.5_f32;
        let diamond = vec![
            pos2(mid.x, mid.y - r),
            pos2(mid.x + r, mid.y),
            pos2(mid.x, mid.y + r),
            pos2(mid.x - r, mid.y),
        ];
        painter.add(Shape::convex_polygon(
            diamond,
            t.panel,
            Stroke::new(1.2, accent),
        ));
    }
    // Vertices (crisp square handles).
    let half = vec2(4.0, 4.0);
    for &p in screen {
        let rect = Rect::from_center_size(p, half * 2.0);
        painter.rect_filled(rect, 1.5, t.panel);
        painter.rect_stroke(
            rect,
            1.5,
            Stroke::new(1.6, accent),
            egui::StrokeKind::Outside,
        );
    }
}

/// Pass 2b (Labels): paint clamped, collision-avoided pill labels
/// `{block.name} · {N} parts` + `"Blueprint"` badge when a blueprint resolves.
fn paint_blocks_labels(
    project: &Project,
    layer: CopperLayer,
    ctx: &FloorplanPaintCtx<'_>,
    bounds: Rect,
    placed_rects: &mut Vec<Rect>,
    t: &Tokens,
    dark: bool,
) {
    let borders = layout_blocks::borders(project);
    for (id, base_ring) in borders {
        let Some(block) = project.block(id) else {
            continue;
        };
        if !should_paint_block_on_layer(project, block, layer, ctx) {
            continue;
        }
        let (ring_mm, blocked) = live_block_ring_mm(block, &base_ring, ctx);
        if ring_mm.len() < 3 {
            continue;
        }
        let screen: Vec<Pos2> = ring_mm.iter().filter_map(|&p| ctx.to_screen(p)).collect();
        if screen.len() < 3 {
            continue;
        }
        let bbox = Rect::from_points(&screen);
        if !bbox.intersects(bounds) {
            continue;
        }

        let selected = ctx.selected_block == Some(id) || ctx.selected == Some(id);
        let accent = if blocked {
            t.form_error
        } else if selected {
            t.body_selected
        } else {
            t.form_primary
        };
        let has_blueprint = layout_blocks::resolve_world_blueprint(project, block).is_some();

        let title = format!(
            "{} · {}",
            block.name,
            block_parts_label(block.members.len())
        );
        let font = type_face::semibold(t.font_small);
        let ink = if selected { t.body_selected } else { t.text };
        let title_galley = ctx.painter.layout_no_wrap(title, font, ink);

        let bp_galley = has_blueprint.then(|| {
            ctx.painter.layout_no_wrap(
                "Blueprint".to_owned(),
                type_face::semibold((t.font_small - 1.5).max(8.5)),
                accent,
            )
        });

        let lock_w = if block.locked {
            hold_mark::GLYPH + 4.0
        } else {
            0.0
        };
        let bp_w = bp_galley.as_ref().map_or(0.0, |g| g.size().x + 12.0);
        let pad = vec2(6.0, 3.0);
        let content_w = lock_w + title_galley.size().x + bp_w;
        let content_h = title_galley.size().y;

        // Place pill just below the block's top-center (or center if tall) and clamp into viewport.
        let desired_center = pos2(
            bbox.center().x,
            (bbox.bottom() + content_h * 0.5 + pad.y + 3.0).min(bounds.bottom() - 16.0),
        );
        let desired =
            Rect::from_center_size(desired_center, vec2(content_w, content_h) + pad * 2.0);
        let pill =
            place_label_non_overlapping(desired, bounds, LABEL_VIEWPORT_MARGIN_PX, placed_rects)
                .unwrap_or_else(|| clamp_label_rect(desired, bounds, LABEL_VIEWPORT_MARGIN_PX));

        let backing = if dark {
            Color32::from_rgba_unmultiplied(20, 24, 32, 220)
        } else {
            Color32::from_rgba_unmultiplied(252, 253, 255, 228)
        };
        ctx.painter.rect_filled(pill, t.radius_sm, backing);
        ctx.painter.rect_stroke(
            pill,
            t.radius_sm,
            Stroke::new(if selected { 1.4 } else { 1.0 }, with_alpha(accent, 210)),
            egui::StrokeKind::Inside,
        );

        let mut x = pill.left() + pad.x;
        let y = pill.top() + pad.y;
        if block.locked {
            let glyph = pos2(x + hold_mark::GLYPH * 0.5, y + content_h * 0.5);
            hold_mark::paint_glyph(ctx.painter, glyph, hold_mark::GLYPH, Hold::Locked);
            x += lock_w;
        }
        ctx.painter.galley(pos2(x, y), title_galley, ink);
        x += content_w - lock_w - bp_w;

        if let Some(bg) = bp_galley {
            let chip_size = vec2(bg.size().x + 6.0, bg.size().y + 1.0);
            let chip_y = y + (content_h - chip_size.y) * 0.5;
            let chip_rect = Rect::from_min_size(pos2(x + 6.0, chip_y), chip_size);
            ctx.painter
                .rect_filled(chip_rect, 3.0, with_alpha(accent, 38));
            ctx.painter
                .galley(chip_rect.min + vec2(3.0, 0.5), bg, accent);
        }
    }
}

// ---------------------------------------------------------------------------
// Pure hit-testing helpers (work identically in 2D and 3D peeling view)
// ---------------------------------------------------------------------------

/// Hit-test corners on `layer` within `radius_px` screen points of `pointer`,
/// returning the nearest corner ID.
pub fn hit_test_corner(
    project: &Project,
    layer: CopperLayer,
    surface: &dyn Surface,
    z_mm: f64,
    pointer: Pos2,
    radius_px: f32,
) -> Option<Id> {
    let lm = project.floorplan.layer(layer)?;
    let board = project.board();
    let mut best: Option<(f32, Id)> = None;
    for corner in &lm.corners {
        let Some(pt) = resolve_corner_on_board(&board, &corner.position) else {
            continue;
        };
        let mm = pt.to_mm_f64();
        let Some(sp) = surface.to_screen([mm[0], mm[1], z_mm]) else {
            continue;
        };
        let dist = sp.distance(pointer);
        if dist <= radius_px && best.is_none_or(|(bd, _)| dist < bd) {
            best = Some((dist, corner.id));
        }
    }
    best.map(|(_, id)| id)
}

/// Hit-test shared edges on `layer` within `threshold_px` screen points of `pointer`.
pub fn hit_test_edge(
    project: &Project,
    layer: CopperLayer,
    surface: &dyn Surface,
    z_mm: f64,
    pointer: Pos2,
    threshold_px: f32,
) -> Option<Id> {
    let lm = project.floorplan.layer(layer)?;
    let board = project.board();
    let mut best: Option<(f32, Id)> = None;
    for edge in &lm.edges {
        let Some(pts) = edge_polyline_on_board(&board, lm, edge) else {
            continue;
        };
        let screen: Vec<Pos2> = pts
            .iter()
            .filter_map(|p| {
                let mm = p.to_mm_f64();
                surface.to_screen([mm[0], mm[1], z_mm])
            })
            .collect();
        let dist = point_to_polyline_dist_px(pointer, &screen);
        if dist <= threshold_px && best.is_none_or(|(bd, _)| dist < bd) {
            best = Some((dist, edge.id));
        }
    }
    best.map(|(_, id)| id)
}

/// Hit-test corridors on `layer`, matching within half their projected ribbon
/// width plus `extra_px`.
pub fn hit_test_corridor(
    project: &Project,
    layer: CopperLayer,
    surface: &dyn Surface,
    z_mm: f64,
    pointer: Pos2,
    extra_px: f32,
) -> Option<Id> {
    let lm = project.floorplan.layer(layer)?;
    let mut best: Option<(f32, Id)> = None;
    for corridor in &lm.corridors {
        if corridor.spine.len() < 2 {
            continue;
        }
        let mm_pts: Vec<[f64; 2]> = corridor.spine.iter().map(|p| p.to_mm_f64()).collect();
        let screen: Vec<Pos2> = mm_pts
            .iter()
            .filter_map(|p| surface.to_screen([p[0], p[1], z_mm]))
            .collect();
        let dist = point_to_polyline_dist_px(pointer, &screen);
        let mid_mm = mm_pts[mm_pts.len() / 2];
        let half_w_px =
            (corridor.width_nm.to_mm_f64() as f32 * 0.5) * px_per_mm_on(surface, mid_mm, z_mm);
        let reach = half_w_px.max(3.0) + extra_px;
        if dist <= reach && best.is_none_or(|(bd, _)| dist < bd) {
            best = Some((dist, corridor.id));
        }
    }
    best.map(|(_, id)| id)
}

/// Hit-test floorplan areas on `layer` in screen space (inside outer ring,
/// outside holes).
pub fn hit_test_area(
    project: &Project,
    layer: CopperLayer,
    surface: &dyn Surface,
    z_mm: f64,
    pointer: Pos2,
) -> Option<Id> {
    let lm = project.floorplan.layer(layer)?;
    let board = project.board();
    for area in &lm.areas {
        let Some(outer_nm) = loop_polygon_on_board(&board, lm, &area.boundary) else {
            continue;
        };
        let outer_s: Vec<Pos2> = outer_nm
            .iter()
            .filter_map(|p| {
                let mm = p.to_mm_f64();
                surface.to_screen([mm[0], mm[1], z_mm])
            })
            .collect();
        if outer_s.len() < 3 || !point_in_polygon_px(&outer_s, pointer) {
            continue;
        }
        let in_hole = area.holes.iter().any(|h| {
            loop_polygon_on_board(&board, lm, h).is_some_and(|ring| {
                let hs: Vec<Pos2> = ring
                    .iter()
                    .filter_map(|p| {
                        let mm = p.to_mm_f64();
                        surface.to_screen([mm[0], mm[1], z_mm])
                    })
                    .collect();
                hs.len() >= 3 && point_in_polygon_px(&hs, pointer)
            })
        });
        if !in_hole {
            return Some(area.id);
        }
    }
    None
}

/// Hit-test unplaced rough parts on an outer layer (Decision 33: placed parts
/// are ignored here).
pub fn hit_test_rough_part(
    project: &Project,
    layer: CopperLayer,
    surface: &dyn Surface,
    z_mm: f64,
    pointer: Pos2,
) -> Option<Id> {
    let side = outer_side(layer)?;
    for rp in &project.floorplan.rough_positions {
        if rp.side != side || project.placement_of(rp.instance).is_some() {
            continue;
        }
        let corners_mm = rough_part_corners_mm(project, rp);
        let screen: Vec<Pos2> = corners_mm
            .iter()
            .filter_map(|p| surface.to_screen([p[0], p[1], z_mm]))
            .collect();
        if screen.len() == 4 && point_in_polygon_px(&screen, pointer) {
            return Some(rp.instance);
        }
    }
    None
}

/// Hit-test a layout block (its complex `outline` or derived border hull) on
/// `surface` in screen space — hits either the dashed border (within
/// `edge_tol_px`) or the interior of the polygon.
pub fn hit_test_block(
    project: &Project,
    surface: &dyn Surface,
    z_mm: f64,
    pointer: Pos2,
    edge_tol_px: f32,
) -> Option<Id> {
    if project.blocks.is_empty() {
        return None;
    }
    let borders = layout_blocks::borders(project);
    for (id, ring_mm) in borders.into_iter().rev() {
        let screen: Vec<Pos2> = ring_mm
            .iter()
            .filter_map(|p| surface.to_screen([p[0], p[1], z_mm]))
            .collect();
        if screen.len() < 3 {
            continue;
        }
        if point_in_polygon_px(&screen, pointer) {
            return Some(id);
        }
        for i in 0..screen.len() {
            let a = screen[i];
            let b = screen[(i + 1) % screen.len()];
            if point_to_polyline_dist_px(pointer, &[a, b]) <= edge_tol_px {
                return Some(id);
            }
        }
    }
    None
}

/// Composite hit-test in interaction priority order:
/// corner → rough part → edge → corridor → block → area.
pub fn hit_test_floorplan(
    project: &Project,
    layer: CopperLayer,
    surface: &dyn Surface,
    z_mm: f64,
    pointer: Pos2,
) -> Option<FloorplanHit> {
    if let Some(id) = hit_test_corner(project, layer, surface, z_mm, pointer, 7.0) {
        return Some(FloorplanHit::Corner { layer, id });
    }
    if let Some(instance) = hit_test_rough_part(project, layer, surface, z_mm, pointer) {
        return Some(FloorplanHit::RoughPart { instance });
    }
    if let Some(id) = hit_test_edge(project, layer, surface, z_mm, pointer, 6.0) {
        return Some(FloorplanHit::Edge { layer, id });
    }
    if let Some(id) = hit_test_corridor(project, layer, surface, z_mm, pointer, 4.0) {
        return Some(FloorplanHit::Corridor { layer, id });
    }
    if let Some(id) = hit_test_block(project, surface, z_mm, pointer, 6.0) {
        return Some(FloorplanHit::Block { id });
    }
    if let Some(id) = hit_test_area(project, layer, surface, z_mm, pointer) {
        return Some(FloorplanHit::Area { layer, id });
    }
    None
}

// ---------------------------------------------------------------------------
// Geometry helpers: ear-clipping triangulation, ribbon offset, clipping hatch
// ---------------------------------------------------------------------------

/// Triangulate a simple 2D polygon (convex or concave, CW or CCW) via
/// ear-clipping, returning vertex-index triples into `ring`.
pub fn ear_clip_triangulate(ring: &[[f64; 2]]) -> Vec<[usize; 3]> {
    let n = ring.len();
    if n < 3 {
        return Vec::new();
    }
    if n == 3 {
        return vec![[0, 1, 2]];
    }

    let area2 = signed_area2_f64(ring);
    if area2.abs() < 1e-12 {
        return Vec::new();
    }

    // Maintain a CCW index cycle so ears are always strictly convex left turns.
    let mut indices: Vec<usize> = if area2 > 0.0 {
        (0..n).collect()
    } else {
        (0..n).rev().collect()
    };

    let mut tris = Vec::with_capacity(n - 2);
    let mut guard = 0usize;
    let max_iters = n * n + 16;

    while indices.len() > 3 && guard < max_iters {
        guard += 1;
        let m = indices.len();
        let mut clipped = false;

        for i in 0..m {
            let prev = indices[(i + m - 1) % m];
            let curr = indices[i];
            let next = indices[(i + 1) % m];
            let a = ring[prev];
            let b = ring[curr];
            let c = ring[next];

            // Must be a strictly convex vertex in CCW order.
            if cross2(a, b, c) <= 1e-12 {
                continue;
            }

            // No other remaining polygon vertex may lie inside or on triangle (a, b, c).
            let contains_other = indices
                .iter()
                .copied()
                .any(|k| k != prev && k != curr && k != next && point_in_tri_ccw(ring[k], a, b, c));
            if contains_other {
                continue;
            }

            tris.push([prev, curr, next]);
            indices.remove(i);
            clipped = true;
            break;
        }

        if !clipped {
            // Remove a collinear vertex (cross ≈ 0) if present, else stop safely.
            if let Some(pos) = (0..m).find(|&i| {
                let prev = indices[(i + m - 1) % m];
                let curr = indices[i];
                let next = indices[(i + 1) % m];
                cross2(ring[prev], ring[curr], ring[next]).abs() <= 1e-9
            }) {
                indices.remove(pos);
            } else {
                break;
            }
        }
    }

    if indices.len() == 3 {
        tris.push([indices[0], indices[1], indices[2]]);
    }

    tris
}

fn signed_area2_f64(ring: &[[f64; 2]]) -> f64 {
    let n = ring.len();
    let mut sum = 0.0;
    for i in 0..n {
        let a = ring[i];
        let b = ring[(i + 1) % n];
        sum += a[0] * b[1] - b[0] * a[1];
    }
    sum
}

fn cross2(a: [f64; 2], b: [f64; 2], c: [f64; 2]) -> f64 {
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

fn point_in_tri_ccw(p: [f64; 2], a: [f64; 2], b: [f64; 2], c: [f64; 2]) -> bool {
    const EPS: f64 = -1e-11;
    cross2(a, b, p) >= EPS && cross2(b, c, p) >= EPS && cross2(c, a, p) >= EPS
}

/// Compute clipped parallel hatch segments at `angle_deg` spaced `spacing_mm`
/// apart inside `outer` and outside all `holes`.
pub fn hatch_polygon_clipped(
    outer: &[[f64; 2]],
    holes: &[Vec<[f64; 2]>],
    angle_deg: f64,
    spacing_mm: f64,
) -> Vec<[[f64; 2]; 2]> {
    if outer.len() < 3 || !(spacing_mm > 0.0 && spacing_mm.is_finite()) {
        return Vec::new();
    }
    let (s, c) = angle_deg.to_radians().sin_cos();
    let turn = |p: [f64; 2]| [p[0] * c + p[1] * s, -p[0] * s + p[1] * c];
    let back = |p: [f64; 2]| [p[0] * c - p[1] * s, p[0] * s + p[1] * c];

    let mut turned_rings: Vec<Vec<[f64; 2]>> = Vec::with_capacity(1 + holes.len());
    turned_rings.push(outer.iter().map(|&p| turn(p)).collect());
    for h in holes {
        if h.len() >= 3 {
            turned_rings.push(h.iter().map(|&p| turn(p)).collect());
        }
    }

    let (y_min, y_max) = turned_rings[0]
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), p| {
            (lo.min(p[1]), hi.max(p[1]))
        });
    if !(y_min.is_finite() && y_max.is_finite()) || y_max <= y_min {
        return Vec::new();
    }

    let span = y_max - y_min;
    let step = spacing_mm.max(span / (MAX_HATCH_LINES as f64));
    let count = ((span / step).floor() as usize).clamp(1, MAX_HATCH_LINES);

    let mut out = Vec::new();
    let mut xs = Vec::new();

    for idx in 0..count {
        let mut y = y_min + (idx as f64 + 0.5) * step;
        if y >= y_max - 1e-9 {
            break;
        }
        // Nudge off any vertex-aligned horizontal edge to avoid degenerate boundary hits.
        if turned_rings
            .iter()
            .any(|r| r.iter().any(|v| (v[1] - y).abs() < 1e-9))
        {
            y += 1e-6 * step;
        }
        xs.clear();
        for ring in &turned_rings {
            let n = ring.len();
            for i in 0..n {
                let a = ring[i];
                let b = ring[(i + 1) % n];
                if (a[1] > y) != (b[1] > y) {
                    let t = (y - a[1]) / (b[1] - a[1]);
                    xs.push(a[0] + t * (b[0] - a[0]));
                }
            }
        }
        xs.sort_by(f64::total_cmp);
        for pair in xs.chunks_exact(2) {
            if (pair[1] - pair[0]).abs() > 1e-6 {
                out.push([back([pair[0], y]), back([pair[1], y])]);
            }
        }
    }

    out
}

/// Find a visually centered point strictly inside `outer` and outside `holes`
/// by maximizing boundary clearance over a coarse grid inside the bounding box.
fn label_anchor_inside(outer: &[[f64; 2]], holes: &[Vec<[f64; 2]>]) -> Option<[f64; 2]> {
    if outer.len() < 3 {
        return None;
    }
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    for &[x, y] in outer {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    let w = max_x - min_x;
    let h = max_y - min_y;
    if !(w > 1e-6 && h > 1e-6) {
        return None;
    }

    let mut best: Option<([f64; 2], f64)> = None;
    const GRID: usize = 12;
    for ix in 1..GRID {
        for iy in 1..GRID {
            let q = [
                min_x + w * (ix as f64 / GRID as f64),
                min_y + h * (iy as f64 / GRID as f64),
            ];
            if !point_in_polygon_mm(outer, q)
                || holes.iter().any(|hole| point_in_polygon_mm(hole, q))
            {
                continue;
            }
            let mut d = dist_to_ring_mm(outer, q);
            for hole in holes {
                d = d.min(dist_to_ring_mm(hole, q));
            }
            if best.is_none_or(|(_, bd)| d > bd) {
                best = Some((q, d));
            }
        }
    }
    best.map(|(p, _)| p)
}

fn polygon_bbox_center(ring: &[[f64; 2]]) -> [f64; 2] {
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    for &[x, y] in ring {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    if min_x.is_finite() {
        [(min_x + max_x) * 0.5, (min_y + max_y) * 0.5]
    } else {
        [0.0, 0.0]
    }
}

fn point_in_polygon_mm(ring: &[[f64; 2]], p: [f64; 2]) -> bool {
    let n = ring.len();
    let mut inside = false;
    for i in 0..n {
        let a = ring[i];
        let b = ring[(i + 1) % n];
        if (a[1] > p[1]) != (b[1] > p[1]) {
            let x = a[0] + (p[1] - a[1]) / (b[1] - a[1]) * (b[0] - a[0]);
            if p[0] < x {
                inside = !inside;
            }
        }
    }
    inside
}

fn dist_to_ring_mm(ring: &[[f64; 2]], p: [f64; 2]) -> f64 {
    let n = ring.len();
    let mut best = f64::INFINITY;
    for i in 0..n {
        let a = ring[i];
        let b = ring[(i + 1) % n];
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        let len2 = dx * dx + dy * dy;
        let t = if len2 > 1e-18 {
            (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / len2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let d = (p[0] - (a[0] + t * dx)).hypot(p[1] - (a[1] + t * dy));
        best = best.min(d);
    }
    best
}

fn offset_polyline_edges(spine: &[[f64; 2]], half_w: f64) -> (Vec<[f64; 2]>, Vec<[f64; 2]>) {
    let n = spine.len();
    let mut left = Vec::with_capacity(n);
    let mut right = Vec::with_capacity(n);
    if n < 2 {
        return (left, right);
    }

    let seg_normal = |a: [f64; 2], b: [f64; 2]| -> [f64; 2] {
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        let len = dx.hypot(dy);
        if len > 1e-12 {
            [-dy / len, dx / len]
        } else {
            [0.0, 1.0]
        }
    };

    for i in 0..n {
        let normal = if i == 0 {
            seg_normal(spine[0], spine[1])
        } else if i + 1 == n {
            seg_normal(spine[n - 2], spine[n - 1])
        } else {
            let n0 = seg_normal(spine[i - 1], spine[i]);
            let n1 = seg_normal(spine[i], spine[i + 1]);
            let mx = n0[0] + n1[0];
            let my = n0[1] + n1[1];
            let mlen = mx.hypot(my);
            if mlen > 1e-6 {
                let unit = [mx / mlen, my / mlen];
                // Clamp miter factor to 1.8x so sharp bends don't spike.
                let dot = (unit[0] * n0[0] + unit[1] * n0[1]).max(0.55);
                [unit[0] / dot, unit[1] / dot]
            } else {
                n0
            }
        };
        left.push([
            spine[i][0] + normal[0] * half_w,
            spine[i][1] + normal[1] * half_w,
        ]);
        right.push([
            spine[i][0] - normal[0] * half_w,
            spine[i][1] - normal[1] * half_w,
        ]);
    }
    (left, right)
}

fn paint_ribbon_strip(
    ctx: &FloorplanPaintCtx<'_>,
    spine: &[[f64; 2]],
    width_mm: f64,
    color: Color32,
) {
    if spine.len() < 2 {
        return;
    }
    let (left, right) = offset_polyline_edges(spine, width_mm * 0.5);
    let mut mesh = Mesh::default();
    for i in 0..spine.len() - 1 {
        let (Some(l0), Some(r0), Some(l1), Some(r1)) = (
            ctx.to_screen(left[i]),
            ctx.to_screen(right[i]),
            ctx.to_screen(left[i + 1]),
            ctx.to_screen(right[i + 1]),
        ) else {
            continue;
        };
        let base = mesh.vertices.len() as u32;
        for pos in [l0, r0, r1, l1] {
            mesh.vertices.push(Vertex {
                pos,
                uv: egui::epaint::WHITE_UV,
                color,
            });
        }
        mesh.indices
            .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    if !mesh.indices.is_empty() {
        ctx.painter.add(Shape::mesh(mesh));
    }
}

fn paint_arrowhead(
    painter: &egui::Painter,
    tip: Pos2,
    back: Pos2,
    color: Color32,
    length: f32,
    half_width: f32,
) {
    let delta = tip - back;
    let len = delta.length();
    if len <= 1e-3 {
        return;
    }
    let d = delta / len;
    let n = vec2(-d.y, d.x);
    painter.add(Shape::convex_polygon(
        vec![
            tip,
            tip - d * length + n * half_width,
            tip - d * length - n * half_width,
        ],
        color,
        Stroke::NONE,
    ));
}

fn paint_pill_label_clamped(
    painter: &egui::Painter,
    center: Pos2,
    text: &str,
    accent: Color32,
    bounds: Rect,
    placed_rects: &mut Vec<Rect>,
    t: &Tokens,
) {
    let font = type_face::semibold((t.font_small - 0.5).max(9.0));
    let pad = vec2(6.0, 2.5);
    let max_text_w = (bounds.width() - LABEL_VIEWPORT_MARGIN_PX * 2.0 - pad.x * 2.0).max(48.0);
    let trimmed = truncate_to_width(painter, text, font.clone(), max_text_w);
    let galley = painter.layout_no_wrap(trimmed, font, t.form_ink);
    let desired = Rect::from_center_size(center, galley.size() + pad * 2.0);
    let Some(rect) =
        place_label_non_overlapping(desired, bounds, LABEL_VIEWPORT_MARGIN_PX, placed_rects)
    else {
        return;
    };
    painter.rect_filled(rect, rect.height() * 0.5, t.panel.gamma_multiply(0.94));
    painter.rect_stroke(
        rect,
        rect.height() * 0.5,
        Stroke::new(1.2, accent),
        egui::StrokeKind::Inside,
    );
    painter.galley(rect.min + pad, galley, t.form_ink);
}

fn polyline_screen_midpoint(pts: &[Pos2]) -> Pos2 {
    if pts.is_empty() {
        return Pos2::ZERO;
    }
    if pts.len() == 1 {
        return pts[0];
    }
    let total: f32 = pts.windows(2).map(|w| w[0].distance(w[1])).sum();
    if total <= 1e-4 {
        return pts[0];
    }
    let half = total * 0.5;
    let mut acc = 0.0_f32;
    for w in pts.windows(2) {
        let seg = w[0].distance(w[1]);
        if acc + seg >= half && seg > 1e-4 {
            let t = ((half - acc) / seg).clamp(0.0, 1.0);
            return w[0].lerp(w[1], t);
        }
        acc += seg;
    }
    pts[pts.len() / 2]
}

fn px_per_mm_on(surface: &dyn Surface, p: [f64; 2], z_mm: f64) -> f32 {
    let Some(a) = surface.to_screen([p[0], p[1], z_mm]) else {
        return 1.0;
    };
    let dx = surface
        .to_screen([p[0] + 1.0, p[1], z_mm])
        .map_or(0.0, |b| a.distance(b));
    let dy = surface
        .to_screen([p[0], p[1] + 1.0, z_mm])
        .map_or(0.0, |c| a.distance(c));
    dx.max(dy).max(1e-3)
}

fn point_to_polyline_dist_px(p: Pos2, pts: &[Pos2]) -> f32 {
    if pts.len() < 2 {
        return f32::INFINITY;
    }
    let mut best = f32::INFINITY;
    for w in pts.windows(2) {
        let a = w[0];
        let b = w[1];
        let ab = b - a;
        let len2 = ab.length_sq();
        let t = if len2 > 1e-6 {
            ((p - a).dot(ab) / len2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        best = best.min(p.distance(a + ab * t));
    }
    best
}

fn point_in_polygon_px(ring: &[Pos2], p: Pos2) -> bool {
    let n = ring.len();
    if n < 3 {
        return false;
    }
    let mut inside = false;
    for i in 0..n {
        let a = ring[i];
        let b = ring[(i + 1) % n];
        if (a.y > p.y) != (b.y > p.y) {
            let x = a.x + (p.y - a.y) / (b.y - a.y) * (b.x - a.x);
            if p.x < x {
                inside = !inside;
            }
        }
    }
    inside
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::model::floorplan::{
        AreaMembers, AreaUse, CornerPosition, CrossingPolicy, Floorplan, LayerMap, OrientedEdge,
        PlanArea, PlanCorner, PlanCorridor, PlanEdge, PlanEdgeKind, PowerBranch, PowerCarrier,
        PowerLoad, PowerRailPlan, RoughPosition,
    };
    use sparksmith_core::units::{Angle, Nm, PointNm};
    use sparksmith_core::{Placement, Shared};

    /// Simple 2D orthographic surface (10 px/mm, origin at (50, 50)).
    struct Ortho2d {
        scale: f32,
        origin: Pos2,
    }

    impl Surface for Ortho2d {
        fn to_screen(&self, p: [f64; 3]) -> Option<Pos2> {
            Some(pos2(
                self.origin.x + p[0] as f32 * self.scale,
                self.origin.y + p[1] as f32 * self.scale,
            ))
        }
    }

    /// Tilted 3D peeling projection (isometric shear + vertical Z peel).
    struct Peel3d;

    impl Surface for Peel3d {
        fn to_screen(&self, p: [f64; 3]) -> Option<Pos2> {
            let x = 200.0 + p[0] as f32 * 8.0 - p[1] as f32 * 3.5;
            let y = 120.0 + p[1] as f32 * 4.5 + p[0] as f32 * 1.5 - p[2] as f32 * 20.0;
            Some(pos2(x, y))
        }
    }

    fn pt(x: f64, y: f64) -> PointNm {
        let res = PointNm::from_mm_f64_rounded([x, y]);
        assert!(res.is_ok(), "valid point: {res:?}");
        res.unwrap_or(PointNm::new(Nm::ZERO, Nm::ZERO))
    }

    fn nm(mm: f64) -> Nm {
        let res = Nm::from_mm_f64_rounded(mm);
        assert!(res.is_ok(), "valid nm: {res:?}");
        res.unwrap_or(Nm::ZERO)
    }

    fn project_pt(surf: &dyn Surface, p: [f64; 3]) -> Pos2 {
        let opt = surf.to_screen(p);
        assert!(opt.is_some(), "expected screen projection for {p:?}");
        opt.unwrap_or(Pos2::ZERO)
    }

    fn tri_total_area(ring: &[[f64; 2]], tris: &[[usize; 3]]) -> f64 {
        tris.iter()
            .map(|&[a, b, c]| cross2(ring[a], ring[b], ring[c]).abs() * 0.5)
            .sum()
    }

    fn sample_floorplan_project() -> Project {
        let mut project = Project::default();
        // Build an L-shaped concave area on Top: (0,0)-(30,0)-(30,10)-(12,10)-(12,25)-(0,25)
        let coords = [
            (1, 0.0, 0.0),
            (2, 30.0, 0.0),
            (3, 30.0, 10.0),
            (4, 12.0, 10.0),
            (5, 12.0, 25.0),
            (6, 0.0, 25.0),
        ];
        let corners: Vec<PlanCorner> = coords
            .iter()
            .map(|&(id, x, y)| PlanCorner {
                id,
                position: CornerPosition::Free { at: pt(x, y) },
            })
            .collect();
        let edges: Vec<PlanEdge> = (0..6)
            .map(|i| PlanEdge {
                id: 10 + i as Id,
                start: (i + 1) as Id,
                end: ((i + 1) % 6 + 1) as Id,
                bends: Vec::new(),
                locked: i == 0,
                kind: PlanEdgeKind::Interior,
            })
            .collect();
        let boundary: Vec<OrientedEdge> = (0..6)
            .map(|i| OrientedEdge {
                edge: 10 + i as Id,
                reversed: false,
            })
            .collect();
        let area = PlanArea {
            id: 100,
            name: "Power stage".into(),
            boundary,
            holes: Vec::new(),
            uses: vec![AreaUse::Parts, AreaUse::Pour],
            function: Some("power".into()),
            members: AreaMembers::default(),
            pour_net: None,
            purpose: "Input converter".into(),
            rationale: None,
        };
        let corridor = PlanCorridor {
            id: 200,
            name: "USB2".into(),
            net_groups: Vec::new(),
            spine: vec![pt(5.0, 5.0), pt(20.0, 5.0), pt(25.0, 8.0)],
            width_nm: nm(2.0),
            start_order: Vec::new(),
            end_order: Vec::new(),
            reference_layer: Some(CopperLayer::Inner(1)),
            crossing: CrossingPolicy::Forbid,
            fast_lane: true,
            rationale: None,
        };

        let fp = Floorplan {
            layers: vec![LayerMap {
                layer: CopperLayer::Top,
                corners,
                edges,
                areas: vec![area],
                corridors: vec![corridor],
            }],
            power: vec![PowerRailPlan {
                net: 1,
                source_instance: Some(301),
                voltage_mv: Some(5000),
                loads: vec![
                    PowerLoad {
                        instance: 302,
                        current_ua: Some(600_000),
                        note: String::new(),
                    },
                    PowerLoad {
                        instance: 303,
                        current_ua: None,
                        note: String::new(),
                    },
                ],
                branches: vec![PowerBranch {
                    name: "main".into(),
                    from: "Power stage".into(),
                    to: "Power stage".into(),
                    current_ua: Some(600_000),
                    carrier: PowerCarrier::Track {
                        width_nm: nm(1.5),
                        layer: CopperLayer::Top,
                    },
                    via_count: None,
                    rationale: None,
                }],
                return_net: None,
                tie_instances: Vec::new(),
                rationale: None,
            }],
            intents: Vec::new(),
            rough_positions: vec![
                RoughPosition {
                    instance: 301,
                    side: Layer::Top,
                    position: pt(20.0, 20.0),
                    rotation_mdeg: Angle::ZERO,
                },
                RoughPosition {
                    instance: 302,
                    side: Layer::Top,
                    position: pt(45.0, 20.0),
                    rotation_mdeg: Angle::ZERO,
                },
            ],
            proposals: Vec::new(),
            decisions: Vec::new(),
        };
        project.floorplan = Shared::new(fp);
        project
    }

    #[test]
    fn ear_clip_triangulate_covers_convex_concave_l_and_u_shapes_exactly() {
        // Concave L-shape: 30x10 + 12x15 = 300 + 180 = 480 mm².
        let l_shape = [
            [0.0, 0.0],
            [30.0, 0.0],
            [30.0, 10.0],
            [12.0, 10.0],
            [12.0, 25.0],
            [0.0, 25.0],
        ];
        for ring in [l_shape.to_vec(), l_shape.into_iter().rev().collect()] {
            let tris = ear_clip_triangulate(&ring);
            assert_eq!(tris.len(), ring.len() - 2);
            let area = tri_total_area(&ring, &tris);
            assert!((area - 480.0).abs() < 1e-6, "L-shape area mismatch: {area}");
        }

        // Concave U-shape: 10x10 outer minus 4x6 top notch = 100 - 24 = 76 mm².
        let u_shape = [
            [0.0, 0.0],
            [10.0, 0.0],
            [10.0, 10.0],
            [7.0, 10.0],
            [7.0, 4.0],
            [3.0, 4.0],
            [3.0, 10.0],
            [0.0, 10.0],
        ];
        let tris = ear_clip_triangulate(&u_shape);
        assert_eq!(tris.len(), u_shape.len() - 2);
        let area = tri_total_area(&u_shape, &tris);
        assert!((area - 76.0).abs() < 1e-6, "U-shape area mismatch: {area}");
    }

    #[test]
    fn hatch_segments_follow_layer_angle_and_skip_holes() {
        let outer = [[0.0, 0.0], [20.0, 0.0], [20.0, 20.0], [0.0, 20.0]];
        let hole = vec![[6.0, 6.0], [14.0, 6.0], [14.0, 14.0], [6.0, 14.0]];

        for layer in [
            CopperLayer::Top,
            CopperLayer::Inner(1),
            CopperLayer::Inner(2),
            CopperLayer::Bottom,
        ] {
            let angle = hatch_angle_deg(layer);
            let segs = hatch_polygon_clipped(&outer, std::slice::from_ref(&hole), angle, 2.5);
            assert!(
                !segs.is_empty(),
                "layer {layer:?} should emit hatch segments"
            );
            let (s, c) = angle.to_radians().sin_cos();
            for [a, b] in segs {
                // Midpoint must lie inside outer and strictly outside hole.
                let mid = [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5];
                assert!(point_in_polygon_mm(&outer, mid));
                assert!(!point_in_polygon_mm(&hole, mid));
                // Segment direction must align with `angle`.
                let dx = b[0] - a[0];
                let dy = b[1] - a[1];
                let len = dx.hypot(dy);
                let cross = ((dx / len) * s - (dy / len) * c).abs();
                assert!(cross < 1e-5, "hatch segment deviated from {angle}°");
            }
        }
    }

    #[test]
    fn format_power_current_never_prints_zero_amps() {
        assert_eq!(format_power_current(None), "current unknown");
        assert_eq!(format_power_current(Some(0)), "current unknown");
        assert_eq!(format_power_current(Some(600_000)), "0.6 A");
        assert_eq!(format_power_current(Some(5_000_000)), "5 A");
        assert_eq!(format_power_current(Some(25_000)), "25 mA");
        assert_eq!(format_power_current(Some(500)), "500 µA");
    }

    #[test]
    fn rough_positions_skip_already_placed_parts_decision_33() {
        let mut project = sample_floorplan_project();
        let surf = Ortho2d {
            scale: 10.0,
            origin: Pos2::ZERO,
        };
        // Unplaced rough part 301 at (20, 20) hits.
        assert_eq!(
            hit_test_rough_part(&project, CopperLayer::Top, &surf, 0.0, pos2(200.0, 200.0)),
            Some(301)
        );

        // Once 301 is placed on the board, Decision 33 suppresses its rough outline.
        project.placements = Shared::new(vec![Placement {
            instance: 301,
            position: pt(20.0, 20.0),
            rotation_mdeg: Angle::ZERO,
            layer: Layer::Top,
            locked: false,
            fill_override: Default::default(),
            pad_fill_overrides: Vec::new(),
        }]);
        assert_eq!(
            hit_test_rough_part(&project, CopperLayer::Top, &surf, 0.0, pos2(200.0, 200.0)),
            None
        );
        // Unplaced part 302 still hits.
        assert_eq!(
            hit_test_rough_part(&project, CopperLayer::Top, &surf, 0.0, pos2(450.0, 200.0)),
            Some(302)
        );
    }

    #[test]
    fn hit_testing_works_across_2d_and_3d_surfaces_including_concave_notch() {
        let project = sample_floorplan_project();
        let ortho = Ortho2d {
            scale: 10.0,
            origin: pos2(50.0, 50.0),
        };
        let peel = Peel3d;

        for (surf, z) in [(&ortho as &dyn Surface, 0.0), (&peel as &dyn Surface, 2.0)] {
            // Corner 1 at (0, 0).
            let c1 = project_pt(surf, [0.0, 0.0, z]);
            assert_eq!(
                hit_test_corner(&project, CopperLayer::Top, surf, z, c1, 6.0),
                Some(1)
            );
            assert_eq!(
                hit_test_floorplan(&project, CopperLayer::Top, surf, z, c1),
                Some(FloorplanHit::Corner {
                    layer: CopperLayer::Top,
                    id: 1
                })
            );

            // Edge 10 midpoint at (15, 0).
            let e10 = project_pt(surf, [15.0, 0.0, z]);
            assert_eq!(
                hit_test_edge(&project, CopperLayer::Top, surf, z, e10, 6.0),
                Some(10)
            );

            // Corridor 200 midpoint at (15, 5).
            let corr = project_pt(surf, [15.0, 5.0, z]);
            assert_eq!(
                hit_test_corridor(&project, CopperLayer::Top, surf, z, corr, 4.0),
                Some(200)
            );

            // Point inside lower leg of L-shape (5, 18) hits area 100.
            let inside = project_pt(surf, [5.0, 18.0, z]);
            assert_eq!(
                hit_test_area(&project, CopperLayer::Top, surf, z, inside),
                Some(100)
            );

            // Point in concave outside notch (20, 20) does NOT hit area 100 (hits rough part 301 instead!).
            let notch = project_pt(surf, [20.0, 20.0, z]);
            assert_eq!(
                hit_test_area(&project, CopperLayer::Top, surf, z, notch),
                None
            );
            assert_eq!(
                hit_test_floorplan(&project, CopperLayer::Top, surf, z, notch),
                Some(FloorplanHit::RoughPart { instance: 301 })
            );
        }
    }

    #[test]
    fn paint_floorplan_layer_emits_shapes_in_2d_and_3d_peel_modes() {
        let project = sample_floorplan_project();
        let egui_ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&egui_ctx);

        let drag = DragPreview::Corner {
            layer: CopperLayer::Top,
            corner: 4,
            to_mm: [14.0, 12.0],
            blocked: false,
        };
        let mut preview = ProposalPreview::default();
        preview.moved_parts.push(MovedPartPreview {
            instance: 301,
            side: Layer::Top,
            from_mm: [20.0, 20.0],
            to_mm: [26.0, 20.0],
            new_rotation_deg: 90.0,
            designator: "U1".into(),
        });

        let ortho = Ortho2d {
            scale: 10.0,
            origin: pos2(50.0, 50.0),
        };
        let peel = Peel3d;

        for (surf, z, peel_hatch, mode) in [
            (
                &ortho as &dyn Surface,
                0.0,
                false,
                FloorplanColorMode::LayerPastel,
            ),
            (
                &peel as &dyn Surface,
                2.5,
                true,
                FloorplanColorMode::Function,
            ),
        ] {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
                ..Default::default()
            };
            let mut shapes_drawn = 0usize;
            let _ = crate::test_frame::run(&egui_ctx, input, |ui| {
                let painter = ui.painter();
                let mut ctx = FloorplanPaintCtx::new(surf, painter, z);
                ctx.color_mode = mode;
                ctx.peel_hatch = peel_hatch;
                ctx.selected = Some(200);
                ctx.hovered = Some(10);
                ctx.drag_preview = Some(&drag);
                ctx.proposal_preview = Some(&preview);
                paint_floorplan_layer(&project, CopperLayer::Top, &ctx);
                shapes_drawn = ui.ctx().graphics(|g| {
                    g.get(ui.layer_id())
                        .map_or(0, |list| list.all_entries().count())
                });
            });
            assert!(
                shapes_drawn > 10,
                "expected rich floorplan overlay shapes (peel_hatch={peel_hatch}), got {shapes_drawn}"
            );
        }
    }

    #[test]
    fn clearance_hulls_merge_and_paint_only_in_3d_floorplan_mode() {
        use sparksmith_core::ids::ContentHash;
        use sparksmith_core::model::assembly_link::{
            AssemblyLink, ClearanceEnvelope, ClearanceGrid,
        };
        use sparksmith_core::units::{Nm, PointNm};

        let nm = |mm: i64| Nm::new(mm * 1_000_000).unwrap_or(Nm::ZERO);
        let mut top_nm = vec![None; 10 * 6];
        for r in 0..6 {
            for c in 0..5 {
                top_nm[r * 10 + c] = Some(nm(2));
            }
        }
        let env = ClearanceEnvelope {
            source_sha256: Some(ContentHash([5; 32])),
            grid: ClearanceGrid {
                origin: PointNm::ORIGIN,
                step_nm: nm(2),
                cols: 10,
                rows: 6,
                top_nm,
                bottom_nm: vec![None; 10 * 6],
            },
        };

        let merged = merge_clearance_hulls(&env, Layer::Top);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].min_mm, [0.0, 0.0]);
        assert_eq!(merged[0].max_mm, [10.0, 12.0]);
        assert!((merged[0].clearance_mm - 2.0).abs() < 1e-6);

        let mut project = sample_floorplan_project();
        let egui_ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&egui_ctx);
        let peel = Peel3d;
        let run_count = |proj: &Project, peel_hatch: bool| -> usize {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
                ..Default::default()
            };
            let mut count = 0usize;
            let _ = crate::test_frame::run(&egui_ctx, input, |ui| {
                let painter = ui.painter();
                let mut ctx = FloorplanPaintCtx::new(&peel, painter, 1.6);
                ctx.peel_hatch = peel_hatch;
                paint_floorplan_layer(proj, CopperLayer::Top, &ctx);
                count = ui.ctx().graphics(|g| {
                    g.get(ui.layer_id())
                        .map_or(0, |list| list.all_entries().count())
                });
            });
            count
        };

        let without_clearance_3d = run_count(&project, true);
        let without_clearance_2d = run_count(&project, false);

        project.assembly_links = Shared::new(vec![AssemblyLink {
            id: sparksmith_core::model::AssemblyLinkId(1),
            label: String::new(),
            assembly_hint: "shroud.solidcraft".into(),
            design_hint: "board.solidcraft".into(),
            component: "Board".into(),
            file_sha256: ContentHash([5; 32]),
            board_revision: None,
            references: Vec::new(),
            bindings: Vec::new(),
            consumers: Vec::new(),
            board_sha256: None,
            unexported: Vec::new(),
            cycles: Vec::new(),
            agreed: Vec::new(),
            clearance: Some(env),
            next_ref: 1,
        }]);

        let with_clearance_3d = run_count(&project, true);
        let with_clearance_2d = run_count(&project, false);

        assert!(
            with_clearance_3d > without_clearance_3d,
            "3D floorplan mode should paint translucent clearance hulls"
        );
        assert_eq!(
            with_clearance_2d, without_clearance_2d,
            "2D mode should not extrude 3D clearance hulls"
        );
    }

    #[test]
    fn label_clamping_keeps_pills_inside_canvas_clear_and_separates_stacked_rects() {
        let bounds = Rect::from_min_max(pos2(20.0, 40.0), pos2(620.0, 440.0));
        // Label overflowing off left edge (like "N N · Antenna keep-clear In1") gets clamped inside with >= 6 px margin.
        let off_left = Rect::from_min_size(pos2(-45.0, 100.0), vec2(140.0, 22.0));
        let clamped_left = clamp_label_rect(off_left, bounds, LABEL_VIEWPORT_MARGIN_PX);
        assert!(clamped_left.min.x >= bounds.min.x + LABEL_VIEWPORT_MARGIN_PX - 1e-3);
        assert!(clamped_left.max.x <= bounds.max.x - LABEL_VIEWPORT_MARGIN_PX + 1e-3);
        assert!(clamped_left.min.y >= bounds.min.y + LABEL_VIEWPORT_MARGIN_PX - 1e-3);
        assert!(clamped_left.max.y <= bounds.max.y - LABEL_VIEWPORT_MARGIN_PX + 1e-3);

        // Label overflowing off bottom-right corner also stays strictly inside.
        let off_br = Rect::from_min_size(pos2(590.0, 430.0), vec2(120.0, 24.0));
        let clamped_br = clamp_label_rect(off_br, bounds, LABEL_VIEWPORT_MARGIN_PX);
        assert!(clamped_br.min.x >= bounds.min.x + LABEL_VIEWPORT_MARGIN_PX - 1e-3);
        assert!(clamped_br.max.x <= bounds.max.x - LABEL_VIEWPORT_MARGIN_PX + 1e-3);
        assert!(clamped_br.max.y <= bounds.max.y - LABEL_VIEWPORT_MARGIN_PX + 1e-3);

        // Collision avoidance separates identical stacked rects so no two labels overlap.
        let mut placed = Vec::new();
        let stacked = Rect::from_center_size(pos2(120.0, 180.0), vec2(110.0, 22.0));
        let first =
            place_label_non_overlapping(stacked, bounds, LABEL_VIEWPORT_MARGIN_PX, &mut placed);
        let second =
            place_label_non_overlapping(stacked, bounds, LABEL_VIEWPORT_MARGIN_PX, &mut placed);
        let third =
            place_label_non_overlapping(stacked, bounds, LABEL_VIEWPORT_MARGIN_PX, &mut placed);
        assert!(first.is_some() && second.is_some() && third.is_some());
        assert_eq!(placed.len(), 3);
        for (i, a) in placed.iter().enumerate() {
            assert!(a.min.x >= bounds.min.x + LABEL_VIEWPORT_MARGIN_PX - 1e-3);
            assert!(a.max.x <= bounds.max.x - LABEL_VIEWPORT_MARGIN_PX + 1e-3);
            assert!(a.min.y >= bounds.min.y + LABEL_VIEWPORT_MARGIN_PX - 1e-3);
            assert!(a.max.y <= bounds.max.y - LABEL_VIEWPORT_MARGIN_PX + 1e-3);
            for b in &placed[i + 1..] {
                assert!(
                    !a.intersects(*b),
                    "placed labels must never overlap: {a:?} vs {b:?}"
                );
            }
        }
    }

    #[test]
    fn format_power_branch_label_includes_rail_and_never_emits_current_unknown() {
        let pour = PowerCarrier::Pour { area: 1 };
        let track = PowerCarrier::Track {
            width_nm: nm(0.8),
            layer: CopperLayer::Top,
        };
        let plane = PowerCarrier::Plane {
            layer: CopperLayer::Inner(2),
        };

        let vbus_unknown = format_power_branch_label("VBUS", None, &pour);
        assert_eq!(vbus_unknown, "VBUS · pour");
        assert!(!vbus_unknown.contains("current unknown"));

        let vbus_zero = format_power_branch_label("VBUS", Some(0), &plane);
        assert_eq!(vbus_zero, "VBUS · plane");
        assert!(!vbus_zero.contains("current unknown"));

        let v33_600ma = format_power_branch_label("3V3", Some(600_000), &track);
        assert_eq!(v33_600ma, "3V3 · 600 mA");
        assert!(!v33_600ma.contains("current unknown"));

        let v5_2a = format_power_branch_label("5V", Some(2_000_000), &pour);
        assert_eq!(v5_2a, "5V · 2 A");
        assert!(!v5_2a.contains("current unknown"));
    }

    #[test]
    fn area_fill_color_uses_opaque_base_without_double_premultiplication() {
        let opaque = Color32::from_rgb(220, 160, 60);
        let pal = AreaPalette {
            fill: Color32::from_rgba_unmultiplied(220, 160, 60, AREA_FILL_ALPHA),
            fill_opaque: opaque,
            border: opaque,
            ink: Color32::WHITE,
            hatch: opaque,
        };
        let primary = Color32::from_rgb(80, 140, 240);

        let hot = area_fill_color(pal, false, false, true, primary, AREA_FILL_ALPHA);
        let [hr, hg, hb, ha] = hot.to_srgba_unmultiplied();
        assert_eq!(ha, AREA_FILL_ALPHA.saturating_add(30));
        assert!(
            (i16::from(hr) - 220).abs() <= 4
                && (i16::from(hg) - 160).abs() <= 4
                && (i16::from(hb) - 60).abs() <= 4,
            "hot fill must preserve unpremultiplied fill_opaque RGB, got [{hr}, {hg}, {hb}, {ha}]"
        );

        let removed = area_fill_color(pal, true, false, false, primary, AREA_FILL_ALPHA);
        let [rr, rg, rb, ra] = removed.to_srgba_unmultiplied();
        assert_eq!(ra, 28);
        assert!(
            (i16::from(rr) - 220).abs() <= 12
                && (i16::from(rg) - 160).abs() <= 12
                && (i16::from(rb) - 60).abs() <= 12,
            "removed fill must preserve unpremultiplied fill_opaque RGB, got [{rr}, {rg}, {rb}, {ra}]"
        );
    }
}
