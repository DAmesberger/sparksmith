//! The document aggregate: data and lookups only. Rules over this data live
//! in `instances`, `nets`, `schematic` and `layout`.
use crate::fields::InstanceFields;
use crate::functions::FunctionSelections;
pub use crate::geometry::Point;
use crate::ids::{ComponentRef, DefinitionId, Endpoint, Id, PartRef, SheetId, TerminalId, UnitId};
use crate::library::{Drafts, Library, Rotation};
use crate::shared::Shared;
use crate::units::{Angle, ArcNm, Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub mod assembly_link;
pub mod block;
pub mod board;
pub mod board_text;
pub mod collections;
pub mod compact;
pub mod container;
pub mod dimension;
pub mod fill;
pub mod floorplan;
pub mod import_review;
pub mod interface;
pub mod panel;
pub mod production;
pub mod sheet;
mod stackup;
pub mod variants;
mod via;
pub use assembly_link::AssemblyLinkId;
pub use block::Block;
pub use board::{BoardShape, SolvedBoard};
pub use board_text::{BoardText, BoardTextSpec};
pub use compact::{CompactReport, compact};
pub use container::{
    AssemblyManifestEntry, BoardManifestEntry, ContainerState, MechanicalManifestEntry,
    PreservedEntry, ProjectKind,
};
pub use dimension::PartDimension;
pub use fill::{Fill, Keepout};
pub use floorplan::Floorplan;
pub use sheet::{
    Bus, BusEntry, BusEntryId, BusId, BusKind, HarnessDefinition, HarnessMember, HarnessMemberKind,
    Label, LabelKind, Paper, PaperOrientation, PortShape, PowerStyle, ProjectProperties, Sheet,
    SheetDrawing, SheetItem, SheetPin, SheetSide, SheetSymbol, Sheets,
};
pub use stackup::{
    BarrelPlating, BendLine, COPPER_NM_RANGE, COPPER_UM_RANGE, CopperFoil, CopperLayer, DF_RANGE,
    DIELECTRIC_MM_RANGE, DIELECTRIC_NM_RANGE, DK_RANGE, Dielectric, DielectricKind,
    DielectricSheet, GlassDk, GlassStep, GlassStyle, LayerRole, MASK_NM_RANGE, MASK_UM_RANGE,
    MAX_COPPER_LAYERS, MIN_COPPER_LAYERS, OUNCE_UM, PickedStackup, PresetDielectric, SignalPolicy,
    Stackup, StackupPresets, StackupZone, StackupZoneId, Unsaved, sheets_dk, weighted_dk,
};
pub use variants::{AssemblyVariant, AssemblyVariants, Population, VariantOverride};
pub use via::{Via, ViaBackdrill, ViaFill, ViaSpan, ViaTenting};

/// Maximum JSON document size in a project container (see the file format).
pub const DOCUMENT_BYTES: usize = 64 * 1024 * 1024;

/// Typed companion / decoupling target pointing to a parent component instance
/// and optionally a specific terminal on that parent.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct CompanionTarget {
    pub instance: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<TerminalId>,
}

/// The physical implementation an instance uses, as lineages resolved
/// through its pinned component revision.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PhysicalChoice {
    pub binding: DefinitionId,
    pub footprint: DefinitionId,
}

/// One use of a component in the project. It pins one exact component
/// revision; every other choice is a lineage that revision offers.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ComponentInstance {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ties: BTreeMap<crate::ids::TieId, crate::library::tie::TieUse>,
    pub id: Id,
    pub component: ComponentRef,
    pub designator: String,
    /// Field overrides by field lineage; a missing field is inherited.
    pub properties: InstanceFields,
    /// A symbol lineage listed by the pinned component.
    pub representation: DefinitionId,
    pub physical: Option<PhysicalChoice>,
    /// Units deliberately left off the sheet.
    pub unused_units: BTreeSet<UnitId>,
    /// Project decisions that these terminals stay unconnected.
    pub no_connect: BTreeSet<TerminalId>,
    /// Explicit function selections by terminal. A missing terminal uses its
    /// fixed function or design default.
    pub functions: FunctionSelections,
    /// The exact manufacturer part, when one is chosen (S2). It pins the
    /// same component revision and the binding of `physical`; rules in
    /// `instances`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<PartRef>,
    /// C2: per-terminal pin configuration (pull, speed, initial level,
    /// firmware name). Never changes function ERC directly;
    /// pin rules may read it through `option(…)`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub pin_config: crate::functions::PinConfigs,
    /// D4: the instance's marking choices.
    #[serde(
        default,
        skip_serializing_if = "crate::library::marking::InstanceMarking::is_default"
    )]
    pub marking: crate::library::marking::InstanceMarking,
    /// Footprint texts this instance prints elsewhere, by graphic
    /// (`instance.set_text_placement`). A text not listed prints where its
    /// footprint does.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub text_placements: std::collections::BTreeMap<crate::ids::GraphicId, TextPlacement>,
    /// A part on the board only (a fiducial, mounting hole or logo): no
    /// unit on any sheet (`component.place_board_only`). Schematic edits
    /// and imports leave it alone; only an explicit removal removes it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub board_only: bool,
    /// Whether the board without an assembly variant fits this part
    /// (docs/assembly-variants.md). A variant may override it.
    #[serde(default, skip_serializing_if = "Population::is_populated")]
    pub population: Population,
    /// Kept off the bill of materials, whatever is fitted (a test point or
    /// logo a source design excludes from its BOM): nothing is bought for
    /// it. Independent of population and placement
    /// (`completeness::assembly`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bom_excluded: bool,
    /// Kept out of the pick-and-place files, whatever is fitted (a part a
    /// source design excludes from its position files). Independent of
    /// population and purchasing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub placement_excluded: bool,
    /// Optional typed companion / decoupling target pointing to a parent
    /// instance (and optionally a specific terminal on that parent), tagging
    /// this part (decoupling capacitor, crystal, ESD diode, or bias passive)
    /// to be placed tightly beside that parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_of: Option<CompanionTarget>,
    /// Approved drop-in alternate manufacturer parts for purchasing/sourcing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alternates: Vec<PartRef>,
}

