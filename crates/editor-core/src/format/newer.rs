//! Forward-compatibility loader for newer `.sparksmith` project trees.
//!
//! When a project tree carries `version == FILE_VERSION`,
//! `min_reader_version <= FILE_VERSION`, and no unsupported
//! `required_features`, [`super::tree::decode_tree`] performs strict canonical
//! validation. When a newer release adds optional fields (top-level or nested)
//! or extra files (whether at `version == FILE_VERSION` or a higher `version`,
//! provided `min_reader_version <= FILE_VERSION` and `required_features` are
//! all supported), [`decode_tree_compat`] recursively strips unknown fields
//! guided by the Rust types' JSON Schemas, preserves every stripped field and
//! extra file in [`PreservedNewer`], and reports [`LoadWarnings`] instead of
//! hard-refusing the file.
//!
//! If `min_reader_version > FILE_VERSION` or any unknown entry appears in
//! `required_features`, BOTH [`super::tree::decode_tree`] and
//! [`decode_tree_compat`] hard-refuse with [`Error::Unsupported`].
use super::files::{ASSET_FOLDER, FileBytes, FileSet};
use super::tree::{
    self, BoardManifestEntry, LoadMode, MANIFEST_PATH, check_manifest_requirements,
    decode_board_from_tree, is_passthrough_path, resolve_board_prefix,
};
use super::{EditorFile, FILE_VERSION, records};
use crate::diagnostics::{Error, Result};
use crate::ids::DefinitionKind;
use crate::library::Published;
use schemars::{JsonSchema, schema_for};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// One unknown JSON field stripped from a document or collection record during
/// forward-compatible loading.
#[derive(Clone, Debug, PartialEq)]
pub struct StrippedField {
    /// Tree-relative path of the file containing the field.
    pub path: String,
    /// RFC 6901 JSON Pointer inside the document or record line
    /// (e.g. `"/future_flag"` or `"/stackup/dielectrics/0/future_flag"`).
    pub pointer: String,
    /// Exact JSON value that was stripped.
    pub value: Value,
}

/// User-facing warnings produced when opening a tree written by a newer
/// version of Sparksmith or containing unknown optional fields/files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadWarnings {
    /// The format version declared in `sparksmith-project.json`.
    pub file_version: u32,
    /// Files present in the tree that this build does not recognise and kept
    /// untouched in [`PreservedNewer::extra_files`].
    pub unknown_files: Vec<String>,
    /// Unknown JSON fields (top-level names or nested JSON pointers) stripped
    /// when reading known documents or collection records, keyed by file path.
    pub unknown_fields: BTreeMap<String, Vec<String>>,
}

impl LoadWarnings {
    pub fn is_empty(&self) -> bool {
        self.file_version <= FILE_VERSION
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
/// warn before saving, open read-only / require Save As, or carry unknown
/// files forward without silently destroying newer data.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PreservedNewer {
    pub format_version: u32,
    pub extra_files: BTreeMap<String, FileBytes>,
    pub extra_manifest_fields: BTreeMap<String, Value>,
    pub stripped_fields: Vec<StrippedField>,
}

impl PreservedNewer {
    pub fn is_empty(&self) -> bool {
        self.format_version <= FILE_VERSION
            && self.extra_files.is_empty()
            && self.extra_manifest_fields.is_empty()
            && self.stripped_fields.is_empty()
    }

