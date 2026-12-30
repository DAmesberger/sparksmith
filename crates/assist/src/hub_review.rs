//! Phase B Board Review Workspace & AI Privacy Mode HTTP client
//! (`sparksmith-hub-contract` 1.8).
//!
//! Offline-first & zero-account invariant:
//! - [`HubReviewClient::from_keychain_optional`] silently returns `None` when
//!   signed out or unconfigured.
//! - Convenience `*_or_offline` / `*_or_empty` methods silently degrade when
//!   offline or signed out, never prompting for sign-in or blocking local work.
use crate::http::{Agents, Next, Silence};
use crate::model::Endpoint;
use crate::model::keys::Secret;
use serde::de::DeserializeOwned;
use sparksmith_hub_contract::ids::{BoardSlug, ContentHash};
use sparksmith_hub_contract::limits::{MAX_DOC_ASSET_BYTES, MAX_RESEARCH_DOC_BYTES};
use sparksmith_hub_contract::project::ProjectRef;
use sparksmith_hub_contract::route::{Method, Route};
use sparksmith_hub_contract::status::{ErrorBody, codes};
use std::time::Duration;

pub use sparksmith_hub_contract::ai::{
    AccountAiPreferences, AiPrivacyMode, ProjectAiPreferences, UpdateAccountAiPreferences,
    UpdateProjectAiPreferences,
};
pub use sparksmith_hub_contract::documents::GeneratorBundleReply;
pub use sparksmith_hub_contract::feedback::{
    CreateFeedbackIssueRequest, FeedbackCategory, FeedbackEntryPoint, FeedbackIssueReceipt,
};
pub use sparksmith_hub_contract::issues::{
    CreatePartIssueRequest, PartIssueCategory, PartIssueList, PartIssueSummary,
};
pub use sparksmith_hub_contract::publish::{EntryId, EntryRef, Page};
pub use sparksmith_hub_contract::review::{
    CreateNoteReplyRequest, CreateNoteRequest, CreateReviewRequest, DeleteDocQuery, DocAsset,
    DocAssetReply, DocPrecondition, DocSlug, DocWriteCondition, NoteReply, NoteReplyEnvelope,
    NoteSeverity, NoteStatus, NoteStatusFilter, NoteStatusReply, NoteView, ProjectNote,
    ProjectNoteReply, ProjectNotesReply, ProjectReview, ProjectReviewReply, ProjectReviewsQuery,
    ProjectReviewsReply, ResearchDoc, ResearchDocReply, ResearchDocSummary, ResearchDocsReply,
    ReviewDecision, ReviewDiscipline, UpdateNoteStatusRequest, UpsertDocRequest,
    WorkspaceReviewCounts, WorkspaceRole, WorkspaceSummary,
};

/// Default silence timeout for Hub workspace/review/org HTTP requests.
pub const DEFAULT_HUB_TIMEOUT: Duration = Duration::from_secs(30);

/// Errors returned by Hub Phase B/C and AI privacy mode routes.
#[derive(Debug, thiserror::Error)]
pub enum HubError {
    #[error("{0}")]
    Config(String),
    #[error("Not signed in to {0}.")]
    NotSignedIn(String),
    #[error("{message}")]
    Api {
        status: u16,
        code: Option<String>,
        message: String,
    },
    #[error("{0}")]
    Http(String),
}

impl HubError {
    /// Wire error code if the server returned a structured error body.
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Api { code, .. } => code.as_deref(),
            _ => None,
        }
    }

    /// True when the server refused a write because the caller only holds
    /// `Reviewer` or `Viewer` permissions (`403 collab.read_only`).
    pub fn is_read_only(&self) -> bool {
        matches!(
            self,
            Self::Api {
                status: 403,
                code: Some(c),
                ..
            } if c == codes::COLLAB_READ_ONLY
        )
    }

    /// True when the server returned a `409 org_files.conflict` CAS mismatch.
    pub fn is_org_files_conflict(&self) -> bool {
        matches!(
            self,
            Self::Api {
                status: 409,
                code: Some(c),
                ..
            } if c == codes::ORG_FILES_CONFLICT
        )
    }

    /// True when the server refused a research doc write or delete due to an
    /// optimistic concurrency mismatch (`409 doc.conflict`).
    pub fn is_doc_conflict(&self) -> bool {
        matches!(
            self,
            Self::Api {
                status: 409,
                code: Some(c),
                ..
            } if c == codes::DOC_CONFLICT
        )
    }

    /// True when the server refused a `create_only` research doc write because
    /// the slug already exists (`409 doc.slug_exists`).
    pub fn is_doc_slug_exists(&self) -> bool {
        matches!(
            self,
            Self::Api {
                status: 409,
                code: Some(c),
                ..
            } if c == codes::DOC_SLUG_EXISTS
        )
    }
}

/// Shared authenticated HTTP transport used by [`HubReviewClient`] and
/// [`crate::hub_org::HubOrgClient`].
#[derive(Clone)]
pub(crate) struct HubTransport {
    endpoint: Endpoint,
    token: Secret,
    timeout: Duration,
}

impl HubTransport {
    pub(crate) fn from_keychain(registry_url: &str) -> Result<Self, HubError> {
        let token = crate::model::keys::account_token_get(registry_url)
            .map_err(|e| HubError::Config(e.to_string()))?
            .ok_or_else(|| HubError::NotSignedIn(registry_url.to_owned()))?;
        Self::new(registry_url, token)
    }

    pub(crate) fn from_keychain_optional(registry_url: &str) -> Option<Self> {
        if registry_url.trim().is_empty() {
            return None;
        }
        Self::from_keychain(registry_url).ok()
    }

    pub(crate) fn new(registry_url: &str, token: Secret) -> Result<Self, HubError> {
        let endpoint =
            Endpoint::parse(registry_url).map_err(|e| HubError::Config(e.to_string()))?;
        endpoint
            .check_key_allowed()
            .map_err(|e| HubError::Config(e.to_string()))?;
        Ok(Self {
            endpoint,
            token,
            timeout: DEFAULT_HUB_TIMEOUT,
        })
    }

    pub(crate) fn base_url(&self) -> &str {
        self.endpoint.base()
    }

    pub(crate) fn json<T: DeserializeOwned>(
        &self,
        route: &Route,
        body: Option<&[u8]>,
    ) -> Result<T, HubError> {
        let raw = self.request(route, body.map(|b| (b, "application/json")), &[])?;
        sparksmith_hub_contract::decode_reply(route, &raw)
            .map_err(|e| HubError::Http(format!("invalid reply for {}: {e}", route.path())))
    }

    /// Perform a conditional `GET` request with an optional `If-None-Match`
    /// header; returns `Ok(None)` on `304 Not Modified` and `Ok(Some(T))` on
    /// `2xx`. Redirects (`300..400` other than `304`) remain refused.
    pub(crate) fn json_conditional<T: DeserializeOwned>(
        &self,
        route: &Route,
        if_none_match: Option<&str>,
    ) -> Result<Option<T>, HubError> {
        let headers: Vec<(&str, &str)> = if_none_match
            .map(|etag| vec![("if-none-match", etag)])
            .unwrap_or_default();
        let target = route.target();
        let maybe_raw = self.request_raw_conditional(
            route.method(),
            &target,
            None,
            &headers,
            route.max_reply(),
            true,
        )?;
        match maybe_raw {
            None => Ok(None),
            Some(raw) => sparksmith_hub_contract::decode_reply(route, &raw)
                .map(Some)
                .map_err(|e| HubError::Http(format!("invalid reply for {}: {e}", route.path()))),
        }
    }

