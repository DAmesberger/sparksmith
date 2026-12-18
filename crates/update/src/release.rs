//! GitHub's list of releases, read with bounds, and the channel rule that
//! picks the one this build is offered.

use crate::net::FetchError;
pub use semver::Version;
use serde_json::Value;

/// No answer is larger than this; a longer one is refused.
pub const MAX_LIST_BYTES: usize = 4 * 1024 * 1024;
/// Releases read from one answer (the request asks for 30).
const MAX_RELEASES: usize = 30;
/// Assets read per release.
const MAX_ASSETS: usize = 400;
/// Release notes kept, in bytes; longer ones end with "…".
const MAX_NOTES: usize = 64 * 1024;

/// One file of a release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    /// Its download link, always under [`crate::DOWNLOAD_PREFIX`].
    pub url: String,
    pub size: u64,
}

/// What an update needs of a release.
#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    /// The tag, `v<version>`.
    pub tag: String,
    pub version: semver::Version,
    /// GitHub's pre-release flag, or a pre-release part in the version.
    pub prerelease: bool,
    pub name: String,
    /// Release notes, Markdown.
    pub notes: String,
    /// Publication date (`YYYY-MM-DD`), parsed from GitHub's `published_at`.
    pub published_at: Option<String>,
    /// The release's page.
    pub page: String,
    pub assets: Vec<Asset>,
}

impl Release {
    /// The version as people read it (`0.1.0-alpha.2`).
    pub fn version_text(&self) -> String {
        self.version.to_string()
    }

    /// The asset called `name`.
    pub fn asset(&self, name: &str) -> Option<&Asset> {
        self.assets.iter().find(|a| a.name == name)
    }
}

/// A version as tags and builds spell it: `0.1.0-alpha.2`, `v0.1.0`.
pub fn parse_version(text: &str) -> Option<semver::Version> {
    let text = text.trim();
    semver::Version::parse(text.strip_prefix('v').unwrap_or(text)).ok()
}

/// Canonical pre-release derivation shared by desktop and website clients:
/// a release is a pre-release whenever GitHub's `prerelease` flag is `true` OR
/// the parsed semver version carries a pre-release suffix (even when the flag
/// is missing or `false`).
pub fn is_prerelease(version: &semver::Version, github_flag: Option<bool>) -> bool {
    github_flag.unwrap_or(false) || !version.pre.is_empty()
}

/// Expected canonical release asset filename for `(tag, os, arch, use_kind)`,
/// returning `None` when `tag` is not a valid semver version or `(os, arch)`
/// has no supported package.
pub fn expected_asset_for_tag(
    tag: &str,
    os: &str,
    arch: &str,
    use_kind: crate::install::AssetUse,
) -> Option<String> {
    let version = parse_version(tag)?.to_string();
    let platform = crate::install::Platform::from_os_arch(os, arch)?;
    Some(platform.asset_name_for(&version, use_kind))
}

/// Parse an ISO-8601 publication timestamp (such as GitHub's `published_at`,
/// e.g. `"2026-12-13T18:42:10Z"`) into a clean `YYYY-MM-DD` date string.
pub fn parse_published_date(raw: &str) -> Option<String> {
    let s = raw.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 10 {
        return None;
    }
    if bytes.len() > 10 && !matches!(bytes[10], b'T' | b't' | b' ') {
        return None;
    }
    let date = s.get(..10)?;
    let b = date.as_bytes();
    if b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let year: u16 = date.get(0..4)?.parse().ok()?;
    let month: u8 = date.get(5..7)?.parse().ok()?;
    let day: u8 = date.get(8..10)?.parse().ok()?;
    if year < 1970 || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some(date.to_string())
}

/// GitHub's answer to the list of releases: every published release whose
/// tag is a version, newest first as GitHub gives them. Drafts (never shown
/// to an anonymous caller, but the answer comes from the network), tags that
/// are no version and links outside this repository's releases are left
/// out.
pub fn parse_list(json: &[u8]) -> Result<Vec<Release>, FetchError> {
    if json.len() > MAX_LIST_BYTES {
        return Err(FetchError::Failed("GitHub's answer is too large".into()));
    }
    let value: Value = serde_json::from_slice(json)
        .map_err(|e| FetchError::Failed(format!("unexpected answer from GitHub: {e}")))?;
    let list = value
        .as_array()
        .ok_or_else(|| FetchError::Failed("unexpected answer from GitHub: not a list".into()))?;
    Ok(list.iter().take(MAX_RELEASES).filter_map(release).collect())
}

