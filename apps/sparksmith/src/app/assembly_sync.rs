//! 1-Click Holistic Hub Sync for Multi-Board Assemblies (Pillar 1 S4):
//!
//! Orchestrates the complete atomic workflow off the UI thread:
//! 1. **Fail-closed preflight:** Refuse immediately with an actionable message if
//!    any pinned board reference is missing or stale.
//! 2. **Push changed boards:** For each child board whose canonical `.sparksmith`
//!    revision differs from the last synced head for that exact `BoardSlug`, push
//!    via [`ProjectSyncClient::push_revision`] and upsert board metadata via
//!    [`HubOrgClient::upsert_board`].
//! 3. **Export & upload Studio PBR `assembly.glb` to CAS:** Build via the single
//!    shared [`crate::assembly_ui::build_assembly_glb_scene`] + `export_assembly_glb`
//!    and upload to `PUT /v1/projects/{pub}/{proj}/assemblies/blobs/{sha256}`.
//! 4. **Publish immutable assembly snapshot:** Send [`CreateAssemblyRequest`] with
//!    pinned `AssemblyPin::Pcb` / `AssemblyPin::Mechanical` entries, `erc_report`,
//!    `unified_bom`, and hop-by-hop `net_index` via [`HubOrgClient::create_assembly`].
//! 5. **Fetch rolled-up BOM & 3D `ProjectNote` pins:** Pull [`RolledUpBom`] and
//!    3D-anchored `ProjectNote`s back into the live `Workspace::Assembly` viewport.

use crate::assembly_ui::{
    AssemblyInspectorState, AssemblyNotePin, LoadedAssembly, build_assembly_glb_scene,
    build_net_index_json,
};
use sparksmith_assembly::{BoardSourceRef, BoardSubstrate};
use sparksmith_assist::hub_org::{
    AssemblyBlobReceipt, AssemblyE2eePolicy, AssemblyPin, AssemblySnapshotReply, BoardSlug,
    BoardSubstrateKind, CreateAssemblyRequest, E2EE_ASSEMBLY_UNSUPPORTED_CODE, HubOrgClient,
    RolledUpBom, UpsertBoardRequest, format_assembly_hub_error,
};
use sparksmith_assist::hub_review::HubReviewClient;
use sparksmith_assist::project_sync::{
    LocalSyncRecord, ProjectSyncClient, ProjectSyncStore, PushRevisionRequest, build_contract_bom,
    parse_project_ref,
};
use sparksmith_core::format::{EditorFile, FILE_VERSION};
use sparksmith_core::geometry::Transform3;
use sparksmith_core::library::Drafts;
use sparksmith_core::model::Project;
use sparksmith_hub_contract::hash::bytes_hash;
use sparksmith_hub_contract::ids::ContentHash;
use sparksmith_hub_contract::project::ProjectRef;
use sparksmith_hub_contract::review::{
    CreateNoteRequest, NoteStatus, NoteStatusFilter, NoteView, ProjectNote,
};
use sparksmith_solidcraft::export::export_assembly_glb;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{SystemTime, UNIX_EPOCH};

/// Progress stages emitted by the background holistic sync worker.
#[derive(Clone, Debug, PartialEq)]
pub enum HolisticSyncEvent {
    Stage(String),
    /// Emitted immediately after Hub confirms each individual child board push,
    /// including before any later child or GLB upload might fail.
    BoardHeadConfirmed {
        registry_url: String,
        project_ref: ProjectRef,
        board_slug: BoardSlug,
        sha256: ContentHash,
    },
    Done(HolisticSyncOutcome),
    Failed(String),
}

/// Completed result of a 1-click holistic Hub sync.
#[derive(Clone, Debug, PartialEq)]
pub struct HolisticSyncOutcome {
    pub project_ref: ProjectRef,
    pub assembly_id: Option<String>,
    pub assembly_rev: u64,
    pub boards_pushed: usize,
    pub boards_unchanged: usize,
    /// Every child board head confirmed (pushed or reused unchanged) during this sync.
    pub confirmed_board_heads: BTreeMap<BoardSlug, ContentHash>,
    pub preview_glb_sha256: ContentHash,
    pub preview_glb_bytes: u64,
    pub rolled_up_bom: Option<RolledUpBom>,
    pub notes_3d: Vec<AssemblyNotePin>,
    /// Non-fatal warnings if the snapshot committed on Hub but follow-up BOM or
    /// 3D review note retrieval failed.
    pub follow_up_warnings: Vec<String>,
}

/// Result of dropping a persistent 3D `ProjectNote` pin on Hub.
#[derive(Clone, Debug)]
enum NotePinEvent {
    Created(AssemblyNotePin),
    Failed(String),
}

/// Owned snapshot prepared on the UI thread and handed to the background sync worker.
pub struct HolisticSyncSnapshot {
    pub project_ref: ProjectRef,
    pub registry_url: String,
    pub assembly_id: Option<String>,
    pub loaded: LoadedAssembly,
    pub known_board_heads: BTreeMap<BoardSlug, ContentHash>,
}

/// Input payload for pushing one unique board revision during holistic Hub sync.
pub struct BoardPushInput<'a> {
    pub project_ref: &'a ProjectRef,
    pub board_slug: &'a BoardSlug,
    pub title: &'a str,
    pub parent: Option<ContentHash>,
    pub project: &'a Project,
    pub drafts: &'a Drafts,
    pub substrate: BoardSubstrateKind,
    /// True ONLY when `board_slug` is not yet registered in the Hub project's
    /// board table. Existing boards MUST NOT be clobbered with `upsert_board`.
    pub is_new_board: bool,
}

/// 3D anchor and body for creating a persistent Hub `ProjectNote` pin.
pub struct NotePinAnchor {
    pub node_key: String,
    pub local_pos_mm: [f64; 3],
    pub normal_dir: [f32; 3],
    pub body: String,
}

/// Backend abstraction enabling both live Hub HTTP execution and deterministic
/// unit/integration tests without network access.
pub trait HolisticSyncBackend {
    /// Authoritative project + organization E2EE policy check executed BEFORE
    /// pushing boards, generating GLB/BOM/net-index, or transmitting any bytes.
    fn check_assembly_e2ee_policy(
        &mut self,
        project_ref: &ProjectRef,
    ) -> Result<AssemblyE2eePolicy, String>;

    fn push_board_revision(&mut self, input: BoardPushInput<'_>) -> Result<ContentHash, String>;

    fn upload_assembly_blob(
        &mut self,
        project_ref: &ProjectRef,
        sha256: &ContentHash,
        bytes: &[u8],
        content_type: &str,
    ) -> Result<AssemblyBlobReceipt, String>;

    fn create_assembly(
        &mut self,
        project_ref: &ProjectRef,
        req: &CreateAssemblyRequest,
    ) -> Result<AssemblySnapshotReply, String>;

    fn fetch_rolled_up_bom(
        &mut self,
        project_ref: &ProjectRef,
        assembly_rev: u64,
    ) -> Result<Option<RolledUpBom>, String>;

    fn list_project_notes(&mut self, project_ref: &ProjectRef) -> Result<Vec<ProjectNote>, String>;
}

/// Live Hub implementation backed by `ProjectSyncClient`, `HubOrgClient`, and `HubReviewClient`.
struct LiveHubBackend {
    sync: ProjectSyncClient,
    org: HubOrgClient,
    review: HubReviewClient,
}

impl LiveHubBackend {
    fn from_keychain(registry_url: &str) -> Result<Self, String> {
        let sync = ProjectSyncClient::from_keychain(registry_url)
            .map_err(|e| format!("Sign in to Sparksmith Hub before syncing: {e}"))?;
        let org = HubOrgClient::from_keychain(registry_url)
            .map_err(|e| format!("Sign in to Sparksmith Hub before syncing: {e}"))?;
        let review = HubReviewClient::from_keychain(registry_url)
            .map_err(|e| format!("Sign in to Sparksmith Hub before syncing: {e}"))?;
        Ok(Self { sync, org, review })
    }
}

impl HolisticSyncBackend for LiveHubBackend {
    fn check_assembly_e2ee_policy(
        &mut self,
        project_ref: &ProjectRef,
    ) -> Result<AssemblyE2eePolicy, String> {
        self.org
            .fetch_assembly_e2ee_policy(project_ref)
            .map_err(|e| format_assembly_hub_error("Could not verify Hub E2EE policy", &e))
    }

