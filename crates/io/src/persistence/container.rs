//! The `.sparksmith` ZIP container (slice F3, `docs/file-format.md`).
//!
//! A container holds the exact project tree produced by
//! [`sparksmith_core::format::encode_tree`]:
//! - `sparksmith-project.json`, `properties.json`, `boards/main/**`,
//!   `rules/*`, `library/*`, `drafts/*`
//! - optional `assemblies/*.json`, `mechanical/*.sc`, and disposable
//!   `cache/thumbnail.{json,png}` (excluded from `FileSet::digest`)
//! - `assets/sha256/<hash>`: the raw bytes of each packed asset
//! - in a recovery snapshot only, `recovery.json`: the recovery metadata
//!
//! Entries are written in UTF-8 byte-sorted path order with fixed `1980-01-01`
//! timestamps, `0644` permissions and `Unix` host system so unchanged re-saves
//! are byte-for-byte deterministic across platforms. On re-save over an
//! existing ZIP container, unchanged packed assets under `assets/sha256/` are
//! raw-copied without decompression or re-deflation. Legacy `project.json`
//! containers and any unknown, duplicate, directory, link or encrypted entries
//! are refused by name. Every read is bounded by the format limits measured on
//! actual decompressed bytes.
use super::{DiskIdentity, ProjectThumbnail, THUMBNAIL_JSON_PATH, THUMBNAIL_PNG_PATH};
use crate::{Error, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sparksmith_core::format::files::{
    FileBytes, FileKind, FileSet, MAX_COLLECTION_BYTES, MAX_DOCUMENT_BYTES, file_kind,
};
use sparksmith_core::format::{
    self, CONTAINER_ASSET_PREFIX, CONTAINER_DOCUMENT, CONTAINER_MAX_ASSET_BYTES,
    CONTAINER_MAX_BYTES, CONTAINER_MAX_DOCUMENT_BYTES, CONTAINER_MAX_ENTRIES,
    CONTAINER_MAX_RECOVERY_BYTES, CONTAINER_RECOVERY, DecodedTree, EditorFile, LoadMode,
    MANIFEST_PATH, MultiBoardFile,
};
use sparksmith_core::ids::ContentHash;
use sparksmith_core::library::bundle::AssetBytes;
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::Path;
use zip::read::{ArchiveOffset, Config as ZipReadConfig};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

/// The first bytes of a ZIP local file header.
const ZIP_MAGIC: &[u8; 4] = b"PK\x03\x04";

/// Read and validate a project container.
pub fn read_container(path: &Path) -> Result<EditorFile> {
    Ok(read(path, Role::Project, Load::Everything)?.file)
}

/// Read and validate a project container directly from in-memory bytes without
/// touching the filesystem (used for decrypted E2EE Hub revisions so plaintext
/// never lands in a shared temp directory).
pub fn read_container_bytes(bytes: &[u8]) -> Result<EditorFile> {
    let length = u64::try_from(bytes.len()).map_err(|_| {
        Error::TooLarge(format!(
            "project container exceeds {} MiB",
            CONTAINER_MAX_BYTES / (1024 * 1024)
        ))
    })?;
    Ok(read_reader(
        std::io::Cursor::new(bytes),
        length,
        Role::Project,
        Load::Everything,
    )?
    .file)
}

/// Read and validate ALL boards of a multi-board `.sparksmith` ZIP container.
pub fn read_multi_board_container(path: &Path) -> Result<MultiBoardFile> {
    Ok(read_multi_board_file(File::open(path)?, Role::Project, Load::Everything)?.multi)
}

/// [`read_multi_board_container`] from a file already open.
pub(crate) fn read_multi_board_open(file: File) -> Result<MultiBoardFile> {
    Ok(read_multi_board_file(file, Role::Project, Load::Everything)?.multi)
}

/// Read a project container with forward-compatibility fallback
/// (`decode_tree_compat`), preserving newer fields/files and returning warnings
/// instead of refusing newer format versions or `format_pending` tags.
pub fn read_container_compat(path: &Path) -> Result<DecodedTree> {
    read_file_compat(File::open(path)?)
}

/// [`read_container`] without making its generated parts again
/// ([`Load::Unverified`]).
pub(crate) fn read_unverified(path: &Path) -> Result<EditorFile> {
    Ok(read(path, Role::Project, Load::Unverified)?.file)
}

/// [`read_container`] from a file already open.
pub(crate) fn read_open(file: File) -> Result<EditorFile> {
    Ok(read_file(file, Role::Project, Load::Everything)?.file)
}

/// [`read_container_compat`] from a file already open.
pub(crate) fn read_open_compat(file: File) -> Result<DecodedTree> {
    read_file_compat(file)
}

/// Read disposable `cache/thumbnail.{json,png}` from an F3 ZIP container using
/// seekable central-directory lookup (without decompressing the whole project).
pub(crate) fn read_thumbnail(path: &Path) -> Result<Option<ProjectThumbnail>> {
    let mut archive = open_verified_archive(File::open(path)?)?;
    let json_bytes = read_optional_cache_entry(&mut archive, THUMBNAIL_JSON_PATH)?;
    let png_bytes = read_optional_cache_entry(&mut archive, THUMBNAIL_PNG_PATH)?;
    match (json_bytes, png_bytes) {
        (Some(metadata_json), Some(png_bytes)) => Ok(Some(ProjectThumbnail {
            metadata_json,
            png_bytes,
        })),
        (None, None) => Ok(None),
        _ => Ok(None),
    }
}

/// Atomically write or update `cache/thumbnail.{json,png}` inside an existing
/// F3 ZIP container, raw-copying every other entry without re-deflation.
pub(crate) fn write_thumbnail(path: &Path, thumbnail: &ProjectThumbnail) -> Result<DiskIdentity> {
    validate_thumbnail_bounds(thumbnail)?;
    let mut existing = open_verified_archive(File::open(path)?)?;
    let mut names: Vec<String> = Vec::with_capacity(existing.len());
    for i in 0..existing.len() {
        let entry = existing.by_index(i).map_err(malformed)?;
        let name = entry.name().map_err(malformed)?.into_owned();
        if name != THUMBNAIL_JSON_PATH && name != THUMBNAIL_PNG_PATH {
            names.push(name);
        }
    }
    names.sort();
    let total_entries = names.len().saturating_add(2);
    if total_entries > CONTAINER_MAX_ENTRIES {
        return Err(Error::TooLarge(format!(
            "project container would hold more than {CONTAINER_MAX_ENTRIES} entries"
        )));
    }

    let staged = super::staged_with(path, super::Access::Shared, |target| {
        let mut zip = ZipWriter::new(target);
        let deflated = options(CompressionMethod::Deflated);
        let stored = options(CompressionMethod::Stored);
        let cache_entries: [(&str, &[u8], SimpleFileOptions); 2] = [
            (THUMBNAIL_JSON_PATH, &thumbnail.metadata_json, deflated),
            (THUMBNAIL_PNG_PATH, &thumbnail.png_bytes, stored),
        ];
        let mut cache_idx = 0usize;
        for name in &names {
            while cache_idx < cache_entries.len() && cache_entries[cache_idx].0 < name.as_str() {
                let (cpath, cbytes, copts) = cache_entries[cache_idx];
                zip.start_file(cpath, copts).map_err(malformed)?;
                zip.write_all(cbytes)?;
                cache_idx += 1;
            }
            let entry = existing.by_name(name).map_err(malformed)?;
            zip.raw_copy_file(entry).map_err(malformed)?;
        }
        while cache_idx < cache_entries.len() {
            let (cpath, cbytes, copts) = cache_entries[cache_idx];
            zip.start_file(cpath, copts).map_err(malformed)?;
            zip.write_all(cbytes)?;
            cache_idx += 1;
        }
        zip.finish().map_err(malformed)?;
        Ok(())
    })?;
    drop(existing);
    super::replace_checked(staged, path, None)
}

pub(crate) fn validate_thumbnail_bounds(thumbnail: &ProjectThumbnail) -> Result<()> {
    if thumbnail.metadata_json.len() > MAX_DOCUMENT_BYTES {
        return Err(Error::TooLarge(format!(
            "{THUMBNAIL_JSON_PATH} exceeds {MAX_DOCUMENT_BYTES} bytes"
        )));
    }
    if thumbnail.png_bytes.len() > MAX_DOCUMENT_BYTES {
        return Err(Error::TooLarge(format!(
            "{THUMBNAIL_PNG_PATH} exceeds {MAX_DOCUMENT_BYTES} bytes"
        )));
    }
    Ok(())
}

fn read_optional_cache_entry(
    archive: &mut ZipArchive<File>,
    name: &str,
) -> Result<Option<Vec<u8>>> {
    let mut entry = match archive.by_name(name) {
        Ok(entry) => entry,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(err) => return Err(malformed(err)),
    };
    if entry.is_dir() || entry.is_symlink() || entry.encrypted() {
        return Err(entry_error(name, "is not a readable cache file"));
    }
    let limit = MAX_DOCUMENT_BYTES as u64;
    if entry.size() > limit {
        return Err(Error::TooLarge(format!(
            "container entry {name} exceeds {limit} bytes"
        )));
    }
    Ok(Some(read_bounded(&mut entry, limit, name)?))
}

/// Encode `file` (tree + assets as raw entries) and atomically replace `path`.
pub fn write_container(path: &Path, file: &EditorFile) -> Result<()> {
    write(path, file, None, Method::Deflated)
}

/// Encode ALL boards of `multi` and atomically replace `path`.
pub fn write_multi_board_container(path: &Path, multi: &MultiBoardFile) -> Result<()> {
    write_multi_board(path, multi, None, Method::Deflated)
}

/// Encode `file` and replace `path` while it holds `expected`
/// ([`super::save_project`]).
pub(crate) fn save_container(
    path: &Path,
    file: &EditorFile,
    expected: Option<super::DiskIdentity>,
) -> Result<super::DiskIdentity> {
    super::replace_checked(stage(path, file, expected)?, path, expected)
}

/// Encode ALL boards of `multi` and replace `path` while it holds `expected`.
pub(crate) fn save_multi_board_container(
    path: &Path,
    multi: &MultiBoardFile,
    expected: Option<super::DiskIdentity>,
) -> Result<super::DiskIdentity> {
    super::replace_checked(stage_multi_board(path, multi, expected)?, path, expected)
}

#[derive(Deserialize)]
struct ManifestIdentity {
    #[serde(default)]
    project_id: Option<String>,
}

/// Read `project_id` from an existing ZIP archive's `sparksmith-project.json`.
/// Returns `None` if the manifest is missing, oversized, or unparseable;
/// returns `Some(project_id)` when a valid manifest was parsed.
fn existing_archive_project_id(archive: &mut ZipArchive<File>) -> Option<Option<String>> {
    let mut entry = archive.by_name(MANIFEST_PATH).ok()?;
    if entry.is_dir() || entry.is_symlink() || entry.encrypted() {
        return None;
    }
    let limit = MAX_DOCUMENT_BYTES as u64;
    if entry.size() > limit {
        return None;
    }
    let bytes = read_bounded(&mut entry, limit, MANIFEST_PATH).ok()?;
    let manifest: ManifestIdentity = serde_json::from_slice(&bytes).ok()?;
    Some(manifest.project_id)
}

/// Whether an in-place save over an existing project at the same path may
/// preserve entries not emitted by the current `FileSet` (`boards/<other>/*`,
/// `assemblies/*`, `mechanical/*`, `cache/*`).
///
/// Save As (`expected.is_none()`) never grafts sibling entries from whatever
/// unrelated project previously sat at `path`. When `expected.is_some()`,
/// sibling entries are preserved only if the existing manifest's `project_id`
/// matches the file being saved (or the existing manifest had no `project_id`
/// yet, as for pre-first-save files opened directly from disk).
pub(super) fn same_project_for_preservation(
    existing_manifest_id: Option<Option<&str>>,
    saving_project_id: Option<&str>,
    expected: Option<DiskIdentity>,
) -> bool {
    if expected.is_none() {
        return false;
    }
    let Some(existing_id) = existing_manifest_id else {
        return false;
    };
    match (existing_id, saving_project_id) {
        (Some(a), Some(b)) => a == b,
        (None, _) => true,
        (Some(_), None) => false,
    }
}

/// Encode `file` in a temporary file beside `path`, raw-copying unchanged
/// packed assets when `path` is already a valid `.sparksmith` ZIP container,
/// and preserving sibling container sections only when `expected.is_some()` and
/// the existing archive belongs to the same project.
pub(crate) fn stage(
    path: &Path,
    file: &EditorFile,
    expected: Option<super::DiskIdentity>,
) -> Result<tempfile::NamedTempFile> {
    let tree = format::encode_tree(file)?;
    let active_board_prefix = format::active_board_prefix(file);
    check_total(&tree, None)?;
    let mut existing = try_open_existing_archive(path);
    let preserve = {
        let existing_id = existing.as_mut().and_then(existing_archive_project_id);
        if same_project_for_preservation(
            existing_id.as_ref().map(|o| o.as_deref()),
            file.project.production.project_id.as_deref(),
            expected,
        ) {
            PreserveMode::SingleBoard(active_board_prefix)
        } else {
            PreserveMode::None
        }
    };
    super::staged_with(path, super::Access::Shared, |target| {
        fill_reusing_mode(
            target,
            &tree,
            preserve,
            None,
            Method::Deflated,
            existing.as_mut(),
        )
        .map(|_| ())
    })
}

/// Encode ALL boards of `multi` in a temporary file beside `path`, raw-copying
/// unchanged packed assets and preserving disposable `cache/*` entries only for
/// same-project in-place saves while removing any deleted or renamed boards.
pub(crate) fn stage_multi_board(
    path: &Path,
    multi: &MultiBoardFile,
    expected: Option<super::DiskIdentity>,
) -> Result<tempfile::NamedTempFile> {
    let tree = format::encode_multi_board_tree(multi)?;
    check_total(&tree, None)?;
    let mut existing = try_open_existing_archive(path);
    let preserve = {
        let existing_id = existing.as_mut().and_then(existing_archive_project_id);
        if same_project_for_preservation(
            existing_id.as_ref().map(|o| o.as_deref()),
            multi.project_id.as_deref(),
            expected,
        ) {
            PreserveMode::CompleteTree
        } else {
            PreserveMode::None
        }
    };
    super::staged_with(path, super::Access::Shared, |target| {
        fill_reusing_mode(
            target,
            &tree,
            preserve,
            None,
            Method::Deflated,
            existing.as_mut(),
        )
        .map(|_| ())
    })
}

/// Encode `file` and create a container without replacing an existing file.
pub fn create_container(path: &Path, file: &EditorFile) -> Result<()> {
    write_with_mode(path, file, None, Method::Deflated, false)
}

/// Whether a container is a project or a recovery snapshot, which holds
/// one more entry.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Project,
    Recovery,
}

