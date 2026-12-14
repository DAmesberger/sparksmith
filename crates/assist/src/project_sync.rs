//! App-side P6 Project Sync (`docs/parts-contract.md`, "Projects"):
//! content-addressed revision upload, parent divergence handling, revision
//! history, verified restore-to-new-file, visibility updates, and local
//! per-file sync tracking.
//!
//! Uses only the public `sparksmith-parts-contract` routes and reuses the
//! signed-in account bearer token stored in the OS keychain via
//! [`crate::model::keys::account_token_get`].
use crate::http::{Agents, Next, Silence};
use crate::model::Endpoint;
use crate::model::keys::Secret;
use serde::{Deserialize, Serialize};
use sparksmith_core::Project;
use sparksmith_hub_contract::account::Account;
use sparksmith_hub_contract::e2ee::E2eeEnvelope;
use sparksmith_hub_contract::hash::{base64_encode, bytes_hash};
use sparksmith_hub_contract::ids::{BoardSlug, ContentHash};
use sparksmith_hub_contract::limits::{
    MAX_BOM_DESIGNATORS, MAX_BOM_LINES, MAX_BOM_VALUES, MAX_DESIGNATOR, MAX_LABEL, MAX_MACHINE,
    MAX_PROJECT_BYTES,
};
use sparksmith_hub_contract::project::{
    BOM_FORMAT, Bom, BomLine, BomValue, OwnerRevision, Previews, ProjectList, ProjectRef,
    ProjectUpload, PublicProjectRow, PublicProjectsQuery, PublicProjectsReply, RemixOf,
    RevisionList, ShareFile, SharePage,
};
use sparksmith_hub_contract::publish::{
    EntryName, Page, PublisherSlug, Spdx, Text, Visibility, VisibilityRequest,
};
use sparksmith_hub_contract::route::Route;
use sparksmith_hub_contract::status::{ErrorBody, codes};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use sparksmith_hub_contract::account::{Account as SyncAccount, PlanLimits};
pub use sparksmith_hub_contract::ids::ContentHash as SyncHash;
pub use sparksmith_hub_contract::project::{
    OwnerRevision as SyncOwnerRevision, ProjectList as SyncProjectList,
    ProjectRef as SyncProjectRef, ProjectRow as SyncProjectRow, ProjectSort as SyncProjectSort,
    PublicProjectRow as SyncPublicProjectRow, PublicProjectsQuery as SyncPublicProjectsQuery,
    PublicProjectsReply as SyncPublicProjectsReply, RemixOf as SyncRemixOf,
    RevisionList as SyncRevisionList, ShareFile as SyncShareFile, SharePage as SyncSharePage,
};
pub use sparksmith_hub_contract::publish::{
    EntryName as SyncEntryName, Page as SyncPage, PublisherSlug as SyncPublisherSlug,
    Spdx as SyncSpdx, Visibility as SyncVisibility,
};

/// Maximum JSON reply size for account/list/revision endpoints (8 MiB).
const MAX_JSON_REPLY_BYTES: u64 = 8 * 1024 * 1024;
/// Default network silence timeout for project sync operations.
pub const DEFAULT_SYNC_TIMEOUT: Duration = Duration::from_secs(120);
/// File name of the local per-file sync index inside the user data directory.
const SYNC_INDEX_FILE: &str = "project-sync.json";

/// Errors from project sync operations, keeping server refusal wording intact.
#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("{0}")]
    Config(String),
    #[error("Not signed in to {0}. Sign in under Settings › Libraries first.")]
    NotSignedIn(String),
    #[error("{message}")]
    Diverged { message: String },
    #[error("{message}")]
    Api {
        status: u16,
        code: Option<String>,
        message: String,
    },
    #[error("{0}")]
    Http(String),
    #[error("{0}")]
    Io(String),
    #[error("{0}")]
    Integrity(String),
}

impl SyncError {
    pub fn is_diverged(&self) -> bool {
        matches!(self, Self::Diverged { .. })
    }

    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Diverged { .. } => Some(codes::PROJECT_DIVERGED),
            Self::Api { code, .. } => code.as_deref(),
            _ => None,
        }
    }
}

/// Sync metadata remembered per local `.sparksmith` file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalSyncRecord {
    pub project: ProjectRef,
    pub last_sha256: ContentHash,
    pub visibility: Visibility,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub licence: Option<String>,
    pub download: bool,
    #[serde(default)]
    pub uploaded_at: u64,
    /// Whether Zero-Knowledge E2EE is enabled for this synced private project.
    /// Never stores any key material.
    #[serde(default)]
    pub e2ee_enabled: bool,
}

/// Local per-file sync index (`<data>/project-sync.json`), keyed by canonical
/// local file path string.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProjectSyncStore {
    #[serde(default)]
    pub format: u32,
    #[serde(default)]
    pub files: BTreeMap<String, LocalSyncRecord>,
    /// Pending remix attribution per local `.sparksmith` file (contract 1.6):
    /// recorded when a public Hub project is remixed locally, attached to its
    /// first upload (`ProjectUpload.remix_of`), and cleared once synced.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pending_remixes: BTreeMap<String, RemixOf>,
}

impl ProjectSyncStore {
    /// Default store path in the app's user data directory.
    pub fn default_path() -> Result<PathBuf, SyncError> {
        let dir = sparksmith_io::settings::UserDirs::data_from_env()
            .map_err(|e| SyncError::Io(format!("cannot locate app data directory: {e}")))?;
        Ok(dir.join(SYNC_INDEX_FILE))
    }

    /// Load the store from `path` (missing file returns an empty store).
    pub fn load_from(path: &Path) -> Result<Self, SyncError> {
        if !path.exists() {
            return Ok(Self {
                format: 1,
                files: BTreeMap::new(),
                pending_remixes: BTreeMap::new(),
            });
        }
        let bytes = std::fs::read(path)
            .map_err(|e| SyncError::Io(format!("cannot read {}: {e}", path.display())))?;
        let mut store: Self = serde_json::from_slice(&bytes)
            .map_err(|e| SyncError::Io(format!("invalid {}: {e}", path.display())))?;
        if store.format == 0 {
            store.format = 1;
        }
        Ok(store)
    }

