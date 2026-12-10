//! Blocks saved with the design (docs/design/layout-blocks.md): data only.
//! Who may be in a block is `instances::blocks`'s rule; what moves it on the
//! board, and its border there, `layout::blocks`'s.
use crate::ids::Id;
use crate::units::PointNm;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Bytes of a block's name.
pub const MAX_BLOCK_NAME: usize = 64;

/// Axis-aligned integer-nanometre bounding box reserved for a functional block.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(deny_unknown_fields)]
pub struct RectNm {
    pub min: PointNm,
    pub max: PointNm,
}

impl RectNm {
    /// Center of the rectangle in integer nanometres.
    pub fn center(self) -> PointNm {
        let mid = |a: i64, b: i64| a + (b - a) / 2;
        PointNm::new(
            crate::units::Nm::try_new(mid(self.min.x_nm.get(), self.max.x_nm.get()))
                .unwrap_or(self.min.x_nm),
            crate::units::Nm::try_new(mid(self.min.y_nm.get(), self.max.y_nm.get()))
                .unwrap_or(self.min.y_nm),
        )
    }

    /// True when `min <= max` along both axes.
    pub fn is_ordered(self) -> bool {
        self.min.x_nm <= self.max.x_nm && self.min.y_nm <= self.max.y_nm
    }
}

/// Functional module category for a [`Block`].
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    PowerConverter,
    UsbInterface,
    McuCore,
    AnalogFrontEnd,
    RfStage,
    UserInterface,
    Custom,
}

/// Role of one component instance inside a functional [`Block`].
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum MemberRole {
    Anchor,
    Decoupling,
    Inductor,
    Esd,
    SeriesTerm,
    Crystal,
    Support,
}

/// Assignment of a functional [`MemberRole`] to a member instance of a [`Block`].
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(deny_unknown_fields)]
pub struct BlockMemberRole {
    pub instance: Id,
    pub role: MemberRole,
}

/// Parts that belong together. A part is in at most one block.
/// No border is stored: it is derived.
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
    /// Optional functional module category (e.g., power converter, USB, MCU core).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<BlockKind>,
    /// Optional functional roles for members in this block (sorted by `instance`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<BlockMemberRole>,
    /// Optional reserved board room rectangle in integer nanometres.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<RectNm>,
}

impl Block {
    /// Explicit functional role assigned to `instance`, if any.
    pub fn role_of(&self, instance: Id) -> Option<MemberRole> {
        self.roles
            .iter()
            .find(|r| r.instance == instance)
            .map(|r| r.role)
    }

    /// Primary anchor instance of this block, if one is assigned [`MemberRole::Anchor`].
    pub fn anchor(&self) -> Option<Id> {
        self.roles
            .iter()
            .find(|r| r.role == MemberRole::Anchor)
            .map(|r| r.instance)
    }
}
