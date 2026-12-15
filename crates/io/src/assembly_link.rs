//! The linked design's file (docs/architecture/board-interface.md,
//! "Link updates"): read once, bounded, hashed, and copied into a scratch
//! folder that the engine opens. The user's linked design file is only ever
//! read; the dry run and every read work on the copy.
use crate::{Error, Result};
use sparksmith_core::ids::ContentHash;
use sparksmith_core::model::assembly_link::{AssemblyLinkId, MAX_ASSEMBLY_LINKS};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};

/// The largest linked design read (it carries the linked board's
/// bodies, so it may be large).
pub const MAX_LINKED_DESIGN_BYTES: u64 = 512 * 1024 * 1024;

/// A linked design read from disk: its bytes' hash and a scratch copy the
/// engine opens. The copy and its folder go when this is dropped.
pub struct LinkedDesignCopy {
    pub hash: ContentHash,
    /// The scratch copy.
    pub path: PathBuf,
    /// The folder the user keeps the linked design in, against which its
    /// relative link paths resolve.
    pub folder: PathBuf,
    dir: tempfile::TempDir,
}

impl LinkedDesignCopy {
    /// The scratch folder, for files the dry run writes beside the copy.
    pub fn scratch(&self) -> &Path {
        self.dir.path()
    }
}

/// Default SolidCraft native design extension (without dot).
pub const DEFAULT_DESIGN_EXTENSION: &str = "sc";
/// Legacy SolidCraft native design extension still accepted everywhere (without dot).
pub const LEGACY_DESIGN_EXTENSION: &str = "solidcraft";

/// Whether `ext` is a supported SolidCraft design extension (`.sc` or `.solidcraft`).
pub fn is_supported_extension(ext: &std::ffi::OsStr) -> bool {
    ext.eq_ignore_ascii_case(DEFAULT_DESIGN_EXTENSION)
        || ext.eq_ignore_ascii_case(LEGACY_DESIGN_EXTENSION)
}

/// Canonical lowercase extension for a validated design path (defaults to `"sc"`).
pub(crate) fn normalized_extension(path: &Path) -> &'static str {
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(LEGACY_DESIGN_EXTENSION))
    {
        LEGACY_DESIGN_EXTENSION
    } else {
        DEFAULT_DESIGN_EXTENSION
    }
}

/// A linked design is a `.sc` (default) or `.solidcraft` (legacy) file.
pub fn check_path(path: &Path) -> Result<()> {
    let ok = path.extension().is_some_and(is_supported_extension);
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(
            "assembly.path: the linked design is a .sc or .solidcraft design".into(),
        ))
    }
}

/// The hash of the linked design at `path` now, or `None` when it is not there.
pub fn hash(path: &Path) -> Result<Option<ContentHash>> {
    if !path.try_exists()? {
        return Ok(None);
    }
    Ok(Some(sparksmith_core::interface::assembly_link::file_hash(
        &read(path)?,
    )))
}

fn read(path: &Path) -> Result<Vec<u8>> {
    read_file(&std::fs::File::open(path)?)
}

fn read_file(file: &std::fs::File) -> Result<Vec<u8>> {
    if file.metadata()?.len() > MAX_LINKED_DESIGN_BYTES {
        return Err(Error::TooLarge("the linked design exceeds 512 MiB".into()));
    }
    let mut bytes = Vec::new();
    file.take(MAX_LINKED_DESIGN_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_LINKED_DESIGN_BYTES {
        return Err(Error::TooLarge("the linked design exceeds 512 MiB".into()));
    }
    Ok(bytes)
}

/// Hold a shared lock on the reviewed assembly through the publication decision.
/// A replacing writer must take the exclusive lock on the current file, check
/// that the name still identifies it, and hold the lock across its rename.
pub(crate) fn hold_reviewed(path: &Path, expected: ContentHash) -> Result<std::fs::File> {
    let changed = || {
        Error::Document(sparksmith_core::Error::Conflict(
            "interface.preview_changed: the linked design changed; preview the publication again"
                .into(),
        ))
    };
    let file = std::fs::File::open(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => changed(),
        _ => e.into(),
    })?;
    file.lock_shared()?;
    if sparksmith_core::interface::assembly_link::file_hash(&read_file(&file)?) != expected
        || !crate::persistence::still_at(&file, path)?
    {
        return Err(changed());
    }
    Ok(file)
}

