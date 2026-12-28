use super::{OffGridPin, Outcome};
use crate::diagnostics::{Error, Result};
use crate::ids::{
    BindingRef, ComponentRef, DefinitionId, DefinitionKind, DefinitionRef, FootprintRef, LibraryId,
    PackageRef, PartRef, Revision, SourceLineageId, SymbolRef, TerminalId,
};
use crate::instances::{self, NewInstance};
use crate::library::Bundle;
use crate::library::footprint_edit::{self, AssignRule};
use crate::library::footprint_source::FootprintEdit;
use crate::library::graphics::GraphicEdit;
use crate::library::graphics::GridParams;
use crate::library::import::{self, OtherRevision, PlaceSource};
use crate::library::model3d::ImportModel;
use crate::library::package_fit::{self, FitRotation, LeadPair};
use crate::library::package_model::PackageEdit;
use crate::library::pad_table::{self, FootprintFromPads};
use crate::library::pinout::PinoutApply;
use crate::library::{self, Definition, DefinitionMeta, DraftEdit, Grid, drafts, standard_fields};
use crate::model::Document;
use crate::model::PhysicalChoice;
use crate::units::PointNm;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// A datasheet cited by a new Part. Its source is recorded even if
/// there are no unambiguous ratings for this ordering code.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PartDatasheet {
    pub title: String,
    #[serde(default)]
    pub ratings: Vec<PrintedRating>,
}

/// A standard field and its printed quantity, signed value or range, including
/// the unit. The engine resolves field identity and parses with its actual unit set.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PrintedRating {
    pub field: String,
    pub value: String,
    pub meaning: crate::fields::SpecMeaning,
    /// Optional semantic role distinguishing capability vs protective limit vs nominal/range/typical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<crate::fields::RatingKind>,
    /// Optional operating or test conditions (e.g. `"VIN = 4.3 V"`, `"TA = 25 °C"`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<String>,
    /// Optional per-fact datasheet citation (page, location/table, quote).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub citation: Option<crate::fields::SpecCitation>,
}

// A command is built once and applied once, so `NewDraft`'s inline definition
// costs one move; boxing it would only burden its many callers.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "command", content = "params", deny_unknown_fields)]
pub enum LibraryCommand {
    /// Reserve a new lineage of any kind and draft it. The body may be empty.
    #[serde(rename = "library.new_draft")]
    NewDraft {
        meta: DefinitionMeta,
        definition: Definition,
    },
    /// Draft an existing lineage starting from one of its revisions.
    #[serde(rename = "library.draft_from")]
    DraftFrom { revision: DefinitionRef },
    /// Draft a published component revision's working set wherever a lineage
    /// has no draft yet, as one undo step. The set is the component, its first
    /// symbol, its first binding with that binding's package and first
    /// footprint (`Outcome::DraftsCreated`, possibly empty: nothing changes).
    #[serde(rename = "library.draft_closure")]
    DraftClosure { component: ComponentRef },
    /// Draft a component's manufacturer Part with its manufacturer and
    /// complete part number. The Part pins the component's
    /// draft (the revision publishing it makes) or else its latest
    /// revision, and the binding that revision lists (`binding` names one
    /// when it lists several). Publish it with the component's drafts in
    /// one `library.publish`, e.g. `{"component": 2, "manufacturer":
    /// "Texas Instruments", "mpn": "INA3221AIRGVR"}`. One undo step
    /// (`Outcome::DraftCreated`).
    #[serde(rename = "library.draft_part")]
    DraftPart {
        component: DefinitionId,
        manufacturer: String,
        mpn: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binding: Option<DefinitionId>,
        /// Optional concise factual device description for the Part's metadata.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        /// Optional verified datasheet package code (e.g. `"VSSOP (DGS)"`) to
        /// record on the pinned package draft's metadata when drafted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        package_code: Option<String>,
        /// Optional datasheet and rated quantities. New fields are selected
        /// on the component draft in the same undo step.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        datasheet: Option<Box<PartDatasheet>>,
    },
    /// "Edit a copy in this project": import a folder bundle of a component or
    /// Part and draft its working set, as one undo step. Revisions the project
    /// holds are reused, as `library.import` does, and the working set is
    /// drafted as `library.draft_closure` does. A refusal leaves the document
    /// unchanged.
    #[serde(rename = "library.edit_copy")]
    EditCopy { bundle: Box<Bundle> },
    /// Replace 1–16 draft bodies atomically, as one undo step.
    #[serde(rename = "library.edit")]
    Edit { edits: Vec<DraftEdit> },
    /// Drop a draft. A reserved new-lineage identity stays allocated.
    #[serde(rename = "library.discard_draft")]
    DiscardDraft { id: DefinitionId },
    /// Publish 1–32 drafts together, in dependency order. `close` (the
    /// default) drops the drafts it published, in the same undo step; with
    /// `close: false` each stays open as a draft of its new revision.
    #[serde(rename = "library.publish")]
    Publish {
        drafts: Vec<DefinitionId>,
        #[serde(default = "close_by_default")]
        close: bool,
    },
    /// Publish drafts and republish their component's listed Parts.
    /// `library.publish` of `drafts` and, in the same undo step, a new
    /// revision of each listed published Part lineage for the component
    /// revision the set publishes (`commands::parts_to_republish` lists
    /// them). The new revision is the Part's latest one with only its pins moved:
    /// `component` to the component draft's pending revision and `binding`
    /// to the revision that draft lists for the Part's binding lineage.
    /// Nothing is matched by name. Each Part must implement an older
    /// revision of a component drafted in the set and have no draft of its
    /// own, and it passes the same publish checks as any Part. Any refusal
    /// publishes nothing. An empty `parts` publishes as `library.publish`.
    #[serde(rename = "library.publish_with_parts")]
    PublishWithParts {
        drafts: Vec<DefinitionId>,
        parts: Vec<DefinitionId>,
        #[serde(default = "close_by_default")]
        close: bool,
    },
    /// Replace the authoring grid (an undoable editor setting saved with the
    /// drafts). Geometry never moves; the outcome lists draft pins that are
    /// now off the symbol grid. Pitches are millimetres on the wire (a
    /// number, or text with a unit).
    #[serde(rename = "library.set_grid")]
    SetGrid { grid: GridParams },
    /// Replace the project's symbol drawing conventions, such as the resistor
    /// style new generated symbols use. An undoable authoring setting saved
    /// with the drafts. Existing symbols never change.
    #[serde(rename = "library.set_symbol_conventions")]
    SetSymbolConventions {
        conventions: library::symbol_style::SymbolConventions,
    },
    /// Redraw one symbol draft as another kind, such as a pinout import's IC
    /// box as an LED, as one undo step. Its unit keeps its identity, and its
    /// other graphics and pins are replaced. Pins follow the component's
    /// terminal order, or `terminals` when given (every terminal once, in the
    /// kind's order: a diode's cathode first). The terminals never change; a
    /// kind drawn for another terminal count is refused.
    #[serde(rename = "library.restyle_symbol")]
    RestyleSymbol {
        draft: DefinitionId,
        kind: library::symbol_style::SymbolKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        terminals: Option<Vec<TerminalId>>,
    },
    /// Apply 1–256 graphic and pin edits to one symbol draft, in order, as
    /// one undo step; any failure leaves the draft unchanged. The outcome
    /// lists the IDs `add` allocated.
    #[serde(rename = "library.edit_graphics")]
    EditGraphics {
        draft: DefinitionId,
        edits: Vec<GraphicEdit>,
    },
    /// Apply 1–256 parametric edits to one footprint draft in order, evaluated
    /// once, as one undo step. Source and solved pads are stored together; any
    /// failure (including a blocking evaluation finding) leaves the draft
    /// unchanged. A draft without pads gains a source on its first edit. Needs
    /// the host's footprint evaluator.
    #[serde(rename = "library.edit_footprint")]
    EditFootprint {
        draft: DefinitionId,
        edits: Vec<FootprintEdit>,
    },
    /// Build a footprint draft from a datasheet's pad table, as one undo step.
    /// Pad rows, plated or unplated slots and holes become an explicit
    /// footprint, with the assembly outline, silkscreen broken around the pads,
    /// courtyard and designators added. Terminals come from each row's
    /// `terminal`, or by number with `assign_by_number`; the rest stay
    /// unassigned and are listed. A draft with content is refused unless
    /// `replace`. No evaluator is needed.
    #[serde(rename = "library.footprint_from_pads")]
    FootprintFromPads(Box<FootprintFromPads>),
    /// Land package terminals on footprint pads by an explicit rule. With
    /// `confirm: false` it only reports the changes; nothing is ever
    /// inferred without this command.
    #[serde(rename = "library.assign_terminals")]
    AssignTerminals {
        draft: DefinitionId,
        rule: AssignRule,
        confirm: bool,
    },
    /// Import a library bundle (a root revision and its closure) into the
    /// project as one undo step. It dedupes by origin, takes fresh project
    /// lineages, rewrites every reference, records origins and packs assets.
    /// Places nothing.
    #[serde(rename = "library.import")]
    Import { bundle: Box<Bundle> },
    /// Import the built-in standard fields (SI quantity kinds and their fields)
    /// as `library.import` does, as one undo step. `library.standard_fields`
    /// lists them: resistance, capacitance, inductance, voltage, current, power
    /// and frequency fields, and a relative tolerance. Importing them again
    /// reuses the copies and changes nothing.
    #[serde(rename = "library.import_standard_fields")]
    ImportStandardFields {},
    /// Import if needed, then place the component, as one transaction and
    /// one undo step. A bundle whose root is a Part places its component
    /// with the Part's binding and assigns the Part. The placement takes
    /// the first symbol and unit and the first implementation and
    /// footprint, as the Place palette does. With `other_revision: refuse`
    /// (the default), a project that holds another revision of the root's
    /// lineage is a `conflict` whose message starts with
    /// `library.other_revision`.
    #[serde(rename = "library.place_from")]
    PlaceFrom {
        source: PlaceSource,
        #[serde(with = "crate::units::point_mm")]
        #[schemars(with = "[crate::units::Length; 2]")]
        position: PointNm,
        #[serde(default)]
        designator: Option<String>,
        #[serde(default)]
        other_revision: OtherRevision,
    },
    /// Record the origins of `library.promote_preview` with the same
    /// arguments after io wrote its bundle to the folder. The core
    /// recomputes the plan, so the recorded origins equal what was written.
    #[serde(rename = "library.promote")]
    Promote {
        root: DefinitionRef,
        library: LibraryId,
        name: String,
        fresh: Vec<SourceLineageId>,
    },
    /// D6: copy a component revision with its symbols and bindings into new
    /// draft lineages named `name`.
    #[serde(rename = "library.duplicate")]
    Duplicate {
        component: ComponentRef,
        name: String,
    },
    /// Apply 1–256 edits (model, placement, datums, quick action) to one
    /// package draft in order, as one undo step. Any failure leaves the draft
    /// unchanged.
    #[serde(rename = "library.edit_package")]
    EditPackage {
        draft: DefinitionId,
        edits: Vec<PackageEdit>,
    },
    /// Fit the package draft's model leads onto footprint pads. The host
    /// (app or automation, through the integration crate) may supply the
    /// lead/pad pairs; empty `pairs` derives them from the package's leads
    /// and the one footprint draft landing it. With `confirm: false` it only
    /// reports the fit.
    #[serde(rename = "library.fit_leads")]
    FitLeads {
        draft: DefinitionId,
        pairs: Vec<LeadPair>,
        rotation: FitRotation,
        confirm: bool,
    },
    /// Apply a pinout document as `library.pinout_preview` previewed it,
    /// atomically, as one undo step. Refused when the target changed since
    /// `base` (C3). Imported rows stay unreviewed.
    #[serde(rename = "library.pinout_apply")]
    PinoutApply(Box<PinoutApply>),
    /// D1: pack a model's asset bytes and create a Model draft; with
    /// `assign`, also use it in a package draft, one undo step.
    #[serde(rename = "library.import_model")]
    ImportModel(Box<ImportModel>),
    /// Apply `library.edit`'s draft edits and pack the SVG artwork their
    /// markings name, as one undo step. It takes 1–16 edits and 1–8 artwork
    /// files (`image/svg+xml` text of at most 1 MiB, each named by an `Artwork`
    /// item of an edited component marking or Part top mark); any refusal
    /// changes nothing (D4).
    #[serde(rename = "library.pack_artwork")]
    PackArtwork {
        edits: Vec<DraftEdit>,
        artwork: Vec<library::PackedAsset>,
    },
    /// GP1: make a part with a generator module, as one undo step. The
    /// module runs through the host's generator runtime with its limits;
    /// its parameters are completed (given values, then project settings
    /// for parameters a setting decides, then the module's defaults) and,
    /// with the module's hash, form the part key. A project that already
    /// holds the part with that key returns it and changes nothing.
    /// Otherwise the expansion is published as new lineages (component,
    /// symbol, package, footprint and binding, or package and footprint),
    /// the module is embedded once by hash and the part records its module,
    /// complete parameters and result hash. Any refusal, the module's own
    /// included, changes nothing. Needs the host's generator runtime.
    #[serde(rename = "library.generate")]
    Generate(Box<super::generated::Generate>),
    /// D1: give a working set's package and footprint a generator's
    /// package, terminals matched by number. Made as `library.generate`
    /// makes it (package scope); the pads land the matched terminals and the
    /// generator's part file is the model. One undo step; a non-empty footprint is refused unless
    /// `replace`. Needs the host's generator runtime.
    #[serde(rename = "library.package_from_generator")]
    PackageFromGenerator(Box<super::generated::PackageFromGenerator>),
    /// Give a placed part's package a generator's body, keeping its footprint.
    /// The package-scope generation's part file (evaluated by the host),
    /// its leads fitted onto the pads of every footprint that lands the
    /// package, each on its land (the board check's lead-on-land rule,
    /// plus `tolerance`), or the request is refused naming each lead that
    /// misses. The package's next revision changes only its model,
    /// placement, envelope and lead contacts; its footprints, bindings and
    /// components are republished pinning it, and every placed part that
    /// used the package moves to them. One undo step; terminals and pads
    /// never change. Needs the host's generator runtime.
    #[serde(rename = "library.replace_body")]
    ReplaceBody(Box<super::body::ReplaceBody>),
    /// Prune unreferenced library revisions, origins, generated records,
    /// reviews, and packed assets from the project library, as one undo step.
    #[serde(rename = "library.compact")]
    Compact {},
}

