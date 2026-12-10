//! Floorplan mode state, live interactive dragging, hover rationale formatting,
//! and the right-column Plan subject card (`docs/design/autorouter.md` §3.5).
//!
//! Display-only overlay toggles and colour-mode switching live entirely inside
//! [`FloorplanUi`], separate from `LayerView` and `ModelKey`, so showing,
//! hiding, or hovering overlays never rebuilds 2D or 3D geometry.
use super::floorplan_colors::FloorplanColorMode;
use super::floorplan_paint::{
    DragPreview, FloorplanHit, FloorplanPaintCtx, FloorplanRenderStyle, ProposalPreview,
    hit_test_floorplan, paint_floorplan_layer_labels, paint_floorplan_layer_overlay,
    paint_floorplan_layer_underlay,
};
use super::{BoardView, PcbEditor, PcbMode, snap};
use crate::kit::card::{CardResponse, Inspector, Region};
use crate::kit::hover_card::{Content, Over};
use crate::kit::severity::Level;
use crate::kit::{self, ItemRow};
use egui::{Pos2, Ui};
use sparksmith_core::layout::autoroute::AutorouteBrief;
use sparksmith_core::model::floorplan::{
    AreaUse, CornerPosition, DecisionOutcome, FactRef, PlanArea, PlanCorridor, PlanEdge,
    PlanEdgeKind, PlanProposal, ProposalKind, ProposalStatus, Rationale, RoughPosition,
};
use sparksmith_core::plan::geometry::{
    BOARD_EDGE_SNAP_MM, edge_polyline_on_board, loop_polygon_on_board, polygon_area_mm2,
    project_onto_board_edge, resolve_corner_on_board,
};
use sparksmith_core::plan::notes::{NoteStatus, PlanNote, PlanNotesReport, evaluate_notes};
use sparksmith_core::plan::place::{PlaceRequest, plan_legal_placement};
use sparksmith_core::plan::propose::suggest_proposals;
use sparksmith_core::plan::{CornerTarget, PlanCommand};
use sparksmith_core::units::{Angle, PointMm, PointNm};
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
    RoughPart { instance: Id },
    PowerRail { net: Id },
}