    pub(crate) fn request(
        &self,
        route: &Route,
        body: Option<(&[u8], &str)>,
        extra_headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, HubError> {
        if let Some((bytes, _)) = body {
            let max_req = route.max_request();
            if max_req > 0 && (bytes.len() as u64) > max_req {
                return Err(HubError::Config(format!(
                    "request body ({} bytes) exceeds limit ({max_req} bytes) for {}",
                    bytes.len(),
                    route.path()
                )));
            }
        }
        let target = route.target();
        self.request_raw(
            route.method(),
            &target,
            body,
            extra_headers,
            route.max_reply(),
        )
    }

    pub(crate) fn request_raw(
        &self,
        method: Method,
        target: &str,
        body: Option<(&[u8], &str)>,
        extra_headers: &[(&str, &str)],
        limit: u64,
    ) -> Result<Vec<u8>, HubError> {
        self.request_raw_conditional(method, target, body, extra_headers, limit, false)
            .map(|opt| opt.unwrap_or_default())
    }

    fn request_raw_conditional(
        &self,
        method: Method,
        target: &str,
        body: Option<(&[u8], &str)>,
        extra_headers: &[(&str, &str)],
        limit: u64,
        allow_not_modified: bool,
    ) -> Result<Option<Vec<u8>>, HubError> {
        let url = format!("{}{target}", self.endpoint.base());
        let agents = Agents::new(self.endpoint.is_loopback());
        let bearer = format!("Bearer {}", self.token.expose());
        let token_clean = self.token.clone();
        let payload = body.map(|(b, ct)| (b.to_vec(), ct.to_owned()));
        let headers: Vec<(String, String)> = extra_headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let silence = Silence {
            after: Some(self.timeout),
            set_in: "Sparksmith Hub",
        };
        let running = agents
            .start(move |agent, said| {
                let res = send_once(
                    agent,
                    method,
                    &url,
                    &bearer,
                    &token_clean,
                    payload.as_ref().map(|(b, ct)| (b.as_slice(), ct.as_str())),
                    &headers,
                    limit,
                    silence,
                    allow_not_modified,
                );
                let _ = said.send(res);
            })
            .map_err(HubError::Http)?;
        match running.next() {
            Next::Step(res) => {
                running.done();
                res
            }
            Next::Cancelled => Err(HubError::Http("Hub request was cancelled".into())),
            Next::Gone => Err(HubError::Http("Hub request ended without a reply".into())),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn send_once(
    agent: &ureq::Agent,
    method: Method,
    url: &str,
    bearer: &str,
    token: &Secret,
    body: Option<(&[u8], &str)>,
    extra_headers: &[(String, String)],
    limit: u64,
    silence: Silence,
    allow_not_modified: bool,
) -> Result<Option<Vec<u8>>, HubError> {
    let after = silence.after;
    let map_err = |e: ureq::Error| {
        if crate::http::silent(&e) {
            HubError::Http(silence.why("Sparksmith Hub"))
        } else {
            HubError::Http(token.redact(&e.to_string()))
        }
    };
    let mut response = match method {
        Method::Get => {
            let mut req = agent
                .get(url)
                .config()
                .timeout_per_read(after)
                .timeout_connect(after)
                .timeout_resolve(after)
                .build()
                .header("authorization", bearer);
            for (k, v) in extra_headers {
                req = req.header(k.as_str(), v.as_str());
            }
            req.call().map_err(map_err)?
        }
        Method::Delete => {
            let mut req = agent
                .delete(url)
                .config()
                .timeout_per_read(after)
                .timeout_connect(after)
                .timeout_resolve(after)
                .build()
                .header("authorization", bearer);
            for (k, v) in extra_headers {
                req = req.header(k.as_str(), v.as_str());
            }
            req.call().map_err(map_err)?
        }
        Method::Post => {
            let (bytes, ct) = body.unwrap_or((&[], "application/json"));
            let mut req = agent
                .post(url)
                .config()
                .timeout_per_read(after)
                .timeout_connect(after)
                .timeout_resolve(after)
                .build()
                .header("authorization", bearer)
                .header("content-type", ct);
            for (k, v) in extra_headers {
                req = req.header(k.as_str(), v.as_str());
            }
            req.send(bytes).map_err(map_err)?
        }
        Method::Put => {
            let (bytes, ct) = body.unwrap_or((&[], "application/json"));
            let mut req = agent
                .put(url)
                .config()
                .timeout_per_read(after)
                .timeout_connect(after)
                .timeout_resolve(after)
                .build()
                .header("authorization", bearer)
                .header("content-type", ct);
            for (k, v) in extra_headers {
                req = req.header(k.as_str(), v.as_str());
            }
            req.send(bytes).map_err(map_err)?
        }
        Method::Patch => {
            let (bytes, ct) = body.unwrap_or((&[], "application/json"));
            let mut req = agent
                .patch(url)
                .config()
                .timeout_per_read(after)
                .timeout_connect(after)
                .timeout_resolve(after)
                .build()
                .header("authorization", bearer)
                .header("content-type", ct);
            for (k, v) in extra_headers {
                req = req.header(k.as_str(), v.as_str());
            }
            req.send(bytes).map_err(map_err)?
        }
    };
    let status = response.status().as_u16();
    if allow_not_modified && status == 304 {
        return Ok(None);
    }
    if (300..400).contains(&status) {
        return Err(HubError::Api {
            status,
            code: None,
            message: "Sparksmith Hub redirected the request".into(),
        });
    }
    if status == 204 {
        return Ok(Some(Vec::new()));
    }
    let read_limit = limit.max(64 * 1024);
    let raw = response
        .body_mut()
        .with_config()
        .limit(read_limit)
        .read_to_vec()
        .map_err(|e| HubError::Http(token.redact(&e.to_string())))?;
    if status >= 400 {
        let parsed = ErrorBody::read(&raw);
        let code = (!parsed.error.code.is_empty()).then_some(parsed.error.code);
        let message = parsed
            .error
            .message
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| format!("Hub returned HTTP {status}"));
        return Err(HubError::Api {
            status,
            code,
            message,
        });
    }
    Ok(Some(raw))
}

/// Synchronous HTTP client for Phase B Board Review Workspace & AI Privacy Mode
/// routes on `hub.sparksmith.io`.
#[derive(Clone)]
pub struct HubReviewClient {
    transport: HubTransport,
}

impl HubReviewClient {
    /// Construct a client using the OS keychain bearer token for `registry_url`.
    pub fn from_keychain(registry_url: &str) -> Result<Self, HubError> {
        Ok(Self {
            transport: HubTransport::from_keychain(registry_url)?,
        })
    }

    /// Offline-first constructor: returns `None` silently when unsigned-in or
    /// unconfigured.
    pub fn from_keychain_optional(registry_url: &str) -> Option<Self> {
        HubTransport::from_keychain_optional(registry_url).map(|transport| Self { transport })
    }

    /// Construct a client with an explicit bearer token (for CLI / tests).
    pub fn new(registry_url: &str, token: Secret) -> Result<Self, HubError> {
        Ok(Self {
            transport: HubTransport::new(registry_url, token)?,
        })
    }

    pub fn base_url(&self) -> &str {
        self.transport.base_url()
    }

    // --- Phase B: Workspace Summary ---

    /// `GET /v1/projects/{publisher}/{project}/workspace`
    pub fn fetch_workspace(&self, project: &ProjectRef) -> Result<WorkspaceSummary, HubError> {
        let route = Route::ProjectWorkspace(project.clone());
        self.transport.json(&route, None)
    }

    /// Offline-safe wrapper: silently returns `None` on network/auth failure.
    pub fn fetch_workspace_or_offline(&self, project: &ProjectRef) -> Option<WorkspaceSummary> {
        self.fetch_workspace(project).ok()
    }

    // --- Phase B: Spatial & General Board Review Notes ---

    /// `GET /v1/projects/{publisher}/{project}/notes[?status=open|resolved|all]`
    pub fn list_notes(
        &self,
        project: &ProjectRef,
        status: Option<NoteStatusFilter>,
    ) -> Result<Vec<ProjectNote>, HubError> {
        let route = Route::ProjectNotes(project.clone(), status);
        let reply: ProjectNotesReply = self.transport.json(&route, None)?;
        Ok(reply.notes)
    }

    /// Offline-safe wrapper: silently returns an empty list on failure.
    pub fn list_notes_or_empty(
        &self,
        project: &ProjectRef,
        status: Option<NoteStatusFilter>,
    ) -> Vec<ProjectNote> {
        self.list_notes(project, status).unwrap_or_default()
    }

    /// `POST /v1/projects/{publisher}/{project}/notes` (`Reviewer+`)
    pub fn create_note(
        &self,
        project: &ProjectRef,
        req: &CreateNoteRequest,
    ) -> Result<ProjectNote, HubError> {
        let route = Route::CreateProjectNote(project.clone());
        let body = serde_json::to_vec(req)
            .map_err(|e| HubError::Config(format!("cannot encode note request: {e}")))?;
        let reply: ProjectNoteReply = self.transport.json(&route, Some(&body))?;
        Ok(reply.note)
    }

    /// `POST /v1/projects/{publisher}/{project}/notes/{id}/replies` (`Reviewer+`)
    pub fn create_reply(
        &self,
        project: &ProjectRef,
        note_id: u64,
        body_text: &str,
    ) -> Result<NoteReply, HubError> {
        let route = Route::CreateNoteReply(project.clone(), note_id);
        let body = serde_json::to_vec(&CreateNoteReplyRequest {
            body: body_text.to_owned(),
        })
        .map_err(|e| HubError::Config(format!("cannot encode reply request: {e}")))?;
        let reply: NoteReplyEnvelope = self.transport.json(&route, Some(&body))?;
        Ok(reply.reply)
    }

    /// `POST /v1/projects/{publisher}/{project}/notes/{id}/status` (`Reviewer+`)
    pub fn set_note_status(
        &self,
        project: &ProjectRef,
        note_id: u64,
        status: NoteStatus,
    ) -> Result<NoteStatusReply, HubError> {
        let route = Route::UpdateNoteStatus(project.clone(), note_id);
        let body = serde_json::to_vec(&UpdateNoteStatusRequest { status })
            .map_err(|e| HubError::Config(format!("cannot encode status request: {e}")))?;
        self.transport.json(&route, Some(&body))
    }

    /// `DELETE /v1/projects/{publisher}/{project}/notes/{id}` (author or `Admin+`)
    pub fn delete_note(&self, project: &ProjectRef, note_id: u64) -> Result<(), HubError> {
        let route = Route::DeleteProjectNote(project.clone(), note_id);
        let _ = self.transport.request(&route, None, &[])?;
        Ok(())
    }

    // --- Unified Discipline Sign-Offs (1.12) ---

    /// `GET /v1/projects/{publisher}/{project}/reviews[?board=&revision_sha=&assembly_rev=]`
    pub fn list_project_reviews(
        &self,
        project: &ProjectRef,
        query: ProjectReviewsQuery,
    ) -> Result<ProjectReviewsReply, HubError> {
        let route = Route::ProjectReviews(project.clone(), query);
        self.transport.json(&route, None)
    }

    /// `GET /v1/projects/{publisher}/{project}/reviews?board={board}&revision_sha={sha256}`
    pub fn list_revision_reviews(
        &self,
        project: &ProjectRef,
        board: &BoardSlug,
        sha256: ContentHash,
    ) -> Result<ProjectReviewsReply, HubError> {
        self.list_project_reviews(
            project,
            ProjectReviewsQuery {
                board: Some(board.clone()),
                revision_sha: Some(sha256),
                assembly_rev: None,
            },
        )
    }

    /// `POST /v1/projects/{publisher}/{project}/reviews` (`Reviewer+`)
    pub fn create_project_review(
        &self,
        project: &ProjectRef,
        req: &CreateReviewRequest,
    ) -> Result<ProjectReview, HubError> {
        let route = Route::CreateProjectReview(project.clone());
        let body = serde_json::to_vec(req)
            .map_err(|e| HubError::Config(format!("cannot encode review request: {e}")))?;
        let reply: ProjectReviewReply = self.transport.json(&route, Some(&body))?;
        Ok(reply.review)
    }

    /// `POST /v1/projects/{publisher}/{project}/reviews` targeting an explicit
    /// `(board, revision_sha)` (`Reviewer+`). Never silently defaults `board` to `"main"`.
    pub fn create_revision_review(
        &self,
        project: &ProjectRef,
        board: &BoardSlug,
        sha256: ContentHash,
        req: &CreateReviewRequest,
    ) -> Result<ProjectReview, HubError> {
        let mut full = req.clone();
        if full.assembly_rev.is_none() {
            full.board = Some(board.clone());
            full.revision_sha = Some(sha256);
        }
        self.create_project_review(project, &full)
    }

    // --- Phase B: Markdown Research Docs & CAS Attachments ---

    /// `GET /v1/projects/{publisher}/{project}/docs`
    pub fn list_docs(&self, project: &ProjectRef) -> Result<Vec<ResearchDocSummary>, HubError> {
        let route = Route::ProjectDocs(project.clone());
        let reply: ResearchDocsReply = self.transport.json(&route, None)?;
        Ok(reply.docs)
    }

    /// `GET /v1/projects/{publisher}/{project}/docs/{slug}`
    pub fn get_doc(&self, project: &ProjectRef, slug: &DocSlug) -> Result<ResearchDoc, HubError> {
        let route = Route::ProjectDoc(project.clone(), slug.clone());
        let reply: ResearchDocReply = self.transport.json(&route, None)?;
        Ok(reply.doc)
    }

    /// `PUT /v1/projects/{publisher}/{project}/docs/{slug}` (`Editor+`, max 512 KiB)
    /// guarded by an explicit [`DocWriteCondition`] (`CreateOnly` or `ExpectedDoc`).
    pub fn upsert_doc(
        &self,
        project: &ProjectRef,
        slug: &DocSlug,
        title: &str,
        body_md: &str,
        condition: DocWriteCondition,
    ) -> Result<ResearchDoc, HubError> {
        let req = UpsertDocRequest::with_condition(title, body_md, condition);
        self.upsert_doc_request(project, slug, &req)
    }

    /// `PUT /v1/projects/{publisher}/{project}/docs/{slug}` with a validated
    /// [`UpsertDocRequest`]. Refuses unguarded writes locally before hitting the wire.
    pub fn upsert_doc_request(
        &self,
        project: &ProjectRef,
        slug: &DocSlug,
        req: &UpsertDocRequest,
    ) -> Result<ResearchDoc, HubError> {
        req.check().map_err(|e| HubError::Config(e.to_string()))?;
        let route = Route::UpsertProjectDoc(project.clone(), slug.clone());
        let body = serde_json::to_vec(req)
            .map_err(|e| HubError::Config(format!("cannot encode research doc: {e}")))?;
        if (body.len() as u64) > MAX_RESEARCH_DOC_BYTES {
            return Err(HubError::Config(format!(
                "research doc exceeds {} bytes",
                MAX_RESEARCH_DOC_BYTES
            )));
        }
        let reply: ResearchDocReply = self.transport.json(&route, Some(&body))?;
        Ok(reply.doc)
    }

    /// Create a new research document (`create_only: true`, refusing slug collisions
    /// with `409 doc.slug_exists`).
    pub fn create_doc(
        &self,
        project: &ProjectRef,
        slug: &DocSlug,
        title: &str,
        body_md: &str,
    ) -> Result<ResearchDoc, HubError> {
        self.upsert_doc(project, slug, title, body_md, DocWriteCondition::CreateOnly)
    }

    /// Update an existing research document guarded by its immutable document
    /// `expected_id`, monotonic `expected_version`, and `expected_updated_at`
    /// timestamp (refusing deleted/recreated or concurrent edits with
    /// `409 doc.conflict`).
    #[allow(clippy::too_many_arguments)]
    pub fn update_doc(
        &self,
        project: &ProjectRef,
        slug: &DocSlug,
        title: &str,
        body_md: &str,
        expected_id: u64,
        expected_version: u64,
        expected_updated_at: u64,
    ) -> Result<ResearchDoc, HubError> {
        self.upsert_doc(
            project,
            slug,
            title,
            body_md,
            DocWriteCondition::ExpectedDoc {
                id: expected_id,
                version: expected_version,
                updated_at: Some(expected_updated_at),
            },
        )
    }

    /// `DELETE /v1/projects/{publisher}/{project}/docs/{slug}?expected_id=...&expected_version=...&expected_updated_at=...`
    /// (`Editor+`) guarded by the document's immutable `id`, monotonic `version`,
    /// and `updated_at` timestamp.
    pub fn delete_doc(
        &self,
        project: &ProjectRef,
        slug: &DocSlug,
        expected_id: u64,
        expected_version: u64,
        expected_updated_at: u64,
    ) -> Result<(), HubError> {
        let route = Route::DeleteProjectDoc(project.clone(), slug.clone());
        let query = DeleteDocQuery::if_doc(expected_id, expected_version, expected_updated_at);
        query.check().map_err(|e| HubError::Config(e.to_string()))?;
        let target = query.append_to_path(&route.path());
        let _ =
            self.transport
                .request_raw(route.method(), &target, None, &[], route.max_reply())?;
        Ok(())
    }

    /// `POST /v1/projects/{publisher}/{project}/docs/{slug}/assets` (`Editor+`, max 16 MiB)
    pub fn upload_doc_asset(
        &self,
        project: &ProjectRef,
        slug: &DocSlug,
        filename: &str,
        content_type: &str,
        bytes: &[u8],
    ) -> Result<DocAsset, HubError> {
        if (bytes.len() as u64) > MAX_DOC_ASSET_BYTES {
            return Err(HubError::Config(format!(
                "attachment exceeds {} bytes",
                MAX_DOC_ASSET_BYTES
            )));
        }
        let clean_name = filename.trim();
        if clean_name.is_empty()
            || clean_name.bytes().any(|b| b < 0x20 || b == 0x7f)
            || clean_name.contains('/')
            || clean_name.contains('\\')
        {
            return Err(HubError::Config("invalid attachment filename".into()));
        }
        let route = Route::UploadProjectDocAsset(project.clone(), slug.clone());
        let raw = self.transport.request(
            &route,
            Some((bytes, content_type)),
            &[("x-filename", clean_name)],
        )?;
        let reply: DocAssetReply = sparksmith_hub_contract::decode_reply(&route, &raw)
            .map_err(|e| HubError::Http(format!("invalid asset reply: {e}")))?;
        Ok(reply.asset)
    }

    /// `GET /v1/projects/{publisher}/{project}/docs/{slug}/assets/{id}`
    pub fn download_doc_asset(
        &self,
        project: &ProjectRef,
        slug: &DocSlug,
        asset_id: u64,
    ) -> Result<Vec<u8>, HubError> {
        let route = Route::DownloadProjectDocAsset(project.clone(), slug.clone(), asset_id);
        self.transport.request(&route, None, &[])
    }

    // --- Account & Per-Project AI Privacy Mode Preferences (§2b) ---

    /// `GET /v1/account/ai/preferences`
    pub fn fetch_account_ai_preferences(&self) -> Result<AccountAiPreferences, HubError> {
        let prefs: AccountAiPreferences =
            self.transport.json(&Route::AccountAiPreferences, None)?;
        prefs
            .check()
            .map_err(|e| HubError::Http(format!("invalid AI preferences from Hub: {e}")))?;
        Ok(prefs)
    }

    /// Offline-safe wrapper returning `None` when offline or unsigned-in.
    pub fn fetch_account_ai_preferences_or_offline(&self) -> Option<AccountAiPreferences> {
        self.fetch_account_ai_preferences().ok()
    }

    /// `PUT /v1/account/ai/preferences`
    pub fn update_account_ai_preferences(
        &self,
        ai_mode: AiPrivacyMode,
    ) -> Result<AccountAiPreferences, HubError> {
        let route = Route::UpdateAccountAiPreferences;
        let body = serde_json::to_vec(&UpdateAccountAiPreferences { ai_mode })
            .map_err(|e| HubError::Config(format!("cannot encode AI preferences: {e}")))?;
        let prefs: AccountAiPreferences = self.transport.json(&route, Some(&body))?;
        prefs
            .check()
            .map_err(|e| HubError::Http(format!("invalid AI preferences from Hub: {e}")))?;
        Ok(prefs)
    }

    /// `GET /v1/projects/{publisher}/{project}/ai/preferences`
    pub fn fetch_project_ai_preferences(
        &self,
        project: &ProjectRef,
    ) -> Result<ProjectAiPreferences, HubError> {
        let route = Route::ProjectAiPreferences(project.clone());
        self.transport.json(&route, None)
    }

    /// Offline-safe wrapper returning `None` when offline or unsigned-in.
    pub fn fetch_project_ai_preferences_or_offline(
        &self,
        project: &ProjectRef,
    ) -> Option<ProjectAiPreferences> {
        self.fetch_project_ai_preferences(project).ok()
    }

    /// `PUT /v1/projects/{publisher}/{project}/ai/preferences` (`Admin+`)
    pub fn update_project_ai_preferences(
        &self,
        project: &ProjectRef,
        ai_mode: Option<AiPrivacyMode>,
    ) -> Result<ProjectAiPreferences, HubError> {
        let route = Route::UpdateProjectAiPreferences(project.clone());
        let body = serde_json::to_vec(&UpdateProjectAiPreferences { ai_mode })
            .map_err(|e| HubError::Config(format!("cannot encode project AI preferences: {e}")))?;
        self.transport.json(&route, Some(&body))
    }

    // --- Part Issues & Out-of-Sync WASM Generator Bundles (1.10) ---

    /// `POST /v1/entries/{publisher}/{name}/issues` (signed-in users only).
    pub fn report_part_issue(
        &self,
        entry_id: &EntryId,
        request: &CreatePartIssueRequest,
    ) -> Result<PartIssueSummary, HubError> {
        request
            .check()
            .map_err(|e| HubError::Config(e.to_string()))?;
        let route = Route::CreateEntryIssue(entry_id.clone());
        let body = serde_json::to_vec(request)
            .map_err(|e| HubError::Config(format!("cannot encode part issue: {e}")))?;
        self.transport.json(&route, Some(&body))
    }

    /// `GET /v1/entries/{publisher}/{name}/issues`
    pub fn list_part_issues(
        &self,
        entry_id: &EntryId,
        page: Page,
    ) -> Result<PartIssueList, HubError> {
        let route = Route::EntryIssues(entry_id.clone(), page);
        self.transport.json(&route, None)
    }

    /// `GET /v1/entries/{publisher}/{name}/{version}/generator`
    pub fn fetch_generator_bundle(
        &self,
        entry: &EntryRef,
    ) -> Result<GeneratorBundleReply, HubError> {
        let route = Route::GeneratorBundle(entry.clone());
        self.transport.json(&route, None)
    }
}

/// Submit a part issue against `POST /v1/entries/{publisher}/{name}/issues`,
/// returning a clear message if the caller is signed out.
pub fn submit_part_issue(
    registry_url: &str,
    token: Option<Secret>,
    entry_id: &EntryId,
    request: &CreatePartIssueRequest,
) -> Result<PartIssueSummary, String> {
    request.check().map_err(|e| e.to_string())?;
    let Some(token) = token else {
        return Err("Sign in on hub.sparksmith.io to report a part issue.".to_owned());
    };
    let client = HubReviewClient::new(registry_url, token).map_err(|e| e.to_string())?;
    client
        .report_part_issue(entry_id, request)
        .map_err(|e| e.to_string())
}

/// Submit an in-app feedback / bug report against `POST /v1/feedback/issues`
/// (`Auth::WhenSignedIn`, contract 1.11).
///
/// Attaches `Authorization: Bearer <token>` only when `token.is_some()`; when
/// signed out (`token.is_none()`), submits anonymously under Hub per-IP rate
/// limits. Maps HTTP `429` cleanly to an actionable message.
pub fn submit_feedback_issue(
    registry_url: &str,
    token: Option<Secret>,
    req: &CreateFeedbackIssueRequest,
) -> Result<FeedbackIssueReceipt, String> {
    req.check().map_err(|e| e.to_string())?;
    let endpoint = Endpoint::parse(registry_url).map_err(|e| e.to_string())?;
    if token.is_some() {
        endpoint.check_key_allowed().map_err(|e| e.to_string())?;
    }
    let route = Route::CreateFeedbackIssue;
    let body =
        serde_json::to_vec(req).map_err(|e| format!("cannot encode feedback report: {e}"))?;
    let max_req = route.max_request();
    if max_req > 0 && (body.len() as u64) > max_req {
        return Err(format!(
            "feedback report ({} bytes) exceeds maximum size ({max_req} bytes)",
            body.len()
        ));
    }

    let clean_ver: String = req
        .app_version
        .chars()
        .filter(|c| !c.is_control() && *c != ' ')
        .take(64)
        .collect();
    let client_header = if clean_ver.is_empty() {
        "desktop/unknown".to_owned()
    } else {
        format!("desktop/{clean_ver}")
    };

    let url = format!("{}{}", endpoint.base(), route.target());
    let agents = Agents::new(endpoint.is_loopback());
    let is_anonymous = token.is_none();
    let limit = route.max_reply();
    let silence = Silence {
        after: Some(DEFAULT_HUB_TIMEOUT),
        set_in: "Sparksmith Hub",
    };

    let running = agents
        .start(move |agent, said| {
            let res = send_feedback_once(
                agent,
                &url,
                token.as_ref(),
                &client_header,
                &body,
                limit,
                silence,
            );
            let _ = said.send(res);
        })
        .map_err(|e| e.to_string())?;

    let raw = match running.next() {
        Next::Step(res) => {
            running.done();
            res
        }
        Next::Cancelled => Err(HubError::Http("Feedback submission was cancelled".into())),
        Next::Gone => Err(HubError::Http(
            "Feedback submission ended without a reply".into(),
        )),
    }
    .map_err(|err| format_feedback_error(err, is_anonymous))?;

    sparksmith_hub_contract::decode_reply(&route, &raw)
        .map_err(|e| format!("invalid reply from Sparksmith Hub: {e}"))
}

fn format_feedback_error(err: HubError, is_anonymous: bool) -> String {
    match err {
        HubError::Api {
            status: 429,
            message,
            ..
        } => {
            if is_anonymous {
                "Anonymous report limit reached — sign in to Sparksmith Hub for higher limits, or use Copy Markdown / Save .zip offline.".to_owned()
            } else if message.trim().is_empty() || message.starts_with("Hub returned HTTP") {
                "Report rate limit reached — please wait before submitting again, or use Copy Markdown / Save .zip offline.".to_owned()
            } else {
                format!("{message} You can also use Copy Markdown or Save .zip offline.")
            }
        }
        other => other.to_string(),
    }
}

fn send_feedback_once(
    agent: &ureq::Agent,
    url: &str,
    token: Option<&Secret>,
    client_header: &str,
    body: &[u8],
    limit: u64,
    silence: Silence,
) -> Result<Vec<u8>, HubError> {
    let after = silence.after;
    let redact = |text: &str| match token {
        Some(secret) => secret.redact(text),
        None => text.to_owned(),
    };
    let map_err = |e: ureq::Error| {
        if crate::http::silent(&e) {
            HubError::Http(silence.why("Sparksmith Hub"))
        } else {
            HubError::Http(redact(&e.to_string()))
        }
    };
    let mut req = agent
        .post(url)
        .config()
        .timeout_per_read(after)
        .timeout_connect(after)
        .timeout_resolve(after)
        .build()
        .header("content-type", "application/json")
        .header("x-sparksmith-client", client_header);
    if let Some(secret) = token {
        req = req.header("authorization", &format!("Bearer {}", secret.expose()));
    }
    let mut response = req.send(body).map_err(map_err)?;
    let status = response.status().as_u16();
    if (300..400).contains(&status) {
        return Err(HubError::Api {
            status,
            code: None,
            message: "Sparksmith Hub redirected the request".into(),
        });
    }
    let read_limit = limit.max(64 * 1024);
    let raw = response
        .body_mut()
        .with_config()
        .limit(read_limit)
        .read_to_vec()
        .map_err(|e| HubError::Http(redact(&e.to_string())))?;
    if status >= 400 {
        let parsed = ErrorBody::read(&raw);
        let code = (!parsed.error.code.is_empty()).then_some(parsed.error.code);
        let message = parsed
            .error
            .message
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| format!("Hub returned HTTP {status}"));
        return Err(HubError::Api {
            status,
            code,
            message,
        });
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::test_server::{WAIT, accept_within};
    use sparksmith_hub_contract::publish::{EntryName, PublisherSlug};
    use std::io::{Read, Write};
    use std::net::TcpListener;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const SAMPLE_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn sample_project() -> Result<ProjectRef, Box<dyn std::error::Error>> {
        Ok(ProjectRef {
            publisher: PublisherSlug::parse("acme").ok_or("publisher")?,
            project: EntryName::parse("flight-ctrl").ok_or("project")?,
        })
    }

    #[derive(Debug)]
    struct RecordedRequest {
        method: String,
        target: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    #[allow(clippy::type_complexity)]
    fn run_mock_server(
        responses: Vec<(u16, &'static str, Vec<u8>)>,
    ) -> Result<(String, std::thread::JoinHandle<Vec<RecordedRequest>>), Box<dyn std::error::Error>>
    {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let base = format!("http://{addr}");
        let handle = std::thread::spawn(move || {
            let mut recorded = Vec::new();
            for (status, content_type, body) in responses {
                let Some(mut stream) = accept_within(&listener, WAIT) else {
                    break;
                };
                if let Some(req) = read_http_request(&mut stream) {
                    recorded.push(req);
                }
                let reason = match status {
                    200 => "OK",
                    204 => "No Content",
                    403 => "Forbidden",
                    _ => "Error",
                };
                let head = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                if !body.is_empty() {
                    let _ = stream.write_all(&body);
                }
                let _ = stream.flush();
            }
            recorded
        });
        Ok((base, handle))
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> Option<RecordedRequest> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let head_str = String::from_utf8_lossy(&buf[..header_end]);
        let mut lines = head_str.split("\r\n");
        let first = lines.next()?;
        let mut parts = first.split_whitespace();
        let method = parts.next()?.to_owned();
        let target = parts.next()?.to_owned();
        let mut headers = Vec::new();
        let mut content_len = 0usize;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim().to_owned();
                if key == "content-length" {
                    content_len = val.parse().unwrap_or(0);
                }
                headers.push((key, val));
            }
        }
        let mut body = buf[header_end..].to_vec();
        while body.len() < content_len {
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(content_len);
        Some(RecordedRequest {
            method,
            target,
            headers,
            body,
        })
    }

    #[test]
    fn phase_b_workspace_notes_reviews_docs_and_assets_wire_exact() -> TestResult {
        let workspace_json = format!(
            r#"{{
              "project": {{ "publisher": "acme", "project": "flight-ctrl" }},
              "visibility": "private",
              "licence": "MIT",
              "role": "owner",
              "latest": {{ "revision": {{ "sha256": "{SAMPLE_SHA}", "parent": null, "bytes": 1234, "uploaded_at": 1765200000 }}, "machine": "bench" }},
              "revisions": 4,
              "open_notes": 2,
              "total_notes": 5,
              "docs": 1,
              "latest_reviews": {{ "approved": 1, "changes_requested": 0 }}
            }}"#
        );
        let note_json = format!(
            r#"{{
              "id": 1,
              "revision_sha": "{SAMPLE_SHA}",
              "view": "layout",
              "x_nm": 12500000,
              "y_nm": -4200000,
              "layer": "F.Cu",
              "refdes": "U1",
              "status": "open",
              "author_email": "alice@company-b.com",
              "body": "Move U1 decoupling cap C4 closer to pin 3.",
              "created_at": 1765200100,
              "updated_at": 1765200100,
              "replies": [{{ "id": 1, "author_email": "bob@acme.com", "body": "Done.", "created_at": 1765200200 }}]
            }}"#
        );
        let notes_list_json = format!(r#"{{ "notes": [{note_json}] }}"#);
        let note_created_json = format!(r#"{{ "note": {note_json} }}"#);
        let reply_json = r#"{ "reply": { "id": 2, "author_email": "bob@acme.com", "body": "Verified.", "created_at": 1765200300 } }"#;
        let status_json = r#"{ "id": 1, "status": "resolved" }"#;
        let reviews_json = format!(
            r#"{{ "reviews": [{{ "id": 1, "revision_sha": "{SAMPLE_SHA}", "reviewer_email": "alice@company-b.com", "discipline": "ee", "decision": "approved", "summary": "Power tree and 90-ohm USB pair verified.", "created_at": 1765200400 }}], "approved": 1, "changes_requested": 0 }}"#
        );
        let review_created_json = format!(
            r#"{{ "review": {{ "id": 2, "revision_sha": "{SAMPLE_SHA}", "reviewer_email": "carol@acme.com", "discipline": "dfm", "decision": "changes_requested", "summary": "Increase annular ring.", "created_at": 1765200500 }} }}"#
        );
        let docs_list_json = r#"{ "docs": [{ "id": 1, "slug": "power-tree", "title": "Power Tree", "author_email": "bob@acme.com", "created_at": 1765200100, "updated_at": 1765200200, "asset_count": 1 }] }"#;
        let doc_json = format!(
            r##"{{ "doc": {{ "id": 1, "slug": "power-tree", "title": "Power Tree", "body_md": "# Rails", "author_email": "bob@acme.com", "version": 2, "created_at": 1765200100, "updated_at": 1765200200, "assets": [{{ "id": 9, "hash": "{SAMPLE_SHA}", "filename": "report.pdf", "content_type": "application/pdf", "bytes": 4, "created_at": 1765200200 }}] }} }}"##
        );
        let asset_created_json = format!(
            r#"{{ "asset": {{ "id": 9, "hash": "{SAMPLE_SHA}", "filename": "report.pdf", "content_type": "application/pdf", "bytes": 4, "created_at": 1765200200 }} }}"#
        );
        let read_only_err = r#"{ "error": { "code": "collab.read_only", "message": "Reviewers cannot edit docs." } }"#;

        let (base, handle) = run_mock_server(vec![
            (200, "application/json", workspace_json.into_bytes()),
            (200, "application/json", notes_list_json.into_bytes()),
            (200, "application/json", note_created_json.into_bytes()),
            (200, "application/json", reply_json.as_bytes().to_vec()),
            (200, "application/json", status_json.as_bytes().to_vec()),
            (204, "application/json", Vec::new()),
            (200, "application/json", reviews_json.into_bytes()),
            (200, "application/json", review_created_json.into_bytes()),
            (200, "application/json", docs_list_json.as_bytes().to_vec()),
            (200, "application/json", doc_json.clone().into_bytes()),
            (403, "application/json", read_only_err.as_bytes().to_vec()),
            (200, "application/json", asset_created_json.into_bytes()),
            (200, "application/octet-stream", b"%PDF".to_vec()),
            (204, "application/json", Vec::new()),
        ])?;

        let client = HubReviewClient::new(&base, Secret::new("ssp_test_token").ok_or("token")?)?;
        let pref = sample_project()?;
        let sha = ContentHash::parse(SAMPLE_SHA).ok_or("sha")?;
        let slug = DocSlug::parse("power-tree").ok_or("slug")?;

        let ws = client.fetch_workspace(&pref)?;
        assert_eq!(ws.role, WorkspaceRole::Owner);
        assert_eq!(ws.open_notes, 2);
        assert_eq!(ws.latest_reviews.approved, 1);

        let notes = client.list_notes(&pref, Some(NoteStatusFilter::Open))?;
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].refdes.as_deref(), Some("U1"));
        assert_eq!(notes[0].x_nm, Some(12_500_000));

        let created = client.create_note(
            &pref,
            &CreateNoteRequest {
                board: Some(BoardSlug::main()),
                revision_sha: Some(sha),
                view: NoteView::Layout,
                x_nm: Some(12_500_000),
                y_nm: Some(-4_200_000),
                layer: Some("F.Cu".into()),
                refdes: Some("U1".into()),
                body: "Move U1 decoupling cap C4 closer to pin 3.".into(),
                ..Default::default()
            },
        )?;
        assert_eq!(created.id, 1);

        let reply = client.create_reply(&pref, 1, "Verified.")?;
        assert_eq!(reply.id, 2);

        let status = client.set_note_status(&pref, 1, NoteStatus::Resolved)?;
        assert_eq!(status.status, NoteStatus::Resolved);

        client.delete_note(&pref, 1)?;

        let main_slug = BoardSlug::main();
        let rev_list = client.list_revision_reviews(&pref, &main_slug, sha)?;
        assert_eq!(rev_list.approved, 1);
        assert_eq!(rev_list.reviews[0].discipline, ReviewDiscipline::Ee);

        let rev_new = client.create_revision_review(
            &pref,
            &main_slug,
            sha,
            &CreateReviewRequest {
                discipline: ReviewDiscipline::Dfm,
                decision: ReviewDecision::ChangesRequested,
                summary: "Increase annular ring.".into(),
                ..Default::default()
            },
        )?;
        assert_eq!(rev_new.decision, ReviewDecision::ChangesRequested);

        let docs = client.list_docs(&pref)?;
        assert_eq!(docs.len(), 1);
        let doc = client.get_doc(&pref, &slug)?;
        assert_eq!(doc.assets.len(), 1);
        assert_eq!(doc.version, 2);

        let err = match client.upsert_doc(
            &pref,
            &slug,
            "Power Tree",
            "# Updated",
            DocWriteCondition::ExpectedDoc {
                id: doc.id,
                version: doc.version,
                updated_at: Some(doc.updated_at),
            },
        ) {
            Err(e) => e,
            Ok(_) => return Err("expected 403 collab.read_only".into()),
        };
        assert!(err.is_read_only());

        let asset =
            client.upload_doc_asset(&pref, &slug, "report.pdf", "application/pdf", b"%PDF")?;
        assert_eq!(asset.id, 9);
        let bytes = client.download_doc_asset(&pref, &slug, 9)?;
        assert_eq!(bytes, b"%PDF");
        client.delete_doc(&pref, &slug, doc.id, doc.version, doc.updated_at)?;

        let recorded = handle.join().map_err(|_| "server thread panicked")?;
        assert_eq!(recorded.len(), 14);
        assert_eq!(
            (recorded[0].method.as_str(), recorded[0].target.as_str()),
            ("GET", "/v1/projects/acme/flight-ctrl/workspace")
        );
        assert_eq!(
            (recorded[1].method.as_str(), recorded[1].target.as_str()),
            ("GET", "/v1/projects/acme/flight-ctrl/notes?status=open")
        );
        assert_eq!(
            (recorded[5].method.as_str(), recorded[5].target.as_str()),
            ("DELETE", "/v1/projects/acme/flight-ctrl/notes/1")
        );
        assert_eq!(
            (recorded[10].method.as_str(), recorded[10].target.as_str()),
            ("PUT", "/v1/projects/acme/flight-ctrl/docs/power-tree")
        );
        assert_eq!(
            recorded[10].body,
            br##"{"title":"Power Tree","body_md":"# Updated","expected_id":1,"expected_version":2,"expected_updated_at":1765200200}"##
        );
        assert_eq!(
            (recorded[13].method.as_str(), recorded[13].target.as_str()),
            (
                "DELETE",
                "/v1/projects/acme/flight-ctrl/docs/power-tree?expected_id=1&expected_version=2&expected_updated_at=1765200200"
            )
        );
        assert!(
            recorded[11]
                .headers
                .iter()
                .any(|(k, v)| k == "x-filename" && v == "report.pdf")
        );
        assert!(recorded.iter().all(|r| {
            r.headers
                .iter()
                .any(|(k, v)| k == "authorization" && v == "Bearer ssp_test_token")
        }));
        Ok(())
    }

