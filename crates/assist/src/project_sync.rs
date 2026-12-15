//! App-side P6 Project Sync (`docs/parts-contract.md`, "Projects"):
//! content-addressed revision upload, parent divergence handling, revision
//! history, verified restore-to-new-file, visibility updates, and local
//! per-file sync tracking.
//!
//! Uses only the public `sparksmith-parts-contract` routes and reuses the
//! signed-in account bearer token stored in the OS keychain via
//! [`crate::model::keys::account_token_get`].
use crate::e2ee::{
    AccountKeypair, DekRecipient, HubE2eeClient, ProjectDek, decrypt_revision_asset,
    encrypt_revision_bundle, project_aad_id, unwrap_project_dek, validate_x25519_public_key_b64,
    wrap_dek_for_recipients_with_expected_epoch,
};
use crate::http::{Agents, Next, Silence};
use crate::hub_org::HubOrgClient;
use crate::hub_review::HubError;
use crate::model::Endpoint;
use crate::model::keys::Secret;
use serde::{Deserialize, Serialize};
use sparksmith_core::Project;
use sparksmith_core::rules::RuleProfile;
use sparksmith_hub_contract::account::Account;
use sparksmith_hub_contract::e2ee::{
    E2eeBlobAsset, E2eeEnvelope, E2eeProjectInit, E2eeRevisionEnvelopes, ProjectE2eePolicy,
    RecipientKind,
};
use sparksmith_hub_contract::fab_order::{FabProviderId, FabProvidersManifest};
use sparksmith_hub_contract::hash::{base64_encode, bytes_hash};
use sparksmith_hub_contract::ids::{BoardSlug, ContentHash};
use sparksmith_hub_contract::limits::{
    MAX_BOM_DESIGNATORS, MAX_BOM_LINES, MAX_BOM_VALUES, MAX_DESIGNATOR, MAX_LABEL, MAX_MACHINE,
    MAX_PROJECT_BYTES,
};
use sparksmith_hub_contract::project::{
    BOM_FORMAT, Bom, BomLine, BomValue, CreateProjectRequest, OwnerRevision, Previews,
    ProjectDetail, ProjectList, ProjectRef, ProjectUpload, PublicProjectRow, PublicProjectsQuery,
    PublicProjectsReply, RemixOf, RevisionEco, RevisionList, ShareFile, SharePage,
    UpdateProjectRequest,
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
pub use sparksmith_hub_contract::ids::{BoardSlug as SyncBoardSlug, ContentHash as SyncHash};
pub use sparksmith_hub_contract::project::{
    CreateProjectRequest as SyncCreateProjectRequest, OwnerRevision as SyncOwnerRevision,
    ProjectDetail as SyncProjectDetail, ProjectList as SyncProjectList,
    ProjectRef as SyncProjectRef, ProjectRow as SyncProjectRow, ProjectSort as SyncProjectSort,
    PublicProjectRow as SyncPublicProjectRow, PublicProjectsQuery as SyncPublicProjectsQuery,
    PublicProjectsReply as SyncPublicProjectsReply, RemixOf as SyncRemixOf,
    RevisionEco as SyncRevisionEco, RevisionList as SyncRevisionList, ShareFile as SyncShareFile,
    SharePage as SyncSharePage, UpdateProjectRequest as SyncUpdateProjectRequest,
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
    EpochConflict { message: String },
    #[error("{message}")]
    E2eeRequired { message: String },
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

    pub fn is_epoch_conflict(&self) -> bool {
        matches!(self, Self::EpochConflict { .. })
    }

    pub fn is_e2ee_required(&self) -> bool {
        matches!(self, Self::E2eeRequired { .. })
    }

    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Diverged { .. } => Some(codes::PROJECT_DIVERGED),
            Self::EpochConflict { .. } => Some(codes::E2EE_EPOCH_CONFLICT),
            Self::E2eeRequired { .. } => Some(codes::E2EE_REQUIRED),
            Self::Api { code, .. } => code.as_deref(),
            _ => None,
        }
    }
}

/// Per-board revision head tracked locally for a synced project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardSyncHead {
    pub last_sha256: ContentHash,
    #[serde(default)]
    pub uploaded_at: u64,
}

/// Sync metadata remembered per local `.sparksmith` file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalSyncRecord {
    pub project: ProjectRef,
    /// Legacy single-hash head kept for backward compatibility with older
    /// readers; board-aware callers MUST resolve parents via
    /// [`Self::parent_for_board`].
    pub last_sha256: ContentHash,
    /// Per-board revision heads (`board_slug -> BoardSyncHead`). Empty on
    /// legacy single-hash records created before per-board tracking.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub boards: BTreeMap<BoardSlug, BoardSyncHead>,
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

impl LocalSyncRecord {
    /// Construct a board-scoped local sync record with an explicit initial
    /// board head.
    #[allow(clippy::too_many_arguments)]
    pub fn new_for_board(
        project: ProjectRef,
        board: BoardSlug,
        last_sha256: ContentHash,
        visibility: Visibility,
        licence: Option<String>,
        download: bool,
        uploaded_at: u64,
        e2ee_enabled: bool,
    ) -> Self {
        let mut boards = BTreeMap::new();
        boards.insert(
            board,
            BoardSyncHead {
                last_sha256,
                uploaded_at,
            },
        );
        Self {
            project,
            last_sha256,
            boards,
            visibility,
            licence,
            download,
            uploaded_at,
            e2ee_enabled,
        }
    }

    /// Return the explicitly recorded head for `board`, if any.
    pub fn board_head(&self, board: &BoardSlug) -> Option<&BoardSyncHead> {
        self.boards.get(board)
    }

    /// Resolve the parent revision hash for `board`.
    ///
    /// - If `self.boards` explicitly tracks `board`, returns that board's head.
    /// - If `self.boards` is empty (legacy single-hash record) AND the local
    ///   container is unambiguously a single-board `main` project, falls back
    ///   to `self.last_sha256`.
    /// - Otherwise returns `None` so an unrelated board or ambiguous legacy
    ///   record is never misattributed.
    pub fn parent_for_board(
        &self,
        board: &BoardSlug,
        is_single_main_project: bool,
    ) -> Option<ContentHash> {
        if let Some(head) = self.boards.get(board) {
            return Some(head.last_sha256);
        }
        if self.boards.is_empty() && is_single_main_project && board.as_str() == "main" {
            return Some(self.last_sha256);
        }
        None
    }

    /// Whether this record came from a legacy single-hash store that cannot be
    /// unambiguously assigned to `board` without explicit migration.
    pub fn has_ambiguous_legacy_head(&self, board: &BoardSlug, is_multi_board: bool) -> bool {
        self.boards.is_empty() && (is_multi_board || board.as_str() != "main")
    }

    /// Update the tracked head for `board` while preserving all sibling board
    /// heads in `self.boards`.
    pub fn record_board_push(&mut self, board: BoardSlug, sha256: ContentHash, uploaded_at: u64) {
        self.boards.insert(
            board,
            BoardSyncHead {
                last_sha256: sha256,
                uploaded_at,
            },
        );
        self.last_sha256 = sha256;
        self.uploaded_at = uploaded_at;
    }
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
///
/// Since contract 1.14, `visibility`, `licence`, and `download` are optional:
/// ordinary revision pushes leave them as `None` so Hub preserves authoritative
/// server-side policy.
pub struct UploadInput<'a> {
    pub parent: Option<ContentHash>,
    pub visibility: Option<Visibility>,
    pub licence: Option<&'a str>,
    pub download: Option<bool>,
    pub file_bytes: &'a [u8],
    pub model_glb: &'a [u8],
    pub top_png: &'a [u8],
    pub bottom_png: &'a [u8],
    pub bom: Bom,
}

/// Optional metadata & privacy-bounded attachments for a [`ProjectUpload`].
#[derive(Clone, Debug, Default)]
pub struct UploadOptions {
    pub remix_of: Option<RemixOf>,
    pub eco: Option<RevisionEco>,
    pub e2ee: Option<E2eeEnvelope>,
    pub e2ee_assets: Option<E2eeRevisionEnvelopes>,
    pub encrypted_bom: Option<Vec<u8>>,
    pub fab_zip: Option<Vec<u8>>,
    pub compatible_fab_providers: Vec<FabProviderId>,
}

/// Assemble and locally validate a [`ProjectUpload`] before transmitting.
pub fn build_upload(input: UploadInput<'_>) -> Result<ProjectUpload, SyncError> {
    build_upload_with_options(input, UploadOptions::default())
}

/// Assemble and locally validate a [`ProjectUpload`] with optional `remix_of`
/// attribution (contract 1.6). Per the contract, `remix_of` is included only on
/// a project's first upload (`input.parent.is_none()`); subsequent revisions
/// omit it.
pub fn build_upload_with_remix(
    input: UploadInput<'_>,
    remix_of: Option<RemixOf>,
) -> Result<ProjectUpload, SyncError> {
    build_upload_with_options(
        input,
        UploadOptions {
            remix_of,
            ..Default::default()
        },
    )
}

/// Assemble and locally validate a [`ProjectUpload`] with optional `remix_of`
/// attribution (contract 1.6) and optional Zero-Knowledge E2EE [`E2eeEnvelope`]
/// header (contract 1.9).
pub fn build_upload_with_e2ee(
    input: UploadInput<'_>,
    remix_of: Option<RemixOf>,
    e2ee: Option<E2eeEnvelope>,
) -> Result<ProjectUpload, SyncError> {
    build_upload_with_options(
        input,
        UploadOptions {
            remix_of,
            e2ee,
            ..Default::default()
        },
    )
}

