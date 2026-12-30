//! Unified 2D + 3D Project Review Workspace (contract 1.12): workspace
//! summary, spatial 2D board pins & 3D assembly pins, threaded replies,
//! formal discipline sign-offs, and Markdown research docs with CAS attachments.
use crate::ids::{BoardSlug, ContentHash};
use crate::limits::{MAX_NAME, MAX_NOTE_NODE_KEY, MAX_REASON};
use crate::project::{OwnerRevision, ProjectRef};
use crate::publish::{Spdx, Visibility, is_slug};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::fmt;

/// A validated slug for a project research document (1–64 lowercase ASCII
/// letters and digits in words joined by single `-`).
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

/// Workspace and organization role hierarchy.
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
    /// formal discipline sign-offs (`Reviewer+`).
    pub fn can_review(self) -> bool {
        self >= Self::Reviewer
    }

    /// Whether this role may edit research docs, upload CAS attachments, or
    /// modify project contents (`Editor+`).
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

/// Review decision counts on a project's latest revision or assembly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceReviewCounts {
    #[serde(default)]
    pub approved: u64,
    #[serde(default)]
    pub changes_requested: u64,
}

/// `GET /v1/projects/{publisher}/{project}/workspace`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceSummary {
    pub project: ProjectRef,
    pub visibility: Visibility,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub licence: Option<Spdx>,
    pub role: WorkspaceRole,
    /// Board owning `latest` and `latest_reviews` (contract 1.15).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<BoardSlug>,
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
    /// Review counts scoped strictly to `(board, latest.sha256)`.
    #[serde(default)]
    pub latest_reviews: WorkspaceReviewCounts,
    /// Project-wide review counts across all boards, revisions, and assemblies
    /// (distinct from `latest_reviews`; contract 1.15).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_reviews: Option<WorkspaceReviewCounts>,
}

/// Which workspace view a spatial or general project review note targets (1.12).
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
    #[serde(rename = "assembly")]
    Assembly,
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
            Self::Assembly => "assembly",
            Self::Bom => "bom",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "general" => Some(Self::General),
            "schematic" => Some(Self::Schematic),
            "layout" => Some(Self::Layout),
            "3d" => Some(Self::ThreeD),
            "assembly" => Some(Self::Assembly),
            "bom" => Some(Self::Bom),
            _ => None,
        }
    }
}

/// Lifecycle status of a project review note.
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
/// `GET /v1/projects/{publisher}/{project}/notes`.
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

/// Urgency/blocking classification of a project review note (contract 1.16).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteSeverity {
    /// Blocks sign-off or release until resolved (`"blocking"`).
    Blocking,
    /// Open engineering question requiring clarification (`"question"`).
    Question,
    /// Informational observation or suggestion (`"note"`, default).
    #[default]
    Note,
}

impl NoteSeverity {
    pub const ALL: [Self; 3] = [Self::Blocking, Self::Question, Self::Note];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blocking => "blocking",
            Self::Question => "question",
            Self::Note => "note",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "blocking" => Some(Self::Blocking),
            "question" => Some(Self::Question),
            "note" => Some(Self::Note),
            _ => None,
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::Blocking => "Blocking",
            Self::Question => "Question",
            Self::Note => "Note",
        }
    }
}

/// One threaded reply attached to a [`ProjectNote`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteReply {
    pub id: u64,
    pub author_email: String,
    pub body: String,
    pub created_at: u64,
}

/// One unified 2D board or 3D assembly review note (1.12).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectNote {
    pub id: u64,
    /// Target board slug inside the project for 2D/single-board pins (1.12).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<BoardSlug>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_sha: Option<ContentHash>,
    /// Target assembly revision sequence for 3D assembly pins (1.12).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assembly_rev: Option<u64>,
    #[serde(default)]
    pub view: NoteView,
    /// Optional 2D X coordinate in integer nanometres.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x_nm: Option<i64>,
    /// Optional 2D Y coordinate in integer nanometres.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refdes: Option<String>,
    /// Target glTF 2.0 node key (`pcb__<id>`, `mech__<id>`, `ic__<id>`) for 3D pins (1.12).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_key: Option<String>,
    /// Member-local 3D pin coordinates in millimetres (glTF metres × 1000.0) (1.12).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_pos_mm: Option<[f64; 3]>,
    /// Member-local 3D surface normal direction at the pin anchor (1.12).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normal_dir: Option<[f32; 3]>,
    /// Optional engineering discipline tag for this review note (contract 1.16).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discipline: Option<ReviewDiscipline>,
    /// Optional urgency/blocking severity for this review note (contract 1.16).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<NoteSeverity>,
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

