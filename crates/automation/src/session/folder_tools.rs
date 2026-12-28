//! Sandboxed read-only exploration tools over explicitly granted folders
//! (`Grant::folders`): `assist.folder_list`, `assist.folder_search`,
//! `assist.file_read`, and the shared [`resolve_granted_path`] helper used by
//! on-demand PDF reads (`assist.document_text` / `assist.document_page`).
//!
//! Security invariant: every path returned or read is canonicalized on disk and
//! verified to lie strictly inside a non-root canonical entry of
//! `allowed_folders`. Parent-directory (`..`) components, bare filesystem
//! roots, and symlinks escaping a granted root are always refused with
//! `assist.path_not_granted`.

use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

/// Default directory walk depth for `assist.folder_list`.
pub const DEFAULT_LIST_DEPTH: usize = 4;
/// Hard cap on directory walk depth for `assist.folder_list`.
pub const MAX_LIST_DEPTH: usize = 8;
/// Default entry limit for `assist.folder_list`.
pub const DEFAULT_LIST_LIMIT: usize = 200;
/// Hard cap on returned entries for `assist.folder_list`.
pub const MAX_LIST_LIMIT: usize = 500;
/// Maximum filesystem entries inspected during one walk before truncating.
const MAX_WALK_VISITED: usize = 20_000;

/// Default match limit for `assist.folder_search`.
pub const DEFAULT_SEARCH_MATCHES: usize = 50;
/// Hard cap on match limit for `assist.folder_search`.
pub const MAX_SEARCH_MATCHES: usize = 200;
/// Maximum query length in bytes for `assist.folder_search`.
pub const MAX_SEARCH_QUERY_BYTES: usize = 256;
/// Maximum individual text file size scanned by `assist.folder_search` (2 MiB).
pub const MAX_SEARCH_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum number of files searched in one `assist.folder_search` call.
const MAX_SEARCH_FILES: usize = 2_000;
/// Maximum characters kept in a single search match snippet.
const MAX_SNIPPET_CHARS: usize = 240;

/// Default line limit for `assist.file_read`.
pub const DEFAULT_READ_LINES: usize = 200;
/// Hard cap on line limit for `assist.file_read`.
pub const MAX_READ_LINES: usize = 500;
/// Default byte limit for `assist.file_read` (32 KiB).
pub const DEFAULT_READ_BYTES: usize = 32_768;
/// Hard cap on byte limit for `assist.file_read` (64 KiB).
pub const MAX_READ_BYTES: usize = 65_536;
/// Maximum file size scanned by `assist.file_read` (16 MiB).
const MAX_FILE_READ_SIZE_BYTES: u64 = 16 * 1024 * 1024;

/// Directory names skipped by default during recursive listing and search.
const SKIP_DIRS: &[&str] = &[".git", "node_modules", "target"];

/// `assist.folder_list`: list files and subdirectories inside granted folders.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FolderListParams {
    /// Folder path to list (absolute, or relative when a single folder is
    /// granted). When omitted and one folder is granted, lists that folder;
    /// when multiple folders are granted, lists the granted roots.
    #[serde(default)]
    pub path: Option<String>,
    /// Optional filename or relative-path wildcard filter (e.g. `"*.pdf"`,
    /// `"datasheets/*.pdf"`).
    #[serde(default)]
    pub glob: Option<String>,
    /// Maximum subdirectory depth to traverse (default 4, capped at 8).
    #[serde(default)]
    pub max_depth: Option<usize>,
    /// Maximum number of entries to return (default 200, capped at 500).
    #[serde(default)]
    pub limit: Option<usize>,
}

/// One entry returned by `assist.folder_list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FolderEntry {
    pub path: String,
    pub relative_path: String,
    /// `"dir"` or `"file"`.
    pub kind: String,
    pub size_bytes: u64,
    /// `"pdf"`, `"image"`, `"text"`, `"cad"`, `"binary"`, or `"dir"`.
    pub category: String,
}

/// Reply of `assist.folder_list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FolderListReply {
    pub entries: Vec<FolderEntry>,
    pub truncated: bool,
    pub total_seen: usize,
    pub granted_roots: Vec<String>,
}

/// `assist.folder_search`: search plain-text files inside granted folders.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FolderSearchParams {
    /// Optional folder or file path to narrow the search (defaults to all
    /// granted folders).
    #[serde(default)]
    pub path: Option<String>,
    /// Plain substring to search for (non-empty, at most 256 bytes).
    pub query: String,
    /// Optional filename or relative-path wildcard filter (e.g. `"*.md"`).
    #[serde(default)]
    pub glob: Option<String>,
    /// Whether matching is case-sensitive (default `false`).
    #[serde(default)]
    pub case_sensitive: Option<bool>,
    /// Maximum line matches to return (default 50, capped at 200).
    #[serde(default)]
    pub max_matches: Option<usize>,
}

/// One line hit returned by `assist.folder_search`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FolderSearchMatch {
    pub path: String,
    pub relative_path: String,
    /// 1-based line number.
    pub line: usize,
    pub snippet: String,
}

/// Reply of `assist.folder_search`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FolderSearchReply {
    pub matches: Vec<FolderSearchMatch>,
    pub truncated: bool,
    pub files_searched: usize,
}

