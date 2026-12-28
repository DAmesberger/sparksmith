//! Floorplan mode state, live interactive dragging, hover rationale formatting,
//! and the right-column Plan subject card (`docs/design/autorouter.md` §3.5).
//!
//! Display-only overlay toggles and colour-mode switching live entirely inside
//! [`FloorplanUi`], separate from `LayerView` and `ModelKey`, so showing,
//! hiding, or hovering overlays never rebuilds 2D or 3D geometry.
use super::floorplan_colors::FloorplanColorMode;
use super::floorplan_paint::{
    DragPreview, FloorplanHit, FloorplanPaintCtx, FloorplanRenderStyle, ProposalPreview,
    hit_test_block, hit_test_floorplan, paint_floorplan_layer_labels,
    paint_floorplan_layer_overlay, paint_floorplan_layer_underlay,
};
use super::{BoardView, PcbEditor, PcbMode, snap};
use crate::kit::card::{CardResponse, Inspector, Region};
use crate::kit::hover_card::{Content, Over};
use crate::kit::severity::Level;
use crate::kit::{self, ItemRow};
use egui::{Pos2, Ui};
use sparksmith_core::instances::blocks::BlockCommand;
use sparksmith_core::layout::autoroute::AutorouteBrief;
use sparksmith_core::layout::blocks as layout_blocks;
use sparksmith_core::model::floorplan::{
    AreaMembers, AreaUse, CornerPosition, CorridorNetGroup, CrossingPolicy, DecisionOutcome,
    FactRef, PlanArea, PlanCorridor, PlanEdge, PlanEdgeKind, PlanProposal, PowerBranch,
    PowerCarrier, ProposalKind, ProposalStatus, Rationale, RoughPosition,
};
use sparksmith_core::plan::geometry::{
    BOARD_EDGE_SNAP_MM, edge_polyline_on_board, loop_polygon_on_board, polygon_area_mm2,
    project_onto_board_edge, resolve_corner_on_board,
};
use sparksmith_core::plan::notes::{NoteStatus, PlanNote, PlanNotesReport, evaluate_notes};
use sparksmith_core::plan::place::{PlaceRequest, plan_legal_placement};
use sparksmith_core::plan::propose::suggest_proposals;
use sparksmith_core::plan::sample::{
    SamplePlacementsRequest, SamplePlacementsResult, sample_placements,
};
use sparksmith_core::plan::{CornerTarget, PlanCommand, PowerRailInput};
use sparksmith_core::rules::signal::DiffPairId;
use sparksmith_core::units::{Angle, Length, Nm, PointMm, PointNm};
use sparksmith_core::{CopperLayer, Engine, Id, Layer, Operation, Point, Project};
use sparksmith_ui::ui_kit::{self, Button};
use std::collections::BTreeMap;

/// Which floorplan element is selected in Floorplan mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FloorplanSelection {
    Area { layer: CopperLayer, id: Id },
    Edge { layer: CopperLayer, id: Id },
    Corner { layer: CopperLayer, id: Id },
    Corridor { layer: CopperLayer, id: Id },
    Block { id: Id },
    RoughPart { instance: Id },
    PowerRail { net: Id },
}

impl FloorplanSelection {
    pub fn id(self) -> Id {
        match self {
            Self::Area { id, .. }
            | Self::Edge { id, .. }
            | Self::Corner { id, .. }
            | Self::Corridor { id, .. }
            | Self::Block { id } => id,
            Self::RoughPart { instance } => instance,
            Self::PowerRail { net } => net,
        }
    }

    pub fn from_hit(hit: FloorplanHit) -> Self {
        match hit {
            FloorplanHit::Corner { layer, id } => Self::Corner { layer, id },
            FloorplanHit::RoughPart { instance } => Self::RoughPart { instance },
            FloorplanHit::Edge { layer, id } => Self::Edge { layer, id },
            FloorplanHit::Corridor { layer, id } => Self::Corridor { layer, id },
            FloorplanHit::Block { id } => Self::Block { id },
            FloorplanHit::Area { layer, id } => Self::Area { layer, id },
        }
    }
}

/// Optional target net or differential pair chosen in the `+ Add Corridor` form.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum CorridorTargetChoice {
    #[default]
    None,
    Net(Id),
    DiffPair(DiffPairId),
}

/// Inline manual authoring form active inside the Floorplan Inspector card.
#[derive(Clone, Debug)]
pub(super) enum AuthorForm {
    Area {
        name: String,
        function: String,
        layer: CopperLayer,
    },
    Corridor {
        name: String,
        layer: CopperLayer,
        width_mm: f64,
        crossing: CrossingPolicy,
        target: CorridorTargetChoice,
    },
    PowerRail {
        net: Id,
        layer: CopperLayer,
        as_plane: bool,
        voltage_text: String,
    },
}

/// Active interactive drag on a floorplan element.
#[derive(Clone, Debug)]
pub(super) enum FloorplanDrag {
    Corner {
        layer: CopperLayer,
        corner: Id,
        orig_pos: CornerPosition,
        current_mm: [f64; 2],
        last_valid: CornerTarget,
        blocked: bool,
    },
    Edge {
        layer: CopperLayer,
        edge: Id,
        grab_mm: [f64; 2],
        orig_bends: Vec<PointNm>,
        orig_mid_mm: [f64; 2],
        current_bends_mm: Vec<[f64; 2]>,
        last_valid_bends: Vec<PointMm>,
        blocked: bool,
    },
    Corridor {
        layer: CopperLayer,
        corridor: Id,
        grab_mm: [f64; 2],
        orig_spine: Vec<PointNm>,
        current_spine_mm: Vec<[f64; 2]>,
        width_mm: f64,
        last_valid_spine: Vec<PointMm>,
        blocked: bool,
    },
    RoughPart {
        instance: Id,
        side: Layer,
        rotation: Angle,
        grab_mm: [f64; 2],
        orig_pos: PointNm,
        current_mm: [f64; 2],
        last_valid_pos: PointNm,
        blocked: bool,
    },
}

impl FloorplanDrag {
    pub(super) fn preview(&self) -> DragPreview {
        match self {
            Self::Corner {
                layer,
                corner,
                current_mm,
                blocked,
                ..
            } => DragPreview::Corner {
                layer: *layer,
                corner: *corner,
                to_mm: *current_mm,
                blocked: *blocked,
            },
            Self::Edge {
                layer,
                edge,
                current_bends_mm,
                blocked,
                ..
            } => DragPreview::Edge {
                layer: *layer,
                edge: *edge,
                bends_mm: current_bends_mm.clone(),
                blocked: *blocked,
            },
            Self::Corridor {
                layer,
                corridor,
                current_spine_mm,
                width_mm,
                ..
            } => DragPreview::Corridor {
                layer: *layer,
                corridor: *corridor,
                spine_mm: current_spine_mm.clone(),
                width_mm: *width_mm,
            },
            Self::RoughPart {
                instance,
                side,
                rotation,
                current_mm,
                ..
            } => DragPreview::RoughPart {
                instance: *instance,
                side: *side,
                to_mm: *current_mm,
                rotation_deg: f64::from(rotation.millidegrees()) / 1000.0,
            },
        }
    }
}

/// Lightweight floorplan reference overlay shown in 2D Layout mode
/// without obscuring copper or interfering with Layout picking/routing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LayoutPlanOverlay {
    #[default]
    Off,
    /// Lightweight dashed area outlines & clamped zone labels (zero fill).
    Outlines,
    /// Dashed area outlines + corridor / fast-lane guide ribbons & labels.
    Corridors,
}

impl LayoutPlanOverlay {
    pub const ALL: [Self; 3] = [Self::Off, Self::Outlines, Self::Corridors];

    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Outlines,
            Self::Outlines => Self::Corridors,
            Self::Corridors => Self::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Outlines => "Outlines",
            Self::Corridors => "Corridors",
        }
    }

    pub fn ribbon_label(self) -> &'static str {
        match self {
            Self::Off => "Plan: Off",
            Self::Outlines => "Plan: Outlines",
            Self::Corridors => "Plan: Corridors",
        }
    }

    pub fn options() -> [(Self, String); 3] {
        Self::ALL.map(|m| (m, m.label().to_owned()))
    }
}

/// Display-only and interactive state for Floorplan overlays and mode.
#[derive(Default)]
pub(super) struct FloorplanUi {
    /// Per-layer explicit overlay visibility overrides. Layers without an entry
    /// default to shown ONLY for the active copper layer in [`PcbMode::Floorplan`]
    /// and hidden in Layout / 3D.
    pub(super) overlays: BTreeMap<CopperLayer, bool>,
    pub(super) color_mode: FloorplanColorMode,
    /// Lightweight Layout-view floorplan reference mode (`Off / Outlines / Corridors`).
    pub(super) layout_reference: LayoutPlanOverlay,
    /// Whether power-tree branch arrows & pills are shown on the 2D Floorplan canvas.
    /// Hidden by default to prevent visual clutter; hovering/selecting a rail still shows it.
    pub(super) show_power_tree: bool,
    pub(super) selected: Option<FloorplanSelection>,
    pub(super) hovered_canvas: Option<FloorplanHit>,
    pub(super) hovered_card: Option<Id>,
    pub(super) drag: Option<FloorplanDrag>,
    /// Proposal hovered inside the Plan subject card.
    pub(super) card_preview_proposal: Option<Id>,
    /// Proposal hovered inside the Assistant chat panel.
    pub(super) chat_preview_proposal: Option<Id>,
    /// Cached `plan::notes::evaluate_notes` per document revision.
    pub(super) cached_notes: Option<(u64, PlanNotesReport)>,
    /// Live notes computed on the candidate project while dragging.
    pub(super) live_notes: Option<PlanNotesReport>,
    /// Atomic batch queued by Plan card quick actions (Place parts / Check suggestions / Arrange / L5 Apply).
    pub(super) pending_batch: Option<(String, Vec<Operation>)>,
    /// Deferred SparkRoute autoroute request queued for the background worker.
    pub(super) pending_autoroute: Option<AutorouteBrief>,
    /// Open inline manual floorplan authoring form (`+ Add Area` / `+ Add Corridor` / `+ Add Power Rail`).
    pub(super) author_form: Option<AuthorForm>,
    /// Cached Top-3 L5 placement options for the current document revision.
    pub(super) l5_options: Option<(u64, SamplePlacementsResult)>,
    /// In-flight background L5 3-option sampler receiver (native desktop).
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) l5_worker: Option<(
        u64,
        std::sync::mpsc::Receiver<Result<SamplePlacementsResult, String>>,
    )>,
}

impl FloorplanUi {
    /// Keep user preferences (overlay overrides, colour mode, reference mode) across document opens.
    pub(super) fn kept(&self) -> Self {
        Self {
            overlays: self.overlays.clone(),
            color_mode: self.color_mode,
            layout_reference: self.layout_reference,
            show_power_tree: self.show_power_tree,
            ..Self::default()
        }
    }

    pub(super) fn overlay_shown(
        &self,
        layer: CopperLayer,
        mode: PcbMode,
        active_layer: CopperLayer,
    ) -> bool {
        let default = mode == PcbMode::Floorplan && layer == active_layer;
        self.overlays.get(&layer).copied().unwrap_or(default)
    }

    pub(super) fn selected_power_rail(&self) -> Option<Id> {
        match self.selected {
            Some(FloorplanSelection::PowerRail { net }) => Some(net),
            _ => None,
        }
    }

    pub(super) fn effective_hovered_id(&self) -> Option<Id> {
        self.hovered_card
            .or_else(|| self.hovered_canvas.map(hit_id))
    }

    pub(super) fn effective_preview_proposal(&self) -> Option<Id> {
        self.chat_preview_proposal.or(self.card_preview_proposal)
    }

    pub(super) fn notes_for(&mut self, project: &Project, revision: u64) -> &PlanNotesReport {
        if let Some(live) = &self.live_notes {
            return live;
        }
        let stale = !matches!(&self.cached_notes, Some((rev, _)) if *rev == revision);
        if stale {
            self.cached_notes = Some((revision, evaluate_notes(project)));
        }
        &self
            .cached_notes
            .get_or_insert_with(|| (revision, evaluate_notes(project)))
            .1
    }
}

pub(super) fn hit_id(hit: FloorplanHit) -> Id {
    match hit {
        FloorplanHit::Corner { id, .. }
        | FloorplanHit::Edge { id, .. }
        | FloorplanHit::Corridor { id, .. }
        | FloorplanHit::Block { id }
        | FloorplanHit::Area { id, .. } => id,
        FloorplanHit::RoughPart { instance } => instance,
    }
}

/// Human-readable label for a [`ProposalKind`].
pub fn proposal_kind_badge(kind: ProposalKind) -> &'static str {
    match kind {
        ProposalKind::MovePart => "Move part",
        ProposalKind::RotatePart => "Rotate part",
        ProposalKind::ReshapeEdge => "Reshape edge",
        ProposalKind::ReshapeCorridor => "Reshape corridor",
        ProposalKind::ChangeLayer => "Change layer",
        ProposalKind::ChangeCarrier => "Change carrier",
        ProposalKind::ChangeStackup => "Change stackup",
        ProposalKind::AskRule => "Rule check",
    }
}

/// Format a [`FactRef`] into `(label, value)` for Plan card, hover card, and chat card.
pub fn format_fact_ref(project: &Project, fact: &FactRef) -> (&'static str, String) {
    match fact {
        FactRef::NetProfile { net } => ("Net", project.net_name(*net).to_owned()),
        FactRef::Rule { key } => ("Rule", key.clone()),
        FactRef::PlanElement { id } => ("Element", describe_plan_element(project, *id)),
        FactRef::PlanNote { note } => ("Note", note.clone()),
        FactRef::Document { citation } => ("Citation", citation.clone()),
    }
}

fn describe_plan_element(project: &Project, id: Id) -> String {
    for lm in &project.floorplan.layers {
        if let Some(area) = lm.area(id) {
            return format!("{} ({})", area.name, lm.layer.name());
        }
        if let Some(corr) = lm.corridor(id) {
            return format!("{} ({})", corr.name, lm.layer.name());
        }
        if let Some(edge) = lm.edge(id) {
            return format!("{} ({})", edge_name(lm, edge), lm.layer.name());
        }
        if lm.corner(id).is_some() {
            return format!("{} ({})", corner_name(lm, id), lm.layer.name());
        }
    }
    if let Some(inst) = project.instance(id) {
        return inst.designator.clone();
    }
    format!("#{id}")
}

