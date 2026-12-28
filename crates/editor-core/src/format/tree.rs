//! Whole-document project tree codec (docs/file-format.md, slice F3):
//! pure, bounded, deterministic conversion between [`EditorFile`] and
//! [`FileSet`].
//!
//! Every file in the tree carries `"version": 1` ([`FILE_VERSION`]) and uses
//! Layout A (`.jsonl`, [`layout::write_collection`]) or Layout B (`.json`,
//! [`layout::write_document`]), while binary assets live strictly under
//! `assets/sha256/<hash>` as shared [`FileBytes::Asset`] references.
//!
//! Board-scoped files live under `boards/<slug>/` resolved dynamically from
//! `sparksmith-project.json`'s `boards` table (never hardcoded to `main`).
//! No legacy `project.json` compatibility exists: a tree with `project.json`
//! or any unknown file is refused by name.
use super::files::{ASSET_FOLDER, FileBytes, FileKind, FileSet, file_kind};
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
    Consumer, FollowedFace, MAX_CLEARANCE_CELLS, MAX_CLEARANCE_DIM, UnexportedUse,
};
use crate::model::board::BoardShape;
pub use crate::model::container::{
    AssemblyManifestEntry, BoardManifestEntry, ContainerState, MechanicalManifestEntry,
    PreservedEntry, ProjectKind,
};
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
    Stackup, SymbolOccurrence, Track, Unsaved, Via, ViaTenting, Wire, WireEnd,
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
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[cfg(test)]
mod tests;

/// Path of the project manifest at the root of every project tree.
pub const MANIFEST_PATH: &str = "sparksmith-project.json";

/// Default board identifier used by single-board [`encode_tree`].
pub const DEFAULT_BOARD_ID: &str = "main";

/// Default board directory prefix used by single-board [`encode_tree`].
pub const DEFAULT_BOARD_PREFIX: &str = "boards/main";

/// Active board slug decoded into `file` (defaults to [`DEFAULT_BOARD_ID`] for
/// brand-new or default single-board projects).
pub fn active_board_id(file: &EditorFile) -> &str {
    file.project
        .container_state()
        .map_or(DEFAULT_BOARD_ID, |c| c.active_board_id.as_str())
}

/// Active board directory prefix (`boards/<slug>`) decoded into `file`
/// (defaults to [`DEFAULT_BOARD_PREFIX`]).
pub fn active_board_prefix(file: &EditorFile) -> &str {
    file.project
        .container_state()
        .map_or(DEFAULT_BOARD_PREFIX, |c| c.active_board_path.as_str())
}

/// Features required by newer files that this build understands.
pub const SUPPORTED_REQUIRED_FEATURES: &[&str] = &[];

/// Binary header magic + version (`1`) for content-addressed [`ClearanceGrid`] blobs.
const CLEARANCE_BLOB_MAGIC: &[u8; 8] = b"SSCG\x01\x00\x00\x00";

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

/// Validate a canonical board identifier (matching `sparksmith_hub_contract::ids::BoardSlug::parse`):
/// 1–64 lower-case ASCII letters and digits in non-empty words separated by single `-`.
/// Rejects underscores (`sensor_aux`), doubled hyphens (`a--b`), and leading/trailing hyphens (`a-`).
/// Accepts lowercase hyphenated UUIDs (`8-4-4-4-12`, 36 chars) and canonical slugs.
pub fn validate_board_slug(slug: &str) -> Result<()> {
    let valid = !slug.is_empty()
        && slug.len() <= 64
        && slug.split('-').all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        });
    if !valid {
        return Err(Error::Invalid(format!(
            "invalid board id '{slug}': must be 1–64 lower-case ASCII letters and digits joined by single '-'"
        )));
    }
    Ok(())
}

/// Validate a manifest board path (`boards/<slug>`) and return `<slug>`.
pub fn validate_board_path(path: &str) -> Result<&str> {
    let Some(slug) = path.strip_prefix("boards/") else {
        return Err(Error::Invalid(format!(
            "invalid board path '{path}': must start with 'boards/'"
        )));
    };
    if slug.contains('/') {
        return Err(Error::Invalid(format!(
            "invalid board path '{path}': must be a single 'boards/<slug>' directory"
        )));
    }
    validate_board_slug(slug)?;
    Ok(slug)
}

/// Validate `file` and encode the complete project tree into a deterministic
/// [`FileSet`].
///
/// When `file` carries preserved container state from an opened multi-board or
/// non-default-board container, the active board is written back to its exact
/// `boards/<active_slug>/` directory, the full `ProjectManifest` (including all
/// `boards` in original order, `assemblies`, `mechanical`, `extensions`,
/// `min_reader_version`, and `required_features`) is preserved, and all
/// untouched sibling board subtrees, assemblies, mechanical files, and
/// sibling-referenced assets are emitted byte-for-byte.
///
/// For default single-board (`boards: [main]`) projects, the returned `FileSet`
/// is byte-identical across platforms and across repeated encode/decode cycles
/// (`encode_tree(&decode_tree(&encode_tree(&f))) == encode_tree(&f)`).
pub fn encode_tree(file: &EditorFile) -> Result<FileSet> {
    file.validate()?;
    encode_tree_unvalidated(file)
}

/// Validate `file` and encode the project tree under `boards/<board_id>/`.
///
/// When `file` carries preserved container state whose `active_board_id`
/// matches `board_id`, the full preserved container is emitted; otherwise
/// `file` is encoded as a standalone single-board tree under `boards/<board_id>/`.
pub fn encode_tree_with_board_id(file: &EditorFile, board_id: &str) -> Result<FileSet> {
    validate_board_slug(board_id)?;
    file.validate()?;
    encode_tree_unvalidated_with_board_id(file, board_id)
}

pub(super) fn encode_tree_unvalidated(file: &EditorFile) -> Result<FileSet> {
    if let Some(container) = file.project.container_state() {
        encode_tree_inner(
            file,
            &container.active_board_id,
            &container.active_board_path,
            Some(container),
        )
    } else {
        encode_tree_inner(file, DEFAULT_BOARD_ID, DEFAULT_BOARD_PREFIX, None)
    }
}

pub(super) fn encode_tree_unvalidated_with_board_id(
    file: &EditorFile,
    board_id: &str,
) -> Result<FileSet> {
    validate_board_slug(board_id)?;
    if let Some(container) = file.project.container_state()
        && container.active_board_id == board_id
    {
        return encode_tree_inner(
            file,
            &container.active_board_id,
            &container.active_board_path,
            Some(container),
        );
    }
    let board_prefix = format!("boards/{board_id}");
    encode_tree_inner(file, board_id, &board_prefix, None)
}

/// Complete in-memory multi-board `.sparksmith` container holding all live
/// boards, shared library/drafts, manifest metadata, assemblies, mechanical
/// entries, unknown extensions, and preserved non-board files.
///
/// Single-board `[main]` containers encode byte-for-byte identically to
/// [`encode_tree`].
#[derive(Clone, Debug, PartialEq)]
pub struct MultiBoardFile {
    pub version: u32,
    pub kind: ProjectKind,
    pub name: String,
    pub project_id: Option<String>,
    pub min_reader_version: u32,
    pub required_features: Vec<String>,
    pub material_table: u16,
    pub next_definition_id: Id,
    pub library: Library,
    pub drafts: Drafts,
    /// Ordered manifest board table (`sparksmith-project.json`'s `boards`).
    pub board_entries: Vec<BoardManifestEntry>,
    /// Decoded live [`EditorFile`] per board slug (`boards/<slug>/`).
    pub boards: BTreeMap<String, EditorFile>,
    pub assemblies: Vec<AssemblyManifestEntry>,
    pub mechanical: Vec<MechanicalManifestEntry>,
    pub extensions: BTreeMap<String, Value>,
    /// Preserved non-board container entries (`assemblies/*.json`,
    /// `mechanical/*`, etc.) emitted verbatim on save.
    pub extra_entries: BTreeMap<String, PreservedEntry>,
}

impl MultiBoardFile {
    /// Wrap a single [`EditorFile`] as a [`MultiBoardFile`].
    ///
    /// If `file` carries preserved sibling boards in [`ContainerState`], every
    /// sibling board is decoded so all boards become live entries in [`Self::boards`].
    pub fn from_editor_file(file: EditorFile) -> Result<Self> {
        if let Some(container) = file.project.container_state()
            && container.is_multi_board()
        {
            let tree = encode_tree_unvalidated(&file)?;
            return decode_multi_board_tree(&tree, LoadMode::Full);
        }
        let version = file.version;
        let name = file.project.name.clone();
        let project_id = file.project.production.project_id.clone();
        let material_table = file.project.material_table;
        let next_definition_id = file.project.next_definition_id;
        let library = file.project.library.clone();
        let drafts = file.drafts.clone();

        let (
            kind,
            min_reader_version,
            required_features,
            board_entries,
            assemblies,
            mechanical,
            extensions,
            extra_entries,
            active_id,
        ) = if let Some(container) = file.project.container_state() {
            let entries = if container.boards.is_empty() {
                vec![BoardManifestEntry {
                    id: container.active_board_id.clone(),
                    name: name.clone(),
                    path: container.active_board_path.clone(),
                }]
            } else {
                container.boards.clone()
            };
            let extra = container
                .preserved_entries
                .iter()
                .filter(|(p, _)| !p.starts_with("boards/") && !p.starts_with(ASSET_FOLDER))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            (
                container.kind,
                container.min_reader_version,
                container.required_features.clone(),
                entries,
                container.assemblies.clone(),
                container.mechanical.clone(),
                container.extensions.clone(),
                extra,
                container.active_board_id.clone(),
            )
        } else {
            (
                ProjectKind::Project,
                FILE_VERSION,
                Vec::new(),
                vec![BoardManifestEntry {
                    id: DEFAULT_BOARD_ID.to_owned(),
                    name: name.clone(),
                    path: DEFAULT_BOARD_PREFIX.to_owned(),
                }],
                Vec::new(),
                Vec::new(),
                BTreeMap::new(),
                BTreeMap::new(),
                DEFAULT_BOARD_ID.to_owned(),
            )
        };

        let mut boards = BTreeMap::new();
        boards.insert(active_id, file);
        Ok(Self {
            version,
            kind,
            name,
            project_id,
            min_reader_version,
            required_features,
            material_table,
            next_definition_id,
            library,
            drafts,
            board_entries,
            boards,
            assemblies,
            mechanical,
            extensions,
            extra_entries,
        })
    }

