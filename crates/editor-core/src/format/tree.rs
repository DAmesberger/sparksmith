//! Whole-document project tree codec (docs/file-format.md, slice F3):
//! pure, bounded, deterministic conversion between [`EditorFile`] and
//! [`FileSet`].
//!
//! Every file in the tree carries `"version": 1` ([`FILE_VERSION`]) and uses
//! Layout A (`.jsonl`, [`layout::write_collection`]) or Layout B (`.json`,
//! [`layout::write_document`]), while binary assets live strictly under
//! `assets/sha256/<hash>` as shared [`FileBytes::Asset`] references.
//!
//! No legacy `project.json` compatibility exists: a tree with `project.json`
//! or any unknown file is refused by name.
use super::files::{ASSET_FOLDER, FileBytes, FileSet};
use super::layout::{self, CollectionFile};
use super::{EditorFile, FILE_VERSION, order, records};
use crate::diagnostics::{Error, Result};
use crate::ids::{ContentHash, DefinitionId, DefinitionKind, Id, Revision, SheetId};
use crate::library::bundle::{AssetBytes, OriginRecord, PackedAsset};
use crate::library::drafts::Draft;
use crate::library::generated::GeneratedPart;
use crate::library::graphics::Grid;
use crate::library::pinout::PublishedReview;
use crate::library::symbol_style::SymbolConventions;
use crate::library::{Drafts, Library, Published};
use crate::model::assembly_link::{
    AssemblyBinding, AssemblyCycle, AssemblyLink, AssemblyLinkId, ClearanceEnvelope, ClearanceGrid,
    Consumer, FollowedFace, UnexportedUse,
};
use crate::model::board::BoardShape;
use crate::model::dimension::ModelTrace;
use crate::model::import_review::{NetDisagreement, RefusedTrack};
use crate::model::interface::{AutoRule, InterfaceDatum, InterfaceTable, PublishedRecord, Slot};
use crate::model::panel::PanelSpec;
use crate::model::production::{Production, Waiver};
use crate::model::sheet::{
    Bus, BusEntry, BusEntryId, BusId, BusKind, HarnessDefinition, LabelKind, PhysicalPart,
    ProjectProperties, Sheet, SheetItem, SheetPin, SheetUse, Sheets,
};
use crate::model::{
    AssemblyVariants, Block, BoardText, ComponentInstance, Corner, Fabrication, Fill, Floorplan,
    Junction, Keepout, Label, Net, PartDimension, Placement, Project, SheetDrawing, SheetSymbol,
    Stackup, SymbolOccurrence, Track, Via, ViaTenting, Wire, WireEnd,
};
use crate::rules::current::CurrentRule;
use crate::rules::netclass::{
    ClassClearance, NetClass, NetClassAssignment, NetClassPattern, NetProfileOverride,
};
use crate::rules::profile::{CaseData, EntryData, Missing, ProfileData, RuleProfile, UnclearData};
use crate::rules::signal::{DiffPair, LengthGroup};
use crate::rules::{PadConnection, ProjectRules, RuleKey, RuleOverride, RuleValue};
use crate::shared::Shared;
use crate::units::{Angle, Nm, PointNm};
use crate::validate;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

#[cfg(test)]
mod tests;

/// Path of the project manifest at the root of every project tree.
pub const MANIFEST_PATH: &str = "sparksmith-project.json";

/// How much of a project tree [`decode_tree`] loads and checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadMode {
    /// Load every text file and binary asset, unpack repeated-sheet parts,
    /// sort collections and run full document validation.
    Full,
    /// Load every text file without requiring binary asset bytes to be
    /// present in the [`FileSet`] and skip whole-document validation: used
    /// for recovery listings and for naming corrupted generator modules.
    Summary,
}

/// Validate `file` and encode the complete project tree into a deterministic
/// [`FileSet`].
///
/// The returned `FileSet` is byte-identical across platforms and across
/// repeated encode/decode cycles (`encode_tree(&decode_tree(&encode_tree(&f)))
/// == encode_tree(&f)`).
pub fn encode_tree(file: &EditorFile) -> Result<FileSet> {
    file.validate()?;
    encode_tree_unvalidated(file)
}

pub(super) fn encode_tree_unvalidated(file: &EditorFile) -> Result<FileSet> {
    let mut project = file.project.clone();
    order::sort(&mut project);
    let occurrence_parts = super::extract_occurrence_parts(&mut project);

    let mut files = FileSet::new();
    let version = file.version;

    // Destructure every field of Project so adding a new field is a compile
    // error until it is wired into the tree format.
    let Project {
        name,
        next_id,
        library,
        instances,
        occurrences,
        wires,
        junctions,
        next_net,
        nets,
        placements,
        tracks,
        vias,
        board_size,
        stackup,
        fabrication,
        material_table,
        rules,
        board_shape,
        part_dimensions,
        model_traces,
        fills,
        keepouts,
        board_texts,
        blocks,
        sheets,
        properties,
        labels,
        sheet_symbols,
        drawings,
        buses,
        bus_entries,
        harnesses,
        production,
        interface,
        assembly_links,
        next_assembly_link,
        net_disagreements,
        refused_import_tracks,
        variants,
        floorplan,
        id_lease: _,
    } = project;

    let Production {
        project_id,
        waivers,
        panel,
    } = production;

    // 1. Root manifest & title block
    let boards = vec![BoardManifestEntry {
        id: "main".to_owned(),
        name: name.clone(),
        path: "boards/main".to_owned(),
    }];
    let manifest = ProjectManifest {
        kind: ProjectKind::Project,
        name,
        project_id,
        material_table,
        boards,
        format_pending: Vec::new(),
        metadata: BTreeMap::new(),
        next: IdCounters {
            id: next_id,
            net: next_net,
            sheet: sheets.next,
            assembly_link: next_assembly_link,
        },
    };
    put_doc(&mut files, &records::PROJECT_MANIFEST, version, &manifest)?;
    put_doc(&mut files, &records::PROPERTIES, version, &properties)?;

    // 2. Circuit
    put_col(&mut files, &records::INSTANCES, version, &instances[..])?;
    if !occurrence_parts.is_empty() {
        put_col(
            &mut files,
            &records::OCCURRENCE_PARTS,
            version,
            &occurrence_parts,
        )?;
    }
    put_col(&mut files, &records::NETS, version, &nets[..])?;

    // 3. Schematic
    let Sheets {
        list: sheet_list,
        next: _,
        definitions: sheet_definitions,
        uses: sheet_uses,
        locals: sheet_locals,
    } = sheets;
    let sheets_doc = SheetsDocument {
        sheets: sheet_list.clone(),
        definitions: sheet_definitions,
    };
    put_doc(&mut files, &records::SHEETS, version, &sheets_doc)?;
    encode_sheets(
        &mut files,
        version,
        &sheet_list,
        &occurrences,
        &wires,
        &junctions,
        &labels,
        &sheet_symbols,
        &drawings,
        &buses,
        &bus_entries,
    )?;
    if !sheet_uses.is_empty() {
        put_col(&mut files, &records::SHEET_USES, version, &sheet_uses[..])?;
    }
    if !sheet_locals.is_empty() {
        put_col(
            &mut files,
            &records::SHEET_LOCALS,
            version,
            &sheet_locals[..],
        )?;
    }
    if !harnesses.is_empty() {
        put_col(&mut files, &records::HARNESSES, version, &harnesses[..])?;
    }

    // 4. Board
    let dimension_order: Vec<Id> = part_dimensions.iter().map(|d| d.id).collect();
    let board_doc = BoardDocument {
        size: board_size,
        shape: board_shape,
        stackup,
        fabrication,
        dimension_order,
    };
    put_doc(&mut files, &records::BOARD, version, &board_doc)?;
    put_col(&mut files, &records::PLACEMENTS, version, &placements[..])?;
    put_col(&mut files, &records::TRACKS, version, &tracks[..])?;
    put_col(&mut files, &records::VIAS, version, &vias[..])?;
    put_col(&mut files, &records::FILLS, version, &fills[..])?;
    put_col(&mut files, &records::KEEPOUTS, version, &keepouts[..])?;
    put_col(&mut files, &records::BLOCKS, version, &blocks[..])?;
    if !board_texts.is_empty() {
        put_col(&mut files, &records::BOARD_TEXTS, version, &board_texts[..])?;
    }
    if !part_dimensions.is_empty() {
        put_col(
            &mut files,
            &records::DIMENSIONS,
            version,
            &part_dimensions[..],
        )?;
    }
    if !model_traces.is_empty() {
        let indexed: Vec<IndexedModelTrace> = model_traces
            .iter()
            .enumerate()
            .map(|(index, trace)| IndexedModelTrace::from_trace(index as u64, trace))
            .collect();
        put_col(&mut files, &records::MODEL_TRACES, version, &indexed)?;
    }
    if !floorplan.is_empty() {
        put_doc(&mut files, &records::FLOORPLAN, version, &*floorplan)?;
    }
    if !interface.is_empty() {
        let meta = InterfaceMeta {
            source_id: interface.source_id,
            next_slot: interface.next_slot,
            next_datum: interface.next_datum,
            retired: interface.retired.clone(),
            rules_off: interface.rules_off.clone(),
            published: interface.published.clone(),
        };
        put_doc(&mut files, &records::INTERFACE_META, version, &meta)?;
        if !interface.datums.is_empty() {
            put_col(
                &mut files,
                &records::INTERFACE_DATUMS,
                version,
                &interface.datums,
            )?;
        }
    }
    if !assembly_links.is_empty() {
        let stored: Vec<StoredAssemblyLink> = assembly_links
            .iter()
            .cloned()
            .map(StoredAssemblyLink::from_link)
            .collect();
        put_col(&mut files, &records::ASSEMBLY_LINKS, version, &stored)?;
    }
    if let Some(panel) = panel {
        put_doc(&mut files, &records::PANEL, version, &panel)?;
    }
    if !variants.is_default() {
        put_doc(&mut files, &records::VARIANTS, version, &variants)?;
    }
    if !net_disagreements.is_empty() || !refused_import_tracks.is_empty() {
        let review = ImportReviewDocument {
            net_disagreements,
            refused_import_tracks,
        };
        put_doc(&mut files, &records::IMPORT_REVIEW, version, &review)?;
    }

    // 5. Rules & waivers
    encode_rules(&mut files, version, rules)?;
    if !waivers.is_empty() {
        put_col(&mut files, &records::WAIVERS, version, &waivers)?;
    }

    // 6. Library snapshot + assets
    encode_library(&mut files, version, library)?;

    // 7. Drafts
    encode_drafts(&mut files, version, &file.drafts)?;

    Ok(files)
}

