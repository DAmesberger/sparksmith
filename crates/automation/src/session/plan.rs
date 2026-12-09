//! Session handlers for reading, diffing, evaluating notes, placing parts, and
//! suggesting proposals on the staged floorplan (`plan.get`, `plan.diff`,
//! `plan.notes`, `plan.place`, `plan.suggest`).
use super::Session;
use crate::Result;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sparksmith_core::Operation;
use sparksmith_core::ids::Id;
use sparksmith_core::model::floorplan::{
    AreaMembers, AreaUse, CornerPosition, CorridorNetGroup, CrossingPolicy, OrientedEdge,
    PlacementIntent, PlanDecision, PlanEdgeKind, PlanProposal, PowerRailPlan, Rationale,
    RoughPosition,
};
use sparksmith_core::model::{CopperLayer, Project};
use sparksmith_core::plan::notes::{
    NoteKind, NoteStatus, PlanNote, PlanNotesSummary, evaluate_notes_with_strategy,
};
use sparksmith_core::plan::place::{
    PlaceRequest, PlacedPartResult, UnmetIntent, UnplaceablePart, plan_legal_placement,
};
use sparksmith_core::plan::propose::{ProposeRequest, evaluate_proposal, suggest_proposals};
use sparksmith_core::plan::{
    PlanDiff, area_polygon, diff, edge_polyline, polygon_area_mm2, polyline_length_mm,
    resolve_corner,
};
use sparksmith_core::units::{Nm, PointNm};
use std::collections::VecDeque;
use std::sync::Arc;

/// Maximum per-session revision snapshots retained for `plan.diff`.
const HISTORY_LIMIT: usize = 64;

/// Copy-on-write project snapshots per `(opening, revision)` so `plan.diff`
/// can compare revisions for both operators and agents.
#[derive(Default)]
pub(crate) struct RevisionSnapshots(VecDeque<(u64, u64, Arc<Project>)>);

impl RevisionSnapshots {
    pub(crate) fn keep(&mut self, opening: u64, revision: u64, project: Arc<Project>) {
        if let Some((o, r, p)) = self.0.back_mut()
            && *o == opening
            && *r == revision
        {
            *p = project;
            return;
        }
        self.0
            .retain(|(o, r, _)| !(*o == opening && *r == revision));
        if self.0.len() >= HISTORY_LIMIT {
            self.0.pop_front();
        }
        self.0.push_back((opening, revision, project));
    }

    pub(crate) fn get(&self, opening: u64, revision: u64) -> Option<&Arc<Project>> {
        self.0
            .iter()
            .find(|(o, r, _)| *o == opening && *r == revision)
            .map(|(_, _, p)| p)
    }
}

/// Output encoding for `plan.get`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanEncoding {
    /// Full structured floorplan with resolved coordinates, derived polygons and metadata.
    #[default]
    Full,
    /// Concise line-oriented text summary suited for prompts and quick inspection.
    Compact,
}

/// Parameters for `plan.get`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanGetParams {
    #[serde(default)]
    pub encoding: PlanEncoding,
    /// Optional copper layer filter; when empty, returns all layers present in the floorplan.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layers: Vec<CopperLayer>,
}

/// A corner with both its stored anchor and resolved board coordinate (nm and mm).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolvedCorner {
    pub id: Id,
    pub position: CornerPosition,
    pub at_nm: PointNm,
    pub at_mm: [f64; 2],
}

/// A shared edge with bends in nm and mm, lock status, kind, and adjacent area IDs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolvedEdge {
    pub id: Id,
    pub start: Id,
    pub end: Id,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bends_nm: Vec<PointNm>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bends_mm: Vec<[f64; 2]>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub locked: bool,
    pub kind: PlanEdgeKind,
    /// Area IDs whose boundary or hole loop references this shared edge.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub areas: Vec<Id>,
}

/// An area with its stored edge references plus derived boundary polygon and area.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolvedArea {
    pub id: Id,
    pub name: String,
    pub boundary: Vec<OrientedEdge>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub holes: Vec<Vec<OrientedEdge>>,
    pub polygon_nm: Vec<PointNm>,
    pub polygon_mm: Vec<[f64; 2]>,
    pub area_mm2: f64,
    pub uses: Vec<AreaUse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function: Option<String>,
    #[serde(default, skip_serializing_if = "AreaMembers::is_empty")]
    pub members: AreaMembers,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pour_net: Option<Id>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub purpose: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<Rationale>,
}

