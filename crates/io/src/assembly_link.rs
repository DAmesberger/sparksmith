//! The linked design's file (docs/architecture/board-interface.md,
//! "Link updates"): read once, bounded, hashed, and copied into a scratch
//! folder that the engine opens. The user's linked design file is only ever
//! read; the dry run and every read work on the copy.
use crate::{Error, Result};
use sparksmith_core::ids::ContentHash;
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

/// An linked design is a `.solidcraft` file.
pub fn check_path(path: &Path) -> Result<()> {
    let ok = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("solidcraft"));
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(
            "assembly.path: the linked design is a .solidcraft design".into(),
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
    let copy = dir.path().join("linked.solidcraft");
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

/// Lightweight, debounced mtime/size watcher for a linked `.solidcraft` design.
///
/// Uses standard `std::fs::metadata` polling at a gentle ~1 Hz cadence with a
/// short debounce window (default 350 ms) so partial writes never trigger
/// premature reloads and zero extra OS-watcher dependencies are needed.
#[derive(Clone, Debug)]
pub struct LinkedDesignWatch {
    poll_interval: std::time::Duration,
    debounce: std::time::Duration,
    paused: bool,
    watched_path: Option<PathBuf>,
    last_poll: Option<std::time::Instant>,
    applied_stamp: Option<FileStamp>,
    pending: Option<(FileStamp, std::time::Instant)>,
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
            watched_path: None,
            last_poll: None,
            applied_stamp: None,
            pending: None,
        }
    }

    /// Whether auto-reload watching is currently paused.
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Pause or resume watching. Resuming resets the baseline stamp to the
    /// current on-disk file only if no file was previously tracked; if the file
    /// changed while paused, the next poll detects it cleanly.
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        if paused {
            self.pending = None;
        }
    }

    /// Reset all tracked state (e.g. when unlinked).
    pub fn clear(&mut self) {
        self.watched_path = None;
        self.last_poll = None;
        self.applied_stamp = None;
        self.pending = None;
    }

    /// Record the current on-disk stamp of `path` as already synced so a manual
    /// link or update does not immediately trigger a redundant auto-reload.
    pub fn mark_synced(&mut self, path: &Path) {
        self.watched_path = Some(path.to_path_buf());
        self.applied_stamp = FileStamp::of(path);
        self.pending = None;
    }

    /// Poll `path` at monotonic instant `now`.
    pub fn poll_at(&mut self, path: &Path, now: std::time::Instant) -> WatchEvent {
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
                .is_some_and(|last| now.saturating_duration_since(last) < self.poll_interval)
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
                if now.saturating_duration_since(first_seen) >= self.debounce {
                    self.applied_stamp = Some(current);
                    self.pending = None;
                    WatchEvent::Changed(current)
                } else {
                    WatchEvent::Debouncing
                }
            }
            _ => {
                self.pending = Some((current, now));
                if self.debounce.is_zero() {
                    self.applied_stamp = Some(current);
                    self.pending = None;
                    WatchEvent::Changed(current)
                } else {
                    WatchEvent::Debouncing
                }
            }
        }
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

        // After debounce window with stable metadata -> emits Changed once!
        let ev = watch.poll_at(&path, t1 + Duration::from_millis(350));
        assert!(matches!(ev, WatchEvent::Changed(_)), "got {ev:?}");

        // Subsequent poll without further edits -> Idle.
        assert_eq!(
            watch.poll_at(&path, t1 + Duration::from_secs(2)),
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
}
