//! Phase B — Board Review Workspace (contract 1.8): workspace summary,
//! spatial and general review notes, threaded replies, formal discipline
//! revision sign-offs, and Markdown research docs with CAS attachments.
use crate::ids::ContentHash;
use crate::limits::MAX_NAME;
use crate::project::{OwnerRevision, ProjectRef};
use crate::publish::{Spdx, Visibility, is_slug};
use serde::{Deserialize, Serialize};
use std::fmt;

/// A validated slug for a project or program research document (1–64 lowercase
/// ASCII letters and digits in words joined by single `-`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct DocSlug(String);

impl DocSlug {
    pub fn parse(text: &str) -> Option<Self> {
        is_slug(text, MAX_NAME).then(|| Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DocSlug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<DocSlug> for String {
    fn from(value: DocSlug) -> String {
        value.0
    }
}

impl TryFrom<String> for DocSlug {
    type Error = String;
    fn try_from(text: String) -> std::result::Result<Self, String> {
        Self::parse(&text).ok_or_else(|| {
            format!("a doc slug is 1–{MAX_NAME} lower-case letters and digits, words joined by single '-'")
        })
    }
}

/// Workspace and organization role hierarchy (1.8).
///
/// Hierarchy: `Viewer < Reviewer (free) < Editor (paid seat) < Admin < Owner`.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceRole {
    #[default]
    Viewer,
    Reviewer,
    Editor,
    Admin,
    Owner,
}

impl WorkspaceRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Reviewer => "reviewer",
            Self::Editor => "editor",
            Self::Admin => "admin",
            Self::Owner => "owner",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "viewer" => Some(Self::Viewer),
            "reviewer" => Some(Self::Reviewer),
            "editor" => Some(Self::Editor),
            "admin" => Some(Self::Admin),
            "owner" => Some(Self::Owner),
            _ => None,
        }
    }

    /// Whether this role may create review notes, replies, status updates, and
    /// formal revision sign-offs (`Reviewer+`).
    pub fn can_review(self) -> bool {
        self >= Self::Reviewer
    }

    /// Whether this role may edit research docs, upload CAS attachments, or
    /// modify project/program contents (`Editor+`).
    pub fn can_edit(self) -> bool {
        self >= Self::Editor
    }

    /// Whether this role may manage members, delete any note, or change
    /// project AI privacy overrides (`Admin+`).
    pub fn can_admin(self) -> bool {
        self >= Self::Admin
    }

    /// Whether this role consumes a paid editor seat (`Editor+`; `Reviewer`
    /// and `Viewer` are always free).
    pub fn is_paid_seat(self) -> bool {
        self >= Self::Editor
    }
}

/// Review decision counts on a project's latest revision (1.8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceReviewCounts {
    #[serde(default)]
    pub approved: u64,
    #[serde(default)]
    pub changes_requested: u64,
}

/// `GET /v1/projects/{publisher}/{project}/workspace` (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSummary {
    pub project: ProjectRef,
    pub visibility: Visibility,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub licence: Option<Spdx>,
    pub role: WorkspaceRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<OwnerRevision>,
    #[serde(default)]
    pub revisions: u64,
    #[serde(default)]
    pub open_notes: u64,
    #[serde(default)]
    pub total_notes: u64,
    #[serde(default)]
    pub docs: u64,
    #[serde(default)]
    pub latest_reviews: WorkspaceReviewCounts,
}

/// Which workspace view a spatial or general board review note targets (1.8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NoteView {
    #[default]
    #[serde(rename = "general")]
    General,
    #[serde(rename = "schematic")]
    Schematic,
    #[serde(rename = "layout")]
    Layout,
    #[serde(rename = "3d")]
    ThreeD,
    #[serde(rename = "bom")]
    Bom,
}

impl NoteView {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Schematic => "schematic",
            Self::Layout => "layout",
            Self::ThreeD => "3d",
            Self::Bom => "bom",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "general" => Some(Self::General),
            "schematic" => Some(Self::Schematic),
            "layout" => Some(Self::Layout),
            "3d" => Some(Self::ThreeD),
            "bom" => Some(Self::Bom),
            _ => None,
        }
    }
}

/// Lifecycle status of a board review note (1.8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteStatus {
    #[default]
    Open,
    Resolved,
}

impl NoteStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Resolved => "resolved",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "open" => Some(Self::Open),
            "resolved" => Some(Self::Resolved),
            _ => None,
        }
    }
}

/// Optional `?status=open|resolved|all` filter on
/// `GET /v1/projects/{publisher}/{project}/notes` (1.8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteStatusFilter {
    Open,
    Resolved,
    #[default]
    All,
}

impl NoteStatusFilter {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Resolved => "resolved",
            Self::All => "all",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "open" => Some(Self::Open),
            "resolved" => Some(Self::Resolved),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

/// One threaded reply attached to a [`ProjectNote`] (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteReply {
    pub id: u64,
    pub author_email: String,
    pub body: String,
    pub created_at: u64,
}