/// How much of a container to read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Load {
    /// Every entry, every asset hash checked, the whole file validated.
    Everything,
    /// [`Load::Everything`] but its generated parts are not made again and
    /// compared: only for [`crate::generated::regenerate`], which makes
    /// them again itself and re-reads what it wrote with the check on.
    Unverified,
    /// The text tree and metadata only, for listings: asset entries are
    /// checked by name and declared size but not read, and the document is
    /// parsed but not validated. Its packed assets keep empty bytes.
    Summary,
}

/// How asset entries are compressed. Text entries are always deflated.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Method {
    Deflated,
    /// Recovery snapshots store assets, so frequent snapshots stay cheap.
    Stored,
}

pub(crate) struct Contents {
    pub file: EditorFile,
    /// The `recovery.json` bytes of a recovery snapshot.
    pub recovery: Option<Vec<u8>>,
    /// A recovery listing sees these exact metadata and text-tree bytes. The
    /// text tree names every asset by its content hash in `library/assets.jsonl`.
    pub recovery_identity: Option<ContentHash>,
    /// Bytes decompressed while reading.
    pub read_bytes: u64,
}

pub(crate) struct MultiBoardContents {
    pub multi: MultiBoardFile,
    pub recovery: Option<Vec<u8>>,
    pub recovery_identity: Option<ContentHash>,
}