    /// Atomically write the store to `path`.
    pub fn save_to(&self, path: &Path) -> Result<(), SyncError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| SyncError::Io(format!("cannot create {}: {e}", parent.display())))?;
        }
        let mut out = self.clone();
        out.format = 1;
        let json = serde_json::to_vec_pretty(&out)
            .map_err(|e| SyncError::Io(format!("cannot encode sync state: {e}")))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &json)
            .map_err(|e| SyncError::Io(format!("cannot write {}: {e}", tmp.display())))?;
        std::fs::rename(&tmp, path)
            .map_err(|e| SyncError::Io(format!("cannot replace {}: {e}", path.display())))?;
        Ok(())
    }

    pub fn get(&self, local_file: &Path) -> Option<&LocalSyncRecord> {
        let key = canonical_key(local_file);
        self.files
            .get(&key)
            .or_else(|| self.files.get(&local_file.to_string_lossy().into_owned()))
    }

    pub fn set(&mut self, local_file: &Path, record: LocalSyncRecord) {
        let key = canonical_key(local_file);
        self.files.insert(key, record);
    }

    pub fn remove(&mut self, local_file: &Path) -> Option<LocalSyncRecord> {
        let key = canonical_key(local_file);
        self.files.remove(&key)
    }

    pub fn pending_remix(&self, local_file: &Path) -> Option<&RemixOf> {
        let key = canonical_key(local_file);
        self.pending_remixes.get(&key).or_else(|| {
            self.pending_remixes
                .get(&local_file.to_string_lossy().into_owned())
        })
    }

    pub fn set_pending_remix(&mut self, local_file: &Path, remix: RemixOf) {
        let key = canonical_key(local_file);
        self.pending_remixes.insert(key, remix);
    }

    pub fn clear_pending_remix(&mut self, local_file: &Path) -> Option<RemixOf> {
        let key = canonical_key(local_file);
        let removed = self.pending_remixes.remove(&key);
        let raw = local_file.to_string_lossy().into_owned();
        if raw != key {
            return removed.or_else(|| self.pending_remixes.remove(&raw));
        }
        removed
    }
}

fn canonical_key(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// Suggest a valid `EntryName` slug from a local project filename or name.
pub fn suggest_project_slug(name_or_stem: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = true;
    for ch in name_or_stem.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            slug.push(lower);
            prev_dash = false;
        } else if !prev_dash && slug.len() < 63 {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 64 {
            break;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "board".into()
    } else {
        slug
    }
}

/// Format a default machine name within `MAX_MACHINE` bytes, matching the
/// online library's client name (`"Sparksmith on <host>"`).
pub fn machine_name() -> Result<Text<MAX_MACHINE>, SyncError> {
    let raw = crate::registry::account::client_name();
    text_bounded::<MAX_MACHINE>(&raw)
        .or_else(|| Text::new("Sparksmith"))
        .ok_or_else(|| SyncError::Config("could not format machine name".into()))
}

fn text_bounded<const MAX: usize>(s: &str) -> Option<Text<MAX>> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut end = trimmed.len().min(MAX);
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    let cut = trimmed[..end].trim();
    if cut.is_empty() { None } else { Text::new(cut) }
}

/// Return a contract-valid empty [`Bom`] used when Zero-Knowledge E2EE is
/// enabled so no plaintext component/MPN data is transmitted to Hub.
pub fn empty_redacted_bom() -> Bom {
    Bom {
        format: BOM_FORMAT,
        lines: Vec::new(),
    }
}

/// Build the `parts-contract` typed [`Bom`] for `project` under its active
/// assembly variant.
pub fn build_contract_bom(project: &Project) -> Result<Bom, SyncError> {
    let report = sparksmith_core::completeness::bom(project)
        .map_err(|e| SyncError::Config(format!("could not build project BOM: {e}")))?;
    let mut lines = Vec::with_capacity(report.lines.len().min(MAX_BOM_LINES));
    let mut total_designators = 0usize;
    for line in report.lines.into_iter().take(MAX_BOM_LINES) {
        let mut designators = Vec::new();
        for d in line.designators {
            if total_designators >= MAX_BOM_DESIGNATORS {
                break;
            }
            if let Some(t) = text_bounded::<MAX_DESIGNATOR>(&d) {
                designators.push(t);
                total_designators += 1;
            }
        }
        if designators.is_empty() {
            continue;
        }
        let values = line
            .values
            .into_iter()
            .take(MAX_BOM_VALUES)
            .filter_map(|v| {
                Some(BomValue {
                    label: text_bounded::<MAX_LABEL>(&v.label)?,
                    text: text_bounded::<MAX_LABEL>(&v.text)?,
                })
            })
            .collect();
        let quantity = u32::try_from(designators.len()).unwrap_or(u32::MAX).max(1);
        lines.push(BomLine {
            designators,
            quantity,
            manufacturer: line
                .manufacturer
                .as_deref()
                .and_then(text_bounded::<MAX_LABEL>),
            mpn: line.mpn.as_deref().and_then(text_bounded::<MAX_LABEL>),
            values,
            part: None,
            fitted: line.fitted,
        });
    }
    let bom = Bom {
        format: BOM_FORMAT,
        lines,
    };
    bom.check()
        .map_err(|e| SyncError::Config(format!("project BOM failed contract check: {e}")))?;
    Ok(bom)
}

/// Inputs required to construct a [`ProjectUpload`] payload.
pub struct UploadInput<'a> {
    pub parent: Option<ContentHash>,
    pub visibility: Visibility,
    pub licence: Option<&'a str>,
    pub download: bool,
    pub file_bytes: &'a [u8],
    pub model_glb: &'a [u8],
    pub top_png: &'a [u8],
    pub bottom_png: &'a [u8],
    pub bom: Bom,
}

/// Assemble and locally validate a [`ProjectUpload`] before transmitting.
pub fn build_upload(input: UploadInput<'_>) -> Result<ProjectUpload, SyncError> {
    build_upload_with_remix(input, None)
}

/// Assemble and locally validate a [`ProjectUpload`] with optional `remix_of`
/// attribution (contract 1.6). Per the contract, `remix_of` is included only on
/// a project's first upload (`input.parent.is_none()`); subsequent revisions
/// omit it.
pub fn build_upload_with_remix(
    input: UploadInput<'_>,
    remix_of: Option<RemixOf>,
) -> Result<ProjectUpload, SyncError> {
    build_upload_with_e2ee(input, remix_of, None)
}

