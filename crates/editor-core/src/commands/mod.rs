//! Wire-level library and instance command families. Handlers look up,
//! stage on the candidate document and call domain functions; they hold no
//! domain rules. The engine reconciles nets and validates afterwards.
mod assets;
pub mod body;
pub(crate) mod generated;
mod instance;
mod library;
pub(crate) mod marking;
pub(crate) mod model3d;
pub(crate) mod pinout;
pub mod ratings;
pub mod spatial;
pub mod working_package;

pub use spatial::{
    SpatialFindingHit, SpatialHits, SpatialInstanceHit, SpatialLabelHit, SpatialNetHit,
    SpatialPadHit, SpatialPinHit, SpatialQuery, SpatialView, query_pcb, query_schematic,
};

pub use generated::{
    Generate, GenerateReport, GeneratedModel, ModuleSource, PackageFromGenerator, generator_request,
};
pub(crate) use instance::apply_instance;
pub use instance::{BoardPlace, InstanceCommand};
pub use library::{LibraryCommand, PartDatasheet, PrintedRating, parts_to_republish};
pub(crate) use library::{apply_library, compact_with_siblings, preview_footprint};
/// `instance.marking` as a pure function of a valid project, for hosts that
/// lay out many instances at once (the model worker's decals) without an
/// engine.
pub use marking::layout as instance_marking;

