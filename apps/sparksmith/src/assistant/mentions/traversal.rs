//! Filesystem work for completion. Only the search worker calls this.
use super::{
    Candidate, CandidateKind, MAX_DEPTH, MAX_PROJECT_FILES, MAX_VISITED, badge_for, file_name,
    normalize_lexical, parse_path_query, search::Request,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct Found {
    pub candidates: Vec<Candidate>,
    pub limited: bool,
    /// When set (live filesystem path mode), rank candidates against this
    /// trailing filename/folder filter instead of the full path query.
    pub filter_query: Option<String>,
    /// Display prefix (e.g. `"~/Downloads/"`, `"/tmp/"`, `"./datasheets/"`)
    /// when in live path-navigation mode.
    pub path_prefix: Option<String>,
}

pub(super) fn collect_request(request: &Request, cancel: &AtomicBool) -> Option<Found> {
    if let Some(pq) = parse_path_query(&request.query, request.folder.as_deref()) {
        return collect_live_dir(&pq.parent_dir, &pq.filter, &pq.display_prefix, cancel);
    }
    collect(
        &request.known,
        request.folder.as_deref(),
        &request.team_candidates,
        cancel,
    )
}

pub(super) fn collect(
    known: &[PathBuf],
    folder: Option<&Path>,
    team_candidates: &[Candidate],
    cancel: &AtomicBool,
) -> Option<Found> {
    let mut found = Found {
        candidates: Vec::new(),
        limited: known.len() > MAX_PROJECT_FILES,
        filter_query: None,
        path_prefix: None,
    };
    let mut seen = HashSet::new();
    for path in known.iter().rev().take(MAX_PROJECT_FILES) {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let kind = if path.is_dir() {
            CandidateKind::Folder
        } else {
            CandidateKind::File
        };
        push_candidate(&mut found.candidates, &mut seen, folder, path.clone(), kind, true);
    }
    for team in team_candidates {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if seen.insert(team.path.clone()) {
            found.candidates.push(team.clone());
        }
    }
    if let Some(folder_path) = folder {
        let (entries, limited) = project_entries(folder_path, cancel)?;
        for (path, kind) in entries {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            push_candidate(&mut found.candidates, &mut seen, folder, path, kind, false);
        }
        found.limited |= limited;
    }
    (!cancel.load(Ordering::Relaxed)).then_some(found)
}

fn push_candidate(
    candidates: &mut Vec<Candidate>,
    seen: &mut HashSet<PathBuf>,
    folder: Option<&Path>,
    path: PathBuf,
    kind: CandidateKind,
    known: bool,
) {
    if !seen.insert(path.clone()) {
        return;
    }
    let parent = path.parent().unwrap_or(Path::new(""));
    let detail = match folder.and_then(|folder| parent.strip_prefix(folder).ok()) {
        Some(inside) if inside.as_os_str().is_empty() => "Project folder".to_owned(),
        Some(inside) => inside.display().to_string(),
        None => parent.display().to_string(),
    };
    let badge = badge_for(&path, kind);
    candidates.push(Candidate {
        name: file_name(&path),
        detail,
        path,
        known,
        kind,
        badge,
    });
}

/// Live single-directory listing for path-navigation mode (`@/`, `@~/`, `@./`,
/// `@../`, `@C:\`). Emits both files and folders, skipping `.` and `..` (and
/// dotfiles unless `filter` starts with `.`).
fn collect_live_dir(
    dir: &Path,
    filter: &str,
    display_prefix: &str,
    cancel: &AtomicBool,
) -> Option<Found> {
    let mut found = Found {
        candidates: Vec::new(),
        limited: false,
        filter_query: Some(filter.to_owned()),
        path_prefix: Some(display_prefix.to_owned()),
    };
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Some(found);
    };
    let show_hidden = filter.starts_with('.');
    let mut remaining = MAX_VISITED;
    let detail_dir = display_prefix.trim_end_matches(['/', '\\']);
    let detail_label = if detail_dir.is_empty() {
        "/"
    } else {
        detail_dir
    };
    let mut folders = Vec::new();
    let mut files = Vec::new();
    for entry in batch(entries, &mut remaining, cancel) {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let os_name = entry.file_name();
        let name = os_name.to_string_lossy();
        if name == "." || name == ".." || (!show_hidden && name.starts_with('.')) {
            continue;
        }
        let raw_path = entry.path();
        // Single-level read (no recursion): follow symlinks so `@/tmp` or
        // symlinked Desktop/Downloads folders classify cleanly.
        let is_dir = raw_path.is_dir();
        let is_file = !is_dir && raw_path.is_file();
        if !is_dir && !is_file {
            continue;
        }
        let kind = if is_dir {
            CandidateKind::Folder
        } else {
            CandidateKind::File
        };
        let path = normalize_lexical(&raw_path);
        let badge = badge_for(&path, kind);
        let detail = if is_dir {
            format!("{detail_label} · Tab to open · Enter to attach")
        } else {
            detail_label.to_owned()
        };
        let candidate = Candidate {
            path,
            name: name.into_owned(),
            detail,
            known: false,
            kind,
            badge,
        };
        if is_dir {
            folders.push(candidate);
        } else {
            files.push(candidate);
        }
        if folders.len() + files.len() >= MAX_PROJECT_FILES {
            found.limited = true;
            break;
        }
    }
    if remaining == 0 {
        found.limited = true;
    }
    found.candidates.extend(folders);
    found.candidates.extend(files);
    (!cancel.load(Ordering::Relaxed)).then_some(found)
}

