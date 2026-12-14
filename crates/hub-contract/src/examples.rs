//! Public featured example projects (`GET /v1/examples`, contract 1.14).
//!
//! Single source of truth shared by Sparksmith Desktop and `sparksmith-hub` so
//! release installers never hardcode or bundle example `.sparksmith` files.
//! Readable anonymously (`Auth::Public`) with zero Hub login required.
use crate::ids::ContentHash;
use crate::limits::{MAX_SUMMARY, MAX_TITLE};
use crate::publish::{EntryName, PublisherSlug};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Route path for the public featured examples catalog (`GET /v1/examples`).
pub const FEATURED_EXAMPLES_PATH: &str = "/v1/examples";

/// Schema version of [`FeaturedExamplesReply`].
pub const FEATURED_EXAMPLES_SCHEMA_VERSION: u32 = 1;

/// Maximum number of featured example entries returned in one catalog reply.
pub const MAX_FEATURED_EXAMPLES: usize = 32;

const MAX_URL_LEN: usize = 2048;

/// One featured public example project shown on Desktop Home & Open Example.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FeaturedExample {
    /// Publisher handle owning the public example project (e.g. `"sparksmith"`).
    pub owner: PublisherSlug,
    /// Project slug on Hub (e.g. `"esp32-s31-devboard"`).
    pub slug: EntryName,
    /// Human-readable display title shown on the example card.
    pub title: String,
    /// Short summary describing what the example demonstrates.
    pub summary: String,
    /// Optional copper layer count for badge display (e.g. `4`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layers: Option<u8>,
    /// Optional placed part count for badge display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_count: Option<u32>,
    /// Optional relative `/v1/...` path or `https://` URL to a preview thumbnail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_url: Option<String>,
    /// Relative `/v1/share/{owner}/{slug}/project.sparksmith` path or `https://`
    /// URL for downloading the verified `.sparksmith` project anonymously.
    pub download_url: String,
    /// SHA-256 of the downloadable `.sparksmith` bytes so Desktop verifies every
    /// fetched example before opening or caching it locally.
    pub sha256: ContentHash,
    /// Display ordering hint (lower values appear first).
    #[serde(default)]
    pub featured_order: u32,
}

impl FeaturedExample {
    /// Validate display text, URL safety (relative `/v1/...` or `https://`),
    /// and layer bounds.
    pub fn check(&self) -> Result<(), String> {
        check_text("title", &self.title, MAX_TITLE)?;
        check_text("summary", &self.summary, MAX_SUMMARY)?;
        if let Some(layers) = self.layers
            && !(1..=64).contains(&layers)
        {
            return Err(format!("featured example layers {layers} must be 1..=64"));
        }
        check_safe_url("download_url", &self.download_url)?;
        if let Some(thumb) = self.thumbnail_url.as_deref() {
            check_safe_url("thumbnail_url", thumb)?;
        }
        Ok(())
    }
}

/// Reply body for `GET /v1/examples`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FeaturedExamplesReply {
    pub schema_version: u32,
    pub examples: Vec<FeaturedExample>,
}

impl FeaturedExamplesReply {
    /// Validate schema version, count limit, unique `(owner, slug)` pairs, and
    /// every featured example entry.
    pub fn check(&self) -> Result<(), String> {
        if self.schema_version != FEATURED_EXAMPLES_SCHEMA_VERSION {
            return Err(format!(
                "unsupported featured examples schema_version {} (expected {FEATURED_EXAMPLES_SCHEMA_VERSION})",
                self.schema_version
            ));
        }
        if self.examples.len() > MAX_FEATURED_EXAMPLES {
            return Err(format!(
                "featured examples reply lists at most {MAX_FEATURED_EXAMPLES} examples"
            ));
        }
        let mut seen = BTreeSet::new();
        for ex in &self.examples {
            ex.check()?;
            let key = (ex.owner.as_str(), ex.slug.as_str());
            if !seen.insert(key) {
                return Err(format!(
                    "duplicate featured example '{}/{}'",
                    ex.owner, ex.slug
                ));
            }
        }
        Ok(())
    }
}

fn check_text(label: &str, value: &str, max_chars: usize) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("featured example {label} must not be empty"));
    }
    if value.chars().count() > max_chars {
        return Err(format!(
            "featured example {label} exceeds {max_chars} characters"
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(format!(
            "featured example {label} must not contain control characters"
        ));
    }
    Ok(())
}

fn check_safe_url(label: &str, url: &str) -> Result<(), String> {
    if url.is_empty() || url.len() > MAX_URL_LEN {
        return Err(format!(
            "featured example {label} must be 1..={MAX_URL_LEN} bytes long"
        ));
    }
    if !url
        .bytes()
        .all(|b| (0x21..=0x7E).contains(&b) && b != b'\\')
    {
        return Err(format!(
            "featured example {label} must contain only printable ASCII without whitespace, control chars, or '\\'"
        ));
    }
    let path_part = if let Some(rel) = url.strip_prefix('/') {
        if rel.starts_with('/') {
            return Err(format!(
                "featured example {label} must not be a protocol-relative URL"
            ));
        }
        let end = rel.find(['?', '#']).unwrap_or(rel.len());
        &rel[..end]
    } else if let Some(rest) = url.strip_prefix("https://") {
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if authority.is_empty() || authority.contains('@') {
            return Err(format!(
                "featured example {label} must have a valid https:// host without userinfo"
            ));
        }
        let after = &rest[authority_end..];
        let trimmed = after.strip_prefix('/').unwrap_or(after);
        let end = trimmed.find(['?', '#']).unwrap_or(trimmed.len());
        &trimmed[..end]
    } else {
        return Err(format!(
            "featured example {label} must start with '/' or 'https://'"
        ));
    };
    if path_part.split('/').any(|seg| seg == "..") {
        return Err(format!(
            "featured example {label} must not contain '..' path traversal segments"
        ));
    }
    Ok(())
}