    fn push_board_revision(&mut self, input: BoardPushInput<'_>) -> Result<ContentHash, String> {
        let BoardPushInput {
            project_ref,
            board_slug,
            title,
            parent,
            project,
            drafts,
            substrate,
            is_new_board,
        } = input;
        let editor_file = EditorFile {
            version: FILE_VERSION,
            project: project.clone(),
            drafts: drafts.clone(),
        };
        let file_bytes =
            sparksmith_io::encode_board_container_bytes(&editor_file, board_slug.as_str())
                .map_err(|e| format!("Could not pack board '{}': {e}", board_slug))?;
        let previews = sparksmith_solidcraft::project_preview::build_sync_previews(project, None)
            .map_err(|e| {
            format!("Could not render previews for board '{}': {e}", board_slug)
        })?;
        let bom = build_contract_bom(project)
            .map_err(|e| format!("Could not build BOM for board '{}': {e}", board_slug))?;

        let pushed = self
            .sync
            .push_revision(PushRevisionRequest {
                project_ref: project_ref.clone(),
                board: board_slug.clone(),
                title,
                parent,
                local_record: None,
                initial_settings: None,
                request_e2ee: false,
                allow_browser_preview: false,
                file_bytes: &file_bytes,
                model_glb: &previews.model_glb,
                top_png: &previews.top_png,
                bottom_png: &previews.bottom_png,
                bom,
                remix_of: None,
                eco: None,
                public_fab: None,
                keypair: None,
                recipient_id: None,
                org_slug: None,
                org_escrow: None,
            })
            .map_err(|e| {
                if e.is_e2ee_required() || e.code() == Some(E2EE_ASSEMBLY_UNSUPPORTED_CODE) {
                    format!(
                        "Refused ({E2EE_ASSEMBLY_UNSUPPORTED_CODE}): project requires E2EE while pushing board '{}': {e}",
                        board_slug
                    )
                } else {
                    format!("Failed pushing board '{}': {e}", board_slug)
                }
            })?;

        // Only register metadata for newly added boards; NEVER clobber existing
        // Hub board metadata (`quantity_per_unit`, `role`, `title`) on re-sync.
        if is_new_board {
            self.org
                .upsert_board(
                    project_ref,
                    board_slug,
                    &UpsertBoardRequest {
                        title: title.to_owned(),
                        role: None,
                        substrate,
                        quantity_per_unit: None,
                    },
                )
                .map_err(|e| {
                    format_assembly_hub_error(
                        &format!(
                            "Failed registering new board '{}' metadata on Hub",
                            board_slug
                        ),
                        &e,
                    )
                })?;
        }
        Ok(pushed.revision.revision.sha256)
    }

    fn upload_assembly_blob(
        &mut self,
        project_ref: &ProjectRef,
        sha256: &ContentHash,
        bytes: &[u8],
        content_type: &str,
    ) -> Result<AssemblyBlobReceipt, String> {
        self.org
            .upload_assembly_blob(project_ref, sha256, bytes, content_type)
            .map_err(|e| format_assembly_hub_error("Failed uploading assembly .glb blob", &e))
    }

    fn create_assembly(
        &mut self,
        project_ref: &ProjectRef,
        req: &CreateAssemblyRequest,
    ) -> Result<AssemblySnapshotReply, String> {
        self.org
            .create_assembly(project_ref, req)
            .map_err(|e| format_assembly_hub_error("Failed creating Hub assembly snapshot", &e))
    }

    fn fetch_rolled_up_bom(
        &mut self,
        project_ref: &ProjectRef,
        assembly_rev: u64,
    ) -> Result<Option<RolledUpBom>, String> {
        self.org
            .fetch_project_bom(project_ref, Some(assembly_rev))
            .map(Some)
            .map_err(|e| format!("Could not load rolled-up BOM: {e}"))
    }

    fn list_project_notes(&mut self, project_ref: &ProjectRef) -> Result<Vec<ProjectNote>, String> {
        self.review
            .list_notes(project_ref, Some(NoteStatusFilter::All))
            .map_err(|e| format!("Could not load 3D review notes: {e}"))
    }
}

/// Fail-closed preflight verification before any Hub sync or release.
pub fn validate_assembly_for_sync(loaded: &LoadedAssembly) -> Result<(), String> {
    loaded.check_release_ready().map_err(|err| {
        if err.starts_with("Export blocked") {
            err.replacen("Export blocked", "Holistic Hub sync blocked", 1)
        } else {
            err
        }
    })
}

fn enforce_plaintext_assembly_policy(
    policy: &AssemblyE2eePolicy,
    context: &str,
) -> Result<(), String> {
    if policy.e2ee_enforced() {
        let scope = if policy.org_require_e2ee {
            "organization enforces Zero-Knowledge E2EE"
        } else {
            "project has Zero-Knowledge E2EE enabled"
        };
        return Err(format!(
            "Refused ({E2EE_ASSEMBLY_UNSUPPORTED_CODE}): {context} blocked because this {scope}. Multi-board 3D assembly uploads and 3D assembly notes are refused until encrypted assembly sync is supported (0 assembly bytes generated or sent)."
        ));
    }
    Ok(())
}

fn fail_closed_unknown_policy(context: &str, err: &str) -> String {
    if err.contains(E2EE_ASSEMBLY_UNSUPPORTED_CODE) {
        return err.to_owned();
    }
    format!(
        "Refused ({E2EE_ASSEMBLY_UNSUPPORTED_CODE}): {context} blocked because project/organization E2EE policy could not be verified ({err}). Refusing fail-closed with 0 assembly bytes generated or sent."
    )
}

/// Strictly resolve a placement's target [`BoardSlug`] without silent
/// normalization or fallback to `main`.
fn resolve_entry_board_slug(entry: &sparksmith_assembly::BoardEntry) -> Result<BoardSlug, String> {
    let raw_slug = match entry.source_ref() {
        Some(BoardSourceRef::ContainerBoard { board_id }) => board_id,
        Some(BoardSourceRef::ExternalProject {
            board_id: Some(board_id),
            ..
        }) => board_id,
        Some(BoardSourceRef::ExternalProject {
            project_path,
            board_id: None,
        }) => {
            return Err(format!(
                "Cannot sync placement '{}': external project '{project_path}' must declare an explicit valid board_id.",
                entry.id
            ));
        }
        None => {
            return Err(format!(
                "Cannot sync placement '{}': missing board source identifier.",
                entry.id
            ));
        }
    };
    BoardSlug::parse(raw_slug).ok_or_else(|| {
        format!(
            "Cannot sync placement '{}' (board_id {:?}): identifier is invalid for Hub. No changes were sent.",
            entry.id, raw_slug
        )
    })
}

/// Execute the full 1-click holistic Hub sync pipeline against `backend`.
#[cfg(test)]
pub fn run_holistic_sync_with<B: HolisticSyncBackend>(
    snapshot: &HolisticSyncSnapshot,
    backend: &mut B,
    on_stage: impl FnMut(&str),
) -> Result<HolisticSyncOutcome, String> {
    run_holistic_sync_with_hooks(snapshot, backend, on_stage, |_, _, _| {})
}

/// Execute the full 1-click holistic Hub sync pipeline against `backend`,
/// invoking `on_board_confirmed` immediately after EACH child board push is
/// accepted by Hub (so partial successes persist even if a later board or GLB
/// upload fails).
pub fn run_holistic_sync_with_hooks<B: HolisticSyncBackend>(
    snapshot: &HolisticSyncSnapshot,
    backend: &mut B,
    mut on_stage: impl FnMut(&str),
    mut on_board_confirmed: impl FnMut(&BoardSlug, ContentHash, &AssemblyE2eePolicy),
) -> Result<HolisticSyncOutcome, String> {
    validate_assembly_for_sync(&snapshot.loaded)?;

    // Validate EVERY board slug strictly BEFORE any network call or export.
    let mut entry_slugs: Vec<(&sparksmith_assembly::BoardEntry, BoardSlug)> =
        Vec::with_capacity(snapshot.loaded.spec.boards.len());
    for entry in &snapshot.loaded.spec.boards {
        let board_slug = resolve_entry_board_slug(entry)?;
        entry_slugs.push((entry, board_slug));
    }

    // Step 0 (P0 Fail-Closed E2EE Preflight): fetch authoritative project + org
    // E2EE policy BEFORE pushing boards, exporting GLB, or sending ANY bytes.
    on_stage("Verifying Hub E2EE policy…");
    let policy = backend
        .check_assembly_e2ee_policy(&snapshot.project_ref)
        .map_err(|err| fail_closed_unknown_policy("multi-board assembly sync", &err))?;
    enforce_plaintext_assembly_policy(&policy, "multi-board assembly sync")?;

    let mut existing_board_slugs: BTreeSet<BoardSlug> = policy
        .existing_boards
        .iter()
        .map(|b| b.board.clone())
        .collect();

    let mut boards_pushed = 0usize;
    let mut boards_unchanged = 0usize;
    let mut confirmed_board_heads: BTreeMap<BoardSlug, ContentHash> = BTreeMap::new();
    let mut working_heads = snapshot.known_board_heads.clone();
    let mut child_pins: Vec<AssemblyPin> = Vec::with_capacity(entry_slugs.len());

    // Step 1: Sync each UNIQUE child board revision ONCE, then emit one
    // `AssemblyPin::Pcb` per placement (`id` = occurrence_id, `board` = board_id).
    on_stage("Pushing changed boards…");
    for (entry, board_slug) in &entry_slugs {
        let project = snapshot
            .loaded
            .projects
            .get(&entry.id)
            .ok_or_else(|| format!("Pinned placement '{}' is missing.", entry.id))?;
        let drafts = snapshot
            .loaded
            .drafts
            .get(&entry.id)
            .cloned()
            .unwrap_or_default();
        let rb = snapshot
            .loaded
            .resolved
            .boards
            .get(&entry.id)
            .ok_or_else(|| format!("Placement '{}' transform is not resolved.", entry.id))?;
        let substrate = map_substrate(&entry.substrate);

        let revision_sha256 = if let Some(&already_resolved) = confirmed_board_heads.get(board_slug)
        {
            // Repeated placement of an already-synced unique board design:
            // reuse its exact confirmed revision SHA without pushing twice!
            already_resolved
        } else {
            let title = entry
                .title
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or(&project.name);
            let editor_file = EditorFile {
                version: FILE_VERSION,
                project: project.clone(),
                drafts: drafts.clone(),
            };
            let local_bytes =
                sparksmith_io::encode_board_container_bytes(&editor_file, board_slug.as_str())
                    .map_err(|e| format!("Could not hash board '{}': {e}", entry.id))?;
            let local_sha = bytes_hash(&local_bytes);
            let known_head = working_heads.get(board_slug).copied();

            let sha = if known_head == Some(local_sha) {
                boards_unchanged += 1;
                local_sha
            } else {
                on_stage(&format!("Pushing board '{}'…", board_slug));
                let is_new_board = !existing_board_slugs.contains(board_slug);
                let pushed_sha = backend.push_board_revision(BoardPushInput {
                    project_ref: &snapshot.project_ref,
                    board_slug,
                    title,
                    parent: known_head,
                    project,
                    drafts: &drafts,
                    substrate,
                    is_new_board,
                })?;
                boards_pushed += 1;
                existing_board_slugs.insert(board_slug.clone());
                working_heads.insert(board_slug.clone(), pushed_sha);
                on_board_confirmed(board_slug, pushed_sha, &policy);
                pushed_sha
            };
            confirmed_board_heads.insert(board_slug.clone(), sha);
            sha
        };

        child_pins.push(AssemblyPin::Pcb {
            id: entry.id.clone(),
            board: board_slug.clone(),
            revision_sha256,
            substrate,
            transform_mm_deg: transform3_to_mm_deg(&rb.transform),
            quantity_per_unit: None,
            role: None,
        });
    }

    // Step 1b: Re-verify E2EE policy before generating/uploading readable GLB
    // if board pushes occurred, catching policy flips between stages cleanly.
    if boards_pushed > 0 {
        let post_board_policy = backend
            .check_assembly_e2ee_policy(&snapshot.project_ref)
            .map_err(|err| fail_closed_unknown_policy("assembly GLB upload", &err))?;
        enforce_plaintext_assembly_policy(&post_board_policy, "assembly GLB upload")?;
    }

    // Step 2: Export Studio PBR `assembly.glb` and upload to Hub CAS.
    on_stage("Exporting Studio PBR assembly.glb…");
    let glb_scene = build_assembly_glb_scene(&snapshot.loaded)?;
    let glb_bytes =
        export_assembly_glb(&glb_scene).map_err(|e| format!("Assembly .glb export failed: {e}"))?;
    let glb_sha = bytes_hash(&glb_bytes);

    on_stage("Uploading assembly.glb to Hub CAS…");
    let receipt = backend.upload_assembly_blob(
        &snapshot.project_ref,
        &glb_sha,
        &glb_bytes,
        "model/gltf-binary",
    )?;

    // Step 3: Publish immutable `CreateAssemblyRequest`.
    on_stage("Publishing assembly snapshot…");
    let assembly_manifest = serde_json::to_value(&snapshot.loaded.spec)
        .map_err(|e| format!("Could not serialize assembly manifest: {e}"))?;
    let erc_report = serde_json::to_value(&snapshot.loaded.report).ok();
    let unified_bom = serde_json::to_value(&snapshot.loaded.unified_bom).ok();
    let net_index = Some(build_net_index_json(&snapshot.loaded));

    let req = CreateAssemblyRequest {
        assembly_manifest,
        child_pins,
        preview_glb_sha256: receipt.sha256,
        erc_report,
        unified_bom,
        net_index,
        e2ee: None,
    };
    let created = backend.create_assembly(&snapshot.project_ref, &req)?;

    // Step 4: Fetch rolled-up BOM & 3D ProjectNote pins (non-fatal follow-up:
    // surface retrieval errors honestly without losing the committed snapshot).
    on_stage("Loading rolled-up BOM & 3D review pins…");
    let mut follow_up_warnings = Vec::new();
    let rolled_up_bom = match backend.fetch_rolled_up_bom(&snapshot.project_ref, created.rev) {
        Ok(bom) => bom,
        Err(err) => {
            follow_up_warnings.push(format!(
                "Assembly rev #{} committed, but rolled-up BOM could not be fetched: {err}",
                created.rev
            ));
            None
        }
    };
    let valid_node_keys = collect_valid_node_keys(&snapshot.loaded);
    let notes_3d = match backend.list_project_notes(&snapshot.project_ref) {
        Ok(raw_notes) => project_notes_to_pins(
            &raw_notes,
            created.rev,
            snapshot.assembly_id.as_deref(),
            &valid_node_keys,
        ),
        Err(err) => {
            follow_up_warnings.push(format!(
                "Assembly rev #{} committed, but 3D review notes could not be fetched: {err}",
                created.rev
            ));
            Vec::new()
        }
    };

    Ok(HolisticSyncOutcome {
        project_ref: snapshot.project_ref.clone(),
        assembly_id: snapshot.assembly_id.clone(),
        assembly_rev: created.rev,
        boards_pushed,
        boards_unchanged,
        confirmed_board_heads,
        preview_glb_sha256: receipt.sha256,
        preview_glb_bytes: receipt.bytes,
        rolled_up_bom,
        notes_3d,
        follow_up_warnings,
    })
}

fn collect_valid_node_keys(loaded: &LoadedAssembly) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for b in &loaded.spec.boards {
        keys.insert(sparksmith_assist::hub_org::pcb_node_key(&b.id));
    }
    for m in &loaded.spec.linked_mechanicals {
        keys.insert(sparksmith_assist::hub_org::mech_node_key(&m.id));
    }
    for ic in &loaded.spec.connections {
        keys.insert(sparksmith_assist::hub_org::ic_node_key(ic.id()));
    }
    keys
}