/// A corridor with spine in nm and mm, width in nm and mm, and derived length.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolvedCorridor {
    pub id: Id,
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub net_groups: Vec<CorridorNetGroup>,
    pub spine_nm: Vec<PointNm>,
    pub spine_mm: Vec<[f64; 2]>,
    pub width_nm: Nm,
    pub width_mm: f64,
    pub length_mm: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub start_order: Vec<Id>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub end_order: Vec<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_layer: Option<CopperLayer>,
    pub crossing: CrossingPolicy,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast_lane: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<Rationale>,
}

/// Resolved per-layer floorplan map returned by `plan.get`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolvedLayerMap {
    pub layer: CopperLayer,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub corners: Vec<ResolvedCorner>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edges: Vec<ResolvedEdge>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub areas: Vec<ResolvedArea>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub corridors: Vec<ResolvedCorridor>,
}

/// Reply for `plan.get`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanGetReply {
    pub revision: u64,
    pub encoding: PlanEncoding,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layers: Vec<ResolvedLayerMap>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub power: Vec<PowerRailPlan>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub intents: Vec<PlacementIntent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rough_positions: Vec<RoughPosition>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proposals: Vec<PlanProposal>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<PlanDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact: Option<String>,
}

/// Parameters for `plan.diff`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanDiffParams {
    /// Earlier revision to compare from.
    pub from_revision: u64,
    /// Target revision to compare to (defaults to the current revision).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_revision: Option<u64>,
}

/// Reply for `plan.diff`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanDiffReply {
    pub from_revision: u64,
    pub to_revision: u64,
    pub diff: PlanDiff,
}

/// Parameters for `plan.notes`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanNotesParams {
    #[serde(default)]
    pub encoding: PlanEncoding,
    /// Optional proposal ID; when set, evaluates notes on the proposal's fork candidate
    /// so callers can inspect post-proposal notes before deciding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<Id>,
    /// When true, returns only notes whose status is `short`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub only_short: bool,
}

/// Reply for `plan.notes`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanNotesReply {
    pub revision: u64,
    pub encoding: PlanEncoding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<Id>,
    pub summary: PlanNotesSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<PlanNote>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact: Option<String>,
}

/// Parameters for `plan.place`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanPlaceParams {
    /// The document revision this request was prepared against.
    pub expected_revision: u64,
    /// Target instances; when empty, places all unplaced board-placeable parts
    /// with a rough position or placement intent (plus unlocked placed parts
    /// with intents when `relocate_unlocked` is true).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instances: Vec<Id>,
    /// Whether already-placed unlocked instances may be relocated to satisfy
    /// intents and resolve overlaps. Locked placements are never moved.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub relocate_unlocked: bool,
    /// When true, computes the legal placement plan without modifying the board.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
}

/// Reply for `plan.place`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanPlaceReply {
    pub revision: u64,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub placed: Vec<PlacedPartResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmet_intents: Vec<UnmetIntent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unplaceable: Vec<UnplaceablePart>,
}

/// Parameters for `plan.suggest`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanSuggestParams {}

/// Reply for `plan.suggest`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanSuggestReply {
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggestions: Vec<ProposeRequest>,
}

impl Session {
    pub(crate) fn keep_revision_snapshot(&mut self) {
        let opening = self.engine.opening();
        let revision = self.engine.revision();
        let project = Arc::clone(self.engine.project_arc());
        self.plan_history.keep(opening, revision, project);
    }

    pub(crate) fn keep_revision_snapshot_at(
        &mut self,
        opening: u64,
        revision: u64,
        project: Arc<Project>,
    ) {
        self.plan_history.keep(opening, revision, project);
    }

    fn snapshot_at(&self, revision: u64) -> Option<Arc<Project>> {
        if revision == self.engine.revision() {
            return Some(Arc::clone(self.engine.project_arc()));
        }
        let opening = self.engine.opening();
        if let Some(p) = self.plan_history.get(opening, revision) {
            return Some(Arc::clone(p));
        }
        self.seen_project_at(revision)
    }