impl FloorplanSelection {
    pub fn id(self) -> Id {
        match self {
            Self::Area { id, .. }
            | Self::Edge { id, .. }
            | Self::Corner { id, .. }
            | Self::Corridor { id, .. } => id,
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
            FloorplanHit::Area { layer, id } => Self::Area { layer, id },
        }
    }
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
    /// Atomic batch queued by Plan card quick actions (Place parts / Check suggestions).
    pub(super) pending_batch: Option<(String, Vec<Operation>)>,
    /// Deferred SparkRoute autoroute request queued for the background worker.
    pub(super) pending_autoroute: Option<AutorouteBrief>,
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
        if lm.edge(id).is_some() {
            return format!("Edge #{id} ({})", lm.layer.name());
        }
        if lm.corner(id).is_some() {
            return format!("Corner #{id} ({})", lm.layer.name());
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
            let content = Content::new(format!("{kind} #{id}"), rows);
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
            let content = Content::new(format!("Corner #{id}"), rows);
            let over = Over::Rect(egui::Rect::from_center_size(
                pointer,
                egui::vec2(14.0, 14.0),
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
        PI::Orientation { angle, .. } => {
            format!("Rotate {:.0}°", f64::from(angle.millidegrees()) / 1000.0)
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
            self.frame_request = Some([
                [(min[0] - pad).max(0.0), (min[1] - pad).max(0.0)],
                [
                    (max[0] + pad).min(project.board_size[0]),
                    (max[1] + pad).min(project.board_size[1]),
                ],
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
        ctx.selected_power_rail = self.floorplan.selected_power_rail();
        ctx.label_bounds = canvas_clear;
        ctx.drag_preview = drag_preview;
        ctx.proposal_preview = proposal_preview;
        ctx
    }

    /// **Pass 1 (Underlay):** Paint translucent floorplan fills, `KeepClear` red
    /// hatches, and corridor lane ribbons RIGHT AFTER the board outline + grid
    /// and BEFORE pads, copper, silkscreen, courtyards, and placed part bodies.
    pub(super) fn paint_floorplan_underlay_2d(
        &self,
        painter: &egui::Painter,
        view: BoardView,
        project: &Project,
    ) {
        if project.floorplan.is_empty() {
            return;
        }
        let layers = self.floorplan_paint_layers_2d();
        if layers.is_empty() {
            return;
        }
        let drag_preview = self.floorplan.drag.as_ref().map(FloorplanDrag::preview);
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
    /// shared walls/handles, unplaced rough part ghosts, active power-tree lines,
    /// drag/proposal previews, and ONE unified collision-free top-most label pass
    /// AFTER all placed parts and functional blocks so no fill ever veils a label.
    pub(super) fn paint_floorplan_overlay_2d(
        &self,
        painter: &egui::Painter,
        view: BoardView,
        project: &Project,
        canvas_clear: egui::Rect,
    ) {
        if project.floorplan.is_empty() {
            return;
        }
        let layers = self.floorplan_paint_layers_2d();
        if layers.is_empty() {
            return;
        }
        let drag_preview = self.floorplan.drag.as_ref().map(FloorplanDrag::preview);
        let proposal_preview = self.active_proposal_preview(project);

        // 2a. Crisp borders, corridors, walls, handles, rough ghosts & previews.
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

    /// Hit-test visible floorplan overlays in 2D, topmost visible layer first.
    pub(super) fn hit_floorplan_2d(
        &self,
        project: &Project,
        view: BoardView,
        pointer: Pos2,
    ) -> Option<FloorplanHit> {
        if project.floorplan.is_empty() {
            return None;
        }
        let layers = self.visible_floorplan_layers();
        for layer in layers.into_iter().rev() {
            if let Some(hit) = hit_test_floorplan(project, layer, &view, 0.0, pointer) {
                return Some(hit);
            }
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
                    rotation: rp.rotation,
                    grab_mm: at,
                    orig_pos: rp.position,
                    current_mm: rp.position.to_mm_f64(),
                    last_valid_pos: rp.position,
                    blocked: false,
                });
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
                        rotation: *rotation,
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
                            rotation,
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

    fn plan_card_body(&mut self, ui: &mut Ui, engine: &Engine) -> Option<Operation> {
        let project = engine.project();
        let revision = engine.revision();
        let mut op: Option<Operation> = None;

        // 1. Header & Mode Controls + Quick Actions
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
            ui.horizontal_wrapped(|ui| {
                let has_unplaced = project
                    .instances
                    .iter()
                    .any(|i| project.placement_of(i.id).is_none());
                if ui_kit::button(ui, "Rough place", Button::Enabled(has_unplaced))
                    .on_hover_text(
                        "Place unplaced parts roughly according to floorplan areas and intents",
                    )
                    .clicked()
                {
                    op = Some(Operation::Plan(PlanCommand::RoughPlace {
                        instances: Vec::new(),
                        explicit: Vec::new(),
                    }));
                }

                let can_place = !project.floorplan.rough_positions.is_empty()
                    || !project.floorplan.intents.is_empty();
                if ui_kit::button(ui, "Place parts", Button::Enabled(can_place))
                    .on_hover_text(
                        "Legalize rough positions and placement intents in one undo step",
                    )
                    .clicked()
                {
                    match plan_legal_placement(project, &PlaceRequest::default()) {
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
                        ..AutorouteBrief::default()
                    });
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
        });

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
                    kit::value_row(ui, "Edge", &format!("#{id} ({kind})"));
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
                    kit::value_row(ui, "Corner", &format!("#{id}"));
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
}