    /// Whether overwriting the original file would lose newer data, so UI/CLI
    /// callers should open read-only or require Save As before writing.
    pub fn requires_save_as_or_readonly(&self) -> bool {
        !self.is_empty()
    }
}

/// Result of [`decode_tree_compat`] / [`decode_board_compat`].
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedTree {
    pub file: EditorFile,
    pub warnings: LoadWarnings,
    pub preserved: PreservedNewer,
}

impl DecodedTree {
    /// Whether any newer-format files or fields were preserved on load.
    pub fn has_preserved_newer(&self) -> bool {
        !self.preserved.is_empty()
    }
}

/// Merge preserved extra files from a newer format into an encoded [`FileSet`]
/// without overwriting any entry produced by this build.
pub fn merge_preserved_newer(files: &mut FileSet, preserved: &PreservedNewer) -> Result<()> {
    for (path, bytes) in &preserved.extra_files {
        if files.get(path).is_none() {
            files.insert(path, bytes.clone())?;
        }
    }
    Ok(())
}

/// Decode the primary board of a project tree with forward-compatibility
/// fallback for newer optional fields and extra files.
pub fn decode_tree_compat(files: &FileSet, mode: LoadMode) -> Result<DecodedTree> {
    decode_board_compat(files, None, mode)
}

/// Decode a specific board of a project tree with forward-compatibility
/// fallback for newer optional fields and extra files.
///
/// Hard-refuses with [`Error::Unsupported`] whenever `min_reader_version >
/// FILE_VERSION` or `required_features` names any unsupported feature.
pub fn decode_board_compat(
    files: &FileSet,
    board_id: Option<&str>,
    mode: LoadMode,
) -> Result<DecodedTree> {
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
    if version < FILE_VERSION {
        return Err(Error::Unsupported(format!(
            "this file is format version {version}; this build of {} reads version {FILE_VERSION}",
            crate::product::NAME
        )));
    }

    let min_reader_version = match manifest_value.get("min_reader_version") {
        None => FILE_VERSION,
        Some(v) => {
            let n = v.as_u64().ok_or_else(|| {
                Error::Invalid(format!("{MANIFEST_PATH}: invalid min_reader_version"))
            })?;
            if n > u64::from(u32::MAX) {
                return Err(Error::Unsupported(format!(
                    "this file requires reader version {n}; this build of {} supports up to version {FILE_VERSION}",
                    crate::product::NAME
                )));
            }
            n as u32
        }
    };
    let required_features: Vec<String> = manifest_value
        .get("required_features")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    check_manifest_requirements(min_reader_version, &required_features)?;

    // Fast path at current version: try strict decode first. If it fails on an
    // unknown field or extra file, fall through to the schema-guided sanitizer.
    let strict_err = if version == FILE_VERSION {
        match decode_board_from_tree(files, board_id, mode) {
            Ok(file) => {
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
            Err(err @ Error::Unsupported(_)) => return Err(err),
            Err(err) => Some(err),
        }
    } else {
        None
    };

    let board_prefix = resolve_board_prefix_from_value(&manifest_value, board_id)?;

    let mut warnings = LoadWarnings {
        file_version: version,
        ..Default::default()
    };
    let mut preserved = PreservedNewer {
        format_version: version,
        ..Default::default()
    };

    let mut sanitized = FileSet::new();
    for (path, bytes) in files.iter() {
        if path.starts_with(ASSET_FOLDER) || is_passthrough_path(path, &board_prefix) {
            sanitized.insert(path, bytes.clone())?;
            continue;
        }
        if let Some((doc_layout, schema)) = match_document_layout_and_schema(path, &board_prefix) {
            let (rewritten, top_extras) = sanitize_document(
                path,
                bytes.as_slice(),
                doc_layout,
                &schema,
                &mut warnings,
                &mut preserved,
            )?;
            if path == MANIFEST_PATH {
                preserved.extra_manifest_fields = top_extras;
            }
            sanitized.insert_text(path, rewritten)?;
            continue;
        }
        if let Some((col_layout, schema)) = match_collection_layout_and_schema(path, &board_prefix)
        {
            let rewritten = sanitize_collection(
                path,
                bytes.as_slice(),
                col_layout,
                &schema,
                &mut warnings,
                &mut preserved,
            )?;
            sanitized.insert_text(path, rewritten)?;
            continue;
        }
        // Unknown file from a newer version: preserve it and warn.
        warnings.unknown_files.push(path.to_owned());
        preserved.extra_files.insert(path.to_owned(), bytes.clone());
    }

    match decode_board_from_tree(&sanitized, board_id, mode) {
        Ok(file) => Ok(DecodedTree {
            file,
            warnings,
            preserved,
        }),
        Err(err) => {
            // If we were at FILE_VERSION and nothing unknown was found, return
            // the original strict error so genuine corruption keeps its exact
            // message.
            if let Some(orig) = strict_err
                && warnings.is_empty()
                && preserved.is_empty()
            {
                return Err(orig);
            }
            Err(err)
        }
    }
}

fn resolve_board_prefix_from_value(
    manifest_value: &Value,
    board_id: Option<&str>,
) -> Result<String> {
    let mut entries = Vec::new();
    if let Some(arr) = manifest_value.get("boards").and_then(Value::as_array) {
        for item in arr {
            if let (Some(id), Some(name), Some(path)) = (
                item.get("id").and_then(Value::as_str),
                item.get("name").and_then(Value::as_str),
                item.get("path").and_then(Value::as_str),
            ) {
                entries.push(BoardManifestEntry {
                    id: id.to_owned(),
                    name: name.to_owned(),
                    path: path.to_owned(),
                });
            }
        }
    }
    resolve_board_prefix(&entries, board_id)
}

fn schema_value<T: JsonSchema>() -> Value {
    schema_for!(T).as_value().clone()
}

fn match_document_layout_and_schema(
    path: &str,
    board_prefix: &str,
) -> Option<(&'static records::DocumentLayout, Value)> {
    if path == MANIFEST_PATH {
        return Some((
            &records::PROJECT_MANIFEST,
            schema_value::<tree::ProjectManifest>(),
        ));
    }
    if path == records::DRAFTS_SETTINGS.path {
        return Some((
            &records::DRAFTS_SETTINGS,
            schema_value::<tree::DraftsDocument>(),
        ));
    }
    if let Some((kind, _, _)) = tree::parse_revision_path(path) {
        let schema = match kind {
            DefinitionKind::Component => {
                schema_value::<Published<crate::library::ComponentDefinition>>()
            }
            DefinitionKind::Symbol => schema_value::<Published<crate::library::SymbolDefinition>>(),
            DefinitionKind::Package => {
                schema_value::<Published<crate::library::PackageDefinition>>()
            }
            DefinitionKind::Footprint => {
                schema_value::<Published<crate::library::FootprintDefinition>>()
            }
            DefinitionKind::Binding => {
                schema_value::<Published<crate::library::BindingDefinition>>()
            }
            DefinitionKind::QuantityKind => {
                schema_value::<Published<crate::library::QuantityKind>>()
            }
            DefinitionKind::Field => schema_value::<Published<crate::library::FieldDefinition>>(),
            DefinitionKind::Part => schema_value::<Published<crate::library::PartDefinition>>(),
            DefinitionKind::Model => schema_value::<Published<crate::library::ModelDefinition>>(),
            DefinitionKind::PackageRow => {
                schema_value::<Published<crate::library::PackageRowDefinition>>()
            }
        };
        return Some((&records::LIBRARY_REVISION, schema));
    }
    if tree::parse_draft_path(path).is_some() {
        return Some((
            &records::DRAFT_ITEM,
            schema_value::<crate::library::drafts::Draft>(),
        ));
    }
    let rel = path.strip_prefix(board_prefix)?.strip_prefix('/')?;
    match rel {
        p if p == records::PROPERTIES.path => Some((
            &records::PROPERTIES,
            schema_value::<crate::model::ProjectProperties>(),
        )),
        p if p == records::SHEETS.path => {
            Some((&records::SHEETS, schema_value::<tree::SheetsDocument>()))
        }
        p if p == records::BOARD.path => {
            Some((&records::BOARD, schema_value::<tree::BoardDocument>()))
        }
        p if p == records::DIMENSIONS.path => Some((
            &records::DIMENSIONS,
            schema_value::<tree::DimensionsDocument>(),
        )),
        p if p == records::FLOORPLAN.path => Some((
            &records::FLOORPLAN,
            schema_value::<crate::model::Floorplan>(),
        )),
        p if p == records::INTERFACE_META.path => Some((
            &records::INTERFACE_META,
            schema_value::<tree::InterfaceMeta>(),
        )),
        p if p == records::PANEL.path => Some((
            &records::PANEL,
            schema_value::<crate::model::panel::PanelSpec>(),
        )),
        p if p == records::VARIANTS.path => Some((
            &records::VARIANTS,
            schema_value::<crate::model::AssemblyVariants>(),
        )),
        p if p == records::IMPORT_REVIEW.path => Some((
            &records::IMPORT_REVIEW,
            schema_value::<tree::ImportReviewDocument>(),
        )),
        p if p == records::RULES.path => {
            Some((&records::RULES, schema_value::<tree::StoredRules>()))
        }
        p if p == records::RULE_PROFILE.path => Some((
            &records::RULE_PROFILE,
            schema_value::<tree::StoredProfile>(),
        )),
        _ => None,
    }
}

fn match_collection_layout_and_schema(
    path: &str,
    board_prefix: &str,
) -> Option<(&'static records::Collection, Value)> {
    match path {
        p if p == records::LIBRARY_ORIGINS.path => {
            return Some((
                &records::LIBRARY_ORIGINS,
                schema_value::<crate::library::bundle::OriginRecord>(),
            ));
        }
        p if p == records::LIBRARY_ASSETS.path => {
            return Some((
                &records::LIBRARY_ASSETS,
                schema_value::<tree::AssetIndexRecord>(),
            ));
        }
        p if p == records::LIBRARY_GENERATED.path => {
            return Some((
                &records::LIBRARY_GENERATED,
                schema_value::<crate::library::generated::GeneratedPart>(),
            ));
        }
        p if p == records::LIBRARY_REVIEWS.path => {
            return Some((
                &records::LIBRARY_REVIEWS,
                schema_value::<crate::library::pinout::PublishedReview>(),
            ));
        }
        _ => {}
    }
    let rel = path.strip_prefix(board_prefix)?.strip_prefix('/')?;
    if rel.starts_with("schematic/sheet-") && rel.ends_with(".jsonl") {
        return Some((&records::SHEET, schema_value::<tree::SheetRecord>()));
    }
    match rel {
        p if p == records::INSTANCES.path => Some((
            &records::INSTANCES,
            schema_value::<crate::model::ComponentInstance>(),
        )),
        p if p == records::OCCURRENCE_PARTS.path => Some((
            &records::OCCURRENCE_PARTS,
            schema_value::<crate::model::sheet::PhysicalPart>(),
        )),
        p if p == records::NETS.path => Some((&records::NETS, schema_value::<crate::model::Net>())),
        p if p == records::SHEET_USES.path => Some((
            &records::SHEET_USES,
            schema_value::<crate::model::sheet::SheetUse>(),
        )),
        p if p == records::SHEET_LOCALS.path => Some((
            &records::SHEET_LOCALS,
            schema_value::<crate::model::ComponentInstance>(),
        )),
        p if p == records::HARNESSES.path => Some((
            &records::HARNESSES,
            schema_value::<crate::model::sheet::HarnessDefinition>(),
        )),
        p if p == records::PLACEMENTS.path => Some((
            &records::PLACEMENTS,
            schema_value::<crate::model::Placement>(),
        )),
        p if p == records::TRACKS.path => {
            Some((&records::TRACKS, schema_value::<crate::model::Track>()))
        }
        p if p == records::VIAS.path => Some((&records::VIAS, schema_value::<crate::model::Via>())),
        p if p == records::FILLS.path => {
            Some((&records::FILLS, schema_value::<crate::model::Fill>()))
        }
        p if p == records::KEEPOUTS.path => {
            Some((&records::KEEPOUTS, schema_value::<crate::model::Keepout>()))
        }
        p if p == records::BLOCKS.path => {
            Some((&records::BLOCKS, schema_value::<crate::model::Block>()))
        }
        p if p == records::BOARD_TEXTS.path => Some((
            &records::BOARD_TEXTS,
            schema_value::<crate::model::BoardText>(),
        )),
        p if p == records::MODEL_TRACES.path => Some((
            &records::MODEL_TRACES,
            schema_value::<crate::model::dimension::ModelTrace>(),
        )),
        p if p == records::INTERFACE_DATUMS.path => Some((
            &records::INTERFACE_DATUMS,
            schema_value::<crate::model::interface::InterfaceDatum>(),
        )),
        p if p == records::ASSEMBLY_LINKS.path => Some((
            &records::ASSEMBLY_LINKS,
            schema_value::<tree::StoredAssemblyLink>(),
        )),
        p if p == records::WAIVERS.path => Some((
            &records::WAIVERS,
            schema_value::<crate::model::production::Waiver>(),
        )),
        _ => None,
    }
}

fn sanitize_document(
    path: &str,
    bytes: &[u8],
    doc: &records::DocumentLayout,
    root_schema: &Value,
    warnings: &mut LoadWarnings,
    preserved: &mut PreservedNewer,
) -> Result<(Vec<u8>, BTreeMap<String, Value>)> {
    let mut obj: Map<String, Value> = serde_json::from_slice(bytes)
        .map_err(|e| Error::Invalid(format!("{path}: invalid JSON document ({e})")))?;
    obj.remove("format");
    obj.remove("version");

    let mut top_extras = BTreeMap::new();
    let mut warning_entries: BTreeSet<String> = BTreeSet::new();

    // 1. Strip unknown top-level keys according to DocumentLayout.fields.
    let unknown_top: Vec<String> = obj
        .keys()
        .filter(|k| !doc.fields.contains(&k.as_str()))
        .cloned()
        .collect();
    for key in unknown_top {
        if let Some(val) = obj.remove(&key) {
            let pointer = format!("/{}", escape_pointer(&key));
            preserved.stripped_fields.push(StrippedField {
                path: path.to_owned(),
                pointer,
                value: val.clone(),
            });
            top_extras.insert(key.clone(), val);
            warning_entries.insert(key);
        }
    }

    // 2. Recursively strip unknown nested fields using the Rust type's JSON Schema.
    let mut val = Value::Object(obj);
    let mut nested_stripped = Vec::new();
    strip_unknown_by_schema(
        &mut val,
        root_schema,
        root_schema,
        "",
        0,
        &mut nested_stripped,
    );
    for (pointer, stripped_val) in nested_stripped {
        warning_entries.insert(pointer.clone());
        preserved.stripped_fields.push(StrippedField {
            path: path.to_owned(),
            pointer,
            value: stripped_val,
        });
    }

    if !warning_entries.is_empty() {
        warnings
            .unknown_fields
            .insert(path.to_owned(), warning_entries.into_iter().collect());
    }
    let out = super::layout::write_document(doc, FILE_VERSION, &val)?;
    Ok((out, top_extras))
}

fn sanitize_collection(
    path: &str,
    bytes: &[u8],
    col: &records::Collection,
    root_schema: &Value,
    warnings: &mut LoadWarnings,
    preserved: &mut PreservedNewer,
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
    let mut unknown_in_file = BTreeSet::new();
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
            // Unknown record variant from a newer release: preserve and warn.
            let tag = format!("type:{}", kind.unwrap_or_default());
            unknown_in_file.insert(tag);
            preserved.stripped_fields.push(StrippedField {
                path: path.to_owned(),
                pointer: format!("/records/{idx}"),
                value: Value::Object(rec),
            });
            continue;
        };
        let extra_keys: Vec<String> = rec
            .keys()
            .filter(|k| !order.fields.contains(&k.as_str()))
            .cloned()
            .collect();
        for key in extra_keys {
            if let Some(val) = rec.remove(&key) {
                unknown_in_file.insert(key.clone());
                preserved.stripped_fields.push(StrippedField {
                    path: path.to_owned(),
                    pointer: format!("/records/{idx}/{}", escape_pointer(&key)),
                    value: val,
                });
            }
        }
        let mut rec_val = Value::Object(rec);
        let mut nested = Vec::new();
        let prefix = format!("/records/{idx}");
        strip_unknown_by_schema(
            &mut rec_val,
            root_schema,
            root_schema,
            &prefix,
            0,
            &mut nested,
        );
        for (pointer, stripped_val) in nested {
            unknown_in_file.insert(pointer.clone());
            preserved.stripped_fields.push(StrippedField {
                path: path.to_owned(),
                pointer,
                value: stripped_val,
            });
        }
        records_out.push(rec_val);
    }
    if !unknown_in_file.is_empty() {
        warnings
            .unknown_fields
            .insert(path.to_owned(), unknown_in_file.into_iter().collect());
    }
    super::layout::write_collection(col, FILE_VERSION, &header, &records_out)
}