pub(crate) fn read(path: &Path, role: Role, load: Load) -> Result<Contents> {
    read_file(File::open(path)?, role, load)
}

fn open_verified_archive(file: File) -> Result<ZipArchive<File>> {
    let length = file.metadata()?.len();
    open_verified_archive_reader(file, length)
}

fn open_verified_archive_reader<R: Read + Seek>(
    mut reader: R,
    length: u64,
) -> Result<ZipArchive<R>> {
    if length > CONTAINER_MAX_BYTES {
        return Err(Error::TooLarge(format!(
            "project container exceeds {} MiB",
            CONTAINER_MAX_BYTES / (1024 * 1024)
        )));
    }
    let mut magic = Vec::with_capacity(ZIP_MAGIC.len());
    (&mut reader)
        .take(ZIP_MAGIC.len() as u64)
        .read_to_end(&mut magic)?;
    if magic != ZIP_MAGIC {
        return Err(Error::Invalid(
            concat!(
                "container.format: not a ",
                sparksmith_core::product_name!(),
                " project container (a .sparksmith file is a ZIP archive or folder holding sparksmith-project.json)"
            )
            .into(),
        ));
    }
    reader.rewind()?;
    let config = ZipReadConfig {
        archive_offset: ArchiveOffset::Known(0),
    };
    let archive = ZipArchive::with_config(config, reader).map_err(malformed)?;
    if archive.len() > CONTAINER_MAX_ENTRIES {
        return Err(Error::TooLarge(format!(
            "project container holds more than {CONTAINER_MAX_ENTRIES} entries"
        )));
    }
    if archive.has_duplicate_names() {
        return Err(Error::Invalid(
            "container.entry: the container names one entry twice".into(),
        ));
    }
    Ok(archive)
}