fn map_substrate(s: &BoardSubstrate) -> BoardSubstrateKind {
    match s {
        BoardSubstrate::Rigid => BoardSubstrateKind::Rigid,
        BoardSubstrate::Flex { .. } => BoardSubstrateKind::Flex,
        BoardSubstrate::RigidFlex { .. } => BoardSubstrateKind::RigidFlex,
    }
}

fn transform3_to_mm_deg(t: &Transform3) -> [f64; 6] {
    let rot_deg = crate::assembly_ui::transform3_to_intrinsic_xyz_deg(t);
    [
        t.translation[0],
        t.translation[1],
        t.translation[2],
        rot_deg[0],
        rot_deg[1],
        rot_deg[2],
    ]
}

/// Strictly filter Hub `ProjectNote`s to 3D assembly notes matching
/// `expected_assembly_rev` AND a member node key actually present in the
/// active assembly (so two assemblies sharing a node ID never cross-contaminate).
pub(crate) fn project_notes_to_pins(
    notes: &[ProjectNote],
    expected_assembly_rev: u64,
    assembly_id: Option<&str>,
    valid_node_keys: &BTreeSet<String>,
) -> Vec<AssemblyNotePin> {
    notes
        .iter()
        .filter(|n| n.view == NoteView::Assembly && n.assembly_rev == Some(expected_assembly_rev))
        .filter_map(|n| {
            let node_key = n.node_key.clone()?;
            if !valid_node_keys.contains(&node_key) {
                return None;
            }
            let local_pos_mm = n.local_pos_mm.unwrap_or([0.0, 0.0, 1.0]);
            let normal_dir = n.normal_dir.unwrap_or([0.0, 0.0, 1.0]);
            Some(AssemblyNotePin {
                note_id: n.id,
                assembly_id: assembly_id.map(str::to_owned),
                assembly_rev: Some(expected_assembly_rev),
                node_key,
                local_pos_mm,
                normal_dir,
                author: n.author_email.clone(),
                body: n.body.clone(),
                resolved: n.status == NoteStatus::Resolved,
            })
        })
        .collect()
}