fn point_nm_from_mm(p: [f64; 2]) -> Option<PointNm> {
    PointNm::from_mm_f64_rounded(p).ok()
}

fn point_mm_from_f64(p: [f64; 2]) -> Option<PointMm> {
    point_nm_from_mm(p).map(PointMm)
}

fn format_area_uses(uses: &[AreaUse]) -> String {
    let names: Vec<&str> = uses
        .iter()
        .map(|u| match u {
            AreaUse::Parts => "Parts",
            AreaUse::Routing => "Routing",
            AreaUse::Pour => "Pour",
            AreaUse::Return => "Return",
            AreaUse::Quiet => "Quiet",
            AreaUse::Isolation => "Isolation",
            AreaUse::Reserve => "Reserve",
            AreaUse::KeepClear => "Keep clear",
        })
        .collect();
    if names.is_empty() {
        "None".into()
    } else {
        names.join(", ")
    }
}

/// The selected area's assigned blocks and parts, each with Remove, and an
/// Assign block / Assign part choice of the ones not yet assigned to it
/// (Beta.2 QA BUG-S3-06). Returns the area's new members when one is
/// assigned or removed: one `plan.area_edit` and one undo step, which Rough
/// place and Place parts then honour.
fn area_members_rows(ui: &mut Ui, project: &Project, members: &AreaMembers) -> Option<AreaMembers> {
    let mut changed: Option<AreaMembers> = None;
    for &block in &members.blocks {
        let name = project.block(block).map_or_else(
            || format!("Block #{block}"),
            |b| format!("Block {}", b.name),
        );
        if kit::summary_row(ui, &name, Some("Remove")) {
            let mut next = members.clone();
            next.blocks.retain(|b| *b != block);
            changed = Some(next);
        }
    }
    for &part in &members.parts {
        let name = project
            .instance(part)
            .map_or_else(|| format!("Part #{part}"), |i| i.designator.clone());
        if kit::summary_row(ui, &name, Some("Remove")) {
            let mut next = members.clone();
            next.parts.retain(|p| *p != part);
            changed = Some(next);
        }
    }
    let blocks: Vec<(Option<Id>, String)> = std::iter::once((None, "Choose a block".to_owned()))
        .chain(
            project
                .blocks
                .iter()
                .filter(|b| !members.blocks.contains(&b.id))
                .map(|b| (Some(b.id), b.name.clone())),
        )
        .collect();
    if blocks.len() > 1 {
        let mut chosen: Option<Id> = None;
        if kit::choice_row(ui, "Assign block", &mut chosen, &blocks)
            && let Some(block) = chosen
        {
            let mut next = members.clone();
            next.blocks.push(block);
            changed = Some(next);
        }
    }
    let mut instances: Vec<_> = project
        .instances
        .iter()
        .filter(|i| !members.parts.contains(&i.id))
        .collect();
    instances.sort_by(|a, b| a.designator.cmp(&b.designator));
    let parts: Vec<(Option<Id>, String)> = std::iter::once((None, "Choose a part".to_owned()))
        .chain(instances.iter().map(|i| (Some(i.id), i.designator.clone())))
        .collect();
    if parts.len() > 1 {
        let mut chosen: Option<Id> = None;
        if kit::choice_row(ui, "Assign part", &mut chosen, &parts)
            && let Some(part) = chosen
        {
            let mut next = members.clone();
            next.parts.push(part);
            changed = Some(next);
        }
    }
    changed
}

/// Whether any floorplan area has parts or blocks assigned to it.
fn has_area_members(project: &Project) -> bool {
    project.floorplan.layers.iter().any(|lm| {
        lm.areas
            .iter()
            .any(|a| !a.members.parts.is_empty() || !a.members.blocks.is_empty())
    })
}

fn format_voltage(voltage_mv: Option<i64>) -> String {
    match voltage_mv {
        None => "Unknown".into(),
        Some(mv) if mv % 1000 == 0 => format!("{} V", mv / 1000),
        Some(mv) => format!("{:.2} V", mv as f64 / 1000.0),
    }
}

fn format_proposal_status(project: &Project, proposal: &PlanProposal) -> Option<String> {
    let rev = project
        .floorplan
        .decisions
        .iter()
        .rev()
        .find(|d| d.proposal == proposal.id)
        .map(|d| d.revision);
    let rev_suffix = rev.map_or_else(String::new, |r| format!(" · rev {r}"));
    match proposal.status {
        ProposalStatus::Open => None,
        ProposalStatus::Accepted => Some(format!("Accepted{rev_suffix}")),
        ProposalStatus::Declined => Some(format!("Declined{rev_suffix}")),
        ProposalStatus::Replaced => Some(format!("Replaced{rev_suffix}")),
    }
}

/// Public helper for formatting decided status on in-chat proposal cards.
pub fn proposal_status_note(project: &Project, proposal: &PlanProposal) -> Option<String> {
    format_proposal_status(project, proposal)
}

/// Build hover card content and screen region for a floorplan hit.
pub(super) fn floorplan_hover_target(
    project: &Project,
    view: &BoardView,
    hit: FloorplanHit,
    pointer: Pos2,
) -> Option<(Id, Over, Content)> {
    let board = project.board();
    match hit {
        FloorplanHit::Area { layer, id } => {
            let lm = project.floorplan.layer(layer)?;
            let area = lm.area(id)?;
            let mut rows = vec![
                ("Layer", layer.name()),
                ("Uses", format_area_uses(&area.uses)),
            ];
            if let Some(func) = area.function.as_deref().filter(|s| !s.trim().is_empty()) {
                rows.push(("Function", func.to_owned()));
            }
            if let Some(ring) = loop_polygon_on_board(&board, lm, &area.boundary) {
                let cm2 = polygon_area_mm2(&ring) / 100.0;
                rows.push(("Area", format!("{cm2:.2} cm²")));
            }
            let mut content = Content::new(format!("Area · {}", area.name), rows);
            apply_purpose_and_rationale(
                project,
                &mut content,
                &area.purpose,
                area.rationale.as_ref(),
            );
            let over = Over::Rect(egui::Rect::from_center_size(
                pointer,
                egui::vec2(18.0, 18.0),
            ));
            Some((id, over, content))
        }
        FloorplanHit::Corridor { layer, id } => {
            let lm = project.floorplan.layer(layer)?;
            let corr = lm.corridor(id)?;
            let kind = if corr.fast_lane {
                "Fast lane"
            } else {
                "Corridor"
            };
            let mut rows = vec![
                ("Layer", layer.name()),
                ("Width", format!("{:.2} mm", corr.width_nm.to_mm_f64())),
            ];
            if let Some(ref_layer) = corr.reference_layer {
                rows.push(("Reference", ref_layer.name()));
            }
            let mut content = Content::new(format!("{kind} · {}", corr.name), rows);
            apply_purpose_and_rationale(project, &mut content, "", corr.rationale.as_ref());
            let pts: Vec<Pos2> = corr
                .spine
                .iter()
                .map(|p| view.screen(p.to_mm_f64()))
                .collect();
            let over = if pts.len() >= 2 {
                Over::Path(pts)
            } else {
                Over::Rect(egui::Rect::from_center_size(
                    pointer,
                    egui::vec2(16.0, 16.0),
                ))
            };
            Some((id, over, content))
        }
        FloorplanHit::Edge { layer, id } => {
            let lm = project.floorplan.layer(layer)?;
            let edge = lm.edge(id)?;
            let kind = match edge.kind {
                PlanEdgeKind::Interior => "Shared edge",
                PlanEdgeKind::BoardOutline => "Board outline edge",
            };
            let adjacent: Vec<&str> = lm
                .areas
                .iter()
                .filter(|a| {
                    a.boundary.iter().any(|oe| oe.edge == id)
                        || a.holes.iter().any(|h| h.iter().any(|oe| oe.edge == id))
                })
                .map(|a| a.name.as_str())
                .collect();
            let mut rows = vec![("Layer", layer.name())];
            if !adjacent.is_empty() {
                rows.push(("Between", adjacent.join(" · ")));
            }
            if edge.locked {
                rows.push(("Locked", "Yes".into()));
            }
            let content = Content::new(kind.to_owned(), rows);
            let pts: Vec<Pos2> = edge_polyline_on_board(&board, lm, edge)
                .map(|poly| poly.iter().map(|p| view.screen(p.to_mm_f64())).collect())
                .unwrap_or_default();
            let over = if pts.len() >= 2 {
                Over::Path(pts)
            } else {
                Over::Rect(egui::Rect::from_center_size(
                    pointer,
                    egui::vec2(14.0, 14.0),
                ))
            };
            Some((id, over, content))
        }
        FloorplanHit::Corner { layer, id } => {
            let lm = project.floorplan.layer(layer)?;
            let corner = lm.corner(id)?;
            let locked = lm
                .edges
                .iter()
                .any(|e| e.locked && (e.start == id || e.end == id));
            let mut rows = vec![("Layer", layer.name())];
            if let Some(pt) = resolve_corner_on_board(&board, &corner.position) {
                let mm = pt.to_mm_f64();
                rows.push(("Position", format!("{:.2}, {:.2} mm", mm[0], mm[1])));
            }
            if let CornerPosition::BoardEdge { edge, .. } = &corner.position {
                rows.push(("Anchored", edge.clone()));
            }
            if locked {
                rows.push(("Locked", "Held by locked edge".into()));
            }
            let content = Content::new(corner_name(lm, id), rows);
            let over = Over::Rect(egui::Rect::from_center_size(
                pointer,
                egui::vec2(14.0, 14.0),
            ));
            Some((id, over, content))
        }
        FloorplanHit::Block { id } => {
            let block = project.block(id)?;
            let shape_label = if block.outline.len() >= 3 {
                format!("Custom polygon ({} pts)", block.outline.len())
            } else {
                "Derived hull".to_owned()
            };
            let has_bp = layout_blocks::resolve_world_blueprint(project, block).is_some();
            let mut rows = vec![
                ("Parts", block.members.len().to_string()),
                ("Shape", shape_label),
                ("Blueprint", if has_bp { "Attached" } else { "None" }.into()),
            ];
            if block.locked {
                rows.push(("Locked", "Yes".into()));
            }
            let content = Content::new(format!("Block · {}", block.name), rows);
            let over = Over::Rect(egui::Rect::from_center_size(
                pointer,
                egui::vec2(20.0, 20.0),
            ));
            Some((id, over, content))
        }
        FloorplanHit::RoughPart { instance } => {
            let rp = project
                .floorplan
                .rough_positions
                .iter()
                .find(|r| r.instance == instance)?;
            let designator = project
                .instance(instance)
                .map_or_else(|| format!("#{instance}"), |i| i.designator.clone());
            let side = match rp.side {
                Layer::Top => "Top",
                Layer::Bottom => "Bottom",
            };
            let mm = rp.position.to_mm_f64();
            let mut rows = vec![
                ("Side", side.into()),
                ("Rough position", format!("{:.1}, {:.1} mm", mm[0], mm[1])),
                ("Status", "Not placed on board yet".into()),
            ];
            for intent in &project.floorplan.intents {
                if intent_mentions_instance(project, intent, instance) {
                    rows.push(("Intent", summarize_intent(project, intent)));
                }
            }
            let content = Content::new(format!("Rough part · {designator}"), rows);
            let over = Over::Rect(egui::Rect::from_center_size(
                pointer,
                egui::vec2(20.0, 20.0),
            ));
            Some((instance, over, content))
        }
    }
}

fn apply_purpose_and_rationale(
    project: &Project,
    content: &mut Content,
    purpose: &str,
    rationale: Option<&Rationale>,
) {
    let trimmed_purpose = purpose.trim();
    if !trimmed_purpose.is_empty() {
        content.words = Some(trimmed_purpose.to_owned());
    }
    if let Some(r) = rationale {
        let summary = r.summary.trim();
        if !summary.is_empty() {
            if content.words.is_none() {
                content.words = Some(summary.to_owned());
            } else {
                content.notes.push(summary.to_owned());
            }
        }
        for fact in &r.facts {
            content.rows.push(format_fact_ref(project, fact));
        }
    }
}

fn intent_mentions_instance(
    project: &Project,
    intent: &sparksmith_core::model::floorplan::PlacementIntent,
    instance: Id,
) -> bool {
    use sparksmith_core::model::floorplan::PlacementIntent as PI;
    match intent {
        PI::Edge { instance: i, .. }
        | PI::InArea { instance: i, .. }
        | PI::Side { instance: i, .. }
        | PI::Orientation { instance: i, .. } => *i == instance,
        PI::Near {
            instance: a,
            target_instance: b,
            ..
        } => *a == instance || *b == instance,
        PI::Block { block, .. } => project
            .block(*block)
            .is_some_and(|b| b.members.contains(&instance)),
    }
}

fn summarize_intent(
    project: &Project,
    intent: &sparksmith_core::model::floorplan::PlacementIntent,
) -> String {
    use sparksmith_core::model::floorplan::PlacementIntent as PI;
    let inst_name = |id: Id| {
        project
            .instance(id)
            .map_or_else(|| format!("#{id}"), |i| i.designator.clone())
    };
    match intent {
        PI::Edge { edge, .. } => format!("On {edge} edge"),
        PI::InArea { area, .. } => format!("In {}", describe_plan_element(project, *area)),
        PI::Near {
            target_instance,
            max_distance_nm,
            ..
        } => match max_distance_nm {
            Some(max_nm) => format!(
                "Near {} (≤ {:.1} mm)",
                inst_name(*target_instance),
                max_nm.to_mm_f64()
            ),
            None => format!("Near {}", inst_name(*target_instance)),
        },
        PI::Side { side, .. } => format!("Side: {side:?}"),
        PI::Orientation { angle_mdeg, .. } => {
            format!(
                "Rotate {:.0}°",
                f64::from(angle_mdeg.millidegrees()) / 1000.0
            )
        }
        PI::Block { block, .. } => {
            let name = project
                .block(*block)
                .map_or_else(|| format!("#{block}"), |b| b.name.clone());
            format!("Block: {name}")
        }
    }
}