fn try_open_existing_archive(path: &Path) -> Option<ZipArchive<File>> {
    let file = File::open(path).ok()?;
    open_verified_archive(file).ok()
}

struct ReadRawTree {
    tree: FileSet,
    recovery: Option<Vec<u8>>,
    declared_assets: BTreeSet<ContentHash>,
    mismatch: Option<(String, ContentHash, ContentHash)>,
    read_bytes: u64,
}

fn read_raw_tree(file: File, role: Role, load: Load) -> Result<ReadRawTree> {
    let length = file.metadata()?.len();
    read_raw_tree_reader(file, length, role, load)
}

fn read_raw_tree_reader<R: Read + Seek>(
    reader: R,
    length: u64,
    role: Role,
    load: Load,
) -> Result<ReadRawTree> {
    let mut archive = open_verified_archive_reader(reader, length)?;

    let mut tree = FileSet::new();
    let mut recovery: Option<Vec<u8>> = None;
    let mut declared_assets: BTreeSet<ContentHash> = BTreeSet::new();
    // The first asset whose bytes do not hash to its name: refused once
    // the text tree says what it is (a generator module is named as one).
    let mut mismatch: Option<(String, ContentHash, ContentHash)> = None;
    let mut total: u64 = 0;
    let mut read_bytes: u64 = 0;

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(malformed)?;
        let name = entry.name().map_err(malformed)?.into_owned();
        if entry.is_dir() || entry.is_symlink() {
            return Err(entry_error(&name, "is a directory or a link"));
        }
        if entry.encrypted() {
            return Err(entry_error(&name, "is encrypted"));
        }
        if !matches!(
            entry.compression(),
            CompressionMethod::Stored | CompressionMethod::Deflated
        ) {
            return Err(entry_error(
                &name,
                "uses a compression method other than stored or deflated",
            ));
        }
        if name == CONTAINER_DOCUMENT {
            return Err(Error::Invalid(format!(
                "container.format: legacy {CONTAINER_DOCUMENT} container is not supported; {} uses the version {} project tree ({MANIFEST_PATH})",
                sparksmith_core::product::NAME,
                format::FILE_VERSION
            )));
        }
        if name == CONTAINER_RECOVERY {
            if role != Role::Recovery {
                return Err(entry_error(&name, "is not part of the project format"));
            }
            let limit = CONTAINER_MAX_RECOVERY_BYTES as u64;
            if entry.size() > limit {
                return Err(Error::TooLarge(format!(
                    "container entry {name} exceeds {limit} bytes"
                )));
            }
            let bytes = read_bounded(&mut entry, limit, &name)?;
            total = add_total(total, bytes.len() as u64)?;
            read_bytes = read_bytes.saturating_add(bytes.len() as u64);
            recovery = Some(bytes);
            continue;
        }
        let kind = file_kind(&name)
            .map_err(|_| entry_error(&name, "is not part of the project format"))?;
        let limit = match kind {
            FileKind::Collection => MAX_COLLECTION_BYTES as u64,
            FileKind::Document | FileKind::Cache => MAX_DOCUMENT_BYTES as u64,
            FileKind::Asset | FileKind::Mechanical => CONTAINER_MAX_ASSET_BYTES,
        };
        if entry.size() > limit {
            return Err(Error::TooLarge(format!(
                "container entry {name} exceeds {limit} bytes"
            )));
        }
        if kind == FileKind::Asset {
            let Some(hash) = asset_entry_hash(&name) else {
                return Err(entry_error(&name, "is not part of the project format"));
            };
            if load == Load::Summary {
                total = add_total(total, entry.size())?;
                declared_assets.insert(hash);
                continue;
            }
            let bytes = read_bounded(&mut entry, limit, &name)?;
            total = add_total(total, bytes.len() as u64)?;
            read_bytes = read_bytes.saturating_add(bytes.len() as u64);
            // Hashed once here; the shared bytes remember it, so the
            // file's validation does not hash them again.
            let asset = AssetBytes::new(bytes);
            if asset.hash() != hash {
                mismatch.get_or_insert((name, hash, asset.hash()));
                continue;
            }
            declared_assets.insert(hash);
            tree.insert(&name, FileBytes::Asset(asset))?;
        } else if (kind == FileKind::Mechanical && !name.ends_with(".interface.json"))
            || (kind == FileKind::Cache && !name.ends_with(".json"))
        {
            let bytes = read_bounded(&mut entry, limit, &name)?;
            total = add_total(total, bytes.len() as u64)?;
            read_bytes = read_bytes.saturating_add(bytes.len() as u64);
            tree.insert_binary(&name, bytes)?;
        } else {
            let bytes = read_bounded(&mut entry, limit, &name)?;
            total = add_total(total, bytes.len() as u64)?;
            read_bytes = read_bytes.saturating_add(bytes.len() as u64);
            tree.insert_text(&name, bytes)?;
        }
    }

    if tree.get(MANIFEST_PATH).is_none() {
        return Err(Error::Invalid(format!(
            "container.entry: the container has no {MANIFEST_PATH}"
        )));
    }
    if role == Role::Recovery && recovery.is_none() {
        return Err(Error::Invalid(format!(
            "container.entry: the recovery snapshot has no {CONTAINER_RECOVERY}"
        )));
    }

    Ok(ReadRawTree {
        tree,
        recovery,
        declared_assets,
        mismatch,
        read_bytes,
    })
}