// ---------------------------------------------------------------------------
// Schema-guided recursive unknown-field stripper (JSON Schema 2020-12)
// ---------------------------------------------------------------------------

const MAX_SCHEMA_DEPTH: usize = 64;

fn escape_pointer(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}

fn resolve_ref<'a>(schema: &'a Value, root: &'a Value, depth: usize) -> &'a Value {
    if depth > MAX_SCHEMA_DEPTH {
        return schema;
    }
    if let Some(ref_str) = schema.get("$ref").and_then(Value::as_str)
        && let Some(def_name) = ref_str
            .strip_prefix("#/$defs/")
            .or_else(|| ref_str.strip_prefix("#/definitions/"))
    {
        let defs = root.get("$defs").or_else(|| root.get("definitions"));
        if let Some(target) = defs.and_then(|d| d.get(def_name)) {
            return resolve_ref(target, root, depth + 1);
        }
    }
    schema
}

fn strip_unknown_by_schema(
    value: &mut Value,
    schema: &Value,
    root: &Value,
    pointer: &str,
    depth: usize,
    stripped: &mut Vec<(String, Value)>,
) {
    if depth > MAX_SCHEMA_DEPTH {
        return;
    }
    let schema = resolve_ref(schema, root, depth);
    let Some(schema_obj) = schema.as_object() else {
        return;
    };

    // Handle oneOf / anyOf (enums and Option<T>).
    if let Some(branches) = schema_obj
        .get("oneOf")
        .or_else(|| schema_obj.get("anyOf"))
        .and_then(Value::as_array)
    {
        if let Some(branch) = pick_branch(value, branches, root, depth) {
            strip_unknown_by_schema(value, branch, root, pointer, depth + 1, stripped);
        }
        return;
    }

    // Handle allOf by checking merged properties or single sub-schema.
    if let Some(all_of) = schema_obj.get("allOf").and_then(Value::as_array)
        && !all_of.is_empty()
    {
        if all_of.len() == 1 {
            strip_unknown_by_schema(value, &all_of[0], root, pointer, depth + 1, stripped);
            return;
        }
        // Merge properties across allOf branches when value is an object.
        if let Value::Object(map) = value {
            let mut merged_props: BTreeMap<String, &Value> = BTreeMap::new();
            let mut open = false;
            for sub in all_of {
                let resolved = resolve_ref(sub, root, depth + 1);
                if let Some(sub_obj) = resolved.as_object() {
                    if sub_obj.get("additionalProperties") == Some(&Value::Bool(true))
                        || sub_obj
                            .get("additionalProperties")
                            .is_some_and(Value::is_object)
                    {
                        open = true;
                    }
                    if let Some(props) = sub_obj.get("properties").and_then(Value::as_object) {
                        for (k, v) in props {
                            merged_props.insert(k.clone(), v);
                        }
                    }
                }
            }
            if !merged_props.is_empty() && !open {
                let unknown: Vec<String> = map
                    .keys()
                    .filter(|k| !merged_props.contains_key(k.as_str()))
                    .cloned()
                    .collect();
                for k in unknown {
                    if let Some(v) = map.remove(&k) {
                        stripped.push((format!("{pointer}/{}", escape_pointer(&k)), v));
                    }
                }
            }
            for (k, v) in map.iter_mut() {
                if let Some(prop_schema) = merged_props.get(k.as_str()) {
                    let child_ptr = format!("{pointer}/{}", escape_pointer(k));
                    strip_unknown_by_schema(v, prop_schema, root, &child_ptr, depth + 1, stripped);
                }
            }
        }
        return;
    }

    match value {
        Value::Object(map) => {
            let props = schema_obj.get("properties").and_then(Value::as_object);
            let additional = schema_obj.get("additionalProperties");
            let additional_is_open =
                matches!(additional, Some(Value::Bool(true)) | Some(Value::Object(_)));

            if let Some(props) = props {
                if !additional_is_open {
                    let unknown: Vec<String> = map
                        .keys()
                        .filter(|k| !props.contains_key(k.as_str()))
                        .cloned()
                        .collect();
                    for k in unknown {
                        if let Some(v) = map.remove(&k) {
                            stripped.push((format!("{pointer}/{}", escape_pointer(&k)), v));
                        }
                    }
                }
                for (k, v) in map.iter_mut() {
                    let child_ptr = format!("{pointer}/{}", escape_pointer(k));
                    if let Some(prop_schema) = props.get(k.as_str()) {
                        strip_unknown_by_schema(
                            v,
                            prop_schema,
                            root,
                            &child_ptr,
                            depth + 1,
                            stripped,
                        );
                    } else if let Some(add_schema) = additional.filter(|a| a.is_object()) {
                        strip_unknown_by_schema(
                            v,
                            add_schema,
                            root,
                            &child_ptr,
                            depth + 1,
                            stripped,
                        );
                    }
                }
            } else if let Some(add_schema) = additional.filter(|a| a.is_object()) {
                for (k, v) in map.iter_mut() {
                    let child_ptr = format!("{pointer}/{}", escape_pointer(k));
                    strip_unknown_by_schema(v, add_schema, root, &child_ptr, depth + 1, stripped);
                }
            }
        }
        Value::Array(items) => {
            if let Some(prefix_items) = schema_obj.get("prefixItems").and_then(Value::as_array) {
                for (idx, item) in items.iter_mut().enumerate() {
                    if let Some(item_schema) = prefix_items.get(idx) {
                        let child_ptr = format!("{pointer}/{idx}");
                        strip_unknown_by_schema(
                            item,
                            item_schema,
                            root,
                            &child_ptr,
                            depth + 1,
                            stripped,
                        );
                    }
                }
            } else if let Some(item_schema) = schema_obj.get("items") {
                for (idx, item) in items.iter_mut().enumerate() {
                    let child_ptr = format!("{pointer}/{idx}");
                    strip_unknown_by_schema(
                        item,
                        item_schema,
                        root,
                        &child_ptr,
                        depth + 1,
                        stripped,
                    );
                }
            }
        }
        _ => {}
    }
}

