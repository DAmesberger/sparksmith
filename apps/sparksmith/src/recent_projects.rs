//! File › Open Recent (night finding N7): the project files last opened or
//! saved, newest first, as the menus and the command palette list them.
//! The list itself is kept per user in the settings
//! (`UserSettings::projects`); here is how a row reads and which files are
//! gone. Whether a file is still there is checked off the UI thread, so a
//! slow or unmounted volume never stalls a frame.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::time::UNIX_EPOCH;

/// Seconds between two checks of which recent files are gone.
const RECHECK_SECONDS: f64 = 2.0;

/// One Open Recent row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentItem {
    pub path: PathBuf,
    /// File name without extension (e.g. `"V4px-MAIN"`).
    pub title: String,
    /// Single formatted parent folder with home as `~` (e.g. `"~/work"`), or
    /// `"unavailable"` when the file is missing.
    pub folder: String,
    /// `"board · ~/work"` or `"board · unavailable"`, in the recovery rows'
    /// `"name · detail"` form for menus.
    pub label: String,
    pub available: bool,
    /// File modification time in Unix milliseconds (read off the UI thread).
    pub modified_unix_ms: Option<u64>,
    /// File modification time in Unix nanoseconds for thumbnail cache keys.
    pub mtime_ns: Option<u128>,
}

/// The rows of `paths`, in order; a path in `missing` reads as unavailable.
#[cfg(test)]
pub fn items(paths: &[PathBuf], missing: &BTreeSet<PathBuf>) -> Vec<RecentItem> {
    items_with_mtimes(paths, missing, &BTreeMap::new())
}

/// Like [`items`], also attaching background-polled modification timestamps.
pub fn items_with_mtimes(
    paths: &[PathBuf],
    missing: &BTreeSet<PathBuf>,
    mtimes: &BTreeMap<PathBuf, u128>,
) -> Vec<RecentItem> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    paths
        .iter()
        .map(|path| {
            let available = !missing.contains(path);
            let title = file_title(path);
            let folder = folder_display(path, available, home.as_deref());
            let label = format!("{title} · {folder}");
            let mtime_ns = available.then(|| mtimes.get(path).copied()).flatten();
            let modified_unix_ms = mtime_ns.and_then(|ns| u64::try_from(ns / 1_000_000).ok());
            RecentItem {
                path: path.clone(),
                title,
                folder,
                label,
                available,
                modified_unix_ms,
                mtime_ns,
            }
        })
        .collect()
}

/// Format a file's modification timestamp as a calm relative age string
/// (`"just now"`, `"12 min ago"`, `"2 h ago"`, `"Yesterday"`, `"4 days ago"`).
pub fn relative_age(modified_unix_ms: Option<u64>, now_ms: u64) -> String {
    let Some(modified) = modified_unix_ms else {
        return String::new();
    };
    let minutes = now_ms.saturating_sub(modified) / 60_000;
    match minutes {
        0 => "just now".to_owned(),
        1..=59 => format!("{minutes} min ago"),
        60..=1439 => format!("{} h ago", minutes / 60),
        1440..=2879 => "Yesterday".to_owned(),
        _ => format!("{} days ago", minutes / 1440),
    }
}

