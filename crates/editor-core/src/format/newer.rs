//! Forward-compatibility loader for newer `.sparksmith` project trees.
//!
//! When a project tree carries `version == FILE_VERSION` and no unknown
//! `format_pending` entries, [`super::tree::decode_tree`] performs strict
//! canonical validation. When a newer release writes a higher `version` or
//! populates `format_pending` with feature tags this build does not know,
//! [`decode_tree_compat`] loads every known section while preserving unknown
//! files and unknown top-level fields in [`PreservedNewer`] and reporting
//! [`LoadWarnings`] instead of hard-refusing the file.
use super::files::{ASSET_FOLDER, FileBytes, FileSet};
use super::tree::{LoadMode, MANIFEST_PATH, decode_tree};
use super::{EditorFile, FILE_VERSION, records};
use crate::diagnostics::{Error, Result};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// User-facing warnings produced when opening a tree written by a newer
/// version of Sparksmith or with unknown `format_pending` markers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadWarnings {
    /// The format version declared in `sparksmith-project.json`.
    pub file_version: u32,
    /// Pending format features declared in `format_pending` that this build
    /// does not recognise.
    pub unknown_pending: Vec<String>,
    /// Files present in the tree that this build does not recognise and kept
    /// untouched in [`PreservedNewer::extra_files`].
    pub unknown_files: Vec<String>,
    /// Unknown top-level JSON fields stripped when reading known documents or
    /// collection records, keyed by file path.
    pub unknown_fields: BTreeMap<String, Vec<String>>,
}

impl LoadWarnings {
    pub fn is_empty(&self) -> bool {
        self.file_version <= FILE_VERSION
            && self.unknown_pending.is_empty()
            && self.unknown_files.is_empty()
            && self.unknown_fields.is_empty()
    }

    /// One-line human summary suitable for a banner or CLI warning, or `None`
    /// when there are no warnings.
    pub fn summary(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let mut parts = Vec::new();
        if self.file_version > FILE_VERSION {
            parts.push(format!(
                "saved by a newer format version ({} > {FILE_VERSION})",
                self.file_version
            ));
        }
        if !self.unknown_pending.is_empty() {
            parts.push(format!(
                "uses newer features: {}",
                self.unknown_pending.join(", ")
            ));
        }
        if !self.unknown_files.is_empty() {
            parts.push(format!(
                "preserved {} newer file(s)",
                self.unknown_files.len()
            ));
        }
        if !self.unknown_fields.is_empty() {
            parts.push(format!(
                "preserved newer fields in {} file(s)",
                self.unknown_fields.len()
            ));
        }
        Some(format!(
            "Opened with forward-compatibility warnings: {}.",
            parts.join("; ")
        ))
    }
}

/// Unrecognised data preserved from a newer `.sparksmith` tree so callers can
/// warn before saving or carry unknown entries forward.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PreservedNewer {
    pub format_version: u32,
    pub format_pending: Vec<String>,
    pub extra_files: BTreeMap<String, FileBytes>,
    pub extra_manifest_fields: BTreeMap<String, Value>,
}

impl PreservedNewer {
    pub fn is_empty(&self) -> bool {
        self.format_version <= FILE_VERSION
            && self.format_pending.is_empty()
            && self.extra_files.is_empty()
            && self.extra_manifest_fields.is_empty()
    }
}

/// Result of [`decode_tree_compat`].
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedTree {
    pub file: EditorFile,
    pub warnings: LoadWarnings,
    pub preserved: PreservedNewer,
}

/// Decode a project tree, falling back to forward-compatible preservation when
/// `version > FILE_VERSION` or `format_pending` contains unknown entries.
///
/// When `version == FILE_VERSION` and `format_pending` is empty, this delegates
/// directly to [`decode_tree`] with strict canonical validation.
pub fn decode_tree_compat(files: &FileSet, mode: LoadMode) -> Result<DecodedTree> {
    let manifest_bytes = files
        .get(MANIFEST_PATH)
        .map(FileBytes::as_slice)
        .ok_or_else(|| {
            Error::Invalid(format!(
                "container.entry: the container has no {MANIFEST_PATH}"
            ))
        })?;
    let manifest_value: Value = serde_json::from_slice(manifest_bytes)
        .map_err(|e| Error::Invalid(format!("{MANIFEST_PATH}: invalid JSON in manifest ({e})")))?;
    let version = manifest_value
        .get("version")
        .and_then(Value::as_u64)
        .ok_or_else(|| Error::Invalid(format!("{MANIFEST_PATH}: missing or invalid version")))?;
    if version == 0 || version > u64::from(u32::MAX) {
        return Err(Error::Unsupported(format!(
            "this file is format version {version}; this build of {} reads version {FILE_VERSION}",
            crate::product::NAME
        )));
    }
    let version = version as u32;
    let pending: Vec<String> = manifest_value
        .get("format_pending")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    if version == FILE_VERSION && pending.is_empty() {
        let file = decode_tree(files, mode)?;
        return Ok(DecodedTree {
            file,
            warnings: LoadWarnings {
                file_version: version,
                ..Default::default()
            },
            preserved: PreservedNewer {
                format_version: version,
                ..Default::default()
            },
        });
    }

    if version < FILE_VERSION {
        return Err(Error::Unsupported(format!(
            "this file is format version {version}; this build of {} reads version {FILE_VERSION}",
            crate::product::NAME
        )));
    }

    let mut warnings = LoadWarnings {
        file_version: version,
        unknown_pending: pending.clone(),
        ..Default::default()
    };
    let mut preserved = PreservedNewer {
        format_version: version,
        format_pending: pending,
        ..Default::default()
    };

    let mut sanitized = FileSet::new();
    for (path, bytes) in files.iter() {
        if path.starts_with(ASSET_FOLDER)
            || path.starts_with("cache/")
            || (path.starts_with("assemblies/") && path.ends_with(".json"))
            || (path.starts_with("mechanical/") && path.ends_with(".sc"))
        {
            sanitized.insert(path, bytes.clone())?;
            continue;
        }
        if let Some(doc_layout) = match_document_layout(path) {
            let (rewritten, extras) =
                sanitize_document(path, bytes.as_slice(), doc_layout, &mut warnings)?;
            if path == MANIFEST_PATH {
                preserved.extra_manifest_fields = extras;
            }
            sanitized.insert_text(path, rewritten)?;
            continue;
        }
        if let Some(col_layout) = match_collection_layout(path) {
            let rewritten = sanitize_collection(path, bytes.as_slice(), col_layout, &mut warnings)?;
            sanitized.insert_text(path, rewritten)?;
            continue;
        }
        // Unknown file from a newer version: preserve it and warn.
        warnings.unknown_files.push(path.to_owned());
        preserved.extra_files.insert(path.to_owned(), bytes.clone());
    }

    let file = decode_tree(&sanitized, mode)?;
    Ok(DecodedTree {
        file,
        warnings,
        preserved,
    })
}

