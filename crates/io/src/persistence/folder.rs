//! F4 folder-store project persistence (`docs/file-format.md` §1.1, §4.6).
//!
//! A folder project `<name>.sparksmith/` holds the exact same tree as a ZIP
//! container, so both forms compute the identical [`FileSet::digest`].
//!
//! Saves are journaled and touch **only changed files**:
//! 1. Stage every changed or added file inside `.sparksmith-stage/` and sync it.
//! 2. Atomically write `.sparksmith-journal.json` naming all writes and deletes
//!    (the commit point).
//! 3. Rename staged files into place, delete removed files, prune empty folders,
//!    and remove the stage folder and journal.
//!
//! Opening a folder with a committed `.sparksmith-journal.json` finishes
//! replaying the journal before reading. Only the closed allowlist (`.git*` at
//! root, `.DS_Store`, the save journal and `.sparksmith.lock`) is ignored;
//! every other unknown file, folder or symlink is refused by name.
use super::container::{self, Load};
use super::{
    Conflict, DiskIdentity, HELD, InUse, ProjectThumbnail, THUMBNAIL_JSON_PATH, THUMBNAIL_PNG_PATH,
    parent_of, sync_directory,
};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sparksmith_core::format::files::{
    ASSET_FOLDER, FileBytes, FileKind, FileSet, MAX_COLLECTION_BYTES, MAX_DOCUMENT_BYTES,
    MAX_PATH_DEPTH, MAX_TREE_BYTES, MAX_TREE_FILES, file_kind,
};
use sparksmith_core::format::{
    self, CONTAINER_DOCUMENT, CONTAINER_MAX_ASSET_BYTES, CONTAINER_MAX_BYTES,
    CONTAINER_MAX_DOCUMENT_BYTES, DecodedTree, EditorFile, LoadMode, MANIFEST_PATH, MultiBoardFile,
};
use sparksmith_core::ids::ContentHash;
use sparksmith_core::library::bundle::AssetBytes;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};