impl PcbEditor {
    /// Whether the floorplan overlay for `layer` is currently shown.
    pub fn floorplan_overlay_shown(&self, layer: CopperLayer) -> bool {
        self.floorplan.overlay_shown(layer, self.mode, self.layer)
    }

    /// Lightweight Layout-view floorplan reference overlay mode (`Off / Outlines / Corridors`).
    #[cfg(test)]
    pub fn layout_plan_overlay(&self) -> LayoutPlanOverlay {
        self.floorplan.layout_reference
    }

    /// Cycle Layout-view floorplan reference mode: `Off → Outlines → Corridors → Off`.
    pub fn cycle_layout_plan_overlay(&mut self) {
        self.floorplan.layout_reference = self.floorplan.layout_reference.next();
    }

    /// Explicitly toggle the floorplan overlay for `layer` (display-only; zero geometry rebuild).
    pub fn set_floorplan_overlay(&mut self, layer: CopperLayer, shown: bool) {
        self.floorplan.overlays.insert(layer, shown);
    }

    /// Snapshot of floorplan overlay flags for every layer in `stack` (for 3D Layers popover).
    pub fn floorplan_overlays_for(&self, stack: &[CopperLayer]) -> BTreeMap<CopperLayer, bool> {
        stack
            .iter()
            .copied()
            .map(|layer| (layer, self.floorplan_overlay_shown(layer)))
            .collect()
    }

    /// Apply only changed overlay entries from a popover map, preserving untouched defaults.
    pub fn apply_floorplan_overlays(&mut self, overlays: &BTreeMap<CopperLayer, bool>) {
        for (&layer, &shown) in overlays {
            if self.floorplan_overlay_shown(layer) != shown {
                self.set_floorplan_overlay(layer, shown);
            }
        }
    }

    /// Active floorplan colour mode (Layer pastel vs Function).
    #[cfg(test)]
    pub fn floorplan_color_mode(&self) -> FloorplanColorMode {
        self.floorplan.color_mode
    }

    /// Set the floorplan colour mode (display-only; zero geometry rebuild).
    #[cfg(test)]
    pub fn set_floorplan_color_mode(&mut self, mode: FloorplanColorMode) {
        self.floorplan.color_mode = mode;
    }

    /// Toggle between Layer pastel and Function colour modes.
    pub fn toggle_floorplan_color_mode(&mut self) {
        self.floorplan.color_mode = match self.floorplan.color_mode {
            FloorplanColorMode::LayerPastel => FloorplanColorMode::Function,
            FloorplanColorMode::Function => FloorplanColorMode::LayerPastel,
        };
    }

    /// Set the proposal preview hovered from the assistant chat panel.
    pub fn set_preview_proposal(&mut self, proposal: Option<Id>) {
        self.floorplan.chat_preview_proposal = proposal;
    }

    /// Current selected floorplan element (if any).
    #[cfg(test)]
    pub fn floorplan_selection(&self) -> Option<FloorplanSelection> {
        self.floorplan.selected
    }

    /// Select a floorplan element programmatically.
    #[cfg(test)]
    pub fn set_floorplan_selection(&mut self, sel: Option<FloorplanSelection>) {
        self.floorplan.selected = sel;
    }

    /// Take a queued atomic multi-operation batch from the Plan card (e.g. Place parts / Propose).
    pub fn take_floorplan_batch(&mut self) -> Option<(String, Vec<Operation>)> {
        self.floorplan.pending_batch.take()
    }

    /// Take a queued SparkRoute / autoroute brief to run on the background worker thread.
    pub fn take_pending_autoroute(&mut self) -> Option<AutorouteBrief> {
        self.floorplan.pending_autoroute.take()
    }

    /// Active `PlanNotesReport` (live during drag, else cached for current revision).
    #[cfg(test)]
    pub fn floorplan_notes(&mut self, project: &Project, revision: u64) -> &PlanNotesReport {
        self.floorplan.notes_for(project, revision)
    }

    /// Build the active [`ProposalPreview`] if any proposal is currently previewed.
    pub(super) fn active_proposal_preview(&self, project: &Project) -> Option<ProposalPreview> {
        let id = self.floorplan.effective_preview_proposal()?;
        let proposal = project
            .floorplan
            .proposals
            .iter()
            .find(|p| p.id == id && p.status == ProposalStatus::Open)?;
        Some(ProposalPreview::from_proposal(project, proposal))
    }

    /// Frame the board region touched by `proposal_id` on the next 2D canvas frame.
    pub fn frame_proposal(&mut self, project: &Project, proposal_id: Id) {
        let Some(proposal) = project
            .floorplan
            .proposals
            .iter()
            .find(|p| p.id == proposal_id)
        else {
            return;
        };
        let preview = ProposalPreview::from_proposal(project, proposal);
        let mut min = [f64::INFINITY; 2];
        let mut max = [f64::NEG_INFINITY; 2];
        let mut grow = |p: [f64; 2]| {
            min[0] = min[0].min(p[0]);
            min[1] = min[1].min(p[1]);
            max[0] = max[0].max(p[0]);
            max[1] = max[1].max(p[1]);
        };
        for mp in &preview.moved_parts {
            grow(mp.from_mm);
            grow(mp.to_mm);
        }
        for me in &preview.moved_edges {
            for &p in me.old_polyline_mm.iter().chain(&me.new_polyline_mm) {
                grow(p);
            }
        }
        for mc in &preview.moved_corridors {
            for &p in mc.old_spine_mm.iter().chain(&mc.new_spine_mm) {
                grow(p);
            }
        }
        if min[0].is_finite() && min[1].is_finite() {
            let pad = 6.0;
            let [bw, bh] = project.board_size_mm();
            self.frame_request = Some([
                [(min[0] - pad).max(0.0), (min[1] - pad).max(0.0)],
                [(max[0] + pad).min(bw), (max[1] + pad).min(bh)],
            ]);
        }
    }

    /// Layers with visible floorplan overlays in bottom-to-top paint order
    /// (active layer last so its handles and labels sit on top).
    pub(super) fn visible_floorplan_layers(&self) -> Vec<CopperLayer> {
        let mut order: Vec<CopperLayer> = self
            .paint_order()
            .into_iter()
            .filter(|l| self.floorplan_overlay_shown(*l))
            .collect();
        if let Some(pos) = order.iter().position(|l| *l == self.layer) {
            let active = order.remove(pos);
            order.push(active);
        }
        order
    }

    /// Visible 2D floorplan layers paired with their visual style (bottom-to-top
    /// order, active layer last so its walls and handles sit on top).
    ///
    /// - In `PcbMode::Floorplan`, the active layer uses [`FloorplanRenderStyle::Full`]
    ///   while any explicitly toggled-on secondary layers render as lightweight
    ///   [`FloorplanRenderStyle::SecondaryGhost`] outlines/hatches (never stacked solid fills).
    /// - In `PcbMode::Layout`, when `layout_reference` is `Outlines` or `Corridors`,
    ///   the active layer (plus any explicitly enabled layers) renders as non-obstructive
    ///   dashed reference outlines/corridors so copper stays crystal clear.
    fn floorplan_paint_layers_2d(&self) -> Vec<(CopperLayer, FloorplanRenderStyle)> {
        match self.mode {
            PcbMode::Floorplan => self
                .visible_floorplan_layers()
                .into_iter()
                .map(|layer| {
                    let style = if layer == self.layer {
                        FloorplanRenderStyle::Full
                    } else {
                        FloorplanRenderStyle::SecondaryGhost
                    };
                    (layer, style)
                })
                .collect(),
            PcbMode::Layout => {
                let ref_style = match self.floorplan.layout_reference {
                    LayoutPlanOverlay::Off => None,
                    LayoutPlanOverlay::Outlines => Some(FloorplanRenderStyle::ReferenceOutlines),
                    LayoutPlanOverlay::Corridors => Some(FloorplanRenderStyle::ReferenceCorridors),
                };
                if let Some(style) = ref_style {
                    let mut layers = self.visible_floorplan_layers();
                    if !layers.contains(&self.layer) {
                        layers.push(self.layer);
                    }
                    layers.into_iter().map(|layer| (layer, style)).collect()
                } else {
                    self.visible_floorplan_layers()
                        .into_iter()
                        .map(|layer| {
                            let style = if layer == self.layer {
                                FloorplanRenderStyle::Full
                            } else {
                                FloorplanRenderStyle::SecondaryGhost
                            };
                            (layer, style)
                        })
                        .collect()
                }
            }
            PcbMode::ThreeD => Vec::new(),
        }
    }