fn release(v: &Value) -> Option<Release> {
    let text = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let flag = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
    if flag("draft") {
        return None;
    }
    let tag = text("tag_name");
    let version = parse_version(&tag)?;
    let mut notes = text("body");
    if notes.len() > MAX_NOTES {
        let mut cut = MAX_NOTES;
        while !notes.is_char_boundary(cut) {
            cut -= 1;
        }
        notes.truncate(cut);
        notes.push_str("\n\n…");
    }
    let page = Some(text("html_url"))
        .filter(|u| u.starts_with(&format!("{}/tag/", crate::RELEASES_PAGE)))
        .unwrap_or_else(|| crate::RELEASES_PAGE.to_string());
    let assets = v
        .get("assets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(MAX_ASSETS)
        .filter_map(|a| {
            let name = a.get("name")?.as_str()?.to_string();
            let url = a.get("browser_download_url")?.as_str()?.to_string();
            (crate::net::is_allowed_download_url(&url) && !name.contains(['/', '\\'])).then(|| {
                Asset {
                    name,
                    url,
                    size: a.get("size").and_then(Value::as_u64).unwrap_or(0),
                }
            })
        })
        .collect();
    let name = Some(text("name"))
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| format!("{} {tag}", sparksmith_core::product::NAME));
    let published_at = v
        .get("published_at")
        .and_then(Value::as_str)
        .and_then(parse_published_date);
    Some(Release {
        prerelease: is_prerelease(&version, v.get("prerelease").and_then(Value::as_bool)),
        tag,
        version,
        name,
        notes,
        published_at,
        page,
        assets,
    })
}

/// What a build is compared as: its version without build metadata.
pub(crate) fn comparable(version: &semver::Version) -> semver::Version {
    let mut version = version.clone();
    version.build = semver::BuildMetadata::EMPTY;
    version
}

/// The release a build at `current` is offered, if any: the newest one
/// greater than it that its channel takes. A pre-release build (its version
/// has a pre-release part, `0.1.0-alpha.2`) takes releases of either kind, so
/// it reaches the next alpha and the final release; a stable build takes only
/// stable releases (neither GitHub's flag nor the version says pre-release).
pub fn offered<'a>(releases: &'a [Release], current: &str) -> Option<&'a Release> {
    let current = comparable(&parse_version(current)?);
    let prerelease_build = !current.pre.is_empty();
    releases
        .iter()
        .filter(|r| comparable(&r.version) > current)
        .filter(|r| prerelease_build || !r.prerelease)
        .max_by(|a, b| comparable(&a.version).cmp(&comparable(&b.version)))
}