/// Assemble and locally validate a [`ProjectUpload`] with optional `remix_of`
/// attribution (contract 1.6) and optional Zero-Knowledge E2EE [`E2eeEnvelope`]
/// header (contract 1.9).
pub fn build_upload_with_e2ee(
    input: UploadInput<'_>,
    remix_of: Option<RemixOf>,
    e2ee: Option<E2eeEnvelope>,
) -> Result<ProjectUpload, SyncError> {
    if input.file_bytes.len() > MAX_PROJECT_BYTES {
        return Err(SyncError::Config(format!(
            "project file is {} bytes; the maximum upload is {MAX_PROJECT_BYTES} bytes",
            input.file_bytes.len()
        )));
    }
    let licence = match (input.visibility, input.licence.map(str::trim)) {
        (Visibility::Public | Visibility::Link, None | Some("")) => {
            return Err(SyncError::Config(
                "Choose a licence (for example MIT, CERN-OHL-S-2.0, or LicenseRef-All-Rights-Reserved) before syncing a public or link-shared project."
                    .into(),
            ));
        }
        (_, Some(s)) if !s.is_empty() => Some(Spdx::parse(s).ok_or_else(|| {
            SyncError::Config(format!(
                "invalid licence '{s}' (use an SPDX identifier like MIT or CERN-OHL-S-2.0)"
            ))
        })?),
        _ => None,
    };
    let upload = ProjectUpload {
        parent: input.parent,
        machine: machine_name()?,
        visibility: input.visibility,
        licence,
        download: input.download,
        file: base64_encode(input.file_bytes),
        previews: Previews {
            model: base64_encode(input.model_glb),
            top: base64_encode(input.top_png),
            bottom: base64_encode(input.bottom_png),
            bom: input.bom,
        },
        remix_of: if input.parent.is_none() {
            remix_of
        } else {
            None
        },
        eco: None,
        e2ee: e2ee.map(Box::new),
        fab_zip: None,
        public_fab_zip_sha256: None,
        compatible_fab_providers: Vec::new(),
    };
    upload
        .decode()
        .map_err(|e| SyncError::Config(format!("sync payload failed validation: {e}")))?;
    Ok(upload)
}

/// Synchronous HTTP client for `hub.sparksmith.io` project sync routes.
#[derive(Clone)]
pub struct ProjectSyncClient {
    endpoint: Endpoint,
    token: Secret,
    timeout: Duration,
}

impl ProjectSyncClient {
    /// Create a client from the OS keychain token for `registry_url`.
    pub fn from_keychain(registry_url: &str) -> Result<Self, SyncError> {
        let token = crate::model::keys::account_token_get(registry_url)
            .map_err(|e| SyncError::Config(e.to_string()))?
            .ok_or_else(|| SyncError::NotSignedIn(registry_url.to_owned()))?;
        Self::new(registry_url, token)
    }

    /// Create a client with an explicit bearer `token`.
    pub fn new(registry_url: &str, token: Secret) -> Result<Self, SyncError> {
        let endpoint =
            Endpoint::parse(registry_url).map_err(|e| SyncError::Config(e.to_string()))?;
        endpoint
            .check_key_allowed()
            .map_err(|e| SyncError::Config(e.to_string()))?;
        Ok(Self {
            endpoint,
            token,
            timeout: DEFAULT_SYNC_TIMEOUT,
        })
    }

    pub fn base_url(&self) -> &str {
        self.endpoint.base()
    }

    pub fn share_url(&self, project: &ProjectRef) -> String {
        format!(
            "{}/b/{}/{}",
            self.endpoint.base().trim_end_matches('/'),
            project.publisher.as_str(),
            project.project.as_str()
        )
    }

    /// `GET /v1/account` — fetch publisher handle, plan limits, and usage.
    pub fn fetch_account(&self) -> Result<Account, SyncError> {
        self.get_json(&Route::Account.path())
    }

    /// `GET /v1/account/projects?limit=&offset=` — list the account's projects.
    pub fn list_projects(&self, page: Page) -> Result<ProjectList, SyncError> {
        self.get_json(&Route::MyProjects(page).target())
    }

    /// `GET /v1/projects/{publisher}/{project}/boards/main/revisions?limit=&offset=` — list revisions.
    pub fn list_revisions(
        &self,
        project: &ProjectRef,
        page: Page,
    ) -> Result<RevisionList, SyncError> {
        self.list_board_revisions(project, &BoardSlug::main(), page)
    }

    /// `GET /v1/projects/{publisher}/{project}/boards/{board}/revisions?limit=&offset=` — list board revisions.
    pub fn list_board_revisions(
        &self,
        project: &ProjectRef,
        board: &BoardSlug,
        page: Page,
    ) -> Result<RevisionList, SyncError> {
        self.get_json(&Route::BoardRevisions(project.clone(), board.clone(), page).target())
    }

    /// `POST /v1/projects/{publisher}/{project}/boards/main/revisions` — upload a revision.
    pub fn upload_revision(
        &self,
        project: &ProjectRef,
        upload: &ProjectUpload,
    ) -> Result<OwnerRevision, SyncError> {
        self.upload_board_revision(project, &BoardSlug::main(), upload)
    }

    /// `POST /v1/projects/{publisher}/{project}/boards/{board}/revisions` — upload a board revision.
    pub fn upload_board_revision(
        &self,
        project: &ProjectRef,
        board: &BoardSlug,
        upload: &ProjectUpload,
    ) -> Result<OwnerRevision, SyncError> {
        let body = serde_json::to_vec(upload)
            .map_err(|e| SyncError::Config(format!("could not encode upload JSON: {e}")))?;
        let raw = self.request(
            "POST",
            &Route::UploadBoardRevision(project.clone(), board.clone()).path(),
            Some((&body, "application/json")),
            MAX_JSON_REPLY_BYTES,
        )?;
        serde_json::from_slice(&raw)
            .map_err(|e| SyncError::Http(format!("invalid upload reply JSON: {e}")))
    }

    /// `GET /v1/projects/{publisher}/{project}/boards/main/files/{sha256}` — download
    /// and verify the `.sparksmith` file's SHA-256 digest.
    pub fn download_revision(
        &self,
        project: &ProjectRef,
        sha256: ContentHash,
    ) -> Result<Vec<u8>, SyncError> {
        self.download_board_revision(project, &BoardSlug::main(), sha256)
    }

    /// `GET /v1/projects/{publisher}/{project}/boards/{board}/files/{sha256}` — download
    /// and verify a board `.sparksmith` revision's SHA-256 digest.
    pub fn download_board_revision(
        &self,
        project: &ProjectRef,
        board: &BoardSlug,
        sha256: ContentHash,
    ) -> Result<Vec<u8>, SyncError> {
        let bytes = self.request(
            "GET",
            &Route::BoardFile(project.clone(), board.clone(), sha256).path(),
            None,
            MAX_PROJECT_BYTES as u64 + 1024,
        )?;
        let actual = bytes_hash(&bytes);
        if actual != sha256 {
            return Err(SyncError::Integrity(format!(
                "downloaded project revision failed SHA-256 check (expected {sha256}, got {actual})"
            )));
        }
        Ok(bytes)
    }

