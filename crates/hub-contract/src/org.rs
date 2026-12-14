//! Organizations, Cross-Company Collaborators, Per-Seat Billing, and Org
//! Security Policy (contract 1.12 — clean-break holistic projects, zero legacy
//! `programs`).
use crate::limits::MAX_NAME;
use crate::project::ProjectSummary;
use crate::publish::is_slug;
use crate::review::WorkspaceRole;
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

/// Summary of an organization returned by `GET /v1/orgs`, `POST /v1/orgs`, and
/// `GET /v1/orgs/{org}`.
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
    pub project_count: u64,
    #[serde(default)]
    pub member_count: u64,
    #[serde(default)]
    pub created_at: u64,
    /// When `true`, all new projects created under this organization must
    /// enable Zero-Knowledge E2EE (1.9).
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_e2ee: bool,
}

/// Organization-level security & E2EE policy preferences (`GET/PUT /v1/orgs/{org}/policy`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgPolicy {
    /// Require Zero-Knowledge E2EE on all new projects created under this org.
    #[serde(default)]
    pub require_e2ee: bool,
    /// Optional company-held offline X25519 escrow public key (base64) for
    /// recovering departing employees' E2EE projects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escrow_pubkey_b64: Option<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// `GET /v1/orgs` reply.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgsReply {
    #[serde(default)]
    pub orgs: Vec<OrgSummary>,
}

/// `POST /v1/orgs` request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateOrgRequest {
    pub slug: String,
    pub name: String,
}

/// `POST /v1/orgs` reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgReply {
    pub org: OrgSummary,
}

/// One organization or cross-company project member row.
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

/// `POST /v1/orgs/{org}/members` and `POST /v1/projects/{pub}/{proj}/members` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteMemberRequest {
    pub email: String,
    pub role: WorkspaceRole,
}

/// `POST .../members` reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberReply {
    pub member: MemberRow,
}

/// `GET /v1/orgs/{org}` reply (1.12: returns holistic `projects` owned by the org).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgDetailReply {
    pub org: OrgSummary,
    #[serde(default)]
    pub members: Vec<MemberRow>,
    #[serde(default)]
    pub projects: Vec<ProjectSummary>,
}