/// `assist.file_read`: read a bounded slice of a text file inside a granted folder.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FileReadParams {
    /// File path to read (absolute, or relative when a single folder is granted).
    pub path: String,
    /// 1-based starting line number (default 1).
    #[serde(default)]
    pub start_line: Option<usize>,
    /// Maximum lines to return (default 200, capped at 500).
    #[serde(default)]
    pub max_lines: Option<usize>,
    /// Maximum content bytes to return (default 32768, capped at 65536).
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

/// Reply of `assist.file_read`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileReadReply {
    pub path: String,
    pub relative_path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub total_lines: usize,
    pub truncated: bool,
    pub content: String,
}

fn refused(code: &str, message: String) -> Error {
    Error::refused(Box::new(crate::front::Error {
        code: code.to_owned(),
        message,
        ..crate::front::Error::default()
    }))
}

fn canonical_granted_roots(allowed_folders: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for raw in allowed_folders {
        if raw.components().any(|c| matches!(c, Component::ParentDir)) {
            continue;
        }
        let Ok(canon) = fs::canonicalize(raw) else {
            continue;
        };
        // Reject bare filesystem roots (e.g. `/` or `C:\`).
        if canon.file_name().is_none() {
            continue;
        }
        if !roots.contains(&canon) {
            roots.push(canon);
        }
    }
    roots
}

fn format_roots(roots: &[PathBuf]) -> String {
    roots
        .iter()
        .map(|r| r.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn path_in_roots(canon: &Path, roots: &[PathBuf]) -> bool {
    canon.file_name().is_some() && roots.iter().any(|root| canon.starts_with(root))
}

/// Verify whether the deepest existing ancestor of `candidate` canonicalizes
/// inside `roots`, so non-existent paths outside the grant are refused with
/// `assist.path_not_granted` rather than leaking filesystem existence.
fn ancestor_in_roots(candidate: &Path, roots: &[PathBuf]) -> bool {
    let mut cur = Some(candidate);
    while let Some(path) = cur {
        if let Ok(canon) = fs::canonicalize(path) {
            return path_in_roots(&canon, roots);
        }
        cur = path.parent();
    }
    false
}

/// Canonicalize `raw` and verify it lies strictly inside `allowed_folders`.
///
/// Shared by `assist.folder_list`, `assist.folder_search`, `assist.file_read`,
/// and on-demand PDF loading in `assist.document_text` / `assist.document_page`.
pub fn resolve_granted_path(allowed_folders: &[PathBuf], raw: &str) -> Result<PathBuf> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(refused(
            "assist.invalid_path",
            "give a non-empty file or folder path without NUL bytes".into(),
        ));
    }
    let requested = Path::new(raw);
    if requested
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(refused(
            "assist.path_not_granted",
            format!("path traversal (`..`) is not permitted: {raw}"),
        ));
    }

    let roots = canonical_granted_roots(allowed_folders);
    if roots.is_empty() {
        return Err(refused(
            "assist.path_not_granted",
            "no folders or files are granted in this session".into(),
        ));
    }

    let candidate = if requested.is_absolute() {
        if requested.file_name().is_none() {
            return Err(refused(
                "assist.path_not_granted",
                format!("bare filesystem root is not permitted: {raw}"),
            ));
        }
        requested.to_path_buf()
    } else if roots.len() == 1 {
        let mut joined = roots[0].clone();
        for comp in requested.components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(seg) => joined.push(seg),
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(refused(
                        "assist.path_not_granted",
                        format!("invalid relative path: {raw}"),
                    ));
                }
            }
        }
        joined
    } else {
        return Err(refused(
            "assist.path_ambiguous",
            format!(
                "multiple folders are granted ({}); pass an absolute path inside one of them",
                format_roots(&roots)
            ),
        ));
    };

    let canon = match fs::canonicalize(&candidate) {
        Ok(canon) => canon,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if ancestor_in_roots(&candidate, &roots) {
                return Err(refused(
                    "assist.path_not_found",
                    format!("path does not exist inside granted folders: {raw}"),
                ));
            }
            return Err(refused(
                "assist.path_not_granted",
                format!(
                    "path is outside this session's granted folders ({}): {raw}",
                    format_roots(&roots)
                ),
            ));
        }
        Err(err) => {
            return Err(refused(
                "assist.path_unreadable",
                format!("could not resolve path {raw}: {err}"),
            ));
        }
    };

    if !path_in_roots(&canon, &roots) {
        return Err(refused(
            "assist.path_not_granted",
            format!(
                "path resolves outside this session's granted folders ({}): {raw}",
                format_roots(&roots)
            ),
        ));
    }
    Ok(canon)
}

fn normalize_slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn relative_display(canon: &Path, base: &Path, roots: &[PathBuf]) -> String {
    if let Ok(rel) = canon.strip_prefix(base) {
        let s = normalize_slashes(rel);
        if !s.is_empty() {
            return s;
        }
    }
    // Fall back to longest matching granted root.
    if let Some(root) = roots
        .iter()
        .filter(|r| canon.starts_with(r))
        .max_by_key(|r| r.components().count())
        && let Ok(rel) = canon.strip_prefix(root)
    {
        let s = normalize_slashes(rel);
        if !s.is_empty() {
            return s;
        }
    }
    canon
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".".to_owned())
}