    /// Primary board slug (`board_entries[0].id`, falling back to [`DEFAULT_BOARD_ID`]).
    pub fn primary_board_id(&self) -> &str {
        self.board_entries
            .first()
            .map_or(DEFAULT_BOARD_ID, |b| b.id.as_str())
    }

    /// Board slugs in manifest order.
    pub fn board_ids(&self) -> Vec<&str> {
        self.board_entries.iter().map(|b| b.id.as_str()).collect()
    }

    /// Look up one board's [`EditorFile`] by slug.
    pub fn board(&self, board_id: &str) -> Option<&EditorFile> {
        self.boards.get(board_id)
    }

    /// Look up one board's [`EditorFile`] mutably by slug.
    pub fn board_mut(&mut self, board_id: &str) -> Option<&mut EditorFile> {
        self.boards.get_mut(board_id)
    }

    /// Strictly monotonic `next_definition_id` across the container, all live
    /// boards, shared library revisions, and shared drafts.
    pub fn effective_next_definition_id(&self) -> Id {
        let mut next = self.next_definition_id.max(first_definition_id());
        for board in self.boards.values() {
            next = next.max(board.project.next_definition_id);
        }
        next =
            next.max(max_definition_id_in_library(&self.library, &self.drafts).saturating_add(1));
        next
    }

    /// Whether this container represents the default single-board `[main]` layout.
    pub fn is_default_single_board(&self) -> bool {
        self.kind == ProjectKind::Project
            && self.min_reader_version == FILE_VERSION
            && self.required_features.is_empty()
            && self.assemblies.is_empty()
            && self.mechanical.is_empty()
            && self.extensions.is_empty()
            && self.extra_entries.is_empty()
            && matches!(
                self.board_entries.as_slice(),
                [only]
                    if only.id == DEFAULT_BOARD_ID
                        && only.path == DEFAULT_BOARD_PREFIX
                        && only.name == self.name
            )
    }

    /// Validate manifest invariants and every live board against the shared
    /// library and drafts.
    pub fn validate(&self) -> Result<()> {
        super::check_version(u64::from(self.version))?;
        check_manifest_requirements(self.min_reader_version, &self.required_features)?;
        if self.board_entries.is_empty() {
            return Err(Error::Invalid(format!(
                "{MANIFEST_PATH}: project must contain at least one board"
            )));
        }
        validate_manifest_boards(&self.board_entries)?;
        if self.boards.len() != self.board_entries.len() {
            return Err(Error::Invalid(format!(
                "{MANIFEST_PATH}: board table ({}) does not match live boards ({})",
                self.board_entries.len(),
                self.boards.len()
            )));
        }
        let monotonic_def = self.effective_next_definition_id();
        for entry in &self.board_entries {
            let Some(board_file) = self.boards.get(&entry.id) else {
                return Err(Error::Invalid(format!(
                    "{MANIFEST_PATH}: board '{}' is listed in manifest but missing from container",
                    entry.id
                )));
            };
            super::check_version(u64::from(board_file.version))?;
            let mut synced = board_file.project.clone();
            synced.library = self.library.clone();
            synced.next_definition_id = synced.next_definition_id.max(monotonic_def);
            validate::document(&synced, &self.drafts)?;
        }
        Ok(())
    }

    /// Extract one board as a standalone single-board [`EditorFile`] (preserving
    /// all sibling boards and container entries in its [`ContainerState`] if
    /// this container is multi-board or non-default).
    pub fn extract_board(&self, board_id: &str) -> Result<EditorFile> {
        let tree = encode_multi_board_tree(self)?;
        decode_board_from_tree(&tree, Some(board_id), LoadMode::Full)
    }
}

fn max_definition_id_in_library(library: &Library, drafts: &Drafts) -> Id {
    let mut max_id: Id = 0;
    macro_rules! scan {
        ($list:expr) => {
            for item in $list.iter() {
                max_id = max_id.max(item.id.0);
            }
        };
    }
    scan!(library.components);
    scan!(library.symbols);
    scan!(library.packages);
    scan!(library.footprints);
    scan!(library.bindings);
    scan!(library.quantity_kinds);
    scan!(library.fields);
    scan!(library.parts);
    scan!(library.models);
    scan!(library.package_rows);
    for draft in &drafts.items {
        max_id = max_id.max(draft.id.0);
    }
    max_id
}

/// Validate `multi` and atomically encode ALL boards, shared `library/`,
/// `drafts/`, `assemblies/*.json`, `mechanical/*`, unioned `assets/sha256/*`,
/// unknown `extensions`, and monotonic `next_definition_id` into a
/// deterministic [`FileSet`].
///
/// For default single-board `[main]` projects, the encoded [`FileSet`] is 100%
/// byte-for-byte identical to [`encode_tree`].
pub fn encode_multi_board_tree(multi: &MultiBoardFile) -> Result<FileSet> {
    multi.validate()?;
    encode_multi_board_tree_unvalidated(multi)
}

pub(super) fn encode_multi_board_tree_unvalidated(multi: &MultiBoardFile) -> Result<FileSet> {
    if multi.board_entries.is_empty() {
        return Err(Error::Invalid(format!(
            "{MANIFEST_PATH}: project must contain at least one board"
        )));
    }
    validate_manifest_boards(&multi.board_entries)?;

    let mut files = FileSet::new();
    let version = multi.version;
    let next_definition_id = multi.effective_next_definition_id();

    // 1. Root manifest (single source of truth for board table, order, and metadata).
    let manifest = ProjectManifest {
        kind: multi.kind,
        name: multi.name.clone(),
        project_id: multi.project_id.clone(),
        min_reader_version: multi.min_reader_version,
        required_features: multi.required_features.clone(),
        material_table: multi.material_table,
        next_definition_id,
        boards: multi.board_entries.clone(),
        assemblies: multi.assemblies.clone(),
        mechanical: multi.mechanical.clone(),
        extensions: multi.extensions.clone(),
    };
    put_doc(
        &mut files,
        "",
        &records::PROJECT_MANIFEST,
        version,
        &manifest,
    )?;

    // 2. Encode every live board subtree in manifest order (unions clearance-grid assets).
    for entry in &multi.board_entries {
        let Some(board_file) = multi.boards.get(&entry.id) else {
            return Err(Error::Invalid(format!(
                "{MANIFEST_PATH}: board '{}' is listed in manifest but missing from container",
                entry.id
            )));
        };
        let mut board_project = board_file.project.clone();
        board_project.library = Library::default();
        let _ = encode_board_subtree(&mut files, &entry.path, version, board_project)?;
    }

    // 3. Shared library snapshot + packed assets (sorted via canonical `order::sort`).
    let mut lib_holder = Project {
        library: multi.library.clone(),
        ..Project::new(&crate::NewBoard::without_board())
    };
    order::sort(&mut lib_holder);
    encode_library(&mut files, version, lib_holder.library)?;

    // 4. Shared drafts.
    encode_drafts(&mut files, version, &multi.drafts)?;

    // 5. Preserved non-board entries (`assemblies/*.json`, `mechanical/*`, etc.).
    for (path, entry) in &multi.extra_entries {
        if path == MANIFEST_PATH
            || path.starts_with("boards/")
            || path.starts_with("library/")
            || path.starts_with("drafts/")
            || path.starts_with("cache/")
            || path.starts_with(ASSET_FOLDER)
        {
            continue;
        }
        if files.get(path).is_none() {
            files.insert(path, file_bytes_from_preserved(entry))?;
        }
    }

    Ok(files)
}

