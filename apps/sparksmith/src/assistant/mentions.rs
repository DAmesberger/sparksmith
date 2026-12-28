//! The composer's files and folders (`docs/assistant-panel.md` §7): `@`
//! completes a file or folder name fuzzily from the session's attachments,
//! project files & subfolders, optional Team Shared Folder entries, or live
//! filesystem paths (`@/`, `@~/`, `@./`, `@../`, `@C:\`). Typed or pasted
//! paths (including leading `@`, quoted paths with spaces, and `\ ` escapes)
//! become the same chips and go with the message as attachments.
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

/// Files and folders the project's folder lists at most, and entries it visits.
const MAX_PROJECT_FILES: usize = 4_000;
const MAX_VISITED: usize = 20_000;
/// Folders deep the project's folder is read.
const MAX_DEPTH: usize = 8;
/// Rows the `@` list shows.
pub const MAX_ROWS: usize = 8;
/// The longest `@` query read, in characters.
const MAX_QUERY: usize = 128;

/// What kind of resource a [`Candidate`] points to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CandidateKind {
    #[default]
    File,
    Folder,
    /// Team Shared Folder file (`@team/<path>`, populated by Track F).
    TeamFile,
    /// Team Shared Folder directory (`@team/<path>/`, populated by Track F).
    TeamFolder,
}

impl CandidateKind {
    pub fn is_folder(self) -> bool {
        matches!(self, Self::Folder | Self::TeamFolder)
    }

    pub fn is_team(self) -> bool {
        matches!(self, Self::TeamFile | Self::TeamFolder)
    }
}

/// A file or folder `@` may complete to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub path: PathBuf,
    pub name: String,
    /// Where it is: its folder in the project, its parent directory, or the
    /// team folder path.
    pub detail: String,
    /// Attached or used before in this session: ranked first.
    pub known: bool,
    pub kind: CandidateKind,
    /// Compact uppercase type badge (`PDF`, `IMG`, `FOLDER`, `TEAM`, `TEXT`, `CAD`, etc.).
    pub badge: String,
}

impl Candidate {
    /// Display title in the `@` completion menu (folders carry a trailing `/`).
    pub fn menu_title(&self) -> String {
        if self.kind.is_folder() && !self.name.ends_with('/') {
            format!("{}/", self.name)
        } else {
            self.name.clone()
        }
    }

    /// Chip label inserted after `@` in the composer.
    pub fn chip_label(&self) -> String {
        self.menu_title()
    }
}

/// Short uppercase display badge for a candidate.
pub fn badge_for(path: &Path, kind: CandidateKind) -> String {
    match kind {
        CandidateKind::TeamFile | CandidateKind::TeamFolder => "TEAM".to_owned(),
        CandidateKind::Folder => "FOLDER".to_owned(),
        CandidateKind::File => sparksmith_assist::attachments::badge_for_path(path, false),
    }
}

/// A parsed live filesystem path query (`@/`, `@~/`, `@./`, `@../`, `@C:\`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathQuery {
    /// Directory whose live entries should be listed.
    pub parent_dir: PathBuf,
    /// Trailing filename/folder prefix to fuzzy-match against entries in `parent_dir`.
    pub filter: String,
    /// Display prefix (always ending with `/` or `\`) used when navigating into subfolders.
    pub display_prefix: String,
}

pub mod search;
mod traversal;

#[cfg(test)]
fn candidates(known: &[PathBuf], folder: Option<&Path>) -> Vec<Candidate> {
    traversal::collect(
        known,
        folder,
        &[],
        &std::sync::atomic::AtomicBool::new(false),
    )
    .map_or_else(Vec::new, |found| found.candidates)
}

/// Whether `query` (the text after `@`) addresses a live filesystem path.
pub fn is_path_query(query: &str) -> bool {
    query.starts_with('/')
        || query == "~"
        || query.starts_with("~/")
        || query.starts_with("~\\")
        || query == "."
        || query.starts_with("./")
        || query.starts_with(".\\")
        || query == ".."
        || query.starts_with("../")
        || query.starts_with("..\\")
        || is_windows_drive_prefix(query)
}

