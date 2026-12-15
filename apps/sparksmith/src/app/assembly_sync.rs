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
use sparksmith_assembly::BoardSubstrate;
use sparksmith_assist::hub_org::{
    AssemblyBlobReceipt, AssemblyPin, AssemblySnapshotReply, BoardSlug, BoardSubstrateKind,
    CreateAssemblyRequest, HubOrgClient, RolledUpBom, UpsertBoardRequest,
};
use sparksmith_assist::hub_review::HubReviewClient;
use sparksmith_assist::project_sync::{
    ProjectSyncClient, ProjectSyncStore, PushRevisionRequest, build_contract_bom, parse_project_ref,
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
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

/// Progress stages emitted by the background holistic sync worker.
#[derive(Clone, Debug, PartialEq)]
pub enum HolisticSyncEvent {
    Stage(String),
    Done(HolisticSyncOutcome),
    Failed(String),
}

/// Completed result of a 1-click holistic Hub sync.
#[derive(Clone, Debug, PartialEq)]
pub struct HolisticSyncOutcome {
    pub project_ref: ProjectRef,
    pub assembly_rev: u64,
    pub boards_pushed: usize,
    pub boards_unchanged: usize,
    pub preview_glb_sha256: ContentHash,
    pub preview_glb_bytes: u64,
    pub rolled_up_bom: Option<RolledUpBom>,
    pub notes_3d: Vec<AssemblyNotePin>,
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
    pub loaded: LoadedAssembly,
    pub known_board_heads: BTreeMap<String, ContentHash>,
}

/// Input payload for pushing one board revision during holistic Hub sync.
pub struct BoardPushInput<'a> {
    pub project_ref: &'a ProjectRef,
    pub board_slug: &'a BoardSlug,
    pub title: &'a str,
    pub parent: Option<ContentHash>,
    pub project: &'a Project,
    pub drafts: &'a Drafts,
    pub substrate: BoardSubstrateKind,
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
    fn push_board_revision(&mut self, input: BoardPushInput<'_>) -> Result<ContentHash, String> {
        let BoardPushInput {
            project_ref,
            board_slug,
            title,
            parent,
            project,
            drafts,
            substrate,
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
                org_escrow: None,
            })
            .map_err(|e| format!("Failed pushing board '{}': {e}", board_slug))?;

        // Best-effort metadata sync for role/substrate/quantity on Hub.
        let _ = self.org.upsert_board(
            project_ref,
            board_slug,
            &UpsertBoardRequest {
                title: title.to_owned(),
                role: title.to_owned(),
                substrate,
                quantity_per_unit: 1,
            },
        );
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
            .map_err(|e| format!("Failed uploading assembly .glb blob: {e}"))
    }

    fn create_assembly(
        &mut self,
        project_ref: &ProjectRef,
        req: &CreateAssemblyRequest,
    ) -> Result<AssemblySnapshotReply, String> {
        self.org
            .create_assembly(project_ref, req)
            .map_err(|e| format!("Failed creating Hub assembly snapshot: {e}"))
    }

    fn fetch_rolled_up_bom(
        &mut self,
        project_ref: &ProjectRef,
        assembly_rev: u64,
    ) -> Result<Option<RolledUpBom>, String> {
        Ok(self
            .org
            .fetch_project_bom_or_offline(project_ref, Some(assembly_rev)))
    }

    fn list_project_notes(&mut self, project_ref: &ProjectRef) -> Result<Vec<ProjectNote>, String> {
        Ok(self
            .review
            .list_notes_or_empty(project_ref, Some(NoteStatusFilter::All)))
    }
}

/// Fail-closed preflight verification before any Hub sync or release.
pub fn validate_assembly_for_sync(loaded: &LoadedAssembly) -> Result<(), String> {
    if loaded.spec.boards.is_empty() {
        return Err("Add at least one child board before syncing the assembly to Hub.".into());
    }
    let issues = loaded.missing_or_stale_boards();
    if !issues.is_empty() {
        let details: Vec<String> = issues.into_iter().map(|(_, msg)| msg).collect();
        return Err(format!(
            "Holistic Hub sync blocked — missing or stale pinned board reference(s): {}",
            details.join(" | ")
        ));
    }
    loaded.spec.validate()?;
    Ok(())
}