/// `POST /v1/projects/{publisher}/{project}/notes` request (1.12).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CreateNoteRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<BoardSlug>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_sha: Option<ContentHash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assembly_rev: Option<u64>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_pos_mm: Option<[f64; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normal_dir: Option<[f32; 3]>,
    /// Optional engineering discipline tag for this review note (contract 1.16).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discipline: Option<ReviewDiscipline>,
    /// Optional urgency/blocking severity for this review note (contract 1.16).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<NoteSeverity>,
    pub body: String,
}

impl CreateNoteRequest {
    /// Validate note body, optional 3D node key length, and finite coordinates.
    pub fn check(&self) -> Result<()> {
        if self.body.trim().is_empty() {
            return Err(Error::Invalid("note body must not be empty".into()));
        }
        if self.body.chars().count() > MAX_REASON {
            return Err(Error::TooLarge(format!(
                "note body exceeds {MAX_REASON} characters"
            )));
        }
        if let Some(key) = &self.node_key {
            if key.trim().is_empty() {
                return Err(Error::Invalid("note node_key must not be empty".into()));
            }
            if key.chars().count() > MAX_NOTE_NODE_KEY {
                return Err(Error::TooLarge(format!(
                    "note node_key exceeds {MAX_NOTE_NODE_KEY} characters"
                )));
            }
        }
        if let Some(pos) = self.local_pos_mm
            && !pos.iter().all(|v| v.is_finite())
        {
            return Err(Error::Invalid(
                "note local_pos_mm coordinates must be finite".into(),
            ));
        }
        if let Some(dir) = self.normal_dir
            && !dir.iter().all(|v| v.is_finite())
        {
            return Err(Error::Invalid(
                "note normal_dir components must be finite".into(),
            ));
        }
        Ok(())
    }
}

/// `GET /v1/projects/{publisher}/{project}/notes` reply.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectNotesReply {
    #[serde(default)]
    pub notes: Vec<ProjectNote>,
}

/// `POST /v1/projects/{publisher}/{project}/notes` reply.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectNoteReply {
    pub note: ProjectNote,
}

/// `POST /v1/projects/{publisher}/{project}/notes/{id}/replies` request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateNoteReplyRequest {
    pub body: String,
}

/// `POST /v1/projects/{publisher}/{project}/notes/{id}/replies` reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteReplyEnvelope {
    pub reply: NoteReply,
}

/// `POST /v1/projects/{publisher}/{project}/notes/{id}/status` request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateNoteStatusRequest {
    pub status: NoteStatus,
}

/// `POST /v1/projects/{publisher}/{project}/notes/{id}/status` reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteStatusReply {
    pub id: u64,
    pub status: NoteStatus,
}

/// Engineering discipline for a formal project/board/assembly sign-off.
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

    pub fn parse(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|d| d.as_str() == word)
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

/// Decision of a formal discipline sign-off.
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

/// Optional query filters for `GET /v1/projects/{pub}/{proj}/reviews` (1.12).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ProjectReviewsQuery {
    pub board: Option<BoardSlug>,
    pub revision_sha: Option<ContentHash>,
    pub assembly_rev: Option<u64>,
}

/// `POST /v1/projects/{publisher}/{project}/reviews` request (1.12):
/// targets either `board + revision_sha` OR `assembly_rev`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateReviewRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<BoardSlug>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_sha: Option<ContentHash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assembly_rev: Option<u64>,
    pub discipline: ReviewDiscipline,
    pub decision: ReviewDecision,
    #[serde(default)]
    pub summary: String,
}

/// One formal discipline sign-off record targeting a board revision or an assembly snapshot (1.12).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectReview {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<BoardSlug>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_sha: Option<ContentHash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assembly_rev: Option<u64>,
    pub reviewer_email: String,
    pub discipline: ReviewDiscipline,
    pub decision: ReviewDecision,
    #[serde(default)]
    pub summary: String,
    pub created_at: u64,
}

/// `GET /v1/projects/{publisher}/{project}/reviews` reply (1.12).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectReviewsReply {
    #[serde(default)]
    pub reviews: Vec<ProjectReview>,
    #[serde(default)]
    pub approved: u64,
    #[serde(default)]
    pub changes_requested: u64,
}

/// `POST /v1/projects/{publisher}/{project}/reviews` reply (1.12).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectReviewReply {
    pub review: ProjectReview,
}

