//! Phase C — Organizations, Multi-PCB Programs, Cross-Company Collaborators,
//! Rolled-Up Multi-Board BOM, and Per-Seat Billing (contract 1.8).
use crate::ids::ContentHash;
use crate::limits::MAX_NAME;
use crate::project::ProjectRef;
use crate::publish::{EntryName, PublisherSlug, Visibility, is_slug};
use crate::review::{ResearchDocSummary, WorkspaceRole};
use serde::{Deserialize, Serialize};
use std::fmt;

/// A validated organization slug (1–64 lower-case ASCII letters and digits in
/// words joined by single `-`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct OrgSlug(String);

impl OrgSlug {
    pub fn parse(text: &str) -> Option<Self> {
        is_slug(text, MAX_NAME).then(|| Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for OrgSlug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<OrgSlug> for String {
    fn from(value: OrgSlug) -> String {
        value.0
    }
}

impl TryFrom<String> for OrgSlug {
    type Error = String;
    fn try_from(text: String) -> std::result::Result<Self, String> {
        Self::parse(&text).ok_or_else(|| {
            format!("an organization slug is 1–{MAX_NAME} lower-case letters and digits, words joined by single '-'")
        })
    }
}

/// A validated multi-PCB program slug (1–64 lower-case ASCII letters and
/// digits in words joined by single `-`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ProgramSlug(String);

impl ProgramSlug {
    pub fn parse(text: &str) -> Option<Self> {
        is_slug(text, MAX_NAME).then(|| Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProgramSlug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<ProgramSlug> for String {
    fn from(value: ProgramSlug) -> String {
        value.0
    }
}

impl TryFrom<String> for ProgramSlug {
    type Error = String;
    fn try_from(text: String) -> std::result::Result<Self, String> {
        Self::parse(&text).ok_or_else(|| {
            format!("a program slug is 1–{MAX_NAME} lower-case letters and digits, words joined by single '-'")
        })
    }
}

/// Format query parameter for `GET /v1/orgs/{org}/programs/{program}/bom` (1.8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum BomFormat {
    #[default]
    Json,
    Csv,
}

impl BomFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Csv => "csv",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "json" => Some(Self::Json),
            "csv" => Some(Self::Csv),
            _ => None,
        }
    }
}

/// Summary of an organization returned by `GET /v1/orgs`, `POST /v1/orgs`, and
/// `GET /v1/orgs/{org}` (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgSummary {
    pub id: u64,
    pub slug: String,
    pub name: String,
    pub role: WorkspaceRole,
    #[serde(default)]
    pub seats: u32,
    #[serde(default)]
    pub editor_seats_limit: u32,
    #[serde(default)]
    pub editor_seats_used: u32,
    #[serde(default)]
    pub program_count: u64,
    #[serde(default)]
    pub member_count: u64,
    #[serde(default)]
    pub created_at: u64,
    /// When `true`, all new boards created under this organization must enable
    /// Zero-Knowledge E2EE (1.9).
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_e2ee: bool,
}

/// Organization-level security & E2EE policy preferences (1.9).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgPolicy {
    /// Require Zero-Knowledge E2EE on all new boards created under this org (1.9).
    #[serde(default)]
    pub require_e2ee: bool,
    /// Optional company-held offline X25519 escrow public key (base64) for
    /// recovering departing employees' E2EE boards (1.9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escrow_pubkey_b64: Option<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// `GET /v1/orgs` reply (1.8).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgsReply {
    #[serde(default)]
    pub orgs: Vec<OrgSummary>,
}

/// `POST /v1/orgs` request (1.8).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateOrgRequest {
    pub slug: String,
    pub name: String,
}

/// `POST /v1/orgs` reply (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgReply {
    pub org: OrgSummary,
}

/// One organization or cross-company program member row (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberRow {
    pub id: u64,
    pub email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub role: WorkspaceRole,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_at: Option<i64>,
}

/// `POST /v1/orgs/{org}/members` and
/// `POST /v1/orgs/{org}/programs/{program}/members` request (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteMemberRequest {
    pub email: String,
    pub role: WorkspaceRole,
}

/// `POST .../members` reply (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberReply {
    pub member: MemberRow,
}

/// Summary row of a multi-PCB program (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramSummary {
    pub id: u64,
    pub slug: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub board_count: u64,
    #[serde(default)]
    pub doc_count: u64,
    #[serde(default)]
    pub member_count: u64,
    #[serde(default)]
    pub updated_at: u64,
}

/// `GET /v1/orgs/{org}` reply (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgDetailReply {
    pub org: OrgSummary,
    #[serde(default)]
    pub members: Vec<MemberRow>,
    #[serde(default)]
    pub programs: Vec<ProgramSummary>,
}

/// `POST /v1/orgs/{org}/programs` request (1.8).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateProgramRequest {
    pub slug: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
}

/// `POST /v1/orgs/{org}/programs` reply (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramReply {
    pub program: ProgramSummary,
}

/// Minimal organization identity carried inside [`ProgramDetail`] (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramOrgRef {
    pub id: u64,
    pub slug: String,
    pub name: String,
}

/// Program metadata header carried inside [`ProgramDetail`] (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramHeader {
    pub id: u64,
    pub slug: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub role: WorkspaceRole,
}

/// One PCB project belonging to a multi-PCB program (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramBoard {
    pub project: ProjectRef,
    #[serde(default)]
    pub board_role: String,
    #[serde(default)]
    pub quantity_per_unit: u32,
    pub visibility: Visibility,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_sha256: Option<ContentHash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_uploaded_at: Option<u64>,
    #[serde(default)]
    pub revisions: u64,
    #[serde(default)]
    pub open_notes: u64,
    #[serde(default)]
    pub approved_reviews: u64,
}

/// `GET /v1/orgs/{org}/programs/{program}` reply (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramDetail {
    pub org: ProgramOrgRef,
    pub program: ProgramHeader,
    #[serde(default)]
    pub boards: Vec<ProgramBoard>,
    #[serde(default)]
    pub members: Vec<MemberRow>,
    #[serde(default)]
    pub docs: Vec<ResearchDocSummary>,
}

/// `POST /v1/orgs/{org}/programs/{program}/projects` request (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddProgramProjectRequest {
    pub publisher: PublisherSlug,
    pub project: EntryName,
    #[serde(default)]
    pub board_role: String,
    pub quantity_per_unit: u32,
}

/// `POST /v1/orgs/{org}/programs/{program}/projects` reply (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramBoardReply {
    pub board: ProgramBoard,
}

/// Per-board usage breakdown for one [`RolledUpBomLine`] (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolledUpBomBoard {
    /// `"publisher/project"` identifier of the contributing board.
    pub project: String,
    #[serde(default)]
    pub board_role: String,
    #[serde(default)]
    pub quantity_per_unit: u32,
    #[serde(default)]
    pub board_quantity: u32,
    #[serde(default)]
    pub designators: Vec<String>,
}

/// One aggregated component line across all boards in a program (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolledUpBomLine {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<String>,
    #[serde(default)]
    pub summary: String,
    pub fitted: bool,
    pub total_quantity: u32,
    #[serde(default)]
    pub boards: Vec<RolledUpBomBoard>,
}

/// `GET /v1/orgs/{org}/programs/{program}/bom` JSON reply (1.8).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolledUpBom {
    pub program: String,
    #[serde(default)]
    pub boards_included: u64,
    #[serde(default)]
    pub unique_lines: u64,
    #[serde(default)]
    pub total_fitted_parts: u64,
    #[serde(default)]
    pub lines: Vec<RolledUpBomLine>,
}