/// Read the linked design at `path` once and copy it into a new scratch folder.
pub fn copy(path: &Path) -> Result<LinkedDesignCopy> {
    check_path(path)?;
    let bytes = read(path)?;
    let dir = tempfile::Builder::new()
        .prefix("sparksmith-linked-design-")
        .tempdir()?;
    let ext = normalized_extension(path);
    let copy = dir.path().join(format!("linked.{ext}"));
    std::fs::write(&copy, &bytes)?;
    let folder = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    Ok(LinkedDesignCopy {
        hash: sparksmith_core::interface::assembly_link::file_hash(&bytes),
        path: copy,
        folder,
        dir,
    })
}

/// Lightweight metadata fingerprint (mtime + byte length) for change detection
/// of a linked `.solidcraft` design on disk without reading the file body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStamp {
    pub modified: std::time::SystemTime,
    pub len: u64,
}

impl FileStamp {
    /// Sample the current file metadata stamp at `path`; `None` if missing or
    /// unreadable.
    pub fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(Self {
            modified: meta.modified().ok()?,
            len: meta.len(),
        })
    }
}

/// Result of one poll step on [`LinkedDesignWatch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchEvent {
    /// No change detected (or watcher is paused / within poll cadence).
    Idle,
    /// A metadata change was observed and is waiting for the quiet debounce
    /// window so an in-progress save can finish flushing.
    Debouncing,
    /// A metadata change remained stable across the debounce window; caller
    /// should reload the linked design off the UI thread.
    Changed(FileStamp),
}

/// Per-link polling and debounce state inside [`LinkedDesignWatch`].
#[derive(Clone, Debug, Default)]
pub struct WatchEntry {
    paused: bool,
    watched_path: Option<PathBuf>,
    last_poll: Option<std::time::Instant>,
    applied_stamp: Option<FileStamp>,
    pending: Option<(FileStamp, std::time::Instant)>,
}

impl WatchEntry {
    fn mark_synced(&mut self, path: &Path) {
        self.watched_path = Some(path.to_path_buf());
        self.applied_stamp = FileStamp::of(path);
        self.pending = None;
    }

    fn poll_at(
        &mut self,
        path: &Path,
        now: std::time::Instant,
        poll_interval: std::time::Duration,
        debounce: std::time::Duration,
    ) -> WatchEvent {
        if self.paused {
            return WatchEvent::Idle;
        }
        if self.watched_path.as_deref() != Some(path) {
            self.watched_path = Some(path.to_path_buf());
            self.applied_stamp = FileStamp::of(path);
            self.pending = None;
            self.last_poll = Some(now);
            return WatchEvent::Idle;
        }
        if self.pending.is_none()
            && self
                .last_poll
                .is_some_and(|last| now.saturating_duration_since(last) < poll_interval)
        {
            return WatchEvent::Idle;
        }
        self.last_poll = Some(now);
        let Some(current) = FileStamp::of(path) else {
            self.pending = None;
            return WatchEvent::Idle;
        };
        if self.applied_stamp == Some(current) {
            self.pending = None;
            return WatchEvent::Idle;
        }
        match self.pending {
            Some((stamp, first_seen)) if stamp == current => {
                if now.saturating_duration_since(first_seen) >= debounce {
                    // Do NOT mark `current` consumed during polling: the caller
                    // must explicitly acknowledge the stamp once reviewed so
                    // concurrent multi-link edits are never dropped.
                    WatchEvent::Changed(current)
                } else {
                    WatchEvent::Debouncing
                }
            }
            _ => {
                self.pending = Some((current, now));
                if debounce.is_zero() {
                    WatchEvent::Changed(current)
                } else {
                    WatchEvent::Debouncing
                }
            }
        }
    }
}

/// Sentinel key used by the single-path convenience methods (`poll_at`, `mark_synced`).
const DEFAULT_WATCH_LINK: AssemblyLinkId = AssemblyLinkId(0);

/// Lightweight, debounced mtime/size watcher for up to [`MAX_ASSEMBLY_LINKS`]
/// linked `.sc` / `.solidcraft` designs simultaneously.
///
/// Uses standard `std::fs::metadata` polling at a gentle ~1 Hz cadence with a
/// short debounce window (default 350 ms) so partial writes never trigger
/// premature reloads and zero extra OS-watcher dependencies are needed.
#[derive(Clone, Debug)]
pub struct LinkedDesignWatch {
    poll_interval: std::time::Duration,
    debounce: std::time::Duration,
    paused: bool,
    entries: BTreeMap<AssemblyLinkId, WatchEntry>,
}

impl Default for LinkedDesignWatch {
    fn default() -> Self {
        Self::new(
            std::time::Duration::from_secs(1),
            std::time::Duration::from_millis(350),
        )
    }
}