impl ComponentInstance {
    /// A copy of this part as a new instance `id` named `designator`: the
    /// same component, symbol, physical implementation, fields, unused
    /// units, no-connect pins, functions, Part, pin configuration, marking,
    /// text placements, board-only state, default population and BOM and
    /// placement exclusions. A copy is
    /// the same part, so a part left off by default stays off. Variant
    /// overrides belong to their variants, not to the instance, and are
    /// not copied. Every field is named, so a new one does not compile
    /// until its copy is decided here.
    pub fn duplicate(&self, id: Id, designator: String) -> ComponentInstance {
        let ComponentInstance {
            ties,
            id: _,
            component,
            designator: _,
            properties,
            representation,
            physical,
            unused_units,
            no_connect,
            functions,
            part,
            pin_config,
            marking,
            text_placements,
            board_only,
            population,
            bom_excluded,
            placement_excluded,
            companion_of,
            alternates,
        } = self;
        ComponentInstance {
            // A copied part has no board placement yet. An anchor refers to
            // a particular placed land and must be picked for the new use.
            ties: ties
                .iter()
                .map(|(&group, t)| {
                    (
                        group,
                        crate::library::tie::TieUse {
                            purpose: t.purpose,
                            ..Default::default()
                        },
                    )
                })
                .collect(),
            id,
            component: *component,
            designator,
            properties: properties.clone(),
            representation: *representation,
            physical: *physical,
            unused_units: unused_units.clone(),
            no_connect: no_connect.clone(),
            functions: functions.clone(),
            part: *part,
            pin_config: pin_config.clone(),
            marking: marking.clone(),
            text_placements: text_placements.clone(),
            board_only: *board_only,
            population: *population,
            bom_excluded: *bom_excluded,
            placement_excluded: *placement_excluded,
            companion_of: *companion_of,
            alternates: alternates.clone(),
        }
    }
}

/// Where one instance prints a text of its footprint, relative to where the
/// footprint prints it. It belongs to the part: it turns and flips with the
/// placement.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TextPlacement {
    /// Added to the text's position, in the footprint's own axes, nm.
    pub offset: PointNm,
    /// Quarter turns added to the text's rotation.
    #[serde(default)]
    pub turn: crate::library::graphics::Rotation,
    /// Omit this text from silkscreen, drawings and preflight on this instance.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
}

impl TextPlacement {
    pub fn offset_mm(&self) -> Point {
        self.offset.to_mm_f64()
    }
}

/// One unit of one instance drawn on the sheet. Each (instance, unit) has at
/// most one occurrence.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SymbolOccurrence {
    pub id: Id,
    /// The sheet it is drawn on.
    #[serde(default, skip_serializing_if = "SheetId::is_first")]
    pub sheet: SheetId,
    pub instance: Id,
    pub unit: UnitId,
    pub position: PointNm,
    /// Quarter turns counter-clockwise about the unit origin, applied after
    /// `mirror`.
    pub rotation: Rotation,
    /// Reflected across the unit's local x-axis (y → −y) before rotating.
    /// A left-to-right flip on the sheet is `mirror` with the rotation
    /// taken from 180°.
    pub mirror: bool,
}

/// A wire: one path from its `from` end through its `corners` to its `to`
/// end, each pair of neighbouring vertices joined by a straight segment.
/// Crossing another wire never connects, and neither does a corner lying on
/// one. A wire joins another where an end of one lies on the other
/// (`schematic::tidy` makes that a [`Junction`]), or through a shared
/// terminal, label or sheet pin; a connection point lying on a wire's path
/// splits the wire there.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Wire {
    pub id: Id,
    /// The sheet it is drawn on. Stored, because a wire with two free ends
    /// has no object to take its sheet from.
    #[serde(default, skip_serializing_if = "SheetId::is_first")]
    pub sheet: SheetId,
    pub from: WireEnd,
    pub to: WireEnd,
    /// The vertices between its ends, in order from `from`, in sheet
    /// millimetres; at most `schematic::MAX_CORNERS`. None: one straight
    /// segment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub corners: Vec<Corner>,
}

/// An interior vertex of a wire's path. With a `radius`, the corner is
/// rounded by the arc of that radius tangent to both of its segments; the
/// vertex stays where it is stored, so connectivity and edits work on it.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Corner {
    pub at: PointNm,
    /// Fillet radius; 0 is a sharp corner. A radius larger than its
    /// segments allow is drawn as large as fits; `wire.set_radius` refuses
    /// one.
    #[serde(default, skip_serializing_if = "is_zero_radius")]
    pub radius_nm: Nm,
}

fn is_zero_radius(radius: &Nm) -> bool {
    *radius == Nm::ZERO
}

impl Corner {
    /// A sharp corner at `at`.
    pub const fn sharp(at: PointNm) -> Self {
        Self {
            at,
            radius_nm: Nm::ZERO,
        }
    }