    pub(super) fn plan_get(&self, params: PlanGetParams) -> Result<Value> {
        let project = self.engine.project();
        let fp = &*project.floorplan;
        let revision = self.engine.revision();

        let filtered_layers: Vec<ResolvedLayerMap> = fp
            .layers
            .iter()
            .filter(|m| params.layers.is_empty() || params.layers.contains(&m.layer))
            .map(|m| resolve_layer(project, m))
            .collect();

        let reply = match params.encoding {
            PlanEncoding::Full => PlanGetReply {
                revision,
                encoding: PlanEncoding::Full,
                layers: filtered_layers,
                power: fp.power.clone(),
                intents: fp.intents.clone(),
                rough_positions: fp.rough_positions.clone(),
                proposals: fp.proposals.clone(),
                decisions: fp.decisions.clone(),
                compact: None,
            },
            PlanEncoding::Compact => {
                let text = format_compact(project, &filtered_layers);
                PlanGetReply {
                    revision,
                    encoding: PlanEncoding::Compact,
                    layers: Vec::new(),
                    power: Vec::new(),
                    intents: Vec::new(),
                    rough_positions: Vec::new(),
                    proposals: Vec::new(),
                    decisions: Vec::new(),
                    compact: Some(text),
                }
            }
        };

        Ok(serde_json::to_value(reply)?)
    }

    pub(super) fn plan_diff(&self, params: PlanDiffParams) -> Result<Value> {
        let to_rev = params.to_revision.unwrap_or_else(|| self.engine.revision());
        let from_project = self.snapshot_at(params.from_revision).ok_or_else(|| {
            sparksmith_core::Error::NotFound(format!(
                "plan.diff: revision {} is not available in this session's history",
                params.from_revision
            ))
        })?;
        let to_project = self.snapshot_at(to_rev).ok_or_else(|| {
            sparksmith_core::Error::NotFound(format!(
                "plan.diff: revision {to_rev} is not available in this session's history"
            ))
        })?;
        let d = diff(&from_project, &to_project);
        Ok(serde_json::to_value(PlanDiffReply {
            from_revision: params.from_revision,
            to_revision: to_rev,
            diff: d,
        })?)
    }

    pub(super) fn plan_notes(&self, params: PlanNotesParams) -> Result<Value> {
        let _context = self.engine.enter_context();
        let project = self.engine.project();
        let revision = self.engine.revision();

        let strategy = self.routing_strategy();
        let mut report = if let Some(proposal_id) = params.proposal {
            let proposal = project
                .floorplan
                .proposals
                .iter()
                .find(|p| p.id == proposal_id)
                .ok_or_else(|| {
                    sparksmith_core::Error::NotFound(format!(
                        "plan.notes: unknown proposal {proposal_id}"
                    ))
                })?;
            let preview = evaluate_proposal(project, &proposal.operations, |_| Vec::new())?;
            evaluate_notes_with_strategy(&preview.candidate, strategy.as_ref())
        } else {
            evaluate_notes_with_strategy(project, strategy.as_ref())
        };

        let summary = report.summary;
        if params.only_short {
            report.notes.retain(|n| n.status == NoteStatus::Short);
        }

        let reply = match params.encoding {
            PlanEncoding::Full => PlanNotesReply {
                revision,
                encoding: PlanEncoding::Full,
                proposal: params.proposal,
                summary,
                notes: report.notes,
                compact: None,
            },
            PlanEncoding::Compact => {
                let text = format_notes_compact(
                    params.proposal,
                    params.only_short,
                    summary,
                    &report.notes,
                );
                PlanNotesReply {
                    revision,
                    encoding: PlanEncoding::Compact,
                    proposal: params.proposal,
                    summary,
                    notes: Vec::new(),
                    compact: Some(text),
                }
            }
        };

        Ok(serde_json::to_value(reply)?)
    }

    pub(super) fn plan_place(&mut self, params: PlanPlaceParams) -> Result<Value> {
        let rev = params.expected_revision;
        if rev != self.engine.revision() {
            return Err(crate::Error::Document(sparksmith_core::Error::Stale {
                expected: rev,
                actual: self.engine.revision(),
            }));
        }
        let plan = {
            let _context = self.engine.enter_context();
            plan_legal_placement(
                self.engine.project(),
                &PlaceRequest {
                    instances: params.instances,
                    relocate_unlocked: params.relocate_unlocked,
                    dry_run: params.dry_run,
                },
            )?
        };
        if !params.dry_run && !plan.operations.is_empty() {
            let ops: Vec<Operation> = plan.operations.into_iter().map(Operation::Layout).collect();
            self.engine.apply_all_hosted(rev, ops, super::hosted())?;
        }
        Ok(serde_json::to_value(PlanPlaceReply {
            revision: self.engine.revision(),
            dry_run: params.dry_run,
            placed: plan.placed,
            unmet_intents: plan.unmet_intents,
            unplaceable: plan.unplaceable,
        })?)
    }

    pub(super) fn plan_suggest(&self) -> Result<Value> {
        let _context = self.engine.enter_context();
        let suggestions = suggest_proposals(self.engine.project());
        Ok(serde_json::to_value(PlanSuggestReply {
            revision: self.engine.revision(),
            suggestions,
        })?)
    }
}

