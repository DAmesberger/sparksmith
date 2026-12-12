//! Every route: its method, path and query, whether it takes a sign-in, its
//! limits and what may be kept of its reply.
use crate::account::Role;
use crate::ids::{ContentHash, Revision, SourceLineageId, SourceRevision};
use crate::limits::{
    DEFAULT_SEARCH_ROWS, MAX_ACCOUNT_BYTES, MAX_BOM_BYTES, MAX_BUNDLE_BYTES,
    MAX_COLLAB_ASSET_BYTES, MAX_DOC_ASSET_BYTES, MAX_EXPORT_BYTES, MAX_FEEDBACK_REPLY_BYTES,
    MAX_FEEDBACK_REQUEST_BYTES, MAX_INDEX_BYTES, MAX_LIST_BYTES, MAX_MANIFEST_BYTES,
    MAX_PROJECT_BYTES, MAX_PROJECT_UPLOAD_BYTES, MAX_QUERY, MAX_REPORT_BYTES, MAX_REPRO_BYTES,
    MAX_RESEARCH_DOC_BYTES, MAX_SEARCH_BYTES, MAX_SHARD_BYTES, MAX_SHARE_BYTES,
    MAX_SUBMISSION_BYTES, MAX_TARGET_BYTES,
};
use crate::org::{BomFormat, OrgSlug, ProgramSlug};
use crate::project::{ProjectRef, ProjectSort, PublicProjectsQuery, ShareFile};
use crate::publish::{EntryId, EntryName, EntryRef, EntryVersion, Page, PublisherSlug};
use crate::review::{DocSlug, NoteStatusFilter};
use crate::sign::Ed25519Key;

/// The media type of every request and reply body but the files a
/// [`Route::reply_media_type`] names.
pub const MEDIA_TYPE: &str = "application/json";
/// The media type of a rolled-up program BOM CSV reply.
pub const CSV_MEDIA_TYPE: &str = "text/csv; charset=utf-8";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Delete,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
        }
    }
}

/// Whether a request carries `Authorization: Bearer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Auth {
    /// Never, signed in or not: the server needs no account.
    Public,
    /// When the client is signed in; the server may answer 401 without it.
    WhenSignedIn,
    /// Always.
    Required,
}

/// What may be kept of a reply. The v1 client sends no conditional request
/// and reads no caching header, so these rules bind a server's headers and
/// anything between the two, not the client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caching {
    /// The path names the content for good: it may be kept forever.
    Immutable,
    /// As [`Self::Immutable`], for the person who downloaded it only.
    ImmutablePrivate,
    /// May be kept and must be asked about again before use. A server may
    /// answer with an `ETag`: a strong one, which changes with any byte.
    Revalidate,
    /// Must not be kept.
    Never,
}

impl Caching {
    /// The `Cache-Control` header that says so.
    pub fn header(self) -> &'static str {
        match self {
            Self::Immutable => "public, max-age=31536000, immutable",
            Self::ImmutablePrivate => "private, max-age=31536000, immutable",
            Self::Revalidate => "no-cache",
            Self::Never => "no-store",
        }
    }
}

/// One page of a search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchQuery {
    /// The query as the person typed it, at most [`MAX_QUERY`] bytes.
    pub text: String,
    /// Rows wanted; a server returns at most
    /// [`crate::limits::MAX_SEARCH_ROWS`].
    pub limit: u64,
    /// Ranked rows to skip.
    pub offset: u64,
}