// A new command chooses its permission class here.
declare_entries!(LibraryCommand in library {
    NewDraft "library.new_draft" Edit "New draft" [returns(draft_created)],
    DraftFrom "library.draft_from" Edit "Draft from a revision" [returns(draft_created)],
    DraftClosure "library.draft_closure" Edit "Draft a definition and its parts" [returns(drafts_created)],
    DraftPart "library.draft_part" Edit "Draft a component's manufacturer Part" [returns(draft_created)],
    EditCopy "library.edit_copy" Edit "Edit a copy" [returns(copied)],
    Edit "library.edit" Edit "Edit drafts",
    DiscardDraft "library.discard_draft" Edit "Discard a draft",
    Publish "library.publish" Ask "Publish drafts" [returns(published)],
    PublishWithParts "library.publish_with_parts" Ask "Publish drafts and their Parts" [returns(published)],
    SetGrid "library.set_grid" Edit "Set the symbol grid" [returns(grid_set)],
    SetSymbolConventions "library.set_symbol_conventions" Edit "Set symbol conventions",
    RestyleSymbol "library.restyle_symbol" Edit "Restyle a symbol",
    EditGraphics "library.edit_graphics" Edit "Edit symbol graphics" [returns(graphics_edited)],
    EditFootprint "library.edit_footprint" Edit "Edit a footprint" [returns(footprint_edited)],
    FootprintFromPads "library.footprint_from_pads" Edit "Footprint from pads" [returns(footprint_from_pads)],
    AssignTerminals "library.assign_terminals" Edit "Assign pads to terminals" [returns(terminals_assigned)],
    Import "library.import" Edit "Import a bundle" [returns(imported)],
    ImportStandardFields "library.import_standard_fields" Edit "Import standard fields" [returns(imported)],
    PlaceFrom "library.place_from" Edit "Import and place a bundle" [returns(placed_from)],
    Promote "library.promote" Ask "Promote to a library" [returns(promoted)],
    Duplicate "library.duplicate" Edit "Duplicate a definition" [returns(duplicated)],
    EditPackage "library.edit_package" Edit "Edit a package",
    FitLeads "library.fit_leads" Edit "Fit leads to pads" [returns(leads_fitted)],
    PinoutApply "library.pinout_apply" Edit "Apply a pinout import" [review, returns(pinout_applied)],
    ImportModel "library.import_model" Edit "Import a 3D model" [returns(draft_created)],
    PackArtwork "library.pack_artwork" Edit "Pack marking artwork",
    Generate "library.generate" Edit "Generate a part" [in generators, returns(generated)],
    PackageFromGenerator "library.package_from_generator" Edit "Package from a generator" [in generators, returns(package_replaced)],
    ReplaceBody "library.replace_body" Edit "Replace a part's 3D body" [in generators, returns(body_replaced)],
    Compact "library.compact" Edit "Compact unreferenced library revisions" [returns(library_compacted)],
});

fn close_by_default() -> bool {
    true
}

fn package_draft(
    document: &Document,
    draft: DefinitionId,
) -> Result<(&library::Draft, &library::PackageDefinition)> {
    let current = document
        .drafts
        .get(draft)
        .ok_or_else(|| Error::NotFound("That draft no longer exists".into()))?;
    match &current.definition {
        Definition::Package(package) => Ok((current, package)),
        _ => Err(Error::Invalid(format!(
            "The draft ‘{}’ is not a package",
            current.meta.name
        ))),
    }
}

/// The name of a draft, for a message.
fn draft_name(document: &Document, draft: DefinitionId) -> String {
    document
        .drafts
        .get(draft)
        .map(|d| d.meta.name.clone())
        .unwrap_or_default()
}

/// The one footprint draft whose pads land the package draft `draft`.
fn landing_footprint(
    document: &Document,
    draft: DefinitionId,
) -> Result<&library::FootprintDefinition> {
    let mut found = document
        .drafts
        .items
        .iter()
        .filter_map(|d| match &d.definition {
            Definition::Footprint(f) if f.package.id == draft => Some(f),
            _ => None,
        });
    match (found.next(), found.next()) {
        (Some(footprint), None) => Ok(footprint),
        (None, _) => Err(Error::NotFound(format!(
            "package.no_footprint: no footprint draft lands the package ‘{}’",
            draft_name(document, draft)
        ))),
        (Some(_), Some(_)) => Err(Error::Invalid(format!(
            "package.footprint_ambiguous: several footprint drafts land the package ‘{}’; pass lead pairs",
            draft_name(document, draft)
        ))),
    }
}