/// Decode EVERY board, shared library/drafts, manifest metadata, assemblies,
/// mechanical entries, and extensions from a project [`FileSet`].
pub fn decode_multi_board_tree(files: &FileSet, mode: LoadMode) -> Result<MultiBoardFile> {
    if files.get(super::CONTAINER_DOCUMENT).is_some() {
        return Err(Error::Invalid(format!(
            "legacy {} format is not supported; Sparksmith uses the version {FILE_VERSION} project tree ({MANIFEST_PATH})",
            super::CONTAINER_DOCUMENT
        )));
    }
    let mut remaining: BTreeSet<&str> = files.iter().map(|(path, _)| path).collect();

    let manifest_bytes = take_required(files, &mut remaining, MANIFEST_PATH)?;
    check_manifest_version(manifest_bytes)?;
    let manifest: ProjectManifest = layout::read_document(
        MANIFEST_PATH,
        manifest_bytes,
        &records::PROJECT_MANIFEST,
        FILE_VERSION,
    )?;
    check_manifest_requirements(manifest.min_reader_version, &manifest.required_features)?;
    validate_manifest_boards(&manifest.boards)?;

    let board_entries = manifest.boards.clone();

    // Decode every board subtree first so `used_assets` holds the union of all
    // board clearance-grid assets before `decode_library` validates assets.
    let mut used_assets: BTreeSet<ContentHash> = BTreeSet::new();
    let mut raw_boards: Vec<(BoardManifestEntry, DecodedBoardSubtree)> =
        Vec::with_capacity(board_entries.len());
    for entry in &board_entries {
        let decoded =
            decode_board_subtree(files, &mut remaining, &mut used_assets, &entry.path, mode)?;
        raw_boards.push((entry.clone(), decoded));
    }

    // Shared library & drafts.
    let empty_siblings = BTreeSet::new();
    let library = decode_library(
        files,
        &mut remaining,
        &mut used_assets,
        &empty_siblings,
        FILE_VERSION,
        mode,
    )?;
    let drafts = decode_drafts(files, &mut remaining, FILE_VERSION)?;

    // Capture preserved non-board entries (`assemblies/*.json`, `mechanical/*`).
    let mut extra_entries: BTreeMap<String, PreservedEntry> = BTreeMap::new();
    for &path in &remaining {
        if is_non_board_passthrough(path)
            && !path.starts_with("cache/")
            && let Some(bytes) = files.get(path)
        {
            extra_entries.insert(path.to_owned(), preserved_from_file_bytes(bytes));
        }
    }
    remaining.retain(|path| !is_non_board_passthrough(path));

    if let Some(extra) = remaining.iter().next() {
        return Err(Error::Invalid(format!(
            "container.entry: '{extra}' is not part of the project format"
        )));
    }

    let mut boards = BTreeMap::new();
    for (entry, decoded) in raw_boards {
        let (mut project, occurrence_parts) = decoded.into_project(
            manifest.name.clone(),
            manifest.project_id.clone(),
            manifest.material_table,
            manifest.next_definition_id,
            library.clone(),
            None,
        );
        super::unpack_occurrence_parts(&mut project, occurrence_parts)?;
        if mode == LoadMode::Full {
            validate::adopt_single_use_sheets(&mut project)?;
        }
        order::sort(&mut project);
        let file = EditorFile {
            version: FILE_VERSION,
            project,
            drafts: drafts.clone(),
        };
        if mode == LoadMode::Full {
            file.validate()?;
        }
        boards.insert(entry.id, file);
    }

    let mut lib_holder = Project {
        library,
        ..Project::new(&crate::NewBoard::without_board())
    };
    order::sort(&mut lib_holder);

    Ok(MultiBoardFile {
        version: FILE_VERSION,
        kind: manifest.kind,
        name: manifest.name,
        project_id: manifest.project_id,
        min_reader_version: manifest.min_reader_version,
        required_features: manifest.required_features,
        material_table: manifest.material_table,
        next_definition_id: manifest.next_definition_id,
        library: lib_holder.library,
        drafts,
        board_entries,
        boards,
        assemblies: manifest.assemblies,
        mechanical: manifest.mechanical,
        extensions: manifest.extensions,
        extra_entries,
    })
}

fn is_non_board_passthrough(path: &str) -> bool {
    path.starts_with("cache/")
        || (path.starts_with("assemblies/") && path.ends_with(".json"))
        || matches!(file_kind(path), Ok(FileKind::Mechanical))
}

struct EncodedBoardHeader {
    name: String,
    project_id: Option<String>,
    material_table: u16,
    next_definition_id: Id,
    library: Library,
}

/// Shared single-board subtree encoder used by BOTH [`encode_tree_inner`] and
/// [`encode_multi_board_tree_unvalidated`] so single-board and multi-board
/// writes never diverge.
fn encode_board_subtree(
    files: &mut FileSet,
    board_prefix: &str,
    version: u32,
    mut project: Project,
) -> Result<EncodedBoardHeader> {
    order::sort(&mut project);
    let occurrence_parts = super::extract_occurrence_parts(&mut project);

    // Destructure every field of Project so adding a new field is a compile
    // error until it is wired into the tree format.
    let Project {
        name,
        next_id,
        next_definition_id,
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
        container: _,
    } = project;

    let Production {
        project_id,
        board_id: prod_board_id,
        waivers,
        panel,
    } = production;

    // 1b. Per-board title block
    put_doc(
        files,
        board_prefix,
        &records::PROPERTIES,
        version,
        &properties,
    )?;

    // 2. Circuit
    put_col(
        files,
        board_prefix,
        &records::INSTANCES,
        version,
        &instances[..],
    )?;
    if !occurrence_parts.is_empty() {
        put_col(
            files,
            board_prefix,
            &records::OCCURRENCE_PARTS,
            version,
            &occurrence_parts,
        )?;
    }
    put_col(files, board_prefix, &records::NETS, version, &nets[..])?;

    // 3. Schematic
    let Sheets {
        list: sheet_list,
        next: next_sheet,
        definitions: sheet_definitions,
        uses: sheet_uses,
        locals: sheet_locals,
    } = sheets;
    let sheets_doc = SheetsDocument {
        sheets: sheet_list.clone(),
        definitions: sheet_definitions,
    };
    put_doc(files, board_prefix, &records::SHEETS, version, &sheets_doc)?;
    encode_sheets(
        files,
        board_prefix,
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
        put_col(
            files,
            board_prefix,
            &records::SHEET_USES,
            version,
            &sheet_uses[..],
        )?;
    }
    if !sheet_locals.is_empty() {
        put_col(
            files,
            board_prefix,
            &records::SHEET_LOCALS,
            version,
            &sheet_locals[..],
        )?;
    }
    if !harnesses.is_empty() {
        put_col(
            files,
            board_prefix,
            &records::HARNESSES,
            version,
            &harnesses[..],
        )?;
    }

    // 4. Board
    let board_doc = BoardDocument {
        board_id: prod_board_id,
        size: board_size,
        shape: board_shape,
        stackup,
        fabrication,
        next: BoardIdCounters {
            id: next_id,
            net: next_net,
            sheet: next_sheet,
            assembly_link: next_assembly_link,
        },
    };
    put_doc(files, board_prefix, &records::BOARD, version, &board_doc)?;
    put_col(
        files,
        board_prefix,
        &records::PLACEMENTS,
        version,
        &placements[..],
    )?;
    put_col(files, board_prefix, &records::TRACKS, version, &tracks[..])?;
    put_col(files, board_prefix, &records::VIAS, version, &vias[..])?;
    put_col(files, board_prefix, &records::FILLS, version, &fills[..])?;
    put_col(
        files,
        board_prefix,
        &records::KEEPOUTS,
        version,
        &keepouts[..],
    )?;
    put_col(files, board_prefix, &records::BLOCKS, version, &blocks[..])?;
    if !board_texts.is_empty() {
        put_col(
            files,
            board_prefix,
            &records::BOARD_TEXTS,
            version,
            &board_texts[..],
        )?;
    }
    if !part_dimensions.is_empty() {
        let dims_doc = DimensionsDocument {
            dimensions: (*part_dimensions).clone(),
        };
        put_doc(
            files,
            board_prefix,
            &records::DIMENSIONS,
            version,
            &dims_doc,
        )?;
    }
    if !model_traces.is_empty() {
        put_col(
            files,
            board_prefix,
            &records::MODEL_TRACES,
            version,
            &model_traces[..],
        )?;
    }
    if !floorplan.is_empty() {
        put_doc(
            files,
            board_prefix,
            &records::FLOORPLAN,
            version,
            &*floorplan,
        )?;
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
        put_doc(
            files,
            board_prefix,
            &records::INTERFACE_META,
            version,
            &meta,
        )?;
        if !interface.datums.is_empty() {
            put_col(
                files,
                board_prefix,
                &records::INTERFACE_DATUMS,
                version,
                &interface.datums,
            )?;
        }
    }
    if !assembly_links.is_empty() {
        let mut stored = Vec::with_capacity(assembly_links.len());
        for link in assembly_links.iter().cloned() {
            stored.push(StoredAssemblyLink::from_link(link, files)?);
        }
        put_col(
            files,
            board_prefix,
            &records::ASSEMBLY_LINKS,
            version,
            &stored,
        )?;
    }
    if let Some(panel) = panel {
        put_doc(files, board_prefix, &records::PANEL, version, &panel)?;
    }
    if !variants.is_default() {
        put_doc(files, board_prefix, &records::VARIANTS, version, &variants)?;
    }
    if !net_disagreements.is_empty() || !refused_import_tracks.is_empty() {
        let review = ImportReviewDocument {
            net_disagreements,
            refused_import_tracks,
        };
        put_doc(
            files,
            board_prefix,
            &records::IMPORT_REVIEW,
            version,
            &review,
        )?;
    }

    // 5. Rules & waivers
    encode_rules(files, board_prefix, version, rules)?;
    if !waivers.is_empty() {
        put_col(files, board_prefix, &records::WAIVERS, version, &waivers)?;
    }

    Ok(EncodedBoardHeader {
        name,
        project_id,
        material_table,
        next_definition_id,
        library,
    })
}

