//! The `.sparksmith` document format: version check, validation and bounded
//! tree encoding. This module is pure; reading and writing files belongs to
//! `sparksmith-io`.
//!
//! Versions: the format is version 1 ([`FILE_VERSION`]). When `version == 1`,
//! `min_reader_version <= 1`, and `required_features` is empty, [`decode_tree`]
//! enforces strict canonical validation; files with newer optional fields or
//! extra files can be opened with warnings via [`decode_tree_compat`].
//!
//! The project tree format is built from [`files`] (the tree in memory),
//! [`layout`] (the two file layouts), [`records`] (declared field order and
//! sort keys), [`tree`] (whole-document tree codec), [`newer`]
//! (forward-compatibility loader) and [`table`] (the table reply shape).
//! Legacy `project.json` containers are refused.
pub mod files;
pub mod layout;
pub mod newer;
pub mod order;
pub mod records;
pub mod room;
pub mod table;
pub mod tree;

pub use newer::{
    DecodedTree, LoadWarnings, PreservedNewer, StrippedField, decode_board_compat,
    decode_tree_compat, merge_preserved_newer,
};
pub use tree::{
    AssemblyManifestEntry, BoardManifestEntry, ContainerState, DEFAULT_BOARD_ID,
    DEFAULT_BOARD_PREFIX, LoadMode, MANIFEST_PATH, MechanicalManifestEntry, MultiBoardFile,
    PreservedEntry, ProjectKind, SUPPORTED_REQUIRED_FEATURES, active_board_id, active_board_prefix,
    check_single_board_sync, decode_board_from_tree, decode_multi_board_tree, decode_tree,
    encode_multi_board_tree, encode_tree, encode_tree_with_board_id, referenced_asset_hashes,
    validate_board_path, validate_board_slug,
};

use crate::diagnostics::{Error, Result};
use crate::library::Drafts;
use crate::model::{Document, Project, sheet::PhysicalPart};
use crate::validate;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;
/// The format version this build writes and strictly validates.
pub const FILE_VERSION: u32 = 1;
pub const EXTENSION: &str = "sparksmith";

/// Whether `extension` (without the dot) names a project file, in any
/// letter case.
pub fn is_project_extension(extension: &str) -> bool {
    extension.eq_ignore_ascii_case(EXTENSION)
}

/// Whether `path` names a project file: the one predicate the platform's
/// file arrivals and persistence both use, so a file recognised as a
/// project is never refused for its name.
pub fn is_project_path(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_project_extension)
}

/// Legacy monolithic container document name: refused cleanly on open
/// (replaced by the project tree rooted at [`MANIFEST_PATH`]).
pub const CONTAINER_DOCUMENT: &str = "project.json";
pub const CONTAINER_ASSET_PREFIX: &str = "assets/sha256/";
/// The recovery metadata entry of a recovery snapshot.
pub const CONTAINER_RECOVERY: &str = "recovery.json";
/// Bytes of one container asset (target).
pub const CONTAINER_MAX_ASSET_BYTES: u64 = 64 * 1024 * 1024;
/// Bytes of one container, uncompressed (target).
pub const CONTAINER_MAX_BYTES: u64 = 512 * 1024 * 1024;
/// Entries one container holds (matches `files::MAX_TREE_FILES`).
pub const CONTAINER_MAX_ENTRIES: usize = files::MAX_TREE_FILES;
/// Bytes of the recovery metadata entry.
pub const CONTAINER_MAX_RECOVERY_BYTES: usize = 64 * 1024;
/// Bytes of a document measured for save-room checks ([`room`]).
pub const CONTAINER_MAX_DOCUMENT_BYTES: usize = crate::model::DOCUMENT_BYTES;
const _: () = assert!(CONTAINER_MAX_DOCUMENT_BYTES as u64 <= CONTAINER_MAX_BYTES);
const _: () = assert!(crate::library::bundle::MAX_ASSETS + 2 <= CONTAINER_MAX_ENTRIES);

/// Total text bytes of the encoded project tree (excluding packed binary
/// assets), refused if it exceeds `limit`. Used by [`room`].
pub fn tree_document_len(file: &EditorFile, limit: usize) -> Result<usize> {
    let set = tree::encode_tree_unvalidated(file)?;
    count_text_bytes(&set, limit)
}

/// Total text bytes of an encoded [`MultiBoardFile`] tree (excluding packed
/// binary assets), refused if it exceeds `limit`. Used by [`room`].
pub fn tree_multi_board_document_len(multi: &MultiBoardFile, limit: usize) -> Result<usize> {
    let set = tree::encode_multi_board_tree_unvalidated(multi)?;
    count_text_bytes(&set, limit)
}