use crate::fields::EffectiveField;
use crate::functions::Resolution;
use crate::ids::{ComponentRef, DefinitionId, DefinitionRef, GraphicId, Id, TerminalId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// What a successful mutation produced, so callers need not search for new
/// identities.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    #[default]
    None,
    /// The parts `layout.delete_objects` was named and kept: parts come
    /// from the schematic, so they are deleted there.
    PartsKept {
        parts: Vec<crate::layout::several::KeptPart>,
    },
    /// The via `layout.add_via` created.
    ViaAdded {
        via: Id,
    },
    /// The board text `layout.text_add` created.
    TextAdded {
        text: Id,
    },
    /// The block `block.add` made.
    BlockAdded {
        block: Id,
    },
    /// The slot-matching report `block.match_blueprint` produced.
    BlockMatched {
        report: crate::instances::blocks::MatchReport,
    },
    /// The instances updated by `block.apply_suggested_values`.
    BlockValuesApplied {
        updated: Vec<Id>,
    },
    /// The assembly variant `variant.add` created.
    VariantAdded {
        variant: Id,
    },
    DraftCreated {
        id: DefinitionId,
    },
    Published {
        revisions: Vec<DefinitionRef>,
    },
    /// The new instance, its first occurrence and the designator it took
    /// (the explicit one, or the one the core numbered).
    InstancePlaced {
        instance: Id,
        occurrence: Id,
        designator: String,
    },
    UnitPlaced {
        occurrence: Id,
    },
    /// Every effective field of the instance after `instance.set_properties`.
    PropertiesSet {
        effective: Vec<EffectiveField>,
    },
    /// The instance's function resolution after `instance.select_functions`.
    FunctionsSelected {
        resolution: Resolution,
    },
    /// Draft pins off the symbol grid after `library.set_grid`.
    GridSet {
        off_grid: Vec<OffGridPin>,
    },
    /// Graphic IDs `library.edit_graphics` allocated, in edit order.
    GraphicsEdited {
        added: Vec<GraphicId>,
    },
    /// What `library.edit_footprint` created and its evaluation findings.
    FootprintEdited {
        report: crate::library::footprint_edit::FootprintEditReport,
    },
    /// The terminal changes of `library.assign_terminals`; `applied` is
    /// false for a preview.
    TerminalsAssigned {
        changes: Vec<crate::library::footprint_edit::TerminalChange>,
        applied: bool,
    },
    /// `library.footprint_from_pads`: the pads and drawings it made.
    FootprintFromPads {
        report: crate::library::pad_table::PadTableReport,
    },
    /// What `library.import` appended or reused.
    Imported {
        report: crate::library::import::ImportReport,
    },
    /// `layout.place_part` / `layout.set_part`: the mechanical part's
    /// instance, its designator, the variant's component revision and
    /// whether the variant was made by this command.
    PartPlaced {
        instance: Id,
        designator: String,
        component: crate::ids::ComponentRef,
        created: bool,
    },
    /// `library.place_from`: the import (absent for a project revision) and
    /// the placed instance, as `InstancePlaced` reports it.
    PlacedFrom {
        import: Option<crate::library::import::ImportReport>,
        instance: Id,
        occurrence: Id,
        designator: String,
    },
    /// The origins `library.promote` recorded.
    Promoted {
        origins: Vec<crate::library::OriginRecord>,
    },
    /// New draft lineages of `library.duplicate`, component first.
    Duplicated {
        lineages: Vec<DefinitionId>,
    },
    /// `library.fit_leads`: the solved placement, stored only if `applied`.
    LeadsFitted {
        fit: crate::library::package_fit::LeadFit,
        applied: bool,
    },
    /// `library.draft_closure`: the new drafts, component first, and the
    /// lineages of the set that had a draft already, kept as they are.
    DraftsCreated {
        ids: Vec<DefinitionId>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        kept: Vec<DefinitionId>,
    },
    /// `library.edit_copy`: the copied component revision, what the import
    /// appended or reused, and the lineages it drafted.
    Copied {
        component: ComponentRef,
        import: crate::library::import::ImportReport,
        drafted: Vec<DefinitionId>,
    },
    /// D1 `library.package_from_generator`: what changed.
    PackageReplaced {
        plan: crate::commands::working_package::PackagePlan,
    },
    /// C3 `library.pinout_apply`.
    PinoutApplied {
        report: crate::library::pinout::PinoutApplied,
    },
    /// The class `net_class.add` created.
    NetClassAdded {
        class: crate::rules::NetClassId,
    },
    /// The fill `fill.add` created.
    FillAdded {
        fill: Id,
    },
    /// The keepout `keepout.add` created.
    KeepoutAdded {
        keepout: Id,
    },
    /// The part dimension `layout.dimension_add` created.
    DimensionAdded {
        dimension: Id,
    },
    /// The sketch points, curves and constraints a `board.edit` created
    /// and kept, in the order its edits made them.
    BoardEdited {
        created: Vec<crate::library::footprint_source::SketchRef>,
    },
    /// Where a `layout.route_step` left the head, and how long its path
    /// is against the straight line (`RoutePlan::detour_factor`).
    RouteStepped {
        end: crate::geometry::Point,
        end_layer: crate::model::CopperLayer,
        reached: bool,
        detour_factor: f64,
    },
    /// How far a `layout.track_drag` moved the segment along its normal,
    /// mm, and whether it reached the requested offset.
    TrackDragged {
        offset: f64,
        reached: bool,
    },
    /// The label or power port `label.place` created.
    LabelPlaced {
        label: Id,
    },
    /// The junction point `junction.place` put on the wires there.
    JunctionPlaced {
        junction: Id,
    },
    /// The sheet `sheet.add` appended.
    SheetAdded {
        sheet: crate::ids::SheetId,
    },
    /// The sheet symbol `sheet_symbol.place` drew and the sheet it uses.
    SheetSymbolPlaced {
        symbol: Id,
        child: crate::ids::SheetId,
    },
    /// The pins `sheet_pin.add` or `sheet_symbol.sync_pins` added.
    SheetPinsAdded {
        pins: Vec<Id>,
    },
    /// The note, line or rectangle `drawing.add` created.
    DrawingAdded {
        drawing: Id,
    },
    /// The designators `schematic.annotate` changed.
    Annotated {
        changes: Vec<crate::schematic::Renumbered>,
    },
    /// What `schematic.paste` created.
    Pasted {
        report: crate::schematic::Pasted,
    },
    /// The pair `diff_pair.add` created.
    DiffPairAdded {
        pair: crate::rules::signal::DiffPairId,
    },
    /// The group `length_group.add` created.
    LengthGroupAdded {
        group: crate::rules::signal::LengthGroupId,
    },
    /// GP1 `library.generate`: the part made or found.
    Generated {
        report: GenerateReport,
    },
    /// `library.replace_body`: the package's new revision, its model,
    /// what was published and the plan it applied.
    BodyReplaced {
        report: Box<body::BodyReplaced>,
    },
    /// `library.compact`: how many unreferenced revisions and packed assets
    /// were removed.
    LibraryCompacted {
        report: crate::model::CompactReport,
    },
    /// `assembly.record_link`: the new mechanical assembly link's id.
    AssemblyLinkAdded {
        link: crate::model::AssemblyLinkId,
    },
}

/// A symbol draft's pin, by its terminal, that lies off the authoring grid.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct OffGridPin {
    pub draft: DefinitionId,
    pub terminal: TerminalId,
}