fn encode_tree_inner(
    file: &EditorFile,
    board_id: &str,
    board_prefix: &str,
    preserved: Option<&ContainerState>,
) -> Result<FileSet> {
    validate_board_slug(board_id)?;
    let _ = validate_board_path(board_prefix)?;
    let board_prefix = board_prefix.to_owned();

    let mut files = FileSet::new();
    let version = file.version;

    let EncodedBoardHeader {
        name,
        project_id,
        material_table,
        next_definition_id,
        library,
    } = encode_board_subtree(&mut files, &board_prefix, version, file.project.clone())?;

    // 1. Root manifest
    let manifest = match preserved {
        Some(container) => ProjectManifest {
            kind: container.kind,
            name,
            project_id,
            min_reader_version: container.min_reader_version,
            required_features: container.required_features.clone(),
            material_table,
            next_definition_id,
            boards: container.boards.clone(),
            assemblies: container.assemblies.clone(),
            mechanical: container.mechanical.clone(),
            extensions: container.extensions.clone(),
        },
        None => ProjectManifest {
            kind: ProjectKind::Project,
            name: name.clone(),
            project_id,
            min_reader_version: FILE_VERSION,
            required_features: Vec::new(),
            material_table,
            next_definition_id,
            boards: vec![BoardManifestEntry {
                id: board_id.to_owned(),
                name,
                path: board_prefix.clone(),
            }],
            assemblies: Vec::new(),
            mechanical: Vec::new(),
            extensions: BTreeMap::new(),
        },
    };
    put_doc(
        &mut files,
        &board_prefix,
        &records::PROJECT_MANIFEST,
        version,
        &manifest,
    )?;

    // 6. Library snapshot + assets
    encode_library(&mut files, version, library)?;

    // 7. Drafts
    encode_drafts(&mut files, version, &file.drafts)?;

    // 8. Preserved sibling boards, assemblies, mechanical files, and sibling assets
    if let Some(container) = preserved {
        let active_dir = format!("{board_prefix}/");
        for (path, entry) in &container.preserved_entries {
            if path == MANIFEST_PATH
                || path.starts_with(&active_dir)
                || path.starts_with("library/")
                || path.starts_with("drafts/")
                || path.starts_with("cache/")
            {
                continue;
            }
            if files.get(path).is_none() {
                files.insert(path, file_bytes_from_preserved(entry))?;
            }
        }
    }

    Ok(files)
}

/// Decode the primary board of a project [`FileSet`] into an [`EditorFile`].
///
/// Picks `manifest.boards[0]` (defaulting to `boards/main` only when `boards`
/// is empty). Every file in `files` must be a known, valid part of the format
/// at [`FILE_VERSION`] (sibling `boards/<other>/**`, `assemblies/*.json`,
/// `mechanical/*`, and `cache/*` are preserved cleanly).
pub fn decode_tree(files: &FileSet, mode: LoadMode) -> Result<EditorFile> {
    decode_board_from_tree(files, None, mode)
}