fn store_package(
    document: &mut Document,
    draft: DefinitionId,
    meta: DefinitionMeta,
    package: library::PackageDefinition,
) -> Result<()> {
    let edit = DraftEdit {
        id: draft,
        meta,
        definition: Definition::Package(package),
    };
    drafts::edit(Arc::make_mut(&mut document.drafts), vec![edit])
}

/// `library.restyle_symbol`: the draft redrawn as `kind`, its pins on the
/// component's terminals in their own order or the one the request states.
fn restyle_symbol(
    document: &mut Document,
    draft: DefinitionId,
    kind: library::symbol_style::SymbolKind,
    terminals: Option<Vec<TerminalId>>,
) -> Result<Outcome> {
    let current = document
        .drafts
        .get(draft)
        .ok_or_else(|| Error::NotFound("That draft no longer exists".into()))?;
    let Definition::Symbol(symbol) = &current.definition else {
        return Err(Error::Invalid(format!(
            "The draft ‘{}’ is not a symbol",
            current.meta.name
        )));
    };
    let named: Vec<(TerminalId, String)> = match document.drafts.get(symbol.component) {
        Some(library::Draft {
            definition: Definition::Component(component),
            ..
        }) => component
            .terminals
            .iter()
            .map(|t| (t.id, t.name.clone()))
            .collect(),
        _ => document
            .project
            .library
            .latest_components()
            .into_iter()
            .find(|c| c.id == symbol.component)
            .map(|c| {
                c.definition
                    .terminals
                    .iter()
                    .map(|t| (t.id, t.name.clone()))
                    .collect()
            })
            .ok_or_else(|| {
                Error::NotFound(format!(
                    "The component of the symbol ‘{}’ is not in the project",
                    current.meta.name
                ))
            })?,
    };
    let owned: Vec<TerminalId> = named.iter().map(|(id, _)| *id).collect();
    let order = match terminals {
        None => owned,
        Some(order) => {
            let mut given = order.clone();
            given.sort_unstable();
            let mut expected = owned;
            expected.sort_unstable();
            if given != expected {
                return Err(Error::Invalid(
                    "symbol.restyle_terminals: list each of the component's terminals once".into(),
                ));
            }
            order
        }
    };
    let conventions = document.drafts.symbols;
    let mut definition = library::symbol_style::restyle(symbol, kind, conventions, &order)?;
    if kind == library::symbol_style::SymbolKind::IcBox {
        // The box is as wide as its pin names need.
        library::symbol_blocks::fit_pin_names(&mut definition, |terminal| {
            named
                .iter()
                .find(|(id, _)| *id == terminal)
                .map(|(_, name)| name.clone())
        });
    }
    let edit = DraftEdit {
        id: draft,
        meta: current.meta.clone(),
        definition: Definition::Symbol(definition),
    };
    drafts::edit(Arc::make_mut(&mut document.drafts), vec![edit])?;
    Ok(Outcome::None)
}

/// The package draft whose pending revision the footprint draft lands, with
/// its meta: the one a command may move the body of.
fn landed_package(
    document: &Document,
    footprint: DefinitionId,
) -> Option<(DefinitionId, DefinitionMeta, library::PackageDefinition)> {
    let Definition::Footprint(landing) = &document.drafts.get(footprint)?.definition else {
        return None;
    };
    let current = document.drafts.get(landing.package.id)?;
    let Definition::Package(package) = &current.definition else {
        return None;
    };
    (current.pending() == Some(landing.package.revision))
        .then(|| (current.id, current.meta.clone(), package.clone()))
}

/// Give the package draft `footprint` lands its envelope's default place
/// ([`package_fit::envelope_default`]) now that a command built its pads.
/// `library.edit` is not one: it stores the bodies it is given as they are.
/// A package already published cannot move here. The board check reports a
/// body past the outline either way.
fn follow_envelope(document: &mut Document, footprint: DefinitionId) -> Result<()> {
    let Some((draft, meta, mut package)) = landed_package(document, footprint) else {
        return Ok(());
    };
    let Some(Definition::Footprint(landing)) =
        document.drafts.get(footprint).map(|d| &d.definition)
    else {
        return Ok(());
    };
    let Some(placement) = package_fit::envelope_default(&package, landing)? else {
        return Ok(());
    };
    package.placement = placement;
    store_package(document, draft, meta, package)
}

fn footprint_draft(
    document: &Document,
    draft: DefinitionId,
) -> Result<(&library::Draft, &library::FootprintDefinition)> {
    let current = document
        .drafts
        .get(draft)
        .ok_or_else(|| Error::NotFound("That draft no longer exists".into()))?;
    match &current.definition {
        Definition::Footprint(footprint) => Ok((current, footprint)),
        _ => Err(Error::Invalid(format!(
            "The draft ‘{}’ is not a footprint",
            current.meta.name
        ))),
    }
}

/// `library.publish` of `ids`: the pure publish rules, then the freshness of
/// each parametric footprint, then closing the drafts when asked.
pub(super) fn publish_drafts(
    document: &mut Document,
    evaluator: Option<&dyn library::FootprintEvaluator>,
    published: Vec<DefinitionId>,
    close: bool,
) -> Result<Outcome> {
    // The pure publish rules run first, so their findings are reported even
    // without an evaluator; the candidate document is discarded if the
    // freshness check below then refuses.
    let project = Arc::make_mut(&mut document.project);
    let revisions = library::publish(
        &mut project.library,
        Arc::make_mut(&mut document.drafts),
        &published,
    )?;
    for id in &published {
        if let Some(library::Draft {
            definition: Definition::Footprint(footprint),
            ..
        }) = document.drafts.get(*id)
            && footprint.source.is_some()
        {
            let package = package_of(document, footprint)?;
            footprint_edit::check_fresh(footprint, package, need(evaluator)?)?;
        }
    }
    if close {
        drafts::close(Arc::make_mut(&mut document.drafts), &published);
    }
    Ok(Outcome::Published { revisions })
}

/// The published Part lineages a publish of `drafts` can carry to the
/// component revision it publishes (`library.publish_with_parts`): each
/// Part whose latest revision implements an older revision of a component
/// drafted in the set, has no draft of its own, and whose binding lineage
/// that component draft lists. Their latest revisions, by lineage.
pub fn parts_to_republish(
    library: &library::Library,
    drafts: &library::Drafts,
    set: &[DefinitionId],
) -> Vec<PartRef> {
    library
        .latest_parts()
        .into_iter()
        .filter(|part| republished_pins(drafts, set, part.id, &part.definition).is_ok())
        .map(|part| PartRef::new(part.id, part.revision))
        .collect()
}

/// The component and binding revisions the Part `id` pins when it is
/// republished with the publish set `set`, or why it cannot be.
fn republished_pins(
    drafts: &library::Drafts,
    set: &[DefinitionId],
    id: DefinitionId,
    part: &library::PartDefinition,
) -> Result<(ComponentRef, crate::ids::BindingRef)> {
    let name = || format!("Part {}", part.mpn);
    if drafts.get(id).is_some() {
        return Err(Error::Conflict(format!(
            "{} has a draft; publish the draft in the set instead.",
            name()
        )));
    }
    let component = drafts
        .get(part.component.id)
        .filter(|_| set.contains(&part.component.id))
        .and_then(|d| match &d.definition {
            Definition::Component(c) => Some((d, c)),
            _ => None,
        })
        .ok_or_else(|| {
            Error::Invalid(format!(
                "{} implements a component this set does not publish.",
                name()
            ))
        })?;
    let pending = component
        .0
        .pending()
        .ok_or_else(|| Error::Limit("The component's revisions are exhausted.".into()))?;
    if part.component.revision >= pending {
        return Err(Error::Conflict(format!(
            "{} already implements {}.",
            name(),
            pending
        )));
    }
    let binding = component
        .1
        .implementation(part.binding.id)
        .ok_or_else(|| {
            Error::Conflict(format!(
                "{}: the component's {} no longer lists the Part's footprint binding; draft the Part and choose one.",
                name(),
                pending
            ))
        })?;
    Ok((ComponentRef::new(part.component.id, pending), binding))
}

/// Transient drafts of the new revisions of the published Parts `parts`
/// for the publish set `set`, each the Part's latest revision with only
/// its component and binding pins moved.
fn republished_parts(
    library: &library::Library,
    drafts: &library::Drafts,
    set: &[DefinitionId],
    parts: &[DefinitionId],
) -> Result<Vec<library::Draft>> {
    if set.len().saturating_add(parts.len()) > library::MAX_PUBLISH_SET {
        return Err(Error::Invalid(format!(
            "publish at most {} drafts and Parts at a time",
            library::MAX_PUBLISH_SET
        )));
    }
    let mut out: Vec<library::Draft> = Vec::with_capacity(parts.len());
    for id in parts {
        if out.iter().any(|d| d.id == *id) || set.contains(id) {
            return Err(Error::Invalid("A Part is listed twice.".into()));
        }
        let (kind, revision) = library
            .latest(*id)
            .ok_or_else(|| Error::NotFound("A listed Part is not published.".into()))?;
        let published = library
            .part(PartRef::new(*id, revision))
            .filter(|_| kind == DefinitionKind::Part)
            .ok_or_else(|| Error::Invalid("A listed definition is not a Part.".into()))?;
        let mut part = published.definition.clone();
        (part.component, part.binding) = republished_pins(drafts, set, *id, &part)?;
        out.push(library::Draft {
            id: *id,
            base: Some(revision),
            meta: published.meta.clone(),
            definition: Definition::Part(Box::new(part)),
        });
    }
    Ok(out)
}

