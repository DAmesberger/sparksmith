//! Preserved project-container metadata and untouched non-active entries.
//!
//! Editing one board in a multi-board or non-default-board `.sparksmith`
//! container carries [`ContainerState`] on [`crate::model::Project`] across
//! open, edits, undo/redo, Save, Save As, folder save, recovery, and
//! automation so sibling boards, assemblies, mechanical designs, manifest
//! metadata, and sibling-referenced assets are never dropped or clobbered.
use crate::library::bundle::AssetBytes;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Whether the `.sparksmith` tree describes a full project (the default,
/// with boards under `boards/<slug>/`) or a single standalone board manifest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProjectKind {
    #[default]
    Project,
    Board,
}

/// One board listed in `sparksmith-project.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BoardManifestEntry {
    pub id: String,
    pub name: String,
    pub path: String,
}

/// One multi-board system assembly listed in `sparksmith-project.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssemblyManifestEntry {
    pub id: String,
    pub name: String,
    pub path: String,
}

/// One linked mechanical design listed in `sparksmith-project.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MechanicalManifestEntry {
    pub id: String,
    pub path: String,
}

/// One untouched file carried verbatim from the opened `.sparksmith` container
/// (sibling board files, assemblies, mechanical CAD files, or sibling-board
/// content-addressed assets). Backed by shared handles so cloning [`crate::model::Project`]
/// for undo steps is O(1).
#[derive(Clone)]
pub enum PreservedEntry {
    Text(Arc<[u8]>),
    Binary(Arc<[u8]>),
    Asset(AssetBytes),
}

impl PreservedEntry {
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Self::Text(bytes) | Self::Binary(bytes) => bytes,
            Self::Asset(asset) => asset.as_slice(),
        }
    }

    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    pub fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }
}

impl PartialEq for PreservedEntry {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for PreservedEntry {}

impl std::fmt::Debug for PreservedEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} bytes", self.len())
    }
}

/// Full container metadata and untouched sibling entries decoded from a
/// `.sparksmith` tree and carried through edits until re-encoded.
#[derive(Clone, Debug, PartialEq)]
pub struct ContainerState {
    /// Active board slug (`manifest.boards[*].id`) decoded into `Project`.
    pub active_board_id: String,
    /// Exact board directory prefix (`boards/<slug>`) of the active board.
    pub active_board_path: String,
    /// `manifest.kind`.
    pub kind: ProjectKind,
    /// `manifest.min_reader_version`.
    pub min_reader_version: u32,
    /// `manifest.required_features`.
    pub required_features: Vec<String>,
    /// Full `manifest.boards` table in exact original order.
    pub boards: Vec<BoardManifestEntry>,
    /// Full `manifest.assemblies` table in exact original order.
    pub assemblies: Vec<AssemblyManifestEntry>,
    /// Full `manifest.mechanical` table in exact original order.
    pub mechanical: Vec<MechanicalManifestEntry>,
    /// Full `manifest.extensions` map.
    pub extensions: BTreeMap<String, Value>,
    /// Untouched container entries preserved byte-for-byte across saves:
    /// sibling `boards/<other>/**`, `assemblies/*.json`, `mechanical/*`,
    /// and `assets/sha256/<hash>` referenced by sibling boards.
    pub preserved_entries: BTreeMap<String, PreservedEntry>,
}

impl ContainerState {
    /// Total UTF-8 text bytes held by preserved entries (for save-room bounds).
    pub fn preserved_text_bytes(&self) -> usize {
        self.preserved_entries
            .values()
            .filter_map(|entry| match entry {
                PreservedEntry::Text(bytes) => Some(bytes.len()),
                PreservedEntry::Binary(_) | PreservedEntry::Asset(_) => None,
            })
            .fold(0usize, usize::saturating_add)
    }

    /// Total binary and asset bytes held by preserved entries (for container-size bounds).
    pub fn preserved_non_text_bytes(&self) -> u64 {
        self.preserved_entries
            .values()
            .filter_map(|entry| match entry {
                PreservedEntry::Text(_) => None,
                PreservedEntry::Binary(bytes) => Some(bytes.len() as u64),
                PreservedEntry::Asset(asset) => Some(asset.len() as u64),
            })
            .fold(0u64, u64::saturating_add)
    }

    /// Distinct sibling board slugs present under `boards/<slug>/` in `preserved_entries`.
    pub fn sibling_board_slugs(&self) -> Vec<String> {
        let mut slugs = BTreeSet::new();
        for path in self.preserved_entries.keys() {
            if let Some(rest) = path.strip_prefix("boards/")
                && let Some((slug, _)) = rest.split_once('/')
            {
                slugs.insert(slug.to_owned());
            }
        }
        slugs.into_iter().collect()
    }

    /// Whether this container holds multiple boards (listed in `boards` or as
    /// preserved sibling board subtrees).
    pub fn is_multi_board(&self) -> bool {
        self.boards.len() > 1 || !self.sibling_board_slugs().is_empty()
    }
}
