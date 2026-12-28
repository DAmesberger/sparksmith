//! Universal local file & folder attachment pipeline for chat turns.
//!
//! Turns explicitly attached paths (from `@` mentions, typed/pasted paths, or
//! native file/folder pickers) into:
//! 1. Dynamic `Grant::folders` entries so the assistant can open explicitly
//!    attached external files and browse attached folders without being blocked.
//! 2. Provider-neutral [`Part`] blocks on the user turn:
//!    - **PDFs (`.pdf`)**: metadata + pointer to `assist.document_text` /
//!      `assist.document_page` (prepared off-thread by [`crate::documents`]).
//!    - **Images (`.png`, `.jpg`, `.jpeg`, `.webp`, `.gif`)**: bounded read
//!      (`<= 10 MiB`) encoded directly as native multimodal [`Part::Image`] when
//!      the active model declares `vision` capability.
//!    - **Text / Specs / Code / BOMs**: bounded read (`<= 256 KiB` UTF-8 safe
//!      truncation) injected as structured fenced blocks.
//!    - **Folders (`is_dir()`)**: bounded directory manifest (top 100 entries
//!      with relative paths and sizes) plus full folder read grant.
//!    - **Other binary / CAD files (`.step`, `.stp`, `.glb`, `.svg`,
//!      `.sparksmith`, `.zip`, etc.)**: path, kind, and size metadata with path
//!      grant so CAD/import tools can open them directly.

use crate::model::{Image, Part};
use base64::Engine as _;
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

/// Maximum inline image attachment size (10 MiB).
pub const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// Maximum inline text attachment size (256 KiB).
pub const MAX_TEXT_BYTES: usize = 256 * 1024;
/// Maximum entries listed in an attached folder manifest.
pub const MAX_FOLDER_ENTRIES: usize = 100;
/// Maximum subdirectory depth walked when summarizing an attached folder.
const MAX_FOLDER_DEPTH: usize = 4;
/// Maximum filesystem entries visited when summarizing an attached folder.
const MAX_FOLDER_VISITED: usize = 2_000;

/// Broad category of a local attached path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachmentKind {
    Pdf,
    Image { media_type: &'static str },
    Text,
    Folder,
    Binary,
}

/// Summary of what [`append_attachments_to_parts`] injected for a turn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AttachmentSummary {
    pub pdf_count: usize,
    pub image_parts_attached: usize,
    pub text_count: usize,
    pub folder_count: usize,
    pub binary_count: usize,
}

/// Classify a local path into an [`AttachmentKind`].
pub fn classify(path: &Path) -> AttachmentKind {
    if path.is_dir() {
        return AttachmentKind::Folder;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("pdf") => AttachmentKind::Pdf,
        Some("png") => AttachmentKind::Image {
            media_type: "image/png",
        },
        Some("jpg" | "jpeg") => AttachmentKind::Image {
            media_type: "image/jpeg",
        },
        Some("webp") => AttachmentKind::Image {
            media_type: "image/webp",
        },
        Some("gif") => AttachmentKind::Image {
            media_type: "image/gif",
        },
        Some(
            "md" | "markdown" | "txt" | "csv" | "tsv" | "json" | "toml" | "yaml" | "yml" | "xml"
            | "c" | "h" | "cpp" | "hpp" | "cc" | "hh" | "rs" | "py" | "js" | "mjs" | "cjs" | "ts"
            | "tsx" | "jsx" | "kicad_sch" | "kicad_pcb" | "kicad_mod" | "kicad_sym" | "kicad_pro"
            | "kicad_dru" | "log" | "ini" | "cfg" | "conf" | "sh" | "bat" | "ps1" | "cmake" | "mk"
            | "sql" | "html" | "css" | "spice" | "cir" | "net" | "bom",
        ) => AttachmentKind::Text,
        _ => AttachmentKind::Binary,
    }
}