/// Republish, for the published component revision `component`, each Part
/// whose latest revision implements an older revision of its lineage, has
/// no draft of its own and whose binding lineage that revision lists: the
/// new Part revision is the latest one with only its pins moved, as
/// `library.publish_with_parts` moves them (nothing matched by name). A
/// Part this cannot carry is left as it is, and its findings say so.
/// Publishes nothing when no Part qualifies.
///
/// `declared` is, for a generated component, the orderable parts its
/// current generation declares: a Part an earlier generation of the
/// lineage declared and this one no longer does is withdrawn, so it stays
/// on the older revision (review §10). Parts a person added are carried
/// whatever the generator declares.
pub(crate) fn carry_parts(
    document: &mut Document,
    component: ComponentRef,
    declared: Option<&[(String, String)]>,
) -> Result<()> {
    let library = &document.project.library;
    let target = library.component(component).ok_or_else(|| {
        Error::NotFound("The component revision to carry Parts to is not published.".into())
    })?;
    let owned = declared
        .map(|_| library::generated::owned_orderables(library, component.id))
        .unwrap_or_default();
    let withdrawn = |part: &library::PartDefinition| {
        let key = (part.manufacturer.clone(), part.mpn.clone());
        declared.is_some_and(|now| owned.contains(&key) && !now.contains(&key))
    };
    let mut staged = (*document.drafts).clone();
    let mut ids = Vec::new();
    for part in library.latest_parts() {
        let pinned = part.definition.component;
        if pinned.id != component.id
            || pinned.revision >= component.revision
            || staged.get(part.id).is_some()
            || withdrawn(&part.definition)
        {
            continue;
        }
        let Some(binding) = target.definition.implementation(part.definition.binding.id) else {
            continue;
        };
        let mut definition = part.definition.clone();
        (definition.component, definition.binding) = (component, binding);
        staged.items.push(library::Draft {
            id: part.id,
            base: Some(part.revision),
            meta: part.meta.clone(),
            definition: Definition::Part(Box::new(definition)),
        });
        ids.push(part.id);
    }
    if ids.is_empty() {
        return Ok(());
    }
    *Arc::make_mut(&mut document.drafts) = staged;
    publish_drafts(document, None, ids, true).map(|_| ())
}

/// Publish a manufacturer Part of `component`'s latest revision for each
/// of `orderable` it has none of yet (the same manufacturer and part
/// number), named "<manufacturer> <mpn>", as `library.draft_part` drafts
/// one. Nothing to publish changes nothing.
pub(crate) fn publish_orderable(
    document: &mut Document,
    component: DefinitionId,
    orderable: &[sparksmith_generator_abi::v1::Orderable],
) -> Result<()> {
    let held: Vec<(String, String)> = document
        .project
        .library
        .latest_parts()
        .into_iter()
        .filter(|p| p.definition.component.id == component)
        .map(|p| (p.definition.manufacturer.clone(), p.definition.mpn.clone()))
        .collect();
    let mut ids = Vec::new();
    for part in orderable {
        let (manufacturer, mpn) = (part.manufacturer.trim(), part.mpn.trim());
        if held.iter().any(|(m, n)| {
            m.trim().eq_ignore_ascii_case(manufacturer) && n.trim().eq_ignore_ascii_case(mpn)
        }) {
            continue;
        }
        ids.push(draft_part_id(
            document,
            component,
            manufacturer,
            mpn,
            None,
            None,
            None,
            None,
        )?);
    }
    if ids.is_empty() {
        return Ok(());
    }
    publish_drafts(document, None, ids, true).map(|_| ())
}

fn package_of<'a>(
    document: &'a Document,
    footprint: &library::FootprintDefinition,
) -> Result<&'a library::PackageDefinition> {
    footprint_edit::footprint_package(
        &document.project.library,
        &document.drafts,
        footprint.package,
    )
    .ok_or_else(|| {
        Error::NotFound(format!(
            "The footprint's {} is not in the library or the drafts",
            document
                .project
                .library
                .describe(footprint.package.erased())
        ))
    })
}

fn need(
    evaluator: Option<&dyn library::FootprintEvaluator>,
) -> Result<&dyn library::FootprintEvaluator> {
    evaluator.ok_or_else(|| {
        Error::Unsupported(
            "footprint.evaluator_required: parametric footprints need the host's footprint evaluator".into(),
        )
    })
}

/// `library.footprint_preview`: what `library.edit_footprint` would do.
pub(crate) fn preview_footprint(
    document: &Document,
    draft: DefinitionId,
    edits: &[FootprintEdit],
    evaluator: Option<&dyn library::FootprintEvaluator>,
) -> Result<footprint_edit::FootprintPreview> {
    let (_, footprint) = footprint_draft(document, draft)?;
    let package = package_of(document, footprint)?;
    footprint_edit::preview(footprint, package, edits, need(evaluator)?)
}

/// The placement `library.place_from` makes of a component or Part
/// revision: its first symbol and unit and, when it has one, its first
/// implementation (a Part's own binding) with that binding's first
/// footprint, as the Place palette chooses them. A Part is assigned after
/// placing.
fn place_request(
    library: &library::Library,
    root: DefinitionRef,
    position: PointNm,
    designator: Option<String>,
) -> Result<(NewInstance, Option<PartRef>)> {
    let (component, binding, part) = match root.kind {
        DefinitionKind::Component => (ComponentRef::new(root.id, root.revision), None, None),
        DefinitionKind::Part => {
            let part = PartRef::new(root.id, root.revision);
            let body = library
                .part(part)
                .ok_or_else(|| Error::NotFound(format!("Part {part} is not in the project")))?;
            (
                body.definition.component,
                Some(body.definition.binding.id),
                Some(part),
            )
        }
        kind => {
            return Err(Error::Invalid(format!(
                "library.place_from: only a component or a Part can be placed, not a {}",
                crate::library::names::noun(kind)
            )));
        }
    };
    let published = library
        .component(component)
        .ok_or_else(|| Error::NotFound(format!("component {component} is not in the project")))?;
    let symbol = published
        .definition
        .representations
        .first()
        .and_then(|r| library.symbol(*r))
        .ok_or_else(|| {
            Error::Invalid(format!(
                "component ‘{}’ has no symbol to place",
                published.meta.name
            ))
        })?;
    let unit = symbol.definition.units.first().ok_or_else(|| {
        Error::Invalid(format!(
            "symbol ‘{}’ has no unit to place",
            symbol.meta.name
        ))
    })?;
    let implementation = match binding {
        Some(lineage) => published.definition.implementation(lineage),
        None => published.definition.implementations.first().copied(),
    };
    let physical = implementation.and_then(|b| {
        let footprint = library.binding(b)?.definition.footprints.first()?;
        Some(PhysicalChoice {
            binding: b.id,
            footprint: footprint.id,
        })
    });
    Ok((
        NewInstance {
            sheet: None,
            component,
            designator,
            properties: Vec::new(),
            representation: Some(symbol.id),
            unit: Some(unit.id),
            position: Some(position),
            physical,
        },
        part,
    ))
}

/// `library.import` of `bundle` into the candidate `document`. The
/// library is taken out so lineages can be allocated while it is edited; a
/// failure discards the whole candidate. Imported on a copy, so a bundle
/// whose revisions are all in the project already leaves the document
/// (revision, undo) alone.
pub(super) fn import_bundle(
    document: &mut Document,
    bundle: &Bundle,
) -> Result<import::ImportReport> {
    library::bundle::validate_bundle(bundle)?;
    let mut project = (*document.project).clone();
    let mut library = std::mem::take(&mut project.library);
    let mut allocate = || project.allocate_definition();
    let report = import::import(&mut library, bundle, &mut allocate);
    project.library = library;
    let report = report?;
    if report.revisions.iter().any(|r| !r.reused) {
        document.project = Arc::new(project);
    }
    Ok(report)
}

/// Keep existing component field selections (and their defaults) intact.
/// Part ratings belong to the exact order code, never to the generic default.
fn apply_datasheet(
    document: &mut Document,
    part: &mut library::PartDefinition,
    body: library::ComponentDefinition,
    sheet: &PartDatasheet,
) -> Result<()> {
    super::ratings::apply_datasheet(document, part, body, sheet, |doc, bundle| {
        import_bundle(doc, bundle).map(|_| ())
    })
}

/// Common corporate suffixes stripped from the end of a manufacturer name when
/// checking lineage compatibility (only while at least one root word remains).
const MANUFACTURER_SUFFIXES: &[&str] = &[
    "inc",
    "incorporated",
    "corp",
    "corporation",
    "ltd",
    "limited",
    "llc",
    "gmbh",
    "ag",
    "co",
    "company",
    "systems",
    "semiconductor",
    "semiconductors",
    "electronics",
    "technologies",
    "technology",
    "microelectronics",
    "devices",
    "products",
];

fn normalize_manufacturer_words(raw: &str) -> Vec<String> {
    let mut words: Vec<String> = raw
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    while words.len() > 1
        && words
            .last()
            .is_some_and(|w| MANUFACTURER_SUFFIXES.contains(&w.as_str()))
    {
        words.pop();
    }
    words
}

/// Whether two manufacturer strings denote the same vendor for Part lineage
/// reuse on the same component and MPN (exact case-insensitive match, equal
/// suffix-stripped root words, or a strict token-prefix match of non-empty
/// normalized words).
fn manufacturers_compatible(a: &str, b: &str) -> bool {
    let a_trim = a.trim();
    let b_trim = b.trim();
    if a_trim.eq_ignore_ascii_case(b_trim) {
        return true;
    }
    let words_a = normalize_manufacturer_words(a_trim);
    let words_b = normalize_manufacturer_words(b_trim);
    if words_a.is_empty() || words_b.is_empty() {
        return false;
    }
    words_a == words_b
        || (words_a.len() < words_b.len() && words_b.starts_with(&words_a))
        || (words_b.len() < words_a.len() && words_a.starts_with(&words_b))
}

