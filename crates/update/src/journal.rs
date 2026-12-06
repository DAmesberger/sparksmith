//! The update's journal: each step that changes the installation is written
//! down (and flushed) before it is taken, with the identity ([`Id`]) of
//! what its target holds once it is done. A crash at any point
//! leaves a journal from which the next start can tell which steps happened
//! and undo exactly those ([`roll_back`]); a step that never happened is
//! left alone.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

/// The journal's file, in the staging folder.
pub const FILE: &str = "journal.json";
/// No journal is larger than this.
const MAX_JOURNAL: u64 = 1 << 20;

/// What a file or folder is, whatever its name. On Unix its device and
/// inode. On Windows its creation and last-write times (100 ns ticks): a
/// rename keeps both, and the unpacking that made what a step puts in place
/// set them moments before, so nothing else at that path has them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Id(pub u64, pub u64);

/// The identity of `path` itself (a link is not followed).
#[cfg(unix)]
pub fn id(path: &Path) -> Option<Id> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some(Id(meta.dev(), meta.ino()))
}

#[cfg(windows)]
pub fn id(path: &Path) -> Option<Id> {
    use std::os::windows::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some(Id(meta.creation_time(), meta.last_write_time()))
}

#[cfg(not(any(unix, windows)))]
pub fn id(_: &Path) -> Option<Id> {
    None
}

/// One step, as written before it is taken.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Entry {
    /// `target` and `other` exchanged: done when `target` is `new` (what
    /// `other` was).
    Exchange {
        target: PathBuf,
        other: PathBuf,
        new: Id,
    },
    /// `from` renamed to `to`: done when `to` is `new`.
    Move { from: PathBuf, to: PathBuf, new: Id },
    /// `target` moved to `old` (when it was there), then `placed` renamed to
    /// `target`: done when `target` is `new`.
    Replace {
        target: PathBuf,
        placed: PathBuf,
        old: Option<PathBuf>,
        new: Id,
    },
}

/// The journal of one update.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Journal {
    /// The release being installed.
    pub version: String,
    pub steps: Vec<Entry>,
    /// Every step was taken: the installation is the new version.
    pub complete: bool,
}

impl Journal {
    /// The journal in `staging`, if one was written (and reads).
    pub fn read(staging: &Path) -> Option<Journal> {
        let path = staging.join(FILE);
        if std::fs::metadata(&path).ok()?.len() > MAX_JOURNAL {
            return None;
        }
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    /// Write the journal to `staging`, flushed to disk, replacing the last.
    pub fn write(&self, staging: &Path) -> Result<(), String> {
        let path = staging.join(FILE);
        let temporary = staging.join(format!("{FILE}.new"));
        let bytes = serde_json::to_vec(self).map_err(|e| format!("the update's journal: {e}"))?;
        let mut file = std::fs::File::create(&temporary)
            .map_err(|e| format!("{}: {e}", temporary.display()))?;
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|e| format!("{}: {e}", temporary.display()))?;
        std::fs::rename(&temporary, &path).map_err(|e| format!("{}: {e}", path.display()))?;
        if let Ok(dir) = std::fs::File::open(staging) {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

/// Undo the steps that happened, newest first, each judged by what its
/// target is now. The first that can't be undone stops it, with why.
pub fn roll_back(
    steps: &[Entry],
    exchange: &dyn Fn(&Path, &Path) -> Result<(), String>,
) -> Result<(), String> {
    for step in steps.iter().rev() {
        match step {
            Entry::Exchange { target, other, new } => {
                if id(target) == Some(*new) {
                    exchange(target, other)?;
                }
            }
            Entry::Move { from, to, new } => {
                if id(to) == Some(*new) {
                    rename(to, from)?;
                }
            }
            Entry::Replace {
                target,
                placed,
                old,
                new,
            } => {
                if id(target) == Some(*new) {
                    rename(target, placed)?;
                }
                // The old file goes back where it was (also after a crash
                // between the two renames).
                if let Some(old) = old
                    && old.exists()
                    && !target.exists()
                {
                    rename(old, target)?;
                }
            }
        }
    }
    Ok(())
}

fn rename(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::rename(from, to)
        .map_err(|e| format!("moving {} back to {}: {e}", from.display(), to.display()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_journal_reads_back_and_a_damaged_one_is_none() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let journal = Journal {
            version: "0.1.0-alpha.3".into(),
            steps: vec![Entry::Move {
                from: "/a".into(),
                to: "/b".into(),
                new: Id(1, 2),
            }],
            complete: false,
        };
        journal.write(dir.path())?;
        assert_eq!(Journal::read(dir.path()), Some(journal));
        std::fs::write(dir.path().join(FILE), b"{")?;
        assert_eq!(Journal::read(dir.path()), None);
        Ok(())
    }

    #[test]
    fn only_the_steps_that_happened_are_undone() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (target, placed, old) = (
            dir.path().join("t"),
            dir.path().join("p"),
            dir.path().join("o"),
        );
        std::fs::write(&target, "old")?;
        std::fs::write(&placed, "new")?;
        let new = id(&placed).ok_or("no id")?;
        let step = Entry::Replace {
            target: target.clone(),
            placed: placed.clone(),
            old: Some(old.clone()),
            new,
        };
        let no_exchange = |_: &Path, _: &Path| Err("not used".to_string());
        // Not taken: nothing is undone.
        roll_back(std::slice::from_ref(&step), &no_exchange)?;
        assert_eq!(std::fs::read_to_string(&target)?, "old");
        // Half taken (the old file moved aside, the crash before the new
        // one's rename): the old file goes back.
        std::fs::rename(&target, &old)?;
        roll_back(std::slice::from_ref(&step), &no_exchange)?;
        assert_eq!(std::fs::read_to_string(&target)?, "old");
        // Taken: undone whole.
        std::fs::rename(&target, &old)?;
        std::fs::rename(&placed, &target)?;
        roll_back(std::slice::from_ref(&step), &no_exchange)?;
        assert_eq!(std::fs::read_to_string(&target)?, "old");
        assert_eq!(std::fs::read_to_string(&placed)?, "new");
        assert!(!old.exists());
        Ok(())
    }
}
