//! Stored floorplan data model (`docs/design/autorouter.md` §3.1, Slice P2):
//! data and lookups only, with zero floating-point fields (every length and
//! coordinate is an integer `Nm` / `PointNm`, every rotation an integer
//! `Angle`, and every board-edge fraction an integer ppm `0..=1_000_000`).
//!
//! Domain rules, geometry resolution, validation, board-following and commands
//! live in `crate::plan`.
use crate::ids::Id;
use crate::model::{CopperLayer, Layer, Project};
use crate::rules::NetClassId;
use crate::rules::signal::{DiffPairId, LengthGroupId};
use crate::shared::Shared;
use crate::units::{Angle, Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Parts-per-million denominator for [`CornerPosition::BoardEdge`] and
/// [`PlacementIntent::Edge`] fractions along a named board edge.
pub const ALONG_PPM_MAX: u32 = 1_000_000;

/// Persistence bounds for floorplan collections and text fields.
pub const MAX_LAYERS: usize = 64;
pub const MAX_CORNERS_PER_LAYER: usize = 4096;
pub const MAX_EDGES_PER_LAYER: usize = 8192;
pub const MAX_AREAS_PER_LAYER: usize = 1024;
pub const MAX_CORRIDORS_PER_LAYER: usize = 1024;
pub const MAX_BENDS_PER_EDGE: usize = 256;
pub const MAX_SPINE_POINTS: usize = 512;
pub const MAX_BOUNDARY_EDGES: usize = 512;
pub const MAX_HOLES_PER_AREA: usize = 64;
pub const MAX_NAME_LEN: usize = 64;
pub const MAX_TEXT_LEN: usize = 1024;
pub const MAX_POWER_RAILS: usize = 256;
pub const MAX_POWER_LOADS: usize = 1024;
pub const MAX_POWER_BRANCHES: usize = 1024;
pub const MAX_INTENTS: usize = 4096;
pub const MAX_ROUGH_POSITIONS: usize = 4096;
pub const MAX_PROPOSALS: usize = 1024;
pub const MAX_DECISIONS: usize = 4096;
pub const MAX_FACTS_PER_RATIONALE: usize = 64;

/// One persisted, typed floorplan stored on [`Project`].
///
/// Omitted from serialized JSON when empty (`skip_serializing_if`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Floorplan {
    /// Per-copper-layer planar maps of corners, shared edges, areas and corridors.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layers: Vec<LayerMap>,
    /// Power distribution plans keyed by rail net ID.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub power: Vec<PowerRailPlan>,
    /// Placement intents (constraints, not coordinates).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub intents: Vec<PlacementIntent>,
    /// Rough positions for parts that are not placed on the board yet (Decision 33).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rough_positions: Vec<RoughPosition>,
    /// Revision proposals recorded by the planner or solvers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proposals: Vec<PlanProposal>,
    /// Decision log recording accept/decline/replace outcomes for replayability.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<PlanDecision>,
}

impl Floorplan {
    pub fn is_empty(&self) -> bool {
        self.layers.is_empty()
            && self.power.is_empty()
            && self.intents.is_empty()
            && self.rough_positions.is_empty()
            && self.proposals.is_empty()
            && self.decisions.is_empty()
    }

    pub fn layer(&self, layer: CopperLayer) -> Option<&LayerMap> {
        self.layers.iter().find(|m| m.layer == layer)
    }

    pub fn layer_mut(&mut self, layer: CopperLayer) -> &mut LayerMap {
        if let Some(pos) = self.layers.iter().position(|m| m.layer == layer) {
            return &mut self.layers[pos];
        }
        self.layers.push(LayerMap {
            layer,
            corners: Vec::new(),
            edges: Vec::new(),
            areas: Vec::new(),
            corridors: Vec::new(),
        });
        self.layers.sort_by_key(|m| m.layer);
        let pos = self
            .layers
            .iter()
            .position(|m| m.layer == layer)
            .unwrap_or(0);
        &mut self.layers[pos]
    }

    /// Remove layers that hold no corners, edges, areas or corridors.
    pub fn prune_empty_layers(&mut self) {
        self.layers.retain(|m| !m.is_empty());
    }

    /// Whether every internal collection is already in canonical save order.
    pub fn is_sorted(&self) -> bool {
        self.layers.is_sorted_by_key(|l| l.layer)
            && self.layers.iter().all(LayerMap::is_sorted)
            && self.power.is_sorted_by_key(|p| p.net)
            && self.power.iter().all(PowerRailPlan::is_sorted)
            && self.intents.is_sorted()
            && self.rough_positions.is_sorted_by_key(|r| r.instance)
            && self.proposals.is_sorted_by_key(|p| p.id)
            && self.decisions.is_sorted_by_key(|d| d.id)
    }

