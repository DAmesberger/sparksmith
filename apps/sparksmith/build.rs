//! The checkout's commit, for About and the version a source build shows
//! (`SPARKSMITH_SOURCE_COMMIT`): the hash only, nothing of the machine. A
//! package sets `SPARKSMITH_COMMIT` for the core instead; without git or a
//! checkout nothing is set.
//!
//! Cargo runs this again when the checkout's commit moves: the rerun rules
//! name git's `HEAD`, the branch it points at and the packed refs. Without
//! them cargo reran it only when a file of this app changed, so a merge
//! that touched other crates kept the old commit (beta.2 QA S1-16).
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=SPARKSMITH_COMMIT");
    if std::env::var_os("SPARKSMITH_COMMIT").is_some() {
        return;
    }
    watch_head();
    let Some(commit) = git(&["rev-parse", "--short=10", "HEAD"]) else {
        return;
    };
    if (7..=40).contains(&commit.len()) && commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        println!("cargo:rustc-env=SPARKSMITH_SOURCE_COMMIT={commit}");
    }
}

/// Rerun rules for the files that say which commit is checked out. Only
/// files that exist are named: cargo reruns a script whose watched file is
/// missing on every build. With no checkout, cargo's default rule (any file
/// of the package) stays.
fn watch_head() {
    let (Some(git_dir), Some(common)) = (
        git(&["rev-parse", "--absolute-git-dir"]).map(PathBuf::from),
        git(&["rev-parse", "--git-common-dir"]).map(PathBuf::from),
    ) else {
        return;
    };
    let common = if common.is_absolute() {
        common
    } else {
        std::env::current_dir()
            .map(|dir| dir.join(&common))
            .unwrap_or(common)
    };
    let mut watched = vec![git_dir.join("HEAD"), common.join("packed-refs")];
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
        watched.push(common.join(&branch));
        watched.push(git_dir.join(&branch));
    }
    for path in watched.iter().filter(|p| Path::new(p).is_file()) {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

/// One line of git's output, trimmed, when git ran and succeeded.
fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}