    /// A sharp corner at `at` mm, rounded to whole nanometres.
    pub fn sharp_mm(at: Point) -> crate::diagnostics::Result<Self> {
        PointNm::from_mm_f64_rounded(at).map(Self::sharp)
    }

    pub fn at_mm(&self) -> Point {
        self.at.to_mm_f64()
    }

    pub fn radius_mm(&self) -> f64 {
        self.radius_nm.to_mm_f64()
    }
}

/// One end of a wire: an instance terminal, a junction, a label (or power
/// port), a sheet pin, or a free end attached to nothing. A terminal end is
/// written as the terminal itself, `{"instance", "terminal"}`; a junction
/// end as `{"junction"}`, a label end as `{"label"}`, a sheet-pin end as
/// `{"sheet_pin"}` and a free end as `{"free": {"x_nm", "y_nm"}}`. An
/// attached end lies on its wire's sheet.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(untagged)]
pub enum WireEnd {
    Terminal(Endpoint),
    Junction(JunctionRef),
    Label(LabelRef),
    SheetPin(SheetPinRef),
    Free(FreeEnd),
}

/// A wire end attached to nothing, at a point on its wire's sheet, in
/// whole nanometres so ends compare exactly and a [`WireEnd`] stays a map
/// key.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(deny_unknown_fields)]
pub struct FreeEnd {
    pub free: PointNm,
}

impl FreeEnd {
    /// A free end at `p` mm, rounded to whole nanometres; `None` off the
    /// sheet's range.
    pub fn new(p: Point) -> Option<Self> {
        PointNm::from_mm_f64_rounded(p)
            .ok()
            .map(|free| Self { free })
    }
    pub fn point(self) -> Point {
        self.free.to_mm_f64()
    }
}

/// A wire end on a label or power port.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(deny_unknown_fields)]
pub struct LabelRef {
    pub label: Id,
}

/// A wire end on a sheet symbol's pin.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(deny_unknown_fields)]
pub struct SheetPinRef {
    pub sheet_pin: Id,
}

/// A wire end on a junction.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(deny_unknown_fields)]
pub struct JunctionRef {
    pub junction: Id,
}

impl WireEnd {
    pub fn junction(id: Id) -> Self {
        Self::Junction(JunctionRef { junction: id })
    }
    pub fn label(id: Id) -> Self {
        Self::Label(LabelRef { label: id })
    }
    pub fn sheet_pin(id: Id) -> Self {
        Self::SheetPin(SheetPinRef { sheet_pin: id })
    }
    /// A free end at `p`; `None` off the sheet's range.
    pub fn free(p: Point) -> Option<Self> {
        FreeEnd::new(p).map(Self::Free)
    }
    /// Where a free end is; `None` for an attached end.
    pub fn free_point(self) -> Option<Point> {
        match self {
            Self::Free(f) => Some(f.point()),
            _ => None,
        }
    }
    /// The terminal this end lands on, if it is a terminal end.
    pub fn terminal(self) -> Option<Endpoint> {
        match self {
            Self::Terminal(endpoint) => Some(endpoint),
            _ => None,
        }
    }
    pub fn junction_id(self) -> Option<Id> {
        match self {
            Self::Junction(j) => Some(j.junction),
            _ => None,
        }
    }
    pub fn label_id(self) -> Option<Id> {
        match self {
            Self::Label(l) => Some(l.label),
            _ => None,
        }
    }
    pub fn sheet_pin_id(self) -> Option<Id> {
        match self {
            Self::SheetPin(p) => Some(p.sheet_pin),
            _ => None,
        }
    }
}

impl From<Endpoint> for WireEnd {
    fn from(endpoint: Endpoint) -> Self {
        Self::Terminal(endpoint)
    }
}

/// A connection point on the sheet where wires meet away from a terminal:
/// made where a wire end lands on another wire (a T), or put on a wire or
/// crossing with `junction.place`. Never a bend: bends are corners. Any
/// wire running over it connects to it. The dot is derived where three or
/// more conductors meet, and always drawn for a placed junction point.
/// After `schematic::tidy` an unplaced junction has three or more wire ends
/// and a placed one at least one.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Junction {
    pub id: Id,
    #[serde(default, skip_serializing_if = "SheetId::is_first")]
    pub sheet: SheetId,
    pub position: PointNm,
    /// Put there as a junction point (`junction.place`), so it shows as a
    /// dot even where only two wires pass through it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub placed: bool,
}

/// A persistent electrical net. Its ID survives renaming, unrelated edits and
/// saving; the name is a display label. Every instance terminal belongs to
/// exactly one net, and a net's terminals are joined by its wires.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Net {
    pub id: Id,
    pub name: String,
    pub terminals: Vec<Endpoint>,
}

