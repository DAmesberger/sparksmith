//! Sanitize and verify dynamic library links in macOS app binaries before
//! signing (`xtask/src/package/macos.rs`).
//!
//! Building inside a Nix shell can link binaries against `/nix/store/.../libiconv.2.dylib`
//! instead of macOS's built-in `/usr/lib/libiconv.2.dylib`, which causes a hard
//! `dyld` crash on every machine that does not have that exact Nix store path.
#[cfg(target_os = "macos")]
use crate::Result;
#[cfg(target_os = "macos")]
use std::path::Path;
#[cfg(target_os = "macos")]
use std::process::Command;

/// System dylib replacements for Nix-provided macOS libraries that ship in
/// every macOS system image.
const SYSTEM_REPLACEMENTS: [(&str, &str); 1] = [("/libiconv.2.dylib", "/usr/lib/libiconv.2.dylib")];

/// Parse `otool -L <binary>` output into the linked shared library paths,
/// skipping the first header line (`<binary>:`).
pub(super) fn parse_otool_deps(stdout: &str) -> Vec<&str> {
    stdout
        .lines()
        .skip(1)
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            trimmed.split_whitespace().next()
        })
        .collect()
}

/// Return `(old, new)` rewrites needed for Nix store dylib paths that have a
/// built-in macOS system equivalent.
pub(super) fn nix_system_rewrites(stdout: &str) -> Vec<(&str, &'static str)> {
    parse_otool_deps(stdout)
        .into_iter()
        .filter(|dep| dep.starts_with("/nix/store/"))
        .filter_map(|dep| {
            SYSTEM_REPLACEMENTS
                .iter()
                .find(|(suffix, _)| dep.ends_with(suffix))
                .map(|(_, replacement)| (dep, *replacement))
        })
        .collect()
}

/// Return any remaining `/nix/store/` dylib paths from `otool -L` output.
pub(super) fn nix_store_deps(stdout: &str) -> Vec<&str> {
    parse_otool_deps(stdout)
        .into_iter()
        .filter(|dep| dep.starts_with("/nix/store/"))
        .collect()
}

/// Rewrite known Nix store dylib links (such as `libiconv.2.dylib`) to their
/// macOS system paths and fail if any `/nix/store/` dependency remains.
#[cfg(target_os = "macos")]
pub(super) fn sanitize_binary(binary: &Path) -> Result<()> {
    let before = super::output(Command::new("otool").arg("-L").arg(binary))?;
    for (old, new) in nix_system_rewrites(&before) {
        super::output(
            Command::new("install_name_tool")
                .args(["-change", old, new])
                .arg(binary),
        )?;
    }
    let after = super::output(Command::new("otool").arg("-L").arg(binary))?;
    let remaining = nix_store_deps(&after);
    if !remaining.is_empty() {
        return Err(format!(
            "{} still links against /nix/store/ libraries that will not exist on users' Macs:\n  {}",
            binary.display(),
            remaining.join("\n  ")
        )
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_nix_libiconv_to_system_dylib() {
        let sample = "\
Sparksmith.app/Contents/MacOS/sparksmith-desktop:
\t/System/Library/Frameworks/Cocoa.framework/Versions/A/Cocoa (compatibility version 1.0.0)
\t/nix/store/abc123-libiconv-109/lib/libiconv.2.dylib (compatibility version 7.0.0, current version 7.0.0)
\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1345.0.0)
";
        assert_eq!(
            nix_system_rewrites(sample),
            vec![(
                "/nix/store/abc123-libiconv-109/lib/libiconv.2.dylib",
                "/usr/lib/libiconv.2.dylib"
            )]
        );
        assert_eq!(
            nix_store_deps(sample),
            vec!["/nix/store/abc123-libiconv-109/lib/libiconv.2.dylib"]
        );
    }

    #[test]
    fn clean_system_links_report_no_nix_dependencies() {
        let clean = "\
Sparksmith.app/Contents/MacOS/sparksmith:
\t/usr/lib/libiconv.2.dylib (compatibility version 7.0.0, current version 7.0.0)
\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1345.0.0)
";
        assert!(nix_system_rewrites(clean).is_empty());
        assert!(nix_store_deps(clean).is_empty());
    }

    #[test]
    fn catches_unknown_nix_store_dylib() {
        let bad = "\
Sparksmith.app/Contents/MacOS/sparksmith-desktop:
\t/nix/store/xyz999-openssl-3.0/lib/libssl.3.dylib (compatibility version 3.0.0)
\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)
";
        assert!(nix_system_rewrites(bad).is_empty());
        assert_eq!(
            nix_store_deps(bad),
            vec!["/nix/store/xyz999-openssl-3.0/lib/libssl.3.dylib"]
        );
    }
}