    fn build_floorplan_paint_ctx_2d<'a>(
        &'a self,
        view: &'a BoardView,
        painter: &'a egui::Painter,
        style: FloorplanRenderStyle,
        canvas_clear: Option<egui::Rect>,
        drag_preview: Option<&'a DragPreview>,
        proposal_preview: Option<&'a ProposalPreview>,
    ) -> FloorplanPaintCtx<'a> {
        let mut ctx = FloorplanPaintCtx::new(view, painter, 0.0);
        ctx.color_mode = self.floorplan.color_mode;
        ctx.render_style = style;
        ctx.peel_hatch = false;
        ctx.show_handles = self.mode == PcbMode::Floorplan && style == FloorplanRenderStyle::Full;
        ctx.show_power_tree = self.floorplan.show_power_tree;
        ctx.show_rough_parts =
            self.mode == PcbMode::Floorplan && style == FloorplanRenderStyle::Full;
        ctx.hovered = self.floorplan.effective_hovered_id();
        ctx.selected = self.floorplan.selected.map(FloorplanSelection::id);
        ctx.selected_block = self.block;
        ctx.editing_block_outline = self.blocks.editing_outline;
        ctx.selected_power_rail = self.floorplan.selected_power_rail();
        ctx.label_bounds = canvas_clear;
        ctx.drag_preview = drag_preview;
        ctx.proposal_preview = proposal_preview;
        ctx
    }

    /// **Pass 1 (Underlay):** Paint translucent floorplan fills, `KeepClear` red
    /// hatches, corridor lane ribbons, and complex-polygon layout block tints
    /// RIGHT AFTER the board outline + grid and BEFORE pads, copper, silkscreen,
    /// courtyards, and placed part bodies.
    pub(super) fn paint_floorplan_underlay_2d(
        &self,
        painter: &egui::Painter,
        view: BoardView,
        project: &Project,
    ) {
        if project.floorplan.is_empty() && project.blocks.is_empty() {
            return;
        }
        let layers = self.floorplan_paint_layers_2d();
        if layers.is_empty() {
            return;
        }
        let drag_preview = self
            .floorplan
            .drag
            .as_ref()
            .map(FloorplanDrag::preview)
            .or_else(|| self.block_drag_preview());
        let proposal_preview = self.active_proposal_preview(project);
        for (layer, style) in layers {
            let ctx = self.build_floorplan_paint_ctx_2d(
                &view,
                painter,
                style,
                None,
                drag_preview.as_ref(),
                proposal_preview.as_ref(),
            );
            paint_floorplan_layer_underlay(project, layer, &ctx);
        }
    }

    /// **Pass 2 (Overlay + Unified Top-Most Labels):** Paint crisp area borders,
    /// shared walls/handles, complex-polygon block dash-dot borders, unplaced
    /// rough part ghosts, active power-tree lines, drag/proposal previews, and
    /// ONE unified collision-free top-most label pass AFTER all placed parts.
    pub(super) fn paint_floorplan_overlay_2d(
        &self,
        painter: &egui::Painter,
        view: BoardView,
        project: &Project,
        canvas_clear: egui::Rect,
    ) {
        if project.floorplan.is_empty() && project.blocks.is_empty() {
            return;
        }
        let layers = self.floorplan_paint_layers_2d();
        if layers.is_empty() {
            return;
        }
        let drag_preview = self
            .floorplan
            .drag
            .as_ref()
            .map(FloorplanDrag::preview)
            .or_else(|| self.block_drag_preview());
        let proposal_preview = self.active_proposal_preview(project);

        // 2a. Crisp borders, corridors, walls, handles, blocks, rough ghosts & previews.
        for &(layer, style) in &layers {
            let ctx = self.build_floorplan_paint_ctx_2d(
                &view,
                painter,
                style,
                Some(canvas_clear),
                drag_preview.as_ref(),
                proposal_preview.as_ref(),
            );
            paint_floorplan_layer_overlay(project, layer, &ctx);
        }

        // 2b. Unified top-most label pass: active layer first so its pills win
        // screen-space collision avoidance over secondary ghost layers.
        let mut placed_rects = Vec::new();
        for &(layer, style) in layers.iter().rev() {
            let ctx = self.build_floorplan_paint_ctx_2d(
                &view,
                painter,
                style,
                Some(canvas_clear),
                drag_preview.as_ref(),
                proposal_preview.as_ref(),
            );
            paint_floorplan_layer_labels(project, layer, &ctx, &mut placed_rects);
        }
    }

    /// Hit-test visible floorplan overlays and layout blocks in 2D, topmost visible layer first.
    pub(super) fn hit_floorplan_2d(
        &self,
        project: &Project,
        view: BoardView,
        pointer: Pos2,
    ) -> Option<FloorplanHit> {
        if project.floorplan.is_empty() && project.blocks.is_empty() {
            return None;
        }
        let layers = self.visible_floorplan_layers();
        for layer in layers.into_iter().rev() {
            if let Some(hit) = hit_test_floorplan(project, layer, &view, 0.0, pointer) {
                return Some(hit);
            }
        }
        if self.mode == PcbMode::Floorplan
            && let Some(id) = hit_test_block(project, &view, 0.0, pointer, 6.0)
        {
            return Some(FloorplanHit::Block { id });
        }
        None
    }

    /// Start dragging a floorplan corner, shared edge, corridor, or rough part.
    pub(super) fn start_floorplan_drag(
        &mut self,
        ctx: &egui::Context,
        project: &Project,
        hit: FloorplanHit,
        at: Point,
    ) {
        self.floorplan.selected = Some(FloorplanSelection::from_hit(hit));
        self.floorplan.live_notes = None;
        let board = project.board();
        match hit {
            FloorplanHit::Corner { layer, id } => {
                let Some(lm) = project.floorplan.layer(layer) else {
                    return;
                };
                if lm
                    .edges
                    .iter()
                    .any(|e| e.locked && (e.start == id || e.end == id))
                {
                    kit::toast::post(
                        ctx,
                        Level::Warning,
                        "Corner is held by a locked edge; unlock the edge to move it",
                        Vec::new(),
                    );
                    return;
                }
                let Some(corner) = lm.corner(id) else {
                    return;
                };
                let Some(pt) = resolve_corner_on_board(&board, &corner.position) else {
                    return;
                };
                let orig_mm = pt.to_mm_f64();
                self.floorplan.drag = Some(FloorplanDrag::Corner {
                    layer,
                    corner: id,
                    orig_pos: corner.position.clone(),
                    current_mm: orig_mm,
                    last_valid: CornerTarget::from(corner.position.clone()),
                    blocked: false,
                });
            }
            FloorplanHit::Edge { layer, id } => {
                let Some(lm) = project.floorplan.layer(layer) else {
                    return;
                };
                let Some(edge) = lm.edge(id) else {
                    return;
                };
                if edge.locked {
                    kit::toast::post(
                        ctx,
                        Level::Warning,
                        "Edge is locked; unlock it in the Plan card to move it",
                        Vec::new(),
                    );
                    return;
                }
                let Some(poly) = edge_polyline_on_board(&board, lm, edge) else {
                    return;
                };
                let first = poly.first().map_or(at, |p| p.to_mm_f64());
                let last = poly.last().map_or(at, |p| p.to_mm_f64());
                let orig_mid_mm = [(first[0] + last[0]) * 0.5, (first[1] + last[1]) * 0.5];
                let orig_bends_mm: Vec<[f64; 2]> =
                    edge.bends.iter().map(|b| b.to_mm_f64()).collect();
                let orig_bends_pm: Vec<PointMm> = edge.bends.iter().copied().map(PointMm).collect();
                self.floorplan.drag = Some(FloorplanDrag::Edge {
                    layer,
                    edge: id,
                    grab_mm: at,
                    orig_bends: edge.bends.clone(),
                    orig_mid_mm,
                    current_bends_mm: orig_bends_mm,
                    last_valid_bends: orig_bends_pm,
                    blocked: false,
                });
            }
            FloorplanHit::Corridor { layer, id } => {
                let Some(lm) = project.floorplan.layer(layer) else {
                    return;
                };
                let Some(corr) = lm.corridor(id) else {
                    return;
                };
                let orig_spine_mm: Vec<[f64; 2]> =
                    corr.spine.iter().map(|p| p.to_mm_f64()).collect();
                let orig_spine_pm: Vec<PointMm> = corr.spine.iter().copied().map(PointMm).collect();
                self.floorplan.drag = Some(FloorplanDrag::Corridor {
                    layer,
                    corridor: id,
                    grab_mm: at,
                    orig_spine: corr.spine.clone(),
                    current_spine_mm: orig_spine_mm,
                    width_mm: corr.width_nm.to_mm_f64(),
                    last_valid_spine: orig_spine_pm,
                    blocked: false,
                });
            }
            FloorplanHit::RoughPart { instance } => {
                let Some(rp) = project
                    .floorplan
                    .rough_positions
                    .iter()
                    .find(|r| r.instance == instance)
                else {
                    return;
                };
                self.floorplan.drag = Some(FloorplanDrag::RoughPart {
                    instance,
                    side: rp.side,
                    rotation: rp.rotation_mdeg,
                    grab_mm: at,
                    orig_pos: rp.position,
                    current_mm: rp.position.to_mm_f64(),
                    last_valid_pos: rp.position,
                    blocked: false,
                });
            }
            FloorplanHit::Block { id } => {
                self.select_block(id);
                if let Err(why) = self.start_block_drag(project, id, at) {
                    kit::toast::post(ctx, Level::Warning, why, Vec::new());
                }
            }
            FloorplanHit::Area { .. } => {}
        }
    }

    /// Update an active floorplan drag, validating the candidate against board
    /// bounds, locked edges, and non-crossing invariants (Decision 34) and
    /// recomputing live `plan.notes` on every valid step.
    pub(super) fn update_floorplan_drag(&mut self, project: &Project, at: Point) {
        let Some(drag) = self.floorplan.drag.as_mut() else {
            return;
        };
        let board = project.board();
        match drag {
            FloorplanDrag::Corner {
                layer,
                corner,
                current_mm,
                last_valid,
                blocked,
                ..
            } => {
                let snapped = snap(at);
                let Some(pt_nm) = point_nm_from_mm(snapped) else {
                    *blocked = true;
                    return;
                };
                let pos = project_onto_board_edge(&board, pt_nm, BOARD_EDGE_SNAP_MM)
                    .unwrap_or(CornerPosition::Free { at: pt_nm });
                let target = CornerTarget::from(pos.clone());
                let resolved_mm =
                    resolve_corner_on_board(&board, &pos).map_or(snapped, |p| p.to_mm_f64());
                let cmd = PlanCommand::CornerMove {
                    layer: *layer,
                    corner: *corner,
                    position: target.clone(),
                };
                let mut candidate = project.clone();
                if sparksmith_core::plan::apply(&mut candidate, cmd).is_ok() {
                    *last_valid = target;
                    *current_mm = resolved_mm;
                    *blocked = false;
                    self.floorplan.live_notes = Some(evaluate_notes(&candidate));
                } else {
                    *blocked = true;
                }
            }
            FloorplanDrag::Edge {
                layer,
                edge,
                grab_mm,
                orig_bends,
                orig_mid_mm,
                current_bends_mm,
                last_valid_bends,
                blocked,
            } => {
                let delta = [at[0] - grab_mm[0], at[1] - grab_mm[1]];
                let candidate_mm: Vec<[f64; 2]> = if orig_bends.is_empty() {
                    vec![snap([orig_mid_mm[0] + delta[0], orig_mid_mm[1] + delta[1]])]
                } else {
                    orig_bends
                        .iter()
                        .map(|b| {
                            let bm = b.to_mm_f64();
                            snap([bm[0] + delta[0], bm[1] + delta[1]])
                        })
                        .collect()
                };
                let Some(candidate_pm): Option<Vec<PointMm>> =
                    candidate_mm.iter().map(|&p| point_mm_from_f64(p)).collect()
                else {
                    *blocked = true;
                    return;
                };
                let cmd = PlanCommand::EdgeReshape {
                    layer: *layer,
                    edge: *edge,
                    bends: candidate_pm.clone(),
                };
                let mut candidate = project.clone();
                if sparksmith_core::plan::apply(&mut candidate, cmd).is_ok() {
                    *last_valid_bends = candidate_pm;
                    *current_bends_mm = candidate_mm;
                    *blocked = false;
                    self.floorplan.live_notes = Some(evaluate_notes(&candidate));
                } else {
                    *blocked = true;
                }
            }
            FloorplanDrag::Corridor {
                layer,
                corridor,
                grab_mm,
                orig_spine,
                current_spine_mm,
                last_valid_spine,
                blocked,
                ..
            } => {
                let delta = [at[0] - grab_mm[0], at[1] - grab_mm[1]];
                let candidate_mm: Vec<[f64; 2]> = orig_spine
                    .iter()
                    .map(|p| {
                        let pm = p.to_mm_f64();
                        snap([pm[0] + delta[0], pm[1] + delta[1]])
                    })
                    .collect();
                let Some(candidate_pm): Option<Vec<PointMm>> =
                    candidate_mm.iter().map(|&p| point_mm_from_f64(p)).collect()
                else {
                    *blocked = true;
                    return;
                };
                let cmd = PlanCommand::CorridorReshape {
                    layer: *layer,
                    corridor: *corridor,
                    spine: candidate_pm.clone(),
                    width: None,
                };
                let mut candidate = project.clone();
                if sparksmith_core::plan::apply(&mut candidate, cmd).is_ok() {
                    *last_valid_spine = candidate_pm;
                    *current_spine_mm = candidate_mm;
                    *blocked = false;
                    self.floorplan.live_notes = Some(evaluate_notes(&candidate));
                } else {
                    *blocked = true;
                }
            }
            FloorplanDrag::RoughPart {
                instance,
                side,
                rotation,
                grab_mm,
                orig_pos,
                current_mm,
                last_valid_pos,
                blocked,
            } => {
                let delta = [at[0] - grab_mm[0], at[1] - grab_mm[1]];
                let orig = orig_pos.to_mm_f64();
                let target_mm = snap([orig[0] + delta[0], orig[1] + delta[1]]);
                let Some(target_nm) = point_nm_from_mm(target_mm) else {
                    *blocked = true;
                    return;
                };
                let cmd = PlanCommand::RoughPlace {
                    instances: Vec::new(),
                    explicit: vec![RoughPosition {
                        instance: *instance,
                        side: *side,
                        position: target_nm,
                        rotation_mdeg: *rotation,
                    }],
                };
                let mut candidate = project.clone();
                if sparksmith_core::plan::apply(&mut candidate, cmd).is_ok() {
                    *last_valid_pos = target_nm;
                    *current_mm = target_mm;
                    *blocked = false;
                    self.floorplan.live_notes = Some(evaluate_notes(&candidate));
                } else {
                    *blocked = true;
                }
            }
        }
    }

    /// Commit an active floorplan drag as ONE `Operation::Plan(...)` = 1 undo step.
    pub(super) fn finish_floorplan_drag(&mut self) -> Option<Operation> {
        self.floorplan.live_notes = None;
        let drag = self.floorplan.drag.take()?;
        match drag {
            FloorplanDrag::Corner {
                layer,
                corner,
                orig_pos,
                last_valid,
                ..
            } => {
                if CornerPosition::from(last_valid.clone()) == orig_pos {
                    None
                } else {
                    Some(Operation::Plan(PlanCommand::CornerMove {
                        layer,
                        corner,
                        position: last_valid,
                    }))
                }
            }
            FloorplanDrag::Edge {
                layer,
                edge,
                orig_bends,
                last_valid_bends,
                ..
            } => {
                let new_nm: Vec<PointNm> = last_valid_bends.iter().map(|p| p.0).collect();
                if new_nm == orig_bends {
                    None
                } else {
                    Some(Operation::Plan(PlanCommand::EdgeReshape {
                        layer,
                        edge,
                        bends: last_valid_bends,
                    }))
                }
            }
            FloorplanDrag::Corridor {
                layer,
                corridor,
                orig_spine,
                last_valid_spine,
                ..
            } => {
                let new_nm: Vec<PointNm> = last_valid_spine.iter().map(|p| p.0).collect();
                if new_nm == orig_spine {
                    None
                } else {
                    Some(Operation::Plan(PlanCommand::CorridorReshape {
                        layer,
                        corridor,
                        spine: last_valid_spine,
                        width: None,
                    }))
                }
            }
            FloorplanDrag::RoughPart {
                instance,
                side,
                rotation,
                orig_pos,
                last_valid_pos,
                ..
            } => {
                if last_valid_pos == orig_pos {
                    None
                } else {
                    Some(Operation::Plan(PlanCommand::RoughPlace {
                        instances: Vec::new(),
                        explicit: vec![RoughPosition {
                            instance,
                            side,
                            position: last_valid_pos,
                            rotation_mdeg: rotation,
                        }],
                    }))
                }
            }
        }
    }

    /// Cancel an active floorplan drag without committing anything.
    pub(super) fn cancel_floorplan_drag(&mut self) {
        self.floorplan.drag = None;
        self.floorplan.live_notes = None;
    }

    /// Right-column Plan subject card, armed automatically when `self.mode == PcbMode::Floorplan`.
    pub(super) fn plan_card_slot(
        &mut self,
        ui: &mut Ui,
        engine: &Engine,
    ) -> CardResponse<Operation> {
        let inspector = Inspector {
            header: crate::shell::Header::new("polygon", "Floorplan", "Plan"),
            subject: egui::Id::unique("pcb-floorplan-card"),
            footer: false,
            issues: None,
        };
        // Clear per-frame hover states before rendering card rows.
        self.floorplan.hovered_card = None;
        self.floorplan.card_preview_proposal = None;
        kit::card::card(ui, &inspector, |ui, region| match region {
            Region::Body => self.plan_card_body(ui, engine),
            Region::Footer => None,
        })
    }

    /// Synchronously compute L5 Top-3 placement options for `project` at
    /// `revision` and cache them in the Floorplan card.
    #[cfg(any(test, target_arch = "wasm32"))]
    pub fn compare_placement_options_now(
        &mut self,
        project: &Project,
        revision: u64,
    ) -> Result<usize, String> {
        let result = sample_placements(project, &SamplePlacementsRequest::default(), None)
            .map_err(|e| e.to_string())?;
        let count = result.options.len();
        self.floorplan.l5_options = Some((revision, result));
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.floorplan.l5_worker = None;
        }
        Ok(count)
    }

    /// Poll any in-flight background L5 3-option sampling job and discard
    /// stale results only when a real document edit advanced content revision
    /// (background fill stores must not discard finished placement options; `PE-1`).
    fn poll_l5_options(&mut self, ctx: &egui::Context, engine: &Engine) {
        if let Some((rev, _)) = &self.floorplan.l5_options
            && !engine.still_at(*rev)
        {
            self.floorplan.l5_options = None;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some((rev, rx)) = self.floorplan.l5_worker.take() {
            if !engine.still_at(rev) {
                return;
            }
            match rx.try_recv() {
                Ok(Ok(res)) => {
                    if res.options.is_empty() {
                        kit::toast::post(
                            ctx,
                            Level::Info,
                            "No movable parts available to compare placement options",
                            Vec::new(),
                        );
                    } else {
                        self.floorplan.l5_options = Some((engine.revision(), res));
                    }
                }
                Ok(Err(err)) => {
                    kit::toast::post(ctx, Level::Warning, err, Vec::new());
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.floorplan.l5_worker = Some((rev, rx));
                    ctx.request_repaint_after(std::time::Duration::from_millis(40));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = ctx;
    }

    fn start_l5_options_sampling(&mut self, ctx: &egui::Context, project: &Project, revision: u64) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let (tx, rx) = std::sync::mpsc::channel();
            let proj = project.clone();
            let wake = ctx.clone();
            std::thread::spawn(move || {
                let res = sample_placements(&proj, &SamplePlacementsRequest::default(), None)
                    .map_err(|e| e.to_string());
                let _ = tx.send(res);
                wake.request_repaint();
            });
            self.floorplan.l5_worker = Some((revision, rx));
            ctx.request_repaint_after(std::time::Duration::from_millis(40));
        }
        #[cfg(target_arch = "wasm32")]
        {
            if let Err(err) = self.compare_placement_options_now(project, revision) {
                kit::toast::post(ctx, Level::Warning, err, Vec::new());
            }
        }
    }

    fn plan_card_body(&mut self, ui: &mut Ui, engine: &Engine) -> Option<Operation> {
        let project = engine.project();
        let revision = engine.revision();
        self.poll_l5_options(ui.ctx(), engine);
        let mut op: Option<Operation> = None;

        // 1. Header & Mode Controls + Quick Actions + Manual Authoring
        kit::section(ui, "plan-controls", "Plan", true, None, |ui| {
            let color_options = [
                (FloorplanColorMode::Function, "Function".to_owned()),
                (FloorplanColorMode::LayerPastel, "Layer pastel".to_owned()),
            ];
            kit::choice_row(
                ui,
                "Colours",
                &mut self.floorplan.color_mode,
                &color_options,
            );
            kit::check_row(
                ui,
                "Power tree overlay",
                &mut self.floorplan.show_power_tree,
            );
            ui.horizontal(|ui| {
                let has_unplaced = project
                    .instances
                    .iter()
                    .any(|i| project.placement_of(i.id).is_none());
                if ui_kit::button(ui, "Rough place", Button::Enabled(has_unplaced))
                    .on_hover_text(
                        "Place unplaced parts roughly according to floorplan areas and intents",
                    )
                    .on_disabled_hover_text(
                        "Every part is placed; rough place works on unplaced parts. Assign \
                         placed parts to an area and use Place parts",
                    )
                    .clicked()
                {
                    op = Some(Operation::Plan(PlanCommand::RoughPlace {
                        instances: Vec::new(),
                        explicit: Vec::new(),
                    }));
                }

                // Parts and blocks assigned to an area count as planned
                // (Beta.2 QA BUG-S3-06), as rough positions and intents do.
                let can_place = !project.floorplan.rough_positions.is_empty()
                    || !project.floorplan.intents.is_empty()
                    || has_area_members(project);
                if ui_kit::button(ui, "Place parts", Button::Enabled(can_place))
                    .on_hover_text(
                        "Place parts at their rough positions and intents, and move unlocked \
                         parts assigned to an area into it, in one undo step",
                    )
                    .clicked()
                {
                    let request = PlaceRequest {
                        relocate_unlocked: true,
                        ..PlaceRequest::default()
                    };
                    match plan_legal_placement(project, &request) {
                        Ok(plan) if plan.operations.is_empty() => {
                            kit::toast::post(
                                ui.ctx(),
                                Level::Info,
                                "All planned parts are already legally placed",
                                Vec::new(),
                            );
                        }
                        Ok(plan) => {
                            let mut ops: Vec<Operation> =
                                plan.operations.into_iter().map(Operation::Layout).collect();
                            if ops.len() == 1 {
                                op = ops.pop();
                            } else {
                                self.floorplan.pending_batch = Some((
                                    format!("Placed {} parts from floorplan", ops.len()),
                                    ops,
                                ));
                            }
                        }
                        Err(err) => {
                            kit::toast::post(ui.ctx(), Level::Warning, err.to_string(), Vec::new());
                        }
                    }
                }

                let can_route = !project.placements.is_empty();
                if ui_kit::button(ui, "SparkRoute", Button::Enabled(can_route))
                    .on_hover_text(
                        "Run SparkRoute autorouting following floorplan corridors and areas",
                    )
                    .clicked()
                {
                    self.floorplan.pending_autoroute = Some(AutorouteBrief {
                        prefer_floorplan: true,
                        allow_pin_swap: self.allow_pin_swap_autoroute,
                        ..AutorouteBrief::default()
                    });
                }
            });
            kit::check_row(ui, "Allow pin-swap", &mut self.allow_pin_swap_autoroute);
            ui.horizontal(|ui| {
                #[cfg(not(target_arch = "wasm32"))]
                let sampling = self.floorplan.l5_worker.is_some();
                #[cfg(target_arch = "wasm32")]
                let sampling = false;
                let can_compare = !project.instances.is_empty() && !sampling;
                let compare_label = if sampling {
                    "Sampling…"
                } else {
                    "Compare 3 Options"
                };
                if ui_kit::button(ui, compare_label, Button::Enabled(can_compare))
                    .on_hover_text(
                        "Generate 3 diverse legal placement options (respecting locked parts & blocks) and compare metrics before applying",
                    )
                    .clicked()
                    && can_compare
                {
                    self.start_l5_options_sampling(ui.ctx(), project, revision);
                }

                if ui_kit::button(
                    ui,
                    "Check suggestions",
                    Button::Enabled(!project.floorplan.is_empty()),
                )
                .on_hover_text("Inspect the floorplan for fixable bottlenecks and record proposals")
                .clicked()
                {
                    let suggestions = suggest_proposals(project);
                    let mut ops = Vec::new();
                    for req in suggestions {
                        let dup = project.floorplan.proposals.iter().any(|existing| {
                            existing.status == ProposalStatus::Open
                                && existing.summary == req.summary
                                && existing.operations == req.operations
                        });
                        if !dup {
                            ops.push(Operation::Plan(PlanCommand::Propose {
                                kind: req.kind,
                                summary: req.summary,
                                operations: req.operations,
                                notes_answered: req.notes_answered,
                                rationale: req.rationale,
                            }));
                        }
                    }
                    if ops.is_empty() {
                        kit::toast::post(
                            ui.ctx(),
                            Level::Info,
                            "No new floorplan suggestions found",
                            Vec::new(),
                        );
                    } else if ops.len() == 1 {
                        op = ops.pop();
                    } else {
                        let count = ops.len();
                        self.floorplan.pending_batch =
                            Some((format!("Recorded {count} floorplan suggestions"), ops));
                    }
                }
            });

            // Manual floorplan authoring controls (+ Add Area / + Add Corridor / + Add Power Rail)
            kit::rule(ui);
            ui.horizontal(|ui| {
                let area_open = matches!(self.floorplan.author_form, Some(AuthorForm::Area { .. }));
                if ui_kit::button(
                    ui,
                    "+ Add Area",
                    if area_open {
                        Button::SmallSelected
                    } else {
                        Button::Small
                    },
                )
                .on_hover_text("Add a new draggable polygon area to the floorplan")
                .clicked()
                {
                    self.floorplan.author_form = if area_open {
                        None
                    } else {
                        Some(AuthorForm::Area {
                            name: next_free_area_name(project, self.layer),
                            function: "power".into(),
                            layer: self.layer,
                        })
                    };
                }

                let corr_open = matches!(
                    self.floorplan.author_form,
                    Some(AuthorForm::Corridor { .. })
                );
                if ui_kit::button(
                    ui,
                    "+ Add Corridor",
                    if corr_open {
                        Button::SmallSelected
                    } else {
                        Button::Small
                    },
                )
                .on_hover_text("Add a new routing corridor with draggable spine handles")
                .clicked()
                {
                    self.floorplan.author_form = if corr_open {
                        None
                    } else {
                        Some(AuthorForm::Corridor {
                            name: next_free_corridor_name(project, self.layer),
                            layer: self.layer,
                            width_mm: 1.5,
                            crossing: CrossingPolicy::AllowByVia,
                            target: CorridorTargetChoice::None,
                        })
                    };
                }
            });
            ui.horizontal(|ui| {
                let has_nets = !project.nets.is_empty();
                let power_open = matches!(
                    self.floorplan.author_form,
                    Some(AuthorForm::PowerRail { .. })
                );
                let power_style = if !has_nets {
                    Button::Enabled(false)
                } else if power_open {
                    Button::SmallSelected
                } else {
                    Button::Small
                };
                if ui_kit::button(ui, "+ Add Power Rail", power_style)
                    .on_hover_text("Plan a power rail carrier or plane layer")
                    .on_disabled_hover_text(
                        "Add nets on the schematic before planning a power rail",
                    )
                    .clicked()
                    && has_nets
                {
                    self.floorplan.author_form = if power_open {
                        None
                    } else {
                        let nets = sorted_power_rail_nets(project);
                        let default_net = nets.first().map_or(0, |(id, _)| *id);
                        let default_layer = project
                            .stackup
                            .layers()
                            .into_iter()
                            .find(|l| matches!(l, CopperLayer::Inner(_)))
                            .unwrap_or(CopperLayer::Bottom);
                        Some(AuthorForm::PowerRail {
                            net: default_net,
                            layer: default_layer,
                            as_plane: true,
                            voltage_text: String::new(),
                        })
                    };
                }
            });

            if let Some(created) = self.render_author_form(ui, project) {
                op = Some(created);
            }
        });

        // 1b. L5 3-Option Placement Picker cards (Option A / Option B / Option C)
        if let Some(l5_op) = self.render_l5_options_section(ui, engine) {
            op = Some(l5_op);
        }

        // 2. Selected element properties
        if let Some(sel) = self.floorplan.selected
            && let Some(sel_op) = self.plan_selected_section(ui, project, sel)
        {
            op = Some(sel_op);
        }

        // 3. Areas on visible layers (or all layers if none visible)
        let visible_layers = self.visible_floorplan_layers();
        let all_areas: Vec<(CopperLayer, &PlanArea)> = project
            .floorplan
            .layers
            .iter()
            .filter(|lm| visible_layers.is_empty() || visible_layers.contains(&lm.layer))
            .flat_map(|lm| lm.areas.iter().map(move |a| (lm.layer, a)))
            .collect();
        let area_count = all_areas.len();
        kit::section(ui, "plan-areas", "Areas", true, Some(area_count), |ui| {
            if all_areas.is_empty() {
                kit::note(ui, "No floorplan areas on visible layers.");
            } else {
                let board = project.board();
                for (layer, area) in &all_areas {
                    let selected = self.floorplan.selected
                        == Some(FloorplanSelection::Area {
                            layer: *layer,
                            id: area.id,
                        });
                    let layer_tag = layer.name();
                    let name_parts = [area.name.as_str(), layer_tag.as_str()];
                    let area_text = project
                        .floorplan
                        .layer(*layer)
                        .and_then(|lm| loop_polygon_on_board(&board, lm, &area.boundary))
                        .map_or_else(String::new, |ring| {
                            format!("{:.1} cm²", polygon_area_mm2(&ring) / 100.0)
                        });
                    let mut row = ItemRow::new(&name_parts, 56.0);
                    row.selected = selected;
                    row.selectable = true;
                    let (resp, _) = kit::item_row(ui, &row, |ui| {
                        kit::note_line(ui, &area_text);
                    });
                    if resp.hovered {
                        self.floorplan.hovered_card = Some(area.id);
                    }
                    if resp.clicked {
                        self.floorplan.selected = Some(FloorplanSelection::Area {
                            layer: *layer,
                            id: area.id,
                        });
                    }
                }
            }
        });

        // 4. Corridors & Fast lanes
        let all_corridors: Vec<(CopperLayer, &PlanCorridor)> = project
            .floorplan
            .layers
            .iter()
            .filter(|lm| visible_layers.is_empty() || visible_layers.contains(&lm.layer))
            .flat_map(|lm| lm.corridors.iter().map(move |c| (lm.layer, c)))
            .collect();
        let corr_count = all_corridors.len();
        kit::section(
            ui,
            "plan-corridors",
            "Corridors & Fast lanes",
            true,
            Some(corr_count),
            |ui| {
                if all_corridors.is_empty() {
                    kit::note(ui, "No corridors on visible layers.");
                } else {
                    for (layer, corr) in &all_corridors {
                        let selected = self.floorplan.selected
                            == Some(FloorplanSelection::Corridor {
                                layer: *layer,
                                id: corr.id,
                            });
                        let layer_tag = layer.name();
                        let name_parts = [corr.name.as_str(), layer_tag.as_str()];
                        let width_text = format!("{:.2} mm", corr.width_nm.to_mm_f64());
                        let mut row = ItemRow::new(&name_parts, 56.0);
                        row.selected = selected;
                        row.selectable = true;
                        if corr.fast_lane {
                            row.badge = Some((Level::Info, "Fast lane"));
                        }
                        let (resp, _) = kit::item_row(ui, &row, |ui| {
                            kit::note_line(ui, &width_text);
                        });
                        if resp.hovered {
                            self.floorplan.hovered_card = Some(corr.id);
                        }
                        if resp.clicked {
                            self.floorplan.selected = Some(FloorplanSelection::Corridor {
                                layer: *layer,
                                id: corr.id,
                            });
                        }
                    }
                }
            },
        );

        // 5. Power rails
        let power_count = project.floorplan.power.len();
        kit::section(
            ui,
            "plan-power",
            "Power rails",
            !project.floorplan.power.is_empty(),
            Some(power_count),
            |ui| {
                if project.floorplan.power.is_empty() {
                    kit::note(ui, "No power distribution rails planned.");
                } else {
                    for rail in &project.floorplan.power {
                        let net_name = project.net_name(rail.net);
                        let volt = format_voltage(rail.voltage_mv);
                        let name_parts = [net_name];
                        let mut row = ItemRow::new(&name_parts, 64.0);
                        row.selected = self.floorplan.selected
                            == Some(FloorplanSelection::PowerRail { net: rail.net });
                        row.selectable = true;
                        let (resp, _) = kit::item_row(ui, &row, |ui| {
                            kit::note_line(ui, &volt);
                        });
                        if resp.hovered {
                            self.floorplan.hovered_card = Some(rail.net);
                        }
                        if resp.clicked {
                            self.floorplan.selected =
                                Some(FloorplanSelection::PowerRail { net: rail.net });
                            self.highlighted = Some(rail.net);
                        }
                    }
                }
            },
        );

        // 6. Open Proposals
        let open_proposals: Vec<&PlanProposal> = project
            .floorplan
            .proposals
            .iter()
            .filter(|p| p.status == ProposalStatus::Open)
            .collect();
        let prop_count = open_proposals.len();
        kit::section(
            ui,
            "plan-proposals",
            "Open proposals",
            !open_proposals.is_empty(),
            Some(prop_count),
            |ui| {
                if open_proposals.is_empty() {
                    kit::note(ui, "No open proposals.");
                } else {
                    for proposal in &open_proposals {
                        let scope = ui.push_id(("plan-proposal", proposal.id), |ui| {
                            kit::value_row(
                                ui,
                                proposal_kind_badge(proposal.kind),
                                &proposal.summary,
                            );
                            for metric in &proposal.metrics {
                                kit::note_line(
                                    ui,
                                    &format!(
                                        "{}: {} → {}",
                                        metric.label, metric.before, metric.after
                                    ),
                                );
                            }
                            let mut chosen = None;
                            ui.horizontal(|ui| {
                                if ui_kit::button(ui, "Accept", Button::Primary).clicked() {
                                    chosen = Some(DecisionOutcome::Accepted);
                                }
                                if ui_kit::button(ui, "Decline", Button::Small).clicked() {
                                    chosen = Some(DecisionOutcome::Declined);
                                }
                            });
                            chosen
                        });
                        if ui.rect_contains_pointer(scope.response.rect) {
                            self.floorplan.card_preview_proposal = Some(proposal.id);
                        }
                        if let Some(outcome) = scope.inner {
                            op = Some(Operation::Plan(PlanCommand::Decide {
                                proposal: proposal.id,
                                outcome,
                                replaced_by: None,
                                by: "person".into(),
                                note: String::new(),
                            }));
                        }
                        kit::rule(ui);
                    }
                }
            },
        );

        // 7. Plan Notes (live during drags & after edits)
        let notes_report = self.floorplan.notes_for(project, revision).clone();
        let summary_text = format!(
            "{} fits · {} short · {} not estimated",
            notes_report.summary.fits,
            notes_report.summary.short,
            notes_report.summary.not_estimated
        );
        kit::section(
            ui,
            "plan-notes",
            "Plan notes",
            true,
            Some(notes_report.notes.len()),
            |ui| {
                kit::note(ui, &summary_text);
                if notes_report.notes.is_empty() {
                    kit::hint(
                        ui,
                        "Add areas, corridors, or power rails to see live capacity estimates.",
                        "",
                    );
                } else {
                    for note in &notes_report.notes {
                        let hovered = self.render_plan_note_row(ui, note);
                        if hovered && let Some(elem_id) = note.element_id {
                            self.floorplan.hovered_card = Some(elem_id);
                        }
                    }
                }
            },
        );

        op
    }

    fn plan_selected_section(
        &mut self,
        ui: &mut Ui,
        project: &Project,
        sel: FloorplanSelection,
    ) -> Option<Operation> {
        let mut op = None;
        let mut jump_net: Option<Id> = None;
        let mut jump_elem: Option<Id> = None;

        kit::section(
            ui,
            "plan-selected",
            "Selected",
            true,
            None,
            |ui| match sel {
                FloorplanSelection::Area { layer, id } => {
                    let Some(lm) = project.floorplan.layer(layer) else {
                        kit::note(ui, "Layer no longer present.");
                        return;
                    };
                    let Some(area) = lm.area(id) else {
                        kit::note(ui, "Area no longer present.");
                        return;
                    };
                    kit::value_row(ui, "Area", &area.name);
                    kit::value_row(ui, "Layer", &layer.name());
                    kit::value_row(ui, "Uses", &format_area_uses(&area.uses));
                    if let Some(func) = area.function.as_deref() {
                        kit::value_row(ui, "Function", func);
                    }
                    if !area.purpose.trim().is_empty() {
                        kit::value_row(ui, "Purpose", area.purpose.trim());
                    }
                    if let Some(r) = &area.rationale {
                        render_rationale_block(ui, project, r, &mut jump_net, &mut jump_elem);
                    }
                    if let Some(members) = area_members_rows(ui, project, &area.members) {
                        op = Some(Operation::Plan(PlanCommand::AreaEdit {
                            layer,
                            area: id,
                            name: None,
                            uses: None,
                            function: None,
                            members: Some(members),
                            pour_net: None,
                            purpose: None,
                            rationale: None,
                        }));
                    }
                }
                FloorplanSelection::Edge { layer, id } => {
                    let Some(lm) = project.floorplan.layer(layer) else {
                        kit::note(ui, "Layer no longer present.");
                        return;
                    };
                    let Some(edge) = lm.edge(id) else {
                        kit::note(ui, "Edge no longer present.");
                        return;
                    };
                    let kind = match edge.kind {
                        PlanEdgeKind::Interior => "Shared interior edge",
                        PlanEdgeKind::BoardOutline => "Board outline edge",
                    };
                    kit::value_row(ui, "Edge", kind);
                    kit::value_row(ui, "Layer", &layer.name());
                    let adj = adjacent_area_names(lm, edge);
                    if !adj.is_empty() {
                        kit::value_row(ui, "Areas", &adj.join(" · "));
                    }
                    let mut locked = edge.locked;
                    if kit::check_row(ui, "Lock edge", &mut locked) {
                        op = Some(Operation::Plan(PlanCommand::EdgeLock {
                            layer,
                            edges: vec![id],
                            locked,
                        }));
                    }
                }
                FloorplanSelection::Corner { layer, id } => {
                    let Some(lm) = project.floorplan.layer(layer) else {
                        kit::note(ui, "Layer no longer present.");
                        return;
                    };
                    let Some(corner) = lm.corner(id) else {
                        kit::note(ui, "Corner no longer present.");
                        return;
                    };
                    let board = project.board();
                    kit::value_row(ui, "Corner", &corner_name(lm, id));
                    kit::value_row(ui, "Layer", &layer.name());
                    if let Some(pt) = resolve_corner_on_board(&board, &corner.position) {
                        let mm = pt.to_mm_f64();
                        kit::value_row(ui, "Position", &format!("{:.2}, {:.2} mm", mm[0], mm[1]));
                    }
                    if let CornerPosition::BoardEdge { edge, along_ppm } = &corner.position {
                        let pct = f64::from(*along_ppm) / 10_000.0;
                        kit::value_row(ui, "Anchor", &format!("{edge} ({pct:.1}%)"));
                    }
                    let locked = lm
                        .edges
                        .iter()
                        .any(|e| e.locked && (e.start == id || e.end == id));
                    if locked {
                        kit::hint(ui, "Held in place by an adjacent locked edge.", "");
                    }
                }
                FloorplanSelection::Corridor { layer, id } => {
                    let Some(lm) = project.floorplan.layer(layer) else {
                        kit::note(ui, "Layer no longer present.");
                        return;
                    };
                    let Some(corr) = lm.corridor(id) else {
                        kit::note(ui, "Corridor no longer present.");
                        return;
                    };
                    kit::value_row(
                        ui,
                        if corr.fast_lane {
                            "Fast lane"
                        } else {
                            "Corridor"
                        },
                        &corr.name,
                    );
                    kit::value_row(ui, "Layer", &layer.name());
                    kit::value_row(ui, "Width", &format!("{:.2} mm", corr.width_nm.to_mm_f64()));
                    if let Some(ref_layer) = corr.reference_layer {
                        kit::value_row(ui, "Reference", &ref_layer.name());
                    }
                    if let Some(r) = &corr.rationale {
                        render_rationale_block(ui, project, r, &mut jump_net, &mut jump_elem);
                    }
                }
                FloorplanSelection::Block { id } => {
                    let Some(block) = project.block(id) else {
                        kit::note(ui, "Block no longer present.");
                        return;
                    };
                    let has_custom = block.outline.len() >= 3;
                    let editing = self.blocks.editing_outline == Some(id);
                    kit::value_row(ui, "Block", &block.name);
                    kit::value_row(ui, "Parts", &block.members.len().to_string());
                    kit::value_row(
                        ui,
                        "Shape",
                        &if has_custom {
                            format!("Custom polygon ({} pts)", block.outline.len())
                        } else {
                            "Derived hull".to_owned()
                        },
                    );
                    let bp_status = if let Some(bp) = &block.blueprint {
                        format!(
                            "Own · {} poses · {} routes · {} vias",
                            bp.placements.len(),
                            bp.routes.len(),
                            bp.vias.len()
                        )
                    } else if let Some(link) = &block.template {
                        let tmpl = project
                            .block(link.template_block)
                            .map_or("Template", |b| b.name.as_str());
                        format!("Instance of {tmpl}")
                    } else {
                        "None".to_owned()
                    };
                    kit::value_row(ui, "Blueprint", &bp_status);
                    ui.horizontal_wrapped(|ui| {
                        let style = if editing {
                            Button::SmallSelected
                        } else {
                            Button::Enabled(!block.locked)
                        };
                        if ui_kit::button(ui, "Edit outline", style)
                            .on_hover_text(
                                "Edit complex block outline vertices directly on the floorplan",
                            )
                            .clicked()
                            && !block.locked
                            && let Some(edit_op) = self.toggle_block_outline_edit(project, id)
                        {
                            op = Some(edit_op);
                        }
                        if has_custom
                            && ui_kit::button(ui, "Reset to hull", Button::Enabled(!block.locked))
                                .on_hover_text("Revert custom block polygon back to derived hull")
                                .clicked()
                            && !block.locked
                        {
                            self.blocks.editing_outline = None;
                            self.blocks.outline_drag = None;
                            op = Some(Operation::Block(BlockCommand::SetOutline {
                                id,
                                outline: Vec::new(),
                            }));
                        }
                    });
                }
                FloorplanSelection::RoughPart { instance } => {
                    let designator = project
                        .instance(instance)
                        .map_or_else(|| format!("#{instance}"), |i| i.designator.clone());
                    kit::value_row(ui, "Rough part", &designator);
                    if let Some(rp) = project
                        .floorplan
                        .rough_positions
                        .iter()
                        .find(|r| r.instance == instance)
                    {
                        let mm = rp.position.to_mm_f64();
                        kit::value_row(ui, "Position", &format!("{:.2}, {:.2} mm", mm[0], mm[1]));
                        kit::value_row(
                            ui,
                            "Side",
                            match rp.side {
                                Layer::Top => "Top",
                                Layer::Bottom => "Bottom",
                            },
                        );
                    }
                }
                FloorplanSelection::PowerRail { net } => {
                    let Some(rail) = project.floorplan.power.iter().find(|r| r.net == net) else {
                        kit::note(ui, "Power rail no longer present.");
                        return;
                    };
                    kit::value_row(ui, "Rail", project.net_name(rail.net));
                    kit::value_row(ui, "Voltage", &format_voltage(rail.voltage_mv));
                    kit::value_row(ui, "Branches", &rail.branches.len().to_string());
                    if let Some(r) = &rail.rationale {
                        render_rationale_block(ui, project, r, &mut jump_net, &mut jump_elem);
                    }
                }
            },
        );

        if let Some(net) = jump_net {
            self.highlighted = Some(net);
        }
        if let Some(id) = jump_elem {
            self.select_plan_element_by_id(project, id);
        }
        op
    }

    fn select_plan_element_by_id(&mut self, project: &Project, id: Id) {
        for lm in &project.floorplan.layers {
            if lm.area(id).is_some() {
                self.floorplan.selected = Some(FloorplanSelection::Area {
                    layer: lm.layer,
                    id,
                });
                return;
            }
            if lm.edge(id).is_some() {
                self.floorplan.selected = Some(FloorplanSelection::Edge {
                    layer: lm.layer,
                    id,
                });
                return;
            }
            if lm.corner(id).is_some() {
                self.floorplan.selected = Some(FloorplanSelection::Corner {
                    layer: lm.layer,
                    id,
                });
                return;
            }
            if lm.corridor(id).is_some() {
                self.floorplan.selected = Some(FloorplanSelection::Corridor {
                    layer: lm.layer,
                    id,
                });
                return;
            }
        }
        if project
            .floorplan
            .rough_positions
            .iter()
            .any(|r| r.instance == id)
        {
            self.floorplan.selected = Some(FloorplanSelection::RoughPart { instance: id });
        } else if project.instance(id).is_some() {
            self.set_selection(Some(id), None, None);
        }
    }

    fn render_plan_note_row(&self, ui: &mut Ui, note: &PlanNote) -> bool {
        let (level, status_label) = match note.status {
            NoteStatus::Fits => (Level::Ok, "Fits"),
            NoteStatus::Short => (Level::Warning, "Short"),
            NoteStatus::NotEstimated => (Level::Info, "Not estimated"),
        };
        let title_parts = [note.title.as_str()];
        let mut row = ItemRow::new(&title_parts, 0.0);
        row.badge = Some((level, status_label));
        let (resp, _) = kit::item_row(ui, &row, |_| {});
        let mut details = Vec::new();
        if let Some(need) = &note.need {
            details.push(format!("Need {need}"));
        }
        if let Some(have) = &note.have {
            details.push(format!("Have {have}"));
        }
        if let Some(margin) = &note.margin {
            details.push(format!("Margin {margin}"));
        }
        if !details.is_empty() {
            kit::note_line(ui, &details.join(" · "));
        }
        if !note.reason.trim().is_empty() {
            kit::note(ui, note.reason.trim());
        }
        resp.hovered
    }

    /// Render the currently open inline manual authoring form (`+ Add Area` /
    /// `+ Add Corridor` / `+ Add Power Rail`) using `kit` / `ui_kit` controls.
    fn render_author_form(&mut self, ui: &mut Ui, project: &Project) -> Option<Operation> {
        let mut form = self.floorplan.author_form.clone()?;
        let mut close = false;
        let mut created: Option<Operation> = None;
        let mut activate_layer: Option<CopperLayer> = None;
        let mut select_power_net: Option<Id> = None;

        let layer_options: Vec<(CopperLayer, String)> = project
            .stackup
            .layers()
            .into_iter()
            .map(|l| (l, l.name()))
            .collect();

        kit::rule(ui);
        match &mut form {
            AuthorForm::Area {
                name,
                function,
                layer,
            } => {
                kit::text_row(ui, "Name", name);
                let func_options = area_function_options();
                kit::choice_row(ui, "Function", function, &func_options);
                if !layer_options.is_empty() {
                    kit::choice_row(ui, "Layer", layer, &layer_options);
                }
                ui.horizontal(|ui| {
                    let valid = !name.trim().is_empty();
                    if ui_kit::button(
                        ui,
                        "Create area",
                        if valid {
                            Button::Primary
                        } else {
                            Button::Enabled(false)
                        },
                    )
                    .clicked()
                        && valid
                    {
                        match build_default_area_add(project, *layer, name.trim(), function) {
                            Ok(cmd) => {
                                activate_layer = Some(*layer);
                                created = Some(Operation::Plan(cmd));
                                close = true;
                            }
                            Err(msg) => {
                                kit::toast::post(ui.ctx(), Level::Warning, msg, Vec::new());
                            }
                        }
                    }
                    if ui_kit::button(ui, "Cancel", Button::Small).clicked() {
                        close = true;
                    }
                });
            }
            AuthorForm::Corridor {
                name,
                layer,
                width_mm,
                crossing,
                target,
            } => {
                kit::text_row(ui, "Name", name);
                if !layer_options.is_empty() {
                    kit::choice_row(ui, "Layer", layer, &layer_options);
                }
                kit::number_row(ui, "Width", width_mm, "mm", 0.2..=25.0);
                let crossing_options = [
                    (CrossingPolicy::AllowByVia, "Allow by via".to_owned()),
                    (CrossingPolicy::Forbid, "Forbid".to_owned()),
                ];
                kit::choice_row(ui, "Crossing", crossing, &crossing_options);
                let target_options = corridor_target_options(project);
                kit::choice_row(ui, "Net / Pair", target, &target_options);
                ui.horizontal(|ui| {
                    let valid = !name.trim().is_empty() && *width_mm >= 0.2;
                    if ui_kit::button(
                        ui,
                        "Create corridor",
                        if valid {
                            Button::Primary
                        } else {
                            Button::Enabled(false)
                        },
                    )
                    .clicked()
                        && valid
                    {
                        match build_default_corridor_add(
                            project,
                            *layer,
                            name.trim(),
                            *width_mm,
                            *crossing,
                            *target,
                        ) {
                            Ok(cmd) => {
                                activate_layer = Some(*layer);
                                created = Some(Operation::Plan(cmd));
                                close = true;
                            }
                            Err(msg) => {
                                kit::toast::post(ui.ctx(), Level::Warning, msg, Vec::new());
                            }
                        }
                    }
                    if ui_kit::button(ui, "Cancel", Button::Small).clicked() {
                        close = true;
                    }
                });
            }
            AuthorForm::PowerRail {
                net,
                layer,
                as_plane,
                voltage_text,
            } => {
                let rail_options = sorted_power_rail_nets(project);
                if !rail_options.is_empty() {
                    if !rail_options.iter().any(|(id, _)| id == net) {
                        *net = rail_options[0].0;
                    }
                    kit::choice_row(ui, "Rail net", net, &rail_options);
                }
                if !layer_options.is_empty() {
                    kit::choice_row(ui, "Layer", layer, &layer_options);
                }
                let carrier_options = [
                    (true, "Plane".to_owned()),
                    (false, "Wide track (1.0 mm)".to_owned()),
                ];
                kit::choice_row(ui, "Carrier", as_plane, &carrier_options);
                kit::text_row(ui, "Voltage (V)", voltage_text);
                let parsed_voltage = parse_explicit_voltage_mv(voltage_text);
                match &parsed_voltage {
                    Ok(None) => {
                        kit::note_line(ui, "Leave blank to use the net profile voltage");
                    }
                    Ok(Some(_)) => {}
                    Err(msg) => {
                        kit::note_line(ui, msg);
                    }
                }
                ui.horizontal(|ui| {
                    let valid = parsed_voltage.is_ok();
                    if ui_kit::button(
                        ui,
                        "Add power rail",
                        if valid {
                            Button::Primary
                        } else {
                            Button::Enabled(false)
                        },
                    )
                    .clicked()
                        && let Ok(voltage_mv) = parsed_voltage
                    {
                        match build_power_rail_set(project, *net, *layer, *as_plane, voltage_mv) {
                            Ok(cmd) => {
                                select_power_net = Some(*net);
                                created = Some(Operation::Plan(cmd));
                                close = true;
                            }
                            Err(msg) => {
                                kit::toast::post(ui.ctx(), Level::Warning, msg, Vec::new());
                            }
                        }
                    }
                    if ui_kit::button(ui, "Cancel", Button::Small).clicked() {
                        close = true;
                    }
                });
            }
        }

        if let Some(layer) = activate_layer {
            self.layer = layer;
            if self.mode != PcbMode::Floorplan {
                self.set_floorplan_overlay(layer, true);
            }
        }
        if let Some(net) = select_power_net {
            self.floorplan.selected = Some(FloorplanSelection::PowerRail { net });
            self.highlighted = Some(net);
        }
        self.floorplan.author_form = if close { None } else { Some(form) };
        created
    }

    /// Render the compact L5 Top-3 placement option picker cards (`Option A / B / C`)
    /// with wirelength, crossings, overlap/legality metrics, and 1-click Apply.
    fn render_l5_options_section(&mut self, ui: &mut Ui, engine: &Engine) -> Option<Operation> {
        let result = match &self.floorplan.l5_options {
            Some((rev, res)) if engine.still_at(*rev) && !res.options.is_empty() => res.clone(),
            _ => return None,
        };
        let mut op: Option<Operation> = None;
        let mut applied_or_dismissed = false;

        kit::section(
            ui,
            "plan-l5-options",
            "Placement options",
            true,
            Some(result.options.len()),
            |ui| {
                if result.locked_preserved > 0 {
                    kit::note_line(
                        ui,
                        &format!(
                            "{} locked part{} preserved at 0 mm",
                            result.locked_preserved,
                            if result.locked_preserved == 1 {
                                ""
                            } else {
                                "s"
                            }
                        ),
                    );
                }
                for (idx, opt) in result.options.iter().enumerate() {
                    let title = format!("{} · {}", option_badge_label(&opt.id, idx), opt.label);
                    let overlap_text = if opt.metrics.unplaceable == 0 {
                        "0 overlaps".to_owned()
                    } else {
                        format!("{} unplaceable", opt.metrics.unplaceable)
                    };
                    let metrics_line = format!(
                        "HPWL {:.1} mm · {} crossings · {} · Score {:.0}",
                        opt.metrics.hpwl_mm,
                        opt.metrics.crossing_count,
                        overlap_text,
                        opt.metrics.score
                    );
                    ui.push_id(("l5-opt", idx), |ui| {
                        kit::value_row(ui, option_badge_label(&opt.id, idx), &opt.label);
                        kit::note_line(ui, &metrics_line);
                        if !opt.rationale.trim().is_empty() {
                            kit::note_line(ui, opt.rationale.trim());
                        }
                        let btn_style = if idx == 0 {
                            Button::Primary
                        } else {
                            Button::Normal
                        };
                        if ui_kit::button(ui, "Apply", btn_style)
                            .on_hover_text("Apply this placement option cleanly in one undo step")
                            .clicked()
                        {
                            let mut ops: Vec<Operation> = opt
                                .plan
                                .operations
                                .iter()
                                .cloned()
                                .map(Operation::Layout)
                                .collect();
                            if ops.is_empty() {
                                kit::toast::post(
                                    ui.ctx(),
                                    Level::Info,
                                    "Parts already match this placement option",
                                    Vec::new(),
                                );
                            } else if ops.len() == 1 {
                                op = ops.pop();
                            } else {
                                self.floorplan.pending_batch =
                                    Some((format!("Applied {title}"), ops));
                            }
                            applied_or_dismissed = true;
                        }
                    });
                    if idx + 1 < result.options.len() {
                        kit::rule(ui);
                    }
                }
                kit::rule(ui);
                if ui_kit::button(ui, "Dismiss", Button::Small).clicked() {
                    applied_or_dismissed = true;
                }
            },
        );

        if applied_or_dismissed {
            self.floorplan.l5_options = None;
        }
        op
    }
}

fn option_badge_label(id: &str, index: usize) -> &'static str {
    match id {
        "option_a" => "Option A",
        "option_b" => "Option B",
        "option_c" => "Option C",
        _ => match index {
            0 => "Option A",
            1 => "Option B",
            _ => "Option C",
        },
    }
}