fn is_windows_drive_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Split a path query (`@/`, `@~/`, `@./`, `@../`, `@C:\`) into the parent
/// directory to inspect, the fuzzy filter for entries in that directory, and
/// the composer prefix for drilling into subfolders.
pub fn parse_path_query(query: &str, base_folder: Option<&Path>) -> Option<PathQuery> {
    if !is_path_query(query) {
        return None;
    }
    if query == "~" {
        return Some(PathQuery {
            parent_dir: home_dir()?,
            filter: String::new(),
            display_prefix: "~/".to_owned(),
        });
    }
    if let Some(rest) = query
        .strip_prefix("~/")
        .or_else(|| query.strip_prefix("~\\"))
    {
        let home = home_dir()?;
        let (sub, filter, display_prefix) = split_dir_and_filter(rest, "~/");
        let parent_dir = if sub.is_empty() {
            home
        } else {
            normalize_lexical(&home.join(sub))
        };
        return Some(PathQuery {
            parent_dir,
            filter: filter.to_owned(),
            display_prefix,
        });
    }
    if query == "." {
        let base = resolve_base_folder(base_folder)?;
        return Some(PathQuery {
            parent_dir: base,
            filter: String::new(),
            display_prefix: "./".to_owned(),
        });
    }
    if let Some(rest) = query
        .strip_prefix("./")
        .or_else(|| query.strip_prefix(".\\"))
    {
        let base = resolve_base_folder(base_folder)?;
        let (sub, filter, display_prefix) = split_dir_and_filter(rest, "./");
        let parent_dir = if sub.is_empty() {
            base
        } else {
            normalize_lexical(&base.join(sub))
        };
        return Some(PathQuery {
            parent_dir,
            filter: filter.to_owned(),
            display_prefix,
        });
    }
    if query == ".." {
        let base = resolve_base_folder(base_folder)?;
        let parent_dir = base.parent().map(Path::to_path_buf).unwrap_or(base);
        return Some(PathQuery {
            parent_dir,
            filter: String::new(),
            display_prefix: "../".to_owned(),
        });
    }
    if query.starts_with("../") || query.starts_with("..\\") {
        let base = resolve_base_folder(base_folder)?;
        let (dir_part, filter) = split_last_sep(query);
        let parent_dir = normalize_lexical(&base.join(dir_part));
        return Some(PathQuery {
            parent_dir,
            filter: filter.to_owned(),
            display_prefix: dir_part.replace('\\', "/"),
        });
    }
    if query.starts_with('/') {
        let (dir_part, filter) = split_last_sep(query);
        let dir_part = if dir_part.is_empty() { "/" } else { dir_part };
        return Some(PathQuery {
            parent_dir: normalize_lexical(Path::new(dir_part)),
            filter: filter.to_owned(),
            display_prefix: dir_part.to_owned(),
        });
    }
    if is_windows_drive_prefix(query) {
        if query.len() == 2 {
            let root = format!("{query}\\");
            return Some(PathQuery {
                parent_dir: PathBuf::from(&root),
                filter: String::new(),
                display_prefix: format!("{query}/"),
            });
        }
        let (dir_part, filter) = split_last_sep(query);
        let (parent_dir, display_prefix) = if dir_part.is_empty() {
            (
                PathBuf::from(format!("{}\\", &query[..2])),
                format!("{}/", &query[..2]),
            )
        } else {
            (PathBuf::from(dir_part), dir_part.to_owned())
        };
        return Some(PathQuery {
            parent_dir,
            filter: filter.to_owned(),
            display_prefix,
        });
    }
    None
}

fn resolve_base_folder(base_folder: Option<&Path>) -> Option<PathBuf> {
    base_folder
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
}

fn split_dir_and_filter<'a>(rest: &'a str, root_prefix: &str) -> (&'a str, &'a str, String) {
    match rest.rfind(['/', '\\']) {
        Some(pos) => {
            let sub = &rest[..pos];
            let filter = &rest[pos + 1..];
            let display_prefix = if sub.is_empty() {
                root_prefix.to_owned()
            } else {
                format!("{root_prefix}{}/", sub.replace('\\', "/"))
            };
            (sub, filter, display_prefix)
        }
        None => ("", rest, root_prefix.to_owned()),
    }
}

fn split_last_sep(query: &str) -> (&str, &str) {
    match query.rfind(['/', '\\']) {
        Some(pos) => (&query[..=pos], &query[pos + 1..]),
        None => ("", query),
    }
}

/// Normalize `.` and `..` components lexically without requiring the path to
/// exist on disk.
pub(crate) fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The candidates `query` matches, best first, at most [`MAX_ROWS`]: by
/// name, else by the path in its folder (or `@team/...` prefix for team
/// candidates).
pub fn rank<'a>(query: &str, candidates: &'a [Candidate]) -> Vec<&'a Candidate> {
    let mut scored: Vec<(i64, usize, &Candidate)> = candidates
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let by_name = fuzzy(query, &c.name);
            let score = by_name
                .or_else(|| fuzzy(query, &format!("{}/{}", c.detail, c.name)).map(|s| s - 20))
                .or_else(|| {
                    c.kind.is_team().then(|| {
                        fuzzy(query, &format!("team/{}", c.name)).or_else(|| {
                            fuzzy(query, &format!("team/{}/{}", c.detail, c.name)).map(|s| s - 10)
                        })
                    })?
                })?;
            Some((score + if c.known { 25 } else { 0 }, i, c))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(MAX_ROWS)
        .map(|(_, _, c)| c)
        .collect()
}

/// How well `query` matches `text`: its characters in order, case aside;
/// each one found scores, more when it follows the last or starts a word,
/// less for the characters skipped. `None` when they are not all there.
pub fn fuzzy(query: &str, text: &str) -> Option<i64> {
    let text: Vec<char> = text.to_lowercase().chars().collect();
    let mut score = 0i64;
    let mut at = 0usize;
    let mut last: Option<usize> = None;
    for q in query.to_lowercase().chars().take(MAX_QUERY) {
        let found = (at..text.len()).find(|&i| text[i] == q)?;
        score += 10;
        if last.is_some_and(|l| l + 1 == found) {
            score += 15;
        }
        if found == 0 || text.get(found - 1).is_some_and(|c| !c.is_alphanumeric()) {
            score += 10;
        }
        score -= i64::try_from(found - at).unwrap_or(i64::MAX / 4).min(1_000);
        last = Some(found);
        at = found + 1;
    }
    Some(score - i64::try_from(text.len() / 4).unwrap_or(0))
}

/// The `@` being typed before the cursor (a character index): the byte
/// where the `@` starts and the query after it. An `@` counts at the start
/// or after a space, with no space between it and the cursor.
pub fn active(text: &str, cursor: usize) -> Option<(usize, String)> {
    let end = text
        .char_indices()
        .nth(cursor)
        .map_or(text.len(), |(byte, _)| byte);
    let before = text.get(..end)?;
    let at = before.rfind('@')?;
    let query = before.get(at + 1..)?;
    if query.chars().any(char::is_whitespace) || query.chars().count() > MAX_QUERY {
        return None;
    }
    let starts_word = before
        .get(..at)
        .is_none_or(|b| b.chars().next_back().is_none_or(char::is_whitespace));
    starts_word.then(|| (at, query.to_owned()))
}

/// Paths typed or pasted in `text` that name an existing file or folder on
/// this computer: starting with `/`, `~/`, or a drive (`C:\`), with optional
/// leading `@`, quoted paths containing spaces (`"/path/my file.pdf"` or
/// `@"/path/my file.pdf"`), and backslash-escaped spaces (`\ `).
///
/// With `all` false only a finished token counts (followed by whitespace or a
/// closing quote with trailing text), so a path being typed is left alone.
pub fn typed_paths(text: &str, all: bool) -> Vec<(Range<usize>, PathBuf)> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let len = text.len();
    let mut i = 0usize;

    while i < len {
        // Skip whitespace.
        let Some(ch) = text[i..].chars().next() else {
            break;
        };
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }

        // Check for a quoted path token: optional `(` or `@` immediately before `"` or `'`.
        if let Some((range, path, next_i)) = scan_quoted_path(text, i, all) {
            out.push((range, path));
            i = next_i;
            continue;
        }

        // Otherwise scan an unquoted token, keeping `\ ` escaped spaces inside the token.
        let token_start = i;
        let mut cursor = i;
        while cursor < len {
            let Some(c) = text[cursor..].chars().next() else {
                break;
            };
            if c == '\\' && bytes.get(cursor + 1) == Some(&b' ') {
                cursor += 2;
                continue;
            }
            if c.is_whitespace() {
                break;
            }
            cursor += c.len_utf8();
        }
        let token_end = cursor;
        i = token_end;

        let finished = token_end < len;
        if !(all || finished) {
            continue;
        }
        let Some(word) = text.get(token_start..token_end) else {
            continue;
        };
        let core = word.trim_start_matches(['"', '\'', '(']);
        let lead = word.len() - core.len();
        let core = core.trim_end_matches(['"', '\'', ')', ',', ';', ':', '.']);
        if core.is_empty() {
            continue;
        }
        let raw_path = core.strip_prefix('@').unwrap_or(core);
        let unescaped = if raw_path.contains("\\ ") {
            std::borrow::Cow::Owned(raw_path.replace("\\ ", " "))
        } else {
            std::borrow::Cow::Borrowed(raw_path)
        };
        if let Some(path) = as_path(&unescaped)
            && is_attachable_path(&path)
        {
            out.push((token_start + lead..token_start + lead + core.len(), path));
        }
    }

    out
}