/// Decode a specific board from a project [`FileSet`] into an [`EditorFile`].
///
/// When `board_id` is `Some(id)`, looks up `id` in `manifest.boards` and
/// resolves its `boards/<slug>` prefix dynamically. When `board_id` is `None`,
/// selects `manifest.boards[0]` (or `"boards/main"` if `boards` is empty).
pub fn decode_board_from_tree(
    files: &FileSet,
    board_id: Option<&str>,
    mode: LoadMode,
) -> Result<EditorFile> {
    if files.get(super::CONTAINER_DOCUMENT).is_some() {
        return Err(Error::Invalid(format!(
            "legacy {} format is not supported; Sparksmith uses the version {FILE_VERSION} project tree ({MANIFEST_PATH})",
            super::CONTAINER_DOCUMENT
        )));
    }
    let mut remaining: BTreeSet<&str> = files.iter().map(|(path, _)| path).collect();

    // Check top-level manifest version and reader requirements first so an
    // unsupported version or required feature always returns Error::Unsupported.
    let manifest_bytes = take_required(files, &mut remaining, MANIFEST_PATH)?;
    check_manifest_version(manifest_bytes)?;
    let manifest: ProjectManifest = layout::read_document(
        MANIFEST_PATH,
        manifest_bytes,
        &records::PROJECT_MANIFEST,
        FILE_VERSION,
    )?;
    check_manifest_requirements(manifest.min_reader_version, &manifest.required_features)?;
    validate_manifest_boards(&manifest.boards)?;

    let (active_board_id, board_prefix) = resolve_board_entry(&manifest.boards, board_id)?;

    let mut used_assets: BTreeSet<ContentHash> = BTreeSet::new();
    let decoded =
        decode_board_subtree(files, &mut remaining, &mut used_assets, &board_prefix, mode)?;

    // Collect any clearance grid assets referenced by declared sibling boards so we
    // never reject valid sibling-board assets in multi-board containers.
    let sibling_assets = collect_sibling_board_assets(files, &board_prefix, &manifest.boards);

    // Library & assets
    let library = decode_library(
        files,
        &mut remaining,
        &mut used_assets,
        &sibling_assets,
        FILE_VERSION,
        mode,
    )?;

    // Drafts
    let drafts = decode_drafts(files, &mut remaining, FILE_VERSION)?;

    // Capture untouched declared sibling boards, assemblies, mechanical files, and
    // sibling-referenced assets before dropping them from `remaining`.
    let mut preserved_entries: BTreeMap<String, PreservedEntry> = BTreeMap::new();
    for hash in &sibling_assets {
        let asset_path = format!("{ASSET_FOLDER}{hash}");
        match files.get(&asset_path) {
            Some(bytes) => {
                preserved_entries.insert(asset_path, preserved_from_file_bytes(bytes));
            }
            None if mode == LoadMode::Full => {
                return Err(Error::Invalid(format!(
                    "container.asset_missing: asset {hash} is missing from the container (expected entry {asset_path})"
                )));
            }
            None => {}
        }
    }
    for &path in &remaining {
        if is_listed_passthrough_path(path, &board_prefix, &manifest.boards)
            && !path.starts_with("cache/")
            && let Some(bytes) = files.get(path)
        {
            preserved_entries.insert(path.to_owned(), preserved_from_file_bytes(bytes));
        }
    }

    // Allow unified project-tree optional sections (multi-board assemblies,
    // linked mechanical designs, declared sibling boards, and disposable cache files).
    remaining.retain(|path| !is_listed_passthrough_path(path, &board_prefix, &manifest.boards));

    // Refuse any remaining unknown file by name.
    if let Some(extra) = remaining.iter().next() {
        return Err(Error::Invalid(format!(
            "container.entry: '{extra}' is not part of the project format"
        )));
    }

    let is_default_single_board = manifest.kind == ProjectKind::Project
        && manifest.min_reader_version == FILE_VERSION
        && manifest.required_features.is_empty()
        && manifest.assemblies.is_empty()
        && manifest.mechanical.is_empty()
        && manifest.extensions.is_empty()
        && preserved_entries.is_empty()
        && active_board_id == DEFAULT_BOARD_ID
        && board_prefix == DEFAULT_BOARD_PREFIX
        && matches!(
            manifest.boards.as_slice(),
            [only]
                if only.id == DEFAULT_BOARD_ID
                    && only.path == DEFAULT_BOARD_PREFIX
                    && only.name == manifest.name
        );
    let container = if is_default_single_board {
        None
    } else {
        Some(Arc::new(ContainerState {
            active_board_id,
            active_board_path: board_prefix,
            kind: manifest.kind,
            min_reader_version: manifest.min_reader_version,
            required_features: manifest.required_features,
            boards: manifest.boards,
            assemblies: manifest.assemblies,
            mechanical: manifest.mechanical,
            extensions: manifest.extensions,
            preserved_entries,
        }))
    };

    let (mut project, occurrence_parts) = decoded.into_project(
        manifest.name,
        manifest.project_id,
        manifest.material_table,
        manifest.next_definition_id,
        library,
        container,
    );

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

struct DecodedBoardSubtree {
    properties: ProjectProperties,
    instances: Vec<ComponentInstance>,
    occurrence_parts: Vec<PhysicalPart>,
    nets: Vec<Net>,
    sheets_doc: SheetsDocument,
    sheet_items: SheetItems,
    sheet_uses: Vec<SheetUse>,
    sheet_locals: Vec<ComponentInstance>,
    harnesses: Vec<HarnessDefinition>,
    board_doc: BoardDocument,
    placements: Vec<Placement>,
    tracks: Vec<Track>,
    vias: Vec<Via>,
    fills: Vec<Fill>,
    keepouts: Vec<Keepout>,
    blocks: Vec<Block>,
    board_texts: Vec<BoardText>,
    part_dimensions: Vec<PartDimension>,
    model_traces: Vec<ModelTrace>,
    floorplan: Floorplan,
    interface: InterfaceTable,
    assembly_links: Vec<AssemblyLink>,
    panel: Option<PanelSpec>,
    variants: AssemblyVariants,
    import_review: ImportReviewDocument,
    rules: ProjectRules,
    waivers: Vec<Waiver>,
}

impl DecodedBoardSubtree {
    fn into_project(
        self,
        name: String,
        project_id: Option<String>,
        material_table: u16,
        next_definition_id: Id,
        library: Library,
        container: Option<Arc<ContainerState>>,
    ) -> (Project, Vec<PhysicalPart>) {
        let project = Project {
            name,
            next_id: self.board_doc.next.id,
            next_definition_id,
            library,
            instances: Shared::new(self.instances),
            occurrences: Shared::new(self.sheet_items.occurrences),
            wires: Shared::new(self.sheet_items.wires),
            junctions: Shared::new(self.sheet_items.junctions),
            next_net: self.board_doc.next.net,
            nets: Shared::new(self.nets),
            placements: Shared::new(self.placements),
            tracks: Shared::new(self.tracks),
            vias: Shared::new(self.vias),
            board_size: self.board_doc.size,
            stackup: self.board_doc.stackup,
            fabrication: self.board_doc.fabrication,
            material_table,
            rules: self.rules,
            board_shape: self.board_doc.shape,
            part_dimensions: Shared::new(self.part_dimensions),
            model_traces: Shared::new(self.model_traces),
            fills: Shared::new(self.fills),
            keepouts: Shared::new(self.keepouts),
            board_texts: Shared::new(self.board_texts),
            blocks: Shared::new(self.blocks),
            sheets: Sheets {
                list: self.sheets_doc.sheets,
                next: self.board_doc.next.sheet,
                definitions: self.sheets_doc.definitions,
                uses: Shared::new(self.sheet_uses),
                locals: Shared::new(self.sheet_locals),
            },
            properties: self.properties,
            labels: Shared::new(self.sheet_items.labels),
            sheet_symbols: Shared::new(self.sheet_items.sheet_symbols),
            drawings: Shared::new(self.sheet_items.drawings),
            buses: Shared::new(self.sheet_items.buses),
            bus_entries: Shared::new(self.sheet_items.bus_entries),
            harnesses: Shared::new(self.harnesses),
            production: Production {
                project_id,
                board_id: self.board_doc.board_id,
                waivers: self.waivers,
                panel: self.panel,
            },
            interface: Shared::new(self.interface),
            assembly_links: Shared::new(self.assembly_links),
            next_assembly_link: self.board_doc.next.assembly_link,
            net_disagreements: self.import_review.net_disagreements,
            refused_import_tracks: self.import_review.refused_import_tracks,
            variants: self.variants,
            floorplan: Shared::new(self.floorplan),
            id_lease: Default::default(),
            container: Unsaved(container),
        };
        (project, self.occurrence_parts)
    }
}

/// Shared single-board subtree decoder used by BOTH [`decode_board_from_tree`]
/// and [`decode_multi_board_tree`].
fn decode_board_subtree(
    files: &FileSet,
    remaining: &mut BTreeSet<&str>,
    used_assets: &mut BTreeSet<ContentHash>,
    board_prefix: &str,
    mode: LoadMode,
) -> Result<DecodedBoardSubtree> {
    let properties: ProjectProperties = read_doc_required(
        files,
        remaining,
        board_prefix,
        &records::PROPERTIES,
        FILE_VERSION,
    )?;

    // Circuit
    let instances: Vec<ComponentInstance> = read_col_required(
        files,
        remaining,
        board_prefix,
        &records::INSTANCES,
        FILE_VERSION,
    )?;
    let occurrence_parts: Vec<PhysicalPart> = read_col_optional(
        files,
        remaining,
        board_prefix,
        &records::OCCURRENCE_PARTS,
        FILE_VERSION,
    )?;
    let nets: Vec<Net> =
        read_col_required(files, remaining, board_prefix, &records::NETS, FILE_VERSION)?;

    // Schematic
    let sheets_doc: SheetsDocument = read_doc_required(
        files,
        remaining,
        board_prefix,
        &records::SHEETS,
        FILE_VERSION,
    )?;
    let sheet_items = decode_sheets(
        files,
        remaining,
        board_prefix,
        &sheets_doc.sheets,
        FILE_VERSION,
    )?;
    let sheet_uses: Vec<SheetUse> = read_col_optional(
        files,
        remaining,
        board_prefix,
        &records::SHEET_USES,
        FILE_VERSION,
    )?;
    let sheet_locals: Vec<ComponentInstance> = read_col_optional(
        files,
        remaining,
        board_prefix,
        &records::SHEET_LOCALS,
        FILE_VERSION,
    )?;
    let harnesses: Vec<HarnessDefinition> = read_col_optional(
        files,
        remaining,
        board_prefix,
        &records::HARNESSES,
        FILE_VERSION,
    )?;

    // Board
    let board_doc: BoardDocument = read_doc_required(
        files,
        remaining,
        board_prefix,
        &records::BOARD,
        FILE_VERSION,
    )?;
    let placements: Vec<Placement> = read_col_required(
        files,
        remaining,
        board_prefix,
        &records::PLACEMENTS,
        FILE_VERSION,
    )?;
    let tracks: Vec<Track> = read_col_required(
        files,
        remaining,
        board_prefix,
        &records::TRACKS,
        FILE_VERSION,
    )?;
    let vias: Vec<Via> =
        read_col_required(files, remaining, board_prefix, &records::VIAS, FILE_VERSION)?;
    let fills: Vec<Fill> = read_col_required(
        files,
        remaining,
        board_prefix,
        &records::FILLS,
        FILE_VERSION,
    )?;
    let keepouts: Vec<Keepout> = read_col_required(
        files,
        remaining,
        board_prefix,
        &records::KEEPOUTS,
        FILE_VERSION,
    )?;
    let blocks: Vec<Block> = read_col_required(
        files,
        remaining,
        board_prefix,
        &records::BLOCKS,
        FILE_VERSION,
    )?;
    let board_texts: Vec<BoardText> = read_col_optional(
        files,
        remaining,
        board_prefix,
        &records::BOARD_TEXTS,
        FILE_VERSION,
    )?;
    let part_dimensions: Vec<PartDimension> = read_doc_optional::<DimensionsDocument>(
        files,
        remaining,
        board_prefix,
        &records::DIMENSIONS,
        FILE_VERSION,
    )?
    .map(|d| d.dimensions)
    .unwrap_or_default();
    let model_traces: Vec<ModelTrace> = read_col_optional(
        files,
        remaining,
        board_prefix,
        &records::MODEL_TRACES,
        FILE_VERSION,
    )?;
    let floorplan: Floorplan = read_doc_optional(
        files,
        remaining,
        board_prefix,
        &records::FLOORPLAN,
        FILE_VERSION,
    )?
    .unwrap_or_default();
    let interface = decode_interface(files, remaining, board_prefix, FILE_VERSION)?;

    let stored_links: Vec<StoredAssemblyLink> = read_col_optional(
        files,
        remaining,
        board_prefix,
        &records::ASSEMBLY_LINKS,
        FILE_VERSION,
    )?;
    let mut assembly_links = Vec::with_capacity(stored_links.len());
    for stored in stored_links {
        assembly_links.push(stored.into_link(files, remaining, used_assets, board_prefix, mode)?);
    }

    let panel: Option<PanelSpec> = read_doc_optional(
        files,
        remaining,
        board_prefix,
        &records::PANEL,
        FILE_VERSION,
    )?;
    let variants: AssemblyVariants = read_doc_optional(
        files,
        remaining,
        board_prefix,
        &records::VARIANTS,
        FILE_VERSION,
    )?
    .unwrap_or_default();
    let import_review: ImportReviewDocument = read_doc_optional(
        files,
        remaining,
        board_prefix,
        &records::IMPORT_REVIEW,
        FILE_VERSION,
    )?
    .unwrap_or_default();

    // Rules & waivers
    let rules = decode_rules(files, remaining, board_prefix, FILE_VERSION)?;
    let waivers: Vec<Waiver> = read_col_optional(
        files,
        remaining,
        board_prefix,
        &records::WAIVERS,
        FILE_VERSION,
    )?;

    Ok(DecodedBoardSubtree {
        properties,
        instances,
        occurrence_parts,
        nets,
        sheets_doc,
        sheet_items,
        sheet_uses,
        sheet_locals,
        harnesses,
        board_doc,
        placements,
        tracks,
        vias,
        fills,
        keepouts,
        blocks,
        board_texts,
        part_dimensions,
        model_traces,
        floorplan,
        interface,
        assembly_links,
        panel,
        variants,
        import_review,
        rules,
        waivers,
    })
}

/// Decode every sibling board stored in `project.container_state().preserved_entries`
/// so multi-board operations (such as `library.compact`) can union all sibling
/// roots and validate every sibling board against the shared library.
///
/// Returns `Ok(Vec::new())` for single-board projects. Fails closed if the
/// container marks multiple boards and any declared or preserved sibling board
/// is missing, incomplete, or fails to decode.
pub fn decode_preserved_sibling_boards(project: &Project) -> Result<Vec<(String, Project)>> {
    let Some(container) = project.container_state() else {
        return Ok(Vec::new());
    };
    if !container.is_multi_board() {
        return Ok(Vec::new());
    }
    if !container.boards.is_empty() {
        validate_manifest_boards(&container.boards)?;
    }

    let mut siblings: Vec<(String, String)> = Vec::new();
    for entry in &container.boards {
        if entry.id != container.active_board_id && entry.path != container.active_board_path {
            siblings.push((entry.id.clone(), entry.path.clone()));
        }
    }
    for slug in container.sibling_board_slugs() {
        if slug != container.active_board_id && !siblings.iter().any(|(id, _)| id == &slug) {
            validate_board_slug(&slug)?;
            siblings.push((slug.clone(), format!("boards/{slug}")));
        }
    }
    if siblings.is_empty() {
        return Err(Error::Invalid(
            "multi-board container lists no decodable sibling boards".into(),
        ));
    }

    let mut files = FileSet::new();
    for (path, entry) in &container.preserved_entries {
        files.insert(path, file_bytes_from_preserved(entry))?;
    }

    let mut remaining: BTreeSet<&str> = files.iter().map(|(path, _)| path).collect();
    let mut used_assets: BTreeSet<ContentHash> = BTreeSet::new();
    let mut out = Vec::with_capacity(siblings.len());

    for (sibling_id, sibling_path) in siblings {
        let _ = validate_board_path(&sibling_path)?;
        let decoded = decode_board_subtree(
            &files,
            &mut remaining,
            &mut used_assets,
            &sibling_path,
            LoadMode::Full,
        )
        .map_err(|e| {
            Error::Invalid(format!(
                "sibling board '{sibling_id}' ('{sibling_path}') could not be decoded: {e}"
            ))
        })?;
        let prefix_slash = format!("{sibling_path}/");
        if let Some(extra) = remaining.iter().find(|p| p.starts_with(&prefix_slash)) {
            return Err(Error::Invalid(format!(
                "sibling board '{sibling_id}' contains unknown file '{extra}'"
            )));
        }
        let (mut sibling_project, occurrence_parts) = decoded.into_project(
            project.name.clone(),
            project.production.project_id.clone(),
            project.material_table,
            project.next_definition_id,
            project.library.clone(),
            None,
        );
        super::unpack_occurrence_parts(&mut sibling_project, occurrence_parts)?;
        validate::adopt_single_use_sheets(&mut sibling_project)?;
        order::sort(&mut sibling_project);
        out.push((sibling_id, sibling_project));
    }

    Ok(out)
}

/// Every asset hash referenced anywhere in a project tree (packed library
/// assets + clearance-grid blobs across all boards). Used by `sparksmith-io`
/// summary-mode ZIP verification.
pub fn referenced_asset_hashes(files: &FileSet) -> Result<BTreeSet<ContentHash>> {
    let mut hashes = BTreeSet::new();
    if let Some(bytes) = files.get(records::LIBRARY_ASSETS.path) {
        let parsed: CollectionFile<AssetIndexRecord> = layout::read_collection(
            records::LIBRARY_ASSETS.path,
            bytes.as_slice(),
            &records::LIBRARY_ASSETS,
            FILE_VERSION,
        )?;
        for rec in parsed.records {
            hashes.insert(rec.hash);
        }
    }
    for (path, bytes) in files.iter() {
        if path.starts_with("boards/") && path.ends_with("/assembly-links.jsonl") {
            let parsed: CollectionFile<StoredAssemblyLink> = layout::read_collection(
                path,
                bytes.as_slice(),
                &records::ASSEMBLY_LINKS,
                FILE_VERSION,
            )?;
            for link in parsed.records {
                if let Some(env) = link.clearance {
                    hashes.insert(env.grid.cells_asset);
                }
            }
        }
    }
    Ok(hashes)
}

fn preserved_from_file_bytes(bytes: &FileBytes) -> PreservedEntry {
    match bytes {
        FileBytes::Text(b) => PreservedEntry::Text(Arc::clone(b)),
        FileBytes::Binary(b) => PreservedEntry::Binary(Arc::clone(b)),
        FileBytes::Asset(a) => PreservedEntry::Asset(a.clone()),
    }
}

fn file_bytes_from_preserved(entry: &PreservedEntry) -> FileBytes {
    match entry {
        PreservedEntry::Text(b) => FileBytes::Text(Arc::clone(b)),
        PreservedEntry::Binary(b) => FileBytes::Binary(Arc::clone(b)),
        PreservedEntry::Asset(a) => FileBytes::Asset(a.clone()),
    }
}

fn validate_manifest_boards(boards: &[BoardManifestEntry]) -> Result<()> {
    if boards.is_empty() {
        return Err(Error::Invalid(format!(
            "{MANIFEST_PATH}: project manifest must list at least one board"
        )));
    }
    let mut seen_ids = BTreeSet::new();
    let mut seen_paths = BTreeSet::new();
    for entry in boards {
        validate_board_slug(&entry.id)?;
        let path_slug = validate_board_path(&entry.path)?;
        if path_slug != entry.id {
            return Err(Error::Invalid(format!(
                "{MANIFEST_PATH}: board '{}' path '{}' does not match 'boards/{}'",
                entry.id, entry.path, entry.id
            )));
        }
        if !seen_ids.insert(entry.id.as_str()) {
            return Err(Error::Invalid(format!(
                "{MANIFEST_PATH}: duplicate board id '{}'",
                entry.id
            )));
        }
        if !seen_paths.insert(entry.path.as_str()) {
            return Err(Error::Invalid(format!(
                "{MANIFEST_PATH}: duplicate board path '{}'",
                entry.path
            )));
        }
    }
    Ok(())
}

pub(super) fn resolve_board_entry(
    boards: &[BoardManifestEntry],
    board_id: Option<&str>,
) -> Result<(String, String)> {
    let entry = match board_id {
        Some(wanted) => boards.iter().find(|b| b.id == wanted).ok_or_else(|| {
            Error::NotFound(format!("board '{wanted}' is not listed in {MANIFEST_PATH}"))
        })?,
        None => boards.first().ok_or_else(|| {
            Error::Invalid(format!(
                "{MANIFEST_PATH}: project manifest must list at least one board"
            ))
        })?,
    };
    validate_board_slug(&entry.id)?;
    let path_slug = validate_board_path(&entry.path)?;
    if path_slug != entry.id {
        return Err(Error::Invalid(format!(
            "{MANIFEST_PATH}: board '{}' path '{}' does not match 'boards/{}'",
            entry.id, entry.path, entry.id
        )));
    }
    Ok((entry.id.clone(), entry.path.clone()))
}

pub(super) fn resolve_board_prefix(
    boards: &[BoardManifestEntry],
    board_id: Option<&str>,
) -> Result<String> {
    resolve_board_entry(boards, board_id).map(|(_, path)| path)
}

pub(super) fn check_manifest_requirements(
    min_reader_version: u32,
    required_features: &[String],
) -> Result<()> {
    if min_reader_version > FILE_VERSION {
        return Err(Error::Unsupported(format!(
            "this file requires reader version {min_reader_version}; this build of {} supports up to version {FILE_VERSION}",
            crate::product::NAME
        )));
    }
    let unknown: Vec<&str> = required_features
        .iter()
        .map(String::as_str)
        .filter(|f| !SUPPORTED_REQUIRED_FEATURES.contains(f))
        .collect();
    if !unknown.is_empty() {
        return Err(Error::Unsupported(format!(
            "this file requires unsupported format features ({}); upgrade {}",
            unknown.join(", "),
            crate::product::NAME
        )));
    }
    Ok(())
}

/// Whether `path` belongs to an optional or declared sibling-board section that
/// decoding one board leaves untouched. Unlisted `boards/<other>/` subtrees are
/// explicitly rejected (never passed through).
fn is_listed_passthrough_path(
    path: &str,
    active_board_prefix: &str,
    declared_boards: &[BoardManifestEntry],
) -> bool {
    if is_non_board_passthrough(path) {
        return true;
    }
    if let Some(rest) = path.strip_prefix("boards/")
        && let Some((slug, _)) = rest.split_once('/')
    {
        let prefix = format!("boards/{slug}");
        if prefix != active_board_prefix
            && validate_board_slug(slug).is_ok()
            && declared_boards.iter().any(|b| b.path == prefix)
        {
            return true;
        }
    }
    false
}

/// Whether `path` belongs to an optional or sibling-board unified-container
/// section (used by forward-compat sanitizer in `newer.rs` before strict
/// `decode_board_from_tree` validates declared boards).
pub(super) fn is_passthrough_path(path: &str, active_board_prefix: &str) -> bool {
    if is_non_board_passthrough(path) {
        return true;
    }
    if let Some(rest) = path.strip_prefix("boards/")
        && let Some((slug, _)) = rest.split_once('/')
    {
        let prefix = format!("boards/{slug}");
        if prefix != active_board_prefix && validate_board_slug(slug).is_ok() {
            return true;
        }
    }
    false
}

fn collect_sibling_board_assets(
    files: &FileSet,
    active_board_prefix: &str,
    declared_boards: &[BoardManifestEntry],
) -> BTreeSet<ContentHash> {
    let mut out = BTreeSet::new();
    let active_links = format!("{active_board_prefix}/{}", records::ASSEMBLY_LINKS.path);
    for (path, bytes) in files.iter() {
        if path != active_links
            && let Some(board_prefix) = path.strip_suffix("/assembly-links.jsonl")
            && declared_boards.iter().any(|b| b.path == board_prefix)
            && let Ok(parsed) = layout::read_collection::<StoredAssemblyLink>(
                path,
                bytes.as_slice(),
                &records::ASSEMBLY_LINKS,
                FILE_VERSION,
            )
        {
            for link in parsed.records {
                if let Some(env) = link.clearance {
                    out.insert(env.grid.cells_asset);
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Manifest, Board, Sheets, Interface, Import Review stored shapes
// ---------------------------------------------------------------------------

fn first_assembly_link_id() -> u32 {
    1
}

fn default_min_reader_version() -> u32 {
    FILE_VERSION
}

fn first_definition_id() -> Id {
    1
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct BoardIdCounters {
    pub(super) id: Id,
    pub(super) net: Id,
    pub(super) sheet: u32,
    #[serde(default = "first_assembly_link_id")]
    pub(super) assembly_link: u32,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ProjectManifest {
    #[serde(default)]
    pub(super) kind: ProjectKind,
    pub(super) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) project_id: Option<String>,
    #[serde(default = "default_min_reader_version")]
    pub(super) min_reader_version: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) required_features: Vec<String>,
    pub(super) material_table: u16,
    #[serde(default = "first_definition_id")]
    pub(super) next_definition_id: Id,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) boards: Vec<BoardManifestEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) assemblies: Vec<AssemblyManifestEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) mechanical: Vec<MechanicalManifestEntry>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) extensions: BTreeMap<String, Value>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SheetsDocument {
    pub(super) sheets: Vec<Sheet>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) definitions: BTreeSet<SheetId>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct BoardDocument {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) board_id: Option<String>,
    pub(super) size: PointNm,
    #[serde(default, skip_serializing_if = "BoardShape::is_rectangle")]
    pub(super) shape: BoardShape,
    pub(super) stackup: Stackup,
    pub(super) fabrication: Fabrication,
    pub(super) next: BoardIdCounters,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct DimensionsDocument {
    pub(super) dimensions: Vec<PartDimension>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct InterfaceMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) source_id: Option<crate::ids::InterfaceSourceId>,
    #[serde(default)]
    pub(super) next_slot: u32,
    #[serde(default)]
    pub(super) next_datum: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) retired: Vec<Slot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) rules_off: Vec<AutoRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) published: Option<PublishedRecord>,
}

