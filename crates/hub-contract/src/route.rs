//! Every route: its method, path and query, whether it takes a sign-in, its
//! limits and what may be kept of its reply.
use crate::account::Role;
use crate::assembly::AssemblyRev;
use crate::e2ee::E2eeBlobAsset;
use crate::fab_order::FAB_PROVIDERS_MANIFEST_PATH;
use crate::ids::{BoardSlug, ContentHash, Revision, SourceLineageId, SourceRevision};
use crate::limits::{
    DEFAULT_SEARCH_ROWS, MAX_ACCOUNT_BYTES, MAX_ASSEMBLY_BLOB_BYTES, MAX_ASSEMBLY_REQUEST_BYTES,
    MAX_BOM_BYTES, MAX_BUNDLE_BYTES, MAX_COLLAB_ASSET_BYTES, MAX_DOC_ASSET_BYTES, MAX_EXPORT_BYTES,
    MAX_FAB_PROVIDERS_BYTES, MAX_FEEDBACK_REPLY_BYTES, MAX_FEEDBACK_REQUEST_BYTES, MAX_INDEX_BYTES,
    MAX_LIST_BYTES, MAX_MANIFEST_BYTES, MAX_MEDIA_TYPE, MAX_ORG_FILE_BYTES,
    MAX_ORG_FILE_MESSAGE_BYTES, MAX_PROJECT_BYTES, MAX_PROJECT_UPLOAD_BYTES, MAX_QUERY,
    MAX_REPORT_BYTES, MAX_REPRO_BYTES, MAX_RESEARCH_DOC_BYTES, MAX_SEARCH_BYTES, MAX_SHARD_BYTES,
    MAX_SHARE_BYTES, MAX_SUBMISSION_BYTES, MAX_TARGET_BYTES,
};
use crate::org::OrgSlug;
use crate::org_files::{
    OrgFileDeleteQuery, OrgFileDownloadQuery, OrgFilePath, OrgFileUploadQuery,
};
use crate::project::{
    BoardDiffQuery, BomFormat, ProjectBomQuery, ProjectRef, ProjectSort, PublicProjectsQuery,
    ShareFile,
};
use crate::publish::{EntryId, EntryName, EntryRef, EntryVersion, Page, PublisherSlug};
use crate::review::{DocSlug, NoteStatusFilter, ProjectReviewsQuery};
use crate::sign::Ed25519Key;
use crate::snapshot::SnapshotId;