fn resolve_layer(
    project: &Project,
    layer_map: &sparksmith_core::model::floorplan::LayerMap,
) -> ResolvedLayerMap {
    let corners = layer_map
        .corners
        .iter()
        .map(|c| {
            let at_nm = resolve_corner(project, &c.position).unwrap_or(PointNm::ORIGIN);
            ResolvedCorner {
                id: c.id,
                position: c.position.clone(),
                at_nm,
                at_mm: at_nm.to_mm_f64(),
            }
        })
        .collect();

    let edges = layer_map
        .edges
        .iter()
        .map(|e| {
            let areas: Vec<Id> = layer_map
                .areas
                .iter()
                .filter(|a| {
                    a.boundary
                        .iter()
                        .chain(a.holes.iter().flat_map(|h| h.iter()))
                        .any(|oe| oe.edge == e.id)
                })
                .map(|a| a.id)
                .collect();
            ResolvedEdge {
                id: e.id,
                start: e.start,
                end: e.end,
                bends_nm: e.bends.clone(),
                bends_mm: e.bends.iter().map(|b| b.to_mm_f64()).collect(),
                locked: e.locked,
                kind: e.kind,
                areas,
            }
        })
        .collect();

    let areas = layer_map
        .areas
        .iter()
        .map(|a| {
            let poly = area_polygon(project, layer_map, a).unwrap_or_default();
            let area_mm2 = polygon_area_mm2(&poly);
            ResolvedArea {
                id: a.id,
                name: a.name.clone(),
                boundary: a.boundary.clone(),
                holes: a.holes.clone(),
                polygon_mm: poly.iter().map(|p| p.to_mm_f64()).collect(),
                polygon_nm: poly,
                area_mm2,
                uses: a.uses.clone(),
                function: a.function.clone(),
                members: a.members.clone(),
                pour_net: a.pour_net,
                purpose: a.purpose.clone(),
                rationale: a.rationale.clone(),
            }
        })
        .collect();

    let corridors = layer_map
        .corridors
        .iter()
        .map(|c| {
            let length_mm = polyline_length_mm(&c.spine);
            ResolvedCorridor {
                id: c.id,
                name: c.name.clone(),
                net_groups: c.net_groups.clone(),
                spine_mm: c.spine.iter().map(|p| p.to_mm_f64()).collect(),
                spine_nm: c.spine.clone(),
                width_nm: c.width_nm,
                width_mm: c.width_nm.to_mm_f64(),
                length_mm,
                start_order: c.start_order.clone(),
                end_order: c.end_order.clone(),
                reference_layer: c.reference_layer,
                crossing: c.crossing,
                fast_lane: c.fast_lane,
                rationale: c.rationale.clone(),
            }
        })
        .collect();

    ResolvedLayerMap {
        layer: layer_map.layer,
        corners,
        edges,
        areas,
        corridors,
    }
}

fn format_compact(project: &Project, layers: &[ResolvedLayerMap]) -> String {
    use std::fmt::Write;
    let fp = &*project.floorplan;
    if fp.is_empty() {
        return "floorplan: empty".into();
    }
    let mut out = String::new();
    for lm in layers {
        let _ = writeln!(
            out,
            "layer {}: {} areas, {} edges ({} locked), {} corners, {} corridors",
            lm.layer.name(),
            lm.areas.len(),
            lm.edges.len(),
            lm.edges.iter().filter(|e| e.locked).count(),
            lm.corners.len(),
            lm.corridors.len()
        );
        for a in &lm.areas {
            let uses: Vec<&str> = a.uses.iter().map(|u| area_use_label(*u)).collect();
            let func = a.function.as_deref().unwrap_or("-");
            let edge_ids: Vec<Id> = a.boundary.iter().map(|oe| oe.edge).collect();
            let _ = writeln!(
                out,
                "  area {} `{}` [{}] fn={} {:.2}mm^2 edges={}",
                a.id,
                a.name,
                uses.join(","),
                func,
                a.area_mm2,
                format_id_list(&edge_ids)
            );
        }
        for e in &lm.edges {
            if let Some(layer_src) = fp.layer(lm.layer)
                && let Some(raw_edge) = layer_src.edge(e.id)
                && let Some(poly) = edge_polyline(project, layer_src, raw_edge)
            {
                let lock = if e.locked { " locked" } else { "" };
                let _ = writeln!(
                    out,
                    "  edge {} ({}->{}) {} bends={} len={:.2}mm areas={}{}",
                    e.id,
                    e.start,
                    e.end,
                    edge_kind_label(e.kind),
                    e.bends_nm.len(),
                    polyline_length_mm(&poly),
                    format_id_list(&e.areas),
                    lock
                );
            }
        }
        for c in &lm.corridors {
            let fast = if c.fast_lane { " fast_lane" } else { "" };
            let _ = writeln!(
                out,
                "  corridor {} `{}` w={:.3}mm len={:.2}mm{}",
                c.id, c.name, c.width_mm, c.length_mm, fast
            );
        }
    }
    if !fp.power.is_empty() {
        let _ = writeln!(out, "power: {} rails", fp.power.len());
        for r in &fp.power {
            let _ = writeln!(
                out,
                "  rail net={} `{}` loads={} branches={}",
                r.net,
                project.net_name(r.net),
                r.loads.len(),
                r.branches.len()
            );
        }
    }
    if !fp.intents.is_empty() {
        let _ = writeln!(out, "intents: {}", fp.intents.len());
    }
    if !fp.rough_positions.is_empty() {
        let _ = writeln!(out, "rough_positions: {}", fp.rough_positions.len());
    }
    if !fp.proposals.is_empty() || !fp.decisions.is_empty() {
        let _ = writeln!(
            out,
            "proposals: {} decisions: {}",
            fp.proposals.len(),
            fp.decisions.len()
        );
    }
    out.trim_end().to_owned()
}