/// Advisory lock file held exclusively during folder saves.
pub const LOCK_FILE: &str = ".sparksmith.lock";
/// Committed save journal replayed if a previous save was interrupted.
pub const JOURNAL_FILE: &str = ".sparksmith-journal.json";
const JOURNAL_TMP: &str = ".sparksmith-journal.tmp";
const STAGE_DIR: &str = ".sparksmith-stage";
const GITATTRIBUTES: &str = ".gitattributes";
const GITATTRIBUTES_CONTENT: &str = "\
* -text
assets/sha256/* binary
# To store large assets in Git LFS, uncomment:
# assets/sha256/* filter=lfs diff=lfs merge=lfs -text
";
const LFS_POINTER_PREFIX: &[u8] = b"version https://git-lfs.github.com/spec/v1\n";
const JOURNAL_VERSION: u32 = 1;
/// Upper bound on `.sparksmith-journal.json` size read during journal replay.
const MAX_JOURNAL_BYTES: u64 = MAX_DOCUMENT_BYTES as u64;

#[derive(Deserialize)]
struct FolderManifestIdentity {
    #[serde(default)]
    project_id: Option<String>,
}

fn has_journal(root: &Path) -> bool {
    fs::symlink_metadata(root.join(JOURNAL_FILE)).is_ok()
}

fn existing_folder_project_id(root: &Path) -> Option<Option<String>> {
    let manifest_path = root.join(MANIFEST_PATH);
    let meta = fs::symlink_metadata(&manifest_path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let bytes = read_file_bounded(&manifest_path, MAX_DOCUMENT_BYTES as u64, MANIFEST_PATH).ok()?;
    let manifest: FolderManifestIdentity = serde_json::from_slice(&bytes).ok()?;
    Some(manifest.project_id)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveJournal {
    version: u32,
    writes: Vec<JournalWrite>,
    deletes: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalWrite {
    path: String,
    staged: String,
    sha256: String,
}

/// Whether `path` currently exists as a directory (F4 folder project).
pub fn is_folder(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_dir())
}

/// Open and validate a folder project, returning the document and its
/// tree-digest [`DiskIdentity`].
pub fn open_folder(path: &Path) -> Result<(EditorFile, DiskIdentity)> {
    read_folder(path, Load::Everything)
}

/// Open and validate ALL boards of a folder project, returning the
/// [`MultiBoardFile`] and its tree-digest [`DiskIdentity`].
pub fn open_multi_board_folder(path: &Path) -> Result<(MultiBoardFile, DiskIdentity)> {
    if has_journal(path) {
        let _lock = acquire_exclusive_lock(path)?;
        if has_journal(path) {
            replay_journal(path)?;
        }
    }

    let _shared = try_shared_lock(path)?;
    let (tree, mismatch) = read_fileset(path)?;
    if tree.get(MANIFEST_PATH).is_none() {
        return Err(Error::Invalid(format!(
            "container.entry: the folder project has no {MANIFEST_PATH}"
        )));
    }
    let identity = digest_identity(&tree)?;

    if let Some((name, recorded, actual)) = mismatch {
        let summary = format::decode_tree(&tree, LoadMode::Summary).ok();
        return Err(container::changed_asset(
            summary.as_ref(),
            &name,
            recorded,
            actual,
        ));
    }

    let multi = format::decode_multi_board_tree(&tree, LoadMode::Full)?;
    crate::generated::verify_multi_board(&multi)?;
    container::admit_multi_board(&multi, CONTAINER_MAX_DOCUMENT_BYTES)?;
    Ok((multi, identity))
}

/// Open a folder project with forward-compatibility fallback
/// (`decode_tree_compat`), preserving newer fields/files and returning
/// warnings instead of refusing newer format versions or `format_pending` tags.
pub fn open_folder_compat(path: &Path) -> Result<(DecodedTree, DiskIdentity)> {
    if has_journal(path) {
        let _lock = acquire_exclusive_lock(path)?;
        if has_journal(path) {
            replay_journal(path)?;
        }
    }

    let _shared = try_shared_lock(path)?;
    let (tree, mismatch) = read_fileset(path)?;
    if tree.get(MANIFEST_PATH).is_none() {
        return Err(Error::Invalid(format!(
            "container.entry: the folder project has no {MANIFEST_PATH}"
        )));
    }
    let identity = digest_identity(&tree)?;

    if let Some((name, recorded, actual)) = mismatch {
        let summary = format::decode_tree_compat(&tree, LoadMode::Summary)
            .ok()
            .map(|d| d.file);
        return Err(container::changed_asset(
            summary.as_ref(),
            &name,
            recorded,
            actual,
        ));
    }

    let decoded = format::decode_tree_compat(&tree, LoadMode::Full)?;
    crate::generated::verify(&decoded.file)?;
    container::admit(&decoded.file, CONTAINER_MAX_DOCUMENT_BYTES)?;
    Ok((decoded, identity))
}

/// Read disposable `cache/thumbnail.{json,png}` from an F4 folder project.
pub(crate) fn read_thumbnail(path: &Path) -> Result<Option<ProjectThumbnail>> {
    let json_path = path.join(THUMBNAIL_JSON_PATH);
    let png_path = path.join(THUMBNAIL_PNG_PATH);
    if !json_path.is_file() || !png_path.is_file() {
        return Ok(None);
    }
    let limit = MAX_DOCUMENT_BYTES as u64;
    let metadata_json = read_file_bounded(&json_path, limit, THUMBNAIL_JSON_PATH)?;
    let png_bytes = read_file_bounded(&png_path, limit, THUMBNAIL_PNG_PATH)?;
    Ok(Some(ProjectThumbnail {
        metadata_json,
        png_bytes,
    }))
}

/// Atomically write disposable `cache/thumbnail.{json,png}` inside an F4
/// folder project without touching any design file or changing `FileSet::digest`.
pub(crate) fn write_thumbnail(path: &Path, thumbnail: &ProjectThumbnail) -> Result<DiskIdentity> {
    container::validate_thumbnail_bounds(thumbnail)?;
    let _lock = acquire_exclusive_lock(path)?;
    let cache_dir = path.join("cache");
    fs::create_dir_all(&cache_dir)?;
    super::atomic_write(&path.join(THUMBNAIL_JSON_PATH), &thumbnail.metadata_json)?;
    super::atomic_write(&path.join(THUMBNAIL_PNG_PATH), &thumbnail.png_bytes)?;
    sync_directory(&cache_dir)?;
    let (_, identity) = scan_hashes(path)?;
    Ok(identity)
}

/// Read a folder project without re-running embedded part generators
/// ([`Load::Unverified`]).
pub(crate) fn read_unverified(path: &Path) -> Result<EditorFile> {
    Ok(read_folder(path, Load::Unverified)?.0)
}

/// Create a brand-new folder project without replacing an existing file or
/// directory.
pub fn create_folder(path: &Path, file: &EditorFile) -> Result<DiskIdentity> {
    let tree = format::encode_tree(file)?;
    create_folder_from_tree(path, &tree)
}

/// Create a brand-new multi-board folder project without replacing an existing
/// file or directory.
pub fn create_multi_board_folder(path: &Path, multi: &MultiBoardFile) -> Result<DiskIdentity> {
    let tree = format::encode_multi_board_tree(multi)?;
    create_folder_from_tree(path, &tree)
}

fn create_folder_from_tree(path: &Path, tree: &FileSet) -> Result<DiskIdentity> {
    if fs::symlink_metadata(path).is_ok() {
        return Err(std::io::Error::from(ErrorKind::AlreadyExists).into());
    }
    let identity = digest_identity(tree)?;
    let parent = parent_of(path);
    let staging = tempfile::Builder::new()
        .prefix(".sparksmith-new-")
        .tempdir_in(parent)?;
    write_fresh_tree(staging.path(), tree)?;
    let staged_path = staging.keep();
    if let Err(err) = fs::rename(&staged_path, path) {
        let _ = fs::remove_dir_all(&staged_path);
        return Err(err.into());
    }
    sync_directory(parent)?;
    Ok(identity)
}

/// Save `file` to a folder project at `path` (creating the folder if it does
/// not exist yet), writing only changed files through the save journal.
///
/// When `expected` is `Some`, an existing folder whose current tree digest
/// differs is left untouched and `file` is written to a conflict folder beside
/// it ([`Error::Conflict`]).
pub fn save_folder(
    path: &Path,
    file: &EditorFile,
    expected: Option<DiskIdentity>,
) -> Result<DiskIdentity> {
    let tree = format::encode_tree(file)?;
    let active_board_prefix = format::active_board_prefix(file);
    save_tree_to_folder(
        path,
        &tree,
        Some(active_board_prefix),
        file.project.production.project_id.as_deref(),
        expected,
    )
}

/// Atomically save ALL boards of `multi` to a folder project at `path` via the
/// SHA-256 verified save journal, removing any deleted or renamed boards while
/// touching only changed files.
pub fn save_multi_board_folder(
    path: &Path,
    multi: &MultiBoardFile,
    expected: Option<DiskIdentity>,
) -> Result<DiskIdentity> {
    let tree = format::encode_multi_board_tree(multi)?;
    save_tree_to_folder(path, &tree, None, multi.project_id.as_deref(), expected)
}

fn save_tree_to_folder(
    path: &Path,
    tree: &FileSet,
    single_board_preserve_prefix: Option<&str>,
    saving_project_id: Option<&str>,
    expected: Option<DiskIdentity>,
) -> Result<DiskIdentity> {
    let new_identity = digest_identity(tree)?;

    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return create_folder_from_tree(path, tree);
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(Error::Invalid(format!(
                "{} exists and is not a folder",
                path.display()
            )));
        }
        Err(err) => return Err(err.into()),
        Ok(_) => {}
    }

    let _lock = acquire_exclusive_lock(path)?;
    if has_journal(path) {
        replay_journal(path)?;
    }
    cleanup_uncommitted(path);

    let (current_files, current_identity) = scan_hashes(path)?;
    if let Some(expected) = expected
        && current_identity != expected
    {
        return Err(keep_conflict_folder(path, tree, new_identity));
    }

    let existing_id = existing_folder_project_id(path);
    let preserve_existing = container::same_project_for_preservation(
        existing_id.as_ref().map(|o| o.as_deref()),
        saving_project_id,
        expected,
    );

    let mut to_write: Vec<(&str, &FileBytes, String)> = Vec::new();
    let mut final_hashes: BTreeMap<String, String> = BTreeMap::new();
    for (rel, bytes) in tree.iter() {
        let hash = sha256_hex(bytes.as_slice());
        if current_files.get(rel).map(String::as_str) != Some(hash.as_str()) {
            to_write.push((rel, bytes, hash.clone()));
        }
        final_hashes.insert(rel.to_owned(), hash);
    }
    let mut to_delete: Vec<String> = Vec::new();
    for (rel, hex) in &current_files {
        if tree.get(rel).is_some() {
            continue;
        }
        let preserve = if preserve_existing {
            match single_board_preserve_prefix {
                Some(active_board_prefix) => {
                    container::is_preserved_container_entry(rel, active_board_prefix)
                }
                None => rel.starts_with("cache/"),
            }
        } else {
            false
        };
        if preserve {
            // Preserved on disk: include in final_hashes so the returned
            // DiskIdentity matches `scan_hashes(path)` on subsequent saves!
            final_hashes.insert(rel.clone(), hex.clone());
        } else {
            to_delete.push(rel.clone());
        }
    }
    let final_identity = identity_from_hashes(&final_hashes);

    // Unchanged save: touch zero files on disk.
    if to_write.is_empty() && to_delete.is_empty() {
        return Ok(final_identity);
    }

    // Stage every changed or added file inside `.sparksmith-stage/`.
    let stage_dir = path.join(STAGE_DIR);
    if stage_dir.exists() {
        fs::remove_dir_all(&stage_dir)?;
    }
    fs::create_dir(&stage_dir)?;

    let mut journal_writes = Vec::with_capacity(to_write.len());
    for (idx, (rel, bytes, hash)) in to_write.into_iter().enumerate() {
        let staged_name = format!("f{idx:06}");
        let staged_path = stage_dir.join(&staged_name);
        let mut f = File::create(&staged_path)?;
        f.write_all(bytes.as_slice())?;
        f.sync_all()?;
        journal_writes.push(JournalWrite {
            path: rel.to_owned(),
            staged: staged_name,
            sha256: hash,
        });
    }
    sync_directory(&stage_dir)?;

    // Commit point: write and sync the journal, then atomically rename it in.
    let journal = SaveJournal {
        version: JOURNAL_VERSION,
        writes: journal_writes,
        deletes: to_delete,
    };
    let journal_bytes = serde_json::to_vec(&journal)?;
    let tmp_path = path.join(JOURNAL_TMP);
    {
        let mut f = File::create(&tmp_path)?;
        f.write_all(&journal_bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp_path, path.join(JOURNAL_FILE))?;
    sync_directory(path)?;

    // Apply the committed journal.
    replay_journal(path)?;
    Ok(final_identity)
}

fn read_folder(path: &Path, load: Load) -> Result<(EditorFile, DiskIdentity)> {
    // If an interrupted save left a committed journal, finish replaying it
    // under the exclusive lock before reading.
    if has_journal(path) {
        let _lock = acquire_exclusive_lock(path)?;
        if has_journal(path) {
            replay_journal(path)?;
        }
    }

    let _shared = try_shared_lock(path)?;
    let (tree, mismatch) = read_fileset(path)?;
    if tree.get(MANIFEST_PATH).is_none() {
        return Err(Error::Invalid(format!(
            "container.entry: the folder project has no {MANIFEST_PATH}"
        )));
    }
    let identity = digest_identity(&tree)?;

    if let Some((name, recorded, actual)) = mismatch {
        let summary = format::decode_tree(&tree, LoadMode::Summary).ok();
        return Err(container::changed_asset(
            summary.as_ref(),
            &name,
            recorded,
            actual,
        ));
    }

    let file = format::decode_tree(&tree, LoadMode::Full)?;
    if load == Load::Everything {
        crate::generated::verify(&file)?;
    }
    container::admit(&file, CONTAINER_MAX_DOCUMENT_BYTES)?;
    Ok((file, identity))
}

fn write_fresh_tree(root: &Path, tree: &FileSet) -> Result<()> {
    let gitattr = root.join(GITATTRIBUTES);
    let mut f = File::create(&gitattr)?;
    f.write_all(GITATTRIBUTES_CONTENT.as_bytes())?;
    f.sync_all()?;

    for (rel, bytes) in tree.iter() {
        let target = root.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut f = File::create(&target)?;
        f.write_all(bytes.as_slice())?;
        f.sync_all()?;
    }
    sync_directory(root)?;
    Ok(())
}

fn acquire_exclusive_lock(root: &Path) -> Result<File> {
    let lock_path = root.join(LOCK_FILE);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(InUse::refused(root, HELD)),
        Err(std::fs::TryLockError::Error(err)) => Err(err.into()),
    }
}

fn try_shared_lock(root: &Path) -> Result<Option<File>> {
    let lock_path = root.join(LOCK_FILE);
    let file = match OpenOptions::new().read(true).open(&lock_path) {
        Ok(f) => f,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) if err.kind() == ErrorKind::PermissionDenied => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Err(InUse::refused(root, HELD)),
        Err(std::fs::TryLockError::Error(err)) => Err(err.into()),
    }
}

fn cleanup_uncommitted(root: &Path) {
    let tmp = root.join(JOURNAL_TMP);
    if fs::symlink_metadata(&tmp).is_ok_and(|m| m.file_type().is_file()) {
        let _ = fs::remove_file(tmp);
    }
    let stage = root.join(STAGE_DIR);
    if fs::symlink_metadata(&stage).is_ok_and(|m| m.file_type().is_dir()) {
        let _ = fs::remove_dir_all(stage);
    }
}

/// Verify that `rel` is a normal relative path inside `root` with NO symlinked
/// ancestor directories or symlinked leaf, and that every existing ancestor
/// canonicalizes strictly within `canonical_root`.
fn verify_contained_path(root: &Path, canonical_root: &Path, rel: &str) -> Result<PathBuf> {
    let mut parts = Vec::new();
    for component in Path::new(rel).components() {
        match component {
            Component::Normal(part) => parts.push(part),
            _ => {
                return Err(Error::Invalid(format!(
                    "{JOURNAL_FILE}: path {rel:?} is not a normalized relative path"
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(Error::Invalid(format!(
            "{JOURNAL_FILE}: empty path in journal"
        )));
    }

    let mut cur = root.to_path_buf();
    if let Some((_, parents)) = parts.split_last() {
        for part in parents {
            cur.push(part);
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(Error::Invalid(format!(
                            "{JOURNAL_FILE}: path {rel:?} traverses symlinked directory"
                        )));
                    }
                    if !meta.file_type().is_dir() {
                        return Err(Error::Invalid(format!(
                            "{JOURNAL_FILE}: parent of {rel:?} is not a directory"
                        )));
                    }
                    let canon = fs::canonicalize(&cur)?;
                    if !canon.starts_with(canonical_root) {
                        return Err(Error::Invalid(format!(
                            "{JOURNAL_FILE}: parent of {rel:?} escapes project root"
                        )));
                    }
                }
                Err(err) if err.kind() == ErrorKind::NotFound => break,
                Err(err) => return Err(err.into()),
            }
        }
    }

    let target = root.join(rel);
    match fs::symlink_metadata(&target) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(Error::Invalid(format!(
                "{JOURNAL_FILE}: target {rel:?} is a symlink"
            )));
        }
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    Ok(target)
}

/// Replay a committed `.sparksmith-journal.json` to completion.
///
/// Validates the SHA-256 hash of every staged file (and every already-applied
/// target), verifies every parent component stays strictly inside the project
/// root without following symlinks, and enforces bounded journal reads BEFORE
/// executing the first rename or delete, so a damaged or crafted journal aborts
/// cleanly without overwriting intact target files or removing recovery evidence.
pub(crate) fn replay_journal(root: &Path) -> Result<()> {
    let canonical_root = fs::canonicalize(root)?;
    let journal_path = root.join(JOURNAL_FILE);
    let journal_meta = fs::symlink_metadata(&journal_path)?;
    if !journal_meta.file_type().is_file() {
        return Err(Error::Invalid(format!(
            "{JOURNAL_FILE}: journal entry is not a regular file"
        )));
    }
    if !fs::canonicalize(&journal_path)?.starts_with(&canonical_root) {
        return Err(Error::Invalid(format!(
            "{JOURNAL_FILE}: journal entry escapes project root"
        )));
    }
    let bytes = read_file_bounded(&journal_path, MAX_JOURNAL_BYTES, JOURNAL_FILE)?;
    let journal: SaveJournal = serde_json::from_slice(&bytes)?;
    if journal.version != JOURNAL_VERSION {
        return Err(Error::Invalid(format!(
            "{JOURNAL_FILE}: unsupported journal version {}",
            journal.version
        )));
    }
    if journal.writes.len().saturating_add(journal.deletes.len()) > MAX_TREE_FILES {
        return Err(Error::TooLarge(format!(
            "{JOURNAL_FILE}: journal lists more than {MAX_TREE_FILES} entries"
        )));
    }
    let stage_dir = root.join(STAGE_DIR);
    match fs::symlink_metadata(&stage_dir) {
        Ok(meta) if meta.file_type().is_dir() => {
            if !fs::canonicalize(&stage_dir)?.starts_with(&canonical_root) {
                return Err(Error::Invalid(format!(
                    "{JOURNAL_FILE}: {STAGE_DIR} escapes project root"
                )));
            }
        }
        Ok(_) => {
            return Err(Error::Invalid(format!(
                "{JOURNAL_FILE}: {STAGE_DIR} is not a directory"
            )));
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }

    // Phase 1: Validate every write and delete entry before mutating anything.
    let mut planned_renames: Vec<(PathBuf, &str, PathBuf)> =
        Vec::with_capacity(journal.writes.len());
    for write in &journal.writes {
        file_kind(&write.path)?;
        if write.staged.is_empty()
            || write.staged.contains('/')
            || write.staged.contains('\\')
            || write.staged.starts_with('.')
        {
            return Err(Error::Invalid(format!(
                "{JOURNAL_FILE}: invalid staged file name {:?}",
                write.staged
            )));
        }
        if ContentHash::parse(&write.sha256).is_none() {
            return Err(Error::Invalid(format!(
                "{JOURNAL_FILE}: invalid sha256 digest {:?} for {}",
                write.sha256, write.path
            )));
        }
        let target = verify_contained_path(root, &canonical_root, &write.path)?;
        let staged = stage_dir.join(&write.staged);
        match fs::symlink_metadata(&staged) {
            Ok(meta) if meta.file_type().is_file() => {
                let actual = hash_file(&staged)?;
                if actual != write.sha256 {
                    return Err(Error::Invalid(format!(
                        "{JOURNAL_FILE}: staged file {} for {} failed integrity check (expected {}, got {actual})",
                        write.staged, write.path, write.sha256
                    )));
                }
                planned_renames.push((staged, write.path.as_str(), target));
            }
            Ok(_) => {
                return Err(Error::Invalid(format!(
                    "{JOURNAL_FILE}: staged entry {} for {} is not a regular file",
                    write.staged, write.path
                )));
            }
            Err(err) if err.kind() == ErrorKind::NotFound => match fs::symlink_metadata(&target) {
                Ok(meta) if meta.file_type().is_file() => {
                    let actual = hash_file(&target)?;
                    if actual != write.sha256 {
                        return Err(Error::Invalid(format!(
                            "{JOURNAL_FILE}: staged file for {} is missing and target hash does not match",
                            write.path
                        )));
                    }
                }
                Ok(_) => {
                    return Err(Error::Invalid(format!(
                        "{JOURNAL_FILE}: target {} is not a regular file",
                        write.path
                    )));
                }
                Err(target_err) if target_err.kind() == ErrorKind::NotFound => {
                    return Err(Error::Invalid(format!(
                        "{JOURNAL_FILE}: staged file for {} is missing",
                        write.path
                    )));
                }
                Err(target_err) => return Err(target_err.into()),
            },
            Err(err) => return Err(err.into()),
        }
    }
    for rel in &journal.deletes {
        file_kind(rel)?;
        let target = verify_contained_path(root, &canonical_root, rel)?;
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_file() => {}
            Ok(_) => {
                return Err(Error::Invalid(format!(
                    "{JOURNAL_FILE}: delete target {rel} is not a regular file"
                )));
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }

    // Phase 2: All staged files and targets verified; apply renames and deletes.
    for (staged, rel, target) in planned_renames {
        verify_contained_path(root, &canonical_root, rel)?;
        let parent = parent_of(&target);
        fs::create_dir_all(parent)?;
        if !fs::canonicalize(parent)?.starts_with(&canonical_root) {
            return Err(Error::Invalid(format!(
                "{JOURNAL_FILE}: parent of {rel:?} escapes project root"
            )));
        }
        fs::rename(&staged, &target)?;
        sync_directory(parent)?;
    }
    for rel in &journal.deletes {
        let target = verify_contained_path(root, &canonical_root, rel)?;
        let parent = parent_of(&target);
        if fs::symlink_metadata(parent).is_ok()
            && !fs::canonicalize(parent)?.starts_with(&canonical_root)
        {
            return Err(Error::Invalid(format!(
                "{JOURNAL_FILE}: parent of {rel:?} escapes project root"
            )));
        }
        match fs::remove_file(&target) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        prune_empty_ancestors(root, &canonical_root, parent);
    }
    if fs::symlink_metadata(&stage_dir).is_ok_and(|m| m.file_type().is_dir()) {
        let _ = fs::remove_dir_all(&stage_dir);
    }
    match fs::remove_file(&journal_path) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    sync_directory(root)?;
    Ok(())
}

fn prune_empty_ancestors(root: &Path, canonical_root: &Path, mut dir: &Path) {
    while dir != root && dir.starts_with(root) {
        let safe_dir = fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_dir())
            && fs::canonicalize(dir)
                .is_ok_and(|canon| canon != canonical_root && canon.starts_with(canonical_root));
        if !safe_dir || fs::remove_dir(dir).is_err() {
            break;
        }
        match dir.parent() {
            Some(parent) => dir = parent,
            None => break,
        }
    }
}

fn keep_conflict_folder(path: &Path, tree: &FileSet, identity: DiskIdentity) -> Error {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let extension = path
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_else(|| format::EXTENSION.to_owned());
    let parent = parent_of(path);
    for n in 1..=99 {
        let kept = parent.join(format!("{stem} (conflict {n}).{extension}"));
        if fs::symlink_metadata(&kept).is_ok() {
            continue;
        }
        let Ok(staging) = tempfile::Builder::new()
            .prefix(".sparksmith-conflict-")
            .tempdir_in(parent)
        else {
            break;
        };
        if write_fresh_tree(staging.path(), tree).is_err() {
            break;
        }
        let staged = staging.keep();
        match fs::rename(&staged, &kept) {
            Ok(()) => {
                let _ = sync_directory(parent);
                return Error::Conflict(Box::new(Conflict {
                    path: path.to_path_buf(),
                    kept,
                    identity,
                }));
            }
            Err(_) => {
                let _ = fs::remove_dir_all(&staged);
            }
        }
    }
    Error::Invalid(format!(
        "{} was not replaced, and no free name was found beside it to keep this version; use Save As",
        path.display()
    ))
}

/// Whether a directory entry at `depth` (0 = project root) is on the closed
/// ignored list (docs/file-format.md §1.1).
fn is_ignored(depth: usize, name: &str) -> bool {
    if name == ".DS_Store" {
        return true;
    }
    if depth == 0 {
        return name.starts_with(".git")
            || name == LOCK_FILE
            || name == JOURNAL_FILE
            || name == JOURNAL_TMP
            || name == STAGE_DIR;
    }
    false
}

/// Walk the folder tree collecting every non-ignored regular file's relative
/// path (with `/` separators) and enforcing path, symlink and empty-dir rules.
fn walk_files(root: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    walk_dir(root, root, String::new(), 0, &mut out)?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn walk_dir(
    root: &Path,
    dir: &Path,
    prefix: String,
    depth: usize,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    if depth >= MAX_PATH_DEPTH {
        return Err(Error::Invalid(format!(
            "{prefix}: folder nests deeper than {MAX_PATH_DEPTH} levels"
        )));
    }
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let raw_name = entry.file_name();
        let Some(name) = raw_name.to_str() else {
            return Err(Error::Invalid(format!(
                "{}: file name is not valid UTF-8",
                entry.path().display()
            )));
        };
        if is_ignored(depth, name) {
            continue;
        }
        entries.push((name.to_owned(), entry.path()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    if depth > 0 && entries.is_empty() {
        return Err(Error::Invalid(format!(
            "container.entry: folder entry {prefix:?} is an empty directory not part of the project format"
        )));
    }
    for (name, full) in entries {
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let meta = fs::symlink_metadata(&full)?;
        if meta.file_type().is_symlink() {
            return Err(Error::Invalid(format!(
                "container.entry: folder entry {rel:?} is a symlink"
            )));
        }
        if meta.is_dir() {
            walk_dir(root, &full, rel, depth + 1, out)?;
        } else if meta.is_file() {
            if rel == CONTAINER_DOCUMENT {
                return Err(Error::Invalid(format!(
                    "container.format: legacy {CONTAINER_DOCUMENT} is not supported; Sparksmith uses the version {} project tree ({MANIFEST_PATH})",
                    format::FILE_VERSION
                )));
            }
            if out.len() >= MAX_TREE_FILES {
                return Err(Error::TooLarge(format!(
                    "folder project holds more than {MAX_TREE_FILES} files"
                )));
            }
            file_kind(&rel).map_err(|_| {
                Error::Invalid(format!(
                    "container.entry: folder entry {rel:?} is not part of the project format"
                ))
            })?;
            out.push((rel, full));
        } else {
            return Err(Error::Invalid(format!(
                "container.entry: folder entry {rel:?} is not a regular file"
            )));
        }
    }
    let _ = root;
    Ok(())
}

type AssetMismatch = (String, ContentHash, ContentHash);

fn read_fileset(root: &Path) -> Result<(FileSet, Option<AssetMismatch>)> {
    let entries = walk_files(root)?;
    let mut tree = FileSet::new();
    let mut total: u64 = 0;
    let mut mismatch: Option<AssetMismatch> = None;

    for (rel, full) in entries {
        let kind = file_kind(&rel)?;
        let limit = match kind {
            FileKind::Collection => MAX_COLLECTION_BYTES as u64,
            FileKind::Document | FileKind::Cache => MAX_DOCUMENT_BYTES as u64,
            FileKind::Asset | FileKind::Mechanical => CONTAINER_MAX_ASSET_BYTES,
        };
        let bytes = read_file_bounded(&full, limit, &rel)?;
        total = total
            .checked_add(bytes.len() as u64)
            .filter(|t| *t <= MAX_TREE_BYTES)
            .ok_or_else(|| {
                Error::TooLarge(format!(
                    "folder project exceeds {} MiB",
                    CONTAINER_MAX_BYTES / (1024 * 1024)
                ))
            })?;
        match kind {
            FileKind::Asset => {
                let Some(expected) = rel.strip_prefix(ASSET_FOLDER).and_then(ContentHash::parse)
                else {
                    return Err(Error::Invalid(format!(
                        "container.asset: invalid asset path {rel:?}"
                    )));
                };
                let asset = AssetBytes::new(bytes);
                if asset.hash() != expected {
                    if asset.as_slice().starts_with(LFS_POINTER_PREFIX) {
                        return Err(Error::Invalid(format!(
                            "container.asset: {rel} is a Git LFS pointer, not the asset bytes; run `git lfs pull` and reopen"
                        )));
                    }
                    mismatch.get_or_insert((rel, expected, asset.hash()));
                    continue;
                }
                tree.insert(&rel, FileBytes::Asset(asset))?;
            }
            FileKind::Mechanical if !rel.ends_with(".interface.json") => {
                tree.insert_binary(&rel, bytes)?;
            }
            FileKind::Cache if !rel.ends_with(".json") => {
                tree.insert_binary(&rel, bytes)?;
            }
            FileKind::Collection | FileKind::Document | FileKind::Mechanical | FileKind::Cache => {
                tree.insert_text(&rel, bytes)?;
            }
        }
    }
    Ok((tree, mismatch))
}

fn scan_hashes(root: &Path) -> Result<(BTreeMap<String, String>, DiskIdentity)> {
    let entries = walk_files(root)?;
    let mut map = BTreeMap::new();
    for (rel, full) in entries {
        let hex = hash_file(&full)?;
        map.insert(rel, hex);
    }
    let identity = identity_from_hashes(&map);
    Ok((map, identity))
}

fn identity_from_hashes(map: &BTreeMap<String, String>) -> DiskIdentity {
    let mut listing = Vec::new();
    for (rel, hex) in map {
        if !rel.starts_with("cache/") {
            listing.extend_from_slice(hex.as_bytes());
            listing.push(b' ');
            listing.extend_from_slice(rel.as_bytes());
            listing.push(b'\n');
        }
    }
    let digest = ContentHash(Sha256::digest(&listing).into());
    DiskIdentity(digest)
}

fn read_file_bounded(path: &Path, limit: u64, rel: &str) -> Result<Vec<u8>> {
    let file = File::open(path)?;
    if file.metadata()?.len() > limit {
        return Err(Error::TooLarge(format!(
            "folder entry {rel} exceeds {limit} bytes"
        )));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(Error::TooLarge(format!(
            "folder entry {rel} exceeds {limit} bytes"
        )));
    }
    Ok(bytes)
}

fn hash_file(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(ContentHash(hasher.finalize().into()).to_string())
}

fn sha256_hex(bytes: &[u8]) -> String {
    ContentHash(Sha256::digest(bytes).into()).to_string()
}

pub(crate) fn digest_identity(tree: &FileSet) -> Result<DiskIdentity> {
    let hex = tree.digest();
    let hash = ContentHash::parse(&hex)
        .ok_or_else(|| Error::Invalid(format!("invalid tree digest {hex:?}")))?;
    Ok(DiskIdentity(hash))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// S6 regression: corrupting the second staged entry in a pending folder
    /// save journal must abort replay BEFORE any rename or delete runs,
    /// leaving both original target files, any scheduled delete target, and
    /// all recovery evidence (`.sparksmith-journal.json` and
    /// `.sparksmith-stage/`) completely intact.
    #[test]
    fn journal_replay_verifies_all_staged_hashes_before_any_mutation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().join("board.sparksmith");
        let file = sparksmith_core::Engine::demo()?.to_file();
        create_folder(&folder, &file)?;

        let existing = walk_files(&folder)?;
        assert!(
            existing.len() >= 2,
            "folder project must contain at least 2 files, got {}",
            existing.len()
        );
        let (rel_a, path_a) = existing[0].clone();
        let (rel_b, path_b) = existing[1].clone();
        let orig_a = fs::read(&path_a)?;
        let orig_b = fs::read(&path_b)?;

        // Add a valid optional file that the journal plans to delete so we also
        // prove deletes do not execute before full validation passes.
        let rel_del = "cache/thumbnail.json".to_owned();
        let del_path = folder.join(&rel_del);
        if let Some(parent) = del_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let orig_del = br#"{"keep":true}"#.to_vec();
        fs::write(&del_path, &orig_del)?;

        let mut new_a = orig_a.clone();
        new_a.push(b'\n');
        let mut new_b = orig_b.clone();
        new_b.push(b'\n');

        let stage_dir = folder.join(STAGE_DIR);
        fs::create_dir_all(&stage_dir)?;
        let staged_a = stage_dir.join("f000000");
        let staged_b = stage_dir.join("f000001");
        fs::write(&staged_a, &new_a)?;
        // Corrupt the 2nd staged file on disk so its SHA-256 differs from the journal.
        fs::write(&staged_b, b"CORRUPTED STAGED PAYLOAD")?;

        let journal = SaveJournal {
            version: JOURNAL_VERSION,
            writes: vec![
                JournalWrite {
                    path: rel_a.clone(),
                    staged: "f000000".into(),
                    sha256: sha256_hex(&new_a),
                },
                JournalWrite {
                    path: rel_b.clone(),
                    staged: "f000001".into(),
                    sha256: sha256_hex(&new_b),
                },
            ],
            deletes: vec![rel_del.clone()],
        };
        let journal_bytes = serde_json::to_vec(&journal)?;
        let journal_path = folder.join(JOURNAL_FILE);
        fs::write(&journal_path, &journal_bytes)?;

        // Both direct replay and open_folder must fail cleanly.
        let err = replay_journal(&folder).err().ok_or_else(|| {
            Error::Invalid("expected replay_journal to reject corrupted stage".into())
        })?;
        assert!(
            err.to_string().contains("failed integrity check"),
            "unexpected error: {err}"
        );
        assert!(open_folder(&folder).is_err());

        // Both original targets and the scheduled delete must remain untouched!
        assert_eq!(
            fs::read(&path_a)?,
            orig_a,
            "first target must not be overwritten"
        );
        assert_eq!(
            fs::read(&path_b)?,
            orig_b,
            "second target must not be overwritten"
        );
        assert_eq!(
            fs::read(&del_path)?,
            orig_del,
            "delete target must survive failed replay"
        );
        // Recovery evidence (journal + both staged files) must survive intact!
        assert_eq!(
            fs::read(&journal_path)?,
            journal_bytes,
            "journal file must survive failed replay"
        );
        assert_eq!(
            fs::read(&staged_a)?,
            new_a,
            "first staged file must survive failed replay"
        );
        assert_eq!(
            fs::read(&staged_b)?,
            b"CORRUPTED STAGED PAYLOAD",
            "corrupted staged file must remain for inspection"
        );

        // Once the second staged file matches its expected SHA-256, replay commits cleanly.
        fs::write(&staged_b, &new_b)?;
        replay_journal(&folder)?;
        assert_eq!(fs::read(&path_a)?, new_a);
        assert_eq!(fs::read(&path_b)?, new_b);
        assert!(!del_path.exists());
        assert!(!journal_path.exists());
        assert!(!stage_dir.exists());
        Ok(())
    }

    /// R2 IO-P0-1: folder journal replay must refuse symlinked parent
    /// directories (and symlinked journal/stage entries) before writing or
    /// deleting anything outside the project root.
    #[cfg(unix)]
    #[test]
    fn journal_replay_refuses_symlinked_parent_escape_on_write_and_delete() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().join("crafted.sparksmith");
        let file = sparksmith_core::Engine::demo()?.to_file();
        create_folder(&folder, &file)?;

        let victim_dir = dir.path().join("victim");
        fs::create_dir(&victim_dir)?;
        let victim_file = victim_dir.join("board.json");
        let original_victim = b"ORIGINAL VICTIM PAYLOAD".to_vec();
        fs::write(&victim_file, &original_victim)?;

        // Replace `boards/main` inside the project with a symlink pointing outside.
        let main_dir = folder.join("boards/main");
        fs::remove_dir_all(&main_dir)?;
        std::os::unix::fs::symlink(&victim_dir, &main_dir)?;

        // 1. Crafted write journal targeting `boards/main/board.json` via symlinked parent.
        let stage_dir = folder.join(STAGE_DIR);
        fs::create_dir_all(&stage_dir)?;
        let attacker_payload = b"OVERWRITTEN BY SYMLINK ESCAPE";
        fs::write(stage_dir.join("f000000"), attacker_payload)?;
        let write_journal = SaveJournal {
            version: JOURNAL_VERSION,
            writes: vec![JournalWrite {
                path: "boards/main/board.json".into(),
                staged: "f000000".into(),
                sha256: sha256_hex(attacker_payload),
            }],
            deletes: Vec::new(),
        };
        let journal_path = folder.join(JOURNAL_FILE);
        fs::write(&journal_path, serde_json::to_vec(&write_journal)?)?;

        assert!(
            replay_journal(&folder).is_err(),
            "replay_journal must refuse write through symlinked parent dir"
        );
        assert!(
            open_folder(&folder).is_err(),
            "open_folder must refuse crafted symlink write journal"
        );
        assert_eq!(
            fs::read(&victim_file)?,
            original_victim,
            "victim file outside project must not be overwritten"
        );

        // 2. Crafted delete journal targeting `boards/main/board.json` via symlinked parent.
        let delete_journal = SaveJournal {
            version: JOURNAL_VERSION,
            writes: Vec::new(),
            deletes: vec!["boards/main/board.json".into()],
        };
        fs::write(&journal_path, serde_json::to_vec(&delete_journal)?)?;
        assert!(
            replay_journal(&folder).is_err(),
            "replay_journal must refuse delete through symlinked parent dir"
        );
        assert_eq!(
            fs::read(&victim_file)?,
            original_victim,
            "victim file outside project must not be deleted"
        );

        // 3. Symlinked `.sparksmith-journal.json` itself must be refused.
        fs::remove_file(&journal_path)?;
        let external_journal = dir.path().join("external-journal.json");
        fs::write(
            &external_journal,
            serde_json::to_vec(&SaveJournal {
                version: JOURNAL_VERSION,
                writes: Vec::new(),
                deletes: Vec::new(),
            })?,
        )?;
        std::os::unix::fs::symlink(&external_journal, &journal_path)?;
        assert!(
            replay_journal(&folder).is_err(),
            "replay_journal must refuse symlinked journal file"
        );
        assert!(
            external_journal.exists(),
            "external journal target must not be removed"
        );
        Ok(())
    }

    /// R2 IO-P0-1: oversized `.sparksmith-journal.json` files must be refused
    /// with `Error::TooLarge` without unbounded reads.
    #[test]
    fn journal_replay_refuses_oversized_journal() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().join("oversized-journal.sparksmith");
        let file = sparksmith_core::Engine::demo()?.to_file();
        create_folder(&folder, &file)?;

        let oversized = vec![b' '; MAX_DOCUMENT_BYTES + 1024];
        fs::write(folder.join(JOURNAL_FILE), oversized)?;

        let err = replay_journal(&folder)
            .err()
            .ok_or_else(|| Error::Invalid("expected oversized journal to fail".into()))?;
        assert!(
            matches!(err, Error::TooLarge(_)),
            "expected Error::TooLarge for oversized journal, got: {err:?}"
        );
        Ok(())
    }
}
