//! Sidecar `page-map.json` provenance for excerpted datasheet PDFs.
//!
//! When an operator or pipeline trims a large datasheet into an excerpt PDF
//! and places a `<pdf-stem>.page-map.json` or sibling `page-map.json` beside
//! it, this module verifies the loaded PDF's SHA-256 against the map's
//! `excerpt` digest before applying any page remapping. Mismatched or
//! malformed maps are never applied silently; they produce a diagnostic and
//! leave the PDF unmapped.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};

/// Maximum sidecar `page-map.json` file size (4 MiB).
const MAX_PAGE_MAP_BYTES: u64 = 4 * 1024 * 1024;
const STEM_SUFFIX: &str = ".page-map.json";
const SIBLING_NAME: &str = "page-map.json";

/// Lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn normalize_sha256(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

/// Verified provenance metadata for an excerpted datasheet PDF.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentProvenance {
    /// Lowercase hex SHA-256 of the complete original datasheet PDF.
    pub original_sha256: String,
    /// Lowercase hex SHA-256 of the excerpt PDF verified against this map.
    pub excerpt_sha256: String,
    /// Canonical source URL of the original datasheet, when provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// Optional note describing pages excluded from the original document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded: Option<String>,
    /// Number of physical pages retained in the excerpt PDF.
    pub excerpt_pages: u64,
    /// Highest original datasheet page number present in the excerpt.
    pub max_original_page: u32,
}

/// Pinned identity of a verified sidecar `page-map.json` applied to a PDF,
/// persisted across workflow reopens so sidecar mutations cannot silently
/// change page provenance mid-run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedPageMap {
    /// Lowercase hex SHA-256 of the complete original datasheet PDF.
    pub original_sha256: String,
    /// Canonical source URL of the original datasheet, when provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// Canonical SHA-256 digest of the full verified mapping and provenance.
    pub mapping_sha256: String,
}

/// Bidirectional 1-based page mapping between an excerpt PDF and its original
/// complete datasheet, verified against the excerpt PDF's SHA-256.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageMap {
    original_sha256: String,
    excerpt_sha256: String,
    source_url: Option<String>,
    excluded: Option<String>,
    excerpt_to_original: BTreeMap<u32, u32>,
    original_to_excerpt: BTreeMap<u32, u32>,
}

/// Why a candidate `page-map.json` could not be applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PageMapError {
    /// The map's `excerpt` digest did not match the loaded PDF's SHA-256.
    Sha256Mismatch { expected: String, found: String },
    /// The map JSON or page mapping was malformed or inconsistent.
    Invalid(String),
}

/// Result of looking for a sidecar `page-map.json` beside a PDF.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageMapLoad {
    pub map: Option<PageMap>,
    pub diagnostics: Vec<String>,
}

#[derive(Deserialize)]
struct RawPageMap {
    original: String,
    excerpt: String,
    #[serde(default)]
    source: Option<String>,
    original_page_by_excerpt_page: BTreeMap<String, u32>,
    #[serde(default)]
    excluded: Option<String>,
}