fn normalize_registry_key(registry_url: &str) -> String {
    registry_url.trim().trim_end_matches('/').to_owned()
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Immediately persist one confirmed child board head into the shared
/// `ProjectSyncStore` for `(local_file, project_ref, board_slug)`.
pub(crate) fn persist_confirmed_board_head_to_store(
    store_path: &Path,
    local_file: &Path,
    project_ref: &ProjectRef,
    board_slug: BoardSlug,
    sha256: ContentHash,
    policy: &AssemblyE2eePolicy,
    uploaded_at: u64,
) -> Result<(), String> {
    let mut store = ProjectSyncStore::load_from(store_path)
        .map_err(|e| format!("Could not load sync store '{}': {e}", store_path.display()))?;
    let next_record = if let Some(mut existing) = store.get(local_file).cloned()
        && existing.project == *project_ref
    {
        existing.record_board_push(board_slug, sha256, uploaded_at);
        existing
    } else {
        LocalSyncRecord::new_for_board(
            project_ref.clone(),
            board_slug,
            sha256,
            policy.visibility,
            policy.licence.as_ref().map(|s| s.as_str().to_owned()),
            false,
            uploaded_at,
            policy.project_e2ee_enabled,
        )
    };
    store.set(local_file, next_record);
    store
        .save_to(store_path)
        .map_err(|e| format!("Could not save sync store '{}': {e}", store_path.display()))
}

/// Seed per-board heads from the in-memory `(registry, project, board)` cache
/// and the shared on-disk `ProjectSyncStore`, STRICTLY verifying target
/// `(registry, project)` equality so heads never bleed across projects.
pub(crate) fn seed_known_board_heads(
    in_memory: &BTreeMap<(String, ProjectRef, BoardSlug), ContentHash>,
    registry_url: &str,
    project_ref: &ProjectRef,
    store_path: Option<&Path>,
    local_file: Option<&Path>,
) -> BTreeMap<BoardSlug, ContentHash> {
    let reg_key = normalize_registry_key(registry_url);
    let mut known = BTreeMap::new();
    for ((reg, proj, slug), &sha) in in_memory {
        if *reg == reg_key && proj == project_ref {
            known.insert(slug.clone(), sha);
        }
    }
    if let (Some(sp), Some(path)) = (store_path, local_file)
        && let Ok(store) = ProjectSyncStore::load_from(sp)
        && let Some(rec) = store.get(path)
        && rec.project == *project_ref
    {
        for (slug, head) in &rec.boards {
            known.entry(slug.clone()).or_insert(head.last_sha256);
        }
    }
    known
}

/// Non-blocking host owned by `App` for 1-click Holistic Hub Sync and 3D `ProjectNote` creation.
#[derive(Default)]
pub(crate) struct AssemblySyncHost {
    document_epoch: u64,
    running: Option<(u64, Receiver<HolisticSyncEvent>)>,
    creating_note: Option<(u64, Receiver<NotePinEvent>)>,
    /// Cached per-board synced revision heads scoped strictly by
    /// `(normalized_registry_url, project_ref, board_slug)`.
    synced_heads: BTreeMap<(String, ProjectRef, BoardSlug), ContentHash>,
}

impl AssemblySyncHost {
    /// Reset all document-scoped in-flight sync/note tasks and cached heads
    /// when replacing or opening another project.
    pub(crate) fn reset_for_document(&mut self, document_epoch: u64) {
        self.document_epoch = document_epoch;
        self.running = None;
        self.creating_note = None;
        self.synced_heads.clear();
    }

    /// Start a 1-click holistic Hub sync in the background.
    pub(crate) fn start_sync(
        &mut self,
        ctx: &egui::Context,
        assembly: &mut AssemblyInspectorState,
        registry_url: &str,
        local_file: Option<PathBuf>,
    ) {
        if self.running.is_some() {
            return;
        }
        let Some(loaded) = assembly.loaded.as_ref() else {
            assembly.error = Some("Open or create an assembly before syncing to Hub.".into());
            return;
        };
        if let Err(err) = validate_assembly_for_sync(loaded) {
            assembly.error = Some(err);
            return;
        }
        let project_ref =
            match resolve_target_project_ref(&assembly.hub_project_input, local_file.as_deref()) {
                Ok(r) => r,
                Err(err) => {
                    assembly.error = Some(err);
                    return;
                }
            };
        if assembly.hub_project_input.trim().is_empty() {
            assembly.hub_project_input =
                format!("{}/{}", project_ref.publisher, project_ref.project);
        }

        let store_path = ProjectSyncStore::default_path().ok();
        let known_board_heads = seed_known_board_heads(
            &self.synced_heads,
            registry_url,
            &project_ref,
            store_path.as_deref(),
            local_file.as_deref(),
        );

        let cloned_loaded = LoadedAssembly {
            path: loaded.path.clone(),
            dirty: loaded.dirty,
            spec: loaded.spec.clone(),
            projects: loaded.projects.clone(),
            drafts: loaded.drafts.clone(),
            board_revisions: loaded.board_revisions.clone(),
            board_statuses: loaded.board_statuses.clone(),
            solve_error: loaded.solve_error.clone(),
            resolved: loaded.resolved.clone(),
            report: loaded.report.clone(),
            unified_bom: loaded.unified_bom.clone(),
        };
        let snapshot = HolisticSyncSnapshot {
            project_ref,
            registry_url: registry_url.to_owned(),
            assembly_id: assembly.active_assembly_id.clone(),
            loaded: cloned_loaded,
            known_board_heads,
        };

        let (tx, rx): (Sender<HolisticSyncEvent>, Receiver<HolisticSyncEvent>) = mpsc::channel();
        let wake = ctx.clone();
        let persist_local_file = local_file;
        let persist_store_path = store_path;
        let spawned = std::thread::Builder::new()
            .name("sparksmith-assembly-sync".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let mut backend = match LiveHubBackend::from_keychain(&snapshot.registry_url) {
                    Ok(b) => b,
                    Err(err) => {
                        let _ = tx.send(HolisticSyncEvent::Failed(err));
                        wake.request_repaint();
                        return;
                    }
                };
                let res = run_holistic_sync_with_hooks(
                    &snapshot,
                    &mut backend,
                    |stage| {
                        let _ = tx.send(HolisticSyncEvent::Stage(stage.to_owned()));
                        wake.request_repaint();
                    },
                    |board_slug, sha256, policy| {
                        if let (Some(sp), Some(lf)) =
                            (persist_store_path.as_deref(), persist_local_file.as_deref())
                        {
                            let _ = persist_confirmed_board_head_to_store(
                                sp,
                                lf,
                                &snapshot.project_ref,
                                board_slug.clone(),
                                sha256,
                                policy,
                                unix_now_secs(),
                            );
                        }
                        let _ = tx.send(HolisticSyncEvent::BoardHeadConfirmed {
                            registry_url: snapshot.registry_url.clone(),
                            project_ref: snapshot.project_ref.clone(),
                            board_slug: board_slug.clone(),
                            sha256,
                        });
                        wake.request_repaint();
                    },
                );
                match res {
                    Ok(outcome) => {
                        let _ = tx.send(HolisticSyncEvent::Done(outcome));
                    }
                    Err(err) => {
                        let _ = tx.send(HolisticSyncEvent::Failed(err));
                    }
                }
                wake.request_repaint();
            }));

        match spawned {
            Ok(_) => {
                self.running = Some((self.document_epoch, rx));
                assembly.hub_sync_busy = true;
                assembly.hub_sync_stage = Some("Starting holistic Hub sync…".into());
                assembly.hub_sync_warning = None;
                assembly.error = None;
            }
            Err(e) => {
                assembly.error = Some(format!("Could not start holistic sync worker: {e}"));
            }
        }
    }

    /// Create a persistent 3D `ProjectNote` pin anchored to a member in the synced assembly.
    /// Enforces fail-closed E2EE policy preflight before sending any 3D note bytes to Hub.
    pub(crate) fn create_3d_note(
        &mut self,
        ctx: &egui::Context,
        assembly: &mut AssemblyInspectorState,
        registry_url: &str,
        local_file: Option<PathBuf>,
        anchor: NotePinAnchor,
    ) {
        let NotePinAnchor {
            node_key,
            local_pos_mm,
            normal_dir,
            body,
        } = anchor;
        if self.creating_note.is_some() {
            return;
        }
        let assembly_id = assembly.active_assembly_id.clone();
        let assembly_rev = assembly.last_hub_assembly_rev;
        let project_ref =
            match resolve_target_project_ref(&assembly.hub_project_input, local_file.as_deref()) {
                Ok(r) => r,
                Err(_) => {
                    // Offline/local fallback: keep pin locally visible in the viewport immediately.
                    let next_id = assembly.hub_notes.len() as u64 + 1;
                    assembly.hub_notes.push(AssemblyNotePin {
                        note_id: next_id,
                        assembly_id,
                        assembly_rev,
                        node_key,
                        local_pos_mm,
                        normal_dir,
                        author: "local".into(),
                        body,
                        resolved: false,
                    });
                    assembly.status_note =
                        Some("Pinned local 3D note (configure Hub project to persist).".into());
                    return;
                }
            };
        let registry = registry_url.to_owned();
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        if std::thread::Builder::new()
            .name("sparksmith-asm-note".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                // Fail-closed E2EE preflight BEFORE transmitting any 3D note bytes.
                let policy_check = HubOrgClient::from_keychain(&registry)
                    .map_err(|e| format!("Sign in to Hub to persist 3D note: {e}"))
                    .and_then(|org| {
                        org.fetch_assembly_e2ee_policy(&project_ref).map_err(|e| {
                            fail_closed_unknown_policy(
                                "3D assembly note creation",
                                &format_assembly_hub_error("E2EE policy lookup failed", &e),
                            )
                        })
                    })
                    .and_then(|policy| {
                        enforce_plaintext_assembly_policy(&policy, "3D assembly note creation")
                    });

                let res = policy_check.and_then(|()| {
                    HubReviewClient::from_keychain(&registry)
                        .map_err(|e| format!("Sign in to Hub to persist 3D note: {e}"))
                        .and_then(|client| {
                            client
                                .create_note(
                                    &project_ref,
                                    &CreateNoteRequest {
                                        board: None,
                                        revision_sha: None,
                                        assembly_rev,
                                        view: NoteView::Assembly,
                                        x_nm: None,
                                        y_nm: None,
                                        layer: None,
                                        refdes: None,
                                        node_key: Some(node_key.clone()),
                                        local_pos_mm: Some(local_pos_mm),
                                        normal_dir: Some(normal_dir),
                                        discipline: None,
                                        severity: None,
                                        body: body.clone(),
                                    },
                                )
                                .map_err(|e| {
                                    format_assembly_hub_error("Could not save 3D note on Hub", &e)
                                })
                        })
                });
                let ev = match res {
                    Ok(note) => NotePinEvent::Created(AssemblyNotePin {
                        note_id: note.id,
                        assembly_id,
                        assembly_rev: note.assembly_rev.or(assembly_rev),
                        node_key: note.node_key.unwrap_or(node_key),
                        local_pos_mm: note.local_pos_mm.unwrap_or(local_pos_mm),
                        normal_dir: note.normal_dir.unwrap_or(normal_dir),
                        author: note.author_email,
                        body: note.body,
                        resolved: note.status == NoteStatus::Resolved,
                    }),
                    Err(e) => NotePinEvent::Failed(e),
                };
                let _ = tx.send(ev);
                wake.request_repaint();
            }))
            .is_ok()
        {
            self.creating_note = Some((self.document_epoch, rx));
        }
    }

    /// Poll background holistic sync & 3D note creation channels on each UI frame.
    pub(crate) fn poll(&mut self, ctx: &egui::Context, assembly: &mut AssemblyInspectorState) {
        if let Some((epoch, rx)) = self.running.take() {
            if epoch != self.document_epoch {
                return;
            }
            let mut keep = true;
            loop {
                match rx.try_recv() {
                    Ok(HolisticSyncEvent::Stage(stage)) => {
                        assembly.hub_sync_stage = Some(stage);
                    }
                    Ok(HolisticSyncEvent::BoardHeadConfirmed {
                        registry_url,
                        project_ref,
                        board_slug,
                        sha256,
                    }) => {
                        self.synced_heads.insert(
                            (
                                normalize_registry_key(&registry_url),
                                project_ref,
                                board_slug,
                            ),
                            sha256,
                        );
                    }
                    Ok(HolisticSyncEvent::Done(outcome)) => {
                        assembly.hub_sync_busy = false;
                        assembly.hub_sync_stage = None;
                        assembly.last_hub_assembly_rev = Some(outcome.assembly_rev);
                        assembly.rolled_up_bom = outcome.rolled_up_bom.clone();
                        assembly.hub_notes = outcome.notes_3d.clone();
                        assembly.error = None;
                        assembly.hub_sync_warning = if outcome.follow_up_warnings.is_empty() {
                            None
                        } else {
                            Some(outcome.follow_up_warnings.join(" | "))
                        };
                        let summary = format!(
                            "Synced assembly rev #{} to {}/{} ({} board(s) pushed, {} unchanged, {} 3D notes)",
                            outcome.assembly_rev,
                            outcome.project_ref.publisher,
                            outcome.project_ref.project,
                            outcome.boards_pushed,
                            outcome.boards_unchanged,
                            outcome.notes_3d.len(),
                        );
                        assembly.status_note = Some(summary.clone());
                        let level = if outcome.follow_up_warnings.is_empty() {
                            crate::kit::severity::Level::Ok
                        } else {
                            crate::kit::severity::Level::Warning
                        };
                        crate::kit::toast::post(ctx, level, summary, Vec::new());
                        keep = false;
                        break;
                    }
                    Ok(HolisticSyncEvent::Failed(err)) => {
                        assembly.hub_sync_busy = false;
                        assembly.hub_sync_stage = None;
                        assembly.error = Some(err);
                        keep = false;
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        assembly.hub_sync_busy = false;
                        assembly.hub_sync_stage = None;
                        keep = false;
                        break;
                    }
                }
            }
            if keep {
                self.running = Some((epoch, rx));
            }
        }

        if let Some((epoch, rx)) = self.creating_note.take() {
            if epoch != self.document_epoch {
                return;
            }
            match rx.try_recv() {
                Ok(NotePinEvent::Created(pin)) => {
                    assembly.hub_notes.push(pin);
                    assembly.status_note = Some("Saved 3D note pin to Sparksmith Hub.".into());
                }
                Ok(NotePinEvent::Failed(err)) => {
                    assembly.error = Some(err);
                }
                Err(TryRecvError::Empty) => {
                    self.creating_note = Some((epoch, rx));
                }
                Err(TryRecvError::Disconnected) => {}
            }
        }
    }
}