fn pick_branch<'a>(
    value: &Value,
    branches: &'a [Value],
    root: &'a Value,
    depth: usize,
) -> Option<&'a Value> {
    if value.is_null() {
        return None;
    }
    let resolved: Vec<&'a Value> = branches
        .iter()
        .map(|b| resolve_ref(b, root, depth + 1))
        .filter(|b| !is_null_schema(b))
        .collect();
    if resolved.is_empty() {
        return None;
    }
    if resolved.len() == 1 {
        return Some(resolved[0]);
    }
    match value {
        Value::Object(map) => {
            // 1. Internally tagged enum: match branch where a property has const/enum matching value[prop].
            for branch in &resolved {
                if let Some(props) = branch.get("properties").and_then(Value::as_object) {
                    let mut matched_tag = false;
                    let mut tag_conflict = false;
                    for (k, prop_schema) in props {
                        if let Some(expected) = const_string(prop_schema) {
                            match map.get(k).and_then(Value::as_str) {
                                Some(actual) if actual == expected => matched_tag = true,
                                _ => tag_conflict = true,
                            }
                        }
                    }
                    if matched_tag && !tag_conflict {
                        return Some(branch);
                    }
                }
            }
            // 2. Externally tagged enum: single-key object matching a branch's required property.
            if map.len() == 1
                && let Some(only_key) = map.keys().next()
            {
                for branch in &resolved {
                    if branch
                        .get("properties")
                        .and_then(Value::as_object)
                        .is_some_and(|p| p.contains_key(only_key) && p.len() == 1)
                    {
                        return Some(branch);
                    }
                }
            }
            // 3. Best overlap on object branches.
            resolved
                .into_iter()
                .filter(|b| schema_accepts_object(b))
                .max_by_key(|b| {
                    b.get("properties")
                        .and_then(Value::as_object)
                        .map_or(0usize, |p| {
                            map.keys().filter(|k| p.contains_key(*k)).count()
                        })
                })
        }
        Value::Array(_) => resolved.into_iter().find(|b| schema_accepts_array(b)),
        _ => None,
    }
}

fn is_null_schema(schema: &Value) -> bool {
    schema.get("type").and_then(Value::as_str) == Some("null")
}

fn const_string(schema: &Value) -> Option<&str> {
    if let Some(s) = schema.get("const").and_then(Value::as_str) {
        return Some(s);
    }
    if let Some(arr) = schema.get("enum").and_then(Value::as_array)
        && arr.len() == 1
    {
        return arr[0].as_str();
    }
    None
}

fn schema_accepts_object(schema: &Value) -> bool {
    match schema.get("type") {
        Some(Value::String(t)) => t == "object",
        Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some("object")),
        None => schema.get("properties").is_some() || schema.get("additionalProperties").is_some(),
        _ => false,
    }
}

fn schema_accepts_array(schema: &Value) -> bool {
    match schema.get("type") {
        Some(Value::String(t)) => t == "array",
        Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some("array")),
        None => schema.get("items").is_some() || schema.get("prefixItems").is_some(),
        _ => false,
    }
}