fn match_document_layout(path: &str) -> Option<&'static records::DocumentLayout> {
    if let Some(layout) = records::DOCUMENTS.iter().find(|d| d.path == path) {
        return Some(layout);
    }
    if path.starts_with("library/") && path.ends_with(".json") {
        return Some(&records::LIBRARY_REVISION);
    }
    if path.starts_with("drafts/") && path.ends_with(".json") {
        return Some(&records::DRAFT_ITEM);
    }
    None
}

fn match_collection_layout(path: &str) -> Option<&'static records::Collection> {
    if let Some(col) = records::COLLECTIONS.iter().find(|c| c.path == path) {
        return Some(col);
    }
    if path.starts_with("boards/main/schematic/sheet-") && path.ends_with(".jsonl") {
        return Some(&records::SHEET);
    }
    None
}

fn sanitize_document(
    path: &str,
    bytes: &[u8],
    doc: &records::DocumentLayout,
    warnings: &mut LoadWarnings,
) -> Result<(Vec<u8>, BTreeMap<String, Value>)> {
    let mut obj: Map<String, Value> = serde_json::from_slice(bytes)
        .map_err(|e| Error::Invalid(format!("{path}: invalid JSON document ({e})")))?;
    obj.remove("format");
    obj.remove("version");
    if path == MANIFEST_PATH {
        obj.remove("format_pending");
    }
    let mut extras = BTreeMap::new();
    let unknown_keys: Vec<String> = obj
        .keys()
        .filter(|k| !doc.fields.contains(&k.as_str()))
        .cloned()
        .collect();
    for key in &unknown_keys {
        if let Some(val) = obj.remove(key) {
            extras.insert(key.clone(), val);
        }
    }
    if !unknown_keys.is_empty() {
        warnings
            .unknown_fields
            .insert(path.to_owned(), unknown_keys);
    }
    let out = super::layout::write_document(doc, FILE_VERSION, &Value::Object(obj))?;
    Ok((out, extras))
}

fn sanitize_collection(
    path: &str,
    bytes: &[u8],
    col: &records::Collection,
    warnings: &mut LoadWarnings,
) -> Result<Vec<u8>> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| Error::Invalid(format!("{path}: not valid UTF-8")))?;
    let mut lines = text.lines();
    let header_line = lines
        .next()
        .ok_or_else(|| Error::Invalid(format!("{path}: missing collection header")))?;
    let mut header: Map<String, Value> = serde_json::from_str(header_line)
        .map_err(|e| Error::Invalid(format!("{path}, line 1: invalid header ({e})")))?;
    header.remove("format");
    header.remove("version");
    header.retain(|k, _| col.header.contains(&k.as_str()));

    let mut records_out = Vec::new();
    let mut unknown_in_file = std::collections::BTreeSet::new();
    for (idx, line) in lines.enumerate() {
        if line.is_empty() {
            continue;
        }
        let mut rec: Map<String, Value> = serde_json::from_str(line).map_err(|e| {
            Error::Invalid(format!("{path}, line {}: invalid record ({e})", idx + 2))
        })?;
        let kind = col
            .type_field
            .and_then(|f| rec.get(f))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let Some(order) = col.record(kind.as_deref()) else {
            // Unknown record variant from a newer release: skip and warn.
            unknown_in_file.insert(format!("type:{}", kind.unwrap_or_default()));
            continue;
        };
        let extra_keys: Vec<String> = rec
            .keys()
            .filter(|k| !order.fields.contains(&k.as_str()))
            .cloned()
            .collect();
        for key in extra_keys {
            rec.remove(&key);
            unknown_in_file.insert(key);
        }
        records_out.push(Value::Object(rec));
    }
    if !unknown_in_file.is_empty() {
        warnings
            .unknown_fields
            .insert(path.to_owned(), unknown_in_file.into_iter().collect());
    }
    super::layout::write_collection(col, FILE_VERSION, &header, &records_out)
}
