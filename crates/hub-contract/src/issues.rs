//! Registered-user part issue reporting (`POST /v1/entries/{publisher}/{name}/issues`,
//! contract 1.10).
//!
//! Allows signed-in users to report pinout, footprint, 3D model, reference
//! blueprint, or datasheet errors against a published Hub entry.
use crate::limits::{MAX_LIST_ROWS, MAX_PART_ISSUE_DESCRIPTION, MAX_PART_ISSUE_TITLE};
use crate::publish::{EntryId, EntryVersion};
use crate::{Error, Result};
#[cfg(feature = "schema")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Category of an issue reported against a published Hub part/package/block entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PartIssueCategory {
    PinoutError,
    FootprintError,
    Model3dError,
    BlueprintError,
    DatasheetMismatch,
    Other,
}

impl PartIssueCategory {
    pub const ALL: [Self; 6] = [
        Self::PinoutError,
        Self::FootprintError,
        Self::Model3dError,
        Self::BlueprintError,
        Self::DatasheetMismatch,
        Self::Other,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PinoutError => "pinout_error",
            Self::FootprintError => "footprint_error",
            Self::Model3dError => "model3d_error",
            Self::BlueprintError => "blueprint_error",
            Self::DatasheetMismatch => "datasheet_mismatch",
            Self::Other => "other",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::PinoutError => "Pinout error",
            Self::FootprintError => "Footprint error",
            Self::Model3dError => "3D model error",
            Self::BlueprintError => "Blueprint error",
            Self::DatasheetMismatch => "Datasheet mismatch",
            Self::Other => "Other",
        }
    }
}

/// `POST /v1/entries/{publisher}/{name}/issues` request body (1.10).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
pub struct CreatePartIssueRequest {
    pub category: PartIssueCategory,
    pub title: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<EntryVersion>,
}

impl CreatePartIssueRequest {
    /// Enforce non-empty, bounded title (`<= 160` bytes) and description (`<= 4000` bytes).
    pub fn check(&self) -> Result<()> {
        let title = self.title.trim();
        if title.is_empty() {
            return Err(Error::Invalid("issue title must not be empty".into()));
        }
        if self.title.len() > MAX_PART_ISSUE_TITLE {
            return Err(Error::TooLarge(format!(
                "issue title exceeds {MAX_PART_ISSUE_TITLE} bytes"
            )));
        }
        let desc = self.description.trim();
        if desc.is_empty() {
            return Err(Error::Invalid("issue description must not be empty".into()));
        }
        if self.description.len() > MAX_PART_ISSUE_DESCRIPTION {
            return Err(Error::TooLarge(format!(
                "issue description exceeds {MAX_PART_ISSUE_DESCRIPTION} bytes"
            )));
        }
        Ok(())
    }
}

/// Summary of one reported part issue returned by `POST` / `GET /v1/entries/{publisher}/{name}/issues`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
pub struct PartIssueSummary {
    pub id: String,
    pub entry_id: EntryId,
    pub category: PartIssueCategory,
    pub title: String,
    pub status: String,
    pub created_at: String,
}

/// One page of part issues returned by `GET /v1/entries/{publisher}/{name}/issues`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
pub struct PartIssueList {
    pub total: usize,
    #[serde(default)]
    pub issues: Vec<PartIssueSummary>,
}

impl PartIssueList {
    pub fn check(&self) -> Result<()> {
        if self.issues.len() > MAX_LIST_ROWS {
            return Err(Error::TooLarge(format!(
                "a part issue list holds at most {MAX_LIST_ROWS} rows"
            )));
        }
        Ok(())
    }
}