/// Record a verified datasheet package code (`Package code: <code>`) in the
/// open Package draft pinned by `binding`, preserving any existing mechanical
/// summary without duplicating the line. No-op when the package has no open draft.
fn record_package_code_on_draft(
    document: &mut Document,
    binding: BindingRef,
    code: &str,
) -> Result<()> {
    let pkg_ref = document
        .drafts
        .get(binding.id)
        .filter(|d| d.pending() == Some(binding.revision))
        .and_then(|d| match &d.definition {
            Definition::Binding(b) => Some(b.package),
            _ => None,
        })
        .or_else(|| {
            document
                .project
                .library
                .binding(binding)
                .map(|b| b.definition.package)
        });
    let Some(pkg_ref) = pkg_ref else {
        return Ok(());
    };
    let Some((mut pkg_meta, pkg_def)) = document.drafts.get(pkg_ref.id).and_then(|d| {
        matches!(&d.definition, Definition::Package(_))
            .then(|| (d.meta.clone(), d.definition.clone()))
    }) else {
        return Ok(());
    };
    const PREFIX: &str = "Package code:";
    let already_recorded = pkg_meta.description.lines().any(|line| {
        let trimmed = line.trim();
        trimmed
            .get(..PREFIX.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(PREFIX))
            && trimmed[PREFIX.len()..].trim().eq_ignore_ascii_case(code)
    });
    if already_recorded {
        return Ok(());
    }
    let code_line = format!("{PREFIX} {code}");
    let updated = if pkg_meta.description.trim().is_empty() {
        code_line
    } else {
        format!("{}\n{code_line}", pkg_meta.description.trim_end())
    };
    if updated.len() <= library::MAX_NOTE {
        pkg_meta.description = updated;
        drafts::edit(
            Arc::make_mut(&mut document.drafts),
            vec![DraftEdit {
                id: pkg_ref.id,
                meta: pkg_meta,
                definition: pkg_def,
            }],
        )?;
    }
    Ok(())
}

/// `library.draft_part`: a new Part draft named "<manufacturer> <mpn>"
/// pinning `component`'s draft (its pending revision) or latest revision
/// and the binding that revision lists.
#[allow(clippy::too_many_arguments)]
fn draft_part_id(
    document: &mut Document,
    component: DefinitionId,
    manufacturer: &str,
    mpn: &str,
    binding: Option<DefinitionId>,
    description: Option<&str>,
    package_code: Option<&str>,
    datasheet: Option<&PartDatasheet>,
) -> Result<DefinitionId> {
    let (manufacturer, mpn) = (manufacturer.trim(), mpn.trim());
    if manufacturer.is_empty() || mpn.is_empty() {
        return Err(Error::Invalid(
            "library.draft_part: give the manufacturer and the complete part number, e.g. {\"manufacturer\": \"Texas Instruments\", \"mpn\": \"INA3221AIRGVR\"}".into(),
        ));
    }
    let library = &document.project.library;
    let (pinned, body) = match document.drafts.get(component) {
        Some(draft) => match (&draft.definition, draft.pending()) {
            (Definition::Component(body), Some(revision)) => {
                (ComponentRef::new(component, revision), body.clone())
            }
            _ => {
                return Err(Error::Invalid(format!(
                    "library.draft_part: draft {component} is not a component"
                )));
            }
        },
        None => {
            let latest = library
                .latest_components()
                .into_iter()
                .find(|c| c.id == component)
                .ok_or_else(|| {
                    Error::NotFound(format!(
                        "library.draft_part: no component {component} is drafted or published"
                    ))
                })?;
            (
                ComponentRef::new(latest.id, latest.revision),
                latest.definition.clone(),
            )
        }
    };
    let listed: Vec<String> = body
        .implementations
        .iter()
        .map(|b| b.id.to_string())
        .collect();
    let binding = match (binding, body.implementations.as_slice()) {
        (Some(wanted), all) => all.iter().find(|b| b.id == wanted).copied().ok_or_else(|| {
            Error::Invalid(format!(
                "library.draft_part: component {component} lists no binding {wanted}; it lists {}",
                listed.join(", ")
            ))
        })?,
        (None, [only]) => *only,
        (None, []) => {
            return Err(Error::Invalid(format!(
                "library.draft_part: component {component} lists no binding, so a Part has no package to pin; give it a binding first"
            )));
        }
        (None, _) => {
            return Err(Error::Invalid(format!(
                "library.draft_part: component {component} lists the bindings {}: name the Part's with binding",
                listed.join(", ")
            )));
        }
    };
    let find_draft = |matcher: &dyn Fn(&library::PartDefinition) -> bool| {
        document.drafts.items.iter().find_map(|draft| {
            if let Definition::Part(existing) = &draft.definition
                && matcher(existing)
            {
                Some((draft.id, draft.meta.clone(), (**existing).clone()))
            } else {
                None
            }
        })
    };
    let find_published = |matcher: &dyn Fn(&library::PartDefinition) -> bool| {
        document
            .project
            .library
            .latest_parts()
            .into_iter()
            .find(|p| matcher(&p.definition) && document.drafts.get(p.id).is_none())
            .map(|p| (p.id, p.revision, p.meta.clone(), p.definition.clone()))
    };
    let exact_part = |existing: &library::PartDefinition| {
        existing.component.id == component
            && existing
                .manufacturer
                .trim()
                .eq_ignore_ascii_case(manufacturer)
            && existing.mpn.trim().eq_ignore_ascii_case(mpn)
    };
    let compatible_part = |existing: &library::PartDefinition| {
        existing.component.id == component
            && manufacturers_compatible(&existing.manufacturer, manufacturer)
            && existing.mpn.trim().eq_ignore_ascii_case(mpn)
    };
    let (existing_draft, existing_published) = if let Some(draft) = find_draft(&exact_part) {
        (Some(draft), None)
    } else if let Some(published) = find_published(&exact_part) {
        (None, Some(published))
    } else if let Some(draft) = find_draft(&compatible_part) {
        (Some(draft), None)
    } else {
        (None, find_published(&compatible_part))
    };

    let (mut meta, mut part) = match (&existing_draft, &existing_published) {
        (Some((_, meta, existing)), _) | (_, Some((_, _, meta, existing))) => {
            let mut meta = meta.clone();
            meta.name = format!("{manufacturer} {mpn}");
            let mut part = existing.clone();
            part.manufacturer = manufacturer.to_owned();
            part.mpn = mpn.to_owned();
            part.component = pinned;
            part.binding = binding;
            (meta, part)
        }
        (None, None) => (
            DefinitionMeta {
                name: format!("{manufacturer} {mpn}"),
                description: String::new(),
                provenance: String::new(),
            },
            library::PartDefinition {
                manufacturer: manufacturer.to_owned(),
                mpn: mpn.to_owned(),
                component: pinned,
                binding,
                ..library::PartDefinition::default()
            },
        ),
    };
    if let Some(raw_desc) = description {
        let trimmed = raw_desc.trim();
        if !trimmed.is_empty() {
            if trimmed
                .chars()
                .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
            {
                return Err(Error::Invalid(
                    "library.draft_part: description must not contain control characters".into(),
                ));
            }
            meta.description = trimmed.to_owned();
        }
    }
    if let Some(raw_code) = package_code {
        let code = raw_code.trim();
        if !code.is_empty() {
            if code.len() > 128 || !crate::ids::printable(code) {
                return Err(Error::Invalid(
                    "library.draft_part: package_code must be printable and at most 128 bytes"
                        .into(),
                ));
            }
            record_package_code_on_draft(document, binding, code)?;
        }
    }
    if let Some(sheet) = datasheet {
        apply_datasheet(document, &mut part, body, sheet)?;
    }
    let definition = Definition::Part(Box::new(part));
    library::check_bounds(&meta, &definition)?;
    if let Some((id, _, _)) = existing_draft {
        let drafts = Arc::make_mut(&mut document.drafts);
        drafts::edit(
            drafts,
            vec![DraftEdit {
                id,
                meta,
                definition,
            }],
        )?;
        return Ok(id);
    }
    if let Some((id, base, _, _)) = existing_published {
        let drafts = Arc::make_mut(&mut document.drafts);
        drafts::create(
            drafts,
            &document.project.library,
            id,
            Some(base),
            meta,
            definition,
        )?;
        return Ok(id);
    }
    let project = Arc::make_mut(&mut document.project);
    let id = project.allocate_definition()?;
    let drafts = Arc::make_mut(&mut document.drafts);
    drafts::create(drafts, &project.library, id, None, meta, definition)?;
    Ok(id)
}