/// A request's route and what its path and query say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    /// `GET /v1/index`
    Index,
    /// `GET /v1/shards/{sha256}`
    Shard(ContentHash),
    /// `GET /v1/search?q=&limit=&offset=`
    Search(SearchQuery),
    /// `GET /v1/bundles/{lineage}/{revision}`
    Bundle(SourceRevision),
    /// `POST /v1/device/code`
    DeviceCode,
    /// `POST /v1/device/token`
    DeviceToken,
    /// `GET /v1/account`
    Account,
    /// `DELETE /v1/auth/token`
    Revoke,
    /// `GET /v1/account/ai`: [`crate::ai::AccountAi`] (1.4).
    AccountAi,
    /// `POST /v1/search/ai`: [`crate::ai::SearchAiRequest`], replies
    /// [`crate::ai::SearchAiReply`]; charged to the account's AI credit
    /// (1.4).
    SearchAi,
    /// `POST /v1/search/nl`: [`crate::ai::SearchNlRequest`], replies
    /// [`crate::ai::SearchNlReply`] (1.7).
    SearchNl,
    /// `POST /v1/publisher`: [`crate::publish::PublisherRequest`], replies
    /// [`crate::publish::Publisher`].
    Publisher,
    /// `GET /v1/publisher/keys`: [`crate::publish::PublisherKeys`] (1.3).
    PublisherKeys,
    /// `POST /v1/publisher/keys/{key}/revoke`: no body; the key signs no
    /// new upload (1.3).
    RevokeKey(Ed25519Key),
    /// `POST /v1/parts`: [`crate::publish::Submission`], replies 202 and
    /// its [`crate::publish::PartRow`].
    Submit,
    /// `GET /v1/account/parts?limit=&offset=`: [`crate::publish::PartList`].
    MyParts(Page),
    /// `GET /v1/account/shard`: the account's private versions as one
    /// [`crate::documents::Shard`], as `/v1/shards/{sha256}` gives a public
    /// one; an account without private versions gets an empty one, not
    /// 404. Never kept by any cache.
    AccountShard,
    /// `POST /v1/parts/{publisher}/{name}/visibility`:
    /// [`crate::publish::VisibilityRequest`].
    PartVisibility(EntryId),
    /// `POST /v1/projects/{publisher}/{project}/visibility`:
    /// [`crate::publish::VisibilityRequest`], replies 204 (1.5).
    ProjectVisibility(ProjectRef),
    /// `POST /v1/parts/{publisher}/{name}/withdraw` (the owner's).
    Withdraw(EntryId),
    /// `DELETE /v1/parts/{publisher}/{name}/{version}`: a private version.
    DeleteVersion(EntryRef),
    /// `GET /v1/admin/review?limit=&offset=`: [`crate::publish::PartList`].
    ReviewQueue(Page),
    /// `POST /v1/admin/parts/{publisher}/{name}/{version}/review`:
    /// [`crate::publish::ReviewRequest`].
    Review(EntryRef),
    /// `POST /v1/admin/parts/{publisher}/{name}/moderation`:
    /// [`crate::publish::ModerationRequest`].
    ModeratePart(EntryId),
    /// `POST /v1/admin/projects/{publisher}/{project}/moderation`:
    /// [`crate::publish::ModerationRequest`].
    ModerateProject(ProjectRef),
    /// `GET /v1/projects?limit=&offset=&sort=`:
    /// [`crate::project::PublicProjectsReply`] (1.7).
    PublicProjects(PublicProjectsQuery),
    /// `GET /v1/account/projects?limit=&offset=`:
    /// [`crate::project::ProjectList`].
    MyProjects(Page),
    /// `POST /v1/projects/{publisher}/{project}/collab`:
    /// [`crate::collab::CollabJoinRequest`], replies
    /// [`crate::collab::CollabJoinReply`] (1.7).
    CollabJoin(ProjectRef),
    /// `GET /v1/projects/{publisher}/{project}/collab/ws`: WebSocket
    /// cooperative editing stream carrying [`crate::collab::CollabOpEnvelope`]
    /// and [`crate::collab::CollabPresence`] (1.7).
    CollabWs(ProjectRef),
    /// `PUT /v1/projects/{publisher}/{project}/collab/assets/{sha256}`: store a
    /// content-addressed binary asset for a cooperative editing room (1.7).
    CollabAssetPut(ProjectRef, ContentHash),
    /// `GET /v1/projects/{publisher}/{project}/collab/assets/{sha256}`: fetch a
    /// content-addressed binary asset for a cooperative editing room (1.7).
    CollabAssetGet(ProjectRef, ContentHash),
    /// `GET /v1/projects/{publisher}/{project}/revisions?limit=&offset=`:
    /// [`crate::project::RevisionList`].
    Revisions(ProjectRef, Page),
    /// `POST /v1/projects/{publisher}/{project}/revisions`:
    /// [`crate::project::ProjectUpload`], replies its
    /// [`crate::project::OwnerRevision`].
    UploadRevision(ProjectRef),
    /// `GET /v1/projects/{publisher}/{project}/revisions/{sha256}`: the
    /// file's bytes, for its owner.
    ProjectFile(ProjectRef, ContentHash),
    /// `DELETE /v1/projects/{publisher}/{project}`: the project and every
    /// revision, for good.
    DeleteProject(ProjectRef),
    /// `GET /v1/share/{publisher}/{project}`: [`crate::project::SharePage`].
    Share(ProjectRef),
    /// `GET /v1/share/{publisher}/{project}/{file}`: one [`ShareFile`].
    ShareFile(ProjectRef, ShareFile),
    /// `POST /v1/reports`: a [`crate::legal::Notice`], replies a
    /// [`crate::legal::ReportReceipt`].
    Notice,
    /// `POST /v1/reports/data`: a [`crate::legal::DataReport`], replies a
    /// [`crate::legal::ReportReceipt`].
    DataReport,
    /// `GET /v1/account/export`: [`crate::legal::AccountExport`].
    Export,
    /// `GET /v1/entries/{publisher}/{name}/{version}/manifest`: the
    /// version's entry manifest, its canonical bytes as the registry last
    /// signed them (countersigned once it passed the gate). Anyone may ask
    /// for a public or link version; a private one answers its owner only,
    /// and 404 to anyone else, with `Cache-Control: private, no-store`. Its
    /// trust and previews may change after review, so it is revalidated.
    Manifest(EntryRef),

    // Phase B — Board Review Workspace (1.8).
    /// `GET /v1/projects/{publisher}/{project}/workspace`:
    /// [`crate::review::WorkspaceSummary`] (1.8).
    ProjectWorkspace(ProjectRef),
    /// `GET /v1/projects/{publisher}/{project}/notes[?status=open|resolved|all]`:
    /// [`crate::review::ProjectNotesReply`] (1.8).
    ProjectNotes(ProjectRef, Option<NoteStatusFilter>),
    /// `POST /v1/projects/{publisher}/{project}/notes`:
    /// [`crate::review::CreateNoteRequest`], replies
    /// [`crate::review::ProjectNoteReply`] (1.8).
    CreateProjectNote(ProjectRef),
    /// `POST /v1/projects/{publisher}/{project}/notes/{id}/replies`:
    /// [`crate::review::CreateNoteReplyRequest`], replies
    /// [`crate::review::NoteReplyEnvelope`] (1.8).
    CreateNoteReply(ProjectRef, u64),
    /// `POST /v1/projects/{publisher}/{project}/notes/{id}/status`:
    /// [`crate::review::UpdateNoteStatusRequest`], replies
    /// [`crate::review::NoteStatusReply`] (1.8).
    UpdateNoteStatus(ProjectRef, u64),
    /// `DELETE /v1/projects/{publisher}/{project}/notes/{id}`: 204 No Content (1.8).
    DeleteProjectNote(ProjectRef, u64),
    /// `GET /v1/projects/{publisher}/{project}/revisions/{sha256}/reviews`:
    /// [`crate::review::RevisionReviewsReply`] (1.8).
    RevisionReviews(ProjectRef, ContentHash),
    /// `POST /v1/projects/{publisher}/{project}/revisions/{sha256}/reviews`:
    /// [`crate::review::CreateReviewRequest`], replies
    /// [`crate::review::RevisionReviewReply`] (1.8).
    CreateRevisionReview(ProjectRef, ContentHash),
    /// `GET /v1/projects/{publisher}/{project}/docs`:
    /// [`crate::review::ResearchDocsReply`] (1.8).
    ProjectDocs(ProjectRef),
    /// `GET /v1/projects/{publisher}/{project}/docs/{slug}`:
    /// [`crate::review::ResearchDocReply`] (1.8).
    ProjectDoc(ProjectRef, DocSlug),
    /// `PUT /v1/projects/{publisher}/{project}/docs/{slug}`:
    /// [`crate::review::UpsertDocRequest`], replies
    /// [`crate::review::ResearchDocReply`] (1.8).
    UpsertProjectDoc(ProjectRef, DocSlug),
    /// `DELETE /v1/projects/{publisher}/{project}/docs/{slug}`: 204 No Content (1.8).
    DeleteProjectDoc(ProjectRef, DocSlug),
    /// `POST /v1/projects/{publisher}/{project}/docs/{slug}/assets`: raw body
    /// up to 16 MiB with `Content-Type` and `X-Filename`, replies
    /// [`crate::review::DocAssetReply`] (1.8).
    UploadProjectDocAsset(ProjectRef, DocSlug),
    /// `GET /v1/projects/{publisher}/{project}/docs/{slug}/assets/{id}`: raw
    /// bytes with `Content-Disposition: attachment` (1.8).
    DownloadProjectDocAsset(ProjectRef, DocSlug, u64),

    // Phase C — Organizations, Multi-PCB Programs & Rolled-Up BOM (1.8).
    /// `GET /v1/orgs`: [`crate::org::OrgsReply`] (1.8).
    Orgs,
    /// `POST /v1/orgs`: [`crate::org::CreateOrgRequest`], replies
    /// [`crate::org::OrgReply`] (1.8).
    CreateOrg,
    /// `GET /v1/orgs/{org}`: [`crate::org::OrgDetailReply`] (1.8).
    OrgDetail(OrgSlug),
    /// `POST /v1/orgs/{org}/members`: [`crate::org::InviteMemberRequest`],
    /// replies [`crate::org::MemberReply`] (1.8).
    InviteOrgMember(OrgSlug),
    /// `DELETE /v1/orgs/{org}/members/{id}`: 204 No Content (1.8).
    RemoveOrgMember(OrgSlug, u64),
    /// `POST /v1/orgs/{org}/programs`: [`crate::org::CreateProgramRequest`],
    /// replies [`crate::org::ProgramReply`] (1.8).
    CreateProgram(OrgSlug),
    /// `GET /v1/orgs/{org}/programs/{program}`: [`crate::org::ProgramDetail`] (1.8).
    ProgramDetail(OrgSlug, ProgramSlug),
    /// `POST /v1/orgs/{org}/programs/{program}/projects`:
    /// [`crate::org::AddProgramProjectRequest`], replies
    /// [`crate::org::ProgramBoardReply`] (1.8).
    AddProgramProject(OrgSlug, ProgramSlug),
    /// `DELETE /v1/orgs/{org}/programs/{program}/projects/{publisher}/{project}`:
    /// 204 No Content (1.8).
    RemoveProgramProject(OrgSlug, ProgramSlug, ProjectRef),
    /// `POST /v1/orgs/{org}/programs/{program}/members`:
    /// [`crate::org::InviteMemberRequest`], replies [`crate::org::MemberReply`] (1.8).
    InviteProgramMember(OrgSlug, ProgramSlug),
    /// `DELETE /v1/orgs/{org}/programs/{program}/members/{id}`: 204 No Content (1.8).
    RemoveProgramMember(OrgSlug, ProgramSlug, u64),
    /// `GET /v1/orgs/{org}/programs/{program}/bom[?format=csv]`:
    /// [`crate::org::RolledUpBom`] JSON or CSV attachment (1.8).
    ProgramBom(OrgSlug, ProgramSlug, BomFormat),
    /// `GET /v1/orgs/{org}/programs/{program}/docs/{slug}`:
    /// [`crate::review::ResearchDocReply`] (1.8).
    ProgramDoc(OrgSlug, ProgramSlug, DocSlug),
    /// `PUT /v1/orgs/{org}/programs/{program}/docs/{slug}`:
    /// [`crate::review::UpsertDocRequest`], replies
    /// [`crate::review::ResearchDocReply`] (1.8).
    UpsertProgramDoc(OrgSlug, ProgramSlug, DocSlug),
    /// `DELETE /v1/orgs/{org}/programs/{program}/docs/{slug}`: 204 No Content (1.8).
    DeleteProgramDoc(OrgSlug, ProgramSlug, DocSlug),

    // Account & Per-Project AI Privacy Mode Preferences (1.8).
    /// `GET /v1/account/ai/preferences`: [`crate::ai::AccountAiPreferences`] (1.8).
    AccountAiPreferences,
    /// `PUT /v1/account/ai/preferences`: [`crate::ai::AccountAiPreferences`] (1.8).
    UpdateAccountAiPreferences,
    /// `GET /v1/projects/{publisher}/{project}/ai/preferences`:
    /// [`crate::ai::ProjectAiPreferences`] (1.8).
    ProjectAiPreferences(ProjectRef),
    /// `PUT /v1/projects/{publisher}/{project}/ai/preferences`:
    /// [`crate::ai::UpdateProjectAiPreferences`], replies
    /// [`crate::ai::ProjectAiPreferences`] (1.8).
    UpdateProjectAiPreferences(ProjectRef),

    // Zero-Knowledge E2EE, ECO Milestones & Opt-In Telemetry (1.9).
    /// `GET /v1/account/e2ee/keys`: [`crate::e2ee::AccountE2eeKeys`] (1.9).
    AccountE2eeKeys,
    /// `PUT /v1/account/e2ee/keys`: [`crate::e2ee::AccountE2eeKeys`] (1.9).
    UpdateAccountE2eeKeys,
    /// `GET /v1/projects/{publisher}/{project}/e2ee/policy`:
    /// [`crate::e2ee::ProjectE2eePolicy`] (1.9).
    ProjectE2eePolicy(ProjectRef),
    /// `PUT /v1/projects/{publisher}/{project}/e2ee/policy`:
    /// [`crate::e2ee::ProjectE2eePolicy`] (1.9).
    UpdateProjectE2eePolicy(ProjectRef),
    /// `GET /v1/projects/{publisher}/{project}/e2ee/deks`:
    /// [`crate::e2ee::WrappedDekList`] (1.9).
    ProjectWrappedDeks(ProjectRef),
    /// `PUT /v1/projects/{publisher}/{project}/e2ee/deks`:
    /// [`crate::e2ee::WrappedDekList`] (1.9).
    PutProjectWrappedDeks(ProjectRef),
    /// `GET /v1/projects/{publisher}/{project}/milestones`:
    /// [`crate::project::MilestoneList`] (1.9).
    ProjectMilestones(ProjectRef),
    /// `POST /v1/projects/{publisher}/{project}/milestones`:
    /// [`crate::project::MilestoneTag`] (1.9).
    CreateProjectMilestone(ProjectRef),
    /// `POST /v1/telemetry/sparkroute-reproducer`:
    /// [`crate::sparkroute_repro::StuckRouteReproducer`], replies
    /// [`crate::sparkroute_repro::ReproducerReceipt`] (1.9).
    SparkrouteReproducers,
    /// `POST /v1/telemetry/turn-metrics`:
    /// [`crate::sparkroute_repro::TurnMetrics`] (1.9).
    TelemetryTurnMetrics,

    // Reference blocks, out-of-sync WASM generators & part issue reporting (1.10).
    /// `GET /v1/entries/{publisher}/{name}/{version}/generator`:
    /// [`crate::documents::GeneratorBundleReply`] (1.10).
    GeneratorBundle(EntryRef),
    /// `POST /v1/entries/{publisher}/{name}/issues`:
    /// [`crate::issues::CreatePartIssueRequest`], replies
    /// [`crate::issues::PartIssueSummary`] (1.10).
    CreateEntryIssue(EntryId),
    /// `GET /v1/entries/{publisher}/{name}/issues?limit=&offset=`:
    /// [`crate::issues::PartIssueList`] (1.10).
    EntryIssues(EntryId, Page),

    // Unified in-app feedback issue reporting (1.11).
    /// `POST /v1/feedback/issues`:
    /// [`crate::feedback::CreateFeedbackIssueRequest`], replies
    /// [`crate::feedback::FeedbackIssueReceipt`] (`Auth::WhenSignedIn`, 1.11).
    CreateFeedbackIssue,
}