    #[test]
    fn ai_privacy_preferences_account_and_project_lock_wire_exact() -> TestResult {
        let (base, handle) = run_mock_server(vec![
            (
                200,
                "application/json",
                br#"{"ai_mode":"eu-hybrid","allowed_modes":["eu-sovereign","eu-hybrid","frontier"]}"#.to_vec(),
            ),
            (
                200,
                "application/json",
                br#"{"ai_mode":"eu-sovereign","allowed_modes":["eu-sovereign"]}"#.to_vec(),
            ),
            (
                200,
                "application/json",
                br#"{"project_ai_mode":"eu-sovereign","effective_ai_mode":"eu-sovereign","locked_sovereign":true,"can_edit":true}"#.to_vec(),
            ),
            (
                200,
                "application/json",
                br#"{"project_ai_mode":null,"effective_ai_mode":"eu-hybrid","locked_sovereign":false,"can_edit":true}"#.to_vec(),
            ),
        ])?;

        let client = HubReviewClient::new(&base, Secret::new("ssp_ai_token").ok_or("token")?)?;
        let pref = sample_project()?;

        let acct = client.fetch_account_ai_preferences()?;
        assert_eq!(acct.ai_mode, AiPrivacyMode::EuHybrid);

        let updated = client.update_account_ai_preferences(AiPrivacyMode::EuSovereign)?;
        assert_eq!(updated.ai_mode, AiPrivacyMode::EuSovereign);

        let proj = client.fetch_project_ai_preferences(&pref)?;
        assert!(proj.locked_sovereign);
        assert_eq!(proj.effective_ai_mode, AiPrivacyMode::EuSovereign);

        let inherited = client.update_project_ai_preferences(&pref, None)?;
        assert!(!inherited.locked_sovereign);
        assert_eq!(inherited.project_ai_mode, None);

        let recorded = handle.join().map_err(|_| "server thread panicked")?;
        assert_eq!(
            (recorded[0].method.as_str(), recorded[0].target.as_str()),
            ("GET", "/v1/account/ai/preferences")
        );
        assert_eq!(
            (recorded[1].method.as_str(), recorded[1].target.as_str()),
            ("PUT", "/v1/account/ai/preferences")
        );
        assert_eq!(recorded[1].body, br#"{"ai_mode":"eu-sovereign"}"#);
        let decoded_account_put: UpdateAccountAiPreferences =
            serde_json::from_slice(&recorded[1].body)?;
        assert_eq!(decoded_account_put.ai_mode, AiPrivacyMode::EuSovereign);
        assert_eq!(
            (recorded[2].method.as_str(), recorded[2].target.as_str()),
            ("GET", "/v1/projects/acme/flight-ctrl/ai/preferences")
        );
        assert_eq!(
            (recorded[3].method.as_str(), recorded[3].target.as_str()),
            ("PUT", "/v1/projects/acme/flight-ctrl/ai/preferences")
        );
        assert_eq!(recorded[3].body, br#"{"ai_mode":null}"#);
        Ok(())
    }

    #[test]
    fn offline_optional_constructor_is_silent() {
        assert!(HubReviewClient::from_keychain_optional("").is_none());
        assert!(HubReviewClient::from_keychain_optional("not-a-url").is_none());
    }

    #[test]
    fn submit_feedback_issue_handles_signed_in_anonymous_and_rate_limited() -> TestResult {
        let req = CreateFeedbackIssueRequest {
            category: FeedbackCategory::UiUx,
            entry_point: FeedbackEntryPoint::HelpMenu,
            title: "Clipped panel header".into(),
            description: "Header text clips at 1280px.".into(),
            app_version: "0.1.0-beta.2".into(),
            git_sha: "728857ac".into(),
            os: "linux".into(),
            gpu_backend: Some("Vulkan".into()),
            workspace: "pcb".into(),
            open_panels: vec!["browser".into()],
            recent_actions: vec!["workspace:pcb".into()],
            ai_run_id: None,
            ai_privacy_mode: None,
            chat_log_json: None,
            screenshot_png_b64: None,
            repro_bundle_json: None,
        };

        let (base, handle) = run_mock_server(vec![
            (
                201,
                "application/json",
                br#"{"id":"FB-0001","status":"new","created_at":"2026-12-12T10:00:00Z","anonymous":false}"#.to_vec(),
            ),
            (
                201,
                "application/json",
                br#"{"id":"FB-0002","status":"new","created_at":"2026-12-12T10:01:00Z","anonymous":true}"#.to_vec(),
            ),
            (
                429,
                "application/json",
                br#"{"error":{"code":"feedback.rate_limited","message":"Too many anonymous reports"}}"#.to_vec(),
            ),
        ])?;

        // 1. Signed-in sends Authorization + X-Sparksmith-Client.
        let r1 =
            submit_feedback_issue(&base, Some(Secret::new("ssp_tok_123").ok_or("tok")?), &req)?;
        assert_eq!(r1.id, "FB-0001");
        assert!(!r1.anonymous);

        // 2. Anonymous omits Authorization completely.
        let r2 = submit_feedback_issue(&base, None, &req)?;
        assert_eq!(r2.id, "FB-0002");
        assert!(r2.anonymous);

        // 3. HTTP 429 maps to friendly anonymous rate-limit guidance.
        let err = submit_feedback_issue(&base, None, &req)
            .err()
            .ok_or("expected 429 error")?;
        assert!(err.contains("Anonymous report limit reached"), "{err}");
        assert!(err.contains("Copy Markdown"), "{err}");
        assert!(err.contains(".zip"), "{err}");

        // 4. Local validation rejects empty title before hitting network.
        let mut bad = req.clone();
        bad.title = "  ".into();
        let bad_err = submit_feedback_issue(&base, None, &bad)
            .err()
            .ok_or("expected local check error")?;
        assert!(bad_err.contains("title"), "{bad_err}");

        let recorded = handle.join().map_err(|_| "server thread panicked")?;
        assert_eq!(recorded.len(), 3);
        assert_eq!(recorded[0].method, "POST");
        assert_eq!(recorded[0].target, "/v1/feedback/issues");
        assert!(
            recorded[0]
                .headers
                .iter()
                .any(|(k, v)| k == "authorization" && v == "Bearer ssp_tok_123")
        );
        assert!(
            recorded[0]
                .headers
                .iter()
                .any(|(k, v)| k == "x-sparksmith-client" && v == "desktop/0.1.0-beta.2")
        );
        assert!(
            !recorded[1]
                .headers
                .iter()
                .any(|(k, _)| k == "authorization"),
            "anonymous request must not send Authorization header"
        );
        assert!(
            recorded[1]
                .headers
                .iter()
                .any(|(k, v)| k == "x-sparksmith-client" && v == "desktop/0.1.0-beta.2")
        );
        Ok(())
    }

    #[test]
    fn guarded_doc_create_update_conflict_and_delete_wire_exact() -> TestResult {
        let doc_v1 = r##"{ "doc": { "id": 1, "slug": "power-tree", "title": "Power Tree", "body_md": "v1", "author_email": "bob@acme.com", "version": 1, "created_at": 1765200100, "updated_at": 1765200100, "assets": [] } }"##;
        let slug_exists =
            r#"{ "error": { "code": "doc.slug_exists", "message": "Slug exists." } }"#;
        let doc_conflict =
            r#"{ "error": { "code": "doc.conflict", "message": "Stale version." } }"#;

        let (base, handle) = run_mock_server(vec![
            (200, "application/json", doc_v1.as_bytes().to_vec()),
            (409, "application/json", slug_exists.as_bytes().to_vec()),
            (409, "application/json", doc_conflict.as_bytes().to_vec()),
            (409, "application/json", doc_conflict.as_bytes().to_vec()),
        ])?;

        let client = HubReviewClient::new(&base, Secret::new("ssp_doc_tok").ok_or("tok")?)?;
        let pref = sample_project()?;
        let slug = DocSlug::parse("power-tree").ok_or("slug")?;

        // 1. Create sends create_only: true and parses monotonic version.
        let created = client.create_doc(&pref, &slug, "Power Tree", "v1")?;
        assert_eq!(created.id, 1);
        assert_eq!(created.version, 1);
        assert_eq!(created.updated_at, 1_765_200_100);

        // 2. Duplicate create surfaces 409 doc.slug_exists.
        let dup_err = client
            .create_doc(&pref, &slug, "Power Tree", "dup")
            .err()
            .ok_or("expected 409 doc.slug_exists")?;
        assert!(dup_err.is_doc_slug_exists());

        // 3. Stale update sends expected_id + expected_version + expected_updated_at
        //    and surfaces 409 doc.conflict.
        let stale_err = client
            .update_doc(&pref, &slug, "Power Tree", "stale", 1, 1, 1_765_200_100)
            .err()
            .ok_or("expected 409 doc.conflict")?;
        assert!(stale_err.is_doc_conflict());

        // 4. Stale delete sends ?expected_id=...&expected_version=...&expected_updated_at=...
        //    and surfaces 409 doc.conflict.
        let del_err = client
            .delete_doc(&pref, &slug, 1, 1, 1_765_200_100)
            .err()
            .ok_or("expected 409 doc.conflict on delete")?;
        assert!(del_err.is_doc_conflict());

        // 5. Unguarded, timestamp-only, partial, and zero-id/version UpsertDocRequest
        //    and DeleteDocQuery payloads are refused client-side before any HTTP call.
        for bad_req in [
            UpsertDocRequest {
                title: "Power Tree".into(),
                body_md: "unguarded".into(),
                create_only: false,
                expected_id: None,
                expected_version: None,
                expected_updated_at: None,
            },
            UpsertDocRequest {
                title: "Power Tree".into(),
                body_md: "timestamp-only".into(),
                create_only: false,
                expected_id: None,
                expected_version: None,
                expected_updated_at: Some(1_765_200_100),
            },
            UpsertDocRequest {
                title: "Power Tree".into(),
                body_md: "id-only".into(),
                create_only: false,
                expected_id: Some(1),
                expected_version: None,
                expected_updated_at: Some(1_765_200_100),
            },
            UpsertDocRequest {
                title: "Power Tree".into(),
                body_md: "version-only".into(),
                create_only: false,
                expected_id: None,
                expected_version: Some(1),
                expected_updated_at: Some(1_765_200_100),
            },
            UpsertDocRequest::update("Power Tree", "zero-id", 0, 1, 1_765_200_100),
            UpsertDocRequest::update("Power Tree", "zero-ver", 1, 0, 1_765_200_100),
        ] {
            assert!(
                matches!(
                    client.upsert_doc_request(&pref, &slug, &bad_req),
                    Err(HubError::Config(_))
                ),
                "expected local Config error for {bad_req:?}"
            );
        }
        assert!(matches!(
            client.delete_doc(&pref, &slug, 0, 1, 1_765_200_100),
            Err(HubError::Config(_))
        ));
        assert!(matches!(
            client.delete_doc(&pref, &slug, 1, 0, 1_765_200_100),
            Err(HubError::Config(_))
        ));

        let recorded = handle.join().map_err(|_| "server thread panicked")?;
        assert_eq!(recorded.len(), 4);
        assert_eq!(
            recorded[0].body,
            br#"{"title":"Power Tree","body_md":"v1","create_only":true}"#
        );
        assert_eq!(
            recorded[2].body,
            br#"{"title":"Power Tree","body_md":"stale","expected_id":1,"expected_version":1,"expected_updated_at":1765200100}"#
        );
        assert_eq!(
            (recorded[3].method.as_str(), recorded[3].target.as_str()),
            (
                "DELETE",
                "/v1/projects/acme/flight-ctrl/docs/power-tree?expected_id=1&expected_version=1&expected_updated_at=1765200100"
            )
        );
        Ok(())
    }
}