fn area_function_options() -> Vec<(String, String)> {
    vec![
        ("power".into(), "Power".into()),
        ("digital".into(), "Digital / MCU".into()),
        ("analog".into(), "Analog / RF".into()),
        ("usb".into(), "High-speed / USB".into()),
        ("io".into(), "Controls / IO".into()),
        ("ground".into(), "Ground / Return".into()),
        ("keep_clear".into(), "Keep clear".into()),
        (String::new(), "General".into()),
    ]
}

fn corridor_target_options(project: &Project) -> Vec<(CorridorTargetChoice, String)> {
    let mut out = vec![(CorridorTargetChoice::None, "None".into())];
    for pair in &project.rules.diff_pairs {
        out.push((
            CorridorTargetChoice::DiffPair(pair.id),
            format!("Pair · {}", pair.name),
        ));
    }
    for net in &*project.nets {
        out.push((CorridorTargetChoice::Net(net.id), net.name.clone()));
    }
    out
}

fn is_power_like_net(name: &str) -> bool {
    let u = name.to_ascii_uppercase();
    u == "GND"
        || u == "AGND"
        || u == "DGND"
        || u == "PGND"
        || u.contains("GND")
        || u.contains("VDD")
        || u.contains("VCC")
        || u.contains("VBUS")
        || u.contains("VIN")
        || u.contains("3V3")
        || u.contains("5V")
        || u.contains("1V8")
        || u.contains("12V")
        || u.contains("PWR")
        || u.starts_with('+')
}

