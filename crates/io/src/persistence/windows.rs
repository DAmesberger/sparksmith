//! Replacing a file on Windows.
//!
//! Windows refuses to rename over a file that is open
//! (`MoveFileExW`: access denied, os error 5), also when it is our own
//! handle that has it open, so a save here holds no handle of the file it
//! replaces: writers exclude each other with [`SaveLock`] instead of a lock
//! on the file itself. `std::fs::rename` replaces atomically, and where the
//! volume can (NTFS) also a file others have open shared for deletion, as
//! every Sparksmith reader does. Where it cannot, or a program shares
//! nothing (a virus scanner, a backup), the step is not tried again: the
//! save is refused at once ([`Error::InUse`]), the old file stays as it was,
//! and the person is offered Try again. A refusal is called "in use" only
//! when another program has the file; a file that may not be written is
//! refused as write-protected ([`super::blocked`]).
use super::InUse;
use super::blocked::{
    Blocked, ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, Look, blocked,
};
use crate::{Error, Result};
use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
/// The standard access right to delete (and so to replace) a file.
const DELETE: u32 = 0x0001_0000;

/// A second look at the file at `path` that a step was refused for with
/// access denied: its read-only attribute, then an open for deletion that
/// shares nothing, closed at once.
fn look(path: &Path) -> Look {
    match std::fs::metadata(path) {
        Ok(meta) if !meta.is_file() => return Look::Unknown,
        Ok(meta) if meta.permissions().readonly() => return Look::ReadOnly,
        Ok(_) => {}
        Err(_) => return Look::Unknown,
    }
    let opened = OpenOptions::new()
        .access_mode(DELETE)
        .share_mode(0)
        .open(path);
    match opened {
        Ok(_) => Look::Free,
        Err(error) => match error.raw_os_error() {
            Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION) => Look::Open,
            Some(ERROR_ACCESS_DENIED) => Look::NoRight,
            _ => Look::Unknown,
        },
    }
}

/// Excludes every other save of one file, in this process and others, for
/// as long as it lives: a hidden file beside it that only its holder has
/// open. Windows removes it when it is closed, also when the process ends;
/// one a power cut left behind holds up no one.
pub(super) struct SaveLock {
    _file: File,
}

impl SaveLock {
    /// The lock of `path`, or a refusal while another save has it: that one
    /// is not waited for.
    pub(super) fn hold(path: &Path) -> Result<Self> {
        let mut name = std::ffi::OsString::from(".");
        name.push(path.file_name().unwrap_or_default());
        name.push(".saving");
        let lock = path.with_file_name(name);
        let opened = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .attributes(FILE_ATTRIBUTE_HIDDEN)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(&lock);
        match opened {
            Ok(file) => Ok(Self { _file: file }),
            // Another save has the lock, or is just giving it up.
            Err(error) => match blocked(error.raw_os_error(), || look(&lock)) {
                Blocked::InUse => Err(InUse::refused(path, super::HELD)),
                Blocked::WriteProtected | Blocked::Other => Err(error.into()),
            },
        }
    }
}

/// A finished temporary file, closed and without the attributes of one;
/// removed when dropped, unless it was put in place.
pub(super) struct Staged(tempfile::TempPath);

impl Staged {
    pub(super) fn new(temporary: tempfile::TempPath) -> Result<Self> {
        let path = temporary.keep().map_err(|e| Error::Io(e.error))?;
        Ok(Self(
            tempfile::TempPath::try_from_path(path).map_err(Error::Io)?,
        ))
    }

    pub(super) fn into_temp_path(self) -> tempfile::TempPath {
        self.0
    }

    /// Rename it over `path`, once.
    pub(super) fn rename_over(&self, path: &Path) -> Result<()> {
        Ok(std::fs::rename(&self.0, path)?)
    }
}

/// A write-protected file made writable to be replaced, which Windows does
/// not do otherwise; the file that is there afterwards is write-protected.
pub(super) struct Writable(PathBuf);

impl Writable {
    /// `None` when there is no write-protected file at `path`.
    #[allow(clippy::permissions_set_readonly_false)] // an attribute on Windows
    pub(super) fn for_replacement(path: &Path) -> Result<Option<Self>> {
        let Ok(meta) = std::fs::metadata(path) else {
            return Ok(None);
        };
        let mut permissions = meta.permissions();
        if !meta.is_file() || !permissions.readonly() {
            return Ok(None);
        }
        permissions.set_readonly(false);
        std::fs::set_permissions(path, permissions)?;
        Ok(Some(Self(path.to_path_buf())))
    }
}

impl Drop for Writable {
    fn drop(&mut self) {
        if let Ok(meta) = std::fs::metadata(&self.0) {
            let mut permissions = meta.permissions();
            permissions.set_readonly(true);
            let _ = std::fs::set_permissions(&self.0, permissions);
        }
    }
}