    /// Download a revision and transparently decrypt it locally when `envelope`
    /// is present (or when revision metadata reports E2EE). Uses the local OS
    /// keychain X25519 keypair to unwrap the project DEK from Hub.
    pub fn download_revision_decrypted(
        &self,
        project: &ProjectRef,
        sha256: ContentHash,
        envelope: Option<&E2eeEnvelope>,
    ) -> Result<Vec<u8>, SyncError> {
        let raw = self.download_revision(project, sha256)?;
        let resolved_envelope = match envelope {
            Some(env) => Some(env.clone()),
            None => self
                .list_revisions(project, Page::default())
                .ok()
                .and_then(|list| {
                    list.revisions
                        .into_iter()
                        .find(|r| r.revision.sha256 == sha256)
                        .and_then(|r| r.revision.e2ee.map(|b| *b))
                }),
        };
        let Some(env) = resolved_envelope else {
            return Ok(raw);
        };
        let keypair = crate::e2ee::keychain_load_keypair(self.base_url())
            .map_err(|e| SyncError::Config(format!("E2EE keychain read failed: {e}")))?
            .ok_or_else(|| {
                SyncError::Config(
                    "This revision is end-to-end encrypted. Import your Recovery Key under Settings › Libraries first."
                        .into(),
                )
            })?;
        let e2ee_client = crate::e2ee::HubE2eeClient::new(self.base_url(), self.token.clone())
            .map_err(|e| SyncError::Config(e.to_string()))?;
        let deks = e2ee_client
            .get_project_deks(project)
            .map_err(|e| SyncError::Http(format!("could not fetch wrapped DEKs: {e}")))?;
        let project_id = crate::e2ee::project_aad_id(project);
        let dek = crate::e2ee::unwrap_project_dek(&keypair, &deks, &project_id, env.key_epoch)
            .map_err(|e| SyncError::Integrity(format!("could not unwrap project DEK: {e}")))?;
        crate::e2ee::decrypt_blob(
            &dek,
            &project_id,
            crate::e2ee::E2EE_REVISION_SCOPE,
            &env,
            &raw,
        )
        .map_err(|e| SyncError::Integrity(format!("could not decrypt E2EE revision: {e}")))
    }

    /// Download a revision (decrypting transparently if E2EE) and save it as a
    /// brand-new sibling file (never overwriting `beside` or any existing file).
    pub fn download_as_separate_file_decrypted(
        &self,
        project: &ProjectRef,
        sha256: ContentHash,
        envelope: Option<&E2eeEnvelope>,
        beside: &Path,
        tag: &str,
    ) -> Result<PathBuf, SyncError> {
        let bytes = self.download_revision_decrypted(project, sha256, envelope)?;
        let target = unique_sibling_path(beside, tag, sha256)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| SyncError::Io(format!("cannot create {}: {e}", parent.display())))?;
        }
        std::fs::write(&target, &bytes)
            .map_err(|e| SyncError::Io(format!("cannot write {}: {e}", target.display())))?;
        Ok(target)
    }

    /// Download one of the account's project revisions (decrypting transparently
    /// if E2EE) into `target_dir` as a brand-new local `.sparksmith` file.
    pub fn download_project_to_dir_decrypted(
        &self,
        project: &ProjectRef,
        sha256: ContentHash,
        envelope: Option<&E2eeEnvelope>,
        target_dir: &Path,
        tag: &str,
    ) -> Result<PathBuf, SyncError> {
        let bytes = self.download_revision_decrypted(project, sha256, envelope)?;
        write_unique_project_file(target_dir, project.project.as_str(), tag, sha256, &bytes)
    }

    /// Download a revision and save it as a brand-new sibling file (never
    /// overwriting `beside` or any existing file). Used for both 409
    /// `project.diverged` conflict copies and history restores.
    pub fn download_as_separate_file(
        &self,
        project: &ProjectRef,
        sha256: ContentHash,
        beside: &Path,
        tag: &str,
    ) -> Result<PathBuf, SyncError> {
        let bytes = self.download_revision(project, sha256)?;
        let target = unique_sibling_path(beside, tag, sha256)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| SyncError::Io(format!("cannot create {}: {e}", parent.display())))?;
        }
        std::fs::write(&target, &bytes)
            .map_err(|e| SyncError::Io(format!("cannot write {}: {e}", target.display())))?;
        Ok(target)
    }

    /// Download one of the account's project revisions into `target_dir` as a
    /// brand-new local `.sparksmith` file (never overwriting existing files).
    pub fn download_project_to_dir(
        &self,
        project: &ProjectRef,
        sha256: ContentHash,
        target_dir: &Path,
        tag: &str,
    ) -> Result<PathBuf, SyncError> {
        let bytes = self.download_revision(project, sha256)?;
        write_unique_project_file(target_dir, project.project.as_str(), tag, sha256, &bytes)
    }

    /// `POST /v1/projects/{publisher}/{project}/visibility` (contract 1.5, 204).
    pub fn set_visibility(
        &self,
        project: &ProjectRef,
        visibility: Visibility,
    ) -> Result<(), SyncError> {
        let body = serde_json::to_vec(&VisibilityRequest { visibility })
            .map_err(|e| SyncError::Config(format!("could not encode visibility JSON: {e}")))?;
        let _ = self.request(
            "POST",
            &Route::ProjectVisibility(project.clone()).path(),
            Some((&body, "application/json")),
            MAX_JSON_REPLY_BYTES,
        )?;
        Ok(())
    }

    /// `DELETE /v1/projects/{publisher}/{project}` (204).
    pub fn delete_project(&self, project: &ProjectRef) -> Result<(), SyncError> {
        let _ = self.request(
            "DELETE",
            &Route::DeleteProject(project.clone()).path(),
            None,
            MAX_JSON_REPLY_BYTES,
        )?;
        Ok(())
    }

    fn get_json<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T, SyncError> {
        let raw = self.request("GET", path, None, MAX_JSON_REPLY_BYTES)?;
        serde_json::from_slice(&raw)
            .map_err(|e| SyncError::Http(format!("invalid JSON reply from {path}: {e}")))
    }

    fn request(
        &self,
        method: &'static str,
        path: &str,
        body: Option<(&[u8], &'static str)>,
        limit: u64,
    ) -> Result<Vec<u8>, SyncError> {
        let url = format!("{}{path}", self.endpoint.base());
        let agents = Agents::new(self.endpoint.is_loopback());
        let bearer = format!("Bearer {}", self.token.expose());
        let token_clean = self.token.clone();
        let payload = body.map(|(b, ct)| (b.to_vec(), ct));
        let silence = Silence {
            after: Some(self.timeout),
            set_in: "Project Sync",
        };
        let running = agents
            .start(move |agent, said| {
                let res = send_once(
                    agent,
                    method,
                    &url,
                    &bearer,
                    &token_clean,
                    payload.as_ref().map(|(b, ct)| (b.as_slice(), *ct)),
                    limit,
                    silence,
                );
                let _ = said.send(res);
            })
            .map_err(SyncError::Http)?;
        match running.next() {
            Next::Step(res) => {
                running.done();
                res
            }
            Next::Cancelled => Err(SyncError::Http("project sync was stopped".into())),
            Next::Gone => Err(SyncError::Http(
                "project sync ended without an answer".into(),
            )),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn send_once(
    agent: &ureq::Agent,
    method: &str,
    url: &str,
    bearer: &str,
    token: &Secret,
    body: Option<(&[u8], &str)>,
    limit: u64,
    silence: Silence,
) -> Result<Vec<u8>, SyncError> {
    let after = silence.after;
    let map_err = |e: ureq::Error| {
        if crate::http::silent(&e) {
            SyncError::Http(silence.why("project sync"))
        } else {
            SyncError::Http(token.redact(&e.to_string()))
        }
    };
    let mut response = match method {
        "GET" => agent
            .get(url)
            .config()
            .timeout_per_read(after)
            .timeout_connect(after)
            .timeout_resolve(after)
            .build()
            .header("authorization", bearer)
            .call()
            .map_err(map_err)?,
        "DELETE" => agent
            .delete(url)
            .config()
            .timeout_per_read(after)
            .timeout_connect(after)
            .timeout_resolve(after)
            .build()
            .header("authorization", bearer)
            .call()
            .map_err(map_err)?,
        "POST" => {
            let (bytes, ct) = body.unwrap_or((&[], "application/json"));
            agent
                .post(url)
                .config()
                .timeout_per_read(after)
                .timeout_connect(after)
                .timeout_resolve(after)
                .build()
                .header("authorization", bearer)
                .header("content-type", ct)
                .send(bytes)
                .map_err(map_err)?
        }
        other => {
            return Err(SyncError::Config(format!(
                "unsupported HTTP method {other}"
            )));
        }
    };
    let status = response.status().as_u16();
    if (300..400).contains(&status) {
        return Err(SyncError::Api {
            status,
            code: None,
            message: "the online library redirected the project sync request".into(),
        });
    }
    if status == 204 {
        return Ok(Vec::new());
    }
    let raw = response
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(|e| SyncError::Http(token.redact(&e.to_string())))?;
    if status >= 400 {
        let text = String::from_utf8_lossy(&raw);
        let clean = token.redact(&text);
        let parsed = ErrorBody::read(clean.as_bytes());
        let code = (!parsed.error.code.is_empty()).then(|| parsed.error.code.clone());
        let message = parsed
            .error
            .message
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if clean.trim().is_empty() {
                    format!("project sync server answered HTTP {status}")
                } else {
                    clean.trim().to_owned()
                }
            });
        if status == 409 && code.as_deref() == Some(codes::PROJECT_DIVERGED) {
            return Err(SyncError::Diverged { message });
        }
        return Err(SyncError::Api {
            status,
            code,
            message,
        });
    }
    Ok(raw)
}

/// A public Hub project downloaded locally for 1-click Remix (contract 1.6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadedRemix {
    pub path: PathBuf,
    pub remix_of: RemixOf,
    pub title: String,
}