/// A board side: where a component sits and which outer copper, mask and
/// silkscreen a footprint layer lands on. Copper routing names any copper
/// layer with [`CopperLayer`].
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum Layer {
    Top,
    Bottom,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Placement {
    pub instance: Id,
    pub position: PointNm,
    pub rotation_mdeg: Angle,
    pub layer: Layer,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub locked: bool,
    /// How fills join this part's pads, over each fill's settings
    /// (`fill.set_pad_override`).
    #[serde(default, skip_serializing_if = "fill::PadFillOverride::is_empty")]
    pub fill_override: fill::PadFillOverride,
    /// Per-pad overrides, over [`Self::fill_override`]; one per pad, in
    /// pad order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pad_fill_overrides: Vec<fill::PadFillOverrideEntry>,
}

impl Placement {
    /// Position in millimetres for computation.
    pub fn position_mm(&self) -> Point {
        self.position.to_mm_f64()
    }

    /// Rotation in degrees counter-clockwise for computation.
    pub fn rotation_deg(&self) -> f64 {
        self.rotation_mdeg.to_degrees_f64()
    }

    /// The fill override of one pad: its own over the part's.
    pub fn fill_override_of(&self, pad: crate::ids::PadId) -> fill::PadFillOverride {
        self.pad_fill_overrides
            .iter()
            .find(|e| e.pad == pad)
            .map_or(self.fill_override, |e| e.settings.over(self.fill_override))
    }
}

/// Teardrop fillet specification on one or both ends of a copper track.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct TrackTeardrop {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub start: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub end: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length_nm: Option<Nm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_nm: Option<Nm>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Track {
    pub id: Id,
    pub net: Id,
    pub start: PointNm,
    pub end: PointNm,
    pub width_nm: Nm,
    pub layer: CopperLayer,
    /// Optional circular arc between `start` and `end` (curved-track hook;
    /// `None` is a straight copper segment).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arc: Option<ArcNm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub teardrop: Option<TrackTeardrop>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub locked: bool,
}

impl Track {
    pub fn start_mm(&self) -> Point {
        self.start.to_mm_f64()
    }

    pub fn end_mm(&self) -> Point {
        self.end.to_mm_f64()
    }

    pub fn width_mm(&self) -> f64 {
        self.width_nm.to_mm_f64()
    }
}

/// Soldermask colour as fabricators offer it.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MaskColour {
    #[default]
    Green,
    Blue,
    Red,
    Purple,
    Yellow,
    Black,
    White,
    /// Unpigmented mask over the natural laminate.
    Clear,
}

impl MaskColour {
    pub const ALL: [Self; 8] = [
        Self::Green,
        Self::Blue,
        Self::Red,
        Self::Purple,
        Self::Yellow,
        Self::Black,
        Self::White,
        Self::Clear,
    ];

    /// The stored name (`"green"`), as files and fab profiles write it.
    pub fn id(self) -> &'static str {
        match self {
            Self::Green => "green",
            Self::Blue => "blue",
            Self::Red => "red",
            Self::Purple => "purple",
            Self::Yellow => "yellow",
            Self::Black => "black",
            Self::White => "white",
            Self::Clear => "clear",
        }
    }

    /// The colour a stored name names.
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.id() == id)
    }

    /// The colour in the user's words ("green", "matte black", …).
    pub fn label(self) -> &'static str {
        self.id()
    }
}

/// Soldermask surface texture.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MaskFinish {
    #[default]
    Gloss,
    Satin,
    Matte,
}

impl MaskFinish {
    /// The finish in the user's words ("gloss", "satin", "matte").
    pub fn label(self) -> &'static str {
        match self {
            Self::Gloss => "gloss",
            Self::Satin => "satin",
            Self::Matte => "matte",
        }
    }
}

/// Surface finish plated over copper that the mask leaves exposed.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum PadFinish {
    /// Electroless nickel, immersion gold (IPC-4552).
    #[default]
    Enig,
    /// Hot-air solder levelling with tin-lead solder.
    Hasl,
    /// Hot-air solder levelling with a lead-free tin alloy.
    LeadFreeHasl,
    /// Organic solderability preservative over bare copper.
    Osp,
    /// Immersion silver (IPC-4553).
    ImmersionSilver,
}

impl PadFinish {
    pub const ALL: [Self; 5] = [
        Self::Enig,
        Self::Hasl,
        Self::LeadFreeHasl,
        Self::Osp,
        Self::ImmersionSilver,
    ];

    /// The stored name (`"enig"`), as files and fab profiles write it.
    pub fn id(self) -> &'static str {
        match self {
            Self::Enig => "enig",
            Self::Hasl => "hasl",
            Self::LeadFreeHasl => "lead_free_hasl",
            Self::Osp => "osp",
            Self::ImmersionSilver => "immersion_silver",
        }
    }

    /// The finish a stored name names.
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.id() == id)
    }

    /// The finish in the user's words ("ENIG", "lead-free HASL").
    pub fn label(self) -> &'static str {
        match self {
            Self::Enig => "ENIG",
            Self::Hasl => "HASL",
            Self::LeadFreeHasl => "lead-free HASL",
            Self::Osp => "OSP",
            Self::ImmersionSilver => "immersion silver",
        }
    }
}

/// Legend (silkscreen) ink colour.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SilkscreenColour {
    #[default]
    White,
    Black,
    Yellow,
}

impl SilkscreenColour {
    /// The colour in the user's words ("white", "black", "yellow").
    pub fn label(self) -> &'static str {
        match self {
            Self::White => "white",
            Self::Black => "black",
            Self::Yellow => "yellow",
        }
    }
}

/// Board fabrication attributes: the finish choices a fabricator builds.
/// Every combination is valid data; whether a fabricator offers it is their
/// concern.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct Fabrication {
    pub mask_colour: MaskColour,
    pub mask_finish: MaskFinish,
    pub pad_finish: PadFinish,
    pub silkscreen_colour: SilkscreenColour,
}

/// Transient server-leased disjoint range `[next, end)` of local numeric IDs
/// active during a cooperative editing session. Never persisted in
/// `.sparksmith` files: local-only projects keep sequential allocation from
/// [`Project::next_id`] and [`Project::next_net`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalIdLease {
    pub next: Id,
    pub end: Id,
}

impl LocalIdLease {
    pub const fn new(start: Id, end: Id) -> Self {
        Self { next: start, end }
    }