/// What kept the file at `path` from being replaced, which is as it was:
/// another program having it ([`Error::InUse`]), the file being
/// write-protected ([`Error::WriteProtected`]), or the system's own error.
pub(super) fn refused(path: &Path, error: Error) -> Error {
    let Error::Io(cause) = error else {
        return error;
    };
    match blocked(cause.raw_os_error(), || look(path)) {
        Blocked::InUse => InUse::refused(path, cause.to_string()),
        Blocked::WriteProtected => Error::WriteProtected(super::shown(path)),
        Blocked::Other => Error::Io(cause),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        UnsavedCopy, WriteProtected, open_project, save_document, save_project, write_project,
    };
    use super::*;
    use sparksmith_core::Engine;

    const FILE_SHARE_READ: u32 = 0x1;

    fn files(folder: &Path) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(folder)? {
            names.push(entry?.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        Ok(names)
    }

    /// The desktop's second save of an opened project, with another window
    /// reading the file meanwhile.
    #[test]
    fn a_file_another_window_reads_is_replaced() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("board.sparksmith");
        let mut file = Engine::demo()?.to_file();
        write_project(&path, &file)?;
        let (_, opened) = open_project(&path)?;
        let reader = File::open(&path)?;
        file.project.name = "Second save".into();
        let saved = save_project(&path, &file, Some(opened))?;
        assert_eq!(open_project(&path)?, (file, saved));
        drop(reader);
        assert_eq!(files(dir.path())?, ["board.sparksmith"]);
        Ok(())
    }

    /// A program that shares its file for reading only keeps it from being
    /// replaced: the save is refused, the old file stays, this version is
    /// in the document's one copy, and the next save goes through and
    /// removes the copy.
    #[test]
    fn a_file_held_by_another_program_stays_and_this_version_is_kept() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("board.sparksmith");
        let engine = Engine::demo()?;
        let save = |document: &sparksmith_core::Document, expected, copy: Option<&UnsavedCopy>| {
            save_document(&path, document, expected, "", copy, WriteProtected::Refuse)
        };
        let saved = save(engine.document(), None, None)?;
        let before = std::fs::read(&path)?;
        let holder = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&path)?;
        let document = &saved.document;
        let mut copy = None;
        for _ in 0..2 {
            let again = save(document, Some(saved.identity), copy.as_ref());
            let Err(Error::InUse(in_use)) = again else {
                return Err(Error::Invalid(format!("{again:?}")));
            };
            assert_eq!(in_use.copy_problem, None);
            copy = in_use.copy;
            assert_eq!(std::fs::read(&path)?, before);
            assert_eq!(
                files(dir.path())?,
                ["board (unsaved 1).sparksmith", "board.sparksmith"]
            );
        }
        drop(holder);
        save(document, Some(saved.identity), copy.as_ref())?;
        assert_eq!(files(dir.path())?, ["board.sparksmith"]);
        Ok(())
    }

    /// Only one save of a file holds its lock, whatever the letter case it
    /// is named in; it leaves nothing behind, and a lock file a power cut
    /// left holds up no one.
    #[test]
    fn a_save_lock_excludes_and_leaves_nothing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("board.sparksmith");
        std::fs::write(dir.path().join(".board.sparksmith.saving"), b"")?;
        let held = SaveLock::hold(&path)?;
        let other = dir.path().join("BOARD.sparksmith");
        assert!(
            matches!(SaveLock::hold(&other), Err(Error::InUse(_))),
            "two saves at once"
        );
        drop(held);
        drop(SaveLock::hold(&other)?);
        assert!(files(dir.path())?.is_empty());
        Ok(())
    }

    /// Band-aid audit finding 10: the second look tells a file another
    /// program has open from one that may not be written, and a step refused
    /// with access denied is called "in use" only in the first case.
    #[test]
    #[allow(clippy::permissions_set_readonly_false)] // an attribute on Windows
    fn the_second_look_tells_in_use_from_write_protected() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("board.sparksmith");
        assert_eq!(look(&path), Look::Unknown);
        std::fs::write(&path, b"x")?;
        assert_eq!(look(&path), Look::Free);
        let holder = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&path)?;
        assert_eq!(look(&path), Look::Open);
        let denied = || Error::Io(std::io::Error::from_raw_os_error(ERROR_ACCESS_DENIED));
        assert!(matches!(refused(&path, denied()), Error::InUse(_)));
        drop(holder);
        let mut permissions = std::fs::metadata(&path)?.permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions.clone())?;
        assert_eq!(look(&path), Look::ReadOnly);
        assert!(matches!(refused(&path, denied()), Error::WriteProtected(_)));
        permissions.set_readonly(false);
        std::fs::set_permissions(&path, permissions)?;
        assert_eq!(look(dir.path()), Look::Unknown);
        Ok(())
    }
}