impl LinkedDesignWatch {
    /// Create a watcher with explicit poll interval and debounce duration.
    pub fn new(poll_interval: std::time::Duration, debounce: std::time::Duration) -> Self {
        Self {
            poll_interval,
            debounce,
            paused: false,
            entries: BTreeMap::new(),
        }
    }

    /// Whether auto-reload watching is currently paused globally.
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Pause or resume watching across all links. Resuming keeps previously
    /// applied baseline stamps so files changed while paused are detected on
    /// the next poll.
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        if paused {
            for entry in self.entries.values_mut() {
                entry.pending = None;
            }
        }
    }

    /// Whether a specific link is paused (either globally or individually).
    pub fn is_link_paused(&self, id: AssemblyLinkId) -> bool {
        self.paused || self.entries.get(&id).is_some_and(|e| e.paused)
    }

    /// Pause or resume watching for a specific link `id`.
    pub fn set_link_paused(&mut self, id: AssemblyLinkId, paused: bool) {
        if self.entries.len() >= MAX_ASSEMBLY_LINKS && !self.entries.contains_key(&id) {
            return;
        }
        let entry = self.entries.entry(id).or_default();
        entry.paused = paused;
        if paused {
            entry.pending = None;
        }
    }

    /// Reset all tracked state (e.g. when all links are removed).
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Drop tracked state for one link `id`.
    pub fn remove_link(&mut self, id: AssemblyLinkId) {
        self.entries.remove(&id);
    }

    /// Keep only entries whose link ids appear in `active`.
    pub fn retain_links(&mut self, active: &BTreeSet<AssemblyLinkId>) {
        self.entries.retain(|id, _| active.contains(id));
    }

    /// Number of currently tracked link entries.
    pub fn tracked_count(&self) -> usize {
        self.entries.len()
    }

    /// Record the current on-disk stamp of `path` as already synced on the
    /// default single-link slot.
    pub fn mark_synced(&mut self, path: &Path) {
        self.mark_link_synced(DEFAULT_WATCH_LINK, path);
    }

    /// Record the current on-disk stamp of `path` as already synced for `id`
    /// so a manual link or update does not immediately trigger a redundant reload.
    pub fn mark_link_synced(&mut self, id: AssemblyLinkId, path: &Path) {
        if id != DEFAULT_WATCH_LINK
            && self.entries.len() >= MAX_ASSEMBLY_LINKS
            && !self.entries.contains_key(&id)
        {
            return;
        }
        self.entries.entry(id).or_default().mark_synced(path);
    }

    /// Acknowledge a reviewed `stamp` on the default single-link slot so
    /// subsequent polls stop emitting `WatchEvent::Changed(stamp)`.
    pub fn acknowledge(&mut self, stamp: FileStamp) {
        self.acknowledge_link(DEFAULT_WATCH_LINK, stamp);
    }

    /// Acknowledge a reviewed `stamp` for a specific link `id` so subsequent
    /// polls return `WatchEvent::Idle` until the file changes again.
    pub fn acknowledge_link(&mut self, id: AssemblyLinkId, stamp: FileStamp) {
        if id != DEFAULT_WATCH_LINK
            && self.entries.len() >= MAX_ASSEMBLY_LINKS
            && !self.entries.contains_key(&id)
        {
            return;
        }
        let entry = self.entries.entry(id).or_default();
        entry.applied_stamp = Some(stamp);
        if entry.pending.is_some_and(|(s, _)| s == stamp) {
            entry.pending = None;
        }
    }

    /// Poll `path` at monotonic instant `now` on the default single-link slot.
    pub fn poll_at(&mut self, path: &Path, now: std::time::Instant) -> WatchEvent {
        self.poll_link_at(DEFAULT_WATCH_LINK, path, now)
    }

    /// Poll a specific link `id` at `path` at monotonic instant `now`.
    pub fn poll_link_at(
        &mut self,
        id: AssemblyLinkId,
        path: &Path,
        now: std::time::Instant,
    ) -> WatchEvent {
        if self.paused {
            return WatchEvent::Idle;
        }
        if id != DEFAULT_WATCH_LINK
            && self.entries.len() >= MAX_ASSEMBLY_LINKS
            && !self.entries.contains_key(&id)
        {
            return WatchEvent::Idle;
        }
        let poll_interval = self.poll_interval;
        let debounce = self.debounce;
        self.entries
            .entry(id)
            .or_default()
            .poll_at(path, now, poll_interval, debounce)
    }

    /// Poll a batch of `(AssemblyLinkId, PathBuf)` pairs (bounded to
    /// [`MAX_ASSEMBLY_LINKS`]), pruning stale entries for unlinked designs.
    pub fn poll_links_at(
        &mut self,
        links: &[(AssemblyLinkId, PathBuf)],
        now: std::time::Instant,
    ) -> Vec<(AssemblyLinkId, WatchEvent)> {
        let active: BTreeSet<AssemblyLinkId> = links
            .iter()
            .take(MAX_ASSEMBLY_LINKS)
            .map(|(id, _)| *id)
            .collect();
        self.retain_links(&active);
        if self.paused {
            return links
                .iter()
                .take(MAX_ASSEMBLY_LINKS)
                .map(|(id, _)| (*id, WatchEvent::Idle))
                .collect();
        }
        let mut out = Vec::with_capacity(active.len());
        for (id, path) in links.iter().take(MAX_ASSEMBLY_LINKS) {
            let ev = self.poll_link_at(*id, path, now);
            out.push((*id, ev));
        }
        out
    }
}