    pub const fn from_contract(lease: sparksmith_hub_contract::collab::IdLease) -> Self {
        Self {
            next: lease.start,
            end: lease.end,
        }
    }

    pub const fn to_contract(self) -> sparksmith_hub_contract::collab::IdLease {
        sparksmith_hub_contract::collab::IdLease {
            start: self.next,
            end: self.end,
        }
    }

    pub const fn remaining(self) -> u64 {
        self.end.saturating_sub(self.next)
    }

    pub const fn is_exhausted(self) -> bool {
        self.next >= self.end
    }

    /// Take the next ID from this lease block, or `None` if exhausted.
    pub fn allocate(&mut self) -> Option<Id> {
        if self.next >= self.end || self.next == 0 {
            return None;
        }
        let id = self.next;
        self.next = id.checked_add(1)?;
        Some(id)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub name: String,
    /// Board-local object identity allocator.
    pub next_id: Id,
    /// Shared project-level definition-lineage allocator (`library/` and `drafts/`).
    #[serde(default = "first_definition_id")]
    pub next_definition_id: Id,
    /// Every published revision this project can reference.
    pub library: Library,
    pub instances: Shared<Vec<ComponentInstance>>,
    pub occurrences: Shared<Vec<SymbolOccurrence>>,
    pub wires: Shared<Vec<Wire>>,
    /// Wire-to-wire connection points.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub junctions: Shared<Vec<Junction>>,
    /// Net IDs have their own allocation space, independent of object IDs.
    pub next_net: Id,
    pub nets: Shared<Vec<Net>>,
    pub placements: Shared<Vec<Placement>>,
    pub tracks: Shared<Vec<Track>>,
    pub vias: Shared<Vec<Via>>,
    pub board_size: PointNm,
    /// Copper and dielectric layers; sets the board's thickness.
    pub stackup: Stackup,
    /// What the fabricator is asked to build. Saved with the design; the 3D
    /// view draws it, but it never changes the saved native model.
    pub fabrication: Fabrication,
    /// The built-in material table revision (`materials::BUILTIN_REVISION`)
    /// the library snapshot's package materials are read from. Package
    /// revisions store only `MaterialId`s, so a project of another table
    /// revision is refused rather than reopened with different looks.
    pub material_table: u16,
    /// Design rules: profile snapshot, overrides and net classes.
    #[serde(
        default,
        skip_serializing_if = "crate::rules::ProjectRules::is_default"
    )]
    pub rules: crate::rules::ProjectRules,
    /// The board outline; a rectangle is `board_size`. A sketch keeps
    /// `board_size` at its solved bounding box.
    #[serde(default, skip_serializing_if = "BoardShape::is_rectangle")]
    pub board_shape: BoardShape,
    /// Dimensions and constraints that place parts relative to the board,
    /// the linked design and each other (`layout::dimensions`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub part_dimensions: Shared<Vec<PartDimension>>,
    /// The host's traces of the 3D model faces, edges and vertices the
    /// part dimensions name (`layout::dimensions::model`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_traces: Shared<Vec<crate::model::dimension::ModelTrace>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fills: Shared<Vec<Fill>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keepouts: Shared<Vec<Keepout>>,
    /// Text on the board's silkscreen that belongs to no part.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub board_texts: Shared<Vec<BoardText>>,
    /// Blocks: parts that belong together (`instances::blocks`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Shared<Vec<Block>>,
    /// Schematic sheets in page order.
    #[serde(default, skip_serializing_if = "Sheets::is_default")]
    pub sheets: Sheets,
    /// Title-block properties.
    #[serde(default, skip_serializing_if = "ProjectProperties::is_default")]
    pub properties: ProjectProperties,
    /// Net labels and power ports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Shared<Vec<Label>>,
    /// Hierarchical sheet symbols.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sheet_symbols: Shared<Vec<SheetSymbol>>,
    /// Sheet furniture: notes, lines and rectangles.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drawings: Shared<Vec<SheetDrawing>>,
    /// Schematic bus spines.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub buses: Shared<Vec<Bus>>,
    /// 45-degree bus entries connecting wires and labels onto bus spines.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bus_entries: Shared<Vec<BusEntry>>,
    /// Project-level named harness definitions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub harnesses: Shared<Vec<HarnessDefinition>>,
    /// Waived pre-flight findings for fabrication output.
    #[serde(default, skip_serializing_if = "production::Production::is_default")]
    pub production: production::Production,
    /// The board interface: the datums a linked design may reference and
    /// their append-only slot table (docs/architecture/board-interface.md).
    #[serde(default, skip_serializing_if = "interface_is_empty")]
    pub interface: Shared<interface::InterfaceTable>,
    /// Links to one or more external mechanical assemblies, each with its
    /// followed faces, parameter bindings, consumers and snapshot
    /// (`interface::assembly_link`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assembly_links: Shared<Vec<assembly_link::AssemblyLink>>,
    /// Next [`AssemblyLinkId`]; ids are never reused.
    #[serde(default = "first_assembly_link_id")]
    pub next_assembly_link: u32,
    /// Where an imported board and its schematic disagreed about nets
    /// (the schematic's kept); findings while they still disagree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub net_disagreements: Vec<import_review::NetDisagreement>,
    /// Track pieces an import refused, so copper they left dangling says
    /// why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused_import_tracks: Vec<import_review::RefusedTrack>,
    /// Assembly variants and the active one (docs/assembly-variants.md).
    #[serde(default, skip_serializing_if = "AssemblyVariants::is_default")]
    pub variants: AssemblyVariants,
    /// Staged floorplan: per-layer areas, shared edges, corridors, power rails,
    /// placement intents, rough positions, proposals and decisions
    /// (`docs/design/autorouter.md` §3.1).
    #[serde(default, skip_serializing_if = "floorplan_is_empty")]
    pub floorplan: Shared<floorplan::Floorplan>,
    /// Transient server-leased disjoint ID block active only during a live
    /// cooperative editing session; never persisted to `.sparksmith` files and
    /// ignored by structural equality.
    #[serde(skip)]
    #[schemars(skip)]
    pub id_lease: Unsaved<Option<LocalIdLease>>,
    /// Preserved project-container metadata and untouched sibling entries
    /// carried across open → edit → save / Save As / folder save / recovery.
    /// Excluded from monolithic JSON serialization and board-level equality so
    /// single-board comparisons remain unchanged while the tree codec writes
    /// the full container deterministically.
    #[serde(skip)]
    #[schemars(skip)]
    pub container: Unsaved<Option<Arc<ContainerState>>>,
}