fn sorted_power_rail_nets(project: &Project) -> Vec<(Id, String)> {
    let mut nets: Vec<(bool, Id, String)> = project
        .nets
        .iter()
        .map(|n| (!is_power_like_net(&n.name), n.id, n.name.clone()))
        .collect();
    nets.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
    nets.into_iter().map(|(_, id, name)| (id, name)).collect()
}

/// Parse an explicit user-entered rail voltage in Volts (or millivolts with
/// `mV` suffix). Returns `Ok(None)` when left blank so core's net profiles
/// supply the authoritative voltage instead of guessing from net names.
fn parse_explicit_voltage_mv(raw: &str) -> Result<Option<i64>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let (num_text, scale_mv) = if let Some(stem) = trimmed
        .strip_suffix("mV")
        .or_else(|| trimmed.strip_suffix("mv"))
        .or_else(|| trimmed.strip_suffix("MV"))
    {
        (stem.trim(), 1.0_f64)
    } else if let Some(stem) = trimmed
        .strip_suffix('V')
        .or_else(|| trimmed.strip_suffix('v'))
    {
        (stem.trim(), 1000.0_f64)
    } else {
        (trimmed, 1000.0_f64)
    };
    let val: f64 = num_text
        .parse()
        .map_err(|_| "Enter voltage in Volts (e.g. 3.3, 15, -12) or leave blank".to_owned())?;
    let mv = val * scale_mv;
    if !mv.is_finite() || mv.abs() > 100_000_000.0 {
        return Err("Voltage out of supported range".to_owned());
    }
    Ok(Some(mv.round() as i64))
}