/// Content-addressed binary attachment on a research document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocAsset {
    pub id: u64,
    pub hash: ContentHash,
    pub filename: String,
    pub content_type: String,
    pub bytes: u64,
    pub created_at: u64,
}

/// Summary row for a Markdown research document.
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

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// Full Markdown research document with its CAS attachments.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResearchDoc {
    pub id: u64,
    pub slug: String,
    pub title: String,
    #[serde(default)]
    pub body_md: String,
    pub author_email: String,
    /// Monotonic per-document revision counter starting at `1` on create and
    /// incremented on every update (F1).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub version: u64,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default)]
    pub assets: Vec<DocAsset>,
}

/// `GET /v1/projects/{publisher}/{project}/docs` reply.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResearchDocsReply {
    #[serde(default)]
    pub docs: Vec<ResearchDocSummary>,
}

/// `GET` / `PUT` single research document reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResearchDocReply {
    pub doc: ResearchDoc,
}

/// Query parameter name carrying the immutable document ID precondition on
/// `DELETE /v1/projects/{publisher}/{project}/docs/{slug}` (F1).
pub const DELETE_DOC_EXPECTED_ID_PARAM: &str = "expected_id";
/// Query parameter name carrying the monotonic document version precondition on
/// `DELETE /v1/projects/{publisher}/{project}/docs/{slug}` (F1).
pub const DELETE_DOC_EXPECTED_VERSION_PARAM: &str = "expected_version";
/// Query parameter name carrying the optional optimistic timestamp precondition
/// on `DELETE /v1/projects/{publisher}/{project}/docs/{slug}`.
pub const DELETE_DOC_EXPECTED_UPDATED_AT_PARAM: &str = "expected_updated_at";

/// Validated immutable document identity + monotonic version precondition
/// returned by [`DeleteDocQuery::check`] (F1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DocPrecondition {
    pub id: u64,
    pub version: u64,
    pub updated_at: Option<u64>,
}

/// Explicit optimistic concurrency precondition for saving a research document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DocWriteCondition {
    /// Create a brand-new document; refuse with `409 doc.slug_exists` if the
    /// slug already exists.
    CreateOnly,
    /// Update an existing document only if its immutable `id`, monotonic
    /// `version`, and optional `updated_at` match; refuse with
    /// `409 doc.conflict` if deleted/recreated or modified concurrently (F1).
    ExpectedDoc {
        id: u64,
        version: u64,
        updated_at: Option<u64>,
    },
}

/// `PUT /v1/projects/{publisher}/{project}/docs/{slug}` request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpsertDocRequest {
    pub title: String,
    pub body_md: String,
    /// When `true`, refuse with `409 doc.slug_exists` instead of overwriting an
    /// existing document.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub create_only: bool,
    /// Immutable document ID matching [`ResearchDoc::id`] (F1). Required
    /// together with `expected_version` for updates so a same-second delete +
    /// recreate of the same slug cannot be overwritten.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_id: Option<u64>,
    /// Monotonic per-document revision counter matching [`ResearchDoc::version`]
    /// (starting at `1` on create, incremented on every update) (F1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_version: Option<u64>,
    /// Optional secondary optimistic concurrency timestamp matching
    /// [`ResearchDoc::updated_at`]. Never sufficient on its own without
    /// `expected_id` and `expected_version`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_updated_at: Option<u64>,
}