/// The item of `items` with identity `id`. Collections are kept in
/// allocation order, which is identity order unless an edit put an older
/// identity back (an undo of a deletion, a restored track), so this is a
/// binary search, with a scan when it misses: always the right answer,
/// logarithmic on a document in identity order, which is what keeps
/// lookups on a large board from being quadratic.
pub fn by_id<T>(items: &[T], id: Id, key: impl Fn(&T) -> Id) -> Option<&T> {
    match items.binary_search_by_key(&id, &key) {
        Ok(k) => items.get(k),
        Err(_) => items.iter().find(|item| key(item) == id),
    }
}

fn interface_is_empty(table: &Shared<interface::InterfaceTable>) -> bool {
    table.is_empty()
}

fn floorplan_is_empty(floorplan: &Shared<floorplan::Floorplan>) -> bool {
    floorplan.is_empty()
}

pub(crate) fn first_assembly_link_id() -> u32 {
    1
}

pub(crate) fn first_definition_id() -> Id {
    1
}

/// The name of a new project, and the stem of the file name proposed for
/// a project without one.
pub const UNTITLED: &str = "Untitled";

/// What a new project's board starts as: shipped data
/// (`library/defaults/new-project.json` and its stackup family) that
/// `sparksmith-io` loads and hands in.
#[derive(Clone, Debug, PartialEq)]
pub struct NewBoard {
    /// The board rectangle, mm.
    pub size: Point,
    pub stackup: Stackup,
}

/// A test fixture, never in the product: a project on the fixture stackup
/// ([`StackupPresets::fixture`]) and a 60 × 40 mm board, the board the
/// tests were measured on.
#[cfg(any(test, feature = "test-fixtures"))]
impl Default for Project {
    fn default() -> Self {
        Self::new(&NewBoard::fixture())
    }
}

impl NewBoard {
    /// No board: no layers and no size, which every check and file refuses.
    /// For a project that only carries a library to read (a catalog
    /// preview or index), never one that is saved or edited.
    pub fn without_board() -> Self {
        Self {
            size: [0.0, 0.0],
            stackup: Stackup {
                copper: Vec::new(),
                dielectrics: Vec::new(),
                barrel_plating: None,
                mask_top: false,
                mask_bottom: false,
                mask_nm: Nm::ZERO,
                mask_laminate_nm: Nm::ZERO,
                silkscreen_top: false,
                silkscreen_bottom: false,
                zones: Vec::new(),
                bend_lines: Vec::new(),
                dk_estimates: Unsaved::default(),
                picked: None,
            },
        }
    }

    /// A test fixture, never in the product: a 60 × 40 mm board on the
    /// fixture stackup ([`Stackup::default`]).
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn fixture() -> Self {
        Self {
            size: [60.0, 40.0],
            stackup: Stackup::default(),
        }
    }
}

impl Project {
    /// An empty project named [`UNTITLED`] on `board`, without rules.
    pub fn new(board: &NewBoard) -> Self {
        Self {
            name: UNTITLED.into(),
            next_id: 1,
            next_definition_id: 1,
            library: Library::default(),
            instances: Shared::default(),
            occurrences: Shared::default(),
            wires: Shared::default(),
            junctions: Shared::default(),
            next_net: 1,
            nets: Shared::default(),
            placements: Shared::default(),
            tracks: Shared::default(),
            vias: Shared::default(),
            board_size: PointNm::from_mm_f64_rounded(board.size).unwrap_or(PointNm::ORIGIN),
            stackup: board.stackup.clone(),
            fabrication: Fabrication::default(),
            material_table: crate::materials::BUILTIN_REVISION,
            rules: crate::rules::ProjectRules::default(),
            board_shape: BoardShape::Rectangle,
            part_dimensions: Shared::default(),
            model_traces: Shared::default(),
            fills: Shared::default(),
            keepouts: Shared::default(),
            board_texts: Shared::default(),
            blocks: Shared::default(),
            sheets: Sheets::default(),
            properties: ProjectProperties::default(),
            labels: Shared::default(),
            sheet_symbols: Shared::default(),
            drawings: Shared::default(),
            buses: Shared::default(),
            bus_entries: Shared::default(),
            harnesses: Shared::default(),
            production: production::Production::default(),
            interface: Shared::default(),
            assembly_links: Shared::default(),
            next_assembly_link: first_assembly_link_id(),
            net_disagreements: Vec::new(),
            refused_import_tracks: Vec::new(),
            variants: AssemblyVariants::default(),
            floorplan: Shared::default(),
            id_lease: Unsaved(None),
            container: Unsaved(None),
        }
    }
}