/// One spatial or general board review note (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectNote {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_sha: Option<ContentHash>,
    #[serde(default)]
    pub view: NoteView,
    /// Optional X coordinate in integer nanometres.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x_nm: Option<i64>,
    /// Optional Y coordinate in integer nanometres.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refdes: Option<String>,
    #[serde(default)]
    pub status: NoteStatus,
    pub author_email: String,
    pub body: String,
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<u64>,
    #[serde(default)]
    pub replies: Vec<NoteReply>,
}

/// `POST /v1/projects/{publisher}/{project}/notes` request (1.8).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateNoteRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_sha: Option<ContentHash>,
    #[serde(default)]
    pub view: NoteView,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refdes: Option<String>,
    pub body: String,
}

/// `GET /v1/projects/{publisher}/{project}/notes` reply (1.8).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectNotesReply {
    #[serde(default)]
    pub notes: Vec<ProjectNote>,
}

/// `POST /v1/projects/{publisher}/{project}/notes` reply (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectNoteReply {
    pub note: ProjectNote,
}

/// `POST /v1/projects/{publisher}/{project}/notes/{id}/replies` request (1.8).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateNoteReplyRequest {
    pub body: String,
}

/// `POST /v1/projects/{publisher}/{project}/notes/{id}/replies` reply (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteReplyEnvelope {
    pub reply: NoteReply,
}

/// `POST /v1/projects/{publisher}/{project}/notes/{id}/status` request (1.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateNoteStatusRequest {
    pub status: NoteStatus,
}

/// `POST /v1/projects/{publisher}/{project}/notes/{id}/status` reply (1.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteStatusReply {
    pub id: u64,
    pub status: NoteStatus,
}

/// Engineering discipline for a formal revision sign-off (1.8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDiscipline {
    #[default]
    General,
    Ee,
    Me,
    Dfm,
    Emc,
    Firmware,
}

impl ReviewDiscipline {
    pub const ALL: [Self; 6] = [
        Self::General,
        Self::Ee,
        Self::Me,
        Self::Dfm,
        Self::Emc,
        Self::Firmware,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Ee => "ee",
            Self::Me => "me",
            Self::Dfm => "dfm",
            Self::Emc => "emc",
            Self::Firmware => "firmware",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Ee => "EE",
            Self::Me => "ME",
            Self::Dfm => "DFM",
            Self::Emc => "EMC",
            Self::Firmware => "Firmware",
        }
    }
}

/// Decision of a formal revision sign-off (1.8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    #[default]
    Commented,
}

impl ReviewDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::ChangesRequested => "changes_requested",
            Self::Commented => "commented",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::Approved => "Approved",
            Self::ChangesRequested => "Changes requested",
            Self::Commented => "Commented",
        }
    }
}

/// `POST /v1/projects/{publisher}/{project}/revisions/{sha256}/reviews` request (1.8).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateReviewRequest {
    pub discipline: ReviewDiscipline,
    pub decision: ReviewDecision,
    #[serde(default)]
    pub summary: String,
}

/// One formal revision sign-off record (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionReview {
    pub id: u64,
    pub revision_sha: ContentHash,
    pub reviewer_email: String,
    pub discipline: ReviewDiscipline,
    pub decision: ReviewDecision,
    #[serde(default)]
    pub summary: String,
    pub created_at: u64,
}

/// `GET /v1/projects/{publisher}/{project}/revisions/{sha256}/reviews` reply (1.8).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionReviewsReply {
    #[serde(default)]
    pub reviews: Vec<RevisionReview>,
    #[serde(default)]
    pub approved: u64,
    #[serde(default)]
    pub changes_requested: u64,
}

/// `POST /v1/projects/{publisher}/{project}/revisions/{sha256}/reviews` reply (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionReviewReply {
    pub review: RevisionReview,
}

/// Content-addressed binary attachment on a research document (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocAsset {
    pub id: u64,
    pub hash: ContentHash,
    pub filename: String,
    pub content_type: String,
    pub bytes: u64,
    pub created_at: u64,
}

/// Summary row for a Markdown research document (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResearchDocSummary {
    pub id: u64,
    pub slug: String,
    pub title: String,
    pub author_email: String,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default)]
    pub asset_count: u64,
}

/// Full Markdown research document with its CAS attachments (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResearchDoc {
    pub id: u64,
    pub slug: String,
    pub title: String,
    #[serde(default)]
    pub body_md: String,
    pub author_email: String,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default)]
    pub assets: Vec<DocAsset>,
}

/// `GET /v1/projects/{publisher}/{project}/docs` reply (1.8).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResearchDocsReply {
    #[serde(default)]
    pub docs: Vec<ResearchDocSummary>,
}

/// `GET` / `PUT` single research document reply (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResearchDocReply {
    pub doc: ResearchDoc,
}

/// `PUT` research document request (1.8).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpsertDocRequest {
    pub title: String,
    pub body_md: String,
}

/// `POST /v1/projects/{publisher}/{project}/docs/{slug}/assets` reply (1.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocAssetReply {
    pub asset: DocAsset,
}