fn count_text_bytes(set: &files::FileSet, limit: usize) -> Result<usize> {
    let mut total: usize = 0;
    for (_, bytes) in set.iter() {
        if let files::FileBytes::Text(slice) = bytes {
            total = total.saturating_add(slice.len());
            if total > limit {
                return Err(Error::Limit(format!(
                    "editor file exceeds {} MiB",
                    limit / (1024 * 1024)
                )));
            }
        }
    }
    Ok(total)
}

/// Round-trip an [`EditorFile`] through the canonical project tree codec
/// (`encode_tree` + `decode_tree(LoadMode::Full)`). Test fixture helper.
#[cfg(any(test, feature = "test-fixtures"))]
pub fn roundtrip_tree(file: &EditorFile) -> Result<EditorFile> {
    let tree = encode_tree(file)?;
    decode_tree(&tree, LoadMode::Full)
}

/// Extract derived physical instances of repeated schematic sheets so only
/// their per-occurrence overrides are stored on disk.
pub(super) fn extract_occurrence_parts(project: &mut Project) -> Vec<PhysicalPart> {
    let mut occurrence_parts = Vec::new();
    let derived: std::collections::BTreeSet<_> = project
        .sheets
        .uses
        .iter()
        .flat_map(|u| &u.parts)
        .filter(|(local, id)| local != id)
        .map(|(_, id)| *id)
        .collect();
    if !derived.is_empty() {
        project.instances.retain(|i| {
            if !derived.contains(&i.id) {
                return true;
            }
            let crate::model::ComponentInstance {
                ties,
                id,
                designator,
                alternates,
                marking,
                text_placements,
                population,
                bom_excluded,
                placement_excluded,
                companion_of,
                // Drawing-shared fields come from the sheet definition's local instance.
                component: _,
                properties: _,
                representation: _,
                physical: _,
                unused_units: _,
                no_connect: _,
                functions: _,
                part: _,
                pin_config: _,
                board_only: _,
            } = i;
            occurrence_parts.push(PhysicalPart {
                id: *id,
                designator: designator.clone(),
                alternates: alternates.clone(),
                ties: ties.clone(),
                marking: marking.clone(),
                text_placements: text_placements.clone(),
                population: *population,
                bom_excluded: *bom_excluded,
                placement_excluded: *placement_excluded,
                companion_of: *companion_of,
            });
            false
        });
    }
    occurrence_parts
}

/// Re-expand repeated-sheet derived physical instances from their stored
/// [`PhysicalPart`] overrides and their drawing-local source instances.
pub(super) fn unpack_occurrence_parts(
    project: &mut Project,
    occurrence_parts: Vec<PhysicalPart>,
) -> Result<()> {
    let mut sources: std::collections::BTreeMap<_, _> = project
        .sheets
        .uses
        .iter()
        .flat_map(|u| &u.parts)
        .filter(|(local, id)| local != id)
        .map(|(local, id)| (*id, *local))
        .collect();
    if sources.len() != occurrence_parts.len() {
        return Err(Error::Invalid(
            "Missing or extra physical parts for the sheet occurrences.".into(),
        ));
    }
    // Charge the shared data before duplicating it in the live board view.
    let mut bytes = 0usize;
    let mut sizes = std::collections::BTreeMap::new();
    for part in occurrence_parts {
        let local = sources
            .remove(&part.id)
            .ok_or_else(|| Error::Invalid("Unknown occurrence part.".into()))?;
        let source = project
            .drawing_instance(local)
            .ok_or_else(|| Error::Invalid("Missing sheet definition component.".into()))?;
        let size = match sizes.entry(local) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                *entry.insert(serde_json::to_vec(source)?.len())
            }
            std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
        };
        bytes = bytes
            .checked_add(size)
            .filter(|n| *n <= CONTAINER_MAX_DOCUMENT_BYTES)
            .ok_or_else(|| {
                Error::Limit("The expanded sheet components exceed the document size.".into())
            })?;
        let mut i = source.duplicate(part.id, part.designator);
        i.alternates = part.alternates;
        i.ties = part.ties;
        i.marking = part.marking;
        i.text_placements = part.text_placements;
        i.population = part.population;
        i.bom_excluded = part.bom_excluded;
        i.placement_excluded = part.placement_excluded;
        i.companion_of = part.companion_of;
        project.instances.push(i);
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EditorFile {
    pub version: u32,
    pub project: Project,
    /// Unfinished definitions, saved and recovered exactly as written.
    pub drafts: Drafts,
}