impl UpsertDocRequest {
    /// Construct a create-only request (`create_only: true`).
    pub fn create(title: impl Into<String>, body_md: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            body_md: body_md.into(),
            create_only: true,
            expected_id: None,
            expected_version: None,
            expected_updated_at: None,
        }
    }

    /// Construct an identity + version-guarded update request
    /// (`expected_id`, `expected_version`, and `expected_updated_at`).
    pub fn update(
        title: impl Into<String>,
        body_md: impl Into<String>,
        expected_id: u64,
        expected_version: u64,
        expected_updated_at: u64,
    ) -> Self {
        Self {
            title: title.into(),
            body_md: body_md.into(),
            create_only: false,
            expected_id: Some(expected_id),
            expected_version: Some(expected_version),
            expected_updated_at: Some(expected_updated_at),
        }
    }

    /// Construct a request with an explicit [`DocWriteCondition`].
    pub fn with_condition(
        title: impl Into<String>,
        body_md: impl Into<String>,
        condition: DocWriteCondition,
    ) -> Self {
        match condition {
            DocWriteCondition::CreateOnly => Self::create(title, body_md),
            DocWriteCondition::ExpectedDoc {
                id,
                version,
                updated_at,
            } => Self {
                title: title.into(),
                body_md: body_md.into(),
                create_only: false,
                expected_id: Some(id),
                expected_version: Some(version),
                expected_updated_at: updated_at,
            },
        }
    }

    /// Resolve the explicit concurrency precondition, requiring either
    /// `create_only: true` (with all `expected_*` fields absent) or both
    /// non-zero `expected_id` and `expected_version`.
    pub fn condition(&self) -> Result<DocWriteCondition> {
        if self.create_only {
            if self.expected_id.is_some()
                || self.expected_version.is_some()
                || self.expected_updated_at.is_some()
            {
                return Err(Error::Invalid(
                    "research doc write cannot combine create_only with expected_id, expected_version, or expected_updated_at".into(),
                ));
            }
            return Ok(DocWriteCondition::CreateOnly);
        }
        match (self.expected_id, self.expected_version) {
            (Some(id), Some(version)) if id > 0 && version > 0 => {
                Ok(DocWriteCondition::ExpectedDoc {
                    id,
                    version,
                    updated_at: self.expected_updated_at,
                })
            }
            (Some(0), _) | (_, Some(0)) => Err(Error::Invalid(
                "research doc update requires non-zero expected_id and expected_version".into(),
            )),
            _ => Err(Error::Invalid(
                "research doc write requires either create_only or both expected_id and expected_version".into(),
            )),
        }
    }

    /// Validate title and concurrency precondition.
    pub fn check(&self) -> Result<DocWriteCondition> {
        let trimmed = self.title.trim();
        if trimmed.is_empty() {
            return Err(Error::Invalid(
                "research doc title must not be empty".into(),
            ));
        }
        if trimmed.chars().count() > 140 {
            return Err(Error::TooLarge(
                "research doc title exceeds 140 characters".into(),
            ));
        }
        self.condition()
    }
}

/// Optimistic concurrency precondition for
/// `DELETE /v1/projects/{publisher}/{project}/docs/{slug}` (F1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeleteDocQuery {
    /// Expected immutable [`ResearchDoc::id`]. Required together with
    /// `expected_version` so deleting an old document cannot delete a
    /// same-second replacement carrying the same slug.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_id: Option<u64>,
    /// Expected monotonic [`ResearchDoc::version`] revision counter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_version: Option<u64>,
    /// Optional secondary [`ResearchDoc::updated_at`] timestamp token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_updated_at: Option<u64>,
}

impl DeleteDocQuery {
    /// Construct an identity + version-guarded delete query matching
    /// `(expected_id, expected_version, expected_updated_at)`.
    pub const fn if_doc(expected_id: u64, expected_version: u64, expected_updated_at: u64) -> Self {
        Self {
            expected_id: Some(expected_id),
            expected_version: Some(expected_version),
            expected_updated_at: Some(expected_updated_at),
        }
    }

    /// Require explicit non-zero `expected_id` and `expected_version` tokens.
    pub fn check(&self) -> Result<DocPrecondition> {
        match (self.expected_id, self.expected_version) {
            (Some(id), Some(version)) if id > 0 && version > 0 => Ok(DocPrecondition {
                id,
                version,
                updated_at: self.expected_updated_at,
            }),
            (Some(0), _) | (_, Some(0)) => Err(Error::Invalid(
                "research doc delete requires non-zero expected_id and expected_version".into(),
            )),
            _ => Err(Error::Invalid(
                "research doc delete requires both expected_id and expected_version".into(),
            )),
        }
    }

    /// Append `?expected_id=<id>&expected_version=<ver>&expected_updated_at=<ts>`
    /// (for whichever parameters are present) to a route path.
    pub fn append_to_path(&self, path: &str) -> String {
        let mut params = Vec::new();
        if let Some(id) = self.expected_id {
            params.push(format!("{DELETE_DOC_EXPECTED_ID_PARAM}={id}"));
        }
        if let Some(version) = self.expected_version {
            params.push(format!("{DELETE_DOC_EXPECTED_VERSION_PARAM}={version}"));
        }
        if let Some(ts) = self.expected_updated_at {
            params.push(format!("{DELETE_DOC_EXPECTED_UPDATED_AT_PARAM}={ts}"));
        }
        if params.is_empty() {
            path.to_owned()
        } else {
            format!("{path}?{}", params.join("&"))
        }
    }
}

/// `POST /v1/projects/{publisher}/{project}/docs/{slug}/assets` reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocAssetReply {
    pub asset: DocAsset,
}