/// Default directory where remixed Hub projects are saved locally.
pub fn default_remix_dir() -> Result<PathBuf, SyncError> {
    let dir = sparksmith_io::settings::UserDirs::data_from_env()
        .map_err(|e| SyncError::Io(format!("cannot locate app data directory: {e}")))?;
    Ok(dir.join("remixes"))
}

/// Default directory where Hub projects opened via Browse Hub or deep links are saved.
pub fn default_hub_downloads_dir() -> Result<PathBuf, SyncError> {
    let dir = sparksmith_io::settings::UserDirs::data_from_env()
        .map_err(|e| SyncError::Io(format!("cannot locate app data directory: {e}")))?;
    Ok(dir.join("hub-projects"))
}

/// Public Hub showcase (`GET /v1/projects?limit=&offset=&sort=`, contract 1.7).
/// Needs no user account.
pub fn fetch_public_projects(
    registry_url: &str,
    query: PublicProjectsQuery,
) -> Result<PublicProjectsReply, SyncError> {
    let route = Route::PublicProjects(query);
    let raw = public_get(
        registry_url,
        &route.target(),
        route.max_reply(),
        DEFAULT_SYNC_TIMEOUT,
    )?;
    let reply: PublicProjectsReply = sparksmith_hub_contract::decode_reply(&route, &raw)
        .map_err(|e| SyncError::Http(format!("invalid public projects reply: {e}")))?;
    reply
        .check()
        .map_err(|e| SyncError::Http(format!("invalid public projects reply: {e}")))?;
    Ok(reply)
}

/// Public share metadata (`GET /v1/share/{publisher}/{project}`). Needs no user account.
pub fn fetch_share_page(registry_url: &str, project: &ProjectRef) -> Result<SharePage, SyncError> {
    let route = Route::Share(project.clone());
    let raw = public_get(
        registry_url,
        &route.target(),
        route.max_reply(),
        DEFAULT_SYNC_TIMEOUT,
    )?;
    sparksmith_hub_contract::decode_reply(&route, &raw)
        .map_err(|e| SyncError::Http(format!("invalid share page reply: {e}")))
}

/// Public top-side board render (`top.png`) derived from [`PublicProjectRow::top_preview_route`].
/// Needs no user account.
pub fn fetch_share_top_preview(
    registry_url: &str,
    row: &PublicProjectRow,
) -> Result<Vec<u8>, SyncError> {
    let route = row.top_preview_route();
    public_get(
        registry_url,
        &route.target(),
        route.max_reply(),
        Duration::from_secs(20),
    )
}

/// Download a public Hub board for 1-click Remix: verifies the `.sparksmith`
/// file's SHA-256 against `expected_sha256` (or the share page's latest
/// revision), saves it as a brand-new local file inside `target_dir`, and
/// returns the [`RemixOf`] metadata to persist in [`ProjectSyncStore`].
/// Needs no user account.
pub fn download_public_project(
    registry_url: &str,
    project: &ProjectRef,
    expected_sha256: Option<ContentHash>,
    target_dir: &Path,
) -> Result<DownloadedRemix, SyncError> {
    let share = fetch_share_page(registry_url, project)?;
    if !share.download {
        return Err(SyncError::Api {
            status: 403,
            code: None,
            message: format!(
                "{}/{} does not offer its .sparksmith file for download.",
                project.publisher, project.project
            ),
        });
    }
    let route = Route::ShareFile(project.clone(), ShareFile::Project);
    let bytes = public_get(
        registry_url,
        &route.target(),
        route.max_reply(),
        DEFAULT_SYNC_TIMEOUT,
    )?;
    let actual = bytes_hash(&bytes);
    let wanted = expected_sha256.unwrap_or(share.revision.sha256);
    if actual != wanted {
        return Err(SyncError::Integrity(format!(
            "downloaded public project failed SHA-256 check (expected {wanted}, got {actual})"
        )));
    }
    let path = write_unique_project_file(
        target_dir,
        project.project.as_str(),
        "remix",
        actual,
        &bytes,
    )?;
    Ok(DownloadedRemix {
        path,
        remix_of: RemixOf {
            project: project.clone(),
            revision: actual,
        },
        title: share.title.as_str().to_owned(),
    })
}

