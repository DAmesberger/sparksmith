//! The version this build shows: a package's commit, or the checkout's
//! commit `build.rs` read (run 4, B2: About said only "built from source").

/// "0.1.0 (1a2b3c4d5e)" for a package, "0.1.0 (built from source at
/// 1a2b3c4d5e)" for a build from a checkout.
pub fn version() -> String {
    sparksmith_core::product::version_from(option_env!("SPARKSMITH_SOURCE_COMMIT"))
}

#[cfg(test)]
mod tests {
    /// Beta.2 QA S1-16: a source build names the commit checked out when it
    /// was built, not an older one: `build.rs` reruns when `HEAD` or its
    /// branch moves, even when no file of this app changed. Skipped for a
    /// package build and outside a git checkout.
    #[test]
    fn a_source_build_names_the_checked_out_commit() {
        if sparksmith_core::product::COMMIT.is_some() {
            return;
        }
        let Ok(out) = std::process::Command::new("git")
            .args(["rev-parse", "--short=10", "HEAD"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
        else {
            return;
        };
        let head = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !out.status.success() || head.is_empty() {
            return;
        }
        assert_eq!(option_env!("SPARKSMITH_SOURCE_COMMIT"), Some(head.as_str()));
        assert!(super::version().ends_with(&format!("(built from source at {head})")));
    }
}