/// Assemble and locally validate a [`ProjectUpload`] with full contract 1.14
/// options (per-asset E2EE envelopes, encrypted BOM, optional ECO, and
/// public-only verified fabrication ZIP / compatible fab providers).
pub fn build_upload_with_options(
    input: UploadInput<'_>,
    options: UploadOptions,
) -> Result<ProjectUpload, SyncError> {
    if input.file_bytes.len() > MAX_PROJECT_BYTES {
        return Err(SyncError::Config(format!(
            "project file is {} bytes; the maximum upload is {MAX_PROJECT_BYTES} bytes",
            input.file_bytes.len()
        )));
    }
    let licence = match (input.visibility, input.licence.map(str::trim)) {
        (Some(Visibility::Public | Visibility::Link), None | Some("")) => {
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
    let e2ee = match (&options.e2ee, &options.e2ee_assets) {
        (Some(env), _) => Some(Box::new(env.clone())),
        (None, Some(assets)) => Some(Box::new(assets.project.clone())),
        (None, None) => None,
    };
    let (fab_zip, public_fab_zip_sha256) = match options.fab_zip {
        Some(bytes) => {
            let hash = bytes_hash(&bytes);
            (Some(base64_encode(&bytes)), Some(hash))
        }
        None => (None, None),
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
            options.remix_of
        } else {
            None
        },
        eco: options.eco.map(Box::new),
        e2ee,
        e2ee_assets: options.e2ee_assets.map(Box::new),
        encrypted_bom_b64: options.encrypted_bom.as_deref().map(base64_encode),
        fab_zip,
        public_fab_zip_sha256,
        compatible_fab_providers: options.compatible_fab_providers,
    };
    upload
        .decode()
        .map_err(|e| SyncError::Config(format!("sync payload failed validation: {e}")))?;
    Ok(upload)
}

/// Initial sharing settings applied ONLY when creating a brand-new project on Hub.
/// Existing projects preserve server-side policy unless changed explicitly via
/// [`ProjectSyncClient::update_project_settings`].
#[derive(Clone, Copy, Debug)]
pub struct InitialProjectSettings<'a> {
    pub visibility: Visibility,
    pub licence: Option<&'a str>,
    pub download: bool,
}

impl Default for InitialProjectSettings<'_> {
    fn default() -> Self {
        Self {
            visibility: Visibility::Private,
            licence: None,
            download: false,
        }
    }
}

/// Optional board model + shipped profiles used to build and attach a verified
/// public fabrication ZIP (`fab_zip`) and `compatible_fab_providers` on
/// **confirmed public, non-E2EE** revisions ONLY.
pub struct PublicFabContext<'a> {
    pub project: &'a Project,
    pub board_name: &'a str,
    pub shipped_profiles: &'a [RuleProfile],
    pub manifest: &'a FabProvidersManifest,
}

/// Organization escrow requirement & offline X25519 recipient public key used
/// when initializing E2EE (`RecipientKind::OrgEscrow`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OrgEscrowConfig<'a> {
    /// Organization slug / recipient ID bound into the `OrgEscrow` wrapped DEK
    /// (defaults to `project_detail.org_slug` or `project_ref.publisher`).
    pub org_id: Option<&'a str>,
    /// Base64-encoded 32-byte X25519 public key held offline by the organization.
    pub pubkey_b64: Option<&'a str>,
    /// When `true`, E2EE initialization fails closed if `pubkey_b64` is absent,
    /// empty, or not a valid 32-byte X25519 public key.
    pub required: bool,
}

/// Inputs to the single shared policy-aware sync entrypoint
/// ([`ProjectSyncClient::push_revision`]), used by BOTH Desktop and CLI.
pub struct PushRevisionRequest<'a> {
    pub project_ref: ProjectRef,
    pub board: BoardSlug,
    /// Project title used when atomically creating a brand-new project.
    pub title: &'a str,
    pub parent: Option<ContentHash>,
    /// Existing local sync record, if this file was synced previously.
    pub local_record: Option<&'a LocalSyncRecord>,
    /// Sharing settings used ONLY if the slug does not exist yet on Hub.
    pub initial_settings: Option<InitialProjectSettings<'a>>,
    /// Whether the caller explicitly asks to enable E2EE for this project.
    pub request_e2ee: bool,
    /// Opt-in flag when provisioning E2EE policy to allow browser WebCrypto previews.
    pub allow_browser_preview: bool,
    /// Raw plaintext `.sparksmith` file bytes.
    pub file_bytes: &'a [u8],
    /// Raw plaintext 3D preview GLB bytes.
    pub model_glb: &'a [u8],
    /// Raw plaintext top PNG render bytes.
    pub top_png: &'a [u8],
    /// Raw plaintext bottom PNG render bytes.
    pub bottom_png: &'a [u8],
    /// Plaintext contract BOM.
    pub bom: Bom,
    /// Optional remix attribution (included only on first upload).
    pub remix_of: Option<RemixOf>,
    /// Optional ECO metadata.
    pub eco: Option<RevisionEco>,
    /// Optional board model + shipped profiles for public-only `fab_zip` attachment.
    pub public_fab: Option<PublicFabContext<'a>>,
    /// Optional explicit account keypair (if `None`, loaded from OS keychain when E2EE is active).
    pub keypair: Option<&'a AccountKeypair>,
    /// Optional explicit recipient ID for initial DEK wrapping (defaults to `project_ref.publisher`).
    pub recipient_id: Option<&'a str>,
    /// Optional organization escrow policy & public key for wrapping the DEK to
    /// `RecipientKind::OrgEscrow` alongside the user's account key.
    pub org_escrow: Option<OrgEscrowConfig<'a>>,
}

/// Outcome of a shared policy-aware [`ProjectSyncClient::push_revision`] call.
#[derive(Clone, Debug, PartialEq)]
pub struct PushRevisionResult {
    pub revision: OwnerRevision,
    pub visibility: Visibility,
    pub licence: Option<String>,
    pub download: bool,
    pub e2ee_enabled: bool,
    pub key_epoch: Option<u32>,
    pub created_project: bool,
    pub public_fab_zip_sha256: Option<ContentHash>,
    /// Diagnostic reason if `build_public_hub_fab_zip` failed on a public
    /// non-E2EE push (surfaced to CLI JSON & Desktop logs instead of silently
    /// swallowed).
    pub public_fab_zip_error: Option<String>,
    pub compatible_fab_providers: Vec<FabProviderId>,
}

fn build_initial_e2ee_recipients(
    project_ref: &ProjectRef,
    project_detail: Option<&ProjectDetail>,
    server_policy: Option<&ProjectE2eePolicy>,
    caller_escrow: Option<&OrgEscrowConfig<'_>>,
    org_policy_escrow: Option<(&str, &str)>,
    recipient_id: &str,
    keypair: &AccountKeypair,
) -> Result<(Vec<DekRecipient>, Option<String>), SyncError> {
    let caller_key = caller_escrow
        .and_then(|c| c.pubkey_b64)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let server_key = server_policy
        .and_then(|p| p.org_escrow_pubkey_b64.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let fetched_org_key = org_policy_escrow
        .map(|(_, k)| k.trim())
        .filter(|s| !s.is_empty());

    if let (Some(ck), Some(sk)) = (caller_key, server_key)
        && ck != sk
    {
        return Err(SyncError::Config(
            "Organization escrow public key does not match the project's server E2EE policy. Refresh project sync settings before initializing E2EE."
                .into(),
        ));
    }

    let effective_key = server_key.or(fetched_org_key).or(caller_key);
    let escrow_required = caller_escrow.is_some_and(|c| c.required)
        || server_key.is_some()
        || fetched_org_key.is_some();

    if escrow_required && effective_key.is_none() {
        return Err(SyncError::Config(
            "Organization policy requires an escrow public key for E2EE projects, but no escrow public key is configured. Ask an organization admin to configure the offline escrow X25519 public key before initializing E2EE."
                .into(),
        ));
    }

    let mut recipients = Vec::with_capacity(2);
    recipients.push(DekRecipient {
        kind: RecipientKind::Account,
        id: recipient_id.to_owned(),
        x25519_pub_b64: keypair.public_key_b64(),
    });

    let org_escrow_pubkey_b64 = if let Some(key_b64) = effective_key {
        validate_x25519_public_key_b64(key_b64).map_err(|e| {
            SyncError::Config(format!(
                "Invalid organization escrow X25519 public key: {e}"
            ))
        })?;
        let org_id = caller_escrow
            .and_then(|c| c.org_id)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| org_policy_escrow.map(|(slug, _)| slug))
            .or_else(|| {
                project_detail
                    .and_then(|d| d.org_slug.as_ref())
                    .map(|s| s.as_str())
            })
            .unwrap_or_else(|| project_ref.publisher.as_str());
        recipients.push(DekRecipient {
            kind: RecipientKind::OrgEscrow,
            id: org_id.to_owned(),
            x25519_pub_b64: key_b64.to_owned(),
        });
        Some(key_b64.to_owned())
    } else {
        None
    };

    Ok((recipients, org_escrow_pubkey_b64))
}