/// Constant alias for [`Route::CreateFeedbackIssue`] (`POST /v1/feedback/issues`, 1.11).
pub const CREATE_FEEDBACK_ISSUE: Route = Route::CreateFeedbackIssue;

/// Why a request is no route of the contract.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// 404 [`crate::status::codes::NOT_FOUND`].
    NotFound,
    /// 400 [`crate::status::codes::CATALOG_QUERY`], and why.
    Query(String),
    /// 400 [`crate::status::codes::REQUEST_INVALID`]: a list's query, and
    /// why.
    Invalid(String),
}

impl Route {
    pub fn method(&self) -> Method {
        match self {
            Self::DeviceCode
            | Self::DeviceToken
            | Self::SearchAi
            | Self::SearchNl
            | Self::Publisher
            | Self::RevokeKey(_)
            | Self::Submit
            | Self::PartVisibility(_)
            | Self::ProjectVisibility(_)
            | Self::Withdraw(_)
            | Self::Review(_)
            | Self::ModeratePart(_)
            | Self::ModerateProject(_)
            | Self::CollabJoin(_)
            | Self::UploadRevision(_)
            | Self::Notice
            | Self::DataReport
            | Self::CreateProjectNote(_)
            | Self::CreateNoteReply(..)
            | Self::UpdateNoteStatus(..)
            | Self::CreateRevisionReview(..)
            | Self::UploadProjectDocAsset(..)
            | Self::CreateOrg
            | Self::InviteOrgMember(_)
            | Self::CreateProgram(_)
            | Self::AddProgramProject(..)
            | Self::InviteProgramMember(..)
            | Self::CreateProjectMilestone(_)
            | Self::SparkrouteReproducers
            | Self::TelemetryTurnMetrics
            | Self::CreateEntryIssue(_)
            | Self::CreateFeedbackIssue => Method::Post,
            Self::CollabAssetPut(..)
            | Self::UpsertProjectDoc(..)
            | Self::UpsertProgramDoc(..)
            | Self::UpdateAccountAiPreferences
            | Self::UpdateProjectAiPreferences(_)
            | Self::UpdateAccountE2eeKeys
            | Self::UpdateProjectE2eePolicy(_)
            | Self::PutProjectWrappedDeks(_) => Method::Put,
            Self::Revoke
            | Self::DeleteVersion(_)
            | Self::DeleteProject(_)
            | Self::DeleteProjectNote(..)
            | Self::DeleteProjectDoc(..)
            | Self::RemoveOrgMember(..)
            | Self::RemoveProgramProject(..)
            | Self::RemoveProgramMember(..)
            | Self::DeleteProgramDoc(..) => Method::Delete,
            Self::Index
            | Self::Shard(_)
            | Self::Search(_)
            | Self::Bundle(_)
            | Self::Account
            | Self::AccountAi
            | Self::PublisherKeys
            | Self::MyParts(_)
            | Self::AccountShard
            | Self::ReviewQueue(_)
            | Self::PublicProjects(_)
            | Self::MyProjects(_)
            | Self::CollabWs(_)
            | Self::CollabAssetGet(..)
            | Self::Revisions(..)
            | Self::ProjectFile(..)
            | Self::Share(_)
            | Self::ShareFile(..)
            | Self::Export
            | Self::Manifest(_)
            | Self::ProjectWorkspace(_)
            | Self::ProjectNotes(..)
            | Self::RevisionReviews(..)
            | Self::ProjectDocs(_)
            | Self::ProjectDoc(..)
            | Self::DownloadProjectDocAsset(..)
            | Self::Orgs
            | Self::OrgDetail(_)
            | Self::ProgramDetail(..)
            | Self::ProgramBom(..)
            | Self::ProgramDoc(..)
            | Self::AccountAiPreferences
            | Self::ProjectAiPreferences(_)
            | Self::AccountE2eeKeys
            | Self::ProjectE2eePolicy(_)
            | Self::ProjectWrappedDeks(_)
            | Self::ProjectMilestones(_)
            | Self::GeneratorBundle(_)
            | Self::EntryIssues(..) => Method::Get,
        }
    }