pub(crate) fn read_file(file: File, role: Role, load: Load) -> Result<Contents> {
    let length = file.metadata()?.len();
    read_reader(file, length, role, load)
}

fn read_reader<R: Read + Seek>(
    reader: R,
    length: u64,
    role: Role,
    load: Load,
) -> Result<Contents> {
    let ReadRawTree {
        tree,
        recovery,
        mut declared_assets,
        mismatch,
        read_bytes,
    } = read_raw_tree_reader(reader, length, role, load)?;

    let recovery_board_id = if role == Role::Recovery {
        recovery
            .as_deref()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok())
            .and_then(|v| v.get("active_board_id")?.as_str().map(str::to_owned))
    } else {
        None
    };

    if let Some((name, recorded, actual)) = mismatch {
        let decoded =
            format::decode_board_from_tree(&tree, recovery_board_id.as_deref(), LoadMode::Summary)
                .ok();
        return Err(changed_asset(decoded.as_ref(), &name, recorded, actual));
    }

    let mode = if load == Load::Summary {
        LoadMode::Summary
    } else {
        LoadMode::Full
    };
    let file = format::decode_board_from_tree(&tree, recovery_board_id.as_deref(), mode)?;

    if load == Load::Summary {
        let referenced = format::referenced_asset_hashes(&tree)?;
        for hash in &referenced {
            if !declared_assets.remove(hash) {
                return Err(Error::Invalid(format!(
                    "container.asset_missing: asset {hash} is missing from the container (expected entry {})",
                    asset_name(*hash)
                )));
            }
        }
        if let Some(extra) = declared_assets.iter().next() {
            return Err(entry_error(
                &asset_name(*extra),
                "is not an asset the project packs",
            ));
        }
    } else {
        if load == Load::Everything {
            crate::generated::verify(&file)?;
        }
        admit(&file, CONTAINER_MAX_DOCUMENT_BYTES)?;
    }

    let recovery_identity = recovery.as_deref().map(|metadata| {
        let mut hash = Sha256::new();
        hash.update((metadata.len() as u64).to_le_bytes());
        hash.update(metadata);
        hash.update(text_tree_digest(&tree).as_bytes());
        ContentHash(hash.finalize().into())
    });

    Ok(Contents {
        file,
        recovery_identity,
        recovery,
        read_bytes,
    })
}

pub(crate) fn read_multi_board_file(
    file: File,
    role: Role,
    load: Load,
) -> Result<MultiBoardContents> {
    let ReadRawTree {
        tree,
        recovery,
        mut declared_assets,
        mismatch,
        ..
    } = read_raw_tree(file, role, load)?;

    if let Some((name, recorded, actual)) = mismatch {
        let decoded = format::decode_tree(&tree, LoadMode::Summary).ok();
        return Err(changed_asset(decoded.as_ref(), &name, recorded, actual));
    }

    let mode = if load == Load::Summary {
        LoadMode::Summary
    } else {
        LoadMode::Full
    };
    let multi = format::decode_multi_board_tree(&tree, mode)?;

    if load == Load::Summary {
        let referenced = format::referenced_asset_hashes(&tree)?;
        for hash in &referenced {
            if !declared_assets.remove(hash) {
                return Err(Error::Invalid(format!(
                    "container.asset_missing: asset {hash} is missing from the container (expected entry {})",
                    asset_name(*hash)
                )));
            }
        }
        if let Some(extra) = declared_assets.iter().next() {
            return Err(entry_error(
                &asset_name(*extra),
                "is not an asset the project packs",
            ));
        }
    } else {
        if load == Load::Everything {
            crate::generated::verify_multi_board(&multi)?;
        }
        admit_multi_board(&multi, CONTAINER_MAX_DOCUMENT_BYTES)?;
    }

    let recovery_identity = recovery.as_deref().map(|metadata| {
        let mut hash = Sha256::new();
        hash.update((metadata.len() as u64).to_le_bytes());
        hash.update(metadata);
        hash.update(text_tree_digest(&tree).as_bytes());
        ContentHash(hash.finalize().into())
    });

    Ok(MultiBoardContents {
        multi,
        recovery,
        recovery_identity,
    })
}

pub(crate) fn read_file_compat(file: File) -> Result<DecodedTree> {
    let ReadRawTree { tree, mismatch, .. } = read_raw_tree(file, Role::Project, Load::Everything)?;
    if let Some((name, recorded, actual)) = mismatch {
        let decoded = format::decode_tree_compat(&tree, LoadMode::Summary)
            .ok()
            .map(|d| d.file);
        return Err(changed_asset(decoded.as_ref(), &name, recorded, actual));
    }
    let decoded = format::decode_tree_compat(&tree, LoadMode::Full)?;
    crate::generated::verify(&decoded.file)?;
    admit(&decoded.file, CONTAINER_MAX_DOCUMENT_BYTES)?;
    Ok(decoded)
}

/// Digest of only the non-cache text entries (`.json` and `.jsonl`) in `tree`,
/// so `Load::Summary` (which skips binary assets) and `Load::Everything`
/// compute the exact same recovery identity.
fn text_tree_digest(tree: &FileSet) -> String {
    let mut listing = Vec::new();
    for (path, bytes) in tree.iter() {
        if path.starts_with("cache/") {
            continue;
        }
        if let FileBytes::Text(slice) = bytes {
            let hex = ContentHash(Sha256::digest(slice).into()).to_string();
            listing.extend_from_slice(hex.as_bytes());
            listing.push(b' ');
            listing.extend_from_slice(path.as_bytes());
            listing.push(b'\n');
        }
    }
    ContentHash(Sha256::digest(&listing).into()).to_string()
}