/// Execute the full 1-click holistic Hub sync pipeline against `backend`.
pub fn run_holistic_sync_with<B: HolisticSyncBackend>(
    snapshot: &HolisticSyncSnapshot,
    backend: &mut B,
    mut on_stage: impl FnMut(&str),
) -> Result<HolisticSyncOutcome, String> {
    validate_assembly_for_sync(&snapshot.loaded)?;

    let mut boards_pushed = 0usize;
    let mut boards_unchanged = 0usize;
    let mut child_pins: Vec<AssemblyPin> = Vec::with_capacity(snapshot.loaded.spec.boards.len());

    // Step 1: Push every changed child board under its exact BoardSlug.
    on_stage("Pushing changed boards…");
    for entry in &snapshot.loaded.spec.boards {
        let raw_slug = entry.board_id.as_deref().unwrap_or(entry.id.as_str());
        let board_slug = BoardSlug::parse(raw_slug)
            .or_else(|| BoardSlug::parse(&sparksmith_core::fabrication::stem_of(raw_slug)))
            .ok_or_else(|| format!("Invalid board slug '{raw_slug}' for board '{}'", entry.id))?;
        let project = snapshot
            .loaded
            .projects
            .get(&entry.id)
            .ok_or_else(|| format!("Pinned board '{}' is missing.", entry.id))?;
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
            .ok_or_else(|| format!("Board '{}' transform is not resolved.", entry.id))?;
        let substrate = map_substrate(&entry.substrate);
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
        let known_head = snapshot.known_board_heads.get(board_slug.as_str()).copied();

        let revision_sha256 = if known_head == Some(local_sha) {
            boards_unchanged += 1;
            local_sha
        } else {
            on_stage(&format!("Pushing board '{}'…", board_slug));
            let pushed_sha = backend.push_board_revision(BoardPushInput {
                project_ref: &snapshot.project_ref,
                board_slug: &board_slug,
                title,
                parent: known_head,
                project,
                drafts: &drafts,
                substrate,
            })?;
            boards_pushed += 1;
            pushed_sha
        };

        child_pins.push(AssemblyPin::Pcb {
            id: entry.id.clone(),
            board: board_slug,
            revision_sha256,
            substrate,
            transform_mm_deg: transform3_to_mm_deg(&rb.transform),
        });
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

    // Step 4: Fetch rolled-up BOM & 3D ProjectNote pins.
    on_stage("Loading rolled-up BOM & 3D review pins…");
    let rolled_up_bom = backend.fetch_rolled_up_bom(&snapshot.project_ref, created.rev)?;
    let raw_notes = backend.list_project_notes(&snapshot.project_ref)?;
    let notes_3d = project_notes_to_pins(&raw_notes);

    Ok(HolisticSyncOutcome {
        project_ref: snapshot.project_ref.clone(),
        assembly_rev: created.rev,
        boards_pushed,
        boards_unchanged,
        preview_glb_sha256: receipt.sha256,
        preview_glb_bytes: receipt.bytes,
        rolled_up_bom,
        notes_3d,
    })
}

fn map_substrate(s: &BoardSubstrate) -> BoardSubstrateKind {
    match s {
        BoardSubstrate::Rigid => BoardSubstrateKind::Rigid,
        BoardSubstrate::Flex { .. } => BoardSubstrateKind::Flex,
        BoardSubstrate::RigidFlex { .. } => BoardSubstrateKind::RigidFlex,
    }
}

fn transform3_to_mm_deg(t: &Transform3) -> [f64; 6] {
    // Extract ZYX Euler angles (degrees) from rigid rotation matrix.
    let r = &t.rotation;
    let sy = (-r[2][0]).clamp(-1.0, 1.0);
    let ry = sy.asin();
    let (rx, rz) = if sy.abs() < 0.999_999 {
        (r[2][1].atan2(r[2][2]), r[1][0].atan2(r[0][0]))
    } else {
        (0.0, (-r[0][1]).atan2(r[1][1]))
    };
    [
        t.translation[0],
        t.translation[1],
        t.translation[2],
        rx.to_degrees(),
        ry.to_degrees(),
        rz.to_degrees(),
    ]
}

fn project_notes_to_pins(notes: &[ProjectNote]) -> Vec<AssemblyNotePin> {
    notes
        .iter()
        .filter_map(|n| {
            let node_key = n.node_key.clone()?;
            let local_pos_mm = n.local_pos_mm.unwrap_or([0.0, 0.0, 1.0]);
            let normal_dir = n.normal_dir.unwrap_or([0.0, 0.0, 1.0]);
            Some(AssemblyNotePin {
                note_id: n.id,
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

/// Non-blocking host owned by `App` for 1-click Holistic Hub Sync and 3D `ProjectNote` creation.
#[derive(Default)]
pub(crate) struct AssemblySyncHost {
    running: Option<Receiver<HolisticSyncEvent>>,
    creating_note: Option<Receiver<NotePinEvent>>,
    /// Cached per-board synced revision heads (`board_slug -> sha256`) for unchanged-board skipping.
    synced_heads: BTreeMap<String, ContentHash>,
}

impl AssemblySyncHost {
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

        let mut known_board_heads = self.synced_heads.clone();
        if let Some(path) = local_file.as_deref()
            && let Ok(store_path) = ProjectSyncStore::default_path()
            && let Ok(store) = ProjectSyncStore::load_from(&store_path)
            && let Some(rec) = store.get(path)
        {
            for (slug, head) in &rec.boards {
                known_board_heads
                    .entry(slug.as_str().to_owned())
                    .or_insert(head.last_sha256);
            }
        }

        let cloned_loaded = LoadedAssembly {
            path: loaded.path.clone(),
            dirty: loaded.dirty,
            spec: loaded.spec.clone(),
            projects: loaded.projects.clone(),
            drafts: loaded.drafts.clone(),
            board_revisions: loaded.board_revisions.clone(),
            board_statuses: loaded.board_statuses.clone(),
            resolved: loaded.resolved.clone(),
            report: loaded.report.clone(),
            unified_bom: loaded.unified_bom.clone(),
        };
        let snapshot = HolisticSyncSnapshot {
            project_ref,
            registry_url: registry_url.to_owned(),
            loaded: cloned_loaded,
            known_board_heads,
        };

        let (tx, rx): (Sender<HolisticSyncEvent>, Receiver<HolisticSyncEvent>) = mpsc::channel();
        let wake = ctx.clone();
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
                let res = run_holistic_sync_with(&snapshot, &mut backend, |stage| {
                    let _ = tx.send(HolisticSyncEvent::Stage(stage.to_owned()));
                    wake.request_repaint();
                });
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
                self.running = Some(rx);
                assembly.hub_sync_busy = true;
                assembly.hub_sync_stage = Some("Starting holistic Hub sync…".into());
                assembly.error = None;
            }
            Err(e) => {
                assembly.error = Some(format!("Could not start holistic sync worker: {e}"));
            }
        }
    }

    /// Create a persistent 3D `ProjectNote` pin anchored to a member in the synced assembly.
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
        let project_ref =
            match resolve_target_project_ref(&assembly.hub_project_input, local_file.as_deref()) {
                Ok(r) => r,
                Err(_) => {
                    // Offline/local fallback: keep pin locally visible in the viewport immediately.
                    let next_id = assembly.hub_notes.len() as u64 + 1;
                    assembly.hub_notes.push(AssemblyNotePin {
                        note_id: next_id,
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
        let assembly_rev = assembly.last_hub_assembly_rev;
        let registry = registry_url.to_owned();
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        if std::thread::Builder::new()
            .name("sparksmith-asm-note".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let res = HubReviewClient::from_keychain(&registry)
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
                                    body: body.clone(),
                                },
                            )
                            .map_err(|e| format!("Could not save 3D note on Hub: {e}"))
                    });
                let ev = match res {
                    Ok(note) => NotePinEvent::Created(AssemblyNotePin {
                        note_id: note.id,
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
            self.creating_note = Some(rx);
        }
    }

    /// Poll background holistic sync & 3D note creation channels on each UI frame.
    pub(crate) fn poll(&mut self, ctx: &egui::Context, assembly: &mut AssemblyInspectorState) {
        if let Some(rx) = self.running.take() {
            let mut keep = true;
            loop {
                match rx.try_recv() {
                    Ok(HolisticSyncEvent::Stage(stage)) => {
                        assembly.hub_sync_stage = Some(stage);
                    }
                    Ok(HolisticSyncEvent::Done(outcome)) => {
                        assembly.hub_sync_busy = false;
                        assembly.hub_sync_stage = None;
                        assembly.last_hub_assembly_rev = Some(outcome.assembly_rev);
                        assembly.rolled_up_bom = outcome.rolled_up_bom.clone();
                        assembly.hub_notes = outcome.notes_3d.clone();
                        assembly.error = None;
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
                        crate::kit::toast::post(
                            ctx,
                            crate::kit::severity::Level::Ok,
                            summary,
                            Vec::new(),
                        );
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
                self.running = Some(rx);
            }
        }

        if let Some(rx) = self.creating_note.take() {
            match rx.try_recv() {
                Ok(NotePinEvent::Created(pin)) => {
                    assembly.hub_notes.push(pin);
                    assembly.status_note = Some("Saved 3D note pin to Sparksmith Hub.".into());
                }
                Ok(NotePinEvent::Failed(err)) => {
                    assembly.error = Some(err);
                }
                Err(TryRecvError::Empty) => {
                    self.creating_note = Some(rx);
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
        AssemblySpec, BoardEntry, BoardPlacement, ResolvedAssembly, build_unified_bom,
        check_assembly,
    };
    use sparksmith_core::Engine;
    use sparksmith_core::units::{Angle, Nm, PointNm};
    use sparksmith_hub_contract::publish::{EntryName, PublisherSlug};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[derive(Default)]
    struct MockBackend {
        pushed_boards: Vec<String>,
        uploaded_blobs: Vec<(ContentHash, usize, String)>,
        created_requests: Vec<CreateAssemblyRequest>,
        bom_fetches: Vec<u64>,
        notes_fetches: usize,
    }

    impl HolisticSyncBackend for MockBackend {
        fn push_board_revision(
            &mut self,
            input: BoardPushInput<'_>,
        ) -> Result<ContentHash, String> {
            self.pushed_boards
                .push(input.board_slug.as_str().to_owned());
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
            Ok(AssemblySnapshotReply {
                rev: 7,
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
            Ok(vec![ProjectNote {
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
                status: NoteStatus::Open,
                author_email: "bob@acme.com".into(),
                body: "Verify connector height clearance".into(),
                created_at: 1_765_300_100,
                updated_at: 1_765_300_100,
                resolved_at: None,
                replies: Vec::new(),
            }])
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
                    placement: BoardPlacement::Explicit {
                        origin_nm: [Nm::ZERO; 3],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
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
                    placement: BoardPlacement::Explicit {
                        origin_nm: [Nm::new(60_000_000)?, Nm::ZERO, Nm::ZERO],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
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
            resolved,
            report,
            unified_bom,
        })
    }

    #[test]
    fn holistic_sync_orchestrates_changed_boards_glb_cas_snapshot_bom_and_3d_notes() -> TestResult {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let loaded = make_two_board_loaded()?;
        let project_ref = ProjectRef {
            publisher: PublisherSlug::parse("acme").ok_or("pub")?,
            project: EntryName::parse("drone-v2").ok_or("proj")?,
        };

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
        known_heads.insert("main".into(), bytes_hash(&main_bytes));

        let snapshot = HolisticSyncSnapshot {
            project_ref,
            registry_url: "https://hub.sparksmith.io".into(),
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
        assert_eq!(backend.pushed_boards, vec!["daughter".to_owned()]);
        assert_eq!(backend.uploaded_blobs.len(), 1);
        assert_eq!(backend.uploaded_blobs[0].2, "model/gltf-binary");
        assert!(backend.uploaded_blobs[0].1 > 12);
        assert_eq!(backend.created_requests.len(), 1);
        assert_eq!(backend.created_requests[0].child_pins.len(), 2);
        assert_eq!(backend.bom_fetches, vec![7]);
        assert_eq!(backend.notes_fetches, 1);
        assert_eq!(outcome.notes_3d.len(), 1);
        assert_eq!(outcome.notes_3d[0].node_key, "pcb__daughter");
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
        let project_ref = ProjectRef {
            publisher: PublisherSlug::parse("acme").ok_or("pub")?,
            project: EntryName::parse("drone-v2").ok_or("proj")?,
        };
        let snapshot = HolisticSyncSnapshot {
            project_ref: project_ref.clone(),
            registry_url: "https://hub.sparksmith.io".into(),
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
            loaded: stale_loaded,
            known_board_heads: BTreeMap::new(),
        };
        let stale_err = run_holistic_sync_with(&stale_snapshot, &mut backend, |_| {});
        assert!(stale_err.is_err());
        assert!(stale_err.err().unwrap_or_default().contains("stale"));
        assert!(backend.pushed_boards.is_empty());
        Ok(())
    }
}