    /// The request's path, without its query.
    pub fn path(&self) -> String {
        let part = |id: &EntryId| format!("/v1/parts/{}/{}", id.publisher, id.name);
        let project = |p: &ProjectRef| format!("/v1/projects/{}/{}", p.publisher, p.project);
        let share = |p: &ProjectRef| format!("/v1/share/{}/{}", p.publisher, p.project);
        let admin = |e: &EntryRef| {
            format!(
                "/v1/admin/parts/{}/{}/{}",
                e.id.publisher, e.id.name, e.version
            )
        };
        match self {
            Self::Index => "/v1/index".into(),
            Self::Shard(hash) => format!("/v1/shards/{hash}"),
            Self::Search(_) => "/v1/search".into(),
            Self::Bundle(root) => format!("/v1/bundles/{}/{}", root.lineage, root.revision.0),
            Self::DeviceCode => "/v1/device/code".into(),
            Self::DeviceToken => "/v1/device/token".into(),
            Self::Account => "/v1/account".into(),
            Self::Revoke => "/v1/auth/token".into(),
            Self::AccountAi => "/v1/account/ai".into(),
            Self::SearchAi => "/v1/search/ai".into(),
            Self::SearchNl => "/v1/search/nl".into(),
            Self::Publisher => "/v1/publisher".into(),
            Self::PublisherKeys => "/v1/publisher/keys".into(),
            Self::RevokeKey(key) => format!("/v1/publisher/keys/{key}/revoke"),
            Self::Submit => "/v1/parts".into(),
            Self::MyParts(_) => "/v1/account/parts".into(),
            Self::AccountShard => "/v1/account/shard".into(),
            Self::PartVisibility(id) => format!("{}/visibility", part(id)),
            Self::Withdraw(id) => format!("{}/withdraw", part(id)),
            Self::DeleteVersion(e) => format!("{}/{}", part(&e.id), e.version),
            Self::ReviewQueue(_) => "/v1/admin/review".into(),
            Self::Review(e) => format!("{}/review", admin(e)),
            Self::ModeratePart(id) => {
                format!("/v1/admin/parts/{}/{}/moderation", id.publisher, id.name)
            }
            Self::ModerateProject(p) => format!(
                "/v1/admin/projects/{}/{}/moderation",
                p.publisher, p.project
            ),
            Self::PublicProjects(_) => "/v1/projects".into(),
            Self::MyProjects(_) => "/v1/account/projects".into(),
            Self::CollabJoin(p) => format!("{}/collab", project(p)),
            Self::CollabWs(p) => format!("{}/collab/ws", project(p)),
            Self::CollabAssetPut(p, hash) | Self::CollabAssetGet(p, hash) => {
                format!("{}/collab/assets/{hash}", project(p))
            }
            Self::Revisions(p, _) | Self::UploadRevision(p) => {
                format!("{}/revisions", project(p))
            }
            Self::ProjectFile(p, hash) => format!("{}/revisions/{hash}", project(p)),
            Self::DeleteProject(p) => project(p),
            Self::ProjectVisibility(p) => format!("{}/visibility", project(p)),
            Self::Share(p) => share(p),
            Self::ShareFile(p, file) => format!("{}/{}", share(p), file.file_name()),
            Self::Notice => "/v1/reports".into(),
            Self::DataReport => "/v1/reports/data".into(),
            Self::Export => "/v1/account/export".into(),
            Self::Manifest(e) => format!(
                "/v1/entries/{}/{}/{}/manifest",
                e.id.publisher, e.id.name, e.version
            ),
            Self::ProjectWorkspace(p) => format!("{}/workspace", project(p)),
            Self::ProjectNotes(p, _) | Self::CreateProjectNote(p) => {
                format!("{}/notes", project(p))
            }
            Self::CreateNoteReply(p, id) => format!("{}/notes/{id}/replies", project(p)),
            Self::UpdateNoteStatus(p, id) => format!("{}/notes/{id}/status", project(p)),
            Self::DeleteProjectNote(p, id) => format!("{}/notes/{id}", project(p)),
            Self::RevisionReviews(p, hash) | Self::CreateRevisionReview(p, hash) => {
                format!("{}/revisions/{hash}/reviews", project(p))
            }
            Self::ProjectDocs(p) => format!("{}/docs", project(p)),
            Self::ProjectDoc(p, slug)
            | Self::UpsertProjectDoc(p, slug)
            | Self::DeleteProjectDoc(p, slug) => format!("{}/docs/{slug}", project(p)),
            Self::UploadProjectDocAsset(p, slug) => format!("{}/docs/{slug}/assets", project(p)),
            Self::DownloadProjectDocAsset(p, slug, id) => {
                format!("{}/docs/{slug}/assets/{id}", project(p))
            }
            Self::Orgs | Self::CreateOrg => "/v1/orgs".into(),
            Self::OrgDetail(org) => format!("/v1/orgs/{org}"),
            Self::InviteOrgMember(org) => format!("/v1/orgs/{org}/members"),
            Self::RemoveOrgMember(org, id) => format!("/v1/orgs/{org}/members/{id}"),
            Self::CreateProgram(org) => format!("/v1/orgs/{org}/programs"),
            Self::ProgramDetail(org, prog) => format!("/v1/orgs/{org}/programs/{prog}"),
            Self::AddProgramProject(org, prog) => {
                format!("/v1/orgs/{org}/programs/{prog}/projects")
            }
            Self::RemoveProgramProject(org, prog, p) => {
                format!(
                    "/v1/orgs/{org}/programs/{prog}/projects/{}/{}",
                    p.publisher, p.project
                )
            }
            Self::InviteProgramMember(org, prog) => {
                format!("/v1/orgs/{org}/programs/{prog}/members")
            }
            Self::RemoveProgramMember(org, prog, id) => {
                format!("/v1/orgs/{org}/programs/{prog}/members/{id}")
            }
            Self::ProgramBom(org, prog, _) => format!("/v1/orgs/{org}/programs/{prog}/bom"),
            Self::ProgramDoc(org, prog, slug)
            | Self::UpsertProgramDoc(org, prog, slug)
            | Self::DeleteProgramDoc(org, prog, slug) => {
                format!("/v1/orgs/{org}/programs/{prog}/docs/{slug}")
            }
            Self::AccountAiPreferences | Self::UpdateAccountAiPreferences => {
                "/v1/account/ai/preferences".into()
            }
            Self::ProjectAiPreferences(p) | Self::UpdateProjectAiPreferences(p) => {
                format!("{}/ai/preferences", project(p))
            }
            Self::AccountE2eeKeys | Self::UpdateAccountE2eeKeys => "/v1/account/e2ee/keys".into(),
            Self::ProjectE2eePolicy(p) | Self::UpdateProjectE2eePolicy(p) => {
                format!("{}/e2ee/policy", project(p))
            }
            Self::ProjectWrappedDeks(p) | Self::PutProjectWrappedDeks(p) => {
                format!("{}/e2ee/deks", project(p))
            }
            Self::ProjectMilestones(p) | Self::CreateProjectMilestone(p) => {
                format!("{}/milestones", project(p))
            }
            Self::SparkrouteReproducers => "/v1/telemetry/sparkroute-reproducer".into(),
            Self::TelemetryTurnMetrics => "/v1/telemetry/turn-metrics".into(),
            Self::GeneratorBundle(e) => format!(
                "/v1/entries/{}/{}/{}/generator",
                e.id.publisher, e.id.name, e.version
            ),
            Self::CreateEntryIssue(id) | Self::EntryIssues(id, _) => {
                format!("/v1/entries/{}/{}/issues", id.publisher, id.name)
            }
            Self::CreateFeedbackIssue => "/v1/feedback/issues".into(),
        }
    }