impl PageMap {
    /// Parse a `page-map.json` payload and verify that its `excerpt` SHA-256
    /// matches `expected_excerpt_sha256` and that its page numbers are valid
    /// and bijective.
    pub fn parse_verified(
        json_bytes: &[u8],
        expected_excerpt_sha256: &str,
        excerpt_page_count: Option<u32>,
    ) -> std::result::Result<Self, PageMapError> {
        let expected = normalize_sha256(expected_excerpt_sha256)
            .ok_or_else(|| PageMapError::Invalid("invalid expected PDF SHA-256".into()))?;
        let raw: RawPageMap = serde_json::from_slice(json_bytes)
            .map_err(|e| PageMapError::Invalid(format!("invalid JSON: {e}")))?;
        let original_sha256 = normalize_sha256(&raw.original).ok_or_else(|| {
            PageMapError::Invalid("field `original` must be a 64-character hex SHA-256".into())
        })?;
        let excerpt_sha256 = normalize_sha256(&raw.excerpt).ok_or_else(|| {
            PageMapError::Invalid("field `excerpt` must be a 64-character hex SHA-256".into())
        })?;
        if excerpt_sha256 != expected {
            return Err(PageMapError::Sha256Mismatch {
                expected,
                found: excerpt_sha256,
            });
        }
        if raw.original_page_by_excerpt_page.is_empty() {
            return Err(PageMapError::Invalid(
                "field `original_page_by_excerpt_page` must not be empty".into(),
            ));
        }

        let mut excerpt_to_original = BTreeMap::new();
        let mut original_to_excerpt = BTreeMap::new();
        for (raw_excerpt, original_page) in raw.original_page_by_excerpt_page {
            let excerpt_page = raw_excerpt.trim().parse::<u32>().map_err(|_| {
                PageMapError::Invalid(format!(
                    "excerpt page key `{raw_excerpt}` is not a positive integer"
                ))
            })?;
            if excerpt_page == 0 {
                return Err(PageMapError::Invalid(
                    "excerpt page numbers must be 1-based (>= 1)".into(),
                ));
            }
            if original_page == 0 {
                return Err(PageMapError::Invalid(format!(
                    "original page number for excerpt page {excerpt_page} must be >= 1"
                )));
            }
            if let Some(count) = excerpt_page_count
                && count > 0
                && excerpt_page > count
            {
                return Err(PageMapError::Invalid(format!(
                    "excerpt page {excerpt_page} exceeds loaded PDF page count ({count})"
                )));
            }
            if excerpt_to_original
                .insert(excerpt_page, original_page)
                .is_some()
            {
                return Err(PageMapError::Invalid(format!(
                    "duplicate excerpt page key {excerpt_page}"
                )));
            }
            if let Some(prev) = original_to_excerpt.insert(original_page, excerpt_page) {
                return Err(PageMapError::Invalid(format!(
                    "original page {original_page} is mapped by both excerpt page {prev} and {excerpt_page}"
                )));
            }
        }

        let source_url = raw
            .source
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let excluded = raw
            .excluded
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        Ok(Self {
            original_sha256,
            excerpt_sha256,
            source_url,
            excluded,
            excerpt_to_original,
            original_to_excerpt,
        })
    }

    /// Map a 1-based physical excerpt page number to its original datasheet
    /// page number (identity fallback if not listed).
    pub fn original_page(&self, excerpt_page: u32) -> u32 {
        self.excerpt_to_original
            .get(&excerpt_page)
            .copied()
            .unwrap_or(excerpt_page)
    }

    /// Resolve a 1-based original datasheet page number to its 1-based
    /// physical excerpt page number, or `None` if that original page was
    /// excluded from the excerpt.
    pub fn excerpt_page(&self, original_page: u32) -> Option<u32> {
        self.original_to_excerpt.get(&original_page).copied()
    }

    /// Lowercase hex SHA-256 of the complete original datasheet PDF.
    pub fn original_sha256(&self) -> &str {
        &self.original_sha256
    }

    /// Lowercase hex SHA-256 of the verified excerpt PDF.
    pub fn excerpt_sha256(&self) -> &str {
        &self.excerpt_sha256
    }

    /// Canonical source URL of the original datasheet, when present.
    pub fn source_url(&self) -> Option<&str> {
        self.source_url.as_deref()
    }

    /// Optional description of excluded pages, when present.
    pub fn excluded(&self) -> Option<&str> {
        self.excluded.as_deref()
    }

    /// Highest original page number present in the map.
    pub fn max_original_page(&self) -> u32 {
        self.original_to_excerpt
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
    }

    /// Structured provenance summary for reports and metadata.
    pub fn provenance(&self, excerpt_pages: u64) -> DocumentProvenance {
        DocumentProvenance {
            original_sha256: self.original_sha256.clone(),
            excerpt_sha256: self.excerpt_sha256.clone(),
            source_url: self.source_url.clone(),
            excluded: self.excluded.clone(),
            excerpt_pages,
            max_original_page: self.max_original_page(),
        }
    }

