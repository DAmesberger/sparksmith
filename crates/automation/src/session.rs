//! The automation request contract. Each request is a document query, a
//! document mutation through [`Engine::apply`], or an external file effect.
//! File effects never enter undo history.
use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sparksmith_core::{
    Class, DefinitionId, Engine, LibraryCommand, Operation, Project, Query, QueryResult,
    catalog::EntryKey,
    erc,
    fabrication::{FabricationCommand, ProfileChoice},
    format::EditorFile,
    geometry::Point,
    ids::{DefinitionRef, LibraryId, Revision, SourceLineageId},
    layout::{
        self, LayoutCommand,
        fab_stackup::{self, PickOptions, StackupFilter},
    },
    library::{
        graphics::{GraphicTarget, SILK_STROKE_MM, SYMBOL_STROKE_MM},
        import::{OtherRevision, PlaceSource},
    },
    permission::FilePath,
    updates,
};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApplyParams {
    /// The revision the operation was prepared against.
    pub expected_revision: u64,
    pub operation: Operation,
}

/// Document operations applied in order as one undo step.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApplyAllParams {
    /// The revision the operations were prepared against.
    pub expected_revision: u64,
    /// One to [`sparksmith_core::MAX_BATCH`] operations; each sees the
    /// document the ones before it made.
    pub operations: Vec<Operation>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NoParams {}

/// A document change that names nothing but the revision it expects
/// (`project.undo`, `project.redo`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RevisionParams {
    /// The revision of the last reply; refused as stale when the document
    /// has moved since.
    pub expected_revision: u64,
}

/// Start a new project (`project.new`) with its board's fab profile.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NewParams {
    /// The revision of the last reply; refused as stale when the document
    /// has moved since.
    pub expected_revision: u64,
    /// The board's fab profile: a library or shipped id, or a whole
    /// profile file's `profile`. Omitted: the Settings default, else the
    /// shipped default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<sparksmith_core::fabrication::ProfileChoice>,
}

/// Open a project file in place of the current document.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenParams {
    /// The revision of the document being replaced; refused as stale when
    /// it has moved since.
    pub expected_revision: u64,
    pub path: FilePath,
}

/// What `project.inspect` returns.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InspectParams {
    /// A JSON pointer (RFC 6901) into the snapshot that `verbose: true`
    /// returns; just what it names is returned. Its top-level keys are
    /// `revision`, `project`, `drafts`, `can_undo`, `can_redo`, `erc` and
    /// `board_checks`. A list is indexed by position from 0, not by id:
    /// `/drafts` lists each draft as `{draft, check}` in order, so
    /// `/drafts/0/draft` is the first draft (its `id` is the draft id),
    /// `/drafts/0/draft/definition/body/pads/0` a footprint draft's first
    /// pad and `/drafts/0/check` its publish findings. Others:
    /// `/project/vias`, `/project/nets`, `/project/library`. A pointer
    /// that names nothing is refused with the keys or indices valid where
    /// it stopped matching.
    #[serde(default)]
    pub at: Option<String>,
}

/// How much of a named catalog contract to return.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SchemaDetail {
    #[default]
    Input,
    Full,
    Line,
}

/// Which schema `project.schema` returns.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SchemaParams {
    /// An operation command (`layout.add_via`), a query (`library.search`)
    /// or a command or tool name. Without it, the index of all of them.
    #[serde(default)]
    pub name: Option<String>,
    /// A `more_defs` or `reply.more_defs` key with its prefix.
    #[serde(default)]
    pub def: Option<String>,
    #[serde(default)]
    pub detail: SchemaDetail,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PathParams {
    pub path: FilePath,
}

/// Where `project.export_native` writes and how much of the board.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExportNativeParams {
    /// A new file, its extension the format's (`.solidcraft`, `.step`, `.glb`).
    pub path: FilePath,
    /// `solidcraft` (default: the native, parametric design), `step` (a
    /// STEP assembly for other CAD tools) or `glb` (meshes for viewers).
    /// Each is the same exact model, checked against the board plan.
    #[serde(default)]
    pub format: sparksmith_solidcraft::export::Format,
    /// `mechanical` (default: laminate, pads, parts) or `full` (all copper
    /// too); the interface tier goes through `interface.publish`.
    #[serde(default)]
    pub tier: sparksmith_core::model::interface::Tier,
    /// Write even if bodies do not fit the plan.
    #[serde(default)]
    pub write_anyway: bool,
}

/// Where `schematic.export_pdf` writes and which sheets it prints.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SchematicPdfParams {
    pub path: FilePath,
    /// Sheets to print, in page order; every sheet when empty.
    #[serde(default)]
    pub sheets: Vec<sparksmith_core::SheetId>,
    /// Replace a write-protected file, when the person said so (they are asked).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replace_write_protected: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SaveParams {
    /// Destination `.sparksmith` file; defaults to the path last opened or saved.
    #[serde(default)]
    pub path: Option<FilePath>,
    /// Replace a write-protected file, when the person said so (they are asked).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replace_write_protected: bool,
}

/// Import an SVG file's drawing into a symbol or footprint draft.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImportSvgParams {
    /// The revision the import was prepared against.
    pub expected_revision: u64,
    /// A symbol or footprint draft.
    pub draft: DefinitionId,
    /// A symbol unit, or a footprint's silkscreen or assembly layer and side.
    pub target: GraphicTarget,
    /// The `.svg` file (at most 1 MiB).
    pub path: FilePath,
    /// Where the artwork's bounding-box centre goes, in millimetres.
    #[serde(default)]
    pub at: Point,
    /// Multiplies the size the SVG declares (its width and height over the
    /// viewBox; 96 user units per inch without units), 0.001–1000.
    #[serde(default = "unit_scale")]
    pub scale: f64,
    /// Chord tolerance for flattened Béziers and ellipses, 0.001–1 mm.
    #[serde(default = "default_tolerance")]
    pub tolerance_mm: f64,
}

