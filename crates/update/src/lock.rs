//! One update at a time per installation: an exclusive lock on a file beside
//! the staging folders, held while an update runs and while a start tidies
//! up, and by a session that updated itself until it ends (its library is
//! the old copy, which a second window's tidying would delete).

use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;

/// The lock file, beside the staging folders.
pub const LOCK_FILE: &str = ".sparksmith-update.lock";

/// The installation's update lock, released when dropped.
#[derive(Debug)]
pub struct Lock {
    _file: File,
}

/// The lock of the installation whose staging folders go in `dir`; None
/// while another process holds it. A lock that seems held is tried again
/// for up to a second: a process forked elsewhere in this one holds a copy
/// of a just-closed lock until it starts its program.
pub fn try_lock(dir: &Path) -> Result<Option<Lock>, String> {
    for _ in 0..20 {
        if let Some(lock) = try_once(dir)? {
            return Ok(Some(lock));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Ok(None)
}

fn try_once(dir: &Path) -> Result<Option<Lock>, String> {
    let path = dir.join(LOCK_FILE);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(Lock { _file: file })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(format!("{}: {e}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lock_is_held_until_dropped() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let first = try_lock(dir.path())?;
        assert!(first.is_some());
        assert!(try_lock(dir.path())?.is_none(), "held");
        drop(first);
        assert!(try_lock(dir.path())?.is_some(), "released");
        Ok(())
    }
}