fn file_category(path: &Path, is_dir: bool) -> &'static str {
    if is_dir {
        return "dir";
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("pdf") => "pdf",
        Some("png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "tif" | "tiff" | "ico") => "image",
        Some(
            "kicad_sch" | "kicad_pcb" | "kicad_mod" | "kicad_sym" | "kicad_pro" | "kicad_dru"
            | "step" | "stp" | "iges" | "igs" | "glb" | "gltf" | "stl" | "obj" | "svg" | "dxf"
            | "sparksmith" | "sch" | "brd" | "gbr" | "drl" | "odb",
        ) => "cad",
        Some(
            "md" | "markdown" | "txt" | "csv" | "tsv" | "json" | "toml" | "yaml" | "yml" | "xml"
            | "c" | "h" | "cpp" | "hpp" | "cc" | "hh" | "rs" | "py" | "js" | "mjs" | "cjs" | "ts"
            | "tsx" | "jsx" | "log" | "ini" | "cfg" | "conf" | "sh" | "bat" | "ps1" | "cmake"
            | "mk" | "sql" | "html" | "css" | "spice" | "cir" | "net" | "bom" | "env" | "gitignore",
        ) => "text",
        _ => "binary",
    }
}

fn is_known_binary_extension(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    matches!(
        ext.as_deref(),
        Some(
            "pdf"
                | "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "gif"
                | "bmp"
                | "tif"
                | "tiff"
                | "ico"
                | "zip"
                | "tar"
                | "gz"
                | "bz2"
                | "xz"
                | "7z"
                | "rar"
                | "glb"
                | "stl"
                | "wasm"
                | "exe"
                | "dll"
                | "so"
                | "dylib"
                | "a"
                | "o"
                | "obj"
                | "bin"
                | "elf"
                | "hex"
                | "mp4"
                | "mov"
                | "avi"
                | "mp3"
                | "wav"
                | "woff"
                | "woff2"
                | "ttf"
                | "otf"
        )
    )
}

fn is_pdf_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}

fn is_skipped_dir_name(name: &str) -> bool {
    SKIP_DIRS.contains(&name)
}

/// Linear-time wildcard matching (`*` matches any sequence, `?` matches one
/// character), case-insensitive for filenames and paths.
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn glob_matches(glob: Option<&str>, rel_path: &str, file_name: &str) -> bool {
    let Some(raw) = glob.map(str::trim).filter(|g| !g.is_empty()) else {
        return true;
    };
    let pattern = raw.replace('\\', "/");
    if pattern.contains('/') {
        let normalized_rel = rel_path.replace('\\', "/");
        if wildcard_match(&pattern, &normalized_rel) {
            return true;
        }
        // Handle leading `**/` matching root-level files too (e.g. `**/*.pdf`).
        if let Some(rest) = pattern.strip_prefix("**/")
            && wildcard_match(rest, &normalized_rel)
        {
            return true;
        }
        false
    } else {
        wildcard_match(&pattern, file_name)
    }
}

fn entry_from_canon(canon: &Path, base: &Path, roots: &[PathBuf]) -> Option<FolderEntry> {
    let meta = fs::metadata(canon).ok()?;
    let is_dir = meta.is_dir();
    let is_file = meta.is_file();
    if !is_dir && !is_file {
        return None;
    }
    Some(FolderEntry {
        path: canon.display().to_string(),
        relative_path: relative_display(canon, base, roots),
        kind: if is_dir { "dir" } else { "file" }.to_owned(),
        size_bytes: if is_dir { 0 } else { meta.len() },
        category: file_category(canon, is_dir).to_owned(),
    })
}