/// Refuse a project this build could not write again: its saved document
/// past `limit` bytes, or the whole container past
/// [`CONTAINER_MAX_BYTES`]. Reading applies the writer's own bounds, so a
/// project that opens always has a save and a recovery snapshot (review
/// finding 11); the refusal comes at open, before any work is done in it.
pub(crate) fn admit(file: &EditorFile, limit: usize) -> Result<()> {
    // The core's one measure, which also counts the identity a first save
    // adds (review finding 15): an engine refuses an edit past it the same way.
    format::room::check_saveable(file, limit).map_err(|error| {
        Error::TooLarge(format!(
            "container.too_large: this project is not opened because it could not be saved again: {error}"
        ))
    })
}

pub(crate) fn admit_multi_board(multi: &MultiBoardFile, limit: usize) -> Result<()> {
    format::room::check_multi_board_saveable(multi, limit).map_err(|error| {
        Error::TooLarge(format!(
            "container.too_large: this project is not opened because it could not be saved again: {error}"
        ))
    })
}

/// Validate `multi` and atomically write ALL boards as a container to `path`,
/// with optional `recovery` metadata.
pub(crate) fn write_multi_board(
    path: &Path,
    multi: &MultiBoardFile,
    recovery: Option<&[u8]>,
    assets: Method,
) -> Result<()> {
    let tree = format::encode_multi_board_tree(multi)?;
    check_total(&tree, recovery)?;
    let access = if recovery.is_some() {
        super::Access::Private
    } else {
        super::Access::Shared
    };
    let mut existing = try_open_existing_archive(path);
    let temporary = super::staged_with(path, access, |target| {
        fill_reusing_mode(
            target,
            &tree,
            PreserveMode::None,
            recovery,
            assets,
            existing.as_mut(),
        )
        .map(|_| ())
    })?;
    drop(existing);
    super::persist(temporary.into_temp_path(), path, true)
}

/// Validate `file` and atomically write it as a container to `path`, with
/// `recovery` as the metadata entry of a recovery snapshot.
pub(crate) fn write(
    path: &Path,
    file: &EditorFile,
    recovery: Option<&[u8]>,
    assets: Method,
) -> Result<()> {
    write_with_mode(path, file, recovery, assets, true)
}

fn write_with_mode(
    path: &Path,
    file: &EditorFile,
    recovery: Option<&[u8]>,
    assets: Method,
    replace: bool,
) -> Result<()> {
    let tree = format::encode_tree(file)?;
    check_total(&tree, recovery)?;
    // Only a recovery snapshot carries a recovery entry; it stays owner-only.
    let access = if recovery.is_some() {
        super::Access::Private
    } else {
        super::Access::Shared
    };
    let mut existing = if replace {
        try_open_existing_archive(path)
    } else {
        None
    };
    let temporary = super::staged_with(path, access, |target| {
        fill_reusing_mode(
            target,
            &tree,
            PreserveMode::None,
            recovery,
            assets,
            existing.as_mut(),
        )
        .map(|_| ())
    })?;
    drop(existing);
    super::persist(temporary.into_temp_path(), path, replace)
}

/// The container's size and entry-count bounds, checked before anything is written.
fn check_total(tree: &FileSet, recovery: Option<&[u8]>) -> Result<()> {
    if recovery.is_some_and(|r| r.len() > CONTAINER_MAX_RECOVERY_BYTES) {
        return Err(Error::TooLarge(
            "recovery metadata exceeds its entry limit".into(),
        ));
    }
    let entries = tree.len().saturating_add(usize::from(recovery.is_some()));
    if entries > CONTAINER_MAX_ENTRIES {
        return Err(Error::TooLarge(format!(
            "project container would hold more than {CONTAINER_MAX_ENTRIES} entries"
        )));
    }
    let total = add_total(tree.total_bytes(), recovery.map_or(0, |r| r.len() as u64))?;
    let _ = total;
    Ok(())
}

/// Encode `file` into its deterministic `.sparksmith` ZIP container bytes in
/// memory (identical byte-for-byte to [`write`]).
pub fn encode_container_bytes(file: &EditorFile) -> Result<Vec<u8>> {
    let tree = format::encode_tree(file)?;
    let active_board_prefix = format::active_board_prefix(file);
    check_total(&tree, None)?;
    let mut cursor = std::io::Cursor::new(Vec::new());
    fill(
        &mut cursor,
        &tree,
        active_board_prefix,
        None,
        Method::Deflated,
    )?;
    Ok(cursor.into_inner())
}

/// Encode ALL boards of `multi` into deterministic `.sparksmith` ZIP container
/// bytes in memory (identical byte-for-byte to [`write_multi_board_container`]).
pub fn encode_multi_board_container_bytes(multi: &MultiBoardFile) -> Result<Vec<u8>> {
    let tree = format::encode_multi_board_tree(multi)?;
    check_total(&tree, None)?;
    let mut cursor = std::io::Cursor::new(Vec::new());
    fill_reusing_mode(
        &mut cursor,
        &tree,
        PreserveMode::CompleteTree,
        None,
        Method::Deflated,
        None,
    )?;
    Ok(cursor.into_inner())
}