    /// Sort every internal collection into canonical save order.
    pub fn sort_in_place(&mut self) {
        self.layers.sort_by_key(|l| l.layer);
        for layer in &mut self.layers {
            layer.sort_in_place();
        }
        self.power.sort_by_key(|p| p.net);
        for rail in &mut self.power {
            rail.sort_in_place();
        }
        self.intents.sort();
        self.rough_positions.sort_by_key(|r| r.instance);
        self.proposals.sort_by_key(|p| p.id);
        self.decisions.sort_by_key(|d| d.id);
    }
}

/// Planar map of one copper layer: corners, shared edges, non-overlapping areas,
/// and routing corridors lying over them.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LayerMap {
    pub layer: CopperLayer,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub corners: Vec<PlanCorner>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edges: Vec<PlanEdge>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub areas: Vec<PlanArea>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub corridors: Vec<PlanCorridor>,
}

impl LayerMap {
    pub fn is_empty(&self) -> bool {
        self.corners.is_empty()
            && self.edges.is_empty()
            && self.areas.is_empty()
            && self.corridors.is_empty()
    }

    pub fn corner(&self, id: Id) -> Option<&PlanCorner> {
        crate::model::by_id(&self.corners, id, |c| c.id)
    }

    pub fn edge(&self, id: Id) -> Option<&PlanEdge> {
        crate::model::by_id(&self.edges, id, |e| e.id)
    }

    pub fn area(&self, id: Id) -> Option<&PlanArea> {
        crate::model::by_id(&self.areas, id, |a| a.id)
    }

    pub fn corridor(&self, id: Id) -> Option<&PlanCorridor> {
        crate::model::by_id(&self.corridors, id, |c| c.id)
    }

    pub fn is_sorted(&self) -> bool {
        self.corners.is_sorted_by_key(|c| c.id)
            && self.edges.is_sorted_by_key(|e| e.id)
            && self.areas.is_sorted_by_key(|a| a.id)
            && self.areas.iter().all(PlanArea::is_sorted)
            && self.corridors.is_sorted_by_key(|c| c.id)
    }

    pub fn sort_in_place(&mut self) {
        self.corners.sort_by_key(|c| c.id);
        self.edges.sort_by_key(|e| e.id);
        self.areas.sort_by_key(|a| a.id);
        for area in &mut self.areas {
            area.sort_in_place();
        }
        self.corridors.sort_by_key(|c| c.id);
    }
}

/// A corner vertex of a layer's planar map. Three or more areas can meet at one corner.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PlanCorner {
    pub id: Id,
    pub position: CornerPosition,
}

/// Where a [`PlanCorner`] sits: a free board coordinate or anchored along a named
/// board outline edge so its resolved position follows board outline edits automatically.
#[derive(
    Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CornerPosition {
    Free {
        at: PointNm,
    },
    /// Anchored to a named board edge (`"bottom"`, `"right"`, `"top"`, `"left"`,
    /// or a sketch edge name) at `along_ppm` in `0..=1_000_000`.
    BoardEdge {
        edge: String,
        along_ppm: u32,
    },
}

/// Whether a [`PlanEdge`] lies in the board interior or along the board outline.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum PlanEdgeKind {
    #[default]
    Interior,
    BoardOutline,
}

/// An undirected edge between two [`PlanCorner`]s, stored ONCE per layer so
/// adjacent areas refer to the same edge ID via [`OrientedEdge`].
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PlanEdge {
    pub id: Id,
    pub start: Id,
    pub end: Id,
    /// Optional interior polyline vertices between `start` and `end`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bends: Vec<PointNm>,
    /// While locked, neither the edge nor its endpoint corners may be moved or
    /// destroyed by any drag, solver or command until unlocked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub locked: bool,
    #[serde(default)]
    pub kind: PlanEdgeKind,
}

/// A directed reference to a [`PlanEdge`] in an area's boundary or hole loop.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct OrientedEdge {
    pub edge: Id,
    /// When true, traverses the edge from `end` to `start` (reversing `bends`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reversed: bool,
}

/// Closed set of area uses (Decision 24): solvers treat each differently.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum AreaUse {
    Parts,
    Routing,
    Pour,
    Return,
    Quiet,
    Isolation,
    Reserve,
    KeepClear,
}

/// Explicit members assigned to a [`PlanArea`].
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AreaMembers {
    /// Component instance IDs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<Id>,
    /// Layout block IDs (`docs/design/layout-blocks.md` §8).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<Id>,
    /// Net IDs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nets: Vec<Id>,
    /// Named net groups or class labels.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
}

impl AreaMembers {
    pub fn is_empty(&self) -> bool {
        self.parts.is_empty()
            && self.blocks.is_empty()
            && self.nets.is_empty()
            && self.groups.is_empty()
    }