impl EditorFile {
    pub fn from_document(document: &Document) -> Self {
        Self {
            version: FILE_VERSION,
            project: (*document.project).clone(),
            drafts: (*document.drafts).clone(),
        }
    }
    pub fn into_document(mut self) -> Document {
        order::sort(&mut self.project);
        Document {
            project: Arc::new(self.project),
            drafts: Arc::new(self.drafts),
        }
    }
    pub fn validate(&self) -> Result<()> {
        check_version(u64::from(self.version))?;
        validate::document(&self.project, &self.drafts)
    }
}

/// `file` as saving and reopening gives it back: no fill copper (derived,
/// never saved), collections in key order. For tests that compare a
/// reopened document with the one saved.
#[cfg(test)]
pub(crate) fn as_saved(mut file: EditorFile) -> EditorFile {
    order::sort(&mut file.project);
    if file.project.fills.iter().any(|f| f.computed.is_some()) {
        for fill in file.project.fills.iter_mut() {
            fill.computed = None;
        }
    }
    file
}

/// Refuses every version but [`FILE_VERSION`].
fn check_version(version: u64) -> Result<()> {
    if version != u64::from(FILE_VERSION) {
        return Err(Error::Unsupported(format!(
            "this file is format version {version}; this build of {} reads only version {FILE_VERSION}",
            crate::product::NAME
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file is written as the current version, and any other version is
    /// refused, naming both.
    #[test]
    fn another_version_is_refused() -> Result<()> {
        let file = EditorFile::from_document(&Document::default());
        let tree = encode_tree(&file)?;
        let manifest_bytes = tree
            .get(MANIFEST_PATH)
            .ok_or_else(|| Error::Invalid("missing manifest".into()))?
            .as_slice();
        let mut manifest: serde_json::Value = serde_json::from_slice(manifest_bytes)?;
        assert_eq!(manifest["version"], FILE_VERSION);
        assert!(decode_tree(&tree, LoadMode::Full).is_ok());

        for other in [0, FILE_VERSION + 1, 5] {
            manifest["version"] = serde_json::json!(other);
            let mut altered = tree.clone();
            altered.insert_text(MANIFEST_PATH, serde_json::to_vec_pretty(&manifest)?)?;
            let message = decode_tree(&altered, LoadMode::Full)
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default();
            assert!(
                message.contains(&format!("format version {other};")),
                "{message}"
            );
            assert!(message.contains("reads only version 1"), "{message}");
        }
        Ok(())
    }

    /// A stored field the format does not have is refused by strict `decode_tree`.
    #[test]
    fn an_unknown_field_is_refused() -> Result<()> {
        let file = EditorFile::from_document(&Document::default());
        let mut tree = encode_tree(&file)?;
        let manifest_bytes = tree
            .get(MANIFEST_PATH)
            .ok_or_else(|| Error::Invalid("missing manifest".into()))?
            .as_slice();
        let mut manifest: serde_json::Value = serde_json::from_slice(manifest_bytes)?;
        manifest["features"] = serde_json::json!(["teleport_vias"]);
        let mut bytes = serde_json::to_vec_pretty(&manifest)?;
        bytes.push(b'\n');
        tree.insert_text(MANIFEST_PATH, bytes)?;
        let message = decode_tree(&tree, LoadMode::Full)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(message.contains("features"), "{message}");
        Ok(())
    }

    /// Forward-compatibility: `decode_tree_compat` opens a newer tree with
    /// unknown manifest fields and unknown files, preserving them and returning
    /// clear warnings.
    #[test]
    fn compat_loader_preserves_newer_files_and_fields() -> Result<()> {
        let file = EditorFile::from_document(&Document::default());
        let mut tree = encode_tree(&file)?;
        let manifest_bytes = tree
            .get(MANIFEST_PATH)
            .ok_or_else(|| Error::Invalid("missing manifest".into()))?
            .as_slice();
        let mut manifest: serde_json::Value = serde_json::from_slice(manifest_bytes)?;
        manifest["version"] = serde_json::json!(FILE_VERSION + 1);
        manifest["future_flag"] = serde_json::json!(true);
        tree.insert_text(MANIFEST_PATH, serde_json::to_vec_pretty(&manifest)?)?;
        tree.insert_text("future/section.json", b"{\"hello\":1}\n".to_vec())?;

        // Strict decode refuses it.
        assert!(decode_tree(&tree, LoadMode::Full).is_err());

        // Forward-compatible decode loads the project and preserves unknown data.
        let decoded = decode_tree_compat(&tree, LoadMode::Full)?;
        assert_eq!(decoded.file, as_saved(file));
        assert!(decoded.has_preserved_newer());
        assert!(decoded.preserved.requires_save_as_or_readonly());
        assert_eq!(decoded.warnings.file_version, FILE_VERSION + 1);
        assert_eq!(decoded.warnings.unknown_files, vec!["future/section.json"]);
        assert!(
            decoded
                .warnings
                .unknown_fields
                .get(MANIFEST_PATH)
                .is_some_and(|keys| keys.iter().any(|k| k == "future_flag"))
        );
        assert!(decoded.warnings.summary().is_some());
        assert!(
            decoded
                .preserved
                .extra_files
                .contains_key("future/section.json")
        );
        assert_eq!(
            decoded.preserved.extra_manifest_fields.get("future_flag"),
            Some(&serde_json::json!(true))
        );
        Ok(())
    }

    /// F2: a document saves with its collections in key order, its fill
    /// copper left out and its waiver keys as JSON, and reopening and saving
    /// it again gives the same bytes.
    #[test]
    fn a_saved_document_is_ordered_derived_free_and_reads_back_byte_for_byte() -> Result<()> {
        use crate::model::production::Waiver;
        let engine = crate::Engine::showcase()?;
        let mut file = engine.to_file();
        assert!(file.project.fills.iter().any(|f| f.computed.is_some()));
        file.project.tracks.reverse();
        file.project.production.waivers = vec![Waiver {
            key: r#"board.clearance [{"kind":"track","id":4}]"#.into(),
            reason: "checked".into(),
            accepted: Vec::new(),
            footprints: Vec::new(),
            given_for: None,
        }];
        let tree = encode_tree(&file)?;
        let fills_text = std::str::from_utf8(
            tree.get(&records::FILLS.resolve_path("boards/main"))
                .ok_or_else(|| Error::Invalid("missing fills".into()))?
                .as_slice(),
        )
        .map_err(|e| Error::Invalid(e.to_string()))?;
        assert!(!fills_text.contains("\"computed\""));
        let waivers_text = std::str::from_utf8(
            tree.get(&records::WAIVERS.resolve_path("boards/main"))
                .ok_or_else(|| Error::Invalid("missing waivers".into()))?
                .as_slice(),
        )
        .map_err(|e| Error::Invalid(e.to_string()))?;
        let waiver_line = waivers_text
            .lines()
            .nth(1)
            .ok_or_else(|| Error::Invalid("missing waiver row".into()))?;
        let waiver_val: serde_json::Value = serde_json::from_str(waiver_line)?;
        assert_eq!(
            waiver_val["key"],
            serde_json::json!({"code": "board.clearance", "objects": [{"kind": "track", "id": 4}]})
        );
        let reread = decode_tree(&tree, LoadMode::Full)?;
        assert_eq!(reread, as_saved(file));
        assert_eq!(encode_tree(&reread)?, tree);
        Ok(())
    }

    /// A sketch is stored as a JSON object with sorted keys and reads back
    /// as that sorted text; a waiver key that is not a finding's cannot be
    /// written, and a key stored as a string is refused.
    #[test]
    fn sketches_and_waiver_keys_are_json_values() -> Result<()> {
        use crate::library::footprint_source::SketchBlob;
        use crate::model::production::Waiver;
        let blob = SketchBlob(
            r#"{"points":[{"id":"origin","pos":[0.0,0.0],"fixed":true}],"curves":[]}"#.into(),
        );
        let stored = serde_json::to_string(&blob)?;
        assert_eq!(
            stored,
            r#"{"curves":[],"points":[{"fixed":true,"id":"origin","pos":[0.0,0.0]}]}"#
        );
        let read: SketchBlob = serde_json::from_str(&stored)?;
        assert_eq!(read.0, stored);
        assert_eq!(serde_json::to_string(&read)?, stored);
        assert!(serde_json::from_str::<SketchBlob>(r#""{}""#).is_err());
        let bad = Waiver {
            key: "not a finding key".into(),
            reason: String::new(),
            accepted: Vec::new(),
            footprints: Vec::new(),
            given_for: None,
        };
        assert!(serde_json::to_string(&bad).is_err());
        assert!(serde_json::from_str::<Waiver>(r#"{"key":"fill.stale []","reason":""}"#).is_err());
        Ok(())
    }
}