    /// The request's path and query.
    pub fn target(&self) -> String {
        let page = |path: String, page: &Page| {
            format!("{path}?limit={}&offset={}", page.limit, page.offset)
        };
        match self {
            Self::Search(query) => format!(
                "/v1/search?q={}&limit={}&offset={}",
                percent_encode(&query.text),
                query.limit,
                query.offset
            ),
            Self::PublicProjects(q) => format!(
                "/v1/projects?limit={}&offset={}&sort={}",
                q.page.limit,
                q.page.offset,
                q.sort.as_str()
            ),
            Self::MyParts(p)
            | Self::ReviewQueue(p)
            | Self::MyProjects(p)
            | Self::Revisions(_, p)
            | Self::EntryIssues(_, p) => page(self.path(), p),
            Self::ProjectNotes(_, Some(status)) => {
                format!("{}?status={}", self.path(), status.as_str())
            }
            Self::ProgramBom(_, _, BomFormat::Csv) => format!("{}?format=csv", self.path()),
            _ => self.path(),
        }
    }

    pub fn auth(&self) -> Auth {
        match self {
            Self::Bundle(_)
            | Self::Manifest(_)
            | Self::GeneratorBundle(_)
            | Self::EntryIssues(..)
            | Self::CreateFeedbackIssue => Auth::WhenSignedIn,
            Self::Index
            | Self::Shard(_)
            | Self::Search(_)
            | Self::PublicProjects(_)
            | Self::DeviceCode
            | Self::DeviceToken
            | Self::Share(_)
            | Self::ShareFile(..)
            | Self::Notice => Auth::Public,
            Self::Account
            | Self::Revoke
            | Self::AccountAi
            | Self::SearchAi
            | Self::SearchNl
            | Self::Publisher
            | Self::PublisherKeys
            | Self::RevokeKey(_)
            | Self::Submit
            | Self::MyParts(_)
            | Self::AccountShard
            | Self::PartVisibility(_)
            | Self::ProjectVisibility(_)
            | Self::Withdraw(_)
            | Self::DeleteVersion(_)
            | Self::ReviewQueue(_)
            | Self::Review(_)
            | Self::ModeratePart(_)
            | Self::ModerateProject(_)
            | Self::MyProjects(_)
            | Self::CollabJoin(_)
            | Self::CollabWs(_)
            | Self::CollabAssetPut(..)
            | Self::CollabAssetGet(..)
            | Self::Revisions(..)
            | Self::UploadRevision(_)
            | Self::ProjectFile(..)
            | Self::DeleteProject(_)
            | Self::DataReport
            | Self::Export
            | Self::ProjectWorkspace(_)
            | Self::ProjectNotes(..)
            | Self::CreateProjectNote(_)
            | Self::CreateNoteReply(..)
            | Self::UpdateNoteStatus(..)
            | Self::DeleteProjectNote(..)
            | Self::RevisionReviews(..)
            | Self::CreateRevisionReview(..)
            | Self::ProjectDocs(_)
            | Self::ProjectDoc(..)
            | Self::UpsertProjectDoc(..)
            | Self::DeleteProjectDoc(..)
            | Self::UploadProjectDocAsset(..)
            | Self::DownloadProjectDocAsset(..)
            | Self::Orgs
            | Self::CreateOrg
            | Self::OrgDetail(_)
            | Self::InviteOrgMember(_)
            | Self::RemoveOrgMember(..)
            | Self::CreateProgram(_)
            | Self::ProgramDetail(..)
            | Self::AddProgramProject(..)
            | Self::RemoveProgramProject(..)
            | Self::InviteProgramMember(..)
            | Self::RemoveProgramMember(..)
            | Self::ProgramBom(..)
            | Self::ProgramDoc(..)
            | Self::UpsertProgramDoc(..)
            | Self::DeleteProgramDoc(..)
            | Self::AccountAiPreferences
            | Self::UpdateAccountAiPreferences
            | Self::ProjectAiPreferences(_)
            | Self::UpdateProjectAiPreferences(_)
            | Self::AccountE2eeKeys
            | Self::UpdateAccountE2eeKeys
            | Self::ProjectE2eePolicy(_)
            | Self::UpdateProjectE2eePolicy(_)
            | Self::ProjectWrappedDeks(_)
            | Self::PutProjectWrappedDeks(_)
            | Self::ProjectMilestones(_)
            | Self::CreateProjectMilestone(_)
            | Self::SparkrouteReproducers
            | Self::TelemetryTurnMetrics
            | Self::CreateEntryIssue(_) => Auth::Required,
        }
    }