fn draft_closure(
    document: &mut Document,
    component: ComponentRef,
) -> Result<(Vec<DefinitionId>, Vec<DefinitionId>)> {
    let library = &document.project.library;
    let body = &library
        .component(component)
        .ok_or_else(|| {
            Error::NotFound(format!(
                "component {} r{} is not in the project library",
                component.id, component.revision
            ))
        })?
        .definition;
    let mut wanted = vec![component.erased()];
    if let Some(symbol) = body.representations.first() {
        wanted.push(symbol.erased());
    }
    if let Some(binding_ref) = body.implementations.first() {
        wanted.push(binding_ref.erased());
        if let Some(binding) = library.binding(*binding_ref) {
            wanted.push(binding.definition.package.erased());
            if let Some(footprint) = binding.definition.footprints.first() {
                wanted.push(footprint.erased());
            }
        }
    }
    let mut drafted = Vec::new();
    let mut kept = Vec::new();
    for revision in wanted.iter().copied() {
        if document.drafts.get(revision.id).is_some() {
            kept.push(revision.id);
            continue;
        }
        let (meta, mut definition) = document
            .project
            .library
            .definition(revision)
            .ok_or_else(|| Error::NotFound("that revision is not in the project library".into()))?;
        crate::library::pinout::restore_review(
            &document.project.library,
            revision,
            &mut definition,
        );
        drafts::create(
            Arc::make_mut(&mut document.drafts),
            &document.project.library,
            revision.id,
            Some(revision.revision),
            meta,
            definition,
        )?;
        drafted.push(revision.id);
    }
    pin_pending(document, &wanted);
    Ok((drafted, kept))
}

/// The working set's drafts naming each other's pending revisions: a
/// reference from one draft of `set` to the stored revision another was
/// drafted from now names that draft's pending revision, as the part
/// editor's own edits pin them. Without it a published closure would name
/// the revisions it was drafted from, not what it publishes together.
pub(super) fn pin_pending(document: &mut Document, set: &[DefinitionRef]) {
    let pending: Vec<(DefinitionId, Revision, Revision)> = set
        .iter()
        .filter_map(|r| {
            let draft = document.drafts.get(r.id)?;
            Some((r.id, draft.base?, draft.pending()?))
        })
        .collect();
    let next = |id: DefinitionId, revision: Revision| {
        pending
            .iter()
            .find(|(i, base, _)| *i == id && *base == revision)
            .map(|(_, _, p)| *p)
    };
    let ids: Vec<DefinitionId> = set.iter().map(|r| r.id).collect();
    let drafts = Arc::make_mut(&mut document.drafts);
    for draft in drafts.items.iter_mut().filter(|d| ids.contains(&d.id)) {
        match &mut draft.definition {
            Definition::Component(c) => {
                for r in &mut c.representations {
                    if let Some(p) = next(r.id, r.revision) {
                        *r = SymbolRef::new(r.id, p);
                    }
                }
                for r in &mut c.implementations {
                    if let Some(p) = next(r.id, r.revision) {
                        *r = BindingRef::new(r.id, p);
                    }
                }
            }
            Definition::Binding(b) => {
                if let Some(p) = next(b.package.id, b.package.revision) {
                    b.package = PackageRef::new(b.package.id, p);
                }
                for r in &mut b.footprints {
                    if let Some(p) = next(r.id, r.revision) {
                        *r = FootprintRef::new(r.id, p);
                    }
                }
            }
            Definition::Footprint(f) => {
                if let Some(p) = next(f.package.id, f.package.revision) {
                    f.package = PackageRef::new(f.package.id, p);
                }
            }
            _ => {}
        }
    }
}