/// `version` is greater than `current` (both as versions; anything that is
/// none is never newer).
pub fn is_newer(version: &str, current: &str) -> bool {
    match (parse_version(version), parse_version(current)) {
        (Some(v), Some(c)) => comparable(&v) > comparable(&c),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn listed(tag: &str, prerelease: bool) -> Value {
        json!({
            "tag_name": tag, "name": "", "prerelease": prerelease, "draft": false,
            "body": "Notes", "html_url": format!("{}/tag/{tag}", crate::RELEASES_PAGE),
            "assets": [{
                "name": format!("sparksmith-{}-linux-x86_64.tar.xz", tag.trim_start_matches('v')),
                "browser_download_url": format!("{}{tag}/sparksmith-{}-linux-x86_64.tar.xz",
                    crate::DOWNLOAD_PREFIX, tag.trim_start_matches('v')),
                "size": 1000
            }]
        })
    }

    fn list(entries: &[(&str, bool)]) -> Result<Vec<Release>, FetchError> {
        let v: Vec<Value> = entries.iter().map(|(t, p)| listed(t, *p)).collect();
        parse_list(&serde_json::to_vec(&v).map_err(|e| FetchError::Failed(e.to_string()))?)
    }

    #[test]
    fn a_prerelease_build_takes_either_kind_and_a_stable_build_only_stable()
    -> Result<(), FetchError> {
        let releases = list(&[
            ("v0.2.0-alpha.1", true),
            ("v0.1.0", false),
            ("v0.1.0-alpha.3", true),
            ("v0.1.0-alpha.2", true),
            ("v0.1.0-alpha.1", true),
        ])?;
        let tag = |current: &str| offered(&releases, current).map(|r| r.tag.clone());
        // An alpha reaches the newest release of either kind.
        assert_eq!(tag("0.1.0-alpha.2").as_deref(), Some("v0.2.0-alpha.1"));
        // A stable build never sees an alpha, even a newer one.
        assert_eq!(tag("0.1.0"), None);
        assert_eq!(tag("0.0.9").as_deref(), Some("v0.1.0"));
        // The newest is never offered to itself or to something newer.
        assert_eq!(tag("0.2.0-alpha.1"), None);
        assert_eq!(tag("0.3.0"), None);
        // Build metadata is no newer version.
        assert_eq!(tag("0.2.0-alpha.1+abc"), None);
        assert_eq!(tag("not a version"), None);
        Ok(())
    }

    #[test]
    fn the_final_release_reaches_alpha_users_and_github_s_flag_counts() -> Result<(), FetchError> {
        // Only alphas and the final: the alpha build moves to the final.
        let releases = list(&[("v0.1.0", false), ("v0.1.0-alpha.2", true)])?;
        assert_eq!(
            offered(&releases, "0.1.0-alpha.1").map(|r| r.tag.as_str()),
            Some("v0.1.0")
        );
        // A stable-looking tag marked as a pre-release on GitHub is a
        // pre-release: a stable build is not offered it.
        let flagged = list(&[("v0.2.0", true)])?;
        assert!(flagged[0].prerelease);
        assert_eq!(offered(&flagged, "0.1.0"), None);
        assert_eq!(
            offered(&flagged, "0.1.1-alpha.1").map(|r| r.tag.as_str()),
            Some("v0.2.0")
        );
        Ok(())
    }

    #[test]
    fn drafts_bad_tags_and_foreign_links_are_left_out() -> Result<(), FetchError> {
        let mut draft = listed("v9.0.0", false);
        draft["draft"] = json!(true);
        let mut foreign = listed("v0.3.0", false);
        foreign["assets"][0]["browser_download_url"] =
            json!("https://example.com/sparksmith.tar.xz");
        foreign["html_url"] = json!("https://example.com/release");
        let not_version = listed("nightly", false);
        let body = serde_json::to_vec(&json!([draft, foreign, not_version]))
            .map_err(|e| FetchError::Failed(e.to_string()))?;
        let releases = parse_list(&body)?;
        assert_eq!(releases.len(), 1, "{releases:?}");
        assert_eq!(releases[0].tag, "v0.3.0");
        assert!(
            releases[0].assets.is_empty(),
            "a foreign link is never followed"
        );
        assert_eq!(releases[0].page, crate::RELEASES_PAGE);
        assert_eq!(releases[0].name, "Sparksmith v0.3.0");
        Ok(())
    }

    #[test]
    fn an_answer_too_large_or_not_a_list_is_refused() {
        assert!(parse_list(&vec![b' '; MAX_LIST_BYTES + 1]).is_err());
        assert!(parse_list(br#"{"message": "Not Found"}"#).is_err());
        assert!(parse_list(b"not json").is_err());
    }

    #[test]
    fn long_notes_are_cut_on_a_character() -> Result<(), FetchError> {
        let mut long = listed("v0.1.0", false);
        long["body"] = json!("é".repeat(MAX_NOTES));
        let body =
            serde_json::to_vec(&json!([long])).map_err(|e| FetchError::Failed(e.to_string()))?;
        let releases = parse_list(&body)?;
        assert!(releases[0].notes.ends_with('…'));
        assert!(releases[0].notes.len() <= MAX_NOTES + 8);
        Ok(())
    }

    #[test]
    fn versions_compare_with_and_without_the_v() {
        assert!(is_newer("v0.1.0-alpha.3", "0.1.0-alpha.2"));
        assert!(is_newer("0.1.0", "0.1.0-alpha.9"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("garbage", "0.1.0"));
    }

    #[test]
    fn published_at_parses_iso_dates_and_ignores_invalid_values() -> Result<(), FetchError> {
        assert_eq!(
            parse_published_date("2026-12-13T18:42:10Z").as_deref(),
            Some("2026-12-13")
        );
        assert_eq!(
            parse_published_date(" 2026-01-05 ").as_deref(),
            Some("2026-01-05")
        );
        assert_eq!(
            parse_published_date("2026-12-13 09:00:00+00:00").as_deref(),
            Some("2026-12-13")
        );
        assert_eq!(parse_published_date(""), None);
        assert_eq!(parse_published_date("not-a-date"), None);
        assert_eq!(parse_published_date("2026-13-01T00:00:00Z"), None);
        assert_eq!(parse_published_date("2026-02-00T00:00:00Z"), None);
        assert_eq!(parse_published_date("2026-12-13XYZ"), None);

        let mut dated = listed("v0.1.0-beta.3", true);
        dated["published_at"] = json!("2026-12-13T14:22:00Z");
        let mut undated = listed("v0.1.0-beta.2", true);
        undated["published_at"] = Value::Null;
        let mut malformed = listed("v0.1.0-beta.1", true);
        malformed["published_at"] = json!("yesterday");

        let body = serde_json::to_vec(&json!([dated, undated, malformed]))
            .map_err(|e| FetchError::Failed(e.to_string()))?;
        let releases = parse_list(&body)?;
        assert_eq!(releases.len(), 3);
        assert_eq!(releases[0].published_at.as_deref(), Some("2026-12-13"));
        assert_eq!(releases[1].published_at, None);
        assert_eq!(releases[2].published_at, None);
        Ok(())
    }

    #[test]
    fn release_assets_fixture_matches_packaging_and_prerelease_rules()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::install::{AssetUse, Platform};
        use crate::verify::{SUMS, SUMS_SIG};
        use serde::Deserialize;

        #[derive(Deserialize)]
        struct PlatformTemplate {
            os: String,
            arch: String,
            install_template: String,
            update_template: String,
            top_folder_template: String,
        }

        #[derive(Deserialize)]
        struct AssetCase {
            tag: String,
            version: String,
            os: String,
            arch: String,
            #[serde(rename = "use")]
            use_kind: String,
            expected_filename: String,
            top_folder: String,
        }

        #[derive(Deserialize)]
        struct UnsupportedPlatformCase {
            tag: String,
            os: String,
            arch: String,
            #[serde(rename = "use")]
            use_kind: String,
        }

        #[derive(Deserialize)]
        struct MismatchedAssetCase {
            tag: String,
            os: String,
            arch: String,
            #[serde(rename = "use")]
            use_kind: String,
            candidate_filename: String,
        }

        #[derive(Deserialize)]
        struct PrereleaseCase {
            tag: String,
            github_prerelease: Option<bool>,
            valid_version: Option<String>,
            expected_prerelease: Option<bool>,
        }

        #[derive(Deserialize)]
        struct ReleaseAssetsFixture {
            format: u32,
            product_short_name: String,
            tag_prefix: String,
            checksums_asset: String,
            checksums_signature_asset: String,
            platforms: Vec<PlatformTemplate>,
            asset_cases: Vec<AssetCase>,
            unsupported_platform_cases: Vec<UnsupportedPlatformCase>,
            mismatched_asset_cases: Vec<MismatchedAssetCase>,
            prerelease_cases: Vec<PrereleaseCase>,
        }

        let parse_use = |s: &str| -> Result<AssetUse, String> {
            match s {
                "install" => Ok(AssetUse::Install),
                "update" => Ok(AssetUse::Update),
                other => Err(format!("unknown asset use '{other}'")),
            }
        };

        let fixture: ReleaseAssetsFixture =
            serde_json::from_str(include_str!("../../../packaging/release-assets.json"))?;
        assert_eq!(fixture.format, 1);
        assert_eq!(
            fixture.product_short_name,
            sparksmith_core::product::SHORT_NAME
        );
        assert_eq!(fixture.tag_prefix, "v");
        assert_eq!(fixture.checksums_asset, SUMS);
        assert_eq!(fixture.checksums_signature_asset, SUMS_SIG);
        assert_eq!(fixture.platforms.len(), 3);

        // 1. Verify platform templates match Platform::installer_asset_name / asset_name / top_folder.
        let sample_ver = "1.2.3-rc.4";
        for tpl in &fixture.platforms {
            let platform = Platform::from_os_arch(&tpl.os, &tpl.arch)
                .ok_or_else(|| format!("unsupported platform {}/{}", tpl.os, tpl.arch))?;
            assert_eq!(
                tpl.install_template.replace("{version}", sample_ver),
                platform.installer_asset_name(sample_ver)
            );
            assert_eq!(
                tpl.update_template.replace("{version}", sample_ver),
                platform.asset_name(sample_ver)
            );
            assert_eq!(
                tpl.top_folder_template.replace("{version}", sample_ver),
                platform.top_folder(sample_ver)
            );
        }

        // 2. Verify concrete asset mapping cases (Linux .tar.xz, Windows .zip, macOS .dmg & .app.zip).
        for case in &fixture.asset_cases {
            let parsed = parse_version(&case.tag)
                .ok_or_else(|| format!("tag {} did not parse", case.tag))?;
            assert_eq!(parsed.to_string(), case.version);
            let use_kind = parse_use(&case.use_kind)?;
            let platform = Platform::from_os_arch(&case.os, &case.arch)
                .ok_or_else(|| format!("platform {}/{} missing", case.os, case.arch))?;
            assert_eq!(
                expected_asset_for_tag(&case.tag, &case.os, &case.arch, use_kind).as_deref(),
                Some(case.expected_filename.as_str())
            );
            assert!(platform.matches_asset(&case.version, use_kind, &case.expected_filename));
            assert_eq!(platform.top_folder(&case.version), case.top_folder);
        }

        // 3. Verify uncertain bitness / unsupported platforms never match a package.
        for case in &fixture.unsupported_platform_cases {
            let use_kind = parse_use(&case.use_kind)?;
            assert_eq!(
                Platform::from_os_arch(&case.os, &case.arch),
                None,
                "unsupported platform {}/{} must not resolve",
                case.os,
                case.arch
            );
            assert_eq!(
                expected_asset_for_tag(&case.tag, &case.os, &case.arch, use_kind),
                None
            );
        }

        // 4. Verify mismatched versions and install/update swaps never match.
        for case in &fixture.mismatched_asset_cases {
            let version = parse_version(&case.tag)
                .ok_or_else(|| format!("tag {} did not parse", case.tag))?
                .to_string();
            let use_kind = parse_use(&case.use_kind)?;
            let platform = Platform::from_os_arch(&case.os, &case.arch)
                .ok_or_else(|| format!("platform {}/{} missing", case.os, case.arch))?;
            assert!(
                !platform.matches_asset(&version, use_kind, &case.candidate_filename),
                "candidate {} must NOT match tag {} ({}/{}/{})",
                case.candidate_filename,
                case.tag,
                case.os,
                case.arch,
                case.use_kind
            );
        }

        // 5. Verify prerelease derivation both via `is_prerelease` and end-to-end `parse_list`
        //    (including missing/null `prerelease` JSON field!).
        for case in &fixture.prerelease_cases {
            let parsed = parse_version(&case.tag);
            assert_eq!(
                parsed.as_ref().map(ToString::to_string),
                case.valid_version,
                "version parse mismatch for tag {}",
                case.tag
            );
            let mut obj = json!({
                "tag_name": case.tag,
                "name": "",
                "draft": false,
                "body": "Notes",
                "html_url": format!("{}/tag/{}", crate::RELEASES_PAGE, case.tag),
                "assets": []
            });
            if let Some(flag) = case.github_prerelease {
                obj["prerelease"] = json!(flag);
            }
            let body = serde_json::to_vec(&json!([obj]))?;
            let list = parse_list(&body)?;
            match (parsed, case.expected_prerelease) {
                (Some(ver), Some(expected)) => {
                    assert_eq!(
                        is_prerelease(&ver, case.github_prerelease),
                        expected,
                        "is_prerelease mismatch for tag {} flag {:?}",
                        case.tag,
                        case.github_prerelease
                    );
                    assert_eq!(list.len(), 1);
                    assert_eq!(list[0].prerelease, expected);
                }
                (None, None) => {
                    assert!(
                        list.is_empty(),
                        "non-semver tag {} must be ignored",
                        case.tag
                    );
                }
                other => return Err(format!("inconsistent fixture case: {other:?}").into()),
            }
        }
        Ok(())
    }
}