fn next_free_area_name(project: &Project, layer: CopperLayer) -> String {
    let existing: std::collections::BTreeSet<String> = project
        .floorplan
        .layer(layer)
        .map(|lm| lm.areas.iter().map(|a| a.name.to_lowercase()).collect())
        .unwrap_or_default();
    for i in 1..=existing.len().saturating_add(16) {
        let cand = format!("Area {i}");
        if !existing.contains(&cand.to_lowercase()) {
            return cand;
        }
    }
    "Area".into()
}

fn next_free_corridor_name(project: &Project, layer: CopperLayer) -> String {
    let existing: std::collections::BTreeSet<String> = project
        .floorplan
        .layer(layer)
        .map(|lm| lm.corridors.iter().map(|c| c.name.to_lowercase()).collect())
        .unwrap_or_default();
    for i in 1..=existing.len().saturating_add(16) {
        let cand = format!("Corridor {i}");
        if !existing.contains(&cand.to_lowercase()) {
            return cand;
        }
    }
    "Corridor".into()
}

/// Build a guaranteed-legal, non-overlapping default `PlanCommand::AreaAdd`
/// rectangle inside the board outline so the user can immediately drag its
/// corners and shared edges.
fn build_default_area_add(
    project: &Project,
    layer: CopperLayer,
    name: &str,
    function: &str,
) -> Result<PlanCommand, String> {
    let bounds = project.board().bounds();
    let bw = (bounds.max[0] - bounds.min[0]).max(4.0);
    let bh = (bounds.max[1] - bounds.min[1]).max(4.0);
    let margin = (bw.min(bh) * 0.08).clamp(1.0, 4.0);
    let uses = match function {
        "keep_clear" => vec![AreaUse::KeepClear],
        "ground" => vec![AreaUse::Return, AreaUse::Pour],
        _ => vec![AreaUse::Parts, AreaUse::Routing],
    };
    let func_opt = (!function.trim().is_empty()).then(|| function.trim().to_owned());

    let mut last_err = "Could not find free board space for a new floorplan area".to_owned();
    // Try progressively smaller default rectangles across a clean grid inside board bounds.
    for frac in [0.32_f64, 0.22, 0.14] {
        let w = (bw * frac).max(3.0).min((bw - margin * 2.0).max(2.0));
        let h = (bh * frac).max(3.0).min((bh - margin * 2.0).max(2.0));
        let steps_x = 4_usize;
        let steps_y = 4_usize;
        for gy in 0..steps_y {
            for gx in 0..steps_x {
                let span_x = (bw - margin * 2.0 - w).max(0.0);
                let span_y = (bh - margin * 2.0 - h).max(0.0);
                let x0 = snap([
                    bounds.min[0] + margin + span_x * (gx as f64) / ((steps_x - 1) as f64),
                    0.0,
                ])[0];
                let y0 = snap([
                    0.0,
                    bounds.min[1] + margin + span_y * (gy as f64) / ((steps_y - 1) as f64),
                ])[1];
                let x1 = snap([x0 + w, 0.0])[0];
                let y1 = snap([0.0, y0 + h])[1];
                let pts = [[x0, y0], [x1, y0], [x1, y1], [x0, y1]];
                let Some(points): Option<Vec<PointMm>> =
                    pts.iter().map(|&p| point_mm_from_f64(p)).collect()
                else {
                    continue;
                };
                let cmd = PlanCommand::AreaAdd {
                    layer,
                    name: name.to_owned(),
                    points,
                    uses: uses.clone(),
                    function: func_opt.clone(),
                    members: AreaMembers::default(),
                    pour_net: None,
                    purpose: String::new(),
                    rationale: None,
                };
                let mut cand = project.clone();
                match sparksmith_core::plan::apply(&mut cand, cmd.clone()) {
                    Ok(_) => return Ok(cmd),
                    Err(err) => last_err = err.to_string(),
                }
            }
        }
    }
    Err(last_err)
}