/// Decode a project [`FileSet`] into an [`EditorFile`].
///
/// Every file in `files` must be a known, valid part of the format at
/// [`FILE_VERSION`]. Unknown files, legacy `project.json`, mismatched
/// versions, missing required files or mismatched assets are refused.
pub fn decode_tree(files: &FileSet, mode: LoadMode) -> Result<EditorFile> {
    if files.get(super::CONTAINER_DOCUMENT).is_some() {
        return Err(Error::Invalid(format!(
            "legacy {} format is not supported; Sparksmith uses the version {FILE_VERSION} project tree ({MANIFEST_PATH})",
            super::CONTAINER_DOCUMENT
        )));
    }
    let mut remaining: BTreeSet<&str> = files.iter().map(|(path, _)| path).collect();

    // Check top-level manifest version first so a different version returns
    // Error::Unsupported naming both versions.
    let manifest_bytes = take_required(files, &mut remaining, MANIFEST_PATH)?;
    check_manifest_version(manifest_bytes)?;
    let manifest: ProjectManifest = layout::read_document(
        MANIFEST_PATH,
        manifest_bytes,
        &records::PROJECT_MANIFEST,
        FILE_VERSION,
    )?;
    if !manifest.format_pending.is_empty() {
        return Err(Error::Unsupported(format!(
            "this file requires newer format features ({}); open it with forward-compatibility or upgrade {}",
            manifest.format_pending.join(", "),
            crate::product::NAME
        )));
    }

    let properties: ProjectProperties =
        read_doc_required(files, &mut remaining, &records::PROPERTIES, FILE_VERSION)?;

    // Circuit
    let instances: Vec<ComponentInstance> =
        read_col_required(files, &mut remaining, &records::INSTANCES, FILE_VERSION)?;
    let occurrence_parts: Vec<PhysicalPart> = read_col_optional(
        files,
        &mut remaining,
        &records::OCCURRENCE_PARTS,
        FILE_VERSION,
    )?;
    let nets: Vec<Net> = read_col_required(files, &mut remaining, &records::NETS, FILE_VERSION)?;

    // Schematic
    let sheets_doc: SheetsDocument =
        read_doc_required(files, &mut remaining, &records::SHEETS, FILE_VERSION)?;
    let sheet_items = decode_sheets(files, &mut remaining, &sheets_doc.sheets, FILE_VERSION)?;
    let sheet_uses: Vec<SheetUse> =
        read_col_optional(files, &mut remaining, &records::SHEET_USES, FILE_VERSION)?;
    let sheet_locals: Vec<ComponentInstance> =
        read_col_optional(files, &mut remaining, &records::SHEET_LOCALS, FILE_VERSION)?;
    let harnesses: Vec<HarnessDefinition> =
        read_col_optional(files, &mut remaining, &records::HARNESSES, FILE_VERSION)?;

    // Board
    let board_doc: BoardDocument =
        read_doc_required(files, &mut remaining, &records::BOARD, FILE_VERSION)?;
    let placements: Vec<Placement> =
        read_col_required(files, &mut remaining, &records::PLACEMENTS, FILE_VERSION)?;
    let tracks: Vec<Track> =
        read_col_required(files, &mut remaining, &records::TRACKS, FILE_VERSION)?;
    let vias: Vec<Via> = read_col_required(files, &mut remaining, &records::VIAS, FILE_VERSION)?;
    let fills: Vec<Fill> = read_col_required(files, &mut remaining, &records::FILLS, FILE_VERSION)?;
    let keepouts: Vec<Keepout> =
        read_col_required(files, &mut remaining, &records::KEEPOUTS, FILE_VERSION)?;
    let blocks: Vec<Block> =
        read_col_required(files, &mut remaining, &records::BLOCKS, FILE_VERSION)?;
    let board_texts: Vec<BoardText> =
        read_col_optional(files, &mut remaining, &records::BOARD_TEXTS, FILE_VERSION)?;
    let raw_dimensions: Vec<PartDimension> =
        read_col_optional(files, &mut remaining, &records::DIMENSIONS, FILE_VERSION)?;
    let part_dimensions = reorder_dimensions(raw_dimensions, &board_doc.dimension_order)?;
    let raw_traces: Vec<IndexedModelTrace> =
        read_col_optional(files, &mut remaining, &records::MODEL_TRACES, FILE_VERSION)?;
    let model_traces = unpack_model_traces(raw_traces)?;
    let floorplan: Floorplan =
        read_doc_optional(files, &mut remaining, &records::FLOORPLAN, FILE_VERSION)?
            .unwrap_or_default();
    let interface = decode_interface(files, &mut remaining, FILE_VERSION)?;
    let assembly_links: Vec<AssemblyLink> = read_col_optional::<StoredAssemblyLink>(
        files,
        &mut remaining,
        &records::ASSEMBLY_LINKS,
        FILE_VERSION,
    )?
    .into_iter()
    .map(StoredAssemblyLink::into_link)
    .collect::<Result<Vec<_>>>()?;
    let panel: Option<PanelSpec> =
        read_doc_optional(files, &mut remaining, &records::PANEL, FILE_VERSION)?;
    let variants: AssemblyVariants =
        read_doc_optional(files, &mut remaining, &records::VARIANTS, FILE_VERSION)?
            .unwrap_or_default();
    let import_review: ImportReviewDocument =
        read_doc_optional(files, &mut remaining, &records::IMPORT_REVIEW, FILE_VERSION)?
            .unwrap_or_default();

    // Rules & waivers
    let rules = decode_rules(files, &mut remaining, FILE_VERSION)?;
    let waivers: Vec<Waiver> =
        read_col_optional(files, &mut remaining, &records::WAIVERS, FILE_VERSION)?;

    // Library & assets
    let library = decode_library(files, &mut remaining, FILE_VERSION, mode)?;

    // Drafts
    let drafts = decode_drafts(files, &mut remaining, FILE_VERSION)?;

    // Allow unified project-tree optional sections (multi-board assemblies,
    // linked mechanical designs, and disposable cache thumbnails).
    remaining.retain(|path| {
        !(path.starts_with("cache/")
            || (path.starts_with("assemblies/") && path.ends_with(".json"))
            || (path.starts_with("mechanical/") && path.ends_with(".sc")))
    });

    // Refuse any remaining unknown file by name.
    if let Some(extra) = remaining.iter().next() {
        return Err(Error::Invalid(format!(
            "container.entry: '{extra}' is not part of the project format"
        )));
    }

    let mut project = Project {
        name: manifest.name,
        next_id: manifest.next.id,
        library,
        instances: Shared::new(instances),
        occurrences: Shared::new(sheet_items.occurrences),
        wires: Shared::new(sheet_items.wires),
        junctions: Shared::new(sheet_items.junctions),
        next_net: manifest.next.net,
        nets: Shared::new(nets),
        placements: Shared::new(placements),
        tracks: Shared::new(tracks),
        vias: Shared::new(vias),
        board_size: board_doc.size,
        stackup: board_doc.stackup,
        fabrication: board_doc.fabrication,
        material_table: manifest.material_table,
        rules,
        board_shape: board_doc.shape,
        part_dimensions: Shared::new(part_dimensions),
        model_traces: Shared::new(model_traces),
        fills: Shared::new(fills),
        keepouts: Shared::new(keepouts),
        board_texts: Shared::new(board_texts),
        blocks: Shared::new(blocks),
        sheets: Sheets {
            list: sheets_doc.sheets,
            next: manifest.next.sheet,
            definitions: sheets_doc.definitions,
            uses: Shared::new(sheet_uses),
            locals: Shared::new(sheet_locals),
        },
        properties,
        labels: Shared::new(sheet_items.labels),
        sheet_symbols: Shared::new(sheet_items.sheet_symbols),
        drawings: Shared::new(sheet_items.drawings),
        buses: Shared::new(sheet_items.buses),
        bus_entries: Shared::new(sheet_items.bus_entries),
        harnesses: Shared::new(harnesses),
        production: Production {
            project_id: manifest.project_id,
            waivers,
            panel,
        },
        interface: Shared::new(interface),
        assembly_links: Shared::new(assembly_links),
        next_assembly_link: manifest.next.assembly_link,
        net_disagreements: import_review.net_disagreements,
        refused_import_tracks: import_review.refused_import_tracks,
        variants,
        floorplan: Shared::new(floorplan),
        id_lease: Default::default(),
    };

    super::unpack_occurrence_parts(&mut project, occurrence_parts)?;
    if mode == LoadMode::Full {
        validate::adopt_single_use_sheets(&mut project)?;
    }
    order::sort(&mut project);

    let file = EditorFile {
        version: FILE_VERSION,
        project,
        drafts,
    };
    if mode == LoadMode::Full {
        file.validate()?;
    }
    Ok(file)
}