/// Short uppercase display badge for a file or folder path.
pub fn badge_for_path(path: &Path, is_dir: bool) -> String {
    if is_dir {
        return "FOLDER".to_owned();
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("pdf") => "PDF".to_owned(),
        Some("png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "tif" | "tiff") => "IMG".to_owned(),
        Some(
            "kicad_sch" | "kicad_pcb" | "kicad_mod" | "kicad_sym" | "kicad_pro" | "kicad_dru"
            | "step" | "stp" | "iges" | "igs" | "glb" | "gltf" | "stl" | "obj" | "svg" | "dxf"
            | "sparksmith" | "sch" | "brd" | "gbr" | "drl",
        ) => "CAD".to_owned(),
        Some(
            "md" | "markdown" | "txt" | "csv" | "tsv" | "json" | "toml" | "yaml" | "yml" | "xml"
            | "c" | "h" | "cpp" | "hpp" | "cc" | "hh" | "rs" | "py" | "js" | "ts" | "tsx" | "jsx"
            | "log" | "ini" | "cfg" | "conf" | "sh" | "spice" | "cir" | "net" | "bom",
        ) => "TEXT".to_owned(),
        Some("zip" | "tar" | "gz" | "7z") => "ZIP".to_owned(),
        Some(other)
            if !other.is_empty()
                && other.len() <= 5
                && other.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            other.to_ascii_uppercase()
        }
        _ => "FILE".to_owned(),
    }
}

/// Merge explicitly attached file and folder paths into a `Grant::folders`
/// allowlist.
///
/// `sparksmith_automation`'s gate checks `path.starts_with(allowed)` after
/// canonicalizing both sides, so:
/// - Adding an attached folder grants read/tool access to that folder and
///   everything inside it.
/// - Adding an attached file's exact path grants access to that exact file
///   without exposing unrelated sibling files in `~/Downloads` or `~/Desktop`.
///
/// Bare filesystem roots (such as `/` or `C:\`) and paths containing `..` that
/// cannot be resolved to a clean absolute path are never added.
pub fn merge_grant_paths(folders: &mut Vec<PathBuf>, attached: &[PathBuf]) {
    for raw in attached {
        let Some(clean) = normalize_grant_path(raw) else {
            continue;
        };
        if !folders.contains(&clean) {
            folders.push(clean);
        }
    }
}

fn normalize_grant_path(path: &Path) -> Option<PathBuf> {
    let resolved = if let Ok(canon) = std::fs::canonicalize(path) {
        canon
    } else if path.is_absolute() && !path.components().any(|c| matches!(c, Component::ParentDir)) {
        path.to_path_buf()
    } else {
        let abs = std::path::absolute(path).ok()?;
        if abs.components().any(|c| matches!(c, Component::ParentDir)) {
            return None;
        }
        abs
    };
    // Never grant a bare filesystem root via an attachment.
    resolved.file_name()?;
    Some(resolved)
}

