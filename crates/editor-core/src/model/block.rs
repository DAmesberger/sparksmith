//! Blocks saved with the design (docs/design/layout-blocks.md): data only.
//! Who may be in a block, slot matching, and blueprint rule evaluation are
//! `instances::blocks`'s rules; what moves a block on the board, its border,
//! and blueprint capture/application are `layout::blocks`'s.
use crate::ids::{Id, SheetId};
use crate::model::{CopperLayer, Layer};
use crate::units::{Angle, Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Bytes of a block's name.
pub const MAX_BLOCK_NAME: usize = 64;

/// Bytes of a slot or parameter identifier inside a blueprint.
pub const MAX_SLOT_NAME: usize = 64;

fn default_true() -> bool {
    true
}

fn is_true(v: &bool) -> bool {
    *v
}

fn is_zero_nm(v: &Nm) -> bool {
    v.get() == 0
}

/// Schematic-side dashed boundary of a block on one sheet (complex polygon or rect).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SheetBlockRegion {
    pub sheet: SheetId,
    /// Closed polygon ring in sheet nanometres (`>= 3` vertices).
    pub outline: Vec<PointNm>,
}

/// Link from an instanced block to its template block for automatic blueprint sync.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BlockTemplateLink {
    /// Block ID holding the shared [`BlockBlueprint`] (or repeated-sheet template).
    pub template_block: Id,
    /// When true, updating the template's blueprint automatically syncs this instance.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub auto_sync: bool,
}

/// Expected part category for a blueprint slot (generic — never hardcoded to a circuit type).
#[derive(
    Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord,
)]
#[serde(rename_all = "snake_case")]
pub enum SlotRole {
    Ic,
    Resistor,
    Capacitor,
    Inductor,
    Diode,
    Transistor,
    Crystal,
    Connector,
    #[default]
    Any,
}

/// Pin-to-pin topological edge between two slots in the blueprint's schematic graph.
/// E.g. `("ic", "SW")` connected on the same net as `("l_sw", "*")` (any terminal of a 2-pin passive).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BlueprintTopologyEdge {
    pub from_slot: String,
    /// Pin name or number on `from_slot` (case-insensitive, or `"*"` for symmetric 2-pin passives).
    pub from_pin: String,
    pub to_slot: String,
    pub to_pin: String,
    /// Optional canonical net role tag (e.g. `"vin"`, `"vout"`, `"sw"`, `"fb"`, `"gnd"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_tag: Option<String>,
}

/// One semantic member slot inside a [`BlockBlueprint`].
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BlueprintSlot {
    pub name: String,
    pub role: SlotRole,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
    /// Optional MPN / family prefix filter (used primarily on the anchor IC slot, e.g. `"AP6320"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mpn_prefix: Option<String>,
    /// Optional tie-breaker value hint in SI units (e.g. `10e-6` for 10 µF bulk vs `100e-9` bypass).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nominal_si: Option<f64>,
    /// Optional package tie-breaker hint (e.g. `"0805"`, `"0402"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_hint: Option<String>,
}

/// User-configurable design parameter on a blueprint (e.g. `v_out = 3.3 V`, `i_out_max = 2.0 A`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BlueprintParam {
    pub name: String,
    pub label: String,
    /// SI display unit symbol (e.g. `"V"`, `"A"`, `"Hz"`, `"F"`, `"H"`, `"Ω"`, `""`).
    pub unit: String,
    pub default_si: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_si: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_si: Option<f64>,
}

/// Sandboxed Rhai verification rule attached to a [`BlockBlueprint`].
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BlueprintRule {
    pub id: String,
    pub summary: String,
    /// Rhai script returning `ok()` | `warn(msg, slots)` | `require(msg, slots)` | `forbid(msg, slots)`.
    pub script: String,
    /// Optional datasheet citation (e.g. `"p.14, Eq. 1 & Table 2"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Sandboxed Rhai advisory value-compute script attached to a [`BlockBlueprint`].
/// Never mutates BOM values automatically; applied only on explicit user action.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BlueprintCompute {
    pub slot: String,
    pub label: String,
    pub unit: String,
    /// Rhai expression returning a target SI `f64` (with `snap_e12`, `snap_e24`, `snap_e96`, `param(...)`, `value(...)`).
    pub script: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Terminal reference inside a blueprint, keyed by semantic slot name (survives net & instance ID remapping).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct BlueprintTerminal {
    /// Semantic slot name in the blueprint (resolved via `Block::slot_bindings`).
    pub slot: String,
    /// Terminal / pad number on that component.
    pub pad: String,
}

/// Block-local pose of one semantic slot inside a [`BlockBlueprint`].
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BlueprintPlacement {
    pub slot: String,
    pub offset_nm: PointNm,
    pub rotation_mdeg: Angle,
    /// Relative side (`Top` = same side as block; `Bottom` = opposite side).
    pub side: Layer,
}

/// Geometry category for one [`BlueprintRoute`] inside a [`BlockBlueprint`].
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord,
)]
#[serde(rename_all = "snake_case")]
pub enum BlueprintRouteKind {
    Track,
    Pour,
    Keepout,
}