/// `assist.folder_list`: list files and directories strictly inside `allowed_folders`.
pub fn folder_list(
    allowed_folders: &[PathBuf],
    params: &FolderListParams,
) -> Result<FolderListReply> {
    let roots = canonical_granted_roots(allowed_folders);
    if roots.is_empty() {
        return Err(refused(
            "assist.path_not_granted",
            "no folders or files are granted in this session".into(),
        ));
    }
    let granted_roots: Vec<String> = roots.iter().map(|r| r.display().to_string()).collect();
    let max_depth = params
        .max_depth
        .unwrap_or(DEFAULT_LIST_DEPTH)
        .clamp(1, MAX_LIST_DEPTH);
    let limit = params
        .limit
        .unwrap_or(DEFAULT_LIST_LIMIT)
        .clamp(1, MAX_LIST_LIMIT);
    let glob = params.glob.as_deref();

    // When path is omitted and multiple roots are granted, return the granted roots themselves.
    if params.path.is_none() && roots.len() > 1 {
        let mut entries = Vec::new();
        for root in &roots {
            let Some(entry) = entry_from_canon(root, root, &roots) else {
                continue;
            };
            let fname = root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if glob_matches(glob, &entry.relative_path, &fname) {
                entries.push(entry);
            }
        }
        entries.sort_by(|a, b| {
            a.relative_path
                .cmp(&b.relative_path)
                .then(a.path.cmp(&b.path))
        });
        let total_seen = entries.len();
        let truncated = total_seen > limit;
        entries.truncate(limit);
        return Ok(FolderListReply {
            entries,
            truncated,
            total_seen,
            granted_roots,
        });
    }

    let target = match params.path.as_deref() {
        Some(raw) => resolve_granted_path(allowed_folders, raw)?,
        None => roots[0].clone(),
    };

    if target.is_file() {
        let mut entries = Vec::new();
        if let Some(entry) = entry_from_canon(&target, &target, &roots) {
            let fname = target
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if glob_matches(glob, &entry.relative_path, &fname) {
                entries.push(entry);
            }
        }
        let total_seen = entries.len();
        return Ok(FolderListReply {
            entries,
            truncated: false,
            total_seen,
            granted_roots,
        });
    }

    let mut visited_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    visited_dirs.insert(target.clone());
    let mut stack: Vec<(PathBuf, usize)> = vec![(target.clone(), 0)];
    let mut matched: Vec<FolderEntry> = Vec::new();
    let mut visited_count = 0usize;
    let mut walk_truncated = false;

    while let Some((dir, depth)) = stack.pop() {
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<fs::DirEntry> = Vec::new();
        for item in read_dir {
            if visited_count >= MAX_WALK_VISITED {
                walk_truncated = true;
                break;
            }
            visited_count += 1;
            if let Ok(entry) = item {
                children.push(entry);
            }
        }
        children.sort_by_key(fs::DirEntry::file_name);

        let mut subdirs = Vec::new();
        for child in children {
            let name = child.file_name();
            let name_str = name.to_string_lossy();
            let raw_path = child.path();

            // Canonicalize every child (including symlinks) and enforce containment.
            let Ok(canon) = fs::canonicalize(&raw_path) else {
                continue;
            };
            if !path_in_roots(&canon, &roots) {
                continue;
            }
            let Ok(meta) = fs::metadata(&canon) else {
                continue;
            };
            let is_dir = meta.is_dir();
            let is_file = meta.is_file();
            if !is_dir && !is_file {
                continue;
            }
            if is_dir && is_skipped_dir_name(&name_str) {
                continue;
            }

            let rel_path = relative_display(&raw_path, &target, &roots);
            if glob_matches(glob, &rel_path, &name_str) {
                matched.push(FolderEntry {
                    path: canon.display().to_string(),
                    relative_path: rel_path,
                    kind: if is_dir { "dir" } else { "file" }.to_owned(),
                    size_bytes: if is_dir { 0 } else { meta.len() },
                    category: file_category(&canon, is_dir).to_owned(),
                });
            }

            if is_dir && depth + 1 < max_depth && visited_dirs.insert(canon.clone()) {
                subdirs.push((canon, depth + 1));
            }
        }

        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
        if walk_truncated {
            break;
        }
    }

    matched.sort_by(|a, b| {
        a.relative_path
            .cmp(&b.relative_path)
            .then(a.path.cmp(&b.path))
    });
    let total_seen = matched.len();
    let truncated = walk_truncated || total_seen > limit;
    matched.truncate(limit);

    Ok(FolderListReply {
        entries: matched,
        truncated,
        total_seen,
        granted_roots,
    })
}

/// JSON value wrapper for [`folder_list`].
pub fn folder_list_value(allowed_folders: &[PathBuf], params: &FolderListParams) -> Result<Value> {
    Ok(serde_json::to_value(folder_list(allowed_folders, params)?)?)
}