/// Encode one board `file` as a standalone single-board `.sparksmith` ZIP
/// container under `boards/<board_id>/` (for board-scoped revision uploads).
///
/// Strips any multi-board preserved sibling state so a single board revision
/// upload contains strictly that board, its shared library/drafts, and its
/// referenced assets. For a default single-board `[main]` project, the bytes
/// are 100% identical to [`encode_container_bytes`].
pub fn encode_board_container_bytes(file: &EditorFile, board_id: &str) -> Result<Vec<u8>> {
    format::validate_board_slug(board_id)?;
    let mut standalone = file.clone();
    standalone.project.container = Default::default();
    let tree = format::encode_tree_with_board_id(&standalone, board_id)?;
    check_total(&tree, None)?;
    let mut cursor = std::io::Cursor::new(Vec::new());
    fill_reusing_mode(
        &mut cursor,
        &tree,
        PreserveMode::CompleteTree,
        None,
        Method::Deflated,
        None,
    )?;
    Ok(cursor.into_inner())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreserveMode<'a> {
    SingleBoard(&'a str),
    CompleteTree,
    None,
}

/// Write the container's entries to `target` in strict UTF-8 byte-sorted path
/// order with fixed timestamps (`1980-01-01 00:00:00`).
fn fill<W: Write + Seek>(
    target: &mut W,
    tree: &FileSet,
    active_board_prefix: &str,
    recovery: Option<&[u8]>,
    assets: Method,
) -> Result<()> {
    fill_reusing_mode(
        target,
        tree,
        PreserveMode::SingleBoard(active_board_prefix),
        recovery,
        assets,
        None,
    )
    .map(|_| ())
}

/// Write the container's entries to `target`, raw-copying unchanged packed
/// asset entries (`assets/sha256/*`) and preserving existing unified-container
/// sections (`assemblies/*`, `mechanical/*`, sibling `boards/<other>/*`, and
/// `cache/*`) from `existing`. Returns the number of asset blobs raw-copied
/// without re-deflation.
#[cfg(test)]
pub(crate) fn fill_reusing<W: Write + Seek>(
    target: &mut W,
    tree: &FileSet,
    active_board_prefix: &str,
    recovery: Option<&[u8]>,
    assets: Method,
    existing: Option<&mut ZipArchive<File>>,
) -> Result<usize> {
    fill_reusing_mode(
        target,
        tree,
        PreserveMode::SingleBoard(active_board_prefix),
        recovery,
        assets,
        existing,
    )
}

fn fill_reusing_mode<W: Write + Seek>(
    target: &mut W,
    tree: &FileSet,
    preserve: PreserveMode<'_>,
    recovery: Option<&[u8]>,
    assets: Method,
    mut existing: Option<&mut ZipArchive<File>>,
) -> Result<usize> {
    let mut preserved_names: Vec<String> = Vec::new();
    let mut preserved_bytes: u64 = 0;
    if let Some(archive) = existing.as_deref_mut() {
        for i in 0..archive.len() {
            let entry = archive.by_index(i).map_err(malformed)?;
            let name = entry.name().map_err(malformed)?.into_owned();
            let should_preserve = match preserve {
                PreserveMode::SingleBoard(active_board_prefix) => {
                    is_preserved_container_entry(&name, active_board_prefix)
                }
                PreserveMode::CompleteTree => name.starts_with("cache/"),
                PreserveMode::None => false,
            };
            if tree.get(&name).is_none() && name != CONTAINER_RECOVERY && should_preserve {
                preserved_bytes = add_total(preserved_bytes, entry.size())?;
                preserved_names.push(name);
            }
        }
        preserved_names.sort();
    }
    let total_entries = tree
        .len()
        .saturating_add(preserved_names.len())
        .saturating_add(usize::from(recovery.is_some()));
    if total_entries > CONTAINER_MAX_ENTRIES {
        return Err(Error::TooLarge(format!(
            "project container would hold more than {CONTAINER_MAX_ENTRIES} entries"
        )));
    }
    let _ = add_total(
        add_total(tree.total_bytes(), preserved_bytes)?,
        recovery.map_or(0, |r| r.len() as u64),
    )?;

    let mut zip = ZipWriter::new(target);
    let deflated = options(CompressionMethod::Deflated);
    let stored = options(CompressionMethod::Stored);
    let asset_method = match assets {
        Method::Deflated => CompressionMethod::Deflated,
        Method::Stored => CompressionMethod::Stored,
    };
    let asset_opts = options(asset_method);
    let mut reused_assets = 0usize;

    let mut recovery_written = recovery.is_none();
    let mut pres_idx = 0usize;

    for (path, bytes) in tree.iter() {
        while pres_idx < preserved_names.len() && preserved_names[pres_idx].as_str() < path {
            let pres = &preserved_names[pres_idx];
            if !recovery_written && pres.as_str() > CONTAINER_RECOVERY {
                if let Some(meta) = recovery {
                    zip.start_file(CONTAINER_RECOVERY, deflated)
                        .map_err(malformed)?;
                    zip.write_all(meta)?;
                }
                recovery_written = true;
            }
            if let Some(archive) = existing.as_deref_mut() {
                let entry = archive.by_name(pres).map_err(malformed)?;
                zip.raw_copy_file(entry).map_err(malformed)?;
            }
            pres_idx += 1;
        }
        if !recovery_written && path > CONTAINER_RECOVERY {
            if let Some(meta) = recovery {
                zip.start_file(CONTAINER_RECOVERY, deflated)
                    .map_err(malformed)?;
                zip.write_all(meta)?;
            }
            recovery_written = true;
        }
        if matches!(bytes, FileBytes::Asset(_))
            && let Some(archive) = existing.as_deref_mut()
            && try_raw_copy_asset(&mut zip, archive, path, bytes.as_slice(), asset_method)?
        {
            reused_assets += 1;
            continue;
        }
        let opts = match bytes {
            FileBytes::Text(_) => deflated,
            FileBytes::Binary(_) => {
                if is_precompressed_binary(path) {
                    stored
                } else {
                    deflated
                }
            }
            FileBytes::Asset(_) => asset_opts,
        };
        zip.start_file(path, opts).map_err(malformed)?;
        zip.write_all(bytes.as_slice())?;
    }
    while pres_idx < preserved_names.len() {
        let pres = &preserved_names[pres_idx];
        if !recovery_written && pres.as_str() > CONTAINER_RECOVERY {
            if let Some(meta) = recovery {
                zip.start_file(CONTAINER_RECOVERY, deflated)
                    .map_err(malformed)?;
                zip.write_all(meta)?;
            }
            recovery_written = true;
        }
        if let Some(archive) = existing.as_deref_mut() {
            let entry = archive.by_name(pres).map_err(malformed)?;
            zip.raw_copy_file(entry).map_err(malformed)?;
        }
        pres_idx += 1;
    }
    if !recovery_written && let Some(meta) = recovery {
        zip.start_file(CONTAINER_RECOVERY, deflated)
            .map_err(malformed)?;
        zip.write_all(meta)?;
    }
    zip.finish().map_err(malformed)?;
    Ok(reused_assets)
}

pub(super) fn is_preserved_container_entry(path: &str, active_board_prefix: &str) -> bool {
    if path.starts_with("cache/")
        || path.starts_with("assemblies/")
        || path.starts_with("mechanical/")
    {
        return true;
    }
    if let Some(rest) = path.strip_prefix("boards/")
        && let Some((slug, _)) = rest.split_once('/')
        && format!("boards/{slug}") != active_board_prefix
    {
        return true;
    }
    false
}

fn is_precompressed_binary(path: &str) -> bool {
    path.ends_with(".sc")
        || path.ends_with(".solidcraft")
        || path.ends_with(".glb")
        || path.ends_with(".png")
}

fn try_raw_copy_asset<W: Write + Seek>(
    zip: &mut ZipWriter<W>,
    archive: &mut ZipArchive<File>,
    path: &str,
    expected_bytes: &[u8],
    expected_method: CompressionMethod,
) -> Result<bool> {
    let entry = match archive.by_name(path) {
        Ok(entry) => entry,
        Err(zip::result::ZipError::FileNotFound) => return Ok(false),
        Err(_) => return Ok(false),
    };
    let reusable = entry.is_file()
        && !entry.encrypted()
        && entry.compression() == expected_method
        && entry.size() == expected_bytes.len() as u64
        && entry.last_modified() == Some(zip::DateTime::default())
        && entry.unix_mode().is_some_and(|m| (m & 0o777) == 0o644)
        && entry.crc32() == crc32_ieee(expected_bytes);
    if !reusable {
        return Ok(false);
    }
    zip.raw_copy_file(entry).map_err(malformed)?;
    Ok(true)
}

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc = CRC32_TABLE[((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

/// The entry name of the asset with content hash `hash`.
pub fn asset_name(hash: ContentHash) -> String {
    format!("{CONTAINER_ASSET_PREFIX}{hash}")
}

/// The content hash an asset entry name carries, if `name` is one: the
/// prefix and exactly 64 lower-case hex digits.
pub fn asset_entry_hash(name: &str) -> Option<ContentHash> {
    name.strip_prefix(CONTAINER_ASSET_PREFIX)
        .and_then(ContentHash::parse)
}

/// Reproducible entries: a fixed timestamp (`1980-01-01 00:00:00`), ordinary
/// file permissions and a fixed host system (the zip crate otherwise records
/// DOS on Windows), so every platform writes the same bytes.
fn options(method: CompressionMethod) -> SimpleFileOptions {
    SimpleFileOptions::default()
        .compression_method(method)
        .last_modified_time(zip::DateTime::default())
        .unix_permissions(0o644)
        .system(zip::System::Unix)
}

/// Read at most `limit` decompressed bytes. Reading to the end lets the
/// archive check the entry's CRC.
fn read_bounded(entry: &mut impl Read, limit: u64, name: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    entry
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| entry_error(name, &format!("cannot be read ({error})")))?;
    if bytes.len() as u64 > limit {
        return Err(Error::TooLarge(format!(
            "container entry {name} exceeds {limit} bytes"
        )));
    }
    Ok(bytes)
}

fn add_total(total: u64, bytes: u64) -> Result<u64> {
    total
        .checked_add(bytes)
        .filter(|t| *t <= CONTAINER_MAX_BYTES)
        .ok_or_else(|| {
            Error::TooLarge(format!(
                "project container exceeds {} MiB uncompressed",
                CONTAINER_MAX_BYTES / (1024 * 1024)
            ))
        })
}

/// The refusal of an asset entry whose bytes hash to `actual`, not to the
/// `recorded` hash its name carries: in the words of a generator module
/// when the document records one under that hash, else as an entry.
pub(crate) fn changed_asset(
    file: Option<&EditorFile>,
    name: &str,
    recorded: ContentHash,
    actual: ContentHash,
) -> Error {
    use sparksmith_core::library::generated;
    let part = file.and_then(|f| {
        let library = &f.project.library;
        library
            .generated
            .iter()
            .find(|g| g.from.module == recorded)
            .map(|g| generated::describe(library, g))
    });
    match part {
        Some(part) => Error::Document(generated::module_changed(&part, recorded, actual)),
        None => entry_error(
            name,
            &format!(
                "does not match its content hash: its name records sha256 {recorded}, but its bytes hash to sha256 {actual}"
            ),
        ),
    }
}

fn entry_error(name: &str, problem: &str) -> Error {
    let name: String = name.chars().take(160).collect();
    let kind = if name.starts_with(CONTAINER_ASSET_PREFIX) {
        "container.asset"
    } else {
        "container.entry"
    };
    Error::Invalid(format!("{kind}: container entry {name:?} {problem}"))
}

fn malformed(error: zip::result::ZipError) -> Error {
    match error {
        zip::result::ZipError::Io(error) => Error::Io(error),
        other => Error::Invalid(format!("container.malformed: {other}")),
    }
}

#[cfg(test)]
pub(crate) mod tests;
