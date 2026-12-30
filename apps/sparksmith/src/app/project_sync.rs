//! Desktop Project Sync, native Sparksmith Hub browser, 1-click Remix,
//! Phase B Board Review Workspace, Phase C Org/Program Switcher & AI Privacy Mode,
//! subtle top-bar account/sync chip, and `sparksmith://` deep-link handler
//! (`docs/hub-contract.md`, contract 1.6–1.8).
//!
//! Offline-first & zero-account invariant:
//! - Local editing, saving, and offline library search work with no account.
//! - Community Boards browsing and 1-click Remix work without signing in.
//! - The top-bar account/sync chip stays silent when offline or signed out.
use super::App;
use crate::collab_ui::{self, LiveSessionStatus, TopBarCollabAction};
use crate::file_ui::{OpenPathOutcome, OpenPathRequest};
use crate::kit;
use crate::kit::severity::Level;
use crate::online_library::{AccountAction, AccountView, open_in_browser};
use crate::program_hub_ui::{self, ProgramHubAction, ProgramHubState};
use crate::review_pins_ui::{self, DocConflictKind, ReviewAction, ReviewWorkspaceState};
use egui::vec2;
use sparksmith_assist::collab_client::{
    COLLAB_RESYNC_REQUIRED_MESSAGE, CollabError, CollabEvent, CollabHttpClient, CollabJoinRequest,
    CollabReconciler, CollabSessionHandle, CollabToken, E2EE_COLLAB_UNSUPPORTED_MESSAGE,
    format_resync_required_message,
};
use sparksmith_assist::e2ee::{
    AccountKeypair, HubE2eeClient, HubE2eeEnvelope, HubMilestoneTag, HubProjectE2eePolicy,
    MilestoneStage, keychain_load_keypair, keychain_store_keypair,
};
use sparksmith_assist::fab_order::{FabProvidersManifest, fetch_fab_providers_manifest};
use sparksmith_assist::hub_org::{
    HubOrgClient, OrgDetailReply, OrgPolicy, OrgSlug, OrgSummary, ProjectDetail, RolledUpBom,
};
use sparksmith_assist::hub_review::{
    AiPrivacyMode, CreateReviewRequest, DocSlug, HubReviewClient, NoteStatusFilter,
    ProjectAiPreferences, ProjectNote, ProjectReviewsReply, ResearchDoc, ResearchDocSummary,
    WorkspaceRole, WorkspaceSummary,
};
use sparksmith_assist::project_sync::{
    BoardSyncStatus, DownloadedRemix, InitialProjectSettings, LocalSyncRecord, OrgEscrowConfig,
    ProjectSyncClient, ProjectSyncStore, PublicFabContext, PushRevisionRequest, SyncBoardSlug,
    SyncEntryName, SyncError, SyncHash, SyncOwnerRevision, SyncPage, SyncProjectRef,
    SyncProjectRow, SyncProjectSort, SyncPublicProjectRow, SyncPublicProjectsQuery,
    SyncPublisherSlug, SyncRemixOf, SyncSpdx, SyncUpdateProjectRequest, SyncVisibility,
    build_contract_bom, default_hub_downloads_dir, default_remix_dir, download_public_project,
    fetch_public_projects, fetch_share_top_preview, format_bytes, hash_local_file,
    suggest_project_slug,
};
use sparksmith_core::collab::CollabPresence;
use sparksmith_core::format::EditorFile;
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};

/// Standardized `sparksmith://` deep-link parser and arrival queue.
#[path = "deep_link.rs"]
pub(crate) mod deep_link;

/// Active tab of the Project Sync / Sparksmith Hub window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum SyncTab {
    #[default]
    CurrentProject,
    BrowseHub,
    Review,
    Programs,
}

/// Spatial review jump target carried by a `sparksmith://open/project/...` link
/// (extracted to [`deep_link::PendingProjectJump`] for F3 deferred post-load consumption).
type SpatialJumpTarget = deep_link::PendingProjectJump;

/// Pending Co-op Room join requested by a `sparksmith://open/project/...?room=...&board=...`
/// deep link, held until the opened project finishes loading into the window.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingCoopRoomJoin {
    project: SyncProjectRef,
    room_id: String,
    board: Option<SyncBoardSlug>,
    awaiting_path: Option<PathBuf>,
}

/// Result of a background Phase B review workspace job, strictly bound to its
/// originating `(project, board, opening_epoch)` so delayed responses can never
/// overwrite another board's state.
enum ReviewJobDone {
    LoadedWorkspace {
        target_project: SyncProjectRef,
        target_board: SyncBoardSlug,
        target_revision: SyncHash,
        opening_epoch: u64,
        summary: Box<WorkspaceSummary>,
        notes: Vec<ProjectNote>,
        reviews: Option<ProjectReviewsReply>,
        docs: Vec<ResearchDocSummary>,
    },
    LoadedDoc {
        target_project: SyncProjectRef,
        target_board: SyncBoardSlug,
        opening_epoch: u64,
        doc: ResearchDoc,
    },
    SavedDoc {
        target_project: SyncProjectRef,
        target_board: SyncBoardSlug,
        opening_epoch: u64,
        doc: ResearchDoc,
    },
    DeletedDoc {
        target_project: SyncProjectRef,
        target_board: SyncBoardSlug,
        opening_epoch: u64,
        slug: String,
    },
    DocConflict {
        target_project: SyncProjectRef,
        target_board: SyncBoardSlug,
        opening_epoch: u64,
        kind: DocConflictKind,
        slug: String,
        message: String,
    },
    UploadedAsset {
        target_project: SyncProjectRef,
        target_board: SyncBoardSlug,
        opening_epoch: u64,
        slug: String,
        filename: String,
    },
    DownloadedAsset {
        filename: String,
        path: PathBuf,
    },
    NoteCreated {
        submission_id: u64,
        target_project: SyncProjectRef,
        target_board: SyncBoardSlug,
        target_revision: SyncHash,
        opening_epoch: u64,
        note_id: u64,
    },
    NoteFailed {
        submission_id: u64,
        error: String,
    },
    Mutated {
        target_project: SyncProjectRef,
        target_board: SyncBoardSlug,
        opening_epoch: u64,
        message: String,
    },
    Failed {
        target_project: SyncProjectRef,
        target_board: SyncBoardSlug,
        opening_epoch: u64,
        error: String,
    },
}

/// Result of a background Phase C org / program / AI privacy job.
enum ProgramJobDone {
    LoadedOrgs {
        orgs: Vec<OrgSummary>,
        account_ai_prefs: Option<sparksmith_assist::hub_review::AccountAiPreferences>,
        project_ai_prefs: Option<ProjectAiPreferences>,
    },
    LoadedOrgDetail(OrgDetailReply),
    LoadedProject {
        detail: Box<ProjectDetail>,
        bom: Option<RolledUpBom>,
    },
    LoadedBom(RolledUpBom),
    ExportedBomCsv(PathBuf),
    UpdatedAccountAiPrefs(sparksmith_assist::hub_review::AccountAiPreferences),
    UpdatedProjectAiPrefs(ProjectAiPreferences),
    Failed(String),
}

/// Copy-once Recovery Key modal shown immediately when initializing a fresh
/// X25519 E2EE account keypair for the first time.
#[derive(Clone, Debug)]
pub(crate) struct RecoveryKeyModal {
    pub fingerprint: String,
    pub phrase_24_words: String,
    pub hex_key: String,
    pub copied_note: Option<String>,
}

/// Result of a non-blocking background onboarding context fetch (account
/// publisher handle, organizations list, and per-org E2EE policies).
struct OnboardingContextDone {
    account_publisher: Option<Option<String>>,
    orgs: Vec<OrgSummary>,
    org_policies: BTreeMap<String, OrgPolicy>,
}

/// Result of a background current-project sync worker job.
enum JobDone {
    Refreshed {
        target_project: SyncProjectRef,
        target_board: SyncBoardSlug,
        opening_epoch: u64,
        record: Option<LocalSyncRecord>,
        revisions: Vec<SyncOwnerRevision>,
        share_url: Option<String>,
        e2ee_policy: Option<HubProjectE2eePolicy>,
        milestones: Vec<HubMilestoneTag>,
        org_policy: Option<OrgPolicy>,
        error: Option<String>,
    },
    Uploaded {
        target_project: SyncProjectRef,
        board: SyncBoardSlug,
        opening_epoch: u64,
        record: LocalSyncRecord,
        revisions: Vec<SyncOwnerRevision>,
        share_url: Option<String>,
        generated_recovery: Option<RecoveryKeyModal>,
        public_fab_zip_error: Option<String>,
        claimed_publisher: Option<String>,
    },
    Diverged {
        target_project: SyncProjectRef,
        target_board: SyncBoardSlug,
        opening_epoch: u64,
        message: String,
        revisions: Vec<SyncOwnerRevision>,
        account_copy: Option<PathBuf>,
        account_copy_record: Option<LocalSyncRecord>,
        generated_recovery: Option<RecoveryKeyModal>,
    },
    Restored {
        path: PathBuf,
        sha256: SyncHash,
        record: LocalSyncRecord,
    },
    VisibilityChanged {
        visibility: SyncVisibility,
        share_url: Option<String>,
    },
    MilestoneCreated {
        target_project: SyncProjectRef,
        target_board: SyncBoardSlug,
        opening_epoch: u64,
        tag: HubMilestoneTag,
    },
    FailedAfterClaim {
        claimed_publisher: String,
        error: String,
        generated_recovery: Option<RecoveryKeyModal>,
    },
    Failed {
        error: String,
        generated_recovery: Option<RecoveryKeyModal>,
    },
}

impl JobDone {
    fn failed(error: impl Into<String>) -> Self {
        Self::Failed {
            error: error.into(),
            generated_recovery: None,
        }
    }
}

/// Result of a background Hub browsing / open / remix job.
enum HubJobDone {
    Loaded {
        my_projects: Vec<SyncProjectRow>,
        community_projects: Vec<SyncPublicProjectRow>,
        error: Option<String>,
    },
    OpenedProject {
        label: String,
        path: PathBuf,
        record: Option<LocalSyncRecord>,
        board: Option<SyncBoardSlug>,
        revision: Option<SyncHash>,
    },
    Remixed(DownloadedRemix),
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VisibilityChoice {
    Unset,
    Private,
    Public,
    Link,
}

impl VisibilityChoice {
    fn from_sync(v: SyncVisibility) -> Self {
        match v {
            SyncVisibility::Private => Self::Private,
            SyncVisibility::Public => Self::Public,
            SyncVisibility::Link => Self::Link,
        }
    }

    fn to_sync(self) -> Option<SyncVisibility> {
        match self {
            Self::Unset => None,
            Self::Private => Some(SyncVisibility::Private),
            Self::Public => Some(SyncVisibility::Public),
            Self::Link => Some(SyncVisibility::Link),
        }
    }
}

const MAX_PREVIEW_TEXTURES: usize = 48;

/// Identity binding a Co-op Room connection, pending join, or remote op stream
/// strictly to one `(project_epoch, project, board_id, engine_generation,
/// base_revision)`. Any mismatch causes the stale room or join to be dropped
/// without touching the active board's `Engine`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CoopBoardBinding {
    pub project_epoch: u64,
    pub project: SyncProjectRef,
    pub board_id: SyncBoardSlug,
    pub engine_generation: u64,
    pub base_revision: SyncHash,
}

/// Result sent back from the off-thread Co-op Room connection task.
enum CoopConnectResult {
    Connected {
        handle: Box<CollabSessionHandle>,
        invite_url: String,
        binding: CoopBoardBinding,
    },
    PlanRequired {
        binding: CoopBoardBinding,
        message: String,
    },
    E2eeUnsupported {
        binding: CoopBoardBinding,
        message: String,
    },
    ResyncRequired {
        binding: CoopBoardBinding,
        message: String,
    },
    Failed {
        binding: CoopBoardBinding,
        message: String,
    },
}

/// UI actions emitted by the `Co-op Room (Experimental)` section inside `Project Sync…`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CoopSectionAction {
    #[default]
    None,
    JoinRoom,
    CopyInviteLink,
    LeaveRoom,
    UndoLocal,
    RedoLocal,
    ResyncFromHub,
    DismissNotice,
}

/// Cooperative live-editing room state owned by [`ProjectSyncWindow`].
#[derive(Default)]
pub(super) struct CoopRoomState {
    pub(super) status: LiveSessionStatus,
    pub(super) local_session_id: String,
    pub(super) peers: Vec<CollabPresence>,
    pub(super) invite_url: Option<String>,
    pub(super) invite_token: String,
    pub(super) error: Option<String>,
    pub(super) resync_banner: Option<String>,
    pub(super) pending_resync_pull: bool,
    pub(super) note: Option<String>,
    pub(super) busy: bool,
    pending_binding: Option<CoopBoardBinding>,
    active_binding: Option<CoopBoardBinding>,
    connecting: Option<Receiver<CoopConnectResult>>,
    handle: Option<CollabSessionHandle>,
    reconciler: Option<CollabReconciler>,
}

impl CoopRoomState {
    pub(super) fn has_handle(&self) -> bool {
        self.handle.is_some()
    }

    pub(super) fn is_read_only_viewer(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| !h.role().can_edit())
    }

    pub(super) fn is_editing_live(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| {
            h.role().can_edit()
                && !h.is_disconnected()
                && !h.is_resync_required()
                && self
                    .reconciler
                    .as_ref()
                    .is_none_or(|r| r.sync_state().is_live())
        })
    }

    pub(super) fn can_undo(&self) -> bool {
        self.is_editing_live()
            && self
                .reconciler
                .as_ref()
                .is_some_and(CollabReconciler::can_undo)
    }

    pub(super) fn can_redo(&self) -> bool {
        self.is_editing_live()
            && self
                .reconciler
                .as_ref()
                .is_some_and(CollabReconciler::can_redo)
    }

    pub(super) fn undo_title(&self) -> Option<&'static str> {
        self.reconciler
            .as_ref()
            .and_then(CollabReconciler::undo_title)
    }

    pub(super) fn redo_title(&self) -> Option<&'static str> {
        self.reconciler
            .as_ref()
            .and_then(CollabReconciler::redo_title)
    }

    pub(super) fn is_active_or_connecting(&self) -> bool {
        self.handle.is_some()
            || self.connecting.is_some()
            || !matches!(self.status, LiveSessionStatus::Offline)
    }

    fn sync_canvas(&self) {
        if matches!(self.status, LiveSessionStatus::Connected { .. }) {
            collab_ui::sync_canvas_presence(self.local_session_id.clone(), self.peers.clone());
        } else {
            collab_ui::clear_canvas_presence();
        }
    }

    fn reset(&mut self) {
        self.pending_binding = None;
        self.active_binding = None;
        self.connecting = None;
        self.reconciler = None;
        if let Some(handle) = self.handle.take() {
            handle.disconnect();
        }
        self.status = LiveSessionStatus::Offline;
        self.local_session_id.clear();
        self.peers.clear();
        self.invite_url = None;
        self.error = None;
        self.resync_banner = None;
        self.pending_resync_pull = false;
        self.note = None;
        self.busy = false;
        collab_ui::clear_canvas_presence();
    }
}

/// Render the `Co-op Room (Experimental)` section inside `Project Sync…`.
fn show_coop_room_section(
    ui: &mut egui::Ui,
    coop: &mut CoopRoomState,
    signed_in: bool,
    has_synced_record: bool,
    e2ee_enabled: bool,
) -> CoopSectionAction {
    let mut action = CoopSectionAction::None;
    let peer_badge = match &coop.status {
        LiveSessionStatus::Connected { peer_count, .. } => Some((*peer_count).max(1)),
        _ => None,
    };
    kit::section(
        ui,
        "sync-coop-room",
        "Co-op Room (Experimental)",
        true,
        peer_badge,
        |ui| {
            if let Some(banner) = &coop.resync_banner {
                kit::refusal_wrapped(ui, banner);
                kit::actions(ui, |ui| {
                    if ui_kit::button(
                        ui,
                        "Resync from Hub",
                        Button::Enabled(signed_in && has_synced_record),
                    )
                    .clicked()
                    {
                        action = CoopSectionAction::ResyncFromHub;
                    }
                    if ui_kit::button(ui, "Dismiss", Button::Normal).clicked() {
                        action = CoopSectionAction::DismissNotice;
                    }
                });
            } else if let Some(err) = &coop.error {
                kit::refusal_wrapped(ui, err);
            }
            if let Some(note) = &coop.note {
                kit::note(ui, note);
            }
            match &coop.status {
                LiveSessionStatus::Offline => {
                    kit::note(
                        ui,
                        "Experimental live co-editing: shared peer cursors, selection halos, and role-based room access (Owner / Editor / Viewer). Local offline CAD needs no room.",
                    );
                    kit::text_row(ui, "Invite token", &mut coop.invite_token);
                    let can_join = signed_in && has_synced_record && !e2ee_enabled && !coop.busy;
                    if e2ee_enabled {
                        kit::note(ui, E2EE_COLLAB_UNSUPPORTED_MESSAGE);
                    } else if !signed_in {
                        kit::note(
                            ui,
                            "Sign in and sync this project once to start or join a Co-op Room.",
                        );
                    } else if !has_synced_record {
                        kit::note(
                            ui,
                            "Sync this project to Sparksmith Hub first to start a Co-op Room.",
                        );
                    }
                    kit::actions(ui, |ui| {
                        let label = if coop.busy {
                            "Joining Co-op Room…"
                        } else {
                            "Join Co-op Room"
                        };
                        if ui_kit::button(ui, label, Button::Enabled(can_join)).clicked() {
                            action = CoopSectionAction::JoinRoom;
                        }
                    });
                }
                LiveSessionStatus::Connected {
                    room_id,
                    role,
                    peer_count,
                    pending_ops,
                    server_seq,
                } => {
                    kit::value_row(ui, "Room", room_id);
                    kit::value_row(ui, "Role", collab_ui::role_badge_label(*role));
                    let status_str = if *pending_ops > 0 {
                        format!(
                            "Experimental · Connected · {} peers · seq {server_seq} ({pending_ops} syncing)",
                            (*peer_count).max(1)
                        )
                    } else {
                        format!(
                            "Experimental · Connected · {} peers · seq {server_seq}",
                            (*peer_count).max(1)
                        )
                    };
                    kit::value_row(ui, "Session", &status_str);
                    if !role.can_edit() {
                        kit::note(
                            ui,
                            "Read-only Viewer: receiving live peer edits and presence. Local edits are blocked from broadcasting.",
                        );
                    }
                    if let Some(url) = &coop.invite_url {
                        kit::value_row(ui, "Invite link", url);
                    }
                    if !coop.peers.is_empty() {
                        kit::note(ui, "Connected peers");
                        for peer in &coop.peers {
                            let is_me = peer.session_id == coop.local_session_id;
                            let handle = if is_me {
                                format!("{} (you)", collab_ui::peer_handle(&peer.display_name))
                            } else {
                                collab_ui::peer_handle(&peer.display_name)
                            };
                            let ws = peer.workspace.as_deref().unwrap_or("active");
                            kit::value_row(
                                ui,
                                &handle,
                                &format!("{} · {ws}", collab_ui::role_badge_label(peer.role)),
                            );
                        }
                    }
                    let can_undo = role.can_edit()
                        && coop
                            .reconciler
                            .as_ref()
                            .is_some_and(CollabReconciler::can_undo);
                    let can_redo = role.can_edit()
                        && coop
                            .reconciler
                            .as_ref()
                            .is_some_and(CollabReconciler::can_redo);
                    kit::actions(ui, |ui| {
                        if role.can_edit() {
                            if ui_kit::button(ui, "Undo my edit", Button::Enabled(can_undo))
                                .clicked()
                            {
                                action = CoopSectionAction::UndoLocal;
                            }
                            if ui_kit::button(ui, "Redo my edit", Button::Enabled(can_redo))
                                .clicked()
                            {
                                action = CoopSectionAction::RedoLocal;
                            }
                        }
                        if ui_kit::button(
                            ui,
                            "Copy Invite Link",
                            Button::Enabled(coop.invite_url.is_some()),
                        )
                        .clicked()
                        {
                            action = CoopSectionAction::CopyInviteLink;
                        }
                        if ui_kit::button(ui, "Leave Room", Button::Normal).clicked() {
                            action = CoopSectionAction::LeaveRoom;
                        }
                    });
                }
                LiveSessionStatus::Reconnecting {
                    last_server_seq,
                    pending_ops,
                } => {
                    kit::value_row(
                        ui,
                        "Session",
                        &format!("Reconnecting from seq {last_server_seq} ({pending_ops} queued)"),
                    );
                    kit::actions(ui, |ui| {
                        if ui_kit::button(ui, "Leave Room", Button::Normal).clicked() {
                            action = CoopSectionAction::LeaveRoom;
                        }
                    });
                }
                LiveSessionStatus::PlanNotice { message } => {
                    kit::note(ui, message);
                    kit::actions(ui, |ui| {
                        if ui_kit::button(ui, "Dismiss", Button::Normal).clicked() {
                            action = CoopSectionAction::DismissNotice;
                        }
                    });
                }
            }
        },
    );
    action
}

type ExampleDownloadJob = (String, Receiver<Result<(String, PathBuf), String>>);

/// State of the Project Sync & Sparksmith Hub window (`project.sync`).
#[derive(Default)]
pub(super) struct ProjectSyncWindow {
    open: bool,
    tab: SyncTab,
    /// Path of the open file this window was opened for (resets state if the
    /// user opens a different project).
    for_path: Option<PathBuf>,
    /// Monotonic epoch incremented whenever the active document or active board
    /// switches, invalidating stale async sync/review/co-op callbacks.
    project_epoch: u64,
    /// Last active board ID observed for this project (triggers board-switch isolation).
    last_observed_board_id: String,
    /// Last `Engine::opening()` observed outside Co-op's own reconciler updates.
    last_observed_opening: u64,
    /// Local sync state for the open file, if already synced once.
    pub(super) record: Option<LocalSyncRecord>,
    /// Pending `remix_of` attribution for an unsynced remixed project.
    pending_remix: Option<SyncRemixOf>,
    /// Project slug input (first sync).
    project_slug: String,
    /// Explicit visibility choice (starts `Unset` on first sync so nothing
    /// ever silently defaults to public).
    visibility: Option<VisibilityChoice>,
    /// Licence string (required when Public or Link).
    licence: String,
    /// Offer project file for download on the share page.
    download: bool,
    /// Fetched revision history (newest first).
    revisions: Vec<SyncOwnerRevision>,
    /// Share page URL when visibility is Public or Link.
    share_url: Option<String>,
    /// Separate file downloaded on divergence or restore, ready to open.
    separate_copy: Option<(String, PathBuf)>,
    /// Active background current-project sync job receiver and status line.
    job: Option<(String, Receiver<JobDone>)>,
    /// Last user-visible error/refusal message.
    error: Option<String>,
    /// Last success confirmation note.
    status: Option<String>,
    /// Sort order for Community Boards (`GET /v1/projects?sort=...`).
    hub_sort: SyncProjectSort,
    /// Signed-in user's synced projects (`Route::MyProjects`).
    my_projects: Vec<SyncProjectRow>,
    /// Public community showcase projects (`Route::PublicProjects`).
    community_projects: Vec<SyncPublicProjectRow>,
    /// Whether Hub lists have been requested at least once.
    hub_loaded: bool,
    /// Whether at least one Hub refresh completed (succeeded or failed).
    hub_checked: bool,
    /// Human-readable status of the most recent Hub refresh.
    hub_status: Option<String>,
    /// Last Hub browsing error (offline/network degradation note).
    hub_error: Option<String>,
    /// Active background Hub list/open/remix job.
    hub_job: Option<(String, Receiver<HubJobDone>)>,
    /// Cached `top.png` thumbnails for Community Boards and Featured Examples,
    /// keyed by `"publisher/project"`.
    pub(super) preview_textures: BTreeMap<String, egui::TextureHandle>,
    /// Background thumbnail bytes stream for Community Boards & Featured Examples.
    preview_rx: Option<Receiver<(String, Vec<u8>)>>,
    /// Curated featured public examples fetched anonymously from Hub (`GET /v1/projects?featured=true&sort=featured`).
    pub(super) featured_examples: Vec<SyncPublicProjectRow>,
    /// Whether the anonymous featured examples fetch has been started at least once.
    featured_loaded: bool,
    /// Whether the featured examples fetch is currently in flight.
    pub(super) featured_loading: bool,
    /// Offline / error hint when featured examples could not be loaded.
    pub(super) featured_error: Option<String>,
    /// Background anonymous featured examples fetch channel.
    featured_job: Option<Receiver<Result<Vec<SyncPublicProjectRow>, String>>>,
    /// Background download channel when opening a featured example as an untitled copy.
    example_download_job: Option<ExampleDownloadJob>,
    /// Pending spatial review jump target from a `sparksmith://open/project` link.
    pending_spatial_jump: Option<SpatialJumpTarget>,
    /// Review note ID awaiting confirmation once the workspace notes finish loading (F3).
    pending_note_focus: Option<u64>,
    /// Session-observed remote head revision SHA-256 per board slug, used by F8
    /// honest sync status (`Uploaded` vs `RemoteChanged` vs `StatusUnknown`).
    observed_remote_heads: BTreeMap<SyncBoardSlug, SyncHash>,
    /// Cached SHA-256 of the open local file on disk, keyed by
    /// `(path, save_generation, disk_identity)` so local saves refresh the hash
    /// once without hashing on every UI frame (F8).
    local_disk_hash_cache: Option<(
        PathBuf,
        u64,
        Option<sparksmith_io::DiskIdentity>,
        Option<SyncHash>,
    )>,
    /// Pending Co-op Room join from a `sparksmith://open/project/...?room=...` link.
    pending_coop_room: Option<PendingCoopRoomJoin>,
    /// Phase B board review workspace state (notes, discipline sign-offs, docs).
    review_state: ReviewWorkspaceState,
    /// Active background Phase B review worker receiver.
    review_job: Option<Receiver<ReviewJobDone>>,
    /// Deduplication key for cold-start background `RefreshWorkspace` hydration
    /// `(project_epoch, project_ref, board_slug, revision_sha)` so we fetch at
    /// most once per synced board/revision without looping on network errors.
    review_auto_hydrated_key: Option<(u64, String, String, SyncHash)>,
    /// Phase C org/program switcher, rolled-up BOM, and AI privacy mode state.
    program_state: ProgramHubState,
    /// Active background Phase C org/program/AI worker receiver.
    program_job: Option<Receiver<ProgramJobDone>>,
    /// Last Hub-committed account AI privacy mode, used to roll back optimistic
    /// stricter enforcement and Settings UI if `PUT /v1/account/ai/preferences` fails.
    committed_account_ai_mode: Option<AiPrivacyMode>,
    /// Queued `SetAccountAiMode` waiting for an active `program_job` to finish so
    /// mode changes from Settings / Program Hub are never silently dropped.
    queued_account_ai_mode: Option<AiPrivacyMode>,
    /// When `Some(mode)`, the active `program_job` is saving `SetAccountAiMode(mode)`.
    in_flight_ai_mode_save: Option<AiPrivacyMode>,
    /// Selected workspace scope for first sync (`None` = Personal workspace,
    /// `Some(org_slug)` = Organization workspace `<org-slug>/<project>`).
    selected_workspace_org: Option<String>,
    /// Whether the signed-in account's personal publisher state has been read.
    account_publisher_known: bool,
    /// Signed-in account's personal publisher handle (`None` if not claimed yet).
    account_publisher: Option<String>,
    /// Inline `"Your Sparksmith handle"` text input shown for personal first-sync
    /// when `account_publisher` is `None`.
    claim_handle_input: String,
    /// Cached per-organization E2EE policies fetched in the background.
    org_policies: BTreeMap<String, OrgPolicy>,
    /// Non-blocking background receiver fetching account handle, orgs, and org policies.
    onboarding_job: Option<Receiver<OnboardingContextDone>>,
    /// Zero-Knowledge E2EE enabled for the current private project.
    e2ee_enabled: bool,
    /// Organization policy enforces E2EE (`require_e2ee == true`), locking the toggle ON.
    org_require_e2ee: bool,
    /// Optional organization offline X25519 escrow public key (base64).
    org_escrow_pubkey_b64: Option<String>,
    /// Copy-once Recovery Key modal shown when initializing E2EE keys for the first time.
    recovery_modal: Option<RecoveryKeyModal>,
    /// Signed ECO release milestones (`GET /v1/projects/{pub}/{proj}/milestones`).
    milestones: Vec<HubMilestoneTag>,
    /// New ECO milestone name input (e.g. `"Rev A"`).
    new_milestone_name: String,
    /// New ECO milestone lifecycle stage (`None` defaults to `MilestoneStage::Proto`).
    new_milestone_stage: Option<MilestoneStage>,
    /// Cooperative live editing room state (`collab_ui` + `CollabRoomClient`).
    pub(super) coop: CoopRoomState,
    #[cfg(test)]
    signed_in_override: Option<bool>,
    #[cfg(test)]
    handle_override: Option<Option<String>>,
    #[cfg(test)]
    store_path_override: Option<PathBuf>,
    #[cfg(test)]
    last_coop_join_request: Option<CollabJoinRequest>,
}

impl ProjectSyncWindow {
    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    pub(crate) fn close(&mut self) {
        self.open = false;
    }

    pub(super) fn is_sovereign_locked(&self) -> bool {
        self.program_state.is_project_sovereign_locked()
    }

    pub(super) fn is_plan_sovereign_locked(&self) -> bool {
        self.program_state.plan_locked_sovereign
    }

    pub(super) fn has_project_ai_prefs(&self) -> bool {
        self.program_state.project_ai_prefs.is_some()
    }

    pub(super) fn clear_project_ai_prefs(&mut self) {
        self.program_state.project_ai_prefs = None;
    }

    pub(super) fn explicit_project_ai_mode(&self) -> Option<AiPrivacyMode> {
        self.program_state
            .project_ai_prefs
            .and_then(|prefs| prefs.project_ai_mode)
    }

    #[cfg(test)]
    pub(super) fn set_test_project_ai_prefs(&mut self, prefs: Option<ProjectAiPreferences>) {
        self.program_state.project_ai_prefs = prefs;
    }

    pub(super) fn effective_privacy_mode(&self) -> AiPrivacyMode {
        self.program_state.effective_ai_mode()
    }

    pub(super) fn is_signed_in(&self) -> bool {
        self.program_state.signed_in
    }

    pub(super) fn is_e2ee_active(&self) -> bool {
        self.e2ee_enabled
            || self.org_require_e2ee
            || self.record.as_ref().is_some_and(|r| r.e2ee_enabled)
    }

    pub(super) fn show_recovery_modal(&mut self, modal: RecoveryKeyModal) {
        self.recovery_modal = Some(modal);
    }

    #[cfg(test)]
    pub(super) fn is_browsing_hub(&self) -> bool {
        self.tab == SyncTab::BrowseHub
    }

    #[cfg(test)]
    pub(super) fn set_test_signed_in_handle(&mut self, handle: Option<String>) {
        self.signed_in_override = Some(handle.is_some());
        self.handle_override = Some(handle);
    }

    #[cfg(test)]
    pub(super) fn set_test_coop_session(
        &mut self,
        status: LiveSessionStatus,
        local_session_id: String,
        peers: Vec<CollabPresence>,
        invite_url: Option<String>,
    ) {
        self.coop.status = status;
        self.coop.local_session_id = local_session_id;
        self.coop.peers = peers;
        self.coop.invite_url = invite_url;
        self.coop.sync_canvas();
    }

    #[cfg(test)]
    fn is_test_offline_override(&self) -> bool {
        self.signed_in_override.is_some() || self.handle_override.is_some()
    }

    fn sync_store_path(&self) -> Result<PathBuf, SyncError> {
        #[cfg(test)]
        if let Some(override_path) = &self.store_path_override {
            return Ok(override_path.clone());
        }
        ProjectSyncStore::default_path()
    }

    fn persist_sync_record(&self, path: &Path, record: &LocalSyncRecord) {
        if let Ok(store_path) = self.sync_store_path() {
            persist_local_sync_record(Some(&store_path), path, record);
        }
    }

    fn visibility_choice(&mut self) -> &mut VisibilityChoice {
        self.visibility.get_or_insert(VisibilityChoice::Unset)
    }

    fn reset_for(&mut self, path: Option<PathBuf>) {
        let same_project = self.for_path == path;
        self.for_path = path.clone();
        self.record = None;
        self.pending_remix = None;
        self.revisions.clear();
        self.observed_remote_heads.clear();
        self.local_disk_hash_cache = None;
        self.pending_note_focus = None;
        self.share_url = None;
        self.separate_copy = None;
        self.error = None;
        self.status = None;
        self.job = None;
        let stem = path
            .as_deref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or("board");
        self.project_slug = suggest_project_slug(stem);
        self.visibility = Some(VisibilityChoice::Unset);
        self.licence = "MIT".into();
        self.download = false;
        self.e2ee_enabled = self.org_require_e2ee;
        self.milestones.clear();
        self.new_milestone_name = "Rev A".into();
        self.new_milestone_stage = Some(MilestoneStage::Proto);
        if !same_project {
            self.project_epoch = self.project_epoch.saturating_add(1);
            self.coop.reset();
            self.review_state.summary = None;
            self.review_state.notes.clear();
            self.review_state.reviews.clear();
            self.review_state.approved_count = 0;
            self.review_state.changes_requested_count = 0;
            self.review_job = None;
            self.review_auto_hydrated_key = None;
            self.program_state.project_ai_prefs = None;
        }

        if let Some(p) = &path
            && let Ok(store_path) = self.sync_store_path()
            && let Ok(store) = ProjectSyncStore::load_from(&store_path)
        {
            if let Some(rec) = store.get(p).cloned() {
                self.project_slug = rec.project.project.as_str().to_owned();
                self.visibility = Some(VisibilityChoice::from_sync(rec.visibility));
                self.licence = rec.licence.clone().unwrap_or_else(|| "MIT".into());
                self.download = rec.download;
                self.e2ee_enabled = rec.e2ee_enabled || self.org_require_e2ee;
                self.record = Some(rec);
            }
            self.pending_remix = store.pending_remix(p).cloned();
        }
    }
}

impl App {
    /// Connected signed-in handle (`@publisher` or label) when online and
    /// signed in, or `None` when offline or signed out.
    pub(super) fn signed_in_handle(&self) -> Option<String> {
        #[cfg(test)]
        if let Some(override_handle) = &self.project_sync.handle_override {
            return override_handle.clone();
        }
        if let Some(handle) = self
            .sources
            .online()
            .filter(|o| o.is_connected())
            .and_then(|o| o.signed_in_handle())
        {
            return Some(handle);
        }
        #[cfg(not(test))]
        if std::env::var("SPARKSMITH_ACCOUNT_TOKEN")
            .ok()
            .is_some_and(|t| !t.trim().is_empty())
        {
            return Some(
                std::env::var("SPARKSMITH_TEST_PUBLISHER")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| format!("@{s}"))
                    .unwrap_or_else(|| "Sparksmith account".to_owned()),
            );
        }
        None
    }

    /// Recompute the cached local disk file SHA-256 when the active file path,
    /// save generation, or disk identity changes (F8).
    fn refresh_local_disk_hash(&mut self) {
        let Some(path) = self.files.path().map(PathBuf::from) else {
            self.project_sync.local_disk_hash_cache = None;
            return;
        };
        let save_gen = self.files.save_generation();
        let disk_id = self.files.disk_identity();
        let cache_hit = self
            .project_sync
            .local_disk_hash_cache
            .as_ref()
            .is_some_and(|(p, g, d, _)| p == &path && *g == save_gen && *d == disk_id);
        if cache_hit {
            return;
        }
        let hash = hash_local_file(&path).ok();
        self.project_sync.local_disk_hash_cache = Some((path, save_gen, disk_id, hash));
    }

    /// Cached local disk SHA-256 for `path` (if matching the current open file).
    fn current_local_disk_sha256(&self, path: &Path) -> Option<SyncHash> {
        self.project_sync
            .local_disk_hash_cache
            .as_ref()
            .filter(|(p, _, _, _)| p.as_path() == path)
            .and_then(|(_, _, _, hash)| *hash)
    }

    /// Honest cloud-sync status for the active Hub-linked board (F8).
    ///
    /// Returns `None` when the current file has no Hub sync record.
    pub(super) fn active_board_sync_status(&self) -> Option<BoardSyncStatus> {
        let current_path = self.files.path()?;
        if self.project_sync.for_path.as_deref() != Some(current_path) {
            return None;
        }
        let rec = self.project_sync.record.as_ref()?;
        let Ok(board) = self.active_sync_board_slug() else {
            return Some(BoardSyncStatus::StatusUnknown);
        };
        let local_disk_sha256 = self.current_local_disk_sha256(current_path);
        let observed_remote = self.project_sync.observed_remote_heads.get(&board).copied();
        Some(rec.board_sync_status(
            &board,
            local_disk_sha256,
            self.files.dirty(),
            observed_remote,
        ))
    }

    /// Format the top-bar account / AI balance / honest board-sync chip label (F8).
    ///
    /// Never claims `"Synced"` from a clean local save alone; distinguishes
    /// `"Unsaved changes"`, `"Saved locally"`, `"Uploaded"`, `"Remote changed"`,
    /// and `"Status unknown"` both with and without a cached AI credit balance.
    pub(super) fn hub_status_chip_label(&self, handle: &str, balance: Option<&str>) -> String {
        let sync_suffix: Option<&'static str> =
            if self.project_sync.job.is_some() || self.project_sync.hub_job.is_some() {
                Some("Syncing…")
            } else {
                self.active_board_sync_status().map(BoardSyncStatus::label)
            };
        match (balance, sync_suffix) {
            (Some(bal), Some(badge)) => format!("{handle} · {bal} · {badge}"),
            (Some(bal), None) => format!("{handle} · {bal}"),
            (None, Some(badge)) => format!("{handle} · {badge}"),
            (None, None) => handle.to_owned(),
        }
    }

    /// Subtle application-bar account/sync chip: shows `@handle` and honest
    /// sync state only when connected and signed in; completely silent when
    /// offline or signed out.
    pub(super) fn hub_status_chip(&mut self, ui: &mut egui::Ui) {
        let signed_in = self.signed_in_handle();
        let is_signed_in = signed_in.is_some();
        let sync_status = if is_signed_in
            && self.project_sync.job.is_none()
            && self.project_sync.hub_job.is_none()
        {
            self.active_board_sync_status()
        } else {
            None
        };
        let (label, hover_text) = match signed_in {
            Some(handle) => (
                self.hub_status_chip_label(&handle, None),
                match sync_status {
                    Some(BoardSyncStatus::UnsavedChanges) => {
                        "Sparksmith Hub & Account — unsaved local edits (save before uploading)"
                    }
                    Some(BoardSyncStatus::SavedLocally) => {
                        "Sparksmith Hub & Account — saved locally, not yet uploaded to Hub"
                    }
                    Some(BoardSyncStatus::RemoteChanged) => {
                        "Sparksmith Hub & Account — Sparksmith Hub has a newer revision"
                    }
                    _ => "Sparksmith Hub & Account",
                },
            ),
            None => (
                "Sign in".to_owned(),
                "Sign in to Sparksmith Hub (optional — full offline CAD needs no account)",
            ),
        };
        let t = Tokens::get();
        let warn_style = (sync_status == Some(BoardSyncStatus::UnsavedChanges))
            .then(|| sparksmith_ui::chat_cards::ChipTone::Warning.style(&t));
        let text_color = warn_style.map_or(t.app_bar_text, |s| s.ink);
        let galley = ui.painter().layout_no_wrap(
            label.clone(),
            egui::FontId::proportional(t.font_small),
            text_color,
        );
        let size = vec2(galley.size().x + t.space_16, t.control_height);
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
        let (bg, border_color) = if let Some(style) = warn_style {
            let fill = if response.hovered() || response.has_focus() {
                style.fill.lerp_to_gamma(style.border, 0.12)
            } else {
                style.fill
            };
            (fill, style.border)
        } else {
            let fill = if response.hovered() || response.has_focus() {
                t.app_bar_hover
            } else {
                t.app_bar_tab_active
            };
            (fill, t.border)
        };
        ui.painter().rect(
            rect.shrink2(vec2(0.0, 2.0)),
            t.radius_sm,
            bg,
            egui::Stroke::new(1.0, border_color),
            egui::StrokeKind::Inside,
        );
        ui.painter()
            .galley(rect.center() - galley.size() / 2.0, galley, text_color);
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &label));
        if response.on_hover_text(hover_text).clicked() {
            if is_signed_in {
                let ctx = ui.ctx().clone();
                self.open_project_sync(&ctx);
            } else {
                self.open_sign_in_flow();
            }
        }
    }

    /// Open the Project Sync window for the active project and refresh its
    /// online revision history if it has already been synced once.
    pub(super) fn open_project_sync(&mut self, ctx: &egui::Context) {
        let current_path = self.files.path().map(PathBuf::from);
        if !self.project_sync.open || self.project_sync.for_path != current_path {
            self.project_sync.reset_for(current_path);
        }
        if let Some(pub_opt) = self.sources.online().and_then(|o| o.account_publisher()) {
            self.project_sync.account_publisher_known = true;
            self.project_sync.account_publisher = pub_opt;
        }
        self.project_sync.tab = SyncTab::CurrentProject;
        self.project_sync.open = true;
        if let Some(rec) = self.project_sync.record.clone() {
            self.start_sync_refresh(ctx, rec);
        } else {
            let registry_url = self.sources.registry_setting().url;
            if self.is_project_sync_signed_in(&registry_url) {
                self.start_onboarding_context_refresh(ctx);
            }
        }
    }

    /// Fetch account publisher state, available organizations, and per-org E2EE
    /// policies on a background thread so the Sync modal never blocks the UI.
    fn start_onboarding_context_refresh(&mut self, ctx: &egui::Context) {
        #[cfg(test)]
        if self.project_sync.is_test_offline_override() {
            return;
        }
        if self.project_sync.onboarding_job.is_some() {
            return;
        }
        let registry_url = self.sources.registry_setting().url;
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.project_sync.onboarding_job = Some(rx);
        std::thread::spawn(move || {
            let account_publisher = ProjectSyncClient::from_keychain(&registry_url)
                .ok()
                .and_then(|c| c.fetch_account().ok())
                .map(|acct| acct.publisher.map(|p| p.slug.as_str().to_owned()));
            let mut orgs = Vec::new();
            let mut org_policies = BTreeMap::new();
            if let Some(org_client) = HubOrgClient::from_keychain_optional(&registry_url) {
                orgs = org_client.list_orgs_or_empty();
                for org in &orgs {
                    if let Some(slug) = OrgSlug::parse(&org.slug)
                        && let Ok(policy) = org_client.get_org_policy(&slug)
                    {
                        org_policies.insert(org.slug.clone(), policy);
                    }
                }
            }
            let _ = tx.send(OnboardingContextDone {
                account_publisher,
                orgs,
                org_policies,
            });
            wake.request_repaint();
        });
    }

    /// Open the Sparksmith Hub browser tab (`My Projects` + `Community Boards`).
    pub(super) fn open_hub_browser(&mut self, ctx: &egui::Context) {
        let current_path = self.files.path().map(PathBuf::from);
        if !self.project_sync.open || self.project_sync.for_path != current_path {
            self.project_sync.reset_for(current_path);
        }
        self.project_sync.tab = SyncTab::BrowseHub;
        self.project_sync.open = true;
        #[cfg(test)]
        if self.project_sync.is_test_offline_override() {
            return;
        }
        self.start_hub_refresh(ctx);
    }

    /// Directly open the optional Sparksmith account sign-in flow (callable
    /// from the Welcome card or Project Sync without hunting through Settings).
    pub(super) fn open_sign_in_flow(&mut self) {
        let current_path = self.files.path().map(PathBuf::from);
        if !self.project_sync.open || self.project_sync.for_path != current_path {
            self.project_sync.reset_for(current_path);
        }
        self.project_sync.tab = SyncTab::CurrentProject;
        self.project_sync.open = true;
        #[cfg(test)]
        if self.project_sync.is_test_offline_override() {
            return;
        }
        if let Err(err) = self.sources.ensure_online_enabled() {
            self.project_sync.error = Some(err);
            return;
        }
        let should_start = self.sources.online().is_some_and(|o| {
            matches!(o.account(), AccountView::SignedOut | AccountView::Reading) && o.may_sign_in()
        });
        if should_start {
            self.sources.account_action(&AccountAction::SignIn);
        }
    }

    /// Dispatch any queued `sparksmith://` deep links from CLI arguments or OS events.
    pub(super) fn dispatch_deep_links(&mut self, ctx: &egui::Context) {
        if self.closing || self.files.busy() || self.files.prompting() {
            return;
        }
        let incoming = deep_link::take();
        for raw in incoming {
            match deep_link::parse(&raw) {
                Ok(link) => self.dispatch_deep_link(ctx, link),
                Err(why) => {
                    self.say(Level::Warning, format!("Ignored sparksmith:// link: {why}"));
                }
            }
        }
    }

    fn dispatch_deep_link(&mut self, ctx: &egui::Context, link: deep_link::DeepLink) {
        self.welcome = None;
        self.enter_project();
        match link {
            deep_link::DeepLink::OpenProject {
                project,
                revision,
                room,
                board,
                note,
                view,
                x_nm,
                y_nm,
                z_nm,
                node,
                refdes,
            } => {
                // Defer workspace switching, coordinate focus, note selection, and
                // the "Opened ..." announcement until FileUi confirms the requested
                // board and revision have actually loaded (F3).
                self.project_sync.pending_spatial_jump =
                    Some(deep_link::PendingProjectJump::for_project(
                        project.clone(),
                        board.clone(),
                        revision,
                        note,
                        view,
                        x_nm,
                        y_nm,
                        z_nm,
                        node,
                        refdes,
                    ));
                self.project_sync.pending_coop_room = room.map(|room_id| PendingCoopRoomJoin {
                    project: project.clone(),
                    room_id,
                    board: board.clone(),
                    awaiting_path: None,
                });
                self.project_sync.tab = SyncTab::BrowseHub;
                self.project_sync.open = true;
                self.start_deep_link_open_project(ctx, project, revision, board);
            }
            deep_link::DeepLink::RemixProject { project, revision } => {
                self.project_sync.tab = SyncTab::BrowseHub;
                self.project_sync.open = true;
                self.start_hub_remix(ctx, project, Some(revision));
            }
            deep_link::DeepLink::OpenPart {
                folder,
                name,
                version,
            } => {
                self.window()
                    .show_workspace(crate::shell::Workspace::Schematic);
                {
                    let palette = self.schematic.palette_mut();
                    palette.open_part_target(folder.clone(), name.clone(), version.clone());
                    palette.refresh_now(&self.engine);
                    if let Some((generation, text)) = palette.take_online_request() {
                        self.sources.online_search(generation, &text);
                    }
                }
                let ver_suffix = version
                    .as_deref()
                    .map(|v| format!(" v{v}"))
                    .unwrap_or_default();
                self.say(
                    Level::Info,
                    format!("Opened part palette for {folder}/{name}{ver_suffix}"),
                );
            }
            deep_link::DeepLink::OpenLibrary { query } => {
                self.window()
                    .show_workspace(crate::shell::Workspace::Schematic);
                let query_text = query.unwrap_or_default();
                {
                    let palette = self.schematic.palette_mut();
                    palette.open_for_query(query_text.clone());
                    palette.refresh_now(&self.engine);
                    if let Some((generation, text)) = palette.take_online_request() {
                        self.sources.online_search(generation, &text);
                    }
                }
                if query_text.is_empty() {
                    self.say(Level::Info, "Opened library palette");
                } else {
                    self.say(
                        Level::Info,
                        format!("Opened library palette for {query_text}"),
                    );
                }
            }
            deep_link::DeepLink::OpenGenerator {
                generator,
                preset,
                params,
            } => {
                self.window().show_workspace(crate::shell::Workspace::Part);
                self.part.open_generator_from_deep_link(
                    generator.as_deref(),
                    preset.as_deref(),
                    &params,
                );
                let target = match (generator.as_deref(), preset.as_deref()) {
                    (Some(g), Some(p)) => format!(" for {g} ({p})"),
                    (Some(g), None) => format!(" for {g}"),
                    (None, Some(p)) => format!(" for {p}"),
                    (None, None) => String::new(),
                };
                let suffix = if params.is_empty() {
                    String::new()
                } else {
                    format!(" ({} parameters applied)", params.len())
                };
                self.say(
                    Level::Info,
                    format!("Opened component generator gallery{target}{suffix}"),
                );
            }
            deep_link::DeepLink::OpenDatasheetWorkflow { query } => {
                self.assistant.open = true;
                self.assistant.folded = false;
                let mut inputs = serde_json::Map::new();
                if let Some(q) = &query {
                    let clipped: String = q.chars().take(64).collect();
                    inputs.insert("part".to_owned(), serde_json::Value::String(clipped));
                }
                if let Err(why) =
                    self.workflow_cards
                        .offer_with("part-design", inputs, "", Some(&self.engine))
                {
                    self.say(Level::Warning, why);
                } else if let Some(q) = &query {
                    self.say(
                        Level::Info,
                        format!("Opened Datasheet → Component workflow for {q}"),
                    );
                } else {
                    self.say(Level::Info, "Opened Datasheet → Component workflow");
                }
            }
            deep_link::DeepLink::AuthCallback { .. } => {
                // Never log or expose auth callback parameters; refresh account state.
                self.sources.refresh_online_account();
                self.project_sync.tab = SyncTab::CurrentProject;
                self.project_sync.open = true;
                self.project_sync.status =
                    Some("Sign-in callback received. Refreshing account status…".into());
                self.say(Level::Info, "Sparksmith account callback received");
            }
        }
    }

    /// Poll background project sync & Hub jobs and draw the Project Sync / Hub window.
    pub(super) fn project_sync_window(&mut self, ctx: &egui::Context) {
        self.poll_project_sync(ctx);
        self.e2ee_recovery_key_modal(ctx);
        if !self.project_sync.open {
            return;
        }
        let current_path = self.files.path().map(PathBuf::from);
        if self.project_sync.for_path != current_path && self.project_sync.job.is_none() {
            self.project_sync.reset_for(current_path.clone());
        }

        let registry_url = self.sources.registry_setting().url;
        let signed_in = self.is_project_sync_signed_in(&registry_url);
        let account_view = self.sources.online().map(|o| o.account());
        let account_note = self
            .sources
            .online()
            .and_then(|o| o.account_note().cloned());
        let dirty = self.files.dirty();
        let busy = self.project_sync.job.is_some();
        let hub_busy = self.project_sync.hub_job.is_some();

        let mut want_upload = false;
        let mut want_refresh = false;
        let mut want_save = false;
        let mut want_settings = false;
        let mut want_sign_in = false;
        let mut want_account_action: Option<AccountAction> = None;
        let mut want_open_copy: Option<PathBuf> = None;
        let mut want_restore: Option<(SyncHash, Option<HubE2eeEnvelope>)> = None;
        let mut want_compare_rev: Option<(SyncHash, Option<HubE2eeEnvelope>)> = None;
        let mut want_create_milestone = false;
        let mut want_init_e2ee_key = false;
        let mut want_visibility: Option<SyncVisibility> = None;
        let mut want_hub_refresh = false;
        let mut want_open_my_project: Option<(SyncProjectRef, SyncHash)> = None;
        let mut want_remix: Option<(SyncProjectRef, Option<SyncHash>)> = None;
        let mut want_open_browser: Option<String> = None;
        let mut switch_to_hub = false;
        let mut switch_to_review = false;
        let mut switch_to_programs = false;
        let mut review_actions: Vec<ReviewAction> = Vec::new();
        let mut program_actions: Vec<ProgramHubAction> = Vec::new();
        let mut coop_action = CoopSectionAction::None;

        self.project_sync.review_state.signed_in = signed_in;
        self.project_sync.review_state.busy = self.project_sync.review_job.is_some();
        self.project_sync.program_state.signed_in = signed_in;
        self.project_sync.program_state.busy = self.project_sync.program_job.is_some();
        self.project_sync.program_state.active_project_label =
            self.project_sync.record.as_ref().map(|r| {
                format!(
                    "{}/{}",
                    r.project.publisher.as_str(),
                    r.project.project.as_str()
                )
            });
        if !signed_in {
            review_pins_ui::clear_canvas_pins();
            if matches!(self.project_sync.tab, SyncTab::Review | SyncTab::Programs) {
                self.project_sync.tab = SyncTab::CurrentProject;
            }
        }

        let window_title = match self.project_sync.tab {
            SyncTab::CurrentProject => "Sync project",
            SyncTab::BrowseHub => "Sparksmith Hub",
            SyncTab::Review => "Board Review",
            SyncTab::Programs => "Organizations & AI Privacy",
        };

        let closed = ui_kit::Window::new(
            egui::Id::unique("app-project-sync"),
            "export",
            window_title,
        )
        .show_body(ctx, |ui| {
            ui.horizontal(|ui| {
                let current_btn = if self.project_sync.tab == SyncTab::CurrentProject {
                    Button::Primary
                } else {
                    Button::Normal
                };
                if ui_kit::button(ui, "This project", current_btn).clicked() {
                    self.project_sync.tab = SyncTab::CurrentProject;
                }
                let hub_btn = if self.project_sync.tab == SyncTab::BrowseHub {
                    Button::Primary
                } else {
                    Button::Normal
                };
                if ui_kit::button(ui, "Browse Hub", hub_btn).clicked() {
                    self.project_sync.tab = SyncTab::BrowseHub;
                    switch_to_hub = true;
                }
                if signed_in {
                    if self.project_sync.record.is_some() {
                        let rev_btn = if self.project_sync.tab == SyncTab::Review {
                            Button::Primary
                        } else {
                            Button::Normal
                        };
                        if ui_kit::button(ui, "Review", rev_btn).clicked() {
                            self.project_sync.tab = SyncTab::Review;
                            switch_to_review = true;
                        }
                    }
                    let prog_btn = if self.project_sync.tab == SyncTab::Programs {
                        Button::Primary
                    } else {
                        Button::Normal
                    };
                    if ui_kit::button(ui, "Organizations", prog_btn).clicked() {
                        self.project_sync.tab = SyncTab::Programs;
                        switch_to_programs = true;
                    }
                }
            });

            if let Some((label, _)) = &self.project_sync.job {
                ui.horizontal(|ui| {
                    ui.spinner();
                    kit::note(ui, label);
                });
            }
            if let Some((label, _)) = &self.project_sync.hub_job {
                ui.horizontal(|ui| {
                    ui.spinner();
                    kit::note(ui, label);
                });
            }
            if let Some(err) = &self.project_sync.error {
                kit::refusal_wrapped(ui, err);
            }
            if let Some(ok) = &self.project_sync.status {
                kit::note(ui, ok);
            }

            if self.project_sync.tab == SyncTab::Review {
                review_actions = review_pins_ui::review_workspace_panel_ui(
                    ui,
                    &mut self.project_sync.review_state,
                );
                return;
            } else if self.project_sync.tab == SyncTab::Programs {
                program_actions = program_hub_ui::program_hub_panel_ui(
                    ui,
                    &mut self.project_sync.program_state,
                );
                return;
            } else if self.project_sync.tab == SyncTab::BrowseHub {
                if let Some(err) = &self.project_sync.hub_error {
                    kit::refusal_wrapped(ui, err);
                }

                if signed_in {
                    let count = self.project_sync.my_projects.len();
                    kit::section(ui, "hub-my-projects", "My Projects", true, Some(count), |ui| {
                        if self.project_sync.my_projects.is_empty() {
                            kit::note(ui, "No synced projects in your account yet.");
                        } else {
                            for row in &self.project_sync.my_projects {
                                let slug = format!(
                                    "{}/{}",
                                    row.project.publisher.as_str(),
                                    row.project.project.as_str()
                                );
                                let short = &row.latest.revision.sha256.to_string()[..8];
                                let vis = visibility_label(row.visibility);
                                let summary = format!(
                                    "{slug} · {vis} · {} rev · {short}",
                                    row.revisions
                                );
                                ui.push_id(&slug, |ui| {
                                    if kit::summary_row(
                                        ui,
                                        &summary,
                                        (!hub_busy).then_some("Open"),
                                    ) {
                                        want_open_my_project = Some((
                                            row.project.clone(),
                                            row.latest.revision.sha256,
                                        ));
                                    }
                                });
                            }
                        }
                    });
                }

                let comm_count = self.project_sync.community_projects.len();
                kit::section(
                    ui,
                    "hub-community-boards",
                    "Community Boards",
                    true,
                    Some(comm_count),
                    |ui| {
                        let sort_options = [
                            (SyncProjectSort::Updated, "Recently updated".to_owned()),
                            (SyncProjectSort::Remixes, "Most remixed".to_owned()),
                        ];
                        if kit::choice_row(ui, "Sort by", &mut self.project_sync.hub_sort, &sort_options) {
                            want_hub_refresh = true;
                        }
                        kit::actions(ui, |ui| {
                            let refresh_label = if hub_busy {
                                "Refreshing…"
                            } else {
                                "Refresh Hub"
                            };
                            if ui_kit::button(ui, refresh_label, Button::Enabled(!hub_busy)).clicked()
                            {
                                want_hub_refresh = true;
                            }
                        });
                        if self.project_sync.community_projects.is_empty() {
                            if hub_busy {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    kit::note(ui, "Fetching community boards from Sparksmith Hub…");
                                });
                            } else if self.project_sync.hub_error.is_some() {
                                kit::note(
                                    ui,
                                    "Could not load community boards. Check the error above and click Refresh Hub to retry.",
                                );
                            } else if self.project_sync.hub_checked {
                                let msg = self.project_sync.hub_status.as_deref().unwrap_or(
                                    "Connected to Sparksmith Hub — no public community boards are published yet.",
                                );
                                kit::note(ui, msg);
                            } else {
                                kit::note(
                                    ui,
                                    "No community boards loaded yet. Click Refresh Hub to fetch public boards (no account required).",
                                );
                            }
                        } else {
                            for row in &self.project_sync.community_projects {
                                let slug = format!(
                                    "{}/{}",
                                    row.project.publisher.as_str(),
                                    row.project.project.as_str()
                                );
                                ui.push_id(&slug, |ui| {
                                    ui.horizontal(|ui| {
                                        if let Some(tex) = self.project_sync.preview_textures.get(&slug) {
                                            ui.add(
                                                egui::Image::new((tex.id(), vec2(72.0, 48.0)))
                                                    .alt_text(format!(
                                                        "{} board preview",
                                                        row.title.as_str()
                                                    )),
                                            );
                                        }
                                        ui.vertical(|ui| {
                                            ui.label(row.title.as_str());
                                            let mut meta = slug.clone();
                                            if let Some(lic) = &row.licence {
                                                meta.push_str(" · ");
                                                meta.push_str(lic.as_str());
                                            }
                                            if row.remix_count > 0 {
                                                let word = if row.remix_count == 1 {
                                                    "remix"
                                                } else {
                                                    "remixes"
                                                };
                                                meta.push_str(&format!(
                                                    " · {} {word}",
                                                    row.remix_count
                                                ));
                                            }
                                            if let Some(orig) = &row.remix_of {
                                                meta.push_str(&format!(
                                                    " · remix of {}/{}",
                                                    orig.project.publisher.as_str(),
                                                    orig.project.project.as_str()
                                                ));
                                            }
                                            kit::note(ui, &meta);
                                            kit::actions(ui, |ui| {
                                                if row.download {
                                                    if ui_kit::button(
                                                        ui,
                                                        "1-Click Remix",
                                                        Button::Enabled(!hub_busy),
                                                    )
                                                    .clicked()
                                                    {
                                                        want_remix = Some((
                                                            row.project.clone(),
                                                            Some(row.revision.sha256),
                                                        ));
                                                    }
                                                } else if ui_kit::button(
                                                    ui,
                                                    "View on Hub",
                                                    Button::Normal,
                                                )
                                                .clicked()
                                                {
                                                    want_open_browser = Some(format!(
                                                        "{}/b/{}/{}",
                                                        registry_url.trim_end_matches('/'),
                                                        row.project.publisher.as_str(),
                                                        row.project.project.as_str()
                                                    ));
                                                }
                                            });
                                        });
                                    });
                                });
                            }
                        }
                    },
                );
                return;
            }

            if !signed_in {
                kit::section(ui, "sync-account", "Account", true, None, |ui| {
                    if let Some((note, is_problem)) = &account_note {
                        if *is_problem {
                            kit::refusal_wrapped(ui, note);
                        } else {
                            kit::note(ui, note);
                        }
                    }
                    match &account_view {
                        Some(AccountView::Requesting) => {
                            kit::note(ui, "Asking Sparksmith Hub for a sign-in code…");
                            kit::actions(ui, |ui| {
                                if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
                                    want_account_action = Some(AccountAction::Cancel);
                                }
                            });
                        }
                        Some(AccountView::Code(code)) => {
                            kit::value_row(ui, "Sign-in code", &code.user_code);
                            kit::note(
                                ui,
                                &format!(
                                    "Confirm this code at {} to sign in. Waiting for the browser…",
                                    code.pages.manual()
                                ),
                            );
                            kit::actions(ui, |ui| {
                                if ui_kit::button(
                                    ui,
                                    code.pages.button_label(),
                                    Button::Primary,
                                )
                                .clicked()
                                {
                                    want_account_action = Some(AccountAction::OpenBrowser(
                                        code.pages.browser().to_string(),
                                    ));
                                }
                                if ui_kit::button(ui, "Copy code", Button::Normal).clicked() {
                                    want_account_action =
                                        Some(AccountAction::Copy(code.user_code.clone()));
                                }
                                if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
                                    want_account_action = Some(AccountAction::Cancel);
                                }
                            });
                        }
                        _ => {
                            kit::note(
                                ui,
                                "Sign in to your Sparksmith account to sync projects and view revision history, or open Browse Hub to remix community boards without an account.",
                            );
                            kit::actions(ui, |ui| {
                                if ui_kit::button(ui, "Sign in…", Button::Primary).clicked() {
                                    want_sign_in = true;
                                }
                                if ui_kit::button(ui, "Open Settings…", Button::Normal).clicked() {
                                    want_settings = true;
                                }
                            });
                        }
                    }
                });
                let e2ee_active = self.project_sync.is_e2ee_active();
                coop_action = show_coop_room_section(
                    ui,
                    &mut self.project_sync.coop,
                    false,
                    false,
                    e2ee_active,
                );
                return;
            }

            let Some(path) = &current_path else {
                kit::section(ui, "sync-unsaved", "Project file", true, None, |ui| {
                    kit::note(
                        ui,
                        "Save this project as a .sparksmith file on disk before syncing it to your account.",
                    );
                    kit::actions(ui, |ui| {
                        if ui_kit::button(ui, "Save project…", Button::Primary).clicked() {
                            want_save = true;
                        }
                    });
                });
                let e2ee_active = self.project_sync.is_e2ee_active();
                coop_action = show_coop_room_section(
                    ui,
                    &mut self.project_sync.coop,
                    signed_in,
                    false,
                    e2ee_active,
                );
                return;
            };

            if dirty {
                kit::note(
                    ui,
                    "This project has unsaved changes. Save first so the synced revision matches the file on disk.",
                );
            }

            if let Some((label, copy_path)) = self.project_sync.separate_copy.clone() {
                kit::section(ui, "sync-copy", "Separate copy saved", true, None, |ui| {
                    kit::value_row(ui, "File", &copy_path.display().to_string());
                    kit::note(ui, &label);
                    kit::actions(ui, |ui| {
                        if ui_kit::button(ui, "Open copy", Button::Primary).clicked() {
                            want_open_copy = Some(copy_path);
                        }
                    });
                });
            }

            let record = self.project_sync.record.clone();
            match record {
                None => {
                    if !self.project_sync.account_publisher_known
                        && let Some(pub_opt) =
                            self.sources.online().and_then(|o| o.account_publisher())
                    {
                        self.project_sync.account_publisher_known = true;
                        self.project_sync.account_publisher = pub_opt;
                    }
                    kit::section(ui, "sync-first", "First sync", true, None, |ui| {
                        kit::note(
                            ui,
                            "Choose a workspace, project name, and visibility before your first sync. Public and link-shared projects require a licence.",
                        );
                        if let Some(remix) = &self.project_sync.pending_remix {
                            let short = &remix.revision.to_string()[..8];
                            kit::value_row(
                                ui,
                                "Remix of",
                                &format!(
                                    "{}/{} ({short})",
                                    remix.project.publisher.as_str(),
                                    remix.project.project.as_str()
                                ),
                            );
                        }

                        // Workspace scope selector: Personal vs Organization (`<org-slug>/<project>`).
                        let mut scope_options: Vec<(Option<String>, String)> =
                            vec![(None, "Personal".to_owned())];
                        for org in &self.project_sync.program_state.orgs {
                            scope_options.push((
                                Some(org.slug.clone()),
                                format!("Org: {} ({})", org.name, org.slug),
                            ));
                        }
                        if let Some(sel) = &self.project_sync.selected_workspace_org
                            && !scope_options
                                .iter()
                                .any(|(k, _)| k.as_deref() == Some(sel.as_str()))
                        {
                            scope_options.push((Some(sel.clone()), format!("Org: {sel}")));
                        }
                        let scope_changed = kit::choice_row(
                            ui,
                            "Workspace scope",
                            &mut self.project_sync.selected_workspace_org,
                            &scope_options,
                        );

                        let selected_org = self.project_sync.selected_workspace_org.clone();
                        let slug_preview = {
                            let trimmed = self.project_sync.project_slug.trim();
                            if trimmed.is_empty() { "project" } else { trimmed }
                        };

                        let mut workspace_ready = true;
                        if let Some(org_slug) = selected_org.as_deref() {
                            let cached_pol = self.project_sync.org_policies.get(org_slug);
                            let summary_req_e2ee = self
                                .project_sync
                                .program_state
                                .orgs
                                .iter()
                                .find(|o| o.slug == org_slug)
                                .is_some_and(|o| o.require_e2ee);
                            let req_e2ee =
                                cached_pol.map(|p| p.require_e2ee).unwrap_or(summary_req_e2ee);
                            self.project_sync.org_require_e2ee = req_e2ee;
                            self.project_sync.org_escrow_pubkey_b64 =
                                cached_pol.and_then(|p| p.escrow_pubkey_b64.clone());
                            if req_e2ee {
                                self.project_sync.e2ee_enabled = true;
                            }
                            kit::value_row(
                                ui,
                                "Target",
                                &format!("{org_slug}/{slug_preview}"),
                            );
                            if OrgSlug::parse(org_slug).is_none()
                                || SyncPublisherSlug::parse(org_slug).is_none()
                            {
                                workspace_ready = false;
                                kit::refusal_wrapped(
                                    ui,
                                    "Invalid organization slug for Hub project namespace.",
                                );
                            }
                        } else {
                            if scope_changed {
                                self.project_sync.org_require_e2ee = false;
                                self.project_sync.org_escrow_pubkey_b64 = None;
                            }
                            if self.project_sync.account_publisher_known
                                && self.project_sync.account_publisher.is_none()
                            {
                                let handle_trimmed =
                                    self.project_sync.claim_handle_input.trim().to_owned();
                                let handle_parsed = SyncPublisherSlug::parse(&handle_trimmed);
                                let handle_invalid =
                                    !handle_trimmed.is_empty() && handle_parsed.is_none();
                                kit::checked_text_row(
                                    ui,
                                    "Your Sparksmith handle",
                                    &mut self.project_sync.claim_handle_input,
                                    "e.g. my-workshop",
                                    handle_invalid,
                                );
                                if handle_invalid {
                                    kit::refusal_wrapped(
                                        ui,
                                        "Use 2–39 lowercase letters, digits, and single hyphens (e.g. my-workshop).",
                                    );
                                } else {
                                    kit::note(
                                        ui,
                                        "Your permanent @handle for personal projects. No signing key needed.",
                                    );
                                }
                                if let Some(valid) = &handle_parsed {
                                    kit::value_row(
                                        ui,
                                        "Target",
                                        &format!("{}/{slug_preview}", valid.as_str()),
                                    );
                                } else {
                                    workspace_ready = false;
                                }
                            } else if let Some(pub_slug) =
                                self.project_sync.account_publisher.as_deref()
                            {
                                kit::value_row(
                                    ui,
                                    "Target",
                                    &format!("{pub_slug}/{slug_preview}"),
                                );
                            }
                        }

                        kit::text_row(ui, "Project name", &mut self.project_sync.project_slug);
                        let vis_options = [
                            (VisibilityChoice::Unset, "Choose visibility…".to_owned()),
                            (
                                VisibilityChoice::Private,
                                if selected_org.is_some() {
                                    "Private (organization members)".to_owned()
                                } else {
                                    "Private (only your account)".to_owned()
                                },
                            ),
                            (
                                VisibilityChoice::Link,
                                "Unlisted link (anyone with the link)".to_owned(),
                            ),
                            (
                                VisibilityChoice::Public,
                                "Public (publishes a share page)".to_owned(),
                            ),
                        ];
                        let choice = self.project_sync.visibility_choice();
                        kit::choice_row(ui, "Visibility", choice, &vis_options);
                        let current_vis = *choice;
                        if current_vis == VisibilityChoice::Private {
                            if self.project_sync.org_require_e2ee {
                                self.project_sync.e2ee_enabled = true;
                                kit::value_row(
                                    ui,
                                    "End-to-End Encrypted",
                                    "Locked ON (required by organization policy)",
                                );
                            } else {
                                kit::check(
                                    ui,
                                    "End-to-End Encrypted (Zero-Knowledge)",
                                    &mut self.project_sync.e2ee_enabled,
                                );
                            }
                            if self.project_sync.e2ee_enabled {
                                kit::note(
                                    ui,
                                    "Encrypts .sparksmith & preview blobs locally with AES-256-GCM before upload. Keys stay in your OS keychain.",
                                );
                                if !sparksmith_assist::e2ee::keychain_has_keypair(&registry_url)
                                    && ui_kit::button(
                                        ui,
                                        "Initialize E2EE Recovery Key…",
                                        Button::Normal,
                                    )
                                    .clicked()
                                {
                                    want_init_e2ee_key = true;
                                }
                            }
                        } else if matches!(
                            current_vis,
                            VisibilityChoice::Public | VisibilityChoice::Link
                        ) {
                            if self.project_sync.org_require_e2ee {
                                workspace_ready = false;
                                kit::refusal_wrapped(
                                    ui,
                                    "Organization policy requires End-to-End Encryption. Select Private visibility.",
                                );
                            } else {
                                self.project_sync.e2ee_enabled = false;
                                kit::text_row(ui, "Licence (SPDX)", &mut self.project_sync.licence);
                                kit::note(
                                    ui,
                                    "Examples: MIT, CERN-OHL-S-2.0, CC-BY-4.0, or LicenseRef-All-Rights-Reserved. Publishing makes the board, 3D preview, and BOM viewable online.",
                                );
                                kit::check(
                                    ui,
                                    "Offer .sparksmith file for download on the share page",
                                    &mut self.project_sync.download,
                                );
                            }
                        }
                        let can_sync = !busy
                            && !dirty
                            && workspace_ready
                            && current_vis.to_sync().is_some()
                            && !self.project_sync.project_slug.trim().is_empty()
                            && (current_vis == VisibilityChoice::Private
                                || !self.project_sync.licence.trim().is_empty());
                        kit::actions(ui, |ui| {
                            if dirty && ui_kit::button(ui, "Save first", Button::Normal).clicked() {
                                want_save = true;
                            }
                            if ui_kit::button(
                                ui,
                                "Sync project",
                                Button::Enabled(can_sync),
                            )
                            .clicked()
                            {
                                want_upload = true;
                            }
                        });
                    });
                }
                Some(rec) => {
                    let active_board_res = self.active_sync_board_slug();
                    let board_head = active_board_res
                        .as_ref()
                        .ok()
                        .and_then(|slug| rec.parent_for_board(slug));
                    let board_label = match &active_board_res {
                        Ok(slug) => slug.as_str().to_owned(),
                        Err(_) => format!(
                            "{} (invalid Hub board slug)",
                            self.project_workspace.active_board_id()
                        ),
                    };
                    let board_valid = active_board_res.is_ok();
                    let slug = format!(
                        "{}/{}",
                        rec.project.publisher.as_str(),
                        rec.project.project.as_str()
                    );
                    let short_sha = board_head
                        .map(|h| h.to_string()[..12].to_owned())
                        .unwrap_or_else(|| "Not synced yet".to_owned());
                    let honest_sync_status = self
                        .active_board_sync_status()
                        .unwrap_or(BoardSyncStatus::StatusUnknown);
                    kit::section(ui, "sync-status", "Synced project", true, None, |ui| {
                        kit::value_row(ui, "Project", &slug);
                        kit::value_row(ui, "Board", &board_label);
                        kit::value_row(ui, "Sync status", honest_sync_status.label());
                        if honest_sync_status == BoardSyncStatus::UnsavedChanges {
                            kit::status(
                                ui,
                                "Unsaved local edits are in memory — save locally before uploading to Sparksmith Hub.",
                                kit::Tone::Warning,
                            );
                        }
                        if let Err(err) = &active_board_res {
                            kit::refusal(ui, err);
                        }
                        kit::value_row(ui, "Last synced", &short_sha);
                        kit::value_row(ui, "Local file", &path.display().to_string());
                        if let Some(url) = &self.project_sync.share_url {
                            kit::value_row(ui, "Share page", url);
                        }
                        let vis_options = [
                            (VisibilityChoice::Private, "Private".to_owned()),
                            (VisibilityChoice::Link, "Unlisted link".to_owned()),
                            (VisibilityChoice::Public, "Public".to_owned()),
                        ];
                        let choice = self.project_sync.visibility_choice();
                        if kit::choice_row(ui, "Visibility", choice, &vis_options)
                            && let Some(new_vis) = choice.to_sync()
                            && new_vis != rec.visibility
                        {
                            want_visibility = Some(new_vis);
                        }
                        if rec.visibility == SyncVisibility::Private {
                            if self.project_sync.org_require_e2ee {
                                self.project_sync.e2ee_enabled = true;
                                kit::value_row(
                                    ui,
                                    "End-to-End Encrypted",
                                    "Locked ON (required by organization policy)",
                                );
                            } else {
                                kit::check(
                                    ui,
                                    "End-to-End Encrypted (Zero-Knowledge)",
                                    &mut self.project_sync.e2ee_enabled,
                                );
                            }
                            if self.project_sync.e2ee_enabled
                                && !sparksmith_assist::e2ee::keychain_has_keypair(&registry_url)
                                && ui_kit::button(
                                    ui,
                                    "Initialize E2EE Recovery Key…",
                                    Button::Normal,
                                )
                                .clicked()
                            {
                                want_init_e2ee_key = true;
                            }
                        }
                        kit::actions(ui, |ui| {
                            if dirty && ui_kit::button(ui, "Save first", Button::Normal).clicked() {
                                want_save = true;
                            }
                            if ui_kit::button(
                                ui,
                                "Sync now",
                                Button::Enabled(!busy && !dirty && board_valid),
                            )
                            .clicked()
                            {
                                want_upload = true;
                            }
                            if ui_kit::button(
                                ui,
                                "Refresh history",
                                Button::Enabled(!busy && board_valid),
                            )
                            .clicked()
                            {
                                want_refresh = true;
                            }
                        });
                    });

                    let count = self.project_sync.revisions.len();
                    kit::section(
                        ui,
                        "sync-history",
                        "Revision history",
                        true,
                        Some(count),
                        |ui| {
                            if self.project_sync.revisions.is_empty() {
                                kit::note(ui, "No revisions loaded yet.");
                            } else {
                                for rev in &self.project_sync.revisions {
                                    let sha = rev.revision.sha256;
                                    let short = &sha.to_string()[..8];
                                    let current_mark = if board_head == Some(sha) {
                                        " · current"
                                    } else {
                                        ""
                                    };
                                    let e2ee_mark = if rev.revision.is_e2ee() {
                                        " · E2EE"
                                    } else {
                                        ""
                                    };
                                    let summary = format!(
                                        "{short} · {} · {}{e2ee_mark}{current_mark}",
                                        format_bytes(rev.revision.bytes),
                                        rev.machine.as_str()
                                    );
                                    let env = rev.revision.project_e2ee().cloned();
                                    ui.push_id(sha.to_string(), |ui| {
                                        if kit::summary_row(
                                            ui,
                                            &summary,
                                            (!busy).then_some("Restore copy"),
                                        ) {
                                            want_restore = Some((sha, env.clone()));
                                        }
                                        if !busy
                                            && ui_kit::button(ui, "Compare", Button::Small)
                                                .clicked()
                                        {
                                            want_compare_rev = Some((sha, env));
                                        }
                                    });
                                }
                            }
                        },
                    );

                    let ms_count = self.project_sync.milestones.len();
                    kit::section(
                        ui,
                        "sync-milestones",
                        "ECO Milestones (Rev A / B / C)",
                        false,
                        Some(ms_count),
                        |ui| {
                            if self.project_sync.milestones.is_empty() {
                                kit::note(ui, "No release milestones tagged yet.");
                            } else {
                                for tag in &self.project_sync.milestones {
                                    let short = &tag.revision.to_string()[..8];
                                    kit::value_row(
                                        ui,
                                        &tag.name,
                                        &format!("{} · rev {short}", tag.stage.as_str()),
                                    );
                                }
                            }
                            kit::text_row(
                                ui,
                                "Milestone",
                                &mut self.project_sync.new_milestone_name,
                            );
                            let stage_ref = self
                                .project_sync
                                .new_milestone_stage
                                .get_or_insert(MilestoneStage::Proto);
                            let stage_options = [
                                (MilestoneStage::Proto, "Proto".to_owned()),
                                (MilestoneStage::Evt, "EVT".to_owned()),
                                (MilestoneStage::Dvt, "DVT".to_owned()),
                                (MilestoneStage::Pvt, "PVT".to_owned()),
                                (MilestoneStage::Production, "Production".to_owned()),
                            ];
                            kit::choice_row(ui, "Stage", stage_ref, &stage_options);
                            let can_tag =
                                !busy && !self.project_sync.new_milestone_name.trim().is_empty();
                            kit::actions(ui, |ui| {
                                if ui_kit::button(
                                    ui,
                                    "Tag milestone",
                                    Button::Enabled(can_tag),
                                )
                                .clicked()
                                {
                                    want_create_milestone = true;
                                }
                            });
                        },
                    );
                }
            }
            let e2ee_active = self.project_sync.is_e2ee_active();
            coop_action = show_coop_room_section(
                ui,
                &mut self.project_sync.coop,
                signed_in,
                self.project_sync.record.is_some(),
                e2ee_active,
            );
        });

        self.enforce_e2ee_coop_disconnect();

        if closed {
            self.project_sync.close();
        }
        match coop_action {
            CoopSectionAction::None => {}
            CoopSectionAction::JoinRoom => {
                self.start_coop_room(ctx);
                return;
            }
            CoopSectionAction::CopyInviteLink => {
                self.copy_coop_invite_link(ctx);
                return;
            }
            CoopSectionAction::LeaveRoom => {
                self.leave_coop_room();
                return;
            }
            CoopSectionAction::UndoLocal => {
                if let Err(err) = self.coop_undo_local() {
                    self.say(Level::Warning, format!("Co-op undo refused: {err}"));
                }
                return;
            }
            CoopSectionAction::RedoLocal => {
                if let Err(err) = self.coop_redo_local() {
                    self.say(Level::Warning, format!("Co-op redo refused: {err}"));
                }
                return;
            }
            CoopSectionAction::ResyncFromHub => {
                self.resync_coop_from_hub(ctx);
                return;
            }
            CoopSectionAction::DismissNotice => {
                self.project_sync.coop.reset();
                return;
            }
        }
        if want_sign_in {
            self.open_sign_in_flow();
            return;
        }
        if let Some(action) = want_account_action {
            match action {
                AccountAction::Copy(code) => ctx.copy_text(code),
                AccountAction::OpenBrowser(url) => {
                    if !open_in_browser(&url) {
                        self.project_sync.status =
                            Some(format!("Open {url} in your browser to sign in."));
                    }
                }
                other => self.sources.account_action(&other),
            }
            return;
        }
        if want_settings {
            self.project_sync.close();
            if !self.settings_window.is_open() {
                self.settings_window.toggle();
            }
            return;
        }
        if want_save {
            self.files.request(crate::file_ui::Action::Save);
            return;
        }
        if let Some(copy_path) = want_open_copy {
            self.project_sync.close();
            self.files
                .request(crate::file_ui::Action::OpenPath(copy_path));
            return;
        }
        if let Some(url) = want_open_browser {
            if !open_in_browser(&url) {
                self.project_sync.status = Some(format!("Open {url} in your browser."));
            }
            return;
        }
        if let Some((project, sha256)) = want_open_my_project {
            self.start_open_account_project(ctx, project, sha256);
            return;
        }
        if let Some((project, sha256)) = want_remix {
            self.start_hub_remix(ctx, project, sha256);
            return;
        }
        if want_hub_refresh || (switch_to_hub && !self.project_sync.hub_loaded && !hub_busy) {
            #[cfg(test)]
            if self.project_sync.is_test_offline_override() {
                return;
            }
            self.start_hub_refresh(ctx);
            return;
        }
        if want_init_e2ee_key {
            let _ = self.initialize_local_e2ee_key(&registry_url);
            return;
        }
        if let Some((sha, env)) = want_compare_rev
            && let Some(rec) = self.project_sync.record.clone()
        {
            match self.active_sync_board_slug() {
                Ok(board) => self.compare_with_hub_revision(ctx, rec.project, board, sha, env),
                Err(msg) => self.project_sync.error = Some(msg),
            }
            return;
        }
        if want_create_milestone && let Some(rec) = self.project_sync.record.clone() {
            self.start_create_milestone(ctx, rec);
            return;
        }
        if want_upload && let Some(path) = current_path.clone() {
            self.start_sync_upload(ctx, path);
        } else if want_refresh && let Some(rec) = self.project_sync.record.clone() {
            self.start_sync_refresh(ctx, rec);
        } else if let Some((sha, env)) = want_restore
            && let (Some(rec), Some(path)) = (self.project_sync.record.clone(), current_path)
        {
            self.start_sync_restore(ctx, rec.project, sha, env, path);
        } else if let Some(new_vis) = want_visibility
            && let Some(rec) = self.project_sync.record.clone()
        {
            self.start_sync_visibility(ctx, rec, new_vis);
        }

        if switch_to_review
            && self.project_sync.review_state.summary.is_none()
            && self.project_sync.review_job.is_none()
        {
            review_actions.push(ReviewAction::RefreshWorkspace);
        }
        if switch_to_programs
            && self.project_sync.program_state.orgs.is_empty()
            && self.project_sync.program_job.is_none()
        {
            program_actions.push(ProgramHubAction::RefreshOrgs);
        }
        for action in review_actions {
            self.dispatch_review_action(ctx, action);
        }
        for action in program_actions {
            self.dispatch_program_action(ctx, action);
        }
    }

    fn dispatch_review_action(&mut self, ctx: &egui::Context, action: ReviewAction) {
        #[cfg(test)]
        if self.project_sync.is_test_offline_override() {
            return;
        }
        if let ReviewAction::SelectNote(sel) = action {
            self.project_sync.review_state.selected_note_id = sel;
            self.project_sync.review_state.publish_to_canvas();
            return;
        }
        let opening_epoch = self.project_sync.project_epoch;
        // Typed CreateNote carries its own captured `(project, board, revision_sha)` so
        // switching boards mid-submission still targets the exact original capture!
        let (target_project, target_board, target_revision) = match &action {
            ReviewAction::CreateNote {
                submission_id,
                project,
                request,
            } => {
                let proj = project
                    .clone()
                    .or_else(|| self.project_sync.record.as_ref().map(|r| r.project.clone()));
                let Some(proj) = proj else {
                    let msg = "Sync this project once before creating a Team Note.".to_owned();
                    crate::spot_tool::fail_team_note_submission(*submission_id, msg.clone());
                    self.project_sync.review_state.error_message = Some(msg);
                    return;
                };
                let board = match request.board.clone() {
                    Some(b) => b,
                    None => match self.active_sync_board_slug() {
                        Ok(b) => b,
                        Err(msg) => {
                            crate::spot_tool::fail_team_note_submission(
                                *submission_id,
                                msg.clone(),
                            );
                            self.project_sync.review_state.error_message = Some(msg);
                            return;
                        }
                    },
                };
                let rev = request.revision_sha.or_else(|| {
                    self.project_sync
                        .record
                        .as_ref()
                        .and_then(|r| r.parent_for_board(&board))
                });
                let Some(rev) = rev else {
                    let msg = format!(
                        "Sync board '{}' once before adding a Team Note.",
                        board.as_str()
                    );
                    crate::spot_tool::fail_team_note_submission(*submission_id, msg.clone());
                    self.project_sync.review_state.error_message = Some(msg);
                    return;
                };
                (proj, board, rev)
            }
            _ => {
                let Some(rec) = self.project_sync.record.clone() else {
                    return;
                };
                let board = match self.active_sync_board_slug() {
                    Ok(b) => b,
                    Err(msg) => {
                        self.project_sync.review_state.error_message = Some(msg);
                        return;
                    }
                };
                let Some(rev) = rec.parent_for_board(&board) else {
                    self.project_sync.review_state.error_message = Some(format!(
                        "Sync board '{}' once before opening board reviews or signing off.",
                        board.as_str()
                    ));
                    return;
                };
                (rec.project, board, rev)
            }
        };
        if self.project_sync.review_job.is_some() {
            if let ReviewAction::CreateNote { submission_id, .. } = &action {
                crate::spot_tool::fail_team_note_submission(
                    *submission_id,
                    "Another Hub review request is already in flight. Click Retry in a moment."
                        .into(),
                );
            }
            return;
        }
        let registry_url = self.sources.registry_setting().url;
        self.project_sync.review_state.error_message = None;
        self.project_sync.review_state.status_message = None;
        if let ReviewAction::UploadDocAsset { slug } = action {
            let Some(parsed) = DocSlug::parse(&slug) else {
                self.project_sync.review_state.error_message =
                    Some(format!("Invalid research document slug '{slug}'."));
                return;
            };
            let dialog =
                crate::file_picker::dialog(ctx).set_title("Attach file to research document");
            match crate::file_picker::pick_file_then(
                ctx,
                dialog,
                "sparksmith-doc-asset-upload",
                move |picked| {
                    upload_doc_asset_job(
                        &registry_url,
                        &target_project,
                        &target_board,
                        opening_epoch,
                        slug,
                        &parsed,
                        picked,
                    )
                },
            ) {
                Ok(rx) => {
                    self.project_sync.review_job = Some(rx);
                }
                Err(e) => {
                    self.project_sync.review_state.error_message =
                        Some(format!("Could not start file picker: {e}"));
                }
            }
            return;
        }
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.project_sync.review_job = Some(rx);
        std::thread::spawn(move || {
            let done = run_review_action_job(
                &registry_url,
                &target_project,
                &target_board,
                target_revision,
                opening_epoch,
                action,
            );
            let _ = tx.send(done);
            wake.request_repaint();
        });
    }

    pub(super) fn dispatch_program_action(
        &mut self,
        ctx: &egui::Context,
        action: ProgramHubAction,
    ) {
        if let ProgramHubAction::SyncBoardToOrg { org_slug } = action {
            self.project_sync.selected_workspace_org = Some(org_slug);
            self.project_sync.tab = SyncTab::CurrentProject;
            if self.project_sync.record.is_none() {
                self.start_onboarding_context_refresh(ctx);
            }
            return;
        }
        if let ProgramHubAction::OpenTeamFiles { org_slug, org_name } = action {
            self.open_team_files(ctx, org_slug, org_name);
            return;
        }
        #[cfg(test)]
        if self.project_sync.is_test_offline_override() {
            return;
        }
        if let ProgramHubAction::OpenProjectBoard {
            project,
            board,
            revision,
        } = action
        {
            self.project_sync.pending_spatial_jump = Some(deep_link::PendingProjectJump::plain(
                format!(
                    "{}/{}",
                    project.publisher.as_str(),
                    project.project.as_str()
                ),
                Some(project.clone()),
                Some(board.clone()),
                revision,
            ));
            self.start_deep_link_open_project(ctx, project, revision, Some(board));
            return;
        }
        if matches!(action, ProgramHubAction::RefreshOrgs)
            && self
                .project_sync
                .program_state
                .ai_policy
                .as_loaded()
                .is_none()
        {
            self.project_sync.program_state.set_ai_policy_loading();
        }
        let mut saving_ai_mode = None;
        if let ProgramHubAction::SetAccountAiMode(target_mode) = action {
            self.settings_window.ai.clear_ai_mode_error();
            let _ = self
                .project_sync
                .committed_account_ai_mode
                .get_or_insert(self.project_sync.program_state.account_ai_mode);
            if is_stricter_ai_mode(target_mode, self.project_sync.program_state.account_ai_mode) {
                self.project_sync.program_state.account_ai_mode = target_mode;
                self.assistant.conversation.ai_privacy_mode =
                    if self.project_sync.program_state.plan_locked_sovereign {
                        sparksmith_assist::model::AiPrivacyMode::EuSovereign
                    } else {
                        model_ai_mode(target_mode)
                    };
                self.assistant.conversation.served_ai_mode = None;
                self.sync_assistant_hub_policy();
            }
            if self.project_sync.program_job.is_some() {
                self.project_sync.queued_account_ai_mode = Some(target_mode);
                return;
            }
            saving_ai_mode = Some(target_mode);
        } else if self.project_sync.program_job.is_some() {
            return;
        }
        let registry_url = self.sources.registry_setting().url;
        let active_project = self.project_sync.record.as_ref().map(|r| r.project.clone());
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.project_sync.program_state.error_message = None;
        self.project_sync.program_state.status_message = None;
        self.project_sync.in_flight_ai_mode_save = saving_ai_mode;
        self.project_sync.program_job = Some(rx);
        std::thread::spawn(move || {
            let done = run_program_action_job(&registry_url, active_project, action);
            let _ = tx.send(done);
            wake.request_repaint();
        });
    }

    /// Generate a fresh X25519 E2EE keypair, save it strictly in the OS
    /// keychain, publish its public key to Hub if signed in, and display the
    /// copy-once Recovery Key modal. Returns the keypair's short fingerprint on
    /// success, or an actionable error message when an existing key is already
    /// present or when generation / OS keychain persistence fails.
    pub(super) fn initialize_local_e2ee_key(
        &mut self,
        registry_url: &str,
    ) -> Result<String, String> {
        self.initialize_local_e2ee_key_with(
            registry_url,
            |url| {
                keychain_load_keypair(url)
                    .map(|opt| opt.is_some())
                    .map_err(|e| e.to_string())
            },
            |url, kp| keychain_store_keypair(url, kp).map_err(|e| e.to_string()),
        )
    }

    pub(super) fn initialize_local_e2ee_key_with(
        &mut self,
        registry_url: &str,
        has_existing: impl FnOnce(&str) -> Result<bool, String>,
        store: impl FnOnce(&str, &AccountKeypair) -> Result<(), String>,
    ) -> Result<String, String> {
        match has_existing(registry_url) {
            Ok(true) => {
                let msg = "An E2EE key is already active in the OS keychain for this Hub. Key rotation requires project key re-wrap (not yet enabled); existing key was left untouched.".to_owned();
                self.project_sync.error = Some(msg.clone());
                return Err(msg);
            }
            Err(err) => {
                let msg = format!(
                    "Could not check OS keychain for an existing E2EE key (refusing to overwrite): {err}"
                );
                self.project_sync.error = Some(msg.clone());
                return Err(msg);
            }
            Ok(false) => {}
        }
        let kp = AccountKeypair::generate().map_err(|err| {
            let msg = format!("Could not generate E2EE keypair: {err}");
            self.project_sync.error = Some(msg.clone());
            msg
        })?;
        if let Err(err) = store(registry_url, &kp) {
            let msg = format!("Could not store E2EE key in OS keychain: {err}");
            self.project_sync.error = Some(msg.clone());
            return Err(msg);
        }
        let fingerprint = kp.fingerprint();
        let rk = kp.export_recovery_key();
        let modal = RecoveryKeyModal {
            fingerprint: fingerprint.clone(),
            phrase_24_words: rk.to_phrase(),
            hex_key: rk.to_hex_key(),
            copied_note: None,
        };
        self.project_sync.error = None;
        self.project_sync.show_recovery_modal(modal);
        // Publish X25519 public key to Hub in background (best effort).
        let url = registry_url.to_owned();
        let wire = kp.to_wire_public_keys(None);
        std::thread::spawn(move || {
            if let Some(client) = HubE2eeClient::from_keychain_optional(&url) {
                let _ = client.put_account_keys(&wire);
            }
        });
        Ok(fingerprint)
    }

    /// Copy-once Recovery Key modal displayed when E2EE keys are initialized.
    fn e2ee_recovery_key_modal(&mut self, ctx: &egui::Context) {
        let Some(mut modal) = self.project_sync.recovery_modal.clone() else {
            return;
        };
        let modal_id = egui::Id::unique("app-e2ee-recovery-key");
        let mut keep_open = true;
        let closed = ui_kit::Window::new(
            modal_id,
            "export",
            "Save Your E2EE Recovery Key",
        )
        .show_body(ctx, |ui| {
            ctx.move_to_top(ui.layer_id());
            kit::refusal_wrapped(
                ui,
                "Save this Recovery Key offline now. Sparksmith Hub is Zero-Knowledge and cannot recover your private encrypted boards if you lose this key.",
            );
            kit::value_row(ui, "Key fingerprint", &modal.fingerprint);
            kit::section(ui, "e2ee-recovery-phrase", "24-Word Recovery Phrase", true, None, |ui| {
                ui.add(
                    egui::Label::new(egui::RichText::new(&modal.phrase_24_words).monospace())
                        .selectable(true),
                );
            });
            kit::section(ui, "e2ee-recovery-hex", "Checksummed Hex Recovery Key", true, None, |ui| {
                ui.add(
                    egui::Label::new(egui::RichText::new(&modal.hex_key).monospace())
                        .selectable(true),
                );
            });
            if let Some(note) = &modal.copied_note {
                kit::note(ui, note);
            }
            kit::actions(ui, |ui| {
                if ui_kit::button(ui, "Copy 24-word phrase", Button::Normal).clicked() {
                    ctx.copy_text(modal.phrase_24_words.clone());
                    modal.copied_note = Some("Copied 24-word recovery phrase to clipboard.".into());
                }
                if ui_kit::button(ui, "Copy hex key", Button::Normal).clicked() {
                    ctx.copy_text(modal.hex_key.clone());
                    modal.copied_note = Some("Copied hex recovery key to clipboard.".into());
                }
                if ui_kit::button(ui, "I saved my Recovery Key", Button::Primary).clicked() {
                    keep_open = false;
                }
            });
        });
        if closed || !keep_open {
            self.project_sync.recovery_modal = None;
        } else {
            self.project_sync.recovery_modal = Some(modal);
        }
    }

    pub(super) fn is_project_sync_signed_in(&self, registry_url: &str) -> bool {
        #[cfg(test)]
        if let Some(v) = self.project_sync.signed_in_override {
            return v;
        }
        if self
            .sources
            .online()
            .is_some_and(|o| matches!(o.account(), AccountView::SignedIn(_)))
        {
            return true;
        }
        sparksmith_assist::model::keys::account_token_has(registry_url)
    }

    fn start_hub_refresh(&mut self, ctx: &egui::Context) {
        let registry_url = self.sources.registry_setting().url;
        let signed_in = self.is_project_sync_signed_in(&registry_url);
        let sort = self.project_sync.hub_sort;
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.project_sync.hub_loaded = true;
        self.project_sync.hub_error = None;
        self.project_sync.hub_status = None;
        self.project_sync.hub_job = Some(("Loading Sparksmith Hub projects…".into(), rx));
        std::thread::spawn(move || {
            let mut my_projects = Vec::new();
            let mut errors = Vec::new();
            if signed_in {
                match ProjectSyncClient::from_keychain(&registry_url) {
                    Ok(client) => match client.list_projects(SyncPage::default()) {
                        Ok(list) => my_projects = list.rows,
                        Err(e) => errors.push(e.to_string()),
                    },
                    Err(e) => errors.push(e.to_string()),
                }
            }
            let community_projects = match fetch_public_projects(
                &registry_url,
                SyncPublicProjectsQuery {
                    page: SyncPage::default(),
                    sort,
                    featured: false,
                },
            ) {
                Ok(reply) => reply.rows,
                Err(e) => {
                    errors.push(e.to_string());
                    Vec::new()
                }
            };
            let error = (!errors.is_empty()).then(|| errors.join(" · "));
            let _ = tx.send(HubJobDone::Loaded {
                my_projects,
                community_projects,
                error,
            });
            wake.request_repaint();
        });
    }

    fn start_hub_previews(&mut self, ctx: &egui::Context, rows: Vec<SyncPublicProjectRow>) {
        let registry_url = self.sources.registry_setting().url;
        let missing: Vec<SyncPublicProjectRow> = rows
            .into_iter()
            .filter(|row| {
                let key = format!(
                    "{}/{}",
                    row.project.publisher.as_str(),
                    row.project.project.as_str()
                );
                !self.project_sync.preview_textures.contains_key(&key)
            })
            .take(16)
            .collect();
        if missing.is_empty() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.project_sync.preview_rx = Some(rx);
        std::thread::spawn(move || {
            for row in missing {
                let key = format!(
                    "{}/{}",
                    row.project.publisher.as_str(),
                    row.project.project.as_str()
                );
                if let Ok(png_bytes) = fetch_share_top_preview(&registry_url, &row) {
                    if tx.send((key, png_bytes)).is_err() {
                        break;
                    }
                    wake.request_repaint();
                }
            }
        });
    }

    fn start_open_account_project(
        &mut self,
        ctx: &egui::Context,
        project: SyncProjectRef,
        sha256: SyncHash,
    ) {
        let registry_url = self.sources.registry_setting().url;
        let store_path = self.project_sync.sync_store_path().ok();
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        let label = format!(
            "{}/{}",
            project.publisher.as_str(),
            project.project.as_str()
        );
        self.project_sync.hub_error = None;
        self.project_sync.hub_job = Some((format!("Downloading {label}…"), rx));
        std::thread::spawn(move || {
            let outcome = match default_hub_downloads_dir() {
                Ok(dir) => match ProjectSyncClient::from_keychain(&registry_url) {
                    Ok(client) => run_open_account_project_with_client(
                        &client,
                        &project,
                        sha256,
                        &dir,
                        store_path.as_deref(),
                    ),
                    Err(e) => HubJobDone::Failed(e.to_string()),
                },
                Err(e) => HubJobDone::Failed(e.to_string()),
            };
            let _ = tx.send(outcome);
            wake.request_repaint();
        });
    }

    fn start_deep_link_open_project(
        &mut self,
        ctx: &egui::Context,
        project: SyncProjectRef,
        revision: Option<SyncHash>,
        board: Option<SyncBoardSlug>,
    ) {
        #[cfg(test)]
        if self.project_sync.is_test_offline_override() {
            return;
        }
        let registry_url = self.sources.registry_setting().url;
        let store_path = self.project_sync.sync_store_path().ok();
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        let label = format!(
            "{}/{}",
            project.publisher.as_str(),
            project.project.as_str()
        );
        self.project_sync.hub_error = None;
        self.project_sync.hub_job = Some((format!("Opening {label} from Sparksmith Hub…"), rx));
        std::thread::spawn(move || {
            let outcome = match default_hub_downloads_dir() {
                Ok(dir) => {
                    // Try authenticated owner/member download first when signed in; preserve
                    // explicit board-selection errors instead of swallowing them into a public
                    // fallback, and fall back to public share download for signed-out / non-member
                    // visitors.
                    match ProjectSyncClient::from_keychain(&registry_url) {
                        Ok(client) => match run_deep_link_open_authenticated_with_board(
                            &client,
                            &project,
                            revision,
                            board.as_ref(),
                            &dir,
                            store_path.as_deref(),
                        ) {
                            Ok((path, record, resolved_board, resolved_sha)) => {
                                HubJobDone::OpenedProject {
                                    label,
                                    path,
                                    record,
                                    board: Some(resolved_board),
                                    revision: Some(resolved_sha),
                                }
                            }
                            Err(SyncError::Config(msg))
                                if board.is_some() || msg.contains("Multi-board") =>
                            {
                                HubJobDone::Failed(msg)
                            }
                            Err(_) => {
                                match download_public_project(
                                    &registry_url,
                                    &project,
                                    revision,
                                    &dir,
                                ) {
                                    Ok(dl) => HubJobDone::OpenedProject {
                                        label,
                                        path: dl.path,
                                        record: None,
                                        board: board.clone(),
                                        revision: revision.or(Some(dl.remix_of.revision)),
                                    },
                                    Err(e) => HubJobDone::Failed(e.to_string()),
                                }
                            }
                        },
                        Err(_) => {
                            match download_public_project(&registry_url, &project, revision, &dir) {
                                Ok(dl) => HubJobDone::OpenedProject {
                                    label,
                                    path: dl.path,
                                    record: None,
                                    board: board.clone(),
                                    revision: revision.or(Some(dl.remix_of.revision)),
                                },
                                Err(e) => HubJobDone::Failed(e.to_string()),
                            }
                        }
                    }
                }
                Err(e) => HubJobDone::Failed(e.to_string()),
            };
            let _ = tx.send(outcome);
            wake.request_repaint();
        });
    }

    fn start_hub_remix(
        &mut self,
        ctx: &egui::Context,
        project: SyncProjectRef,
        expected_sha256: Option<SyncHash>,
    ) {
        let registry_url = self.sources.registry_setting().url;
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        let label = format!(
            "{}/{}",
            project.publisher.as_str(),
            project.project.as_str()
        );
        self.project_sync.hub_error = None;
        self.project_sync.hub_job = Some((format!("Downloading {label} to remix…"), rx));
        std::thread::spawn(move || {
            let outcome = match default_remix_dir() {
                Ok(dir) => {
                    match download_public_project(&registry_url, &project, expected_sha256, &dir) {
                        Ok(downloaded) => {
                            if let Ok(sp) = ProjectSyncStore::default_path()
                                && let Ok(mut store) = ProjectSyncStore::load_from(&sp)
                            {
                                store.set_pending_remix(
                                    &downloaded.path,
                                    downloaded.remix_of.clone(),
                                );
                                let _ = store.save_to(&sp);
                            }
                            HubJobDone::Remixed(downloaded)
                        }
                        Err(e) => HubJobDone::Failed(e.to_string()),
                    }
                }
                Err(e) => HubJobDone::Failed(e.to_string()),
            };
            let _ = tx.send(outcome);
            wake.request_repaint();
        });
    }

    pub(super) fn active_sync_board_slug(&self) -> Result<SyncBoardSlug, String> {
        let raw = self.project_workspace.active_board_id();
        SyncBoardSlug::parse(raw).ok_or_else(|| {
            format!(
                "Active board ID '{raw}' is not a valid Hub board slug (use lowercase letters, digits, and single hyphens). Fix the board ID before syncing or collaborating."
            )
        })
    }

    fn start_sync_refresh(&mut self, ctx: &egui::Context, rec: LocalSyncRecord) {
        let registry_url = self.sources.registry_setting().url;
        let board_slug = match self.active_sync_board_slug() {
            Ok(b) => b,
            Err(msg) => {
                self.project_sync.error = Some(msg);
                return;
            }
        };
        let opening_epoch = self.project_sync.project_epoch;
        let target_project = rec.project.clone();
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.project_sync.error = None;
        self.project_sync.job = Some(("Loading revision history…".into(), rx));
        std::thread::spawn(move || {
            let outcome = match ProjectSyncClient::from_keychain(&registry_url) {
                Ok(client) => {
                    match client.list_board_revisions(
                        &rec.project,
                        &board_slug,
                        SyncPage::default(),
                    ) {
                        Ok(list) => {
                            let share_url = (rec.visibility != SyncVisibility::Private)
                                .then(|| client.share_url(&rec.project));
                            let e2ee_client = HubE2eeClient::from_keychain_optional(&registry_url);
                            let e2ee_policy = e2ee_client
                                .as_ref()
                                .and_then(|c| c.get_project_policy(&rec.project).ok());
                            let milestones = client
                                .list_board_milestones(&rec.project, &board_slug)
                                .map(|m| m.milestones)
                                .unwrap_or_default();
                            let org_policy = OrgSlug::parse(rec.project.publisher.as_str())
                                .and_then(|org_slug| {
                                    HubOrgClient::from_keychain_optional(&registry_url)
                                        .and_then(|oc| oc.get_org_policy(&org_slug).ok())
                                });
                            JobDone::Refreshed {
                                target_project,
                                target_board: board_slug,
                                opening_epoch,
                                record: Some(rec),
                                revisions: list.revisions,
                                share_url,
                                e2ee_policy,
                                milestones,
                                org_policy,
                                error: None,
                            }
                        }
                        Err(e) => JobDone::Refreshed {
                            target_project,
                            target_board: board_slug,
                            opening_epoch,
                            record: Some(rec),
                            revisions: Vec::new(),
                            share_url: None,
                            e2ee_policy: None,
                            milestones: Vec::new(),
                            org_policy: None,
                            error: Some(e.to_string()),
                        },
                    }
                }
                Err(e) => JobDone::failed(e.to_string()),
            };
            let _ = tx.send(outcome);
            wake.request_repaint();
        });
    }

    fn start_create_milestone(&mut self, ctx: &egui::Context, rec: LocalSyncRecord) {
        let registry_url = self.sources.registry_setting().url;
        let board_slug = match self.active_sync_board_slug() {
            Ok(b) => b,
            Err(msg) => {
                self.project_sync.error = Some(msg);
                return;
            }
        };
        let Some(revision) = rec.parent_for_board(&board_slug) else {
            self.project_sync.error = Some(format!(
                "Sync board '{}' once before tagging a milestone.",
                board_slug.as_str()
            ));
            return;
        };
        let opening_epoch = self.project_sync.project_epoch;
        let target_project = rec.project.clone();
        let name = self.project_sync.new_milestone_name.trim().to_owned();
        let stage = self
            .project_sync
            .new_milestone_stage
            .unwrap_or(MilestoneStage::Proto);
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.project_sync.error = None;
        self.project_sync.status = None;
        self.project_sync.job = Some((format!("Tagging milestone {name}…"), rx));
        std::thread::spawn(move || {
            let done = match ProjectSyncClient::from_keychain(&registry_url) {
                Ok(client) => {
                    let sig = keychain_load_keypair(&registry_url)
                        .ok()
                        .flatten()
                        .map(|kp| format!("x25519:{}", kp.fingerprint()))
                        .unwrap_or_else(|| "desktop-signed".to_owned());
                    let tag = HubMilestoneTag {
                        name,
                        stage,
                        revision,
                        fab_archive_sha256: None,
                        signoff_ids: Vec::new(),
                        author_sig: sig,
                        created_at: 0,
                    };
                    match client.create_board_milestone(&rec.project, &board_slug, &tag) {
                        Ok(created) => JobDone::MilestoneCreated {
                            target_project,
                            target_board: board_slug,
                            opening_epoch,
                            tag: created,
                        },
                        Err(e) => JobDone::failed(e.to_string()),
                    }
                }
                Err(e) => JobDone::failed(e.to_string()),
            };
            let _ = tx.send(done);
            wake.request_repaint();
        });
    }

    fn start_sync_upload(&mut self, ctx: &egui::Context, path: PathBuf) {
        let registry_url = self.sources.registry_setting().url;
        let existing = self.project_sync.record.clone();
        let pending_remix = self.project_sync.pending_remix.clone();
        let slug_raw = self.project_sync.project_slug.trim().to_owned();
        let vis = self
            .project_sync
            .visibility
            .and_then(VisibilityChoice::to_sync)
            .or_else(|| existing.as_ref().map(|r| r.visibility));
        let Some(visibility) = vis else {
            self.project_sync.error =
                Some("Choose Private, Unlisted link, or Public before syncing.".into());
            return;
        };
        let licence = if visibility == SyncVisibility::Private {
            None
        } else {
            Some(self.project_sync.licence.trim().to_owned())
        };
        let download = self.project_sync.download;
        let selected_org_slug = if existing.is_none() {
            match self.project_sync.selected_workspace_org.as_deref() {
                Some(raw) => match OrgSlug::parse(raw) {
                    Some(org) => Some(org),
                    None => {
                        self.project_sync.error =
                            Some(format!("Invalid organization slug '{raw}'."));
                        return;
                    }
                },
                None => None,
            }
        } else {
            None
        };
        let claim_handle = if existing.is_none()
            && selected_org_slug.is_none()
            && self.project_sync.account_publisher.is_none()
            && !self.project_sync.claim_handle_input.trim().is_empty()
        {
            match SyncPublisherSlug::parse(self.project_sync.claim_handle_input.trim()) {
                Some(slug) => Some(slug),
                None => {
                    self.project_sync.error = Some(
                        "Invalid Sparksmith handle. Use 2–39 lowercase letters, digits, and single hyphens."
                            .into(),
                    );
                    return;
                }
            }
        } else {
            None
        };
        let e2ee_requested = visibility == SyncVisibility::Private
            && (self.project_sync.e2ee_enabled || self.project_sync.org_require_e2ee);
        let org_escrow_pubkey = self.project_sync.org_escrow_pubkey_b64.clone();
        let board_slug = match self.active_sync_board_slug() {
            Ok(b) => b,
            Err(msg) => {
                self.project_sync.error = Some(msg);
                return;
            }
        };
        let opening_epoch = self.project_sync.project_epoch;
        let editor_file: EditorFile = self.engine.to_file();

        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        let standards = sparksmith_core::library::standards::Context::current().ok();
        self.project_sync.error = None;
        self.project_sync.status = None;
        self.project_sync.separate_copy = None;
        self.project_sync.job = Some((
            if e2ee_requested {
                "Encrypting locally (AES-256-GCM) and uploading…".into()
            } else {
                "Building 3D preview, renders, and uploading…".into()
            },
            rx,
        ));

        std::thread::spawn(move || {
            let _scope = standards.as_ref().map(|c| c.enter());
            let result = run_upload_job(
                &registry_url,
                &path,
                &board_slug,
                opening_epoch,
                &editor_file,
                existing,
                pending_remix,
                &slug_raw,
                visibility,
                licence,
                download,
                e2ee_requested,
                selected_org_slug,
                claim_handle,
                org_escrow_pubkey,
            );
            let _ = tx.send(result);
            wake.request_repaint();
        });
    }

    fn start_sync_restore(
        &mut self,
        ctx: &egui::Context,
        project: SyncProjectRef,
        sha256: SyncHash,
        envelope: Option<HubE2eeEnvelope>,
        beside: PathBuf,
    ) {
        let registry_url = self.sources.registry_setting().url;
        let board_slug = match self.active_sync_board_slug() {
            Ok(b) => b,
            Err(msg) => {
                self.project_sync.error = Some(msg);
                return;
            }
        };
        let existing_record = self.project_sync.record.clone();
        let uploaded_at = self
            .project_sync
            .revisions
            .iter()
            .find(|r| r.revision.sha256 == sha256)
            .map_or(0, |r| r.revision.uploaded_at);
        let store_path = self.project_sync.sync_store_path().ok();
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.project_sync.error = None;
        self.project_sync.status = None;
        self.project_sync.job = Some(("Downloading verified revision…".into(), rx));
        std::thread::spawn(move || {
            let done = match ProjectSyncClient::from_keychain(&registry_url) {
                Ok(client) => run_restore_job_with_client(
                    &client,
                    &project,
                    &board_slug,
                    sha256,
                    envelope.as_ref(),
                    uploaded_at,
                    &beside,
                    existing_record.as_ref(),
                    store_path.as_deref(),
                ),
                Err(e) => JobDone::failed(e.to_string()),
            };
            let _ = tx.send(done);
            wake.request_repaint();
        });
    }

    /// Automatically fetch curated featured public examples anonymously from Hub
    /// (`GET /v1/projects?featured=true&sort=featured`), requiring ZERO login.
    pub(super) fn ensure_featured_examples(&mut self, ctx: &egui::Context) {
        if self.project_sync.featured_loaded {
            return;
        }
        #[cfg(test)]
        if self.project_sync.is_test_offline_override() {
            self.project_sync.featured_loaded = true;
            return;
        }
        self.start_featured_examples_refresh(ctx);
    }

    pub(super) fn start_featured_examples_refresh(&mut self, ctx: &egui::Context) {
        if self.project_sync.featured_job.is_some() {
            return;
        }
        let registry_url = self.sources.registry_setting().url;
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.project_sync.featured_loaded = true;
        self.project_sync.featured_loading = true;
        self.project_sync.featured_error = None;
        self.project_sync.featured_job = Some(rx);
        std::thread::spawn(move || {
            let result = fetch_public_projects(
                &registry_url,
                SyncPublicProjectsQuery::featured_examples(12),
            )
            .map(|reply| reply.rows)
            .map_err(|e| e.to_string());
            let _ = tx.send(result);
            wake.request_repaint();
        });
    }

    /// Download (or reuse SHA-256-verified local cache) a curated featured public
    /// example and open it as an editable untitled copy (`Action::OpenCopy`).
    pub(super) fn start_open_featured_example(
        &mut self,
        ctx: &egui::Context,
        row: SyncPublicProjectRow,
    ) {
        if self.project_sync.example_download_job.is_some() {
            self.say(Level::Info, "Already opening a featured example…");
            return;
        }
        let title = row.title.as_str().to_owned();
        let expected_sha = row.revision.sha256;
        if let Ok(cache_path) = featured_example_cache_path(&row.project, expected_sha)
            && let Ok(bytes) = std::fs::read(&cache_path)
            && sparksmith_hub_contract::hash::bytes_hash(&bytes) == expected_sha
        {
            self.files.keep_recoveries_for_later();
            self.enter_project();
            self.files
                .request(crate::file_ui::Action::OpenCopy(cache_path));
            self.say(Level::Ok, format!("Opened featured example “{title}”"));
            return;
        }

        let registry_url = self.sources.registry_setting().url;
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.project_sync.example_download_job = Some((title.clone(), rx));
        self.say(Level::Info, format!("Downloading “{title}”…"));
        std::thread::spawn(move || {
            let result =
                download_featured_example_cached(&registry_url, &row).map(|path| (title, path));
            let _ = tx.send(result);
            wake.request_repaint();
        });
    }

    fn start_sync_visibility(
        &mut self,
        ctx: &egui::Context,
        mut rec: LocalSyncRecord,
        visibility: SyncVisibility,
    ) {
        let registry_url = self.sources.registry_setting().url;
        let local_path = self.project_sync.for_path.clone();
        let licence_text = self.project_sync.licence.trim().to_owned();
        let download = self.project_sync.download;
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.project_sync.error = None;
        self.project_sync.status = None;
        self.project_sync.job = Some(("Updating project settings…".into(), rx));
        std::thread::spawn(move || {
            let done = match ProjectSyncClient::from_keychain(&registry_url) {
                Ok(client) => {
                    let licence = if visibility == SyncVisibility::Private {
                        None
                    } else {
                        SyncSpdx::parse(&licence_text)
                    };
                    let req = SyncUpdateProjectRequest {
                        title: None,
                        description: None,
                        visibility: Some(visibility),
                        licence,
                        download: Some(visibility != SyncVisibility::Private && download),
                        org_slug: None,
                    };
                    match client.update_project_settings(&rec.project, &req) {
                        Ok(detail) => {
                            rec.visibility = detail.visibility;
                            rec.licence = detail.licence.map(|l| l.as_str().to_owned());
                            rec.download = detail.visibility != SyncVisibility::Private && download;
                            if let Some(p) = &local_path
                                && let Ok(sp) = ProjectSyncStore::default_path()
                                && let Ok(mut store) = ProjectSyncStore::load_from(&sp)
                            {
                                store.set(p, rec.clone());
                                let _ = store.save_to(&sp);
                            }
                            let share_url = (detail.visibility != SyncVisibility::Private)
                                .then(|| client.share_url(&rec.project));
                            JobDone::VisibilityChanged {
                                visibility: detail.visibility,
                                share_url,
                            }
                        }
                        Err(e) => JobDone::failed(e.to_string()),
                    }
                }
                Err(e) => JobDone::failed(e.to_string()),
            };
            let _ = tx.send(done);
            wake.request_repaint();
        });
    }

    fn is_canvas_review_signed_in(&self) -> bool {
        #[cfg(test)]
        if let Some(v) = self.project_sync.signed_in_override {
            return v;
        }
        if self.signed_in_handle().is_some() {
            return true;
        }
        self.sources
            .online()
            .is_some_and(|o| matches!(o.account(), AccountView::SignedIn(_)))
    }

    fn inferred_review_role(&self, signed_in: bool) -> WorkspaceRole {
        if !signed_in {
            return WorkspaceRole::Viewer;
        }
        if let Some(summary) = &self.project_sync.review_state.summary {
            return summary.role;
        }
        if let (Some(rec), Some(handle)) = (&self.project_sync.record, self.signed_in_handle()) {
            let trimmed = handle.trim().trim_start_matches('@');
            if !trimmed.is_empty() && trimmed.eq_ignore_ascii_case(rec.project.publisher.as_str()) {
                return WorkspaceRole::Owner;
            }
        }
        WorkspaceRole::Reviewer
    }

    fn sync_active_board_and_review_target(&mut self, ctx: &egui::Context) {
        let current_path = self.files.path().map(PathBuf::from);
        if self.project_sync.for_path != current_path
            && self.project_sync.job.is_none()
            && (self.project_sync.for_path.is_some() || self.project_sync.record.is_none())
        {
            self.project_sync.reset_for(current_path);
        }
        self.refresh_local_disk_hash();
        self.consume_pending_project_jump();

        let active_board_raw = self.project_workspace.active_board_id().to_owned();
        let current_opening = self.engine.opening();
        let board_changed = !self.project_sync.last_observed_board_id.is_empty()
            && self.project_sync.last_observed_board_id != active_board_raw;
        let coop_expected_opening = self
            .project_sync
            .coop
            .active_binding
            .as_ref()
            .map(|b| b.engine_generation)
            .or_else(|| {
                self.project_sync
                    .coop
                    .pending_binding
                    .as_ref()
                    .map(|b| b.engine_generation)
            });
        let opening_changed = self.project_sync.last_observed_opening != 0
            && self.project_sync.last_observed_opening != current_opening
            && coop_expected_opening != Some(current_opening);

        let active_board = self.active_sync_board_slug().ok();
        if board_changed || opening_changed {
            self.project_sync.project_epoch = self.project_sync.project_epoch.saturating_add(1);
            self.project_sync.revisions.clear();
            self.project_sync.milestones.clear();
            self.project_sync.review_state.summary = None;
            self.project_sync.review_state.notes.clear();
            self.project_sync.review_state.reviews.clear();
            self.project_sync.review_state.approved_count = 0;
            self.project_sync.review_state.changes_requested_count = 0;
            self.project_sync.review_auto_hydrated_key = None;
            crate::spot_tool::on_board_switch(active_board.as_ref());
            self.leave_or_cancel_coop_for_board_switch(Some(if board_changed {
                "Left Co-op Room after switching boards."
            } else {
                "Left Co-op Room after switching documents."
            }));
        }
        self.project_sync.last_observed_board_id = active_board_raw;
        self.project_sync.last_observed_opening = current_opening;

        let ready_coop_path = self
            .project_sync
            .pending_coop_room
            .as_ref()
            .and_then(|p| p.awaiting_path.as_deref())
            .filter(|p| !self.files.busy() && self.files.path() == Some(*p))
            .map(Path::to_path_buf);
        if let Some(target_path) = ready_coop_path
            && let Some(pending) = self.project_sync.pending_coop_room.take()
        {
            if self.project_sync.record.is_none() {
                self.project_sync.reset_for(Some(target_path));
            }
            let mut board_ready = true;
            if let Some(target_board) = pending.board.as_ref()
                && self.project_workspace.active_board_id() != target_board.as_str()
            {
                if self
                    .project_workspace
                    .boards
                    .contains_key(target_board.as_str())
                {
                    self.switch_board(target_board.as_str());
                    self.project_sync.last_observed_board_id =
                        self.project_workspace.active_board_id().to_owned();
                    self.project_sync.last_observed_opening = self.engine.opening();
                } else if self.project_workspace.is_multi_board() {
                    board_ready = false;
                    self.project_sync.coop.error = Some(format!(
                        "Board '{}' was not found in this project; cannot join Co-op Room '{}'.",
                        target_board.as_str(),
                        pending.room_id
                    ));
                }
            }
            if board_ready {
                let already_in_room = matches!(
                    &self.project_sync.coop.status,
                    LiveSessionStatus::Connected { room_id, .. } if room_id == &pending.room_id
                );
                if !already_in_room {
                    self.start_coop_room_for(ctx, Some(pending.room_id.clone()));
                    if self.project_sync.coop.error.is_none() {
                        self.project_sync.coop.note =
                            Some(format!("Joining Co-op Room {}…", pending.room_id));
                    }
                }
            }
        }

        let signed_in = self.is_canvas_review_signed_in();
        let active_project = self.project_sync.record.as_ref().map(|r| r.project.clone());
        self.sync_assistant_hub_policy();
        let active_rev = self
            .project_sync
            .record
            .as_ref()
            .zip(active_board.as_ref())
            .and_then(|(rec, board)| rec.parent_for_board(board));
        let role = self.inferred_review_role(signed_in);
        self.project_sync.review_state.signed_in = signed_in;
        self.project_sync.review_state.active_project = active_project.clone();
        self.project_sync.review_state.active_board = active_board.clone();
        self.project_sync.review_state.active_revision_sha = active_rev;
        review_pins_ui::sync_canvas_context(
            signed_in,
            role,
            active_project.clone(),
            active_board.clone(),
            active_rev,
        );

        if signed_in
            && let (Some(proj), Some(board), Some(rev)) = (active_project, active_board, active_rev)
            && self.project_sync.review_state.summary.is_none()
            && self.project_sync.review_job.is_none()
        {
            let key = (
                self.project_sync.project_epoch,
                format!("{}/{}", proj.publisher.as_str(), proj.project.as_str()),
                board.as_str().to_owned(),
                rev,
            );
            let test_offline = {
                #[cfg(test)]
                {
                    self.project_sync.is_test_offline_override()
                }
                #[cfg(not(test))]
                {
                    false
                }
            };
            if !test_offline && self.project_sync.review_auto_hydrated_key.as_ref() != Some(&key) {
                self.project_sync.review_auto_hydrated_key = Some(key);
                self.dispatch_review_action(ctx, ReviewAction::RefreshWorkspace);
            }
        }
    }

    /// Process canceled/failed/completed `FileUi` open transitions for any
    /// pending deep-link or Hub project open jump, consuming the jump at most
    /// once after the requested board and revision are confirmed loaded (F3).
    fn consume_pending_project_jump(&mut self) {
        if let Some(outcome) = self.files.take_open_outcome() {
            match outcome {
                OpenPathOutcome::Canceled { path } => {
                    if self
                        .project_sync
                        .pending_coop_room
                        .as_ref()
                        .and_then(|p| p.awaiting_path.as_deref())
                        .is_some_and(|p| deep_link::paths_match(p, &path))
                    {
                        self.project_sync.pending_coop_room = None;
                    }
                    if self
                        .project_sync
                        .pending_spatial_jump
                        .as_ref()
                        .is_some_and(|j| j.matches_path(&path))
                        && let Some(jump) = self.project_sync.pending_spatial_jump.take()
                    {
                        self.say(Level::Info, format!("Cancelled opening {}.", jump.label));
                    }
                }
                OpenPathOutcome::Failed { path, error } => {
                    if self
                        .project_sync
                        .pending_coop_room
                        .as_ref()
                        .and_then(|p| p.awaiting_path.as_deref())
                        .is_some_and(|p| deep_link::paths_match(p, &path))
                    {
                        self.project_sync.pending_coop_room = None;
                    }
                    if self
                        .project_sync
                        .pending_spatial_jump
                        .as_ref()
                        .is_some_and(|j| j.matches_path(&path))
                        && let Some(jump) = self.project_sync.pending_spatial_jump.take()
                    {
                        self.say(
                            Level::Warning,
                            format!("Could not open {}: {error}", jump.label),
                        );
                    }
                }
            }
        }

        let poll_state = self.project_sync.pending_spatial_jump.as_ref().map(|jump| {
            jump.poll_load_state(
                self.files.document_epoch(),
                self.files.path(),
                self.files.busy(),
                self.files.prompting(),
            )
        });
        match poll_state {
            Some(deep_link::PendingJumpPoll::Ready) => {
                if let Some(jump) = self.project_sync.pending_spatial_jump.take() {
                    self.apply_confirmed_project_jump(jump);
                }
            }
            Some(deep_link::PendingJumpPoll::Invalidated) => {
                self.project_sync.pending_spatial_jump = None;
            }
            Some(deep_link::PendingJumpPoll::Waiting) | None => {}
        }
    }

    /// Apply a deep-link / Hub jump target strictly AFTER confirming the
    /// requested board and revision are loaded in the window (F3).
    fn apply_confirmed_project_jump(&mut self, jump: deep_link::PendingProjectJump) {
        if let Some(target_board) = jump.board.as_ref()
            && self.project_workspace.active_board_id() != target_board.as_str()
        {
            if self
                .project_workspace
                .boards
                .contains_key(target_board.as_str())
            {
                self.switch_board(target_board.as_str());
                self.project_sync.last_observed_board_id =
                    self.project_workspace.active_board_id().to_owned();
                self.project_sync.last_observed_opening = self.engine.opening();
            } else {
                self.say(
                    Level::Warning,
                    format!(
                        "Opened {} from Sparksmith Hub, but board '{}' was not found in this project.",
                        jump.label,
                        target_board.as_str()
                    ),
                );
                return;
            }
        }

        let mut missing: Vec<String> = Vec::new();
        if let (Some(expected_rev), Some(rec)) = (jump.revision, self.project_sync.record.as_ref())
            && let Ok(active_board) = self.active_sync_board_slug()
            && let Some(loaded_rev) = rec.parent_for_board(&active_board)
            && loaded_rev != expected_rev
        {
            let want = &expected_rev.to_string()[..8];
            let got = &loaded_rev.to_string()[..8];
            self.say(
                Level::Warning,
                format!(
                    "Opened {} from Sparksmith Hub, but loaded revision {got} does not match requested revision {want}; review pin jump was not applied.",
                    jump.label
                ),
            );
            return;
        }

        match jump.view {
            Some(deep_link::DeepLinkView::Schematic) => {
                self.window()
                    .show_workspace(crate::shell::Workspace::Schematic);
            }
            Some(deep_link::DeepLinkView::Layout) => {
                self.window().show_workspace(crate::shell::Workspace::Pcb);
                self.pcb.set_mode(crate::pcb_editor::PcbMode::Layout);
            }
            Some(deep_link::DeepLinkView::ThreeD | deep_link::DeepLinkView::Assembly) => {
                self.window().show_workspace(crate::shell::Workspace::Pcb);
                self.pcb.set_mode(crate::pcb_editor::PcbMode::ThreeD);
            }
            Some(deep_link::DeepLinkView::Bom) => {
                self.assembly.open = true;
                self.assembly.tab = crate::assembly_ui::AssemblyTab::BomPanel;
            }
            Some(deep_link::DeepLinkView::General) | None => {}
        }

        let mut focused_instance: Option<sparksmith_core::Id> = None;
        if let Some(refdes) = jump.refdes.as_deref() {
            let found = self
                .engine
                .project()
                .instances
                .iter()
                .find(|inst| inst.designator.eq_ignore_ascii_case(refdes))
                .map(|inst| inst.id);
            if let Some(inst_id) = found {
                focused_instance = Some(inst_id);
                if jump.view == Some(deep_link::DeepLinkView::Schematic) {
                    self.schematic
                        .select_instance(Some(inst_id), self.engine.project());
                } else {
                    self.pcb.set_selection(Some(inst_id), None, None);
                }
            } else {
                missing.push(format!("component '{refdes}'"));
            }
        }

        if let Some(node) = jump.node.as_deref() {
            let node_matched = self.locate_3d_deep_link_node(node, &mut focused_instance);
            if !node_matched {
                missing.push(format!("3D node '{node}'"));
            }
        }

        let placement_mm = focused_instance.and_then(|id| {
            self.engine
                .project()
                .placements
                .iter()
                .find(|p| p.instance == id)
                .map(sparksmith_core::Placement::position_mm)
        });
        let half_mm = 5.0_f64;
        match jump.view {
            Some(deep_link::DeepLinkView::Schematic) => {
                if let (Some(x), Some(y)) = (jump.x_nm, jump.y_nm) {
                    self.schematic
                        .focus_spot_mm([x as f64 / 1_000_000.0, y as f64 / 1_000_000.0]);
                }
            }
            Some(deep_link::DeepLinkView::ThreeD | deep_link::DeepLinkView::Assembly) => {
                if let (Some(x), Some(y)) = (jump.x_nm, jump.y_nm) {
                    let x_mm = x as f64 / 1_000_000.0;
                    let y_mm = y as f64 / 1_000_000.0;
                    let z_mm = jump.z_nm.unwrap_or(0) as f64 / 1_000_000.0;
                    self.scene.focus_assembly_point([x_mm, y_mm, z_mm]);
                    self.pcb.focus_spot_mm(
                        [
                            [x_mm - half_mm, y_mm - half_mm],
                            [x_mm + half_mm, y_mm + half_mm],
                        ],
                        None,
                    );
                } else if let Some([px, py]) = placement_mm {
                    let z_mm = jump.z_nm.unwrap_or(0) as f64 / 1_000_000.0;
                    self.scene.focus_assembly_point([px, py, z_mm]);
                }
            }
            _ => {
                if let (Some(x), Some(y)) = (jump.x_nm, jump.y_nm) {
                    let x_mm = x as f64 / 1_000_000.0;
                    let y_mm = y as f64 / 1_000_000.0;
                    self.pcb.focus_spot_mm(
                        [
                            [x_mm - half_mm, y_mm - half_mm],
                            [x_mm + half_mm, y_mm + half_mm],
                        ],
                        None,
                    );
                } else if let Some([px, py]) = placement_mm {
                    self.pcb.focus_spot_mm(
                        [[px - half_mm, py - half_mm], [px + half_mm, py + half_mm]],
                        None,
                    );
                }
            }
        }

        if let Some(note_id) = jump.note {
            self.project_sync.review_state.selected_note_id = Some(note_id);
            review_pins_ui::focus_canvas_note(note_id);
            if self.project_sync.review_state.summary.is_some() {
                if !self
                    .project_sync
                    .review_state
                    .notes
                    .iter()
                    .any(|n| n.id == note_id)
                {
                    missing.push(format!("review note #{note_id}"));
                }
            } else {
                self.project_sync.pending_note_focus = Some(note_id);
            }
        }

        if missing.is_empty() {
            let suffix = jump.format_detail_suffix();
            self.say(
                Level::Ok,
                format!("Opened {} from Sparksmith Hub{suffix}", jump.label),
            );
        } else {
            self.say(
                Level::Warning,
                format!(
                    "Opened {} from Sparksmith Hub, but could not locate {}.",
                    jump.label,
                    missing.join(", ")
                ),
            );
        }
    }

    fn locate_3d_deep_link_node(
        &mut self,
        node: &str,
        focused_instance: &mut Option<sparksmith_core::Id>,
    ) -> bool {
        if let Some(board_key) = node.strip_prefix("pcb__") {
            return self
                .project_workspace
                .active_board_id()
                .eq_ignore_ascii_case(board_key)
                || self
                    .project_workspace
                    .boards
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case(board_key));
        }
        if let Some(ic_key) = node.strip_prefix("ic__") {
            if let Some(inst) = self
                .engine
                .project()
                .instances
                .iter()
                .find(|i| i.designator.eq_ignore_ascii_case(ic_key))
            {
                let id = inst.id;
                if focused_instance.is_none() {
                    *focused_instance = Some(id);
                    self.pcb.set_selection(Some(id), None, None);
                }
                return true;
            }
            return false;
        }
        if let Some(mech_key) = node.strip_prefix("mech__") {
            return self.engine.project().assembly_links.iter().any(|link| {
                link.label.eq_ignore_ascii_case(mech_key)
                    || link.component.eq_ignore_ascii_case(mech_key)
                    || suggest_project_slug(&link.label).eq_ignore_ascii_case(mech_key)
                    || suggest_project_slug(&link.component).eq_ignore_ascii_case(mech_key)
            });
        }
        if self
            .project_workspace
            .active_board_id()
            .eq_ignore_ascii_case(node)
            || self
                .project_workspace
                .boards
                .keys()
                .any(|k| k.eq_ignore_ascii_case(node))
        {
            return true;
        }
        if let Some(inst) = self
            .engine
            .project()
            .instances
            .iter()
            .find(|i| i.designator.eq_ignore_ascii_case(node))
        {
            let id = inst.id;
            if focused_instance.is_none() {
                *focused_instance = Some(id);
                self.pcb.set_selection(Some(id), None, None);
            }
            return true;
        }
        self.engine.project().assembly_links.iter().any(|link| {
            link.label.eq_ignore_ascii_case(node) || link.component.eq_ignore_ascii_case(node)
        })
    }

    fn matches_active_sync_target(
        &self,
        target_project: &SyncProjectRef,
        target_board: &SyncBoardSlug,
        opening_epoch: u64,
    ) -> bool {
        opening_epoch == self.project_sync.project_epoch
            && self.project_workspace.active_board_id() == target_board.as_str()
            && self
                .project_sync
                .record
                .as_ref()
                .is_none_or(|r| &r.project == target_project)
    }

    fn poll_project_sync(&mut self, ctx: &egui::Context) {
        self.sync_active_board_and_review_target(ctx);
        if let Some(rx) = &self.project_sync.onboarding_job
            && let Ok(done) = rx.try_recv()
        {
            self.project_sync.onboarding_job = None;
            if let Some(pub_opt) = done.account_publisher {
                self.project_sync.account_publisher_known = true;
                self.project_sync.account_publisher = pub_opt;
            }
            if !done.orgs.is_empty() || self.project_sync.program_state.orgs.is_empty() {
                self.project_sync.program_state.orgs = done.orgs;
            }
            for (slug, pol) in done.org_policies {
                self.project_sync.org_policies.insert(slug, pol);
            }
        }
        if let Some((_, rx)) = &self.project_sync.job
            && let Ok(done) = rx.try_recv()
        {
            self.project_sync.job = None;
            match done {
                JobDone::Refreshed {
                    target_project,
                    target_board,
                    opening_epoch,
                    record,
                    revisions,
                    share_url,
                    e2ee_policy,
                    milestones,
                    org_policy,
                    error,
                } => {
                    if !self.matches_active_sync_target(
                        &target_project,
                        &target_board,
                        opening_epoch,
                    ) {
                        return;
                    }
                    if let Some(rec) = record {
                        self.project_sync.record = Some(rec);
                    }
                    if let Some(org_pol) = org_policy {
                        self.project_sync.org_require_e2ee = org_pol.require_e2ee;
                        self.project_sync.org_escrow_pubkey_b64 = org_pol.escrow_pubkey_b64;
                        if org_pol.require_e2ee {
                            self.project_sync.e2ee_enabled = true;
                        }
                    }
                    if let Some(pol) = e2ee_policy
                        && pol.enabled
                    {
                        self.project_sync.e2ee_enabled = true;
                    }
                    if error.is_none()
                        && let Some(latest) = revisions.first()
                    {
                        self.project_sync
                            .observed_remote_heads
                            .insert(target_board.clone(), latest.revision.sha256);
                    }
                    self.project_sync.milestones = milestones;
                    self.project_sync.revisions = revisions;
                    self.project_sync.share_url = share_url;
                    self.project_sync.error = error;
                    self.project_sync.review_auto_hydrated_key = None;
                    self.sync_active_board_and_review_target(ctx);
                    self.enforce_e2ee_coop_disconnect();
                    if self.project_sync.coop.pending_resync_pull {
                        self.project_sync.coop.pending_resync_pull = false;
                        if let (Some(rec), Some(latest), Some(path)) = (
                            self.project_sync.record.clone(),
                            self.project_sync.revisions.first().cloned(),
                            self.files.path().map(std::path::Path::to_path_buf),
                        ) {
                            let env = latest.revision.project_e2ee().cloned();
                            self.start_sync_restore(
                                ctx,
                                rec.project,
                                latest.revision.sha256,
                                env,
                                path,
                            );
                        } else {
                            self.project_sync.coop.note = Some(
                                "Refreshed revision history from Hub. Restore the latest revision to rejoin the Co-op Room.".into(),
                            );
                        }
                    }
                }
                JobDone::Uploaded {
                    target_project,
                    board,
                    opening_epoch,
                    record,
                    revisions,
                    share_url,
                    generated_recovery,
                    public_fab_zip_error,
                    claimed_publisher,
                } => {
                    if let Some(slug) = claimed_publisher {
                        self.project_sync.account_publisher = Some(slug);
                        self.project_sync.account_publisher_known = true;
                        self.project_sync.claim_handle_input.clear();
                        if let Some(online) = self.sources.online() {
                            online.refresh_account();
                        }
                    }
                    let short = record
                        .board_head(&board)
                        .map(|h| h.last_sha256.to_string()[..8].to_owned())
                        .unwrap_or_else(|| "unknown".into());
                    let e2ee_note = if record.e2ee_enabled {
                        " (End-to-End Encrypted)"
                    } else {
                        ""
                    };
                    self.project_sync.status = Some(format!(
                        "Synced board {} revision {short}{e2ee_note}.",
                        board.as_str()
                    ));
                    if let Some(fab_err) = public_fab_zip_error {
                        self.say(
                            Level::Warning,
                            format!(
                                "Synced board '{}' ({short}), but public fab.zip was not attached: {fab_err}",
                                board.as_str()
                            ),
                        );
                    }
                    let remote_head = revisions
                        .first()
                        .map(|r| r.revision.sha256)
                        .or_else(|| record.parent_for_board(&board));
                    if let Some(head) = remote_head {
                        self.project_sync
                            .observed_remote_heads
                            .insert(board.clone(), head);
                    }
                    self.project_sync.local_disk_hash_cache = None;
                    self.refresh_local_disk_hash();
                    self.project_sync.visibility =
                        Some(VisibilityChoice::from_sync(record.visibility));
                    self.project_sync.e2ee_enabled =
                        record.e2ee_enabled || self.project_sync.org_require_e2ee;
                    self.project_sync.record = Some(record);
                    self.project_sync.pending_remix = None;
                    if self.matches_active_sync_target(&target_project, &board, opening_epoch) {
                        self.project_sync.revisions = revisions;
                        self.project_sync.share_url = share_url;
                    }
                    if let Some(modal) = generated_recovery {
                        self.project_sync.show_recovery_modal(modal);
                    }
                    self.project_sync.review_auto_hydrated_key = None;
                    self.sync_active_board_and_review_target(ctx);
                    self.enforce_e2ee_coop_disconnect();
                }
                JobDone::MilestoneCreated {
                    target_project,
                    target_board,
                    opening_epoch,
                    tag,
                } => {
                    if self.matches_active_sync_target(
                        &target_project,
                        &target_board,
                        opening_epoch,
                    ) {
                        self.project_sync.status = Some(format!(
                            "Tagged ECO milestone {} ({}).",
                            tag.name,
                            tag.stage.as_str()
                        ));
                        self.project_sync.milestones.insert(0, tag);
                    }
                }
                JobDone::Diverged {
                    target_project,
                    target_board,
                    opening_epoch,
                    message,
                    revisions,
                    account_copy,
                    account_copy_record,
                    generated_recovery,
                } => {
                    if let Some(modal) = generated_recovery {
                        self.project_sync.show_recovery_modal(modal);
                    }
                    if let (Some(copy_path), Some(copy_record)) =
                        (&account_copy, &account_copy_record)
                    {
                        self.project_sync
                            .persist_sync_record(copy_path, copy_record);
                    }
                    if self.matches_active_sync_target(
                        &target_project,
                        &target_board,
                        opening_epoch,
                    ) {
                        if let Some(latest) = revisions.first() {
                            self.project_sync
                                .observed_remote_heads
                                .insert(target_board, latest.revision.sha256);
                        }
                        self.project_sync.error = Some(message);
                        self.project_sync.revisions = revisions;
                        if let Some(copy_path) = account_copy {
                            self.project_sync.separate_copy = Some((
                                "The account's latest revision was downloaded as a separate file so nothing was overwritten or merged."
                                    .into(),
                                copy_path,
                            ));
                        }
                    }
                }
                JobDone::Restored {
                    path,
                    sha256,
                    record,
                } => {
                    self.project_sync.persist_sync_record(&path, &record);
                    let short = &sha256.to_string()[..8];
                    self.project_sync.status =
                        Some(format!("Restored revision {short} to a new file."));
                    if self.project_sync.coop.resync_banner.is_some() {
                        self.project_sync.coop.resync_banner = None;
                        self.project_sync.coop.error = None;
                        self.project_sync.coop.note = Some(format!(
                            "Downloaded verified Hub revision {short}. Open the restored copy to rejoin the Co-op Room."
                        ));
                    }
                    self.project_sync.separate_copy = Some((
                        "Your current open project was left untouched. Open the restored copy to inspect or continue from it."
                            .into(),
                        path,
                    ));
                }
                JobDone::VisibilityChanged {
                    visibility,
                    share_url,
                } => {
                    if let Some(rec) = self.project_sync.record.as_mut() {
                        rec.visibility = visibility;
                    }
                    self.project_sync.visibility = Some(VisibilityChoice::from_sync(visibility));
                    self.project_sync.share_url = share_url;
                    self.project_sync.status = Some("Visibility updated.".into());
                }
                JobDone::FailedAfterClaim {
                    claimed_publisher,
                    error,
                    generated_recovery,
                } => {
                    if let Some(modal) = generated_recovery {
                        self.project_sync.show_recovery_modal(modal);
                    }
                    self.project_sync.account_publisher = Some(claimed_publisher);
                    self.project_sync.account_publisher_known = true;
                    self.project_sync.claim_handle_input.clear();
                    if let Some(online) = self.sources.online() {
                        online.refresh_account();
                    }
                    self.project_sync.error = Some(error);
                }
                JobDone::Failed {
                    error: why,
                    generated_recovery,
                } => {
                    if let Some(modal) = generated_recovery {
                        self.project_sync.show_recovery_modal(modal);
                    }
                    if let Some(rec) = &self.project_sync.record {
                        self.project_sync.visibility =
                            Some(VisibilityChoice::from_sync(rec.visibility));
                    }
                    self.project_sync.error = Some(why);
                }
            }
        }

        if let Some((_, rx)) = &self.project_sync.hub_job {
            match rx.try_recv() {
                Ok(done) => {
                    self.project_sync.hub_job = None;
                    match done {
                        HubJobDone::Loaded {
                            my_projects,
                            community_projects,
                            error,
                        } => {
                            self.project_sync.hub_checked = true;
                            self.project_sync.my_projects = my_projects;
                            let count = community_projects.len();
                            let for_previews = community_projects.clone();
                            self.project_sync.community_projects = community_projects;
                            self.project_sync.hub_error = error.clone();
                            let registry_url = self.sources.registry_setting().url;
                            let host = registry_url
                                .trim_start_matches("https://")
                                .trim_start_matches("http://")
                                .trim_end_matches('/');
                            self.project_sync.hub_status = if error.is_none() {
                                Some(if count == 0 {
                                    format!(
                                        "Connected to {host} — no public community boards are published yet."
                                    )
                                } else {
                                    let noun = if count == 1 { "board" } else { "boards" };
                                    format!("Loaded {count} community {noun} from {host}.")
                                })
                            } else {
                                None
                            };
                            self.start_hub_previews(ctx, for_previews);
                        }
                        HubJobDone::OpenedProject {
                            label,
                            path,
                            record,
                            board,
                            revision,
                        } => {
                            let mut coop_room_note: Option<String> = None;
                            if let Some(rec) = &record {
                                self.project_sync.persist_sync_record(&path, rec);
                                if let Some(pending) = self.project_sync.pending_coop_room.as_mut()
                                {
                                    if pending.project == rec.project {
                                        pending.awaiting_path = Some(path.clone());
                                        coop_room_note =
                                            Some(format!("joining Co-op Room {}", pending.room_id));
                                    } else {
                                        self.project_sync.pending_coop_room = None;
                                    }
                                }
                                self.project_sync.close();
                            } else if let Some(pending) = self.project_sync.pending_coop_room.take()
                            {
                                self.project_sync.tab = SyncTab::CurrentProject;
                                self.project_sync.open = true;
                                self.project_sync.coop.error = Some(
                                    if self.is_canvas_review_signed_in() {
                                        format!(
                                            "You are viewing this public project as a guest. Ask the project owner to add you as a collaborator to join Co-op Room '{}'.",
                                            pending.room_id
                                        )
                                    } else {
                                        format!(
                                            "Sign in to Sparksmith Hub to join Co-op Room '{}'.",
                                            pending.room_id
                                        )
                                    },
                                );
                            } else {
                                self.project_sync.close();
                            }
                            let resolved_board = board.or_else(|| {
                                record
                                    .as_ref()
                                    .and_then(|r| r.boards.keys().next().cloned())
                            });
                            let resolved_revision = revision.or_else(|| {
                                record
                                    .as_ref()
                                    .zip(resolved_board.as_ref())
                                    .and_then(|(rec, b)| rec.parent_for_board(b))
                            });
                            match self.files.request_open_path(path.clone()) {
                                OpenPathRequest::Started { epoch }
                                | OpenPathRequest::Prompting { epoch } => {
                                    let mut jump = self
                                        .project_sync
                                        .pending_spatial_jump
                                        .take()
                                        .unwrap_or_else(|| {
                                            deep_link::PendingProjectJump::plain(
                                                label.clone(),
                                                record.as_ref().map(|r| r.project.clone()),
                                                resolved_board.clone(),
                                                resolved_revision,
                                            )
                                        });
                                    jump.bind_open_request(
                                        label,
                                        path,
                                        epoch,
                                        resolved_board,
                                        resolved_revision,
                                        coop_room_note,
                                    );
                                    self.project_sync.pending_spatial_jump = Some(jump);
                                }
                                OpenPathRequest::Busy => {
                                    self.project_sync.pending_spatial_jump = None;
                                    self.project_sync.pending_coop_room = None;
                                    self.say(
                                        Level::Warning,
                                        format!(
                                            "Could not open {label} from Sparksmith Hub: another file operation or prompt is active."
                                        ),
                                    );
                                }
                            }
                        }
                        HubJobDone::Remixed(downloaded) => {
                            let slug = format!(
                                "{}/{}",
                                downloaded.remix_of.project.publisher.as_str(),
                                downloaded.remix_of.project.project.as_str()
                            );
                            self.project_sync.close();
                            self.files
                                .request(crate::file_ui::Action::OpenPath(downloaded.path));
                            self.say(
                                Level::Ok,
                                format!(
                                    "Remixed {slug}. Your first sync will credit the original board."
                                ),
                            );
                        }
                        HubJobDone::Failed(why) => {
                            self.project_sync.pending_spatial_jump = None;
                            self.project_sync.pending_coop_room = None;
                            self.project_sync.hub_checked = true;
                            self.project_sync.hub_status = None;
                            self.project_sync.hub_error = Some(why);
                        }
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.project_sync.hub_job = None;
                    self.project_sync.hub_checked = true;
                    self.project_sync.hub_status = None;
                    self.project_sync.hub_error = Some(
                        "Hub refresh stopped unexpectedly. Click Refresh Hub to retry.".into(),
                    );
                }
            }
        }

        let mut received_previews = Vec::new();
        let mut disconnect = false;
        if let Some(rx) = &self.project_sync.preview_rx {
            loop {
                match rx.try_recv() {
                    Ok(item) => received_previews.push(item),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnect = true;
                        break;
                    }
                }
            }
        }
        if disconnect {
            self.project_sync.preview_rx = None;
        }
        for (key, png_bytes) in received_previews {
            if self.project_sync.preview_textures.len() >= MAX_PREVIEW_TEXTURES {
                continue;
            }
            if let Ok(decoded) =
                image::load_from_memory_with_format(&png_bytes, image::ImageFormat::Png)
            {
                let rgba = decoded.to_rgba8();
                let (w, h) = rgba.dimensions();
                let color = egui::ColorImage::from_rgba_unmultiplied(
                    [w as usize, h as usize],
                    rgba.as_raw(),
                );
                let handle = ctx.load_texture(
                    format!("hub-preview-{key}"),
                    color,
                    egui::TextureOptions::LINEAR,
                );
                self.project_sync.preview_textures.insert(key, handle);
            }
        }

        // Poll anonymous featured examples fetch for Home.
        if let Some(rx) = &self.project_sync.featured_job
            && let Ok(result) = rx.try_recv()
        {
            self.project_sync.featured_job = None;
            self.project_sync.featured_loading = false;
            match result {
                Ok(rows) => {
                    let for_previews = rows.clone();
                    self.project_sync.featured_examples = rows;
                    self.project_sync.featured_error = None;
                    self.start_hub_previews(ctx, for_previews);
                }
                Err(err) => {
                    self.project_sync.featured_error = Some(err);
                }
            }
        }

        // Poll featured example download -> open as editable untitled copy.
        if let Some((_, rx)) = &self.project_sync.example_download_job
            && let Ok(result) = rx.try_recv()
        {
            self.project_sync.example_download_job = None;
            match result {
                Ok((title, path)) => {
                    self.files.keep_recoveries_for_later();
                    self.enter_project();
                    self.files.request(crate::file_ui::Action::OpenCopy(path));
                    self.say(Level::Ok, format!("Opened featured example “{title}”"));
                }
                Err(err) => {
                    self.say(
                        Level::Error,
                        format!("Could not open featured example: {err}"),
                    );
                }
            }
        }

        // Drain interactive review pin actions triggered directly on the canvas overlay.
        for action in review_pins_ui::drain_canvas_actions() {
            self.dispatch_review_action(ctx, action);
        }
        self.poll_coop_room(ctx);

        if let Some(rx) = &self.project_sync.review_job
            && let Ok(done) = rx.try_recv()
        {
            self.project_sync.review_job = None;
            match done {
                ReviewJobDone::LoadedWorkspace {
                    target_project,
                    target_board,
                    target_revision,
                    opening_epoch,
                    summary,
                    notes,
                    reviews,
                    docs,
                } => {
                    if self.matches_active_sync_target(
                        &target_project,
                        &target_board,
                        opening_epoch,
                    ) {
                        self.project_sync.review_state.active_project = Some(target_project);
                        self.project_sync.review_state.active_board = Some(target_board);
                        self.project_sync.review_state.active_revision_sha = Some(target_revision);
                        self.project_sync.review_state.summary = Some(*summary);
                        self.project_sync.review_state.notes = notes;
                        if let Some(rev) = reviews {
                            self.project_sync.review_state.approved_count = rev.approved;
                            self.project_sync.review_state.changes_requested_count =
                                rev.changes_requested;
                            self.project_sync.review_state.reviews = rev.reviews;
                        }
                        self.project_sync.review_state.docs = docs;
                        self.project_sync.review_state.publish_to_canvas();
                        if let Some(note_id) = self.project_sync.pending_note_focus.take() {
                            if !self
                                .project_sync
                                .review_state
                                .notes
                                .iter()
                                .any(|n| n.id == note_id)
                            {
                                self.say(
                                    Level::Warning,
                                    format!(
                                        "Review note #{note_id} could not be located on board '{}'.",
                                        self.project_workspace.active_board_id()
                                    ),
                                );
                            } else {
                                self.project_sync.review_state.selected_note_id = Some(note_id);
                                review_pins_ui::focus_canvas_note(note_id);
                            }
                        }
                    }
                }
                ReviewJobDone::LoadedDoc {
                    target_project,
                    target_board,
                    opening_epoch,
                    doc,
                } => {
                    if self.matches_active_sync_target(
                        &target_project,
                        &target_board,
                        opening_epoch,
                    ) {
                        self.project_sync.review_state.set_active_doc(doc);
                    }
                }
                ReviewJobDone::SavedDoc {
                    target_project,
                    target_board,
                    opening_epoch,
                    doc,
                } => {
                    if self.matches_active_sync_target(
                        &target_project,
                        &target_board,
                        opening_epoch,
                    ) {
                        self.project_sync.review_state.set_active_doc(doc);
                        self.project_sync.review_state.status_message =
                            Some("Research document saved.".into());
                        self.dispatch_review_action(ctx, ReviewAction::RefreshWorkspace);
                    }
                }
                ReviewJobDone::DeletedDoc {
                    target_project,
                    target_board,
                    opening_epoch,
                    slug,
                } => {
                    if self.matches_active_sync_target(
                        &target_project,
                        &target_board,
                        opening_epoch,
                    ) {
                        if self
                            .project_sync
                            .review_state
                            .active_doc
                            .as_ref()
                            .is_some_and(|d| d.slug == slug)
                        {
                            self.project_sync.review_state.active_doc = None;
                            self.project_sync.review_state.editing_doc = false;
                        }
                        self.project_sync.review_state.doc_conflict = None;
                        self.project_sync.review_state.status_message =
                            Some(format!("Deleted research document /{slug}."));
                        self.dispatch_review_action(ctx, ReviewAction::RefreshWorkspace);
                    }
                }
                ReviewJobDone::DocConflict {
                    target_project,
                    target_board,
                    opening_epoch,
                    kind,
                    slug,
                    message,
                } => {
                    if self.matches_active_sync_target(
                        &target_project,
                        &target_board,
                        opening_epoch,
                    ) {
                        // Keep the user's open draft and edit form completely intact (F1).
                        self.project_sync
                            .review_state
                            .set_doc_conflict(kind, slug, message);
                    }
                }
                ReviewJobDone::UploadedAsset {
                    target_project,
                    target_board,
                    opening_epoch,
                    slug,
                    filename,
                } => {
                    if self.matches_active_sync_target(
                        &target_project,
                        &target_board,
                        opening_epoch,
                    ) {
                        self.project_sync.review_state.status_message =
                            Some(format!("Attached {filename} to /{slug}."));
                        self.dispatch_review_action(ctx, ReviewAction::OpenDoc { slug });
                    }
                }
                ReviewJobDone::DownloadedAsset { filename, path } => {
                    self.project_sync.review_state.status_message =
                        Some(format!("Saved {filename} to {}.", path.display()));
                }
                ReviewJobDone::NoteCreated {
                    submission_id,
                    target_project,
                    target_board,
                    target_revision,
                    opening_epoch,
                    note_id,
                } => {
                    let _ = crate::spot_tool::acknowledge_team_note_submission(
                        submission_id,
                        Some(&target_board),
                        Some(target_revision),
                    );
                    if self.matches_active_sync_target(
                        &target_project,
                        &target_board,
                        opening_epoch,
                    ) {
                        if submission_id == 0 {
                            self.project_sync.review_state.new_note_body.clear();
                        }
                        self.project_sync.review_state.status_message =
                            Some(format!("Added review note #{note_id}."));
                        self.dispatch_review_action(ctx, ReviewAction::RefreshWorkspace);
                    }
                }
                ReviewJobDone::NoteFailed {
                    submission_id,
                    error,
                } => {
                    let _ =
                        crate::spot_tool::fail_team_note_submission(submission_id, error.clone());
                    self.project_sync.review_state.error_message = Some(error);
                }
                ReviewJobDone::Mutated {
                    target_project,
                    target_board,
                    opening_epoch,
                    message,
                } => {
                    if self.matches_active_sync_target(
                        &target_project,
                        &target_board,
                        opening_epoch,
                    ) {
                        self.project_sync.review_state.status_message = Some(message);
                        self.dispatch_review_action(ctx, ReviewAction::RefreshWorkspace);
                    }
                }
                ReviewJobDone::Failed {
                    target_project,
                    target_board,
                    opening_epoch,
                    error,
                } => {
                    if self.matches_active_sync_target(
                        &target_project,
                        &target_board,
                        opening_epoch,
                    ) {
                        self.project_sync.review_state.error_message = Some(error);
                    }
                }
            }
        }

        if let Some(rx) = &self.project_sync.program_job
            && let Ok(done) = rx.try_recv()
        {
            self.project_sync.program_job = None;
            let finished_ai_mode_save = self.project_sync.in_flight_ai_mode_save.take();
            match done {
                ProgramJobDone::LoadedOrgs {
                    orgs,
                    account_ai_prefs,
                    project_ai_prefs,
                } => {
                    self.project_sync.program_state.orgs = orgs;
                    if let Some(prefs) = account_ai_prefs {
                        if self
                            .project_sync
                            .program_state
                            .set_account_ai_policy(prefs.clone())
                        {
                            self.project_sync.committed_account_ai_mode = Some(prefs.ai_mode);
                            let effective_mode = match self.project_sync.queued_account_ai_mode {
                                Some(queued) if is_stricter_ai_mode(queued, prefs.ai_mode) => {
                                    queued
                                }
                                _ => prefs.ai_mode,
                            };
                            self.project_sync.program_state.account_ai_mode = effective_mode;
                            self.assistant.conversation.plan_locked_sovereign =
                                prefs.plan_locked_sovereign;
                            self.assistant.conversation.allowed_ai_modes =
                                prefs.allowed_modes.clone();
                            // The account's mode is the one the assistant's
                            // runs ask for (a plan lock makes it EU Sovereign).
                            self.assistant.conversation.ai_privacy_mode =
                                if prefs.plan_locked_sovereign {
                                    sparksmith_assist::model::AiPrivacyMode::EuSovereign
                                } else {
                                    model_ai_mode(effective_mode)
                                };
                            self.settings_window.ai.set_ai_preferences(Some(
                                sparksmith_assist::model::account::AccountAiPreferences {
                                    ai_mode: model_ai_mode(effective_mode),
                                    plan_locked_sovereign: prefs.plan_locked_sovereign,
                                    allowed_modes: prefs.allowed_modes,
                                },
                            ));
                        } else {
                            self.settings_window.ai.ai_preferences_unavailable();
                        }
                    } else {
                        self.project_sync.program_state.set_ai_policy_unavailable(
                            "Could not load AI routing policy from Sparksmith Hub.",
                        );
                        self.settings_window.ai.ai_preferences_unavailable();
                    }
                    self.project_sync.program_state.project_ai_prefs = project_ai_prefs;
                    self.sync_assistant_hub_policy();
                }
                ProgramJobDone::LoadedOrgDetail(detail) => {
                    self.project_sync.program_state.org_detail = Some(detail);
                }
                ProgramJobDone::LoadedProject { detail, bom } => {
                    self.project_sync.program_state.project_detail = Some(*detail);
                    self.project_sync.program_state.rolled_up_bom = bom;
                }
                ProgramJobDone::LoadedBom(bom) => {
                    self.project_sync.program_state.rolled_up_bom = Some(bom);
                }
                ProgramJobDone::ExportedBomCsv(path) => {
                    self.project_sync.program_state.status_message =
                        Some(format!("Exported rolled-up BOM CSV to {}.", path.display()));
                }
                ProgramJobDone::UpdatedAccountAiPrefs(prefs) => {
                    if self
                        .project_sync
                        .program_state
                        .set_account_ai_policy(prefs.clone())
                    {
                        self.project_sync.committed_account_ai_mode = Some(prefs.ai_mode);
                        self.assistant.conversation.plan_locked_sovereign =
                            prefs.plan_locked_sovereign;
                        self.assistant.conversation.allowed_ai_modes = prefs.allowed_modes.clone();
                        self.assistant.conversation.ai_privacy_mode = if prefs.plan_locked_sovereign
                        {
                            sparksmith_assist::model::AiPrivacyMode::EuSovereign
                        } else {
                            model_ai_mode(prefs.ai_mode)
                        };
                        self.assistant.conversation.served_ai_mode = None;
                        self.settings_window.ai.set_ai_preferences(Some(
                            sparksmith_assist::model::account::AccountAiPreferences {
                                ai_mode: model_ai_mode(prefs.ai_mode),
                                plan_locked_sovereign: prefs.plan_locked_sovereign,
                                allowed_modes: prefs.allowed_modes,
                            },
                        ));
                        self.sync_assistant_hub_policy();
                        self.project_sync.program_state.status_message = Some(format!(
                            "AI privacy mode set to {}.",
                            prefs.ai_mode.display_label()
                        ));
                    } else {
                        self.settings_window.ai.ai_preferences_unavailable();
                    }
                }
                ProgramJobDone::UpdatedProjectAiPrefs(prefs) => {
                    self.project_sync.program_state.project_ai_prefs = Some(prefs);
                    self.sync_assistant_hub_policy();
                    self.project_sync.program_state.status_message =
                        Some("Project AI privacy preference updated.".into());
                }
                ProgramJobDone::Failed(why) => {
                    if finished_ai_mode_save.is_some() {
                        let committed = self
                            .project_sync
                            .committed_account_ai_mode
                            .unwrap_or(AiPrivacyMode::EuHybrid);
                        let restored = if self.project_sync.program_state.plan_locked_sovereign {
                            AiPrivacyMode::EuSovereign
                        } else {
                            committed
                        };
                        self.project_sync.program_state.account_ai_mode = restored;
                        self.assistant.conversation.ai_privacy_mode = model_ai_mode(restored);
                        self.assistant.conversation.served_ai_mode = None;
                        self.settings_window.ai.restore_ai_mode_after_error(
                            model_ai_mode(restored),
                            format!("Could not save AI mode: {why}"),
                        );
                        self.sync_assistant_hub_policy();
                    } else {
                        self.project_sync
                            .program_state
                            .set_ai_policy_unavailable(why.clone());
                        self.settings_window.ai.ai_preferences_unavailable();
                    }
                    self.project_sync.program_state.error_message = Some(why);
                }
            }
            if self.project_sync.program_job.is_none()
                && let Some(queued_mode) = self.project_sync.queued_account_ai_mode.take()
            {
                self.dispatch_program_action(ctx, ProgramHubAction::SetAccountAiMode(queued_mode));
            }
        }
    }

    /// Ask the Hub for the account's AI mode preferences when Settings ›
    /// AI mode wants them (signed in, not yet known) and no Hub program job
    /// is running. Tests reach no Hub: they hand the page its preferences.
    pub(super) fn ask_account_ai_preferences(&mut self, ctx: &egui::Context) {
        if cfg!(test) || self.project_sync.program_job.is_some() {
            return;
        }
        if self.settings_window.ai.wants_ai_preferences() {
            self.dispatch_program_action(ctx, ProgramHubAction::RefreshOrgs);
        }
    }

    /// Top-bar collaborator presence pill bar (silent when offline).
    pub(super) fn collab_presence_bar(&mut self, ui: &mut egui::Ui) {
        let action = collab_ui::show_top_bar_presence(
            ui,
            &self.project_sync.coop.status,
            &self.project_sync.coop.peers,
            &self.project_sync.coop.local_session_id,
            self.project_sync.coop.invite_url.as_deref(),
        );
        match action {
            TopBarCollabAction::None => {}
            TopBarCollabAction::CopyInviteLink => {
                let ctx = ui.ctx().clone();
                self.copy_coop_invite_link(&ctx);
            }
            TopBarCollabAction::LeaveRoom => {
                self.leave_coop_room();
            }
            TopBarCollabAction::OpenRoomPanel => {
                let ctx = ui.ctx().clone();
                self.open_project_sync(&ctx);
            }
        }
    }

    /// Copy the active Co-op Room invite link to the clipboard.
    pub(super) fn copy_coop_invite_link(&mut self, ctx: &egui::Context) {
        if let Some(url) = self.project_sync.coop.invite_url.clone() {
            ctx.copy_text(url.clone());
            self.project_sync.coop.note = Some("Copied invite link to clipboard.".into());
            self.say(Level::Ok, "Copied Co-op Room invite link");
        }
    }

    /// Leave any active Co-op Room cleanly and clear canvas presence overlays.
    pub(super) fn leave_coop_room(&mut self) {
        let was_active = !matches!(self.project_sync.coop.status, LiveSessionStatus::Offline);
        self.project_sync.coop.reset();
        if was_active {
            self.say(Level::Info, "Left Co-op Room");
        }
    }

    /// Immediately disconnect any active or connecting Co-op Room when E2EE is
    /// enabled on the project so zero subsequent plaintext operations can be
    /// transmitted.
    fn enforce_e2ee_coop_disconnect(&mut self) {
        if !self.project_sync.is_e2ee_active() {
            return;
        }
        let was_open_or_connecting = self.project_sync.coop.handle.is_some()
            || self.project_sync.coop.connecting.is_some()
            || !matches!(self.project_sync.coop.status, LiveSessionStatus::Offline);
        if was_open_or_connecting {
            self.leave_coop_room();
            self.project_sync.coop.error = Some(E2EE_COLLAB_UNSUPPORTED_MESSAGE.into());
        }
    }

    /// Whether a Co-op Room is currently connected or connecting.
    pub(super) fn is_coop_room_active(&self) -> bool {
        self.project_sync.coop.is_active_or_connecting()
    }

    /// Snapshot the current `(project_epoch, project, board_id, engine_generation,
    /// base_revision)` binding for Co-op room isolation.
    fn current_coop_binding(
        &self,
        project: SyncProjectRef,
        board_id: SyncBoardSlug,
        base_revision: SyncHash,
    ) -> CoopBoardBinding {
        CoopBoardBinding {
            project_epoch: self.project_sync.project_epoch,
            project,
            board_id,
            engine_generation: self.engine.opening(),
            base_revision,
        }
    }

    /// Whether `binding` still matches the currently visible board, document
    /// opening, project epoch, and synced project identity.
    fn coop_binding_matches_current(&self, binding: &CoopBoardBinding) -> bool {
        binding.project_epoch == self.project_sync.project_epoch
            && binding.engine_generation == self.engine.opening()
            && self.project_workspace.active_board_id() == binding.board_id.as_str()
            && self
                .project_sync
                .record
                .as_ref()
                .is_some_and(|r| r.project == binding.project)
    }

    /// Attach a channel-backed Co-op Room handle bound to the current board for
    /// deterministic desktop regression tests.
    #[cfg(test)]
    pub(super) fn attach_test_coop_room(
        &mut self,
        handle: CollabSessionHandle,
        project: SyncProjectRef,
        board: SyncBoardSlug,
        base_revision: SyncHash,
    ) {
        self.project_sync.coop.reset();
        let binding = self.current_coop_binding(project, board, base_revision);
        let (tx, rx) = mpsc::channel();
        self.project_sync.coop.busy = true;
        self.project_sync.coop.pending_binding = Some(binding.clone());
        self.project_sync.coop.connecting = Some(rx);
        let _ = tx.send(CoopConnectResult::Connected {
            handle: Box::new(handle),
            invite_url: "sparksmith://open/project/test/test?room=test".into(),
            binding,
        });
    }

    /// Leave any active Co-op Room and cancel any pending join when switching
    /// boards or documents so delayed joins and remote ops for the previous
    /// board can NEVER mutate the newly active board.
    pub(super) fn leave_or_cancel_coop_for_board_switch(&mut self, reason: Option<&str>) {
        let was_active = self.project_sync.coop.is_active_or_connecting();
        self.project_sync.coop.reset();
        if was_active && let Some(msg) = reason {
            self.project_sync.coop.note = Some(msg.to_owned());
            self.say(Level::Info, msg.to_owned());
        }
    }

    /// Verify any active or pending Co-op Room still matches the current board
    /// and document opening; if not, disconnect/cancel it immediately and
    /// return `false`.
    fn ensure_coop_binding_current(&mut self) -> bool {
        if let Some(binding) = self.project_sync.coop.active_binding.clone()
            && !self.coop_binding_matches_current(&binding)
        {
            self.leave_or_cancel_coop_for_board_switch(Some(
                "Disconnected stale Co-op Room after switching boards or documents.",
            ));
            return false;
        }
        if let Some(binding) = self.project_sync.coop.pending_binding.clone()
            && !self.coop_binding_matches_current(&binding)
        {
            self.leave_or_cancel_coop_for_board_switch(Some(
                "Cancelled pending Co-op Room join after switching boards or documents.",
            ));
            return false;
        }
        true
    }

    /// Record the new `Engine::opening()` after the Co-op reconciler itself
    /// replaces `self.engine`'s document so self-updates stay bound to the
    /// active board without falsely triggering an external document switch.
    pub(super) fn note_coop_engine_sync(&mut self) {
        let opening = self.engine.opening();
        self.opening = opening;
        self.project_sync.last_observed_opening = opening;
        if let Some(binding) = self.project_sync.coop.active_binding.as_mut() {
            binding.engine_generation = opening;
        }
        if self.live.is_on() {
            let host = self.host_file();
            let (_, engine, live_mcp) = self.window_for_live(None);
            live_mcp.session_observe_live(engine, &host);
        }
    }

    /// Start or join a Co-op Room off the UI thread via [`CollabSessionHandle`]
    /// (C1: live WebSocket frame relay bridged directly onto the visible `Engine`).
    fn start_coop_room(&mut self, ctx: &egui::Context) {
        self.start_coop_room_for(ctx, None);
    }

    fn start_coop_room_for(&mut self, ctx: &egui::Context, expected_room_id: Option<String>) {
        if self.project_sync.is_e2ee_active() {
            self.leave_coop_room();
            self.project_sync.coop.error = Some(E2EE_COLLAB_UNSUPPORTED_MESSAGE.into());
            return;
        }
        if self.project_sync.coop.busy {
            return;
        }
        let Some(rec) = self.project_sync.record.clone() else {
            self.project_sync.coop.error =
                Some("Sync this project once before joining a Co-op Room.".into());
            return;
        };
        let board_slug = match self.active_sync_board_slug() {
            Ok(b) => b,
            Err(msg) => {
                self.project_sync.coop.error = Some(msg);
                return;
            }
        };
        let Some(base_sha) = rec.parent_for_board(&board_slug) else {
            self.project_sync.coop.error = Some(format!(
                "Sync board '{}' once before joining a Co-op Room.",
                board_slug.as_str()
            ));
            return;
        };
        // `SYNC-04`: verify the currently open board's canonical hash matches
        // the synced `base_sha` before connecting so peers can never diverge silently.
        let actual_sha = match canonical_board_hash(&self.engine.to_file(), &board_slug) {
            Ok(sha) => sha,
            Err(msg) => {
                self.project_sync.coop.error = Some(msg);
                return;
            }
        };
        if actual_sha != base_sha {
            let actual_short = &actual_sha.to_string()[..8];
            let base_short = &base_sha.to_string()[..8];
            let msg = format!(
                "Local board '{}' ({actual_short}) differs from the synced Co-op base revision ({base_short}). Sync your changes or Resync from Hub to open the base revision before joining a Co-op Room.",
                board_slug.as_str()
            );
            self.project_sync.coop.error = Some(msg.clone());
            self.project_sync.coop.resync_banner = Some(msg.clone());
            self.say(Level::Warning, msg);
            return;
        }
        let client_name = self
            .signed_in_handle()
            .unwrap_or_else(|| "desktop".to_owned());
        let invite_token = {
            let trimmed = self.project_sync.coop.invite_token.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(CollabToken(trimmed.to_owned()))
            }
        };
        let join_req = CollabJoinRequest {
            base_revision: Some(base_sha),
            room_id: expected_room_id,
            invite_token,
            client_name,
        };
        #[cfg(test)]
        {
            self.project_sync.last_coop_join_request = Some(join_req.clone());
            if self.project_sync.is_test_offline_override() {
                return;
            }
        }
        let binding = self.current_coop_binding(rec.project.clone(), board_slug.clone(), base_sha);
        let registry_url = self.sources.registry_setting().url;
        let (tx, rx) = mpsc::channel::<CoopConnectResult>();
        let wake = ctx.clone();

        self.project_sync.coop.reset();
        self.project_sync.coop.busy = true;
        self.project_sync.coop.pending_binding = Some(binding.clone());
        self.project_sync.coop.connecting = Some(rx);

        let spawned = std::thread::Builder::new()
            .name("sparksmith-collab-connect".into())
            .spawn(move || {
                let http = match CollabHttpClient::from_keychain(&registry_url) {
                    Ok(c) => c,
                    Err(err) => {
                        let _ = tx.send(CoopConnectResult::Failed {
                            binding,
                            message: err.to_string(),
                        });
                        wake.request_repaint();
                        return;
                    }
                };
                match CollabSessionHandle::connect(http, rec.project.clone(), board_slug, join_req)
                {
                    Ok(handle) => {
                        let invite_url =
                            format_coop_invite_url(&rec.project, handle.room_id(), handle.board());
                        let _ = tx.send(CoopConnectResult::Connected {
                            handle: Box::new(handle),
                            invite_url,
                            binding,
                        });
                    }
                    Err(CollabError::PlanRequired { message }) => {
                        let _ = tx.send(CoopConnectResult::PlanRequired { binding, message });
                    }
                    Err(CollabError::E2eeUnsupported { message }) => {
                        let _ = tx.send(CoopConnectResult::E2eeUnsupported { binding, message });
                    }
                    Err(CollabError::ResyncRequired { message }) => {
                        let _ = tx.send(CoopConnectResult::ResyncRequired { binding, message });
                    }
                    Err(err) => {
                        let _ = tx.send(CoopConnectResult::Failed {
                            binding,
                            message: err.to_string(),
                        });
                    }
                }
                wake.request_repaint();
            });

        if let Err(err) = spawned {
            self.project_sync.coop.busy = false;
            self.project_sync.coop.pending_binding = None;
            self.project_sync.coop.connecting = None;
            self.project_sync.coop.error =
                Some(format!("Could not start Co-op Room connection: {err}"));
        }
    }

    fn coop_evaluators() -> sparksmith_core::Evaluators<'static> {
        sparksmith_core::Evaluators {
            footprint: Some(&sparksmith_solidcraft::footprint::SketchEvaluator),
            board: crate::pcb_editor::board_shape::host_evaluator(),
        }
    }

    fn coop_unix_now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }

    fn pause_coop_for_resync(&mut self, banner: String) {
        self.project_sync.coop.reset();
        self.project_sync.coop.error = Some(banner.clone());
        self.project_sync.coop.resync_banner = Some(banner.clone());
        self.say(Level::Warning, banner);
    }

    fn handle_coop_error(&mut self, err: &CollabError) {
        match err {
            CollabError::E2eeUnsupported { message } => {
                self.project_sync.e2ee_enabled = true;
                if let Some(rec) = &mut self.project_sync.record {
                    rec.e2ee_enabled = true;
                }
                self.leave_coop_room();
                self.project_sync.coop.error = Some(message.clone());
            }
            CollabError::Conflict { message } | CollabError::ResyncRequired { message } => {
                let banner = format_resync_required_message(message);
                self.pause_coop_for_resync(banner);
            }
            CollabError::ReadOnly { message } => {
                self.project_sync.coop.error = Some(message.clone());
                self.say(Level::Warning, message.clone());
            }
            CollabError::Core(_) => {}
            other => {
                self.project_sync.coop.error = Some(other.to_string());
            }
        }
    }

    fn sync_coop_status_counters(&mut self) {
        let pending = self
            .project_sync
            .coop
            .reconciler
            .as_ref()
            .map_or(0, CollabReconciler::provisional_count);
        let applied = self
            .project_sync
            .coop
            .reconciler
            .as_ref()
            .map(CollabReconciler::applied_server_seq)
            .or_else(|| {
                self.project_sync
                    .coop
                    .handle
                    .as_ref()
                    .map(CollabSessionHandle::applied_server_seq)
            })
            .unwrap_or(0);
        if let LiveSessionStatus::Connected {
            pending_ops,
            server_seq,
            ..
        } = &mut self.project_sync.coop.status
        {
            *pending_ops = pending;
            *server_seq = applied;
        }
    }

    /// 1-click **"Resync from Hub"** recovery action triggered from the
    /// conflict / resync recovery banner after lag overflow, journal
    /// truncation (`COLLAB_RESYNC_REQUIRED`), sequence gap, or unresolvable
    /// provisional conflict.
    pub(super) fn resync_coop_from_hub(&mut self, ctx: &egui::Context) {
        let Some(rec) = self.project_sync.record.clone() else {
            self.project_sync.coop.error =
                Some("Sync this project once before resyncing from Sparksmith Hub.".into());
            return;
        };
        #[cfg(test)]
        if self.project_sync.is_test_offline_override() {
            self.project_sync.coop.pending_resync_pull = true;
            self.project_sync.coop.note =
                Some("Resyncing latest verified revision from Sparksmith Hub…".into());
            return;
        }
        if let (Some(latest), Some(path)) = (
            self.project_sync.revisions.first().cloned(),
            self.files.path().map(std::path::Path::to_path_buf),
        ) {
            let env = latest.revision.project_e2ee().cloned();
            self.project_sync.coop.note =
                Some("Resyncing latest verified revision from Sparksmith Hub…".into());
            self.start_sync_restore(ctx, rec.project, latest.revision.sha256, env, path);
        } else {
            self.project_sync.coop.pending_resync_pull = true;
            self.project_sync.coop.note =
                Some("Fetching latest revision list from Sparksmith Hub…".into());
            self.start_sync_refresh(ctx, rec);
        }
    }

    /// Single authoritative engine entry point for live Co-op local edits,
    /// automated/AI edits, and asset-bearing operations. Enforces E2EE refusal,
    /// read-only viewer role, off-thread CAS asset upload queuing, provisional
    /// op queuing, and exact leased ID alignment on `self.engine`.
    pub(super) fn coop_apply_local_op(
        &mut self,
        operation: sparksmith_core::Operation,
    ) -> Result<sparksmith_core::Outcome, CollabError> {
        if self.project_sync.is_e2ee_active() {
            self.enforce_e2ee_coop_disconnect();
            return Err(CollabError::E2eeUnsupported {
                message: E2EE_COLLAB_UNSUPPORTED_MESSAGE.into(),
            });
        }
        let _ = self.ensure_coop_binding_current();
        let evaluators = Self::coop_evaluators();
        if self.project_sync.coop.handle.is_none() {
            let rev = self.engine.revision();
            let outcome = self
                .engine
                .apply_hosted(rev, operation, evaluators)
                .map_err(CollabError::Core)?;
            self.files.observe(&self.engine, self.now);
            return Ok(outcome);
        }

        let now_unix = Self::coop_unix_now();
        let result = {
            let Some(handle) = self.project_sync.coop.handle.as_ref() else {
                return Err(CollabError::Offline(
                    "Co-op Room handle is not connected".into(),
                ));
            };
            let Some(reconciler) = self.project_sync.coop.reconciler.as_mut() else {
                return Err(CollabError::Offline(
                    "Co-op Room reconciler is not initialized".into(),
                ));
            };
            reconciler.apply_local_and_broadcast(
                handle,
                &mut self.engine,
                operation,
                &[],
                now_unix,
                evaluators,
            )
        };
        match result {
            Ok(outcome) => {
                self.note_coop_engine_sync();
                self.project_workspace.observe_active(&self.engine);
                self.files.observe(&self.engine, self.now);
                self.sync_coop_status_counters();
                Ok(outcome)
            }
            Err(err) => {
                // On ANY refused/failed edit (Viewer, asset upload failure, room
                // dispatch denial, E2EE, resync required), restore `self.engine`
                // to the reconciler's authoritative view BEFORE handling error
                // state so local documents are NEVER left mutated by a refused op.
                if let Some(reconciler) = self.project_sync.coop.reconciler.as_mut() {
                    let _ = reconciler.enforce_view_on_engine(&mut self.engine);
                    self.note_coop_engine_sync();
                    self.project_workspace.observe_active(&self.engine);
                    self.files.observe(&self.engine, self.now);
                }
                self.handle_coop_error(&err);
                Err(err)
            }
        }
    }

    /// Route an automated/AI edit batch through the exact same authoritative
    /// [`Self::coop_apply_local_op`] engine path, validating EVERY operation
    /// sequentially on a forked `Engine` BEFORE broadcasting ANY operation to
    /// the Co-op Room so a mid-batch failure never broadcasts partial ops (`AUI-7`).
    pub(super) fn coop_apply_automated_ops(
        &mut self,
        operations: Vec<sparksmith_core::Operation>,
    ) -> Result<Vec<sparksmith_core::Outcome>, CollabError> {
        if self.project_sync.is_e2ee_active() {
            self.enforce_e2ee_coop_disconnect();
            return Err(CollabError::E2eeUnsupported {
                message: E2EE_COLLAB_UNSUPPORTED_MESSAGE.into(),
            });
        }
        let _ = self.ensure_coop_binding_current();
        if operations.is_empty() {
            return Ok(Vec::new());
        }
        let evaluators = Self::coop_evaluators();
        if let Some(handle) = self.project_sync.coop.handle.as_ref() {
            if !handle.role().can_edit() {
                let err = CollabError::ReadOnly {
                    message: "Viewers have read-only access in this Co-op Room.".into(),
                };
                self.handle_coop_error(&err);
                return Err(err);
            }
            if !self.project_sync.coop.is_editing_live() {
                let err = CollabError::Offline(
                    "Co-op Room is paused or not live; batch was not applied.".into(),
                );
                self.handle_coop_error(&err);
                return Err(err);
            }
        }
        // Atomic fork preflight: validate EVERY operation in order against a
        // fork of `self.engine` before mutating the room or broadcasting ANY op.
        let mut fork = self.engine.fork();
        for op in &operations {
            let mut candidate = op.clone();
            if let sparksmith_core::Operation::Update(update) = &mut candidate {
                if !fork.still_at(update.expected_revision) {
                    return Err(CollabError::Core(sparksmith_core::Error::Stale {
                        expected: update.expected_revision,
                        actual: fork.revision(),
                    }));
                }
                update.expected_revision = fork.revision();
            }
            let rev = fork.revision();
            fork.apply_hosted(rev, candidate, evaluators)
                .map_err(CollabError::Core)?;
        }
        if self.project_sync.coop.handle.is_none() {
            let rev = self.engine.revision();
            let outcomes = self
                .engine
                .apply_all_hosted(rev, operations, evaluators)
                .map_err(CollabError::Core)?;
            self.project_workspace.observe_active(&self.engine);
            self.files.observe(&self.engine, self.now);
            return Ok(outcomes);
        }
        let mut outcomes = Vec::with_capacity(operations.len());
        for op in operations {
            outcomes.push(self.coop_apply_local_op(op)?);
        }
        Ok(outcomes)
    }

    /// Per-user compensating undo routed through the authoritative
    /// [`CollabReconciler`] engine path without clobbering concurrent peer edits.
    pub(super) fn coop_undo_local(&mut self) -> Result<usize, CollabError> {
        if self.project_sync.is_e2ee_active() {
            self.enforce_e2ee_coop_disconnect();
            return Err(CollabError::E2eeUnsupported {
                message: E2EE_COLLAB_UNSUPPORTED_MESSAGE.into(),
            });
        }
        if !self.ensure_coop_binding_current() {
            return Err(CollabError::Offline(
                "Not connected to a live Co-op Room on the active board".into(),
            ));
        }
        let evaluators = Self::coop_evaluators();
        let now_unix = Self::coop_unix_now();
        let result = {
            let Some(handle) = self.project_sync.coop.handle.as_ref() else {
                return Err(CollabError::Offline(
                    "Not connected to a live Co-op Room".into(),
                ));
            };
            let Some(reconciler) = self.project_sync.coop.reconciler.as_mut() else {
                return Err(CollabError::Offline(
                    "Co-op Room reconciler is not initialized".into(),
                ));
            };
            reconciler.undo_local_and_broadcast(handle, &mut self.engine, now_unix, evaluators)
        };
        match result {
            Ok(count) => {
                self.note_coop_engine_sync();
                self.project_workspace.observe_active(&self.engine);
                self.files.observe(&self.engine, self.now);
                self.sync_coop_status_counters();
                Ok(count)
            }
            Err(err) => {
                if let Some(reconciler) = self.project_sync.coop.reconciler.as_mut() {
                    let _ = reconciler.enforce_view_on_engine(&mut self.engine);
                    self.note_coop_engine_sync();
                    self.project_workspace.observe_active(&self.engine);
                    self.files.observe(&self.engine, self.now);
                }
                self.handle_coop_error(&err);
                Err(err)
            }
        }
    }

    /// Per-user compensating redo routed through the authoritative
    /// [`CollabReconciler`] engine path.
    pub(super) fn coop_redo_local(&mut self) -> Result<usize, CollabError> {
        if self.project_sync.is_e2ee_active() {
            self.enforce_e2ee_coop_disconnect();
            return Err(CollabError::E2eeUnsupported {
                message: E2EE_COLLAB_UNSUPPORTED_MESSAGE.into(),
            });
        }
        if !self.ensure_coop_binding_current() {
            return Err(CollabError::Offline(
                "Not connected to a live Co-op Room on the active board".into(),
            ));
        }
        let evaluators = Self::coop_evaluators();
        let now_unix = Self::coop_unix_now();
        let result = {
            let Some(handle) = self.project_sync.coop.handle.as_ref() else {
                return Err(CollabError::Offline(
                    "Not connected to a live Co-op Room".into(),
                ));
            };
            let Some(reconciler) = self.project_sync.coop.reconciler.as_mut() else {
                return Err(CollabError::Offline(
                    "Co-op Room reconciler is not initialized".into(),
                ));
            };
            reconciler.redo_local_and_broadcast(handle, &mut self.engine, now_unix, evaluators)
        };
        match result {
            Ok(count) => {
                self.note_coop_engine_sync();
                self.project_workspace.observe_active(&self.engine);
                self.files.observe(&self.engine, self.now);
                self.sync_coop_status_counters();
                Ok(count)
            }
            Err(err) => {
                if let Some(reconciler) = self.project_sync.coop.reconciler.as_mut() {
                    let _ = reconciler.enforce_view_on_engine(&mut self.engine);
                    self.note_coop_engine_sync();
                    self.project_workspace.observe_active(&self.engine);
                    self.files.observe(&self.engine, self.now);
                }
                self.handle_coop_error(&err);
                Err(err)
            }
        }
    }

    /// Poll non-blocking Co-op Room connection, ordered server op stream
    /// reconciliation (with deterministic provisional rollback & rebase), and
    /// presence/lifecycle events.
    fn poll_coop_room(&mut self, ctx: &egui::Context) {
        if self.project_sync.is_e2ee_active() {
            self.enforce_e2ee_coop_disconnect();
            return;
        }
        if !self.ensure_coop_binding_current() {
            return;
        }
        if let Some(rx) = &self.project_sync.coop.connecting {
            match rx.try_recv() {
                Ok(CoopConnectResult::Connected {
                    handle,
                    invite_url,
                    binding,
                }) => {
                    self.project_sync.coop.connecting = None;
                    self.project_sync.coop.pending_binding = None;
                    self.project_sync.coop.busy = false;
                    // Reject delayed join whose `(project_epoch, board_id, engine_generation)`
                    // no longer matches the active board: disconnect cleanly without touching `self.engine`!
                    if !self.coop_binding_matches_current(&binding)
                        || handle.board() != &binding.board_id
                    {
                        handle.disconnect();
                        return;
                    }
                    // `SYNC-04`: verify the room's base revision matches the open board's base revision.
                    if handle.base_revision() != binding.base_revision {
                        let local_short = &binding.base_revision.to_string()[..8];
                        let room_short = &handle.base_revision().to_string()[..8];
                        handle.disconnect();
                        let banner = format!(
                            "Co-op Room is anchored on revision {room_short}, while your open board is at {local_short}. Resync from Hub to open the room's base revision before joining."
                        );
                        self.pause_coop_for_resync(banner);
                        return;
                    }
                    self.project_sync.coop.error = None;
                    self.project_sync.coop.resync_banner = None;
                    let reconciler = CollabReconciler::from_handle(&handle, &self.engine);
                    let room_id = handle.room_id().to_owned();
                    let session_id = handle.session_id().to_owned();
                    let role = handle.role();
                    let server_seq = reconciler.applied_server_seq();
                    let peers: Vec<CollabPresence> = handle.peers().into_values().collect();
                    let peer_count = peers.len().max(1);
                    self.project_sync.coop.local_session_id = session_id;
                    self.project_sync.coop.peers = peers;
                    self.project_sync.coop.invite_url = Some(invite_url);
                    self.project_sync.coop.status = LiveSessionStatus::Connected {
                        room_id,
                        role,
                        peer_count,
                        pending_ops: 0,
                        server_seq,
                    };
                    self.project_sync.coop.active_binding = Some(binding);
                    self.project_sync.coop.handle = Some(*handle);
                    self.project_sync.coop.reconciler = Some(reconciler);
                    self.project_sync.coop.sync_canvas();
                    self.say(Level::Ok, "Joined Co-op Room");
                }
                Ok(CoopConnectResult::PlanRequired { binding, message }) => {
                    self.project_sync.coop.connecting = None;
                    self.project_sync.coop.pending_binding = None;
                    self.project_sync.coop.busy = false;
                    if self.coop_binding_matches_current(&binding) {
                        self.project_sync.coop.status = LiveSessionStatus::PlanNotice { message };
                        self.project_sync.coop.sync_canvas();
                    }
                }
                Ok(CoopConnectResult::E2eeUnsupported { binding, message }) => {
                    if self.coop_binding_matches_current(&binding) {
                        self.project_sync.e2ee_enabled = true;
                        if let Some(rec) = &mut self.project_sync.record {
                            rec.e2ee_enabled = true;
                        }
                        self.project_sync.coop.reset();
                        self.project_sync.coop.error = Some(message);
                    } else {
                        self.project_sync.coop.connecting = None;
                        self.project_sync.coop.pending_binding = None;
                        self.project_sync.coop.busy = false;
                    }
                }
                Ok(CoopConnectResult::ResyncRequired { binding, message }) => {
                    if self.coop_binding_matches_current(&binding) {
                        let banner = format_resync_required_message(&message);
                        self.pause_coop_for_resync(banner);
                    } else {
                        self.project_sync.coop.connecting = None;
                        self.project_sync.coop.pending_binding = None;
                        self.project_sync.coop.busy = false;
                    }
                }
                Ok(CoopConnectResult::Failed { binding, message }) => {
                    if self.coop_binding_matches_current(&binding) {
                        self.project_sync.coop.reset();
                        self.project_sync.coop.error = Some(message);
                    } else {
                        self.project_sync.coop.connecting = None;
                        self.project_sync.coop.pending_binding = None;
                        self.project_sync.coop.busy = false;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.project_sync.coop.connecting = None;
                    self.project_sync.coop.pending_binding = None;
                    self.project_sync.coop.busy = false;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        let (
            ordered_ops,
            events,
            latest_peers,
            handle_e2ee_revoked,
            handle_resync_required,
            handle_resync_message,
            handle_disconnected,
            is_read_only_viewer,
        ) = {
            let Some(handle) = &self.project_sync.coop.handle else {
                return;
            };
            let ops = handle.poll_reconcile_stream();
            let evts = handle.poll_events();
            let peers = handle.peers().into_values().collect::<Vec<_>>();
            let e2ee_revoked = handle.is_e2ee_revoked();
            let resync_required = handle.is_resync_required();
            let resync_message = handle.resync_required_message();
            let disconnected = handle.is_disconnected();
            let read_only = !handle.role().can_edit();
            (
                ops,
                evts,
                peers,
                e2ee_revoked,
                resync_required,
                resync_message,
                disconnected,
                read_only,
            )
        };

        // Keep polling smoothly while connected to a live room.
        ctx.request_repaint_after(std::time::Duration::from_millis(50));

        // Enforce read-only Viewer ceiling: if a local edit shortcut mutated
        // `self.engine` while connected as a Viewer, restore the authoritative
        // room view immediately and surface a clear read-only notice.
        if is_read_only_viewer
            && let Some(reconciler) = self.project_sync.coop.reconciler.as_mut()
            && self.engine.revision() != reconciler.last_synced_engine_revision()
        {
            let _ = reconciler.enforce_view_on_engine(&mut self.engine);
            self.note_coop_engine_sync();
            let notice = "Read-only Viewer: local edits are disabled during a live Co-op session."
                .to_owned();
            self.project_sync.coop.error = Some(notice.clone());
            self.say(Level::Warning, notice);
        }

        // Deterministically reconcile ordered server ops (remote ops + local
        // echoes) via `CollabReconciler`, advancing `applied_server_seq` ONLY
        // after `Engine::apply` succeeds and halting fail-closed on any gap,
        // apply failure, or unresolvable provisional conflict.
        let mut applied_any = false;
        let mut resync_reason: Option<String> = None;
        if !ordered_ops.is_empty() && !handle_resync_required && !handle_e2ee_revoked {
            let evaluators = Self::coop_evaluators();
            if let (Some(handle), Some(reconciler)) = (
                self.project_sync.coop.handle.as_ref(),
                self.project_sync.coop.reconciler.as_mut(),
            ) {
                let outcome =
                    reconciler.reconcile_stream(handle, &mut self.engine, ordered_ops, evaluators);
                if outcome.engine_updated {
                    applied_any = true;
                    self.note_coop_engine_sync();
                    self.project_workspace.observe_active(&self.engine);
                    self.files.observe(&self.engine, self.now);
                } else if outcome.confirmed_local_ops > 0 {
                    applied_any = true;
                }
                if let Some(banner) = outcome.conflict_banner.or(outcome.resync_banner) {
                    resync_reason = Some(banner);
                }
            }
        }

        let mut closed_reason: Option<Option<String>> = None;
        let mut e2ee_discovered = handle_e2ee_revoked;
        let mut updated = applied_any;
        for event in events {
            match event {
                CollabEvent::PresenceUpdated(_)
                | CollabEvent::PeerLeft { .. }
                | CollabEvent::OpApplied(_)
                | CollabEvent::RemoteOp(_) => {
                    updated = true;
                }
                CollabEvent::LeaseRenewed(_) => {}
                CollabEvent::Conflict { message, .. } | CollabEvent::ResyncRequired { message } => {
                    if resync_reason.is_none() {
                        resync_reason = Some(format_resync_required_message(&message));
                    }
                }
                CollabEvent::ServerError { code, message } => {
                    if code == sparksmith_hub_contract::status::codes::E2EE_COLLAB_UNSUPPORTED {
                        e2ee_discovered = true;
                        closed_reason = Some(Some(message));
                    } else if code == sparksmith_hub_contract::status::codes::COLLAB_RESYNC_REQUIRED
                    {
                        if resync_reason.is_none() {
                            resync_reason = Some(format_resync_required_message(&message));
                        }
                    } else {
                        self.project_sync.coop.error = Some(format!("{code}: {message}"));
                    }
                }
                CollabEvent::Closed { code, reason } => {
                    let lower = reason.to_ascii_lowercase();
                    if lower
                        .contains(sparksmith_hub_contract::status::codes::COLLAB_RESYNC_REQUIRED)
                        || lower.contains("out of sync")
                        || (code == 1008 && lower.contains("resync"))
                    {
                        if resync_reason.is_none() {
                            resync_reason = Some(format_resync_required_message(&reason));
                        }
                    } else if lower
                        .contains(sparksmith_hub_contract::status::codes::E2EE_COLLAB_UNSUPPORTED)
                        || (code == 1008 && (lower.contains("e2ee") || lower.contains("encrypt")))
                    {
                        e2ee_discovered = true;
                    }
                    closed_reason = Some((!reason.is_empty()).then_some(reason));
                }
            }
        }

        if resync_reason.is_none() && handle_resync_required {
            resync_reason = Some(
                handle_resync_message.unwrap_or_else(|| COLLAB_RESYNC_REQUIRED_MESSAGE.to_owned()),
            );
        }

        if let Some(resync_msg) = resync_reason {
            self.pause_coop_for_resync(resync_msg);
            return;
        }

        if handle_disconnected && closed_reason.is_none() {
            closed_reason = Some(None);
        }

        if let Some(reason) = closed_reason {
            if e2ee_discovered {
                self.project_sync.e2ee_enabled = true;
                if let Some(rec) = &mut self.project_sync.record {
                    rec.e2ee_enabled = true;
                }
            }
            self.project_sync.coop.reset();
            if let Some(msg) = reason {
                self.project_sync.coop.error = Some(msg);
            } else if e2ee_discovered {
                self.project_sync.coop.error = Some(E2EE_COLLAB_UNSUPPORTED_MESSAGE.into());
            }
            return;
        }

        let latest_seq = self
            .project_sync
            .coop
            .reconciler
            .as_ref()
            .map(CollabReconciler::applied_server_seq)
            .or_else(|| {
                self.project_sync
                    .coop
                    .handle
                    .as_ref()
                    .map(CollabSessionHandle::last_server_seq)
            })
            .unwrap_or(0);
        let latest_pending = self
            .project_sync
            .coop
            .reconciler
            .as_ref()
            .map_or(0, CollabReconciler::provisional_count);
        let status_changed = matches!(
            self.project_sync.coop.status,
            LiveSessionStatus::Connected {
                server_seq,
                pending_ops,
                ..
            } if server_seq != latest_seq || pending_ops != latest_pending
        );
        if updated || status_changed || self.project_sync.coop.peers != latest_peers {
            let count = latest_peers.len().max(1);
            self.project_sync.coop.peers = latest_peers;
            if let LiveSessionStatus::Connected {
                peer_count,
                pending_ops,
                server_seq,
                ..
            } = &mut self.project_sync.coop.status
            {
                *peer_count = count;
                *pending_ops = latest_pending;
                *server_seq = latest_seq;
            }
            self.project_sync.coop.sync_canvas();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_downloaded_sync_record(
    project: SyncProjectRef,
    board: SyncBoardSlug,
    sha256: SyncHash,
    local_sha256: Option<SyncHash>,
    uploaded_at: u64,
    revision_is_e2ee: bool,
    detail: Option<&ProjectDetail>,
    prior: Option<&LocalSyncRecord>,
) -> LocalSyncRecord {
    let visibility = detail
        .map(|d| d.visibility)
        .or_else(|| prior.map(|r| r.visibility))
        .unwrap_or(SyncVisibility::Private);
    let licence = detail
        .and_then(|d| d.licence.as_ref().map(|l| l.as_str().to_owned()))
        .or_else(|| prior.and_then(|r| r.licence.clone()));
    let download = prior.is_some_and(|r| r.download);
    let e2ee_enabled = revision_is_e2ee
        || detail.is_some_and(|d| d.e2ee_enabled)
        || prior.is_some_and(|r| r.e2ee_enabled);
    let synced_at = if uploaded_at > 0 {
        uploaded_at
    } else {
        detail.map_or(0, |d| d.updated_at)
    };
    match local_sha256 {
        Some(local_hash) => LocalSyncRecord::new_for_board_with_local_hash(
            project,
            board,
            sha256,
            local_hash,
            visibility,
            licence,
            download,
            synced_at,
            e2ee_enabled,
        ),
        None => LocalSyncRecord::new_for_board(
            project,
            board,
            sha256,
            visibility,
            licence,
            download,
            synced_at,
            e2ee_enabled,
        ),
    }
}

fn persist_local_sync_record(
    store_path: Option<&Path>,
    local_file: &Path,
    record: &LocalSyncRecord,
) {
    if let Some(sp) = store_path
        && let Ok(mut store) = ProjectSyncStore::load_from(sp)
    {
        store.set(local_file, record.clone());
        let _ = store.save_to(sp);
    }
}

fn should_bind_opened_hub_project(detail: &ProjectDetail) -> bool {
    detail.role.can_review() || detail.visibility == SyncVisibility::Private
}

/// Format a desktop Co-op Room invite URL including the explicit board slug (`APP-P0-3`).
fn format_coop_invite_url(
    project: &SyncProjectRef,
    room_id: &str,
    board: &SyncBoardSlug,
) -> String {
    format!(
        "sparksmith://open/project/{}/{}?room={}&board={}",
        project.publisher.as_str(),
        project.project.as_str(),
        room_id,
        board.as_str(),
    )
}

/// Compute the canonical Hub revision SHA-256 of an open board document using
/// the exact same deterministic container encoding as [`run_upload_job`] (`SYNC-04`).
fn canonical_board_hash(
    editor_file: &EditorFile,
    board_slug: &SyncBoardSlug,
) -> Result<SyncHash, String> {
    let bytes = sparksmith_io::encode_board_container_bytes(editor_file, board_slug.as_str())
        .map_err(|e| format!("Could not hash board '{}': {e}", board_slug.as_str()))?;
    Ok(sparksmith_hub_contract::hash::bytes_hash(&bytes))
}

/// Resolve the explicit `(detail, board, revision_sha, uploaded_at)` to download
/// from a Hub project using the authoritative `ProjectDetail.boards` manifest
/// (never implicitly assuming `"main"`).
fn resolve_remote_board_for_project(
    client: &ProjectSyncClient,
    project: &SyncProjectRef,
    requested_sha: Option<SyncHash>,
    requested_board: Option<&SyncBoardSlug>,
) -> Result<(ProjectDetail, SyncBoardSlug, SyncHash, u64), SyncError> {
    let detail = client.get_project_detail(project)?.ok_or_else(|| {
        SyncError::Config(format!(
            "Project {}/{} was not found on Sparksmith Hub.",
            project.publisher.as_str(),
            project.project.as_str(),
        ))
    })?;
    if let Some(board_slug) = requested_board {
        let Some(entry) = detail.boards.iter().find(|b| &b.board == board_slug) else {
            return Err(SyncError::Config(format!(
                "Board '{}' was not found in project {}/{} on Sparksmith Hub.",
                board_slug.as_str(),
                project.publisher.as_str(),
                project.project.as_str(),
            )));
        };
        let (sha, uploaded_at) = match requested_sha.or(entry.latest_sha256) {
            Some(sha) => (sha, entry.latest_uploaded_at.unwrap_or(detail.updated_at)),
            None => client
                .list_board_revisions(project, &entry.board, SyncPage::default())
                .ok()
                .and_then(|l| {
                    l.revisions
                        .first()
                        .map(|r| (r.revision.sha256, r.revision.uploaded_at))
                })
                .ok_or_else(|| {
                    SyncError::Config(format!(
                        "Board '{}' has no synced revisions yet.",
                        board_slug.as_str()
                    ))
                })?,
        };
        let board = entry.board.clone();
        return Ok((detail, board, sha, uploaded_at));
    }
    if let Some(sha) = requested_sha {
        let matched: Vec<&sparksmith_hub_contract::project::BoardSummary> = detail
            .boards
            .iter()
            .filter(|b| b.latest_sha256 == Some(sha))
            .collect();
        if matched.len() == 1 {
            let board = matched[0].board.clone();
            let uploaded_at = matched[0].latest_uploaded_at.unwrap_or(detail.updated_at);
            return Ok((detail, board, sha, uploaded_at));
        }
        if matched.len() > 1 {
            return Err(SyncError::Config(format!(
                "Revision {} matches multiple boards ({}); select a specific board.",
                &sha.to_string()[..8],
                matched
                    .iter()
                    .map(|b| b.board.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        if detail.boards.len() == 1 {
            let board = detail.boards[0].board.clone();
            let uploaded_at = detail.boards[0]
                .latest_uploaded_at
                .unwrap_or(detail.updated_at);
            return Ok((detail, board, sha, uploaded_at));
        }
        // Multi-board historic revision fallback when a legacy link omits `board`:
        // probe each board's revision history and resolve iff exactly one board owns `sha`.
        let mut historic_matches: Vec<(SyncBoardSlug, u64)> = Vec::new();
        for entry in &detail.boards {
            if let Ok(list) =
                client.list_board_revisions(project, &entry.board, SyncPage::default())
                && let Some(found) = list.revisions.iter().find(|r| r.revision.sha256 == sha)
            {
                historic_matches.push((entry.board.clone(), found.revision.uploaded_at));
            }
        }
        if historic_matches.len() == 1 {
            let (board, uploaded_at) = historic_matches.remove(0);
            return Ok((detail, board, sha, uploaded_at));
        }
        return Err(SyncError::Config(
            "Cannot determine which board owns the requested revision; select a board explicitly."
                .into(),
        ));
    }
    match detail.boards.as_slice() {
        [only] => {
            let (sha, uploaded_at) = match only.latest_sha256 {
                Some(sha) => (sha, only.latest_uploaded_at.unwrap_or(detail.updated_at)),
                None => client
                    .list_board_revisions(project, &only.board, SyncPage::default())
                    .ok()
                    .and_then(|l| {
                        l.revisions
                            .first()
                            .map(|r| (r.revision.sha256, r.revision.uploaded_at))
                    })
                    .ok_or_else(|| {
                        SyncError::Config("Project has no synced revisions yet.".into())
                    })?,
            };
            let board = only.board.clone();
            Ok((detail, board, sha, uploaded_at))
        }
        [] => Err(SyncError::Config(
            "Project has no boards on Sparksmith Hub.".into(),
        )),
        many => Err(SyncError::Config(format!(
            "Multi-board project ({}) requires an explicit board selection before opening.",
            many.iter()
                .map(|b| b.board.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

fn run_open_account_project_with_client(
    client: &ProjectSyncClient,
    project: &SyncProjectRef,
    sha256: SyncHash,
    dir: &Path,
    store_path: Option<&Path>,
) -> HubJobDone {
    let label = format!(
        "{}/{}",
        project.publisher.as_str(),
        project.project.as_str()
    );
    match resolve_remote_board_for_project(client, project, Some(sha256), None) {
        Ok((detail, board, resolved_sha, uploaded_at)) => match client
            .download_board_to_dir_decrypted(project, &board, resolved_sha, None, dir, "hub")
        {
            Ok(path) => {
                let local_hash = hash_local_file(&path).ok();
                let record = build_downloaded_sync_record(
                    project.clone(),
                    board.clone(),
                    resolved_sha,
                    local_hash,
                    uploaded_at,
                    detail.e2ee_enabled,
                    Some(&detail),
                    None,
                );
                persist_local_sync_record(store_path, &path, &record);
                HubJobDone::OpenedProject {
                    label,
                    path,
                    record: Some(record),
                    board: Some(board),
                    revision: Some(resolved_sha),
                }
            }
            Err(e) => HubJobDone::Failed(e.to_string()),
        },
        Err(e) => HubJobDone::Failed(e.to_string()),
    }
}

fn run_deep_link_open_authenticated_with_board(
    client: &ProjectSyncClient,
    project: &SyncProjectRef,
    revision: Option<SyncHash>,
    board: Option<&SyncBoardSlug>,
    dir: &Path,
    store_path: Option<&Path>,
) -> Result<(PathBuf, Option<LocalSyncRecord>, SyncBoardSlug, SyncHash), SyncError> {
    let (detail, board, sha, uploaded_at) =
        resolve_remote_board_for_project(client, project, revision, board)?;
    let path = client.download_board_to_dir_decrypted(project, &board, sha, None, dir, "hub")?;
    let local_hash = hash_local_file(&path).ok();
    let record = if should_bind_opened_hub_project(&detail) {
        let rec = build_downloaded_sync_record(
            project.clone(),
            board.clone(),
            sha,
            local_hash,
            uploaded_at,
            detail.e2ee_enabled,
            Some(&detail),
            None,
        );
        persist_local_sync_record(store_path, &path, &rec);
        Some(rec)
    } else {
        None
    };
    Ok((path, record, board, sha))
}

#[cfg(test)]
fn run_deep_link_open_authenticated_with_client(
    client: &ProjectSyncClient,
    project: &SyncProjectRef,
    revision: Option<SyncHash>,
    board: Option<&SyncBoardSlug>,
    dir: &Path,
    store_path: Option<&Path>,
) -> Result<(PathBuf, Option<LocalSyncRecord>), SyncError> {
    let (path, record, _, _) = run_deep_link_open_authenticated_with_board(
        client, project, revision, board, dir, store_path,
    )?;
    Ok((path, record))
}

#[allow(clippy::too_many_arguments)]
fn run_restore_job_with_client(
    client: &ProjectSyncClient,
    project: &SyncProjectRef,
    board_slug: &SyncBoardSlug,
    sha256: SyncHash,
    envelope: Option<&HubE2eeEnvelope>,
    uploaded_at: u64,
    beside: &Path,
    existing_record: Option<&LocalSyncRecord>,
    store_path: Option<&Path>,
) -> JobDone {
    match client.download_board_as_separate_file_decrypted(
        project, board_slug, sha256, envelope, beside, "restored",
    ) {
        Ok(path) => {
            let detail = client.get_project_detail(project).ok().flatten();
            let local_hash = hash_local_file(&path).ok();
            let record = build_downloaded_sync_record(
                project.clone(),
                board_slug.clone(),
                sha256,
                local_hash,
                uploaded_at,
                envelope.is_some(),
                detail.as_ref(),
                existing_record,
            );
            persist_local_sync_record(store_path, &path, &record);
            JobDone::Restored {
                path,
                sha256,
                record,
            }
        }
        Err(e) => JobDone::failed(e.to_string()),
    }
}

fn download_diverged_copy_with_client(
    client: &ProjectSyncClient,
    pref: &SyncProjectRef,
    board_slug: &SyncBoardSlug,
    local_path: &Path,
    existing: Option<&LocalSyncRecord>,
    e2ee_requested: bool,
    store_path: Option<&Path>,
) -> (
    Vec<SyncOwnerRevision>,
    Option<PathBuf>,
    Option<LocalSyncRecord>,
) {
    let revisions = client
        .list_board_revisions(pref, board_slug, SyncPage::default())
        .map(|l| l.revisions)
        .unwrap_or_default();
    let Some(latest) = revisions.first() else {
        return (revisions, None, None);
    };
    let Ok(copy_path) = client.download_board_as_separate_file_decrypted(
        pref,
        board_slug,
        latest.revision.sha256,
        latest.revision.project_e2ee(),
        local_path,
        "account",
    ) else {
        return (revisions, None, None);
    };
    let detail = client.get_project_detail(pref).ok().flatten();
    let local_hash = hash_local_file(&copy_path).ok();
    let copy_record = build_downloaded_sync_record(
        pref.clone(),
        board_slug.clone(),
        latest.revision.sha256,
        local_hash,
        latest.revision.uploaded_at,
        latest.revision.project_e2ee().is_some() || e2ee_requested,
        detail.as_ref(),
        existing,
    );
    persist_local_sync_record(store_path, &copy_path, &copy_record);
    (revisions, Some(copy_path), Some(copy_record))
}

fn upload_doc_asset_job(
    registry_url: &str,
    project: &SyncProjectRef,
    board: &SyncBoardSlug,
    opening_epoch: u64,
    slug: String,
    parsed: &DocSlug,
    picked: Option<PathBuf>,
) -> ReviewJobDone {
    let fail = |error: String| ReviewJobDone::Failed {
        target_project: project.clone(),
        target_board: board.clone(),
        opening_epoch,
        error,
    };
    let Some(file_path) = picked else {
        return ReviewJobDone::Mutated {
            target_project: project.clone(),
            target_board: board.clone(),
            opening_epoch,
            message: "Attachment upload cancelled.".into(),
        };
    };
    let Some(client) = HubReviewClient::from_keychain_optional(registry_url) else {
        return fail("Not signed in to Sparksmith Hub.".into());
    };
    let filename = file_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment.bin")
        .to_owned();
    let bytes = match std::fs::read(&file_path) {
        Ok(b) => b,
        Err(e) => return fail(format!("Could not read file: {e}")),
    };
    let content_type = match file_path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("pdf") => "application/pdf",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("csv") => "text/csv",
        Some("txt") | Some("md") => "text/plain",
        _ => "application/octet-stream",
    };
    match client.upload_doc_asset(project, parsed, &filename, content_type, &bytes) {
        Ok(asset) => ReviewJobDone::UploadedAsset {
            target_project: project.clone(),
            target_board: board.clone(),
            opening_epoch,
            slug,
            filename: asset.filename,
        },
        Err(e) => fail(e.to_string()),
    }
}

fn run_review_action_job(
    registry_url: &str,
    project: &SyncProjectRef,
    board: &SyncBoardSlug,
    revision_sha: SyncHash,
    opening_epoch: u64,
    action: ReviewAction,
) -> ReviewJobDone {
    let Some(client) = HubReviewClient::from_keychain_optional(registry_url) else {
        if let ReviewAction::CreateNote { submission_id, .. } = &action {
            return ReviewJobDone::NoteFailed {
                submission_id: *submission_id,
                error: "Not signed in to Sparksmith Hub.".into(),
            };
        }
        return ReviewJobDone::Failed {
            target_project: project.clone(),
            target_board: board.clone(),
            opening_epoch,
            error: "Not signed in to Sparksmith Hub.".into(),
        };
    };
    run_review_action_with_client(&client, project, board, revision_sha, opening_epoch, action)
}

fn run_review_action_with_client(
    client: &HubReviewClient,
    project: &SyncProjectRef,
    board: &SyncBoardSlug,
    revision_sha: SyncHash,
    opening_epoch: u64,
    action: ReviewAction,
) -> ReviewJobDone {
    let fail = |error: String| ReviewJobDone::Failed {
        target_project: project.clone(),
        target_board: board.clone(),
        opening_epoch,
        error,
    };
    let mutated = |message: String| ReviewJobDone::Mutated {
        target_project: project.clone(),
        target_board: board.clone(),
        opening_epoch,
        message,
    };
    match action {
        ReviewAction::RefreshWorkspace => {
            let summary = match client.fetch_workspace(project) {
                Ok(ws) => ws,
                Err(e) => return fail(e.to_string()),
            };
            let notes: Vec<ProjectNote> = client
                .list_notes_or_empty(project, Some(NoteStatusFilter::All))
                .into_iter()
                .filter(|n| n.board.as_ref().is_none_or(|b| b == board))
                .collect();
            let reviews = client
                .list_revision_reviews(project, board, revision_sha)
                .ok();
            let docs = client.list_docs(project).unwrap_or_default();
            ReviewJobDone::LoadedWorkspace {
                target_project: project.clone(),
                target_board: board.clone(),
                target_revision: revision_sha,
                opening_epoch,
                summary: Box::new(summary),
                notes,
                reviews,
                docs,
            }
        }
        ReviewAction::SelectNote(_) => mutated("Note selected.".into()),
        ReviewAction::CreateNote {
            submission_id,
            request,
            ..
        } => {
            let mut req = *request;
            if req.board.is_none() {
                req.board = Some(board.clone());
            }
            if req.revision_sha.is_none() {
                req.revision_sha = Some(revision_sha);
            }
            let ack_board = req.board.clone().unwrap_or_else(|| board.clone());
            let ack_rev = req.revision_sha.unwrap_or(revision_sha);
            match client.create_note(project, &req) {
                Ok(n) => ReviewJobDone::NoteCreated {
                    submission_id,
                    target_project: project.clone(),
                    target_board: ack_board,
                    target_revision: ack_rev,
                    opening_epoch,
                    note_id: n.id,
                },
                Err(e) => ReviewJobDone::NoteFailed {
                    submission_id,
                    error: e.to_string(),
                },
            }
        }
        ReviewAction::ReplyNote { note_id, body } => {
            match client.create_reply(project, note_id, &body) {
                Ok(_) => mutated(format!("Posted reply to note #{note_id}.")),
                Err(e) => fail(e.to_string()),
            }
        }
        ReviewAction::SetNoteStatus { note_id, status } => {
            match client.set_note_status(project, note_id, status) {
                Ok(r) => mutated(format!("Marked note #{} {}.", r.id, r.status.as_str())),
                Err(e) => fail(e.to_string()),
            }
        }
        ReviewAction::DeleteNote { note_id } => match client.delete_note(project, note_id) {
            Ok(()) => mutated(format!("Deleted note #{note_id}.")),
            Err(e) => fail(e.to_string()),
        },
        ReviewAction::SubmitSignOff {
            discipline,
            decision,
            summary,
        } => {
            let req = CreateReviewRequest {
                board: Some(board.clone()),
                revision_sha: Some(revision_sha),
                discipline,
                decision,
                summary,
                ..Default::default()
            };
            match client.create_revision_review(project, board, revision_sha, &req) {
                Ok(rev) => mutated(format!(
                    "Recorded {} {} sign-off on board '{}'.",
                    rev.discipline.display_label(),
                    rev.decision.display_label(),
                    board.as_str()
                )),
                Err(e) => fail(e.to_string()),
            }
        }
        ReviewAction::OpenDoc { slug } => match DocSlug::parse(&slug) {
            Some(parsed) => match client.get_doc(project, &parsed) {
                Ok(doc) => ReviewJobDone::LoadedDoc {
                    target_project: project.clone(),
                    target_board: board.clone(),
                    opening_epoch,
                    doc,
                },
                Err(e) => fail(e.to_string()),
            },
            None => fail(format!("Invalid research document slug '{slug}'.")),
        },
        ReviewAction::SaveDoc {
            slug,
            title,
            body_md,
            condition,
        } => match DocSlug::parse(&slug) {
            Some(parsed) => {
                match client.upsert_doc(project, &parsed, &title, &body_md, condition) {
                    Ok(doc) => ReviewJobDone::SavedDoc {
                        target_project: project.clone(),
                        target_board: board.clone(),
                        opening_epoch,
                        doc,
                    },
                    Err(e) if e.is_doc_slug_exists() => ReviewJobDone::DocConflict {
                        target_project: project.clone(),
                        target_board: board.clone(),
                        opening_epoch,
                        kind: DocConflictKind::SlugExists,
                        slug: slug.clone(),
                        message: format!(
                            "A research document named '/{slug}' already exists. Open it to compare or save your draft under a new slug."
                        ),
                    },
                    Err(e) if e.is_doc_conflict() => ReviewJobDone::DocConflict {
                        target_project: project.clone(),
                        target_board: board.clone(),
                        opening_epoch,
                        kind: DocConflictKind::StaleVersion,
                        slug: slug.clone(),
                        message: format!(
                            "Research document '/{slug}' was updated by another collaborator. Your draft was kept open — reload the latest version or save as a copy."
                        ),
                    },
                    Err(e) => fail(e.to_string()),
                }
            }
            None => fail(format!("Invalid research document slug '{slug}'.")),
        },
        ReviewAction::DeleteDoc {
            slug,
            expected_id,
            expected_version,
            expected_updated_at,
        } => match DocSlug::parse(&slug) {
            Some(parsed) => match client.delete_doc(
                project,
                &parsed,
                expected_id,
                expected_version,
                expected_updated_at,
            ) {
                Ok(()) => ReviewJobDone::DeletedDoc {
                    target_project: project.clone(),
                    target_board: board.clone(),
                    opening_epoch,
                    slug,
                },
                Err(e) if e.is_doc_conflict() => ReviewJobDone::DocConflict {
                    target_project: project.clone(),
                    target_board: board.clone(),
                    opening_epoch,
                    kind: DocConflictKind::StaleVersion,
                    slug: slug.clone(),
                    message: format!(
                        "Research document '/{slug}' changed on Hub since you opened it. Reload the latest version before deleting."
                    ),
                },
                Err(e) => fail(e.to_string()),
            },
            None => fail(format!("Invalid research document slug '{slug}'.")),
        },
        ReviewAction::UploadDocAsset { .. } => {
            // Handled on the UI thread in `App::dispatch_review_action` via
            // `crate::file_picker::pick_file_then` so the native dialog opens
            // on the main thread (required by macOS AppKit).
            fail("Attachment upload must be triggered from the UI thread.".into())
        }
        ReviewAction::DownloadDocAsset {
            slug,
            asset_id,
            filename,
        } => {
            let Some(parsed) = DocSlug::parse(&slug) else {
                return fail(format!("Invalid research document slug '{slug}'."));
            };
            let bytes = match client.download_doc_asset(project, &parsed, asset_id) {
                Ok(b) => b,
                Err(e) => return fail(e.to_string()),
            };
            let dir = match default_hub_downloads_dir() {
                Ok(d) => d,
                Err(e) => return fail(e.to_string()),
            };
            let safe_name: String = filename
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let out_path = dir.join(if safe_name.is_empty() {
                format!("asset-{asset_id}.bin")
            } else {
                safe_name
            });
            if let Err(e) =
                std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&out_path, &bytes))
            {
                return fail(format!("Could not save attachment: {e}"));
            }
            ReviewJobDone::DownloadedAsset {
                filename,
                path: out_path,
            }
        }
    }
}

fn run_program_action_job(
    registry_url: &str,
    active_project: Option<SyncProjectRef>,
    action: ProgramHubAction,
) -> ProgramJobDone {
    let Some(org_client) = HubOrgClient::from_keychain_optional(registry_url) else {
        return ProgramJobDone::Failed("Not signed in to Sparksmith Hub.".into());
    };
    let review_client = HubReviewClient::from_keychain_optional(registry_url);
    match action {
        ProgramHubAction::RefreshOrgs => {
            let orgs = org_client.list_orgs_or_empty();
            let account_ai_prefs = review_client
                .as_ref()
                .and_then(|c| c.fetch_account_ai_preferences_or_offline());
            let project_ai_prefs = active_project.as_ref().and_then(|proj| {
                review_client
                    .as_ref()
                    .and_then(|c| c.fetch_project_ai_preferences_or_offline(proj))
            });
            ProgramJobDone::LoadedOrgs {
                orgs,
                account_ai_prefs,
                project_ai_prefs,
            }
        }
        ProgramHubAction::SelectOrg { org_slug } => match OrgSlug::parse(&org_slug) {
            Some(slug) => match org_client.get_org(&slug) {
                Ok(detail) => ProgramJobDone::LoadedOrgDetail(detail),
                Err(e) => ProgramJobDone::Failed(e.to_string()),
            },
            None => ProgramJobDone::Failed(format!("Invalid organization slug '{org_slug}'.")),
        },
        ProgramHubAction::SelectProject { project } => match org_client.get_project(&project) {
            Ok(detail) => {
                let bom = org_client.fetch_project_bom_or_offline(&project, None);
                ProgramJobDone::LoadedProject {
                    detail: Box::new(detail),
                    bom,
                }
            }
            Err(e) => ProgramJobDone::Failed(e.to_string()),
        },
        ProgramHubAction::RefreshBom { project } => {
            match org_client.fetch_project_bom(&project, None) {
                Ok(bom) => ProgramJobDone::LoadedBom(bom),
                Err(e) => ProgramJobDone::Failed(e.to_string()),
            }
        }
        ProgramHubAction::ExportBomCsv { project } => {
            let csv = match org_client.fetch_project_bom_csv(&project, None) {
                Ok(c) => c,
                Err(e) => return ProgramJobDone::Failed(e.to_string()),
            };
            let dir = match default_hub_downloads_dir() {
                Ok(d) => d,
                Err(e) => return ProgramJobDone::Failed(e.to_string()),
            };
            let path = dir.join(format!("{}-bom.csv", project.project.as_str()));
            if let Err(e) = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, csv))
            {
                return ProgramJobDone::Failed(format!("Could not write CSV: {e}"));
            }
            ProgramJobDone::ExportedBomCsv(path)
        }
        ProgramHubAction::SetAccountAiMode(mode) => {
            let Some(client) = review_client else {
                return ProgramJobDone::Failed("Not signed in to Sparksmith Hub.".into());
            };
            match client.update_account_ai_preferences(mode) {
                Ok(prefs) => ProgramJobDone::UpdatedAccountAiPrefs(prefs),
                Err(e) => ProgramJobDone::Failed(e.to_string()),
            }
        }
        ProgramHubAction::SetProjectAiMode(mode) => {
            let (Some(client), Some(proj)) = (review_client, active_project) else {
                return ProgramJobDone::Failed("No synced Hub project is open.".into());
            };
            match client.update_project_ai_preferences(&proj, mode) {
                Ok(prefs) => ProgramJobDone::UpdatedProjectAiPrefs(prefs),
                Err(e) => ProgramJobDone::Failed(e.to_string()),
            }
        }
        ProgramHubAction::OpenProjectBoard { .. }
        | ProgramHubAction::SyncBoardToOrg { .. }
        | ProgramHubAction::OpenTeamFiles { .. } => {
            ProgramJobDone::Failed("Board open handled on UI thread.".into())
        }
    }
}

fn visibility_label(v: SyncVisibility) -> &'static str {
    match v {
        SyncVisibility::Private => "Private",
        SyncVisibility::Link => "Unlisted link",
        SyncVisibility::Public => "Public",
    }
}

#[allow(clippy::too_many_arguments)]
fn run_upload_job(
    registry_url: &str,
    path: &std::path::Path,
    board_slug: &SyncBoardSlug,
    opening_epoch: u64,
    editor_file: &EditorFile,
    existing: Option<LocalSyncRecord>,
    pending_remix: Option<SyncRemixOf>,
    slug_raw: &str,
    visibility: SyncVisibility,
    licence: Option<String>,
    download: bool,
    e2ee_requested: bool,
    selected_org_slug: Option<OrgSlug>,
    claim_handle: Option<SyncPublisherSlug>,
    org_escrow_pubkey: Option<String>,
) -> JobDone {
    let client = match ProjectSyncClient::from_keychain(registry_url) {
        Ok(c) => c,
        Err(e) => return JobDone::failed(e.to_string()),
    };
    let is_new_project = existing.is_none();
    let mut claimed_publisher: Option<String> = None;
    let fail =
        |msg: String, claimed: &Option<String>, recovery: Option<RecoveryKeyModal>| -> JobDone {
            let generated_recovery =
                super::e2ee_rotation::preserve_first_push_recovery_on_error(recovery);
            match claimed {
                Some(slug) => JobDone::FailedAfterClaim {
                    claimed_publisher: slug.clone(),
                    error: msg,
                    generated_recovery,
                },
                None => JobDone::Failed {
                    error: msg,
                    generated_recovery,
                },
            }
        };
    let (pref, parent) = match existing.as_ref() {
        Some(rec) => (rec.project.clone(), rec.parent_for_board(board_slug)),
        None => {
            let Some(project) = SyncEntryName::parse(slug_raw) else {
                return JobDone::failed(format!(
                    "Invalid project name '{slug_raw}' (use lowercase letters, digits, and hyphens)."
                ));
            };
            let publisher = if let Some(org) = selected_org_slug.as_ref() {
                // Organization workspace sync uses `<org-slug>/<project>` directly —
                // never requires or blocks on a personal publisher handle.
                let Some(org_pub) = SyncPublisherSlug::parse(org.as_str()) else {
                    return JobDone::failed(format!(
                        "Organization slug '{}' cannot be used as a Hub project namespace.",
                        org.as_str()
                    ));
                };
                org_pub
            } else {
                let account = match client.fetch_account() {
                    Ok(a) => a,
                    Err(e) => return JobDone::failed(e.to_string()),
                };
                if let Some(publisher) = account.publisher.map(|p| p.slug) {
                    publisher
                } else if let Some(chosen) = claim_handle.as_ref() {
                    match client.claim_publisher(chosen) {
                        Ok(claimed) => {
                            claimed_publisher = Some(claimed.slug.as_str().to_owned());
                            claimed.slug
                        }
                        Err(e) => return JobDone::failed(e.to_string()),
                    }
                } else {
                    return JobDone::failed(
                        "Enter a Sparksmith handle in the Sync window before syncing a personal project, or select an organization workspace.",
                    );
                }
            };
            (SyncProjectRef { publisher, project }, None)
        }
    };

    let file_bytes =
        match sparksmith_io::encode_board_container_bytes(editor_file, board_slug.as_str()) {
            Ok(b) => b,
            Err(e) => {
                return fail(
                    format!("Could not encode board container: {e}"),
                    &claimed_publisher,
                    None,
                );
            }
        };
    let previews = match sparksmith_solidcraft::project_preview::build_sync_previews(
        &editor_file.project,
        None,
    ) {
        Ok(p) => p,
        Err(e) => {
            return fail(
                format!("Could not build board previews: {e}"),
                &claimed_publisher,
                None,
            );
        }
    };
    let bom = match build_contract_bom(&editor_file.project) {
        Ok(b) => b,
        Err(e) => return fail(e.to_string(), &claimed_publisher, None),
    };
    let remix_of = if parent.is_none() {
        pending_remix.or_else(|| {
            ProjectSyncStore::default_path()
                .ok()
                .and_then(|sp| ProjectSyncStore::load_from(&sp).ok())
                .and_then(|store| store.pending_remix(path).cloned())
        })
    } else {
        None
    };

    // Determine if E2EE keypair provisioning is needed (including org policy `require_e2ee`
    // for brand-new org projects even if background policy fetch had not yet settled).
    let org_forces_e2ee = if !e2ee_requested && let Some(org) = selected_org_slug.as_ref() {
        HubOrgClient::from_keychain_optional(registry_url)
            .and_then(|oc| oc.get_org_policy(org).ok())
            .is_some_and(|pol| pol.require_e2ee)
    } else {
        false
    };
    let effective_e2ee_requested = e2ee_requested || org_forces_e2ee;

    // Provision a local E2EE account keypair once if requested and missing, so
    // the copy-once Recovery Key modal is surfaced cleanly to the user.
    let mut generated_recovery: Option<RecoveryKeyModal> = None;
    let provisioned_keypair: Option<AccountKeypair> = if effective_e2ee_requested {
        match keychain_load_keypair(registry_url) {
            Ok(Some(kp)) => Some(kp),
            Ok(None) => {
                let kp = match AccountKeypair::generate() {
                    Ok(k) => k,
                    Err(e) => return fail(e.to_string(), &claimed_publisher, None),
                };
                if let Err(e) = keychain_store_keypair(registry_url, &kp) {
                    return fail(e.to_string(), &claimed_publisher, None);
                }
                let rk = kp.export_recovery_key();
                generated_recovery = Some(RecoveryKeyModal {
                    fingerprint: kp.fingerprint(),
                    phrase_24_words: rk.to_phrase(),
                    hex_key: rk.to_hex_key(),
                    copied_note: None,
                });
                Some(kp)
            }
            Err(e) => return fail(e.to_string(), &claimed_publisher, None),
        }
    } else {
        None
    };

    let shipped_profiles = sparksmith_io::rule_profiles::shipped_from_env().unwrap_or_default();
    let fab_manifest: FabProvidersManifest = fetch_fab_providers_manifest(Some(registry_url));
    let title = if editor_file.project.name.trim().is_empty()
        || editor_file.project.name == sparksmith_core::UNTITLED
    {
        pref.project.as_str()
    } else {
        editor_file.project.name.as_str()
    };
    let initial_settings = is_new_project.then_some(InitialProjectSettings {
        visibility,
        licence: licence.as_deref(),
        download,
    });

    let org_escrow = org_escrow_pubkey.as_deref().map(|pubkey| OrgEscrowConfig {
        org_id: Some(pref.publisher.as_str()),
        pubkey_b64: Some(pubkey),
        required: true,
    });

    let push_req = PushRevisionRequest {
        project_ref: pref.clone(),
        board: board_slug.clone(),
        title,
        parent,
        local_record: existing.as_ref(),
        initial_settings,
        request_e2ee: effective_e2ee_requested,
        allow_browser_preview: false,
        file_bytes: &file_bytes,
        model_glb: &previews.model_glb,
        top_png: &previews.top_png,
        bottom_png: &previews.bottom_png,
        bom,
        remix_of,
        eco: None,
        public_fab: Some(PublicFabContext {
            project: &editor_file.project,
            board_name: title,
            shipped_profiles: &shipped_profiles,
            manifest: &fab_manifest,
        }),
        keypair: provisioned_keypair.as_ref(),
        recipient_id: None,
        org_slug: selected_org_slug,
        org_escrow,
    };

    match client.push_revision(push_req) {
        Ok(pushed) => {
            let local_file_sha256 = hash_local_file(path)
                .unwrap_or_else(|_| sparksmith_hub_contract::hash::bytes_hash(&file_bytes));
            let mut record = existing.unwrap_or_else(|| {
                LocalSyncRecord::new_for_board_with_local_hash(
                    pref.clone(),
                    board_slug.clone(),
                    pushed.revision.revision.sha256,
                    local_file_sha256,
                    pushed.visibility,
                    pushed.licence.clone(),
                    pushed.download,
                    pushed.revision.revision.uploaded_at,
                    pushed.e2ee_enabled,
                )
            });
            record.project = pref.clone();
            record.visibility = pushed.visibility;
            record.licence = pushed.licence.clone();
            record.download = pushed.download;
            record.e2ee_enabled = pushed.e2ee_enabled;
            record.record_board_push_with_local_hash(
                board_slug.clone(),
                pushed.revision.revision.sha256,
                local_file_sha256,
                pushed.revision.revision.uploaded_at,
            );
            if let Ok(sp) = ProjectSyncStore::default_path()
                && let Ok(mut store) = ProjectSyncStore::load_from(&sp)
            {
                store.set(path, record.clone());
                store.clear_pending_remix(path);
                let _ = store.save_to(&sp);
            }
            let revisions = client
                .list_board_revisions(&pref, board_slug, SyncPage::default())
                .map(|l| l.revisions)
                .unwrap_or_else(|_| vec![pushed.revision]);
            let share_url =
                (pushed.visibility != SyncVisibility::Private).then(|| client.share_url(&pref));
            JobDone::Uploaded {
                target_project: pref,
                board: board_slug.clone(),
                opening_epoch,
                record,
                revisions,
                share_url,
                generated_recovery,
                public_fab_zip_error: pushed.public_fab_zip_error,
                claimed_publisher,
            }
        }
        Err(SyncError::Diverged { message }) => {
            let store_path = ProjectSyncStore::default_path().ok();
            let (revisions, account_copy, account_copy_record) = download_diverged_copy_with_client(
                &client,
                &pref,
                board_slug,
                path,
                existing.as_ref(),
                effective_e2ee_requested,
                store_path.as_deref(),
            );
            JobDone::Diverged {
                target_project: pref,
                target_board: board_slug.clone(),
                opening_epoch,
                message,
                revisions,
                account_copy,
                account_copy_record,
                generated_recovery: super::e2ee_rotation::preserve_first_push_recovery_on_error(
                    generated_recovery,
                ),
            }
        }
        Err(e) => fail(e.to_string(), &claimed_publisher, generated_recovery),
    }
}

/// Local cache file path for a curated featured example (`<data>/featured-examples/<pub>-<proj>-<sha12>.sparksmith`).
fn featured_example_cache_path(
    project: &SyncProjectRef,
    sha256: SyncHash,
) -> Result<PathBuf, String> {
    let data_dir = sparksmith_io::settings::UserDirs::data_from_env()
        .map_err(|e| format!("cannot locate app data directory: {e}"))?;
    let sha_str = sha256.to_string();
    let short = sha_str.get(..12).unwrap_or(&sha_str);
    Ok(data_dir.join("featured-examples").join(format!(
        "{}-{}-{short}.sparksmith",
        project.publisher.as_str(),
        project.project.as_str()
    )))
}

/// Download a curated featured public example into the local cache folder,
/// reusing an existing verified copy if its SHA-256 matches `row.revision.sha256`.
fn download_featured_example_cached(
    registry_url: &str,
    row: &SyncPublicProjectRow,
) -> Result<PathBuf, String> {
    let expected = row.revision.sha256;
    let cache_path = featured_example_cache_path(&row.project, expected)?;
    if let Ok(bytes) = std::fs::read(&cache_path)
        && sparksmith_hub_contract::hash::bytes_hash(&bytes) == expected
    {
        return Ok(cache_path);
    }
    let cache_dir = cache_path
        .parent()
        .ok_or_else(|| "invalid featured examples cache path".to_owned())?;
    std::fs::create_dir_all(cache_dir)
        .map_err(|e| format!("cannot create featured examples cache: {e}"))?;
    let downloaded = download_public_project(registry_url, &row.project, Some(expected), cache_dir)
        .map_err(|e| e.to_string())?;
    if downloaded.path != cache_path && std::fs::rename(&downloaded.path, &cache_path).is_ok() {
        return Ok(cache_path);
    }
    Ok(downloaded.path)
}

/// The Hub contract's AI mode as the assistant's model names it.
fn model_ai_mode(mode: AiPrivacyMode) -> sparksmith_assist::model::AiPrivacyMode {
    match mode {
        AiPrivacyMode::EuSovereign => sparksmith_assist::model::AiPrivacyMode::EuSovereign,
        AiPrivacyMode::EuHybrid => sparksmith_assist::model::AiPrivacyMode::EuHybrid,
        AiPrivacyMode::Frontier => sparksmith_assist::model::AiPrivacyMode::Frontier,
    }
}

fn ai_mode_strictness(mode: AiPrivacyMode) -> u8 {
    match mode {
        AiPrivacyMode::Frontier => 0,
        AiPrivacyMode::EuHybrid => 1,
        AiPrivacyMode::EuSovereign => 2,
    }
}

fn is_stricter_ai_mode(new_mode: AiPrivacyMode, current_mode: AiPrivacyMode) -> bool {
    ai_mode_strictness(new_mode) > ai_mode_strictness(current_mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Workspace;
    use crate::app::ax_harness::{Ax, Fallible};
    use egui::{Key, Role};
    #[cfg(test)]
    use sparksmith_assist::project_sync::SyncPublisherSlug;

    const SAMPLE_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn ax_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[test]
    fn project_sync_signed_out_prompts_settings_and_closes_on_escape() -> Fallible {
        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.project_sync.signed_in_override = Some(false);
        ax.app.open_project_sync(&ax.ctx);
        ax.settle();

        assert!(ax.app.project_sync.is_open());
        ax.find(Role::Button, "Open Settings…")?;
        ax.find(Role::Button, "Sign in…")?;
        assert!(ax.find(Role::Button, "Sync project").is_err());

        ax.key(Key::Escape);
        ax.settle();
        assert!(!ax.app.project_sync.is_open());
        Ok(())
    }

    #[test]
    fn project_sync_first_sync_requires_explicit_visibility_and_licence() -> Fallible {
        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.project_sync.signed_in_override = Some(true);
        ax.app.open_project_sync(&ax.ctx);
        ax.settle();

        assert!(ax.app.project_sync.is_open());
        // Starts Unset: Sync project must be disabled so nothing silently defaults to Public.
        let btn = ax.find(Role::Button, "Sync project")?;
        assert!(
            btn.disabled,
            "Sync project must stay disabled until visibility is explicitly chosen"
        );

        // Public with empty licence stays disabled.
        ax.app.project_sync.visibility = Some(VisibilityChoice::Public);
        ax.app.project_sync.licence.clear();
        ax.settle();
        let btn = ax.find(Role::Button, "Sync project")?;
        assert!(
            btn.disabled,
            "Public sync without a licence must remain disabled"
        );

        // Public with SPDX licence enables Sync project.
        ax.app.project_sync.licence = "MIT".into();
        ax.settle();
        let btn = ax.find(Role::Button, "Sync project")?;
        assert!(
            !btn.disabled,
            "Public sync with project name and SPDX licence should be enabled"
        );
        Ok(())
    }

    #[test]
    fn top_bar_hub_chip_shows_only_when_connected_and_signed_in() -> Fallible {
        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.project_sync.set_test_signed_in_handle(None);
        ax.settle();
        assert!(
            ax.find(Role::Button, "@alice").is_err(),
            "top-bar chip must be silent when signed out"
        );

        ax.app
            .project_sync
            .set_test_signed_in_handle(Some("@alice".into()));
        ax.settle();
        ax.find(Role::Button, "@alice")?;
        ax.click(Role::Button, "@alice")?;
        assert!(ax.app.project_sync.is_open());
        Ok(())
    }

    #[test]
    fn deep_link_parses_all_four_standardized_schemes() -> Result<(), Box<dyn std::error::Error>> {
        let expected_sha = SyncHash::parse(SAMPLE_SHA).ok_or("valid sample sha")?;

        // 1. Open project (with and without rev)
        let open_latest = deep_link::parse("sparksmith://open/project/alice/esp32-node")?;
        assert_eq!(
            open_latest,
            deep_link::DeepLink::OpenProject {
                project: SyncProjectRef {
                    publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
                    project: SyncEntryName::parse("esp32-node").ok_or("proj")?,
                },
                revision: None,
                room: None,
                board: None,
                note: None,
                view: None,
                x_nm: None,
                y_nm: None,
                z_nm: None,
                node: None,
                refdes: None,
            }
        );

        let open_rev = deep_link::parse(&format!(
            "SPARKSMITH://open/project/alice/esp32-node?rev={SAMPLE_SHA}"
        ))?;
        assert_eq!(
            open_rev,
            deep_link::DeepLink::OpenProject {
                project: SyncProjectRef {
                    publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
                    project: SyncEntryName::parse("esp32-node").ok_or("proj")?,
                },
                revision: Some(expected_sha),
                room: None,
                board: None,
                note: None,
                view: None,
                x_nm: None,
                y_nm: None,
                z_nm: None,
                node: None,
                refdes: None,
            }
        );

        // 2. Remix project (requires rev)
        let remix = deep_link::parse(&format!(
            "sparksmith://remix/project/alice/esp32-node?rev={SAMPLE_SHA}"
        ))?;
        assert_eq!(
            remix,
            deep_link::DeepLink::RemixProject {
                project: SyncProjectRef {
                    publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
                    project: SyncEntryName::parse("esp32-node").ok_or("proj")?,
                },
                revision: expected_sha,
            }
        );

        // 3. Open part (with and without version)
        let part_plain = deep_link::parse("sparksmith://open/part/sparksmith/stm32f405")?;
        assert_eq!(
            part_plain,
            deep_link::DeepLink::OpenPart {
                folder: "sparksmith".into(),
                name: "stm32f405".into(),
                version: None,
            }
        );

        let part_ver = deep_link::parse("sparksmith://open/part/ti/tps63020?version=1.2.0")?;
        assert_eq!(
            part_ver,
            deep_link::DeepLink::OpenPart {
                folder: "ti".into(),
                name: "tps63020".into(),
                version: Some("1.2.0".into()),
            }
        );

        // 4. Auth callback
        let auth = deep_link::parse("sparksmith://auth/callback?code=abc-123&state=xyz_987")?;
        assert_eq!(
            auth,
            deep_link::DeepLink::AuthCallback {
                code: "abc-123".into(),
                state: "xyz_987".into(),
            }
        );
        Ok(())
    }

    #[test]
    fn deep_link_rejects_malformed_and_unsafe_uris() {
        let cases = [
            "",
            "https://hub.sparksmith.io/b/alice/esp32",
            "sparksmith://",
            "sparksmith://unknown/action",
            // Remix requires rev=<sha256>
            "sparksmith://remix/project/alice/esp32-node",
            "sparksmith://remix/project/alice/esp32-node?rev=not-a-sha",
            // Invalid rev on open/project
            "sparksmith://open/project/alice/esp32-node?rev=deadbeef",
            // Invalid publisher slug (uppercase / traversal)
            "sparksmith://open/project/Alice/esp32-node",
            "sparksmith://open/project/../etc/passwd",
            // Part traversal / empty version
            "sparksmith://open/part/..%2Fsecret/part",
            "sparksmith://open/part/ti/tps63020?version=",
            // Auth callback missing code or state
            "sparksmith://auth/callback?code=only",
            "sparksmith://auth/callback?state=only",
            "sparksmith://auth/callback?code=&state=abc",
            // Control chars / userinfo
            "sparksmith://user@open/project/alice/esp32",
            "sparksmith://open/part/ti/tps\n63020",
            // Invalid spatial review note query parameters
            "sparksmith://open/project/alice/esp32-node?note=abc",
            "sparksmith://open/project/alice/esp32-node?note=-5",
            "sparksmith://open/project/alice/esp32-node?view=invalid",
            "sparksmith://open/project/alice/esp32-node?x_nm=12.5",
            "sparksmith://open/project/alice/esp32-node?y_nm=nan",
            "sparksmith://open/project/alice/esp32-node?refdes=../U1",
            "sparksmith://open/project/alice/esp32-node?refdes=",
            // Invalid Co-op room invite query parameters
            "sparksmith://open/project/alice/esp32-node?room=",
            "sparksmith://open/project/alice/esp32-node?room=../escape",
            "sparksmith://open/project/alice/esp32-node?room=room/sub",
            "sparksmith://open/project/alice/esp32-node?room=.hidden",
            "sparksmith://open/project/alice/esp32-node?room=room%20space",
        ];
        for bad in cases {
            assert!(
                deep_link::parse(bad).is_err(),
                "expected deep link '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn deep_link_parses_spatial_review_note_params() -> Result<(), Box<dyn std::error::Error>> {
        let expected_sha = SyncHash::parse(SAMPLE_SHA).ok_or("valid sample sha")?;
        let uri = format!(
            "sparksmith://open/project/acme/flight-ctrl?rev={SAMPLE_SHA}&note=42&view=layout&x_nm=12500000&y_nm=-4200000&refdes=U1"
        );
        let parsed = deep_link::parse(&uri)?;
        assert_eq!(
            parsed,
            deep_link::DeepLink::OpenProject {
                project: SyncProjectRef {
                    publisher: SyncPublisherSlug::parse("acme").ok_or("pub")?,
                    project: SyncEntryName::parse("flight-ctrl").ok_or("proj")?,
                },
                revision: Some(expected_sha),
                room: None,
                board: None,
                note: Some(42),
                view: Some(deep_link::DeepLinkView::Layout),
                x_nm: Some(12_500_000),
                y_nm: Some(-4_200_000),
                z_nm: None,
                node: None,
                refdes: Some("U1".into()),
            }
        );

        let three_d =
            deep_link::parse("sparksmith://open/project/acme/flight-ctrl?note=7&view=3D")?;
        assert_eq!(
            three_d,
            deep_link::DeepLink::OpenProject {
                project: SyncProjectRef {
                    publisher: SyncPublisherSlug::parse("acme").ok_or("pub")?,
                    project: SyncEntryName::parse("flight-ctrl").ok_or("proj")?,
                },
                revision: None,
                room: None,
                board: None,
                note: Some(7),
                view: Some(deep_link::DeepLinkView::ThreeD),
                x_nm: None,
                y_nm: None,
                z_nm: None,
                node: None,
                refdes: None,
            }
        );
        Ok(())
    }

    #[test]
    fn deep_link_parses_coop_room_invite_and_dispatches_join() -> Fallible {
        let expected_sha = SyncHash::parse(SAMPLE_SHA).ok_or("valid sample sha")?;
        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
            project: SyncEntryName::parse("esp32-node").ok_or("proj")?,
        };

        let invite = deep_link::parse("sparksmith://open/project/alice/esp32-node?room=room-42")?;
        assert_eq!(
            invite,
            deep_link::DeepLink::OpenProject {
                project: pref.clone(),
                revision: None,
                room: Some("room-42".into()),
                board: None,
                note: None,
                view: None,
                x_nm: None,
                y_nm: None,
                z_nm: None,
                node: None,
                refdes: None,
            }
        );

        let combined = deep_link::parse(&format!(
            "sparksmith://open/project/alice/esp32-node?rev={SAMPLE_SHA}&room=room_abc.1&note=7&view=layout"
        ))?;
        assert_eq!(
            combined,
            deep_link::DeepLink::OpenProject {
                project: pref.clone(),
                revision: Some(expected_sha),
                room: Some("room_abc.1".into()),
                board: None,
                note: Some(7),
                view: Some(deep_link::DeepLinkView::Layout),
                x_nm: None,
                y_nm: None,
                z_nm: None,
                node: None,
                refdes: None,
            }
        );

        // Dispatching a ?room= invite records PendingCoopRoomJoin, and when the
        // opened project is unauthenticated (record = None) surfaces a sign-in prompt.
        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.project_sync.signed_in_override = Some(false);
        ax.app.dispatch_deep_link(&ax.ctx.clone(), invite);
        assert_eq!(
            ax.app.project_sync.pending_coop_room,
            Some(PendingCoopRoomJoin {
                project: pref.clone(),
                room_id: "room-42".into(),
                board: None,
                awaiting_path: None,
            })
        );

        let tmp = tempfile::tempdir()?;
        let unauth_path = tmp.path().join("esp32-unauth.sparksmith");
        let auth_path = tmp.path().join("esp32-auth.sparksmith");
        let ef = ax.app.engine.to_file();
        let canonical_main_sha = canonical_board_hash(&ef, &SyncBoardSlug::main())?;
        sparksmith_io::write_project(&unauth_path, &ef)?;
        sparksmith_io::write_project(&auth_path, &ef)?;

        // 1. Unauthenticated open (record: None) tells user to sign in for room-42.
        let (tx, rx) = mpsc::channel();
        tx.send(HubJobDone::OpenedProject {
            label: "alice/esp32-node".into(),
            path: unauth_path,
            record: None,
            board: None,
            revision: None,
        })?;
        ax.app.project_sync.hub_job = Some(("Opening…".into(), rx));
        ax.app.poll_project_sync(&ax.ctx);
        assert!(ax.app.project_sync.pending_coop_room.is_none());
        assert!(
            ax.app
                .project_sync
                .coop
                .error
                .as_deref()
                .is_some_and(|e| e.contains("room-42")),
            "expected sign-in error naming room-42, got {:?}",
            ax.app.project_sync.coop.error
        );
        // Wait for the background unauthenticated open to finish so step 2
        // does not hit OpenPathRequest::Busy on slower CI runners.
        ax.until("unauthenticated open finished", |ax| !ax.app.files.busy())?;
        ax.settle();

        // 2. Authenticated open binds awaiting_path, and once OpenPath loads the
        //    project, sync_active_board_and_review_target consumes pending_coop_room
        //    and triggers start_coop_room for room-42.
        let store_path = tmp.path().join("project-sync.json");
        ax.app.project_sync.store_path_override = Some(store_path);
        ax.app.project_sync.signed_in_override = Some(true);
        ax.app.project_sync.coop.error = None;
        ax.app.project_sync.pending_coop_room = Some(PendingCoopRoomJoin {
            project: pref.clone(),
            room_id: "room-42".into(),
            board: None,
            awaiting_path: None,
        });
        let rec = LocalSyncRecord::new_for_board(
            pref,
            SyncBoardSlug::main(),
            canonical_main_sha,
            SyncVisibility::Private,
            None,
            false,
            1_765_000_000,
            false,
        );
        let (tx2, rx2) = mpsc::channel();
        tx2.send(HubJobDone::OpenedProject {
            label: "alice/esp32-node".into(),
            path: auth_path.clone(),
            record: Some(rec),
            board: Some(SyncBoardSlug::main()),
            revision: Some(canonical_main_sha),
        })?;
        ax.app.project_sync.hub_job = Some(("Opening…".into(), rx2));
        ax.app.poll_project_sync(&ax.ctx);
        assert_eq!(
            ax.app
                .project_sync
                .pending_coop_room
                .as_ref()
                .and_then(|p| p.awaiting_path.as_deref()),
            Some(auth_path.as_path())
        );

        ax.until("opened project loaded and coop join triggered", |ax| {
            ax.app.files.path() == Some(auth_path.as_path())
                && ax.app.project_sync.pending_coop_room.is_none()
        })?;
        assert_eq!(
            ax.app.project_sync.coop.note.as_deref(),
            Some("Joining Co-op Room room-42…")
        );
        assert!(
            ax.app.project_sync.coop.error.is_none(),
            "unexpected coop error: {:?}",
            ax.app.project_sync.coop.error
        );
        Ok(())
    }

    /// HD2: Every Hub-emitted `sparksmith://` URI parses cleanly into a typed
    /// [`deep_link::DeepLink`] variant.
    #[test]
    fn deep_link_parses_all_hub_emitted_uris() -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            deep_link::parse("sparksmith://library")?,
            deep_link::DeepLink::OpenLibrary { query: None }
        );
        assert_eq!(
            deep_link::parse("sparksmith://library?q=4.7k%200603")?,
            deep_link::DeepLink::OpenLibrary {
                query: Some("4.7k 0603".into()),
            }
        );
        assert_eq!(
            deep_link::parse("sparksmith://library/generate")?,
            deep_link::DeepLink::OpenGenerator {
                generator: None,
                preset: None,
                params: Default::default(),
            }
        );
        assert_eq!(
            deep_link::parse("sparksmith://library/generate?generator=chip&preset=0603")?,
            deep_link::DeepLink::OpenGenerator {
                generator: Some("chip".into()),
                preset: Some("0603".into()),
                params: Default::default(),
            }
        );
        assert_eq!(
            deep_link::parse("sparksmith://library/generate/gull-wing?preset=soic-8")?,
            deep_link::DeepLink::OpenGenerator {
                generator: Some("gull-wing".into()),
                preset: Some("soic-8".into()),
                params: Default::default(),
            }
        );
        let mut expected_params = sparksmith_core::library::generated::GeneratorParams::new();
        expected_params.insert(
            "length".into(),
            sparksmith_core::library::generated::ParamValue::Int(1_600_000),
        );
        expected_params.insert(
            "width".into(),
            sparksmith_core::library::generated::ParamValue::Int(800_000),
        );
        assert_eq!(
            deep_link::parse(
                "sparksmith://library/generate?generator=chip&params=%7B%22length%22%3A1600000%2C%22width%22%3A800000%7D"
            )?,
            deep_link::DeepLink::OpenGenerator {
                generator: Some("chip".into()),
                preset: None,
                params: expected_params,
            }
        );
        assert!(
            deep_link::parse("sparksmith://library/generate?generator=chip&params=not-json")
                .is_err()
        );
        assert_eq!(
            deep_link::parse("sparksmith://assist/datasheet-to-component")?,
            deep_link::DeepLink::OpenDatasheetWorkflow { query: None }
        );
        assert_eq!(
            deep_link::parse("sparksmith://assist/datasheet-to-component?q=TPS63020")?,
            deep_link::DeepLink::OpenDatasheetWorkflow {
                query: Some("TPS63020".into()),
            }
        );
        assert_eq!(
            deep_link::parse(
                "sparksmith://open/part/sparksmith-generated-parts/chip-resistor-0603-091828?rev=1"
            )?,
            deep_link::DeepLink::OpenPart {
                folder: "sparksmith-generated-parts".into(),
                name: "chip-resistor-0603-091828".into(),
                version: Some("1".into()),
            }
        );

        // F3: Parse actual Hub-emitted review-pin URIs (both legacy `view=pcb`
        // and canonical `view=layout`, multi-board historic `board`+`rev`+`note`,
        // and 3D assembly pins with `z_nm`+`node`), plus all shared contract vectors.
        for &(input, canonical) in sparksmith_hub_contract::links::GOLDEN_PROJECT_DEEP_LINK_VECTORS
        {
            let parsed_in = deep_link::parse(input)?;
            let parsed_canon = deep_link::parse(canonical)?;
            assert_eq!(parsed_in, parsed_canon, "input={input}");
        }

        let legacy_hub_pin = deep_link::parse(&format!(
            "sparksmith://open/project/acme/blinky?rev={SAMPLE_SHA}&view=pcb&x_nm=34500000&y_nm=19250000&refdes=R1"
        ))?;
        assert_eq!(
            legacy_hub_pin,
            deep_link::DeepLink::OpenProject {
                project: SyncProjectRef {
                    publisher: SyncPublisherSlug::parse("acme").ok_or("pub")?,
                    project: SyncEntryName::parse("blinky").ok_or("proj")?,
                },
                revision: SyncHash::parse(SAMPLE_SHA),
                room: None,
                board: None,
                note: None,
                view: Some(deep_link::DeepLinkView::Layout),
                x_nm: Some(34_500_000),
                y_nm: Some(19_250_000),
                z_nm: None,
                node: None,
                refdes: Some("R1".into()),
            }
        );

        let multi_board_historic = deep_link::parse(
            "sparksmith://open/project/acme/multi-board?board=sensor-pod&rev=fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210&note=18&view=layout&x_nm=5000000&y_nm=8000000&refdes=C12",
        )?;
        assert_eq!(
            multi_board_historic,
            deep_link::DeepLink::OpenProject {
                project: SyncProjectRef {
                    publisher: SyncPublisherSlug::parse("acme").ok_or("pub")?,
                    project: SyncEntryName::parse("multi-board").ok_or("proj")?,
                },
                revision: SyncHash::parse(
                    "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210",
                ),
                room: None,
                board: SyncBoardSlug::parse("sensor-pod"),
                note: Some(18),
                view: Some(deep_link::DeepLinkView::Layout),
                x_nm: Some(5_000_000),
                y_nm: Some(8_000_000),
                z_nm: None,
                node: None,
                refdes: Some("C12".into()),
            }
        );

        let pin_3d = deep_link::parse(&format!(
            "sparksmith://open/project/acme/drone?board=carrier&rev={SAMPLE_SHA}&note=99&view=3d&x_nm=10500000&y_nm=-2250000&z_nm=4800000&node=pcb__carrier"
        ))?;
        assert_eq!(
            pin_3d,
            deep_link::DeepLink::OpenProject {
                project: SyncProjectRef {
                    publisher: SyncPublisherSlug::parse("acme").ok_or("pub")?,
                    project: SyncEntryName::parse("drone").ok_or("proj")?,
                },
                revision: SyncHash::parse(SAMPLE_SHA),
                room: None,
                board: SyncBoardSlug::parse("carrier"),
                note: Some(99),
                view: Some(deep_link::DeepLinkView::ThreeD),
                x_nm: Some(10_500_000),
                y_nm: Some(-2_250_000),
                z_nm: Some(4_800_000),
                node: Some("pcb__carrier".into()),
                refdes: None,
            }
        );
        Ok(())
    }

    /// HD2: Dispatching Hub deep links updates real desktop UI state:
    /// `OpenPart` pre-filters, triggers online/local lookup, and selects the
    /// exact target part; `OpenLibrary`, `OpenGenerator`, and
    /// `OpenDatasheetWorkflow` open their respective surfaces cleanly.
    #[test]
    fn deep_link_dispatch_open_part_library_generator_and_datasheet() -> Fallible {
        use sparksmith_automation::session::online::OnlineHit;
        use sparksmith_core::catalog::{CatalogEntry, Hit, Source};
        use sparksmith_core::ids::{DefinitionId, LibraryId, SourceLineageId};
        use sparksmith_core::{DefinitionKind, Revision};

        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.enter_home();

        // 1. OpenPart: switches to Schematic, opens palette pre-filtered to target,
        //    sets DeepLinkPartTarget, and selects the matching part when online/local
        //    results arrive (not just a toast!).
        ax.app
            .schematic
            .palette_mut()
            .set_online(Some("Sparksmith Hub".into()));
        let link = deep_link::parse(
            "sparksmith://open/part/sparksmith-generated-parts/chip-resistor-0603?version=2",
        )?;
        ax.app.dispatch_deep_link(&ax.ctx.clone(), link);
        assert_eq!(ax.app.stage, crate::app::WorkspaceStage::Project);
        assert_eq!(ax.app.workspace, Workspace::Schematic);
        assert!(ax.app.schematic.palette_ref().is_open());
        assert_eq!(ax.app.schematic.palette_ref().query(), "chip-resistor-0603");
        assert_eq!(
            ax.app.schematic.palette_ref().part_target(),
            Some(&crate::place_palette::DeepLinkPartTarget {
                folder: "sparksmith-generated-parts".into(),
                name: "chip-resistor-0603".into(),
                version: Some("2".into()),
            })
        );
        // Simulate an online reply containing a decoy + the exact requested publisher/name/rev.
        let generation = ax.app.schematic.palette_ref().online_generation();
        let make_online = |id: &str, name: &str, rev: u32, lineage: u128| OnlineHit {
            id: id.to_owned(),
            review: "reviewed".to_owned(),
            published_version: None,
            hit: Hit {
                tier: sparksmith_core::catalog::MatchTier::Exact,
                favourite: false,
                matched: Vec::new(),
                entry: CatalogEntry {
                    source: Source::Online(LibraryId(9)),
                    kind: DefinitionKind::Component,
                    lineage: DefinitionId(lineage as u64),
                    revision: Some(Revision(rev)),
                    name: name.to_owned(),
                    description: String::new(),
                    draft: false,
                    fields: Vec::new(),
                    packages: vec!["0603".into()],
                    badges: Default::default(),
                    used: 0,
                    manufacturer: None,
                    mpn: None,
                    implements: None,
                    source_lineage: Some(SourceLineageId(lineage)),
                    update: None,
                    origin: None,
                    shapes: Vec::new(),
                    generated: None,
                    takes: Vec::new(),
                    recipe: None,
                    fits: Vec::new(),
                    reference_blocks: Vec::new(),
                    advisory: None,
                },
            },
        };
        ax.app
            .schematic
            .palette_mut()
            .set_online_reply(crate::online_library::OnlineSearch {
                generation,
                text: "chip-resistor-0603".into(),
                result: Ok(sparksmith_automation::session::online::OnlineReport {
                    source: "Sparksmith Hub".into(),
                    total: 2,
                    results: vec![
                        make_online("other-pub/chip-resistor-0603", "chip-resistor-0603", 1, 101),
                        make_online(
                            "sparksmith-generated-parts/chip-resistor-0603",
                            "chip-resistor-0603",
                            2,
                            102,
                        ),
                    ],
                    ..Default::default()
                }),
            });
        ax.app.schematic.palette_mut().refresh_now(&ax.app.engine);
        let picked_hit = ax
            .app
            .schematic
            .palette_ref()
            .highlighted_hit()
            .ok_or("expected matching online part to be highlighted")?;
        assert_eq!(
            picked_hit.entry.source_lineage,
            Some(SourceLineageId(102)),
            "OpenPart must select exact publisher + name + revision match"
        );

        // 2. OpenLibrary: opens palette pre-filtered to query.
        ax.app.dispatch_deep_link(
            &ax.ctx.clone(),
            deep_link::parse("sparksmith://library?q=10k%200603")?,
        );
        assert_eq!(ax.app.workspace, Workspace::Schematic);
        assert!(ax.app.schematic.palette_ref().is_open());
        assert_eq!(ax.app.schematic.palette_ref().query(), "10k 0603");
        assert_eq!(ax.app.schematic.palette_ref().part_target(), None);

        // 3. OpenGenerator: switches to Component workspace, selects the
        //    requested generator, and applies Hub-supplied `params` rather than
        //    opening the generic gallery.
        ax.app
            .part
            .set_shelf(&crate::generators::Shelf::load_sync());
        ax.app.dispatch_deep_link(
            &ax.ctx.clone(),
            deep_link::parse(
                "sparksmith://library/generate?generator=chip&params=%7B%22length%22%3A2000000%2C%22width%22%3A1250000%7D",
            )?,
        );
        ax.settle();
        assert_eq!(ax.app.workspace, Workspace::Part);
        let ribbon = ax.app.part.ribbon(&ax.app.engine);
        let new_selected = ribbon
            .groups
            .iter()
            .flat_map(|g| g.tools.iter())
            .any(|t| t.id == "component-new" && t.selected);
        assert!(
            new_selected,
            "OpenGenerator must open the New component generator gallery"
        );
        assert_eq!(
            ax.app.part.gallery_chip(),
            Some("chip"),
            "OpenGenerator must pre-select the requested generator chip"
        );
        let req = ax
            .app
            .part
            .gallery_request()
            .ok_or("OpenGenerator must populate the generator form request")?;
        assert_eq!(req.generator, "chip");
        assert_eq!(
            req.params.get("length"),
            Some(&sparksmith_core::library::generated::ParamValue::Int(
                2_000_000
            )),
            "OpenGenerator must apply Hub-provided params into the gallery form"
        );
        assert_eq!(
            req.params.get("width"),
            Some(&sparksmith_core::library::generated::ParamValue::Int(
                1_250_000
            )),
        );

        // 4. OpenDatasheetWorkflow: opens & unfolds assistant and offers part-design workflow.
        let before_offers = ax.app.workflow_cards.offers();
        ax.app.dispatch_deep_link(
            &ax.ctx.clone(),
            deep_link::parse("sparksmith://assist/datasheet-to-component?q=TPS63020")?,
        );
        assert!(ax.app.assistant.open);
        assert!(!ax.app.assistant.folded);
        assert!(
            ax.app.workflow_cards.offers() > before_offers,
            "OpenDatasheetWorkflow must offer the part-design workflow card"
        );
        Ok(())
    }

    #[test]
    fn project_sync_e2ee_toggle_locks_on_when_org_requires_e2ee() -> Fallible {
        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.project_sync.signed_in_override = Some(true);
        ax.app.open_project_sync(&ax.ctx);
        ax.app.project_sync.visibility = Some(VisibilityChoice::Private);
        ax.app.project_sync.org_require_e2ee = false;
        ax.app.project_sync.e2ee_enabled = false;
        ax.settle();

        // When Private and org does not force E2EE, user sees the opt-in checkbox.
        ax.find(Role::CheckBox, "End-to-End Encrypted (Zero-Knowledge)")?;

        // When org_require_e2ee == true, toggle is automatically forced & locked ON.
        ax.app.project_sync.org_require_e2ee = true;
        ax.settle();
        assert!(ax.app.project_sync.e2ee_enabled);
        assert!(
            ax.find(Role::CheckBox, "End-to-End Encrypted (Zero-Knowledge)")
                .is_err(),
            "org require_e2ee must lock the toggle ON rather than letting the user uncheck it"
        );
        Ok(())
    }

    #[test]
    fn project_sync_renders_coop_room_section_and_top_bar_presence_pill() -> Fallible {
        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app
            .project_sync
            .set_test_signed_in_handle(Some("@alice".into()));
        ax.app.open_project_sync(&ax.ctx);
        ax.settle();

        // Offline Co-op Room section renders inside Project Sync…
        ax.find(Role::Button, "Join Co-op Room")?;

        // Activate a simulated Co-op Room with a remote peer on Layout ->
        // Project Sync shows Copy Invite Link & Leave Room, and top bar shows Live pill.
        let peer = CollabPresence {
            session_id: "sess-bob".into(),
            display_name: "bob".into(),
            role: sparksmith_core::collab::CollabRole::Editor,
            workspace: Some("layout".into()),
            cursor_nm: Some([10_000_000, 10_000_000]),
            selection: vec!["R1".into()],
            updated_at: 100,
            e2ee_epoch: None,
            ciphertext_b64: None,
        };
        ax.app.project_sync.set_test_coop_session(
            LiveSessionStatus::Connected {
                room_id: "room-demo".into(),
                role: sparksmith_core::collab::CollabRole::Owner,
                peer_count: 2,
                pending_ops: 0,
                server_seq: 9,
            },
            "sess-alice".into(),
            vec![peer],
            Some("sparksmith://open/project/alice/demo?room=room-demo".into()),
        );
        ax.settle();

        ax.find(Role::Button, "Copy Invite Link")?;
        ax.find(Role::Button, "Leave Room")?;
        ax.find(Role::Button, "Live · Owner · 2")?;

        // Leaving the room resets status to Offline and clears canvas presence.
        ax.app.leave_coop_room();
        ax.settle();
        assert_eq!(ax.app.project_sync.coop.status, LiveSessionStatus::Offline);
        assert!(ax.find(Role::Button, "Live · Owner · 2").is_err());
        Ok(())
    }

    /// GUI-15: `Initialize E2EE Key…` must propagate OS keychain storage
    /// failures cleanly without showing false success or opening the Recovery
    /// Key dialog, and must only open the dialog + return fingerprint on real
    /// storage success.
    #[test]
    fn gui15_e2ee_key_init_propagates_error_and_opens_modal_only_on_success() -> Fallible {
        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        let url = "https://hub.sparksmith.test";

        // 1. Simulated OS keychain failure: returns Err, no recovery modal, error recorded.
        let failed = ax.app.initialize_local_e2ee_key_with(
            url,
            |_| Ok(false),
            |_, _| Err("libsecret daemon unavailable".into()),
        );
        let err = failed
            .err()
            .ok_or("expected Err when keychain store fails")?;
        assert!(
            err.contains("libsecret daemon unavailable"),
            "must propagate keychain failure detail: {err}"
        );
        assert!(
            ax.app.project_sync.recovery_modal.is_none(),
            "recovery key modal must NOT open when keychain storage failed"
        );
        assert!(
            ax.app
                .project_sync
                .error
                .as_deref()
                .is_some_and(|e| e.contains("libsecret daemon unavailable")),
            "error must be stored for visibility"
        );

        // 2. Simulated OS keychain success: returns Ok(fingerprint), clears error, opens modal.
        let fp = ax
            .app
            .initialize_local_e2ee_key_with(url, |_| Ok(false), |_, _| Ok(()))
            .map_err(|e| format!("expected Ok on keychain success: {e}"))?;
        assert!(!fp.is_empty());
        assert!(ax.app.project_sync.error.is_none());
        let modal = ax
            .app
            .project_sync
            .recovery_modal
            .as_ref()
            .ok_or("recovery key modal must open on success")?;
        assert_eq!(modal.fingerprint, fp);
        Ok(())
    }

    #[test]
    fn sync01_initialize_local_e2ee_key_refuses_overwrite_when_key_exists() -> Fallible {
        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        let url = "https://hub.sparksmith.test";

        // 1. Existing key in OS keychain: refuse overwrite, leave key untouched, no modal.
        let mut store_called = false;
        let refused = ax.app.initialize_local_e2ee_key_with(
            url,
            |_| Ok(true),
            |_, _| {
                store_called = true;
                Ok(())
            },
        );
        let err = refused
            .err()
            .ok_or("SYNC-01: expected Err when an E2EE key already exists")?;
        assert!(
            !store_called,
            "SYNC-01: store closure must NEVER run when a key already exists"
        );
        assert!(
            err.to_ascii_lowercase().contains("re-wrap")
                && err.to_ascii_lowercase().contains("untouched"),
            "SYNC-01: error must explain rotation requires re-wrap and key is untouched: {err}"
        );
        assert!(ax.app.project_sync.recovery_modal.is_none());

        // 2. Unreadable keychain: fail closed, refuse overwrite.
        let mut store_called_on_err = false;
        let refused_err = ax.app.initialize_local_e2ee_key_with(
            url,
            |_| Err("keychain locked".into()),
            |_, _| {
                store_called_on_err = true;
                Ok(())
            },
        );
        assert!(refused_err.is_err());
        assert!(!store_called_on_err);
        assert!(ax.app.project_sync.recovery_modal.is_none());
        Ok(())
    }

    /// GUI-14: `Sparksmith Hub › Browse Hub › Refresh Hub` must show clear
    /// loading feedback while fetching, an explicit connected-empty status
    /// when the Hub returns 0 public boards, and an actionable error message
    /// when fetching fails (never stuck at "No community boards loaded yet").
    #[test]
    fn gui14_browse_hub_surfaces_loading_empty_and_error_feedback() -> Fallible {
        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.project_sync.signed_in_override = Some(false);
        ax.app.project_sync.open = true;
        ax.app.project_sync.tab = SyncTab::BrowseHub;

        // 1. Loading state: active hub_job shows Fetching/Refreshing feedback.
        let (tx, rx) = mpsc::channel();
        ax.app.project_sync.hub_loaded = true;
        ax.app.project_sync.hub_job = Some(("Loading Sparksmith Hub projects…".into(), rx));
        ax.settle();
        assert!(
            ax.texts
                .iter()
                .any(|t| t.contains("Fetching community boards")),
            "expected loading indicator while fetching: {:?}",
            ax.texts
        );
        assert!(
            ax.has(Role::Button, "Refreshing…"),
            "expected Refreshing… button while busy"
        );

        // 2. Completed with 0 community boards & no error: must NOT stay at "No community boards loaded yet".
        tx.send(HubJobDone::Loaded {
            my_projects: Vec::new(),
            community_projects: Vec::new(),
            error: None,
        })?;
        ax.settle();
        assert!(
            ax.texts
                .iter()
                .any(|t| t.contains("no public community boards are published yet")),
            "expected explicit connected-empty status: {:?}",
            ax.texts
        );
        assert!(
            !ax.texts
                .iter()
                .any(|t| t.contains("No community boards loaded yet")),
            "must not stay stuck on 'No community boards loaded yet': {:?}",
            ax.texts
        );

        // 3. Completed with an error: must surface the actionable error clearly.
        let (tx2, rx2) = mpsc::channel();
        ax.app.project_sync.hub_job = Some(("Loading Sparksmith Hub projects…".into(), rx2));
        tx2.send(HubJobDone::Loaded {
            my_projects: Vec::new(),
            community_projects: Vec::new(),
            error: Some("Hub returned HTTP 503 Service Unavailable".into()),
        })?;
        ax.settle();
        assert!(
            ax.texts
                .iter()
                .any(|t| t.contains("HTTP 503 Service Unavailable")),
            "expected actionable error message: {:?}",
            ax.texts
        );
        Ok(())
    }

    #[test]
    fn coop_room_ui_and_start_refuse_e2ee_projects_and_disconnect_when_e2ee_enabled() -> Fallible {
        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app
            .project_sync
            .set_test_signed_in_handle(Some("@alice".into()));
        let sha = SyncHash::parse(SAMPLE_SHA).ok_or("valid sample sha")?;
        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
            project: SyncEntryName::parse("secret-board").ok_or("proj")?,
        };
        ax.app.open_project_sync(&ax.ctx);
        ax.app.project_sync.record = Some(LocalSyncRecord::new_for_board(
            pref.clone(),
            SyncBoardSlug::main(),
            sha,
            SyncVisibility::Private,
            None,
            false,
            1_765_000_000,
            false,
        ));
        ax.app.project_sync.e2ee_enabled = false;
        ax.settle();

        // Baseline: non-E2EE synced project has `Join Co-op Room` enabled.
        let join_btn_plain = ax.find(Role::Button, "Join Co-op Room")?;
        assert!(
            !join_btn_plain.disabled,
            "Join Co-op Room should be enabled for a synced non-E2EE project"
        );

        // 1. Enabling E2EE disables `Join Co-op Room` and renders the inline explanation.
        if let Some(rec) = &mut ax.app.project_sync.record {
            rec.e2ee_enabled = true;
        }
        ax.app.project_sync.e2ee_enabled = true;
        ax.settle();

        let join_btn = ax.find(Role::Button, "Join Co-op Room")?;
        assert!(
            join_btn.disabled,
            "Join Co-op Room must be disabled for E2EE projects"
        );
        assert!(
            ax.texts.iter().any(|t| t
                .contains("Live Co-op Rooms are unavailable for end-to-end encrypted projects")),
            "expected inline E2EE explanation in Co-op Room section: {:?}",
            ax.texts
        );

        // 2. Direct call to `start_coop_room` refuses cleanly without starting a room.
        ax.app.start_coop_room(&ax.ctx);
        assert!(!ax.app.project_sync.coop.busy);
        assert!(ax.app.project_sync.coop.connecting.is_none());
        assert_eq!(ax.app.project_sync.coop.status, LiveSessionStatus::Offline);
        assert_eq!(
            ax.app.project_sync.coop.error.as_deref(),
            Some(E2EE_COLLAB_UNSUPPORTED_MESSAGE)
        );

        // 3. When a non-E2EE room is active and E2EE becomes enabled (e.g. via
        //    project policy refresh), the active room disconnects immediately!
        ax.app.project_sync.e2ee_enabled = false;
        if let Some(rec) = &mut ax.app.project_sync.record {
            rec.e2ee_enabled = false;
        }
        ax.app.project_sync.coop.error = None;
        ax.app.project_sync.set_test_coop_session(
            LiveSessionStatus::Connected {
                room_id: "room-live".into(),
                role: sparksmith_core::collab::CollabRole::Owner,
                peer_count: 2,
                pending_ops: 0,
                server_seq: 4,
            },
            "sess-alice".into(),
            Vec::new(),
            Some("sparksmith://open/project/alice/secret-board?room=room-live".into()),
        );
        ax.settle();
        assert!(matches!(
            ax.app.project_sync.coop.status,
            LiveSessionStatus::Connected { .. }
        ));

        let (tx, rx) = mpsc::channel();
        ax.app.project_sync.job = Some(("Refreshing…".into(), rx));
        tx.send(JobDone::Refreshed {
            target_project: pref.clone(),
            target_board: SyncBoardSlug::main(),
            opening_epoch: ax.app.project_sync.project_epoch,
            record: None,
            revisions: Vec::new(),
            share_url: None,
            e2ee_policy: Some(HubProjectE2eePolicy {
                enabled: true,
                allow_browser_preview: false,
                key_epoch: 1,
                org_escrow_pubkey_b64: None,
                expected_epoch: None,
            }),
            milestones: Vec::new(),
            org_policy: None,
            error: None,
        })?;
        ax.settle();
        assert!(ax.app.project_sync.e2ee_enabled);
        assert_eq!(
            ax.app.project_sync.coop.status,
            LiveSessionStatus::Offline,
            "active Co-op Room must immediately disconnect when E2EE becomes enabled"
        );
        assert_eq!(
            ax.app.project_sync.coop.error.as_deref(),
            Some(E2EE_COLLAB_UNSUPPORTED_MESSAGE)
        );

        // 4. Server-side `CoopConnectResult::E2eeUnsupported` also closes and marks E2EE active.
        ax.app.project_sync.e2ee_enabled = false;
        if let Some(rec) = &mut ax.app.project_sync.record {
            rec.e2ee_enabled = false;
        }
        let (ctx_tx, ctx_rx) = mpsc::channel();
        let binding = ax
            .app
            .current_coop_binding(pref.clone(), SyncBoardSlug::main(), sha);
        ax.app.project_sync.coop.busy = true;
        ax.app.project_sync.coop.pending_binding = Some(binding.clone());
        ax.app.project_sync.coop.connecting = Some(ctx_rx);
        ctx_tx.send(CoopConnectResult::E2eeUnsupported {
            binding,
            message: E2EE_COLLAB_UNSUPPORTED_MESSAGE.into(),
        })?;
        ax.settle();
        assert!(!ax.app.project_sync.coop.busy);
        assert!(ax.app.project_sync.e2ee_enabled);
        assert!(
            ax.app
                .project_sync
                .record
                .as_ref()
                .is_some_and(|r| r.e2ee_enabled)
        );
        assert_eq!(ax.app.project_sync.coop.status, LiveSessionStatus::Offline);
        assert_eq!(
            ax.app.project_sync.coop.error.as_deref(),
            Some(E2EE_COLLAB_UNSUPPORTED_MESSAGE)
        );
        Ok(())
    }

    #[test]
    fn coop_room_advances_seq_only_after_apply_and_halts_on_apply_failure_gap_or_resync() -> Fallible
    {
        use sparksmith_assist::collab_client::CollabIncomingOp;
        use sparksmith_core::Operation;
        use sparksmith_core::collab::{CollabOpEnvelope, CollabOpPayload, CollabRole};
        use sparksmith_core::commands::InstanceCommand;
        use sparksmith_core::schematic::SchematicCommand;

        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        let base_sha = SyncHash::parse(SAMPLE_SHA).ok_or("valid sample sha")?;
        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
            project: SyncEntryName::parse("demo").ok_or("proj")?,
        };
        ax.app.project_sync.record = Some(LocalSyncRecord::new_for_board(
            pref.clone(),
            SyncBoardSlug::main(),
            base_sha,
            SyncVisibility::Private,
            None,
            false,
            1_765_000_000,
            false,
        ));
        let make_incoming = |seq: u64, op: Operation| -> CollabIncomingOp {
            let envelope = CollabOpEnvelope {
                room_id: "room-sync-safety".into(),
                seq,
                client_op_id: format!("peer-op-{seq}"),
                actor: "sess-bob".into(),
                base_revision: base_sha,
                sent_at: 1_765_000_000 + seq,
                payload: CollabOpPayload {
                    operation: op.clone(),
                    id_lease: None,
                    assets: Vec::new(),
                    published_drafts: None,
                },
                e2ee_epoch: None,
                ciphertext_b64: None,
            };
            CollabIncomingOp {
                seq,
                actor: "sess-bob".into(),
                client_op_id: format!("peer-op-{seq}"),
                operation: op,
                assets: Vec::new(),
                envelope,
            }
        };

        // 1. Connect via CoopConnectResult::Connected starting at applied seq 0.
        let (handle, ops_tx, _events_tx, _out_rx) = CollabSessionHandle::for_test(
            "room-sync-safety",
            "sess-alice",
            CollabRole::Owner,
            base_sha,
            0,
        );
        let (conn_tx, conn_rx) = mpsc::channel();
        let binding = ax
            .app
            .current_coop_binding(pref.clone(), SyncBoardSlug::main(), base_sha);
        ax.app.project_sync.coop.busy = true;
        ax.app.project_sync.coop.pending_binding = Some(binding.clone());
        ax.app.project_sync.coop.connecting = Some(conn_rx);
        conn_tx.send(CoopConnectResult::Connected {
            handle: Box::new(handle),
            invite_url: "sparksmith://open/project/alice/demo?room=room-sync-safety".into(),
            binding,
        })?;
        ax.settle();

        assert!(matches!(
            ax.app.project_sync.coop.status,
            LiveSessionStatus::Connected { server_seq: 0, .. }
        ));
        assert!(ax.app.project_sync.coop.is_editing_live());

        // 2. Valid remote op seq=1 applies to Engine and advances server_seq to 1.
        ops_tx.send(make_incoming(
            1,
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Verified Seq 1".into(),
            }),
        ))?;
        ax.settle();
        assert_eq!(ax.app.engine.project().name, "Verified Seq 1");
        assert!(matches!(
            ax.app.project_sync.coop.status,
            LiveSessionStatus::Connected { server_seq: 1, .. }
        ));
        assert_eq!(
            ax.app
                .project_sync
                .coop
                .handle
                .as_ref()
                .map(CollabSessionHandle::applied_server_seq),
            Some(1)
        );

        // 3. Engine::apply failure on seq=2 (missing instance) + queued seq=3:
        //    must NOT apply seq=3, must halt Co-op Room, and must show resync banner!
        ops_tx.send(make_incoming(
            2,
            Operation::Instance(InstanceCommand::Remove { instance: 999_999 }),
        ))?;
        ops_tx.send(make_incoming(
            3,
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Must Not Apply After Failure".into(),
            }),
        ))?;
        ax.settle();

        assert_eq!(ax.app.engine.project().name, "Verified Seq 1");
        assert_eq!(ax.app.project_sync.coop.status, LiveSessionStatus::Offline);
        assert!(ax.app.project_sync.coop.handle.is_none());
        assert!(!ax.app.project_sync.coop.is_editing_live());
        assert!(
            !ax.app.project_sync.e2ee_enabled,
            "resync pause must not falsely flag project as E2EE"
        );
        let apply_err = ax
            .app
            .project_sync
            .coop
            .error
            .as_deref()
            .ok_or("expected resync banner after Engine::apply failure")?;
        assert!(
            apply_err.contains("Co-op Room paused: document fell out of sync")
                && apply_err.contains("Pull/reopen the latest revision to rejoin."),
            "unexpected resync banner: {apply_err}"
        );

        // 4. Sequence gap (seq=5 when at seq=0) must NOT mutate Engine and must halt with resync banner.
        let (handle2, ops_tx2, _events_tx2, _out_rx2) = CollabSessionHandle::for_test(
            "room-sync-safety",
            "sess-alice",
            CollabRole::Owner,
            base_sha,
            0,
        );
        let (conn_tx2, conn_rx2) = mpsc::channel();
        let binding2 = ax
            .app
            .current_coop_binding(pref.clone(), SyncBoardSlug::main(), base_sha);
        ax.app.project_sync.coop.pending_binding = Some(binding2.clone());
        ax.app.project_sync.coop.connecting = Some(conn_rx2);
        conn_tx2.send(CoopConnectResult::Connected {
            handle: Box::new(handle2),
            invite_url: "sparksmith://open/project/alice/demo?room=room-sync-safety".into(),
            binding: binding2,
        })?;
        ax.settle();

        ops_tx2.send(make_incoming(
            5,
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Skipped Gap Op".into(),
            }),
        ))?;
        ax.settle();

        assert_eq!(ax.app.engine.project().name, "Verified Seq 1");
        assert_eq!(ax.app.project_sync.coop.status, LiveSessionStatus::Offline);
        let gap_err = ax
            .app
            .project_sync
            .coop
            .error
            .as_deref()
            .ok_or("expected resync banner on sequence gap")?;
        assert!(
            gap_err.contains("Co-op Room paused: document fell out of sync")
                && gap_err.contains("sequence gap"),
            "unexpected gap banner: {gap_err}"
        );

        // 5. Mid-session CollabEvent::ResyncRequired halts Co-op Room cleanly and surfaces banner.
        let (handle3, _ops_tx3, events_tx3, _out_rx3) = CollabSessionHandle::for_test(
            "room-sync-safety",
            "sess-alice",
            CollabRole::Owner,
            base_sha,
            0,
        );
        let (conn_tx3, conn_rx3) = mpsc::channel();
        let binding3 = ax
            .app
            .current_coop_binding(pref.clone(), SyncBoardSlug::main(), base_sha);
        ax.app.project_sync.coop.pending_binding = Some(binding3.clone());
        ax.app.project_sync.coop.connecting = Some(conn_rx3);
        conn_tx3.send(CoopConnectResult::Connected {
            handle: Box::new(handle3),
            invite_url: "sparksmith://open/project/alice/demo?room=room-sync-safety".into(),
            binding: binding3,
        })?;
        ax.settle();

        events_tx3.send(CollabEvent::ResyncRequired {
            message: format_resync_required_message("journal truncated by server"),
        })?;
        ax.settle();

        assert_eq!(ax.app.project_sync.coop.status, LiveSessionStatus::Offline);
        assert!(!ax.app.project_sync.e2ee_enabled);
        let ev_err = ax
            .app
            .project_sync
            .coop
            .error
            .as_deref()
            .ok_or("expected resync banner on CollabEvent::ResyncRequired")?;
        assert!(
            ev_err.contains("Co-op Room paused: document fell out of sync")
                && ev_err.contains("journal truncated by server"),
            "unexpected event banner: {ev_err}"
        );
        Ok(())
    }

    #[test]
    fn desktop_sync_board_identity_follows_active_workspace_board() -> Fallible {
        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app
            .project_sync
            .set_test_signed_in_handle(Some("@alice".into()));
        let sha = SyncHash::parse(SAMPLE_SHA).ok_or("valid sample sha")?;
        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
            project: SyncEntryName::parse("dual-board").ok_or("proj")?,
        };
        assert_eq!(ax.app.active_sync_board_slug()?.as_str(), "main");

        // Record sync head ONLY for `main`.
        ax.app.project_sync.record = Some(LocalSyncRecord::new_for_board(
            pref,
            SyncBoardSlug::main(),
            sha,
            SyncVisibility::Private,
            None,
            false,
            1_765_000_000,
            false,
        ));

        // Add & switch to sibling board `sensor` -> active sync slug switches to `sensor`.
        let outgoing = ax.app.capture_board_view();
        let (_, view) = ax.app.project_workspace.add_board(
            "Sensor",
            Some("sensor"),
            &mut ax.app.engine,
            outgoing,
        )?;
        ax.app.restore_board_view(view);
        assert_eq!(ax.app.active_sync_board_slug()?.as_str(), "sensor");

        // Attempting Co-op join on unsynced `sensor` refuses cleanly instead of joining `main`!
        ax.app.start_coop_room(&ax.ctx);
        let err = ax
            .app
            .project_sync
            .coop
            .error
            .as_deref()
            .ok_or("expected unsynced board refusal")?;
        assert!(
            err.contains("Sync board 'sensor' once"),
            "unexpected coop error: {err}"
        );
        assert!(!ax.app.project_sync.coop.busy);
        Ok(())
    }

    #[test]
    fn coop_c3_provisional_reconciliation_undo_redo_automated_viewer_and_resync_ui() -> Fallible {
        use sparksmith_assist::collab_client::CollabIncomingOp;
        use sparksmith_core::Operation;
        use sparksmith_core::collab::{CollabOpEnvelope, CollabOpPayload, CollabRole};
        use sparksmith_core::layout::LayoutCommand;
        use sparksmith_core::layout::arrange::PartMove;
        use sparksmith_core::model::Layer;
        use sparksmith_core::schematic::SchematicCommand;

        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app
            .project_sync
            .set_test_signed_in_handle(Some("@alice".into()));
        let base_sha = SyncHash::parse(SAMPLE_SHA).ok_or("valid sample sha")?;
        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
            project: SyncEntryName::parse("coop-c3").ok_or("proj")?,
        };
        let sync_rec = LocalSyncRecord::new_for_board(
            pref.clone(),
            SyncBoardSlug::main(),
            base_sha,
            SyncVisibility::Private,
            None,
            false,
            1_765_000_000,
            false,
        );
        ax.app.open_project_sync(&ax.ctx);
        ax.app.project_sync.record = Some(sync_rec);
        ax.settle();

        let r1 = ax.app.engine.project().instances[0].id;
        let r2 = ax.app.engine.project().instances[1].id;

        let make_remote = |seq: u64, actor: &str, client_op_id: &str, op: Operation| {
            let envelope = CollabOpEnvelope {
                room_id: "room-c3".into(),
                seq,
                client_op_id: client_op_id.into(),
                actor: actor.into(),
                base_revision: base_sha,
                sent_at: 1_765_000_100 + seq,
                payload: CollabOpPayload {
                    operation: op.clone(),
                    id_lease: None,
                    assets: Vec::new(),
                    published_drafts: None,
                },
                e2ee_epoch: None,
                ciphertext_b64: None,
            };
            CollabIncomingOp {
                seq,
                actor: actor.into(),
                client_op_id: client_op_id.into(),
                operation: op,
                assets: Vec::new(),
                envelope,
            }
        };

        // 1. Connect as Owner and submit provisional local edit + automated edit.
        let (handle, ops_tx, _events_tx, out_rx) =
            CollabSessionHandle::for_test("room-c3", "sess-alice", CollabRole::Owner, base_sha, 0);
        let (conn_tx, conn_rx) = mpsc::channel();
        let binding = ax
            .app
            .current_coop_binding(pref.clone(), SyncBoardSlug::main(), base_sha);
        ax.app.project_sync.coop.pending_binding = Some(binding.clone());
        ax.app.project_sync.coop.connecting = Some(conn_rx);
        conn_tx.send(CoopConnectResult::Connected {
            handle: Box::new(handle),
            invite_url: "sparksmith://open/project/alice/coop-c3?room=room-c3".into(),
            binding,
        })?;
        ax.settle();

        ax.app
            .coop_apply_local_op(Operation::Schematic(SchematicCommand::RenameProject {
                name: "Alice Provisional".into(),
            }))?;
        ax.app
            .coop_apply_automated_ops(vec![Operation::Layout(LayoutCommand::MoveParts {
                moves: vec![PartMove {
                    instance: r1,
                    position: [22.0, 16.0],
                    rotation_deg: 90.0,
                    layer: Layer::Top,
                }],
                copper: None,
            })])?;
        assert!(matches!(
            ax.app.project_sync.coop.status,
            LiveSessionStatus::Connected {
                pending_ops: 2,
                server_seq: 0,
                ..
            }
        ));

        let frame1 = out_rx.try_recv()?;
        let frame2 = out_rx.try_recv()?;
        let sparksmith_assist::collab_client::CollabWsFrame::Op(env_a1) = frame1 else {
            return Err("expected Op frame 1".into());
        };
        let sparksmith_assist::collab_client::CollabWsFrame::Op(env_a2) = frame2 else {
            return Err("expected Op frame 2".into());
        };

        // Peer Bob commits seq 1 (same field RenameProject!) and seq 2 (MoveParts R2)
        // BEFORE Alice's ops echo back as seq 3 and seq 4!
        ops_tx.send(make_remote(
            1,
            "sess-bob",
            "bob-1",
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Bob First".into(),
            }),
        ))?;
        ops_tx.send(make_remote(
            2,
            "sess-bob",
            "bob-2",
            Operation::Layout(LayoutCommand::MoveParts {
                moves: vec![PartMove {
                    instance: r2,
                    position: [34.0, 18.0],
                    rotation_deg: 180.0,
                    layer: Layer::Top,
                }],
                copper: None,
            }),
        ))?;
        let mut echo_a1 = env_a1.clone();
        echo_a1.seq = 3;
        ops_tx.send(CollabIncomingOp {
            seq: 3,
            actor: echo_a1.actor.clone(),
            client_op_id: echo_a1.client_op_id.clone(),
            operation: echo_a1.payload.operation.clone(),
            assets: Vec::new(),
            envelope: echo_a1,
        })?;
        let mut echo_a2 = env_a2.clone();
        echo_a2.seq = 4;
        ops_tx.send(CollabIncomingOp {
            seq: 4,
            actor: echo_a2.actor.clone(),
            client_op_id: echo_a2.client_op_id.clone(),
            operation: echo_a2.payload.operation.clone(),
            assets: Vec::new(),
            envelope: echo_a2,
        })?;
        ax.settle();

        // Provisional queue drained cleanly, Alice's later Rename wins, R1 AND R2 moves both kept!
        assert_eq!(ax.app.engine.project().name, "Alice Provisional");
        assert_eq!(
            ax.app
                .engine
                .project()
                .placement_of(r1)
                .ok_or("R1")?
                .position_mm(),
            [22.0, 16.0]
        );
        assert_eq!(
            ax.app
                .engine
                .project()
                .placement_of(r2)
                .ok_or("R2")?
                .position_mm(),
            [34.0, 18.0]
        );
        assert!(matches!(
            ax.app.project_sync.coop.status,
            LiveSessionStatus::Connected {
                pending_ops: 0,
                server_seq: 4,
                ..
            }
        ));

        // 2. Per-user compensating undo & redo reverts ONLY Alice's R1 move while preserving Bob's R2!
        assert_eq!(ax.app.coop_undo_local()?, 1);
        assert_eq!(
            ax.app
                .engine
                .project()
                .placement_of(r1)
                .ok_or("R1")?
                .position_mm(),
            [8.0, 8.0]
        );
        assert_eq!(
            ax.app
                .engine
                .project()
                .placement_of(r2)
                .ok_or("R2")?
                .position_mm(),
            [34.0, 18.0]
        );
        let sparksmith_assist::collab_client::CollabWsFrame::Op(mut undo_env) =
            out_rx.try_recv()?
        else {
            return Err("expected undo Op frame".into());
        };
        undo_env.seq = 5;
        ops_tx.send(CollabIncomingOp {
            seq: 5,
            actor: undo_env.actor.clone(),
            client_op_id: undo_env.client_op_id.clone(),
            operation: undo_env.payload.operation.clone(),
            assets: Vec::new(),
            envelope: undo_env,
        })?;
        ax.settle();

        assert_eq!(ax.app.coop_redo_local()?, 1);
        assert_eq!(
            ax.app
                .engine
                .project()
                .placement_of(r1)
                .ok_or("R1")?
                .position_mm(),
            [22.0, 16.0]
        );
        let sparksmith_assist::collab_client::CollabWsFrame::Op(mut redo_env) =
            out_rx.try_recv()?
        else {
            return Err("expected redo Op frame".into());
        };
        redo_env.seq = 6;
        ops_tx.send(CollabIncomingOp {
            seq: 6,
            actor: redo_env.actor.clone(),
            client_op_id: redo_env.client_op_id.clone(),
            operation: redo_env.payload.operation.clone(),
            assets: Vec::new(),
            envelope: redo_env,
        })?;
        ax.settle();
        assert!(matches!(
            ax.app.project_sync.coop.status,
            LiveSessionStatus::Connected {
                pending_ops: 0,
                server_seq: 6,
                ..
            }
        ));

        // 3. Unresolvable provisional conflict (place unwired label, then local MoveLabel
        //    vs peer RemoveLabel) must pause fail-closed and render the 1-click "Resync from Hub" banner!
        let placed_lbl =
            ax.app
                .coop_apply_local_op(Operation::Schematic(SchematicCommand::PlaceLabel {
                    sheet: None,
                    name: "TMP_CONFLICT".into(),
                    kind: sparksmith_core::model::LabelKind::Local,
                    position: sparksmith_core::units::PointNm::from_mm_f64_rounded([6.0, 6.0])?,
                    rotation: Default::default(),
                    attach: None,
                }))?;
        let sparksmith_core::Outcome::LabelPlaced { label: lbl_id } = placed_lbl else {
            return Err("expected LabelPlaced".into());
        };
        let sparksmith_assist::collab_client::CollabWsFrame::Op(mut place_env) =
            out_rx.try_recv()?
        else {
            return Err("expected PlaceLabel Op frame".into());
        };
        place_env.seq = 7;
        ops_tx.send(CollabIncomingOp {
            seq: 7,
            actor: place_env.actor.clone(),
            client_op_id: place_env.client_op_id.clone(),
            operation: place_env.payload.operation.clone(),
            assets: Vec::new(),
            envelope: place_env,
        })?;
        ax.settle();

        ax.app
            .coop_apply_local_op(Operation::Schematic(SchematicCommand::MoveLabel {
                label: lbl_id,
                position: sparksmith_core::units::PointNm::from_mm_f64_rounded([10.0, 10.0])?,
            }))?;
        ops_tx.send(make_remote(
            8,
            "sess-bob",
            "bob-delete-label",
            Operation::Schematic(SchematicCommand::RemoveLabel { label: lbl_id }),
        ))?;
        ax.settle();

        assert_eq!(ax.app.project_sync.coop.status, LiveSessionStatus::Offline);
        assert!(ax.app.project_sync.coop.resync_banner.is_some());
        ax.settle();
        assert!(
            ax.texts
                .iter()
                .any(|t| t.to_ascii_lowercase().contains("co-op room (experimental)")),
            "Co-op Room must stay explicitly labeled Experimental: {:?}",
            ax.texts
        );
        let resync_btn = ax.find(Role::Button, "Resync from Hub")?;
        assert!(!resync_btn.disabled, "Resync from Hub CTA must be enabled");
        ax.click(Role::Button, "Resync from Hub")?;
        assert!(ax.app.project_sync.coop.pending_resync_pull);

        // 4. Read-only Viewer enforces ceiling on local ops, undo/redo, AND direct engine edits.
        let (viewer_handle, viewer_ops_tx, _viewer_events_tx, viewer_out_rx) =
            CollabSessionHandle::for_test("room-c3", "sess-carol", CollabRole::Viewer, base_sha, 0);
        let (v_tx, v_rx) = mpsc::channel();
        let v_binding = ax
            .app
            .current_coop_binding(pref.clone(), SyncBoardSlug::main(), base_sha);
        ax.app.project_sync.coop.pending_binding = Some(v_binding.clone());
        ax.app.project_sync.coop.connecting = Some(v_rx);
        v_tx.send(CoopConnectResult::Connected {
            handle: Box::new(viewer_handle),
            invite_url: "sparksmith://open/project/alice/coop-c3?room=room-c3".into(),
            binding: v_binding,
        })?;
        ax.settle();
        assert!(!ax.app.project_sync.coop.is_editing_live());
        assert!(
            ax.texts.iter().any(|t| t.contains("Read-only Viewer")),
            "Viewer must see clear read-only UI indication: {:?}",
            ax.texts
        );

        let viewer_write =
            ax.app
                .coop_apply_local_op(Operation::Schematic(SchematicCommand::RenameProject {
                    name: "Viewer Hijack".into(),
                }));
        assert!(viewer_write.is_err_and(|e| e.is_read_only()));
        assert!(ax.app.coop_undo_local().is_err_and(|e| e.is_read_only()));
        assert!(ax.app.coop_redo_local().is_err_and(|e| e.is_read_only()));
        assert!(viewer_out_rx.try_recv().is_err());

        // Viewer still receives remote peer edits cleanly!
        viewer_ops_tx.send(make_remote(
            1,
            "sess-bob",
            "bob-viewer-1",
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Viewer Saw Peer Edit".into(),
            }),
        ))?;
        ax.settle();
        assert_eq!(ax.app.engine.project().name, "Viewer Saw Peer Edit");
        Ok(())
    }

    #[test]
    fn board_scoped_review_signoff_targets_sensor_after_syncing_main_and_rejects_delayed_responses()
    -> Fallible {
        use sparksmith_assist::hub_review::{
            HubReviewClient, ReviewDecision, ReviewDiscipline, WorkspaceRole, WorkspaceSummary,
        };
        use sparksmith_assist::model::keys::Secret;
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let base_url = format!("http://{addr}");

        let sha_sensor =
            SyncHash::parse("1111111111111111111111111111111111111111111111111111111111111111")
                .ok_or("sensor sha")?;
        let sha_main =
            SyncHash::parse("2222222222222222222222222222222222222222222222222222222222222222")
                .ok_or("main sha")?;
        let sensor_slug = SyncBoardSlug::parse("sensor").ok_or("sensor slug")?;
        let main_slug = SyncBoardSlug::main();
        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
            project: SyncEntryName::parse("dual").ok_or("proj")?,
        };

        // Mock Hub capturing two sign-off POSTs (distinct hashes, then identical hashes).
        let server = std::thread::spawn(move || -> Result<Vec<String>, String> {
            let mut bodies = Vec::new();
            for i in 0..2 {
                let (mut stream, _) = listener.accept().map_err(|e| e.to_string())?;
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let header_end = loop {
                    let n = stream.read(&mut buf).map_err(|e| e.to_string())?;
                    if n == 0 {
                        return Err("unexpected EOF reading HTTP headers".into());
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&raw[..header_end]);
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while raw.len() < header_end + content_len {
                    let n = stream.read(&mut buf).map_err(|e| e.to_string())?;
                    if n == 0 {
                        return Err("unexpected EOF reading HTTP body".into());
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                let body = String::from_utf8_lossy(&raw[header_end..header_end + content_len])
                    .into_owned();
                bodies.push(body);
                let reply = format!(
                    r#"{{"review":{{"id":{},"board":"sensor","revision_sha":"{sha_sensor}","reviewer_email":"alice@acme.com","discipline":"ee","decision":"approved","summary":"ok","created_at":1765200300}}}}"#,
                    i + 1
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply.len(),
                    reply
                );
                stream
                    .write_all(resp.as_bytes())
                    .map_err(|e| e.to_string())?;
                stream.flush().map_err(|e| e.to_string())?;
            }
            Ok(bodies)
        });

        // 1. Sync `sensor`, THEN sync `main` (which used to clobber global `last_sha256`!).
        let mut rec = LocalSyncRecord::new_for_board(
            pref.clone(),
            sensor_slug.clone(),
            sha_sensor,
            SyncVisibility::Private,
            None,
            false,
            100,
            false,
        );
        rec.record_board_push(main_slug.clone(), sha_main, 200);
        assert_eq!(rec.parent_for_board(&sensor_slug), Some(sha_sensor));
        assert_eq!(rec.parent_for_board(&main_slug), Some(sha_main));

        // 2. Return to `sensor` and submit sign-off -> MUST target `sensor` + `sha_sensor` (NEVER `main`!).
        let client = HubReviewClient::new(&base_url, Secret::new("tok_r2").ok_or("tok")?)?;
        let sensor_head = rec.parent_for_board(&sensor_slug).ok_or("sensor head")?;
        let done1 = run_review_action_with_client(
            &client,
            &pref,
            &sensor_slug,
            sensor_head,
            1,
            ReviewAction::SubmitSignOff {
                discipline: ReviewDiscipline::Ee,
                decision: ReviewDecision::Approved,
                summary: "Sensor power tree verified".into(),
            },
        );
        assert!(matches!(done1, ReviewJobDone::Mutated { .. }));

        // 3. Repeat when `main` and `sensor` have IDENTICAL hashes -> still explicitly targets `sensor`!
        rec.record_board_push(main_slug.clone(), sha_sensor, 300);
        let done2 = run_review_action_with_client(
            &client,
            &pref,
            &sensor_slug,
            rec.parent_for_board(&sensor_slug).ok_or("sensor head")?,
            1,
            ReviewAction::SubmitSignOff {
                discipline: ReviewDiscipline::Dfm,
                decision: ReviewDecision::Approved,
                summary: "Identical hash still scoped to sensor".into(),
            },
        );
        assert!(matches!(done2, ReviewJobDone::Mutated { .. }));

        let recorded_bodies = server.join().map_err(|_| "server panicked")??;
        assert_eq!(recorded_bodies.len(), 2);
        for body in &recorded_bodies {
            let parsed: serde_json::Value = serde_json::from_str(body)?;
            assert_eq!(
                parsed["board"], "sensor",
                "sign-off must target sensor: {body}"
            );
            assert_eq!(
                parsed["revision_sha"],
                sha_sensor.to_string(),
                "sign-off must target sensor's hash: {body}"
            );
        }

        // 4. Delayed history & review responses for `sensor` after switching to `main` MUST be rejected!
        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app
            .project_sync
            .set_test_signed_in_handle(Some("@alice".into()));
        ax.app.project_sync.record = Some(rec);
        let outgoing = ax.app.capture_board_view();
        let (_, view) = ax.app.project_workspace.add_board(
            "Sensor",
            Some("sensor"),
            &mut ax.app.engine,
            outgoing,
        )?;
        ax.app.restore_board_view(view);
        ax.settle();
        let sensor_epoch = ax.app.project_sync.project_epoch;
        assert_eq!(ax.app.active_sync_board_slug()?.as_str(), "sensor");

        // Switch back to `main` BEFORE delayed `sensor` responses arrive.
        let out_sensor = ax.app.capture_board_view();
        let main_view =
            ax.app
                .project_workspace
                .switch_to("main", &mut ax.app.engine, out_sensor)?;
        ax.app.restore_board_view(main_view);
        ax.settle();
        assert_eq!(ax.app.active_sync_board_slug()?.as_str(), "main");
        assert!(ax.app.project_sync.project_epoch > sensor_epoch);

        let (hist_tx, hist_rx) = mpsc::channel();
        ax.app.project_sync.job = Some(("Delayed sensor refresh".into(), hist_rx));
        hist_tx.send(JobDone::Refreshed {
            target_project: pref.clone(),
            target_board: sensor_slug.clone(),
            opening_epoch: sensor_epoch,
            record: None,
            revisions: vec![SyncOwnerRevision {
                revision: sparksmith_hub_contract::project::RevisionInfo {
                    sha256: sha_sensor,
                    parent: None,
                    bytes: 42,
                    uploaded_at: 100,
                    eco: None,
                    e2ee_assets: None,
                    public_fab_zip_sha256: None,
                    fab_compatibility: Vec::new(),
                },
                machine: sparksmith_hub_contract::publish::Text::new("bench").ok_or("machine")?,
            }],
            share_url: None,
            e2ee_policy: None,
            milestones: Vec::new(),
            org_policy: None,
            error: None,
        })?;

        let (rev_tx, rev_rx) = mpsc::channel();
        ax.app.project_sync.review_job = Some(rev_rx);
        rev_tx.send(ReviewJobDone::LoadedWorkspace {
            target_project: pref.clone(),
            target_board: sensor_slug,
            target_revision: sha_sensor,
            opening_epoch: sensor_epoch,
            summary: Box::new(WorkspaceSummary {
                project: pref,
                visibility: SyncVisibility::Private,
                licence: None,
                role: WorkspaceRole::Owner,
                board: Some(SyncBoardSlug::parse("sensor").ok_or("sensor")?),
                latest: None,
                revisions: 1,
                open_notes: 3,
                total_notes: 3,
                docs: 0,
                latest_reviews: Default::default(),
                project_reviews: None,
            }),
            notes: Vec::new(),
            reviews: None,
            docs: Vec::new(),
        })?;
        ax.settle();

        assert!(
            ax.app.project_sync.revisions.is_empty(),
            "delayed history response for sensor MUST NOT overwrite main's revisions"
        );
        assert!(
            ax.app.project_sync.review_state.summary.is_none(),
            "delayed review workspace response for sensor MUST NOT overwrite main's reviews"
        );
        Ok(())
    }

    #[test]
    fn coop_delayed_join_and_remote_op_for_board_a_leave_board_b_byte_identical() -> Fallible {
        use sparksmith_assist::collab_client::CollabIncomingOp;
        use sparksmith_core::Operation;
        use sparksmith_core::collab::{CollabOpEnvelope, CollabOpPayload, CollabRole};
        use sparksmith_core::schematic::SchematicCommand;

        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app
            .project_sync
            .set_test_signed_in_handle(Some("@alice".into()));
        let sha_a =
            SyncHash::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                .ok_or("sha a")?;
        let sha_b =
            SyncHash::parse("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
                .ok_or("sha b")?;
        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
            project: SyncEntryName::parse("coop-iso").ok_or("proj")?,
        };
        let sensor_slug = SyncBoardSlug::parse("sensor").ok_or("sensor")?;
        let main_slug = SyncBoardSlug::main();

        let mut rec = LocalSyncRecord::new_for_board(
            pref.clone(),
            main_slug.clone(),
            sha_b,
            SyncVisibility::Private,
            None,
            false,
            100,
            false,
        );
        rec.record_board_push(sensor_slug.clone(), sha_a, 200);
        ax.app.project_sync.record = Some(rec);

        // Give Board B (`main`) a distinct name and snapshot its exact canonical JSON bytes.
        let rev_b = ax.app.engine.revision();
        ax.app.engine.apply(
            rev_b,
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Board B Main".into(),
            }),
        )?;
        let board_b_expected_json = serde_json::to_vec(ax.app.engine.project())?;

        // Create and switch to Board A (`sensor`).
        let outgoing = ax.app.capture_board_view();
        let (_, view) = ax.app.project_workspace.add_board(
            "Sensor A",
            Some("sensor"),
            &mut ax.app.engine,
            outgoing,
        )?;
        ax.app.restore_board_view(view);
        ax.settle();
        assert_eq!(ax.app.active_sync_board_slug()?.as_str(), "sensor");

        // Scenario 1: Pending join started for Board A (`sensor`), user switches to Board B (`main`),
        // THEN delayed `CoopConnectResult::Connected` for Board A arrives -> MUST be discarded!
        let (handle_a_delayed, _ops_tx_delayed, _ev_tx_delayed, _out_rx_delayed) =
            CollabSessionHandle::for_test_board(
                "room-sensor-delayed",
                sensor_slug.clone(),
                "sess-a",
                CollabRole::Owner,
                sha_a,
                0,
            );
        let binding_a = ax
            .app
            .current_coop_binding(pref.clone(), sensor_slug.clone(), sha_a);
        let (conn_tx, conn_rx) = mpsc::channel();
        ax.app.project_sync.coop.busy = true;
        ax.app.project_sync.coop.pending_binding = Some(binding_a.clone());
        ax.app.project_sync.coop.connecting = Some(conn_rx);

        // Switch to Board B (`main`) BEFORE the join resolves.
        let out_a = ax.app.capture_board_view();
        let view_b = ax
            .app
            .project_workspace
            .switch_to("main", &mut ax.app.engine, out_a)?;
        ax.app.restore_board_view(view_b);
        conn_tx.send(CoopConnectResult::Connected {
            handle: Box::new(handle_a_delayed),
            invite_url: "sparksmith://open/project/alice/coop-iso?room=room-sensor-delayed".into(),
            binding: binding_a,
        })?;
        ax.settle();

        assert_eq!(ax.app.project_sync.coop.status, LiveSessionStatus::Offline);
        assert!(ax.app.project_sync.coop.handle.is_none());
        assert_eq!(
            serde_json::to_vec(ax.app.engine.project())?,
            board_b_expected_json,
            "delayed join for Board A must leave Board B byte-identical"
        );

        // Scenario 2: Connected live on Board A (`sensor`), user switches to Board B (`main`)
        // while a remote op for Board A is queued -> MUST disconnect stale room and leave Board B byte-identical!
        let out_b = ax.app.capture_board_view();
        let view_a = ax
            .app
            .project_workspace
            .switch_to("sensor", &mut ax.app.engine, out_b)?;
        ax.app.restore_board_view(view_a);
        ax.settle();

        let (handle_a_live, ops_tx_live, _ev_tx_live, _out_rx_live) =
            CollabSessionHandle::for_test_board(
                "room-sensor-live",
                sensor_slug.clone(),
                "sess-a2",
                CollabRole::Owner,
                sha_a,
                0,
            );
        let binding_a2 = ax
            .app
            .current_coop_binding(pref.clone(), sensor_slug.clone(), sha_a);
        let (conn_tx2, conn_rx2) = mpsc::channel();
        ax.app.project_sync.coop.pending_binding = Some(binding_a2.clone());
        ax.app.project_sync.coop.connecting = Some(conn_rx2);
        conn_tx2.send(CoopConnectResult::Connected {
            handle: Box::new(handle_a_live),
            invite_url: "sparksmith://open/project/alice/coop-iso?room=room-sensor-live".into(),
            binding: binding_a2,
        })?;
        ax.settle();
        assert!(ax.app.project_sync.coop.is_editing_live());

        // Switch to Board B (`main`) and immediately deliver a remote op targeting Board A!
        let out_a2 = ax.app.capture_board_view();
        let view_b2 = ax
            .app
            .project_workspace
            .switch_to("main", &mut ax.app.engine, out_a2)?;
        ax.app.restore_board_view(view_b2);

        let hijack_op = Operation::Schematic(SchematicCommand::RenameProject {
            name: "BOARD A HIJACKED BOARD B".into(),
        });
        ops_tx_live.send(CollabIncomingOp {
            seq: 1,
            actor: "sess-peer".into(),
            client_op_id: "peer-hijack-1".into(),
            operation: hijack_op.clone(),
            assets: Vec::new(),
            envelope: CollabOpEnvelope {
                room_id: "room-sensor-live".into(),
                seq: 1,
                client_op_id: "peer-hijack-1".into(),
                actor: "sess-peer".into(),
                base_revision: sha_a,
                sent_at: 1_765_000_500,
                payload: CollabOpPayload {
                    operation: hijack_op,
                    id_lease: None,
                    assets: Vec::new(),
                    published_drafts: None,
                },
                e2ee_epoch: None,
                ciphertext_b64: None,
            },
        })?;
        ax.settle();

        assert_eq!(ax.app.project_sync.coop.status, LiveSessionStatus::Offline);
        assert!(ax.app.project_sync.coop.handle.is_none());
        assert_eq!(
            serde_json::to_vec(ax.app.engine.project())?,
            board_b_expected_json,
            "remote op for Board A after switching to Board B must leave Board B byte-identical"
        );
        Ok(())
    }

    #[test]
    fn invalid_board_slug_fails_closed_before_io_without_main_fallback() -> Fallible {
        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app
            .project_sync
            .set_test_signed_in_handle(Some("@alice".into()));
        let sha = SyncHash::parse(SAMPLE_SHA).ok_or("sample sha")?;
        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
            project: SyncEntryName::parse("strict-id").ok_or("proj")?,
        };
        ax.app.project_sync.record = Some(LocalSyncRecord::new_for_board(
            pref.clone(),
            SyncBoardSlug::main(),
            sha,
            SyncVisibility::Private,
            None,
            false,
            100,
            false,
        ));
        let outgoing = ax.app.capture_board_view();
        assert!(
            ax.app
                .project_workspace
                .add_board(
                    "Sensor Aux",
                    Some("sensor_aux"),
                    &mut ax.app.engine,
                    outgoing,
                )
                .is_err(),
            "add_board must reject invalid non-UUID board IDs"
        );
        // Even if a corrupt workspace carries an invalid active board ID,
        // sync/co-op MUST fail closed — NEVER silently become `main`!
        ax.app.project_workspace.active_board = "sensor_aux".to_owned();

        // `sensor_aux` MUST fail closed — NEVER silently become `main`!
        let err = ax
            .app
            .active_sync_board_slug()
            .err()
            .ok_or("expected sensor_aux to fail BoardSlug validation")?;
        assert!(err.contains("sensor_aux"), "unexpected error: {err}");

        ax.app.start_coop_room(&ax.ctx);
        assert!(!ax.app.project_sync.coop.busy);
        assert!(
            ax.app
                .project_sync
                .coop
                .error
                .as_deref()
                .is_some_and(|e| e.contains("sensor_aux"))
        );

        let rec = ax.app.project_sync.record.clone().ok_or("record")?;
        ax.app.start_sync_refresh(&ax.ctx, rec);
        assert!(ax.app.project_sync.job.is_none());
        assert!(
            ax.app
                .project_sync
                .error
                .as_deref()
                .is_some_and(|e| e.contains("sensor_aux"))
        );
        Ok(())
    }

    #[test]
    fn review_pins_cold_start_hydrates_signed_in_without_opening_review_tab() -> Fallible {
        let _guard = ax_test_lock();
        review_pins_ui::clear_canvas_pins();
        crate::spot_tool::reset_for_tests();
        assert!(!review_pins_ui::is_canvas_signed_in());
        assert!(!review_pins_ui::can_submit_team_notes());

        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app
            .project_sync
            .set_test_signed_in_handle(Some("@leadee".into()));
        let sha_main = SyncHash::parse(SAMPLE_SHA).ok_or("valid sample sha")?;
        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("leadee").ok_or("pub")?,
            project: SyncEntryName::parse("envnode-2board").ok_or("proj")?,
        };
        let main_slug = SyncBoardSlug::main();
        ax.app.project_sync.record = Some(LocalSyncRecord::new_for_board(
            pref.clone(),
            main_slug.clone(),
            sha_main,
            SyncVisibility::Private,
            None,
            false,
            1_765_000_000,
            false,
        ));
        // Notice: `project_sync` modal and `Review` tab are NEVER opened!
        assert!(!ax.app.project_sync.is_open());
        ax.frame(vec![]);

        assert!(
            review_pins_ui::is_canvas_signed_in(),
            "CANVAS_PINS.signed_in must hydrate automatically without opening Review tab"
        );
        assert!(
            review_pins_ui::can_submit_team_notes(),
            "signed-in synced user must be able to submit Shift+C Team Notes immediately"
        );
        assert_eq!(
            review_pins_ui::active_review_target(),
            (Some(pref.clone()), Some(main_slug.clone()), Some(sha_main))
        );

        let req = review_pins_ui::build_team_note_request(
            Some(main_slug),
            Some(sha_main),
            sparksmith_assist::hub_review::NoteView::ThreeD,
            None,
            None,
            None,
            Some("U1".into()),
            Some("pcb__main".into()),
            Some([16.14, 31.12, 1.6]),
            Some([0.0, 0.0, 1.0]),
            "Cold-start 3D Team Note works immediately".into(),
        )?;
        let sub_id = review_pins_ui::enqueue_team_note(Some(pref), &req)?;
        assert!(sub_id > 0);
        let queued = review_pins_ui::drain_canvas_actions();
        assert_eq!(queued.len(), 1);

        // Unsubmitted Spot · 3D popover closes cleanly when switching to a sibling board.
        let pick = sparksmith_assist::chat_snapshot::ThreeDSpatialPick {
            node_key: "pcb__main".into(),
            local_pos_mm: [16.14, 31.12, 1.6],
            normal_dir: [0.0, 0.0, 1.0],
        };
        let hits = sparksmith_core::spatial::SpatialHits::empty(
            sparksmith_core::spatial::SpatialView::ThreeD,
            sparksmith_core::spatial::SpatialQuery::Point(
                sparksmith_core::units::PointNm::from_mm_f64_rounded([16.14, 31.12])?,
            ),
        );
        crate::spot_tool::open_with_3d_pick(pick, hits, egui::pos2(240.0, 200.0), None, None);
        assert!(crate::spot_tool::has_popover());

        let outgoing = ax.app.capture_board_view();
        let (_, view) = ax.app.project_workspace.add_board(
            "Display UI",
            Some("display-ui"),
            &mut ax.app.engine,
            outgoing,
        )?;
        ax.app.restore_board_view(view);
        ax.frame(vec![]);
        assert!(
            !crate::spot_tool::has_popover(),
            "switching boards must close unsubmitted Spot · 3D popover cleanly"
        );

        // Signing out clears canvas review session immediately.
        ax.app.project_sync.set_test_signed_in_handle(None);
        ax.frame(vec![]);
        assert!(!review_pins_ui::is_canvas_signed_in());
        assert!(!review_pins_ui::can_submit_team_notes());

        review_pins_ui::clear_canvas_pins();
        crate::spot_tool::reset_for_tests();
        Ok(())
    }

    #[test]
    fn first_sync_inline_handle_claim_and_org_workspace_bypass_personal_publisher() -> Fallible {
        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.project_sync.signed_in_override = Some(true);
        ax.app.project_sync.account_publisher_known = true;
        ax.app.project_sync.account_publisher = None;
        ax.app.project_sync.program_state.orgs = vec![OrgSummary {
            id: 7,
            slug: "suessco".into(),
            name: "SuessCo".into(),
            role: WorkspaceRole::Owner,
            seats: 5,
            editor_seats_limit: 5,
            editor_seats_used: 1,
            project_count: 0,
            member_count: 1,
            created_at: 1_765_000_000,
            require_e2ee: true,
        }];
        ax.app.open_project_sync(&ax.ctx);
        ax.app.project_sync.visibility = Some(VisibilityChoice::Private);
        ax.settle();

        // 1. Personal workspace with `account_publisher == None` shows inline handle input
        //    and keeps "Sync project" disabled until a valid slug is entered.
        ax.find(Role::TextInput, "Your Sparksmith handle")?;
        let btn = ax.find(Role::Button, "Sync project")?;
        assert!(
            btn.disabled,
            "personal sync without handle must remain disabled until handle is entered"
        );

        ax.app.project_sync.claim_handle_input = "Bad Handle!".into();
        ax.settle();
        let btn = ax.find(Role::Button, "Sync project")?;
        assert!(btn.disabled, "invalid handle slug must keep sync disabled");

        ax.app.project_sync.claim_handle_input = "roman-suessco".into();
        ax.settle();
        let btn = ax.find(Role::Button, "Sync project")?;
        assert!(
            !btn.disabled,
            "valid inline handle must enable personal sync immediately"
        );

        // 2. Switching to Organization workspace hides the personal handle input,
        //    locks E2EE ON per org policy, and enables sync WITHOUT any personal handle!
        ax.app.project_sync.claim_handle_input.clear();
        ax.app.project_sync.selected_workspace_org = Some("suessco".into());
        ax.settle();
        assert!(
            ax.find(Role::TextInput, "Your Sparksmith handle").is_err(),
            "org workspace sync must NOT ask for a personal publisher handle"
        );
        assert!(ax.app.project_sync.org_require_e2ee);
        assert!(ax.app.project_sync.e2ee_enabled);
        let btn = ax.find(Role::Button, "Sync project")?;
        assert!(
            !btn.disabled,
            "org workspace sync must be enabled without a personal publisher handle"
        );

        // 3. Clicking "Sync current board to SuessCo" from Organizations tab pre-selects
        //    the org and switches straight to the Sync tab.
        ax.app.project_sync.selected_workspace_org = None;
        ax.app.project_sync.tab = SyncTab::Programs;
        ax.app.project_sync.program_state.org_detail = Some(OrgDetailReply {
            org: ax.app.project_sync.program_state.orgs[0].clone(),
            members: Vec::new(),
            projects: Vec::new(),
        });
        ax.settle();
        ax.click(Role::Button, "Sync current board to SuessCo")?;
        ax.settle();
        assert_eq!(ax.app.project_sync.tab, SyncTab::CurrentProject);
        assert_eq!(
            ax.app.project_sync.selected_workspace_org.as_deref(),
            Some("suessco")
        );
        Ok(())
    }

    type MockSyncHub = (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        std::thread::JoinHandle<()>,
    );

    fn spawn_mock_sync_hub(
        responses: Vec<(u16, &'static str, Vec<u8>)>,
    ) -> Result<MockSyncHub, Box<dyn std::error::Error>> {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_bg = Arc::clone(&seen);
        let handle = std::thread::spawn(move || {
            for (status, ctype, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                let mut header_end = None;
                let mut content_length: usize = 0;
                while let Ok(n) = stream.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_length
                    {
                        break;
                    }
                }
                if let Ok(mut guard) = seen_bg.lock() {
                    guard.push(String::from_utf8_lossy(&buf).into_owned());
                }
                let reason = match status {
                    200 => "OK",
                    201 => "Created",
                    404 => "Not Found",
                    409 => "Conflict",
                    _ => "Error",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
        Ok((format!("http://{addr}"), seen, handle))
    }

    #[test]
    fn restore_job_binds_local_sync_record_and_opening_and_pushing_sends_parent() -> Fallible {
        use serde_json::json;
        use sparksmith_assist::model::keys::Secret;

        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        let dir = tempfile::tempdir()?;
        let original_path = dir.path().join("ctrl.sparksmith");
        let editor_file = ax.app.engine.to_file();
        let file_bytes = sparksmith_io::encode_board_container_bytes(&editor_file, "main")?;
        std::fs::write(&original_path, &file_bytes)?;

        let rev1_sha = sparksmith_hub_contract::hash::bytes_hash(&file_bytes);
        let rev2_sha =
            SyncHash::parse("2222222222222222222222222222222222222222222222222222222222222222")
                .ok_or("rev2 sha")?;
        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("acme").ok_or("pub")?,
            project: SyncEntryName::parse("ctrl").ok_or("proj")?,
        };
        let main_slug = SyncBoardSlug::main();

        let rev1_meta = serde_json::to_vec(&json!({
            "revision": {
                "sha256": rev1_sha.to_string(),
                "bytes": file_bytes.len(),
                "uploaded_at": 1_765_040_000u64
            },
            "machine": "Engineer A"
        }))?;
        let detail_json = serde_json::to_vec(&json!({
            "project": { "publisher": "acme", "project": "ctrl" },
            "title": "Controller",
            "description": "",
            "visibility": "private",
            "role": "editor",
            "e2ee_enabled": false,
            "updated_at": 1_765_040_000u64
        }))?;
        let policy_off = serde_json::to_vec(&json!({
            "enabled": false,
            "allow_browser_preview": false,
            "key_epoch": 0
        }))?;
        let rev2_reply = serde_json::to_vec(&json!({
            "revision": {
                "sha256": rev2_sha.to_string(),
                "bytes": file_bytes.len(),
                "uploaded_at": 1_765_040_500u64
            },
            "machine": "Engineer B"
        }))?;

        let (url, seen, handle) = spawn_mock_sync_hub(vec![
            // Restore: get_board_revision, download_board_revision, get_project_detail
            (200, "application/json", rev1_meta),
            (200, "application/octet-stream", file_bytes.clone()),
            (200, "application/json", detail_json.clone()),
            // Push from restored file: detail, policy, upload
            (200, "application/json", detail_json),
            (200, "application/json", policy_off),
            (200, "application/json", rev2_reply),
        ])?;

        let client =
            ProjectSyncClient::new(&url, Secret::new("tok_desktop_restore").ok_or("tok")?)?;
        let worker_store_path = dir.path().join("worker-store.json");
        let done = run_restore_job_with_client(
            &client,
            &pref,
            &main_slug,
            rev1_sha,
            None,
            1_765_040_000,
            &original_path,
            None,
            Some(&worker_store_path),
        );
        let (restored_path, restored_record) = match done {
            JobDone::Restored {
                path,
                sha256,
                record,
            } => {
                assert_eq!(sha256, rev1_sha);
                (path, record)
            }
            other => {
                return Err(format!(
                    "expected JobDone::Restored, got unexpected variant (path check failed: {})",
                    matches!(other, JobDone::Failed { .. })
                )
                .into());
            }
        };

        // 1. Worker persisted LocalSyncRecord for restored_path.
        let worker_store = ProjectSyncStore::load_from(&worker_store_path)?;
        assert_eq!(
            worker_store
                .get(&restored_path)
                .and_then(|r| r.parent_for_board(&main_slug)),
            Some(rev1_sha)
        );

        // 2. Poll JobDone::Restored into a fresh App store override to verify poll_project_sync
        //    also persists LocalSyncRecord and hydrates self.project_sync.record on open!
        let app_store_path = dir.path().join("app-store.json");
        ax.app.project_sync.store_path_override = Some(app_store_path.clone());
        let (tx, rx) = mpsc::channel();
        tx.send(JobDone::Restored {
            path: restored_path.clone(),
            sha256: rev1_sha,
            record: restored_record,
        })?;
        ax.app.project_sync.job = Some(("Downloading verified revision…".into(), rx));
        ax.app.poll_project_sync(&ax.ctx);

        let persisted = ProjectSyncStore::load_from(&app_store_path)?;
        assert_eq!(
            persisted
                .get(&restored_path)
                .and_then(|r| r.parent_for_board(&main_slug)),
            Some(rev1_sha)
        );

        // 3. Opening the restored file (`reset_for`) loads `self.project_sync.record` with rev1_sha!
        ax.app.project_sync.reset_for(Some(restored_path.clone()));
        let loaded = ax
            .app
            .project_sync
            .record
            .clone()
            .ok_or("opening restored file must load LocalSyncRecord")?;
        assert_eq!(loaded.project, pref);
        assert_eq!(loaded.parent_for_board(&main_slug), Some(rev1_sha));

        // 4. Pushing from that loaded record sends `parent: Some(rev1_sha)` and succeeds as Rev 2!
        let pushed = client.push_revision(PushRevisionRequest {
            project_ref: loaded.project.clone(),
            board: main_slug.clone(),
            title: "Controller",
            parent: loaded.parent_for_board(&main_slug),
            local_record: Some(&loaded),
            initial_settings: None,
            request_e2ee: false,
            allow_browser_preview: false,
            file_bytes: &file_bytes,
            model_glb: b"glb",
            top_png: b"top",
            bottom_png: b"bot",
            bom: build_contract_bom(&editor_file.project)?,
            remix_of: None,
            eco: None,
            public_fab: None,
            keypair: None,
            recipient_id: None,
            org_slug: None,
            org_escrow: None,
        })?;
        assert_eq!(pushed.revision.revision.sha256, rev2_sha);

        let _ = handle.join();
        let reqs = seen.lock().map_err(|_| "lock")?;
        assert_eq!(reqs.len(), 6);
        let body = reqs[5].split_once("\r\n\r\n").map_or("", |(_, b)| b);
        let upload_json: serde_json::Value = serde_json::from_str(body)?;
        assert_eq!(
            upload_json["parent"].as_str(),
            Some(rev1_sha.to_string().as_str()),
            "Desktop push after opening restored file MUST send parent=rev1_sha: {upload_json}"
        );
        Ok(())
    }

    #[test]
    fn diverged_sibling_and_owned_hub_open_bind_sync_record_while_foreign_viewer_stays_unbound()
    -> Fallible {
        use serde_json::json;
        use sparksmith_assist::model::keys::Secret;

        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        let dir = tempfile::tempdir()?;
        let original_path = dir.path().join("driver.sparksmith");
        let editor_file = ax.app.engine.to_file();
        let file_bytes = sparksmith_io::encode_board_container_bytes(&editor_file, "main")?;
        std::fs::write(&original_path, &file_bytes)?;

        let stale_sha =
            SyncHash::parse("1111111111111111111111111111111111111111111111111111111111111111")
                .ok_or("stale sha")?;
        let remote_head_sha = sparksmith_hub_contract::hash::bytes_hash(&file_bytes);
        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("acme").ok_or("pub")?,
            project: SyncEntryName::parse("driver").ok_or("proj")?,
        };
        let public_pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("stranger").ok_or("pub")?,
            project: SyncEntryName::parse("demo-board").ok_or("proj")?,
        };
        let main_slug = SyncBoardSlug::main();

        let revisions_reply = serde_json::to_vec(&json!({
            "revisions": [{
                "revision": {
                    "sha256": remote_head_sha.to_string(),
                    "bytes": file_bytes.len(),
                    "uploaded_at": 1_765_050_000u64
                },
                "machine": "Teammate"
            }],
            "total": 1
        }))?;
        let rev_meta = serde_json::to_vec(&json!({
            "revision": {
                "sha256": remote_head_sha.to_string(),
                "bytes": file_bytes.len(),
                "uploaded_at": 1_765_050_000u64
            },
            "machine": "Teammate"
        }))?;
        let org_detail_json = serde_json::to_vec(&json!({
            "project": { "publisher": "acme", "project": "driver" },
            "title": "Driver",
            "description": "",
            "visibility": "private",
            "org_slug": "acme",
            "role": "editor",
            "boards": [{
                "board": "main",
                "title": "Main",
                "latest_sha256": remote_head_sha.to_string(),
                "latest_uploaded_at": 1_765_050_000u64,
                "revisions": 1
            }],
            "e2ee_enabled": false,
            "updated_at": 1_765_050_000u64
        }))?;
        let foreign_public_detail_json = serde_json::to_vec(&json!({
            "project": { "publisher": "stranger", "project": "demo-board" },
            "title": "Demo",
            "description": "",
            "visibility": "public",
            "licence": "MIT",
            "role": "viewer",
            "boards": [{
                "board": "main",
                "title": "Main",
                "latest_sha256": remote_head_sha.to_string(),
                "latest_uploaded_at": 1_765_050_000u64,
                "revisions": 1
            }],
            "e2ee_enabled": false,
            "updated_at": 1_765_050_000u64
        }))?;

        let (url, _seen, handle) = spawn_mock_sync_hub(vec![
            // 1. Diverged sibling download: list_board_revisions, get_board_revision, download_board_revision, get_project_detail
            (200, "application/json", revisions_reply),
            (200, "application/json", rev_meta.clone()),
            (200, "application/octet-stream", file_bytes.clone()),
            (200, "application/json", org_detail_json.clone()),
            // 2. Open owned/org Hub project ("My Projects"): get_project_detail, get_board_revision, download_board_revision
            (200, "application/json", org_detail_json.clone()),
            (200, "application/json", rev_meta.clone()),
            (200, "application/octet-stream", file_bytes.clone()),
            // 3. Deep-link open org collaborator project (`role: editor`): get_project_detail, get_board_revision, download_board_revision
            (200, "application/json", org_detail_json),
            (200, "application/json", rev_meta.clone()),
            (200, "application/octet-stream", file_bytes.clone()),
            // 4. Deep-link open foreign public project (`role: viewer`): get_project_detail, get_board_revision, download_board_revision
            (200, "application/json", foreign_public_detail_json),
            (200, "application/json", rev_meta),
            (200, "application/octet-stream", file_bytes),
        ])?;

        let client = ProjectSyncClient::new(&url, Secret::new("tok_hub_open").ok_or("tok")?)?;
        let store_path = dir.path().join("project-sync.json");
        ax.app.project_sync.store_path_override = Some(store_path.clone());

        // Seed original file at stale_sha so we prove diverged download leaves it untouched.
        let orig_rec = LocalSyncRecord::new_for_board(
            pref.clone(),
            main_slug.clone(),
            stale_sha,
            SyncVisibility::Private,
            None,
            false,
            1_765_000_000,
            false,
        );
        persist_local_sync_record(Some(&store_path), &original_path, &orig_rec);

        // 1. Diverged sibling copy binds remote_head_sha while original stays at stale_sha.
        let (revs, copy_opt, copy_rec_opt) = download_diverged_copy_with_client(
            &client,
            &pref,
            &main_slug,
            &original_path,
            Some(&orig_rec),
            false,
            Some(&store_path),
        );
        assert_eq!(revs.len(), 1);
        let sibling_path = copy_opt.ok_or("expected diverged sibling path")?;
        let sibling_rec = copy_rec_opt.ok_or("expected diverged sibling record")?;
        assert_eq!(
            sibling_rec.parent_for_board(&main_slug),
            Some(remote_head_sha)
        );

        let store_after_div = ProjectSyncStore::load_from(&store_path)?;
        assert_eq!(
            store_after_div
                .get(&original_path)
                .and_then(|r| r.parent_for_board(&main_slug)),
            Some(stale_sha)
        );
        assert_eq!(
            store_after_div
                .get(&sibling_path)
                .and_then(|r| r.parent_for_board(&main_slug)),
            Some(remote_head_sha)
        );

        ax.app.project_sync.reset_for(Some(sibling_path));
        assert_eq!(
            ax.app
                .project_sync
                .record
                .as_ref()
                .and_then(|r| r.parent_for_board(&main_slug)),
            Some(remote_head_sha)
        );

        // 2. Opening an owned/org Hub project binds LocalSyncRecord and loads on open.
        let downloads_dir = dir.path().join("hub-downloads");
        let opened = run_open_account_project_with_client(
            &client,
            &pref,
            remote_head_sha,
            &downloads_dir,
            Some(&store_path),
        );
        let opened_path = match opened {
            HubJobDone::OpenedProject { path, record, .. } => {
                let rec = record.ok_or("owned Hub open must attach LocalSyncRecord")?;
                assert_eq!(rec.parent_for_board(&main_slug), Some(remote_head_sha));
                path
            }
            HubJobDone::Failed(err) => return Err(format!("hub open failed: {err}").into()),
            _ => return Err("unexpected HubJobDone variant".into()),
        };
        ax.app.project_sync.reset_for(Some(opened_path));
        assert_eq!(
            ax.app
                .project_sync
                .record
                .as_ref()
                .and_then(|r| r.parent_for_board(&main_slug)),
            Some(remote_head_sha)
        );

        // 3. Deep-link open on org/collaborator project (`role: editor`) binds LocalSyncRecord.
        let (collab_path, collab_rec) = run_deep_link_open_authenticated_with_client(
            &client,
            &pref,
            Some(remote_head_sha),
            None,
            &downloads_dir,
            Some(&store_path),
        )?;
        assert_eq!(
            collab_rec
                .as_ref()
                .and_then(|r| r.parent_for_board(&main_slug)),
            Some(remote_head_sha)
        );
        assert!(
            ProjectSyncStore::load_from(&store_path)?
                .get(&collab_path)
                .is_some()
        );

        // 4. Deep-link open on foreign public project (`role: viewer`) MUST NOT bind LocalSyncRecord.
        let (foreign_path, foreign_rec) = run_deep_link_open_authenticated_with_client(
            &client,
            &public_pref,
            Some(remote_head_sha),
            None,
            &downloads_dir,
            Some(&store_path),
        )?;
        assert!(
            foreign_rec.is_none(),
            "foreign public viewer open must not bind LocalSyncRecord"
        );
        assert!(
            ProjectSyncStore::load_from(&store_path)?
                .get(&foreign_path)
                .is_none(),
            "foreign public viewer file must not be recorded in ProjectSyncStore"
        );

        let _ = handle.join();
        Ok(())
    }

    #[test]
    fn account_ai_prefs_reply_updates_assistant_in_memory_mode() -> Fallible {
        use sparksmith_assist::hub_review::AccountAiPreferences;
        use sparksmith_assist::model::AiPrivacyMode as ModelMode;

        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.assistant.conversation.ai_privacy_mode = ModelMode::EuHybrid;
        ax.app.assistant.conversation.served_ai_mode = Some(ModelMode::EuHybrid);

        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(ProgramJobDone::UpdatedAccountAiPrefs(
            AccountAiPreferences {
                ai_mode: AiPrivacyMode::EuSovereign,
                plan_locked_sovereign: false,
                allowed_modes: vec!["eu-sovereign".into(), "eu-hybrid".into(), "frontier".into()],
            },
        ))?;
        ax.app.project_sync.program_job = Some(rx);
        ax.settle();

        assert_eq!(
            ax.app.assistant.conversation.requested_mode(),
            ModelMode::EuSovereign,
            "Program Hub & Settings AI mode save MUST apply server reply to assistant conversation"
        );
        assert_eq!(ax.app.assistant.conversation.served_mode(), None);

        // Plan-locked server reply forces EU Sovereign even if another mode were echoed.
        let (tx2, rx2) = std::sync::mpsc::channel();
        tx2.send(ProgramJobDone::UpdatedAccountAiPrefs(
            AccountAiPreferences {
                ai_mode: AiPrivacyMode::Frontier,
                plan_locked_sovereign: true,
                allowed_modes: vec!["eu-sovereign".into()],
            },
        ))?;
        ax.app.project_sync.program_job = Some(rx2);
        ax.settle();
        assert_eq!(
            ax.app.assistant.conversation.requested_mode(),
            ModelMode::EuSovereign
        );
        Ok(())
    }

    #[test]
    fn coop_live_app_apply_update_and_history_undo_redo_work() -> Fallible {
        use sparksmith_assist::collab_client::{CollabIncomingOp, CollabWsFrame};
        use sparksmith_core::Operation;
        use sparksmith_core::collab::{CollabOpEnvelope, CollabOpPayload, CollabRole};
        use sparksmith_core::layout::LayoutCommand;
        use sparksmith_core::layout::arrange::PartMove;
        use sparksmith_core::model::Layer;
        use sparksmith_core::schematic::SchematicCommand;
        use sparksmith_core::updates::{ApplyUpdate, Change};

        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app
            .project_sync
            .set_test_signed_in_handle(Some("@alice".into()));
        let base_sha = SyncHash::parse(SAMPLE_SHA).ok_or("valid sample sha")?;
        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
            project: SyncEntryName::parse("coop-app-p0-1").ok_or("proj")?,
        };
        ax.app.project_sync.record = Some(LocalSyncRecord::new_for_board(
            pref.clone(),
            SyncBoardSlug::main(),
            base_sha,
            SyncVisibility::Private,
            None,
            false,
            1_765_000_000,
            false,
        ));
        let original_name = ax.app.engine.project().name.clone();
        let r2 = ax.app.engine.project().instances[1].id;

        let (handle, ops_tx, _events_tx, out_rx) = CollabSessionHandle::for_test(
            "room-p0-1",
            "sess-alice",
            CollabRole::Owner,
            base_sha,
            0,
        );
        ax.app
            .attach_test_coop_room(handle, pref, SyncBoardSlug::main(), base_sha);
        ax.settle();
        assert!(ax.app.project_sync.coop.is_editing_live());

        // 1. Applying `Operation::Update` through `App::apply` must NOT fail as
        //    stale and revert (no double-apply!).
        let expected_rev = ax.app.engine.revision();
        let update_op = Operation::Update(Box::new(ApplyUpdate {
            expected_revision: expected_rev,
            change: Change::Schematic {
                command: SchematicCommand::RenameProject {
                    name: "Updated Via App Apply".into(),
                },
            },
            remove_conflicting_tracks: false,
            merge_named_nets: false,
        }));
        ax.app
            .apply(&ax.ctx, crate::refusal::Origin::Command, Some(update_op));
        assert_eq!(
            ax.app.engine.project().name,
            "Updated Via App Apply",
            "Operation::Update in live Co-op Room must stay applied and not revert as stale"
        );
        let CollabWsFrame::Op(mut env1) = out_rx.try_recv()? else {
            return Err("expected broadcast Op frame for Operation::Update".into());
        };
        env1.seq = 1;
        ops_tx.send(CollabIncomingOp {
            seq: 1,
            actor: env1.actor.clone(),
            client_op_id: env1.client_op_id.clone(),
            operation: env1.payload.operation.clone(),
            assets: Vec::new(),
            envelope: env1,
        })?;
        ax.settle();
        assert_eq!(ax.app.engine.project().name, "Updated Via App Apply");

        // 2. Apply an invertible UI edit via `App::apply`, then peer Bob moves R2 concurrently.
        ax.app.apply(
            &ax.ctx,
            crate::refusal::Origin::Command,
            Some(Operation::Schematic(SchematicCommand::RenameProject {
                name: "Invertible Co-op UI Rename".into(),
            })),
        );
        assert_eq!(ax.app.engine.project().name, "Invertible Co-op UI Rename");
        let CollabWsFrame::Op(mut env2) = out_rx.try_recv()? else {
            return Err("expected broadcast Op frame for RenameProject".into());
        };
        env2.seq = 2;
        ops_tx.send(CollabIncomingOp {
            seq: 2,
            actor: env2.actor.clone(),
            client_op_id: env2.client_op_id.clone(),
            operation: env2.payload.operation.clone(),
            assets: Vec::new(),
            envelope: env2,
        })?;
        ax.settle();

        let bob_move = Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![PartMove {
                instance: r2,
                position: [36.0, 20.0],
                rotation_deg: 90.0,
                layer: Layer::Top,
            }],
            copper: None,
        });
        ops_tx.send(CollabIncomingOp {
            seq: 3,
            actor: "sess-bob".into(),
            client_op_id: "bob-move-1".into(),
            operation: bob_move.clone(),
            assets: Vec::new(),
            envelope: CollabOpEnvelope {
                room_id: "room-p0-1".into(),
                seq: 3,
                client_op_id: "bob-move-1".into(),
                actor: "sess-bob".into(),
                base_revision: base_sha,
                sent_at: 1_765_000_103,
                payload: CollabOpPayload {
                    operation: bob_move,
                    id_lease: None,
                    assets: Vec::new(),
                    published_drafts: None,
                },
                e2ee_epoch: None,
                ciphertext_b64: None,
            },
        })?;
        ax.settle();

        // 3. Normal `App::history(false)` (⌘Z / toolbar Undo) must route to
        //    Co-op compensating undo: reverts Alice's rename while preserving Bob's R2 move!
        assert!(
            ax.app.can_undo(),
            "App::can_undo must reflect CollabReconciler undo availability in live Co-op Room"
        );
        assert!(!ax.app.can_redo());
        ax.app.history(false);
        assert_eq!(
            ax.app.engine.project().name,
            "Updated Via App Apply",
            "App::history(false) in live Co-op Room must undo Alice's edit via CollabReconciler"
        );
        assert_eq!(
            ax.app
                .engine
                .project()
                .placement_of(r2)
                .ok_or("R2")?
                .position_mm(),
            [36.0, 20.0],
            "Co-op undo must preserve concurrent peer Bob's edit"
        );
        let CollabWsFrame::Op(mut undo_env) = out_rx.try_recv()? else {
            return Err("expected broadcast Op frame for Co-op undo".into());
        };
        undo_env.seq = 4;
        ops_tx.send(CollabIncomingOp {
            seq: 4,
            actor: undo_env.actor.clone(),
            client_op_id: undo_env.client_op_id.clone(),
            operation: undo_env.payload.operation.clone(),
            assets: Vec::new(),
            envelope: undo_env,
        })?;
        ax.settle();

        // 4. Normal `App::history(true)` (⌘⇧Z / toolbar Redo) must route to Co-op redo!
        assert!(
            ax.app.can_redo(),
            "App::can_redo must reflect CollabReconciler redo availability in live Co-op Room"
        );
        ax.app.history(true);
        assert_eq!(
            ax.app.engine.project().name,
            "Invertible Co-op UI Rename",
            "App::history(true) in live Co-op Room must redo Alice's edit via CollabReconciler"
        );
        let CollabWsFrame::Op(_redo_env) = out_rx.try_recv()? else {
            return Err("expected broadcast Op frame for Co-op redo".into());
        };
        let _ = original_name;
        Ok(())
    }

    #[test]
    fn app01a_assistant_open_preserves_target_project_saved_threads() -> Fallible {
        use sparksmith_assist::model::{Message, Part, Role as ModelRole};
        use sparksmith_automation::FileChange;
        use sparksmith_io::DiskIdentity;

        let _guard = ax_test_lock();
        let dir = tempfile::tempdir()?;
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.assistant.data_dir = Some(dir.path().to_path_buf());

        let path_a = dir.path().join("project-a.sparksmith");
        let path_b = dir.path().join("project-b.sparksmith");
        let key_a = path_a.display().to_string();
        let key_b = path_b.display().to_string();

        // Populate and persist two threads for Project B.
        ax.app.assistant.document_opened_for(Some(&key_b));
        ax.app.assistant.history.push(Message {
            role: ModelRole::User,
            content: vec![Part::text("Project B main chat message")],
        });
        let b_main_id = ax.app.assistant.threads.active_thread_id().to_owned();
        let b_second_id = ax.app.assistant.new_thread(Some("B Power Rail"));
        ax.app.assistant.history.push(Message {
            role: ModelRole::User,
            content: vec![Part::text("Project B power rail note")],
        });
        ax.app.assistant.persist_threads_if_configured();

        // Switch to Project A and start an active assistant turn there.
        ax.app.assistant.document_opened_for(Some(&key_a));
        ax.app.assistant.history.push(Message {
            role: ModelRole::User,
            content: vec![Part::text("Open project B and inspect it")],
        });
        let active_turn_history = ax.app.assistant.history.clone();

        // Assistant opens Project B while its own turn continues (`own = true`).
        ax.app.file_changes(
            vec![FileChange::Opened {
                path: path_b.clone(),
                identity: DiskIdentity(sparksmith_core::ids::ContentHash([9; 32])),
                revision: ax.app.engine.revision(),
                multi_board: None,
            }],
            true,
        );

        // Active turn continues under B's project key.
        assert_eq!(ax.app.assistant.threads.project_key(), key_b);
        assert_eq!(ax.app.assistant.history, active_turn_history);

        // Project B's previously saved threads MUST survive in memory (parked_threads).
        let summaries = ax
            .app
            .assistant
            .threads
            .summaries(&ax.app.assistant.history);
        assert!(
            summaries.len() >= 3,
            "expected continuing turn + both saved B threads, got: {summaries:?}"
        );
        assert!(
            summaries.iter().any(|s| s.id == b_main_id),
            "B's main thread must survive in memory: {summaries:?}"
        );
        assert!(
            summaries.iter().any(|s| s.id == b_second_id),
            "B's second thread must survive in memory: {summaries:?}"
        );
        assert!(ax.app.assistant.switch_thread(&b_main_id));
        assert!(
            ax.app.assistant.history.iter().any(|m| {
                m.content.iter().any(
                |p| matches!(p, Part::Text { text, .. } if text == "Project B main chat message")
            )
            }),
            "B's main thread history must be intact"
        );

        // Project B's previously saved threads MUST also survive on disk.
        let mut cold_app = Ax::new(Workspace::Pcb)?;
        cold_app.app.assistant.data_dir = Some(dir.path().to_path_buf());
        cold_app.app.assistant.document_opened_for(Some(&key_b));
        let disk_summaries = cold_app
            .app
            .assistant
            .threads
            .summaries(&cold_app.app.assistant.history);
        assert!(
            disk_summaries.iter().any(|s| s.id == b_main_id)
                && disk_summaries.iter().any(|s| s.id == b_second_id),
            "B's saved threads must survive on disk: {disk_summaries:?}"
        );
        Ok(())
    }

    #[test]
    fn aut01a_stricter_ai_mode_enforced_immediately_queued_when_busy_and_rolled_back_on_failure()
    -> Fallible {
        use sparksmith_assist::model::AiPrivacyMode as ModelMode;
        use sparksmith_assist::model::account::AccountAiPreferences as ModelPrefs;

        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;

        // Seed committed Frontier mode across program_state, assistant, and Settings.
        let initial_prefs = ModelPrefs {
            ai_mode: ModelMode::Frontier,
            plan_locked_sovereign: false,
            allowed_modes: vec!["eu-sovereign".into(), "eu-hybrid".into(), "frontier".into()],
        };
        ax.app.settings_window.ai.set_test_account(
            "https://hub.sparksmith.test".into(),
            Some(AccountView::SignedIn(Some("ada@sparksmith.io".into()))),
            true,
        );
        ax.app.project_sync.program_state.account_ai_mode = AiPrivacyMode::Frontier;
        ax.app.assistant.conversation.ai_privacy_mode = ModelMode::Frontier;
        ax.app
            .settings_window
            .ai
            .set_ai_preferences(Some(initial_prefs));

        // 1. Busy program_job: choosing stricter EuSovereign MUST enforce locally at once
        //    AND queue the SetAccountAiMode save rather than silently dropping it.
        let (busy_tx, busy_rx) = std::sync::mpsc::channel();
        ax.app.project_sync.program_job = Some(busy_rx);
        ax.app.dispatch_program_action(
            &ax.ctx,
            ProgramHubAction::SetAccountAiMode(AiPrivacyMode::EuSovereign),
        );
        assert_eq!(
            ax.app.effective_ai_request_policy().0,
            ModelMode::EuSovereign,
            "AUT-01-a: stricter EU Sovereign choice must apply immediately before Hub replies"
        );
        assert_eq!(
            ax.app.assistant.conversation.requested_mode(),
            ModelMode::EuSovereign
        );

        // Finish the busy job -> queued SetAccountAiMode must automatically dispatch!
        busy_tx.send(ProgramJobDone::LoadedOrgs {
            orgs: Vec::new(),
            account_ai_prefs: Some(sparksmith_assist::hub_review::AccountAiPreferences {
                ai_mode: AiPrivacyMode::Frontier,
                plan_locked_sovereign: false,
                allowed_modes: vec!["eu-sovereign".into(), "eu-hybrid".into(), "frontier".into()],
            }),
            project_ai_prefs: None,
        })?;
        ax.app.poll_project_sync(&ax.ctx);
        assert!(
            ax.app.project_sync.program_job.is_some(),
            "AUT-01-a: queued SetAccountAiMode must automatically dispatch once busy job finishes"
        );
        assert_eq!(
            ax.app.effective_ai_request_policy().0,
            ModelMode::EuSovereign,
            "AUT-01-a: stale LoadedOrgs must not downgrade while queued EuSovereign save is in flight"
        );

        // 2. Simulate PUT failure -> must roll back committed mode (Frontier) in program_state,
        //    assistant, AND Settings, and surface an explicit error in Settings.
        let (fail_tx, fail_rx) = std::sync::mpsc::channel();
        ax.app.project_sync.program_job = Some(fail_rx);
        fail_tx.send(ProgramJobDone::Failed("Hub unreachable".into()))?;
        ax.app.poll_project_sync(&ax.ctx);

        assert_eq!(
            ax.app.project_sync.program_state.account_ai_mode,
            AiPrivacyMode::Frontier,
            "AUT-01-a: failed PUT must restore prior committed mode in program_state"
        );
        assert_eq!(
            ax.app.assistant.conversation.requested_mode(),
            ModelMode::Frontier,
            "AUT-01-a: failed PUT must restore prior committed mode in assistant"
        );
        assert_eq!(
            ax.app.settings_window.ai.shown_ai_mode(),
            Some(ModelMode::Frontier),
            "AUT-01-a: failed PUT must restore prior committed mode in Settings"
        );
        assert_eq!(ax.app.effective_ai_request_policy().0, ModelMode::Frontier);

        // Render Settings › AI to verify the error is visible and mode rolled back.
        ax.app
            .settings_window
            .open_section(crate::app::settings_window::SettingsSection::Ai);
        ax.settle();
        assert!(
            ax.texts.iter().any(|t| t.contains("Hub unreachable")),
            "AUT-01-a: failed AI mode save must show an explicit error in Settings: {:?}",
            ax.texts
        );
        Ok(())
    }

    /// `AUI-7`: `coop_apply_automated_ops` must preflight the entire batch on a
    /// forked `Engine` BEFORE broadcasting any operation, so a mid-batch failure
    /// broadcasts ZERO ops and leaves `self.engine` untouched.
    #[test]
    fn coop_apply_automated_ops_atomic_fork_preflight_broadcasts_zero_ops_on_partial_failure()
    -> Fallible {
        use sparksmith_assist::collab_client::{CollabSessionHandle, CollabWsFrame};
        use sparksmith_core::Operation;
        use sparksmith_core::collab::CollabRole;
        use sparksmith_core::schematic::SchematicCommand;

        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        let base_sha = SyncHash::parse(SAMPLE_SHA).ok_or("valid sample sha")?;
        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
            project: SyncEntryName::parse("coop-atomic").ok_or("proj")?,
        };
        ax.app.project_sync.record = Some(LocalSyncRecord::new_for_board(
            pref.clone(),
            SyncBoardSlug::main(),
            base_sha,
            SyncVisibility::Private,
            None,
            false,
            1_765_000_000,
            false,
        ));
        let (handle, _ops_tx, _events_tx, out_rx) = CollabSessionHandle::for_test(
            "room-atomic",
            "sess-alice",
            CollabRole::Owner,
            base_sha,
            0,
        );
        ax.app
            .attach_test_coop_room(handle, pref, SyncBoardSlug::main(), base_sha);
        ax.settle();

        let rev_before = ax.app.engine.revision();
        let name_before = ax.app.engine.project().name.clone();

        // Batch: op 0 is valid (rename), op 1 is invalid (empty project name).
        let err = ax
            .app
            .coop_apply_automated_ops(vec![
                Operation::Schematic(SchematicCommand::RenameProject {
                    name: "Partial Op Must Never Broadcast".into(),
                }),
                Operation::Schematic(SchematicCommand::RenameProject {
                    name: String::new(),
                }),
            ])
            .err()
            .ok_or("expected mid-batch invalid op to fail")?;
        assert!(
            matches!(err, CollabError::Core(_)),
            "expected core validation error, got {err:?}"
        );
        assert_eq!(
            ax.app.engine.revision(),
            rev_before,
            "failed batch must not mutate engine revision"
        );
        assert_eq!(
            ax.app.engine.project().name,
            name_before,
            "failed batch must not apply earlier valid op"
        );
        assert!(
            out_rx.try_recv().is_err(),
            "failed batch must broadcast ZERO Co-op frames"
        );
        assert!(
            matches!(
                ax.app.project_sync.coop.status,
                LiveSessionStatus::Connected { pending_ops: 0, .. }
            ),
            "pending_ops must remain 0 after failed atomic batch, got {:?}",
            ax.app.project_sync.coop.status
        );

        // A fully valid multi-op batch succeeds and broadcasts both ops.
        let outcomes = ax.app.coop_apply_automated_ops(vec![
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Step One".into(),
            }),
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Step Two".into(),
            }),
        ])?;
        assert_eq!(outcomes.len(), 2);
        assert_eq!(ax.app.engine.project().name, "Step Two");
        assert!(matches!(out_rx.try_recv(), Ok(CollabWsFrame::Op(_))));
        assert!(matches!(out_rx.try_recv(), Ok(CollabWsFrame::Op(_))));
        Ok(())
    }

    /// `APP-P0-3`: Co-op invite URLs include `&board={slug}`, `deep_link::parse`
    /// round-trips it, `PendingCoopRoomJoin` switches the workspace to that
    /// board before joining, `CollabJoinRequest` carries `room_id: Some(...)`,
    /// and signed-in guests on public projects get an accurate guest message.
    #[test]
    fn coop_invite_url_board_round_trip_switches_board_and_sends_room_id_and_guest_message()
    -> Fallible {
        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
            project: SyncEntryName::parse("multi-node").ok_or("proj")?,
        };
        let sensor_slug = SyncBoardSlug::parse("sensor").ok_or("sensor slug")?;
        let url = format_coop_invite_url(&pref, "room-sensor-7", &sensor_slug);
        assert_eq!(
            url,
            "sparksmith://open/project/alice/multi-node?room=room-sensor-7&board=sensor"
        );
        let parsed = deep_link::parse(&url)?;
        assert_eq!(
            parsed,
            deep_link::DeepLink::OpenProject {
                project: pref.clone(),
                revision: None,
                room: Some("room-sensor-7".into()),
                board: Some(sensor_slug.clone()),
                note: None,
                view: None,
                x_nm: None,
                y_nm: None,
                z_nm: None,
                node: None,
                refdes: None,
            }
        );

        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.project_sync.signed_in_override = Some(true);

        // 1. Signed-in guest opening a public project with `?room=` gets a guest
        //    message (NOT "Sign in to Sparksmith Hub").
        let tmp = tempfile::tempdir()?;
        let pub_path = tmp.path().join("public-guest.sparksmith");
        let ef_base = ax.app.engine.to_file();
        sparksmith_io::write_project(&pub_path, &ef_base)?;
        ax.app.project_sync.pending_coop_room = Some(PendingCoopRoomJoin {
            project: pref.clone(),
            room_id: "room-sensor-7".into(),
            board: Some(sensor_slug.clone()),
            awaiting_path: None,
        });
        let (tx_g, rx_g) = mpsc::channel();
        tx_g.send(HubJobDone::OpenedProject {
            label: "alice/multi-node".into(),
            path: pub_path,
            record: None,
            board: Some(sensor_slug.clone()),
            revision: None,
        })?;
        ax.app.project_sync.hub_job = Some(("Opening…".into(), rx_g));
        ax.app.poll_project_sync(&ax.ctx);
        let guest_err = ax
            .app
            .project_sync
            .coop
            .error
            .as_deref()
            .ok_or("expected guest message")?;
        assert!(
            guest_err.contains("guest") && guest_err.contains("room-sensor-7"),
            "signed-in guest must see guest message, got: {guest_err}"
        );
        assert!(
            !guest_err.contains("Sign in"),
            "signed-in guest must not be told to sign in: {guest_err}"
        );

        // 2. Multi-board workspace: PendingCoopRoomJoin with board=sensor switches
        //    active board from `main` to `sensor` before joining and sends `room_id`.
        let outgoing = ax.app.capture_board_view();
        let (_, view) = ax.app.project_workspace.add_board(
            "Sensor",
            Some("sensor"),
            &mut ax.app.engine,
            outgoing,
        )?;
        ax.app.restore_board_view(view);
        let sensor_sha = canonical_board_hash(&ax.app.engine.to_file(), &sensor_slug)?;
        ax.app.switch_board("main");
        assert_eq!(ax.app.project_workspace.active_board_id(), "main");

        let project_path = tmp.path().join("multi-node.sparksmith");
        ax.app
            .files
            .adopt(&ax.app.engine, Some(project_path.clone()), None, false)?;
        let mut rec = LocalSyncRecord::new_for_board(
            pref.clone(),
            SyncBoardSlug::main(),
            canonical_board_hash(&ax.app.engine.to_file(), &SyncBoardSlug::main())?,
            SyncVisibility::Private,
            None,
            false,
            1_765_000_000,
            false,
        );
        rec.record_board_push(sensor_slug.clone(), sensor_sha, 1_765_000_001);
        ax.app.project_sync.for_path = Some(project_path.clone());
        ax.app.project_sync.record = Some(rec);
        ax.app.project_sync.coop.error = None;
        ax.app.project_sync.last_coop_join_request = None;
        ax.app.project_sync.pending_coop_room = Some(PendingCoopRoomJoin {
            project: pref,
            room_id: "room-sensor-7".into(),
            board: Some(sensor_slug),
            awaiting_path: Some(project_path),
        });

        ax.app.sync_active_board_and_review_target(&ax.ctx);
        assert_eq!(
            ax.app.project_workspace.active_board_id(),
            "sensor",
            "pending Co-op join must switch workspace to the invite's target board"
        );
        assert!(
            ax.app.project_sync.coop.error.is_none(),
            "unexpected coop error: {:?}",
            ax.app.project_sync.coop.error
        );
        let sent_req = ax
            .app
            .project_sync
            .last_coop_join_request
            .as_ref()
            .ok_or("expected recorded CollabJoinRequest")?;
        assert_eq!(sent_req.room_id.as_deref(), Some("room-sensor-7"));
        assert_eq!(sent_req.base_revision, Some(sensor_sha));
        Ok(())
    }

    /// `SYNC-04`: Joining a Co-op Room must verify the open document's canonical
    /// hash matches the synced `base_sha`, refusing silently connecting on
    /// mismatch and surfacing a resync banner offering to sync or open the base.
    #[test]
    fn coop_join_refuses_mismatched_base_sha_and_prompts_resync() -> Fallible {
        use sparksmith_core::Operation;
        use sparksmith_core::schematic::SchematicCommand;

        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.project_sync.signed_in_override = Some(true);
        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
            project: SyncEntryName::parse("sync04-guard").ok_or("proj")?,
        };
        let synced_sha = canonical_board_hash(&ax.app.engine.to_file(), &SyncBoardSlug::main())?;
        ax.app.project_sync.record = Some(LocalSyncRecord::new_for_board(
            pref,
            SyncBoardSlug::main(),
            synced_sha,
            SyncVisibility::Private,
            None,
            false,
            1_765_000_000,
            false,
        ));

        // 1. Cleanly synced document passes SYNC-04 verification.
        ax.app.project_sync.last_coop_join_request = None;
        ax.app.start_coop_room(&ax.ctx);
        assert!(
            ax.app.project_sync.coop.error.is_none(),
            "matching base_sha must be allowed to join: {:?}",
            ax.app.project_sync.coop.error
        );
        assert_eq!(
            ax.app
                .project_sync
                .last_coop_join_request
                .as_ref()
                .and_then(|r| r.base_revision),
            Some(synced_sha)
        );

        // 2. Make an unsynced local edit -> canonical hash differs from `synced_sha`.
        ax.app.engine.apply(
            ax.app.engine.revision(),
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Unsynced Local Edit".into(),
            }),
        )?;
        ax.app.project_sync.last_coop_join_request = None;
        ax.app.start_coop_room(&ax.ctx);
        assert!(
            ax.app.project_sync.last_coop_join_request.is_none(),
            "mismatched base_sha must refuse before sending a join request"
        );
        assert!(!ax.app.project_sync.coop.busy);
        let err = ax
            .app
            .project_sync
            .coop
            .error
            .as_deref()
            .ok_or("expected SYNC-04 mismatch error")?;
        assert!(
            err.contains("differs from the synced Co-op base revision")
                && err.contains("Resync from Hub"),
            "expected actionable SYNC-04 prompt, got: {err}"
        );
        assert!(
            ax.app.project_sync.coop.resync_banner.is_some(),
            "mismatched base_sha must surface the Resync from Hub banner"
        );
        Ok(())
    }

    /// F1: Verify Desktop's review doc worker sends `create_only: true` on
    /// Create, `expected_id` + `expected_version` (+ `expected_updated_at`) on
    /// Edit and Delete, and that `409` conflicts keep the user's open edit
    /// draft intact with conflict recovery.
    #[test]
    fn f1_doc_wire_preconditions_and_conflict_preserves_open_draft() -> Fallible {
        use sparksmith_assist::hub_review::DocWriteCondition;
        use sparksmith_assist::model::keys::Secret;
        use std::io::{Read, Write};
        use std::net::TcpListener;

        fn http_reply(status: &str, body: &str) -> String {
            format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
        }

        let created_doc_json = serde_json::json!({
            "doc": {
                "id": 42,
                "slug": "power-tree",
                "title": "Power Tree",
                "body_md": "# Rails",
                "author_email": "ada@acme.example",
                "version": 1,
                "created_at": 1000,
                "updated_at": 2000,
                "assets": []
            }
        })
        .to_string();
        let updated_doc_json = serde_json::json!({
            "doc": {
                "id": 42,
                "slug": "power-tree",
                "title": "Power Tree v2",
                "body_md": "# Updated",
                "author_email": "ada@acme.example",
                "version": 2,
                "created_at": 1000,
                "updated_at": 3000,
                "assets": []
            }
        })
        .to_string();
        let conflict_body = serde_json::json!({
            "error": {
                "code": "doc.conflict",
                "message": "Document was updated concurrently."
            }
        })
        .to_string();
        let slug_exists_body = serde_json::json!({
            "error": {
                "code": "doc.slug_exists",
                "message": "Slug already exists."
            }
        })
        .to_string();

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let base = format!("http://{}", listener.local_addr()?);
        let replies = vec![
            http_reply("200 OK", &created_doc_json),
            http_reply("200 OK", &updated_doc_json),
            http_reply("204 No Content", ""),
            http_reply("409 Conflict", &conflict_body),
            http_reply("409 Conflict", &slug_exists_body),
            http_reply("409 Conflict", &conflict_body),
        ];
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for reply in replies {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let end = pos + 4;
                        header_end = Some(end);
                        let headers = String::from_utf8_lossy(&raw[..end]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                                && let Ok(len) = v.trim().parse::<usize>()
                            {
                                content_len = len;
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && raw.len() >= end + content_len
                    {
                        break;
                    }
                }
                seen.push(String::from_utf8_lossy(&raw).into_owned());
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.flush();
            }
            seen
        });

        let tok = Secret::new("ssp_f1_test").ok_or("secret")?;
        let client = HubReviewClient::new(&base, tok)?;
        let project = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("acme").ok_or("pub")?,
            project: SyncEntryName::parse("flight-ctrl").ok_or("proj")?,
        };
        let board = SyncBoardSlug::main();
        let rev = SyncHash::parse(SAMPLE_SHA).ok_or("sha")?;

        // 1. Create doc -> sends create_only: true.
        let r1 = run_review_action_with_client(
            &client,
            &project,
            &board,
            rev,
            1,
            ReviewAction::SaveDoc {
                slug: "power-tree".into(),
                title: "Power Tree".into(),
                body_md: "# Rails".into(),
                condition: DocWriteCondition::CreateOnly,
            },
        );
        assert!(matches!(r1, ReviewJobDone::SavedDoc { .. }));

        // 2. Edit doc -> sends expected_id: 42, expected_version: 1, expected_updated_at: 2000.
        let r2 = run_review_action_with_client(
            &client,
            &project,
            &board,
            rev,
            1,
            ReviewAction::SaveDoc {
                slug: "power-tree".into(),
                title: "Power Tree v2".into(),
                body_md: "# Updated".into(),
                condition: DocWriteCondition::ExpectedDoc {
                    id: 42,
                    version: 1,
                    updated_at: Some(2000),
                },
            },
        );
        assert!(matches!(r2, ReviewJobDone::SavedDoc { .. }));

        // 3. Delete doc -> sends ?expected_id=42&expected_version=2&expected_updated_at=3000.
        let r3 = run_review_action_with_client(
            &client,
            &project,
            &board,
            rev,
            1,
            ReviewAction::DeleteDoc {
                slug: "power-tree".into(),
                expected_id: 42,
                expected_version: 2,
                expected_updated_at: 3000,
            },
        );
        assert!(matches!(r3, ReviewJobDone::DeletedDoc { .. }));

        // 4. Stale save returns 409 doc.conflict -> ReviewJobDone::DocConflict(StaleVersion).
        let r4 = run_review_action_with_client(
            &client,
            &project,
            &board,
            rev,
            1,
            ReviewAction::SaveDoc {
                slug: "power-tree".into(),
                title: "My Unsaved Draft".into(),
                body_md: "Keep this body open!".into(),
                condition: DocWriteCondition::ExpectedDoc {
                    id: 42,
                    version: 1,
                    updated_at: Some(2000),
                },
            },
        );
        assert!(matches!(
            r4,
            ReviewJobDone::DocConflict {
                kind: DocConflictKind::StaleVersion,
                ..
            }
        ));

        // 5. Duplicate create returns 409 doc.slug_exists -> ReviewJobDone::DocConflict(SlugExists).
        let r5 = run_review_action_with_client(
            &client,
            &project,
            &board,
            rev,
            1,
            ReviewAction::SaveDoc {
                slug: "power-tree".into(),
                title: "Dup".into(),
                body_md: "Dup body".into(),
                condition: DocWriteCondition::CreateOnly,
            },
        );
        assert!(matches!(
            r5,
            ReviewJobDone::DocConflict {
                kind: DocConflictKind::SlugExists,
                ..
            }
        ));

        // 6. Stale delete returns 409 doc.conflict -> ReviewJobDone::DocConflict(StaleVersion).
        let r6 = run_review_action_with_client(
            &client,
            &project,
            &board,
            rev,
            1,
            ReviewAction::DeleteDoc {
                slug: "power-tree".into(),
                expected_id: 42,
                expected_version: 1,
                expected_updated_at: 2000,
            },
        );
        assert!(matches!(
            r6,
            ReviewJobDone::DocConflict {
                kind: DocConflictKind::StaleVersion,
                ..
            }
        ));

        let seen = server.join().unwrap_or_default();
        assert_eq!(seen.len(), 6);
        assert!(
            seen[0].starts_with("PUT /v1/projects/acme/flight-ctrl/docs/power-tree ")
                && seen[0].contains("\"create_only\":true")
                && !seen[0].contains("expected_id")
                && !seen[0].contains("expected_version")
                && !seen[0].contains("expected_updated_at"),
            "create request must send create_only: true without expected_* fields: {}",
            seen[0]
        );
        assert!(
            seen[1].starts_with("PUT /v1/projects/acme/flight-ctrl/docs/power-tree ")
                && seen[1].contains("\"expected_id\":42")
                && seen[1].contains("\"expected_version\":1")
                && seen[1].contains("\"expected_updated_at\":2000")
                && !seen[1].contains("create_only"),
            "edit request must send expected_id, expected_version, and expected_updated_at without create_only: {}",
            seen[1]
        );
        assert!(
            seen[2].starts_with(
                "DELETE /v1/projects/acme/flight-ctrl/docs/power-tree?expected_id=42&expected_version=2&expected_updated_at=3000 "
            ),
            "delete request must send expected_id, expected_version, and expected_updated_at query params: {}",
            seen[2]
        );

        // 7. Polling a DocConflict result into App preserves the user's open draft & editing_doc = true!
        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.project_sync.record = Some(LocalSyncRecord::new_for_board(
            project.clone(),
            board.clone(),
            rev,
            SyncVisibility::Private,
            None,
            false,
            2000,
            false,
        ));
        let epoch = ax.app.project_sync.project_epoch;
        ax.app.project_sync.review_state.active_doc = Some(ResearchDoc {
            id: 42,
            slug: "power-tree".into(),
            title: "Power Tree".into(),
            body_md: "# Rails".into(),
            author_email: "ada@acme.example".into(),
            version: 1,
            created_at: 1000,
            updated_at: 2000,
            assets: Vec::new(),
        });
        ax.app.project_sync.review_state.editing_doc = true;
        ax.app.project_sync.review_state.doc_title_draft = "My Unsaved Draft".into();
        ax.app.project_sync.review_state.doc_body_draft = "Keep this body open!".into();

        let (tx, rx) = mpsc::channel();
        tx.send(ReviewJobDone::DocConflict {
            target_project: project,
            target_board: board,
            opening_epoch: epoch,
            kind: DocConflictKind::StaleVersion,
            slug: "power-tree".into(),
            message: "Document changed concurrently.".into(),
        })?;
        ax.app.project_sync.review_job = Some(rx);
        ax.app.poll_project_sync(&ax.ctx);

        assert!(
            ax.app.project_sync.review_state.editing_doc,
            "conflict must keep edit form open"
        );
        assert_eq!(
            ax.app.project_sync.review_state.doc_title_draft,
            "My Unsaved Draft"
        );
        assert_eq!(
            ax.app.project_sync.review_state.doc_body_draft,
            "Keep this body open!"
        );
        assert_eq!(
            ax.app
                .project_sync
                .review_state
                .doc_conflict
                .as_ref()
                .map(|c| c.copy_slug.as_str()),
            Some("power-tree-copy")
        );
        Ok(())
    }

    /// F3: Verify deferred post-load spatial jump waits for `FileUi` open
    /// confirmation, handles cancel and busy without misleading "Opened"
    /// announcements, switches multi-board + 3D + camera + note on load, and
    /// reports missing refdes/node honestly while keeping the board open.
    #[test]
    fn f3_deferred_spatial_jump_handles_cancel_busy_3d_multiboard_and_missing_target() -> Fallible {
        use sparksmith_core::Operation;
        use sparksmith_core::schematic::SchematicCommand;

        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.project_sync.signed_in_override = Some(true);
        let tmp = tempfile::tempdir()?;
        let store_path = tmp.path().join("project-sync.json");
        ax.app.project_sync.store_path_override = Some(store_path);

        // Build a multi-board `.sparksmith` file containing `main` + `carrier`.
        let outgoing = ax.app.capture_board_view();
        let (_, view) = ax.app.project_workspace.add_board(
            "Carrier",
            Some("carrier"),
            &mut ax.app.engine,
            outgoing,
        )?;
        ax.app.restore_board_view(view);
        let multi = ax.app.project_workspace.to_multi_board_file(&ax.app.engine);
        let multi_path = tmp.path().join("drone.sparksmith");
        sparksmith_io::write_multi_board_project(&multi_path, &multi)?;

        // Reset to a dirty single-board document so OpenPath triggers the unsaved prompt.
        let mut ax = Ax::new(Workspace::Schematic)?;
        ax.app.project_sync.signed_in_override = Some(true);
        ax.app.project_sync.store_path_override = Some(tmp.path().join("project-sync-2.json"));
        ax.app.engine.apply(
            ax.app.engine.revision(),
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Dirty Unsaved Board".into(),
            }),
        )?;
        ax.settle();
        assert!(ax.app.files.dirty());

        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("acme").ok_or("pub")?,
            project: SyncEntryName::parse("drone").ok_or("proj")?,
        };
        let carrier_slug = SyncBoardSlug::parse("carrier").ok_or("carrier slug")?;
        let rev = SyncHash::parse(SAMPLE_SHA).ok_or("sha")?;

        // 1. Dispatch 3D assembly pin link on dirty doc -> pauses for prompt, does NOT switch or say "Opened".
        let pin_link = deep_link::parse(&format!(
            "sparksmith://open/project/acme/drone?board=carrier&rev={SAMPLE_SHA}&note=99&view=3d&x_nm=10500000&y_nm=-2250000&z_nm=4800000&node=pcb__carrier"
        ))?;
        ax.app.dispatch_deep_link(&ax.ctx.clone(), pin_link);
        let (tx, rx) = mpsc::channel();
        tx.send(HubJobDone::OpenedProject {
            label: "acme/drone".into(),
            path: multi_path.clone(),
            record: None,
            board: Some(carrier_slug.clone()),
            revision: Some(rev),
        })?;
        ax.app.project_sync.hub_job = Some(("Opening…".into(), rx));
        ax.app.poll_project_sync(&ax.ctx);
        ax.settle();
        assert!(
            ax.app.files.prompting(),
            "dirty document must pause behind unsaved-changes prompt"
        );
        assert_eq!(
            ax.app.workspace,
            Workspace::Schematic,
            "workspace must NOT switch before file open is confirmed"
        );
        assert!(
            !ax.texts.iter().any(|t| t.contains("Opened acme/drone")),
            "must NOT announce Opened before file actually loads: {:?}",
            ax.texts
        );

        // 2. While prompting (busy), another OpenedProject must be rejected without announcing Opened.
        let (tx_busy, rx_busy) = mpsc::channel();
        tx_busy.send(HubJobDone::OpenedProject {
            label: "acme/other".into(),
            path: multi_path.clone(),
            record: None,
            board: None,
            revision: None,
        })?;
        ax.app.project_sync.hub_job = Some(("Opening…".into(), rx_busy));
        ax.app.poll_project_sync(&ax.ctx);
        assert!(
            ax.app.project_sync.pending_spatial_jump.is_none(),
            "busy refusal must clear pending jump"
        );

        // 3. Re-arm pending jump on the prompting open, then click Cancel on the unsaved prompt.
        ax.click(Role::Button, "Cancel")?;
        ax.settle();
        assert!(!ax.app.files.prompting());
        assert_eq!(ax.app.workspace, Workspace::Schematic);
        assert!(
            !ax.texts.iter().any(|t| t.contains("Opened acme/drone")),
            "cancelling prompt must never show Opened: {:?}",
            ax.texts
        );

        // 4. Clean document: dispatch the 3D multi-board link and let OpenPath load to completion.
        let mut ax = Ax::new(Workspace::Schematic)?;
        ax.app.project_sync.signed_in_override = Some(true);
        ax.app.project_sync.store_path_override = Some(tmp.path().join("project-sync-3.json"));
        let pin_link = deep_link::parse(&format!(
            "sparksmith://open/project/acme/drone?board=carrier&rev={SAMPLE_SHA}&note=99&view=3d&x_nm=10500000&y_nm=-2250000&z_nm=4800000&node=pcb__carrier"
        ))?;
        ax.app.dispatch_deep_link(&ax.ctx.clone(), pin_link);
        let rec = LocalSyncRecord::new_for_board(
            pref.clone(),
            carrier_slug.clone(),
            rev,
            SyncVisibility::Private,
            None,
            false,
            1_765_000_000,
            false,
        );
        let (tx_ok, rx_ok) = mpsc::channel();
        tx_ok.send(HubJobDone::OpenedProject {
            label: "acme/drone".into(),
            path: multi_path.clone(),
            record: Some(rec),
            board: Some(carrier_slug),
            revision: Some(rev),
        })?;
        ax.app.project_sync.hub_job = Some(("Opening…".into(), rx_ok));
        ax.app.poll_project_sync(&ax.ctx);

        ax.until("multi-board 3D pin opened and jump consumed", |ax| {
            ax.app.files.path() == Some(multi_path.as_path())
                && ax.app.project_sync.pending_spatial_jump.is_none()
        })?;
        assert_eq!(
            ax.app.project_workspace.active_board_id(),
            "carrier",
            "deep link must select the requested board"
        );
        assert_eq!(ax.app.workspace, Workspace::Pcb);
        assert!(
            ax.app.pcb.is_3d(),
            "view=3d deep link must switch PCB editor to 3D mode"
        );
        assert_eq!(ax.app.project_sync.review_state.selected_note_id, Some(99));

        // 5. Missing refdes / 3D node keeps the board open and reports clearly what could not be located.
        let missing_link = deep_link::parse(&format!(
            "sparksmith://open/project/acme/drone?board=carrier&rev={SAMPLE_SHA}&view=pcb&x_nm=1000000&y_nm=2000000&refdes=U999"
        ))?;
        let mut ax = Ax::new(Workspace::Schematic)?;
        ax.app.project_sync.signed_in_override = Some(true);
        ax.app.project_sync.store_path_override = Some(tmp.path().join("project-sync-4.json"));
        ax.app.dispatch_deep_link(&ax.ctx.clone(), missing_link);
        let (tx_m, rx_m) = mpsc::channel();
        tx_m.send(HubJobDone::OpenedProject {
            label: "acme/drone".into(),
            path: multi_path.clone(),
            record: None,
            board: SyncBoardSlug::parse("carrier"),
            revision: Some(rev),
        })?;
        ax.app.project_sync.hub_job = Some(("Opening…".into(), rx_m));
        ax.app.poll_project_sync(&ax.ctx);
        ax.until("missing-refdes board opened", |ax| {
            ax.app.files.path() == Some(multi_path.as_path())
                && ax.app.project_sync.pending_spatial_jump.is_none()
        })?;
        ax.frame(vec![]);
        assert_eq!(ax.app.project_workspace.active_board_id(), "carrier");
        assert_eq!(ax.app.workspace, Workspace::Pcb);
        assert!(
            !ax.app.pcb.is_3d(),
            "legacy view=pcb must open 2D PCB Layout mode"
        );
        assert!(
            ax.texts.iter().any(|t| t.contains("U999")),
            "missing refdes must be reported clearly: {:?}",
            ax.texts
        );
        Ok(())
    }

    /// F3: When a deep link requests an explicit revision `rev = A` with
    /// workspace/coordinates/refdes/note and the loaded board has `rev = B != A`,
    /// Desktop keeps the opened board open, clears the pending jump, does NOT
    /// apply any workspace switch / selection / spatial focus / note focus on
    /// the wrong revision, and reports an honest revision-mismatch warning.
    #[test]
    fn f3_revision_mismatch_aborts_spatial_jump_and_warns_honestly() -> Fallible {
        let _guard = ax_test_lock();
        let tmp = tempfile::tempdir()?;

        // Save a real board containing an actual component so we prove refdes
        // selection is skipped on mismatch even when the designator exists.
        let mut seed_ax = Ax::new(Workspace::Pcb)?;
        let target_refdes = seed_ax
            .app
            .engine
            .project()
            .instances
            .first()
            .map(|inst| inst.designator.clone())
            .ok_or("starter board has at least one instance")?;
        let board_path = tmp.path().join("drone.sparksmith");
        seed_ax.app.files.save_as_to(board_path.clone());
        seed_ax.until("seed board saved", |ax| {
            ax.app.files.path() == Some(board_path.as_path()) && !ax.app.files.dirty()
        })?;
        drop(seed_ax);

        let rev_a_hex = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let rev_b_hex = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let rev_b = SyncHash::parse(rev_b_hex).ok_or("rev B")?;
        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("acme").ok_or("pub")?,
            project: SyncEntryName::parse("drone").ok_or("proj")?,
        };
        let main_slug = SyncBoardSlug::main();

        let mut ax = Ax::new(Workspace::Schematic)?;
        ax.app.project_sync.signed_in_override = Some(true);
        ax.app.project_sync.store_path_override = Some(tmp.path().join("project-sync.json"));

        let link = deep_link::parse(&format!(
            "sparksmith://open/project/acme/drone?board=main&rev={rev_a_hex}&note=77&view=pcb&x_nm=12500000&y_nm=-4200000&refdes={target_refdes}"
        ))?;
        ax.app.dispatch_deep_link(&ax.ctx.clone(), link);

        let rec_b = LocalSyncRecord::new_for_board(
            pref,
            main_slug.clone(),
            rev_b,
            SyncVisibility::Private,
            None,
            false,
            1_765_000_000,
            false,
        );
        let (tx, rx) = mpsc::channel();
        tx.send(HubJobDone::OpenedProject {
            label: "acme/drone".into(),
            path: board_path.clone(),
            record: Some(rec_b),
            board: Some(main_slug),
            revision: Some(rev_b),
        })?;
        ax.app.project_sync.hub_job = Some(("Opening…".into(), rx));
        ax.app.poll_project_sync(&ax.ctx);

        ax.until("mismatched revision board opened and jump cleared", |ax| {
            ax.app.files.path() == Some(board_path.as_path())
                && ax.app.project_sync.pending_spatial_jump.is_none()
        })?;
        ax.frame(vec![]);

        // Board stays open, but NO workspace switch, selection, note focus, or spatial jump was applied.
        assert_eq!(ax.app.files.path(), Some(board_path.as_path()));
        assert_eq!(
            ax.app.workspace,
            Workspace::Schematic,
            "revision mismatch must NOT switch workspace to PCB"
        );
        assert!(
            ax.app.pcb.selected().is_empty(),
            "revision mismatch must NOT select component '{target_refdes}' on PCB"
        );
        assert!(
            ax.app.schematic.selected_objects(&ax.app.engine).is_empty(),
            "revision mismatch must NOT select component '{target_refdes}' on Schematic"
        );
        assert_eq!(
            ax.app.project_sync.review_state.selected_note_id, None,
            "revision mismatch must NOT focus review note #77"
        );
        assert_eq!(
            ax.app.project_sync.pending_note_focus, None,
            "revision mismatch must NOT queue pending note focus"
        );
        assert!(
            ax.texts.iter().any(|t| {
                t.contains("bbbbbbbb")
                    && t.contains("aaaaaaaa")
                    && t.contains("jump was not applied")
            }),
            "expected honest revision-mismatch warning toast: {:?}",
            ax.texts
        );
        Ok(())
    }

    /// F8: Verify honest per-board sync status and top-bar chip labels across:
    /// uploaded, local save without upload, failed upload, offline reopen,
    /// remote newer revision, and AI balance refresh.
    #[test]
    fn f8_honest_sync_status_and_header_chip_across_save_upload_fail_offline_and_remote() -> Fallible
    {
        use sparksmith_assist::model::account::AccountAi;
        use sparksmith_core::Operation;
        use sparksmith_core::schematic::SchematicCommand;

        let _guard = ax_test_lock();
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app
            .project_sync
            .set_test_signed_in_handle(Some("@alice".into()));
        let tmp = tempfile::tempdir()?;
        let store_path = tmp.path().join("project-sync.json");
        let file_path = tmp.path().join("board.sparksmith");
        ax.app.project_sync.store_path_override = Some(store_path.clone());

        // Save initial project to disk.
        ax.app.files.save_as_to(file_path.clone());
        ax.until("initial save finished", |ax| {
            ax.app.files.path() == Some(file_path.as_path()) && !ax.app.files.dirty()
        })?;
        let hash_v1 = hash_local_file(&file_path)?;
        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
            project: SyncEntryName::parse("honest-board").ok_or("proj")?,
        };
        let main_slug = SyncBoardSlug::main();
        let rev_v1 = SyncHash::parse(SAMPLE_SHA).ok_or("sha v1")?;
        let rev_v2 =
            SyncHash::parse("ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff")
                .ok_or("sha v2")?;

        // 1. Successful upload -> Uploaded (both without and with AI balance).
        let rec_v1 = LocalSyncRecord::new_for_board_with_local_hash(
            pref.clone(),
            main_slug.clone(),
            rev_v1,
            hash_v1,
            SyncVisibility::Private,
            None,
            false,
            1_765_000_000,
            false,
        );
        ax.app.project_sync.persist_sync_record(&file_path, &rec_v1);
        let epoch = ax.app.project_sync.project_epoch;
        let (tx_up, rx_up) = mpsc::channel();
        tx_up.send(JobDone::Uploaded {
            target_project: pref.clone(),
            board: main_slug.clone(),
            opening_epoch: epoch,
            record: rec_v1.clone(),
            revisions: Vec::new(),
            share_url: None,
            generated_recovery: None,
            public_fab_zip_error: None,
            claimed_publisher: None,
        })?;
        ax.app.project_sync.job = Some(("Uploading…".into(), rx_up));
        ax.app.poll_project_sync(&ax.ctx);
        ax.settle();

        assert_eq!(
            ax.app.active_board_sync_status(),
            Some(BoardSyncStatus::Uploaded)
        );
        assert_eq!(
            ax.app.hub_status_chip_label("@alice", None),
            "@alice · Uploaded"
        );
        ax.find(Role::Button, "@alice · Uploaded")?;

        // With cached AI balance, header chip STILL shows honest sync status!
        ax.app.assistant.account_ai = Some(AccountAi {
            balance_neur: 17_000_000_000,
            available_neur: 17_000_000_000,
            allowed: true,
            ..AccountAi::default()
        });
        ax.settle();
        assert_eq!(
            ax.app.hub_status_chip_label("@alice", Some("€17.00")),
            "@alice · €17.00 · Uploaded"
        );
        ax.find(Role::Button, "@alice · €17.00 · Uploaded")?;

        // 2. Local edit BEFORE saving -> dirty file MUST show "Unsaved changes" (distinct from "Saved locally"!).
        ax.app.engine.apply(
            ax.app.engine.revision(),
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Saved Locally Only".into(),
            }),
        )?;
        ax.settle();

        assert!(ax.app.files.dirty(), "file has unsaved in-memory edits");
        assert_eq!(
            ax.app.active_board_sync_status(),
            Some(BoardSyncStatus::UnsavedChanges),
            "dirty edited board before local save must report UnsavedChanges"
        );
        assert_eq!(
            ax.app.hub_status_chip_label("@alice", None),
            "@alice · Unsaved changes"
        );
        assert_eq!(
            ax.app.hub_status_chip_label("@alice", Some("€17.00")),
            "@alice · €17.00 · Unsaved changes"
        );
        ax.find(Role::Button, "@alice · €17.00 · Unsaved changes")?;

        // 2b. Local save WITHOUT upload -> clean file transitions to "Saved locally" (never "Synced" or "Uploaded"!).
        ax.app.files.request(crate::file_ui::Action::Save);
        ax.until("local save finished", |ax| !ax.app.files.dirty())?;
        ax.settle();

        assert!(!ax.app.files.dirty(), "file is clean on disk");
        assert_eq!(
            ax.app.active_board_sync_status(),
            Some(BoardSyncStatus::SavedLocally),
            "clean local save without upload must report SavedLocally"
        );
        assert_eq!(
            ax.app.hub_status_chip_label("@alice", Some("€17.00")),
            "@alice · €17.00 · Saved locally"
        );
        ax.find(Role::Button, "@alice · €17.00 · Saved locally")?;

        // 3. Failed upload -> remains SavedLocally.
        let (tx_fail, rx_fail) = mpsc::channel();
        tx_fail.send(JobDone::failed("network down"))?;
        ax.app.project_sync.job = Some(("Uploading…".into(), rx_fail));
        ax.app.poll_project_sync(&ax.ctx);
        ax.settle();
        assert_eq!(
            ax.app.active_board_sync_status(),
            Some(BoardSyncStatus::SavedLocally),
            "failed upload must stay SavedLocally"
        );

        // 3b. Uploading the saved local file transitions cleanly to Uploaded!
        let hash_v2 = hash_local_file(&file_path)?;
        let rec_v2 = LocalSyncRecord::new_for_board_with_local_hash(
            pref.clone(),
            main_slug.clone(),
            rev_v1,
            hash_v2,
            SyncVisibility::Private,
            None,
            false,
            1_765_000_100,
            false,
        );
        let epoch = ax.app.project_sync.project_epoch;
        let (tx_up2, rx_up2) = mpsc::channel();
        tx_up2.send(JobDone::Uploaded {
            target_project: pref.clone(),
            board: main_slug.clone(),
            opening_epoch: epoch,
            record: rec_v2.clone(),
            revisions: Vec::new(),
            share_url: None,
            generated_recovery: None,
            public_fab_zip_error: None,
            claimed_publisher: None,
        })?;
        ax.app.project_sync.job = Some(("Uploading…".into(), rx_up2));
        ax.app.poll_project_sync(&ax.ctx);
        ax.settle();
        assert_eq!(
            ax.app.active_board_sync_status(),
            Some(BoardSyncStatus::Uploaded),
            "successful upload after local save must report Uploaded"
        );
        assert_eq!(
            ax.app.hub_status_chip_label("@alice", Some("€17.00")),
            "@alice · €17.00 · Uploaded"
        );
        ax.find(Role::Button, "@alice · €17.00 · Uploaded")?;

        // 4. Reopen offline (record hash matches disk, no remote head observed in session) -> StatusUnknown!
        ax.app.project_sync.persist_sync_record(&file_path, &rec_v2);
        ax.app.project_sync.reset_for(Some(file_path.clone()));
        ax.app.assistant.account_ai = None;
        ax.app.poll_project_sync(&ax.ctx);
        ax.settle();
        assert_eq!(
            ax.app.active_board_sync_status(),
            Some(BoardSyncStatus::StatusUnknown),
            "reopening offline without observing remote head must report StatusUnknown"
        );
        ax.find(Role::Button, "@alice · Status unknown")?;

        // 5. Remote newer revision observed on refresh -> RemoteChanged!
        let epoch = ax.app.project_sync.project_epoch;
        let (tx_ref, rx_ref) = mpsc::channel();
        tx_ref.send(JobDone::Refreshed {
            target_project: pref,
            target_board: main_slug,
            opening_epoch: epoch,
            record: Some(rec_v2),
            revisions: vec![SyncOwnerRevision {
                revision: sparksmith_hub_contract::project::RevisionInfo {
                    sha256: rev_v2,
                    parent: Some(rev_v1),
                    bytes: 1024,
                    uploaded_at: 1_765_000_200,
                    eco: None,
                    e2ee_assets: None,
                    public_fab_zip_sha256: None,
                    fab_compatibility: Vec::new(),
                },
                machine: sparksmith_hub_contract::publish::Text::new("remote-host")
                    .ok_or("machine text")?,
            }],
            share_url: None,
            e2ee_policy: None,
            milestones: Vec::new(),
            org_policy: None,
            error: None,
        })?;
        ax.app.project_sync.job = Some(("Refreshing…".into(), rx_ref));
        ax.app.poll_project_sync(&ax.ctx);
        ax.settle();
        assert_eq!(
            ax.app.active_board_sync_status(),
            Some(BoardSyncStatus::RemoteChanged),
            "newer remote head must report RemoteChanged"
        );
        ax.find(Role::Button, "@alice · Remote changed")?;
        Ok(())
    }
}