fn public_get(
    registry_url: &str,
    target: &str,
    limit: u64,
    timeout: Duration,
) -> Result<Vec<u8>, SyncError> {
    let endpoint = Endpoint::parse(registry_url).map_err(|e| SyncError::Config(e.to_string()))?;
    let url = format!("{}{target}", endpoint.base());
    let agents = Agents::new(endpoint.is_loopback());
    let silence = Silence {
        after: Some(timeout),
        set_in: "Sparksmith Hub",
    };
    let running = agents
        .start(move |agent, said| {
            let res = send_public_get(agent, &url, limit, silence);
            let _ = said.send(res);
        })
        .map_err(SyncError::Http)?;
    match running.next() {
        Next::Step(res) => {
            running.done();
            res
        }
        Next::Cancelled => Err(SyncError::Http("Hub request was stopped".into())),
        Next::Gone => Err(SyncError::Http(
            "Hub request ended without an answer".into(),
        )),
    }
}

fn send_public_get(
    agent: &ureq::Agent,
    url: &str,
    limit: u64,
    silence: Silence,
) -> Result<Vec<u8>, SyncError> {
    let after = silence.after;
    let map_err = |e: ureq::Error| {
        if crate::http::silent(&e) {
            SyncError::Http(silence.why("Sparksmith Hub"))
        } else {
            SyncError::Http(e.to_string())
        }
    };
    let mut response = agent
        .get(url)
        .config()
        .timeout_per_read(after)
        .timeout_connect(after)
        .timeout_resolve(after)
        .build()
        .call()
        .map_err(map_err)?;
    let status = response.status().as_u16();
    if (300..400).contains(&status) {
        return Err(SyncError::Api {
            status,
            code: None,
            message: "the online library redirected the Hub request".into(),
        });
    }
    let raw = response
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(|e| SyncError::Http(e.to_string()))?;
    if status >= 400 {
        let text = String::from_utf8_lossy(&raw);
        let parsed = ErrorBody::read(text.as_bytes());
        let code = (!parsed.error.code.is_empty()).then(|| parsed.error.code.clone());
        let message = parsed
            .error
            .message
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if text.trim().is_empty() {
                    format!("Sparksmith Hub answered HTTP {status}")
                } else {
                    text.trim().to_owned()
                }
            });
        return Err(SyncError::Api {
            status,
            code,
            message,
        });
    }
    Ok(raw)
}

fn write_unique_project_file(
    target_dir: &Path,
    stem: &str,
    tag: &str,
    sha256: ContentHash,
    bytes: &[u8],
) -> Result<PathBuf, SyncError> {
    std::fs::create_dir_all(target_dir)
        .map_err(|e| SyncError::Io(format!("cannot create {}: {e}", target_dir.display())))?;
    let safe_stem = suggest_project_slug(stem);
    let short = &sha256.to_string()[..8];
    let first = target_dir.join(format!("{safe_stem}-{tag}-{short}.sparksmith"));
    let target = if !first.exists() {
        first
    } else {
        let mut found = None;
        for n in 2..=999u32 {
            let cand = target_dir.join(format!("{safe_stem}-{tag}-{short}-{n}.sparksmith"));
            if !cand.exists() {
                found = Some(cand);
                break;
            }
        }
        found.ok_or_else(|| {
            SyncError::Io("could not find an unused filename for the downloaded project".into())
        })?
    };
    std::fs::write(&target, bytes)
        .map_err(|e| SyncError::Io(format!("cannot write {}: {e}", target.display())))?;
    Ok(target)
}

fn unique_sibling_path(
    beside: &Path,
    tag: &str,
    sha256: ContentHash,
) -> Result<PathBuf, SyncError> {
    let dir = beside.parent().unwrap_or_else(|| Path::new("."));
    let stem = beside
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("project");
    let short = &sha256.to_string()[..8];
    let first = dir.join(format!("{stem}-{tag}-{short}.sparksmith"));
    if !first.exists() {
        return Ok(first);
    }
    for n in 2..=999u32 {
        let cand = dir.join(format!("{stem}-{tag}-{short}-{n}.sparksmith"));
        if !cand.exists() {
            return Ok(cand);
        }
    }
    Err(SyncError::Io(
        "could not find an unused filename for the downloaded copy".into(),
    ))
}