/// Build a guaranteed-legal `PlanCommand::CorridorAdd` with a draggable spine
/// inside the board bounds.
fn build_default_corridor_add(
    project: &Project,
    layer: CopperLayer,
    name: &str,
    width_mm: f64,
    crossing: CrossingPolicy,
    target: CorridorTargetChoice,
) -> Result<PlanCommand, String> {
    let bounds = project.board().bounds();
    let bw = (bounds.max[0] - bounds.min[0]).max(4.0);
    let bh = (bounds.max[1] - bounds.min[1]).max(4.0);
    let x0 = snap([bounds.min[0] + bw * 0.2, 0.0])[0];
    let x1 = snap([bounds.min[0] + bw * 0.8, 0.0])[0];
    let net_groups = match target {
        CorridorTargetChoice::None => Vec::new(),
        CorridorTargetChoice::Net(net) => vec![CorridorNetGroup::Net { net }],
        CorridorTargetChoice::DiffPair(pair) => vec![CorridorNetGroup::DiffPair { pair }],
    };
    let width_nm = Nm::from_mm_f64_rounded(width_mm.clamp(0.2, 25.0)).map_err(|e| e.to_string())?;
    let mut last_err = "Could not place corridor inside the board outline".to_owned();
    for frac_y in [0.5_f64, 0.3, 0.7, 0.2, 0.8] {
        let y = snap([0.0, bounds.min[1] + bh * frac_y])[1];
        let Some(p0) = point_mm_from_f64([x0, y]) else {
            continue;
        };
        let Some(p1) = point_mm_from_f64([x1, y]) else {
            continue;
        };
        let cmd = PlanCommand::CorridorAdd {
            layer,
            name: name.to_owned(),
            net_groups: net_groups.clone(),
            spine: vec![p0, p1],
            width: Length(width_nm),
            start_order: Vec::new(),
            end_order: Vec::new(),
            reference_layer: None,
            crossing,
            fast_lane: false,
            rationale: None,
        };
        let mut cand = project.clone();
        match sparksmith_core::plan::apply(&mut cand, cmd.clone()) {
            Ok(_) => return Ok(cmd),
            Err(err) => last_err = err.to_string(),
        }
    }
    Err(last_err)
}

/// Build a valid `PlanCommand::PowerSet` for `net` on target `layer`.
/// Never guesses `voltage_mv` from net-name substrings: stores only an explicit
/// user-entered voltage, or `None` so core's net profiles supply it.
fn build_power_rail_set(
    project: &Project,
    net: Id,
    layer: CopperLayer,
    as_plane: bool,
    voltage_mv: Option<i64>,
) -> Result<PlanCommand, String> {
    let net_name = project
        .net(net)
        .ok_or_else(|| format!("Unknown net {net}"))?
        .name
        .clone();
    let carrier = if as_plane {
        PowerCarrier::Plane { layer }
    } else {
        PowerCarrier::Track {
            width_nm: Nm::from_mm_f64_rounded(1.0).map_err(|e| e.to_string())?,
            layer,
        }
    };
    let branch_name = format!("{net_name} main");
    let cmd = PlanCommand::PowerSet {
        net,
        plan: Some(PowerRailInput {
            source_instance: None,
            voltage_mv,
            loads: Vec::new(),
            branches: vec![PowerBranch {
                name: branch_name,
                from: "Source".into(),
                to: "Loads".into(),
                current_ua: None,
                carrier,
                via_count: None,
                rationale: None,
            }],
            return_net: None,
            tie_instances: Vec::new(),
            rationale: None,
        }),
    };
    let mut cand = project.clone();
    sparksmith_core::plan::apply(&mut cand, cmd.clone()).map_err(|e| e.to_string())?;
    Ok(cmd)
}

/// A floorplan corner in words, by the areas whose edges meet at it
/// ("Corner of Area 1 · Area 2"), never its internal id.
pub(super) fn corner_name(lm: &sparksmith_core::model::floorplan::LayerMap, id: Id) -> String {
    let mut areas: Vec<&str> = Vec::new();
    for edge in lm.edges.iter().filter(|e| e.start == id || e.end == id) {
        for name in adjacent_area_names(lm, edge) {
            if !areas.contains(&name) {
                areas.push(name);
            }
        }
    }
    if areas.is_empty() {
        "Corner".to_owned()
    } else {
        format!("Corner of {}", areas.join(" · "))
    }
}

/// A floorplan edge in words, by the areas it bounds ("Edge of Area 1"),
/// never its internal id.
pub(super) fn edge_name(
    lm: &sparksmith_core::model::floorplan::LayerMap,
    edge: &PlanEdge,
) -> String {
    let areas = adjacent_area_names(lm, edge);
    if areas.is_empty() {
        "Edge".to_owned()
    } else {
        format!("Edge of {}", areas.join(" · "))
    }
}

fn adjacent_area_names<'a>(
    lm: &'a sparksmith_core::model::floorplan::LayerMap,
    edge: &PlanEdge,
) -> Vec<&'a str> {
    lm.areas
        .iter()
        .filter(|a| {
            a.boundary.iter().any(|oe| oe.edge == edge.id)
                || a.holes
                    .iter()
                    .any(|h| h.iter().any(|oe| oe.edge == edge.id))
        })
        .map(|a| a.name.as_str())
        .collect()
}

fn render_rationale_block(
    ui: &mut Ui,
    project: &Project,
    rationale: &Rationale,
    jump_net: &mut Option<Id>,
    jump_elem: &mut Option<Id>,
) {
    if !rationale.summary.trim().is_empty() {
        kit::note(ui, rationale.summary.trim());
    }
    for fact in &rationale.facts {
        let (label, value) = format_fact_ref(project, fact);
        match fact {
            FactRef::NetProfile { net } => {
                kit::row(ui, label, |ui| {
                    if ui_kit::button(ui, &value, Button::Small)
                        .on_hover_text("Highlight this net on the board")
                        .clicked()
                    {
                        *jump_net = Some(*net);
                    }
                });
            }
            FactRef::PlanElement { id } => {
                kit::row(ui, label, |ui| {
                    if ui_kit::button(ui, &value, Button::Small)
                        .on_hover_text("Select this floorplan element")
                        .clicked()
                    {
                        *jump_elem = Some(*id);
                    }
                });
            }
            FactRef::Rule { .. } | FactRef::PlanNote { .. } | FactRef::Document { .. } => {
                kit::value_row(ui, label, &value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_shown_defaults_to_active_layer_only_in_2d_floorplan() {
        let mut ui = FloorplanUi::default();
        let all_layers = [
            CopperLayer::Top,
            CopperLayer::Inner(1),
            CopperLayer::Inner(2),
            CopperLayer::Bottom,
        ];

        // In 2D Floorplan with Top active, ONLY Top defaults to visible.
        for layer in all_layers {
            assert_eq!(
                ui.overlay_shown(layer, PcbMode::Floorplan, CopperLayer::Top),
                layer == CopperLayer::Top,
                "only active layer Top should default to visible in 2D Floorplan (layer={layer:?})"
            );
        }

        // Switching active layer to Inner(1) shows ONLY Inner(1) by default.
        for layer in all_layers {
            assert_eq!(
                ui.overlay_shown(layer, PcbMode::Floorplan, CopperLayer::Inner(1)),
                layer == CopperLayer::Inner(1),
                "only active layer Inner(1) should default to visible (layer={layer:?})"
            );
        }

        // Layout and 3D peel default to all layers off until explicitly toggled.
        for mode in [PcbMode::Layout, PcbMode::ThreeD] {
            for layer in all_layers {
                assert!(
                    !ui.overlay_shown(layer, mode, CopperLayer::Top),
                    "mode={mode:?} should default layer={layer:?} to hidden"
                );
            }
        }

        // Explicit multi-layer toggles still work independently (e.g. for 3D peel or 2D ghosts).
        ui.overlays.insert(CopperLayer::Bottom, true);
        assert!(ui.overlay_shown(CopperLayer::Top, PcbMode::Floorplan, CopperLayer::Top));
        assert!(ui.overlay_shown(CopperLayer::Bottom, PcbMode::Floorplan, CopperLayer::Top));
        assert!(ui.overlay_shown(CopperLayer::Bottom, PcbMode::ThreeD, CopperLayer::Top));
        assert!(!ui.overlay_shown(CopperLayer::Inner(1), PcbMode::Floorplan, CopperLayer::Top));
    }

    #[test]
    fn floorplan_defaults_to_semantic_function_colors_and_hidden_power_tree() {
        let ui = FloorplanUi::default();
        assert_eq!(ui.color_mode, FloorplanColorMode::Function);
        assert!(!ui.show_power_tree);
        assert_eq!(ui.layout_reference, LayoutPlanOverlay::Off);
    }

    #[test]
    fn layout_plan_overlay_cycles_off_outlines_corridors() {
        let engine = Engine::default();
        let mut editor = PcbEditor::default();
        assert_eq!(editor.layout_plan_overlay(), LayoutPlanOverlay::Off);
        let _ = editor.on_tool("plan-overlay", &engine);
        assert_eq!(editor.layout_plan_overlay(), LayoutPlanOverlay::Outlines);
        let _ = editor.on_tool("plan-overlay", &engine);
        assert_eq!(editor.layout_plan_overlay(), LayoutPlanOverlay::Corridors);
        let _ = editor.on_tool("plan-overlay", &engine);
        assert_eq!(editor.layout_plan_overlay(), LayoutPlanOverlay::Off);
    }

    #[test]
    fn build_power_rail_set_never_silently_guesses_voltage_from_net_name() -> Result<(), String> {
        let mut project = Engine::default().project().clone();
        let net_names = ["+15V", "VBUS_12V", "+3V3", "GND", "-12V"];
        let mut net_ids = Vec::new();
        for (i, &name) in net_names.iter().enumerate() {
            let id = (i as u64) + 100;
            project.nets.push(sparksmith_core::model::Net {
                id,
                name: name.to_owned(),
                terminals: Vec::new(),
            });
            net_ids.push((id, name));
        }

        for (net_id, name) in net_ids {
            let cmd = build_power_rail_set(&project, net_id, CopperLayer::Bottom, true, None)?;
            let PlanCommand::PowerSet {
                net,
                plan: Some(plan),
            } = cmd
            else {
                return Err(format!("unexpected command for '{name}': {cmd:?}"));
            };
            assert_eq!(net, net_id);
            assert_eq!(
                plan.voltage_mv, None,
                "net '{name}' must not silently save a guessed voltage from its name"
            );
        }

        // Explicit user-entered voltage is preserved verbatim without net-name overrides.
        let explicit = build_power_rail_set(
            &project,
            100,
            CopperLayer::Bottom,
            true,
            parse_explicit_voltage_mv("+15V")?,
        )?;
        let PlanCommand::PowerSet {
            plan: Some(plan), ..
        } = explicit
        else {
            return Err(format!("unexpected explicit command: {explicit:?}"));
        };
        assert_eq!(plan.voltage_mv, Some(15_000));

        assert_eq!(parse_explicit_voltage_mv("")?, None);
        assert_eq!(parse_explicit_voltage_mv("   ")?, None);
        assert_eq!(parse_explicit_voltage_mv("3.3")?, Some(3300));
        assert_eq!(parse_explicit_voltage_mv("3.3 V")?, Some(3300));
        assert_eq!(parse_explicit_voltage_mv("-12V")?, Some(-12_000));
        assert_eq!(parse_explicit_voltage_mv("0")?, Some(0));
        assert_eq!(parse_explicit_voltage_mv("1800 mV")?, Some(1800));
        assert!(parse_explicit_voltage_mv("VBUS_12V").is_err());
        assert!(parse_explicit_voltage_mv("abc").is_err());
        Ok(())
    }

    #[test]
    fn l5_placement_options_survive_background_fill_store() -> Result<(), Box<dyn std::error::Error>>
    {
        let showcase = Engine::showcase()?;
        let tree = sparksmith_core::format::encode_tree(&showcase.to_file())?;
        let opened =
            sparksmith_core::format::decode_tree(&tree, sparksmith_core::format::LoadMode::Full)?;
        let mut engine = Engine::from_file(opened)?;
        let base_rev = engine.revision();

        let mut editor = PcbEditor::default();
        let count = editor
            .compare_placement_options_now(engine.project(), base_rev)
            .map_err(|e| format!("sample placements: {e}"))?;
        assert!(count > 0);

        // Background fill store bumps revision() while keeping still_at(base_rev) == true.
        assert!(engine.refill_stale()? > 0);
        assert!(engine.revision() > base_rev);
        assert!(engine.still_at(base_rev));

        let ctx = egui::Context::default();
        editor.poll_l5_options(&ctx, &engine);
        assert!(
            editor.floorplan.l5_options.is_some(),
            "cached L5 placement options must survive background fill store (PE-1)"
        );

        // A real document edit invalidates still_at(base_rev) and clears stale options.
        engine.apply(
            engine.revision(),
            Operation::Schematic(
                sparksmith_core::schematic::SchematicCommand::RenameProject {
                    name: "Edited After Sample".into(),
                },
            ),
        )?;
        assert!(!engine.still_at(base_rev));
        editor.poll_l5_options(&ctx, &engine);
        assert!(
            editor.floorplan.l5_options.is_none(),
            "real document edit must clear stale L5 placement options"
        );
        Ok(())
    }
}