    /// Whether it needs the reviewer or admin role (403
    /// [`crate::status::codes::AUTH_ROLE`] without it). Moderation is the
    /// admin's; the review queue is a reviewer's too.
    pub fn role(&self) -> Option<Role> {
        match self {
            Self::ReviewQueue(_) | Self::Review(_) => Some(Role::Reviewer),
            Self::ModeratePart(_) | Self::ModerateProject(_) => Some(Role::Admin),
            _ => None,
        }
    }

    /// Bytes of its reply, whatever the status.
    pub fn max_reply(&self) -> u64 {
        match self {
            Self::Index => MAX_INDEX_BYTES,
            Self::Shard(_) | Self::AccountShard => MAX_SHARD_BYTES,
            Self::Search(_) | Self::SearchNl => MAX_SEARCH_BYTES,
            Self::Bundle(_) | Self::GeneratorBundle(_) => MAX_BUNDLE_BYTES,
            Self::MyParts(_)
            | Self::ReviewQueue(_)
            | Self::PublicProjects(_)
            | Self::MyProjects(_)
            | Self::Revisions(..)
            | Self::ProjectNotes(..)
            | Self::RevisionReviews(..)
            | Self::ProjectDocs(_)
            | Self::ProjectDoc(..)
            | Self::UpsertProjectDoc(..)
            | Self::Orgs
            | Self::OrgDetail(_)
            | Self::ProgramDetail(..)
            | Self::ProgramDoc(..)
            | Self::UpsertProgramDoc(..)
            | Self::ProjectWrappedDeks(_)
            | Self::PutProjectWrappedDeks(_)
            | Self::ProjectMilestones(_)
            | Self::EntryIssues(..) => MAX_LIST_BYTES,
            Self::ProjectFile(..) => MAX_PROJECT_BYTES as u64,
            Self::CollabAssetGet(..) => MAX_COLLAB_ASSET_BYTES,
            Self::DownloadProjectDocAsset(..) => MAX_DOC_ASSET_BYTES,
            Self::ProgramBom(..) => MAX_BOM_BYTES,
            Self::Share(_) => MAX_SHARE_BYTES,
            Self::ShareFile(_, file) => file.max_bytes() as u64,
            Self::Export => MAX_EXPORT_BYTES,
            Self::Manifest(_) => MAX_MANIFEST_BYTES,
            Self::CreateFeedbackIssue => MAX_FEEDBACK_REPLY_BYTES,
            Self::DeviceCode
            | Self::DeviceToken
            | Self::Account
            | Self::Revoke
            | Self::AccountAi
            | Self::SearchAi
            | Self::Publisher
            | Self::PublisherKeys
            | Self::RevokeKey(_)
            | Self::Submit
            | Self::PartVisibility(_)
            | Self::ProjectVisibility(_)
            | Self::Withdraw(_)
            | Self::DeleteVersion(_)
            | Self::Review(_)
            | Self::ModeratePart(_)
            | Self::ModerateProject(_)
            | Self::CollabJoin(_)
            | Self::CollabWs(_)
            | Self::CollabAssetPut(..)
            | Self::UploadRevision(_)
            | Self::DeleteProject(_)
            | Self::Notice
            | Self::DataReport
            | Self::ProjectWorkspace(_)
            | Self::CreateProjectNote(_)
            | Self::CreateNoteReply(..)
            | Self::UpdateNoteStatus(..)
            | Self::DeleteProjectNote(..)
            | Self::CreateRevisionReview(..)
            | Self::DeleteProjectDoc(..)
            | Self::UploadProjectDocAsset(..)
            | Self::CreateOrg
            | Self::InviteOrgMember(_)
            | Self::RemoveOrgMember(..)
            | Self::CreateProgram(_)
            | Self::AddProgramProject(..)
            | Self::RemoveProgramProject(..)
            | Self::InviteProgramMember(..)
            | Self::RemoveProgramMember(..)
            | Self::DeleteProgramDoc(..)
            | Self::AccountAiPreferences
            | Self::UpdateAccountAiPreferences
            | Self::ProjectAiPreferences(_)
            | Self::UpdateProjectAiPreferences(_)
            | Self::AccountE2eeKeys
            | Self::UpdateAccountE2eeKeys
            | Self::ProjectE2eePolicy(_)
            | Self::UpdateProjectE2eePolicy(_)
            | Self::CreateProjectMilestone(_)
            | Self::SparkrouteReproducers
            | Self::TelemetryTurnMetrics
            | Self::CreateEntryIssue(_) => MAX_ACCOUNT_BYTES,
        }
    }

    /// Bytes of its request body.
    pub fn max_request(&self) -> u64 {
        match self {
            Self::Submit => MAX_SUBMISSION_BYTES,
            Self::UploadRevision(_) => MAX_PROJECT_UPLOAD_BYTES,
            Self::CollabAssetPut(..) => MAX_COLLAB_ASSET_BYTES,
            Self::UpsertProjectDoc(..) | Self::UpsertProgramDoc(..) => MAX_RESEARCH_DOC_BYTES,
            Self::UploadProjectDocAsset(..) => MAX_DOC_ASSET_BYTES,
            Self::PutProjectWrappedDeks(_) => MAX_LIST_BYTES,
            Self::SparkrouteReproducers => MAX_REPRO_BYTES,
            Self::CreateFeedbackIssue => MAX_FEEDBACK_REQUEST_BYTES,
            Self::Notice | Self::DataReport | Self::CreateEntryIssue(_) => MAX_REPORT_BYTES,
            _ => match self.method() {
                Method::Post | Method::Put => MAX_ACCOUNT_BYTES,
                Method::Get | Method::Delete => 0,
            },
        }
    }

    pub fn caching(&self) -> Caching {
        match self {
            Self::Index
            | Self::Search(_)
            | Self::PublicProjects(_)
            | Self::Share(_)
            | Self::ShareFile(..)
            | Self::Manifest(_)
            | Self::EntryIssues(..) => Caching::Revalidate,
            Self::Shard(_) | Self::GeneratorBundle(_) => Caching::Immutable,
            Self::Bundle(_) | Self::ProjectFile(..) | Self::CollabAssetGet(..) => {
                Caching::ImmutablePrivate
            }
            _ => Caching::Never,
        }
    }