#[derive(Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ImportReviewDocument {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) net_disagreements: Vec<NetDisagreement>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) refused_import_tracks: Vec<RefusedTrack>,
}

// ---------------------------------------------------------------------------
// Schematic sheet records (mixed collection without repeating `sheet`)
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum SheetRecord {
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
    board_prefix: &str,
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
        let path = format!("{board_prefix}/schematic/sheet-{}.jsonl", sheet_id.0);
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
    board_prefix: &str,
    sheets: &[Sheet],
    version: u32,
) -> Result<SheetItems> {
    let mut out = SheetItems::default();
    for sheet in sheets {
        let path = format!("{board_prefix}/schematic/sheet-{}.jsonl", sheet.id.0);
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
// Content-addressed ClearanceGrid asset codec & StoredAssemblyLink
// ---------------------------------------------------------------------------

fn encode_clearance_blob(grid: &ClearanceGrid) -> Result<AssetBytes> {
    let count = grid.cell_count().ok_or_else(|| {
        Error::Invalid("clearance grid dimensions exceed maximum cell count".into())
    })?;
    if grid.top_nm.len() != count || grid.bottom_nm.len() != count {
        return Err(Error::Invalid(
            "clearance grid top/bottom cell count does not match cols * rows".into(),
        ));
    }
    let byte_len = CLEARANCE_BLOB_MAGIC.len() + 8 + count * 2 * 8;
    let mut buf = Vec::with_capacity(byte_len);
    buf.extend_from_slice(CLEARANCE_BLOB_MAGIC);
    buf.extend_from_slice(&grid.cols.to_le_bytes());
    buf.extend_from_slice(&grid.rows.to_le_bytes());
    for cell in &grid.top_nm {
        buf.extend_from_slice(&cell.map_or(-1i64, Nm::get).to_le_bytes());
    }
    for cell in &grid.bottom_nm {
        buf.extend_from_slice(&cell.map_or(-1i64, Nm::get).to_le_bytes());
    }
    Ok(AssetBytes::new(buf))
}

type DecodedClearanceCells = (Vec<Option<Nm>>, Vec<Option<Nm>>);

fn decode_clearance_blob(
    bytes: &[u8],
    expected_cols: u32,
    expected_rows: u32,
    context_path: &str,
) -> Result<DecodedClearanceCells> {
    if bytes.len() < CLEARANCE_BLOB_MAGIC.len() + 8 {
        return Err(Error::Invalid(format!(
            "{context_path}: truncated clearance grid asset"
        )));
    }
    if &bytes[..8] != CLEARANCE_BLOB_MAGIC {
        return Err(Error::Invalid(format!(
            "{context_path}: invalid clearance grid asset header"
        )));
    }
    let cols = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    let rows = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    if cols != expected_cols || rows != expected_rows {
        return Err(Error::Invalid(format!(
            "{context_path}: clearance grid asset dimensions ({cols}x{rows}) do not match record ({expected_cols}x{expected_rows})"
        )));
    }
    if cols == 0 || rows == 0 || cols > MAX_CLEARANCE_DIM || rows > MAX_CLEARANCE_DIM {
        return Err(Error::Invalid(format!(
            "{context_path}: clearance grid dimensions ({cols}x{rows}) out of bounds"
        )));
    }
    let count = usize::try_from(cols)
        .ok()
        .and_then(|c| c.checked_mul(usize::try_from(rows).ok()?))
        .filter(|&n| n <= MAX_CLEARANCE_CELLS)
        .ok_or_else(|| {
            Error::Invalid(format!(
                "{context_path}: clearance grid cell count overflow"
            ))
        })?;
    let expected_len = 16 + count * 2 * 8;
    if bytes.len() != expected_len {
        return Err(Error::Invalid(format!(
            "{context_path}: clearance grid asset length {} does not match expected {expected_len}",
            bytes.len()
        )));
    }
    let decode_side = |offset: usize| -> Result<Vec<Option<Nm>>> {
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let at = offset + i * 8;
            let raw = i64::from_le_bytes([
                bytes[at],
                bytes[at + 1],
                bytes[at + 2],
                bytes[at + 3],
                bytes[at + 4],
                bytes[at + 5],
                bytes[at + 6],
                bytes[at + 7],
            ]);
            if raw == -1 {
                out.push(None);
            } else if raw >= 0 {
                out.push(Some(Nm::new(raw)?));
            } else {
                return Err(Error::Invalid(format!(
                    "{context_path}: invalid clearance cell value {raw}"
                )));
            }
        }
        Ok(out)
    };
    let top_nm = decode_side(16)?;
    let bottom_nm = decode_side(16 + count * 8)?;
    Ok((top_nm, bottom_nm))
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredClearanceGrid {
    origin: PointNm,
    step_nm: Nm,
    cols: u32,
    rows: u32,
    cells_asset: ContentHash,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredClearanceEnvelope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_sha256: Option<ContentHash>,
    grid: StoredClearanceGrid,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredAssemblyLink {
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
    fn from_link(link: AssemblyLink, files: &mut FileSet) -> Result<Self> {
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
        let stored_clearance = match clearance {
            None => None,
            Some(env) => {
                let blob = encode_clearance_blob(&env.grid)?;
                let cells_asset = blob.hash();
                files.insert_asset(&blob)?;
                Some(StoredClearanceEnvelope {
                    source_sha256: env.source_sha256,
                    grid: StoredClearanceGrid {
                        origin: env.grid.origin,
                        step_nm: env.grid.step_nm,
                        cols: env.grid.cols,
                        rows: env.grid.rows,
                        cells_asset,
                    },
                })
            }
        };
        Ok(Self {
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
            clearance: stored_clearance,
        })
    }

    fn into_link(
        self,
        files: &FileSet,
        remaining: &mut BTreeSet<&str>,
        used_assets: &mut BTreeSet<ContentHash>,
        board_prefix: &str,
        mode: LoadMode,
    ) -> Result<AssemblyLink> {
        let links_path = records::ASSEMBLY_LINKS.resolve_path(board_prefix);
        let clearance = match self.clearance {
            None => None,
            Some(env) => {
                let asset_path = format!("{ASSET_FOLDER}{}", env.grid.cells_asset);
                let (top_nm, bottom_nm) = match mode {
                    LoadMode::Full => {
                        let was_present = remaining.remove(asset_path.as_str())
                            || used_assets.contains(&env.grid.cells_asset);
                        if !was_present {
                            return Err(Error::Invalid(format!(
                                "container.asset_missing: clearance grid asset {} is missing from the container (expected entry {asset_path})",
                                env.grid.cells_asset
                            )));
                        }
                        used_assets.insert(env.grid.cells_asset);
                        let bytes = files.get(&asset_path).map(FileBytes::as_slice).ok_or_else(|| {
                            Error::Invalid(format!(
                                "container.asset_missing: clearance grid asset {} is missing from the container (expected entry {asset_path})",
                                env.grid.cells_asset
                            ))
                        })?;
                        decode_clearance_blob(bytes, env.grid.cols, env.grid.rows, &links_path)?
                    }
                    LoadMode::Summary => {
                        remaining.remove(asset_path.as_str());
                        used_assets.insert(env.grid.cells_asset);
                        (Vec::new(), Vec::new())
                    }
                };
                Some(ClearanceEnvelope {
                    source_sha256: env.source_sha256,
                    grid: ClearanceGrid {
                        origin: env.grid.origin,
                        step_nm: env.grid.step_nm,
                        cols: env.grid.cols,
                        rows: env.grid.rows,
                        top_nm,
                        bottom_nm,
                    },
                })
            }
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

// ---------------------------------------------------------------------------
// Null-free wrappers for Rules and RuleProfile
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum StoredRuleValue {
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

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredRuleOverride {
    key: RuleKey,
    value: StoredRuleValue,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredRules {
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

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredCaseData {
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

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredEntryData {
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

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredProfile {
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

fn encode_rules(
    files: &mut FileSet,
    board_prefix: &str,
    version: u32,
    rules: ProjectRules,
) -> Result<()> {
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
        put_doc(
            files,
            board_prefix,
            &records::RULE_PROFILE,
            version,
            &stored,
        )?;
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
        put_doc(files, board_prefix, &records::RULES, version, &stored)?;
    }
    Ok(())
}

fn decode_rules(
    files: &FileSet,
    remaining: &mut BTreeSet<&str>,
    board_prefix: &str,
    version: u32,
) -> Result<ProjectRules> {
    let profile = read_doc_optional::<StoredProfile>(
        files,
        remaining,
        board_prefix,
        &records::RULE_PROFILE,
        version,
    )?
    .map(StoredProfile::into_profile)
    .transpose()?;
    let stored =
        read_doc_optional::<StoredRules>(files, remaining, board_prefix, &records::RULES, version)?;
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

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct AssetIndexRecord {
    hash: ContentHash,
    media_type: String,
}

pub(super) fn kind_folder(kind: DefinitionKind) -> &'static str {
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

pub(super) fn parse_kind_folder(name: &str) -> Option<DefinitionKind> {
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
        put_col(files, "", &records::LIBRARY_ORIGINS, version, &origins[..])?;
    }
    if !assets.is_empty() {
        let index: Vec<AssetIndexRecord> = assets
            .iter()
            .map(|a| AssetIndexRecord {
                hash: a.hash,
                media_type: a.media_type.clone(),
            })
            .collect();
        put_col(files, "", &records::LIBRARY_ASSETS, version, &index)?;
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
        put_col(
            files,
            "",
            &records::LIBRARY_GENERATED,
            version,
            &generated[..],
        )?;
    }
    if !reviews.is_empty() {
        put_col(files, "", &records::LIBRARY_REVIEWS, version, &reviews[..])?;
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

pub(super) fn parse_revision_path(path: &str) -> Option<(DefinitionKind, DefinitionId, Revision)> {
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
    used_assets: &mut BTreeSet<ContentHash>,
    sibling_assets: &BTreeSet<ContentHash>,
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
        read_col_optional(files, remaining, "", &records::LIBRARY_ORIGINS, version)?;
    let asset_index: Vec<AssetIndexRecord> =
        read_col_optional(files, remaining, "", &records::LIBRARY_ASSETS, version)?;
    let mut assets = Vec::with_capacity(asset_index.len());
    for entry in asset_index {
        let path = format!("{ASSET_FOLDER}{}", entry.hash);
        let data = match mode {
            LoadMode::Full => {
                let was_present =
                    remaining.remove(path.as_str()) || used_assets.contains(&entry.hash);
                if !was_present {
                    return Err(Error::Invalid(format!(
                        "container.asset_missing: asset {} is missing from the container (expected entry {path})",
                        entry.hash
                    )));
                }
                used_assets.insert(entry.hash);
                match files.get(&path) {
                    Some(FileBytes::Asset(shared)) => shared.clone(),
                    Some(FileBytes::Text(bytes) | FileBytes::Binary(bytes)) => {
                        AssetBytes::new(bytes.to_vec())
                    }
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
                used_assets.insert(entry.hash);
                AssetBytes::default()
            }
        };
        assets.push(PackedAsset {
            hash: entry.hash,
            media_type: entry.media_type,
            data,
        });
    }
    // Remove valid assets owned by sibling boards in a multi-board project.
    for hash in sibling_assets {
        let path = format!("{ASSET_FOLDER}{hash}");
        remaining.remove(path.as_str());
    }
    // Check for any unreferenced asset entries left in `remaining`.
    if let Some(extra_asset) = remaining.iter().find(|p| p.starts_with(ASSET_FOLDER)) {
        return Err(Error::Invalid(format!(
            "container.asset: container entry \"{extra_asset}\" is not an asset the project packs"
        )));
    }

    let generated: Vec<GeneratedPart> =
        read_col_optional(files, remaining, "", &records::LIBRARY_GENERATED, version)?;
    let reviews: Vec<PublishedReview> =
        read_col_optional(files, remaining, "", &records::LIBRARY_REVIEWS, version)?;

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

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct DraftsDocument {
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
    put_doc(files, "", &records::DRAFTS_SETTINGS, version, &doc)?;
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

pub(super) fn parse_draft_path(path: &str) -> Option<(DefinitionKind, DefinitionId)> {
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
        read_doc_optional(files, remaining, "", &records::DRAFTS_SETTINGS, version)?;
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
    board_prefix: &str,
    version: u32,
) -> Result<InterfaceTable> {
    let meta: Option<InterfaceMeta> = read_doc_optional(
        files,
        remaining,
        board_prefix,
        &records::INTERFACE_META,
        version,
    )?;
    let datums: Vec<InterfaceDatum> = read_col_optional(
        files,
        remaining,
        board_prefix,
        &records::INTERFACE_DATUMS,
        version,
    )?;
    if meta.is_none() && !datums.is_empty() {
        return Err(Error::Invalid(format!(
            "{} is missing while {} holds datums",
            records::INTERFACE_META.resolve_path(board_prefix),
            records::INTERFACE_DATUMS.resolve_path(board_prefix)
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
    if let Some(min_reader) = value.get("min_reader_version").and_then(Value::as_u64)
        && min_reader > u64::from(FILE_VERSION)
    {
        return Err(Error::Unsupported(format!(
            "this file requires reader version {min_reader}; this build of {} supports up to version {FILE_VERSION}",
            crate::product::NAME
        )));
    }
    if let Some(arr) = value.get("required_features").and_then(Value::as_array) {
        let features: Vec<String> = arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        check_manifest_requirements(FILE_VERSION, &features)?;
    }
    Ok(())
}

fn put_doc<T: Serialize>(
    files: &mut FileSet,
    board_prefix: &str,
    layout: &records::DocumentLayout,
    version: u32,
    value: &T,
) -> Result<()> {
    let path = layout.resolve_path(board_prefix);
    let bytes = layout::write_document(layout, version, value)?;
    files.insert_text(&path, bytes)
}

fn put_col<T: Serialize>(
    files: &mut FileSet,
    board_prefix: &str,
    collection: &records::Collection,
    version: u32,
    records: &[T],
) -> Result<()> {
    let path = collection.resolve_path(board_prefix);
    let bytes = layout::write_collection(collection, version, &Map::new(), records)?;
    files.insert_text(&path, bytes)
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
    board_prefix: &str,
    layout: &records::DocumentLayout,
    version: u32,
) -> Result<T> {
    let path = layout.resolve_path(board_prefix);
    let bytes = take_required(files, remaining, &path)?;
    layout::read_document(&path, bytes, layout, version)
}

fn read_doc_optional<T: DeserializeOwned + Serialize>(
    files: &FileSet,
    remaining: &mut BTreeSet<&str>,
    board_prefix: &str,
    layout: &records::DocumentLayout,
    version: u32,
) -> Result<Option<T>> {
    let path = layout.resolve_path(board_prefix);
    if !remaining.remove(path.as_str()) {
        return Ok(None);
    }
    let Some(bytes) = files.get(&path) else {
        return Ok(None);
    };
    layout::read_document(&path, bytes.as_slice(), layout, version).map(Some)
}

fn read_col_required<T: DeserializeOwned + Serialize>(
    files: &FileSet,
    remaining: &mut BTreeSet<&str>,
    board_prefix: &str,
    collection: &records::Collection,
    version: u32,
) -> Result<Vec<T>> {
    let path = collection.resolve_path(board_prefix);
    let bytes = take_required(files, remaining, &path)?;
    Ok(layout::read_collection(&path, bytes, collection, version)?.records)
}

fn read_col_optional<T: DeserializeOwned + Serialize>(
    files: &FileSet,
    remaining: &mut BTreeSet<&str>,
    board_prefix: &str,
    collection: &records::Collection,
    version: u32,
) -> Result<Vec<T>> {
    let path = collection.resolve_path(board_prefix);
    if !remaining.remove(path.as_str()) {
        return Ok(Vec::new());
    }
    let Some(bytes) = files.get(&path) else {
        return Ok(Vec::new());
    };
    Ok(layout::read_collection(&path, bytes.as_slice(), collection, version)?.records)
}