    /// Canonical SHA-256 digest covering `original`, `excerpt`, `source`,
    /// `excluded`, and every `(excerpt_page, original_page)` pair in sorted order.
    pub fn canonical_sha256(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"sparksmith-page-map-v1\0");
        hasher.update(self.original_sha256.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.excerpt_sha256.as_bytes());
        hasher.update(b"\0");
        if let Some(url) = &self.source_url {
            hasher.update(url.as_bytes());
        }
        hasher.update(b"\0");
        if let Some(excluded) = &self.excluded {
            hasher.update(excluded.as_bytes());
        }
        hasher.update(b"\0");
        for (excerpt_page, original_page) in &self.excerpt_to_original {
            hasher.update(excerpt_page.to_le_bytes());
            hasher.update(original_page.to_le_bytes());
        }
        let digest = hasher.finalize();
        let mut out = String::with_capacity(64);
        for byte in digest {
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    /// Pinned identity snapshot for persisting and verifying across reopens.
    pub fn pinned(&self) -> PinnedPageMap {
        PinnedPageMap {
            original_sha256: self.original_sha256.clone(),
            source_url: self.source_url.clone(),
            mapping_sha256: self.canonical_sha256(),
        }
    }

    /// Compact range summary of available original pages (e.g. `1-326, 502-525, 597-653`).
    pub fn available_ranges(&self) -> String {
        let mut out = String::new();
        let mut iter = self.original_to_excerpt.keys().copied();
        let Some(mut start) = iter.next() else {
            return out;
        };
        let mut end = start;
        for page in iter {
            if page == end.saturating_add(1) {
                end = page;
            } else {
                append_range(&mut out, start, end);
                start = page;
                end = page;
            }
        }
        append_range(&mut out, start, end);
        out
    }

    /// Single-line provenance banner emitted ahead of `=== page N ===`
    /// sections in extracted text responses.
    pub fn provenance_header(&self) -> String {
        let mut line = format!(
            "[Excerpt provenance: original_sha256={}",
            self.original_sha256
        );
        if let Some(url) = &self.source_url {
            let _ = write!(line, ", source={url}");
        }
        let _ = write!(
            line,
            ", excerpt_sha256={}; page numbers are original datasheet pages]",
            self.excerpt_sha256
        );
        line
    }
}

fn append_range(out: &mut String, start: u32, end: u32) {
    if !out.is_empty() {
        out.push_str(", ");
    }
    if start == end {
        let _ = write!(out, "{start}");
    } else {
        let _ = write!(out, "{start}-{end}");
    }
}

/// Candidate sidecar paths in priority order: `<stem>.page-map.json`, then
/// sibling `page-map.json`.
fn candidate_paths(pdf_path: &Path) -> Vec<PathBuf> {
    let dir = match pdf_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let mut candidates = Vec::with_capacity(2);
    if let Some(stem) = pdf_path.file_stem() {
        let mut stem_name = OsString::from(stem);
        stem_name.push(STEM_SUFFIX);
        candidates.push(dir.join(stem_name));
    }
    let sibling = dir.join(SIBLING_NAME);
    if !candidates.iter().any(|p| p == &sibling) {
        candidates.push(sibling);
    }
    candidates
}

/// Discover and verify a sidecar `<pdf-stem>.page-map.json` or sibling
/// `page-map.json` beside `pdf_path`.
///
/// A sidecar is applied **only** if its `excerpt` SHA-256 matches `pdf_sha256`
/// and its mappings are valid. Mismatched or malformed sidecars are safely
/// ignored and reported in [`PageMapLoad::diagnostics`].
pub fn discover_for_pdf(
    pdf_path: &Path,
    pdf_sha256: &str,
    excerpt_page_count: Option<u32>,
) -> PageMapLoad {
    let mut diagnostics = Vec::new();
    for candidate in candidate_paths(pdf_path) {
        let meta = match std::fs::metadata(&candidate) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                diagnostics.push(format!(
                    "ignored page map {}: could not read metadata ({err})",
                    candidate.display()
                ));
                continue;
            }
        };
        if !meta.is_file() {
            continue;
        }
        if meta.len() > MAX_PAGE_MAP_BYTES {
            diagnostics.push(format!(
                "ignored page map {}: exceeds {} MiB limit",
                candidate.display(),
                MAX_PAGE_MAP_BYTES >> 20
            ));
            continue;
        }
        let file = match std::fs::File::open(&candidate) {
            Ok(file) => file,
            Err(err) => {
                diagnostics.push(format!(
                    "ignored page map {}: could not open ({err})",
                    candidate.display()
                ));
                continue;
            }
        };
        let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
        if let Err(err) = file
            .take(MAX_PAGE_MAP_BYTES.saturating_add(1))
            .read_to_end(&mut bytes)
        {
            diagnostics.push(format!(
                "ignored page map {}: could not read ({err})",
                candidate.display()
            ));
            continue;
        }
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_PAGE_MAP_BYTES {
            diagnostics.push(format!(
                "ignored page map {}: exceeds {} MiB limit",
                candidate.display(),
                MAX_PAGE_MAP_BYTES >> 20
            ));
            continue;
        }
        match PageMap::parse_verified(&bytes, pdf_sha256, excerpt_page_count) {
            Ok(map) => {
                return PageMapLoad {
                    map: Some(map),
                    diagnostics,
                };
            }
            Err(PageMapError::Sha256Mismatch { expected, found }) => {
                diagnostics.push(format!(
                    "ignored page map {}: excerpt SHA-256 {found} does not match loaded PDF ({expected})",
                    candidate.display()
                ));
            }
            Err(PageMapError::Invalid(reason)) => {
                diagnostics.push(format!(
                    "ignored page map {}: {reason}",
                    candidate.display()
                ));
            }
        }
    }
    PageMapLoad {
        map: None,
        diagnostics,
    }
}
