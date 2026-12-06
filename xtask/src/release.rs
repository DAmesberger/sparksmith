//! `cargo xtask release-version TAG [PUBLISHED…]`: the release workflow's
//! check of the version, before anything is built (`docs/releasing.md`).
//!
//! The tag must be `v` and the workspace version; the version must be
//! semver; and it must be newer than every published release (`PUBLISHED`,
//! their tags), so the update check's comparison (`sparksmith-update`) offers
//! it. It prints `version=…` and `prerelease=true|false` for
//! `$GITHUB_OUTPUT`: a version with a pre-release part (`0.1.0-alpha.2`) is
//! published as a GitHub pre-release.

use crate::Result;

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) fn run(args: &[String]) -> Result<()> {
    let (tag, published) = args
        .split_first()
        .ok_or("usage: cargo xtask release-version TAG [PUBLISHED_TAG…]")?;
    let checked = check(tag, VERSION, published)?;
    println!("version={}", checked.version);
    println!("prerelease={}", checked.prerelease);
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct Checked {
    version: String,
    prerelease: bool,
}

fn parse(text: &str) -> Option<semver::Version> {
    semver::Version::parse(text.trim().strip_prefix('v').unwrap_or(text.trim())).ok()
}

fn check(tag: &str, workspace: &str, published: &[String]) -> Result<Checked> {
    let version = semver::Version::parse(workspace)
        .map_err(|e| format!("the workspace version {workspace} isn't semver: {e}"))?;
    if !version.build.is_empty() {
        return Err(format!(
            "the workspace version {workspace} has build metadata; a release has none"
        )
        .into());
    }
    if tag != format!("v{workspace}") {
        return Err(format!(
            "the tag {tag} isn't v{workspace}, the workspace version in Cargo.toml"
        )
        .into());
    }
    if let Some(newer) = published
        .iter()
        .filter_map(|t| parse(t).map(|v| (t, v)))
        .find(|(_, v)| *v >= version)
    {
        return Err(format!(
            "{workspace} isn't newer than the published release {}; raise the workspace version",
            newer.0
        )
        .into());
    }
    Ok(Checked {
        version: workspace.to_string(),
        prerelease: !version.pre.is_empty(),
    })
}

/// `cargo xtask update-signing`: whether the app carries a release key
/// (`sparksmith_update::verify::PUBLIC_KEY`), as `signed=true|false` for
/// `$GITHUB_OUTPUT`. The release workflow then requires a signature: a
/// keyed app refuses an unsigned release.
pub(crate) fn update_signing(args: &[String]) -> Result<()> {
    if !args.is_empty() {
        return Err("usage: cargo xtask update-signing".into());
    }
    println!("signed={}", sparksmith_update::verify::PUBLIC_KEY.is_some());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(list: &[&str]) -> Vec<String> {
        list.iter().map(|t| (*t).to_string()).collect()
    }

    #[test]
    fn the_tag_names_the_workspace_version_and_a_prerelease_is_one() -> Result<()> {
        assert_eq!(
            check(
                "v0.1.0-alpha.2",
                "0.1.0-alpha.2",
                &tags(&["v0.1.0-alpha.1"])
            )?,
            Checked {
                version: "0.1.0-alpha.2".into(),
                prerelease: true
            }
        );
        assert!(!check("v0.1.0", "0.1.0", &tags(&["v0.1.0-alpha.9"]))?.prerelease);
        assert!(check("v0.1.0-alpha.3", "0.1.0-alpha.2", &[]).is_err());
        assert!(check("0.1.0-alpha.2", "0.1.0-alpha.2", &[]).is_err());
        assert!(check("v0.1.0+abc", "0.1.0+abc", &[]).is_err());
        assert!(check("vnot", "not", &[]).is_err());
        Ok(())
    }

    #[test]
    fn a_version_not_newer_than_a_published_release_is_refused() {
        // Equal, or older by semver (an alpha is older than its final).
        assert!(
            check(
                "v0.1.0-alpha.2",
                "0.1.0-alpha.2",
                &tags(&["v0.1.0-alpha.2"])
            )
            .is_err()
        );
        assert!(check("v0.1.0-alpha.2", "0.1.0-alpha.2", &tags(&["v0.1.0"])).is_err());
        assert!(
            check(
                "v0.1.0-alpha.10",
                "0.1.0-alpha.10",
                &tags(&["v0.1.0-alpha.9"])
            )
            .is_ok()
        );
        // Tags that are no version are not releases to compare with.
        assert!(check("v0.1.0-alpha.2", "0.1.0-alpha.2", &tags(&["nightly"])).is_ok());
    }
}