fn resolve_target_project_ref(
    input: &str,
    local_file: Option<&std::path::Path>,
) -> Result<ProjectRef, String> {
    let trimmed = input.trim();
    if !trimmed.is_empty() {
        return parse_project_ref(trimmed).map_err(|e| {
            format!("Invalid Hub project '{trimmed}' (expected publisher/project): {e}")
        });
    }
    if let Some(path) = local_file
        && let Ok(store_path) = ProjectSyncStore::default_path()
        && let Ok(store) = ProjectSyncStore::load_from(&store_path)
        && let Some(rec) = store.get(path)
    {
        return Ok(rec.project.clone());
    }
    Err(
        "Enter a Hub project slug (publisher/project) in Holistic Hub Sync or sync the project once first."
            .into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assembly_ui::{BoardReferenceStatus, hash_project_revision};
    use sparksmith_assembly::{
        AssemblySpec, BoardEntry, ResolvedAssembly, TransformSpec, build_unified_bom,
        check_assembly,
    };
    use sparksmith_assist::hub_org::{BoardSummary, OrgSlug, Visibility};
    use sparksmith_core::Engine;
    use sparksmith_core::units::{Angle, Nm, PointNm};
    use sparksmith_hub_contract::publish::{EntryName, PublisherSlug};
    use std::collections::VecDeque;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn plaintext_policy(existing_boards: Vec<BoardSummary>) -> AssemblyE2eePolicy {
        AssemblyE2eePolicy {
            project_e2ee_enabled: false,
            org_slug: None,
            org_require_e2ee: false,
            visibility: Visibility::Private,
            licence: None,
            existing_boards,
        }
    }

    fn make_board_summary(slug: &str, role: &str, qty: u32) -> Result<BoardSummary, String> {
        Ok(BoardSummary {
            board: BoardSlug::parse(slug).ok_or_else(|| format!("bad slug {slug}"))?,
            title: slug.to_owned(),
            role: role.to_owned(),
            substrate: BoardSubstrateKind::Rigid,
            quantity_per_unit: qty,
            latest_sha256: None,
            latest_uploaded_at: None,
            revisions: 1,
            open_notes: 0,
            approved_reviews: 0,
            latest_reviews: None,
        })
    }

    struct MockBackend {
        policy_responses: VecDeque<Result<AssemblyE2eePolicy, String>>,
        default_policy: AssemblyE2eePolicy,
        policy_checks: usize,
        pushed_boards: Vec<(String, Option<ContentHash>, bool)>,
        uploaded_blobs: Vec<(ContentHash, usize, String)>,
        fail_blob_upload: Option<String>,
        created_requests: Vec<CreateAssemblyRequest>,
        bom_fetches: Vec<u64>,
        fail_bom_fetch: Option<String>,
        notes_fetches: usize,
        fail_notes_fetch: Option<String>,
        notes_to_return: Vec<ProjectNote>,
        next_rev: u64,
    }

    impl Default for MockBackend {
        fn default() -> Self {
            Self {
                policy_responses: VecDeque::new(),
                default_policy: plaintext_policy(Vec::new()),
                policy_checks: 0,
                pushed_boards: Vec::new(),
                uploaded_blobs: Vec::new(),
                fail_blob_upload: None,
                created_requests: Vec::new(),
                bom_fetches: Vec::new(),
                fail_bom_fetch: None,
                notes_fetches: 0,
                fail_notes_fetch: None,
                notes_to_return: vec![ProjectNote {
                    id: 99,
                    board: None,
                    revision_sha: None,
                    assembly_rev: Some(7),
                    view: NoteView::Assembly,
                    x_nm: None,
                    y_nm: None,
                    layer: None,
                    refdes: None,
                    node_key: Some("pcb__daughter".into()),
                    local_pos_mm: Some([12.0, 8.0, 1.6]),
                    normal_dir: Some([0.0, 0.0, 1.0]),
                    discipline: None,
                    severity: None,
                    status: NoteStatus::Open,
                    author_email: "bob@acme.com".into(),
                    body: "Verify connector height clearance".into(),
                    created_at: 1_765_300_100,
                    updated_at: 1_765_300_100,
                    resolved_at: None,
                    replies: Vec::new(),
                }],
                next_rev: 7,
            }
        }
    }

    impl HolisticSyncBackend for MockBackend {
        fn check_assembly_e2ee_policy(
            &mut self,
            _project_ref: &ProjectRef,
        ) -> Result<AssemblyE2eePolicy, String> {
            self.policy_checks += 1;
            if let Some(resp) = self.policy_responses.pop_front() {
                resp
            } else {
                Ok(self.default_policy.clone())
            }
        }

        fn push_board_revision(
            &mut self,
            input: BoardPushInput<'_>,
        ) -> Result<ContentHash, String> {
            self.pushed_boards.push((
                input.board_slug.as_str().to_owned(),
                input.parent,
                input.is_new_board,
            ));
            let bytes = sparksmith_io::encode_board_container_bytes(
                &EditorFile {
                    version: FILE_VERSION,
                    project: input.project.clone(),
                    drafts: input.drafts.clone(),
                },
                input.board_slug.as_str(),
            )
            .map_err(|e| e.to_string())?;
            Ok(bytes_hash(&bytes))
        }

        fn upload_assembly_blob(
            &mut self,
            _project_ref: &ProjectRef,
            sha256: &ContentHash,
            bytes: &[u8],
            content_type: &str,
        ) -> Result<AssemblyBlobReceipt, String> {
            if let Some(err) = self.fail_blob_upload.take() {
                return Err(err);
            }
            assert_eq!(bytes_hash(bytes), *sha256);
            self.uploaded_blobs
                .push((*sha256, bytes.len(), content_type.to_owned()));
            Ok(AssemblyBlobReceipt {
                sha256: *sha256,
                bytes: bytes.len() as u64,
            })
        }

        fn create_assembly(
            &mut self,
            _project_ref: &ProjectRef,
            req: &CreateAssemblyRequest,
        ) -> Result<AssemblySnapshotReply, String> {
            req.check().map_err(|e| e.to_string())?;
            self.created_requests.push(req.clone());
            let rev = self.next_rev;
            self.next_rev += 1;
            Ok(AssemblySnapshotReply {
                rev,
                assembly_manifest: req.assembly_manifest.clone(),
                child_pins: req.child_pins.clone(),
                preview_glb_sha256: req.preview_glb_sha256,
                erc_report: req.erc_report.clone(),
                unified_bom: req.unified_bom.clone(),
                net_index: req.net_index.clone(),
                e2ee: None,
                created_at: 1_765_300_000,
                author_email: Some("alice@acme.com".into()),
            })
        }

        fn fetch_rolled_up_bom(
            &mut self,
            project_ref: &ProjectRef,
            assembly_rev: u64,
        ) -> Result<Option<RolledUpBom>, String> {
            self.bom_fetches.push(assembly_rev);
            if let Some(err) = self.fail_bom_fetch.take() {
                return Err(err);
            }
            Ok(Some(RolledUpBom {
                project: format!("{}/{}", project_ref.publisher, project_ref.project),
                assembly_rev: Some(assembly_rev),
                boards_included: 2,
                unique_lines: 4,
                total_fitted_parts: 12,
                lines: Vec::new(),
            }))
        }

        fn list_project_notes(
            &mut self,
            _project_ref: &ProjectRef,
        ) -> Result<Vec<ProjectNote>, String> {
            self.notes_fetches += 1;
            if let Some(err) = self.fail_notes_fetch.take() {
                return Err(err);
            }
            Ok(self.notes_to_return.clone())
        }
    }

    fn make_two_board_loaded() -> Result<LoadedAssembly, Box<dyn std::error::Error>> {
        let mut p_main = Engine::default().project().clone();
        p_main.name = "Main".into();
        p_main.board_size = PointNm::from_mm_f64_rounded([40.0, 30.0])?;
        let mut p_sub = Engine::default().project().clone();
        p_sub.name = "Daughter".into();
        p_sub.board_size = PointNm::from_mm_f64_rounded([25.0, 20.0])?;

        let spec = AssemblySpec::new(
            "drone-stack",
            vec![
                BoardEntry {
                    id: "main".into(),
                    title: Some("Main".into()),
                    prefix: Some("B1".into()),
                    board_id: Some("main".into()),
                    project_path: None,
                    grounded: true,
                    initial_pose: TransformSpec::IDENTITY,
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
                BoardEntry {
                    id: "daughter".into(),
                    title: Some("Daughter".into()),
                    prefix: Some("B2".into()),
                    board_id: Some("daughter".into()),
                    project_path: None,
                    grounded: true,
                    initial_pose: TransformSpec::new(
                        [Nm::new(60_000_000)?, Nm::ZERO, Nm::ZERO],
                        [Angle::ZERO; 3],
                    ),
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
            ],
        );

        let mut projects: BTreeMap<String, Project> = BTreeMap::new();
        projects.insert("main".into(), p_main);
        projects.insert("daughter".into(), p_sub);
        let mut drafts = BTreeMap::new();
        drafts.insert("main".into(), Drafts::default());
        drafts.insert("daughter".into(), Drafts::default());
        let mut board_revisions = BTreeMap::new();
        let mut board_statuses = BTreeMap::new();
        for (id, proj) in &projects {
            let rev = hash_project_revision(proj);
            board_revisions.insert(id.clone(), rev.clone());
            board_statuses.insert(
                id.clone(),
                BoardReferenceStatus::Current { revision_hash: rev },
            );
        }
        let refs: BTreeMap<String, &Project> =
            projects.iter().map(|(k, v)| (k.clone(), v)).collect();
        let resolved = ResolvedAssembly::solve(&spec, &refs)?;
        let report = check_assembly(&spec, &refs)?;
        let unified_bom = build_unified_bom(&spec, &refs)?;
        Ok(LoadedAssembly {
            path: None,
            dirty: false,
            spec,
            projects,
            drafts,
            board_revisions,
            board_statuses,
            solve_error: None,
            resolved,
            report,
            unified_bom,
        })
    }

    fn drone_project_ref() -> Result<ProjectRef, Box<dyn std::error::Error>> {
        Ok(ProjectRef {
            publisher: PublisherSlug::parse("acme").ok_or("pub")?,
            project: EntryName::parse("drone-v2").ok_or("proj")?,
        })
    }

    #[test]
    fn holistic_sync_orchestrates_changed_boards_glb_cas_snapshot_bom_and_3d_notes() -> TestResult {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let loaded = make_two_board_loaded()?;
        let project_ref = drone_project_ref()?;

        // Pre-mark `main` as already synced at its current SHA so ONLY `daughter` pushes.
        let main_bytes = sparksmith_io::encode_board_container_bytes(
            &EditorFile {
                version: FILE_VERSION,
                project: loaded.projects.get("main").ok_or("main")?.clone(),
                drafts: Drafts::default(),
            },
            "main",
        )?;
        let mut known_heads = BTreeMap::new();
        known_heads.insert(BoardSlug::main(), bytes_hash(&main_bytes));

        let snapshot = HolisticSyncSnapshot {
            project_ref,
            registry_url: "https://hub.sparksmith.io".into(),
            assembly_id: Some("asm-main".into()),
            loaded,
            known_board_heads: known_heads,
        };
        let mut backend = MockBackend::default();
        let mut stages = Vec::new();
        let outcome = run_holistic_sync_with(&snapshot, &mut backend, |s| {
            stages.push(s.to_owned());
        })?;

        assert_eq!(outcome.assembly_rev, 7);
        assert_eq!(outcome.boards_pushed, 1);
        assert_eq!(outcome.boards_unchanged, 1);
        assert_eq!(outcome.confirmed_board_heads.len(), 2);
        assert!(outcome.follow_up_warnings.is_empty());
        assert_eq!(backend.pushed_boards.len(), 1);
        assert_eq!(backend.pushed_boards[0].0, "daughter");
        assert!(
            backend.pushed_boards[0].2,
            "new board should trigger registration"
        );
        assert_eq!(backend.uploaded_blobs.len(), 1);
        assert_eq!(backend.uploaded_blobs[0].2, "model/gltf-binary");
        assert!(backend.uploaded_blobs[0].1 > 12);
        assert_eq!(backend.created_requests.len(), 1);
        assert_eq!(backend.created_requests[0].child_pins.len(), 2);
        assert_eq!(backend.bom_fetches, vec![7]);
        assert_eq!(backend.notes_fetches, 1);
        assert_eq!(outcome.notes_3d.len(), 1);
        assert_eq!(outcome.notes_3d[0].node_key, "pcb__daughter");
        assert_eq!(outcome.notes_3d[0].assembly_rev, Some(7));
        assert!(outcome.rolled_up_bom.is_some());
        assert!(!stages.is_empty());
        Ok(())
    }

    #[test]
    fn holistic_sync_blocks_cleanly_on_missing_or_stale_pinned_board() -> TestResult {
        let mut loaded = make_two_board_loaded()?;
        loaded.board_statuses.insert(
            "daughter".into(),
            BoardReferenceStatus::Missing {
                reason: "Pinned board 'daughter' is missing from workspace.".into(),
            },
        );
        let project_ref = drone_project_ref()?;
        let snapshot = HolisticSyncSnapshot {
            project_ref: project_ref.clone(),
            registry_url: "https://hub.sparksmith.io".into(),
            assembly_id: None,
            loaded,
            known_board_heads: BTreeMap::new(),
        };
        let mut backend = MockBackend::default();
        let err = run_holistic_sync_with(&snapshot, &mut backend, |_| {});
        assert!(err.is_err());
        let msg = err.err().unwrap_or_default();
        assert!(
            msg.contains("daughter") && msg.contains("blocked"),
            "unexpected refusal message: {msg}"
        );
        assert_eq!(backend.policy_checks, 0);
        assert!(backend.pushed_boards.is_empty());
        assert!(backend.uploaded_blobs.is_empty());
        assert!(backend.created_requests.is_empty());

        // Also prove stale pinned board revision blocks cleanly with 0 network calls.
        let mut stale_loaded = make_two_board_loaded()?;
        stale_loaded.board_statuses.insert(
            "main".into(),
            BoardReferenceStatus::Stale {
                expected: "aaaaaaaaaa".into(),
                actual: "bbbbbbbbbb".into(),
            },
        );
        let stale_snapshot = HolisticSyncSnapshot {
            project_ref,
            registry_url: "https://hub.sparksmith.io".into(),
            assembly_id: None,
            loaded: stale_loaded,
            known_board_heads: BTreeMap::new(),
        };
        let stale_err = run_holistic_sync_with(&stale_snapshot, &mut backend, |_| {});
        assert!(stale_err.is_err());
        assert!(stale_err.err().unwrap_or_default().contains("stale"));
        assert!(backend.pushed_boards.is_empty());
        Ok(())
    }

    #[test]
    fn p0_e2ee_preflight_refuses_encrypted_project_org_and_unknown_policy_with_zero_bytes()
    -> TestResult {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let project_ref = drone_project_ref()?;

        // (a) Encrypted project refuses BEFORE GLB export & sends 0 bytes.
        let snapshot = HolisticSyncSnapshot {
            project_ref: project_ref.clone(),
            registry_url: "https://hub.sparksmith.io".into(),
            assembly_id: Some("asm-1".into()),
            loaded: make_two_board_loaded()?,
            known_board_heads: BTreeMap::new(),
        };
        let mut backend = MockBackend {
            default_policy: AssemblyE2eePolicy {
                project_e2ee_enabled: true,
                org_slug: None,
                org_require_e2ee: false,
                visibility: Visibility::Private,
                licence: None,
                existing_boards: Vec::new(),
            },
            ..Default::default()
        };
        let err = run_holistic_sync_with(&snapshot, &mut backend, |_| {})
            .err()
            .ok_or("expected E2EE project refusal")?;
        assert!(err.contains(E2EE_ASSEMBLY_UNSUPPORTED_CODE), "got: {err}");
        assert!(backend.pushed_boards.is_empty());
        assert!(backend.uploaded_blobs.is_empty());
        assert!(backend.created_requests.is_empty());

        // (b) Org-required E2EE refuses even if project flag is false.
        let mut org_backend = MockBackend {
            default_policy: AssemblyE2eePolicy {
                project_e2ee_enabled: false,
                org_slug: OrgSlug::parse("acme-hw"),
                org_require_e2ee: true,
                visibility: Visibility::Private,
                licence: None,
                existing_boards: Vec::new(),
            },
            ..Default::default()
        };
        let org_err = run_holistic_sync_with(&snapshot, &mut org_backend, |_| {})
            .err()
            .ok_or("expected org E2EE refusal")?;
        assert!(
            org_err.contains(E2EE_ASSEMBLY_UNSUPPORTED_CODE),
            "got: {org_err}"
        );
        assert!(org_backend.pushed_boards.is_empty());
        assert!(org_backend.uploaded_blobs.is_empty());
        assert!(org_backend.created_requests.is_empty());

        // (c) Policy lookup failure fails closed with 0 bytes generated/sent.
        let mut fail_backend = MockBackend::default();
        fail_backend
            .policy_responses
            .push_back(Err("503 service unavailable".into()));
        let lookup_err = run_holistic_sync_with(&snapshot, &mut fail_backend, |_| {})
            .err()
            .ok_or("expected unknown policy refusal")?;
        assert!(
            lookup_err.contains(E2EE_ASSEMBLY_UNSUPPORTED_CODE),
            "got: {lookup_err}"
        );
        assert!(fail_backend.pushed_boards.is_empty());
        assert!(fail_backend.uploaded_blobs.is_empty());
        assert!(fail_backend.created_requests.is_empty());

        // (d) Policy flipping to E2EE mid-sync (after board push, before GLB upload)
        // refuses cleanly without uploading GLB or snapshot, while recording confirmed boards.
        let mut flip_backend = MockBackend::default();
        flip_backend
            .policy_responses
            .push_back(Ok(plaintext_policy(Vec::new())));
        flip_backend
            .policy_responses
            .push_back(Ok(AssemblyE2eePolicy {
                project_e2ee_enabled: true,
                org_slug: None,
                org_require_e2ee: false,
                visibility: Visibility::Private,
                licence: None,
                existing_boards: Vec::new(),
            }));
        let mut confirmed_during_flip = Vec::new();
        let flip_err = run_holistic_sync_with_hooks(
            &snapshot,
            &mut flip_backend,
            |_| {},
            |slug, sha, _| confirmed_during_flip.push((slug.clone(), sha)),
        )
        .err()
        .ok_or("expected mid-sync E2EE flip refusal")?;
        assert!(
            flip_err.contains(E2EE_ASSEMBLY_UNSUPPORTED_CODE),
            "got: {flip_err}"
        );
        assert_eq!(confirmed_during_flip.len(), 2);
        assert!(flip_backend.uploaded_blobs.is_empty());
        assert!(flip_backend.created_requests.is_empty());
        Ok(())
    }

    #[test]
    fn repeated_sync_persists_partial_heads_reuses_exact_parent_and_preserves_existing_metadata()
    -> TestResult {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let dir = tempfile::tempdir()?;
        let store_path = dir.path().join("project-sync.json");
        let local_file = dir.path().join("drone.sparksmith");
        let project_ref = drone_project_ref()?;
        let other_project_ref = ProjectRef {
            publisher: PublisherSlug::parse("acme").ok_or("pub")?,
            project: EntryName::parse("other-project").ok_or("proj")?,
        };
        let registry = "https://hub.sparksmith.io";

        let loaded = make_two_board_loaded()?;
        // Existing board `main` already has configured quantity = 3 and role = "Flight Controller" on Hub.
        let existing_main = make_board_summary("main", "Flight Controller", 3)?;

        // Sync #1: both child boards push, then GLB upload fails -> BOTH confirmed child heads
        // MUST already be persisted in the shared ProjectSyncStore!
        let mut backend = MockBackend {
            default_policy: plaintext_policy(vec![existing_main.clone()]),
            fail_blob_upload: Some("503 temporary CAS outage".into()),
            ..Default::default()
        };
        let snap1 = HolisticSyncSnapshot {
            project_ref: project_ref.clone(),
            registry_url: registry.into(),
            assembly_id: Some("asm-1".into()),
            loaded,
            known_board_heads: BTreeMap::new(),
        };
        let err1 = run_holistic_sync_with_hooks(
            &snap1,
            &mut backend,
            |_| {},
            |slug, sha, policy| {
                let _ = persist_confirmed_board_head_to_store(
                    &store_path,
                    &local_file,
                    &project_ref,
                    slug.clone(),
                    sha,
                    policy,
                    1_765_300_000,
                );
            },
        );
        assert!(err1.is_err());
        assert_eq!(backend.pushed_boards.len(), 2);
        // `main` already existed -> is_new_board == false (NO upsert_board clobber!)
        assert_eq!(backend.pushed_boards[0].0, "main");
        assert!(!backend.pushed_boards[0].2);
        // `daughter` was newly added -> is_new_board == true
        assert_eq!(backend.pushed_boards[1].0, "daughter");
        assert!(backend.pushed_boards[1].2);

        // Verify persisted store has exact heads for BOTH boards, and that seeding for a
        // DIFFERENT project_ref does NOT borrow them!
        let wrong_proj_heads = seed_known_board_heads(
            &BTreeMap::new(),
            registry,
            &other_project_ref,
            Some(&store_path),
            Some(&local_file),
        );
        assert!(
            wrong_proj_heads.is_empty(),
            "heads from drone-v2 must never seed other-project"
        );

        let seeded = seed_known_board_heads(
            &BTreeMap::new(),
            registry,
            &project_ref,
            Some(&store_path),
            Some(&local_file),
        );
        assert_eq!(seeded.len(), 2);
        let first_daughter_sha = *seeded
            .get(&BoardSlug::parse("daughter").ok_or("daughter")?)
            .ok_or("missing daughter head")?;

        // Sync #2 (retry after editing ONLY `daughter`):
        // `main` is unchanged (0 pushes), `daughter` pushes with parent == Some(first_daughter_sha)!
        let mut loaded2 = make_two_board_loaded()?;
        if let Some(daughter) = loaded2.projects.get_mut("daughter") {
            daughter.name = "Daughter Rev 2".into();
        }
        let mut backend2 = MockBackend {
            default_policy: plaintext_policy(vec![
                existing_main,
                make_board_summary("daughter", "Sensor", 2)?,
            ]),
            ..Default::default()
        };
        let snap2 = HolisticSyncSnapshot {
            project_ref: project_ref.clone(),
            registry_url: registry.into(),
            assembly_id: Some("asm-1".into()),
            loaded: loaded2,
            known_board_heads: seeded,
        };
        let outcome2 = run_holistic_sync_with(&snap2, &mut backend2, |_| {})?;
        assert_eq!(outcome2.boards_unchanged, 1);
        assert_eq!(outcome2.boards_pushed, 1);
        assert_eq!(backend2.pushed_boards.len(), 1);
        assert_eq!(backend2.pushed_boards[0].0, "daughter");
        assert_eq!(backend2.pushed_boards[0].1, Some(first_daughter_sha));
        assert!(
            !backend2.pushed_boards[0].2,
            "existing daughter board must not clobber Hub metadata"
        );
        Ok(())
    }

    #[test]
    fn assembly_notes_filter_strictly_by_rev_and_followup_errors_surface_honestly() -> TestResult {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let project_ref = drone_project_ref()?;
        let loaded = make_two_board_loaded()?;
        let snapshot = HolisticSyncSnapshot {
            project_ref,
            registry_url: "https://hub.sparksmith.io".into(),
            assembly_id: Some("asm-2".into()),
            loaded,
            known_board_heads: BTreeMap::new(),
        };

        // 1. Notes from another assembly_rev (rev 6), non-assembly view, and unknown node key
        //    MUST be filtered out so two assemblies sharing `pcb__daughter` never cross-contaminate.
        let mut backend = MockBackend {
            notes_to_return: vec![
                ProjectNote {
                    id: 1,
                    board: None,
                    revision_sha: None,
                    assembly_rev: Some(7),
                    view: NoteView::Assembly,
                    x_nm: None,
                    y_nm: None,
                    layer: None,
                    refdes: None,
                    node_key: Some("pcb__daughter".into()),
                    local_pos_mm: Some([1.0, 2.0, 3.0]),
                    normal_dir: Some([0.0, 0.0, 1.0]),
                    discipline: None,
                    severity: None,
                    status: NoteStatus::Open,
                    author_email: "alice@acme.com".into(),
                    body: "Correct rev 7 pin".into(),
                    created_at: 100,
                    updated_at: 100,
                    resolved_at: None,
                    replies: Vec::new(),
                },
                ProjectNote {
                    id: 2,
                    board: None,
                    revision_sha: None,
                    assembly_rev: Some(6),
                    view: NoteView::Assembly,
                    x_nm: None,
                    y_nm: None,
                    layer: None,
                    refdes: None,
                    node_key: Some("pcb__daughter".into()),
                    local_pos_mm: Some([9.0, 9.0, 9.0]),
                    normal_dir: Some([0.0, 0.0, 1.0]),
                    discipline: None,
                    severity: None,
                    status: NoteStatus::Open,
                    author_email: "bob@acme.com".into(),
                    body: "Stale rev 6 pin from another assembly!".into(),
                    created_at: 90,
                    updated_at: 90,
                    resolved_at: None,
                    replies: Vec::new(),
                },
                ProjectNote {
                    id: 3,
                    board: Some(BoardSlug::parse("daughter").ok_or("slug")?),
                    revision_sha: None,
                    assembly_rev: None,
                    view: NoteView::ThreeD,
                    x_nm: None,
                    y_nm: None,
                    layer: None,
                    refdes: None,
                    node_key: Some("pcb__daughter".into()),
                    local_pos_mm: Some([4.0, 4.0, 4.0]),
                    normal_dir: Some([0.0, 0.0, 1.0]),
                    discipline: None,
                    severity: None,
                    status: NoteStatus::Open,
                    author_email: "carol@acme.com".into(),
                    body: "Single-board 3D note".into(),
                    created_at: 95,
                    updated_at: 95,
                    resolved_at: None,
                    replies: Vec::new(),
                },
                ProjectNote {
                    id: 4,
                    board: None,
                    revision_sha: None,
                    assembly_rev: Some(7),
                    view: NoteView::Assembly,
                    x_nm: None,
                    y_nm: None,
                    layer: None,
                    refdes: None,
                    node_key: Some("pcb__nonexistent".into()),
                    local_pos_mm: Some([0.0, 0.0, 0.0]),
                    normal_dir: Some([0.0, 0.0, 1.0]),
                    discipline: None,
                    severity: None,
                    status: NoteStatus::Open,
                    author_email: "dave@acme.com".into(),
                    body: "Foreign node key".into(),
                    created_at: 105,
                    updated_at: 105,
                    resolved_at: None,
                    replies: Vec::new(),
                },
            ],
            ..Default::default()
        };
        let outcome = run_holistic_sync_with(&snapshot, &mut backend, |_| {})?;
        assert_eq!(outcome.notes_3d.len(), 1);
        assert_eq!(outcome.notes_3d[0].note_id, 1);
        assert_eq!(outcome.notes_3d[0].assembly_id.as_deref(), Some("asm-2"));
        assert_eq!(outcome.notes_3d[0].assembly_rev, Some(7));

        // 2. Follow-up BOM & note retrieval errors surface explicitly as warnings while
        //    preserving the committed snapshot rev.
        let mut fail_followup = MockBackend {
            fail_bom_fetch: Some("502 BOM backend timeout".into()),
            fail_notes_fetch: Some("503 notes endpoint down".into()),
            ..Default::default()
        };
        let warn_outcome = run_holistic_sync_with(&snapshot, &mut fail_followup, |_| {})?;
        assert_eq!(warn_outcome.assembly_rev, 7);
        assert!(warn_outcome.rolled_up_bom.is_none());
        assert!(warn_outcome.notes_3d.is_empty());
        assert_eq!(warn_outcome.follow_up_warnings.len(), 2);
        assert!(warn_outcome.follow_up_warnings[0].contains("rolled-up BOM"));
        assert!(warn_outcome.follow_up_warnings[1].contains("3D review notes"));
        Ok(())
    }

    #[test]
    fn multi_placement_sync_deduplicates_unique_board_preserves_glb_occurrences_and_rejects_bad_slug()
    -> TestResult {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let project_ref = drone_project_ref()?;

        // Controller (3 parts) + two placements of the SAME sensor board (2 parts each) = 7 parts total!
        let ctrl_eng = Engine::demo()?;
        let ctrl_proj = ctrl_eng.project().clone();
        let ctrl_parts = ctrl_proj.instances.len();

        let sensor_eng = Engine::demo()?;
        // Trim sensor board to a distinct subset so we know its exact part count.
        let sensor_proj = sensor_eng.project().clone();
        let sensor_parts = sensor_proj.instances.len();
        let expected_total_parts = ctrl_parts + sensor_parts * 2;
        assert!(expected_total_parts > 0);

        let spec = AssemblySpec::new(
            "dual-sensor-rig",
            vec![
                BoardEntry {
                    id: "controller".into(),
                    title: Some("Controller".into()),
                    prefix: Some("B1".into()),
                    board_id: Some("controller".into()),
                    project_path: None,
                    grounded: true,
                    initial_pose: TransformSpec::IDENTITY,
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
                BoardEntry {
                    id: "sensor-left".into(),
                    title: Some("Sensor Left".into()),
                    prefix: Some("S1".into()),
                    board_id: Some("sensor".into()),
                    project_path: None,
                    grounded: true,
                    initial_pose: TransformSpec::new(
                        [Nm::new(80_000_000)?, Nm::ZERO, Nm::ZERO],
                        [Angle::ZERO; 3],
                    ),
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
                BoardEntry {
                    id: "sensor-right".into(),
                    title: Some("Sensor Right".into()),
                    prefix: Some("S2".into()),
                    board_id: Some("sensor".into()),
                    project_path: None,
                    grounded: true,
                    initial_pose: TransformSpec::new(
                        [Nm::new(160_000_000)?, Nm::ZERO, Nm::ZERO],
                        [Angle::ZERO; 3],
                    ),
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
            ],
        );

        let mut projects: BTreeMap<String, Project> = BTreeMap::new();
        projects.insert("controller".into(), ctrl_proj);
        projects.insert("sensor-left".into(), sensor_proj.clone());
        projects.insert("sensor-right".into(), sensor_proj);
        let mut drafts = BTreeMap::new();
        let mut board_revisions = BTreeMap::new();
        let mut board_statuses = BTreeMap::new();
        for (occ, proj) in &projects {
            drafts.insert(occ.clone(), Drafts::default());
            let rev = hash_project_revision(proj);
            board_revisions.insert(occ.clone(), rev.clone());
            board_statuses.insert(
                occ.clone(),
                BoardReferenceStatus::Current { revision_hash: rev },
            );
        }
        let refs: BTreeMap<String, &Project> =
            projects.iter().map(|(k, v)| (k.clone(), v)).collect();
        let resolved = ResolvedAssembly::solve(&spec, &refs)?;
        let report = check_assembly(&spec, &refs)?;
        let unified_bom = build_unified_bom(&spec, &refs)?;

        // Every placement occurrence is counted once (ctrl + 2 * sensor).
        let bom_total: usize = unified_bom.lines.iter().map(|l| l.quantity).sum();
        assert_eq!(bom_total, expected_total_parts);

        let loaded = LoadedAssembly {
            path: None,
            dirty: false,
            spec,
            projects,
            drafts,
            board_revisions,
            board_statuses,
            solve_error: None,
            resolved,
            report,
            unified_bom,
        };

        // Export GLB and verify distinct occurrence node IDs.
        let glb_scene = build_assembly_glb_scene(&loaded)?;
        let glb_bytes = export_assembly_glb(&glb_scene)?;
        let glb_text = String::from_utf8_lossy(&glb_bytes);
        assert!(glb_text.contains("pcb__controller"));
        assert!(glb_text.contains("pcb__sensor-left"));
        assert!(glb_text.contains("pcb__sensor-right"));

        // Holistic sync pushes unique `sensor` board ONCE and publishes 3 placement pins!
        let snapshot = HolisticSyncSnapshot {
            project_ref: project_ref.clone(),
            registry_url: "https://hub.sparksmith.io".into(),
            assembly_id: Some("dual-sensor".into()),
            loaded,
            known_board_heads: BTreeMap::new(),
        };
        let mut backend = MockBackend::default();
        let outcome = run_holistic_sync_with(&snapshot, &mut backend, |_| {})?;
        assert_eq!(
            outcome.boards_pushed, 2,
            "must push unique controller + sensor once"
        );
        assert_eq!(backend.pushed_boards.len(), 2);
        assert_eq!(backend.created_requests[0].child_pins.len(), 3);
        let pin_pairs: Vec<(&str, &str)> = backend.created_requests[0]
            .child_pins
            .iter()
            .filter_map(|p| match p {
                AssemblyPin::Pcb { id, board, .. } => Some((id.as_str(), board.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            pin_pairs,
            vec![
                ("controller", "controller"),
                ("sensor-left", "sensor"),
                ("sensor-right", "sensor"),
            ]
        );

        // Invalid slug `sensor_aux` fails closed with 0 network calls (zero silent rewrite!).
        let mut bad_loaded = make_two_board_loaded()?;
        bad_loaded.spec.boards[1].board_id = Some("sensor_aux".into());
        let bad_snap = HolisticSyncSnapshot {
            project_ref,
            registry_url: "https://hub.sparksmith.io".into(),
            assembly_id: None,
            loaded: bad_loaded,
            known_board_heads: BTreeMap::new(),
        };
        let mut bad_backend = MockBackend::default();
        let bad_err = run_holistic_sync_with(&bad_snap, &mut bad_backend, |_| {})
            .err()
            .ok_or("expected invalid slug refusal")?;
        assert!(bad_err.contains("sensor_aux"), "got: {bad_err}");
        assert_eq!(bad_backend.policy_checks, 0);
        assert!(bad_backend.pushed_boards.is_empty());
        Ok(())
    }
}