/// The media type of every request and reply body but the files a
/// [`Route::reply_media_type`] names.
pub const MEDIA_TYPE: &str = "application/json";
/// The media type of a rolled-up project BOM CSV reply.
pub const CSV_MEDIA_TYPE: &str = "text/csv; charset=utf-8";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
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
    /// Public and safe to cache briefly (`max-age=300`, e.g. fab provider manifest).
    ShortPublic,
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
            Self::ShortPublic => "public, max-age=300",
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

    // Holistic Projects (container, 1.12).
    /// `GET /v1/projects?limit=&offset=&sort=`:
    /// [`crate::project::PublicProjectsReply`] (1.7).
    PublicProjects(PublicProjectsQuery),
    /// `POST /v1/projects`: [`crate::project::CreateProjectRequest`], replies
    /// [`crate::project::ProjectDetail`] (1.12).
    CreateProject,
    /// `GET /v1/account/projects?limit=&offset=`:
    /// [`crate::project::ProjectList`].
    MyProjects(Page),
    /// `GET /v1/projects/{publisher}/{project}`:
    /// [`crate::project::ProjectDetail`] (1.12).
    ProjectDetail(ProjectRef),
    /// `PATCH /v1/projects/{publisher}/{project}`:
    /// [`crate::project::UpdateProjectRequest`], replies
    /// [`crate::project::ProjectDetail`] (1.12).
    UpdateProject(ProjectRef),
    /// `DELETE /v1/projects/{publisher}/{project}`: the project and every
    /// board, assembly, note, and doc, for good.
    DeleteProject(ProjectRef),
    /// `GET /v1/projects/{publisher}/{project}/bom[?format=csv][&assembly_rev=]`:
    /// [`crate::project::RolledUpBom`] JSON or CSV attachment (1.12).
    ProjectBom(ProjectRef, ProjectBomQuery),
    /// `GET /v1/projects/{publisher}/{project}/members`:
    /// [`crate::project::ProjectMembersReply`] (1.12).
    ProjectMembers(ProjectRef),
    /// `POST /v1/projects/{publisher}/{project}/members`:
    /// [`crate::org::InviteMemberRequest`], replies [`crate::org::MemberReply`] (1.12).
    InviteProjectMember(ProjectRef),
    /// `DELETE /v1/projects/{publisher}/{project}/members/{id}`: 204 No Content (1.12).
    RemoveProjectMember(ProjectRef, u64),

    // Boards (PCBs inside a Project, 1.12).
    /// `GET /v1/projects/{publisher}/{project}/boards`:
    /// [`crate::project::BoardListReply`] (1.12).
    ListBoards(ProjectRef),
    /// `PUT /v1/projects/{publisher}/{project}/boards/{board}`:
    /// [`crate::project::UpsertBoardRequest`], replies [`crate::project::BoardReply`] (1.12).
    UpsertBoard(ProjectRef, BoardSlug),
    /// `DELETE /v1/projects/{publisher}/{project}/boards/{board}`: 204 No Content (1.12).
    DeleteBoard(ProjectRef, BoardSlug),
    /// `GET /v1/projects/{publisher}/{project}/boards/{board}/revisions?limit=&offset=`:
    /// [`crate::project::RevisionList`] (1.12).
    BoardRevisions(ProjectRef, BoardSlug, Page),
    /// `GET /v1/projects/{publisher}/{project}/boards/{board}/revisions/{sha256}`:
    /// direct board-scoped single-revision metadata lookup
    /// ([`crate::project::OwnerRevision`], 1.14).
    BoardRevision(ProjectRef, BoardSlug, ContentHash),
    /// `POST /v1/projects/{publisher}/{project}/boards/{board}/revisions`:
    /// [`crate::project::ProjectUpload`], replies [`crate::project::OwnerRevision`] (1.12).
    UploadBoardRevision(ProjectRef, BoardSlug),
    /// `GET /v1/projects/{publisher}/{project}/boards/{board}/files/{sha256}`:
    /// streams `.sparksmith`, `preview.glb`, or renders (1.12).
    BoardFile(ProjectRef, BoardSlug, ContentHash),
    /// `GET /v1/projects/{publisher}/{project}/boards/{board}/diff?from=&to=`:
    /// 4-way semantic & visual diff (1.12).
    BoardDiff(ProjectRef, BoardSlug, BoardDiffQuery),
    /// `GET /v1/projects/{publisher}/{project}/boards/{board}/milestones`:
    /// [`crate::project::MilestoneList`] (1.12).
    BoardMilestones(ProjectRef, BoardSlug),
    /// `POST /v1/projects/{publisher}/{project}/boards/{board}/milestones`:
    /// [`crate::project::MilestoneTag`] (1.12).
    CreateBoardMilestone(ProjectRef, BoardSlug),
    /// `POST /v1/projects/{publisher}/{project}/boards/{board}/collab/join`:
    /// [`crate::collab::CollabJoinRequest`], replies
    /// [`crate::collab::CollabJoinReply`] (1.12).
    BoardCollabJoin(ProjectRef, BoardSlug),
    /// `GET /v1/projects/{publisher}/{project}/boards/{board}/collab/ws`: WebSocket
    /// cooperative editing stream authenticated via
    /// [`crate::collab::COLLAB_WS_TOKEN_HEADER`] and carrying tagged
    /// [`crate::collab::CollabWsFrame`] messages (1.12, unified frame contract 1.14).
    BoardCollabWs(ProjectRef, BoardSlug),
    /// `PUT /v1/projects/{publisher}/{project}/boards/{board}/collab/assets/{sha256}`:
    /// store a content-addressed binary asset for a board's co-op room (1.12).
    BoardCollabAssetPut(ProjectRef, BoardSlug, ContentHash),
    /// `GET /v1/projects/{publisher}/{project}/boards/{board}/collab/assets/{sha256}`:
    /// fetch a content-addressed binary asset for a board's co-op room (1.12).
    BoardCollabAssetGet(ProjectRef, BoardSlug, ContentHash),

    // Assemblies & Mechanical 3D Assets (1.12).
    /// `PUT /v1/projects/{publisher}/{project}/assemblies/blobs/{sha256}`:
    /// CAS blob upload (raw or AES-256-GCM ciphertext), replies
    /// [`crate::assembly::AssemblyBlobReceipt`] (1.12).
    UploadAssemblyBlob(ProjectRef, ContentHash),
    /// `GET /v1/projects/{publisher}/{project}/assemblies/blobs/{sha256}`:
    /// immutable CAS blob download (1.12).
    AssemblyBlob(ProjectRef, ContentHash),
    /// `POST /v1/projects/{publisher}/{project}/assemblies`:
    /// [`crate::assembly::CreateAssemblyRequest`], replies
    /// [`crate::assembly::AssemblySnapshotReply`] (1.12).
    CreateAssembly(ProjectRef),
    /// `GET /v1/projects/{publisher}/{project}/assemblies`:
    /// [`crate::assembly::AssemblyListReply`] (1.12).
    ListAssemblies(ProjectRef),
    /// `GET /v1/projects/{publisher}/{project}/assemblies/{rev}`:
    /// [`crate::assembly::AssemblySnapshotReply`] (`rev` = integer sequence or `"latest"`, 1.12).
    AssemblyDetail(ProjectRef, AssemblyRev),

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
    /// signed them (countersigned once it passed the gate).
    Manifest(EntryRef),

    // Unified 2D + 3D Review Notes, Discipline Sign-Offs & Research Docs (1.12).
    /// `GET /v1/projects/{publisher}/{project}/workspace`:
    /// [`crate::review::WorkspaceSummary`].
    ProjectWorkspace(ProjectRef),
    /// `GET /v1/projects/{publisher}/{project}/notes[?status=open|resolved|all]`:
    /// [`crate::review::ProjectNotesReply`].
    ProjectNotes(ProjectRef, Option<NoteStatusFilter>),
    /// `POST /v1/projects/{publisher}/{project}/notes`:
    /// [`crate::review::CreateNoteRequest`], replies
    /// [`crate::review::ProjectNoteReply`].
    CreateProjectNote(ProjectRef),
    /// `POST /v1/projects/{publisher}/{project}/notes/{id}/replies`:
    /// [`crate::review::CreateNoteReplyRequest`], replies
    /// [`crate::review::NoteReplyEnvelope`].
    CreateNoteReply(ProjectRef, u64),
    /// `POST /v1/projects/{publisher}/{project}/notes/{id}/status`:
    /// [`crate::review::UpdateNoteStatusRequest`], replies
    /// [`crate::review::NoteStatusReply`].
    UpdateNoteStatus(ProjectRef, u64),
    /// `DELETE /v1/projects/{publisher}/{project}/notes/{id}`: 204 No Content.
    DeleteProjectNote(ProjectRef, u64),
    /// `GET /v1/projects/{publisher}/{project}/reviews[?board=&revision_sha=&assembly_rev=]`:
    /// [`crate::review::ProjectReviewsReply`] (1.12).
    ProjectReviews(ProjectRef, ProjectReviewsQuery),
    /// `POST /v1/projects/{publisher}/{project}/reviews`:
    /// [`crate::review::CreateReviewRequest`], replies
    /// [`crate::review::ProjectReviewReply`] (1.12).
    CreateProjectReview(ProjectRef),
    /// `GET /v1/projects/{publisher}/{project}/docs`:
    /// [`crate::review::ResearchDocsReply`].
    ProjectDocs(ProjectRef),
    /// `GET /v1/projects/{publisher}/{project}/docs/{slug}`:
    /// [`crate::review::ResearchDocReply`].
    ProjectDoc(ProjectRef, DocSlug),
    /// `PUT /v1/projects/{publisher}/{project}/docs/{slug}`:
    /// [`crate::review::UpsertDocRequest`], replies
    /// [`crate::review::ResearchDocReply`].
    UpsertProjectDoc(ProjectRef, DocSlug),
    /// `DELETE /v1/projects/{publisher}/{project}/docs/{slug}`: 204 No Content.
    DeleteProjectDoc(ProjectRef, DocSlug),
    /// `POST /v1/projects/{publisher}/{project}/docs/{slug}/assets`: raw body
    /// up to 16 MiB with `Content-Type` and `X-Filename`, replies
    /// [`crate::review::DocAssetReply`].
    UploadProjectDocAsset(ProjectRef, DocSlug),
    /// `GET /v1/projects/{publisher}/{project}/docs/{slug}/assets/{id}`: raw
    /// bytes with `Content-Disposition: attachment`.
    DownloadProjectDocAsset(ProjectRef, DocSlug, u64),

    // Organizations (cleaned up in 1.12 — zero `Program*` routes).
    /// `GET /v1/orgs`: [`crate::org::OrgsReply`].
    Orgs,
    /// `POST /v1/orgs`: [`crate::org::CreateOrgRequest`], replies
    /// [`crate::org::OrgReply`].
    CreateOrg,
    /// `GET /v1/orgs/{org}`: [`crate::org::OrgDetailReply`].
    OrgDetail(OrgSlug),
    /// `DELETE /v1/orgs/{org}`: 204 No Content (1.12).
    DeleteOrg(OrgSlug),
    /// `POST /v1/orgs/{org}/members`: [`crate::org::InviteMemberRequest`],
    /// replies [`crate::org::MemberReply`].
    InviteOrgMember(OrgSlug),
    /// `DELETE /v1/orgs/{org}/members/{id}`: 204 No Content.
    RemoveOrgMember(OrgSlug, u64),
    /// `GET /v1/orgs/{org}/policy`: [`crate::org::OrgPolicy`] (1.12).
    OrgPolicy(OrgSlug),
    /// `PUT /v1/orgs/{org}/policy`: [`crate::org::OrgPolicy`] (1.12).
    UpdateOrgPolicy(OrgSlug),

    // Version-controlled Team Shared Folder (1.17).
    /// `GET /v1/orgs/{slug}/files`: [`crate::org_files::OrgFilesListResponse`]
    /// (supports `If-None-Match: "<manifest_sha256>"` -> `304`, 1.17).
    OrgFiles(OrgSlug),
    /// `PUT /v1/orgs/{slug}/files/content?path=<rel>&expected_rev=<opt>&message=<opt>&mime_type=<opt>`:
    /// raw binary body up to 50 MiB, CAS `409 org_files.conflict`, replies
    /// [`crate::org_files::OrgFileEntry`] (1.17).
    OrgFileUpload(OrgSlug, OrgFileUploadQuery),
    /// `GET /v1/orgs/{slug}/files/content?path=<rel>&rev=<opt>`:
    /// streams raw bytes with `ETag` = `sha256` (1.17).
    OrgFileDownload(OrgSlug, OrgFileDownloadQuery),
    /// `GET /v1/orgs/{slug}/files/history?path=<rel>`:
    /// [`crate::org_files::OrgFileHistoryResponse`] (1.17).
    OrgFileHistory(OrgSlug, OrgFilePath),
    /// `POST /v1/orgs/{slug}/files/revert`:
    /// [`crate::org_files::OrgFileRevertRequest`], replies
    /// [`crate::org_files::OrgFileEntry`] (1.17).
    OrgFileRevert(OrgSlug),
    /// `DELETE /v1/orgs/{slug}/files/content?path=<rel>&expected_rev=<opt>&message=<opt>`:
    /// soft-delete tombstone revision, replies
    /// [`crate::org_files::OrgFileRevision`] (1.17).
    OrgFileDelete(OrgSlug, OrgFileDeleteQuery),

    // Account & Per-Project AI Privacy Mode Preferences (1.8).
    /// `GET /v1/account/ai/preferences`: [`crate::ai::AccountAiPreferences`].
    AccountAiPreferences,
    /// `PUT /v1/account/ai/preferences`: [`crate::ai::AccountAiPreferences`].
    UpdateAccountAiPreferences,
    /// `GET /v1/projects/{publisher}/{project}/ai/preferences`:
    /// [`crate::ai::ProjectAiPreferences`].
    ProjectAiPreferences(ProjectRef),
    /// `PUT /v1/projects/{publisher}/{project}/ai/preferences`:
    /// [`crate::ai::UpdateProjectAiPreferences`], replies
    /// [`crate::ai::ProjectAiPreferences`].
    UpdateProjectAiPreferences(ProjectRef),

    // Zero-Knowledge E2EE & Opt-In Telemetry (1.9).
    /// `GET /v1/account/e2ee/keys`: [`crate::e2ee::AccountE2eeKeys`].
    AccountE2eeKeys,
    /// `PUT /v1/account/e2ee/keys`: [`crate::e2ee::AccountE2eeKeys`].
    UpdateAccountE2eeKeys,
    /// `GET /v1/projects/{publisher}/{project}/e2ee/policy`:
    /// [`crate::e2ee::ProjectE2eePolicy`].
    ProjectE2eePolicy(ProjectRef),
    /// `PUT /v1/projects/{publisher}/{project}/e2ee/policy`:
    /// [`crate::e2ee::ProjectE2eePolicy`].
    UpdateProjectE2eePolicy(ProjectRef),
    /// `GET /v1/projects/{publisher}/{project}/e2ee/deks`:
    /// [`crate::e2ee::WrappedDekList`].
    ProjectWrappedDeks(ProjectRef),
    /// `PUT /v1/projects/{publisher}/{project}/e2ee/deks`:
    /// [`crate::e2ee::WrappedDekList`].
    PutProjectWrappedDeks(ProjectRef),
    /// `GET /v1/web/projects/{publisher}/{project}/boards/{board}/e2ee/blobs/{sha256}/{asset}`:
    /// board-scoped opaque encrypted asset bytes for opt-in browser WebCrypto
    /// previews, carrying [`crate::e2ee::E2EE_ENVELOPE_HEADER`] (1.14).
    BoardE2eeBlob(ProjectRef, BoardSlug, ContentHash, E2eeBlobAsset),
    /// `POST /v1/telemetry/sparkroute-reproducer`:
    /// [`crate::sparkroute_repro::StuckRouteReproducer`], replies
    /// [`crate::sparkroute_repro::ReproducerReceipt`].
    SparkrouteReproducers,
    /// `POST /v1/telemetry/turn-metrics`:
    /// [`crate::sparkroute_repro::TurnMetrics`].
    TelemetryTurnMetrics,

    // Reference blocks, out-of-sync WASM generators & part issue reporting (1.10).
    /// `GET /v1/entries/{publisher}/{name}/{version}/generator`:
    /// [`crate::documents::GeneratorBundleReply`].
    GeneratorBundle(EntryRef),
    /// `POST /v1/entries/{publisher}/{name}/issues`:
    /// [`crate::issues::CreatePartIssueRequest`], replies
    /// [`crate::issues::PartIssueSummary`].
    CreateEntryIssue(EntryId),
    /// `GET /v1/entries/{publisher}/{name}/issues?limit=&offset=`:
    /// [`crate::issues::PartIssueList`].
    EntryIssues(EntryId, Page),

    // Unified in-app feedback issue reporting (1.11).
    /// `POST /v1/feedback/issues`:
    /// [`crate::feedback::CreateFeedbackIssueRequest`], replies
    /// [`crate::feedback::FeedbackIssueReceipt`] (`Auth::WhenSignedIn`, 1.11).
    CreateFeedbackIssue,

    // 1-Click PCB fab ordering (1.13).
    /// `GET /v1/fab-providers.json`:
    /// [`crate::fab_order::FabProvidersManifest`] (`Auth::Public`, `max-age=300`, 1.13).
    FabProvidersManifest,

    // Browser E2EE Vault WebAuthn passkey ceremonies (`account-recovery-v1`, 1.16).
    /// `POST /v1/account/e2ee/passkeys/challenges`:
    /// [`crate::e2ee::PasskeyChallengeRequest`], replies
    /// [`crate::e2ee::PasskeyChallengeReply`] (1.16).
    AccountE2eePasskeyChallenges,
    /// `POST /v1/account/e2ee/passkeys/verify`:
    /// [`crate::e2ee::PasskeyVerifyRequest`], replies
    /// [`crate::e2ee::PasskeyVerifyReply`] (1.16).
    AccountE2eePasskeyVerify,

    // Scoped revocable encrypted snapshot shares (`snapshot-v1` + `opaque-v1`, 1.16).
    /// `GET /v1/projects/{publisher}/{project}/shares`:
    /// [`crate::snapshot::SnapshotShareListReply`] (1.16).
    ProjectShares(ProjectRef),
    /// `POST /v1/projects/{publisher}/{project}/shares`:
    /// [`crate::snapshot::CreateSnapshotShareRequest`], replies 201
    /// [`crate::snapshot::CreateSnapshotShareReply`] (1.16).
    CreateProjectShare(ProjectRef),
    /// `DELETE /v1/projects/{publisher}/{project}/shares/{id}`:
    /// idempotent revocation, replies [`crate::snapshot::RevokeSnapshotShareReply`] (1.16).
    ProjectShare(ProjectRef, SnapshotId),
    /// `PUT /v1/projects/{publisher}/{project}/shares/{id}/assets/{board}/{asset}`:
    /// raw `application/octet-stream` ciphertext with tag (`If-None-Match: *`),
    /// replies 201 [`crate::snapshot::SnapshotAssetUploadReply`] (1.16).
    ProjectShareAsset(ProjectRef, SnapshotId, BoardSlug, E2eeBlobAsset),
    /// `POST /v1/projects/{publisher}/{project}/shares/{id}/seal`:
    /// [`crate::snapshot::SealSnapshotShareRequest`], replies
    /// [`crate::snapshot::SealSnapshotShareReply`] (1.16).
    ProjectShareSeal(ProjectRef, SnapshotId),
    /// `POST /v1/projects/{publisher}/{project}/shares/{id}/pin/start`:
    /// [`crate::snapshot::SnapshotPinEnrollStartRequest`], replies
    /// [`crate::snapshot::SnapshotPinEnrollStartReply`] (1.16).
    ProjectSharePinStart(ProjectRef, SnapshotId),
    /// `POST /v1/projects/{publisher}/{project}/shares/{id}/pin/finish`:
    /// [`crate::snapshot::SnapshotPinEnrollFinishRequest`], replies
    /// [`crate::snapshot::SnapshotPinEnrollFinishReply`] (1.16).
    ProjectSharePinFinish(ProjectRef, SnapshotId),
    /// `GET /v1/snapshots/{id}`:
    /// [`crate::snapshot::SnapshotInfoReply`] (1.16).
    SnapshotInfo(SnapshotId),
    /// `GET /v1/snapshots/{id}/manifest`:
    /// [`crate::snapshot::SnapshotManifestEnvelope`] (scoped session cookie required
    /// for `fragment_and_pin` grants, 1.16).
    SnapshotManifest(SnapshotId),
    /// `GET /v1/snapshots/{id}/assets/{board}/{asset}`:
    /// raw `application/octet-stream` ciphertext with strong `ETag` (1.16).
    SnapshotAsset(SnapshotId, BoardSlug, E2eeBlobAsset),
    /// `POST /v1/snapshots/{id}/pin/start`:
    /// [`crate::snapshot::SnapshotPinAuthStartRequest`], replies
    /// [`crate::snapshot::SnapshotPinAuthStartReply`] (1.16).
    SnapshotPinStart(SnapshotId),
    /// `POST /v1/snapshots/{id}/pin/finish`:
    /// [`crate::snapshot::SnapshotPinAuthFinishRequest`], replies
    /// [`crate::snapshot::SnapshotPinAuthFinishReply`] + scoped cookie (1.16).
    SnapshotPinFinish(SnapshotId),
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
            | Self::CreateProject
            | Self::InviteProjectMember(_)
            | Self::UploadBoardRevision(..)
            | Self::CreateBoardMilestone(..)
            | Self::BoardCollabJoin(..)
            | Self::CreateAssembly(_)
            | Self::Notice
            | Self::DataReport
            | Self::CreateProjectNote(_)
            | Self::CreateNoteReply(..)
            | Self::UpdateNoteStatus(..)
            | Self::CreateProjectReview(_)
            | Self::UploadProjectDocAsset(..)
            | Self::CreateOrg
            | Self::InviteOrgMember(_)
            | Self::OrgFileRevert(_)
            | Self::SparkrouteReproducers
            | Self::TelemetryTurnMetrics
            | Self::CreateEntryIssue(_)
            | Self::CreateFeedbackIssue
            | Self::AccountE2eePasskeyChallenges
            | Self::AccountE2eePasskeyVerify
            | Self::CreateProjectShare(_)
            | Self::ProjectShareSeal(..)
            | Self::ProjectSharePinStart(..)
            | Self::ProjectSharePinFinish(..)
            | Self::SnapshotPinStart(_)
            | Self::SnapshotPinFinish(_) => Method::Post,
            Self::UpsertBoard(..)
            | Self::BoardCollabAssetPut(..)
            | Self::UploadAssemblyBlob(..)
            | Self::UpsertProjectDoc(..)
            | Self::UpdateOrgPolicy(_)
            | Self::OrgFileUpload(..)
            | Self::UpdateAccountAiPreferences
            | Self::UpdateProjectAiPreferences(_)
            | Self::UpdateAccountE2eeKeys
            | Self::UpdateProjectE2eePolicy(_)
            | Self::PutProjectWrappedDeks(_)
            | Self::ProjectShareAsset(..) => Method::Put,
            Self::UpdateProject(_) => Method::Patch,
            Self::Revoke
            | Self::DeleteVersion(_)
            | Self::DeleteProject(_)
            | Self::RemoveProjectMember(..)
            | Self::DeleteBoard(..)
            | Self::DeleteProjectNote(..)
            | Self::DeleteProjectDoc(..)
            | Self::DeleteOrg(_)
            | Self::RemoveOrgMember(..)
            | Self::OrgFileDelete(..)
            | Self::ProjectShare(..) => Method::Delete,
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
            | Self::ProjectDetail(_)
            | Self::ProjectBom(..)
            | Self::ProjectMembers(_)
            | Self::ListBoards(_)
            | Self::BoardRevisions(..)
            | Self::BoardRevision(..)
            | Self::BoardFile(..)
            | Self::BoardDiff(..)
            | Self::BoardMilestones(..)
            | Self::BoardCollabWs(..)
            | Self::BoardCollabAssetGet(..)
            | Self::AssemblyBlob(..)
            | Self::ListAssemblies(_)
            | Self::AssemblyDetail(..)
            | Self::Share(_)
            | Self::ShareFile(..)
            | Self::Export
            | Self::Manifest(_)
            | Self::ProjectWorkspace(_)
            | Self::ProjectNotes(..)
            | Self::ProjectReviews(..)
            | Self::ProjectDocs(_)
            | Self::ProjectDoc(..)
            | Self::DownloadProjectDocAsset(..)
            | Self::Orgs
            | Self::OrgDetail(_)
            | Self::OrgPolicy(_)
            | Self::OrgFiles(_)
            | Self::OrgFileDownload(..)
            | Self::OrgFileHistory(..)
            | Self::AccountAiPreferences
            | Self::ProjectAiPreferences(_)
            | Self::AccountE2eeKeys
            | Self::ProjectE2eePolicy(_)
            | Self::ProjectWrappedDeks(_)
            | Self::BoardE2eeBlob(..)
            | Self::GeneratorBundle(_)
            | Self::EntryIssues(..)
            | Self::FabProvidersManifest
            | Self::ProjectShares(_)
            | Self::SnapshotInfo(_)
            | Self::SnapshotManifest(_)
            | Self::SnapshotAsset(..) => Method::Get,
        }
    }

    /// The request's path, without its query.
    pub fn path(&self) -> String {
        let part = |id: &EntryId| format!("/v1/parts/{}/{}", id.publisher, id.name);
        let project = |p: &ProjectRef| format!("/v1/projects/{}/{}", p.publisher, p.project);
        let board = |p: &ProjectRef, b: &BoardSlug| {
            format!("/v1/projects/{}/{}/boards/{b}", p.publisher, p.project)
        };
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
            Self::PublicProjects(_) | Self::CreateProject => "/v1/projects".into(),
            Self::MyProjects(_) => "/v1/account/projects".into(),
            Self::ProjectDetail(p) | Self::UpdateProject(p) | Self::DeleteProject(p) => project(p),
            Self::ProjectVisibility(p) => format!("{}/visibility", project(p)),
            Self::ProjectBom(p, _) => format!("{}/bom", project(p)),
            Self::ProjectMembers(p) | Self::InviteProjectMember(p) => {
                format!("{}/members", project(p))
            }
            Self::RemoveProjectMember(p, id) => format!("{}/members/{id}", project(p)),
            Self::ListBoards(p) => format!("{}/boards", project(p)),
            Self::UpsertBoard(p, b) | Self::DeleteBoard(p, b) => board(p, b),
            Self::BoardRevisions(p, b, _) | Self::UploadBoardRevision(p, b) => {
                format!("{}/revisions", board(p, b))
            }
            Self::BoardRevision(p, b, hash) => format!("{}/revisions/{hash}", board(p, b)),
            Self::BoardFile(p, b, hash) => format!("{}/files/{hash}", board(p, b)),
            Self::BoardDiff(p, b, _) => format!("{}/diff", board(p, b)),
            Self::BoardMilestones(p, b) | Self::CreateBoardMilestone(p, b) => {
                format!("{}/milestones", board(p, b))
            }
            Self::BoardCollabJoin(p, b) => format!("{}/collab/join", board(p, b)),
            Self::BoardCollabWs(p, b) => format!("{}/collab/ws", board(p, b)),
            Self::BoardCollabAssetPut(p, b, hash) | Self::BoardCollabAssetGet(p, b, hash) => {
                format!("{}/collab/assets/{hash}", board(p, b))
            }
            Self::UploadAssemblyBlob(p, hash) | Self::AssemblyBlob(p, hash) => {
                format!("{}/assemblies/blobs/{hash}", project(p))
            }
            Self::CreateAssembly(p) | Self::ListAssemblies(p) => {
                format!("{}/assemblies", project(p))
            }
            Self::AssemblyDetail(p, rev) => format!("{}/assemblies/{rev}", project(p)),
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
            Self::ProjectReviews(p, _) | Self::CreateProjectReview(p) => {
                format!("{}/reviews", project(p))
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
            Self::OrgDetail(org) | Self::DeleteOrg(org) => format!("/v1/orgs/{org}"),
            Self::InviteOrgMember(org) => format!("/v1/orgs/{org}/members"),
            Self::RemoveOrgMember(org, id) => format!("/v1/orgs/{org}/members/{id}"),
            Self::OrgPolicy(org) | Self::UpdateOrgPolicy(org) => format!("/v1/orgs/{org}/policy"),
            Self::OrgFiles(org) => format!("/v1/orgs/{org}/files"),
            Self::OrgFileUpload(org, _)
            | Self::OrgFileDownload(org, _)
            | Self::OrgFileDelete(org, _) => format!("/v1/orgs/{org}/files/content"),
            Self::OrgFileHistory(org, _) => format!("/v1/orgs/{org}/files/history"),
            Self::OrgFileRevert(org) => format!("/v1/orgs/{org}/files/revert"),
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
            Self::BoardE2eeBlob(p, b, hash, asset) => format!(
                "/v1/web/projects/{}/{}/boards/{b}/e2ee/blobs/{hash}/{asset}",
                p.publisher, p.project
            ),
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
            Self::FabProvidersManifest => FAB_PROVIDERS_MANIFEST_PATH.into(),
            Self::AccountE2eePasskeyChallenges => "/v1/account/e2ee/passkeys/challenges".into(),
            Self::AccountE2eePasskeyVerify => "/v1/account/e2ee/passkeys/verify".into(),
            Self::ProjectShares(p) | Self::CreateProjectShare(p) => {
                format!("{}/shares", project(p))
            }
            Self::ProjectShare(p, id) => format!("{}/shares/{id}", project(p)),
            Self::ProjectShareAsset(p, id, b, asset) => {
                format!("{}/shares/{id}/assets/{b}/{asset}", project(p))
            }
            Self::ProjectShareSeal(p, id) => format!("{}/shares/{id}/seal", project(p)),
            Self::ProjectSharePinStart(p, id) => format!("{}/shares/{id}/pin/start", project(p)),
            Self::ProjectSharePinFinish(p, id) => format!("{}/shares/{id}/pin/finish", project(p)),
            Self::SnapshotInfo(id) => format!("/v1/snapshots/{id}"),
            Self::SnapshotManifest(id) => format!("/v1/snapshots/{id}/manifest"),
            Self::SnapshotAsset(id, b, asset) => {
                format!("/v1/snapshots/{id}/assets/{b}/{asset}")
            }
            Self::SnapshotPinStart(id) => format!("/v1/snapshots/{id}/pin/start"),
            Self::SnapshotPinFinish(id) => format!("/v1/snapshots/{id}/pin/finish"),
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
            Self::PublicProjects(q) => {
                if q.featured {
                    format!(
                        "/v1/projects?limit={}&offset={}&sort={}&featured=true",
                        q.page.limit,
                        q.page.offset,
                        q.sort.as_str()
                    )
                } else {
                    format!(
                        "/v1/projects?limit={}&offset={}&sort={}",
                        q.page.limit,
                        q.page.offset,
                        q.sort.as_str()
                    )
                }
            }
            Self::MyParts(p)
            | Self::ReviewQueue(p)
            | Self::MyProjects(p)
            | Self::BoardRevisions(_, _, p)
            | Self::EntryIssues(_, p) => page(self.path(), p),
            Self::BoardDiff(_, _, q) => {
                format!("{}?from={}&to={}", self.path(), q.from, q.to)
            }
            Self::ProjectBom(_, q) => {
                let mut params = Vec::new();
                if q.format == BomFormat::Csv {
                    params.push("format=csv".to_owned());
                }
                if let Some(rev) = q.assembly_rev {
                    params.push(format!("assembly_rev={rev}"));
                }
                if params.is_empty() {
                    self.path()
                } else {
                    format!("{}?{}", self.path(), params.join("&"))
                }
            }
            Self::ProjectNotes(_, Some(status)) => {
                format!("{}?status={}", self.path(), status.as_str())
            }
            Self::ProjectReviews(_, q) => {
                let mut params = Vec::new();
                if let Some(board) = &q.board {
                    params.push(format!("board={board}"));
                }
                if let Some(sha) = q.revision_sha {
                    params.push(format!("revision_sha={sha}"));
                }
                if let Some(rev) = q.assembly_rev {
                    params.push(format!("assembly_rev={rev}"));
                }
                if params.is_empty() {
                    self.path()
                } else {
                    format!("{}?{}", self.path(), params.join("&"))
                }
            }
            Self::OrgFileUpload(_, q) => {
                let mut params = vec![format!("path={}", percent_encode(q.path.as_str()))];
                if let Some(rev) = q.expected_rev {
                    params.push(format!("expected_rev={rev}"));
                }
                if let Some(msg) = &q.message {
                    params.push(format!("message={}", percent_encode(msg)));
                }
                if let Some(mt) = &q.mime_type {
                    params.push(format!("mime_type={}", percent_encode(mt)));
                }
                format!("{}?{}", self.path(), params.join("&"))
            }
            Self::OrgFileDownload(_, q) => {
                let mut params = vec![format!("path={}", percent_encode(q.path.as_str()))];
                if let Some(rev) = q.rev {
                    params.push(format!("rev={rev}"));
                }
                format!("{}?{}", self.path(), params.join("&"))
            }
            Self::OrgFileHistory(_, path) => {
                format!("{}?path={}", self.path(), percent_encode(path.as_str()))
            }
            Self::OrgFileDelete(_, q) => {
                let mut params = vec![format!("path={}", percent_encode(q.path.as_str()))];
                if let Some(rev) = q.expected_rev {
                    params.push(format!("expected_rev={rev}"));
                }
                if let Some(msg) = &q.message {
                    params.push(format!("message={}", percent_encode(msg)));
                }
                format!("{}?{}", self.path(), params.join("&"))
            }
            _ => self.path(),
        }
    }

    pub fn auth(&self) -> Auth {
        match self {
            Self::Bundle(_)
            | Self::Manifest(_)
            | Self::GeneratorBundle(_)
            | Self::EntryIssues(..)
            | Self::CreateFeedbackIssue
            | Self::ProjectDetail(_)
            | Self::ProjectBom(..)
            | Self::ListBoards(_)
            | Self::BoardRevisions(..)
            | Self::BoardRevision(..)
            | Self::BoardFile(..)
            | Self::BoardDiff(..)
            | Self::BoardMilestones(..)
            | Self::AssemblyBlob(..)
            | Self::ListAssemblies(_)
            | Self::AssemblyDetail(..)
            | Self::ProjectNotes(..)
            | Self::ProjectReviews(..) => Auth::WhenSignedIn,
            Self::Index
            | Self::Shard(_)
            | Self::Search(_)
            | Self::PublicProjects(_)
            | Self::DeviceCode
            | Self::DeviceToken
            | Self::Share(_)
            | Self::ShareFile(..)
            | Self::Notice
            | Self::FabProvidersManifest
            | Self::SnapshotInfo(_)
            | Self::SnapshotManifest(_)
            | Self::SnapshotAsset(..)
            | Self::SnapshotPinStart(_)
            | Self::SnapshotPinFinish(_) => Auth::Public,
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
            | Self::CreateProject
            | Self::MyProjects(_)
            | Self::UpdateProject(_)
            | Self::DeleteProject(_)
            | Self::ProjectMembers(_)
            | Self::InviteProjectMember(_)
            | Self::RemoveProjectMember(..)
            | Self::UpsertBoard(..)
            | Self::DeleteBoard(..)
            | Self::UploadBoardRevision(..)
            | Self::CreateBoardMilestone(..)
            | Self::BoardCollabJoin(..)
            | Self::BoardCollabWs(..)
            | Self::BoardCollabAssetPut(..)
            | Self::BoardCollabAssetGet(..)
            | Self::UploadAssemblyBlob(..)
            | Self::CreateAssembly(_)
            | Self::DataReport
            | Self::Export
            | Self::ProjectWorkspace(_)
            | Self::CreateProjectNote(_)
            | Self::CreateNoteReply(..)
            | Self::UpdateNoteStatus(..)
            | Self::DeleteProjectNote(..)
            | Self::CreateProjectReview(_)
            | Self::ProjectDocs(_)
            | Self::ProjectDoc(..)
            | Self::UpsertProjectDoc(..)
            | Self::DeleteProjectDoc(..)
            | Self::UploadProjectDocAsset(..)
            | Self::DownloadProjectDocAsset(..)
            | Self::Orgs
            | Self::CreateOrg
            | Self::OrgDetail(_)
            | Self::DeleteOrg(_)
            | Self::InviteOrgMember(_)
            | Self::RemoveOrgMember(..)
            | Self::OrgPolicy(_)
            | Self::UpdateOrgPolicy(_)
            | Self::OrgFiles(_)
            | Self::OrgFileUpload(..)
            | Self::OrgFileDownload(..)
            | Self::OrgFileHistory(..)
            | Self::OrgFileRevert(_)
            | Self::OrgFileDelete(..)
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
            | Self::BoardE2eeBlob(..)
            | Self::SparkrouteReproducers
            | Self::TelemetryTurnMetrics
            | Self::CreateEntryIssue(_)
            | Self::AccountE2eePasskeyChallenges
            | Self::AccountE2eePasskeyVerify
            | Self::ProjectShares(_)
            | Self::CreateProjectShare(_)
            | Self::ProjectShare(..)
            | Self::ProjectShareAsset(..)
            | Self::ProjectShareSeal(..)
            | Self::ProjectSharePinStart(..)
            | Self::ProjectSharePinFinish(..) => Auth::Required,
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
            | Self::CreateProject
            | Self::ProjectDetail(_)
            | Self::UpdateProject(_)
            | Self::ProjectMembers(_)
            | Self::ListBoards(_)
            | Self::BoardRevisions(..)
            | Self::BoardDiff(..)
            | Self::BoardMilestones(..)
            | Self::ListAssemblies(_)
            | Self::ProjectNotes(..)
            | Self::ProjectReviews(..)
            | Self::ProjectDocs(_)
            | Self::ProjectDoc(..)
            | Self::UpsertProjectDoc(..)
            | Self::Orgs
            | Self::OrgDetail(_)
            | Self::OrgFiles(_)
            | Self::OrgFileHistory(..)
            | Self::ProjectWrappedDeks(_)
            | Self::PutProjectWrappedDeks(_)
            | Self::EntryIssues(..)
            | Self::ProjectShares(_) => MAX_LIST_BYTES,
            Self::BoardFile(..) => MAX_PROJECT_BYTES as u64,
            Self::BoardE2eeBlob(_, _, _, asset) | Self::SnapshotAsset(_, _, asset) => {
                asset.max_bytes()
            }
            Self::BoardCollabAssetGet(..) => MAX_COLLAB_ASSET_BYTES,
            Self::AssemblyBlob(..) => MAX_ASSEMBLY_BLOB_BYTES,
            Self::CreateAssembly(_) | Self::AssemblyDetail(..) => MAX_ASSEMBLY_REQUEST_BYTES,
            Self::DownloadProjectDocAsset(..) => MAX_DOC_ASSET_BYTES,
            Self::OrgFileDownload(..) => MAX_ORG_FILE_BYTES,
            Self::ProjectBom(..) => MAX_BOM_BYTES,
            Self::Share(_) | Self::SnapshotManifest(_) => MAX_SHARE_BYTES,
            Self::ShareFile(_, file) => file.max_bytes() as u64,
            Self::Export => MAX_EXPORT_BYTES,
            Self::Manifest(_) => MAX_MANIFEST_BYTES,
            Self::CreateFeedbackIssue => MAX_FEEDBACK_REPLY_BYTES,
            Self::FabProvidersManifest => MAX_FAB_PROVIDERS_BYTES,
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
            | Self::DeleteProject(_)
            | Self::InviteProjectMember(_)
            | Self::RemoveProjectMember(..)
            | Self::UpsertBoard(..)
            | Self::DeleteBoard(..)
            | Self::BoardRevision(..)
            | Self::UploadBoardRevision(..)
            | Self::CreateBoardMilestone(..)
            | Self::BoardCollabJoin(..)
            | Self::BoardCollabWs(..)
            | Self::BoardCollabAssetPut(..)
            | Self::UploadAssemblyBlob(..)
            | Self::Notice
            | Self::DataReport
            | Self::ProjectWorkspace(_)
            | Self::CreateProjectNote(_)
            | Self::CreateNoteReply(..)
            | Self::UpdateNoteStatus(..)
            | Self::DeleteProjectNote(..)
            | Self::CreateProjectReview(_)
            | Self::DeleteProjectDoc(..)
            | Self::UploadProjectDocAsset(..)
            | Self::CreateOrg
            | Self::DeleteOrg(_)
            | Self::InviteOrgMember(_)
            | Self::RemoveOrgMember(..)
            | Self::OrgPolicy(_)
            | Self::UpdateOrgPolicy(_)
            | Self::OrgFileUpload(..)
            | Self::OrgFileRevert(_)
            | Self::OrgFileDelete(..)
            | Self::AccountAiPreferences
            | Self::UpdateAccountAiPreferences
            | Self::ProjectAiPreferences(_)
            | Self::UpdateProjectAiPreferences(_)
            | Self::AccountE2eeKeys
            | Self::UpdateAccountE2eeKeys
            | Self::ProjectE2eePolicy(_)
            | Self::UpdateProjectE2eePolicy(_)
            | Self::SparkrouteReproducers
            | Self::TelemetryTurnMetrics
            | Self::CreateEntryIssue(_)
            | Self::AccountE2eePasskeyChallenges
            | Self::AccountE2eePasskeyVerify
            | Self::CreateProjectShare(_)
            | Self::ProjectShare(..)
            | Self::ProjectShareAsset(..)
            | Self::ProjectShareSeal(..)
            | Self::ProjectSharePinStart(..)
            | Self::ProjectSharePinFinish(..)
            | Self::SnapshotInfo(_)
            | Self::SnapshotPinStart(_)
            | Self::SnapshotPinFinish(_) => MAX_ACCOUNT_BYTES,
        }
    }

    /// Bytes of its request body.
    pub fn max_request(&self) -> u64 {
        match self {
            Self::Submit => MAX_SUBMISSION_BYTES,
            Self::UploadBoardRevision(..) => MAX_PROJECT_UPLOAD_BYTES,
            Self::BoardCollabAssetPut(..) => MAX_COLLAB_ASSET_BYTES,
            Self::ProjectShareAsset(_, _, _, asset) => asset.max_bytes(),
            Self::ProjectShareSeal(..) => MAX_SHARE_BYTES,
            Self::UploadAssemblyBlob(..) => MAX_ASSEMBLY_BLOB_BYTES,
            Self::CreateAssembly(_) => MAX_ASSEMBLY_REQUEST_BYTES,
            Self::UpsertProjectDoc(..) => MAX_RESEARCH_DOC_BYTES,
            Self::UploadProjectDocAsset(..) => MAX_DOC_ASSET_BYTES,
            Self::OrgFileUpload(..) => MAX_ORG_FILE_BYTES,
            Self::CreateProject | Self::PutProjectWrappedDeks(_) => MAX_LIST_BYTES,
            Self::SparkrouteReproducers => MAX_REPRO_BYTES,
            Self::CreateFeedbackIssue => MAX_FEEDBACK_REQUEST_BYTES,
            Self::Notice | Self::DataReport | Self::CreateEntryIssue(_) => MAX_REPORT_BYTES,
            _ => match self.method() {
                Method::Post | Method::Put | Method::Patch => MAX_ACCOUNT_BYTES,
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
            Self::OrgFileDownload(_, q) if q.rev.is_some() => Caching::ImmutablePrivate,
            Self::Shard(_) | Self::GeneratorBundle(_) => Caching::Immutable,
            Self::FabProvidersManifest => Caching::ShortPublic,
            Self::Bundle(_)
            | Self::BoardRevision(..)
            | Self::BoardFile(..)
            | Self::BoardDiff(..)
            | Self::BoardCollabAssetGet(..)
            | Self::AssemblyBlob(..) => Caching::ImmutablePrivate,
            _ => Caching::Never,
        }
    }

    /// The `content-type` of its successful reply. Every refusal is
    /// [`MEDIA_TYPE`].
    pub fn reply_media_type(&self) -> &'static str {
        match self {
            Self::BoardFile(..)
            | Self::BoardE2eeBlob(..)
            | Self::SnapshotAsset(..)
            | Self::BoardCollabAssetGet(..)
            | Self::AssemblyBlob(..)
            | Self::DownloadProjectDocAsset(..)
            | Self::OrgFileDownload(..) => ShareFile::Project.media_type(),
            Self::ShareFile(_, file) => file.media_type(),
            Self::ProjectBom(_, q) if q.format == BomFormat::Csv => CSV_MEDIA_TYPE,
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
            "account/e2ee/passkeys/challenges" => Self::AccountE2eePasskeyChallenges,
            "account/e2ee/passkeys/verify" => Self::AccountE2eePasskeyVerify,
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
            "projects" => {
                if method == Method::Post.as_str() {
                    Self::CreateProject
                } else {
                    Self::PublicProjects(public_projects_query(query)?)
                }
            }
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
            "fab-providers.json" => Self::FabProvidersManifest,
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

        // Holistic project container routes (1.12).
        ["projects", p, n] => project(p, n).map(|r| {
            if method == Method::Patch.as_str() {
                Route::UpdateProject(r)
            } else if method == Method::Delete.as_str() {
                Route::DeleteProject(r)
            } else {
                Route::ProjectDetail(r)
            }
        }),
        ["projects", p, n, "visibility"] => project(p, n).map(Route::ProjectVisibility),
        ["projects", p, n, "bom"] => match project(p, n) {
            Some(r) => Some(Route::ProjectBom(r, project_bom_query(query)?)),
            None => None,
        },
        ["projects", p, n, "members"] => project(p, n).map(|r| {
            if method == Method::Post.as_str() {
                Route::InviteProjectMember(r)
            } else {
                Route::ProjectMembers(r)
            }
        }),
        ["projects", p, n, "members", id] => project(p, n)
            .zip(id.parse::<u64>().ok())
            .map(|(r, id)| Route::RemoveProjectMember(r, id)),

        // Contained boards routes (`/v1/projects/{pub}/{proj}/boards/...`, 1.12).
        ["projects", p, n, "boards"] => project(p, n).map(Route::ListBoards),
        ["projects", p, n, "boards", b] => project(p, n).zip(BoardSlug::parse(b)).map(|(r, b)| {
            if method == Method::Delete.as_str() {
                Route::DeleteBoard(r, b)
            } else {
                Route::UpsertBoard(r, b)
            }
        }),
        ["projects", p, n, "boards", b, "revisions"] => {
            match project(p, n).zip(BoardSlug::parse(b)) {
                Some((r, b)) if method == Method::Post.as_str() => {
                    Some(Route::UploadBoardRevision(r, b))
                }
                Some((r, b)) => Some(Route::BoardRevisions(r, b, page(query)?)),
                None => None,
            }
        }
        ["projects", p, n, "boards", b, "revisions", hash] => project(p, n)
            .zip(BoardSlug::parse(b))
            .zip(ContentHash::parse(hash))
            .map(|((r, b), h)| Route::BoardRevision(r, b, h)),
        ["projects", p, n, "boards", b, "files", hash] => project(p, n)
            .zip(BoardSlug::parse(b))
            .zip(ContentHash::parse(hash))
            .map(|((r, b), h)| Route::BoardFile(r, b, h)),
        ["projects", p, n, "boards", b, "diff"] => match project(p, n).zip(BoardSlug::parse(b)) {
            Some((r, b)) => Some(Route::BoardDiff(r, b, board_diff_query(query)?)),
            None => None,
        },
        ["projects", p, n, "boards", b, "milestones"] => {
            project(p, n).zip(BoardSlug::parse(b)).map(|(r, b)| {
                if method == Method::Post.as_str() {
                    Route::CreateBoardMilestone(r, b)
                } else {
                    Route::BoardMilestones(r, b)
                }
            })
        }
        ["projects", p, n, "boards", b, "collab", "join"] => project(p, n)
            .zip(BoardSlug::parse(b))
            .map(|(r, b)| Route::BoardCollabJoin(r, b)),
        ["projects", p, n, "boards", b, "collab", "ws"] => project(p, n)
            .zip(BoardSlug::parse(b))
            .map(|(r, b)| Route::BoardCollabWs(r, b)),
        ["projects", p, n, "boards", b, "collab", "assets", hash] => project(p, n)
            .zip(BoardSlug::parse(b))
            .zip(ContentHash::parse(hash))
            .map(|((r, b), h)| {
                if method == Method::Put.as_str() {
                    Route::BoardCollabAssetPut(r, b, h)
                } else {
                    Route::BoardCollabAssetGet(r, b, h)
                }
            }),

        // Assemblies & mechanical 3D CAS blobs (1.12).
        ["projects", p, n, "assemblies"] => project(p, n).map(|r| {
            if method == Method::Post.as_str() {
                Route::CreateAssembly(r)
            } else {
                Route::ListAssemblies(r)
            }
        }),
        ["projects", p, n, "assemblies", "blobs", hash] => {
            project(p, n).zip(ContentHash::parse(hash)).map(|(r, h)| {
                if method == Method::Put.as_str() {
                    Route::UploadAssemblyBlob(r, h)
                } else {
                    Route::AssemblyBlob(r, h)
                }
            })
        }
        ["projects", p, n, "assemblies", rev] => project(p, n)
            .zip(AssemblyRev::parse(rev))
            .map(|(r, rev)| Route::AssemblyDetail(r, rev)),

        // Unified 2D + 3D Review Notes, Discipline Sign-Offs & Research Docs.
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
        ["projects", p, n, "reviews"] => match project(p, n) {
            Some(r) if method == Method::Post.as_str() => Some(Route::CreateProjectReview(r)),
            Some(r) => Some(Route::ProjectReviews(r, project_reviews_query(query)?)),
            None => None,
        },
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
        [
            "web",
            "projects",
            p,
            n,
            "boards",
            b,
            "e2ee",
            "blobs",
            hash,
            asset,
        ] => project(p, n)
            .zip(BoardSlug::parse(b))
            .zip(ContentHash::parse(hash))
            .zip(E2eeBlobAsset::parse(asset))
            .map(|(((r, b), h), a)| Route::BoardE2eeBlob(r, b, h, a)),

        // Organizations (zero `Program*` routes).
        ["orgs", org] => OrgSlug::parse(org).map(|o| {
            if method == Method::Delete.as_str() {
                Route::DeleteOrg(o)
            } else {
                Route::OrgDetail(o)
            }
        }),
        ["orgs", org, "members"] => OrgSlug::parse(org).map(Route::InviteOrgMember),
        ["orgs", org, "members", id] => OrgSlug::parse(org)
            .zip(id.parse::<u64>().ok())
            .map(|(o, id)| Route::RemoveOrgMember(o, id)),
        ["orgs", org, "policy"] => OrgSlug::parse(org).map(|o| {
            if method == Method::Put.as_str() {
                Route::UpdateOrgPolicy(o)
            } else {
                Route::OrgPolicy(o)
            }
        }),
        ["orgs", org, "files"] => OrgSlug::parse(org).map(Route::OrgFiles),
        ["orgs", org, "files", "content"] => match OrgSlug::parse(org) {
            Some(o) if method == Method::Put.as_str() => {
                Some(Route::OrgFileUpload(o, org_file_upload_query(query)?))
            }
            Some(o) if method == Method::Delete.as_str() => {
                Some(Route::OrgFileDelete(o, org_file_delete_query(query)?))
            }
            Some(o) => Some(Route::OrgFileDownload(o, org_file_download_query(query)?)),
            None => None,
        },
        ["orgs", org, "files", "history"] => match OrgSlug::parse(org) {
            Some(o) => Some(Route::OrgFileHistory(o, org_file_path_query(query)?)),
            None => None,
        },
        ["orgs", org, "files", "revert"] => OrgSlug::parse(org).map(Route::OrgFileRevert),

        ["share", p, n] => project(p, n).map(Route::Share),
        ["share", p, n, file] => project(p, n)
            .zip(ShareFile::parse(file))
            .map(|(r, f)| Route::ShareFile(r, f)),

        // Scoped revocable encrypted snapshot shares (`snapshot-v1` + `opaque-v1`, 1.16).
        ["projects", p, n, "shares"] => project(p, n).map(|r| {
            if method == Method::Post.as_str() {
                Route::CreateProjectShare(r)
            } else {
                Route::ProjectShares(r)
            }
        }),
        ["projects", p, n, "shares", id] => project(p, n)
            .zip(SnapshotId::parse(id))
            .map(|(r, id)| Route::ProjectShare(r, id)),
        ["projects", p, n, "shares", id, "assets", b, asset] => project(p, n)
            .zip(SnapshotId::parse(id))
            .zip(BoardSlug::parse(b))
            .zip(E2eeBlobAsset::parse(asset))
            .map(|(((r, id), b), a)| Route::ProjectShareAsset(r, id, b, a)),
        ["projects", p, n, "shares", id, "seal"] => project(p, n)
            .zip(SnapshotId::parse(id))
            .map(|(r, id)| Route::ProjectShareSeal(r, id)),
        ["projects", p, n, "shares", id, "pin", "start"] => project(p, n)
            .zip(SnapshotId::parse(id))
            .map(|(r, id)| Route::ProjectSharePinStart(r, id)),
        ["projects", p, n, "shares", id, "pin", "finish"] => project(p, n)
            .zip(SnapshotId::parse(id))
            .map(|(r, id)| Route::ProjectSharePinFinish(r, id)),
        ["snapshots", id] => SnapshotId::parse(id).map(Route::SnapshotInfo),
        ["snapshots", id, "manifest"] => SnapshotId::parse(id).map(Route::SnapshotManifest),
        ["snapshots", id, "assets", b, asset] => SnapshotId::parse(id)
            .zip(BoardSlug::parse(b))
            .zip(E2eeBlobAsset::parse(asset))
            .map(|((id, b), a)| Route::SnapshotAsset(id, b, a)),
        ["snapshots", id, "pin", "start"] => SnapshotId::parse(id).map(Route::SnapshotPinStart),
        ["snapshots", id, "pin", "finish"] => SnapshotId::parse(id).map(Route::SnapshotPinFinish),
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

/// Optional `?format=json|csv&assembly_rev=N` query on rolled-up project BOM.
fn project_bom_query(query: &str) -> std::result::Result<ProjectBomQuery, Refused> {
    let mut out = ProjectBomQuery::default();
    for (name, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        match name {
            "format" => {
                out.format = BomFormat::parse(value)
                    .ok_or_else(|| Refused::Invalid("format must be json or csv".into()))?;
            }
            "assembly_rev" => {
                let rev = value
                    .parse::<u64>()
                    .ok()
                    .filter(|&n| n >= 1)
                    .ok_or_else(|| {
                        Refused::Invalid("assembly_rev must be a positive integer".into())
                    })?;
                out.assembly_rev = Some(rev);
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Required `?from={sha256}&to={sha256}` query on board 4-way diff.
fn board_diff_query(query: &str) -> std::result::Result<BoardDiffQuery, Refused> {
    let mut from = None;
    let mut to = None;
    for (name, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        match name {
            "from" => {
                from = Some(ContentHash::parse(value).ok_or_else(|| {
                    Refused::Invalid("from must be a 64-character lower-case SHA-256 hex".into())
                })?);
            }
            "to" => {
                to = Some(ContentHash::parse(value).ok_or_else(|| {
                    Refused::Invalid("to must be a 64-character lower-case SHA-256 hex".into())
                })?);
            }
            _ => {}
        }
    }
    match (from, to) {
        (Some(from), Some(to)) => Ok(BoardDiffQuery { from, to }),
        _ => Err(Refused::Invalid(
            "board diff requires both from and to revision SHA-256 parameters".into(),
        )),
    }
}

/// Optional `?board=&revision_sha=&assembly_rev=` query on project reviews.
fn project_reviews_query(query: &str) -> std::result::Result<ProjectReviewsQuery, Refused> {
    let mut out = ProjectReviewsQuery::default();
    for (name, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        match name {
            "board" => {
                out.board =
                    Some(BoardSlug::parse(value).ok_or_else(|| {
                        Refused::Invalid("board must be a valid board slug".into())
                    })?);
            }
            "revision_sha" => {
                out.revision_sha = Some(ContentHash::parse(value).ok_or_else(|| {
                    Refused::Invalid(
                        "revision_sha must be a 64-character lower-case SHA-256 hex".into(),
                    )
                })?);
            }
            "assembly_rev" => {
                let rev = value
                    .parse::<u64>()
                    .ok()
                    .filter(|&n| n >= 1)
                    .ok_or_else(|| {
                        Refused::Invalid("assembly_rev must be a positive integer".into())
                    })?;
                out.assembly_rev = Some(rev);
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Public showcase query: pagination (`limit`, `offset`), optional `sort`,
/// and optional `featured` boolean filter (1.14).
fn public_projects_query(query: &str) -> std::result::Result<PublicProjectsQuery, Refused> {
    let page = page(query)?;
    let mut sort = ProjectSort::default();
    let mut featured = false;
    for (name, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        match name {
            "sort" => {
                sort = ProjectSort::parse(value).ok_or_else(|| {
                    Refused::Invalid("sort must be updated, remixes, or featured".into())
                })?;
            }
            "featured" => {
                featured = match value {
                    "true" => true,
                    "false" => false,
                    _ => return Err(Refused::Invalid("featured must be true or false".into())),
                };
            }
            _ => {}
        }
    }
    Ok(PublicProjectsQuery {
        page,
        sort,
        featured,
    })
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

/// Required `?path=<rel>` query on org file history.
fn org_file_path_query(query: &str) -> std::result::Result<OrgFilePath, Refused> {
    let mut path = None;
    for (name, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        if name == "path" {
            let decoded = percent_decode(value)
                .ok_or_else(|| Refused::Invalid("path is not valid UTF-8".into()))?;
            path = Some(OrgFilePath::parse(&decoded).map_err(Refused::Invalid)?);
        }
    }
    path.ok_or_else(|| Refused::Invalid("missing required path query parameter".into()))
}

/// `?path=<rel>&expected_rev=<opt>&message=<opt>&mime_type=<opt>` query on org file upload.
fn org_file_upload_query(query: &str) -> std::result::Result<OrgFileUploadQuery, Refused> {
    let mut path = None;
    let mut expected_rev = None;
    let mut message = None;
    let mut mime_type = None;
    for (name, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        match name {
            "path" => {
                let decoded = percent_decode(value)
                    .ok_or_else(|| Refused::Invalid("path is not valid UTF-8".into()))?;
                path = Some(OrgFilePath::parse(&decoded).map_err(Refused::Invalid)?);
            }
            "expected_rev" => {
                let rev = value.parse::<u32>().map_err(|_| {
                    Refused::Invalid("expected_rev must be a non-negative integer".into())
                })?;
                expected_rev = Some(rev);
            }
            "message" => {
                let decoded = percent_decode(value)
                    .ok_or_else(|| Refused::Invalid("message is not valid UTF-8".into()))?;
                if decoded.len() > MAX_ORG_FILE_MESSAGE_BYTES {
                    return Err(Refused::Invalid(format!(
                        "message exceeds {MAX_ORG_FILE_MESSAGE_BYTES} bytes"
                    )));
                }
                if decoded.chars().any(char::is_control) {
                    return Err(Refused::Invalid(
                        "message must not contain control characters".into(),
                    ));
                }
                message = Some(decoded);
            }
            "mime_type" => {
                let decoded = percent_decode(value)
                    .ok_or_else(|| Refused::Invalid("mime_type is not valid UTF-8".into()))?;
                if decoded.is_empty()
                    || decoded.len() > MAX_MEDIA_TYPE
                    || decoded.chars().any(char::is_control)
                {
                    return Err(Refused::Invalid("mime_type is invalid".into()));
                }
                mime_type = Some(decoded);
            }
            _ => {}
        }
    }
    let path =
        path.ok_or_else(|| Refused::Invalid("missing required path query parameter".into()))?;
    Ok(OrgFileUploadQuery {
        path,
        expected_rev,
        message,
        mime_type,
    })
}

/// `?path=<rel>&rev=<opt>` query on org file download.
fn org_file_download_query(query: &str) -> std::result::Result<OrgFileDownloadQuery, Refused> {
    let mut path = None;
    let mut rev = None;
    for (name, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        match name {
            "path" => {
                let decoded = percent_decode(value)
                    .ok_or_else(|| Refused::Invalid("path is not valid UTF-8".into()))?;
                path = Some(OrgFilePath::parse(&decoded).map_err(Refused::Invalid)?);
            }
            "rev" => {
                let n = value
                    .parse::<u32>()
                    .ok()
                    .filter(|&n| n >= 1)
                    .ok_or_else(|| Refused::Invalid("rev must be a positive integer".into()))?;
                rev = Some(n);
            }
            _ => {}
        }
    }
    let path =
        path.ok_or_else(|| Refused::Invalid("missing required path query parameter".into()))?;
    Ok(OrgFileDownloadQuery { path, rev })
}

/// `?path=<rel>&expected_rev=<opt>&message=<opt>` query on org file delete.
fn org_file_delete_query(query: &str) -> std::result::Result<OrgFileDeleteQuery, Refused> {
    let mut path = None;
    let mut expected_rev = None;
    let mut message = None;
    for (name, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        match name {
            "path" => {
                let decoded = percent_decode(value)
                    .ok_or_else(|| Refused::Invalid("path is not valid UTF-8".into()))?;
                path = Some(OrgFilePath::parse(&decoded).map_err(Refused::Invalid)?);
            }
            "expected_rev" => {
                let rev = value.parse::<u32>().map_err(|_| {
                    Refused::Invalid("expected_rev must be a non-negative integer".into())
                })?;
                expected_rev = Some(rev);
            }
            "message" => {
                let decoded = percent_decode(value)
                    .ok_or_else(|| Refused::Invalid("message is not valid UTF-8".into()))?;
                if decoded.len() > MAX_ORG_FILE_MESSAGE_BYTES {
                    return Err(Refused::Invalid(format!(
                        "message exceeds {MAX_ORG_FILE_MESSAGE_BYTES} bytes"
                    )));
                }
                if decoded.chars().any(char::is_control) {
                    return Err(Refused::Invalid(
                        "message must not contain control characters".into(),
                    ));
                }
                message = Some(decoded);
            }
            _ => {}
        }
    }
    let path =
        path.ok_or_else(|| Refused::Invalid("missing required path query parameter".into()))?;
    Ok(OrgFileDeleteQuery {
        path,
        expected_rev,
        message,
    })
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
