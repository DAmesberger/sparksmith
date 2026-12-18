//! Version-controlled Team Shared Folder wire types and path validation
//! (`sparksmith-hub-contract` 1.17).
//!
//! Every organization has a shared, append-only versioned file tree
//! (`/v1/orgs/{slug}/files*`) for datasheets, mechanical drawings, reference
//! specs, and design guidelines. Paths are validated normalized POSIX relative
//! paths ([`OrgFilePath`]) so neither the server nor the Desktop local cache
//! can ever traverse outside the organization root.
use crate::ids::ContentHash;
use crate::limits::{MAX_ORG_FILE_MESSAGE_BYTES, MAX_ORG_FILE_PATH_BYTES};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::fmt;

/// A validated normalized POSIX relative path inside an organization's shared
/// folder (e.g. `"datasheets/stm32/stm32h743.pdf"`).
///
/// Invariants:
/// - Non-empty and at most [`MAX_ORG_FILE_PATH_BYTES`] (256) UTF-8 bytes.
/// - No leading or trailing `/`, and no empty segments (`//`).
/// - No `.` or `..` segments.
/// - No backslash (`\`).
/// - No NUL or other control characters (`char::is_control`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct OrgFilePath(String);

impl OrgFilePath {
    /// Validate a normalized POSIX relative path.
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        if text.is_empty() {
            return Err("org file path must not be empty".into());
        }
        if text.len() > MAX_ORG_FILE_PATH_BYTES {
            return Err(format!(
                "org file path exceeds {MAX_ORG_FILE_PATH_BYTES} bytes"
            ));
        }
        if text.starts_with('/') {
            return Err("org file path must be relative (no leading '/')".into());
        }
        if text.ends_with('/') {
            return Err("org file path must not end with '/'".into());
        }
        if text.contains('\\') {
            return Err("org file path must use '/' separators (no '\\')".into());
        }
        if text.chars().any(char::is_control) {
            return Err("org file path must not contain NUL or control characters".into());
        }
        for segment in text.split('/') {
            if segment.is_empty() {
                return Err("org file path must not contain empty segments ('//')".into());
            }
            if segment == "." || segment == ".." {
                return Err("org file path must not contain '.' or '..' segments".into());
            }
        }
        Ok(Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The final path segment (file name).
    pub fn file_name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or(&self.0)
    }

    /// The parent folder path, or `None` for a file at the org root.
    pub fn parent_dir(&self) -> Option<&str> {
        self.0.rsplit_once('/').map(|(dir, _)| dir)
    }

    /// Iterate over validated POSIX path segments.
    pub fn segments(&self) -> std::str::Split<'_, char> {
        self.0.split('/')
    }
}

impl fmt::Display for OrgFilePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for OrgFilePath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<OrgFilePath> for String {
    fn from(value: OrgFilePath) -> String {
        value.0
    }
}

impl TryFrom<String> for OrgFilePath {
    type Error = String;

    fn try_from(value: String) -> std::result::Result<Self, String> {
        Self::parse(&value)
    }
}

/// Summary of the latest live revision of one file in an organization's shared
/// folder (`GET /v1/orgs/{slug}/files`, `PUT .../content`, `POST .../revert`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgFileEntry {
    pub path: String,
    pub latest_rev: u32,
    pub sha256: ContentHash,
    pub size_bytes: u64,
    pub mime_type: String,
    pub updated_by: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// `GET /v1/orgs/{slug}/files` reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgFilesListResponse {
    pub org_slug: String,
    pub manifest_sha256: ContentHash,
    pub total_bytes: u64,
    pub quota_bytes: u64,
    pub files: Vec<OrgFileEntry>,
}

/// One append-only revision (or soft-delete tombstone) of an org shared file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgFileRevision {
    pub rev: u32,
    pub sha256: ContentHash,
    pub size_bytes: u64,
    pub mime_type: String,
    pub created_by: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default)]
    pub deleted: bool,
}

/// `GET /v1/orgs/{slug}/files/history?path=<rel>` reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgFileHistoryResponse {
    pub org_slug: String,
    pub path: String,
    pub revisions: Vec<OrgFileRevision>,
}

/// `POST /v1/orgs/{slug}/files/revert` JSON request body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgFileRevertRequest {
    pub path: String,
    pub target_rev: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_rev: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl OrgFileRevertRequest {
    /// Validate path, revision number, and optional commit message.
    pub fn check(&self) -> Result<()> {
        OrgFilePath::parse(&self.path).map_err(Error::Invalid)?;
        if self.target_rev == 0 {
            return Err(Error::Invalid(
                "target_rev must be a positive revision number".into(),
            ));
        }
        if let Some(msg) = &self.message {
            check_commit_message(msg)?;
        }
        Ok(())
    }
}

/// Query parameters for `PUT /v1/orgs/{slug}/files/content`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrgFileUploadQuery {
    pub path: OrgFilePath,
    pub expected_rev: Option<u32>,
    pub message: Option<String>,
    pub mime_type: Option<String>,
}

/// Query parameters for `GET /v1/orgs/{slug}/files/content`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrgFileDownloadQuery {
    pub path: OrgFilePath,
    pub rev: Option<u32>,
}

/// Query parameters for `DELETE /v1/orgs/{slug}/files/content`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrgFileDeleteQuery {
    pub path: OrgFilePath,
    pub expected_rev: Option<u32>,
    pub message: Option<String>,
}

/// Validate an optional commit message for upload, delete, or revert.
pub fn check_commit_message(message: &str) -> Result<()> {
    if message.len() > MAX_ORG_FILE_MESSAGE_BYTES {
        return Err(Error::TooLarge(format!(
            "commit message exceeds {MAX_ORG_FILE_MESSAGE_BYTES} bytes"
        )));
    }
    if message.chars().any(char::is_control) {
        return Err(Error::Invalid(
            "commit message must not contain control characters".into(),
        ));
    }
    Ok(())
}