fn unit_scale() -> f64 {
    1.0
}
fn default_tolerance() -> f64 {
    sparksmith_solidcraft::svg::DEFAULT_TOLERANCE_MM
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceAddParams {
    /// A library folder holding `sparksmith-library.json`.
    pub path: FilePath,
    /// Whether `library.publish_to_folder` may write to it.
    #[serde(default)]
    pub writable: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceCreateParams {
    /// A new or empty folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "FilePath")]
    pub path: Option<FilePath>,
    /// Instead of `path`: make the person's own library, My library, where
    /// the host keeps it.
    #[serde(default)]
    pub personal: bool,
    /// Its display name.
    pub name: String,
    /// Drawn at random when omitted.
    #[serde(default)]
    pub library: Option<LibraryId>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourcePersonalParams {
    /// Its display name.
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceEnableParams {
    pub path: FilePath,
    pub enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FavouriteParams {
    pub key: EntryKey,
    pub favourite: bool,
}

/// One revision of a folder lineage (`source_lineage` of a search entry).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BundleParams {
    pub library: LibraryId,
    pub lineage: SourceLineageId,
    /// Defaults to the newest revision the folder holds.
    #[serde(default)]
    pub revision: Option<Revision>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImportFromParams {
    pub expected_revision: u64,
    pub library: LibraryId,
    pub lineage: SourceLineageId,
    #[serde(default)]
    pub revision: Option<Revision>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlaceFromParams {
    pub expected_revision: u64,
    pub library: LibraryId,
    /// A component lineage of the folder.
    pub lineage: SourceLineageId,
    #[serde(default)]
    pub revision: Option<Revision>,
    #[serde(with = "sparksmith_core::units::point_mm")]
    #[schemars(with = "[sparksmith_core::units::Length; 2]")]
    pub position: sparksmith_core::units::PointNm,
    #[serde(default)]
    pub designator: Option<String>,
    #[serde(default)]
    pub other_revision: OtherRevision,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PublishParams {
    pub expected_revision: u64,
    /// The published project revision to promote, with its closure.
    pub root: DefinitionRef,
    /// A writable library source.
    pub library: LibraryId,
    /// Lineage ids for lineages new to the library, consumed in closure
    /// order (fewer than it needs refuses, unused ones are ignored); drawn
    /// at random when omitted. A recorded session passes the ones it
    /// recorded, so its replay reproduces the folder and the origins.
    #[serde(default)]
    pub fresh: Option<Vec<SourceLineageId>>,
}

/// Import one exact revision and its closure from another project file.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImportFromProjectParams {
    pub expected_revision: u64,
    /// The `.sparksmith` file to read. It is not changed.
    pub path: FilePath,
    /// A published revision in that file.
    pub root: DefinitionRef,
}

/// Instantiate a saved datasheet reference-layout block project into the open project.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InstantiateBlockFromLibraryParams {
    pub expected_revision: u64,
    /// Path to a `.sparksmith` reference-block project file (or a name under shipped `blocks/`).
    pub path: FilePath,
    /// Optional block name (or numeric ID) inside the source file when it holds several blocks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<String>,
    /// Target schematic sheet (defaults to the project's first sheet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet: Option<sparksmith_core::SheetId>,
    /// Schematic offset in integer nanometres.
    #[serde(default)]
    pub offset_nm: sparksmith_core::units::PointNm,
    /// Optional PCB board outline offset in integer nanometres.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_offset_nm: Option<sparksmith_core::units::PointNm>,
    /// Optional override for the created block name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Write the production files of the open project.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FabricationParams {
    /// A new or empty folder, or with `zip` a new `.zip` file.
    pub output: FilePath,
    #[serde(default)]
    pub zip: bool,
    /// The fabrication fab profile to check against, by its id in the
    /// user's profile library or a built-in's. The project's own rules
    /// when omitted.
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub options: sparksmith_core::fabrication::FabricationOptions,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PreviewParams {
    pub change: updates::Change,
}

/// One request. `command` names it; `params` holds its typed parameters.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "command", content = "params", deny_unknown_fields)]
pub enum Request {
    /// Apply one document operation at an expected revision.
    #[serde(rename = "project.apply")]
    Apply(ApplyParams),
    /// Apply document operations in order at an expected revision as one
    /// undo step; any failure changes nothing.
    #[serde(rename = "project.apply_all")]
    ApplyAll(ApplyAllParams),
    /// Return the document, drafts with their findings and design checks.
    #[serde(rename = "project.inspect")]
    Inspect(InspectParams),
    /// The exact schema of one operation, query or command, or the index.
    #[serde(rename = "project.schema")]
    Schema(SchemaParams),
    /// Answer one read-only core query (`component.inspect`,
    /// `component.check`, `component.check_drafts`, `library.search`,
    /// `library.facets`, `library.inspect`, `project.bom`,
    /// `library.resolve_groups`, `project.issues`), passed unchanged to
    /// `Engine::query`.
    #[serde(rename = "project.query")]
    Query(Query),
    /// Undo the latest step at an expected revision.
    #[serde(rename = "project.undo")]
    Undo(RevisionParams),
    /// Redo the latest undone step at an expected revision.
    #[serde(rename = "project.redo")]
    Redo(RevisionParams),
    /// Start a new, empty project. History is cleared.
    #[serde(rename = "project.new")]
    New(NewParams),
    /// Open a `.sparksmith` file; a failure leaves the session unchanged.
    #[serde(rename = "project.open")]
    Open(OpenParams),
    /// Atomically write the document to a `.sparksmith` file.
    #[serde(rename = "project.save")]
    Save(SaveParams),
    /// Preview a revision-bound update without changing the document.
    #[serde(rename = "project.preview_update")]
    PreviewUpdate(PreviewParams),
    /// Apply a previewed update at its revision.
    #[serde(rename = "project.apply_update")]
    ApplyUpdate(updates::ApplyUpdate),
    /// Preview replacing placed parts' component by another lineage's.
    #[serde(rename = "project.preview_replace")]
    PreviewReplace(replace::PreviewReplaceParams),
    /// Replace placed parts' component by another lineage's, terminals
    /// mapped explicitly.
    #[serde(rename = "project.replace_component")]
    ReplaceComponent(replace::ReplaceComponentParams),
    /// Write the board as a native, parametric `.solidcraft` model, its
    /// bodies checked against the board plan. Refuses existing files.
    #[serde(rename = "project.export_native")]
    ExportNative(ExportNativeParams),
    /// Check the design and write its production files (Gerber X2,
    /// Excellon, job file, pick-and-place, BOM, PDF drawings).
    #[serde(rename = "project.export_fabrication")]
    ExportFabrication(FabricationParams),
    /// Check the design and write a multi-variant production archive:
    /// shared bare-board fabrication files once under `fab/`, plus one
    /// assembly subfolder per variant under `variants/<slug>/` and a
    /// root `manifest.json`.
    #[serde(rename = "project.export_variants_archive")]
    ExportVariantsArchive(FabricationParams),
    /// List the configured library sources with their state.
    #[serde(rename = "library.sources")]
    Sources(NoParams),
    /// Add a library folder as a source (per-user settings).
    #[serde(rename = "library.source.add")]
    SourceAdd(SourceAddParams),
    /// Create an empty library folder and add it as a writable source.
    #[serde(rename = "library.source.create")]
    SourceCreate(SourceCreateParams),
    /// Make the person's own library, My library, where the host keeps it
    /// (`personal` in `library.sources`), or add it back if it is there.
    #[serde(rename = "library.source.personal")]
    SourcePersonal(SourcePersonalParams),
    /// Remove a source from the settings; the folder is untouched.
    #[serde(rename = "library.source.remove")]
    SourceRemove(PathParams),
    /// Turn a source on or off.
    #[serde(rename = "library.source.enable")]
    SourceEnable(SourceEnableParams),
    /// The online library and who is signed in to it (downloading part
    /// data needs a free account; searching does not).
    #[serde(rename = "library.account")]
    Account(NoParams),
    /// Sign out of the online library: the registry revokes the token
    /// (best effort when offline) and this computer forgets it.
    #[serde(rename = "library.sign_out")]
    SignOut(NoParams),
    /// Re-read every source's manifest and catalog.
    #[serde(rename = "library.rescan")]
    Rescan(NoParams),
    /// Mark or unmark a favourite (per-user settings).
    #[serde(rename = "library.favourite")]
    Favourite(FavouriteParams),
    /// Read one folder revision and its closure as a bundle.
    #[serde(rename = "library.bundle")]
    Bundle(BundleParams),
    /// Read a folder bundle and apply `library.import` with it.
    #[serde(rename = "library.import_from_folder")]
    ImportFrom(ImportFromParams),
    /// Read a folder bundle and apply `library.place_from` with it.
    #[serde(rename = "library.place_from_folder")]
    PlaceFrom(PlaceFromParams),
    /// Promote a project revision to a writable folder: preview, write the
    /// bundle, then record the origins with `library.promote`.
    #[serde(rename = "library.publish_to_folder")]
    Publish(PublishParams),
    /// Publish a project revision and its closure to the online library:
    /// check it, build the bundle and its manifest, sign and upload it,
    /// then record the origins with `library.promote`.
    #[serde(rename = "library.publish_to_registry")]
    PublishToRegistry(online_publish::RegistryPublishParams),
    /// The account's own parts in the online library.
    #[serde(rename = "library.my_parts")]
    MyParts(NoParams),
    /// Make one of the account's private parts public.
    #[serde(rename = "library.set_part_visibility")]
    SetPartVisibility(online_parts::PartVisibilityParams),
    /// Withdraw one of the account's parts.
    #[serde(rename = "library.withdraw_part")]
    WithdrawPart(online_parts::WithdrawPartParams),
    /// Read another project file and apply `library.import` with one exact
    /// revision and its closure: one undo step.
    #[serde(rename = "library.import_from_project")]
    ImportFromProject(ImportFromProjectParams),
    /// Instantiate a saved datasheet reference-layout block project (member
    /// definitions, de-duplicated instances, internal schematic wiring,
    /// `SheetBlockRegion`, PCB `outline`, and `BlockBlueprint`) in one undo step.
    #[serde(rename = "block.instantiate_from_library")]
    InstantiateBlockFromLibrary(InstantiateBlockFromLibraryParams),
    /// Read an SVG file and add its drawing to a draft through
    /// `library.edit_graphics`: one atomic undo step.
    #[serde(rename = "library.import_svg")]
    ImportSvg(ImportSvgParams),
    /// A2: inspect a folder item without importing it.
    #[serde(rename = "library.open_preview")]
    OpenPreview(BundleParams),
    /// C3: the typed pinout document schema.
    #[serde(rename = "library.pinout_schema")]
    PinoutSchema(NoParams),
    /// Check a datasheet review report against the drafts.
    #[serde(rename = "library.review_check")]
    ReviewCheck(crate::review::ReviewCheckParams),
    /// The review report of a plugin run, built from its ledger.
    #[serde(rename = "assist.review_report")]
    ReviewReport(crate::review::ReviewReportParams),
    /// C4: the emitted firmware pin-configuration text.
    #[serde(rename = "firmware.export_preview")]
    FirmwarePreview(firmware::FirmwareParams),
    /// C4: write the emitted text to a new file.
    #[serde(rename = "firmware.export")]
    FirmwareExport(firmware::FirmwareParams),
    /// D2: inspect a STEP, GLB or .solidcraft model file.
    #[serde(rename = "library.inspect_model_file")]
    InspectModelFile(models::ModelFileParams),
    /// Set a component draft's marking with SVG artwork as text.
    #[serde(rename = "library.set_marking")]
    SetMarking(marking::SetMarkingParams),
    /// Print the schematic as a vector PDF.
    #[serde(rename = "schematic.export_pdf")]
    SchematicPdf(SchematicPdfParams),
    /// Where a package can be marked: model area, box faces, anchors.
    #[serde(rename = "library.marking_surfaces")]
    MarkingSurfaces(marking::MarkingSurfacesParams),
    /// Lean parts: evaluate and check a Solidcraft part file at values.
    #[serde(rename = "library.check_part_file")]
    CheckPartFile(part_files::CheckPartFileParams),
    /// Lean parts: a package draft uses a part file at values.
    #[serde(rename = "library.use_part_file")]
    UsePartFile(part_files::UsePartFileParams),
    /// Native CAD authoring: build, check, and attach a SolidCraft part file.
    #[serde(rename = "library.author_part_file")]
    AuthorPartFile(part_files::AuthorPartFileParams),
    /// Lean parts: new values for a package draft's part file.
    #[serde(rename = "library.set_part_values")]
    SetPartValues(part_files::SetPartValuesParams),
    /// Mechanical parts: the part files a project can place.
    #[serde(rename = "library.part_files")]
    PartFiles(NoParams),
    /// GP1: shipped and embedded generator modules and generated parts.
    #[serde(rename = "library.generators")]
    Generators(generators::GeneratorsParams),
    /// GP1: make a part with a generator module (`library.generate`).
    #[serde(rename = "library.generate_part")]
    GeneratePart(generators::GeneratePartParams),
    /// Atomically create a custom linked component, symbol, package, footprint
    /// and binding directly from datasheet geometry (including custom stepped
    /// polygon pads) without requiring a shipped generator family.
    #[serde(rename = "library.create_custom_package")]
    CreateCustomPackage(Box<custom_package::CreateCustomPackageParams>),
    /// A placed part's package and pads, and the body a generator would
    /// give it fitted to them; changes nothing.
    #[serde(rename = "library.body_fit")]
    BodyFit(body::BodyFitParams),
    /// Give a placed part a generator's 3D body, its footprint kept
    /// (`library.replace_body`).
    #[serde(rename = "library.make_body")]
    MakeBody(body::MakeBodyParams),
    /// Mechanical parts: place a part file directly on the board.
    #[serde(rename = "layout.place_part_file")]
    PlacePartFile(Box<mechanical_parts::PlacePartFileParams>),
    /// Mechanical parts: new values (or flags) for a placed part.
    #[serde(rename = "layout.set_part_file_values")]
    SetPartFileValues(mechanical_parts::SetPartFileValuesParams),
    /// Board interface: what publishing it would change, per datum.
    #[serde(rename = "interface.publish_preview")]
    InterfacePreview(sparksmith_core::interface::PublishPreviewParams),
    /// Board interface: write the design an assembly links and its
    /// sidecar, then record the publish.
    #[serde(rename = "interface.publish")]
    InterfacePublish(sparksmith_core::interface::PublishParams),
    /// Assembly link: follow a linked design face or parameter.
    #[serde(rename = "assembly.follow")]
    AssemblyFollow(sparksmith_core::interface::assembly_link::FollowParams),
    /// Assembly link: what an update or relink would change.
    #[serde(rename = "assembly.preview")]
    AssemblyPreview(sparksmith_core::interface::assembly_link::PreviewParams),
    /// Assembly link: link, update or relink, as previewed.
    #[serde(rename = "assembly.update")]
    AssemblyUpdate(sparksmith_core::interface::assembly_link::UpdateParams),
    /// Multi-board assembly: list all placed mating ports and compatible port pairs.
    #[serde(rename = "assembly.ports")]
    AssemblyPorts(assembly_multi::AssemblyPortsParams),
    /// Multi-board assembly: solve mates, build cross-board net graph, and run 3D collision & ERC checks.
    #[serde(rename = "assembly.check")]
    AssemblyCheck(assembly_multi::AssemblyCheckParams),
    /// Multi-board assembly: add or update a PortRef-anchored mechanical mate and verify DOF.
    #[serde(rename = "assembly.mate")]
    AssemblyMate(assembly_multi::AssemblyMateParams),
    /// Multi-board assembly: add or update a DirectMate, FlexInterconnect, or CableHarness connection.
    #[serde(rename = "assembly.connect")]
    AssemblyConnect(assembly_multi::AssemblyConnectParams),
    /// Multi-board assembly: create or update an explicit cross-board NetBridge.
    #[serde(rename = "assembly.bridge_net")]
    AssemblyBridgeNet(assembly_multi::AssemblyBridgeNetParams),
    /// Read a KiCad project the host attached, once, into tables and a handle.
    #[serde(rename = "kicad.read")]
    KicadRead(kicad::ReadParams),
    /// The shipped presets that make a package, each with why it fits or not.
    #[serde(rename = "library.match_generators")]
    MatchGenerators(kicad::MatchParams),
    /// A footprint's lands against the numbers its land pattern states.
    #[serde(rename = "library.compare_lands")]
    CompareLands(verify::CompareLandsParams),
    /// Whether a value is printed on the page of an attached document it
    /// is cited to.
    #[serde(rename = "library.value_on_page")]
    ValueOnPage(verify::ValueOnPageParams),
    /// A pinout's rows against a package's terminals, by number.
    #[serde(rename = "library.compare_pins")]
    ComparePins(verify::ComparePinsParams),
    /// Each pin rule's own verdict on a made selection.
    #[serde(rename = "library.explain_rules")]
    ExplainRules(rules_check::ExplainRulesParams),
    /// What each pin rule blocks over every function and pair.
    #[serde(rename = "library.rule_sweep")]
    RuleSweep(rules_check::RuleSweepParams),
    /// A footprint's copper against a read KiCad part's.
    #[serde(rename = "kicad.compare_copper")]
    KicadCompare(kicad::CompareParams),
    /// Build the project a KiCad read holds, with the parts chosen.
    #[serde(rename = "kicad.build")]
    KicadBuild(kicad::BuildParams),
    /// The text of pages of a document the host attached.
    #[serde(rename = "assist.document_text")]
    DocumentText(assist::DocumentTextParams),
    /// One page of a document the host attached, rendered as an image.
    #[serde(rename = "assist.document_page")]
    DocumentPage(assist::DocumentPageParams),
    /// List files and subdirectories inside granted attached folders.
    #[serde(rename = "assist.folder_list")]
    FolderList(folder_tools::FolderListParams),
    /// Search text files inside granted attached folders.
    #[serde(rename = "assist.folder_search")]
    FolderSearch(folder_tools::FolderSearchParams),
    /// Read a bounded UTF-8 text slice of a file inside a granted attached folder.
    #[serde(rename = "assist.file_read")]
    FileRead(folder_tools::FileReadParams),
    /// Build a working pinout document in chunks behind a handle.
    #[serde(rename = "assist.pinout_edit")]
    PinoutEdit(Box<assist::PinoutEditParams>),
    /// Read a run of a working pinout document's rows.
    #[serde(rename = "assist.pinout_rows")]
    PinoutRows(assist::PinoutRowsParams),
    /// Preview a working pinout document's import (`library.pinout_preview`).
    #[serde(rename = "assist.pinout_preview")]
    WorkingPreview(assist::WorkingPreviewParams),
    /// Import exactly the working pinout document last previewed.
    #[serde(rename = "assist.pinout_apply")]
    WorkingApply(assist::WorkingApplyParams),
    /// Search the shipped offline help by words or kind.
    #[serde(rename = "help.search")]
    HelpSearch(help::SearchParams),
    /// Read a typed help entry, optionally in bounded excerpts.
    #[serde(rename = "help.topic")]
    HelpTopic(help::TopicParams),
    /// The workflows the host offers, ranked by a request's text.
    #[serde(rename = "assist.workflows")]
    Workflows(crate::workflow::entries::WorkflowsParams),
    /// A workflow model step's answer, checked against its output.
    #[serde(rename = "assist.step_result")]
    StepResult(crate::workflow::entries::StepResultParams),
    /// Start a WASM workflow run driven step-by-step by an external agent.
    #[serde(rename = "assist.workflow_start")]
    WorkflowStart(crate::workflow::entries::WorkflowStartParams),
    /// Submit an answer to a yielded step of an active workflow run.
    #[serde(rename = "assist.workflow_submit")]
    WorkflowSubmit(crate::workflow::entries::WorkflowSubmitParams),
    /// Inspect the current status of an active external workflow run.
    #[serde(rename = "assist.workflow_status")]
    WorkflowStatus(crate::workflow::entries::WorkflowStatusParams),
    /// Show a workflow's card in the chat, with the inputs already known.
    #[serde(rename = "assist.offer")]
    Offer(crate::workflow::entries::OfferParams),
    /// Ask the person questions on one card in the chat; their answers are
    /// the reply.
    #[serde(rename = "assist.ask")]
    AskPerson(crate::workflow::ask::AskParams),
    /// What the window shows: workspace, view, sheet and selection.
    #[serde(rename = "view.context")]
    ViewContext(crate::view::ContextParams),
    /// Select and frame objects in the window.
    #[serde(rename = "view.select")]
    ViewSelect(crate::view::SelectParams),
    /// Show a workspace, a sheet, the PCB in 2D or 3D, or a draft.
    #[serde(rename = "view.open")]
    ViewOpen(crate::view::OpenParams),
    /// Render an offscreen PNG snapshot of the PCB or schematic view.
    #[serde(rename = "view.render_snapshot")]
    ViewRenderSnapshot(crate::view::SnapshotParams),
    /// Turns: open one; its handle goes in the envelope's `turn`.
    #[serde(rename = "project.turn_begin")]
    TurnBegin(turns::TurnBeginParams),
    /// Turns: close one, with what it did.
    #[serde(rename = "project.turn_end")]
    TurnEnd(turns::TurnEndParams),
    /// Route one single-ended net or differential pair by goal over the
    /// topological space model, committing as one undo step.
    #[serde(rename = "layout.route_connect")]
    RouteConnect(autoroute::RouteConnectParams),
    /// Remove unlocked routed copper for named nets, a differential pair,
    /// explicit ids, or the whole board, preserving locked copper, as one undo
    /// step.
    #[serde(rename = "layout.unroute")]
    Unroute(autoroute::UnrouteParams),
    /// Autoroute all open connections (or a targeted subset) using PathFinder
    /// negotiated topological routing and push-and-shove detailed realization
    /// with selective rip-up and reroute, committing as one undo step.
    #[serde(rename = "layout.autoroute")]
    Autoroute(autoroute::AutorouteParams),
    /// Per-net routing status, layers, lengths, vias, detour factors, and open
    /// connections for the current board.
    #[serde(rename = "layout.route_report")]
    RouteReport(autoroute::RouteReportParams),
    /// Inspect the board's staged floorplan with resolved coordinates and polygons.
    #[serde(rename = "plan.get")]
    PlanGet(plan::PlanGetParams),
    /// Diff the staged floorplan row by row between two revisions of this session.
    #[serde(rename = "plan.diff")]
    PlanDiff(plan::PlanDiffParams),
    /// Compute per-net and differential-pair electrical profiles with provenance bases and unknowns.
    #[serde(rename = "rules.net_profiles")]
    NetProfiles(rules_profiles::NetProfilesParams),
    /// Evaluate pure floorplan notes on the current board or on a proposal's fork candidate.
    #[serde(rename = "plan.notes")]
    PlanNotes(plan::PlanNotesParams),
    /// Compute and commit legal board placement from floorplan areas, rough positions and intents.
    #[serde(rename = "plan.place")]
    PlanPlace(plan::PlanPlaceParams),
    /// Atomically validate and commit explicit verified placement poses from a sampled option.
    #[serde(rename = "plan.apply_option")]
    PlanApplyOption(plan::PlanApplyOptionParams),
    /// Arrange a functional block's members tightly around its anchor without overlap.
    #[serde(rename = "block.arrange")]
    BlockArrange(plan::BlockArrangeParams),
    /// Generate deterministic, fork-verified floorplan proposals for fixable bottlenecks.
    #[serde(rename = "plan.suggest")]
    PlanSuggest(plan::PlanSuggestParams),
    /// Sample Top-3 diverse, legally placed board options using L5 flow-matching placement.
    #[serde(rename = "plan.sample_placements")]
    PlanSamplePlacements(sparksmith_core::plan::sample::SamplePlacementsRequest),
    /// Join BOM lines with live or cached supply quotes and compute exact 1/10/100/1000 cost rollups.
    #[serde(rename = "bom.supply_status")]
    BomSupplyStatus(bom::SupplyStatusParams),
    /// Suggest fork-verified compatible alternate parts for a BOM line, instance, or Part.
    #[serde(rename = "bom.suggest_alternates")]
    BomSuggestAlternates(bom::SuggestAlternatesParams),
}

// A new request chooses its permission class here. `project.apply` and
// `project.query` take their operation's or query's; a request that names a
// path needs at least Ask ([`Request::effective_class`]).
// Derive the dispatch key for an output contract from the same declaration
// as its permission, wire name and input variant.
macro_rules! declare_requests {
    ($($variant:ident $name:literal $class:ident $title:literal $([$($attr:tt)*])?,)+) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum RequestId { $($variant,)+ }
        impl RequestId {
            fn named(name: &str) -> Option<Self> {
                match name { $($name => Some(Self::$variant),)+ _ => None }
            }
        }
        sparksmith_core::declare_entries!(Request in project {
            $($variant $name $class $title $([$($attr)*])?,)+
        });
    };
}
declare_requests! {
    Apply "project.apply" Edit "Apply an operation",
    ApplyAll "project.apply_all" Edit "Apply operations as one step",
    Inspect "project.inspect" Read "Inspect the project" [link],
    Schema "project.schema" Read "Look up a schema" [link],
    Query "project.query" Read "Run a query" [link],
    Undo "project.undo" Edit "Undo",
    Redo "project.redo" Edit "Redo",
    New "project.new" Ask "New project" [in files],
    Open "project.open" Ask "Open a project" [in files],
    Save "project.save" Ask "Save the project" [in files],
    PreviewUpdate "project.preview_update" Read "Preview an update" [in library, link],
    ApplyUpdate "project.apply_update" Edit "Apply an update" [in library, review],
    PreviewReplace "project.preview_replace" Read "Preview replacing a part's component" [in library, link],
    ReplaceComponent "project.replace_component" Edit "Replace a part's component" [in library, review, returns(none)],
    ExportNative "project.export_native" Ask "Export the 3D model" [in model3d, long, needs(Solidcraft)],
    ExportFabrication "project.export_fabrication" Ask "Export fabrication files" [in fab, long, link],
    ExportVariantsArchive "project.export_variants_archive" Ask "Export multi-variant production archive" [in fab, long, link],
    Sources "library.sources" Read "List library folders" [in library, link, reach(Settings)],
    SourceAdd "library.source.add" Ask "Add a library folder" [in library, reach(Settings)],
    SourceCreate "library.source.create" Ask "Create a library folder" [in library, reach(Settings)],
    SourcePersonal "library.source.personal" Ask "Make your own library" [in library, reach(Settings)],
    SourceRemove "library.source.remove" Ask "Remove a library folder" [in library, reach(Settings)],
    SourceEnable "library.source.enable" Ask "Turn a library folder on or off" [in library, reach(Settings)],
    Account "library.account" Read "Online library sign-in" [in library, reach(Settings)],
    SignOut "library.sign_out" Ask "Sign out of the online library" [in library, short, reach(Network), reach(Settings)],
    Rescan "library.rescan" Read "Rescan library folders" [in library, long, link, reach(Files)],
    Favourite "library.favourite" Never "Mark a favourite" [in library, reach(Settings)],
    Bundle "library.bundle" Read "Read a folder bundle" [in library, link, reach(Files)],
    ImportFrom "library.import_from_folder" Edit "Import from a folder" [in library, reach(Files), returns(imported)],
    PlaceFrom "library.place_from_folder" Edit "Place from a folder" [in library, reach(Files), returns(placed_from)],
    Publish "library.publish_to_folder" Ask "Publish to a folder" [in library, reach(Files), returns(promoted)],
    PublishToRegistry "library.publish_to_registry" Ask "Publish to the online library" [in library, long, reach(Network), returns(promoted)],
    MyParts "library.my_parts" Read "Your parts in the online library" [in library, reach(Network)],
    SetPartVisibility "library.set_part_visibility" Ask "Make your part public" [in library, short, reach(Network)],
    WithdrawPart "library.withdraw_part" Ask "Withdraw your part" [in library, short, reach(Network)],
    ImportFromProject "library.import_from_project" Ask "Import from another project" [in library, returns(imported)],
    InstantiateBlockFromLibrary "block.instantiate_from_library" Edit "Instantiate a reference layout block" [in project, reach(Files), returns(block_added)],
    ImportSvg "library.import_svg" Ask "Import SVG artwork" [in library, returns(graphics_edited)],
    OpenPreview "library.open_preview" Read "Preview a folder entry" [in library, link, reach(Files)],
    PinoutSchema "library.pinout_schema" Read "Pinout document schema" [in library, link],
    ReviewCheck "library.review_check" Read "Check a datasheet review report" [in library],
    FirmwarePreview "firmware.export_preview" Read "Preview a firmware export" [in fab, link],
    FirmwareExport "firmware.export" Ask "Export firmware pin configuration" [in fab],
    InspectModelFile "library.inspect_model_file" Ask "Inspect a model file" [in library, link, needs(Solidcraft)],
    SetMarking "library.set_marking" Edit "Set a component marking" [in library, returns(none)],
    SchematicPdf "schematic.export_pdf" Ask "Export the schematic as PDF" [in fab],
    MarkingSurfaces "library.marking_surfaces" Read "List marking surfaces" [in library, link, needs(Solidcraft)],
    CheckPartFile "library.check_part_file" Read "Check a part file" [in model3d, link, needs(Solidcraft)],
    UsePartFile "library.use_part_file" Edit "Use a part file as the model" [in model3d, link, needs(Solidcraft), returns(none, draft_created)],
    AuthorPartFile "library.author_part_file" Edit "Author a SolidCraft part file" [in library, since(4, 0), link, needs(Solidcraft), returns(none, draft_created)],
    SetPartValues "library.set_part_values" Edit "Set part file values" [in model3d, link, needs(Solidcraft), returns(none)],
    PartFiles "library.part_files" Read "List part files" [in model3d, link],
    Generators "library.generators" Read "List generator modules" [in generators],
    GeneratePart "library.generate_part" Edit "Generate a part" [in generators, returns(generated)],
    CreateCustomPackage "library.create_custom_package" Edit "Create a custom package and footprint" [in library, since(4, 0), link],
    BodyFit "library.body_fit" Read "Fit a generated body to a part" [in generators],
    MakeBody "library.make_body" Edit "Make a part's 3D body" [in generators, returns(body_replaced)],
    PlacePartFile "layout.place_part_file" Edit "Place a part file on the board" [in layout, link, needs(Solidcraft), returns(part_placed)],
    SetPartFileValues "layout.set_part_file_values" Edit "Change a placed part file" [in layout, link, needs(Solidcraft), returns(part_placed)],
    InterfacePreview "interface.publish_preview" Read "Preview publishing the board interface" [in model3d],
    InterfacePublish "interface.publish" Ask "Publish the board interface" [in model3d, returns(none)],
    AssemblyFollow "assembly.follow" Ask "Follow assembly geometry" [in model3d, returns(none)],
    AssemblyPreview "assembly.preview" Read "Preview a linked design update" [in model3d],
    AssemblyUpdate "assembly.update" Ask "Update from the linked design" [in model3d, returns(none, assembly_link_added)],
    AssemblyPorts "assembly.ports" Read "List assembly mating ports" [in model3d, since(1, 2), link, needs(Solidcraft)],
    AssemblyCheck "assembly.check" Read "Check multi-board assembly" [in model3d, since(1, 2), link, needs(Solidcraft)],
    AssemblyMate "assembly.mate" Ask "Mate two assembly ports" [in model3d, since(1, 2), needs(Solidcraft)],
    AssemblyConnect "assembly.connect" Ask "Connect two assembly ports" [in model3d, since(1, 2), needs(Solidcraft)],
    AssemblyBridgeNet "assembly.bridge_net" Ask "Bridge cross-board nets" [in model3d, since(1, 2), needs(Solidcraft)],
    KicadRead "kicad.read" Read "Read an attached KiCad project" [in kicad, long, link, effect(World)],
    MatchGenerators "library.match_generators" Read "Match a package to generator presets" [in generators, link],
    CompareLands "library.compare_lands" Read "Compare lands with land-pattern values" [in library],
    ValueOnPage "library.value_on_page" Read "Find a value on a document's page" [in library, effect(World)],
    ComparePins "library.compare_pins" Read "Compare pin rows with package terminals" [in library, effect(World)],
    ExplainRules "library.explain_rules" Read "Explain pin rules on a made selection" [in library, effect(World)],
    RuleSweep "library.rule_sweep" Read "Sweep pin rules for blocked pairs" [in library, long, effect(World)],
    KicadCompare "kicad.compare_copper" Read "Compare footprint copper with KiCad's" [in kicad, effect(World)],
    KicadBuild "kicad.build" Ask "Build a project from a KiCad read" [in kicad, long, effect(World)],
    DocumentText "assist.document_text" Read "Read an attached document's text" [in assist, link, effect(World)],
    ReviewReport "assist.review_report" Read "Review report from a run's ledger" [in assist, effect(Pure)],
    DocumentPage "assist.document_page" Read "See a page of an attached document" [in assist, link, effect(World)],
    FolderList "assist.folder_list" Read "List files in a granted folder" [in assist, since(1, 3), link, effect(World)],
    FolderSearch "assist.folder_search" Read "Search text files in a granted folder" [in assist, since(1, 3), link, effect(World)],
    FileRead "assist.file_read" Read "Read lines of a text file in a granted folder" [in assist, since(1, 3), link, effect(World)],
    PinoutEdit "assist.pinout_edit" Read "Edit a working pinout document" [in assist, effect(World)],
    PinoutRows "assist.pinout_rows" Read "Read rows of a working pinout document" [in assist, effect(World)],
    WorkingPreview "assist.pinout_preview" Read "Preview a working pinout document" [in assist, long, link, effect(World)],
    WorkingApply "assist.pinout_apply" Edit "Apply a working pinout document" [in library, review, returns(pinout_applied)],
    HelpSearch "help.search" Read "Search offline help" [in help, effect(Pure)],
    HelpTopic "help.topic" Read "Read a help topic" [in help, effect(Pure)],
    Workflows "assist.workflows" Read "List workflows" [in assist, effect(World)],
    StepResult "assist.step_result" Read "Answer a workflow step" [in assist, effect(World)],
    WorkflowStart "assist.workflow_start" Edit "Start an external workflow run" [in assist, effect(World)],
    WorkflowSubmit "assist.workflow_submit" Edit "Submit a workflow step answer" [in assist, effect(World)],
    WorkflowStatus "assist.workflow_status" Read "Inspect an external workflow run" [in assist, effect(World)],
    Offer "assist.offer" Show "Offer a workflow in the chat" [in assist, reach(Window), needs(Window)],
    AskPerson "assist.ask" Show "Ask the person in the chat" [in assist, reach(Window), needs(Window)],
    ViewContext "view.context" Read "What the window shows" [in view, reach(Window), needs(Window)],
    ViewSelect "view.select" Show "Select in the window" [in view, reach(Window), needs(Window)],
    ViewOpen "view.open" Show "Open a workspace or view" [in view, reach(Window), needs(Window)],
    ViewRenderSnapshot "view.render_snapshot" Read "Render an offscreen snapshot" [in view, link, reach(Window), needs(Window)],
    TurnBegin "project.turn_begin" Read "Begin a turn",
    TurnEnd "project.turn_end" Read "End a turn",
    RouteConnect "layout.route_connect" Edit "Route one net or pair by goal" [in layout],
    Unroute "layout.unroute" Edit "Remove unlocked routed copper" [in layout],
    Autoroute "layout.autoroute" Edit "Autoroute the board" [in layout, long],
    RouteReport "layout.route_report" Read "Inspect routing completion and stats" [in layout, link],
    PlanGet "plan.get" Read "Inspect the floorplan" [in plan, link],
    PlanDiff "plan.diff" Read "Diff the floorplan between revisions" [in plan],
    NetProfiles "rules.net_profiles" Read "Compute net electrical profiles" [in rules, link],
    PlanNotes "plan.notes" Read "Evaluate floorplan notes" [in plan, link],
    PlanPlace "plan.place" Edit "Place parts from the floorplan" [in plan],
    PlanApplyOption "plan.apply_option" Edit "Commit a sampled placement option" [in plan],
    BlockArrange "block.arrange" Edit "Arrange a functional block" [in layout],
    PlanSuggest "plan.suggest" Read "Suggest floorplan proposals" [in plan, link],
    PlanSamplePlacements "plan.sample_placements" Read "Sample flow-matched placement options" [in plan, link],
    BomSupplyStatus "bom.supply_status" Read "BOM cost, stock and lifecycle status" [link],
    BomSuggestAlternates "bom.suggest_alternates" Read "Suggest verified alternate parts" [link],
}

impl Request {
    /// Whether it replaces write-protected files, which a person decides.
    pub(crate) fn replaces_protected(&self) -> bool {
        match self {
            Self::Save(params) => params.replace_write_protected,
            Self::SchematicPdf(params) => params.replace_write_protected,
            Self::InterfacePublish(params) => params.replace_write_protected,
            _ => false,
        }
    }

    /// The class the gate acts on: the one listed, or the operation's or
    /// query's for those two requests, and at least Ask once a path is named.
    pub fn effective_class(&self) -> Class {
        let own = match self {
            Self::Apply(params) => params.operation.class(),
            // At least an edit, so an empty batch is no read.
            Self::ApplyAll(params) => {
                Class::strictest(params.operations.iter().map(Operation::class)).max(Class::Edit)
            }
            Self::Query(query) => query.class(),
            other => other.class(),
        };
        if self.names_no_path() {
            own
        } else {
            own.max(Class::Ask)
        }
    }

    /// What the gate reports as requested: the operation or query inside
    /// `project.apply` and `project.query`, else the request itself.
    pub fn subject(&self) -> &'static str {
        match self {
            Self::Apply(params) => params.operation.command(),
            // The strictest member speaks for the batch.
            Self::ApplyAll(params) => {
                let class = Class::strictest(params.operations.iter().map(Operation::class));
                params
                    .operations
                    .iter()
                    .find(|operation| operation.class() == class)
                    .map_or("project.apply_all", Operation::command)
            }
            Self::Query(query) => query.command(),
            other => other.command(),
        }
    }

    /// Every file or folder path this request names: each value its
    /// parameters type as a [`FilePath`], found by walking the request with
    /// its schema ([`paths`]). A request that cannot be written as JSON is
    /// refused rather than read as naming none.
    pub fn paths(&self) -> std::result::Result<Vec<String>, serde_json::Error> {
        Ok(paths::in_request(&serde_json::to_value(self)?))
    }

    /// Whether this request certainly names no path. A request whose paths
    /// cannot be read counts as naming one.
    pub fn names_no_path(&self) -> bool {
        self.paths().is_ok_and(|paths| paths.is_empty())
    }

    /// The entries the gate weighs for this request: the operations inside
    /// `project.apply` and `project.apply_all` and the query inside
    /// `project.query`, each in its own module, else the request itself.
    pub fn subjects(&self) -> Vec<crate::gate::Subject<'static>> {
        fn of(name: &'static str, class: Class) -> crate::gate::Subject<'static> {
            crate::gate::Subject {
                name,
                module: module_of(name),
                class,
                reach: metadata::declared_reach(name),
            }
        }
        match self {
            Self::Apply(params) => vec![of(params.operation.command(), params.operation.class())],
            // At least an edit, so an empty batch is no read.
            Self::ApplyAll(params) if params.operations.is_empty() => {
                vec![of(self.command(), Class::Edit)]
            }
            Self::ApplyAll(params) => params
                .operations
                .iter()
                .map(|operation| of(operation.command(), operation.class()))
                .collect(),
            Self::Query(query) => vec![of(query.command(), query.class())],
            other => vec![of(other.command(), other.class())],
        }
    }

    /// Every request ID with its one-line summary, description and parameter
    /// schema, generated from the Rust types the dispatcher deserializes.
    /// A line names its `Request` variant: the ID, title and class come from
    /// the variant's declaration and the schema from the type the variant
    /// carries, so neither can be paired wrongly. The summary says what the
    /// command is for in its first words, within [`metadata::MAX_SUMMARY`]
    /// bytes; the description adds the detail.
    pub fn catalog() -> Vec<CommandInfo> {
        /// `variant` (the constructor, and its name for the declaration).
        fn info<T: JsonSchema>(
            _variant: fn(T) -> Request,
            name: &str,
            summary: &'static str,
            description: &'static str,
        ) -> Option<CommandInfo> {
            // Every variant is declared ([`declare_entries!`]), in order.
            let index = Request::VARIANTS.iter().position(|v| *v == name)?;
            let decl = Request::ENTRIES.get(index)?;
            let mut params = serde_json::to_value(schemars::schema_for!(T)).unwrap_or(Value::Null);
            let takes_path = paths::marks_path(&params);
            // Callers see the schema as before; the mark is the gate's.
            paths::unmark(&mut params);
            Some(CommandInfo {
                id: decl.name,
                title: decl.title,
                summary,
                description,
                class: decl.class,
                takes_path,
                params,
                decl: Some(decl),
            })
        }
        macro_rules! entry {
            ($variant:ident, $summary:expr, $description:expr $(,)?) => {
                info(
                    Request::$variant,
                    stringify!($variant),
                    $summary,
                    $description,
                )
            };
        }
        vec![
            entry!(
                Apply,
                "Apply one typed document operation at expected_revision; a stale revision or invalid input changes nothing.",
                "Apply one typed document operation (library including library.compact, instance including instance.assign_part and instance.set_alternates, schematic, or layout including layout.set_fabrication, layout.edit_stackup, layout.add_via and layout.via_edit) at an expected revision and return its outcome. Fails without changes on stale revisions or invalid input.",
            ),
            entry!(
                ApplyAll,
                "Apply typed document operations in order at expected_revision as one undo step; any failure changes nothing.",
                "Apply one to 256 typed document operations, in order, at an expected revision as one undo step and one revision, and return their outcomes in order. Each is checked against the document the ones before it made; a stale revision or any failing operation (named by its place) changes nothing.",
            ),
            entry!(
                Inspect,
                "Read the revision, object counts, drafts and open findings; at reads one part of the document.",
                "Return the revision, object counts, each draft's state and open findings by code. verbose: true returns the whole snapshot (project, drafts with their publish findings, ERC and board-check findings; about 0.5 MB on a small board); at: a JSON pointer into it returns just what it names, with lists indexed by position: /project/vias, /project/nets, /drafts (each {draft, check}), /drafts/0/draft/definition/body/pads/0. A pointer that names nothing is refused with the valid keys or indices where it stopped.",
            ),
            entry!(
                Schema,
                "Look up one operation, query or command's exact schema and how to send it; without a name, the index.",
                "Parameter and successful result schemas for one operation, query or command, with how to send it. Read a deferred definition by passing its listed key in def. Without a name, the index of all of them with one line each. Not a document change.",
            ),
            entry!(
                Query,
                "Answer one read-only query by name, such as project.issues, library.search or component.inspect.",
                "Answer one read-only query. component.inspect: an instance's component pin, resolved symbol and implementation, unit states, effective fields with origin, active and unresolved terminal functions, occurrence and placement counts, completeness findings. component.check: a revision's publish findings and the stage each blocks (component.check_drafts: all drafts). library.search: latest published lineages of every ready source ranked for a one-line query (free text, pkg:/has:/missing: filters, unit-aware predicates on the project's fields: res>=10k, tol<=1%, C:1n..100n; a parse error names the term). library.facets: the matches' fields, package labels and badges. library.inspect: one lineage revision with revisions, symbols, implementations, badges. project.bom: resolved instances by Part, unresolved marked. library.footprint_preview: what library.edit_footprint would make of a footprint draft. library.resolve_groups: Part-less instances sharing revision, footprint and requirements, each with a library.search query. library.updates_available: lineages whose source holds a newer revision or modified record. library.promote_preview: what library.promote would write. project.issues: issues in scope (all, component, schematic, board or a selection), most severe first: severity (error: blocks a stage or breaks a rule; warning; to_do: unrouted, unplaced, unpurchased; info), group, title, cause, fix, finding, same-cause findings (also); elsewhere counts the rest.",
            ),
            entry!(
                Undo,
                "Undo the last document change at expected_revision.",
                "Undo the last document change at expected_revision. Refused without changes on a stale revision, so a newer change by someone else is never undone.",
            ),
            entry!(
                Redo,
                "Redo the last undone document change at expected_revision.",
                "Redo the last undone document change at expected_revision. Refused without changes on a stale revision.",
            ),
            entry!(
                New,
                "Start a new empty project at expected_revision with its board's fab profile, clearing history.",
                "Start a new empty project at expected_revision; clears history. profile is the board's fab profile: a profile library id (project.query rules.fab_profiles lists them) or a whole profile file's profile; omitted, the Settings default, else the shipped default. Refused without changes on a stale revision.",
            ),
            entry!(
                Open,
                "Open a .sparksmith project file in place of the document at expected_revision.",
                "Open a .sparksmith project file of the current format version in place of the document at expected_revision; other versions are refused. Failure, a stale revision included, leaves the session unchanged.",
            ),
            entry!(
                Save,
                "Save the project atomically to a .sparksmith file, by default its current path.",
                "Atomically save to a .sparksmith file (defaults to the current path). Not undoable. The first save identifies the project and names an Untitled one after the file; a save leaves the revision, undo and redo as they are.",
            ),
            entry!(
                PreviewUpdate,
                "Preview a component-revision, instance, schematic or board-sync change and its routed-copper impact.",
                "Preview a revision-bound component-revision, instance, schematic or PCB-sync change and its routed-copper impact.",
            ),
            entry!(
                ApplyUpdate,
                "Apply a previewed update at its revision, optionally removing the listed conflicting tracks.",
                "Apply a previewed update at its revision, optionally removing the listed conflicting tracks.",
            ),
            entry!(
                PreviewReplace,
                "Preview replacing placed parts' component by a component of another lineage, with an explicit terminal mapping.",
                "Preview replacing the component of the placed parts designators (one component revision) by target, a component revision of another lineage the project holds (import a folder part first with library.import_from_folder), with representation and physical (binding and footprint) when the target offers several. terminals maps every terminal of the current component, by id (a number) or exact name (a string), to a terminal of the target or to null to drop it; units maps placed units when a symbol has several. Returns plan (the project.preview_update plan at this revision: nets, wires, pads, detached tracks and vias kept for rerouting, conflicting copper, findings, blockers such as an incomplete mapping) with copper (per part: identical, the old-only and new-only pads, renumbered pads), both components' terminals, and suggested_terminals by equal names, offered only and never applied by itself. Not a document change.",
            ),
            entry!(
                ReplaceComponent,
                "Replace placed parts' component by another lineage's at expected_revision, terminals mapped explicitly; one undo step.",
                "Apply what project.preview_replace previewed (replace holds the same parameters, terminals complete) at expected_revision as one undo step: the parts pin the target revision with its symbol and footprint at the same placement; wires, nets, no-connect markers and pair ends follow the terminal mapping; dropped terminals lose their wires; field overrides the target does not select, function selections, pin configuration and the exact Part are cleared. Tracks and vias are never moved or rerouted: copper the new pads no longer reach stays for rerouting, listed in warnings. Refused, changing nothing, with an incomplete or ambiguous mapping, a stale revision, a blocker, conflicting copper without remove_conflicting_tracks, or joined named nets without merge_named_nets. The reply adds copper, warnings and summary.",
            ),
            entry!(
                ExportNative,
                "Export the board as a native parametric .solidcraft 3D model to a new file.",
                "Write the board plan as a native parametric .solidcraft model to a new file (refused if it exists): tier mechanical (default: laminate, pads, parts) or full (adds every track, via and fill). Each flat body's faces are checked against the plan's outline, holes and heights first; an unfit model is refused (export_unfit, naming each body, nothing written) unless write_anyway. Returns the tier, bodies, check and build/check/save ms. Not a document change.",
            ),
            entry!(
                ExportFabrication,
                "Check the board for production, then write Gerber, drill, pick-and-place, BOM and drawing files.",
                "Run fabrication.preflight under the chosen fab profile, then write the production files to a new or empty folder or one new .zip: Gerber X2 copper, mask, paste, legend and profile layers with file, aperture and object attributes; plated and non-plated Excellon drills with routed slots, drill map and table; a Gerber job file; pick-and-place and BOM CSVs; fabrication and assembly drawings (PDF); optional ODB++ v8.1 and IPC-2581 Rev B packages. Refused, writing nothing, while unwaived errors remain (waive with project.apply fabrication.waive). Returns the preflight report, files with sizes and step timings. Not a document change.",
            ),
            entry!(
                ExportVariantsArchive,
                "Export shared bare-board fab files once plus per-variant BOM, CPL, drawings and delta manifests.",
                "Run fabrication.preflight under the chosen fab profile, verify bare-board files via read-back, then write shared bare-board fabrication files once under fab/ (Gerbers, drills, job, optional ODB++ and IPC-2581, fabrication drawing) and one subfolder per assembly variant under variants/<slug>/ (variant BOM, CPL, assembly drawing, and manifest.json summarizing fitted/DNP/substitution deltas) into a new folder or one .zip. Not a document change.",
            ),
            entry!(
                Sources,
                "List the configured library folders with their state, or why one is disabled.",
                "List the configured library folders in settings order: path, enabled, writable, state (ready with library id, name, entry and revision counts and how the index was obtained; disabled with the reason, e.g. path missing or unsupported format v2; failed with a diagnostic). Not a document change.",
            ),
            entry!(
                SourceAdd,
                "Add a library folder as a source in the person's settings.",
                "Add a library folder (sparksmith-library.json manifest) as a source in the per-user settings. A missing folder, a malformed manifest, another format version, an unknown required feature, a repeated path or a repeated library id is refused and nothing changes. library.search and library.facets then include its entries (source library, with source_lineage).",
            ),
            entry!(
                SourceCreate,
                "Create an empty library folder and add it as a writable source.",
                "Create an empty library folder and add it as a writable source, at path, or with personal the person's own library where the host keeps it (library.sources' personal; added back if a library is there). Its library id is random unless library supplies one (a recorded session passes the id it recorded, so a replay reproduces the folder).",
            ),
            entry!(
                SourcePersonal,
                "Make the person's own library, My library, and add it as a writable source.",
                "Make the person's own library, My library, where the host keeps it (library.sources' personal), and add it as a writable source; added back if it is there already. It names no path. Then library.publish_to_folder publishes a part there.",
            ),
            entry!(
                SourceRemove,
                "Remove a library source from the settings; the folder stays untouched.",
                "Remove a library source from the settings. The folder and every project copy are untouched.",
            ),
            entry!(
                SourceEnable,
                "Turn a library source on or off.",
                "Turn a library source on or off; an off source stays listed as disabled (turned off).",
            ),
            entry!(
                Account,
                "Name the online library and who is signed in to it; downloading parts needs a free account, searching does not.",
                "Name the online library (its host) and whether this computer is signed in to it, with the account's email and name once the registry said them. Read from this computer's sign-in, without the network. Searching works without an account; placing or importing a part from the online library downloads its data, which needs a free account: the person signs in in Settings › Libraries. Without a registry turned on, registry is null.",
            ),
            entry!(
                SignOut,
                "Sign out of the online library: the registry revokes the token and this computer forgets it.",
                "Sign out of the online library: the registry revokes this computer's token (best effort: offline, revoked is false and problem says why) and the token is removed from the system keychain. Searching keeps working; downloading parts needs signing in again in Settings. Refused without a registry turned on.",
            ),
            entry!(
                Rescan,
                "Re-read every library source's manifest and index, then list the sources.",
                "Re-read every source's manifest and catalog index (after a git pull or another writer), then list the sources.",
            ),
            entry!(
                Favourite,
                "Mark or unmark a library lineage as a favourite, which ranks search results.",
                "Mark or unmark a lineage, keyed by project lineage or by library id and source lineage, as a favourite. Favourites rank library.search results and persist per user, never in a project.",
            ),
            entry!(
                Bundle,
                "Read one revision of a folder lineage with its dependency closure and packed assets.",
                "Read one revision of a folder lineage (default the newest) with its complete dependency closure and packed assets, as the bundle library.import and library.place_from carry.",
            ),
            entry!(
                ImportFrom,
                "Import a folder lineage's revision and its closure into the project in one undo step.",
                "Read a folder bundle and apply library.import with it at the expected revision: the closure is copied into the project under fresh project lineages, or appended as the next project revision of a lineage already imported from the same source; an equal origin is reused. One undo step; places nothing. Follow with project.preview_update to move instances to the new revision.",
            ),
            entry!(
                ImportFromProject,
                "Copy one published revision and its closure from another .sparksmith file into this project.",
                "Copy one published revision of another .sparksmith file (never changed; root: its kind, id and revision there) and its full closure, packed assets included, into this project as one library.import at expected_revision: one undo step, nothing placed. Each copy records its origin (exact source revision, content hash); every pin keeps naming the exact revision it names there; copies are numbered in import order. Ids derive from the file's content, so replays are reproducible and importing again reuses the copies (no undo step); a newer revision of a copied lineage becomes its next project revision. A draft in that file cannot be imported: publish it there first. An unknown root lists what the file holds. Refused without changes on a stale revision, a dangling reference, a model that may not be redistributed, or a revision that differs from the copy already held (library.source_modified).",
            ),
            entry!(
                InstantiateBlockFromLibrary,
                "Instantiate a saved datasheet reference-layout block into the open project in one undo step.",
                "Read a saved datasheet reference-layout block .sparksmith project file (or a name under the shipped library blocks/ shelf), import all member component/part definitions, place de-duplicated instances and strictly internal schematic wiring onto sheet shifted by offset_nm, and preserve SheetBlockRegion, PCB outline, and remapped BlockBlueprint in one atomic undo step.",
            ),
            entry!(
                PlaceFrom,
                "Import a folder component if needed and place it, in one undo step.",
                "Read a folder bundle of a component lineage and apply library.place_from with it: import if needed, then place, as one transaction and one undo step. When the project holds another revision of that lineage, other_revision refuse (default) fails with code library.other_revision and keep_both imports the folder revision beside it.",
            ),
            entry!(
                Publish,
                "Promote a published project revision and its closure to a writable library folder.",
                "Promote a published project revision and its closure to a writable library source: compute library.promote_preview with fresh lineage ids (random unless fresh supplies them, as a recorded session does so that a replay reproduces the folder and origins; too few refuses before anything is written), write the records and assets to the folder (an existing rNNNN.json with other content refuses the write before anything is written), then apply library.promote, which records the origins as one undo step. Returns the written and unchanged record paths.",
            ),
            entry!(
                PublishToRegistry,
                "Publish a published project revision and its closure to the online library, public or private; the person confirms.",
                "Publish a published project revision (root) and its closure to the online library as publisher/name@version: every member's publish findings must pass, then the bundle is built as library.promote_preview builds it (fresh lineage ids as for library.publish_to_folder), its entry manifest written (title defaults to the root's name; licence to CC0-1.0), signed with this computer's publisher key (made and registered on first use; publisher names the account's publisher name on the first publish, fixed after) and uploaded with the visibility: public (anyone can download it; it can be withdrawn but never deleted), private (the owner only, within the plan's allowance) or link (unlisted, on plans that allow it). Then library.promote records the origins as one undo step. Needs a sign-in. The reply's registry row says the gate state (queued, passed or refused with its findings) and trust. A refusal (sign-in, publisher name, plan, allowance, quota, gate) is the registry's own words and changes nothing. A dry run checks the findings and says what publishing would do, without the network.",
            ),
            entry!(
                MyParts,
                "List your own parts in the online library: visibility, where each stands in the gate, its findings and trust.",
                "List the signed-in account's own parts in the online library, newest first: each version's id, version, title, visibility (public, private or link), gate state (queued, passed or refused, with the gate's findings in the app's codes and words), trust once public (community or reviewed) and moderation (hidden, withdrawn or removed). When the registry cannot be asked, the list this computer last read, with offline saying when and why. Needs a sign-in; refused without a registry turned on.",
            ),
            entry!(
                SetPartVisibility,
                "Make one of your private parts public in the online library; the person confirms.",
                "Make one of the account's private parts (id: publisher/name) public in the online library: anyone can then find and download it under its licence, and it cannot be made private again, only withdrawn. visibility must be public: no other change is offered now. The person confirms in plain words. A refusal (not the owner, already public, plan) is the registry's own words and changes nothing.",
            ),
            entry!(
                WithdrawPart,
                "Withdraw one of your parts from the online library; the person confirms.",
                "Withdraw one of the account's parts (id: publisher/name) from the online library: it leaves search and takes no new downloads; projects that already use it keep their copy. A public part cannot be deleted. The person confirms in plain words. A refusal is the registry's own words and changes nothing.",
            ),
            entry!(
                ImportSvg,
                "Add a .svg file's drawing to a symbol unit or footprint layer as editable graphics.",
                "Add a .svg file's drawing (at most 1 MiB) to a symbol unit or a footprint's silkscreen or assembly layer as editable graphics, centred at `at`, scaled from the SVG's millimetre size: circles, arcs and axis-aligned rectangles stay exact, tangent arcs become corner radii, Béziers and ellipses flatten within tolerance_mm, closed fills stay solid, strokes keep their width. Fills with holes become outlines; text, images and use references are skipped (import.notes). One library.edit_graphics undo step at expected_revision; the outcome lists the new graphic IDs.",
            ),
            entry!(
                OpenPreview,
                "Inspect one revision of a folder lineage without importing it.",
                "Inspect one revision of a folder lineage (default the newest) without importing it: the same report library.inspect gives a project item. Not a document change.",
            ),
            entry!(
                PinoutSchema,
                "The schema of the pinout document an agent fills from a datasheet, with its pin-rule API.",
                "The JSON schema of the typed pinout document (format 1) an agent fills from a datasheet: device, package variants, peripherals with roles, pins with explicit numbers per variant, GPIO, options, functions with explicit peripheral, role and mux code, source page, uncertain flags, and Rhai pin-rule scripts. Preview with project.query library.pinout_preview, show the review items to the user, then apply with project.apply library.pinout_apply; never publish without the user seeing the unreviewed count.",
            ),
            entry!(
                ReviewCheck,
                "Check a datasheet part's review report against the drafts: citations, confidence and open questions.",
                "Check a datasheet part's review report against the project's drafts: every value with a listed document, page, location (table, figure or section) and confidence (high: a table cell or dimensioned drawing; medium: derived or ambiguous; low: inferred, measured or not stated); distinct sources; open questions when any value is low confidence or any imported pin is uncertain; a component draft; and a source page on every imported function. Returns accepted, the problems, each draft's blocking and warning codes, unreviewed and uncertain pin counts and the report as Markdown for the person. Accepted means ready for a person's review, never verified or publishable. Not a document change.",
            ),
            entry!(
                FirmwarePreview,
                "Emit an instance's firmware pin configuration as JSON, C, a Zephyr overlay, Rust, ESP-IDF, devicetree or a template.",
                "Emit one instance's firmware pin configuration (project.pin_config) as JSON, a C header, a Zephyr overlay skeleton, Rust consts, an ESP-IDF GPIO header, a generic devicetree include or a user template. Pin configuration only; a starting point, never a claim to configure clocks or registers.",
            ),
            entry!(
                FirmwareExport,
                "Write a firmware pin-configuration export to a new file.",
                "Write firmware.export_preview's text atomically to a new file at path. Not a document change.",
            ),
            entry!(
                SetMarking,
                "Set or clear a component draft's display-only 3D marking: text, artwork or polarity marks.",
                "Set or clear a component draft's marking: display-only decals on the 3D model, never in .solidcraft or fabrication output. Items: template text ({mpn}, {designator}, {field:<id>}, {var:lot}), SVG artwork with its licence (packed by SHA-256; no logo you have no right to: a placeholder box marks the user's own), polarity marks, a QR code (code2d: payload template, size_mm, anchor), an electrolytic's µF/V text and stripe. placement.on: model (top marking area), a box face (top, bottom, pos_x, neg_x, pos_y, neg_y) or a library.marking_surfaces anchor (e.g. can_top, pcb_top, sleeve, body); then offset_mm, rotation_deg, scale, mirror, clip and, on a cylinder, wrap {seam_deg, wrap_deg, along_mm, repeat}. finish: laser_etch, laser_etch_metal, ink_white, {ink: {colour}}, {pad_print: {colour}}, engraved. decals: up to four more (items, finish, placement). One undo step at expected_revision; refused whole on any problem.",
            ),
            entry!(
                MarkingSurfaces,
                "List where a package can be marked: the model area, box faces and named anchors.",
                "List where a package draft or published package can be marked, for library.set_marking's placement.on: the model area, the six box faces and its family's named anchors (each with a description, plane or cylinder, and size; a cylinder's circumference and whether its u runs along the axis). Not a document change.",
            ),
            entry!(
                SchematicPdf,
                "Print the schematic as a vector PDF, one page per sheet.",
                "Print the schematic as a vector PDF at path (written atomically, replacing a file there): one page per sheet in page order at its paper size, with the page frame and title block; sheets limits it to a selection (all when empty) and a sheet symbol links to its child sheet's page. Returns the page count. Not a document change.",
            ),
            entry!(
                CheckPartFile,
                "Evaluate a SolidCraft part file at given parameter values and report its convention check.",
                concat!(
                    "Evaluate a SolidCraft part file (path to a .solidcraft design, or builtin: a listed name) at literal values for some of its user parameters ({\"can_height\": {\"mm\": 2.465}}; units mm, deg, count, number) and report the convention check (docs/part-files.md): parameters and values, bodies with the ",
                    sparksmith_core::product_name!(),
                    " material each appearance names, marking surfaces (marking-<name> planes sized by marking_<name>_u/_v), package datums (opening-<name> planes sized by <datum>_u/_v, optional <datum>_r, _depth, _clearance, normal pointing out along the plug's way in; axis-<name> axes, optional <datum>_d), pin1, bounds, timing and part_file.* findings (read, structure, value, feature, seating, material, marking, datum block; origin, no_marking, import, slow advise). Lists the material appearance names. Not a document change."
                ),
            ),
            entry!(
                UsePartFile,
                "Make a SolidCraft part file a package draft's 3D model, at literal parameter values.",
                "Make a SolidCraft part file (path with its licence, or a builtin) a package draft's 3D model at literal parameter values: checked, packed as a solidcraft Model (or the same file's reused) and set as the package's model with the evaluated bounds, marking surfaces and declared datums (the package's, marked as the part file's), in one undo step at expected_revision; refused whole on a blocking finding. Footprint, terminals and keep-outs stay the package's. Returns the outcome and the check report.",
            ),
            entry!(
                AuthorPartFile,
                "Author a bounded SolidCraft part file from a CAD spec, check conventions, and attach it.",
                "Build a deterministic SolidCraft .solidcraft part file from a bounded PartFileSpec (boxes, cylinders, extruded polygons, fillets, chamfers, rectangular patterns, Sparksmith material appearances, marking planes, pin1, opening datums), evaluate Sparksmith conventions, report lead-body binding against the package draft's leads or footprint pads, refuse any blocking findings, and when dry_run is false pack and attach it as the package draft's 3D model in one undo step at expected_revision.",
            ),
            entry!(
                SetPartValues,
                "Set new parameter values for the part file a package draft uses.",
                "Replace the literal values of the part file a package draft uses, re-evaluated and checked, in one undo step at expected_revision; refused whole on a blocking finding. Returns the outcome and the check report.",
            ),
            entry!(
                PartFiles,
                "List the SolidCraft part files this project can place or use.",
                "List the SolidCraft part files this project can place or use (docs/mechanical-parts.md): the built-ins (name, title, summary, designator prefix, kind pads, mechanical or package, parameters with units and defaults, licence) and the project's Models of format solidcraft (model, name, file, licence). Not a document change.",
            ),
            entry!(
                Generators,
                "List generator modules (shipped and embedded) and the project's generated parts; generator: <name> for one in full.",
                "List the generator modules that ship with the program, filtered by generator (a name), family or text: by default each by name, title, families, scopes, version and preset keys (with family or text, also their names); with generator or detail: true in full (module SHA-256, parameters with types, defaults and the project setting that fills them, rules, presets with their values), the modules this project embeds, and its generated parts, each with its part key (module and parameters hashes), result hash, generator version and state: current (the shipped module of its generator is this one or the same version), update_available (a newer version ships: library.generate_part with the same parameters makes the next revision of the part), shipped_older (the shipped version is older; the part is never downgraded), superseded (a newer version already made the next revision of this part) or not_shipped (the embedded copy is the only one). Not a document change.",
            ),
            entry!(
                GeneratePart,
                "Make a part (component or package) with a generator module, e.g. a chip resistor 0603; requires scope and generator or module.",
                "Make a part with a generator module, through library.generate in one undo step at expected_revision: generator (a shipped name) or module (an embedded SHA-256), scope component (component, symbol, package, footprint, binding) or package, an optional preset and params (lengths in integer nm, angles in integer millidegrees; the rest from project settings and the module's defaults). The module is embedded once by hash, so the project reopens without the generator folder; a part the project already holds with the same key, or that the same generator version made from the same parameters, is returned unchanged (created: false). A newer version of the generator that made a part with the same parameters makes the next revisions of the same lineages (replaced names the old root), and the reply carries update, the project.preview_update plan that moves the placed instances (apply it with project.apply_update); an older version is refused (generated.older_version). Refusals name the module's own problems (param.*) or the host's (generator.*); nothing changes.",
            ),
            entry!(
                CreateCustomPackage,
                "Atomically create a linked custom component, symbol, package, footprint and binding from datasheet geometry.",
                "Atomically create five linked drafts (component, symbol, package, footprint and binding) from explicit datasheet terminals, seating-plane lead contacts, nominal and max envelopes, standard pads/slots/holes and custom closed-polygon copper pads (PadShape::Custom with optional paste windows), in one undo step at expected_revision. Fail-closed checks verify mounting style consistency (surface_mount, through_hole, mixed), full terminal landing and pad assignment, contact-to-land registration (within 0.50 mm), courtyard enclosure of max envelope and pads, and draft publish readiness on both dry_run: true and dry_run: false.",
            ),
            entry!(
                BodyFit,
                "A placed part's package and pads by designator; with a generator, the 3D body it makes fitted to those pads, changing nothing.",
                "Describe the placed part designator: its package (terminals, envelope, current model), the other parts that use it, and its footprint's pads in the package's datum frame (mm). With generator (a shipped name), preset and params (integer nm and millidegrees) the generator's package-scope body is evaluated and its leads fitted onto those pads (pins maps a lead to another pad number; tolerance in mm, 0–0.5): the reply is the plan library.make_body applies, accepted only when every lead lands on its pad (the contact on the land, within the middle half across it, plus tolerance) on every footprint the parts use, with each lead's miss, the pads no lead lands, the placement, the body before and after, blocking findings and change counts. missing instead of a generator refuses with that reason. Not a document change.",
            ),
            entry!(
                MakeBody,
                "Give a placed part a generator's 3D body fitted to its existing footprint; every part that uses the package changes.",
                "Make the body library.body_fit plans and apply it through library.replace_body in one undo step at expected_revision: the package's next revision takes only the generator's model, its placement on the pads, its envelope and lead contacts; footprints, bindings and components are republished pinning it, unchanged otherwise, and every placed part that used the package moves to them. sources (the datasheets with the pages read) is recorded with the package and its model as AI-made and unreviewed. Refused, changing nothing, when a lead misses its pad, when a lineage has a draft or a newer revision, or on the generator's own refusal.",
            ),
            entry!(
                PlacePartFile,
                "Place a parametric 3D part such as a nut, standoff, spacer or heatsink on the board.",
                "Place a parametric 3D part (SMD nut or standoff, spacer, heatsink, bracket: path with its licence, builtin or model) on the board at literal parameter values. The file is checked (blocking findings refuse) and evaluated; lands come from lands, lands_from or a built-in's land rules, else none. With pads terminals, each copper land can join a net via the part's symbol on a sheet. bom defaults to true, pick_and_place to having copper lands. The variant (file, values, lands, flags) is reused or made as a component set with a generated footprint and courtyard, and an instance placed with its symbol unit off-sheet, in one undo step at expected_revision. Returns the outcome (PartPlaced: instance, designator, component, created) and the check report.",
            ),
            entry!(
                SetPartFileValues,
                "Give a placed mechanical part new parameter values, pads or BOM flags.",
                "Give a placed mechanical part new literal values (they replace the previous values) and optionally new pads, bom or pick_and_place: re-evaluated and checked, a built-in's lands re-derived (other lands kept), and the instance moved to the variant for them (reused or made), keeping its designator, placement and marking, in one undo step at expected_revision. Returns the snapshot, the outcome and the check report.",
            ),
            entry!(
                InterfacePreview,
                "Preview publishing the board interface: each exported datum unchanged, moved (by how much), reshaped, added or removed.",
                "What interface.publish would change for a linked design: each exported datum in slot order, unchanged, moved (offset in mm and turn), reshaped, added, removed (a linked design feature using it will fail) or with a changed status, with the user's sentence (\"J1 opening, 2 mm along X\"); the revision publishing would record and its hash. path: the published .solidcraft design, whose sidecar says where each datum was (else a change reads only as changed). tier: interface, mechanical (default, or the last published) or full. Not a document change.",
            ),
            entry!(
                InterfacePublish,
                "Publish the board interface: write the .solidcraft design an assembly links and its sidecar, atomically.",
                "Write the board interface at path: a .solidcraft design whose slots carry every exported datum as named reference bodies with stable face names (plus laminate, pads and parts for tier mechanical, the default; all copper for full) and its sidecar <name>.interface.json, both atomically. Records the publish (revision, hash, per-datum hashes) at expected_revision; no undo step, like a save. A stale revision, another board's files there or a broken reference writes nothing. The revision grows only when datums changed. For mechanical and full, published.check is project.export_native's plan check.",
            ),
            entry!(
                AssemblyFollow,
                "Make the board follow a linked design face or length parameter.",
                "body, face, pick: its trace becomes fixed board-sketch geometry to dimension curves to; or board_param, assembly_param. One undo step.",
            ),
            entry!(
                AssemblyPreview,
                "Preview updating the board from the linked design: what moves, what is lost.",
                "Read the linked design at path (linked, or a new place) on a copy: references and board edges, holes and parts that would move, and expect_hash. Not a document change.",
            ),
            entry!(
                AssemblyUpdate,
                "Link the linked design, or update or relink the board from it as previewed.",
                "Read the SolidCraft assembly at path whose component links design (interface.publish's path). None linked: link it. Else apply it at expect_hash, relinking if path moved; one undo step.",
            ),
            entry!(
                AssemblyPorts,
                "List all placed mating ports and compatible port pairs across the multi-board assembly.",
                "Resolve every placed component MatingPort, board mounting hole, and linked mechanical port across the open multi-board project (or an optional named assembly), returning each port's board, refdes, port_id, kind, pin_count, pitch_nm, gender, 3D frame, and compatible port pairs across distinct bodies.",
            ),
            entry!(
                AssemblyCheck,
                "Solve assembly mates with SolidCraft, build the cross-board net graph, and run 3D collision and ERC checks.",
                "Solve the multi-board AssemblySpec through SolidCraftAssemblySolver, build CrossBoardNetGraph (including intra-board Net Ties and cross-board NetBridges), run 3D interconnect and port-keepout collision ERC, and return per-board dof, conflicts, diagnostics, nets, net_bridges, errors and warnings.",
            ),
            entry!(
                AssemblyMate,
                "Add or update a PortRef-anchored mechanical mate between two compatible assembly ports and verify DOF.",
                "Validate semantic port compatibility and add or update a PortRef-anchored AssemblyMate (rigid, coaxial, planar_flush, or slider) with optional offset_nm and rotation_mdeg on the open multi-board project or an explicit .sparksmith / .sparksmith-asm.json path, returning solve DOF and conflict diagnostics.",
            ),
            entry!(
                AssemblyConnect,
                "Add or update a DirectMate, FlexInterconnect (FFC), or CableHarness connection between compatible mating ports.",
                "Validate port compatibility and add or update a direct_mate, flex_interconnect (FFC/FPC ribbon), or cable_harness connection between two ports on the open multi-board project or an explicit path, returning compatibility details and updated cross-board net counts.",
            ),
            entry!(
                AssemblyBridgeNet,
                "Create or update an explicit cross-board NetBridge joining differently named nets across an assembly.",
                "Record an intentional cross-board NetBridge (signal_alias, star_ground, kelvin_sense, shield_bond, or supply_join) joining board_a:net_a and board_b:net_b across a connection on the open multi-board project or an explicit path, and report remaining net-name mismatches.",
            ),
            entry!(
                ViewContext,
                "What the window shows: workspace, PCB view, sheet and the selection with ids.",
                "What the open window shows now: the workspace (component, schematic or pcb), the PCB's view (layout or 3d), the schematic sheet, and the selection as objects with ids and their designators or net names, with the revision. Needs the window (mcp --live); a host without one answers host.unavailable.",
            ),
            entry!(
                ViewSelect,
                "Select and frame objects in the window by id; never the document, no undo step.",
                "Replace the window's selection with the objects named (ids: parts, tracks, vias, fills, keepouts, wires; objects: any finding's object, such as a net, pad or sheet) and frame them, in the shown workspace when it shows them, else in one that does. selection is what view.context shows after the request, selected counts distinct requested objects present, and unselected lists those the workspace did not select. No revision, no undo step, no rebuild. Refused while the person is busy in the window (live.busy).",
            ),
            entry!(
                ViewOpen,
                "Show a workspace: the PCB in layout or 3d, a schematic sheet, or a component draft.",
                "Show workspace component, schematic or pcb; view layout or 3d for the PCB, sheet for the schematic, definition (a draft's lineage) for the Component editor. Answers what the window then shows, as view.context. No revision, no undo step, no rebuild. Refused while the person is busy in the window (live.busy).",
            ),
            entry!(
                ViewRenderSnapshot,
                "Render an offscreen PNG snapshot of the PCB (layout, floorplan or 3D) or schematic view.",
                "Render an offscreen PNG image of workspace pcb (mode layout, floorplan or 3d; camera top, bottom, iso or current) or schematic at width_px by height_px (clamped to 64..=1280 pixels). Read-only; takes no revision or undo step. A host without offscreen snapshot support answers host.unavailable.",
            ),
            entry!(
                InspectModelFile,
                "Read a STEP, GLB or .solidcraft model file and report its bodies, materials and bounds.",
                "Read a STEP AP214/242, GLB or .solidcraft model file and report its bodies (keys, source colours, glTF materials), bounds and whether it has textures, for the import wizard's explicit mapping. Not a document change.",
            ),
            entry!(
                KicadRead,
                "Read a KiCad project attached to this session, by its title, into tables and a handle.",
                "Reads the board, project file and schematic sheets of a KiCad project the host attached (by its title, never a path) once, and answers a handle with its sheets, symbols, footprints, the distinct parts they are with their uses, nets, rules and what it did not understand. The session keeps at most 4 reads and 64 MiB of their files; a newer read releases the oldest, kicad.build releases its own, and all go with the session.",
            ),
            entry!(
                MatchGenerators,
                "Which shipped generator presets make a package, each with why it fits or not.",
                "Every shipped preset against what is given of a package: its lands (footprint-local pads, as kicad.read's parts give them), terminal count, pitch, package name, part number and designator prefix, each left out at will. Each preset says whether it fits and why; with lands, the preset an import would choose.",
            ),
            entry!(
                CompareLands,
                "A footprint's lands against the numbers its land pattern states, each value ok or not.",
                "A footprint draft's or revision's lands against what a land pattern states: each terminal land's size, the pitch, the row span (centre to centre of opposite rows), the exposed pad's size and the land count, each with its tolerance (exact to 1 µm when left out). Lengths are given as the surface takes them: millimetres, or text with a unit such as \"0.5mm\" or \"500um\". Answers each stated value with what was built, ok or not, in words such as \"Exposed pad 1.7 × 1.7 mm built, 1.68 × 1.68 mm stated\". The footprint model has no exposed or thermal pad kind, so the exposed pad is the largest land with at least 4 times the next one's area; `exposed_by` and `exposed_words` say so.",
            ),
            entry!(
                ValueOnPage,
                "Whether a value is printed on the page of an attached document it is cited to.",
                "Finds every number on the cited page of a document attached to this session equal to the value (a decimal comma reads as a point; a number inside another word does not count), with the words around it and whether the unit given follows. A value that is the min, nom or max of a table row (three ascending numbers apart by spaces, as \"1.63 1.68 1.73\") or the low or high end of a printed range (\"1.63–1.73\"), or lies between, matches too; each match says its kind (exact, min, nom, max, in_range), and a row or range counts with its unit when the page prints the unit, as in a column heading. Not found on that page, it names the other pages that print it, and says when the page has no text or under 300 characters (`page_text` none or sparse, as a drawing with no text layer), so the value is unverified there rather than wrong. No model.",
            ),
            entry!(
                ComparePins,
                "A pinout's rows against a package's terminals: each missing, extra or duplicated number named.",
                "The pin rows of a pinout document (one given, or the working document of assist.pinout_edit) in one package variant against the terminals of a package draft or revision, by number as printed (01 is not 1): the rows and numbers counted against the terminals, each terminal no row numbers, each number the package lacks and each number given twice, with the rows that give them, and rows with no number in the variant. Answers in words such as \"Number 17 (row ‘r17’) is not a terminal of the package.\". No model.",
            ),
            entry!(
                ExplainRules,
                "Each pin rule's own verdict on a made selection, through the rules panel's explain pipeline.",
                "Resolves a made case (select: functions made active by pin and label, every other pin at its default; empty: nothing selected) for a pinout document (as the new part it would make, nothing stored; the working document of assist.pinout_edit when none is given) or a component draft or revision, and answers each rule's own verdict or failure with the resolution's conflicts, requirements, notes and rule failures. The same pipeline as the part editor's rules panel. No model.",
            ),
            entry!(
                RuleSweep,
                "What each pin rule blocks over every function and pair, and whether it cites a source.",
                "Makes every function that is not its pin's default active alone, then every pair of them on two pins, and lists per rule the functions and pairs it forbids that it does not forbid with nothing selected, whether it cites a source, and where it failed. Pairs the declarations refuse (capacity, excludes) are counted apart. Bounded to 100000 pairs and 1000000000 rule operations (targets); a sweep that stops short says after how many pairs and before which. Reads a pinout document, the working one, or a component draft or revision; changes nothing. No model.",
            ),
            entry!(
                KicadCompare,
                "Compare a footprint of the project with a read KiCad part's copper: identical, or what differs.",
                "A footprint revision of this project's library against a kicad.read part's lands: paired land by land in the frame that fits them best, then each pad's place (within a nanometre), shape, kind, hole and turn. Answers identical, or each difference in a sentence.",
            ),
            entry!(
                KicadBuild,
                "Build this session's project from a KiCad read, each part made as chosen.",
                "Replaces the session's project with the one the kicad.read handle holds: board, copper, schematic and rules, on the fab profile given (else a new board's). Each part is made as chosen (auto, its source's own lands, or a shipped preset); a part not named is made as the import decides. The read is released.",
            ),
            entry!(
                DocumentText,
                "Read the text of pages of a document attached to this run, by its title.",
                "The text taken from pages of a document the host attached to this session (an assistant run's datasheets), each marked === page N ===: every page, or pages such as 3-5 or 1, 4. By title, never by path; a session without attached documents refuses it.",
            ),
            entry!(
                ReviewReport,
                "Build the review report of a plugin run from its ledger, for library.review_check.",
                "The review report of a run's part from its ledger ({\"$ref\": \"ledger:\"} in a plugin run): one value for each answered decision read off a page, with its document, page, location, confidence and, in its note, the decision's id, method and checks; an open question for each decision a person checks first (what they set, what no check bore out, what the samples did not agree on), and these lead. Nothing is read again or added. Not a document change.",
            ),
            entry!(
                DocumentPage,
                "See one page of a document attached to this run, rendered as an image.",
                "One page of an attached document rendered as a PNG (drawings, pin diagrams and land patterns are not in the text), for a model declared with vision; a run may view a limited number of pages.",
            ),
            entry!(
                FolderList,
                "List files and subdirectories inside folders granted to this session.",
                "Walks granted attached folders up to max_depth (default 4, max 8) and returns sorted relative paths, sizes and file categories. Refuses any path outside the granted folders.",
            ),
            entry!(
                FolderSearch,
                "Search text files inside folders granted to this session for a substring.",
                "Searches UTF-8 text files inside granted attached folders (skipping binary files and .git/target/node_modules) and returns matching file paths, line numbers and snippets. Refuses any path outside the granted folders.",
            ),
            entry!(
                FileRead,
                "Read a bounded slice of lines from a text file inside a granted folder.",
                "Reads lines [start_line..start_line+max_lines) from a UTF-8 text file inside a granted attached folder (capped at 64 KiB). Refuses paths outside granted folders, rejects binary files, and directs PDF files to assist.document_text/assist.document_page.",
            ),
            entry!(
                PinoutEdit,
                "Build a working pinout document in chunks behind a handle; the project does not change.",
                "Set the working pinout document's header fields (format, device, variants), upsert peripherals and rules by label and pin rows by row key (at most 40 rows a call), remove rows or rules; clear starts over, new starts another document. All or nothing. Answers with the handle, the counts and per variant the pin numbers still missing. The handle lasts as long as the session.",
            ),
            entry!(
                PinoutRows,
                "Read a run of the working pinout document's rows: key, name, function labels and default.",
                "From row `from` (1-based, in the document's order), `count` rows (at most 40 a call) of the working pinout document: each row's place, key, name, function labels and default, and how many rows the document has. Changes nothing.",
            ),
            entry!(
                WorkingPreview,
                "Preview importing the working pinout document: changes, findings, review items and rule checks.",
                "library.pinout_preview of the working pinout document (a document given replaces it) on target {target: new, name} or {target: draft, id}: change counts, findings, review items and each rule's evaluation, and the base assist.pinout_apply imports by. Changes nothing in the project.",
            ),
            entry!(
                WorkingApply,
                "Import exactly the working pinout document last previewed, as one undo step.",
                "library.pinout_apply of the working pinout document as it was last previewed, by that preview's base (leave base out, or give it exactly; a rounded number is refused): one undo step, imported rows unreviewed. Refused when the working document changed since the preview.",
            ),
            entry!(HelpSearch, "Find help by words and kind.", "Search offline help by title, summary, id and keywords. An empty text lists the index."),
            entry!(HelpTopic, "Read the facts, examples and text of a help topic.", "Read one stable help id. budget_bytes bounds the excerpt; next requests the remaining blocks."),
            entry!(
                Workflows,
                "List the workflows this host offers: refined processes for a request, with their inputs.",
                "The workflows the host lent this session (shipped and the person's own), ranked by text against each one's title, summary and example requests: id, version, title, summary, intents, inputs and, with unavailable, those that cannot run here and why. Not a document change.",
            ),
            entry!(
                StepResult,
                "Answer the workflow step you are working on; the answer is checked against the step's output.",
                "End the open model step of a workflow run with its answer, an object with the fields of the step's output. Answers accepted, or the problems by field (each a pointer into result) with an example; fix them and answer again. A session with no open step refuses it. Not a document change.",
            ),
            entry!(
                WorkflowStart,
                "Start a WASM workflow run and advance to the first model, decision or item yield.",
                "Start a shipped or user WASM workflow on this session using your own agent tokens. Deterministic front-door calls, document reads and checks run automatically; returns run_id and the first needs_model, needs_decision, needs_item, done or failed outcome.",
            ),
            entry!(
                WorkflowSubmit,
                "Submit an answer for a yielded workflow step and advance to the next yield or completion.",
                "Validate and deliver an answer (model JSON, decision choice or item action/values) to the active run_id. Invalid answers are rejected with field problems without advancing the run; valid answers advance deterministically to the next yield or done.",
            ),
            entry!(
                WorkflowStatus,
                "Inspect the current yielded step or completion outcome of an active workflow run.",
                "Return the current needs_model, needs_decision, needs_item, done or failed outcome for run_id without advancing or mutating the workflow state.",
            ),
            entry!(
                Offer,
                "Offer a workflow in the chat as one card with every input the conversation gives; the person accepts and continues, or just chats.",
                "Show the workflow's card in the window's chat: its title and summary, why it fits (one sentence), the inputs given (each checked against the workflow's input, changed in place by the person; the latest files the person attached fill its files inputs) and an inline field for each required one still missing. Answers the card's id and the missing inputs; the person's answer comes as their next message. Nothing starts until they choose Accept and continue. Not a document change; a host without a window answers host.unavailable.",
            ),
            entry!(
                AskPerson,
                "Ask the person what you need to know, as one card of questions in the chat; their answers are the reply.",
                "Show one card of questions in the window's chat and wait for the person. Each question has an id, a short title, the question in plain words (text) and a type: single (options, each with value, title and a short plain about; one recommended), multiple (options; recommended values), number (unit, min, max, recommended) or text (recommended). Recommended values are chosen until the person changes them. The reply is the card's id and answers by question id; or said, when the person answered in their own words in the chat; or skipped, when they left it to you: choose sensibly and say what you chose. Not a document change; a host without the window's chat answers host.unavailable.",
            ),
            entry!(
                TurnBegin,
                "Open a turn: calls naming its handle in turn undo as one step under label.",
                "Open a turn and return its handle. Every call whose envelope names it in turn joins one undo step that reads label; an edit by anyone else in between splits it. Not a document change.",
            ),
            entry!(
                TurnEnd,
                "Close a turn.",
                "Close the turn turn and report its handle and label. Not a document change.",
            ),
            entry!(
                RouteConnect,
                "Route one single-ended net or differential pair by goal with zero coordinates, as one undo step.",
                "Run topological A* over the per-layer space model, extract clearance-inset funnel waypoints, and realize copper strictly through the push-and-shove router as one undo step. Returns structured cut and blocker diagnostics when blocked; supports dry_run.",
            ),
            entry!(
                Unroute,
                "Remove unlocked routed tracks and vias for named nets, a pair, explicit ids, or the whole board, as one undo step.",
                "Delete unlocked routed copper matching the selection in one undo step while keeping locked tracks and vias intact; supports dry_run.",
            ),
            entry!(
                Autoroute,
                "Autoroute open connections on the board in one undo step using negotiated topological routing and push-and-shove realization.",
                "Load the named routing profile from library/routing/, run PathFinder negotiated congestion over the per-layer space model (honoring differential pairs first and net-class layer/via rules), realize copper strictly through the push-and-shove router with selective rip-up and reroute, refill stale pours when enabled, and commit as one undo step. Supports dry_run and returns per-net stats, cuts, and findings diff.",
            ),
            entry!(
                RouteReport,
                "Report per-net routing status, layers, wirelength, vias, detour factors, and remaining open connections.",
                "Inspect the board's current routing completion and per-net statistics without modifying the document.",
            ),
            entry!(
                PlanGet,
                "Read the floorplan per layer with resolved coordinates, edges, locks, areas, corridors, power rails and intents.",
                "Inspect the board's staged floorplan in full structured JSON or compact text encoding, optionally filtered to specific copper layers, without modifying the document.",
            ),
            entry!(
                PlanDiff,
                "Compare the floorplan between two session revisions and return row-by-row changes.",
                "Compute a structured row-by-row diff of the floorplan between from_revision and to_revision (defaulting to the current revision), including corners whose resolved coordinates moved on board outline edits.",
            ),
            entry!(
                NetProfiles,
                "Derive per-net and differential-pair electrical profiles, provenance bases and unknowns.",
                "Compute net and differential-pair electrical profiles from active pin functions, declared pin ratings, typed interfaces, net classes, confirmed per-net overrides, ties and stackup impedance without modifying the document. Filter by net ids or set unknowns_only to inspect missing facts.",
            ),
            entry!(
                PlanNotes,
                "Evaluate floorplan notes (widths, room, crossings, fill, returns, power, length and height).",
                "Evaluate the nine deterministic floorplan note categories against rules, net profiles and physical board obstacles without modifying the document. Pass proposal to evaluate on a proposal's fork candidate, only_short to filter to shortfalls, or encoding: compact for a concise line summary.",
            ),
            entry!(
                PlanPlace,
                "Compute and commit legal board placement from floorplan areas, rough positions and intents.",
                "Run the deterministic constraint placer over floorplan areas, rough positions and placement intents, honouring courtyards, SMD pads, corridors, keepouts, board edges and locked placements. Pass explicit poses to commit a chosen sampled option atomically; with dry_run: true returns the plan without modifying the board.",
            ),
            entry!(
                PlanApplyOption,
                "Atomically validate and commit verified placement poses from a sampled option.",
                "Validate that every submitted pose is unlocked, finite, and free of courtyard or SMD-pad overlaps, then commit all moves and placements in one undo step without re-running rough placement.",
            ),
            entry!(
                BlockArrange,
                "Arrange a functional block's passives and support parts tightly around its anchor.",
                "Solve tight, collision-free relative poses for decoupling capacitors, ESD diodes, series resistors, inductors, and support parts around a functional block's anchor and commit them in one undo step.",
            ),
            entry!(
                PlanSuggest,
                "Generate fork-verified floorplan proposals for narrow corridors and overlapping rough parts.",
                "Inspect the floorplan deterministically for clear fixable bottlenecks (narrow corridors and rough positions overlapping placed courtyards) and return fork-validated ProposeRequests ready to submit via plan.propose without modifying the document.",
            ),
            entry!(
                PlanSamplePlacements,
                "Sample Top-3 diverse, legally placed board options using L5 flow-matching placement.",
                "Evaluate a deterministic batch of 32..=64 flow-matching placement trajectories, strictly preserving all locked placements and floorplan anchors, legalize top diverse candidates through plan.place, score each via plan.notes, HPWL, airwire crossings and spacing, and return up to three distinct options (Compact Routing, Thermal Spread, Balanced) without modifying the document.",
            ),
            entry!(
                BomSupplyStatus,
                "Join BOM lines with live or cached supply quotes and compute exact 1/10/100/1000 cost rollups.",
                "Join the project BOM with the host's supply source (or run offline when none is configured) to compute exact integer-micro unit and extended costs across build quantities [1, 10, 100, 1000], unpriced counts, stock shortfalls, lifecycle warnings, and cache staleness. Never modifies the document or persists quotes.",
            ),
            entry!(
                BomSuggestAlternates,
                "Suggest footprint-, pin-, and electrically-verified alternate parts for a BOM line.",
                "Search the project and local library sources for candidate replacements for a BOM line, instance, or Part, verify every candidate through Engine::fork(), substitute_fit(), and fields::satisfies(), and return only verified compatible alternates enriched with optional supply quotes, ready for instance.assign_part or variant.set_part.",
            ),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

/// The module the entry `name` is declared in: a request's, an
/// operation's or a query's. None for a name no declaration has, which no
/// grant reaches.
fn module_of(name: &str) -> &'static str {
    Request::ENTRIES
        .iter()
        .chain(Operation::entries())
        .chain(Query::ENTRIES)
        .find(|decl| decl.name == name)
        .map_or("", |decl| decl.module)
}

impl Request {
    /// [`Request::catalog`], generated once.
    pub fn catalog_shared() -> &'static [CommandInfo] {
        static CATALOG: std::sync::OnceLock<Vec<CommandInfo>> = std::sync::OnceLock::new();
        CATALOG.get_or_init(Request::catalog)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct CommandInfo {
    pub id: &'static str,
    /// A short name for people (the MCP tool `title`).
    pub title: &'static str,
    /// One line: what the command is for, without the detail.
    pub summary: &'static str,
    pub description: &'static str,
    pub class: Class,
    /// Whether it can name a path, which makes it at least Ask: its
    /// parameters hold a [`FilePath`] ([`Request::paths`]).
    pub takes_path: bool,
    pub params: Value,
    /// Its declaration beside [`Request`].
    #[serde(skip)]
    pub decl: Option<&'static sparksmith_core::permission::EntryDecl>,
}

/// A headless editing session: one engine, the current file path and the
/// library sources.
/// The file a host lends with its engine ([`Session::lend_file`]).
#[derive(Clone, Debug)]
pub struct HostFile {
    /// The host's file, which requests that name none (`project.save`) use.
    pub path: Option<PathBuf>,
    /// What that file held when the host opened or last saved it.
    pub identity: Option<sparksmith_io::DiskIdentity>,
    /// The copy a refused save of the host's document left.
    pub unsaved: Option<sparksmith_io::UnsavedCopy>,
    /// The engine revision the host's file (or its new project) holds, as
    /// the host recorded it when it opened, started or saved; `None` when
    /// no revision is. An edit past it is unsaved work, compared with the
    /// engine itself when a request would replace the document, so an edit
    /// the host has not looked at yet is never taken for saved (review
    /// finding 17).
    pub kept: Option<u64>,
    /// The host is opening, saving or asking about a file itself.
    pub busy: bool,
    /// Whether the lent single-board engine completely represents the file
    /// container on disk. When `false` (multi-board project, custom board
    /// display name, non-default board slug, embedded assemblies,
    /// mechanicals, extensions, or extra container entries), hosted
    /// `project.save` is refused before any disk I/O so container metadata
    /// cannot be dropped.
    pub container_complete: bool,
    /// Active board slug in a multi-board/container workspace, if known to
    /// the host (used to bind live document identity across board switches).
    pub board_id: Option<String>,
}

impl Default for HostFile {
    fn default() -> Self {
        Self {
            path: None,
            identity: None,
            unsaved: None,
            kept: None,
            busy: false,
            container_complete: true,
            board_id: None,
        }
    }
}

/// What a session lent with [`Session::lend_file`] did to the host's file.
/// The host takes each on with the engine it gets back: path, saved state
/// and recovery identity change together with the document.
#[derive(Clone, Debug, PartialEq)]
pub enum FileChange {
    /// `project.open`: the engine holds this file's document at
    /// `revision`, history cleared.
    Opened {
        path: PathBuf,
        identity: sparksmith_io::DiskIdentity,
        revision: u64,
        /// Full decoded multi-board container when opening a multi-board
        /// `.sparksmith` file in a hosted session (`ASM-1`), so the host builds
        /// its multi-board workspace with all sibling boards and assemblies.
        multi_board: Option<Box<sparksmith_core::format::MultiBoardFile>>,
    },
    /// `project.new`: a new project at `revision`, which no file holds.
    New { revision: u64 },
    /// `project.save`: the document at `revision` is in this file (on a
    /// conflict, the new file that kept it).
    Saved {
        path: PathBuf,
        identity: sparksmith_io::DiskIdentity,
        revision: u64,
    },
    /// `project.save` was refused because another program has the file
    /// open; the document's copy, if one could be written.
    Refused {
        unsaved: Option<sparksmith_io::UnsavedCopy>,
    },
}

/// A host's lend in progress.
struct Hosting {
    /// The host takes file changes ([`Session::lend_file`]).
    adopts: bool,
    /// The revision a file (or a new project) holds, if any: an edit past
    /// it is unsaved work.
    kept: Option<u64>,
    busy: bool,
    container_complete: bool,
    board_id: Option<String>,
    changes: Vec<FileChange>,
}

/// A test's one-shot hook at an interface boundary.
#[cfg(test)]
type TestHook = Box<dyn FnOnce() -> crate::Result<()> + Send>;

pub struct Session {
    /// One-shot boundary hook owned only by the test's session.
    #[cfg(test)]
    after_interface_read: Option<TestHook>,
    /// One-shot hook run after a publish staged its native design, before
    /// it is put in place (a concurrent writer's window).
    #[cfg(test)]
    after_interface_stage: std::sync::Mutex<Option<TestHook>>,
    /// A test's check of the interface design against the board plan, in
    /// place of the build's own.
    #[cfg(test)]
    interface_check: Option<sparksmith_solidcraft::export::Check>,
    engine: Engine,
    path: Option<PathBuf>,
    /// What `path` held when this session opened or last saved it: a save
    /// there replaces it only while it still does (review finding 9).
    disk: Option<sparksmith_io::DiskIdentity>,
    /// The copy a refused save of this document left.
    unsaved: Option<sparksmith_io::UnsavedCopy>,
    /// Set while a host lends its engine: who owns the file lifecycle.
    hosting: Option<Hosting>,
    /// The project this session started (`project.new`, or the host's New
    /// made for it, [`Session::started_new`]) as it was then: a KiCad build
    /// may fill it while nothing but its library changed since.
    started: Option<sparksmith_core::Document>,
    sources: sources::Sources,
    /// Set while [`Session::respond`] runs a request: mutations answer
    /// without building the snapshot.
    compact: bool,
    /// Set by the front door for each call: the caller is an agent, whose
    /// parts are placed on the page ([`Session::hosted_operation`]).
    pub(crate) on_page: bool,
    baseline: Option<reply::Baseline>,
    /// Help read from an explicit library or by a session without an engine context.
    help_index: std::sync::OnceLock<std::result::Result<sparksmith_core::help::Index, String>>,
    help_search: std::sync::OnceLock<std::result::Result<sparksmith_help_search::Search, String>>,
    /// The shipped library, when the host gives it (else located).
    shipped: Option<sparksmith_io::shipped::ShippedLibrary>,
    /// Optional explicit Hub generator mirror directories (else discovered
    /// under `<cache>/registry/origins/*/generators/`).
    hub_generator_dirs: Option<Vec<PathBuf>>,
    /// Attached documents and working pinout documents (`assist.*`).
    assist: assist::Assist,
    /// Attached KiCad projects and what was read of them (`kicad.*`).
    kicad: kicad::Kicad,
    /// The turns open in this session.
    pub(crate) turns: turns::Turns,
    /// The shipped generators' descriptions, once read (`library.search`'s
    /// generic parts).
    descriptions: std::sync::OnceLock<Vec<generators::v1::Description>>,
    /// The online registry the host installed (`online::OnlineSource`).
    online: Option<std::sync::Arc<dyn online::OnlineSource>>,
    /// The supply-chain quote source the host installed (`SupplySource`).
    supply: Option<std::sync::Arc<dyn sparksmith_core::bom::supply::SupplySource>>,
    /// Optional compute backend for `plan.sample_placements` (desktop `wgpu`
    /// GPU compute with automatic pure-Rust CPU fallback).
    flow_backend:
        Option<std::sync::Arc<dyn sparksmith_core::plan::sample::FlowStepBackend + Send + Sync>>,
    /// The document states this session answered at, which a caller's
    /// stale edit can be rebased from (`rebase`).
    seen: rebase::Seen,
    /// Per-revision project snapshots retained for `plan.diff`.
    plan_history: plan::RevisionSnapshots,
    /// A `library.generate_part` prepared off the host's thread
    /// ([`Session::prepare_generate`]), taken by the call with the same
    /// parameters at the same revision.
    prepared: Option<generators::Prepared>,
    /// A `layout.autoroute` plan computed off the host's thread
    /// ([`Session::stage_autoroute_plan`]), taken by the call at the same revision.
    staged_autoroute: Option<(u64, sparksmith_core::layout::autoroute::AutoroutePlan)>,
    /// Most recent `plan.sample_placements` result cached by document revision
    /// so `plan.apply_option { option_id }` can commit exact verified poses
    /// without requiring callers to echo large pose lists back over MCP.
    pub(super) last_sampled_placements:
        Option<(u64, sparksmith_core::plan::sample::SamplePlacementsResult)>,
    /// Last live document identity observed on this session (`Some("")` after a
    /// host board/project switch before the client reads the new board).
    live_document: std::sync::Mutex<Option<String>>,
}

/// A test fixture, never in the product: a session on the core's fixture
/// engine ([`Engine::default`]).
#[cfg(any(test, feature = "test-fixtures"))]
impl Default for Session {
    fn default() -> Self {
        Self::fixture(Engine::default())
    }
}

impl Session {
    /// A session with an explicit, isolated four-worker test runtime. Its
    /// engine and all forks share that pool; production constructors retain
    /// the process-wide runtime unless a host explicitly injects another.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn fixture(mut engine: Engine) -> Self {
        engine.set_generators(generators::fixture_runtime());
        Self::new(engine)
    }

    pub fn new(engine: Engine) -> Self {
        Self::with_sources(engine, sources::Sources::default())
    }
    /// A session with the given library sources, e.g.
    /// [`sources::Sources::from_env`].
    pub fn with_sources(engine: Engine, sources: sources::Sources) -> Self {
        let mut plan_history = plan::RevisionSnapshots::default();
        plan_history.keep(
            engine.opening(),
            engine.revision(),
            std::sync::Arc::clone(engine.project_arc()),
        );
        Self {
            #[cfg(test)]
            after_interface_read: None,
            #[cfg(test)]
            after_interface_stage: std::sync::Mutex::new(None),
            #[cfg(test)]
            interface_check: None,
            engine,
            path: None,
            disk: None,
            unsaved: None,
            hosting: None,
            started: None,
            sources,
            compact: false,
            on_page: false,
            baseline: None,
            help_index: Default::default(),
            help_search: Default::default(),
            shipped: None,
            hub_generator_dirs: None,
            assist: assist::Assist::default(),
            kicad: kicad::Kicad::default(),
            turns: turns::Turns::default(),
            descriptions: std::sync::OnceLock::new(),
            online: None,
            supply: None,
            flow_backend: None,
            seen: rebase::Seen::default(),
            plan_history,
            prepared: None,
            staged_autoroute: None,
            last_sampled_placements: None,
            live_document: std::sync::Mutex::new(None),
        }
    }
    /// A session without a project of its own, for a host that only lends
    /// it engines ([`Session::lend`]) or forwards its calls to an open
    /// window ([`Engine::placeholder`]).
    pub fn lending() -> Self {
        Self::new(Engine::placeholder())
    }
    pub fn sources(&self) -> &sources::Sources {
        &self.sources
    }
    /// The library sources, to take what a change in a mirror made
    /// ([`sources::Sources::take_changed`]).
    pub fn sources_mut(&mut self) -> &mut sources::Sources {
        &mut self.sources
    }
    /// Replace the library sources: a host's mirror of the person's.
    pub fn set_sources(&mut self, sources: sources::Sources) {
        self.sources = sources;
    }
    /// Install an optional flow-placement compute backend (e.g. desktop `wgpu`
    /// GPU adapter with CPU fallback) for `plan.sample_placements`.
    pub fn set_flow_backend(
        &mut self,
        backend: Option<
            std::sync::Arc<dyn sparksmith_core::plan::sample::FlowStepBackend + Send + Sync>,
        >,
    ) {
        self.flow_backend = backend;
    }
    /// Stage an off-thread `AutoroutePlan` computed at `revision` so the next
    /// `layout.autoroute` call at that exact revision commits immediately without
    /// blocking the caller thread.
    pub fn stage_autoroute_plan(
        &mut self,
        revision: u64,
        plan: sparksmith_core::layout::autoroute::AutoroutePlan,
    ) {
        self.staged_autoroute = Some((revision, plan));
    }
    /// Whether an off-thread `AutoroutePlan` is currently staged for `revision`.
    pub fn has_staged_autoroute(&self, revision: u64) -> bool {
        self.staged_autoroute
            .as_ref()
            .is_some_and(|(rev, _)| *rev == revision)
    }
    /// Consume a staged `AutoroutePlan` if it matches `revision`.
    pub(super) fn take_staged_autoroute(
        &mut self,
        revision: u64,
    ) -> Option<sparksmith_core::layout::autoroute::AutoroutePlan> {
        let matches = self
            .staged_autoroute
            .as_ref()
            .is_some_and(|(rev, _)| *rev == revision);
        if matches {
            self.staged_autoroute.take().map(|(_, plan)| plan)
        } else {
            self.staged_autoroute = None;
            None
        }
    }
    pub fn engine(&self) -> &Engine {
        &self.engine
    }
    /// The engine, for the front door's undo groups.
    pub(crate) fn engine_mut(&mut self) -> &mut Engine {
        &mut self.engine
    }
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Active board slug lent by the host, falling back to the document's
    /// container active board or production board ID when present.
    pub fn board_id(&self) -> Option<&str> {
        if let Some(board) = self
            .hosting
            .as_ref()
            .and_then(|h| h.board_id.as_deref())
            .filter(|id| !id.is_empty())
        {
            return Some(board);
        }
        if let Some(container) = self.engine.project().container_state()
            && !container.active_board_id.is_empty()
        {
            return Some(container.active_board_id.as_str());
        }
        self.engine
            .project()
            .production
            .board_id
            .as_deref()
            .filter(|id| !id.is_empty())
    }

    /// Record that the live channel observed `document_id`.
    pub(crate) fn observe_live_document(&self, document_id: &str) {
        *self
            .live_document
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(document_id.to_owned());
    }

    /// Whether the live channel previously observed a different document (or a
    /// host board/project switch occurred since the last observation).
    pub(crate) fn live_document_mismatch(&self, current: &str) -> bool {
        self.live_document
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_deref()
            .is_some_and(|observed| observed != current)
    }

    /// Mark that the active project or board changed in the host window:
    /// clears rebase history and compact reply baseline, and requires a live
    /// client to observe the new document before mutating it.
    pub fn note_live_document_changed(&mut self) {
        self.seen = rebase::Seen::default();
        self.baseline = None;
        self.last_sampled_placements = None;
        *self
            .live_document
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(String::new());
    }

    /// Look up the `(label, mark)` for an open turn `id`, so an off-thread
    /// worker commit on the host engine can continue the same undo group.
    pub fn turn_group_state(
        &self,
        id: &str,
    ) -> Option<(String, Option<sparksmith_core::GroupMark>)> {
        self.turns
            .admit(id, "project.apply")
            .ok()
            .map(|admitted| (admitted.label, admitted.mark))
    }

    /// Record the updated [`sparksmith_core::GroupMark`] for an open turn `id`
    /// after an off-thread worker commit closed its undo group on the host engine.
    pub fn record_turn_group_mark(&mut self, id: &str, mark: Option<sparksmith_core::GroupMark>) {
        self.turns.ran(id, mark);
    }

    /// Run `f` on this session over a host's own engine (a fork, for
    /// work that never touches the host's file), then hand the engine back,
    /// its revision and undo history moved on by whatever `f` did. `path`
    /// is the host's file, for paths relative to it. Opening, starting or
    /// saving a project is refused: a host that owns a file lends it with
    /// [`Session::lend_file`].
    pub fn lend<R>(
        &mut self,
        engine: &mut Engine,
        path: Option<&Path>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let file = HostFile {
            path: path.map(Path::to_path_buf),
            ..HostFile::default()
        };
        self.lend_inner(engine, &file, false, f).0
    }

    /// Like [`Session::lend`], carrying the host's [`HostFile`] metadata (such
    /// as `path` and active `board_id`) without allowing whole-file lifecycle
    /// changes.
    pub fn lend_readonly<R>(
        &mut self,
        engine: &mut Engine,
        file: &HostFile,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.lend_inner(engine, file, false, f).0
    }

    /// [`Session::lend`] for a host that owns the document's file (the
    /// desktop window): `project.open`, `project.new` and `project.save`
    /// run on its engine and come back as [`FileChange`]s, which the host
    /// takes on together with the engine, so its file, saved state and
    /// recovery follow the document (review finding 8). Opening or
    /// starting a project while the host holds unsaved work, and any of
    /// the three while it runs a file operation of its own, is refused.
    pub fn lend_file<R>(
        &mut self,
        engine: &mut Engine,
        file: &HostFile,
        f: impl FnOnce(&mut Self) -> R,
    ) -> (R, Vec<FileChange>) {
        self.lend_inner(engine, file, true, f)
    }

    fn lend_inner<R>(
        &mut self,
        engine: &mut Engine,
        file: &HostFile,
        adopts: bool,
        f: impl FnOnce(&mut Self) -> R,
    ) -> (R, Vec<FileChange>) {
        std::mem::swap(&mut self.engine, engine);
        self.path = file.path.clone();
        self.disk = file.identity;
        self.unsaved = file.unsaved.clone();
        self.hosting = Some(Hosting {
            adopts,
            kept: file.kept,
            busy: file.busy,
            container_complete: file.container_complete,
            board_id: file.board_id.clone(),
            changes: Vec::new(),
        });
        let result = f(self);
        let changes = self.hosting.take().map(|h| h.changes).unwrap_or_default();
        std::mem::swap(&mut self.engine, engine);
        (result, changes)
    }

    /// Refuse a file lifecycle request (`replaces` the document: open or
    /// new) the lending host could not take on.
    fn host_allows(&self, replaces: bool) -> Result<()> {
        let Some(hosting) = &self.hosting else {
            return Ok(());
        };
        let refuse = |why: &str| Err(sparksmith_io::Error::Invalid(why.to_owned()).into());
        if !hosting.adopts {
            return refuse(
                "This session works on a copy of the project; it cannot open, start or save a project.",
            );
        }
        if hosting.busy {
            return refuse(
                "The window is asking about a file, or opening or saving one: answer the question open in the window, then ask again.",
            );
        }
        if !replaces && !hosting.container_complete {
            return refuse(
                "This project holds multi-board or container metadata that a single-board hosted save cannot preserve; use the desktop File menu instead. Nothing was changed.",
            );
        }
        if replaces && hosting.kept.is_none_or(|kept| !self.engine.still_at(kept)) {
            return refuse(
                "The open project has unsaved changes, which opening or starting another project would lose. Save it first (project.save), or ask the person to do it.",
            );
        }
        Ok(())
    }

    /// The host started a new project for this session's caller (the
    /// person answered the host's own New, asked on the caller's behalf):
    /// `document` is that project as it was made.
    pub fn started_new(&mut self, document: sparksmith_core::Document) {
        self.started = Some(document);
    }

    /// Whether the open project is the one this session started, changed
    /// in nothing but its library, its drafts and the ids they took since:
    /// what a run's own parts make, which a build into it keeps.
    fn started_untouched(&self) -> bool {
        let Some(started) = &self.started else {
            return false;
        };
        let now = self.engine.document();
        let mut project = (*now.project).clone();
        project.library = started.project.library.clone();
        project.next_id = started.project.next_id;
        project.next_definition_id = started.project.next_definition_id;
        project == *started.project
    }

    fn host_changed(&mut self, change: FileChange) {
        if let Some(hosting) = &mut self.hosting {
            hosting.kept = match &change {
                FileChange::Opened { revision, .. }
                | FileChange::New { revision }
                | FileChange::Saved { revision, .. } => Some(*revision),
                // Nothing was written: what the file holds is unchanged.
                FileChange::Refused { .. } => hosting.kept,
            };
            if matches!(change, FileChange::Opened { .. } | FileChange::New { .. }) {
                hosting.container_complete = true;
                hosting.board_id = None;
            }
            hosting.changes.push(change);
        }
    }

    /// Execute one typed request as the operator, answering with the whole
    /// document state: a call through the front door
    /// ([`crate::front::Surface::call`]).
    pub fn execute(&mut self, request: Request) -> Result<Value> {
        use crate::front::{CallCx, NoOne, Surface};
        let call = crate::front::call_of(&request).map_err(Error::refused)?;
        let cx = CallCx {
            who: crate::gate::Principal::Operator,
            asker: &mut NoOne,
            verbose: true,
            window: None,
        };
        self.call(cx, call).map_err(Error::refused)
    }

    /// Run one typed request the front door admitted, at `expected`: the
    /// one revision check of every document-changing request, before any
    /// file is read or written, so a stale one does nothing at all.
    pub(crate) fn run(&mut self, request: Request, expected: Option<u64>) -> Result<Value> {
        self.ensure_generators();
        // The host's standards and materials, current while it runs: what
        // a 3D build or export reads. An engine without them refuses
        // whatever needs them.
        let _context = self.engine.enter_context();
        // The new-project defaults, once per process; a failure is kept and
        // returned, naming the file, by the request that needs them.
        let _ = sparksmith_io::new_project::shipped();
        if let Some(expected) = expected {
            self.engine.check_revision(expected)?;
        }
        match request {
            Request::Apply(params) => {
                let operation =
                    Self::hosted_operation(self.engine.project(), params.operation, self.on_page)?;
                let outcome =
                    self.engine
                        .apply_hosted(params.expected_revision, operation, hosted())?;
                self.auto_promote_from_outcome(&outcome);
                let mut reply = self.document_reply();
                reply["outcome"] = serde_json::to_value(outcome)?;
                self.add_rerouted(&mut reply)?;
                return Ok(reply);
            }
            Request::ApplyAll(params) => {
                let count = params.operations.len();
                let on_page = self.on_page;
                let outcomes = self.engine.apply_all_resolved(
                    params.expected_revision,
                    params.operations,
                    hosted(),
                    |index, project, operation| {
                        Self::hosted_operation(project, operation, on_page).map_err(|error| {
                            match error {
                                crate::Error::Document(error) => {
                                    error.in_batch(index, count).into()
                                }
                                error => error,
                            }
                        })
                    },
                )?;
                for outcome in &outcomes {
                    self.auto_promote_from_outcome(outcome);
                }
                let mut reply = self.document_reply();
                reply["outcomes"] = serde_json::to_value(outcomes)?;
                self.add_rerouted(&mut reply)?;
                return Ok(reply);
            }
            Request::Inspect(params) => return self.inspect(params),
            Request::Schema(params) => return discovery::schema_reply(params),
            Request::Query(query) => {
                // A profile id reads as it does for an export: the board's
                // own, else one of the user's library or a shipped one.
                if let Query::RuleProfiles { id } = query {
                    return Ok(serde_json::to_value(match id {
                        Some(id) => QueryResult::RuleProfile(Box::new(
                            Self::hosted_profile(self.engine.project(), ProfileChoice::Id(id))?
                                .resolve(&self.engine.project().rules)?,
                        )),
                        None => {
                            QueryResult::RuleProfiles(Self::profile_list(self.engine.project())?)
                        }
                    })?);
                }
                if let Query::Stackups { .. } = query {
                    return Ok(serde_json::to_value(Self::stackups(
                        self.engine.project(),
                        query,
                    )?)?);
                }
                let query = match query {
                    Query::PreviewProfile {
                        profile,
                        options,
                        keep_overrides,
                    } => Query::PreviewProfile {
                        profile: Self::hosted_profile(self.engine.project(), profile)?,
                        options,
                        keep_overrides,
                    },
                    other => other,
                };
                let query = match query {
                    Query::Preflight {
                        profile: Some(ProfileChoice::Id(id)),
                    } => Query::Preflight {
                        profile: Some(ProfileChoice::Profile(Box::new(
                            sparksmith_io::fabrication::resolve_profile(&id)?,
                        ))),
                    },
                    // Suggestions check the board under every installed
                    // profile and name their fabricators from the records.
                    Query::ProfileSuggestions {
                        profile,
                        mut candidates,
                        mut fabricators,
                    } => {
                        let profile = match profile {
                            Some(ProfileChoice::Id(id)) => Some(ProfileChoice::Profile(Box::new(
                                sparksmith_io::fabrication::resolve_profile(&id)?,
                            ))),
                            other => other,
                        };
                        let installed = sparksmith_io::fabrication::installed_from_env()?;
                        candidates.extend(installed.profiles);
                        fabricators.extend(installed.fabricators);
                        Query::ProfileSuggestions {
                            profile,
                            candidates,
                            fabricators,
                        }
                    }
                    Query::PanelSuggest(mut request) => {
                        if let Some(ProfileChoice::Id(id)) = request.profile {
                            request.profile = Some(ProfileChoice::Profile(Box::new(
                                sparksmith_io::fabrication::resolve_profile(&id)?,
                            )));
                        }
                        Query::PanelSuggest(request)
                    }
                    other => other,
                };
                let searched = match &query {
                    Query::Search {
                        query,
                        limit,
                        filters,
                        natural_language,
                        ..
                    } => {
                        let combined = if filters.is_empty() {
                            query.clone()
                        } else {
                            let mut parts = Vec::with_capacity(1 + filters.len());
                            if !query.trim().is_empty() {
                                parts.push(query.clone());
                            }
                            parts.extend(filters.iter().filter(|f| !f.trim().is_empty()).cloned());
                            parts.join(" ")
                        };
                        Some((combined, *limit, *natural_language))
                    }
                    _ => None,
                };
                let summarised = matches!(query, Query::CheckDrafts { detail: false });
                // The pins a wiring apply reads come with the revision it
                // is prepared against.
                let wiring = matches!(query, Query::PartPins { .. } | Query::CheckIntent { .. });
                let mut reply = serde_json::to_value(self.engine.query_using(
                    query,
                    &self.sources.context(),
                    Some(&sparksmith_solidcraft::footprint::SketchEvaluator),
                )?)?;
                if let Some((text, limit, natural_language)) = searched {
                    self.add_shipped(&text, &mut reply);
                    self.add_generic(&text, &mut reply);
                    self.add_online(&text, limit, natural_language, &mut reply);
                }
                if summarised {
                    reply::summarise_finding_objects(&mut reply["result"]);
                }
                if wiring {
                    reply["revision"] = json!(self.engine.revision());
                }
                return Ok(reply);
            }
            Request::Undo(params) => {
                let step = self.engine.undo_step();
                self.engine.undo_at(params.expected_revision)?;
                return self.stepped(step);
            }
            Request::Redo(params) => {
                let step = self.engine.redo_step();
                self.engine.redo_at(params.expected_revision)?;
                return self.stepped(step);
            }
            Request::New(params) => {
                self.host_allows(true)?;
                let profile = match params.profile {
                    Some(ProfileChoice::Profile(profile)) => *profile,
                    Some(ProfileChoice::Id(id)) => {
                        sparksmith_io::rule_profiles::for_new_board_from_env(Some(&id))?
                    }
                    None => sparksmith_io::rule_profiles::for_new_board_from_env(None)?,
                };
                let board = &sparksmith_io::new_project::shipped()?.board;
                self.engine
                    .replace_document(Engine::new_on(board, profile)?.to_file())?;
                self.started = Some(self.engine.document().clone());
                self.path = None;
                self.disk = None;
                self.unsaved = None;
                self.last_sampled_placements = None;
                self.host_changed(FileChange::New {
                    revision: self.engine.revision(),
                });
            }
            Request::Open(params) => {
                self.host_allows(true)?;
                let path = PathBuf::from(params.path);
                let (file, identity) = sparksmith_io::open_project(&path)?;
                let (identity, multi_board) = if self.hosting.is_some()
                    && file
                        .project
                        .container_state()
                        .is_some_and(sparksmith_core::model::ContainerState::is_multi_board)
                {
                    let (multi, multi_identity) = sparksmith_io::open_multi_board_project(&path)?;
                    (multi_identity, Some(Box::new(multi)))
                } else {
                    (identity, None)
                };
                self.started = None;
                // Stage host data before replacing the document: a missing
                // library must leave history and the previous save path intact.
                let defaults = sparksmith_io::new_project::shipped()?;
                self.engine.replace_document(file)?;
                self.engine.supply_dk_estimates(&defaults.presets.glass_dk);
                // A file holds no fill copper: refill before answering, so
                // checks, connectivity and fabrication see it. A fill that
                // cannot be computed stays unfilled, and the production
                // check reports it.
                let _ = self.engine.refill_stale();
                self.path = Some(path.clone());
                self.disk = Some(identity);
                self.unsaved = None;
                self.last_sampled_placements = None;
                self.host_changed(FileChange::Opened {
                    path,
                    identity,
                    revision: self.engine.revision(),
                    multi_board,
                });
            }
            Request::Save(params) => {
                self.host_allows(false)?;
                let path = match params.path {
                    Some(path) => PathBuf::from(path),
                    None => self.path.clone().ok_or_else(|| {
                        sparksmith_io::Error::Invalid(
                            "this project has no file yet; give a path".into(),
                        )
                    })?,
                };
                // The session's own file, under any spelling, is replaced
                // only while it holds what this session opened or saved;
                // another file the request names is replaced whatever it
                // holds.
                let expected = if self
                    .path
                    .as_deref()
                    .is_some_and(|own| sparksmith_io::same_file(own, &path))
                {
                    self.disk
                } else {
                    None
                };
                // A first save names and identifies the project
                // (`sparksmith_core::first_save`). No nonce: a script saved
                // under the same file name reproduces both.
                let saved = match sparksmith_io::save_document(
                    &path,
                    self.engine.document(),
                    expected,
                    "",
                    self.unsaved.as_ref(),
                    sparksmith_io::WriteProtected::told(params.replace_write_protected),
                ) {
                    Ok(saved) => saved,
                    Err(sparksmith_io::Error::InUse(in_use)) => {
                        self.unsaved.clone_from(&in_use.copy);
                        self.host_changed(FileChange::Refused {
                            unsaved: in_use.copy.clone(),
                        });
                        return Err(sparksmith_io::Error::InUse(in_use).into());
                    }
                    Err(sparksmith_io::Error::Conflict(conflict)) => {
                        self.unsaved = None;
                        // Both versions are kept; this session's document
                        // is in the new file, which is its file from now
                        // on, so a later save never replaces the other.
                        self.path = Some(conflict.kept.clone());
                        self.disk = Some(conflict.identity);
                        self.host_changed(FileChange::Saved {
                            path: conflict.kept.clone(),
                            identity: conflict.identity,
                            revision: self.engine.revision(),
                        });
                        return Err(sparksmith_io::Error::Conflict(conflict).into());
                    }
                    Err(error) => return Err(error.into()),
                };
                let saved_path = path.display().to_string();
                self.path = Some(path.clone());
                self.disk = Some(saved.identity);
                self.unsaved = None;
                // The file holds the document the engine has now, name and
                // identity included.
                self.engine.adopt_first_save(&saved.first);
                let revision = self.engine.revision();
                self.host_changed(FileChange::Saved {
                    path,
                    identity: saved.identity,
                    revision,
                });
                return Ok(json!({"revision": revision, "saved_path": saved_path}));
            }
            Request::PreviewUpdate(params) => {
                return Ok(serde_json::to_value(
                    self.engine.preview_update_hosted(params.change, hosted()),
                )?);
            }
            Request::PreviewReplace(params) => return self.preview_replace(params),
            Request::ReplaceComponent(params) => return self.replace_component(params),
            Request::ApplyUpdate(update) => {
                self.engine.apply_hosted(
                    update.expected_revision,
                    Operation::Update(Box::new(update)),
                    hosted(),
                )?;
            }
            Request::ExportNative(params) => {
                let watch = sparksmith_solidcraft::export::Watch::new();
                let report = sparksmith_solidcraft::export::board_as(
                    self.engine.project(),
                    params.tier,
                    params.format,
                    crate::native_files::new_file(&params.path),
                    &watch,
                    if params.write_anyway {
                        sparksmith_solidcraft::export::Unfit::Write
                    } else {
                        sparksmith_solidcraft::export::Unfit::Refuse
                    },
                )?;
                return Ok(export_reply(
                    self.engine.project(),
                    &report,
                    json!({
                        "revision": self.engine.revision(),
                        "exported_path": params.path,
                    }),
                ));
            }
            Request::ExportFabrication(params) => {
                let profile = params
                    .profile
                    .as_deref()
                    .map(sparksmith_io::fabrication::resolve_profile)
                    .transpose()?;
                let report = sparksmith_io::fabrication::export(
                    self.engine.project(),
                    self.engine.drafts(),
                    &sparksmith_io::fabrication::ExportRequest {
                        output: PathBuf::from(&params.output),
                        zip: params.zip,
                        profile,
                        options: params.options,
                    },
                    self.engine.check_settings(),
                    &mut |_| std::ops::ControlFlow::Continue(()),
                )?;
                let mut value = serde_json::to_value(report)?;
                value["revision"] = json!(self.engine.revision());
                return Ok(value);
            }
            Request::ExportVariantsArchive(params) => {
                let profile = params
                    .profile
                    .as_deref()
                    .map(sparksmith_io::fabrication::resolve_profile)
                    .transpose()?;
                let report = sparksmith_io::fabrication::export_all_variants_archive(
                    self.engine.project(),
                    self.engine.drafts(),
                    &sparksmith_io::fabrication::ExportRequest {
                        output: PathBuf::from(&params.output),
                        zip: params.zip,
                        profile,
                        options: params.options,
                    },
                    self.engine.check_settings(),
                    &mut |_| std::ops::ControlFlow::Continue(()),
                )?;
                let mut value = serde_json::to_value(report)?;
                value["revision"] = json!(self.engine.revision());
                return Ok(value);
            }
            Request::Sources(_) => return self.list_sources(),
            Request::SourceAdd(params) => {
                let added = self.sources.add(Path::new(&params.path), params.writable)?;
                return Ok(json!({"added": added, "sources": self.sources.list()}));
            }
            Request::SourceCreate(params) => {
                let created = match (&params.path, params.personal, params.library) {
                    (None, true, None) => self.sources.personal_library(&params.name)?,
                    (Some(path), false, Some(library)) => {
                        self.sources
                            .create_as(Path::new(path), &params.name, library)?
                    }
                    (Some(path), false, None) => {
                        self.sources.create(Path::new(path), &params.name)?
                    }
                    _ => {
                        return Err(sparksmith_core::Error::Invalid(
                            "give a path, or personal: true without a path or library id".into(),
                        )
                        .into());
                    }
                };
                return Ok(json!({"created": created, "sources": self.sources.list()}));
            }
            Request::SourcePersonal(params) => {
                let created = self.sources.personal_library(&params.name)?;
                return Ok(json!({"created": created, "sources": self.sources.list()}));
            }
            Request::SourceRemove(params) => {
                self.sources.remove(Path::new(&params.path))?;
                return self.list_sources();
            }
            Request::SourceEnable(params) => {
                self.sources
                    .enable(Path::new(&params.path), params.enabled)?;
                return self.list_sources();
            }
            Request::Account(_) => return self.online_account(),
            Request::SignOut(_) => return self.online_sign_out(),
            Request::Rescan(_) => {
                self.sources.rescan();
                return self.list_sources();
            }
            Request::Favourite(params) => {
                self.sources.favourite(params.key, params.favourite)?;
                return Ok(json!({"favourites": self.sources.settings().favourites}));
            }
            Request::Bundle(params) => {
                let bundle = self.source_bundle(params.library, params.lineage, params.revision)?;
                return Ok(serde_json::to_value(bundle)?);
            }
            Request::ImportFrom(params) => {
                let bundle = self.source_bundle(params.library, params.lineage, params.revision)?;
                let operation = Operation::Library(LibraryCommand::Import {
                    bundle: Box::new(bundle),
                });
                return self.apply(params.expected_revision, operation);
            }
            Request::PlaceFrom(params) => {
                let bundle = self.source_bundle(params.library, params.lineage, params.revision)?;
                let operation = Operation::Library(LibraryCommand::PlaceFrom {
                    source: PlaceSource::Bundle {
                        bundle: Box::new(bundle),
                    },
                    position: params.position,
                    designator: params.designator,
                    other_revision: params.other_revision,
                });
                let mut reply = self.apply(params.expected_revision, operation)?;
                // The placement is done; remembering it as recent is a
                // convenience whose failure is reported, never an error.
                if let Err(error) = self.sources.used(EntryKey::Library {
                    library: params.library,
                    lineage: params.lineage,
                }) {
                    reply["warnings"] = json!([format!("recents not saved: {error}")]);
                }
                return Ok(reply);
            }
            Request::ImportFromProject(params) => return self.import_from_project(params),
            Request::InstantiateBlockFromLibrary(params) => {
                return self.instantiate_block_from_library(params);
            }
            Request::Publish(params) => return self.publish(params),
            Request::PublishToRegistry(params) => return self.publish_to_registry(params),
            Request::MyParts(_) => return self.my_parts(),
            Request::SetPartVisibility(params) => return self.set_part_visibility(&params),
            Request::WithdrawPart(params) => return self.withdraw_part(&params),
            Request::ImportSvg(params) => return self.import_svg(params),
            Request::OpenPreview(params) => return self.open_preview(params),
            Request::PinoutSchema(_) => return self.pinout_schema(),
            Request::ReviewReport(params) => return Self::review_report(&params),
            Request::ReviewCheck(params) => {
                return match &params.body {
                    None => Ok(crate::review::check(
                        &self.review_snapshot(params.component, &params.report.part)?,
                        &params.report,
                    )),
                    Some(part) => Ok(crate::review::check_body(
                        &self.body_state(part)?,
                        &params.report,
                    )),
                };
            }
            Request::FirmwarePreview(params) => return self.firmware(params, false),
            Request::FirmwareExport(params) => return self.firmware(params, true),
            Request::InspectModelFile(params) => return self.inspect_model_file(params),
            Request::SetMarking(params) => return self.set_marking(params),
            Request::SchematicPdf(params) => {
                let pages = sparksmith_io::schematic_pdf::export_schematic_pdf(
                    self.engine.project(),
                    &params.sheets,
                    Path::new(&params.path),
                    sparksmith_io::WriteProtected::told(params.replace_write_protected),
                )?;
                return Ok(json!({
                    "revision": self.engine.revision(),
                    "path": params.path,
                    "pages": pages
                }));
            }
            Request::MarkingSurfaces(params) => return self.marking_surfaces(params),
            Request::CheckPartFile(params) => return self.check_part_file(params),
            Request::UsePartFile(params) => return self.use_part_file(params),
            Request::AuthorPartFile(params) => return self.author_part_file(params),
            Request::SetPartValues(params) => return self.set_part_values(params),
            Request::PartFiles(_) => return self.part_files(),
            Request::Generators(params) => return self.generators(&params),
            Request::GeneratePart(params) => return self.generate_part(params),
            Request::CreateCustomPackage(params) => return self.create_custom_package(*params),
            Request::BodyFit(params) => return self.body_fit(params),
            Request::MakeBody(params) => return self.make_body(params),
            Request::PlacePartFile(params) => return self.place_part_file(*params),
            Request::SetPartFileValues(params) => return self.set_part_file_values(params),
            Request::InterfacePreview(params) => return self.interface_preview(params),
            Request::InterfacePublish(params) => return self.interface_publish(params),
            Request::AssemblyFollow(params) => return self.assembly_follow(params),
            Request::AssemblyPreview(params) => return self.assembly_preview(params),
            Request::AssemblyUpdate(params) => return self.assembly_update(params),
            Request::AssemblyPorts(params) => return self.assembly_ports(params),
            Request::AssemblyCheck(params) => return self.assembly_check(params),
            Request::AssemblyMate(params) => return self.assembly_mate(params),
            Request::AssemblyConnect(params) => return self.assembly_connect(params),
            Request::AssemblyBridgeNet(params) => return self.assembly_bridge_net(params),
            Request::KicadRead(params) => return self.kicad_read(params),
            Request::MatchGenerators(params) => return self.match_generators(params),
            Request::KicadCompare(params) => return self.compare_copper(params),
            Request::CompareLands(params) => return self.compare_lands(params),
            Request::ValueOnPage(params) => return self.value_on_page(params),
            Request::ComparePins(params) => return self.compare_pins(params),
            Request::ExplainRules(params) => return self.explain_rules(params),
            Request::RuleSweep(params) => return self.rule_sweep(params),
            Request::KicadBuild(params) => return self.kicad_build(params),
            Request::DocumentText(params) => return self.document_text(params),
            Request::DocumentPage(params) => return self.document_page(params),
            Request::FolderList(params) => {
                let allowed = self
                    .active_grant()
                    .map(|g| g.folders.as_slice())
                    .unwrap_or(&[]);
                return folder_tools::folder_list_value(allowed, &params);
            }
            Request::FolderSearch(params) => {
                let allowed = self
                    .active_grant()
                    .map(|g| g.folders.as_slice())
                    .unwrap_or(&[]);
                return folder_tools::folder_search_value(allowed, &params);
            }
            Request::FileRead(params) => {
                let allowed = self
                    .active_grant()
                    .map(|g| g.folders.as_slice())
                    .unwrap_or(&[]);
                return folder_tools::file_read_value(allowed, &params);
            }
            Request::PinoutEdit(params) => return self.pinout_edit(*params),
            Request::PinoutRows(params) => return self.pinout_rows(params),
            Request::WorkingPreview(params) => return self.working_preview(params),
            Request::WorkingApply(params) => return self.working_apply(params),
            Request::HelpSearch(params) => return self.search_help(&params),
            Request::HelpTopic(params) => return self.read_help(params),
            Request::Workflows(params) => return self.workflows(&params),
            Request::StepResult(params) => return self.step_result(params),
            Request::WorkflowStart(params) => return self.workflow_start(params),
            Request::WorkflowSubmit(params) => return self.workflow_submit(params),
            Request::WorkflowStatus(params) => return self.workflow_status(&params),
            // The front door runs these in the window; here is none.
            request @ (Request::ViewContext(_)
            | Request::ViewSelect(_)
            | Request::ViewOpen(_)
            | Request::ViewRenderSnapshot(_)
            | Request::Offer(_)
            | Request::AskPerson(_)) => {
                return Err(crate::Error::refused(crate::view::unavailable(
                    request.command(),
                )));
            }
            Request::TurnBegin(params) => return self.turns.begin(params).map_err(Error::refused),
            Request::TurnEnd(params) => return self.turns.end(&params).map_err(Error::refused),
            Request::RouteConnect(params) => return self.route_connect(params),
            Request::Unroute(params) => return self.unroute(params),
            Request::Autoroute(params) => return self.autoroute(params),
            Request::RouteReport(_) => return self.route_report(),
            Request::PlanGet(params) => return self.plan_get(params),
            Request::PlanDiff(params) => return self.plan_diff(params),
            Request::NetProfiles(params) => return self.net_profiles(params),
            Request::PlanNotes(params) => return self.plan_notes(params),
            Request::PlanPlace(params) => return self.plan_place(params),
            Request::PlanApplyOption(params) => return self.plan_apply_option(params),
            Request::BlockArrange(params) => return self.block_arrange(params),
            Request::PlanSuggest(_) => return self.plan_suggest(),
            Request::PlanSamplePlacements(params) => return self.plan_sample_placements(params),
            Request::BomSupplyStatus(params) => return self.bom_supply_status(params),
            Request::BomSuggestAlternates(params) => return self.bom_suggest_alternates(params),
        }
        Ok(self.document_reply())
    }

    /// `choice` with a profile id the board's own profile does not have
    /// read from the user's profile library or the shipped profiles: what
    /// `rules.set_fab_profile`, `rules.preview_fab_profile` and
    /// `rules.fab_profiles {id}` take. The board's own id is left for the
    /// engine, which reads it as the board's snapshot.
    fn hosted_profile(project: &Project, choice: ProfileChoice) -> Result<ProfileChoice> {
        let ProfileChoice::Id(id) = choice else {
            return Ok(choice);
        };
        if let Some(board) = &project.rules.profile
            && board.id == id
        {
            return Ok(ProfileChoice::Id(id));
        }
        match sparksmith_io::fabrication::resolve_profile(&id) {
            Ok(profile) => Ok(ProfileChoice::Profile(Box::new(profile))),
            Err(error) if error.code() == "not_found" => {
                let known: Vec<String> = Self::profile_list(project)?
                    .into_iter()
                    .map(|p| p.id)
                    .collect();
                Err(sparksmith_core::Error::NotFound(format!(
                    "rules.fab_profile_unknown: no fab profile {id}; the profiles are {}",
                    known.join(", ")
                ))
                .into())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// `operation` with a fab profile it names by id read by
    /// [`Self::hosted_profile`] against `project`, the document as it is when the
    /// operation runs: in a batch, what the operations before it made. With
    /// `on_page`, a part is placed only where a person sees it, on its sheet's
    /// page.
    fn hosted_operation(
        project: &Project,
        operation: Operation,
        on_page: bool,
    ) -> Result<Operation> {
        use sparksmith_core::interface::InterfaceCommand;
        use sparksmith_core::interface::assembly_link::AssemblyCommand;
        use sparksmith_core::rules::RulesCommand;
        // A receipt of a file transaction comes only from the host that
        // completed it: `interface.publish` records its publish, and
        // `assembly.update` and `assembly.follow` what they read. Applied
        // directly, it would claim a file event that never happened.
        let receipt = match &operation {
            Operation::Interface(InterfaceCommand::RecordPublish { .. }) => {
                Some(("interface.record_publish", "interface.publish"))
            }
            Operation::Assembly(AssemblyCommand::RecordLink { .. }) => {
                Some(("assembly.record_link", "assembly.update"))
            }
            Operation::Assembly(AssemblyCommand::RecordUpdate { .. }) => {
                Some(("assembly.record_update", "assembly.update"))
            }
            Operation::Assembly(AssemblyCommand::RecordReference { .. }) => {
                Some(("assembly.record_reference", "assembly.follow"))
            }
            Operation::Assembly(AssemblyCommand::RecordBinding { .. }) => {
                Some(("assembly.record_binding", "assembly.follow"))
            }
            _ => None,
        };
        if let Some((entry, host)) = receipt {
            return Err(sparksmith_core::diagnostics::Error::Invalid(format!(
                "receipt.host_only: {entry} records a file transaction and is applied only by \
                 {host}, once its files are written or read; call {host}"
            ))
            .into());
        }
        if on_page
            && let Operation::Instance(sparksmith_core::InstanceCommand::Place(new)) = &operation
            && let Some(position) = new.position
        {
            let sheet = new.sheet.unwrap_or_else(|| project.sheets.first());
            // An unknown sheet is the core's to refuse.
            if project.sheet(sheet).is_some() {
                sparksmith_core::schematic::spot::check_on_page(project, sheet, position)?;
            }
        }
        Ok(match operation {
            Operation::Rules(RulesCommand::SetProfile {
                profile,
                options,
                keep_overrides,
            }) => Operation::Rules(RulesCommand::SetProfile {
                profile: Self::hosted_profile(project, profile)?,
                options,
                keep_overrides,
            }),
            Operation::Layout(LayoutCommand::UseStackup { stackup, moves }) => {
                let library = sparksmith_io::fab_stackups::shipped()?;
                let stackup = sparksmith_io::fab_stackups::find(&library, &stackup)?;
                let options = PickOptions { moves };
                let pick = fab_stackup::pick(project, stackup, &options)?;
                Operation::Layout(LayoutCommand::EditStackup(pick.edit))
            }
            Operation::Fabrication(FabricationCommand::Waive {
                keys,
                reason,
                profile,
            }) => Operation::Fabrication(FabricationCommand::Waive {
                keys,
                reason,
                profile: profile
                    .map(|p| Self::hosted_profile(project, p))
                    .transpose()?,
            }),
            other => other,
        })
    }

    /// `layout.stackups`: the shipped stackups, or one of them in full.
    fn stackups(project: &Project, query: Query) -> Result<QueryResult> {
        let Query::Stackups {
            id,
            copper_layers,
            board_mm,
            fabricator,
            all,
            moves,
        } = query
        else {
            return Err(
                sparksmith_core::Error::Invalid("layout.stackups: another query".into()).into(),
            );
        };
        let library = sparksmith_io::fab_stackups::shipped()?;
        let Some(id) = id else {
            let filter = StackupFilter {
                copper_layers,
                board_mm,
                fabricator,
                all,
            };
            return Ok(QueryResult::Stackups(Box::new(fab_stackup::list(
                project, &library, &filter,
            ))));
        };
        let stackup = sparksmith_io::fab_stackups::find(&library, &id)?;
        let options = PickOptions { moves };
        Ok(QueryResult::Stackup(Box::new(fab_stackup::report(
            project, stackup, &options,
        )?)))
    }

    /// `rules.fab_profiles`: the board's own profile first, then the user's
    /// library and the shipped profiles whose ids it does not have.
    fn profile_list(project: &Project) -> Result<Vec<sparksmith_core::rules::ProfileBrief>> {
        use sparksmith_core::rules::ProfileBrief;
        let board = project.rules.profile.as_ref();
        let dirs = sparksmith_io::settings::UserDirs::from_env()?;
        let listing = sparksmith_io::rule_profiles::ProfileLibrary::from_dirs(&dirs)?.list()?;
        Ok(board
            .map(|p| ProfileBrief::of(p, true))
            .into_iter()
            .chain(
                listing
                    .profiles
                    .iter()
                    .chain(&listing.builtins)
                    .filter(|p| board.is_none_or(|b| b.id != p.id))
                    .map(|p| ProfileBrief::of(p, false)),
            )
            .collect())
    }

    /// Run a single read-only (`Class::Read`) catalog query against `engine`
    /// without mutating the document or opening a turn (e.g. to populate
    /// starter card `enum_from` options from `rules.fab_profiles`).
    pub fn query_read_only(engine: &Engine, entry: &str, params: Value) -> Result<Value> {
        let Some(meta) = metadata::find(entry) else {
            return Err(Error::Document(sparksmith_core::Error::NotFound(format!(
                "unknown query {entry}"
            ))));
        };
        if meta.class != sparksmith_core::Class::Read {
            return Err(Error::Document(sparksmith_core::Error::Unsupported(
                format!("{entry} is {}, not read-only", meta.class.name()),
            )));
        }
        let Some(discovery::Call::Query(query_value)) = discovery::call(entry, params) else {
            return Err(Error::Document(sparksmith_core::Error::Unsupported(
                format!("{entry} is not a query"),
            )));
        };
        let query: Query = serde_json::from_value(query_value)?;
        if let Query::RuleProfiles { id } = query {
            return Ok(serde_json::to_value(match id {
                Some(id) => QueryResult::RuleProfile(Box::new(
                    Self::hosted_profile(engine.project(), ProfileChoice::Id(id))?
                        .resolve(&engine.project().rules)?,
                )),
                None => QueryResult::RuleProfiles(Self::profile_list(engine.project())?),
            })?);
        }
        if let Query::Stackups { .. } = query {
            return Ok(serde_json::to_value(Self::stackups(
                engine.project(),
                query,
            )?)?);
        }
        Ok(serde_json::to_value(engine.query(query)?)?)
    }

    /// Apply one operation and return the document state with its outcome.
    fn apply(&mut self, expected_revision: u64, operation: Operation) -> Result<Value> {
        let outcome = self
            .engine
            .apply_hosted(expected_revision, operation, hosted())?;
        self.auto_promote_from_outcome(&outcome);
        let mut reply = self.document_reply();
        reply["outcome"] = serde_json::to_value(outcome)?;
        self.add_rerouted(&mut reply)?;
        Ok(reply)
    }

    /// The document state after an undo or redo, with the `step` it took
    /// back or applied again: its title and area, as the desktop says them.
    fn stepped(&self, step: Option<sparksmith_core::Step>) -> Result<Value> {
        let mut reply = self.document_reply();
        reply["step"] = serde_json::to_value(step)?;
        Ok(reply)
    }

    /// When the operation just applied moved parts whose dragged copper
    /// was re-routed or left unrouted: `rerouted` with the connections'
    /// nets and the one-line `summary` the desktop toasts.
    fn add_rerouted(&self, reply: &mut Value) -> Result<()> {
        let rerouted = self.engine.rerouted();
        if let Some(summary) = rerouted.line() {
            let mut value = serde_json::to_value(rerouted)?;
            value["summary"] = Value::String(summary);
            reply["rerouted"] = value;
        }
        Ok(())
    }

    /// `library.import_from_project`: read the file, take the exact closure
    /// from it and apply one `library.import` with that bundle inline.
    fn import_from_project(&mut self, params: ImportFromProjectParams) -> Result<Value> {
        let path = Path::new(&params.path);
        let file = sparksmith_io::read_project(path)?;
        let library = &file.project.library;
        if library.definition(params.root).is_none() {
            let held = held_revisions(&file);
            let message = match file.drafts.get(params.root.id) {
                Some(draft) => format!(
                    "{} holds ‘{}’ as an unpublished draft. Only a published revision is immutable: open that project, publish it and save, then import it.",
                    params.path, draft.meta.name
                ),
                None => format!(
                    "{} does not hold {} {} of lineage {}. It holds: {held}",
                    params.path,
                    sparksmith_core::library::names::noun(params.root.kind),
                    params.root.revision,
                    params.root.id
                ),
            };
            return Err(sparksmith_core::Error::NotFound(message).into());
        }
        let name = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| stem.len() <= sparksmith_core::ids::MAX_LABEL)
            .unwrap_or("another project");
        let bundle = sparksmith_core::library::import::project_bundle(library, params.root, name)?;
        let operation = Operation::Library(LibraryCommand::Import {
            bundle: Box::new(bundle),
        });
        self.apply(params.expected_revision, operation)
    }

    /// `block.instantiate_from_library`: read a saved reference-layout block
    /// `.sparksmith` file, extract its self-contained [`LibraryBlockSnapshot`],
    /// and apply `block.instantiate_snapshot` in one atomic undo step.
    fn instantiate_block_from_library(
        &mut self,
        params: InstantiateBlockFromLibraryParams,
    ) -> Result<Value> {
        let raw = Path::new(&params.path);
        let resolved = if raw.is_file() {
            raw.to_path_buf()
        } else if let Ok(shipped) = self.shipped() {
            let blocks_dir = shipped.root().join("blocks");
            let direct = blocks_dir.join(raw);
            if direct.is_file() {
                direct
            } else {
                let with_ext = blocks_dir.join(format!("{}.sparksmith", params.path));
                if with_ext.is_file() {
                    with_ext
                } else {
                    raw.to_path_buf()
                }
            }
        } else {
            raw.to_path_buf()
        };
        let file = sparksmith_io::read_project(&resolved)?;
        let source_name = resolved
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| stem.len() <= sparksmith_core::ids::MAX_LABEL)
            .unwrap_or("library block");
        let snapshot = sparksmith_core::schematic::blocks::extract_library_block(
            &file.project,
            source_name,
            params.block.as_deref(),
        )?;
        let sheet = params
            .sheet
            .unwrap_or_else(|| self.engine.project().sheets.first());
        let operation = Operation::Block(
            sparksmith_core::instances::blocks::BlockCommand::InstantiateSnapshot {
                snapshot: Box::new(snapshot),
                sheet,
                offset_nm: params.offset_nm,
                board_offset_nm: params.board_offset_nm,
                name: params.name,
            },
        );
        self.apply(params.expected_revision, operation)
    }

    fn list_sources(&self) -> Result<Value> {
        let mut reply = json!({"sources": self.sources.list()});
        // `personal`: where the person's own library would be created when
        // they have no folder that takes writes; left out where the host
        // keeps none, so the reply grows no field.
        if let Some(personal) = self.sources.personal() {
            reply["personal"] = json!(personal.display().to_string());
        }
        Ok(reply)
    }

    /// `library.publish_to_folder`: the three promote steps. The revision is
    /// checked before the folder is written, and the plan is recomputed by
    /// `library.promote` with the same arguments, so the recorded origins
    /// equal the records written.
    fn publish(&mut self, params: PublishParams) -> Result<Value> {
        let folder = self.sources.writable(params.library)?.clone();
        let members =
            sparksmith_core::library::bundle::closure(&self.engine.project().library, params.root)?;
        let fresh = match params.fresh {
            Some(fresh) => fresh,
            None => (0..members.len())
                .map(|_| sparksmith_io::library_folder::new_lineage_id())
                .collect::<sparksmith_io::Result<Vec<_>>>()?,
        };
        let name = folder.manifest.name.clone();
        let plan = match self.engine.query(Query::PromotePreview {
            root: params.root,
            library: params.library,
            name: name.clone(),
            fresh: fresh.clone(),
        })? {
            QueryResult::Promote(plan) => plan,
            _ => {
                return Err(sparksmith_core::Error::Invalid(
                    "library.promote_preview gave another report".into(),
                )
                .into());
            }
        };
        // Only the ids the plan used travel in the undoable operation.
        let used = plan.used.clone();
        let written = sparksmith_io::library_folder::write_bundle(&folder, &plan.bundle)?;
        let operation = Operation::Library(LibraryCommand::Promote {
            root: params.root,
            library: params.library,
            name,
            fresh: used,
        });
        let mut reply = self.apply(params.expected_revision, operation)?;
        self.sources.rescan();
        self.sources.wrote();
        reply["written"] = json!({
            "records": written.written,
            "unchanged": written.unchanged,
            "assets": written.assets,
        });
        reply["root"] = serde_json::to_value(plan.bundle.root)?;
        Ok(reply)
    }

    /// Read, convert and add an SVG drawing as one graphic edit.
    fn import_svg(&mut self, params: ImportSvgParams) -> Result<Value> {
        use sparksmith_solidcraft::svg;
        let text = sparksmith_io::artwork::read_svg(Path::new(&params.path))?;
        let options = svg::Options {
            scale: params.scale,
            tolerance_mm: params.tolerance_mm,
            fallback_stroke_mm: match params.target {
                GraphicTarget::Unit(_) => SYMBOL_STROKE_MM,
                GraphicTarget::Footprint { .. } => SILK_STROKE_MM,
            },
        };
        let artwork = svg::convert(&text, &options)?;
        let edits = artwork.edits(params.target, params.at)?;
        let outcome = self.engine.apply_with(
            params.expected_revision,
            Operation::Library(LibraryCommand::EditGraphics {
                draft: params.draft,
                edits,
            }),
            &sparksmith_solidcraft::footprint::SketchEvaluator,
        )?;
        let mut reply = self.document_reply();
        reply["outcome"] = serde_json::to_value(outcome)?;
        reply["import"] = json!({"size": artwork.size, "notes": artwork.notes});
        Ok(reply)
    }

    /// The whole document state, returned to in-process callers and to
    /// `verbose` requests. Each draft
    /// carries the core's `component.check` report, from one staged
    /// `component.check_drafts` query.
    pub fn snapshot(&self) -> Value {
        let _context = self.engine.enter_context();
        let project = self.engine.project();
        let items = &self.engine.drafts().items;
        let drafts: Vec<Value> = match self.engine.query(Query::CheckDrafts { detail: true }) {
            Ok(QueryResult::Drafts(reports)) => items
                .iter()
                .zip(reports)
                .map(|(draft, report)| {
                    let check = serde_json::to_value(QueryResult::Definition(report))
                        .unwrap_or(Value::Null);
                    json!({"draft": draft, "check": check})
                })
                .collect(),
            other => {
                let error = match other {
                    Err(error) => json!({"error": error.diagnostic()}),
                    Ok(_) => json!({"error": "unexpected report"}),
                };
                items
                    .iter()
                    .map(|draft| json!({"draft": draft, "check": error}))
                    .collect()
            }
        };
        json!({
            "revision": self.engine.revision(),
            "project": project,
            "netlist": sparksmith_core::instances::ties::Netlist::of(project),
            "drafts": drafts,
            "can_undo": self.engine.can_undo(),
            "can_redo": self.engine.can_redo(),
            // Raw rule output for scripts that read rule codes directly.
            // The findings view people and agents act on is
            // `project.issues` (severity, wording, merging, locating).
            "erc": erc::checks(project),
            "board_checks": layout::checks(project, self.engine.check_settings()),
        })
    }

    /// Parse and run a JSON request as the operator through the front door,
    /// answering with the whole document state in the shared envelope:
    /// `{"ok":true,"result":…}` or `{"ok":false,"error":{code,message,…}}`.
    pub fn dispatch(&mut self, request: Value) -> Value {
        use crate::front::{CallCx, NoOne, Surface};
        let result = crate::front::from_request(request).and_then(|(call, _)| {
            let cx = CallCx {
                who: crate::gate::Principal::Operator,
                asker: &mut NoOne,
                verbose: true,
                window: None,
            };
            self.call(cx, call)
        });
        crate::front::envelope(result)
    }

    fn plan_sample_placements(
        &mut self,
        params: sparksmith_core::plan::sample::SamplePlacementsRequest,
    ) -> Result<Value> {
        let revision = self.engine.revision();
        let res = {
            let _context = self.engine.enter_context();
            let strategy = self.routing_strategy();
            if let Some(ref backend) = self.flow_backend {
                sparksmith_core::plan::sample::sample_placements_with_backend(
                    self.engine.project(),
                    &params,
                    strategy.as_ref(),
                    backend.as_ref(),
                )?
            } else {
                sparksmith_core::plan::sample::sample_placements(
                    self.engine.project(),
                    &params,
                    strategy.as_ref(),
                )?
            }
        };
        self.last_sampled_placements = Some((revision, res.clone()));
        Ok(serde_json::to_value(PlanSamplePlacementsReply {
            revision,
            batch_evaluated: res.batch_evaluated,
            flow_steps: res.flow_steps,
            used_l5_model: res.used_l5_model,
            locked_preserved: res.locked_preserved,
            options: res.options,
        })?)
    }
}

/// Reply for `plan.sample_placements`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanSamplePlacementsReply {
    pub revision: u64,
    pub batch_evaluated: usize,
    pub flow_steps: usize,
    pub used_l5_model: bool,
    pub locked_preserved: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<sparksmith_core::plan::sample::ScoredPlacementOption>,
}

pub fn envelope(result: Result<Value>) -> Value {
    match result {
        Ok(result) => json!({"ok": true, "result": result}),
        Err(error) => json!({"ok": false, "error": error.diagnostic()}),
    }
}

/// Create a library folder at `path` as a writable source of `session` and
/// publish every latest Part and component of its project to it, Parts
/// first (a Part's closure brings its component, which the later component
/// publish then finds unchanged). Every step is a request of the JSON
/// contract. Returns the library id, the records written and the sources.
pub fn publish_library(session: &mut Session, path: &str, name: &str) -> Result<Value> {
    let library = &session.engine().project().library;
    let roots: Vec<DefinitionRef> = library
        .latest_parts()
        .iter()
        .map(|p| DefinitionRef {
            kind: sparksmith_core::DefinitionKind::Part,
            id: p.id,
            revision: p.revision,
        })
        .chain(library.latest_components().iter().map(|c| DefinitionRef {
            kind: sparksmith_core::DefinitionKind::Component,
            id: c.id,
            revision: c.revision,
        }))
        .collect();
    let created = session.execute(Request::SourceCreate(SourceCreateParams {
        path: Some(path.into()),
        personal: false,
        name: name.into(),
        library: None,
    }))?;
    let id: LibraryId = serde_json::from_value(created["created"]["library"].clone())?;
    let mut written = Vec::new();
    for root in roots {
        let reply = session.execute(Request::Publish(PublishParams {
            expected_revision: session.engine().revision(),
            root,
            library: id,
            fresh: None,
        }))?;
        if let Some(records) = reply["written"]["records"].as_array() {
            written.extend(records.iter().cloned());
        }
    }
    Ok(json!({
        "library": id,
        "records_written": written,
        "sources": session.sources.list(),
    }))
}

/// What a project file holds that is worth importing, for a refusal: its
/// latest Parts and components by kind, id, revision and name.
fn held_revisions(file: &EditorFile) -> String {
    const SHOWN: usize = 16;
    let library = &file.project.library;
    let parts = library
        .latest_parts()
        .into_iter()
        .map(|p| ("part", p.id, p.revision, p.meta.name.clone()));
    let components = library
        .latest_components()
        .into_iter()
        .map(|c| ("component", c.id, c.revision, c.meta.name.clone()));
    let all: Vec<String> = parts
        .chain(components)
        .map(|(kind, id, revision, name)| format!("{kind} {} {revision} ‘{name}’", id.0))
        .collect();
    if all.is_empty() {
        return "no published Part or component.".into();
    }
    let more = all.len().saturating_sub(SHOWN);
    let shown = all.into_iter().take(SHOWN).collect::<Vec<_>>().join(", ");
    if more > 0 {
        format!("{shown} and {more} more.")
    } else {
        format!("{shown}.")
    }
}

/// Request, document and diagnostic schemas for discovery.
pub fn schemas() -> Value {
    json!({
        "request": schemars::schema_for!(Request),
        "commands": Request::catalog(),
        "document": sparksmith_core::schemas(),
        "solidcraft_revision": sparksmith_solidcraft::SOLIDCRAFT_REVISION,
    })
}

mod assembly_link;
pub mod assembly_multi;
pub use assembly_link::AutoReloadResult;
pub mod assist;
pub mod autoroute;
pub mod body;
pub mod bom;
pub mod custom_package;
pub mod discovery;
mod firmware;
pub mod folder_tools;
pub(crate) mod generated_models;
pub mod generators;
mod generic_search;
pub mod help;
#[cfg(test)]
mod help_registry;
mod interface;
pub mod kicad;
mod marking;
pub mod mechanical_parts;
/// Additional stateless compute/export catalog entries that should execute off
/// the desktop UI thread in addition to stateless `long` requests.
/// Every name listed here is validated against [`metadata::find`].
const EXTRA_WORKER_HEAVY_ENTRIES: &[&str] = &[
    "plan.sample_placements",
    "plan.place",
    "plan.suggest",
    "layout.route_connect",
    "layout.route_report",
    "layout.tune_pairs",
    "layout.fanout",
    "fill.refill",
    "project.issues",
    "fabrication.preflight",
    "schematic.export_pdf",
    "view.render_snapshot",
];

/// Whether registered catalog entry `name` is eligible for stateless
/// off-thread execution in a background engine worker.
///
/// Derived directly from the authoritative registered catalog ([`metadata::find`]):
/// - Unregistered names always return `false` (preventing stale name drift).
/// - Stateless `long` commands (those outside `kicad`, `library`, and `assist`)
///   are scheduled automatically, including `project.export_fabrication`,
///   `project.export_native`, `project.export_variants_archive`, and
///   `layout.autoroute`.
/// - Additional heavy stateless compute/export entries in
///   [`EXTRA_WORKER_HEAVY_ENTRIES`] are also included once verified against the
///   catalog.
pub fn is_worker_heavy_entry(name: &str) -> bool {
    let Some(meta) = metadata::find(name) else {
        return false;
    };
    if meta.long && !matches!(meta.module, "kicad" | "library" | "assist") {
        return true;
    }
    EXTRA_WORKER_HEAVY_ENTRIES.contains(&meta.name.as_str())
}

/// Every registered catalog entry eligible for stateless off-thread execution,
/// in catalog order.
pub fn worker_heavy_entries() -> Vec<&'static str> {
    metadata::entries()
        .iter()
        .filter(|meta| is_worker_heavy_entry(&meta.name))
        .map(|meta| meta.name.as_str())
        .collect()
}

pub mod metadata;
mod models;
pub mod online;
pub mod online_parts;
pub mod online_publish;
pub mod part_files;
pub mod paths;
mod pinout;
pub mod plan;
#[cfg(test)]
mod plan_tests;
mod preview;
pub(crate) mod rebase;
mod replace;
mod reply;
mod reply_schema;
pub mod rules_check;
pub mod rules_profiles;
pub(crate) mod schema_walk;
mod signature;
pub mod verify;
pub use reply::difference;
pub mod shipped_parts;
pub mod surface;
pub mod turns;
pub(crate) use reply::take_verbose;
pub mod auto_promote;
pub mod sources;

#[cfg(test)]
mod auto_promote_tests;

#[cfg(test)]
mod assembly_link_tests;
#[cfg(test)]
mod assembly_multi_tests;
#[cfg(test)]
mod batch_tests;
#[cfg(test)]
mod block_tests;
#[cfg(test)]
mod body_tests;
#[cfg(test)]
mod catalog_tests;
#[cfg(test)]
mod connector_model_tests;
#[cfg(test)]
mod dimension_tests;
#[cfg(test)]
mod fabrication_tests;
#[cfg(test)]
mod fiducial_tests;
#[cfg(test)]
mod file_tests;
#[cfg(test)]
mod firmware_tests;
#[cfg(test)]
mod folder_tests;
#[cfg(test)]
mod generated_model_tests;
#[cfg(test)]
mod generators_tests;
#[cfg(test)]
mod generic_fit_tests;
#[cfg(test)]
mod high_speed_tests;
#[cfg(test)]
mod interface_publish_tests;
#[cfg(test)]
mod interface_tests;
#[cfg(test)]
mod issues_tests;
#[cfg(test)]
mod metadata_tests;
#[cfg(test)]
mod models_tests;
#[cfg(test)]
mod package_tests;
#[cfg(test)]
mod parts_tests;
#[cfg(test)]
mod pinout_tests;
#[cfg(test)]
mod project_import_tests;
#[cfg(test)]
mod replace_tests;
#[cfg(test)]
mod reply_tests;
#[cfg(test)]
mod stackup_tests;
#[cfg(test)]
mod svg_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod two_way_tests;

/// The shipped showcase ([`sparksmith_core::Engine::showcase_hosted`]) on
/// SolidCraft's sketch engine: its sketched board, cutout, slot and
/// edge-held header included, on `profile` and `presets`' stackups.
pub fn showcase(
    context: std::sync::Arc<sparksmith_core::library::standards::Context>,
    presets: &sparksmith_core::StackupPresets,
    profile: sparksmith_core::rules::RuleProfile,
) -> sparksmith_core::Result<sparksmith_core::Engine> {
    sparksmith_core::Engine::showcase_hosted(context, hosted(), presets, profile)
}

/// The host evaluators every applied operation gets: SolidCraft's sketch
/// engine for footprint sources and for the board shape.
pub fn hosted() -> sparksmith_core::Evaluators<'static> {
    sparksmith_core::Evaluators {
        footprint: Some(&sparksmith_solidcraft::footprint::SketchEvaluator),
        board: Some(&sparksmith_solidcraft::board::SketchBoardEvaluator),
    }
}

/// `reply` with an export's report ([`sparksmith_solidcraft::export::Report`]):
/// the tier, the bodies written, the check against the board plan with a
/// sentence per differing body, and the timings.
pub(crate) fn export_reply(
    project: &Project,
    report: &sparksmith_solidcraft::export::Report,
    mut reply: Value,
) -> Value {
    reply["tier"] = json!(report.tier);
    reply["bodies"] = json!(report.bodies);
    reply["ms"] = json!(report.ms);
    if let Some(check) = &report.check {
        reply["check"] = json!({
            "planned": check.planned,
            "built": check.built,
            "max_deviation_mm": check.max_deviation_mm,
            "max_area_mm2": check.max_area_mm2,
            "differs": report.differs(),
            "difference_count": report.difference_count(),
            "differences": check.differences,
            "lines": report.lines(project),
        });
    }
    reply
}