    pub fn is_sorted(&self) -> bool {
        self.parts.is_sorted()
            && self.blocks.is_sorted()
            && self.nets.is_sorted()
            && self.groups.is_sorted()
    }

    pub fn sort_in_place(&mut self) {
        self.parts.sort();
        self.parts.dedup();
        self.blocks.sort();
        self.blocks.dedup();
        self.nets.sort();
        self.nets.dedup();
        self.groups.sort();
        self.groups.dedup();
    }
}

/// A planned region on one copper layer, bounded by [`OrientedEdge`] loops.
/// Areas on the same layer never overlap and need not cover the whole board.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PlanArea {
    pub id: Id,
    pub name: String,
    pub boundary: Vec<OrientedEdge>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub holes: Vec<Vec<OrientedEdge>>,
    pub uses: Vec<AreaUse>,
    /// Library-data function label (e.g., `"power"`, `"digital"`, `"analog"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function: Option<String>,
    #[serde(default, skip_serializing_if = "AreaMembers::is_empty")]
    pub members: AreaMembers,
    /// Net carried by a pour when `uses` includes [`AreaUse::Pour`] or [`AreaUse::Return`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pour_net: Option<Id>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub purpose: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<Rationale>,
}

impl PlanArea {
    pub fn is_sorted(&self) -> bool {
        self.uses.is_sorted() && self.members.is_sorted()
    }

    pub fn sort_in_place(&mut self) {
        self.uses.sort();
        self.uses.dedup();
        self.members.sort_in_place();
    }
}

/// A net, pair, length group, net class or named group carried by a corridor.
#[derive(
    Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CorridorNetGroup {
    Net { net: Id },
    DiffPair { pair: DiffPairId },
    LengthGroup { group: LengthGroupId },
    NetClass { class: NetClassId },
    Label { name: String },
}

/// Whether other corridors may cross this corridor and how.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum CrossingPolicy {
    #[default]
    AllowByVia,
    Forbid,
    AllowSameLayer,
}

/// A planned routing lane lying over a layer's areas.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PlanCorridor {
    pub id: Id,
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub net_groups: Vec<CorridorNetGroup>,
    /// Centre-line polyline of the corridor.
    pub spine: Vec<PointNm>,
    pub width_nm: Nm,
    /// Planned arrival order of net IDs at the start of `spine`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub start_order: Vec<Id>,
    /// Planned arrival order of net IDs at the end of `spine`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub end_order: Vec<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_layer: Option<CopperLayer>,
    #[serde(default)]
    pub crossing: CrossingPolicy,
    /// A fast lane requests its reference layer, no layer change, and routing first.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast_lane: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<Rationale>,
}

/// Power distribution plan for one rail net.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PowerRailPlan {
    pub net: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_instance: Option<Id>,
    /// Nominal rail voltage in millivolts (integer; `None` when unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voltage_mv: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loads: Vec<PowerLoad>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub branches: Vec<PowerBranch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_net: Option<Id>,
    /// Instances acting as star-ground / net-tie anchors on this rail.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tie_instances: Vec<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<Rationale>,
}

impl PowerRailPlan {
    pub fn is_sorted(&self) -> bool {
        self.loads.is_sorted_by_key(|l| l.instance) && self.tie_instances.is_sorted()
    }

    pub fn sort_in_place(&mut self) {
        self.loads.sort_by_key(|l| l.instance);
        self.tie_instances.sort();
        self.tie_instances.dedup();
    }
}

/// One load drawing current from a [`PowerRailPlan`].
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PowerLoad {
    pub instance: Id,
    /// Maximum load current in microamps; `None` means unknown (never assumed zero).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_ua: Option<u32>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

/// How one branch of a power tree is carried in copper.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PowerCarrier {
    Track { width_nm: Nm, layer: CopperLayer },
    Pour { area: Id },
    Plane { layer: CopperLayer },
}

/// One branch of a rail's power tree.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PowerBranch {
    pub name: String,
    pub from: String,
    pub to: String,
    /// Branch current in microamps; `None` means unknown (not sized).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_ua: Option<u32>,
    pub carrier: PowerCarrier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<Rationale>,
}

/// Placement intent constraint (not coordinates).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PlacementIntent {
    /// Place `instance` along a named board edge, optionally at `along_ppm`
    /// (`0..=1_000_000`) and optionally fixed there.
    Edge {
        instance: Id,
        edge: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        along_ppm: Option<u32>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        fixed: bool,
    },
    /// Place `instance` inside floorplan `area`.
    InArea { instance: Id, area: Id },
    /// Keep `instance` near `target_instance`, with an optional sourced distance
    /// limit (`max_distance_nm` comes only from the person or a cited rule).
    Near {
        instance: Id,
        target_instance: Id,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_distance_nm: Option<Nm>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        source: String,
    },
    /// Keep a layout `block` together, optionally inside floorplan `area`.
    Block {
        block: Id,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        area: Option<Id>,
    },
    /// Constrain `instance` to a board side (`Top` or `Bottom`).
    Side { instance: Id, side: Layer },
    /// Constrain `instance` to a specific rotation angle.
    Orientation { instance: Id, angle_mdeg: Angle },
}