fn file_title(path: &Path) -> String {
    path.file_stem().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

fn folder_display(path: &Path, available: bool, home: Option<&Path>) -> String {
    if !available {
        return "unavailable".to_owned();
    }
    let folder = path.parent().unwrap_or(path);
    match home.and_then(|h| folder.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => format!("~/{}", rest.display()),
        None => folder.display().to_string(),
    }
}

/// A row's label: the file's name and its folder (home as `~`), or that it
/// is unavailable.
#[cfg(test)]
fn label(path: &Path, available: bool, home: Option<&Path>) -> String {
    let name = file_title(path);
    let folder = folder_display(path, available, home);
    format!("{name} · {folder}")
}

struct PollResult {
    missing: BTreeSet<PathBuf>,
    mtimes: BTreeMap<PathBuf, u128>,
}

/// Which recent files are gone, and their last-known modification times.
#[derive(Default)]
pub struct Availability {
    missing: BTreeSet<PathBuf>,
    mtimes: BTreeMap<PathBuf, u128>,
    pending: Option<Receiver<PollResult>>,
    checked_at: Option<f64>,
}

impl Availability {
    /// The recent files found gone at the last check.
    #[cfg(test)]
    pub fn missing(&self) -> &BTreeSet<PathBuf> {
        &self.missing
    }

    /// Build [`RecentItem`] rows for `paths` with background-polled availability
    /// and modification times.
    pub fn items(&self, paths: &[PathBuf]) -> Vec<RecentItem> {
        items_with_mtimes(paths, &self.missing, &self.mtimes)
    }

    /// Take a finished check, and start the next one every few seconds;
    /// `ctx` repaints when a check changes what is gone or updated.
    pub fn poll(&mut self, ctx: &egui::Context, paths: &[PathBuf], now: f64) {
        if let Some(pending) = &self.pending {
            match pending.try_recv() {
                Ok(result) => {
                    self.missing = result.missing;
                    self.mtimes = result.mtimes;
                    self.pending = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.pending = None,
            }
        }
        if self
            .checked_at
            .is_some_and(|at| now - at < RECHECK_SECONDS && now >= at)
        {
            return;
        }
        self.checked_at = Some(now);
        let (sender, receiver) = channel();
        let paths = paths.to_vec();
        let known_missing = self.missing.clone();
        let known_mtimes = self.mtimes.clone();
        let ctx = ctx.clone();
        std::thread::spawn(sparksmith_core::library::standards::carried(move || {
            let mut missing = BTreeSet::new();
            let mut mtimes = BTreeMap::new();
            for p in paths {
                match std::fs::metadata(&p) {
                    Ok(meta) => {
                        if let Ok(modified) = meta.modified()
                            && let Ok(dur) = modified.duration_since(UNIX_EPOCH)
                        {
                            mtimes.insert(p, dur.as_nanos());
                        }
                    }
                    Err(_) => {
                        if !p.try_exists().unwrap_or(false) {
                            missing.insert(p);
                        }
                    }
                }
            }
            if missing != known_missing || mtimes != known_mtimes {
                ctx.request_repaint();
            }
            let _ = sender.send(PollResult { missing, mtimes });
        }));
        self.pending = Some(receiver);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rows keep the list's order (newest first), name the file and its
    /// folder with home as `~`, and a missing file reads as unavailable.
    #[test]
    fn rows_name_the_file_and_mark_missing_ones() {
        let home = Path::new("/Users/someone");
        assert_eq!(
            label(
                Path::new("/Users/someone/work/board.sparksmith"),
                true,
                Some(home)
            ),
            "board · ~/work"
        );
        assert_eq!(
            label(
                Path::new("/Users/someone/board.sparksmith"),
                true,
                Some(home)
            ),
            "board · ~"
        );
        assert_eq!(
            label(Path::new("/srv/board.sparksmith"), true, Some(home)),
            "board · /srv"
        );
        assert_eq!(
            label(Path::new("/srv/old.sparksmith"), false, Some(home)),
            "old · unavailable"
        );
        let paths = vec![
            PathBuf::from("/a/new.sparksmith"),
            PathBuf::from("/a/old.sparksmith"),
        ];
        let missing = BTreeSet::from([PathBuf::from("/a/old.sparksmith")]);
        let rows = items(&paths, &missing);
        assert_eq!(
            rows.iter()
                .map(|r| (r.path.clone(), r.available))
                .collect::<Vec<_>>(),
            [(paths[0].clone(), true), (paths[1].clone(), false)]
        );
    }

    /// A check runs off the UI thread and finds the file that is gone.
    #[test]
    fn a_missing_file_is_found_off_the_ui_thread() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let there = dir.path().join("there.sparksmith");
        std::fs::write(&there, "{}")?;
        let gone = dir.path().join("gone.sparksmith");
        let ctx = egui::Context::default();
        let mut availability = Availability::default();
        let paths = vec![there, gone.clone()];
        availability.poll(&ctx, &paths, 0.0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while availability.pending.is_some() && std::time::Instant::now() < deadline {
            std::thread::yield_now();
            availability.poll(&ctx, &paths, 0.0);
        }
        assert_eq!(availability.missing(), &BTreeSet::from([gone]));
        let polled = availability.items(&paths);
        assert_eq!(polled[0].title, "there");
        assert!(polled[0].mtime_ns.is_some());
        assert_eq!(polled[1].folder, "unavailable");
        Ok(())
    }

    #[test]
    fn relative_age_formats_common_buckets() {
        let now = 10_000_000_000u64;
        assert_eq!(relative_age(None, now), "");
        assert_eq!(relative_age(Some(now - 20_000), now), "just now");
        assert_eq!(relative_age(Some(now - 5 * 60_000), now), "5 min ago");
        assert_eq!(relative_age(Some(now - 2 * 3_600_000), now), "2 h ago");
        assert_eq!(relative_age(Some(now - 26 * 3_600_000), now), "Yesterday");
        assert_eq!(relative_age(Some(now - 4 * 86_400_000), now), "4 days ago");
    }
}