fn scan_quoted_path(text: &str, start: usize, all: bool) -> Option<(Range<usize>, PathBuf, usize)> {
    let rest = text.get(start..)?;
    let (prefix_len, has_at) = if rest.starts_with("@\"") || rest.starts_with("@'") {
        (1usize, true)
    } else if rest.starts_with('(')
        && (rest
            .get(1..)
            .is_some_and(|r| r.starts_with('"') || r.starts_with('\'')))
    {
        (1usize, false)
    } else if rest.starts_with('"') || rest.starts_with('\'') {
        (0usize, false)
    } else {
        return None;
    };

    let quote_pos = start + prefix_len;
    let quote_byte = *text.as_bytes().get(quote_pos)?;
    let inner_start = quote_pos + 1;
    let after_open = text.get(inner_start..)?;
    let rel_close = after_open.find(|c| c as u32 == u32::from(quote_byte) || c == '\n')?;
    let close_pos = inner_start + rel_close;
    if text.as_bytes().get(close_pos) != Some(&quote_byte) {
        return None;
    }
    let close_end = close_pos + 1;
    let finished = close_end < text.len();
    if !(all || finished) {
        return None;
    }
    let inner = text.get(inner_start..close_pos)?;
    let raw_path = inner.strip_prefix('@').unwrap_or(inner);
    let path = as_path(raw_path)?;
    if !is_attachable_path(&path) {
        return None;
    }
    let range = if has_at {
        start..close_end
    } else {
        inner_start..close_pos
    };
    Some((range, path, close_end))
}