impl Project {
    /// Install or clear a transient server-leased disjoint ID range for live
    /// cooperative editing. Local-only projects keep this unset (`None`).
    pub fn set_id_lease(&mut self, lease: Option<LocalIdLease>) {
        self.id_lease = Unsaved(lease);
    }

    /// The active transient cooperative ID lease, if any.
    pub fn id_lease(&self) -> Option<LocalIdLease> {
        self.id_lease.0
    }

    /// Preserved multi-board / non-default container metadata carried from
    /// opening a `.sparksmith` container, if any.
    pub fn container_state(&self) -> Option<&ContainerState> {
        self.container.0.as_deref()
    }

    /// Replace the preserved multi-board / non-default container metadata
    /// carried on this project (e.g. after updating an embedded assembly spec).
    pub fn set_container_state(&mut self, state: Option<ContainerState>) {
        self.container = Unsaved(state.map(Arc::new));
    }

    /// Clear any active transient cooperative ID lease, returning to
    /// sequential local allocation.
    pub fn clear_id_lease(&mut self) {
        self.id_lease = Unsaved(None);
    }

    pub fn allocate(&mut self) -> crate::Result<Id> {
        if let Some(lease) = &mut self.id_lease.0 {
            let id = lease.allocate().ok_or_else(|| {
                crate::Error::Limit(
                    "collab.lease_exhausted: cooperative ID lease exhausted; renew lease to continue"
                        .into(),
                )
            })?;
            if let Some(after) = id.checked_add(1)
                && after > self.next_id
            {
                self.next_id = after;
            }
            return Ok(id);
        }
        let id = self.next_id;
        self.next_id = id
            .checked_add(1)
            .ok_or_else(|| crate::Error::Limit("object identity space exhausted".into()))?;
        Ok(id)
    }