    /// The `content-type` of its successful reply. Every refusal is
    /// [`MEDIA_TYPE`].
    pub fn reply_media_type(&self) -> &'static str {
        match self {
            Self::ProjectFile(..)
            | Self::CollabAssetGet(..)
            | Self::DownloadProjectDocAsset(..) => ShareFile::Project.media_type(),
            Self::ShareFile(_, file) => file.media_type(),
            Self::ProgramBom(_, _, BomFormat::Csv) => CSV_MEDIA_TYPE,
            _ => MEDIA_TYPE,
        }
    }

    /// Read a request line's method and target (a server's side). Unknown
    /// query parameters are ignored; of a repeated one the last counts.
    pub fn parse(method: &str, target: &str) -> std::result::Result<Self, Refused> {
        if target.len() > MAX_TARGET_BYTES {
            return Err(Refused::NotFound);
        }
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let route = match path.strip_prefix("/v1/").unwrap_or_default() {
            "index" => Self::Index,
            "search" => Self::Search(search_query(query)?),
            "device/code" => Self::DeviceCode,
            "device/token" => Self::DeviceToken,
            "account" => Self::Account,
            "auth/token" => Self::Revoke,
            "account/ai" => Self::AccountAi,
            "account/ai/preferences" => {
                if method == Method::Put.as_str() {
                    Self::UpdateAccountAiPreferences
                } else {
                    Self::AccountAiPreferences
                }
            }
            "account/e2ee/keys" => {
                if method == Method::Put.as_str() {
                    Self::UpdateAccountE2eeKeys
                } else {
                    Self::AccountE2eeKeys
                }
            }
            "telemetry/sparkroute-reproducer" => Self::SparkrouteReproducers,
            "telemetry/turn-metrics" => Self::TelemetryTurnMetrics,
            "orgs" => {
                if method == Method::Post.as_str() {
                    Self::CreateOrg
                } else {
                    Self::Orgs
                }
            }
            "search/ai" => Self::SearchAi,
            "search/nl" => Self::SearchNl,
            "projects" => Self::PublicProjects(public_projects_query(query)?),
            "publisher" => Self::Publisher,
            "publisher/keys" => Self::PublisherKeys,
            "parts" => Self::Submit,
            "account/parts" => Self::MyParts(page(query)?),
            "account/shard" => Self::AccountShard,
            "admin/review" => Self::ReviewQueue(page(query)?),
            "account/projects" => Self::MyProjects(page(query)?),
            "reports" => Self::Notice,
            "reports/data" => Self::DataReport,
            "feedback/issues" => Self::CreateFeedbackIssue,
            "account/export" => Self::Export,
            other => item(method, other, query)?.ok_or(Refused::NotFound)?,
        };
        // One spelling per path: `/r01` and `/R1` are not `/1`.
        if route.path() == path && route.method().as_str() == method {
            Ok(route)
        } else {
            Err(Refused::NotFound)
        }
    }
}

/// A route whose path names something, after the prefix.
fn item(method: &str, path: &str, query: &str) -> std::result::Result<Option<Route>, Refused> {
    let segments: Vec<&str> = path.split('/').collect();
    let entry = |publisher: &str, name: &str| {
        Some(EntryId {
            publisher: PublisherSlug::parse(publisher)?,
            name: EntryName::parse(name)?,
        })
    };
    let project = |publisher: &str, name: &str| {
        Some(ProjectRef {
            publisher: PublisherSlug::parse(publisher)?,
            project: EntryName::parse(name)?,
        })
    };
    let version = |id: Option<EntryId>, version: &str| {
        Some(EntryRef {
            id: id?,
            version: EntryVersion::parse(version)?,
        })
    };
    Ok(match segments.as_slice() {
        ["shards", hash] => ContentHash::parse(hash).map(Route::Shard),
        ["publisher", "keys", key, "revoke"] => Ed25519Key::parse(key).map(Route::RevokeKey),
        ["entries", p, n, v, "manifest"] => version(entry(p, n), v).map(Route::Manifest),
        ["entries", p, n, v, "generator"] => version(entry(p, n), v).map(Route::GeneratorBundle),
        ["entries", p, n, "issues"] => match entry(p, n) {
            Some(id) if method == Method::Post.as_str() => Some(Route::CreateEntryIssue(id)),
            Some(id) => Some(Route::EntryIssues(id, page(query)?)),
            None => None,
        },
        ["bundles", lineage, revision] => (|| {
            Some(Route::Bundle(SourceRevision {
                lineage: SourceLineageId::parse(lineage)?,
                revision: Revision(revision.parse().ok()?),
            }))
        })(),
        ["parts", p, n, "visibility"] => entry(p, n).map(Route::PartVisibility),
        ["parts", p, n, "withdraw"] => entry(p, n).map(Route::Withdraw),
        ["parts", p, n, v] => version(entry(p, n), v).map(Route::DeleteVersion),
        ["admin", "parts", p, n, "moderation"] => entry(p, n).map(Route::ModeratePart),
        ["admin", "parts", p, n, v, "review"] => version(entry(p, n), v).map(Route::Review),
        ["admin", "projects", p, n, "moderation"] => project(p, n).map(Route::ModerateProject),
        ["projects", p, n] => project(p, n).map(Route::DeleteProject),
        ["projects", p, n, "visibility"] => project(p, n).map(Route::ProjectVisibility),
        ["projects", p, n, "collab"] => project(p, n).map(Route::CollabJoin),
        ["projects", p, n, "collab", "ws"] => project(p, n).map(Route::CollabWs),
        ["projects", p, n, "collab", "assets", hash] => {
            project(p, n).zip(ContentHash::parse(hash)).map(|(r, h)| {
                if method == Method::Put.as_str() {
                    Route::CollabAssetPut(r, h)
                } else {
                    Route::CollabAssetGet(r, h)
                }
            })
        }
        ["projects", p, n, "revisions"] => match project(p, n) {
            Some(r) if method == Method::Post.as_str() => Some(Route::UploadRevision(r)),
            Some(r) => Some(Route::Revisions(r, page(query)?)),
            None => None,
        },
        ["projects", p, n, "revisions", hash] => project(p, n)
            .zip(ContentHash::parse(hash))
            .map(|(r, h)| Route::ProjectFile(r, h)),
        ["projects", p, n, "revisions", hash, "reviews"] => {
            project(p, n).zip(ContentHash::parse(hash)).map(|(r, h)| {
                if method == Method::Post.as_str() {
                    Route::CreateRevisionReview(r, h)
                } else {
                    Route::RevisionReviews(r, h)
                }
            })
        }
        ["projects", p, n, "workspace"] => project(p, n).map(Route::ProjectWorkspace),
        ["projects", p, n, "notes"] => match project(p, n) {
            Some(r) if method == Method::Post.as_str() => Some(Route::CreateProjectNote(r)),
            Some(r) => Some(Route::ProjectNotes(r, note_status_query(query)?)),
            None => None,
        },
        ["projects", p, n, "notes", id] => project(p, n)
            .zip(id.parse::<u64>().ok())
            .map(|(r, id)| Route::DeleteProjectNote(r, id)),
        ["projects", p, n, "notes", id, "replies"] => project(p, n)
            .zip(id.parse::<u64>().ok())
            .map(|(r, id)| Route::CreateNoteReply(r, id)),
        ["projects", p, n, "notes", id, "status"] => project(p, n)
            .zip(id.parse::<u64>().ok())
            .map(|(r, id)| Route::UpdateNoteStatus(r, id)),
        ["projects", p, n, "docs"] => project(p, n).map(Route::ProjectDocs),
        ["projects", p, n, "docs", slug] => {
            project(p, n).zip(DocSlug::parse(slug)).map(|(r, s)| {
                if method == Method::Put.as_str() {
                    Route::UpsertProjectDoc(r, s)
                } else if method == Method::Delete.as_str() {
                    Route::DeleteProjectDoc(r, s)
                } else {
                    Route::ProjectDoc(r, s)
                }
            })
        }
        ["projects", p, n, "docs", slug, "assets"] => project(p, n)
            .zip(DocSlug::parse(slug))
            .map(|(r, s)| Route::UploadProjectDocAsset(r, s)),
        ["projects", p, n, "docs", slug, "assets", id] => project(p, n)
            .zip(DocSlug::parse(slug))
            .zip(id.parse::<u64>().ok())
            .map(|((r, s), id)| Route::DownloadProjectDocAsset(r, s, id)),
        ["projects", p, n, "ai", "preferences"] => project(p, n).map(|r| {
            if method == Method::Put.as_str() {
                Route::UpdateProjectAiPreferences(r)
            } else {
                Route::ProjectAiPreferences(r)
            }
        }),
        ["projects", p, n, "e2ee", "policy"] => project(p, n).map(|r| {
            if method == Method::Put.as_str() {
                Route::UpdateProjectE2eePolicy(r)
            } else {
                Route::ProjectE2eePolicy(r)
            }
        }),
        ["projects", p, n, "e2ee", "deks"] => project(p, n).map(|r| {
            if method == Method::Put.as_str() {
                Route::PutProjectWrappedDeks(r)
            } else {
                Route::ProjectWrappedDeks(r)
            }
        }),
        ["projects", p, n, "milestones"] => project(p, n).map(|r| {
            if method == Method::Post.as_str() {
                Route::CreateProjectMilestone(r)
            } else {
                Route::ProjectMilestones(r)
            }
        }),
        ["orgs", org] => OrgSlug::parse(org).map(Route::OrgDetail),
        ["orgs", org, "members"] => OrgSlug::parse(org).map(Route::InviteOrgMember),
        ["orgs", org, "members", id] => OrgSlug::parse(org)
            .zip(id.parse::<u64>().ok())
            .map(|(o, id)| Route::RemoveOrgMember(o, id)),
        ["orgs", org, "programs"] => OrgSlug::parse(org).map(Route::CreateProgram),
        ["orgs", org, "programs", prog] => OrgSlug::parse(org)
            .zip(ProgramSlug::parse(prog))
            .map(|(o, pr)| Route::ProgramDetail(o, pr)),
        ["orgs", org, "programs", prog, "projects"] => OrgSlug::parse(org)
            .zip(ProgramSlug::parse(prog))
            .map(|(o, pr)| Route::AddProgramProject(o, pr)),
        ["orgs", org, "programs", prog, "projects", p, n] => OrgSlug::parse(org)
            .zip(ProgramSlug::parse(prog))
            .zip(project(p, n))
            .map(|((o, pr), r)| Route::RemoveProgramProject(o, pr, r)),
        ["orgs", org, "programs", prog, "members"] => OrgSlug::parse(org)
            .zip(ProgramSlug::parse(prog))
            .map(|(o, pr)| Route::InviteProgramMember(o, pr)),
        ["orgs", org, "programs", prog, "members", id] => OrgSlug::parse(org)
            .zip(ProgramSlug::parse(prog))
            .zip(id.parse::<u64>().ok())
            .map(|((o, pr), id)| Route::RemoveProgramMember(o, pr, id)),
        ["orgs", org, "programs", prog, "bom"] => {
            match OrgSlug::parse(org).zip(ProgramSlug::parse(prog)) {
                Some((o, pr)) => Some(Route::ProgramBom(o, pr, bom_format_query(query)?)),
                None => None,
            }
        }
        ["orgs", org, "programs", prog, "docs", slug] => OrgSlug::parse(org)
            .zip(ProgramSlug::parse(prog))
            .zip(DocSlug::parse(slug))
            .map(|((o, pr), s)| {
                if method == Method::Put.as_str() {
                    Route::UpsertProgramDoc(o, pr, s)
                } else if method == Method::Delete.as_str() {
                    Route::DeleteProgramDoc(o, pr, s)
                } else {
                    Route::ProgramDoc(o, pr, s)
                }
            }),
        ["share", p, n] => project(p, n).map(Route::Share),
        ["share", p, n, file] => project(p, n)
            .zip(ShareFile::parse(file))
            .map(|(r, f)| Route::ShareFile(r, f)),
        _ => None,
    })
}