/// Strictly internal reference copper/keepout geometry in block-local integer nanometres.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BlueprintRoute {
    /// Blueprint anchor terminal identifying which internal net this copper belongs to
    /// (resolved per block via `Block::slot_bindings` -> live net ID).
    /// `None` only for net-agnostic `Keepout`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_anchor: Option<BlueprintTerminal>,
    pub layer: CopperLayer,
    #[serde(default, skip_serializing_if = "is_zero_nm")]
    pub width_nm: Nm,
    /// Open polyline (`Track`, `>= 2` pts) or closed ring (`Pour`/`Keepout`, `>= 3` pts).
    pub points: Vec<PointNm>,
    pub kind: BlueprintRouteKind,
}

/// Strictly internal reference via in block-local integer nanometres.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BlueprintVia {
    pub net_anchor: BlueprintTerminal,
    pub offset_nm: PointNm,
    pub drill_nm: Nm,
    pub diameter_nm: Nm,
}

/// Optional pure-geometry proximity constraint when exact coordinates are not pinned.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BlueprintProximity {
    pub slot: String,
    pub near_slot: String,
    pub max_dist_nm: Nm,
}

/// Generic slot-keyed placement, strictly internal-only routing, topology signature,
/// design parameters, and datasheet verification/compute blueprint shared across block instances.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BlockBlueprint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Semantic slot serving as local coordinate origin `(0, 0)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_slot: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slots: Vec<BlueprintSlot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub topology: Vec<BlueprintTopologyEdge>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<BlueprintParam>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<BlueprintRule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub computes: Vec<BlueprintCompute>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub placements: Vec<BlueprintPlacement>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<BlueprintRoute>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vias: Vec<BlueprintVia>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<BlueprintProximity>,
}

/// Parts that belong together. A part is in at most one block.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Block {
    pub id: Id,
    /// Unique among the blocks, whatever its case.
    pub name: String,
    /// The component instances in it, in identity order; at least one. A
    /// member need not be on the board yet.
    pub members: Vec<Id>,
    /// Nothing moves the block or one part of it on the board by hand. The
    /// parts' own locks are separate; symbols are not locked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub locked: bool,
    /// Optional schematic-sheet dashed region defining this block visually.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet_region: Option<SheetBlockRegion>,
    /// Optional complex PCB polygon outline in board nanometres (`>= 3` vertices;
    /// supports L-shapes, notches, concave polygons — rendered in Layout & Floorplan).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outline: Vec<PointNm>,
    /// Optional template link when this block is an instance of another block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<BlockTemplateLink>,
    /// Optional generic slot-keyed placement + internal routing + datasheet rule blueprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blueprint: Option<BlockBlueprint>,
    /// Maps each semantic blueprint slot name -> physical member instance ID in this block.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub slot_bindings: BTreeMap<String, Id>,
    /// User-configured SI design parameter values overriding `BlueprintParam::default_si`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub param_values: BTreeMap<String, f64>,
}

impl Block {
    /// Primary anchor instance of this block, if its own blueprint names an `anchor_slot`
    /// that is bound in `slot_bindings`.
    pub fn anchor(&self) -> Option<Id> {
        self.blueprint
            .as_ref()
            .and_then(|bp| bp.anchor_slot.as_deref())
            .and_then(|slot| self.slot_bindings.get(slot).copied())
    }
}

/// Self-contained snapshot of a reference-layout [`Block`] extracted from
/// another `.sparksmith` project or library block bundle.
///
/// Carries the exact definition closures (`bundles`) for every member
/// component/part, plus the block's schematic members, occurrences, strictly
/// internal wires/labels/junctions, `SheetBlockRegion`, PCB `outline`, and
/// `BlockBlueprint` so `block.instantiate_snapshot` /
/// `block.instantiate_from_library` can instantiate the entire subcircuit into
/// any project in one atomic undo step with refdes de-duplication.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LibraryBlockSnapshot {
    /// Definition closures for each distinct component/part used by `instances`.
    pub bundles: Vec<crate::library::bundle::Bundle>,
    /// Mapping from source `DefinitionId` (referenced by `instances`) to
    /// `SourceLineageId` (in `bundles`).
    pub lineages: Vec<crate::library::bundle::Link>,
    /// The source block record (`name`, `members`, `sheet_region`, `outline`, `blueprint`).
    pub block: Block,
    /// Member instances in `block.members` order.
    pub instances: Vec<crate::model::ComponentInstance>,
    /// Schematic symbol occurrences belonging to `instances`.
    pub occurrences: Vec<crate::model::SymbolOccurrence>,
    /// Strictly internal schematic wires connecting only block members/internal labels/junctions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wires: Vec<crate::model::Wire>,
    /// Strictly internal local labels belonging to the block.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<crate::model::Label>,
    /// Strictly internal junctions used by `wires`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub junctions: Vec<crate::model::Junction>,
}