/// Append structured context blocks and multimodal [`Part::Image`] parts for
/// every local file or folder attached to a user turn.
pub fn append_attachments_to_parts(
    parts: &mut Vec<Part>,
    files: &[PathBuf],
    vision: bool,
) -> AttachmentSummary {
    let mut summary = AttachmentSummary::default();
    if files.is_empty() {
        return summary;
    }

    let mut body = String::from("Files and folders attached to this message:\n");
    let mut image_parts: Vec<Part> = Vec::new();

    for path in files {
        let name = display_name(path);
        match classify(path) {
            AttachmentKind::Pdf => {
                summary.pdf_count += 1;
                let size = file_size_label(path);
                let _ = writeln!(
                    body,
                    "- @{name} (PDF{size}, path: {}) — readable via `assist.document_text` and `assist.document_page` (title: `{name}`).",
                    path.display()
                );
            }
            AttachmentKind::Image { media_type } => {
                let meta_len = std::fs::metadata(path).ok().map(|m| m.len());
                let size = meta_len
                    .map(|n| format!(", {}", format_bytes(n)))
                    .unwrap_or_default();
                if !vision {
                    let _ = writeln!(
                        body,
                        "- @{name} (Image {media_type}{size}, path: {}) — not inlined because the active model does not declare vision support; path granted for tools.",
                        path.display()
                    );
                } else if meta_len.is_some_and(|n| n == 0) {
                    let _ = writeln!(
                        body,
                        "- @{name} (Image {media_type}, empty file, path: {}) — skipped inline image.",
                        path.display()
                    );
                } else if meta_len.is_some_and(|n| n > MAX_IMAGE_BYTES as u64) {
                    let _ = writeln!(
                        body,
                        "- @{name} (Image {media_type}{size}, path: {}) — exceeds {} MiB inline image limit; path granted for tools.",
                        path.display(),
                        MAX_IMAGE_BYTES >> 20
                    );
                } else {
                    match read_bounded_bytes(path, MAX_IMAGE_BYTES) {
                        Ok((bytes, truncated)) if !bytes.is_empty() && !truncated => {
                            let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
                            image_parts.push(Part::Image {
                                image: Image {
                                    media_type: media_type.to_owned(),
                                    data,
                                },
                            });
                            summary.image_parts_attached += 1;
                            let _ = writeln!(
                                body,
                                "- @{name} (Image {media_type}, {}, path: {}) — attached as an image part below.",
                                format_bytes(bytes.len() as u64),
                                path.display()
                            );
                        }
                        Ok((_, true)) => {
                            let _ = writeln!(
                                body,
                                "- @{name} (Image {media_type}{size}, path: {}) — exceeds {} MiB inline image limit; path granted for tools.",
                                path.display(),
                                MAX_IMAGE_BYTES >> 20
                            );
                        }
                        Ok((bytes, false)) if bytes.is_empty() => {
                            let _ = writeln!(
                                body,
                                "- @{name} (Image {media_type}, empty file, path: {}) — skipped inline image.",
                                path.display()
                            );
                        }
                        Ok(_) => {}
                        Err(err) => {
                            let _ = writeln!(
                                body,
                                "- @{name} (Image {media_type}{size}, path: {}) — could not read file: {err}.",
                                path.display()
                            );
                        }
                    }
                }
            }
            AttachmentKind::Text => {
                summary.text_count += 1;
                let size = file_size_label(path);
                match read_bounded_bytes(path, MAX_TEXT_BYTES) {
                    Ok((bytes, truncated)) => {
                        if bytes.contains(&0) {
                            let _ = writeln!(
                                body,
                                "- @{name} (Binary content{size}, path: {}) — contains NUL bytes; path granted for tools.",
                                path.display()
                            );
                        } else {
                            let text = decode_utf8_prefix(&bytes);
                            let note = if truncated {
                                format!(", truncated to {} KiB", MAX_TEXT_BYTES >> 10)
                            } else {
                                String::new()
                            };
                            let lang = path
                                .extension()
                                .and_then(|e| e.to_str())
                                .unwrap_or("")
                                .to_ascii_lowercase();
                            let fence = safe_fence(&text);
                            let _ = writeln!(
                                body,
                                "- @{name} (Text{size}{note}, path: {}):\n{fence}{lang}\n{text}\n{fence}",
                                path.display()
                            );
                        }
                    }
                    Err(err) => {
                        let _ = writeln!(
                            body,
                            "- @{name} (Text{size}, path: {}) — could not read file: {err}.",
                            path.display()
                        );
                    }
                }
            }
            AttachmentKind::Folder => {
                summary.folder_count += 1;
                let manifest = list_folder_manifest(path);
                let tool_hint = "Explore the granted folder tree with `query assist.folder_list`, `query assist.folder_search`, and `query assist.file_read`, and open any `.pdf` inside on demand via `query assist.document_text {\"path\": \"...\"}` or `query assist.document_page {\"path\": \"...\", \"page\": N}`.";
                if manifest.entries.is_empty() {
                    let _ = writeln!(
                        body,
                        "- @{name}/ (Folder, path: {}, read access granted — empty). {tool_hint}",
                        path.display()
                    );
                } else {
                    let extra = if manifest.truncated {
                        " (truncated; more entries exist)"
                    } else {
                        ""
                    };
                    let _ = writeln!(
                        body,
                        "- @{name}/ (Folder, path: {}, read access granted — {} entries shown{extra}). {tool_hint}",
                        path.display(),
                        manifest.entries.len()
                    );
                    for entry in &manifest.entries {
                        if entry.is_dir {
                            let _ = writeln!(body, "  - {}/ (folder)", entry.rel_path);
                        } else {
                            let _ = writeln!(
                                body,
                                "  - {} ({})",
                                entry.rel_path,
                                format_bytes(entry.size_bytes)
                            );
                        }
                    }
                }
            }
            AttachmentKind::Binary => {
                summary.binary_count += 1;
                let kind = binary_kind_label(path);
                let size = file_size_label(path);
                let _ = writeln!(
                    body,
                    "- @{name} ({kind}{size}, path: {}) — path granted for tools.",
                    path.display()
                );
            }
        }
    }

    parts.push(Part::text(body.trim_end().to_owned()));
    parts.extend(image_parts);
    summary
}