/// A list's page: `limit` (at most what the server holds to) and `offset`.
fn page(query: &str) -> std::result::Result<Page, Refused> {
    let mut out = Page::default();
    for (name, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        let number = || {
            value
                .parse::<u64>()
                .map_err(|_| Refused::Invalid(format!("{name} is not a number")))
        };
        match name {
            "limit" => out.limit = number()?,
            "offset" => out.offset = number()?,
            _ => {}
        }
    }
    Ok(out)
}

/// Optional `?status=open|resolved|all` filter on project notes.
fn note_status_query(query: &str) -> std::result::Result<Option<NoteStatusFilter>, Refused> {
    let mut out = None;
    for (name, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        if name == "status" {
            let parsed = NoteStatusFilter::parse(value)
                .ok_or_else(|| Refused::Invalid("status must be open, resolved, or all".into()))?;
            out = Some(parsed);
        }
    }
    Ok(out)
}

/// Optional `?format=json|csv` selector on rolled-up program BOM.
fn bom_format_query(query: &str) -> std::result::Result<BomFormat, Refused> {
    let mut out = BomFormat::Json;
    for (name, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        if name == "format" {
            out = BomFormat::parse(value)
                .ok_or_else(|| Refused::Invalid("format must be json or csv".into()))?;
        }
    }
    Ok(out)
}

/// Public showcase query: pagination (`limit`, `offset`) and optional `sort`.
fn public_projects_query(query: &str) -> std::result::Result<PublicProjectsQuery, Refused> {
    let page = page(query)?;
    let mut sort = ProjectSort::default();
    for (name, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        if name == "sort" {
            sort = ProjectSort::parse(value)
                .ok_or_else(|| Refused::Invalid("sort must be updated or remixes".into()))?;
        }
    }
    Ok(PublicProjectsQuery { page, sort })
}

fn search_query(query: &str) -> std::result::Result<SearchQuery, Refused> {
    let mut out = SearchQuery {
        text: String::new(),
        limit: DEFAULT_SEARCH_ROWS as u64,
        offset: 0,
    };
    let number = |name: &str, value: &str| {
        value
            .parse::<u64>()
            .map_err(|_| Refused::Query(format!("{name} is not a number")))
    };
    for (name, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        match name {
            "q" => {
                out.text = percent_decode(value)
                    .ok_or_else(|| Refused::Query("q is not UTF-8 text".into()))?;
            }
            "limit" => out.limit = number(name, value)?,
            "offset" => out.offset = number(name, value)?,
            _ => {}
        }
    }
    if out.text.len() > MAX_QUERY {
        return Err(Refused::Query(format!(
            "a search has at most {MAX_QUERY} bytes"
        )));
    }
    Ok(out)
}

/// Percent-encoding of a query parameter (RFC 3986 unreserved kept).
pub fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3);
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The text of a query parameter: `%XX` and `+` decoded; `None` when a `%`
/// is not followed by two hex digits or the bytes are not UTF-8.
pub fn percent_decode(text: &str) -> Option<String> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'%' => {
                let mut digit = || char::from(bytes.next()?).to_digit(16);
                let value = digit()? * 16 + digit()?;
                u8::try_from(value).ok()?
            }
            b'+' => b' ',
            other => other,
        });
    }
    String::from_utf8(out).ok()
}