fn clip_snippet(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.chars().count() <= MAX_SNIPPET_CHARS {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(MAX_SNIPPET_CHARS).collect();
    out.push_str("...");
    out
}

/// `assist.folder_search`: search plain-text files strictly inside `allowed_folders`.
pub fn folder_search(
    allowed_folders: &[PathBuf],
    params: &FolderSearchParams,
) -> Result<FolderSearchReply> {
    if params.query.is_empty() {
        return Err(refused(
            "assist.invalid_query",
            "give a non-empty search query".into(),
        ));
    }
    if params.query.len() > MAX_SEARCH_QUERY_BYTES || params.query.contains('\0') {
        return Err(refused(
            "assist.invalid_query",
            format!(
                "search query must be at most {MAX_SEARCH_QUERY_BYTES} bytes without NUL bytes"
            ),
        ));
    }
    let roots = canonical_granted_roots(allowed_folders);
    if roots.is_empty() {
        return Err(refused(
            "assist.path_not_granted",
            "no folders or files are granted in this session".into(),
        ));
    }

    let start_targets: Vec<PathBuf> = match params.path.as_deref() {
        Some(raw) => vec![resolve_granted_path(allowed_folders, raw)?],
        None => roots.clone(),
    };
    let case_sensitive = params.case_sensitive.unwrap_or(false);
    let query_needle = if case_sensitive {
        params.query.clone()
    } else {
        params.query.to_lowercase()
    };
    let max_matches = params
        .max_matches
        .unwrap_or(DEFAULT_SEARCH_MATCHES)
        .clamp(1, MAX_SEARCH_MATCHES);
    let glob = params.glob.as_deref();

    let mut candidate_files: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut visited_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut visited_files: BTreeSet<PathBuf> = BTreeSet::new();
    let mut truncated = false;

    for target in start_targets {
        if target.is_file() {
            let fname = target
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let rel = relative_display(&target, &target, &roots);
            if glob_matches(glob, &rel, &fname) && visited_files.insert(target.clone()) {
                candidate_files.push((target.clone(), target));
            }
            continue;
        }
        if !visited_dirs.insert(target.clone()) {
            continue;
        }
        let mut stack: Vec<PathBuf> = vec![target.clone()];
        let mut walked = 0usize;
        while let Some(dir) = stack.pop() {
            let Ok(read_dir) = fs::read_dir(&dir) else {
                continue;
            };
            let mut children: Vec<fs::DirEntry> = Vec::new();
            for item in read_dir {
                if walked >= MAX_WALK_VISITED {
                    truncated = true;
                    break;
                }
                walked += 1;
                if let Ok(entry) = item {
                    children.push(entry);
                }
            }
            children.sort_by_key(fs::DirEntry::file_name);

            let mut subdirs = Vec::new();
            for child in children {
                let name = child.file_name();
                let name_str = name.to_string_lossy();
                let raw_path = child.path();
                let Ok(canon) = fs::canonicalize(&raw_path) else {
                    continue;
                };
                if !path_in_roots(&canon, &roots) {
                    continue;
                }
                let Ok(meta) = fs::metadata(&canon) else {
                    continue;
                };
                if meta.is_dir() {
                    if !is_skipped_dir_name(&name_str) && visited_dirs.insert(canon.clone()) {
                        subdirs.push(canon);
                    }
                } else if meta.is_file() {
                    let rel = relative_display(&raw_path, &target, &roots);
                    if glob_matches(glob, &rel, &name_str) && visited_files.insert(canon.clone()) {
                        candidate_files.push((canon, target.clone()));
                    }
                }
            }
            for sub in subdirs.into_iter().rev() {
                stack.push(sub);
            }
            if truncated {
                break;
            }
        }
    }

    candidate_files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut matches: Vec<FolderSearchMatch> = Vec::new();
    let mut files_searched = 0usize;

    for (file_path, base) in candidate_files {
        if files_searched >= MAX_SEARCH_FILES {
            truncated = true;
            break;
        }
        if is_known_binary_extension(&file_path) {
            continue;
        }
        let Ok(meta) = fs::metadata(&file_path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_SEARCH_FILE_BYTES {
            continue;
        }
        let Ok(file) = fs::File::open(&file_path) else {
            continue;
        };
        let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
        if file
            .take(MAX_SEARCH_FILE_BYTES.saturating_add(1))
            .read_to_end(&mut bytes)
            .is_err()
        {
            continue;
        }
        if bytes.len() as u64 > MAX_SEARCH_FILE_BYTES || bytes.contains(&0) {
            continue;
        }
        files_searched += 1;

        let text = String::from_utf8_lossy(&bytes);
        let rel = relative_display(&file_path, &base, &roots);
        let display_path = file_path.display().to_string();

        for (idx, line) in text.lines().enumerate() {
            let hit = if case_sensitive {
                line.contains(&query_needle)
            } else {
                line.to_lowercase().contains(&query_needle)
            };
            if hit {
                if matches.len() >= max_matches {
                    truncated = true;
                    return Ok(FolderSearchReply {
                        matches,
                        truncated,
                        files_searched,
                    });
                }
                matches.push(FolderSearchMatch {
                    path: display_path.clone(),
                    relative_path: rel.clone(),
                    line: idx + 1,
                    snippet: clip_snippet(line),
                });
            }
        }
    }

    Ok(FolderSearchReply {
        matches,
        truncated,
        files_searched,
    })
}

/// JSON value wrapper for [`folder_search`].
pub fn folder_search_value(
    allowed_folders: &[PathBuf],
    params: &FolderSearchParams,
) -> Result<Value> {
    Ok(serde_json::to_value(folder_search(
        allowed_folders,
        params,
    )?)?)
}

fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

fn pdf_hint_error(canon: &Path, size_bytes: u64) -> Error {
    let path_str = canon.display().to_string();
    refused(
        "assist.use_document_tools",
        format!(
            "{path_str} is a PDF file ({}). Read it on demand with `query assist.document_text` using {{\"path\": {path_str:?}, \"outline\": true}} (or \"pages\": \"1-5\"), or render diagrams with `query assist.document_page` using {{\"path\": {path_str:?}, \"page\": 1}}.",
            format_bytes(size_bytes)
        ),
    )
}

/// `assist.file_read`: read a bounded line range from a text file inside `allowed_folders`.
pub fn file_read(allowed_folders: &[PathBuf], params: &FileReadParams) -> Result<FileReadReply> {
    let roots = canonical_granted_roots(allowed_folders);
    let canon = resolve_granted_path(allowed_folders, &params.path)?;
    let meta = fs::metadata(&canon).map_err(|err| {
        refused(
            "assist.path_unreadable",
            format!("could not read metadata for {}: {err}", canon.display()),
        )
    })?;
    if meta.is_dir() {
        return Err(refused(
            "assist.is_directory",
            format!(
                "{} is a directory; use `assist.folder_list` to inspect its contents",
                canon.display()
            ),
        ));
    }
    if !meta.is_file() {
        return Err(refused(
            "assist.not_a_file",
            format!("{} is not a regular file", canon.display()),
        ));
    }
    let size_bytes = meta.len();
    if is_pdf_extension(&canon) {
        return Err(pdf_hint_error(&canon, size_bytes));
    }
    if size_bytes > MAX_FILE_READ_SIZE_BYTES {
        return Err(refused(
            "assist.file_too_large",
            format!(
                "{} is {} (limit {} MiB); narrow with `assist.folder_search` or inspect an excerpt",
                canon.display(),
                format_bytes(size_bytes),
                MAX_FILE_READ_SIZE_BYTES >> 20
            ),
        ));
    }

    let file = fs::File::open(&canon).map_err(|err| {
        refused(
            "assist.path_unreadable",
            format!("could not open {}: {err}", canon.display()),
        )
    })?;
    let mut bytes = Vec::with_capacity(usize::try_from(size_bytes).unwrap_or(0));
    file.take(MAX_FILE_READ_SIZE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| {
            refused(
                "assist.path_unreadable",
                format!("could not read {}: {err}", canon.display()),
            )
        })?;
    if bytes.len() as u64 > MAX_FILE_READ_SIZE_BYTES {
        return Err(refused(
            "assist.file_too_large",
            format!(
                "{} exceeds {} MiB read limit",
                canon.display(),
                MAX_FILE_READ_SIZE_BYTES >> 20
            ),
        ));
    }
    if bytes.starts_with(b"%PDF-") {
        return Err(pdf_hint_error(&canon, bytes.len() as u64));
    }
    let probe_len = bytes.len().min(8192);
    if bytes[..probe_len].contains(&0) {
        let kind = file_category(&canon, false);
        return Err(refused(
            "assist.binary_file",
            format!(
                "{} is a binary file (kind: {kind}, size: {}) and cannot be read as text with `assist.file_read`",
                canon.display(),
                format_bytes(bytes.len() as u64)
            ),
        ));
    }

    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();
    let start_line = params.start_line.unwrap_or(1).max(1);
    let max_lines = params
        .max_lines
        .unwrap_or(DEFAULT_READ_LINES)
        .clamp(1, MAX_READ_LINES);
    let max_bytes = params
        .max_bytes
        .unwrap_or(DEFAULT_READ_BYTES)
        .clamp(256, MAX_READ_BYTES);

    let rel = relative_display(&canon, &canon, &roots);
    if total_lines == 0 || start_line > total_lines {
        return Ok(FileReadReply {
            path: canon.display().to_string(),
            relative_path: rel,
            start_line,
            end_line: if total_lines == 0 {
                0
            } else {
                start_line.saturating_sub(1)
            },
            total_lines,
            truncated: false,
            content: String::new(),
        });
    }

    let mut content = String::new();
    let mut lines_taken = 0usize;
    let mut clipped_line = false;
    for &line in lines.iter().skip(start_line - 1).take(max_lines) {
        let sep = usize::from(!content.is_empty());
        let needed = sep + line.len();
        if content.len() + needed <= max_bytes {
            if sep == 1 {
                content.push('\n');
            }
            content.push_str(line);
            lines_taken += 1;
        } else if lines_taken == 0 {
            // Even the first requested line exceeds max_bytes: take a UTF-8 safe prefix.
            let mut end = max_bytes.min(line.len());
            while end > 0 && !line.is_char_boundary(end) {
                end -= 1;
            }
            content.push_str(&line[..end]);
            lines_taken = 1;
            clipped_line = true;
            break;
        } else {
            break;
        }
    }

    let end_line = start_line + lines_taken.saturating_sub(1);
    let truncated = clipped_line || end_line < total_lines;

    Ok(FileReadReply {
        path: canon.display().to_string(),
        relative_path: rel,
        start_line,
        end_line,
        total_lines,
        truncated,
        content,
    })
}

/// JSON value wrapper for [`file_read`].
pub fn file_read_value(allowed_folders: &[PathBuf], params: &FileReadParams) -> Result<Value> {
    Ok(serde_json::to_value(file_read(allowed_folders, params)?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    type Fallible = std::result::Result<(), Box<dyn std::error::Error>>;

    fn err_code(err: &Error) -> Option<&str> {
        match err {
            Error::Refused(front) => Some(front.code.as_str()),
            _ => None,
        }
    }

    #[test]
    fn resolve_granted_path_rejects_traversal_roots_and_outside_paths() -> Fallible {
        let root_dir = tempfile::tempdir()?;
        let allowed = root_dir.path().join("project");
        let secret = root_dir.path().join("secret");
        fs::create_dir_all(allowed.join("docs"))?;
        fs::create_dir_all(&secret)?;
        fs::write(allowed.join("docs/spec.md"), "ok")?;
        fs::write(secret.join("private.txt"), "top secret")?;

        let grants = vec![allowed.clone()];

        // Valid absolute & relative paths inside single granted folder.
        let via_rel = resolve_granted_path(&grants, "docs/spec.md")?;
        let via_abs =
            resolve_granted_path(&grants, &allowed.join("docs/spec.md").to_string_lossy())?;
        assert_eq!(via_rel, via_abs);

        // `..` traversal is always rejected.
        let trav_rel = resolve_granted_path(&grants, "../secret/private.txt");
        assert_eq!(
            trav_rel.as_ref().err().and_then(err_code),
            Some("assist.path_not_granted")
        );

        let trav_abs = resolve_granted_path(
            &grants,
            &format!("{}/../secret/private.txt", allowed.display()),
        );
        assert_eq!(
            trav_abs.as_ref().err().and_then(err_code),
            Some("assist.path_not_granted")
        );

        // Direct outside path (existing and non-existing) refused with path_not_granted.
        let outside = resolve_granted_path(&grants, &secret.join("private.txt").to_string_lossy());
        assert_eq!(
            outside.as_ref().err().and_then(err_code),
            Some("assist.path_not_granted")
        );

        let outside_missing = resolve_granted_path(
            &grants,
            &secret.join("does_not_exist.txt").to_string_lossy(),
        );
        assert_eq!(
            outside_missing.as_ref().err().and_then(err_code),
            Some("assist.path_not_granted")
        );

        // Bare filesystem root is rejected even if passed in allowed_folders!
        let bare_grants = vec![PathBuf::from("/")];
        let bare_res = resolve_granted_path(
            &bare_grants,
            &allowed.join("docs/spec.md").to_string_lossy(),
        );
        assert_eq!(
            bare_res.as_ref().err().and_then(err_code),
            Some("assist.path_not_granted")
        );

        let ask_root = resolve_granted_path(&grants, "/");
        assert_eq!(
            ask_root.as_ref().err().and_then(err_code),
            Some("assist.path_not_granted")
        );

        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_escaping_grant_root_are_rejected_everywhere() -> Fallible {
        use std::os::unix::fs::symlink;

        let root_dir = tempfile::tempdir()?;
        let allowed = root_dir.path().join("granted");
        let outside = root_dir.path().join("outside");
        fs::create_dir_all(&allowed)?;
        fs::create_dir_all(&outside)?;
        fs::write(allowed.join("ok.txt"), "hello inside\n")?;
        let outside_file = outside.join("secret.txt");
        fs::write(&outside_file, "SECRET_TOKEN_999\n")?;

        let escape_file_link = allowed.join("escape.txt");
        symlink(&outside_file, &escape_file_link)?;
        let escape_dir_link = allowed.join("escape_dir");
        symlink(&outside, &escape_dir_link)?;

        let grants = vec![allowed.clone()];

        // resolve_granted_path refuses symlink escaping root.
        let resolved = resolve_granted_path(&grants, "escape.txt");
        assert_eq!(
            resolved.as_ref().err().and_then(err_code),
            Some("assist.path_not_granted")
        );

        // file_read refuses symlink escaping root.
        let read_err = file_read(
            &grants,
            &FileReadParams {
                path: escape_file_link.to_string_lossy().into_owned(),
                start_line: None,
                max_lines: None,
                max_bytes: None,
            },
        );
        assert_eq!(
            read_err.as_ref().err().and_then(err_code),
            Some("assist.path_not_granted")
        );

        // folder_list skips both escaping symlinks.
        let listed = folder_list(&grants, &FolderListParams::default())?;
        assert!(listed.entries.iter().any(|e| e.relative_path == "ok.txt"));
        assert!(
            !listed
                .entries
                .iter()
                .any(|e| e.relative_path.contains("escape") || e.path.contains("secret.txt")),
            "escaping symlinks must never appear in folder_list: {:?}",
            listed.entries
        );

        // folder_search never searches through escaping symlinks.
        let searched = folder_search(
            &grants,
            &FolderSearchParams {
                query: "SECRET_TOKEN_999".into(),
                ..FolderSearchParams::default()
            },
        )?;
        assert!(
            searched.matches.is_empty(),
            "must not leak symlinked secret"
        );
        Ok(())
    }

    #[test]
    fn folder_list_supports_glob_depth_limit_and_skips_build_dirs() -> Fallible {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("workspace");
        fs::create_dir_all(root.join("datasheets"))?;
        fs::create_dir_all(root.join("cad"))?;
        fs::create_dir_all(root.join(".git/objects"))?;
        fs::create_dir_all(root.join("node_modules/pkg"))?;
        fs::create_dir_all(root.join("target/debug"))?;
        fs::write(root.join("README.md"), "# Board\n")?;
        fs::write(root.join("datasheets/mcu.pdf"), b"%PDF-1.4\n")?;
        fs::write(root.join("cad/enclosure.step"), b"ISO-10303-21;")?;
        fs::write(root.join(".git/config"), "skip")?;
        fs::write(root.join("node_modules/pkg/index.js"), "skip")?;
        fs::write(root.join("target/debug/out.bin"), "skip")?;

        let grants = vec![root.clone()];

        let all = folder_list(&grants, &FolderListParams::default())?;
        let rels: Vec<&str> = all
            .entries
            .iter()
            .map(|e| e.relative_path.as_str())
            .collect();
        assert!(rels.contains(&"README.md"));
        assert!(rels.contains(&"datasheets/mcu.pdf"));
        assert!(rels.contains(&"cad/enclosure.step"));
        assert!(
            !rels
                .iter()
                .any(|r| r.contains(".git") || r.contains("node_modules") || r.contains("target"))
        );
        let pdf_entry = all
            .entries
            .iter()
            .find(|e| e.relative_path == "datasheets/mcu.pdf")
            .ok_or("missing pdf entry")?;
        assert_eq!(pdf_entry.category, "pdf");
        let cad_entry = all
            .entries
            .iter()
            .find(|e| e.relative_path == "cad/enclosure.step")
            .ok_or("missing cad entry")?;
        assert_eq!(cad_entry.category, "cad");

        // Glob filter for PDFs.
        let pdfs = folder_list(
            &grants,
            &FolderListParams {
                glob: Some("*.pdf".into()),
                ..FolderListParams::default()
            },
        )?;
        assert_eq!(pdfs.entries.len(), 1);
        assert_eq!(pdfs.entries[0].relative_path, "datasheets/mcu.pdf");

        // Limit truncation.
        let limited = folder_list(
            &grants,
            &FolderListParams {
                limit: Some(2),
                ..FolderListParams::default()
            },
        )?;
        assert_eq!(limited.entries.len(), 2);
        assert!(limited.truncated);
        assert!(limited.total_seen > 2);

        // Multi-root listing when path is omitted.
        let root2 = dir.path().join("extra");
        fs::create_dir_all(&root2)?;
        let multi = folder_list(&[root, root2], &FolderListParams::default())?;
        assert_eq!(multi.granted_roots.len(), 2);
        assert_eq!(multi.entries.len(), 2);

        Ok(())
    }

    #[test]
    fn folder_search_finds_text_skips_binary_and_respects_case_and_limit() -> Fallible {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("docs");
        fs::create_dir_all(&root)?;
        fs::write(
            root.join("spec.md"),
            "Line 1: 3.3V Rail\nLine 2: USB-C PD\nLine 3: 3.3v buck\n",
        )?;
        fs::write(root.join("bom.csv"), "Ref,Val\nU1,ESP32-S3\n")?;
        fs::write(root.join("blob.dat"), b"3.3V\x00BINARY")?;

        let grants = vec![root];

        // Case-insensitive by default; skips NUL binary file.
        let ci = folder_search(
            &grants,
            &FolderSearchParams {
                query: "3.3v".into(),
                ..FolderSearchParams::default()
            },
        )?;
        assert_eq!(ci.matches.len(), 2);
        assert_eq!(ci.matches[0].line, 1);
        assert_eq!(ci.matches[1].line, 3);
        assert!(!ci.truncated);

        // Case-sensitive narrows to exact match.
        let cs = folder_search(
            &grants,
            &FolderSearchParams {
                query: "3.3V".into(),
                case_sensitive: Some(true),
                ..FolderSearchParams::default()
            },
        )?;
        assert_eq!(cs.matches.len(), 1);
        assert_eq!(cs.matches[0].line, 1);

        // max_matches truncation.
        let capped = folder_search(
            &grants,
            &FolderSearchParams {
                query: "3.3v".into(),
                max_matches: Some(1),
                ..FolderSearchParams::default()
            },
        )?;
        assert_eq!(capped.matches.len(), 1);
        assert!(capped.truncated);

        Ok(())
    }

    #[test]
    fn file_read_paginates_hints_pdfs_and_rejects_binary() -> Fallible {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("ctx");
        fs::create_dir_all(&root)?;
        fs::write(root.join("notes.txt"), "L1\nL2\nL3\nL4\nL5\n")?;
        fs::write(root.join("datasheet.pdf"), b"%PDF-1.7\nhello\n")?;
        fs::write(root.join("raw.bin"), b"\x89PNG\x00\x01\x02")?;

        let grants = vec![root];

        // Paginated text read.
        let page1 = file_read(
            &grants,
            &FileReadParams {
                path: "notes.txt".into(),
                start_line: Some(2),
                max_lines: Some(2),
                max_bytes: None,
            },
        )?;
        assert_eq!(page1.start_line, 2);
        assert_eq!(page1.end_line, 3);
        assert_eq!(page1.total_lines, 5);
        assert!(page1.truncated);
        assert_eq!(page1.content, "L2\nL3");

        let page2 = file_read(
            &grants,
            &FileReadParams {
                path: "notes.txt".into(),
                start_line: Some(4),
                max_lines: Some(10),
                max_bytes: None,
            },
        )?;
        assert_eq!(page2.start_line, 4);
        assert_eq!(page2.end_line, 5);
        assert!(!page2.truncated);
        assert_eq!(page2.content, "L4\nL5");

        // PDF returns actionable hint pointing to assist.document_text / assist.document_page.
        let pdf_err = file_read(
            &grants,
            &FileReadParams {
                path: "datasheet.pdf".into(),
                start_line: None,
                max_lines: None,
                max_bytes: None,
            },
        );
        let Err(Error::Refused(front)) = pdf_err else {
            return Err("expected Refused for PDF".into());
        };
        assert_eq!(front.code, "assist.use_document_tools");
        assert!(front.message.contains("assist.document_text"));
        assert!(front.message.contains("assist.document_page"));

        // Binary file with NUL bytes returns actionable error with size & kind.
        let bin_err = file_read(
            &grants,
            &FileReadParams {
                path: "raw.bin".into(),
                start_line: None,
                max_lines: None,
                max_bytes: None,
            },
        );
        let Err(Error::Refused(bin_front)) = bin_err else {
            return Err("expected Refused for binary".into());
        };
        assert_eq!(bin_front.code, "assist.binary_file");
        assert!(bin_front.message.contains("binary"));
        assert!(bin_front.message.contains("7 B"));

        Ok(())
    }
}