/// Rough position for a part that is NOT placed on the board yet (Decision 33).
/// Placing the part automatically removes its rough position.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RoughPosition {
    pub instance: Id,
    pub side: Layer,
    pub position: PointNm,
    pub rotation_mdeg: Angle,
}

/// A reference to a fact that supports a [`Rationale`].
#[derive(
    Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FactRef {
    NetProfile { net: Id },
    Rule { key: String },
    PlanElement { id: Id },
    PlanNote { note: String },
    Document { citation: String },
}

/// One-sentence explanation plus structured references to the facts it rests on.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Rationale {
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub facts: Vec<FactRef>,
}

/// Kind of a [`PlanProposal`] (§3.1).
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum ProposalKind {
    MovePart,
    RotatePart,
    ReshapeEdge,
    ReshapeCorridor,
    ChangeLayer,
    ChangeCarrier,
    ChangeStackup,
    AskRule,
}

/// Lifecycle state of a [`PlanProposal`].
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    #[default]
    Open,
    Accepted,
    Declined,
    Replaced,
}

/// One typed operation carried by a [`PlanProposal`]. Integer units only so
/// `model/floorplan.rs` stays 100% free of `f64` length fields.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProposalOp {
    /// Move or rotate a part (updates `RoughPosition` if unplaced, or moves a
    /// placed part via `LayoutCommand::MoveParts`).
    MovePart {
        instance: Id,
        position: PointNm,
        rotation_mdeg: Angle,
        side: Layer,
    },
    /// Reshape an unlocked floorplan edge's intermediate bend points.
    ReshapeEdge {
        layer: CopperLayer,
        edge: Id,
        bends: Vec<PointNm>,
    },
    /// Move an unlocked floorplan corner.
    MoveCorner {
        layer: CopperLayer,
        corner: Id,
        position: CornerPosition,
    },
    /// Reshape a corridor's spine and/or planned width.
    ReshapeCorridor {
        layer: CopperLayer,
        corridor: Id,
        spine: Vec<PointNm>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width_nm: Option<Nm>,
    },
    /// Move a corridor onto another copper layer.
    ChangeCorridorLayer {
        from_layer: CopperLayer,
        to_layer: CopperLayer,
        corridor: Id,
    },
    /// Change the carrier of a named branch in a rail's power plan.
    SetPowerBranchCarrier {
        net: Id,
        branch_name: String,
        carrier: PowerCarrier,
    },
    /// Add or replace a placement intent.
    SetIntent { intent: PlacementIntent },
}

/// One engine-computed before/after metric attached to a [`PlanProposal`].
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProposalMetric {
    pub label: String,
    pub before: String,
    pub after: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub improved: Option<bool>,
}

/// A recorded proposal on the floorplan.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PlanProposal {
    pub id: Id,
    pub kind: ProposalKind,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub operations: Vec<ProposalOp>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metrics: Vec<ProposalMetric>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes_answered: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<Rationale>,
    #[serde(default)]
    pub status: ProposalStatus,
    pub created_revision: u64,
}

/// Outcome recorded in a [`PlanDecision`].
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum DecisionOutcome {
    Accepted,
    Declined,
    ReplacedByProposal,
    ReplacedByHandEdit,
}

/// One entry in the floorplan's replayable decision log.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PlanDecision {
    pub id: Id,
    pub proposal: Id,
    pub outcome: DecisionOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced_by: Option<Id>,
    pub by: String,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

/// Every global object identity allocated inside `project.floorplan`.
/// Called from [`crate::model::collections`].
pub fn ids(project: &Project) -> impl Iterator<Item = Id> + '_ {
    let fp = &*project.floorplan;
    fp.layers
        .iter()
        .flat_map(|layer| {
            layer
                .corners
                .iter()
                .map(|c| c.id)
                .chain(layer.edges.iter().map(|e| e.id))
                .chain(layer.areas.iter().map(|a| a.id))
                .chain(layer.corridors.iter().map(|c| c.id))
        })
        .chain(fp.proposals.iter().map(|p| p.id))
        .chain(fp.decisions.iter().map(|d| d.id))
}

/// Sort `floorplan` into canonical save order without breaking copy-on-write
/// sharing when it is already sorted. Called from [`crate::format::order::sort`]
/// via [`crate::model::collections`].
pub fn sort(floorplan: &mut Shared<Floorplan>) {
    if floorplan.is_sorted() {
        return;
    }
    floorplan.sort_in_place();
}
