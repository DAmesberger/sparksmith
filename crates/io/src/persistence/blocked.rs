//! Why Windows refused to replace a file, from its error code and, where
//! the code does not tell, a second look at the file.
//!
//! Most codes name another program having the file open. Access denied
//! (os error 5) does not: `MoveFileExW` answers it both when another program
//! has the file open without sharing it for deletion (also on a volume that
//! cannot replace a file others have open) and when the file is read-only or
//! its access list does not let this person replace it. Only the first is
//! "in use"; the others stay refused however often the person tries again.
//! The second look ([`Look`]) tells them apart. It is compiled for Windows,
//! and for tests everywhere, so the decision is checked on every machine.

pub(super) const ERROR_ACCESS_DENIED: i32 = 5;
pub(super) const ERROR_SHARING_VIOLATION: i32 = 32;
pub(super) const ERROR_LOCK_VIOLATION: i32 = 33;
pub(super) const ERROR_DELETE_PENDING: i32 = 303;
pub(super) const ERROR_USER_MAPPED_FILE: i32 = 1224;

/// What a second look at a file that could not be replaced found: its
/// read-only attribute, then an open of it for deletion that shares nothing,
/// which nobody else may have open and which needs the right to replace it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Look {
    /// The file has the read-only attribute.
    ReadOnly,
    /// The open was refused because another program has the file open.
    Open,
    /// The open was refused: this person may not delete or replace the file.
    NoRight,
    /// The open succeeded: nobody has the file open now and it may be
    /// replaced, so what refused the step a moment ago was a program that has
    /// closed it since.
    Free,
    /// Anything else (the file is gone, or is a folder): nothing to add.
    Unknown,
}

/// Why a step was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Blocked {
    /// Another program has (or just had) the file open: trying again may help.
    InUse,
    /// The file may not be written: read-only or its access list.
    WriteProtected,
    /// Neither: the system's own error says what happened.
    Other,
}

/// Why a step that failed with the OS error `code` was refused; `look` is
/// called only when the code alone does not tell.
pub(super) fn blocked(code: Option<i32>, look: impl FnOnce() -> Look) -> Blocked {
    match code {
        Some(
            ERROR_SHARING_VIOLATION
            | ERROR_LOCK_VIOLATION
            | ERROR_DELETE_PENDING
            | ERROR_USER_MAPPED_FILE,
        ) => Blocked::InUse,
        Some(ERROR_ACCESS_DENIED) => match look() {
            Look::Open | Look::Free => Blocked::InUse,
            Look::ReadOnly | Look::NoRight => Blocked::WriteProtected,
            Look::Unknown => Blocked::Other,
        },
        _ => Blocked::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `blocked(code, …)` with a second look finding `look`, and whether it
    /// took that look.
    fn decided(code: Option<i32>, look: Look) -> (Blocked, bool) {
        let looked = std::cell::Cell::new(false);
        let blocked = blocked(code, || {
            looked.set(true);
            look
        });
        (blocked, looked.get())
    }

    #[test]
    fn a_sharing_code_is_in_use_without_a_second_look() {
        for code in [
            ERROR_SHARING_VIOLATION,
            ERROR_LOCK_VIOLATION,
            ERROR_DELETE_PENDING,
            ERROR_USER_MAPPED_FILE,
        ] {
            let decision = decided(Some(code), Look::NoRight);
            assert_eq!(decision, (Blocked::InUse, false), "{code}");
        }
    }

    /// Finding 10 of the band-aid audit: access denied was called "in use"
    /// also for a file that may not be written.
    #[test]
    fn access_denied_is_in_use_only_when_another_program_has_the_file() {
        for (look, expected) in [
            (Look::Open, Blocked::InUse),
            (Look::Free, Blocked::InUse),
            (Look::ReadOnly, Blocked::WriteProtected),
            (Look::NoRight, Blocked::WriteProtected),
            (Look::Unknown, Blocked::Other),
        ] {
            let decision = decided(Some(ERROR_ACCESS_DENIED), look);
            assert_eq!(decision, (expected, true), "{look:?}");
        }
    }

    #[test]
    fn other_errors_are_neither() {
        // Not found, path not found, disk full.
        for code in [None, Some(2), Some(3), Some(112)] {
            let decision = decided(code, Look::Open);
            assert_eq!(decision, (Blocked::Other, false), "{code:?}");
        }
    }
}