    /// Allocate a fresh shared project-level definition lineage ID (`library/` + `drafts/`).
    pub fn allocate_definition(&mut self) -> crate::Result<DefinitionId> {
        let id = self.next_definition_id;
        self.next_definition_id = id
            .checked_add(1)
            .ok_or_else(|| crate::Error::Limit("definition identity space exhausted".into()))?;
        Ok(DefinitionId(id))
    }
    pub fn allocate_net(&mut self) -> crate::Result<Id> {
        if let Some(lease) = &mut self.id_lease.0 {
            let id = lease.allocate().ok_or_else(|| {
                crate::Error::Limit(
                    "collab.lease_exhausted: cooperative ID lease exhausted; renew lease to continue"
                        .into(),
                )
            })?;
            if let Some(after) = id.checked_add(1)
                && after > self.next_net
            {
                self.next_net = after;
            }
            return Ok(id);
        }
        let id = self.next_net;
        self.next_net = id
            .checked_add(1)
            .ok_or_else(|| crate::Error::Limit("net identity space exhausted".into()))?;
        Ok(id)
    }
    pub fn instance(&self, id: Id) -> Option<&ComponentInstance> {
        by_id(&self.instances, id, |i| i.id)
    }
    /// The instance with this designator, compared case-insensitively.
    pub fn instance_by_designator(&self, designator: &str) -> Option<&ComponentInstance> {
        let target = designator.to_lowercase();
        self.instances
            .iter()
            .find(|i| i.designator.to_lowercase() == target)
    }
    pub fn occurrence(&self, id: Id) -> Option<&SymbolOccurrence> {
        by_id(&self.occurrences, id, |o| o.id)
    }
    pub fn occurrences_of(&self, instance: Id) -> impl Iterator<Item = &SymbolOccurrence> {
        self.occurrences
            .iter()
            .filter(move |o| o.instance == instance)
    }
    /// Wires with an end on `end` (a terminal or a junction).
    pub fn wires_at(&self, end: impl Into<WireEnd>) -> impl Iterator<Item = &Wire> {
        let end = end.into();
        self.wires
            .iter()
            .filter(move |w| w.from == end || w.to == end)
    }
    pub fn wire(&self, id: Id) -> Option<&Wire> {
        by_id(&self.wires, id, |w| w.id)
    }
    pub fn junction(&self, id: Id) -> Option<&Junction> {
        by_id(&self.junctions, id, |j| j.id)
    }
    pub fn label(&self, id: Id) -> Option<&Label> {
        by_id(&self.labels, id, |l| l.id)
    }
    pub fn sheet(&self, id: SheetId) -> Option<&Sheet> {
        self.sheets.get(id)
    }
    pub fn sheet_symbol(&self, id: Id) -> Option<&SheetSymbol> {
        by_id(&self.sheet_symbols, id, |s| s.id)
    }
    /// A sheet pin and the symbol it sits on.
    pub fn sheet_pin(&self, id: Id) -> Option<(&SheetSymbol, &SheetPin)> {
        self.sheet_symbols
            .iter()
            .find_map(|s| s.pin(id).map(|p| (s, p)))
    }
    /// The sheet symbol that uses `sheet` as its child, if any.
    pub fn parent_symbol(&self, sheet: SheetId) -> Option<&SheetSymbol> {
        self.sheet_symbols.iter().find(|s| s.child == sheet)
    }
    pub fn drawing(&self, id: Id) -> Option<&SheetDrawing> {
        by_id(&self.drawings, id, |d| d.id)
    }
    pub fn bus(&self, id: BusId) -> Option<&Bus> {
        by_id(&self.buses, id.0, |b| b.id.0)
    }
    pub fn bus_entry(&self, id: BusEntryId) -> Option<&BusEntry> {
        by_id(&self.bus_entries, id.0, |e| e.id.0)
    }
    pub fn harness(&self, name: &str) -> Option<&HarnessDefinition> {
        let target = name.to_lowercase();
        self.harnesses
            .iter()
            .find(|h| h.name.to_lowercase() == target)
    }
    pub fn placement_of(&self, instance: Id) -> Option<&Placement> {
        by_id(&self.placements, instance, |p| p.instance)
    }
    pub fn block(&self, id: Id) -> Option<&Block> {
        by_id(&self.blocks, id, |b| b.id)
    }
    pub fn via(&self, id: Id) -> Option<&Via> {
        by_id(&self.vias, id, |v| v.id)
    }
    /// The nets that own copper: those with a track or a via. The one
    /// answer to which net keeps its ID through a merge
    /// (`nets::reconcile`) and which nets a direct edit may not
    /// change (`schematic::protect_routed_nets`).
    pub fn routed_nets(&self) -> std::collections::BTreeSet<Id> {
        self.tracks
            .iter()
            .map(|t| t.net)
            .chain(self.vias.iter().map(|v| v.net))
            .collect()
    }
    pub fn fill(&self, id: Id) -> Option<&Fill> {
        by_id(&self.fills, id, |f| f.id)
    }
    pub fn keepout(&self, id: Id) -> Option<&Keepout> {
        by_id(&self.keepouts, id, |k| k.id)
    }
    pub fn board_text(&self, id: Id) -> Option<&BoardText> {
        by_id(&self.board_texts, id, |t| t.id)
    }
    /// Board bounding box size in millimetres.
    pub fn board_size_mm(&self) -> Point {
        self.board_size.to_mm_f64()
    }
    /// Look up one linked mechanical assembly by id.
    pub fn assembly_link(&self, id: AssemblyLinkId) -> Option<&assembly_link::AssemblyLink> {
        self.assembly_links.iter().find(|l| l.id == id)
    }
    /// Mutable lookup of one linked mechanical assembly by id.
    pub fn assembly_link_mut(
        &mut self,
        id: AssemblyLinkId,
    ) -> Option<&mut assembly_link::AssemblyLink> {
        self.assembly_links.iter_mut().find(|l| l.id == id)
    }
    /// Allocate a fresh [`AssemblyLinkId`].
    pub fn allocate_assembly_link(&mut self) -> crate::Result<AssemblyLinkId> {
        let id = self.next_assembly_link;
        self.next_assembly_link = id
            .checked_add(1)
            .ok_or_else(|| crate::Error::Limit("assembly link identity space exhausted".into()))?;
        Ok(AssemblyLinkId(id))
    }
    /// The solved board outline: the sketch's last solve, or the
    /// `board_size` rectangle.
    pub fn board(&self) -> std::borrow::Cow<'_, SolvedBoard> {
        match &self.board_shape {
            BoardShape::Rectangle => {
                std::borrow::Cow::Owned(SolvedBoard::rectangle(self.board_size))
            }
            BoardShape::Sketch(sketch) => std::borrow::Cow::Borrowed(&sketch.solved),
        }
    }
    pub fn net(&self, id: Id) -> Option<&Net> {
        by_id(&self.nets, id, |n| n.id)
    }
    /// The net containing a terminal; every valid terminal has one.
    pub fn net_of(&self, terminal: Endpoint) -> Option<&Net> {
        self.nets
            .iter()
            .find(|n| n.terminals.binary_search(&terminal).is_ok())
    }
    pub fn net_name(&self, id: Id) -> &str {
        self.net(id).map_or("unknown net", |n| n.name.as_str())
    }
    /// Whether `other` has this project's schematic, unchanged: the same
    /// library, sheets and section handles for instances, occurrences,
    /// wires, junctions, labels, sheet symbols, drawings and nets (a
    /// written section is a new handle, [`Shared`]). An edit of the board
    /// alone leaves them so, and then nothing derived from the schematic
    /// (its normal form, the nets, their checks) needs doing again.
    pub fn same_schematic(&self, other: &Project) -> bool {
        Shared::ptr_eq(&self.instances, &other.instances)
            && Shared::ptr_eq(&self.occurrences, &other.occurrences)
            && Shared::ptr_eq(&self.wires, &other.wires)
            && Shared::ptr_eq(&self.junctions, &other.junctions)
            && Shared::ptr_eq(&self.labels, &other.labels)
            && Shared::ptr_eq(&self.sheet_symbols, &other.sheet_symbols)
            && Shared::ptr_eq(&self.drawings, &other.drawings)
            && Shared::ptr_eq(&self.buses, &other.buses)
            && Shared::ptr_eq(&self.bus_entries, &other.bus_entries)
            && Shared::ptr_eq(&self.harnesses, &other.harnesses)
            && Shared::ptr_eq(&self.nets, &other.nets)
            && self.sheets == other.sheets
            && self.library == other.library
    }
}

/// Whether an edit may make consequential changes (remove wires, placements)
/// that a reviewed update plan lists, or must refuse them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditPolicy {
    Direct,
    Consequential,
}

/// Everything one undo step restores: the project and the drafts being
/// authored. Unchanged halves are shared between history entries.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(any(test, feature = "test-fixtures"), derive(Default))]
pub struct Document {
    pub project: Arc<Project>,
    pub drafts: Arc<Drafts>,
}

impl Document {
    /// A placeholder that a file replaces before anyone reads it: no board
    /// layers and no size, which every check refuses.
    pub(crate) fn empty_for_file() -> Self {
        Self {
            project: Arc::new(Project::new(&NewBoard::without_board())),
            drafts: Arc::default(),
        }
    }
}