fn map_hub_err(err: HubError) -> SyncError {
    match err {
        HubError::Config(m) => SyncError::Config(m),
        HubError::NotSignedIn(u) => SyncError::NotSignedIn(u),
        HubError::Http(m) => SyncError::Http(m),
        HubError::Api {
            status: 409,
            code: Some(c),
            message,
        } if c == codes::E2EE_EPOCH_CONFLICT => SyncError::EpochConflict { message },
        HubError::Api {
            status: 409,
            code: Some(c),
            message,
        } if c == codes::E2EE_REQUIRED => SyncError::E2eeRequired { message },
        HubError::Api {
            status,
            code,
            message,
        } => SyncError::Api {
            status,
            code,
            message,
        },
    }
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

    /// `POST /v1/projects` (`Route::CreateProject`) — create a holistic project
    /// (with optional atomic `e2ee_init` policy + epoch-1 wrapped DEKs, S2).
    pub fn create_project(&self, req: &CreateProjectRequest) -> Result<ProjectDetail, SyncError> {
        req.check()
            .map_err(|e| SyncError::Config(format!("invalid project creation request: {e}")))?;
        let body = serde_json::to_vec(req)
            .map_err(|e| SyncError::Config(format!("could not encode create project JSON: {e}")))?;
        let raw = self.request(
            "POST",
            &Route::CreateProject.path(),
            Some((&body, "application/json")),
            MAX_JSON_REPLY_BYTES,
        )?;
        serde_json::from_slice(&raw)
            .map_err(|e| SyncError::Http(format!("invalid create project reply JSON: {e}")))
    }

    /// `GET /v1/projects/{publisher}/{project}` (`Route::ProjectDetail`) —
    /// returns `Ok(None)` ONLY on confirmed `404 Not Found`; propagates all
    /// transient/network/5xx/auth errors so callers never mistake an outage for
    /// a new project (S1).
    pub fn get_project_detail(
        &self,
        project: &ProjectRef,
    ) -> Result<Option<ProjectDetail>, SyncError> {
        match self.get_json::<ProjectDetail>(&Route::ProjectDetail(project.clone()).path()) {
            Ok(detail) => Ok(Some(detail)),
            Err(SyncError::Api { status: 404, .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// `PATCH /v1/projects/{publisher}/{project}` (`Route::UpdateProject`) —
    /// explicitly update project metadata or sharing settings (`visibility`,
    /// `licence`, `download`) separately from ordinary revision pushes (S3).
    pub fn update_project_settings(
        &self,
        project: &ProjectRef,
        req: &UpdateProjectRequest,
    ) -> Result<ProjectDetail, SyncError> {
        req.check()
            .map_err(|e| SyncError::Config(format!("invalid project settings update: {e}")))?;
        let body = serde_json::to_vec(req)
            .map_err(|e| SyncError::Config(format!("could not encode update project JSON: {e}")))?;
        let raw = self.request(
            "PATCH",
            &Route::UpdateProject(project.clone()).path(),
            Some((&body, "application/json")),
            MAX_JSON_REPLY_BYTES,
        )?;
        serde_json::from_slice(&raw)
            .map_err(|e| SyncError::Http(format!("invalid update project reply JSON: {e}")))
    }

    /// `GET /v1/projects/{publisher}/{project}/boards/{board}/revisions/{sha256}`
    /// (`Route::BoardRevision`, 1.14) — direct board-scoped single-revision
    /// metadata lookup (works for revision 51+ without scanning pages, S4).
    pub fn get_board_revision(
        &self,
        project: &ProjectRef,
        board: &BoardSlug,
        sha256: ContentHash,
    ) -> Result<OwnerRevision, SyncError> {
        self.get_json(&Route::BoardRevision(project.clone(), board.clone(), sha256).path())
    }

    /// Shared policy-aware revision push used by BOTH Desktop and CLI (S1–S5 +
    /// public-only `fab_zip` & `compatible_fab_providers`).
    ///
    /// Guarantees:
    /// - **S1:** Aborts immediately on any transient/5xx lookup failure (never
    ///   falls back to default policy or replaces DEKs); passes `expected_epoch`
    ///   when initializing/rotating E2EE keys.
    /// - **S2:** For a brand-new encrypted slug, atomically creates the private
    ///   project + E2EE policy + epoch-1 wrapped DEKs in ONE `POST /v1/projects`
    ///   call without ever requiring a plaintext first upload.
    /// - **S3:** Ordinary revision pushes to existing projects ALWAYS omit
    ///   `visibility`, `licence`, and `download` (`None`) so Hub preserves
    ///   server-side policy.
    /// - **S4:** If server policy OR local sync state indicates E2EE, refuses
    ///   plaintext upload (always encrypts with DEK or fails clearly).
    /// - **S5:** Encrypts `.sparksmith`, `top`, `bottom`, `model`, and `bom`
    ///   with independent random 96-bit nonces and canonical `revision_aad`,
    ///   populating `e2ee_assets`, `e2ee`, and `encrypted_bom_b64`.
    /// - **Fab privacy boundary:** Attaches `fab_zip` and
    ///   `compatible_fab_providers` ONLY when `visibility == Public && !e2ee`.
    pub fn push_revision(
        &self,
        req: PushRevisionRequest<'_>,
    ) -> Result<PushRevisionResult, SyncError> {
        let e2ee_client = HubE2eeClient::new(self.base_url(), self.token.clone())
            .map_err(|e| SyncError::Config(e.to_string()))?;

        // 1. Confirmed server state lookup — NEVER swallow errors with unwrap_or_default() (S1).
        let project_detail = self.get_project_detail(&req.project_ref)?;
        let server_policy = e2ee_client
            .get_project_policy_confirmed(&req.project_ref)
            .map_err(map_hub_err)?;

        let server_e2ee = server_policy.as_ref().is_some_and(|p| p.enabled)
            || project_detail.as_ref().is_some_and(|d| d.e2ee_enabled);
        let local_e2ee = req.local_record.is_some_and(|r| r.e2ee_enabled);
        let must_encrypt = server_e2ee || local_e2ee || req.request_e2ee;

        if must_encrypt
            && project_detail
                .as_ref()
                .is_some_and(|d| d.visibility == Visibility::Public)
        {
            return Err(SyncError::Config(
                "Cannot upload an end-to-end encrypted revision to a public project. Change the project visibility to Private first."
                    .into(),
            ));
        }

        let mut created_project = false;
        let mut public_fab_zip_error: Option<String> = None;
        let effective_visibility: Visibility;
        let effective_licence: Option<String>;
        let effective_download: bool;

        let upload = if must_encrypt {
            let owned_kp;
            let keypair: &AccountKeypair = match req.keypair {
                Some(kp) => kp,
                None => {
                    owned_kp = crate::e2ee::keychain_load_keypair(self.base_url())
                        .map_err(|e| SyncError::Config(format!("E2EE keychain read failed: {e}")))?
                        .ok_or_else(|| {
                            SyncError::Config(
                                "This project requires Zero-Knowledge E2EE, but no account E2EE keypair is configured on this machine. Set up or import your Recovery Key under Settings › Libraries before syncing."
                                    .into(),
                            )
                        })?;
                    &owned_kp
                }
            };
            let project_id = project_aad_id(&req.project_ref);
            let recipient_id = req
                .recipient_id
                .unwrap_or_else(|| req.project_ref.publisher.as_str());

            let (dek, key_epoch) = if project_detail.is_none() {
                // S2: Brand-new encrypted slug — atomically create private project + policy + epoch 1 DEKs.
                let (recipients, org_escrow_pubkey_b64) = build_initial_e2ee_recipients(
                    &req.project_ref,
                    None,
                    server_policy.as_ref(),
                    req.org_escrow.as_ref(),
                    None,
                    recipient_id,
                    keypair,
                )?;
                let dek = ProjectDek::generate().map_err(|e| {
                    SyncError::Config(format!("could not generate project DEK: {e}"))
                })?;
                let epoch = 1u32;
                let deks = wrap_dek_for_recipients_with_expected_epoch(
                    &dek,
                    &project_id,
                    epoch,
                    Some(0),
                    &recipients,
                )
                .map_err(|e| {
                    SyncError::Config(format!("could not wrap initial project DEK: {e}"))
                })?;
                let policy = ProjectE2eePolicy {
                    enabled: true,
                    allow_browser_preview: req.allow_browser_preview,
                    key_epoch: epoch,
                    org_escrow_pubkey_b64,
                    expected_epoch: Some(0),
                };
                let init_licence = req
                    .initial_settings
                    .and_then(|s| s.licence)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| {
                        Spdx::parse(s)
                            .ok_or_else(|| SyncError::Config(format!("invalid licence '{s}'")))
                    })
                    .transpose()?;
                let title = if req.title.trim().is_empty() {
                    req.project_ref.project.as_str()
                } else {
                    req.title.trim()
                };
                let create_req = CreateProjectRequest {
                    publisher: req.project_ref.publisher.clone(),
                    project: req.project_ref.project.clone(),
                    title: title.to_owned(),
                    description: String::new(),
                    visibility: Visibility::Private,
                    org_slug: None,
                    licence: init_licence,
                    e2ee_init: Some(E2eeProjectInit { policy, deks }),
                };
                let created = self.create_project(&create_req)?;
                created_project = true;
                effective_visibility = created.visibility;
                effective_licence = created.licence.map(|l| l.as_str().to_owned());
                effective_download = false;
                (dek, epoch)
            } else if server_e2ee {
                // Existing encrypted project — unwrap existing DEK for active key_epoch (NEVER replace!).
                let detail = project_detail
                    .as_ref()
                    .ok_or_else(|| SyncError::Config("missing project detail".into()))?;
                effective_visibility = detail.visibility;
                effective_licence = detail.licence.as_ref().map(|l| l.as_str().to_owned());
                effective_download = req.local_record.is_some_and(|r| r.download);

                let active_epoch = server_policy
                    .as_ref()
                    .map(|p| p.key_epoch)
                    .filter(|&e| e > 0)
                    .unwrap_or(1);
                let deks = e2ee_client
                    .get_project_deks(&req.project_ref)
                    .map_err(map_hub_err)?;
                let dek =
                    unwrap_project_dek(keypair, &deks, &project_id, active_epoch).map_err(|e| {
                        SyncError::Integrity(format!(
                            "could not unwrap project DEK for epoch {active_epoch}: {e}"
                        ))
                    })?;
                (dek, active_epoch)
            } else {
                // Existing private project enabling E2EE for the first time — guard with expected_epoch!
                let detail = project_detail
                    .as_ref()
                    .ok_or_else(|| SyncError::Config("missing project detail".into()))?;
                effective_visibility = detail.visibility;
                effective_licence = detail.licence.as_ref().map(|l| l.as_str().to_owned());
                effective_download = req.local_record.is_some_and(|r| r.download);

                let current_epoch = server_policy.as_ref().map_or(0, |p| p.key_epoch);
                if local_e2ee && current_epoch > 0 {
                    return Err(SyncError::Config(
                        "Local sync record expects E2EE, but server policy reports E2EE disabled with non-zero epoch. Refusing to overwrite keys."
                            .into(),
                    ));
                }

                // If this project belongs to an organization and the caller did not
                // pass an explicit escrow config, query Hub's authoritative org policy
                // fail-closed so configured org escrow keys are never silently omitted.
                let fetched_org_escrow: Option<(String, String)> = if req.org_escrow.is_none()
                    && let Some(org_slug) = detail.org_slug.as_ref()
                {
                    let org_client = HubOrgClient::new(self.base_url(), self.token.clone())
                        .map_err(|e| SyncError::Config(e.to_string()))?;
                    let org_pol = org_client.get_org_policy(org_slug).map_err(|e| {
                        SyncError::Http(format!(
                            "Could not verify organization '{}' E2EE escrow policy ({e}). Refusing to initialize E2EE until policy can be confirmed.",
                            org_slug.as_str()
                        ))
                    })?;
                    org_pol
                        .escrow_pubkey_b64
                        .map(|k| (org_slug.as_str().to_owned(), k))
                } else {
                    None
                };

                let (recipients, org_escrow_pubkey_b64) = build_initial_e2ee_recipients(
                    &req.project_ref,
                    Some(detail),
                    server_policy.as_ref(),
                    req.org_escrow.as_ref(),
                    fetched_org_escrow
                        .as_ref()
                        .map(|(s, k)| (s.as_str(), k.as_str())),
                    recipient_id,
                    keypair,
                )?;
                let next_epoch = current_epoch.saturating_add(1);
                let dek = ProjectDek::generate().map_err(|e| {
                    SyncError::Config(format!("could not generate project DEK: {e}"))
                })?;
                let deks = wrap_dek_for_recipients_with_expected_epoch(
                    &dek,
                    &project_id,
                    next_epoch,
                    Some(current_epoch),
                    &recipients,
                )
                .map_err(|e| SyncError::Config(format!("could not wrap project DEK: {e}")))?;
                let _ = e2ee_client
                    .put_project_deks(&req.project_ref, &deks)
                    .map_err(map_hub_err)?;
                let policy = ProjectE2eePolicy {
                    enabled: true,
                    allow_browser_preview: req.allow_browser_preview,
                    key_epoch: next_epoch,
                    org_escrow_pubkey_b64,
                    expected_epoch: Some(current_epoch),
                };
                let _ = e2ee_client
                    .put_project_policy(&req.project_ref, &policy)
                    .map_err(map_hub_err)?;
                (dek, next_epoch)
            };

            // S5: Encrypt all 5 assets independently with canonical `revision_aad`.
            let bom_json = serde_json::to_vec(&req.bom)
                .map_err(|e| SyncError::Config(format!("could not encode BOM JSON: {e}")))?;
            let bundle = encrypt_revision_bundle(
                &dek,
                &req.project_ref,
                key_epoch,
                req.file_bytes,
                req.model_glb,
                req.top_png,
                req.bottom_png,
                &bom_json,
            )
            .map_err(|e| SyncError::Config(format!("E2EE encryption failed: {e}")))?;

            let project_env = bundle.envelopes.project.clone();
            build_upload_with_options(
                UploadInput {
                    parent: req.parent,
                    // S3: Ordinary revision pushes ALWAYS omit visibility/licence/download
                    // (and new E2EE projects were already created private via POST /v1/projects).
                    visibility: None,
                    licence: None,
                    download: None,
                    file_bytes: &bundle.project_ciphertext,
                    model_glb: &bundle.model_glb_ciphertext,
                    top_png: &bundle.top_png_ciphertext,
                    bottom_png: &bundle.bottom_png_ciphertext,
                    bom: empty_redacted_bom(),
                },
                UploadOptions {
                    remix_of: req.remix_of,
                    eco: req.eco,
                    e2ee: Some(project_env),
                    e2ee_assets: Some(bundle.envelopes),
                    encrypted_bom: Some(bundle.bom_ciphertext),
                    // Strictly forbidden on E2EE revisions.
                    fab_zip: None,
                    compatible_fab_providers: Vec::new(),
                },
            )?
        } else {
            // Plaintext revision push.
            let (upload_visibility, upload_licence, upload_download) =
                if let Some(detail) = &project_detail {
                    // S3: Existing project — ALWAYS omit visibility/licence/download so Hub
                    // preserves server-side policy!
                    effective_visibility = detail.visibility;
                    effective_licence = detail.licence.as_ref().map(|l| l.as_str().to_owned());
                    effective_download = req.local_record.is_some_and(|r| r.download);
                    (None, None, None)
                } else {
                    // Brand-new plaintext project — apply requested initial settings (default Private).
                    let init = req.initial_settings.unwrap_or_default();
                    effective_visibility = init.visibility;
                    effective_licence = init
                        .licence
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    effective_download = init.download;
                    (Some(init.visibility), init.licence, Some(init.download))
                };

            // Layer 4 Public Hub fab_zip & compatible_fab_providers hook:
            // ONLY when confirmed Public AND non-E2EE!
            let (fab_zip, compatible_fab_providers) = if effective_visibility == Visibility::Public
                && let Some(fab) = req.public_fab
            {
                let compat = sparksmith_io::fab_order::compute_compatible_fab_providers(
                    fab.project,
                    fab.manifest,
                    fab.shipped_profiles,
                );
                let zip_bytes = match sparksmith_io::fab_order::build_public_hub_fab_zip(
                    fab.project,
                    fab.board_name,
                ) {
                    Ok(pkg) => Some(pkg.zip_bytes),
                    Err(err) => {
                        public_fab_zip_error = Some(err.to_string());
                        None
                    }
                };
                (zip_bytes, compat)
            } else {
                (None, Vec::new())
            };

            build_upload_with_options(
                UploadInput {
                    parent: req.parent,
                    visibility: upload_visibility,
                    licence: upload_licence,
                    download: upload_download,
                    file_bytes: req.file_bytes,
                    model_glb: req.model_glb,
                    top_png: req.top_png,
                    bottom_png: req.bottom_png,
                    bom: req.bom,
                },
                UploadOptions {
                    remix_of: req.remix_of,
                    eco: req.eco,
                    e2ee: None,
                    e2ee_assets: None,
                    encrypted_bom: None,
                    fab_zip,
                    compatible_fab_providers,
                },
            )?
        };

        let public_fab_zip_sha256 = upload.public_fab_zip_sha256;
        let compatible_fab_providers = upload.compatible_fab_providers.clone();
        let key_epoch = upload.e2ee.as_ref().map(|e| e.key_epoch);
        let revision = self.upload_board_revision(&req.project_ref, &req.board, &upload)?;

        Ok(PushRevisionResult {
            revision,
            visibility: effective_visibility,
            licence: effective_licence,
            download: effective_download,
            e2ee_enabled: must_encrypt,
            key_epoch,
            created_project,
            public_fab_zip_sha256,
            public_fab_zip_error,
            compatible_fab_providers,
        })
    }

    /// Download a revision and transparently decrypt it locally when `envelope`
    /// is present (or when confirmed exact-revision metadata reports E2EE).
    ///
    /// - **S4:** When `envelope` is `None`, queries `Route::BoardRevision`
    ///   (`GET .../boards/{board}/revisions/{sha256}`) directly so revision 51+
    ///   resolves reliably, and aborts on any lookup error (NEVER returning raw
    ///   ciphertext bytes as plaintext!).
    /// - **S1:** Selects the wrapped DEK matching `env.key_epoch` via
    ///   `WrappedDekList::for_epoch(env.key_epoch)` so historical revisions
    ///   decrypt cleanly after key rotations.
    pub fn download_board_revision_decrypted(
        &self,
        project: &ProjectRef,
        board: &BoardSlug,
        sha256: ContentHash,
        envelope: Option<&E2eeEnvelope>,
        keypair: Option<&AccountKeypair>,
    ) -> Result<Vec<u8>, SyncError> {
        let resolved_envelope = match envelope {
            Some(env) => Some(env.clone()),
            None => {
                let meta = self.get_board_revision(project, board, sha256)?;
                meta.revision
                    .e2ee_assets
                    .as_ref()
                    .map(|assets| assets.project.clone())
                    .or_else(|| meta.revision.e2ee.as_deref().cloned())
            }
        };
        let raw = self.download_board_revision(project, board, sha256)?;
        let Some(env) = resolved_envelope else {
            return Ok(raw);
        };
        let owned_kp;
        let kp: &AccountKeypair = match keypair {
            Some(kp) => kp,
            None => {
                owned_kp = crate::e2ee::keychain_load_keypair(self.base_url())
                    .map_err(|e| SyncError::Config(format!("E2EE keychain read failed: {e}")))?
                    .ok_or_else(|| {
                        SyncError::Config(
                            "This revision is end-to-end encrypted. Import your Recovery Key under Settings › Libraries first."
                                .into(),
                        )
                    })?;
                &owned_kp
            }
        };
        let e2ee_client = HubE2eeClient::new(self.base_url(), self.token.clone())
            .map_err(|e| SyncError::Config(e.to_string()))?;
        let deks = e2ee_client.get_project_deks(project).map_err(map_hub_err)?;
        let project_id = project_aad_id(project);
        let dek = unwrap_project_dek(kp, &deks, &project_id, env.key_epoch)
            .map_err(|e| SyncError::Integrity(format!("could not unwrap project DEK: {e}")))?;
        decrypt_revision_asset(
            &dek,
            project.publisher.as_str(),
            project.project.as_str(),
            E2eeBlobAsset::File,
            &env,
            &raw,
        )
        .map_err(|e| SyncError::Integrity(format!("could not decrypt E2EE revision: {e}")))
    }

    /// Download a main-board revision and transparently decrypt it if E2EE.
    pub fn download_revision_decrypted(
        &self,
        project: &ProjectRef,
        sha256: ContentHash,
        envelope: Option<&E2eeEnvelope>,
    ) -> Result<Vec<u8>, SyncError> {
        self.download_board_revision_decrypted(project, &BoardSlug::main(), sha256, envelope, None)
    }

    /// Download a board revision (decrypting transparently if E2EE) and write
    /// it atomically to the exact path `target`, strictly refusing to overwrite
    /// an existing file (even if another process creates `target` mid-download, S4).
    pub fn restore_board_revision_to_path(
        &self,
        project: &ProjectRef,
        board: &BoardSlug,
        sha256: ContentHash,
        envelope: Option<&E2eeEnvelope>,
        keypair: Option<&AccountKeypair>,
        target: &Path,
    ) -> Result<PathBuf, SyncError> {
        let bytes =
            self.download_board_revision_decrypted(project, board, sha256, envelope, keypair)?;
        atomic_create_new_file(target, &bytes)?;
        Ok(target.to_path_buf())
    }

    /// Download a revision (decrypting transparently if E2EE) and publish it
    /// atomically as a brand-new sibling file (never overwriting `beside` or
    /// any existing file, even under concurrent races, S4).
    pub fn download_as_separate_file_decrypted(
        &self,
        project: &ProjectRef,
        sha256: ContentHash,
        envelope: Option<&E2eeEnvelope>,
        beside: &Path,
        tag: &str,
    ) -> Result<PathBuf, SyncError> {
        self.download_board_as_separate_file_decrypted(
            project,
            &BoardSlug::main(),
            sha256,
            envelope,
            beside,
            tag,
        )
    }

    /// Download a board-scoped revision (decrypting transparently if E2EE) and
    /// publish it atomically as a brand-new sibling file (never overwriting
    /// `beside` or any existing file, even under concurrent races, S4).
    pub fn download_board_as_separate_file_decrypted(
        &self,
        project: &ProjectRef,
        board: &BoardSlug,
        sha256: ContentHash,
        envelope: Option<&E2eeEnvelope>,
        beside: &Path,
        tag: &str,
    ) -> Result<PathBuf, SyncError> {
        let bytes =
            self.download_board_revision_decrypted(project, board, sha256, envelope, None)?;
        write_unique_sibling_file(beside, tag, sha256, &bytes)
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

    /// Download a revision and publish it atomically as a brand-new sibling file
    /// (never overwriting `beside` or any existing file). Used for both 409
    /// `project.diverged` conflict copies and history restores.
    pub fn download_as_separate_file(
        &self,
        project: &ProjectRef,
        sha256: ContentHash,
        beside: &Path,
        tag: &str,
    ) -> Result<PathBuf, SyncError> {
        let bytes = self.download_revision(project, sha256)?;
        write_unique_sibling_file(beside, tag, sha256, &bytes)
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
        "PATCH" => {
            let (bytes, ct) = body.unwrap_or((&[], "application/json"));
            agent
                .patch(url)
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
        "PUT" => {
            let (bytes, ct) = body.unwrap_or((&[], "application/json"));
            agent
                .put(url)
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
        if status == 409 {
            match code.as_deref() {
                Some(codes::PROJECT_DIVERGED) => return Err(SyncError::Diverged { message }),
                Some(codes::E2EE_EPOCH_CONFLICT) => {
                    return Err(SyncError::EpochConflict { message });
                }
                Some(codes::E2EE_REQUIRED) => return Err(SyncError::E2eeRequired { message }),
                _ => {}
            }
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

fn atomic_create_new_file(target: &Path, bytes: &[u8]) -> Result<(), SyncError> {
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| SyncError::Io(format!("cannot create {}: {e}", parent.display())))?;
    }
    sparksmith_io::persistence::atomic_create(target, bytes)
        .map_err(|e| SyncError::Io(format!("cannot create {}: {e}", target.display())))
}

fn is_already_exists_io(err: &sparksmith_io::Error) -> bool {
    matches!(
        err,
        sparksmith_io::Error::Io(io_err) if io_err.kind() == std::io::ErrorKind::AlreadyExists
    )
}

fn write_unique_named_file(
    dir: &Path,
    stem: &str,
    tag: &str,
    sha256: ContentHash,
    bytes: &[u8],
) -> Result<PathBuf, SyncError> {
    if !dir.as_os_str().is_empty() {
        std::fs::create_dir_all(dir)
            .map_err(|e| SyncError::Io(format!("cannot create {}: {e}", dir.display())))?;
    }
    let short = &sha256.to_string()[..8];
    for attempt in 1..=999u32 {
        let candidate = if attempt == 1 {
            dir.join(format!("{stem}-{tag}-{short}.sparksmith"))
        } else {
            dir.join(format!("{stem}-{tag}-{short}-{attempt}.sparksmith"))
        };
        match sparksmith_io::persistence::atomic_create(&candidate, bytes) {
            Ok(()) => return Ok(candidate),
            Err(err) if is_already_exists_io(&err) => continue,
            Err(err) => {
                return Err(SyncError::Io(format!(
                    "cannot create {}: {err}",
                    candidate.display()
                )));
            }
        }
    }
    Err(SyncError::Io(
        "could not find an unused filename for the downloaded project".into(),
    ))
}

fn write_unique_project_file(
    target_dir: &Path,
    stem: &str,
    tag: &str,
    sha256: ContentHash,
    bytes: &[u8],
) -> Result<PathBuf, SyncError> {
    let safe_stem = suggest_project_slug(stem);
    write_unique_named_file(target_dir, &safe_stem, tag, sha256, bytes)
}

fn write_unique_sibling_file(
    beside: &Path,
    tag: &str,
    sha256: ContentHash,
    bytes: &[u8],
) -> Result<PathBuf, SyncError> {
    let dir = beside.parent().unwrap_or_else(|| Path::new("."));
    let stem = beside
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("project");
    write_unique_named_file(dir, stem, tag, sha256, bytes)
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
            visibility: Some(Visibility::Public),
            licence: None,
            download: Some(true),
            file_bytes: file,
            model_glb: glb,
            top_png: png,
            bottom_png: png,
            bom: bom.clone(),
        });
        assert!(err.is_err(), "public upload without licence must fail");

        let ok = build_upload(UploadInput {
            parent: None,
            visibility: Some(Visibility::Private),
            licence: None,
            download: Some(false),
            file_bytes: file,
            model_glb: glb,
            top_png: png,
            bottom_png: png,
            bom,
        })?;
        assert_eq!(ok.visibility, Some(Visibility::Private));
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
            visibility: Some(Visibility::Private),
            licence: None,
            download: Some(false),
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
                boards: BTreeMap::new(),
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
            visibility: None,
            licence: None,
            download: None,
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
                visibility: Some(Visibility::Public),
                licence: Some("MIT"),
                download: Some(true),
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
                visibility: None,
                licence: None,
                download: None,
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
                featured: false,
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

    fn sample_project_detail_json(
        publisher: &str,
        project: &str,
        visibility: &str,
        e2ee_enabled: bool,
    ) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(&json!({
            "project": { "publisher": publisher, "project": project },
            "title": "Test Board",
            "description": "",
            "visibility": visibility,
            "licence": if visibility == "public" { serde_json::Value::String("MIT".into()) } else { serde_json::Value::Null },
            "role": "owner",
            "e2ee_enabled": e2ee_enabled,
            "updated_at": 1_765_000_000u64
        }))
    }

    fn extract_http_body(req: &str) -> &str {
        req.split_once("\r\n\r\n").map_or("", |(_, b)| b)
    }

    #[test]
    fn s1_transient_lookup_error_aborts_and_epoch_conflict_does_not_overwrite() -> TestResult {
        let kp = AccountKeypair::generate()?;
        let pref = parse_project_ref("alice/secret-board")?;
        let token = Secret::new("tok_s1").ok_or("tok")?;

        // A. Transient 500 on policy GET MUST abort immediately with zero key PUTs or revision POSTs.
        let detail_ok = sample_project_detail_json("alice", "secret-board", "private", true)?;
        let err_500 = serde_json::to_vec(&json!({
            "error": { "code": "internal", "message": "database timeout" }
        }))?;
        let (url, seen, handle) = spawn_fixture(vec![
            (200, "application/json", detail_ok.clone()),
            (500, "application/json", err_500),
        ])?;
        let client = ProjectSyncClient::new(&url, token.clone())?;
        let res = client.push_revision(PushRevisionRequest {
            project_ref: pref.clone(),
            board: BoardSlug::main(),
            title: "Secret Board",
            parent: None,
            local_record: None,
            initial_settings: None,
            request_e2ee: true,
            allow_browser_preview: false,
            file_bytes: b"PK\x03\x04secret",
            model_glb: b"glb",
            top_png: b"top",
            bottom_png: b"bot",
            bom: empty_redacted_bom(),
            remix_of: None,
            eco: None,
            public_fab: None,
            keypair: Some(&kp),
            recipient_id: None,
            org_escrow: None,
        });
        let _ = handle.join();
        assert!(res.is_err(), "transient 500 on policy GET must abort sync");
        let reqs = seen.lock().map_err(|_| "lock")?;
        assert_eq!(
            reqs.len(),
            2,
            "must not issue any PUT deks or POST revision"
        );

        // B. 409 e2ee.epoch_conflict while initializing E2EE on an existing project aborts cleanly.
        let detail_plain = sample_project_detail_json("alice", "secret-board", "private", false)?;
        let policy_disabled = serde_json::to_vec(&ProjectE2eePolicy::default())?;
        let conflict = serde_json::to_vec(&json!({
            "error": { "code": "e2ee.epoch_conflict", "message": "epoch moved to 1" }
        }))?;
        let (url2, seen2, handle2) = spawn_fixture(vec![
            (200, "application/json", detail_plain),
            (200, "application/json", policy_disabled),
            (409, "application/json", conflict),
        ])?;
        let client2 = ProjectSyncClient::new(&url2, token)?;
        let res2 = client2.push_revision(PushRevisionRequest {
            project_ref: pref,
            board: BoardSlug::main(),
            title: "Secret Board",
            parent: None,
            local_record: None,
            initial_settings: None,
            request_e2ee: true,
            allow_browser_preview: false,
            file_bytes: b"PK\x03\x04secret",
            model_glb: b"glb",
            top_png: b"top",
            bottom_png: b"bot",
            bom: empty_redacted_bom(),
            remix_of: None,
            eco: None,
            public_fab: None,
            keypair: Some(&kp),
            recipient_id: None,
            org_escrow: None,
        });
        let _ = handle2.join();
        assert!(res2.as_ref().is_err_and(SyncError::is_epoch_conflict));
        let reqs2 = seen2.lock().map_err(|_| "lock")?;
        assert_eq!(reqs2.len(), 3);
        assert!(reqs2[2].starts_with("PUT /v1/projects/alice/secret-board/e2ee/deks "));
        assert!(reqs2[2].contains("\"expected_epoch\":0"));
        Ok(())
    }

    #[test]
    fn s2_and_s5_new_encrypted_slug_creates_project_atomically_and_encrypts_all_assets()
    -> TestResult {
        let kp = AccountKeypair::generate()?;
        let pref = parse_project_ref("alice/new-secret")?;
        let not_found = serde_json::to_vec(&json!({
            "error": { "code": "registry.not_found", "message": "not found" }
        }))?;
        let created_detail = sample_project_detail_json("alice", "new-secret", "private", true)?;
        let dummy_sha = bytes_hash(b"cipher-placeholder");
        let rev_reply = serde_json::to_vec(&json!({
            "revision": {
                "sha256": dummy_sha.to_string(),
                "bytes": 64,
                "uploaded_at": 1_765_000_500u64
            },
            "machine": "Sparksmith on workstation"
        }))?;

        let (url, seen, handle) = spawn_fixture(vec![
            (404, "application/json", not_found.clone()),
            (404, "application/json", not_found),
            (200, "application/json", created_detail),
            (200, "application/json", rev_reply),
        ])?;

        let client = ProjectSyncClient::new(&url, Secret::new("tok_s2").ok_or("tok")?)?;
        let out = client.push_revision(PushRevisionRequest {
            project_ref: pref.clone(),
            board: BoardSlug::main(),
            title: "New Secret Controller",
            parent: None,
            local_record: None,
            initial_settings: None,
            request_e2ee: true,
            allow_browser_preview: true,
            file_bytes: b"PK\x03\x04plaintext-board-file",
            model_glb: b"glTF-plaintext-model",
            top_png: b"\x89PNG-top-plaintext",
            bottom_png: b"\x89PNG-bottom-plaintext",
            bom: empty_redacted_bom(),
            remix_of: None,
            eco: None,
            public_fab: None,
            keypair: Some(&kp),
            recipient_id: None,
            org_escrow: None,
        })?;
        let _ = handle.join();

        assert!(out.created_project);
        assert!(out.e2ee_enabled);
        assert_eq!(out.visibility, Visibility::Private);
        assert_eq!(out.key_epoch, Some(1));
        assert!(out.public_fab_zip_sha256.is_none());
        assert!(out.compatible_fab_providers.is_empty());

        let reqs = seen.lock().map_err(|_| "lock")?;
        assert_eq!(reqs.len(), 4);
        assert!(reqs[2].starts_with("POST /v1/projects "));
        let create_req: CreateProjectRequest = serde_json::from_str(extract_http_body(&reqs[2]))?;
        assert_eq!(create_req.visibility, Visibility::Private);
        let init = create_req.e2ee_init.ok_or("expected atomic e2ee_init")?;
        assert!(init.policy.enabled);
        assert!(init.policy.allow_browser_preview);
        assert_eq!(init.policy.key_epoch, 1);
        assert_eq!(init.policy.expected_epoch, Some(0));
        assert_eq!(init.deks.expected_epoch, Some(0));
        let dek = unwrap_project_dek(&kp, &init.deks, "alice/new-secret", 1)?;

        // Verify the revision upload carries per-asset envelopes, encrypted BOM,
        // NO plaintext leakage, and decrypts cleanly with canonical `revision_aad`.
        assert!(reqs[3].starts_with("POST /v1/projects/alice/new-secret/boards/main/revisions "));
        let upload: ProjectUpload = serde_json::from_str(extract_http_body(&reqs[3]))?;
        assert!(upload.visibility.is_none());
        assert!(upload.licence.is_none());
        assert!(upload.download.is_none());
        assert!(upload.fab_zip.is_none());
        let assets = upload.e2ee_assets.as_deref().ok_or("missing e2ee_assets")?;
        assets.check()?;
        assert_eq!(upload.e2ee.as_deref(), Some(&assets.project));
        let decoded = upload.decode()?;
        assert_eq!(
            decrypt_revision_asset(
                &dek,
                "alice",
                "new-secret",
                E2eeBlobAsset::File,
                &assets.project,
                &decoded.file
            )?,
            b"PK\x03\x04plaintext-board-file"
        );
        assert_eq!(
            decrypt_revision_asset(
                &dek,
                "alice",
                "new-secret",
                E2eeBlobAsset::Top,
                assets.top.as_ref().ok_or("top env")?,
                &decoded.top
            )?,
            b"\x89PNG-top-plaintext"
        );
        assert_eq!(
            decrypt_revision_asset(
                &dek,
                "alice",
                "new-secret",
                E2eeBlobAsset::Bottom,
                assets.bottom.as_ref().ok_or("bottom env")?,
                &decoded.bottom
            )?,
            b"\x89PNG-bottom-plaintext"
        );
        assert_eq!(
            decrypt_revision_asset(
                &dek,
                "alice",
                "new-secret",
                E2eeBlobAsset::Model,
                assets.model.as_ref().ok_or("model env")?,
                &decoded.model
            )?,
            b"glTF-plaintext-model"
        );
        let enc_bom = decoded.encrypted_bom.ok_or("missing encrypted_bom")?;
        let dec_bom = decrypt_revision_asset(
            &dek,
            "alice",
            "new-secret",
            E2eeBlobAsset::Bom,
            assets.bom.as_ref().ok_or("bom env")?,
            &enc_bom,
        )?;
        let parsed_bom: Bom = serde_json::from_slice(&dec_bom)?;
        assert_eq!(parsed_bom, empty_redacted_bom());
        Ok(())
    }

    #[test]
    fn s3_ordinary_push_preserves_server_visibility_and_settings_update_uses_patch() -> TestResult {
        let pref = parse_project_ref("alice/sensor")?;
        let file = b"PK\x03\x04board-v2";
        let sha = bytes_hash(file);
        let detail_private = sample_project_detail_json("alice", "sensor", "private", false)?;
        let policy_disabled = serde_json::to_vec(&ProjectE2eePolicy::default())?;
        let rev_reply = serde_json::to_vec(&json!({
            "revision": { "sha256": sha.to_string(), "bytes": file.len(), "uploaded_at": 1_765_001_000u64 },
            "machine": "Sparksmith on workstation"
        }))?;
        let patched_public = sample_project_detail_json("alice", "sensor", "public", false)?;

        let (url, seen, handle) = spawn_fixture(vec![
            (200, "application/json", detail_private),
            (200, "application/json", policy_disabled),
            (200, "application/json", rev_reply),
            (200, "application/json", patched_public),
        ])?;

        let client = ProjectSyncClient::new(&url, Secret::new("tok_s3").ok_or("tok")?)?;
        // Local record stalely says Public + MIT, while server was switched to Private by another client!
        let stale_local = LocalSyncRecord {
            project: pref.clone(),
            last_sha256: sha,
            boards: BTreeMap::new(),
            visibility: Visibility::Public,
            licence: Some("MIT".into()),
            download: true,
            uploaded_at: 1_765_000_000,
            e2ee_enabled: false,
        };
        let pushed = client.push_revision(PushRevisionRequest {
            project_ref: pref.clone(),
            board: BoardSlug::main(),
            title: "Sensor",
            parent: Some(sha),
            local_record: Some(&stale_local),
            initial_settings: Some(InitialProjectSettings {
                visibility: Visibility::Public,
                licence: Some("MIT"),
                download: true,
            }),
            request_e2ee: false,
            allow_browser_preview: false,
            file_bytes: file,
            model_glb: b"glb",
            top_png: b"top",
            bottom_png: b"bot",
            bom: empty_redacted_bom(),
            remix_of: None,
            eco: None,
            public_fab: None,
            keypair: None,
            recipient_id: None,
            org_escrow: None,
        })?;
        assert_eq!(pushed.visibility, Visibility::Private);

        let updated = client.update_project_settings(
            &pref,
            &UpdateProjectRequest {
                visibility: Some(Visibility::Public),
                licence: Spdx::parse("MIT"),
                download: Some(true),
                ..Default::default()
            },
        )?;
        assert_eq!(updated.visibility, Visibility::Public);

        let _ = handle.join();
        let reqs = seen.lock().map_err(|_| "lock")?;
        assert_eq!(reqs.len(), 4);
        let upload_body = extract_http_body(&reqs[2]);
        assert!(
            !upload_body.contains("\"visibility\""),
            "ordinary revision push MUST omit visibility so Hub preserves private state: {upload_body}"
        );
        assert!(
            !upload_body.contains("\"licence\""),
            "ordinary revision push MUST omit licence: {upload_body}"
        );
        assert!(
            !upload_body.contains("\"download\""),
            "ordinary revision push MUST omit download: {upload_body}"
        );
        assert!(reqs[3].starts_with("PATCH /v1/projects/alice/sensor "));
        Ok(())
    }

    #[test]
    fn s4_exact_revision_restore_handles_historical_epoch_failed_meta_and_atomic_no_overwrite()
    -> TestResult {
        let dir = tempfile::tempdir()?;
        let kp = AccountKeypair::generate()?;
        let pref = parse_project_ref("alice/encrypted-hist")?;
        let dek1 = ProjectDek::generate()?;
        let dek2 = ProjectDek::generate()?;
        let recipients = [DekRecipient {
            kind: RecipientKind::Account,
            id: "alice".into(),
            x25519_pub_b64: kp.public_key_b64(),
        }];
        let mut deks = wrap_dek_for_recipients_with_expected_epoch(
            &dek1,
            "alice/encrypted-hist",
            1,
            Some(0),
            &recipients,
        )?;
        let deks2 = wrap_dek_for_recipients_with_expected_epoch(
            &dek2,
            "alice/encrypted-hist",
            2,
            Some(1),
            &recipients,
        )?;
        deks.deks.extend(deks2.deks);

        // Encrypt revision #51 under historical epoch 1.
        let plaintext = b"PK\x03\x04revision-51-plaintext";
        let (env1, ct1) = crate::e2ee::encrypt_revision_asset(
            &dek1,
            "alice",
            "encrypted-hist",
            E2eeBlobAsset::File,
            1,
            plaintext,
        )?;
        let ct1_sha = bytes_hash(&ct1);

        let rev_meta = serde_json::to_vec(&json!({
            "revision": {
                "sha256": ct1_sha.to_string(),
                "bytes": ct1.len(),
                "uploaded_at": 1_765_000_051u64,
                "e2ee": env1
            },
            "machine": "Sparksmith on desktop"
        }))?;
        let deks_json = serde_json::to_vec(&deks)?;
        let err_500 = serde_json::to_vec(&json!({
            "error": { "code": "internal", "message": "meta unavailable" }
        }))?;

        let (url, seen, handle) = spawn_fixture(vec![
            // Restore #1: succeeds via exact Route::BoardRevision + historical epoch 1 DEK
            (200, "application/json", rev_meta.clone()),
            (200, "application/octet-stream", ct1.clone()),
            (200, "application/json", deks_json.clone()),
            // Restore #2: metadata lookup fails with 500 -> MUST NOT return raw ciphertext!
            (500, "application/json", err_500),
            // Restore #3: target path already exists -> atomic_create refuses to clobber!
            (200, "application/json", rev_meta),
            (200, "application/octet-stream", ct1),
            (200, "application/json", deks_json),
        ])?;

        let client = ProjectSyncClient::new(&url, Secret::new("tok_s4").ok_or("tok")?)?;
        let dest = dir.path().join("rev51.sparksmith");
        let restored = client.restore_board_revision_to_path(
            &pref,
            &BoardSlug::main(),
            ct1_sha,
            None,
            Some(&kp),
            &dest,
        )?;
        assert_eq!(restored, dest);
        assert_eq!(std::fs::read(&dest)?, plaintext);

        // Failed metadata lookup MUST fail, NEVER returning raw ciphertext bytes.
        let failed = client.download_board_revision_decrypted(
            &pref,
            &BoardSlug::main(),
            ct1_sha,
            None,
            Some(&kp),
        );
        assert!(failed.is_err());

        // Attempting to restore onto an already-existing file MUST fail without clobbering it.
        std::fs::write(&dest, b"existing-user-work")?;
        let clobber_attempt = client.restore_board_revision_to_path(
            &pref,
            &BoardSlug::main(),
            ct1_sha,
            None,
            Some(&kp),
            &dest,
        );
        assert!(clobber_attempt.is_err());
        assert_eq!(std::fs::read(&dest)?, b"existing-user-work");

        let _ = handle.join();
        let reqs = seen.lock().map_err(|_| "lock")?;
        assert!(reqs[0].starts_with(&format!(
            "GET /v1/projects/alice/encrypted-hist/boards/main/revisions/{ct1_sha} "
        )));
        Ok(())
    }

    #[test]
    fn public_non_e2ee_push_attaches_fab_zip_and_private_never_does() -> TestResult {
        let _standards = sparksmith_core::library::standards::Context::fixture()?.enter();
        let engine = sparksmith_core::Engine::demo()?;
        let bom = build_contract_bom(engine.project())?;
        let manifest = FabProvidersManifest::builtin_defaults();
        let shipped_profiles = Vec::new();
        let file = b"PK\x03\x04public-demo";
        let sha = bytes_hash(file);
        let not_found = serde_json::to_vec(&json!({
            "error": { "code": "registry.not_found", "message": "not found" }
        }))?;
        let rev_reply = serde_json::to_vec(&json!({
            "revision": { "sha256": sha.to_string(), "bytes": file.len(), "uploaded_at": 1_765_002_000u64 },
            "machine": "Sparksmith on workstation"
        }))?;

        // Private project MUST NEVER attach fab_zip or compatible_fab_providers.
        let (url, seen, handle) = spawn_fixture(vec![
            (404, "application/json", not_found.clone()),
            (404, "application/json", not_found),
            (200, "application/json", rev_reply),
        ])?;
        let client = ProjectSyncClient::new(&url, Secret::new("tok_fab").ok_or("tok")?)?;
        let pref = parse_project_ref("alice/private-board")?;
        let pushed = client.push_revision(PushRevisionRequest {
            project_ref: pref,
            board: BoardSlug::main(),
            title: "Private Board",
            parent: None,
            local_record: None,
            initial_settings: Some(InitialProjectSettings {
                visibility: Visibility::Private,
                licence: None,
                download: false,
            }),
            request_e2ee: false,
            allow_browser_preview: false,
            file_bytes: file,
            model_glb: b"glb",
            top_png: b"top",
            bottom_png: b"bot",
            bom,
            remix_of: None,
            eco: None,
            public_fab: Some(PublicFabContext {
                project: engine.project(),
                board_name: "Private Board",
                shipped_profiles: &shipped_profiles,
                manifest: &manifest,
            }),
            keypair: None,
            recipient_id: None,
            org_escrow: None,
        })?;
        let _ = handle.join();
        assert!(pushed.public_fab_zip_sha256.is_none());
        assert!(pushed.compatible_fab_providers.is_empty());
        let reqs = seen.lock().map_err(|_| "lock")?;
        let upload: ProjectUpload = serde_json::from_str(extract_http_body(&reqs[2]))?;
        assert!(upload.fab_zip.is_none());
        assert!(upload.public_fab_zip_sha256.is_none());
        assert!(upload.compatible_fab_providers.is_empty());
        Ok(())
    }

    #[test]
    fn org_escrow_pubkey_wraps_dek_for_account_and_escrow_and_escrow_decrypts_revision()
    -> TestResult {
        let user_kp = AccountKeypair::generate()?;
        let escrow_kp = AccountKeypair::generate()?;
        let escrow_pub_b64 = escrow_kp.public_key_b64();
        let pref = parse_project_ref("acme/escrowed-ctrl")?;

        let not_found = serde_json::to_vec(&json!({
            "error": { "code": "registry.not_found", "message": "not found" }
        }))?;
        let created_detail = sample_project_detail_json("acme", "escrowed-ctrl", "private", true)?;
        let dummy_sha = bytes_hash(b"cipher-escrow");
        let rev_reply = serde_json::to_vec(&json!({
            "revision": {
                "sha256": dummy_sha.to_string(),
                "bytes": 64,
                "uploaded_at": 1_765_003_000u64
            },
            "machine": "Sparksmith on workstation"
        }))?;

        // 1. Brand-new encrypted project with org escrow key supplied -> atomic E2eeProjectInit.
        let (url, seen, handle) = spawn_fixture(vec![
            (404, "application/json", not_found.clone()),
            (404, "application/json", not_found),
            (200, "application/json", created_detail),
            (200, "application/json", rev_reply.clone()),
        ])?;
        let client = ProjectSyncClient::new(&url, Secret::new("tok_escrow").ok_or("tok")?)?;
        let out = client.push_revision(PushRevisionRequest {
            project_ref: pref.clone(),
            board: BoardSlug::main(),
            title: "Escrowed Controller",
            parent: None,
            local_record: None,
            initial_settings: None,
            request_e2ee: true,
            allow_browser_preview: false,
            file_bytes: b"PK\x03\x04escrow-recoverable-board",
            model_glb: b"glTF-escrow-model",
            top_png: b"\x89PNG-escrow-top",
            bottom_png: b"\x89PNG-escrow-bottom",
            bom: empty_redacted_bom(),
            remix_of: None,
            eco: None,
            public_fab: None,
            keypair: Some(&user_kp),
            recipient_id: Some("acct-alice"),
            org_escrow: Some(OrgEscrowConfig {
                org_id: Some("acme-hw"),
                pubkey_b64: Some(&escrow_pub_b64),
                required: true,
            }),
        })?;
        let _ = handle.join();
        assert!(out.created_project);
        assert!(out.e2ee_enabled);

        let reqs = seen.lock().map_err(|_| "lock")?;
        assert_eq!(reqs.len(), 4);
        let create_req: CreateProjectRequest = serde_json::from_str(extract_http_body(&reqs[2]))?;
        create_req.check()?;
        let init = create_req.e2ee_init.ok_or("expected e2ee_init")?;
        assert_eq!(
            init.policy.org_escrow_pubkey_b64.as_deref(),
            Some(escrow_pub_b64.as_str())
        );
        assert_eq!(init.deks.deks.len(), 2);
        assert!(init.deks.deks.iter().any(|d| {
            d.recipient_kind == RecipientKind::Account && d.recipient_id == "acct-alice"
        }));
        assert!(init.deks.deks.iter().any(|d| {
            d.recipient_kind == RecipientKind::OrgEscrow && d.recipient_id == "acme-hw"
        }));

        // Prove the user AND the offline org escrow private key unwrap the EXACT same DEK,
        // and the escrow key decrypts the pushed revision payload cleanly!
        let user_dek = unwrap_project_dek(&user_kp, &init.deks, "acme/escrowed-ctrl", 1)?;
        let escrow_dek = unwrap_project_dek(&escrow_kp, &init.deks, "acme/escrowed-ctrl", 1)?;
        assert_eq!(user_dek.as_bytes(), escrow_dek.as_bytes());

        let upload: ProjectUpload = serde_json::from_str(extract_http_body(&reqs[3]))?;
        let assets = upload.e2ee_assets.as_deref().ok_or("missing e2ee_assets")?;
        let decoded = upload.decode()?;
        assert_eq!(
            decrypt_revision_asset(
                &escrow_dek,
                "acme",
                "escrowed-ctrl",
                E2eeBlobAsset::File,
                &assets.project,
                &decoded.file
            )?,
            b"PK\x03\x04escrow-recoverable-board"
        );
        assert_eq!(
            decrypt_revision_asset(
                &escrow_dek,
                "acme",
                "escrowed-ctrl",
                E2eeBlobAsset::Model,
                assets.model.as_ref().ok_or("model env")?,
                &decoded.model
            )?,
            b"glTF-escrow-model"
        );

        // 2. Existing private org-owned project enabling E2EE without caller_escrow
        //    automatically fetches authoritative GET /v1/orgs/{org}/policy and wraps OrgEscrow!
        let org_project_detail = serde_json::to_vec(&json!({
            "project": { "publisher": "acme", "project": "escrowed-ctrl" },
            "title": "Escrowed Controller",
            "description": "",
            "visibility": "private",
            "org_slug": "acme-hw",
            "role": "owner",
            "e2ee_enabled": false,
            "updated_at": 1_765_003_100u64
        }))?;
        let policy_disabled = serde_json::to_vec(&ProjectE2eePolicy::default())?;
        let org_policy_with_escrow = serde_json::to_vec(&json!({
            "require_e2ee": true,
            "escrow_pubkey_b64": escrow_pub_b64
        }))?;
        let deks_ack =
            serde_json::to_vec(&sparksmith_hub_contract::e2ee::WrappedDekList::default())?;
        let policy_ack = serde_json::to_vec(&ProjectE2eePolicy {
            enabled: true,
            allow_browser_preview: false,
            key_epoch: 1,
            org_escrow_pubkey_b64: Some(escrow_pub_b64.clone()),
            expected_epoch: Some(0),
        })?;
        let (url2, seen2, handle2) = spawn_fixture(vec![
            (200, "application/json", org_project_detail),
            (200, "application/json", policy_disabled),
            (200, "application/json", org_policy_with_escrow),
            (200, "application/json", deks_ack),
            (200, "application/json", policy_ack),
            (200, "application/json", rev_reply),
        ])?;
        let client2 = ProjectSyncClient::new(&url2, Secret::new("tok_escrow2").ok_or("tok")?)?;
        let out2 = client2.push_revision(PushRevisionRequest {
            project_ref: pref,
            board: BoardSlug::main(),
            title: "Escrowed Controller",
            parent: None,
            local_record: None,
            initial_settings: None,
            request_e2ee: true,
            allow_browser_preview: false,
            file_bytes: b"PK\x03\x04org-policy-escrow-board",
            model_glb: b"glb",
            top_png: b"top",
            bottom_png: b"bot",
            bom: empty_redacted_bom(),
            remix_of: None,
            eco: None,
            public_fab: None,
            keypair: Some(&user_kp),
            recipient_id: Some("acct-alice"),
            org_escrow: None,
        })?;
        let _ = handle2.join();
        assert!(out2.e2ee_enabled);

        let reqs2 = seen2.lock().map_err(|_| "lock")?;
        assert_eq!(reqs2.len(), 6);
        assert!(reqs2[2].starts_with("GET /v1/orgs/acme-hw/policy "));
        assert!(reqs2[3].starts_with("PUT /v1/projects/acme/escrowed-ctrl/e2ee/deks "));
        let put_deks: sparksmith_hub_contract::e2ee::WrappedDekList =
            serde_json::from_str(extract_http_body(&reqs2[3]))?;
        assert_eq!(put_deks.deks.len(), 2);
        assert!(put_deks.deks.iter().any(|d| {
            d.recipient_kind == RecipientKind::OrgEscrow && d.recipient_id == "acme-hw"
        }));
        let put_policy: ProjectE2eePolicy = serde_json::from_str(extract_http_body(&reqs2[4]))?;
        assert_eq!(
            put_policy.org_escrow_pubkey_b64.as_deref(),
            Some(escrow_pub_b64.as_str())
        );
        let escrow_dek2 = unwrap_project_dek(&escrow_kp, &put_deks, "acme/escrowed-ctrl", 1)?;
        let upload2: ProjectUpload = serde_json::from_str(extract_http_body(&reqs2[5]))?;
        let assets2 = upload2
            .e2ee_assets
            .as_deref()
            .ok_or("missing e2ee_assets")?;
        let decoded2 = upload2.decode()?;
        assert_eq!(
            decrypt_revision_asset(
                &escrow_dek2,
                "acme",
                "escrowed-ctrl",
                E2eeBlobAsset::File,
                &assets2.project,
                &decoded2.file
            )?,
            b"PK\x03\x04org-policy-escrow-board"
        );
        Ok(())
    }

    #[test]
    fn required_org_escrow_missing_or_invalid_pubkey_fails_closed() -> TestResult {
        let user_kp = AccountKeypair::generate()?;
        let pref = parse_project_ref("acme/escrow-required")?;
        let not_found = serde_json::to_vec(&json!({
            "error": { "code": "registry.not_found", "message": "not found" }
        }))?;

        // A. Required escrow with None pubkey fails closed before POST /v1/projects.
        let (url, seen, handle) = spawn_fixture(vec![
            (404, "application/json", not_found.clone()),
            (404, "application/json", not_found.clone()),
        ])?;
        let client = ProjectSyncClient::new(&url, Secret::new("tok_req").ok_or("tok")?)?;
        let res = client.push_revision(PushRevisionRequest {
            project_ref: pref.clone(),
            board: BoardSlug::main(),
            title: "Escrow Required",
            parent: None,
            local_record: None,
            initial_settings: None,
            request_e2ee: true,
            allow_browser_preview: false,
            file_bytes: b"PK\x03\x04secret",
            model_glb: b"glb",
            top_png: b"top",
            bottom_png: b"bot",
            bom: empty_redacted_bom(),
            remix_of: None,
            eco: None,
            public_fab: None,
            keypair: Some(&user_kp),
            recipient_id: None,
            org_escrow: Some(OrgEscrowConfig {
                org_id: Some("acme-hw"),
                pubkey_b64: None,
                required: true,
            }),
        });
        let _ = handle.join();
        let Err(err) = res else {
            return Err("expected missing required escrow key to fail closed".into());
        };
        assert!(
            err.to_string().contains("escrow public key"),
            "expected actionable escrow error, got: {err}"
        );
        assert_eq!(
            seen.lock().map_err(|_| "lock")?.len(),
            2,
            "must fail closed before POST /v1/projects or revision upload"
        );

        // B. Malformed escrow public key also fails closed before POST /v1/projects.
        let (url2, seen2, handle2) = spawn_fixture(vec![
            (404, "application/json", not_found.clone()),
            (404, "application/json", not_found),
        ])?;
        let client2 = ProjectSyncClient::new(&url2, Secret::new("tok_bad").ok_or("tok")?)?;
        let res2 = client2.push_revision(PushRevisionRequest {
            project_ref: pref,
            board: BoardSlug::main(),
            title: "Escrow Invalid",
            parent: None,
            local_record: None,
            initial_settings: None,
            request_e2ee: true,
            allow_browser_preview: false,
            file_bytes: b"PK\x03\x04secret",
            model_glb: b"glb",
            top_png: b"top",
            bottom_png: b"bot",
            bom: empty_redacted_bom(),
            remix_of: None,
            eco: None,
            public_fab: None,
            keypair: Some(&user_kp),
            recipient_id: None,
            org_escrow: Some(OrgEscrowConfig {
                org_id: Some("acme-hw"),
                pubkey_b64: Some("not-valid-base64!!!"),
                required: true,
            }),
        });
        let _ = handle2.join();
        let Err(err2) = res2 else {
            return Err("expected invalid escrow key to fail closed".into());
        };
        assert!(
            err2.to_string().contains("Invalid organization escrow"),
            "expected actionable invalid escrow key error, got: {err2}"
        );
        assert_eq!(seen2.lock().map_err(|_| "lock")?.len(), 2);
        Ok(())
    }

    #[test]
    fn local_sync_record_tracks_per_board_heads_and_reads_legacy_safely()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let pref = parse_project_ref("alice/dual-system")?;
        let sha_main =
            ContentHash::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                .ok_or("main sha")?;
        let sha_sensor =
            ContentHash::parse("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
                .ok_or("sensor sha")?;
        let main_slug = BoardSlug::main();
        let sensor_slug = BoardSlug::parse("sensor").ok_or("sensor slug")?;

        // Legacy single-hash JSON without `boards` field deserializes cleanly.
        let legacy_json = serde_json::json!({
            "project": { "publisher": "alice", "project": "dual-system" },
            "last_sha256": sha_main.to_string(),
            "visibility": "private",
            "download": false,
            "uploaded_at": 1_765_000_000u64,
            "e2ee_enabled": false
        });
        let legacy: LocalSyncRecord = serde_json::from_value(legacy_json)?;
        assert!(legacy.boards.is_empty());
        // Single-board `main` safely reads legacy `last_sha256`.
        assert_eq!(legacy.parent_for_board(&main_slug, true), Some(sha_main));
        assert!(!legacy.has_ambiguous_legacy_head(&main_slug, false));
        // Multi-board or non-main refuses to silently attribute legacy hash!
        assert_eq!(legacy.parent_for_board(&main_slug, false), None);
        assert_eq!(legacy.parent_for_board(&sensor_slug, false), None);
        assert!(legacy.has_ambiguous_legacy_head(&main_slug, true));
        assert!(legacy.has_ambiguous_legacy_head(&sensor_slug, false));

        // Board-aware record tracks independent heads per board and round-trips through JSON.
        let mut rec = LocalSyncRecord::new_for_board(
            pref,
            main_slug.clone(),
            sha_main,
            Visibility::Private,
            None,
            false,
            100,
            false,
        );
        rec.record_board_push(sensor_slug.clone(), sha_sensor, 200);
        let roundtrip: LocalSyncRecord = serde_json::from_slice(&serde_json::to_vec(&rec)?)?;
        assert_eq!(
            roundtrip.parent_for_board(&main_slug, false),
            Some(sha_main)
        );
        assert_eq!(
            roundtrip.parent_for_board(&sensor_slug, false),
            Some(sha_sensor)
        );
        assert!(!roundtrip.has_ambiguous_legacy_head(&sensor_slug, true));
        Ok(())
    }

    #[test]
    fn public_push_surfaces_public_fab_zip_error_instead_of_swallowing()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let pref = parse_project_ref("alice/no-profile-public")?;
        let sha =
            ContentHash::parse("cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc")
                .ok_or("sha")?;
        let detail_public = serde_json::to_vec(&serde_json::json!({
            "project": { "publisher": "alice", "project": "no-profile-public" },
            "title": "Public Board",
            "description": "",
            "visibility": "public",
            "licence": "MIT",
            "role": "owner",
            "e2ee_enabled": false,
            "updated_at": 1_765_000_000u64
        }))?;
        let policy_off = serde_json::to_vec(&serde_json::json!({
            "enabled": false,
            "allow_browser_preview": false,
            "key_epoch": 0
        }))?;
        let rev_reply = serde_json::to_vec(&serde_json::json!({
            "revision": {
                "sha256": sha.to_string(),
                "bytes": 16,
                "uploaded_at": 1_765_000_100u64
            },
            "machine": "test"
        }))?;
        let (url, _seen, handle) = spawn_fixture(vec![
            (200, "application/json", detail_public),
            (200, "application/json", policy_off),
            (200, "application/json", rev_reply),
        ])?;
        let client = ProjectSyncClient::new(&url, Secret::new("tok_fab_err").ok_or("tok")?)?;

        // Build a project with NO fab profile so `build_public_hub_fab_zip` fails deterministically.
        let mut engine = sparksmith_core::Engine::demo()?;
        let mut file = engine.to_file();
        file.project.rules.profile = None;
        engine.replace_document(file)?;

        let pushed = client.push_revision(PushRevisionRequest {
            project_ref: pref,
            board: BoardSlug::main(),
            title: "Public Board",
            parent: None,
            local_record: None,
            initial_settings: None,
            request_e2ee: false,
            allow_browser_preview: false,
            file_bytes: b"PK\x03\x04public-board",
            model_glb: b"glb",
            top_png: b"top",
            bottom_png: b"bot",
            bom: empty_redacted_bom(),
            remix_of: None,
            eco: None,
            public_fab: Some(PublicFabContext {
                project: engine.project(),
                board_name: "public-board",
                shipped_profiles: &[],
                manifest: &FabProvidersManifest::builtin_defaults(),
            }),
            keypair: None,
            recipient_id: None,
            org_escrow: None,
        })?;
        let _ = handle.join();
        assert!(pushed.public_fab_zip_sha256.is_none());
        let fab_err = pushed
            .public_fab_zip_error
            .as_deref()
            .ok_or("expected public_fab_zip_error to be surfaced instead of swallowed")?;
        assert!(!fab_err.trim().is_empty(), "diagnostic should be non-empty");
        Ok(())
    }
}
