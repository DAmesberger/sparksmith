//! Blocks saved with the design (docs/design/layout-blocks.md): data only.
//! Who may be in a block is `instances::blocks`'s rule; what moves it on the
//! board, its border, and blueprint capture/application are `layout::blocks`'s.
use crate::ids::{Id, SheetId};
use crate::model::{CopperLayer, Layer};
use crate::units::{Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Bytes of a block's name.
pub const MAX_BLOCK_NAME: usize = 64;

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
    /// Maps each template member instance ID -> this instance's physical member ID.
    pub member_map: BTreeMap<Id, Id>,
    /// When true, updating the template's blueprint automatically syncs this instance.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub auto_sync: bool,
}

/// Terminal reference inside a template block (survives net ID remapping across instances).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct BlueprintTerminal {
    /// Member instance ID in the template block.
    pub instance: Id,
    /// Terminal / pad number on that component.
    pub pad: String,
}

/// Block-local pose of one member component inside a [`BlockBlueprint`].
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BlueprintPlacement {
    pub instance: Id,
    pub offset_nm: PointNm,
    pub rotation_mdeg: i32,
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
    /// Template-block anchor terminal identifying which internal net this copper belongs to
    /// (resolved automatically per instance via `member_map` -> live net ID).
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
    pub instance: Id,
    pub near_instance: Id,
    pub max_dist_nm: Nm,
}

/// Generic placement and strictly internal-only routing blueprint shared across block instances.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BlockBlueprint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Member instance serving as local coordinate origin `(0, 0)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<Id>,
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
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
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
    /// Optional generic placement + strictly internal routing blueprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blueprint: Option<BlockBlueprint>,
}

impl Block {
    /// Primary anchor instance of this block, if one is set in its own blueprint.
    pub fn anchor(&self) -> Option<Id> {
        self.blueprint.as_ref().and_then(|bp| bp.anchor)
    }
}