/// Consume no more than the remaining entry budget, even when entries
/// fail to read. Check cancellation before asking the filesystem for another.
fn batch(
    mut entries: impl Iterator<Item = std::io::Result<std::fs::DirEntry>>,
    remaining: &mut usize,
    cancel: &AtomicBool,
) -> Vec<std::fs::DirEntry> {
    let mut out = Vec::new();
    while *remaining > 0 && !cancel.load(Ordering::Relaxed) {
        let Some(entry) = entries.next() else {
            break;
        };
        *remaining -= 1;
        if let Ok(entry) = entry {
            out.push(entry);
        }
    }
    out.sort_by_key(std::fs::DirEntry::file_name);
    out
}

fn project_entries(
    folder: &Path,
    cancel: &AtomicBool,
) -> Option<(Vec<(PathBuf, CandidateKind)>, bool)> {
    let mut out = Vec::new();
    let mut remaining = MAX_VISITED;
    let mut limited = false;
    let mut stack = vec![(folder.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in batch(entries, &mut remaining, cancel) {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || name == "target" {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                let path = entry.path();
                if out.len() < MAX_PROJECT_FILES {
                    out.push((path.clone(), CandidateKind::Folder));
                } else {
                    limited = true;
                }
                if depth < MAX_DEPTH {
                    stack.push((path, depth + 1));
                } else {
                    limited = true;
                }
            } else if kind.is_file() {
                out.push((entry.path(), CandidateKind::File));
                if out.len() >= MAX_PROJECT_FILES {
                    out.sort_by(|a, b| a.0.cmp(&b.0));
                    return Some((out, true));
                }
            }
        }
        if remaining == 0 {
            limited = true;
            break;
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    (!cancel.load(Ordering::Relaxed)).then_some((out, limited))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    type Fallible = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn the_budget_bounds_directory_reads_before_collecting_and_sorting() -> Fallible {
        let dir = tempfile::tempdir()?;
        for n in 0..20 {
            std::fs::write(dir.path().join(n.to_string()), b"x")?;
        }
        let reads = Cell::new(0usize);
        let entries = std::fs::read_dir(dir.path())?.inspect(|_| reads.set(reads.get() + 1));
        let mut remaining = 3;
        let found = batch(entries, &mut remaining, &AtomicBool::new(false));
        assert_eq!(reads.get(), 3);
        assert_eq!(found.len(), 3);
        assert_eq!(remaining, 0);
        Ok(())
    }

    #[test]
    fn cancellation_stops_before_the_next_directory_entry() -> Fallible {
        let dir = tempfile::tempdir()?;
        for n in 0..20 {
            std::fs::write(dir.path().join(n.to_string()), b"x")?;
        }
        let cancel = AtomicBool::new(false);
        let reads = Cell::new(0usize);
        let entries = std::fs::read_dir(dir.path())?.inspect(|_| {
            reads.set(reads.get() + 1);
            if reads.get() == 2 {
                cancel.store(true, Ordering::Relaxed);
            }
        });
        let mut remaining = 20;
        let _ = batch(entries, &mut remaining, &cancel);
        assert_eq!(reads.get(), 2);
        assert!(collect(&[], Some(dir.path()), &[], &cancel).is_none());
        Ok(())
    }

    #[test]
    fn a_search_limit_is_reported_and_symlinks_are_not_followed() -> Fallible {
        let dir = tempfile::tempdir()?;
        for n in 0..MAX_PROJECT_FILES + 1 {
            std::fs::write(dir.path().join(n.to_string()), b"x")?;
        }
        let found =
            collect(&[], Some(dir.path()), &[], &AtomicBool::new(false)).ok_or("cancelled")?;
        assert_eq!(found.candidates.len(), MAX_PROJECT_FILES);
        assert!(found.limited);
        #[cfg(unix)]
        {
            let elsewhere = tempfile::tempdir()?;
            let empty = tempfile::tempdir()?;
            std::fs::write(elsewhere.path().join("private.pdf"), b"x")?;
            std::os::unix::fs::symlink(elsewhere.path(), empty.path().join("linked"))?;
            let found = collect(&[], Some(empty.path()), &[], &AtomicBool::new(false))
                .ok_or("cancelled")?;
            assert!(found.candidates.is_empty());
        }
        Ok(())
    }

    #[test]
    fn live_path_completion_lists_files_and_folders_and_filters_dotfiles() -> Fallible {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir_all(dir.path().join("datasheets"))?;
        std::fs::write(dir.path().join("esp32.pdf"), b"%PDF-")?;
        std::fs::write(dir.path().join("board.png"), b"\x89PNG")?;
        std::fs::write(dir.path().join(".secret"), b"x")?;

        let req = Request {
            query: format!("{}/", dir.path().display()),
            revision: 1,
            folder: None,
            known: Vec::new(),
            team_candidates: Vec::new(),
        };
        let found = collect_request(&req, &AtomicBool::new(false)).ok_or("cancelled")?;
        assert_eq!(found.filter_query.as_deref(), Some(""));
        assert!(found.path_prefix.is_some());
        assert!(
            found
                .candidates
                .iter()
                .any(|c| c.name == "datasheets" && c.kind == CandidateKind::Folder && c.badge == "FOLDER")
        );
        assert!(
            found
                .candidates
                .iter()
                .any(|c| c.name == "esp32.pdf" && c.kind == CandidateKind::File && c.badge == "PDF")
        );
        assert!(
            found
                .candidates
                .iter()
                .any(|c| c.name == "board.png" && c.kind == CandidateKind::File && c.badge == "IMG")
        );
        assert!(!found.candidates.iter().any(|c| c.name == ".secret"));

        // Dotfile filter reveals hidden files.
        let hidden_req = Request {
            query: format!("{}/.sec", dir.path().display()),
            ..req
        };
        let hidden = collect_request(&hidden_req, &AtomicBool::new(false)).ok_or("cancelled")?;
        assert!(hidden.candidates.iter().any(|c| c.name == ".secret"));
        Ok(())
    }

    #[test]
    fn project_traversal_emits_both_subdirectories_and_files() -> Fallible {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir_all(dir.path().join("docs/specs"))?;
        std::fs::write(dir.path().join("docs/specs/power.md"), "# Power")?;

        let found =
            collect(&[], Some(dir.path()), &[], &AtomicBool::new(false)).ok_or("cancelled")?;
        assert!(
            found
                .candidates
                .iter()
                .any(|c| c.name == "docs" && c.kind == CandidateKind::Folder)
        );
        assert!(
            found
                .candidates
                .iter()
                .any(|c| c.name == "specs" && c.kind == CandidateKind::Folder && c.detail == "docs")
        );
        assert!(
            found
                .candidates
                .iter()
                .any(|c| c.name == "power.md" && c.kind == CandidateKind::File && c.badge == "TEXT")
        );
        Ok(())
    }
}