/// `evaluator` is the host's footprint evaluator (`Engine::apply_with`);
/// footprint-source edits refuse without one.
pub(crate) fn apply_library(
    document: &mut Document,
    command: LibraryCommand,
    evaluator: Option<&dyn library::FootprintEvaluator>,
) -> Result<Outcome> {
    match command {
        LibraryCommand::NewDraft { meta, definition } => {
            library::check_bounds(&meta, &definition)?;
            let project = Arc::make_mut(&mut document.project);
            let id = project.allocate_definition()?;
            let drafts = Arc::make_mut(&mut document.drafts);
            drafts::create(drafts, &project.library, id, None, meta, definition)?;
            Ok(Outcome::DraftCreated { id })
        }
        LibraryCommand::DraftFrom { revision } => {
            let (meta, mut definition) =
                document
                    .project
                    .library
                    .definition(revision)
                    .ok_or_else(|| {
                        Error::NotFound("that revision is not in the project library".into())
                    })?;
            crate::library::pinout::restore_review(
                &document.project.library,
                revision,
                &mut definition,
            );
            let drafts = Arc::make_mut(&mut document.drafts);
            drafts::create(
                drafts,
                &document.project.library,
                revision.id,
                Some(revision.revision),
                meta,
                definition,
            )?;
            Ok(Outcome::DraftCreated { id: revision.id })
        }
        LibraryCommand::DraftClosure { component } => {
            let (ids, kept) = draft_closure(document, component)?;
            Ok(Outcome::DraftsCreated { ids, kept })
        }
        LibraryCommand::DraftPart {
            component,
            manufacturer,
            mpn,
            binding,
            description,
            package_code,
            datasheet,
        } => {
            let id = draft_part_id(
                document,
                component,
                &manufacturer,
                &mpn,
                binding,
                description.as_deref(),
                package_code.as_deref(),
                datasheet.as_deref(),
            )?;
            Ok(Outcome::DraftCreated { id })
        }
        LibraryCommand::EditCopy { bundle } => {
            let report = import_bundle(document, &bundle)?;
            let root = report.root;
            let component = match root.kind {
                DefinitionKind::Component => ComponentRef::new(root.id, root.revision),
                DefinitionKind::Part => document
                    .project
                    .library
                    .part(PartRef::new(root.id, root.revision))
                    .map(|part| part.definition.component)
                    .ok_or_else(|| Error::NotFound("the imported Part is missing".into()))?,
                _ => {
                    return Err(Error::Invalid(
                        "library.edit_copy: only a component or a Part opens as a copy".into(),
                    ));
                }
            };
            let (drafted, _) = draft_closure(document, component)?;
            Ok(Outcome::Copied {
                component,
                import: report,
                drafted,
            })
        }
        LibraryCommand::Edit { edits } => {
            let before =
                super::assets::named_by_drafts(&document.drafts, edits.iter().map(|e| e.id));
            drafts::edit(Arc::make_mut(&mut document.drafts), edits)?;
            super::assets::drop_unnamed(document, before);
            Ok(Outcome::None)
        }
        LibraryCommand::PackArtwork { edits, artwork } => {
            super::marking::pack_artwork(document, edits, artwork)
        }
        // The engine passes its generator runtime (`Engine::apply_inner`);
        // reached here, the host has none.
        LibraryCommand::Generate(request) => super::generated::generate(document, *request, None),
        LibraryCommand::PackageFromGenerator(request) => {
            super::generated::package_from_generator(document, *request, None)
        }
        LibraryCommand::ReplaceBody(request) => {
            super::body::replace_body(document, *request, None, evaluator)
        }
        LibraryCommand::Compact {} => {
            if document
                .project
                .container_state()
                .is_some_and(crate::model::ContainerState::is_multi_board)
            {
                return Err(Error::Invalid(
                    "library.compact refused on multi-board project: call through Engine::apply so sibling boards are decoded".into(),
                ));
            }
            compact_with_siblings(document, Vec::new())
        }
        LibraryCommand::DiscardDraft { id } => {
            let before = super::assets::named_by_drafts(&document.drafts, [id]);
            drafts::discard(Arc::make_mut(&mut document.drafts), id)?;
            super::assets::drop_unnamed(document, before);
            Ok(Outcome::None)
        }
        LibraryCommand::Publish {
            drafts: published,
            close,
        } => publish_drafts(document, evaluator, published, close),
        LibraryCommand::PublishWithParts {
            drafts: published,
            parts,
            close,
        } => {
            // The Parts join the set as transient drafts of their new
            // revisions and are dropped again once published: none stays
            // open.
            let mut ids = published;
            let mut staged = (*document.drafts).clone();
            for draft in republished_parts(&document.project.library, &staged, &ids, &parts)? {
                ids.push(draft.id);
                staged.items.push(draft);
            }
            *Arc::make_mut(&mut document.drafts) = staged;
            let outcome = publish_drafts(document, evaluator, ids, close)?;
            Arc::make_mut(&mut document.drafts)
                .items
                .retain(|d| !parts.contains(&d.id));
            Ok(outcome)
        }
        LibraryCommand::SetGrid { grid } => {
            let grid = Grid::from(grid);
            let drafts = Arc::make_mut(&mut document.drafts);
            drafts::set_grid(drafts, grid)?;
            let off_grid = drafts
                .items
                .iter()
                .filter_map(|d| match &d.definition {
                    Definition::Symbol(symbol) => Some((d.id, symbol)),
                    _ => None,
                })
                .flat_map(|(draft, symbol)| {
                    symbol
                        .units
                        .iter()
                        .flat_map(|u| u.pins.iter())
                        .filter(|p| !library::graphics::on_grid(p.position_mm(), grid.symbol_mm()))
                        .map(move |p| OffGridPin {
                            draft,
                            terminal: p.terminal,
                        })
                })
                .collect();
            Ok(Outcome::GridSet { off_grid })
        }
        LibraryCommand::SetSymbolConventions { conventions } => {
            Arc::make_mut(&mut document.drafts).symbols = conventions;
            Ok(Outcome::None)
        }
        LibraryCommand::RestyleSymbol {
            draft,
            kind,
            terminals,
        } => restyle_symbol(document, draft, kind, terminals),
        LibraryCommand::EditGraphics { draft, edits } => {
            let current = document
                .drafts
                .get(draft)
                .ok_or_else(|| Error::NotFound("That draft no longer exists".into()))?;
            let terminals = match &current.definition {
                Definition::Symbol(symbol) => library::graphics::owner_terminals(
                    &document.drafts,
                    &document.project.library,
                    symbol.component,
                ),
                _ => Default::default(),
            };
            let (definition, added) =
                library::graphics::apply(&current.definition, &terminals, &edits)?;
            let edit = DraftEdit {
                id: draft,
                meta: current.meta.clone(),
                definition,
            };
            drafts::edit(Arc::make_mut(&mut document.drafts), vec![edit])?;
            Ok(Outcome::GraphicsEdited { added })
        }
        LibraryCommand::FootprintFromPads(request) => {
            let draft = request.draft;
            let (current, footprint) = footprint_draft(document, draft)?;
            let package = package_of(document, footprint)?;
            let built =
                pad_table::build(footprint, package, &request, draft, &document.project.rules)?;
            let edit = DraftEdit {
                id: draft,
                meta: current.meta.clone(),
                definition: Definition::Footprint(built.footprint),
            };
            drafts::edit(Arc::make_mut(&mut document.drafts), vec![edit])?;
            // The courtyard was drawn around the body at this place, so it
            // is stored rather than derived again from that courtyard. A
            // published package stays where it is.
            let mut report = built.report;
            match (built.placement, landed_package(document, draft)) {
                (Some(placement), Some((id, meta, mut package))) => {
                    package.placement = placement;
                    store_package(document, id, meta, package)?;
                }
                _ => report.envelope_moved_to = None,
            }
            Ok(Outcome::FootprintFromPads { report })
        }
        LibraryCommand::EditFootprint { draft, edits } => {
            let (current, footprint) = footprint_draft(document, draft)?;
            let package = package_of(document, footprint)?;
            let (definition, report) =
                footprint_edit::edit(footprint, package, &edits, need(evaluator)?)?;
            let edit = DraftEdit {
                id: draft,
                meta: current.meta.clone(),
                definition: Definition::Footprint(definition),
            };
            drafts::edit(Arc::make_mut(&mut document.drafts), vec![edit])?;
            follow_envelope(document, draft)?;
            Ok(Outcome::FootprintEdited { report })
        }
        LibraryCommand::AssignTerminals {
            draft,
            rule,
            confirm,
        } => {
            let (current, footprint) = footprint_draft(document, draft)?;
            let package = package_of(document, footprint)?;
            let (definition, changes) =
                footprint_edit::assign_terminals(footprint, package, &rule)?;
            if confirm && !changes.is_empty() {
                let edit = DraftEdit {
                    id: draft,
                    meta: current.meta.clone(),
                    definition: Definition::Footprint(definition),
                };
                drafts::edit(Arc::make_mut(&mut document.drafts), vec![edit])?;
            }
            Ok(Outcome::TerminalsAssigned {
                changes,
                applied: confirm,
            })
        }
        LibraryCommand::Import { bundle } => {
            let report = import_bundle(document, &bundle)?;
            Ok(Outcome::Imported { report })
        }
        LibraryCommand::ImportStandardFields {} => {
            let report = import_bundle(document, &standard_fields::bundle()?)?;
            Ok(Outcome::Imported { report })
        }
        LibraryCommand::PlaceFrom {
            source,
            position,
            designator,
            other_revision,
        } => {
            let project = Arc::make_mut(&mut document.project);
            let (report, root) = match source {
                PlaceSource::Project { component } => (None, component.erased()),
                PlaceSource::Bundle { bundle } => {
                    library::bundle::validate_bundle(&bundle)?;
                    if other_revision == OtherRevision::Refuse {
                        import::check_other_revision(&project.library, &bundle)?;
                    }
                    let mut library = std::mem::take(&mut project.library);
                    let mut allocate = || project.allocate_definition();
                    let report = import::import(&mut library, &bundle, &mut allocate);
                    project.library = library;
                    let report = report?;
                    let root = report.root;
                    (Some(report), root)
                }
            };
            let (request, part) = place_request(&project.library, root, position, designator)?;
            let (instance, occurrence) = instances::place(project, request)?;
            if let Some(part) = part {
                instances::assign_part(project, &[instance], Some(part))?;
            }
            let designator = project
                .instance(instance)
                .map(|i| i.designator.clone())
                .unwrap_or_default();
            Ok(Outcome::PlacedFrom {
                import: report,
                instance,
                occurrence,
                designator,
            })
        }
        LibraryCommand::Promote {
            root,
            library,
            name,
            fresh,
        } => {
            let plan = import::export(&document.project.library, root, library, &name, &fresh)?;
            // Promoting what the library already holds records nothing and
            // takes no undo step.
            if !plan.origins.is_empty() {
                let project = Arc::make_mut(&mut document.project);
                project.library.origins.extend(plan.origins.iter().copied());
            }
            Ok(Outcome::Promoted {
                origins: plan.origins,
            })
        }
        LibraryCommand::Duplicate { component, name } => {
            let project = Arc::make_mut(&mut document.project);
            let drafts = Arc::make_mut(&mut document.drafts);
            let library = std::mem::take(&mut project.library);
            let mut allocate = || project.allocate_definition();
            let lineages = import::duplicate(&library, drafts, component, &name, &mut allocate);
            project.library = library;
            Ok(Outcome::Duplicated {
                lineages: lineages?,
            })
        }
        LibraryCommand::EditPackage { draft, edits } => {
            let (current, package) = package_draft(document, draft)?;
            // The pad-relative quick actions report why the footprint is
            // missing or ambiguous; other edits need none.
            let footprint = match landing_footprint(document, draft) {
                Ok(footprint) => Some(footprint),
                Err(error) if edits.iter().any(PackageEdit::needs_footprint) => {
                    return Err(error);
                }
                Err(_) => None,
            };
            let edited = package_fit::edit_package_in(package, footprint, &edits)?;
            let meta = current.meta.clone();
            store_package(document, draft, meta, edited)?;
            Ok(Outcome::None)
        }
        LibraryCommand::FitLeads {
            draft,
            pairs,
            rotation,
            confirm,
        } => {
            let (current, package) = package_draft(document, draft)?;
            let pairs = if pairs.is_empty() {
                package_fit::form_pairs(package, landing_footprint(document, draft)?)?
            } else {
                // Pads are checked against the one landing footprint when
                // there is one; host pairs may target several.
                let landing = landing_footprint(document, draft).ok();
                package_fit::check_pair_ids(package, landing, &pairs)?;
                pairs
            };
            let fit = package_fit::fit_leads(&package.placement, &pairs, rotation)?;
            if confirm {
                let mut edited = package.clone();
                edited.placement = fit.placement;
                let meta = current.meta.clone();
                store_package(document, draft, meta, edited)?;
            }
            Ok(Outcome::LeadsFitted {
                fit,
                applied: confirm,
            })
        }
        LibraryCommand::PinoutApply(request) => super::pinout::apply(document, *request),
        LibraryCommand::ImportModel(request) => {
            let assign = request.assign.clone();
            let outcome = super::model3d::import_model(document, *request)?;
            if let (Some(assign), Outcome::DraftCreated { id }) = (assign, &outcome) {
                // The new model used by the package draft through
                // `library.edit_package`'s own path: one undo step.
                let revision = document
                    .drafts
                    .get(*id)
                    .and_then(|d| d.pending())
                    .ok_or_else(|| Error::NotFound("The new model draft is missing".into()))?;
                let model = crate::ids::ModelRef::new(*id, revision);
                let edits = [PackageEdit::SetModel(match assign.part {
                    Some(part) => {
                        if !assign.lead_map.is_empty() {
                            return Err(Error::Invalid(
                                "part_file.values: a part file takes no lead map".into(),
                            ));
                        }
                        library::PackageModel::PartFile(Box::new(
                            library::package_model::PartFileModel {
                                model,
                                values: part.values,
                                derived: part.derived,
                            },
                        ))
                    }
                    None => library::PackageModel::Library(library::model3d::LibraryModel {
                        model,
                        lead_map: assign.lead_map,
                    }),
                })];
                let (current, package) = package_draft(document, assign.package)?;
                let footprint = landing_footprint(document, assign.package).ok();
                let edited = package_fit::edit_package_in(package, footprint, &edits)?;
                let meta = current.meta.clone();
                store_package(document, assign.package, meta, edited)?;
            }
            Ok(outcome)
        }
    }
}

/// Compact `document`'s library while preserving the transitive closure of
/// roots referenced by all decoded sibling boards in a multi-board container.
pub(crate) fn compact_with_siblings(
    document: &mut Document,
    sibling_boards: Vec<(String, crate::model::Project)>,
) -> Result<Outcome> {
    let mut extra_roots = Vec::new();
    let mut extra_assets = std::collections::BTreeSet::new();
    let empty_drafts = crate::library::Drafts::default();
    for (_, sibling) in &sibling_boards {
        crate::model::compact::collect_project_roots(
            sibling,
            &empty_drafts,
            &mut extra_roots,
            &mut extra_assets,
        );
    }

    let mut candidate = (*document.project).clone();
    let report = crate::model::compact::compact_with_extra_roots(
        &mut candidate,
        &document.drafts,
        extra_roots,
        extra_assets,
    );
    for (sibling_id, mut sibling) in sibling_boards {
        sibling.library = candidate.library.clone();
        sibling.next_definition_id = sibling.next_definition_id.max(candidate.next_definition_id);
        crate::validate::document(&sibling, &document.drafts).map_err(|e| {
            Error::Invalid(format!(
                "library.compact refused on multi-board project: sibling board '{sibling_id}' failed validation after compact: {e}"
            ))
        })?;
    }
    *Arc::make_mut(&mut document.project) = candidate;
    Ok(Outcome::LibraryCompacted { report })
}

