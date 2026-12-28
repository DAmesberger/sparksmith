//! Session handlers for reading, diffing, evaluating notes, placing parts, and
//! suggesting proposals on the staged floorplan (`plan.get`, `plan.diff`,
//! `plan.notes`, `plan.place`, `plan.suggest`).
use super::Session;
use crate::Result;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sparksmith_core::Operation;
use sparksmith_core::geometry::point_valid;
use sparksmith_core::ids::Id;
use sparksmith_core::layout::blocks::{ArrangedBlockPart, BlockArrangeRequest, arrange_block};
use sparksmith_core::layout::{LayoutCommand, board_placeable, placement_overlap_conflict};
use sparksmith_core::model::floorplan::{
    AreaMembers, AreaUse, CornerPosition, CorridorNetGroup, CrossingPolicy, OrientedEdge,
    PlacementIntent, PlanDecision, PlanEdgeKind, PlanProposal, PowerRailPlan, Rationale,
    RoughPosition,
};
use sparksmith_core::model::{CopperLayer, Layer, Placement, Project};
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
use sparksmith_core::units::{Angle, Nm, PointNm};
use std::collections::{BTreeSet, VecDeque};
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

fn default_top_layer() -> Layer {
    Layer::Top
}

/// One explicit verified placement pose (e.g. from a sampled L5 option in
/// `plan.sample_placements`) to commit atomically without re-running rough placement.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExplicitPose {
    pub instance: Id,
    /// Target board coordinates `[x_mm, y_mm]`.
    pub position: [f64; 2],
    /// Rotation in degrees counter-clockwise (default `0.0`).
    #[serde(default)]
    pub rotation_deg: f64,
    /// Board side (`top` or `bottom`, default `top`). Also accepts `"layer"`.
    #[serde(default = "default_top_layer", alias = "layer")]
    pub side: Layer,
}

/// Parameters for `plan.place`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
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
    /// Optional explicit verified poses (e.g. from a chosen `plan.sample_placements`
    /// option). When non-empty, validates and commits these exact poses atomically
    /// instead of re-solving rough poses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub poses: Vec<ExplicitPose>,
}

/// Parameters for `plan.apply_option`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanApplyOptionParams {
    /// The document revision this request was prepared against.
    pub expected_revision: u64,
    /// Option identifier from the cached `plan.sample_placements` result at
    /// `expected_revision` (e.g. `"option_a"`, `"option_b"`, `"option_c"`, or
    /// `"Option A"`). When set, resolves the option's complete verified poses
    /// server-side without needing to copy `poses` back through MCP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_id: Option<String>,
    /// Exact verified poses from a sampled placement option to commit atomically.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub poses: Vec<ExplicitPose>,
    /// When true, validates the poses without modifying the board.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
}

/// Parameters for `block.arrange`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BlockArrangeParams {
    /// The document revision this request was prepared against.
    pub expected_revision: u64,
    /// Target block ID.
    pub block: Id,
    /// Optional anchor instance override (defaults to the block's blueprint
    /// anchor or its largest member).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<Id>,
    /// When true, computes tight relative poses without modifying the board.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
}