#[cfg(test)]
mod watch_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn debounces_and_detects_linked_design_changes_on_disk() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("linked.solidcraft");
        std::fs::write(&path, b"v1")?;

        let t0 = Instant::now();
        let mut watch = LinkedDesignWatch::new(Duration::from_secs(1), Duration::from_millis(300));

        // Initial poll records baseline without firing a spurious reload.
        assert_eq!(watch.poll_at(&path, t0), WatchEvent::Idle);

        // Modify file on disk (different length guarantees distinct FileStamp even on coarse fs).
        std::fs::write(&path, b"v2-updated-body")?;

        // Within poll interval -> still idle.
        assert_eq!(
            watch.poll_at(&path, t0 + Duration::from_millis(200)),
            WatchEvent::Idle
        );

        // After poll interval -> enters Debouncing window.
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(watch.poll_at(&path, t1), WatchEvent::Debouncing);

        // Mid-debounce -> still Debouncing.
        assert_eq!(
            watch.poll_at(&path, t1 + Duration::from_millis(150)),
            WatchEvent::Debouncing
        );

        // After debounce window with stable metadata -> emits Changed without consuming it.
        let ev = watch.poll_at(&path, t1 + Duration::from_millis(350));
        let WatchEvent::Changed(stamp_v2) = ev else {
            return Err(std::io::Error::other(format!(
                "expected Changed, got {ev:?}"
            )));
        };

        // Polling again BEFORE explicit acknowledgement still reports Changed (never dropped!).
        assert_eq!(
            watch.poll_at(&path, t1 + Duration::from_secs(2)),
            WatchEvent::Changed(stamp_v2)
        );

        // Once explicitly acknowledged after review -> Idle.
        watch.acknowledge(stamp_v2);
        assert_eq!(
            watch.poll_at(&path, t1 + Duration::from_secs(3)),
            WatchEvent::Idle
        );

        // Pausing suppresses detection until resumed.
        watch.set_paused(true);
        std::fs::write(&path, b"v3-while-paused-longer")?;
        assert_eq!(
            watch.poll_at(&path, t1 + Duration::from_secs(4)),
            WatchEvent::Idle
        );
        watch.set_paused(false);
        let t2 = t1 + Duration::from_secs(5);
        assert_eq!(watch.poll_at(&path, t2), WatchEvent::Debouncing);
        assert!(matches!(
            watch.poll_at(&path, t2 + Duration::from_millis(350)),
            WatchEvent::Changed(_)
        ));
        Ok(())
    }

    #[test]
    fn check_path_and_copy_accept_sc_and_legacy_solidcraft() -> crate::Result<()> {
        let dir = tempfile::tempdir()?;
        let sc = dir.path().join("chassis.sc");
        let legacy = dir.path().join("chassis.solidcraft");
        let upper = dir.path().join("CHASSIS.SC");
        let invalid = dir.path().join("chassis.step");

        std::fs::write(&sc, b"sc-bytes")?;
        std::fs::write(&legacy, b"legacy-bytes")?;
        std::fs::write(&upper, b"upper-bytes")?;

        check_path(&sc)?;
        check_path(&legacy)?;
        check_path(&upper)?;
        assert!(check_path(&invalid).is_err());

        let copied_sc = copy(&sc)?;
        assert_eq!(
            copied_sc.path.extension().and_then(|e| e.to_str()),
            Some("sc")
        );
        let copied_legacy = copy(&legacy)?;
        assert_eq!(
            copied_legacy.path.extension().and_then(|e| e.to_str()),
            Some("solidcraft")
        );
        Ok(())
    }

    #[test]
    fn multi_link_watch_tracks_independent_sc_and_solidcraft_links() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let link_a = (AssemblyLinkId(1), dir.path().join("frame.sc"));
        let link_b = (AssemblyLinkId(2), dir.path().join("heatsink.solidcraft"));
        std::fs::write(&link_a.1, b"a-v1")?;
        std::fs::write(&link_b.1, b"b-v1")?;

        let t0 = Instant::now();
        let mut watch = LinkedDesignWatch::new(Duration::from_secs(1), Duration::from_millis(200));
        let links = vec![link_a.clone(), link_b.clone()];

        // Baseline poll records both without firing.
        let init = watch.poll_links_at(&links, t0);
        assert_eq!(
            init,
            vec![
                (AssemblyLinkId(1), WatchEvent::Idle),
                (AssemblyLinkId(2), WatchEvent::Idle),
            ]
        );
        assert_eq!(watch.tracked_count(), 2);

        // Edit only link_a (.sc) -> link_a debounces and fires, link_b stays Idle.
        std::fs::write(&link_a.1, b"a-v2-modified-bytes")?;
        let t1 = t0 + Duration::from_secs(1);
        let ev1 = watch.poll_links_at(&links, t1);
        assert_eq!(
            ev1,
            vec![
                (AssemblyLinkId(1), WatchEvent::Debouncing),
                (AssemblyLinkId(2), WatchEvent::Idle),
            ]
        );
        let ev2 = watch.poll_links_at(&links, t1 + Duration::from_millis(250));
        let WatchEvent::Changed(stamp_a) = ev2[0].1 else {
            return Err(std::io::Error::other(format!(
                "expected link_a Changed, got {ev2:?}"
            )));
        };
        assert_eq!(ev2[1], (AssemblyLinkId(2), WatchEvent::Idle));
        watch.acknowledge_link(AssemblyLinkId(1), stamp_a);

        // Pause only link_b -> editing link_b stays Idle while link_a still watches.
        watch.set_link_paused(AssemblyLinkId(2), true);
        assert!(watch.is_link_paused(AssemblyLinkId(2)));
        assert!(!watch.is_link_paused(AssemblyLinkId(1)));
        std::fs::write(&link_b.1, b"b-v2-paused-bytes")?;
        let t2 = t1 + Duration::from_secs(2);
        let ev3 = watch.poll_links_at(&links, t2);
        assert_eq!(ev3[1], (AssemblyLinkId(2), WatchEvent::Idle));

        // Resume link_b AND edit link_a in the same debounce window -> BOTH emit Changed
        // and acknowledging link_a leaves link_b unacknowledged until reviewed!
        watch.set_link_paused(AssemblyLinkId(2), false);
        std::fs::write(&link_a.1, b"a-v3-simultaneous-edit-bytes")?;
        let t3 = t2 + Duration::from_secs(1);
        assert_eq!(
            watch.poll_links_at(&links, t3),
            vec![
                (AssemblyLinkId(1), WatchEvent::Debouncing),
                (AssemblyLinkId(2), WatchEvent::Debouncing),
            ]
        );
        let ev4 = watch.poll_links_at(&links, t3 + Duration::from_millis(250));
        let (WatchEvent::Changed(stamp_a3), WatchEvent::Changed(stamp_b2)) = (ev4[0].1, ev4[1].1)
        else {
            return Err(std::io::Error::other(format!(
                "expected both links Changed, got {ev4:?}"
            )));
        };
        // Acknowledge only link_a -> link_a goes Idle while link_b stays Changed!
        watch.acknowledge_link(AssemblyLinkId(1), stamp_a3);
        let ev5 = watch.poll_links_at(&links, t3 + Duration::from_secs(2));
        assert_eq!(
            ev5,
            vec![
                (AssemblyLinkId(1), WatchEvent::Idle),
                (AssemblyLinkId(2), WatchEvent::Changed(stamp_b2)),
            ]
        );
        // Acknowledge link_b -> both Idle.
        watch.acknowledge_link(AssemblyLinkId(2), stamp_b2);
        assert_eq!(
            watch.poll_links_at(&links, t3 + Duration::from_secs(4)),
            vec![
                (AssemblyLinkId(1), WatchEvent::Idle),
                (AssemblyLinkId(2), WatchEvent::Idle),
            ]
        );

        // Removing link_a from active list prunes its WatchEntry.
        let remaining = vec![link_b];
        let _ = watch.poll_links_at(&remaining, t3 + Duration::from_secs(6));
        assert_eq!(watch.tracked_count(), 1);
        Ok(())
    }
}