fn area_use_label(use_kind: AreaUse) -> &'static str {
    match use_kind {
        AreaUse::Parts => "parts",
        AreaUse::Routing => "routing",
        AreaUse::Pour => "pour",
        AreaUse::Return => "return",
        AreaUse::Quiet => "quiet",
        AreaUse::Isolation => "isolation",
        AreaUse::Reserve => "reserve",
        AreaUse::KeepClear => "keep_clear",
    }
}

fn edge_kind_label(kind: PlanEdgeKind) -> &'static str {
    match kind {
        PlanEdgeKind::Interior => "interior",
        PlanEdgeKind::BoardOutline => "board_outline",
    }
}

fn format_id_list(ids: &[Id]) -> String {
    let mut out = String::from("[");
    for (idx, id) in ids.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&id.to_string());
    }
    out.push(']');
    out
}

fn note_status_label(status: NoteStatus) -> &'static str {
    match status {
        NoteStatus::Fits => "fits",
        NoteStatus::Short => "short",
        NoteStatus::NotEstimated => "not_estimated",
    }
}

fn note_kind_label(kind: NoteKind) -> &'static str {
    match kind {
        NoteKind::CorridorWidth => "corridor_width",
        NoteKind::CorridorRoom => "corridor_room",
        NoteKind::Crossings => "crossings",
        NoteKind::AreaFill => "area_fill",
        NoteKind::ReferenceUnderFastLane => "reference_under_fast_lane",
        NoteKind::CurrentWidth => "current_width",
        NoteKind::Length => "length",
        NoteKind::VoltageDrop => "voltage_drop",
        NoteKind::Height => "height",
    }
}

fn format_notes_compact(
    proposal: Option<Id>,
    only_short: bool,
    summary: PlanNotesSummary,
    notes: &[PlanNote],
) -> String {
    use std::fmt::Write;
    if summary.fits == 0 && summary.short == 0 && summary.not_estimated == 0 && notes.is_empty() {
        return "plan notes: empty".into();
    }
    let mut out = String::new();
    let _ = write!(
        out,
        "plan notes: {} fits, {} short, {} not estimated",
        summary.fits, summary.short, summary.not_estimated
    );
    if let Some(pid) = proposal {
        let _ = write!(out, " (proposal {pid})");
    }
    if only_short {
        out.push_str(" (short only)");
    }
    out.push('\n');
    for n in notes {
        let layer_part = n
            .layer
            .map(|l| format!(" {}", l.name()))
            .unwrap_or_default();
        let metrics = match (&n.need, &n.have, &n.margin) {
            (Some(need), Some(have), Some(margin)) => {
                format!(" need={need} have={have} margin={margin}")
            }
            (Some(need), Some(have), None) => format!(" need={need} have={have}"),
            (None, Some(have), None) => format!(" have={have}"),
            _ => String::new(),
        };
        let _ = writeln!(
            out,
            "  [{}] {} ({}{}){} — {}",
            note_status_label(n.status),
            n.id,
            note_kind_label(n.kind),
            layer_part,
            metrics,
            n.reason
        );
    }
    out.trim_end().to_owned()
}