struct FolderManifestEntry {
    rel_path: String,
    size_bytes: u64,
    is_dir: bool,
}

struct FolderManifest {
    entries: Vec<FolderManifestEntry>,
    truncated: bool,
}

fn list_folder_manifest(root: &Path) -> FolderManifest {
    let mut entries = Vec::new();
    let mut visited = 0usize;
    let mut truncated = false;
    let mut stack = vec![(root.to_path_buf(), 0usize)];

    while let Some((dir, depth)) = stack.pop() {
        let Ok(read_dir) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<std::fs::DirEntry> = Vec::new();
        for entry in read_dir {
            if visited >= MAX_FOLDER_VISITED {
                truncated = true;
                break;
            }
            visited += 1;
            if let Ok(entry) = entry {
                children.push(entry);
            }
        }
        children.sort_by_key(std::fs::DirEntry::file_name);
        // Push subdirectories in reverse order so popping visits them lexicographically.
        let mut subdirs = Vec::new();
        for entry in children {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') || name_str == "target" {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let entry_path = entry.path();
            let rel_path = entry_path
                .strip_prefix(root)
                .unwrap_or(&entry_path)
                .to_string_lossy()
                .replace('\\', "/");
            if ft.is_dir() {
                if entries.len() < MAX_FOLDER_ENTRIES {
                    entries.push(FolderManifestEntry {
                        rel_path,
                        size_bytes: 0,
                        is_dir: true,
                    });
                } else {
                    truncated = true;
                }
                if depth + 1 < MAX_FOLDER_DEPTH {
                    subdirs.push((entry_path, depth + 1));
                } else {
                    truncated = true;
                }
            } else if ft.is_file() {
                if entries.len() < MAX_FOLDER_ENTRIES {
                    let size_bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
                    entries.push(FolderManifestEntry {
                        rel_path,
                        size_bytes,
                        is_dir: false,
                    });
                } else {
                    truncated = true;
                }
            }
        }
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
        if entries.len() >= MAX_FOLDER_ENTRIES && truncated {
            break;
        }
    }

    entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    FolderManifest { entries, truncated }
}

fn read_bounded_bytes(path: &Path, limit: usize) -> std::io::Result<(Vec<u8>, bool)> {
    let file = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > limit {
        buf.truncate(limit);
        Ok((buf, true))
    } else {
        Ok((buf, false))
    }
}