// ---------------------------------------------------------------------------
// Manifest, Board, Sheets, Interface, Import Review stored shapes
// ---------------------------------------------------------------------------

/// Whether the `.sparksmith` tree describes a full project (the default,
/// with boards under `boards/<id>/`) or a single standalone board manifest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectKind {
    #[default]
    Project,
    Board,
}

/// One board listed in `sparksmith-project.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoardManifestEntry {
    pub id: String,
    pub name: String,
    pub path: String,
}

fn first_assembly_link_id() -> u32 {
    1
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IdCounters {
    id: Id,
    net: Id,
    sheet: u32,
    #[serde(default = "first_assembly_link_id")]
    assembly_link: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectManifest {
    #[serde(default)]
    kind: ProjectKind,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_id: Option<String>,
    material_table: u16,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    boards: Vec<BoardManifestEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    format_pending: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    metadata: BTreeMap<String, Value>,
    next: IdCounters,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SheetsDocument {
    sheets: Vec<Sheet>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    definitions: BTreeSet<SheetId>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BoardDocument {
    size: PointNm,
    #[serde(default, skip_serializing_if = "BoardShape::is_rectangle")]
    shape: BoardShape,
    stackup: Stackup,
    fabrication: Fabrication,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    dimension_order: Vec<Id>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InterfaceMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_id: Option<crate::ids::InterfaceSourceId>,
    #[serde(default)]
    next_slot: u32,
    #[serde(default)]
    next_datum: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retired: Vec<Slot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rules_off: Vec<AutoRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    published: Option<PublishedRecord>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportReviewDocument {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    net_disagreements: Vec<NetDisagreement>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    refused_import_tracks: Vec<RefusedTrack>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IndexedModelTrace {
    index: u64,
    feature: crate::model::dimension::FeatureRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    package: Option<crate::ids::PackageRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    design: Option<ContentHash>,
    status: crate::model::dimension::ReferenceStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    geometry: Option<crate::model::dimension::FeatureGeometry>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    note: String,
}

impl IndexedModelTrace {
    fn from_trace(index: u64, t: &ModelTrace) -> Self {
        Self {
            index,
            feature: t.feature.clone(),
            package: t.package,
            design: t.design,
            status: t.status,
            geometry: t.geometry,
            note: t.note.clone(),
        }
    }

    fn into_trace(self) -> ModelTrace {
        ModelTrace {
            feature: self.feature,
            package: self.package,
            design: self.design,
            status: self.status,
            geometry: self.geometry,
            note: self.note,
        }
    }
}

// ---------------------------------------------------------------------------
// Schematic sheet records (mixed collection without repeating `sheet`)
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum SheetRecord {
    Bus {
        id: BusId,
        kind: BusKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        points: Vec<PointNm>,
    },
    BusEntry {
        id: BusEntryId,
        bus: BusId,
        member: String,
        at: PointNm,
        delta: PointNm,
    },
    Drawing {
        id: Id,
        item: SheetItem,
    },
    Junction {
        id: Id,
        position: PointNm,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        placed: bool,
    },
    Label {
        id: Id,
        name: String,
        kind: LabelKind,
        position: PointNm,
        #[serde(default)]
        rotation: crate::library::Rotation,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        manual: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bus: Option<BusKind>,
    },
    Occurrence {
        id: Id,
        instance: Id,
        unit: crate::ids::UnitId,
        position: PointNm,
        rotation: crate::library::Rotation,
        mirror: bool,
    },
    SheetSymbol {
        id: Id,
        child: SheetId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        position: PointNm,
        size: PointNm,
        pins: Vec<SheetPin>,
    },
    Wire {
        id: Id,
        from: WireEnd,
        to: WireEnd,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        corners: Vec<Corner>,
    },
}

#[derive(Default)]
struct SheetItems {
    occurrences: Vec<SymbolOccurrence>,
    wires: Vec<Wire>,
    junctions: Vec<Junction>,
    labels: Vec<Label>,
    sheet_symbols: Vec<SheetSymbol>,
    drawings: Vec<SheetDrawing>,
    buses: Vec<Bus>,
    bus_entries: Vec<BusEntry>,
}

#[allow(clippy::too_many_arguments)]
fn encode_sheets(
    files: &mut FileSet,
    version: u32,
    sheets: &[Sheet],
    occurrences: &[SymbolOccurrence],
    wires: &[Wire],
    junctions: &[Junction],
    labels: &[Label],
    sheet_symbols: &[SheetSymbol],
    drawings: &[SheetDrawing],
    buses: &[Bus],
    bus_entries: &[BusEntry],
) -> Result<()> {
    let mut by_sheet: BTreeMap<SheetId, Vec<SheetRecord>> = BTreeMap::new();
    for sheet in sheets {
        by_sheet.insert(sheet.id, Vec::new());
    }
    let mut push = |sheet: SheetId, rec: SheetRecord| -> Result<()> {
        let Some(bucket) = by_sheet.get_mut(&sheet) else {
            return Err(Error::Invalid(format!(
                "schematic item references unknown sheet {}",
                sheet.0
            )));
        };
        bucket.push(rec);
        Ok(())
    };
    for o in occurrences {
        push(
            o.sheet,
            SheetRecord::Occurrence {
                id: o.id,
                instance: o.instance,
                unit: o.unit,
                position: o.position,
                rotation: o.rotation,
                mirror: o.mirror,
            },
        )?;
    }
    for w in wires {
        push(
            w.sheet,
            SheetRecord::Wire {
                id: w.id,
                from: w.from,
                to: w.to,
                corners: w.corners.clone(),
            },
        )?;
    }
    for j in junctions {
        push(
            j.sheet,
            SheetRecord::Junction {
                id: j.id,
                position: j.position,
                placed: j.placed,
            },
        )?;
    }
    for l in labels {
        push(
            l.sheet,
            SheetRecord::Label {
                id: l.id,
                name: l.name.clone(),
                kind: l.kind,
                position: l.position,
                rotation: l.rotation,
                manual: l.manual,
                bus: l.bus.clone(),
            },
        )?;
    }
    for s in sheet_symbols {
        push(
            s.sheet,
            SheetRecord::SheetSymbol {
                id: s.id,
                child: s.child,
                name: s.name.clone(),
                position: s.position,
                size: s.size,
                pins: s.pins.clone(),
            },
        )?;
    }
    for d in drawings {
        push(
            d.sheet,
            SheetRecord::Drawing {
                id: d.id,
                item: d.item.clone(),
            },
        )?;
    }
    for b in buses {
        push(
            b.sheet,
            SheetRecord::Bus {
                id: b.id,
                kind: b.kind.clone(),
                label: b.label.clone(),
                points: b.points.clone(),
            },
        )?;
    }
    for e in bus_entries {
        push(
            e.sheet,
            SheetRecord::BusEntry {
                id: e.id,
                bus: e.bus,
                member: e.member.clone(),
                at: e.at,
                delta: e.delta,
            },
        )?;
    }
    for (sheet_id, items) in by_sheet {
        let path = format!("boards/main/schematic/sheet-{}.jsonl", sheet_id.0);
        let mut header = Map::new();
        header.insert("sheet".into(), Value::from(sheet_id.0));
        let bytes = layout::write_collection(&records::SHEET, version, &header, &items)?;
        files.insert_text(&path, bytes)?;
    }
    Ok(())
}

fn decode_sheets(
    files: &FileSet,
    remaining: &mut BTreeSet<&str>,
    sheets: &[Sheet],
    version: u32,
) -> Result<SheetItems> {
    let mut out = SheetItems::default();
    for sheet in sheets {
        let path = format!("boards/main/schematic/sheet-{}.jsonl", sheet.id.0);
        let bytes = take_required(files, remaining, &path)?;
        let parsed: CollectionFile<SheetRecord> =
            layout::read_collection(&path, bytes, &records::SHEET, version)?;
        let header_sheet = parsed.header.get("sheet").and_then(Value::as_u64);
        if header_sheet != Some(u64::from(sheet.id.0)) {
            let found = header_sheet
                .map(|n| n.to_string())
                .unwrap_or_else(|| "missing".to_owned());
            return Err(Error::Invalid(format!(
                "{path}, line 1: header sheet {found} does not match file sheet {}",
                sheet.id.0
            )));
        }
        for rec in parsed.records {
            match rec {
                SheetRecord::Bus {
                    id,
                    kind,
                    label,
                    points,
                } => out.buses.push(Bus {
                    id,
                    sheet: sheet.id,
                    points,
                    label,
                    kind,
                }),
                SheetRecord::BusEntry {
                    id,
                    bus,
                    member,
                    at,
                    delta,
                } => out.bus_entries.push(BusEntry {
                    id,
                    sheet: sheet.id,
                    at,
                    delta,
                    bus,
                    member,
                }),
                SheetRecord::Drawing { id, item } => out.drawings.push(SheetDrawing {
                    id,
                    sheet: sheet.id,
                    item,
                }),
                SheetRecord::Junction {
                    id,
                    position,
                    placed,
                } => out.junctions.push(Junction {
                    id,
                    sheet: sheet.id,
                    position,
                    placed,
                }),
                SheetRecord::Label {
                    id,
                    name,
                    kind,
                    position,
                    rotation,
                    manual,
                    bus,
                } => out.labels.push(Label {
                    id,
                    sheet: sheet.id,
                    name,
                    kind,
                    position,
                    rotation,
                    manual,
                    bus,
                }),
                SheetRecord::Occurrence {
                    id,
                    instance,
                    unit,
                    position,
                    rotation,
                    mirror,
                } => out.occurrences.push(SymbolOccurrence {
                    id,
                    sheet: sheet.id,
                    instance,
                    unit,
                    position,
                    rotation,
                    mirror,
                }),
                SheetRecord::SheetSymbol {
                    id,
                    child,
                    name,
                    position,
                    size,
                    pins,
                } => out.sheet_symbols.push(SheetSymbol {
                    id,
                    sheet: sheet.id,
                    child,
                    name,
                    position,
                    size,
                    pins,
                }),
                SheetRecord::Wire {
                    id,
                    from,
                    to,
                    corners,
                } => out.wires.push(Wire {
                    id,
                    sheet: sheet.id,
                    from,
                    to,
                    corners,
                }),
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Null-free wrappers for AssemblyLink ClearanceGrid, Rules, and RuleProfile
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredClearanceGrid {
    origin: PointNm,
    step_nm: Nm,
    cols: u32,
    rows: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    top_nm: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    bottom_nm: Vec<i64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredClearanceEnvelope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_sha256: Option<ContentHash>,
    grid: StoredClearanceGrid,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredAssemblyLink {
    id: AssemblyLinkId,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    label: String,
    assembly_hint: String,
    design_hint: String,
    component: String,
    file_sha256: ContentHash,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    board_revision: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    board_sha256: Option<ContentHash>,
    next_ref: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    references: Vec<FollowedFace>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    bindings: Vec<AssemblyBinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    consumers: Vec<Consumer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unexported: Vec<UnexportedUse>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cycles: Vec<AssemblyCycle>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    agreed: Vec<crate::model::interface::PublishedDatum>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clearance: Option<StoredClearanceEnvelope>,
}

impl StoredAssemblyLink {
    fn from_link(link: AssemblyLink) -> Self {
        let AssemblyLink {
            id,
            label,
            assembly_hint,
            design_hint,
            component,
            file_sha256,
            board_revision,
            references,
            bindings,
            consumers,
            board_sha256,
            unexported,
            cycles,
            agreed,
            clearance,
            next_ref,
        } = link;
        let encode_cells = |cells: Vec<Option<Nm>>| -> Vec<i64> {
            cells.into_iter().map(|c| c.map_or(-1, Nm::get)).collect()
        };
        Self {
            id,
            label,
            assembly_hint,
            design_hint,
            component,
            file_sha256,
            board_revision,
            board_sha256,
            next_ref,
            references,
            bindings,
            consumers,
            unexported,
            cycles,
            agreed,
            clearance: clearance.map(|env| StoredClearanceEnvelope {
                source_sha256: env.source_sha256,
                grid: StoredClearanceGrid {
                    origin: env.grid.origin,
                    step_nm: env.grid.step_nm,
                    cols: env.grid.cols,
                    rows: env.grid.rows,
                    top_nm: encode_cells(env.grid.top_nm),
                    bottom_nm: encode_cells(env.grid.bottom_nm),
                },
            }),
        }
    }

    fn into_link(self) -> Result<AssemblyLink> {
        let decode_cells = |cells: Vec<i64>| -> Result<Vec<Option<Nm>>> {
            cells
                .into_iter()
                .map(|v| {
                    if v == -1 {
                        Ok(None)
                    } else if v >= 0 {
                        Nm::new(v).map(Some)
                    } else {
                        Err(Error::Invalid(format!(
                            "boards/main/assembly-links.jsonl: invalid clearance cell value {v}"
                        )))
                    }
                })
                .collect()
        };
        let clearance = match self.clearance {
            None => None,
            Some(env) => Some(ClearanceEnvelope {
                source_sha256: env.source_sha256,
                grid: ClearanceGrid {
                    origin: env.grid.origin,
                    step_nm: env.grid.step_nm,
                    cols: env.grid.cols,
                    rows: env.grid.rows,
                    top_nm: decode_cells(env.grid.top_nm)?,
                    bottom_nm: decode_cells(env.grid.bottom_nm)?,
                },
            }),
        };
        Ok(AssemblyLink {
            id: self.id,
            label: self.label,
            assembly_hint: self.assembly_hint,
            design_hint: self.design_hint,
            component: self.component,
            file_sha256: self.file_sha256,
            board_revision: self.board_revision,
            references: self.references,
            bindings: self.bindings,
            consumers: self.consumers,
            board_sha256: self.board_sha256,
            unexported: self.unexported,
            cycles: self.cycles,
            agreed: self.agreed,
            clearance,
            next_ref: self.next_ref,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StoredRuleValue {
    Length(Nm),
    Area(u64),
    Angle(Angle),
    Fraction(f64),
    Ratio(f64),
    RatioUnchecked,
    Count(u32),
    Flag(bool),
    Connection(PadConnection),
    ViaTenting(ViaTenting),
}

impl From<RuleValue> for StoredRuleValue {
    fn from(value: RuleValue) -> Self {
        match value {
            RuleValue::Length(v) => Self::Length(v),
            RuleValue::Area(v) => Self::Area(v),
            RuleValue::Angle(v) => Self::Angle(v),
            RuleValue::Fraction(v) => Self::Fraction(v),
            RuleValue::Ratio(Some(v)) => Self::Ratio(v),
            RuleValue::Ratio(None) => Self::RatioUnchecked,
            RuleValue::Count(n) => Self::Count(n),
            RuleValue::Flag(b) => Self::Flag(b),
            RuleValue::Connection(c) => Self::Connection(c),
            RuleValue::ViaTenting(t) => Self::ViaTenting(t),
        }
    }
}

impl From<StoredRuleValue> for RuleValue {
    fn from(value: StoredRuleValue) -> Self {
        match value {
            StoredRuleValue::Length(v) => Self::Length(v),
            StoredRuleValue::Area(v) => Self::Area(v),
            StoredRuleValue::Angle(v) => Self::Angle(v),
            StoredRuleValue::Fraction(v) => Self::Fraction(v),
            StoredRuleValue::Ratio(v) => Self::Ratio(Some(v)),
            StoredRuleValue::RatioUnchecked => Self::Ratio(None),
            StoredRuleValue::Count(n) => Self::Count(n),
            StoredRuleValue::Flag(b) => Self::Flag(b),
            StoredRuleValue::Connection(c) => Self::Connection(c),
            StoredRuleValue::ViaTenting(t) => Self::ViaTenting(t),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRuleOverride {
    key: RuleKey,
    value: StoredRuleValue,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRules {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current: Option<CurrentRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    #[serde(default = "first_class_id")]
    next_class: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    next_pair: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    next_group: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    overrides: Vec<StoredRuleOverride>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    net_classes: Vec<NetClass>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    assignments: Vec<NetClassAssignment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    patterns: Vec<NetClassPattern>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    class_clearances: Vec<ClassClearance>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    diff_pairs: Vec<DiffPair>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    length_groups: Vec<LengthGroup>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    net_profiles: Vec<NetProfileOverride>,
}

fn first_class_id() -> u32 {
    1
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCaseData {
    when: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<Value>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unchecked: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unclear: Option<UnclearData>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredEntryData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<Value>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unchecked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    formula: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unclear: Option<UnclearData>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cases: Vec<StoredCaseData>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredProfile {
    id: String,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fabricator: Option<String>,
    source: crate::rules::ProfileSource,
    drill_files: crate::rules::DrillFiles,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boards: Option<crate::rules::ProfileBoards>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    panel: Option<crate::rules::PanelProfileLimits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current_table: Option<crate::rules::current::CurrentTable>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    drill_rules: Vec<crate::rules::DrillRule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    charges: Vec<crate::rules::Charge>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    options: Vec<crate::rules::FabOption>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    chosen: BTreeMap<String, String>,
    rules: BTreeMap<String, StoredEntryData>,
}

impl StoredProfile {
    fn from_profile(profile: RuleProfile) -> Self {
        let data: ProfileData = profile.into();
        let rules = data
            .rules
            .into_iter()
            .map(|(k, entry)| {
                let (value, unchecked) = match entry.value.0 {
                    Some(Value::Null) => (None, true),
                    other => (other, false),
                };
                let cases = entry
                    .cases
                    .into_iter()
                    .map(|c| {
                        let (cv, cu) = if c.value.is_null() {
                            (None, true)
                        } else {
                            (Some(c.value), false)
                        };
                        StoredCaseData {
                            when: c.when,
                            value: cv,
                            unchecked: cu,
                            source: c.source,
                            unclear: c.unclear,
                        }
                    })
                    .collect();
                (
                    k,
                    StoredEntryData {
                        value,
                        unchecked,
                        formula: entry.formula,
                        source: entry.source,
                        unclear: entry.unclear,
                        cases,
                    },
                )
            })
            .collect();
        Self {
            id: data.id,
            name: data.name,
            fabricator: data.fabricator,
            source: data.source,
            drill_files: data.drill_files,
            boards: data.boards,
            panel: data.panel,
            current_table: data.current_table,
            drill_rules: data.drill_rules,
            charges: data.charges,
            options: data.options,
            chosen: data.chosen,
            rules,
        }
    }

    fn into_profile(self) -> Result<RuleProfile> {
        let mut rules = BTreeMap::new();
        for (k, entry) in self.rules {
            if entry.unchecked && entry.value.is_some() {
                return Err(Error::Invalid(format!(
                    "rules/profile.json: rule \"{k}\" cannot set both value and unchecked"
                )));
            }
            let value = if entry.unchecked {
                Missing(Some(Value::Null))
            } else {
                Missing(entry.value)
            };
            let mut cases = Vec::with_capacity(entry.cases.len());
            for c in entry.cases {
                let cv = match (c.unchecked, c.value) {
                    (true, None) => Value::Null,
                    (false, Some(v)) => v,
                    _ => {
                        return Err(Error::Invalid(format!(
                            "rules/profile.json: case in rule \"{k}\" must set exactly one of value or unchecked"
                        )));
                    }
                };
                cases.push(CaseData {
                    when: c.when,
                    value: cv,
                    source: c.source,
                    unclear: c.unclear,
                });
            }
            rules.insert(
                k,
                EntryData {
                    value,
                    formula: entry.formula,
                    source: entry.source,
                    unclear: entry.unclear,
                    cases,
                },
            );
        }
        let data = ProfileData {
            current_table: self.current_table,
            id: self.id,
            name: self.name,
            fabricator: self.fabricator,
            source: self.source,
            drill_files: self.drill_files,
            boards: self.boards,
            panel: self.panel,
            drill_rules: self.drill_rules,
            charges: self.charges,
            options: self.options,
            chosen: self.chosen,
            rules,
        };
        RuleProfile::try_from(data).map_err(|e| Error::Invalid(format!("rules/profile.json: {e}")))
    }
}

fn encode_rules(files: &mut FileSet, version: u32, rules: ProjectRules) -> Result<()> {
    let ProjectRules {
        current,
        profile,
        source,
        overrides,
        net_classes,
        assignments,
        patterns,
        class_clearances,
        next_class,
        diff_pairs,
        length_groups,
        next_pair,
        next_group,
        net_profiles,
    } = rules;
    if let Some(profile) = profile {
        let stored = StoredProfile::from_profile(profile);
        put_doc(files, &records::RULE_PROFILE, version, &stored)?;
    }
    let has_rules = current.is_some()
        || source.is_some()
        || !overrides.is_empty()
        || !net_classes.is_empty()
        || !assignments.is_empty()
        || !patterns.is_empty()
        || !class_clearances.is_empty()
        || next_class != first_class_id()
        || !diff_pairs.is_empty()
        || !length_groups.is_empty()
        || next_pair != 0
        || next_group != 0
        || !net_profiles.is_empty();
    if has_rules {
        let stored = StoredRules {
            current,
            source,
            next_class,
            next_pair,
            next_group,
            overrides: overrides
                .into_iter()
                .map(|o| StoredRuleOverride {
                    key: o.key,
                    value: o.value.into(),
                })
                .collect(),
            net_classes,
            assignments,
            patterns,
            class_clearances,
            diff_pairs,
            length_groups,
            net_profiles,
        };
        put_doc(files, &records::RULES, version, &stored)?;
    }
    Ok(())
}

fn decode_rules(
    files: &FileSet,
    remaining: &mut BTreeSet<&str>,
    version: u32,
) -> Result<ProjectRules> {
    let profile =
        read_doc_optional::<StoredProfile>(files, remaining, &records::RULE_PROFILE, version)?
            .map(StoredProfile::into_profile)
            .transpose()?;
    let stored = read_doc_optional::<StoredRules>(files, remaining, &records::RULES, version)?;
    let mut rules = ProjectRules {
        profile,
        ..ProjectRules::default()
    };
    if let Some(s) = stored {
        rules.current = s.current;
        rules.source = s.source;
        rules.next_class = s.next_class;
        rules.next_pair = s.next_pair;
        rules.next_group = s.next_group;
        rules.overrides = s
            .overrides
            .into_iter()
            .map(|o| RuleOverride {
                key: o.key,
                value: o.value.into(),
            })
            .collect();
        rules.net_classes = s.net_classes;
        rules.assignments = s.assignments;
        rules.patterns = s.patterns;
        rules.class_clearances = s.class_clearances;
        rules.diff_pairs = s.diff_pairs;
        rules.length_groups = s.length_groups;
        rules.net_profiles = s.net_profiles;
    }
    Ok(rules)
}

// ---------------------------------------------------------------------------
// Library snapshot & assets
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AssetIndexRecord {
    hash: ContentHash,
    media_type: String,
}

fn kind_folder(kind: DefinitionKind) -> &'static str {
    match kind {
        DefinitionKind::Component => "components",
        DefinitionKind::Symbol => "symbols",
        DefinitionKind::Package => "packages",
        DefinitionKind::Footprint => "footprints",
        DefinitionKind::Binding => "bindings",
        DefinitionKind::QuantityKind => "quantity-kinds",
        DefinitionKind::Field => "fields",
        DefinitionKind::Part => "parts",
        DefinitionKind::Model => "models",
        DefinitionKind::PackageRow => "package-rows",
    }
}

fn parse_kind_folder(name: &str) -> Option<DefinitionKind> {
    match name {
        "components" => Some(DefinitionKind::Component),
        "symbols" => Some(DefinitionKind::Symbol),
        "packages" => Some(DefinitionKind::Package),
        "footprints" => Some(DefinitionKind::Footprint),
        "bindings" => Some(DefinitionKind::Binding),
        "quantity-kinds" => Some(DefinitionKind::QuantityKind),
        "fields" => Some(DefinitionKind::Field),
        "parts" => Some(DefinitionKind::Part),
        "models" => Some(DefinitionKind::Model),
        "package-rows" => Some(DefinitionKind::PackageRow),
        _ => None,
    }
}

fn revision_path(kind: DefinitionKind, id: DefinitionId, revision: Revision) -> String {
    format!(
        "library/{}/{}/r{:04}.json",
        kind_folder(kind),
        id.0,
        revision.0
    )
}

fn encode_revisions<T: Serialize>(
    files: &mut FileSet,
    version: u32,
    kind: DefinitionKind,
    items: &[Published<T>],
) -> Result<()> {
    for rev in items {
        let path = revision_path(kind, rev.id, rev.revision);
        let bytes = layout::write_document(&records::LIBRARY_REVISION, version, rev)?;
        files.insert_text(&path, bytes)?;
    }
    Ok(())
}

fn encode_library(files: &mut FileSet, version: u32, library: Library) -> Result<()> {
    let Library {
        components,
        symbols,
        packages,
        footprints,
        bindings,
        quantity_kinds,
        fields,
        parts,
        models,
        package_rows,
        origins,
        assets,
        generated,
        reviews,
    } = library;

    encode_revisions(files, version, DefinitionKind::Component, &components)?;
    encode_revisions(files, version, DefinitionKind::Symbol, &symbols)?;
    encode_revisions(files, version, DefinitionKind::Package, &packages)?;
    encode_revisions(files, version, DefinitionKind::Footprint, &footprints)?;
    encode_revisions(files, version, DefinitionKind::Binding, &bindings)?;
    encode_revisions(
        files,
        version,
        DefinitionKind::QuantityKind,
        &quantity_kinds,
    )?;
    encode_revisions(files, version, DefinitionKind::Field, &fields)?;
    encode_revisions(files, version, DefinitionKind::Part, &parts)?;
    encode_revisions(files, version, DefinitionKind::Model, &models)?;
    encode_revisions(files, version, DefinitionKind::PackageRow, &package_rows)?;

    if !origins.is_empty() {
        put_col(files, &records::LIBRARY_ORIGINS, version, &origins[..])?;
    }
    if !assets.is_empty() {
        let index: Vec<AssetIndexRecord> = assets
            .iter()
            .map(|a| AssetIndexRecord {
                hash: a.hash,
                media_type: a.media_type.clone(),
            })
            .collect();
        put_col(files, &records::LIBRARY_ASSETS, version, &index)?;
        for asset in assets.iter() {
            let expected_path = format!("{ASSET_FOLDER}{}", asset.hash);
            let actual_path = files.insert_asset(&asset.data)?;
            if actual_path != expected_path {
                return Err(Error::Invalid(format!(
                    "asset {} bytes do not match its recorded hash",
                    asset.hash
                )));
            }
        }
    }
    if !generated.is_empty() {
        put_col(files, &records::LIBRARY_GENERATED, version, &generated[..])?;
    }
    if !reviews.is_empty() {
        put_col(files, &records::LIBRARY_REVIEWS, version, &reviews[..])?;
    }
    Ok(())
}

fn decode_revision<T: DeserializeOwned + Serialize>(
    path: &str,
    bytes: &[u8],
    expected_id: DefinitionId,
    expected_rev: Revision,
    version: u32,
) -> Result<Published<T>> {
    let rev: Published<T> =
        layout::read_document(path, bytes, &records::LIBRARY_REVISION, version)?;
    if rev.id != expected_id || rev.revision != expected_rev {
        return Err(Error::Invalid(format!(
            "container.entry: '{path}' holds {} {} but its path names {} {}",
            rev.id, rev.revision, expected_id, expected_rev
        )));
    }
    Ok(rev)
}

fn parse_revision_path(path: &str) -> Option<(DefinitionKind, DefinitionId, Revision)> {
    let rest = path.strip_prefix("library/")?;
    let mut parts = rest.split('/');
    let kind = parse_kind_folder(parts.next()?)?;
    let id_str = parts.next()?;
    let file = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let id = id_str.parse::<u64>().ok()?;
    if id.to_string() != id_str {
        return None;
    }
    let rev_str = file.strip_prefix('r')?.strip_suffix(".json")?;
    let rev = rev_str.parse::<u32>().ok()?;
    if format!("r{rev:04}.json") != file {
        return None;
    }
    Some((kind, DefinitionId(id), Revision(rev)))
}

fn decode_library(
    files: &FileSet,
    remaining: &mut BTreeSet<&str>,
    version: u32,
    mode: LoadMode,
) -> Result<Library> {
    let mut components = Vec::new();
    let mut symbols = Vec::new();
    let mut packages = Vec::new();
    let mut footprints = Vec::new();
    let mut bindings = Vec::new();
    let mut quantity_kinds = Vec::new();
    let mut fields = Vec::new();
    let mut parts = Vec::new();
    let mut models = Vec::new();
    let mut package_rows = Vec::new();

    let lib_paths: Vec<String> = remaining
        .iter()
        .filter(|p| p.starts_with("library/") && p.ends_with(".json"))
        .map(|p| (*p).to_owned())
        .collect();
    for path in lib_paths {
        let Some((kind, id, rev)) = parse_revision_path(&path) else {
            return Err(Error::Invalid(format!(
                "container.entry: '{path}' is not a valid library revision path"
            )));
        };
        let bytes = take_required(files, remaining, &path)?;
        match kind {
            DefinitionKind::Component => {
                components.push(decode_revision(&path, bytes, id, rev, version)?);
            }
            DefinitionKind::Symbol => {
                symbols.push(decode_revision(&path, bytes, id, rev, version)?);
            }
            DefinitionKind::Package => {
                packages.push(decode_revision(&path, bytes, id, rev, version)?);
            }
            DefinitionKind::Footprint => {
                footprints.push(decode_revision(&path, bytes, id, rev, version)?);
            }
            DefinitionKind::Binding => {
                bindings.push(decode_revision(&path, bytes, id, rev, version)?);
            }
            DefinitionKind::QuantityKind => {
                quantity_kinds.push(decode_revision(&path, bytes, id, rev, version)?);
            }
            DefinitionKind::Field => {
                fields.push(decode_revision(&path, bytes, id, rev, version)?);
            }
            DefinitionKind::Part => {
                parts.push(decode_revision(&path, bytes, id, rev, version)?);
            }
            DefinitionKind::Model => {
                models.push(decode_revision(&path, bytes, id, rev, version)?);
            }
            DefinitionKind::PackageRow => {
                package_rows.push(decode_revision(&path, bytes, id, rev, version)?);
            }
        }
    }

    let origins: Vec<OriginRecord> =
        read_col_optional(files, remaining, &records::LIBRARY_ORIGINS, version)?;
    let asset_index: Vec<AssetIndexRecord> =
        read_col_optional(files, remaining, &records::LIBRARY_ASSETS, version)?;
    let mut assets = Vec::with_capacity(asset_index.len());
    for entry in asset_index {
        let path = format!("{ASSET_FOLDER}{}", entry.hash);
        let data = match mode {
            LoadMode::Full => {
                if !remaining.remove(path.as_str()) {
                    return Err(Error::Invalid(format!(
                        "container.asset_missing: asset {} is missing from the container (expected entry {path})",
                        entry.hash
                    )));
                }
                match files.get(&path) {
                    Some(FileBytes::Asset(shared)) => shared.clone(),
                    Some(FileBytes::Text(bytes)) => AssetBytes::new(bytes.to_vec()),
                    None => {
                        return Err(Error::Invalid(format!(
                            "container.asset_missing: asset {} is missing from the container (expected entry {path})",
                            entry.hash
                        )));
                    }
                }
            }
            LoadMode::Summary => {
                remaining.remove(path.as_str());
                AssetBytes::default()
            }
        };
        assets.push(PackedAsset {
            hash: entry.hash,
            media_type: entry.media_type,
            data,
        });
    }
    // Check for any unreferenced asset entries left in `remaining`.
    if let Some(extra_asset) = remaining.iter().find(|p| p.starts_with(ASSET_FOLDER)) {
        return Err(Error::Invalid(format!(
            "container.asset: container entry \"{extra_asset}\" is not an asset the project packs"
        )));
    }

    let generated: Vec<GeneratedPart> =
        read_col_optional(files, remaining, &records::LIBRARY_GENERATED, version)?;
    let reviews: Vec<PublishedReview> =
        read_col_optional(files, remaining, &records::LIBRARY_REVIEWS, version)?;

    Ok(Library {
        components: Shared::new(components),
        symbols: Shared::new(symbols),
        packages: Shared::new(packages),
        footprints: Shared::new(footprints),
        bindings: Shared::new(bindings),
        quantity_kinds: Shared::new(quantity_kinds),
        fields: Shared::new(fields),
        parts: Shared::new(parts),
        models: Shared::new(models),
        package_rows: Shared::new(package_rows),
        origins: Shared::new(origins),
        assets: Shared::new(assets),
        generated: Shared::new(generated),
        reviews: Shared::new(reviews),
    })
}

// ---------------------------------------------------------------------------
// Drafts
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DraftsDocument {
    grid: Grid,
    #[serde(default, skip_serializing_if = "SymbolConventions::is_default")]
    symbols: SymbolConventions,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    order: Vec<DefinitionId>,
}

fn encode_drafts(files: &mut FileSet, version: u32, drafts: &Drafts) -> Result<()> {
    let Drafts {
        items,
        grid,
        symbols,
    } = drafts;
    if items.is_empty() && *grid == Grid::default() && symbols.is_default() {
        return Ok(());
    }
    let doc = DraftsDocument {
        grid: *grid,
        symbols: *symbols,
        order: items.iter().map(|d| d.id).collect(),
    };
    put_doc(files, &records::DRAFTS_SETTINGS, version, &doc)?;
    for draft in items {
        let path = format!(
            "drafts/{}/{}.json",
            kind_folder(draft.definition.kind()),
            draft.id.0
        );
        let bytes = layout::write_document(&records::DRAFT_ITEM, version, draft)?;
        files.insert_text(&path, bytes)?;
    }
    Ok(())
}

fn parse_draft_path(path: &str) -> Option<(DefinitionKind, DefinitionId)> {
    let rest = path.strip_prefix("drafts/")?;
    let mut parts = rest.split('/');
    let kind = parse_kind_folder(parts.next()?)?;
    let file = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let id_str = file.strip_suffix(".json")?;
    let id = id_str.parse::<u64>().ok()?;
    if id.to_string() != id_str {
        return None;
    }
    Some((kind, DefinitionId(id)))
}

fn decode_drafts(files: &FileSet, remaining: &mut BTreeSet<&str>, version: u32) -> Result<Drafts> {
    let settings: Option<DraftsDocument> =
        read_doc_optional(files, remaining, &records::DRAFTS_SETTINGS, version)?;
    let draft_paths: Vec<String> = remaining
        .iter()
        .filter(|p| p.starts_with("drafts/") && *p != &records::DRAFTS_SETTINGS.path)
        .map(|p| (*p).to_owned())
        .collect();
    if settings.is_none() && !draft_paths.is_empty() {
        return Err(Error::Invalid(format!(
            "drafts/{} is missing while draft files are present",
            "drafts.json"
        )));
    }
    let mut by_id: BTreeMap<DefinitionId, Draft> = BTreeMap::new();
    for path in draft_paths {
        let Some((kind, id)) = parse_draft_path(&path) else {
            return Err(Error::Invalid(format!(
                "container.entry: '{path}' is not a valid draft path"
            )));
        };
        let bytes = take_required(files, remaining, &path)?;
        let draft: Draft = layout::read_document(&path, bytes, &records::DRAFT_ITEM, version)?;
        if draft.id != id || draft.definition.kind() != kind {
            return Err(Error::Invalid(format!(
                "container.entry: '{path}' holds {} {} which does not match its path",
                kind_folder(draft.definition.kind()),
                draft.id
            )));
        }
        if by_id.insert(id, draft).is_some() {
            return Err(Error::Invalid(format!(
                "container.entry: '{path}' repeats draft lineage {id}"
            )));
        }
    }
    let Some(settings) = settings else {
        return Ok(Drafts::default());
    };
    let mut items = Vec::with_capacity(settings.order.len());
    for id in settings.order {
        let Some(draft) = by_id.remove(&id) else {
            return Err(Error::Invalid(format!(
                "drafts/drafts.json: order names draft {id} which has no file (or repeats it)"
            )));
        };
        items.push(draft);
    }
    if let Some((extra, _)) = by_id.into_iter().next() {
        return Err(Error::Invalid(format!(
            "drafts/drafts.json: order omits draft {extra}"
        )));
    }
    Ok(Drafts {
        items,
        grid: settings.grid,
        symbols: settings.symbols,
    })
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn decode_interface(
    files: &FileSet,
    remaining: &mut BTreeSet<&str>,
    version: u32,
) -> Result<InterfaceTable> {
    let meta: Option<InterfaceMeta> =
        read_doc_optional(files, remaining, &records::INTERFACE_META, version)?;
    let datums: Vec<InterfaceDatum> =
        read_col_optional(files, remaining, &records::INTERFACE_DATUMS, version)?;
    if meta.is_none() && !datums.is_empty() {
        return Err(Error::Invalid(format!(
            "{} is missing while {} holds datums",
            records::INTERFACE_META.path,
            records::INTERFACE_DATUMS.path
        )));
    }
    Ok(match meta {
        None => InterfaceTable::default(),
        Some(m) => InterfaceTable {
            source_id: m.source_id,
            next_slot: m.next_slot,
            next_datum: m.next_datum,
            datums,
            retired: m.retired,
            rules_off: m.rules_off,
            published: m.published,
        },
    })
}

fn reorder_dimensions(dimensions: Vec<PartDimension>, order: &[Id]) -> Result<Vec<PartDimension>> {
    if dimensions.is_empty() && order.is_empty() {
        return Ok(Vec::new());
    }
    let mut by_id: BTreeMap<Id, PartDimension> =
        dimensions.into_iter().map(|d| (d.id, d)).collect();
    if order.len() != by_id.len() {
        return Err(Error::Invalid(format!(
            "boards/main/board.json: dimension_order has {} ids, but boards/main/dimensions.jsonl has {}",
            order.len(),
            by_id.len()
        )));
    }
    let mut ordered = Vec::with_capacity(order.len());
    for id in order {
        let Some(dim) = by_id.remove(id) else {
            return Err(Error::Invalid(format!(
                "boards/main/board.json: dimension_order names unknown or duplicate dimension id {id}"
            )));
        };
        ordered.push(dim);
    }
    Ok(ordered)
}

fn unpack_model_traces(raw: Vec<IndexedModelTrace>) -> Result<Vec<ModelTrace>> {
    let mut out = Vec::with_capacity(raw.len());
    for (expected, item) in raw.into_iter().enumerate() {
        if item.index != expected as u64 {
            return Err(Error::Invalid(format!(
                "boards/main/model-traces.jsonl: expected index {expected}, found {}",
                item.index
            )));
        }
        out.push(item.into_trace());
    }
    Ok(out)
}

fn check_manifest_version(bytes: &[u8]) -> Result<()> {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return Ok(());
    };
    if let Some(version) = value.get("version").and_then(Value::as_u64)
        && version != u64::from(FILE_VERSION)
    {
        return Err(Error::Unsupported(format!(
            "this file is format version {version}; this build of {} reads only version {FILE_VERSION}",
            crate::product::NAME
        )));
    }
    Ok(())
}

fn put_doc<T: Serialize>(
    files: &mut FileSet,
    layout: &records::DocumentLayout,
    version: u32,
    value: &T,
) -> Result<()> {
    let bytes = layout::write_document(layout, version, value)?;
    files.insert_text(layout.path, bytes)
}

fn put_col<T: Serialize>(
    files: &mut FileSet,
    collection: &records::Collection,
    version: u32,
    records: &[T],
) -> Result<()> {
    let bytes = layout::write_collection(collection, version, &Map::new(), records)?;
    files.insert_text(collection.path, bytes)
}

fn take_required<'a>(
    files: &'a FileSet,
    remaining: &mut BTreeSet<&str>,
    path: &str,
) -> Result<&'a [u8]> {
    if !remaining.remove(path) {
        return Err(Error::Invalid(format!(
            "container.entry: the container has no {path}"
        )));
    }
    files
        .get(path)
        .map(FileBytes::as_slice)
        .ok_or_else(|| Error::Invalid(format!("container.entry: the container has no {path}")))
}

fn read_doc_required<T: DeserializeOwned + Serialize>(
    files: &FileSet,
    remaining: &mut BTreeSet<&str>,
    layout: &records::DocumentLayout,
    version: u32,
) -> Result<T> {
    let bytes = take_required(files, remaining, layout.path)?;
    layout::read_document(layout.path, bytes, layout, version)
}

fn read_doc_optional<T: DeserializeOwned + Serialize>(
    files: &FileSet,
    remaining: &mut BTreeSet<&str>,
    layout: &records::DocumentLayout,
    version: u32,
) -> Result<Option<T>> {
    if !remaining.remove(layout.path) {
        return Ok(None);
    }
    let Some(bytes) = files.get(layout.path) else {
        return Ok(None);
    };
    layout::read_document(layout.path, bytes.as_slice(), layout, version).map(Some)
}

fn read_col_required<T: DeserializeOwned + Serialize>(
    files: &FileSet,
    remaining: &mut BTreeSet<&str>,
    collection: &records::Collection,
    version: u32,
) -> Result<Vec<T>> {
    let bytes = take_required(files, remaining, collection.path)?;
    Ok(layout::read_collection(collection.path, bytes, collection, version)?.records)
}

fn read_col_optional<T: DeserializeOwned + Serialize>(
    files: &FileSet,
    remaining: &mut BTreeSet<&str>,
    collection: &records::Collection,
    version: u32,
) -> Result<Vec<T>> {
    if !remaining.remove(collection.path) {
        return Ok(Vec::new());
    }
    let Some(bytes) = files.get(collection.path) else {
        return Ok(Vec::new());
    };
    Ok(layout::read_collection(collection.path, bytes.as_slice(), collection, version)?.records)
}