fn is_attachable_path(path: &Path) -> bool {
    path.file_name().is_some() && (path.is_file() || path.is_dir())
}

fn as_path(word: &str) -> Option<PathBuf> {
    if let Some(rest) = word.strip_prefix("~/").or_else(|| word.strip_prefix("~\\")) {
        if rest.trim_matches(['/', '\\']).is_empty() {
            return None;
        }
        let home = home_dir()?;
        return Some(Path::new(&home).join(rest));
    }
    let drive = word.len() > 3
        && word.as_bytes()[0].is_ascii_alphabetic()
        && word.get(1..3).is_some_and(|s| s == ":\\" || s == ":/")
        && !word[3..].trim_matches(['/', '\\']).is_empty();
    let unix_abs = word.starts_with('/') && !word.trim_matches('/').is_empty();
    (unix_abs || drive).then(|| PathBuf::from(word))
}

/// A path's file name, or the path when it has none.
pub fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// Chip display name for an attached file or folder (folders carry a trailing `/`).
pub fn chip_name(path: &Path) -> String {
    let name = file_name(path);
    if path.is_dir() && !name.ends_with('/') {
        format!("{name}/")
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_at_counts_at_a_word_start_up_to_the_cursor() {
        assert_eq!(active("make @tlv", 9), Some((5, "tlv".into())));
        assert_eq!(active("@", 1), Some((0, String::new())));
        assert_eq!(active("make @tlv757p.pdf it", 20), None, "a space ends it");
        assert_eq!(active("me@example", 10), None, "inside a word");
        assert_eq!(active("make @tlv", 7), Some((5, "t".into())));
        assert_eq!(active("ä @ö", 4), Some((3, "ö".into())));
    }

    #[test]
    fn fuzzy_matches_in_order_and_ranks_word_starts_and_runs() {
        assert!(fuzzy("tlv", "tlv757p.pdf").is_some());
        assert!(fuzzy("t7p", "tlv757p.pdf").is_some());
        assert!(fuzzy("pdt", "tlv757p.pdf").is_none());
        let start = fuzzy("tlv", "tlv757p.pdf").unwrap_or(i64::MIN);
        let inside = fuzzy("tlv", "notes-atlv.pdf").unwrap_or(i64::MIN);
        assert!(start > inside, "{start} {inside}");
    }

    #[test]
    fn known_files_rank_first_and_the_list_is_bounded() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir_all(dir.path().join("datasheets"))?;
        std::fs::create_dir_all(dir.path().join(".git"))?;
        for name in ["datasheets/tlv757p.pdf", "board.sparksmith", ".git/tlv.pdf"] {
            std::fs::write(dir.path().join(name), b"x")?;
        }
        for n in 0..20 {
            std::fs::write(dir.path().join(format!("tlv-{n}.txt")), b"x")?;
        }
        let elsewhere = PathBuf::from("/elsewhere/tlv757-errata.pdf");
        let all = candidates(std::slice::from_ref(&elsewhere), Some(dir.path()));
        assert!(
            !all.iter()
                .any(|c| c.path.starts_with(dir.path().join(".git")))
        );
        // Project folders are also emitted as Folder candidates.
        assert!(all.iter().any(|c| c.name == "datasheets"
            && c.kind == CandidateKind::Folder
            && c.badge == "FOLDER"));
        let ranked = rank("tlv757", &all);
        assert_eq!(ranked[0].path, elsewhere);
        assert_eq!(ranked[1].name, "tlv757p.pdf");
        assert_eq!(ranked[1].detail, "datasheets");
        assert_eq!(ranked[1].badge, "PDF");
        assert_eq!(rank("tlv", &all).len(), MAX_ROWS);
        Ok(())
    }

    #[test]
    fn a_finished_typed_path_to_a_file_is_found() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let pdf = dir.path().join("tlv757p.pdf");
        std::fs::write(&pdf, b"%PDF-")?;
        let text = format!("from \"{}\", please", pdf.display());
        let found = typed_paths(&text, false);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1, pdf);
        assert_eq!(&text[found[0].0.clone()], pdf.display().to_string());
        // Still being typed: left alone until a space follows, or sent.
        let typing = format!("from {}", pdf.display());
        assert!(typed_paths(&typing, false).is_empty());
        assert_eq!(typed_paths(&typing, true).len(), 1);
        assert!(typed_paths("from /no/such/file.pdf ", false).is_empty());
        Ok(())
    }

    #[test]
    fn typed_paths_supports_leading_at_folders_quotes_and_escaped_spaces()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let spaced_dir = dir.path().join("My Datasheets");
        std::fs::create_dir_all(&spaced_dir)?;
        let spaced_pdf = spaced_dir.join("esp32 s3.pdf");
        std::fs::write(&spaced_pdf, b"%PDF-1.7")?;
        let plain_pdf = dir.path().join("foo.pdf");
        std::fs::write(&plain_pdf, b"%PDF-1.7")?;

        // 1. Leading `@` on file path includes `@` in the replaced range.
        let at_file = format!("check @{} please", plain_pdf.display());
        let found = typed_paths(&at_file, false);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1, plain_pdf);
        assert_eq!(
            &at_file[found[0].0.clone()],
            format!("@{}", plain_pdf.display())
        );

        // 2. Leading `@` on directory path is accepted.
        let at_dir = format!("look in @{}/ now", dir.path().display());
        let found = typed_paths(&at_dir, false);
        assert_eq!(found.len(), 1);
        assert!(found[0].1.is_dir());
        assert_eq!(
            &at_dir[found[0].0.clone()],
            format!("@{}/", dir.path().display())
        );

        // 3. Quoted path with spaces (with leading `@` includes `@"..."`).
        let at_quoted = format!("read @\"{}\" carefully", spaced_pdf.display());
        let found = typed_paths(&at_quoted, false);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1, spaced_pdf);
        assert_eq!(
            &at_quoted[found[0].0.clone()],
            format!("@\"{}\"", spaced_pdf.display())
        );

        // 4. Quoted path with spaces (without leading `@`).
        let quoted = format!("read \"{}\" carefully", spaced_pdf.display());
        let found = typed_paths(&quoted, false);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1, spaced_pdf);
        assert_eq!(
            &quoted[found[0].0.clone()],
            spaced_pdf.display().to_string()
        );

        // 5. Backslash-escaped spaces (both file and folder).
        let escaped_str = spaced_pdf.display().to_string().replace(' ', "\\ ");
        let escaped_msg = format!("open @{escaped_str} please");
        let found = typed_paths(&escaped_msg, false);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1, spaced_pdf);
        assert_eq!(&escaped_msg[found[0].0.clone()], format!("@{escaped_str}"));

        // 6. Bare root `/` or `~/` must never become a folder chip.
        assert!(typed_paths("check 5V / 3.3V rails", true).is_empty());
        assert!(typed_paths("check @/ and ~/ ", true).is_empty());
        Ok(())
    }

    #[test]
    fn parse_path_query_handles_abs_home_relative_and_windows_paths()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let q = parse_path_query("/tmp/dat", None).ok_or("expected abs query")?;
        assert_eq!(q.parent_dir, PathBuf::from("/tmp"));
        assert_eq!(q.filter, "dat");
        assert_eq!(q.display_prefix, "/tmp/");

        let q =
            parse_path_query("./datasheets/esp", Some(dir.path())).ok_or("expected rel query")?;
        assert_eq!(q.parent_dir, dir.path().join("datasheets"));
        assert_eq!(q.filter, "esp");
        assert_eq!(q.display_prefix, "./datasheets/");

        let q = parse_path_query("../", Some(dir.path())).ok_or("expected parent query")?;
        assert_eq!(q.display_prefix, "../");
        assert_eq!(q.filter, "");

        let q = parse_path_query("C:\\Users\\esp", None).ok_or("expected win query")?;
        assert_eq!(q.filter, "esp");
        assert_eq!(q.display_prefix, "C:\\Users\\");

        if home_dir().is_some() {
            let q = parse_path_query("~/Down", None).ok_or("expected home query")?;
            assert_eq!(q.filter, "Down");
            assert_eq!(q.display_prefix, "~/");
        }
        assert!(parse_path_query("tlv757", None).is_none());
        Ok(())
    }

    #[test]
    fn team_candidates_rank_with_at_team_prefix() {
        let team = vec![
            Candidate {
                path: PathBuf::from("/cache/team/acme/datasheets/esp32.pdf"),
                name: "esp32.pdf".into(),
                detail: "datasheets".into(),
                known: false,
                kind: CandidateKind::TeamFile,
                badge: "TEAM".into(),
            },
            Candidate {
                path: PathBuf::from("/cache/team/acme/datasheets"),
                name: "datasheets".into(),
                detail: "acme".into(),
                known: false,
                kind: CandidateKind::TeamFolder,
                badge: "TEAM".into(),
            },
        ];
        let ranked = rank("team/esp32", &team);
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].name, "esp32.pdf");
        assert_eq!(ranked[0].kind, CandidateKind::TeamFile);

        let ranked_dir = rank("team/data", &team);
        assert!(ranked_dir.iter().any(|c| c.name == "datasheets"
            && c.kind == CandidateKind::TeamFolder
            && c.kind.is_folder()));
    }
}