/// Format a byte count into a short human-readable label ("1.4 MB", "42 KB").
pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// Parse `"publisher/project"` into a validated [`ProjectRef`].
pub fn parse_project_ref(spec: &str) -> Result<ProjectRef, SyncError> {
    let (pub_str, proj_str) = spec
        .trim()
        .split_once('/')
        .ok_or_else(|| SyncError::Config("expected '<publisher>/<project>'".into()))?;
    let publisher = PublisherSlug::parse(pub_str).ok_or_else(|| {
        SyncError::Config(format!(
            "invalid publisher {pub_str:?} (use lowercase letters, digits, and hyphens)"
        ))
    })?;
    let project = EntryName::parse(proj_str).ok_or_else(|| {
        SyncError::Config(format!(
            "invalid project name {proj_str:?} (use lowercase letters, digits, and hyphens)"
        ))
    })?;
    Ok(ProjectRef { publisher, project })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;
    type FixtureServer = (String, Arc<Mutex<Vec<String>>>, std::thread::JoinHandle<()>);

    fn spawn_fixture(
        responses: Vec<(u16, &'static str, Vec<u8>)>,
    ) -> std::io::Result<FixtureServer> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}", listener.local_addr()?);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_bg = Arc::clone(&seen);
        let handle = std::thread::spawn(move || {
            for (status, content_type, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = vec![0u8; 65536];
                let mut total = 0usize;
                let mut expected_len: Option<usize> = None;
                let mut header_end: Option<usize> = None;
                while let Ok(n) = stream.read(&mut buf[total..]) {
                    if n == 0 {
                        break;
                    }
                    total += n;
                    if header_end.is_none()
                        && let Some(pos) = buf[..total].windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr = String::from_utf8_lossy(&buf[..pos]);
                        for line in hdr.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                expected_len = v.trim().parse::<usize>().ok();
                            }
                        }
                    }
                    if let Some(hend) = header_end {
                        let cl = expected_len.unwrap_or(0);
                        if total >= hend + cl {
                            break;
                        }
                    }
                    if total == buf.len() {
                        buf.resize(buf.len() * 2, 0);
                    }
                }
                let req_str = String::from_utf8_lossy(&buf[..total]).into_owned();
                if let Ok(mut guard) = seen_bg.lock() {
                    guard.push(req_str);
                }
                let reason = match status {
                    200 => "OK",
                    204 => "No Content",
                    403 => "Forbidden",
                    409 => "Conflict",
                    _ => "Error",
                };
                let reply = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
        Ok((url, seen, handle))
    }

    #[test]
    fn public_upload_requires_licence_and_private_allows_none() -> TestResult {
        let _standards = sparksmith_core::library::standards::Context::fixture()?.enter();
        let engine = sparksmith_core::Engine::demo()?;
        let bom = build_contract_bom(engine.project())?;
        let glb = b"glTF\x02\x00\x00\x00\x14\x00\x00\x00\x00\x00\x00\x00JSON";
        let png = b"\x89PNG\r\n\x1a\n";
        let file = b"PK\x03\x04demo";

        let err = build_upload(UploadInput {
            parent: None,
            visibility: Visibility::Public,
            licence: None,
            download: true,
            file_bytes: file,
            model_glb: glb,
            top_png: png,
            bottom_png: png,
            bom: bom.clone(),
        });
        assert!(err.is_err(), "public upload without licence must fail");

        let ok = build_upload(UploadInput {
            parent: None,
            visibility: Visibility::Private,
            licence: None,
            download: false,
            file_bytes: file,
            model_glb: glb,
            top_png: png,
            bottom_png: png,
            bom,
        })?;
        assert_eq!(ok.visibility, Visibility::Private);
        assert!(ok.licence.is_none());
        Ok(())
    }

    #[test]
    fn sync_upload_divergence_and_separate_file_download_work_end_to_end() -> TestResult {
        let dir = tempfile::tempdir()?;
        let local_path = dir.path().join("sensor.sparksmith");
        let local_bytes = b"PK\x03\x04local-v1";
        std::fs::write(&local_path, local_bytes)?;
        let remote_bytes = b"PK\x03\x04remote-v2-from-laptop";
        let remote_hash = bytes_hash(remote_bytes);
        let v1_hash = bytes_hash(local_bytes);

        let rev1_reply = serde_json::to_vec(&json!({
            "revision": {
                "sha256": v1_hash.to_string(),
                "bytes": local_bytes.len(),
                "uploaded_at": 1_765_000_000u64
            },
            "machine": "Sparksmith on workstation"
        }))?;
        let diverged_reply = serde_json::to_vec(&json!({
            "error": {
                "code": "project.diverged",
                "message": "The project changed on another machine (MacBook, 2 minutes ago)."
            }
        }))?;
        let hist_reply = serde_json::to_vec(&json!({
            "total": 1,
            "revisions": [{
                "revision": {
                    "sha256": remote_hash.to_string(),
                    "parent": v1_hash.to_string(),
                    "bytes": remote_bytes.len(),
                    "uploaded_at": 1_765_000_120u64
                },
                "machine": "Sparksmith on MacBook"
            }]
        }))?;

        let (url, seen, handle) = spawn_fixture(vec![
            (200, "application/json", rev1_reply),
            (409, "application/json", diverged_reply),
            (200, "application/json", hist_reply),
            (200, "application/octet-stream", remote_bytes.to_vec()),
            (204, "application/json", Vec::new()),
        ])?;

        let _standards = sparksmith_core::library::standards::Context::fixture()?.enter();
        let token = Secret::new("tok_test").ok_or("test token")?;
        let client = ProjectSyncClient::new(&url, token)?;
        let pref = parse_project_ref("alice/greenhouse-sensor")?;
        let engine = sparksmith_core::Engine::demo()?;
        let bom = build_contract_bom(engine.project())?;
        let glb = b"glTF\x02\x00\x00\x00\x14\x00\x00\x00\x00\x00\x00\x00JSON";
        let png = b"\x89PNG\r\n\x1a\n";

        // 1. First upload succeeds and persists local parent SHA.
        let upload1 = build_upload(UploadInput {
            parent: None,
            visibility: Visibility::Private,
            licence: None,
            download: false,
            file_bytes: local_bytes,
            model_glb: glb,
            top_png: png,
            bottom_png: png,
            bom: bom.clone(),
        })?;
        let rev1 = client.upload_revision(&pref, &upload1)?;
        assert_eq!(rev1.revision.sha256, v1_hash);

        let store_path = dir.path().join("project-sync.json");
        let mut store = ProjectSyncStore::load_from(&store_path)?;
        store.set(
            &local_path,
            LocalSyncRecord {
                project: pref.clone(),
                last_sha256: rev1.revision.sha256,
                visibility: Visibility::Private,
                licence: None,
                download: false,
                uploaded_at: rev1.revision.uploaded_at,
                e2ee_enabled: false,
            },
        );
        store.save_to(&store_path)?;
        let reloaded = ProjectSyncStore::load_from(&store_path)?;
        assert_eq!(
            reloaded.get(&local_path).map(|r| r.last_sha256),
            Some(v1_hash)
        );

        // 2. Stale parent returns typed Diverged error; download account copy
        //    as a separate file without overwriting local_path.
        let upload2 = build_upload(UploadInput {
            parent: Some(v1_hash),
            visibility: Visibility::Private,
            licence: None,
            download: false,
            file_bytes: b"PK\x03\x04local-v2",
            model_glb: glb,
            top_png: png,
            bottom_png: png,
            bom,
        })?;
        let Err(err) = client.upload_revision(&pref, &upload2) else {
            return Err("expected Diverged error on stale parent".into());
        };
        assert!(err.is_diverged(), "expected Diverged, got {err:?}");

        let history = client.list_revisions(&pref, Page::default())?;
        assert_eq!(history.revisions.len(), 1);
        let latest_sha = history.revisions[0].revision.sha256;
        let saved_copy =
            client.download_as_separate_file(&pref, latest_sha, &local_path, "account")?;
        assert_ne!(saved_copy, local_path);
        assert_eq!(std::fs::read(&saved_copy)?, remote_bytes);
        assert_eq!(
            std::fs::read(&local_path)?,
            local_bytes,
            "local file must never be overwritten on divergence"
        );

        // 3. Visibility update route (contract 1.5, 204).
        client.set_visibility(&pref, Visibility::Public)?;

        let _ = handle.join();
        let reqs = seen.lock().map_err(|_| "lock")?;
        assert_eq!(reqs.len(), 5);
        assert!(
            reqs[0].starts_with("POST /v1/projects/alice/greenhouse-sensor/boards/main/revisions ")
        );
        assert!(reqs[4].starts_with("POST /v1/projects/alice/greenhouse-sensor/visibility "));
        Ok(())
    }

    #[test]
    fn remix_of_propagates_on_first_sync_and_clears_for_subsequent_uploads() -> TestResult {
        let _standards = sparksmith_core::library::standards::Context::fixture()?.enter();
        let dir = tempfile::tempdir()?;
        let original_bytes = b"PK\x03\x04public-community-board";
        let original_hash = bytes_hash(original_bytes);
        let remix_bytes = b"PK\x03\x04remixed-board-v1";
        let remix_hash = bytes_hash(remix_bytes);

        let share_reply = serde_json::to_vec(&json!({
            "project": { "publisher": "alice", "project": "esp-node" },
            "title": "ESP32 Sensor Node",
            "revision": {
                "sha256": original_hash.to_string(),
                "bytes": original_bytes.len(),
                "uploaded_at": 1_765_000_000u64
            },
            "licence": "MIT",
            "download": true,
            "bom": { "format": 1, "lines": [] }
        }))?;
        let upload_reply = serde_json::to_vec(&json!({
            "revision": {
                "sha256": remix_hash.to_string(),
                "bytes": remix_bytes.len(),
                "uploaded_at": 1_765_000_200u64
            },
            "machine": "Sparksmith on workstation"
        }))?;

        let (url, seen, handle) = spawn_fixture(vec![
            (200, "application/json", share_reply),
            (200, "application/octet-stream", original_bytes.to_vec()),
            (200, "application/json", upload_reply),
        ])?;

        let orig_ref = parse_project_ref("alice/esp-node")?;
        let downloaded = download_public_project(&url, &orig_ref, Some(original_hash), dir.path())?;
        assert_eq!(downloaded.title, "ESP32 Sensor Node");
        assert_eq!(downloaded.remix_of.project, orig_ref);
        assert_eq!(downloaded.remix_of.revision, original_hash);
        assert_eq!(std::fs::read(&downloaded.path)?, original_bytes);

        // Persist pending remix in sidecar store and reload.
        let store_path = dir.path().join("project-sync.json");
        let mut store = ProjectSyncStore::load_from(&store_path)?;
        store.set_pending_remix(&downloaded.path, downloaded.remix_of.clone());
        store.save_to(&store_path)?;
        let reloaded = ProjectSyncStore::load_from(&store_path)?;
        let pending = reloaded
            .pending_remix(&downloaded.path)
            .cloned()
            .ok_or("pending remix should survive store reload")?;
        assert_eq!(pending, downloaded.remix_of);

        // First upload carries `remix_of`; subsequent uploads omit it.
        let engine = sparksmith_core::Engine::demo()?;
        let bom = build_contract_bom(engine.project())?;
        let glb = b"glTF\x02\x00\x00\x00\x14\x00\x00\x00\x00\x00\x00\x00JSON";
        let png = b"\x89PNG\r\n\x1a\n";

        let upload1 = build_upload_with_remix(
            UploadInput {
                parent: None,
                visibility: Visibility::Public,
                licence: Some("MIT"),
                download: true,
                file_bytes: remix_bytes,
                model_glb: glb,
                top_png: png,
                bottom_png: png,
                bom: bom.clone(),
            },
            Some(pending.clone()),
        )?;
        assert_eq!(upload1.remix_of, Some(pending.clone()));

        let upload2 = build_upload_with_remix(
            UploadInput {
                parent: Some(remix_hash),
                visibility: Visibility::Public,
                licence: Some("MIT"),
                download: true,
                file_bytes: b"PK\x03\x04remixed-board-v2",
                model_glb: glb,
                top_png: png,
                bottom_png: png,
                bom,
            },
            Some(pending),
        )?;
        assert!(
            upload2.remix_of.is_none(),
            "subsequent revisions must omit remix_of"
        );

        let token = Secret::new("tok_remix_test").ok_or("test token")?;
        let client = ProjectSyncClient::new(&url, token)?;
        let my_ref = parse_project_ref("bob/my-esp-remix")?;
        let rev = client.upload_revision(&my_ref, &upload1)?;
        assert_eq!(rev.revision.sha256, remix_hash);

        let _ = handle.join();
        let reqs = seen.lock().map_err(|_| "lock")?;
        assert_eq!(reqs.len(), 3);
        assert!(reqs[0].starts_with("GET /v1/share/alice/esp-node "));
        assert!(
            !reqs[0].to_ascii_lowercase().contains("authorization:"),
            "public share fetch must not send an Authorization header"
        );
        assert!(reqs[1].starts_with("GET /v1/share/alice/esp-node/project.sparksmith "));
        assert!(reqs[2].contains("\"remix_of\""));
        assert!(reqs[2].contains("\"esp-node\""));
        Ok(())
    }

    #[test]
    fn fetch_public_projects_and_top_preview_work_without_account() -> TestResult {
        let board_hash = bytes_hash(b"PK\x03\x04board");
        let list_reply = serde_json::to_vec(&json!({
            "total": 1,
            "rows": [{
                "project": { "publisher": "alice", "project": "esp-node" },
                "title": "ESP32 Sensor Node",
                "revision": {
                    "sha256": board_hash.to_string(),
                    "bytes": 4096,
                    "uploaded_at": 1_765_000_000u64
                },
                "licence": "MIT",
                "download": true,
                "remix_count": 4,
                "updated_at": 1_765_000_100u64
            }]
        }))?;
        let top_png = b"\x89PNG\r\n\x1a\npreview".to_vec();

        let (url, seen, handle) = spawn_fixture(vec![
            (200, "application/json", list_reply),
            (200, "image/png", top_png.clone()),
        ])?;

        let reply = fetch_public_projects(
            &url,
            PublicProjectsQuery {
                page: Page::default(),
                sort: SyncProjectSort::Remixes,
            },
        )?;
        assert_eq!(reply.total, 1);
        assert_eq!(reply.rows.len(), 1);
        let row = &reply.rows[0];
        assert_eq!(row.remix_count, 4);
        assert_eq!(
            row.top_preview_route().target(),
            "/v1/share/alice/esp-node/top.png"
        );

        let fetched_png = fetch_share_top_preview(&url, row)?;
        assert_eq!(fetched_png, top_png);

        let _ = handle.join();
        let reqs = seen.lock().map_err(|_| "lock")?;
        assert_eq!(reqs.len(), 2);
        assert!(reqs[0].starts_with("GET /v1/projects?limit=50&offset=0&sort=remixes "));
        assert!(reqs[1].starts_with("GET /v1/share/alice/esp-node/top.png "));
        assert!(
            !reqs[0].to_ascii_lowercase().contains("authorization:"),
            "public Hub listing must not require or send auth"
        );
        Ok(())
    }
}