#[cfg(test)]
mod manufacturer_tests {
    use super::manufacturers_compatible;

    #[test]
    fn manufacturers_compatible_matches_corporate_suffix_and_token_prefix_aliases() {
        assert!(manufacturers_compatible("Espressif Systems", "Espressif"));
        assert!(manufacturers_compatible(
            "Espressif Systems (Shanghai) Co., Ltd.",
            "Espressif"
        ));
        assert!(manufacturers_compatible("Diodes Incorporated", "Diodes"));
        assert!(manufacturers_compatible(
            "Diodes Inc.",
            "Diodes Incorporated"
        ));
        assert!(manufacturers_compatible("Winbond Electronics", "Winbond"));
        assert!(manufacturers_compatible(
            "Microchip Technology Inc.",
            "Microchip"
        ));
        assert!(manufacturers_compatible(
            "Texas Instruments",
            "Texas Instruments Incorporated"
        ));
        assert!(manufacturers_compatible("Raspberry Pi Ltd", "Raspberry Pi"));
        assert!(manufacturers_compatible("Systems Inc.", "Systems"));
    }

    #[test]
    fn manufacturers_compatible_keeps_distinct_vendors_separate() {
        assert!(!manufacturers_compatible("TI", "ST"));
        assert!(!manufacturers_compatible("NXP", "Onsemi"));
        assert!(!manufacturers_compatible(
            "Analog Devices",
            "Texas Instruments"
        ));
        assert!(!manufacturers_compatible("ST", "STMicroelectronics"));
        assert!(!manufacturers_compatible("Microchip", "STMicroelectronics"));
        assert!(!manufacturers_compatible("Espressif", ""));
        assert!(!manufacturers_compatible("---", "Espressif"));
    }
}

#[cfg(test)]
mod compact_tests {
    use crate::commands::{LibraryCommand, Outcome};
    use crate::diagnostics::{Error, Result};
    use crate::fields::QuantityKind;
    use crate::library::{Definition, DefinitionMeta};
    use crate::model::{BoardManifestEntry, ContainerState, ProjectKind};
    use crate::quantity::{UnitOfMeasure, UnitSet};
    use crate::{Engine, Operation};
    use std::collections::BTreeMap;

    fn add_unused_quantity_kind(
        engine: &mut Engine,
        name: &str,
    ) -> Result<crate::ids::DefinitionId> {
        let draft_ids: Vec<_> = engine.drafts().items.iter().map(|d| d.id).collect();
        for id in draft_ids {
            engine.apply(
                engine.revision(),
                Operation::Library(LibraryCommand::DiscardDraft { id }),
            )?;
        }
        let unused_qk = match engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: name.into(),
                    ..Default::default()
                },
                definition: Definition::QuantityKind(QuantityKind {
                    units: UnitSet {
                        dimension: [0, 0, -1, 0, 0, 0, 0],
                        units: vec![UnitOfMeasure {
                            symbol: "Hz".into(),
                            aliases: Vec::new(),
                            scale: 1.0,
                            offset: None,
                            si_prefixes: true,
                        }],
                    },
                    default_unit: "Hz".into(),
                }),
            }),
        )? {
            Outcome::DraftCreated { id } => id,
            other => return Err(Error::Invalid(format!("expected DraftCreated: {other:?}"))),
        };
        engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::Publish {
                drafts: vec![unused_qk],
                close: true,
            }),
        )?;
        Ok(unused_qk)
    }

    #[test]
    fn library_compact_refuses_multi_board_container_and_preserves_sibling_parts() -> Result<()> {
        let mut engine = Engine::demo()?;
        let sibling_only = add_unused_quantity_kind(&mut engine, "SiblingBoardKind")?;
        engine.set_container_state(Some(ContainerState {
            active_board_id: "main".into(),
            active_board_path: "boards/main".into(),
            kind: ProjectKind::Project,
            min_reader_version: 2,
            required_features: Vec::new(),
            boards: vec![
                BoardManifestEntry {
                    id: "main".into(),
                    name: "Main".into(),
                    path: "boards/main".into(),
                },
                BoardManifestEntry {
                    id: "sensor".into(),
                    name: "Sensor".into(),
                    path: "boards/sensor".into(),
                },
            ],
            assemblies: Vec::new(),
            mechanical: Vec::new(),
            extensions: BTreeMap::new(),
            preserved_entries: BTreeMap::new(),
        }));
        let rev_before = engine.revision();
        let err = engine
            .apply(
                engine.revision(),
                Operation::Library(LibraryCommand::Compact {}),
            )
            .err()
            .ok_or_else(|| Error::Invalid("expected compact to fail on multi-board".into()))?;
        assert!(
            matches!(err, Error::Invalid(ref msg) if msg.contains("multi-board")),
            "expected Invalid multi-board error, got {err:?}"
        );
        assert_eq!(engine.revision(), rev_before);
        assert!(
            engine
                .project()
                .library
                .quantity_kinds
                .iter()
                .any(|q| q.id == sibling_only),
            "sibling-board library definition must remain intact"
        );
        Ok(())
    }

    #[test]
    fn library_compact_still_prunes_unreferenced_definitions_on_single_board() -> Result<()> {
        let mut engine = Engine::demo()?;
        let unused_qk = add_unused_quantity_kind(&mut engine, "SingleBoardUnused")?;
        let report = match engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::Compact {}),
        )? {
            Outcome::LibraryCompacted { report } => report,
            other => {
                return Err(Error::Invalid(format!(
                    "expected LibraryCompacted: {other:?}"
                )));
            }
        };
        assert_eq!(report.removed_revisions, 1);
        assert!(
            !engine
                .project()
                .library
                .quantity_kinds
                .iter()
                .any(|q| q.id == unused_qk)
        );
        Ok(())
    }

    #[test]
    fn library_compact_multiboard_prunes_unused_and_preserves_sibling_only_definitions()
    -> Result<()> {
        use crate::NewBoard;
        use crate::format::{
            EditorFile, FILE_VERSION, LoadMode, MultiBoardFile, decode_multi_board_tree,
            encode_tree,
        };
        use crate::model::Project;
        use std::collections::BTreeSet;

        // Board B (`sensor`) holds demo instances; also publish one truly unused definition.
        let mut sensor_engine = Engine::demo()?;
        let unused_qk = add_unused_quantity_kind(&mut sensor_engine, "TrulyUnusedKind")?;
        let sensor_file = sensor_engine.to_file();
        let sensor_components: BTreeSet<_> = sensor_file
            .project
            .instances
            .iter()
            .map(|inst| inst.component)
            .collect();
        assert!(!sensor_components.is_empty());

        // Board A (`main`) has ZERO instances, sharing the exact same library & drafts.
        let mut main_project = Project::new(&NewBoard::fixture());
        main_project.name = sensor_file.project.name.clone();
        main_project.material_table = sensor_file.project.material_table;
        main_project.library = sensor_file.project.library.clone();
        main_project.next_definition_id = sensor_file.project.next_definition_id;
        let main_file = EditorFile {
            version: FILE_VERSION,
            project: main_project,
            drafts: sensor_file.drafts.clone(),
        };

        let mut boards = BTreeMap::new();
        boards.insert("main".to_owned(), main_file);
        boards.insert("sensor".to_owned(), sensor_file.clone());
        let multi = MultiBoardFile {
            version: FILE_VERSION,
            kind: ProjectKind::Project,
            name: sensor_file.project.name.clone(),
            project_id: sensor_file.project.production.project_id.clone(),
            min_reader_version: FILE_VERSION,
            required_features: Vec::new(),
            material_table: sensor_file.project.material_table,
            next_definition_id: sensor_file.project.next_definition_id,
            library: sensor_file.project.library.clone(),
            drafts: sensor_file.drafts.clone(),
            board_entries: vec![
                BoardManifestEntry {
                    id: "main".into(),
                    name: "Main".into(),
                    path: "boards/main".into(),
                },
                BoardManifestEntry {
                    id: "sensor".into(),
                    name: "Sensor".into(),
                    path: "boards/sensor".into(),
                },
            ],
            boards,
            assemblies: Vec::new(),
            mechanical: Vec::new(),
            extensions: BTreeMap::new(),
            extra_entries: BTreeMap::new(),
        };

        // Open board `main` with `sensor` carried in `container.preserved_entries`.
        let extracted_main = multi.extract_board("main")?;
        let mut main_engine = Engine::from_file(extracted_main)?;
        assert!(main_engine.project().instances.is_empty());

        let report = match main_engine.apply(
            main_engine.revision(),
            Operation::Library(LibraryCommand::Compact {}),
        )? {
            Outcome::LibraryCompacted { report } => report,
            other => {
                return Err(Error::Invalid(format!(
                    "expected LibraryCompacted: {other:?}"
                )));
            }
        };

        // Truly unused definition was pruned; every sensor-only component survived!
        assert_eq!(report.removed_revisions, 1);
        assert!(
            !main_engine
                .project()
                .library
                .quantity_kinds
                .iter()
                .any(|q| q.id == unused_qk),
            "truly unused definition must be pruned"
        );
        for comp in &sensor_components {
            assert!(
                main_engine.project().library.component(*comp).is_some(),
                "component {comp:?} used only by sibling board 'sensor' must survive compact"
            );
        }

        // Re-encoding `main` and reopening the entire multi-board container validates cleanly!
        let tree = encode_tree(&main_engine.to_file())?;
        let reloaded = decode_multi_board_tree(&tree, LoadMode::Full)?;
        assert_eq!(reloaded.boards.len(), 2);
        reloaded.validate()?;
        Ok(())
    }
}