/// Decode `bytes` to UTF-8 without breaking a multibyte character at the end
/// of a byte-bounded slice.
fn decode_utf8_prefix(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_owned(),
        Err(err) if err.error_len().is_none() => {
            // Incomplete multi-byte UTF-8 sequence at the truncation boundary.
            std::str::from_utf8(&bytes[..err.valid_up_to()])
                .map(str::to_owned)
                .unwrap_or_else(|_| String::from_utf8_lossy(bytes).into_owned())
        }
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn safe_fence(content: &str) -> String {
    let mut max_run = 0usize;
    let mut run = 0usize;
    for b in content.bytes() {
        if b == b'`' {
            run += 1;
            max_run = max_run.max(run);
        } else {
            run = 0;
        }
    }
    "`".repeat(max_run.max(3) + 1)
}

fn display_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

fn file_size_label(path: &Path) -> String {
    std::fs::metadata(path)
        .ok()
        .map(|m| format!(", {}", format_bytes(m.len())))
        .unwrap_or_default()
}

fn binary_kind_label(path: &Path) -> String {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("step" | "stp") => "STEP 3D CAD".to_owned(),
        Some("glb" | "gltf") => "GLB/glTF 3D model".to_owned(),
        Some("stl" | "obj") => "3D mesh".to_owned(),
        Some("svg") => "SVG vector".to_owned(),
        Some("dxf") => "DXF CAD".to_owned(),
        Some("sparksmith") => "Sparksmith project".to_owned(),
        Some("zip" | "tar" | "gz" | "7z") => "Archive".to_owned(),
        Some(other) if !other.is_empty() => format!("{} file", other.to_ascii_uppercase()),
        _ => "Binary file".to_owned(),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    type Fallible = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn classifies_pdf_image_text_folder_and_cad_binary() -> Fallible {
        let dir = tempfile::tempdir()?;
        let sub = dir.path().join("datasheets");
        std::fs::create_dir_all(&sub)?;
        assert_eq!(classify(&sub), AttachmentKind::Folder);
        assert_eq!(classify(Path::new("/tmp/part.PDF")), AttachmentKind::Pdf);
        assert_eq!(
            classify(Path::new("/tmp/board.png")),
            AttachmentKind::Image {
                media_type: "image/png"
            }
        );
        assert_eq!(
            classify(Path::new("/tmp/photo.JPG")),
            AttachmentKind::Image {
                media_type: "image/jpeg"
            }
        );
        assert_eq!(
            classify(Path::new("/tmp/preview.webp")),
            AttachmentKind::Image {
                media_type: "image/webp"
            }
        );
        assert_eq!(classify(Path::new("/tmp/spec.md")), AttachmentKind::Text);
        assert_eq!(classify(Path::new("/tmp/bom.csv")), AttachmentKind::Text);
        assert_eq!(
            classify(Path::new("/tmp/main.kicad_sch")),
            AttachmentKind::Text
        );
        assert_eq!(
            classify(Path::new("/tmp/enclosure.step")),
            AttachmentKind::Binary
        );
        assert_eq!(classify(Path::new("/tmp/logo.svg")), AttachmentKind::Binary);
        assert_eq!(
            classify(Path::new("/tmp/board.sparksmith")),
            AttachmentKind::Binary
        );
        Ok(())
    }

    #[test]
    fn append_attachments_handles_pdf_png_markdown_folder_and_step() -> Fallible {
        let dir = tempfile::tempdir()?;
        let pdf = dir.path().join("esp32.pdf");
        std::fs::write(&pdf, b"%PDF-1.7\n")?;

        // Minimal 1x1 PNG bytes
        let png = dir.path().join("layout.png");
        let png_bytes: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
        ];
        std::fs::write(&png, png_bytes)?;

        let md = dir.path().join("requirements.md");
        std::fs::write(&md, "# Board Spec\n- 3.3V rail\n- USB-C PD\n")?;

        let folder = dir.path().join("ref_docs");
        std::fs::create_dir_all(folder.join("sub"))?;
        std::fs::write(folder.join("bom.csv"), "Ref,Val\nR1,10k\n")?;
        std::fs::write(folder.join("sub/notes.txt"), "hello")?;
        std::fs::write(folder.join(".hidden"), "skip")?;

        let step = dir.path().join("housing.step");
        std::fs::write(&step, b"ISO-10303-21;")?;

        let files = vec![pdf, png, md, folder, step];
        let mut parts = vec![Part::text("Please review these attachments.")];
        let summary = append_attachments_to_parts(&mut parts, &files, true);

        assert_eq!(summary.pdf_count, 1);
        assert_eq!(summary.image_parts_attached, 1);
        assert_eq!(summary.text_count, 1);
        assert_eq!(summary.folder_count, 1);
        assert_eq!(summary.binary_count, 1);
        // 1 original text + 1 attachment summary text + 1 inline image part
        assert_eq!(parts.len(), 3);

        let Part::Text { text, .. } = &parts[1] else {
            return Err("expected text attachment block".into());
        };
        assert!(text.contains("@esp32.pdf (PDF"));
        assert!(text.contains("assist.document_text"));
        assert!(text.contains("@layout.png (Image image/png"));
        assert!(text.contains("@requirements.md (Text"));
        assert!(text.contains("# Board Spec"));
        assert!(text.contains("@ref_docs/ (Folder"));
        assert!(text.contains("assist.folder_list"));
        assert!(text.contains("assist.folder_search"));
        assert!(text.contains("assist.file_read"));
        assert!(text.contains("assist.document_text"));
        assert!(text.contains("assist.document_page"));
        assert!(text.contains("bom.csv"));
        assert!(text.contains("sub/notes.txt"));
        assert!(!text.contains(".hidden"));
        assert!(text.contains("@housing.step (STEP 3D CAD"));

        let Part::Image { image } = &parts[2] else {
            return Err("expected image part".into());
        };
        assert_eq!(image.media_type, "image/png");
        let decoded = base64::engine::general_purpose::STANDARD.decode(&image.data)?;
        assert_eq!(decoded, png_bytes);
        Ok(())
    }

    #[test]
    fn non_vision_models_do_not_receive_image_parts() -> Fallible {
        let dir = tempfile::tempdir()?;
        let png = dir.path().join("shot.png");
        std::fs::write(&png, b"\x89PNG\r\n\x1a\n")?;

        let mut parts = Vec::new();
        let summary = append_attachments_to_parts(&mut parts, &[png], false);
        assert_eq!(summary.image_parts_attached, 0);
        assert_eq!(parts.len(), 1);
        let Part::Text { text, .. } = &parts[0] else {
            return Err("expected text part".into());
        };
        assert!(text.contains("does not declare vision support"));
        Ok(())
    }

    #[test]
    fn text_truncation_is_utf8_safe_and_bounded() -> Fallible {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("large.txt");
        // Fill past MAX_TEXT_BYTES with 3-byte UTF-8 characters ('é' is 2 bytes, '€' is 3 bytes)
        let mut content = String::new();
        content.push('a'); // offset alignment so 3-byte char straddles MAX_TEXT_BYTES
        while content.len() < MAX_TEXT_BYTES + 128 {
            content.push('€');
        }
        std::fs::write(&path, content.as_bytes())?;

        let mut parts = Vec::new();
        let summary = append_attachments_to_parts(&mut parts, &[path], true);
        assert_eq!(summary.text_count, 1);
        let Part::Text { text, .. } = &parts[0] else {
            return Err("expected text part".into());
        };
        assert!(text.contains("truncated to 256 KiB"));
        assert!(text.contains('€'));
        assert!(
            !text.contains('\u{FFFD}'),
            "must not produce replacement char at boundary"
        );
        Ok(())
    }

    #[test]
    fn merge_grant_paths_grants_attached_folders_and_exact_files_and_rejects_roots() -> Fallible {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().join("datasheets");
        std::fs::create_dir_all(&folder)?;
        let file = dir.path().join("external.pdf");
        std::fs::write(&file, b"%PDF-")?;

        let mut folders = Vec::new();
        merge_grant_paths(
            &mut folders,
            &[folder.clone(), file.clone(), PathBuf::from("/")],
        );
        let canon_folder = std::fs::canonicalize(&folder)?;
        let canon_file = std::fs::canonicalize(&file)?;
        assert!(folders.contains(&canon_folder));
        assert!(folders.contains(&canon_file));
        assert!(!folders.contains(&PathBuf::from("/")));

        // Verify exact-path grant allows the attached file & folder contents via automation Grant
        let grant =
            sparksmith_automation::Grant::new(sparksmith_automation::Mode::AllowAll, folders);
        let session = sparksmith_automation::Session::default();
        let allow_file = session.check_request(
            &grant,
            &serde_json::json!({
                "command": "project.save",
                "params": {"path": canon_file.to_string_lossy()}
            }),
        );
        assert!(
            matches!(allow_file, sparksmith_automation::Decision::Run),
            "attached external file must be allowed by grant: {allow_file:?}"
        );
        let sibling = dir.path().join("unattached_secret.sparksmith");
        std::fs::write(&sibling, b"{}")?;
        let canon_sibling = std::fs::canonicalize(&sibling)?;
        let deny_sibling = session.check_request(
            &grant,
            &serde_json::json!({
                "command": "project.save",
                "params": {"path": canon_sibling.to_string_lossy()}
            }),
        );
        assert!(
            matches!(
                deny_sibling,
                sparksmith_automation::Decision::Refuse(ref err) if err.code == "gate.path_outside"
            ),
            "unattached sibling file must remain refused with gate.path_outside: {deny_sibling:?}"
        );
        let inside_folder = folder.join("board.sparksmith");
        std::fs::write(&inside_folder, b"{}")?;
        let canon_inside = std::fs::canonicalize(&inside_folder)?;
        let allow_inside = session.check_request(
            &grant,
            &serde_json::json!({
                "command": "project.save",
                "params": {"path": canon_inside.to_string_lossy()}
            }),
        );
        assert!(
            matches!(allow_inside, sparksmith_automation::Decision::Run),
            "file inside attached folder must be allowed by grant: {allow_inside:?}"
        );
        Ok(())
    }
}