/// Reply for `block.arrange`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BlockArrangeReply {
    pub revision: u64,
    #[serde(default)]
    pub dry_run: bool,
    pub block: Id,
    pub anchor: Id,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arranged: Vec<ArrangedBlockPart>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unplaceable: Vec<String>,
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
        if !params.poses.is_empty() {
            return self.apply_explicit_poses(
                params.expected_revision,
                params.poses,
                params.dry_run,
            );
        }
        let rev = params.expected_revision;
        if rev != self.engine.revision() {
            return Err(crate::Error::Document(sparksmith_core::Error::Stale {
                expected: rev,
                actual: self.engine.revision(),
            }));
        }
        let requested_instances = params.instances.clone();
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
        if !params.dry_run && plan.operations.is_empty() && plan.placed.is_empty() {
            let project = self.engine.project();
            let unplaced: Vec<String> = if requested_instances.is_empty() {
                project
                    .instances
                    .iter()
                    .filter(|inst| {
                        project.placement_of(inst.id).is_none()
                            && board_placeable(project, inst.id)
                    })
                    .map(|inst| inst.designator.clone())
                    .collect()
            } else {
                requested_instances
                    .iter()
                    .filter(|&&id| {
                        project.placement_of(id).is_none() && board_placeable(project, id)
                    })
                    .filter_map(|&id| project.instance(id).map(|inst| inst.designator.clone()))
                    .collect()
            };
            if !unplaced.is_empty() {
                let shown: Vec<&str> = unplaced.iter().take(8).map(String::as_str).collect();
                let sample = if unplaced.len() > 8 {
                    format!("{} (+{} more)", shown.join(", "), unplaced.len() - 8)
                } else {
                    shown.join(", ")
                };
                let unplaceable_note = if !plan.unplaceable.is_empty() {
                    let details: Vec<String> = plan
                        .unplaceable
                        .iter()
                        .take(5)
                        .map(|u| format!("{}: {}", u.designator, u.reason))
                        .collect();
                    format!(" Unplaceable: {}.", details.join("; "))
                } else {
                    String::new()
                };
                return Err(crate::Error::Document(sparksmith_core::Error::Conflict(
                    format!(
                        "plan.place made zero progress while {} board-placeable component(s) remain unplaced ({sample}).{unplaceable_note} Add rough positions/intents (plan.rough_place / plan.intent_set), pass explicit `instances`, or run plan.sample_placements and commit with plan.apply_option {{\"option_id\": \"option_a\"}}.",
                        unplaced.len(),
                    ),
                )));
            }
        }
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

    pub(super) fn plan_apply_option(&mut self, params: PlanApplyOptionParams) -> Result<Value> {
        if params.expected_revision != self.engine.revision() {
            return Err(crate::Error::Document(sparksmith_core::Error::Stale {
                expected: params.expected_revision,
                actual: self.engine.revision(),
            }));
        }
        let poses = if let Some(raw_id) = params.option_id.as_deref() {
            let Some((cached_rev, cached)) = self.last_sampled_placements.as_ref() else {
                return Err(crate::Error::Document(sparksmith_core::Error::Invalid(
                    format!(
                        "plan.apply_option: no cached plan.sample_placements result for revision {}; run plan.sample_placements first",
                        params.expected_revision
                    ),
                )));
            };
            if *cached_rev != params.expected_revision {
                return Err(crate::Error::Document(sparksmith_core::Error::Invalid(
                    format!(
                        "plan.apply_option: cached plan.sample_placements result is for revision {cached_rev}, not {}; re-run plan.sample_placements first",
                        params.expected_revision
                    ),
                )));
            }
            let normalize = |s: &str| {
                s.trim()
                    .to_ascii_lowercase()
                    .replace([' ', '-'], "_")
            };
            let wanted = normalize(raw_id);
            let wanted_short = match wanted.as_str() {
                "a" => Some("option_a"),
                "b" => Some("option_b"),
                "c" => Some("option_c"),
                _ => None,
            };
            let Some(option) = cached.options.iter().find(|opt| {
                let oid = normalize(&opt.id);
                let olabel = normalize(&opt.label);
                oid == wanted
                    || olabel == wanted
                    || wanted_short.is_some_and(|short| oid == short)
            }) else {
                let available: Vec<&str> =
                    cached.options.iter().map(|o| o.id.as_str()).collect();
                return Err(crate::Error::Document(sparksmith_core::Error::NotFound(
                    format!(
                        "plan.apply_option: unknown option_id `{raw_id}`; available cached options: [{}]",
                        available.join(", ")
                    ),
                )));
            };
            if option.plan.placed.is_empty() {
                return Err(crate::Error::Document(sparksmith_core::Error::Invalid(
                    format!(
                        "plan.apply_option: cached option `{}` contains 0 placement poses",
                        option.id
                    ),
                )));
            }
            option
                .plan
                .placed
                .iter()
                .map(|p| ExplicitPose {
                    instance: p.instance,
                    position: p.position.to_mm_f64(),
                    rotation_deg: p.rotation.to_degrees_f64(),
                    side: p.side,
                })
                .collect()
        } else {
            params.poses
        };
        self.apply_explicit_poses(params.expected_revision, poses, params.dry_run)
    }

    fn apply_explicit_poses(
        &mut self,
        expected_revision: u64,
        poses: Vec<ExplicitPose>,
        dry_run: bool,
    ) -> Result<Value> {
        if expected_revision != self.engine.revision() {
            return Err(crate::Error::Document(sparksmith_core::Error::Stale {
                expected: expected_revision,
                actual: self.engine.revision(),
            }));
        }
        if poses.is_empty() {
            return Err(crate::Error::Document(sparksmith_core::Error::Invalid(
                "plan.apply_option requires either `option_id` (from plan.sample_placements) or at least one pose".into(),
            )));
        }

        let (ops, placed) = {
            let _context = self.engine.enter_context();
            let project = self.engine.project();
            let mut seen = BTreeSet::new();
            let mut trial = project.clone();
            let mut ops = Vec::with_capacity(poses.len());
            let mut placed = Vec::with_capacity(poses.len());

            for entry in &poses {
                if !seen.insert(entry.instance) {
                    return Err(crate::Error::Document(sparksmith_core::Error::Invalid(
                        format!("duplicate pose for instance {}", entry.instance),
                    )));
                }
                let Some(inst) = project.instance(entry.instance) else {
                    return Err(crate::Error::Document(sparksmith_core::Error::NotFound(
                        format!("unknown instance {}", entry.instance),
                    )));
                };
                if !board_placeable(project, entry.instance) {
                    return Err(crate::Error::Document(sparksmith_core::Error::Conflict(
                        format!("{} has no physical footprint selected", inst.designator),
                    )));
                }
                if project
                    .placement_of(entry.instance)
                    .is_some_and(|p| p.locked)
                    || sparksmith_core::instances::blocks::block_of(project, entry.instance)
                        .is_some_and(|b| b.locked)
                {
                    return Err(crate::Error::Document(sparksmith_core::Error::Conflict(
                        format!("{} is locked and cannot be moved", inst.designator),
                    )));
                }
                if !point_valid(entry.position) || !entry.rotation_deg.is_finite() {
                    return Err(crate::Error::Document(sparksmith_core::Error::Invalid(
                        format!("non-finite pose for {}", inst.designator),
                    )));
                }
                let pos_nm = PointNm::from_mm_f64_rounded(entry.position)?;
                let rot_angle = Angle::normalized((entry.rotation_deg * 1000.0).round() as i64);
                let relocated = project.placement_of(entry.instance).is_some();

                if let Some(existing) = trial
                    .placements
                    .iter_mut()
                    .find(|p| p.instance == entry.instance)
                {
                    existing.position = pos_nm;
                    existing.rotation_mdeg = rot_angle;
                    existing.layer = entry.side;
                } else {
                    let at = trial
                        .placements
                        .partition_point(|p| p.instance < entry.instance);
                    trial.placements.insert(
                        at,
                        Placement {
                            instance: entry.instance,
                            position: pos_nm,
                            rotation_mdeg: rot_angle,
                            layer: entry.side,
                            locked: false,
                            fill_override: Default::default(),
                            pad_fill_overrides: Vec::new(),
                        },
                    );
                }

                let cmd = if relocated {
                    LayoutCommand::MoveParts {
                        moves: vec![sparksmith_core::layout::arrange::PartMove {
                            instance: entry.instance,
                            position: entry.position,
                            rotation_deg: entry.rotation_deg,
                            layer: entry.side,
                        }],
                        copper: None,
                    }
                } else {
                    LayoutCommand::Place {
                        instance: entry.instance,
                        position: entry.position,
                        rotation_deg: entry.rotation_deg,
                        layer: entry.side,
                    }
                };
                ops.push(Operation::Layout(cmd));
                placed.push(PlacedPartResult {
                    instance: entry.instance,
                    designator: inst.designator.clone(),
                    side: entry.side,
                    position: pos_nm,
                    rotation: rot_angle,
                    relocated,
                    displacement_mm: 0.0,
                });
            }

            // Verify zero courtyard or SMD/through-hole pad overlap across the
            // entire committed state before mutating the board!
            for entry in &poses {
                if let Some(conflict) = placement_overlap_conflict(
                    &trial,
                    entry.instance,
                    entry.position,
                    entry.rotation_deg,
                    entry.side,
                ) {
                    return Err(crate::Error::Document(sparksmith_core::Error::Conflict(
                        format!("pose rejected: {conflict}"),
                    )));
                }
            }

            (ops, placed)
        };

        if !dry_run && !ops.is_empty() {
            self.engine
                .apply_all_hosted(expected_revision, ops, super::hosted())?;
        }
        Ok(serde_json::to_value(PlanPlaceReply {
            revision: self.engine.revision(),
            dry_run,
            placed,
            unmet_intents: Vec::new(),
            unplaceable: Vec::new(),
        })?)
    }

    pub(super) fn block_arrange(&mut self, params: BlockArrangeParams) -> Result<Value> {
        let rev = params.expected_revision;
        if rev != self.engine.revision() {
            return Err(crate::Error::Document(sparksmith_core::Error::Stale {
                expected: rev,
                actual: self.engine.revision(),
            }));
        }
        let plan = {
            let _context = self.engine.enter_context();
            arrange_block(
                self.engine.project(),
                &BlockArrangeRequest {
                    block: params.block,
                    anchor: params.anchor,
                    dry_run: params.dry_run,
                },
            )?
        };
        if !params.dry_run && !plan.operations.is_empty() {
            let ops: Vec<Operation> = plan.operations.into_iter().map(Operation::Layout).collect();
            self.engine.apply_all_hosted(rev, ops, super::hosted())?;
        }
        Ok(serde_json::to_value(BlockArrangeReply {
            revision: self.engine.revision(),
            dry_run: params.dry_run,
            block: plan.block,
            anchor: plan.anchor,
            arranged: plan.arranged,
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
        NoteKind::Decoupling => "decoupling",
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
