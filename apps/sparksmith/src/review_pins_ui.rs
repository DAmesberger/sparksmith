//! Phase B Board Review Workspace UI: spatial review pin overlays + thread
//! popover for Schematic, PCB Layout, and 3D (screen-projected via `view_proj`),
//! formal discipline sign-off strip, and collapsible Markdown Research Docs &
//! CAS attachment drawer.
//!
//! Offline-first & zero-account invariant:
//! - When offline, unsigned-in, or no pins are loaded, overlays paint nothing
//!   and the workspace drawer stays silent.
use crate::kit;
use egui::{
    Color32, CornerRadius, FontId, Id, Painter, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2,
    pos2, vec2,
};
use sparksmith_assist::hub_review::{
    CreateNoteRequest, DocAsset, DocWriteCondition, NoteSeverity, NoteStatus, NoteView,
    ProjectNote, ProjectReview, ResearchDoc, ResearchDocSummary, ReviewDecision, ReviewDiscipline,
    WorkspaceRole, WorkspaceSummary,
};
use sparksmith_core::ContentHash;
use sparksmith_hub_contract::ids::BoardSlug;
use sparksmith_hub_contract::project::ProjectRef;
use sparksmith_ui::chat_cards::{self, ChipTone};
use sparksmith_ui::theme::{self, Tokens};
use sparksmith_ui::ui_kit::{self, Button};
use std::sync::{Mutex, PoisonError};

/// Process-local active canvas pin snapshot shared between the Hub review
/// workspace and the Schematic / PCB Layout / 3D canvas hooks.
///
/// Empty by default (offline-first invariant: zero cost & zero visual noise
/// when signed out or offline).
#[derive(Clone, Debug, Default)]
struct CanvasPinSnapshot {
    signed_in: bool,
    role: WorkspaceRole,
    current_project: Option<ProjectRef>,
    current_board: Option<BoardSlug>,
    current_revision_sha: Option<ContentHash>,
    next_submission_id: u64,
    notes: Vec<ProjectNote>,
    selected_note_id: Option<u64>,
    reply_draft: String,
    pending_actions: Vec<ReviewAction>,
}

static CANVAS_PINS: Mutex<CanvasPinSnapshot> = Mutex::new(CanvasPinSnapshot {
    signed_in: false,
    role: WorkspaceRole::Viewer,
    current_project: None,
    current_board: None,
    current_revision_sha: None,
    next_submission_id: 1,
    notes: Vec::new(),
    selected_note_id: None,
    reply_draft: String::new(),
    pending_actions: Vec::new(),
});

/// Publish the active project's review notes to the Schematic/Layout/3D canvas
/// overlay snapshot. Passing `signed_in = false` clears all pins immediately.
pub fn sync_canvas_pins(
    signed_in: bool,
    role: WorkspaceRole,
    notes: &[ProjectNote],
    selected_note_id: Option<u64>,
) {
    let mut guard = CANVAS_PINS.lock().unwrap_or_else(PoisonError::into_inner);
    guard.signed_in = signed_in;
    guard.role = role;
    if signed_in {
        guard.notes = notes.to_vec();
        if selected_note_id.is_some() {
            guard.selected_note_id = selected_note_id;
        }
    } else {
        guard.notes.clear();
        guard.selected_note_id = None;
        guard.reply_draft.clear();
        guard.pending_actions.clear();
        guard.current_project = None;
        guard.current_board = None;
        guard.current_revision_sha = None;
    }
}

/// Update the active `(project, board, revision_sha)` context used to bind
/// Spot Tool Team Notes at capture time and flag outdated review pins.
pub fn set_active_review_target(
    project: Option<ProjectRef>,
    board: Option<BoardSlug>,
    revision_sha: Option<ContentHash>,
) {
    let mut guard = CANVAS_PINS.lock().unwrap_or_else(PoisonError::into_inner);
    guard.current_project = project;
    guard.current_board = board;
    guard.current_revision_sha = revision_sha;
}

/// Hydrate the shared canvas review session (`signed_in`, `role`, and active
/// `(project, board, revision_sha)` target) from live account & sync state
/// without requiring the user to manually open the `Review` tab first.
///
/// Preserves loaded canvas pins while the user stays on the same
/// `(project, board)`, clears stale pins when switching projects/boards, and
/// clears all session state immediately when `signed_in == false`.
pub fn sync_canvas_context(
    signed_in: bool,
    role: WorkspaceRole,
    project: Option<ProjectRef>,
    board: Option<BoardSlug>,
    revision_sha: Option<ContentHash>,
) {
    let mut guard = CANVAS_PINS.lock().unwrap_or_else(PoisonError::into_inner);
    if !signed_in {
        guard.signed_in = false;
        guard.role = WorkspaceRole::Viewer;
        guard.notes.clear();
        guard.selected_note_id = None;
        guard.reply_draft.clear();
        guard.pending_actions.clear();
        guard.current_project = None;
        guard.current_board = None;
        guard.current_revision_sha = None;
        return;
    }
    let scope_changed = guard.current_project != project || guard.current_board != board;
    guard.signed_in = true;
    guard.role = role;
    guard.current_project = project;
    guard.current_board = board;
    guard.current_revision_sha = revision_sha;
    if scope_changed {
        guard.notes.clear();
        guard.selected_note_id = None;
    }
}

/// Whether the shared canvas review snapshot currently considers the user
/// signed in to Sparksmith Hub.
#[cfg(test)]
pub fn is_canvas_signed_in() -> bool {
    let guard = CANVAS_PINS.lock().unwrap_or_else(PoisonError::into_inner);
    guard.signed_in
}

/// Read the active `(project, board, revision_sha)` snapshot captured for Spot
/// Tool Team Notes.
pub fn active_review_target() -> (Option<ProjectRef>, Option<BoardSlug>, Option<ContentHash>) {
    let guard = CANVAS_PINS.lock().unwrap_or_else(PoisonError::into_inner);
    (
        guard.current_project.clone(),
        guard.current_board.clone(),
        guard.current_revision_sha,
    )
}

/// Whether `note` was authored against a different revision than `current_head`.
pub fn is_note_outdated(note: &ProjectNote, current_head: Option<&ContentHash>) -> bool {
    match (note.revision_sha.as_ref(), current_head) {
        (Some(rev), Some(head)) => rev != head,
        _ => false,
    }
}

/// Human-readable `"Outdated"` badge text when a note's revision differs from
/// `current_head` (e.g. `"Outdated · rev a1b2c3d"`).
pub fn note_outdated_label(
    note: &ProjectNote,
    current_head: Option<&ContentHash>,
) -> Option<String> {
    let rev = note.revision_sha.as_ref()?;
    let head = current_head?;
    if rev == head {
        return None;
    }
    let hex = rev.to_string();
    let short: String = hex.chars().take(7).collect();
    Some(format!("Outdated · rev {short}"))
}

/// Whether the user is currently signed into a Hub workspace that can submit
/// persistent Team Notes.
pub fn can_submit_team_notes() -> bool {
    let guard = CANVAS_PINS.lock().unwrap_or_else(PoisonError::into_inner);
    guard.signed_in && guard.role.can_review()
}

/// Build and validate a Hub [`CreateNoteRequest`] from a unified Spot Tool pick.
#[allow(clippy::too_many_arguments)]
pub fn build_team_note_request(
    board: Option<sparksmith_hub_contract::ids::BoardSlug>,
    revision_sha: Option<ContentHash>,
    view: NoteView,
    x_nm: Option<i64>,
    y_nm: Option<i64>,
    layer: Option<String>,
    refdes: Option<String>,
    node_key: Option<String>,
    local_pos_mm: Option<[f64; 3]>,
    normal_dir: Option<[f32; 3]>,
    body: String,
) -> Result<CreateNoteRequest, String> {
    let req = CreateNoteRequest {
        board,
        revision_sha,
        assembly_rev: None,
        view,
        x_nm,
        y_nm,
        layer: layer.filter(|s| !s.trim().is_empty()),
        refdes: refdes.filter(|s| !s.trim().is_empty()),
        node_key: node_key.filter(|s| !s.trim().is_empty()),
        local_pos_mm,
        normal_dir,
        discipline: None,
        severity: None,
        body: body.trim().to_owned(),
    };
    req.check().map_err(|e| e.to_string())?;
    Ok(req)
}

/// Queue a validated typed Team Note creation through the shared canvas review
/// action pipeline so `project_sync` commits it to Hub WITHOUT flattening 3D
/// anchors into text or discarding `board` / `revision_sha`.
///
/// Returns `Ok(submission_id)` ONLY when signed in with Reviewer+ permission
/// and queued for Hub delivery (caller must keep draft/anchor pending until Hub
/// acknowledges!). Returns `Err(reason)` when offline or lacking permission.
pub fn enqueue_team_note(
    project: Option<ProjectRef>,
    req: &CreateNoteRequest,
) -> Result<u64, String> {
    req.check().map_err(|e| e.to_string())?;
    let mut guard = CANVAS_PINS.lock().unwrap_or_else(PoisonError::into_inner);
    if !guard.signed_in {
        return Err("Sign in to Sparksmith Hub to submit persistent Team Notes.".into());
    }
    if !guard.role.can_review() {
        return Err("Reviewer or Editor access is required to submit Team Notes.".into());
    }
    let submission_id = guard.next_submission_id.max(1);
    guard.next_submission_id = submission_id.saturating_add(1);
    let resolved_project = project.or_else(|| guard.current_project.clone());
    guard.pending_actions.push(ReviewAction::CreateNote {
        submission_id,
        project: resolved_project,
        request: Box::new(req.clone()),
    });
    Ok(submission_id)
}

/// Clear all active canvas review pins (e.g. when closing a project or signing out).
pub fn clear_canvas_pins() {
    sync_canvas_pins(false, WorkspaceRole::Viewer, &[], None);
}

/// Focus a specific review note pin (for example from a `sparksmith://` spatial
/// deep link with `?note={id}`).
pub fn focus_canvas_note(note_id: u64) {
    let mut guard = CANVAS_PINS.lock().unwrap_or_else(PoisonError::into_inner);
    guard.selected_note_id = Some(note_id);
}

/// Drain any interactive popover actions triggered on the canvas overlay.
pub fn drain_canvas_actions() -> Vec<ReviewAction> {
    let mut guard = CANVAS_PINS.lock().unwrap_or_else(PoisonError::into_inner);
    std::mem::take(&mut guard.pending_actions)
}

/// User actions emitted by the Phase B Review Workspace UI and canvas overlays.
#[derive(Clone, Debug, PartialEq)]
pub enum ReviewAction {
    RefreshWorkspace,
    SelectNote(Option<u64>),
    CreateNote {
        submission_id: u64,
        project: Option<ProjectRef>,
        request: Box<CreateNoteRequest>,
    },
    ReplyNote {
        note_id: u64,
        body: String,
    },
    SetNoteStatus {
        note_id: u64,
        status: NoteStatus,
    },
    DeleteNote {
        note_id: u64,
    },
    SubmitSignOff {
        discipline: ReviewDiscipline,
        decision: ReviewDecision,
        summary: String,
    },
    OpenDoc {
        slug: String,
    },
    SaveDoc {
        slug: String,
        title: String,
        body_md: String,
        condition: DocWriteCondition,
    },
    DeleteDoc {
        slug: String,
        expected_id: u64,
        expected_version: u64,
        expected_updated_at: u64,
    },
    UploadDocAsset {
        slug: String,
    },
    DownloadDocAsset {
        slug: String,
        asset_id: u64,
        filename: String,
    },
}

/// Classification of a `409` optimistic-concurrency conflict while saving,
/// creating, or deleting a shared research document (F1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocConflictKind {
    /// Another collaborator updated the document since it was loaded (`409 doc.conflict`).
    StaleVersion,
    /// A `create_only` save targeted a slug that already exists (`409 doc.slug_exists`).
    SlugExists,
}

/// Recovery state shown inline in the research document editor when Hub rejects
/// a write or delete with `409 Conflict`, keeping the user's draft intact (F1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocConflictState {
    pub kind: DocConflictKind,
    pub slug: String,
    pub message: String,
    /// Editable alternative slug used when saving the open draft as a new copy.
    pub copy_slug: String,
}

impl DocConflictState {
    pub fn new(kind: DocConflictKind, slug: String, message: String) -> Self {
        let copy_slug = suggest_copy_slug(&slug);
        Self {
            kind,
            slug,
            message,
            copy_slug,
        }
    }
}

fn suggest_copy_slug(slug: &str) -> String {
    let base = slug.trim().trim_end_matches('-');
    let suffix = "-copy";
    let max_base = 64usize.saturating_sub(suffix.len());
    let truncated: String = base.chars().take(max_base).collect();
    let clean = truncated.trim_end_matches('-');
    if clean.is_empty() {
        "doc-copy".to_owned()
    } else {
        format!("{clean}{suffix}")
    }
}

/// UI state for the Phase B Board Review Workspace panel (spatial notes,
/// discipline sign-offs, and collapsible Markdown research docs drawer).
#[derive(Clone, Debug, Default)]
pub struct ReviewWorkspaceState {
    pub signed_in: bool,
    pub active_project: Option<ProjectRef>,
    pub active_board: Option<BoardSlug>,
    pub active_revision_sha: Option<ContentHash>,
    pub summary: Option<WorkspaceSummary>,
    pub notes: Vec<ProjectNote>,
    pub selected_note_id: Option<u64>,
    pub show_resolved: bool,
    pub new_note_view: NoteView,
    pub new_note_discipline: ReviewDiscipline,
    pub new_note_severity: NoteSeverity,
    pub new_note_refdes: String,
    pub new_note_layer: String,
    pub new_note_body: String,
    pub reply_draft: String,
    pub reviews: Vec<ProjectReview>,
    pub approved_count: u64,
    pub changes_requested_count: u64,
    pub signoff_discipline: ReviewDiscipline,
    pub signoff_decision: ReviewDecision,
    pub signoff_summary: String,
    pub docs_drawer_open: bool,
    pub docs: Vec<ResearchDocSummary>,
    pub active_doc: Option<ResearchDoc>,
    pub editing_doc: bool,
    pub doc_slug_draft: String,
    pub doc_title_draft: String,
    pub doc_body_draft: String,
    pub doc_conflict: Option<DocConflictState>,
    pub busy: bool,
    pub status_message: Option<String>,
    pub error_message: Option<String>,
}

impl ReviewWorkspaceState {
    pub fn role(&self) -> WorkspaceRole {
        self.summary
            .as_ref()
            .map_or(WorkspaceRole::Viewer, |s| s.role)
    }

    pub fn is_offline(&self) -> bool {
        !self.signed_in
    }

    /// Push this state's pins and active `(project, board, revision_sha)` target
    /// into the shared Schematic/Layout/3D canvas overlay.
    pub fn publish_to_canvas(&self) {
        let project = self
            .active_project
            .clone()
            .or_else(|| self.summary.as_ref().map(|s| s.project.clone()));
        let board = self
            .active_board
            .clone()
            .or_else(|| self.summary.as_ref().and_then(|s| s.board.clone()));
        let head = self.active_revision_sha.or_else(|| {
            self.summary
                .as_ref()
                .and_then(|s| s.latest.as_ref().map(|r| r.revision.sha256))
        });
        sync_canvas_pins(
            self.signed_in,
            self.role(),
            &self.notes,
            self.selected_note_id,
        );
        if self.signed_in {
            set_active_review_target(project, board, head);
        }
    }

    /// Load an opened or committed research doc into the edit buffers and close
    /// the edit form cleanly once the server confirms the write.
    pub fn set_active_doc(&mut self, doc: ResearchDoc) {
        self.doc_slug_draft = doc.slug.clone();
        self.doc_title_draft = doc.title.clone();
        self.doc_body_draft = doc.body_md.clone();
        self.active_doc = Some(doc);
        self.editing_doc = false;
        self.doc_conflict = None;
    }

    /// Surface a `409` research-doc conflict while preserving the user's open
    /// draft (`editing_doc`, `doc_slug_draft`, `doc_title_draft`, `doc_body_draft`).
    pub fn set_doc_conflict(&mut self, kind: DocConflictKind, slug: String, message: String) {
        self.error_message = Some(message.clone());
        self.doc_conflict = Some(DocConflictState::new(kind, slug, message));
    }
}

/// Convert integer nanometres `(x_nm, y_nm)` into board/sheet millimetres.
pub fn nm_to_mm(x_nm: i64, y_nm: i64) -> [f64; 2] {
    [x_nm as f64 / 1_000_000.0, y_nm as f64 / 1_000_000.0]
}

/// Project a 3D world point in millimetres `[x_mm, y_mm, z_mm]` through a
/// column-major 4×4 `view_proj` matrix into screen coordinates within `rect`.
///
/// Returns `None` if the point lies behind the camera (`clip_w <= 0`) or
/// outside clip space.
pub fn project_3d_to_screen(
    world_mm: [f32; 3],
    view_proj: &[[f32; 4]; 4],
    rect: Rect,
) -> Option<Pos2> {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return None;
    }
    let [x, y, z] = world_mm;
    let cx = view_proj[0][0] * x + view_proj[1][0] * y + view_proj[2][0] * z + view_proj[3][0];
    let cy = view_proj[0][1] * x + view_proj[1][1] * y + view_proj[2][1] * z + view_proj[3][1];
    let cz = view_proj[0][2] * x + view_proj[1][2] * y + view_proj[2][2] * z + view_proj[3][2];
    let cw = view_proj[0][3] * x + view_proj[1][3] * y + view_proj[2][3] * z + view_proj[3][3];
    if !cw.is_finite() || cw <= 1e-5 {
        return None;
    }
    let ndc_x = cx / cw;
    let ndc_y = cy / cw;
    let ndc_z = cz / cw;
    if !ndc_x.is_finite()
        || !ndc_y.is_finite()
        || !ndc_z.is_finite()
        || !(-1.1..=1.1).contains(&ndc_x)
        || !(-1.1..=1.1).contains(&ndc_y)
        || !(-1.0..=1.0).contains(&ndc_z)
    {
        return None;
    }
    let sx = rect.left() + (ndc_x * 0.5 + 0.5) * rect.width();
    let sy = rect.top() + (0.5 - ndc_y * 0.5) * rect.height();
    Some(pos2(sx, sy))
}

/// Surgical PCB Layout canvas hook: paints spatial review pins for `NoteView::Layout`
/// and interactive thread popover when signed in and pins exist; zero work otherwise.
pub fn paint_layout_review_pins(
    ui: &mut Ui,
    painter: &Painter,
    surface: Rect,
    to_screen: impl Fn(i64, i64) -> Pos2,
) {
    paint_canvas_overlay_for_view(ui, painter, surface, NoteView::Layout, to_screen);
}

/// Surgical Schematic canvas hook: paints spatial review pins for `NoteView::Schematic`
/// and interactive thread popover when signed in and pins exist; zero work otherwise.
pub fn paint_schematic_review_pins(
    ui: &mut Ui,
    painter: &Painter,
    surface: Rect,
    to_screen: impl Fn(i64, i64) -> Pos2,
) {
    paint_canvas_overlay_for_view(ui, painter, surface, NoteView::Schematic, to_screen);
}

/// 3D viewport spatial review pin hook: screen-projects `NoteView::ThreeD` (and
/// `NoteView::Layout`) spatial notes onto the board surface using `view_proj`.
#[allow(dead_code)]
pub fn paint_3d_review_pins(
    ui: &mut Ui,
    painter: &Painter,
    surface: Rect,
    view_proj: &[[f32; 4]; 4],
    board_z_mm: f32,
) {
    let snapshot = {
        let guard = CANVAS_PINS.lock().unwrap_or_else(PoisonError::into_inner);
        if !guard.signed_in || guard.notes.is_empty() {
            return;
        }
        guard.clone()
    };
    let mut positioned = Vec::new();
    for note in &snapshot.notes {
        if !matches!(note.view, NoteView::ThreeD | NoteView::Layout) {
            continue;
        }
        if let (Some(x_nm), Some(y_nm)) = (note.x_nm, note.y_nm) {
            let [x_mm, y_mm] = nm_to_mm(x_nm, y_nm);
            if let Some(pos) =
                project_3d_to_screen([x_mm as f32, y_mm as f32, board_z_mm], view_proj, surface)
                && surface.contains(pos)
            {
                positioned.push((note, pos));
            }
        }
    }
    if positioned.is_empty() {
        return;
    }
    paint_pins_and_popover(ui, painter, surface, &snapshot, &positioned);
}

fn paint_canvas_overlay_for_view(
    ui: &mut Ui,
    painter: &Painter,
    surface: Rect,
    view_kind: NoteView,
    to_screen: impl Fn(i64, i64) -> Pos2,
) {
    let snapshot = {
        let guard = CANVAS_PINS.lock().unwrap_or_else(PoisonError::into_inner);
        if !guard.signed_in || guard.notes.is_empty() {
            return;
        }
        guard.clone()
    };
    let mut positioned = Vec::new();
    for note in &snapshot.notes {
        if note.view != view_kind {
            continue;
        }
        if let (Some(x_nm), Some(y_nm)) = (note.x_nm, note.y_nm) {
            let pos = to_screen(x_nm, y_nm);
            if surface.expand(24.0).contains(pos) {
                positioned.push((note, pos));
            }
        }
    }
    if positioned.is_empty() {
        return;
    }
    paint_pins_and_popover(ui, painter, surface, &snapshot, &positioned);
}

fn pin_palette(status: NoteStatus, selected: bool) -> (Color32, Color32) {
    let fill = match status {
        NoteStatus::Open => {
            if selected {
                Color32::from_rgb(245, 158, 11)
            } else {
                Color32::from_rgb(217, 119, 6)
            }
        }
        NoteStatus::Resolved => {
            if selected {
                Color32::from_rgb(34, 197, 94)
            } else {
                Color32::from_rgb(22, 163, 74)
            }
        }
    };
    let ring = if theme::is_dark() {
        Color32::from_rgb(18, 20, 26)
    } else {
        Color32::WHITE
    };
    (fill, ring)
}

fn paint_pins_and_popover(
    ui: &mut Ui,
    painter: &Painter,
    surface: Rect,
    snapshot: &CanvasPinSnapshot,
    positioned: &[(&ProjectNote, Pos2)],
) {
    let mut clicked_id = None;
    let mut selected_anchor = None;
    for &(note, pos) in positioned {
        let selected = snapshot.selected_note_id == Some(note.id);
        let outdated = is_note_outdated(note, snapshot.current_revision_sha.as_ref());
        let (mut fill, ring) = pin_palette(note.status, selected);
        if outdated && !selected {
            fill = fill.gamma_multiply(0.65);
        }
        let radius = if selected { 11.5 } else { 9.5 };

        let hit_rect = Rect::from_center_size(pos, Vec2::splat(radius * 2.4));
        let resp = ui.interact(
            hit_rect,
            Id::unique(("hub-review-pin", note.id)),
            Sense::click(),
        );
        if resp.clicked() {
            clicked_id = Some(if selected { None } else { Some(note.id) });
        }

        // Pin teardrop badge with crisp border + note index
        painter.circle(pos, radius, fill, Stroke::new(1.75, ring));
        let label = note
            .refdes
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|r| r.to_owned())
            .unwrap_or_else(|| format!("#{}", note.id));
        let badge_text = if label.len() <= 4 {
            label
        } else {
            format!("#{}", note.id)
        };
        let galley = painter.layout_no_wrap(badge_text, FontId::proportional(9.5), Color32::WHITE);
        painter.galley(pos - galley.size() * 0.5, galley, Color32::WHITE);

        if selected {
            selected_anchor = Some((note, pos));
        }
    }

    if let Some(next_sel) = clicked_id {
        let mut guard = CANVAS_PINS.lock().unwrap_or_else(PoisonError::into_inner);
        guard.selected_note_id = next_sel;
        guard
            .pending_actions
            .push(ReviewAction::SelectNote(next_sel));
    }

    if let Some((note, anchor)) = selected_anchor {
        let pop_pos = pos2(
            (anchor.x + 16.0).min((surface.right() - 290.0).max(surface.left() + 8.0)),
            (anchor.y - 12.0).clamp(
                surface.top() + 8.0,
                (surface.bottom() - 210.0).max(surface.top() + 8.0),
            ),
        );
        let mut guard = CANVAS_PINS.lock().unwrap_or_else(PoisonError::into_inner);
        let role = guard.role;
        let mut reply_draft = guard.reply_draft.clone();
        let mut emitted = Vec::new();
        let mut close_popover = false;

        let pop_rect = Rect::from_min_size(pop_pos, vec2(290.0, 220.0));
        ui.scope_builder(
            egui::UiBuilder::new()
                .id_salt(("hub-review-pin-popover", note.id))
                .max_rect(pop_rect),
            |ui| {
                let t = Tokens::get();
                egui::Frame::NONE
                    .fill(t.panel)
                    .stroke(Stroke::new(1.0, t.border))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_max_width(276.0);
                        ui.horizontal(|ui| {
                            let status_text = match note.status {
                                NoteStatus::Open => "Open",
                                NoteStatus::Resolved => "Resolved",
                            };
                            ui_kit::section_heading(
                                ui,
                                &format!("Note #{} · {status_text}", note.id),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui_kit::button(ui, "Close", Button::Normal).clicked() {
                                        close_popover = true;
                                    }
                                },
                            );
                        });
                        if let Some(meta) = format_note_location(note) {
                            kit::note(ui, &meta);
                        }
                        render_note_metadata_chips(ui, note);
                        if let Some(outdated) =
                            note_outdated_label(note, snapshot.current_revision_sha.as_ref())
                        {
                            chat_cards::chip(ui, &outdated, ChipTone::Warning);
                        }
                        ui.label(format!("{}: {}", note.author_email, note.body));
                        if !note.replies.is_empty() {
                            ui.add_space(6.0);
                            for reply in &note.replies {
                                ui.small(format!("{}: {}", reply.author_email, reply.body));
                            }
                        }
                        if role.can_review() {
                            ui.add_space(6.0);
                            ui.add(
                                egui::TextEdit::singleline(&mut reply_draft)
                                    .hint_text("Write a reply…")
                                    .desired_width(250.0),
                            );
                            ui.horizontal(|ui| {
                                let can_send = !reply_draft.trim().is_empty();
                                if ui_kit::button(ui, "Reply", Button::Enabled(can_send)).clicked()
                                {
                                    emitted.push(ReviewAction::ReplyNote {
                                        note_id: note.id,
                                        body: reply_draft.trim().to_owned(),
                                    });
                                    reply_draft.clear();
                                }
                                let (toggle_label, next_status) = match note.status {
                                    NoteStatus::Open => ("Resolve", NoteStatus::Resolved),
                                    NoteStatus::Resolved => ("Reopen", NoteStatus::Open),
                                };
                                if ui_kit::button(ui, toggle_label, Button::Normal).clicked() {
                                    emitted.push(ReviewAction::SetNoteStatus {
                                        note_id: note.id,
                                        status: next_status,
                                    });
                                }
                            });
                        }
                    });
            },
        );

        guard.reply_draft = reply_draft;
        if close_popover {
            guard.selected_note_id = None;
            emitted.push(ReviewAction::SelectNote(None));
        }
        guard.pending_actions.extend(emitted);
    }
}

/// Format a concise human-readable location badge for a spatial review note.
pub fn format_note_location(note: &ProjectNote) -> Option<String> {
    let mut parts = Vec::new();
    parts.push(view_label(note.view).to_owned());
    if let Some(refdes) = note.refdes.as_deref().filter(|s| !s.is_empty()) {
        parts.push(refdes.to_owned());
    }
    if let Some(layer) = note.layer.as_deref().filter(|s| !s.is_empty()) {
        parts.push(layer.to_owned());
    }
    if let Some(node_key) = note.node_key.as_deref().filter(|s| !s.is_empty()) {
        parts.push(node_key.to_owned());
    }
    if let (Some(x_nm), Some(y_nm)) = (note.x_nm, note.y_nm) {
        let [x_mm, y_mm] = nm_to_mm(x_nm, y_nm);
        parts.push(format!("({x_mm:.2}, {y_mm:.2}) mm"));
    } else if let Some([x_mm, y_mm, z_mm]) = note.local_pos_mm {
        parts.push(format!("({x_mm:.2}, {y_mm:.2}, {z_mm:.2}) mm"));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn view_label(view: NoteView) -> &'static str {
    match view {
        NoteView::General => "General",
        NoteView::Schematic => "Schematic",
        NoteView::Layout => "PCB Layout",
        NoteView::ThreeD => "3D",
        NoteView::Assembly => "3D Assembly",
        NoteView::Bom => "BOM",
    }
}

fn severity_chip_tone(severity: NoteSeverity) -> ChipTone {
    match severity {
        NoteSeverity::Blocking => ChipTone::Danger,
        NoteSeverity::Question => ChipTone::Warning,
        NoteSeverity::Note => ChipTone::Neutral,
    }
}

fn render_note_metadata_chips(ui: &mut Ui, note: &ProjectNote) {
    if note.discipline.is_none() && note.severity.is_none() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        if let Some(severity) = note.severity {
            chat_cards::chip(ui, severity.display_label(), severity_chip_tone(severity));
        }
        if let Some(discipline) = note.discipline {
            chat_cards::chip(ui, discipline.display_label(), ChipTone::Accent);
        }
    });
}

/// Format byte sizes cleanly for CAS attachment rows.
pub fn format_asset_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Render the formal discipline sign-off strip for a synced revision.
///
/// Silent when `state.is_offline()`.
pub fn sign_off_strip_ui(ui: &mut Ui, state: &mut ReviewWorkspaceState) -> Vec<ReviewAction> {
    let mut actions = Vec::new();
    if state.is_offline() {
        return actions;
    }
    let role = state.role();
    kit::section(
        ui,
        "hub-review-signoffs",
        "Formal Discipline Sign-Offs",
        true,
        Some(state.reviews.len()),
        |ui| {
            ui.horizontal_wrapped(|ui| {
                ui_kit::section_heading(
                    ui,
                    &format!(
                        "{} approved · {} changes requested",
                        state.approved_count, state.changes_requested_count
                    ),
                );
                for discipline in ReviewDiscipline::ALL {
                    let latest = state
                        .reviews
                        .iter()
                        .rev()
                        .find(|r| r.discipline == discipline);
                    let badge = match latest.map(|r| r.decision) {
                        Some(ReviewDecision::Approved) => {
                            format!("{}: Approved", discipline.display_label())
                        }
                        Some(ReviewDecision::ChangesRequested) => {
                            format!("{}: Changes", discipline.display_label())
                        }
                        Some(ReviewDecision::Commented) => {
                            format!("{}: Note", discipline.display_label())
                        }
                        None => format!("{}: —", discipline.display_label()),
                    };
                    let fill = match latest.map(|r| r.decision) {
                        Some(ReviewDecision::Approved) => Color32::from_rgb(22, 101, 52),
                        Some(ReviewDecision::ChangesRequested) => Color32::from_rgb(153, 27, 27),
                        Some(ReviewDecision::Commented) => Color32::from_rgb(30, 64, 175),
                        None => Tokens::get().panel_header,
                    };
                    let text_color = if latest.is_some() {
                        Color32::WHITE
                    } else {
                        Tokens::get().text_dim
                    };
                    let galley =
                        ui.painter()
                            .layout_no_wrap(badge, FontId::proportional(11.0), text_color);
                    let (rect, _) =
                        ui.allocate_exact_size(galley.size() + vec2(12.0, 6.0), Sense::hover());
                    ui.painter().rect(
                        rect,
                        CornerRadius::same(4),
                        fill,
                        Stroke::new(1.0, Tokens::get().border),
                        StrokeKind::Inside,
                    );
                    ui.painter()
                        .galley(rect.min + vec2(6.0, 3.0), galley, text_color);
                }
            });

            if !state.reviews.is_empty() {
                ui.add_space(4.0);
                for review in &state.reviews {
                    ui.small(format!(
                        "[{}] {} — {} ({})",
                        review.discipline.display_label(),
                        review.decision.display_label(),
                        review.summary,
                        review.reviewer_email
                    ));
                }
            }

            if role.can_review() {
                ui.add_space(6.0);
                let discipline_opts: Vec<(ReviewDiscipline, String)> = ReviewDiscipline::ALL
                    .into_iter()
                    .map(|d| (d, d.display_label().to_owned()))
                    .collect();
                kit::choice_row(
                    ui,
                    "Discipline",
                    &mut state.signoff_discipline,
                    &discipline_opts,
                );
                let decision_opts = [
                    (ReviewDecision::Approved, "Approved".to_owned()),
                    (
                        ReviewDecision::ChangesRequested,
                        "Changes requested".to_owned(),
                    ),
                    (ReviewDecision::Commented, "Commented".to_owned()),
                ];
                kit::choice_row(ui, "Decision", &mut state.signoff_decision, &decision_opts);
                ui.add(
                    egui::TextEdit::singleline(&mut state.signoff_summary)
                        .hint_text("Sign-off summary (e.g. Power tree and USB pair verified)"),
                );
                kit::actions(ui, |ui| {
                    let can_submit = !state.busy && !state.signoff_summary.trim().is_empty();
                    if ui_kit::button(ui, "Record sign-off", Button::Enabled(can_submit)).clicked()
                    {
                        actions.push(ReviewAction::SubmitSignOff {
                            discipline: state.signoff_discipline,
                            decision: state.signoff_decision,
                            summary: state.signoff_summary.trim().to_owned(),
                        });
                        state.signoff_summary.clear();
                    }
                });
            }
        },
    );
    actions
}

/// Render the collapsible Markdown Research Docs & CAS attachment drawer.
///
/// Silent when `state.is_offline()`.
pub fn research_docs_drawer_ui(ui: &mut Ui, state: &mut ReviewWorkspaceState) -> Vec<ReviewAction> {
    let mut actions = Vec::new();
    if state.is_offline() {
        return actions;
    }
    let role = state.role();
    kit::section(
        ui,
        "hub-review-docs-drawer",
        "Research Docs & Attachments",
        state.docs_drawer_open,
        Some(state.docs.len()),
        |ui| {
            state.docs_drawer_open = true;
            if state.docs.is_empty() {
                kit::note(ui, "No research documents yet.");
            } else {
                for doc in &state.docs {
                    let summary = format!(
                        "{} (/{}) · {} attachment{}",
                        doc.title,
                        doc.slug,
                        doc.asset_count,
                        if doc.asset_count == 1 { "" } else { "s" }
                    );
                    ui.push_id(&doc.slug, |ui| {
                        if kit::summary_row(ui, &summary, (!state.busy).then_some("Open")) {
                            actions.push(ReviewAction::OpenDoc {
                                slug: doc.slug.clone(),
                            });
                        }
                    });
                }
            }

            if let Some(active) = state.active_doc.clone() {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui_kit::section_heading(ui, &active.title);
                    kit::note(ui, &format!("/{} · {}", active.slug, active.author_email));
                });

                if state.editing_doc && role.can_edit() {
                    if let Some(conflict) = state.doc_conflict.as_mut() {
                        kit::refusal_wrapped(ui, &conflict.message);
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut conflict.copy_slug)
                                    .hint_text("New slug for copy (e.g. power-tree-copy)")
                                    .desired_width(180.0),
                            );
                            let copy_slug = conflict.copy_slug.trim().to_owned();
                            let can_copy = !state.busy
                                && !copy_slug.is_empty()
                                && !state.doc_title_draft.trim().is_empty();
                            if ui_kit::button(ui, "Save as copy", Button::Enabled(can_copy))
                                .clicked()
                            {
                                actions.push(ReviewAction::SaveDoc {
                                    slug: copy_slug,
                                    title: state.doc_title_draft.trim().to_owned(),
                                    body_md: state.doc_body_draft.clone(),
                                    condition: DocWriteCondition::CreateOnly,
                                });
                            }
                            if ui_kit::button(ui, "Reload latest", Button::Enabled(!state.busy))
                                .clicked()
                            {
                                actions.push(ReviewAction::OpenDoc {
                                    slug: active.slug.clone(),
                                });
                            }
                        });
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut state.doc_title_draft)
                            .hint_text("Document title"),
                    );
                    ui.add(
                        egui::TextEdit::multiline(&mut state.doc_body_draft)
                            .desired_rows(6)
                            .hint_text("# Markdown research notes…"),
                    );
                    kit::actions(ui, |ui| {
                        let can_save = !state.busy && !state.doc_title_draft.trim().is_empty();
                        if ui_kit::button(ui, "Save doc", Button::Enabled(can_save)).clicked() {
                            // Keep the edit form open until Hub confirms the version-guarded
                            // write; on 409 conflict the user's draft remains intact (F1).
                            actions.push(ReviewAction::SaveDoc {
                                slug: active.slug.clone(),
                                title: state.doc_title_draft.trim().to_owned(),
                                body_md: state.doc_body_draft.clone(),
                                condition: DocWriteCondition::ExpectedDoc {
                                    id: active.id,
                                    version: active.version.max(1),
                                    updated_at: Some(active.updated_at),
                                },
                            });
                        }
                        if ui_kit::button(ui, "Cancel", Button::Enabled(!state.busy)).clicked() {
                            state.editing_doc = false;
                            state.doc_conflict = None;
                        }
                    });
                } else {
                    if let Some(conflict) = state.doc_conflict.as_ref()
                        && conflict.slug == active.slug
                    {
                        kit::refusal_wrapped(ui, &conflict.message);
                        kit::actions(ui, |ui| {
                            if ui_kit::button(ui, "Reload latest", Button::Enabled(!state.busy))
                                .clicked()
                            {
                                actions.push(ReviewAction::OpenDoc {
                                    slug: active.slug.clone(),
                                });
                            }
                        });
                    }
                    render_markdown_preview(ui, &active.body_md);
                    if role.can_edit() {
                        kit::actions(ui, |ui| {
                            if ui_kit::button(ui, "Edit doc", Button::Normal).clicked() {
                                state.doc_title_draft = active.title.clone();
                                state.doc_body_draft = active.body_md.clone();
                                state.doc_conflict = None;
                                state.editing_doc = true;
                            }
                            if ui_kit::button(ui, "Attach file…", Button::Enabled(!state.busy))
                                .clicked()
                            {
                                actions.push(ReviewAction::UploadDocAsset {
                                    slug: active.slug.clone(),
                                });
                            }
                            if ui_kit::button(ui, "Delete doc", Button::Enabled(!state.busy))
                                .clicked()
                            {
                                actions.push(ReviewAction::DeleteDoc {
                                    slug: active.slug.clone(),
                                    expected_id: active.id,
                                    expected_version: active.version.max(1),
                                    expected_updated_at: active.updated_at,
                                });
                            }
                        });
                    } else {
                        kit::note(ui, "Read-only access (Editor role required to edit docs).");
                    }
                }

                if !active.assets.is_empty() {
                    ui.add_space(4.0);
                    ui_kit::section_heading(ui, "CAS Attachments");
                    for asset in &active.assets {
                        render_asset_row(ui, &active.slug, asset, state.busy, &mut actions);
                    }
                }
            } else if role.can_edit() {
                ui.add_space(6.0);
                if let Some(conflict) = state.doc_conflict.as_mut() {
                    kit::refusal_wrapped(ui, &conflict.message);
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut conflict.copy_slug)
                                .hint_text("New slug (e.g. power-tree-copy)")
                                .desired_width(180.0),
                        );
                        let copy_slug = conflict.copy_slug.trim().to_owned();
                        let can_copy = !state.busy
                            && !copy_slug.is_empty()
                            && !state.doc_title_draft.trim().is_empty();
                        if ui_kit::button(ui, "Save under new slug", Button::Enabled(can_copy))
                            .clicked()
                        {
                            state.doc_slug_draft = copy_slug.clone();
                            actions.push(ReviewAction::SaveDoc {
                                slug: copy_slug,
                                title: state.doc_title_draft.trim().to_owned(),
                                body_md: state.doc_body_draft.clone(),
                                condition: DocWriteCondition::CreateOnly,
                            });
                        }
                        if conflict.kind == DocConflictKind::SlugExists
                            && ui_kit::button(ui, "Open existing", Button::Enabled(!state.busy))
                                .clicked()
                        {
                            actions.push(ReviewAction::OpenDoc {
                                slug: conflict.slug.clone(),
                            });
                        }
                    });
                }
                ui.add(
                    egui::TextEdit::singleline(&mut state.doc_slug_draft)
                        .hint_text("New doc slug (e.g. power-tree)"),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut state.doc_title_draft)
                        .hint_text("Document title"),
                );
                ui.add(
                    egui::TextEdit::multiline(&mut state.doc_body_draft)
                        .desired_rows(3)
                        .hint_text("Markdown body…"),
                );
                kit::actions(ui, |ui| {
                    let can_create = !state.busy
                        && !state.doc_slug_draft.trim().is_empty()
                        && !state.doc_title_draft.trim().is_empty();
                    if ui_kit::button(ui, "Create doc", Button::Enabled(can_create)).clicked() {
                        actions.push(ReviewAction::SaveDoc {
                            slug: state.doc_slug_draft.trim().to_owned(),
                            title: state.doc_title_draft.trim().to_owned(),
                            body_md: state.doc_body_draft.clone(),
                            condition: DocWriteCondition::CreateOnly,
                        });
                    }
                });
            }
        },
    );
    actions
}

fn render_asset_row(
    ui: &mut Ui,
    slug: &str,
    asset: &DocAsset,
    busy: bool,
    actions: &mut Vec<ReviewAction>,
) {
    let summary = format!(
        "{} · {} · {}",
        asset.filename,
        format_asset_bytes(asset.bytes),
        asset.content_type
    );
    ui.push_id(asset.id, |ui| {
        if kit::summary_row(ui, &summary, (!busy).then_some("Download")) {
            actions.push(ReviewAction::DownloadDocAsset {
                slug: slug.to_owned(),
                asset_id: asset.id,
                filename: asset.filename.clone(),
            });
        }
    });
}

fn render_markdown_preview(ui: &mut Ui, markdown: &str) {
    for raw_line in markdown.lines() {
        let line = raw_line.trim_end();
        if let Some(heading) = line.strip_prefix("# ") {
            ui_kit::section_heading(ui, heading.trim());
        } else if let Some(subheading) = line.strip_prefix("## ") {
            ui_kit::section_heading(ui, subheading.trim());
        } else if let Some(bullet) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            ui.label(format!("• {}", bullet.trim()));
        } else if !line.trim().is_empty() {
            ui.label(line);
        }
    }
}

/// Full Phase B Board Review panel combining workspace status, spatial notes
/// list & thread actions, formal discipline sign-off strip, and collapsible
/// Research Docs drawer.
///
/// Completely silent when `state.is_offline()`.
pub fn review_workspace_panel_ui(
    ui: &mut Ui,
    state: &mut ReviewWorkspaceState,
) -> Vec<ReviewAction> {
    let mut actions = drain_canvas_actions();
    if state.is_offline() {
        return actions;
    }

    if let Some(err) = &state.error_message {
        kit::refusal_wrapped(ui, err);
    }
    if let Some(msg) = &state.status_message {
        kit::note(ui, msg);
    }

    if let Some(ws) = &state.summary {
        let summary_line = format!(
            "{}/{} · Role: {} · {} open / {} notes · {} docs",
            ws.project.publisher.as_str(),
            ws.project.project.as_str(),
            ws.role.as_str(),
            ws.open_notes,
            ws.total_notes,
            ws.docs
        );
        kit::note(ui, &summary_line);
    }

    kit::actions(ui, |ui| {
        if ui_kit::button(ui, "Refresh review", Button::Enabled(!state.busy)).clicked() {
            actions.push(ReviewAction::RefreshWorkspace);
        }
        kit::check(ui, "Show resolved", &mut state.show_resolved);
    });

    let role = state.role();
    let visible_notes: Vec<ProjectNote> = state
        .notes
        .iter()
        .filter(|n| state.show_resolved || n.status == NoteStatus::Open)
        .cloned()
        .collect();

    kit::section(
        ui,
        "hub-review-notes",
        "Spatial & Board Review Notes",
        true,
        Some(visible_notes.len()),
        |ui| {
            if visible_notes.is_empty() {
                kit::note(ui, "No review notes match the current filter.");
            } else {
                for note in &visible_notes {
                    let selected = state.selected_note_id == Some(note.id);
                    let loc = format_note_location(note).unwrap_or_else(|| "General".into());
                    let header = format!(
                        "#{} [{}] {} — {}",
                        note.id,
                        note.status.as_str(),
                        loc,
                        note.author_email
                    );
                    ui.push_id(note.id, |ui| {
                        let action_label = if selected { "Selected" } else { "Focus" };
                        if kit::summary_row(ui, &header, Some(action_label)) {
                            let next = if selected { None } else { Some(note.id) };
                            state.selected_note_id = next;
                            actions.push(ReviewAction::SelectNote(next));
                        }
                        render_note_metadata_chips(ui, note);
                        let current_head = state
                            .summary
                            .as_ref()
                            .and_then(|s| s.latest.as_ref().map(|r| r.revision.sha256));
                        if let Some(outdated) = note_outdated_label(note, current_head.as_ref()) {
                            chat_cards::chip(ui, &outdated, ChipTone::Warning);
                        }
                        ui.label(&note.body);
                        for reply in &note.replies {
                            ui.small(format!("↳ {}: {}", reply.author_email, reply.body));
                        }
                        if selected && role.can_review() {
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut state.reply_draft)
                                        .hint_text("Reply to thread…"),
                                );
                                let can_reply = !state.busy && !state.reply_draft.trim().is_empty();
                                if ui_kit::button(ui, "Reply", Button::Enabled(can_reply)).clicked()
                                {
                                    actions.push(ReviewAction::ReplyNote {
                                        note_id: note.id,
                                        body: state.reply_draft.trim().to_owned(),
                                    });
                                    state.reply_draft.clear();
                                }
                                let (toggle_label, next_status) = match note.status {
                                    NoteStatus::Open => ("Resolve", NoteStatus::Resolved),
                                    NoteStatus::Resolved => ("Reopen", NoteStatus::Open),
                                };
                                if ui_kit::button(ui, toggle_label, Button::Enabled(!state.busy))
                                    .clicked()
                                {
                                    actions.push(ReviewAction::SetNoteStatus {
                                        note_id: note.id,
                                        status: next_status,
                                    });
                                }
                                if role.can_admin()
                                    && ui_kit::button(ui, "Delete", Button::Enabled(!state.busy))
                                        .clicked()
                                {
                                    actions.push(ReviewAction::DeleteNote { note_id: note.id });
                                }
                            });
                        }
                    });
                }
            }

            if role.can_review() {
                ui.add_space(6.0);
                let view_opts = [
                    (NoteView::Layout, "PCB Layout".to_owned()),
                    (NoteView::Schematic, "Schematic".to_owned()),
                    (NoteView::ThreeD, "3D".to_owned()),
                    (NoteView::Bom, "BOM".to_owned()),
                    (NoteView::General, "General".to_owned()),
                ];
                kit::choice_row(ui, "View", &mut state.new_note_view, &view_opts);
                let note_discipline_opts: Vec<(ReviewDiscipline, String)> = ReviewDiscipline::ALL
                    .into_iter()
                    .map(|d| (d, d.display_label().to_owned()))
                    .collect();
                kit::choice_row(
                    ui,
                    "Discipline",
                    &mut state.new_note_discipline,
                    &note_discipline_opts,
                );
                let note_severity_opts: Vec<(NoteSeverity, String)> = NoteSeverity::ALL
                    .into_iter()
                    .map(|s| (s, s.display_label().to_owned()))
                    .collect();
                kit::choice_row(
                    ui,
                    "Severity",
                    &mut state.new_note_severity,
                    &note_severity_opts,
                );
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut state.new_note_refdes)
                            .hint_text("Refdes (e.g. U1)")
                            .desired_width(110.0),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut state.new_note_layer)
                            .hint_text("Layer (e.g. F.Cu)")
                            .desired_width(110.0),
                    );
                });
                ui.add(
                    egui::TextEdit::singleline(&mut state.new_note_body)
                        .hint_text("Add a spatial or general board review note…"),
                );
                kit::actions(ui, |ui| {
                    let can_add = !state.busy && !state.new_note_body.trim().is_empty();
                    if ui_kit::button(ui, "Add review note", Button::Enabled(can_add)).clicked() {
                        let req = CreateNoteRequest {
                            board: state.active_board.clone(),
                            revision_sha: state.active_revision_sha,
                            assembly_rev: None,
                            view: state.new_note_view,
                            x_nm: None,
                            y_nm: None,
                            layer: (!state.new_note_layer.trim().is_empty())
                                .then(|| state.new_note_layer.trim().to_owned()),
                            refdes: (!state.new_note_refdes.trim().is_empty())
                                .then(|| state.new_note_refdes.trim().to_owned()),
                            node_key: None,
                            local_pos_mm: None,
                            normal_dir: None,
                            discipline: Some(state.new_note_discipline),
                            severity: Some(state.new_note_severity),
                            body: state.new_note_body.trim().to_owned(),
                        };
                        actions.push(ReviewAction::CreateNote {
                            submission_id: 0,
                            project: state.active_project.clone(),
                            request: Box::new(req),
                        });
                    }
                });
            }
        },
    );

    actions.extend(sign_off_strip_ui(ui, state));
    actions.extend(research_docs_drawer_ui(ui, state));
    state.publish_to_canvas();
    actions
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_assist::hub_review::{NoteReply, WorkspaceReviewCounts};
    use sparksmith_assist::project_sync::{
        SyncEntryName, SyncHash, SyncProjectRef, SyncPublisherSlug, SyncVisibility,
    };

    const SAMPLE_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn sample_note(id: u64, view: NoteView, status: NoteStatus) -> ProjectNote {
        ProjectNote {
            id,
            board: None,
            revision_sha: SyncHash::parse(SAMPLE_SHA),
            assembly_rev: None,
            view,
            x_nm: Some(12_500_000),
            y_nm: Some(-4_200_000),
            layer: Some("F.Cu".into()),
            refdes: Some("U1".into()),
            node_key: None,
            local_pos_mm: None,
            normal_dir: None,
            discipline: Some(ReviewDiscipline::Ee),
            severity: Some(NoteSeverity::Blocking),
            status,
            author_email: "alice@company-b.com".into(),
            body: "Move U1 decoupling cap C4 closer to pin 3.".into(),
            created_at: 1_765_200_100,
            updated_at: 1_765_200_100,
            resolved_at: None,
            replies: vec![NoteReply {
                id: 1,
                author_email: "bob@acme.com".into(),
                body: "Will update in next spin.".into(),
                created_at: 1_765_200_200,
            }],
        }
    }

    #[test]
    fn project_3d_to_screen_handles_identity_and_clips_behind_camera() {
        let identity = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let rect = Rect::from_min_size(pos2(100.0, 50.0), vec2(400.0, 200.0));
        let center = project_3d_to_screen([0.0, 0.0, 0.0], &identity, rect);
        assert_eq!(center, Some(pos2(300.0, 150.0)));

        let top_right = project_3d_to_screen([1.0, 1.0, 0.0], &identity, rect);
        assert_eq!(top_right, Some(pos2(500.0, 50.0)));

        // Behind camera (clip_w <= 0) must return None.
        let behind_mat = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, -1.0],
            [0.0, 0.0, 0.0, 0.0],
        ];
        assert_eq!(
            project_3d_to_screen([0.0, 0.0, 5.0], &behind_mat, rect),
            None
        );
    }

    #[test]
    fn review_pins_are_completely_silent_when_offline() {
        clear_canvas_pins();
        let ctx = egui::Context::default();
        let mut state = ReviewWorkspaceState::default();
        assert!(state.is_offline());
        let mut actions = Vec::new();
        let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            actions = review_workspace_panel_ui(ui, &mut state);
            let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 300.0));
            let painter = ui.painter().clone();
            paint_layout_review_pins(ui, &painter, rect, |x, y| pos2(x as f32, y as f32));
        });
        assert!(actions.is_empty());
    }

    #[test]
    fn review_pins_panel_and_overlays_render_for_reviewer_and_editor()
    -> Result<(), Box<dyn std::error::Error>> {
        let project = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("acme").ok_or("pub")?,
            project: SyncEntryName::parse("flight-ctrl").ok_or("proj")?,
        };
        let note = sample_note(1, NoteView::Layout, NoteStatus::Open);
        assert_eq!(
            format_note_location(&note).as_deref(),
            Some("PCB Layout · U1 · F.Cu · (12.50, -4.20) mm")
        );
        assert_eq!(format_asset_bytes(512), "512 B");
        assert_eq!(format_asset_bytes(2048), "2.0 KiB");

        let mut state = ReviewWorkspaceState {
            signed_in: true,
            summary: Some(WorkspaceSummary {
                project,
                visibility: SyncVisibility::Private,
                licence: None,
                role: WorkspaceRole::Editor,
                board: None,
                latest: None,
                revisions: 3,
                open_notes: 1,
                total_notes: 1,
                docs: 1,
                latest_reviews: WorkspaceReviewCounts {
                    approved: 1,
                    changes_requested: 0,
                },
                project_reviews: None,
            }),
            notes: vec![note],
            selected_note_id: Some(1),
            approved_count: 1,
            docs_drawer_open: true,
            docs: vec![ResearchDocSummary {
                id: 1,
                slug: "power-tree".into(),
                title: "Power Tree".into(),
                author_email: "bob@acme.com".into(),
                created_at: 1_765_200_100,
                updated_at: 1_765_200_200,
                asset_count: 1,
            }],
            active_doc: Some(ResearchDoc {
                id: 1,
                slug: "power-tree".into(),
                title: "Power Tree".into(),
                body_md: "# Rails\n- 3V3 nominal\n".into(),
                author_email: "bob@acme.com".into(),
                version: 1,
                created_at: 1_765_200_100,
                updated_at: 1_765_200_200,
                assets: vec![DocAsset {
                    id: 7,
                    hash: SyncHash::parse(SAMPLE_SHA).ok_or("sha")?,
                    filename: "report.pdf".into(),
                    content_type: "application/pdf".into(),
                    bytes: 4096,
                    created_at: 1_765_200_200,
                }],
            }),
            ..Default::default()
        };

        let ctx = egui::Context::default();
        let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            let _ = review_workspace_panel_ui(ui, &mut state);
            let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 300.0));
            let painter = ui.painter().clone();
            paint_layout_review_pins(ui, &painter, rect, |x, y| {
                pos2(
                    100.0 + (x as f32 / 1_000_000.0),
                    100.0 + (y as f32 / 1_000_000.0),
                )
            });
        });
        clear_canvas_pins();
        Ok(())
    }

    #[test]
    fn review_pins_outdated_badge_and_team_note_enqueue() -> Result<(), Box<dyn std::error::Error>>
    {
        let rev_old = ContentHash::parse(SAMPLE_SHA).ok_or("old sha")?;
        let rev_new =
            ContentHash::parse("ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff")
                .ok_or("new sha")?;
        let mut note = sample_note(9, NoteView::Layout, NoteStatus::Open);
        note.revision_sha = Some(rev_old);

        assert!(!is_note_outdated(&note, Some(&rev_old)));
        assert!(is_note_outdated(&note, Some(&rev_new)));
        assert_eq!(
            note_outdated_label(&note, Some(&rev_new)).as_deref(),
            Some("Outdated · rev 0123456")
        );

        let sensor_slug = BoardSlug::parse("sensor").ok_or("sensor slug")?;
        let project_ref = ProjectRef {
            publisher: SyncPublisherSlug::parse("acme").ok_or("pub")?,
            project: SyncEntryName::parse("drone").ok_or("proj")?,
        };
        let req = build_team_note_request(
            Some(sensor_slug.clone()),
            Some(rev_new),
            NoteView::ThreeD,
            None,
            None,
            None,
            Some("J1".into()),
            Some("ic__J1".into()),
            Some([14.2, 5.5, 1.6]),
            Some([0.0, 0.0, 1.0]),
            "Check connector clearance".into(),
        )?;
        sync_canvas_pins(
            true,
            WorkspaceRole::Reviewer,
            std::slice::from_ref(&note),
            Some(9),
        );
        set_active_review_target(
            Some(project_ref.clone()),
            Some(sensor_slug.clone()),
            Some(rev_new),
        );
        let sub_id = enqueue_team_note(Some(project_ref.clone()), &req)?;
        assert!(sub_id > 0);
        let drained = drain_canvas_actions();
        assert_eq!(drained.len(), 1);
        match &drained[0] {
            ReviewAction::CreateNote {
                submission_id,
                project,
                request,
            } => {
                assert_eq!(*submission_id, sub_id);
                assert_eq!(project.as_ref(), Some(&project_ref));
                assert_eq!(request.board.as_ref(), Some(&sensor_slug));
                assert_eq!(request.revision_sha, Some(rev_new));
                assert_eq!(request.view, NoteView::ThreeD);
                assert_eq!(request.node_key.as_deref(), Some("ic__J1"));
                assert_eq!(request.local_pos_mm, Some([14.2, 5.5, 1.6]));
                assert_eq!(request.normal_dir, Some([0.0, 0.0, 1.0]));
                assert_eq!(
                    request.body, "Check connector clearance",
                    "3D anchor must NEVER be flattened into note body text"
                );
            }
            other => return Err(format!("expected CreateNote, got {other:?}").into()),
        }

        for dark in [false, true] {
            theme::set_dark(dark);
            let ctx = egui::Context::default();
            let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
                let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 300.0));
                let painter = ui.painter().clone();
                paint_layout_review_pins(ui, &painter, rect, |x, y| {
                    pos2(
                        100.0 + (x as f32 / 1_000_000.0),
                        100.0 + (y as f32 / 1_000_000.0),
                    )
                });
            });
        }
        theme::set_dark(false);
        clear_canvas_pins();
        Ok(())
    }

    #[test]
    fn f1_doc_save_create_delete_emit_guarded_conditions_and_preserve_draft_on_conflict()
    -> Result<(), Box<dyn std::error::Error>> {
        let project = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("acme").ok_or("pub")?,
            project: SyncEntryName::parse("flight-ctrl").ok_or("proj")?,
        };
        let editor_summary = WorkspaceSummary {
            project,
            visibility: SyncVisibility::Private,
            licence: None,
            role: WorkspaceRole::Editor,
            board: None,
            latest: None,
            revisions: 1,
            open_notes: 0,
            total_notes: 0,
            docs: 1,
            latest_reviews: WorkspaceReviewCounts::default(),
            project_reviews: None,
        };
        let doc = ResearchDoc {
            id: 42,
            slug: "power-tree".into(),
            title: "Power Tree".into(),
            body_md: "# Original\n".into(),
            author_email: "ada@acme.example".into(),
            version: 3,
            created_at: 100,
            updated_at: 1_765_200_500,
            assets: Vec::new(),
        };

        // Helper to click a named button inside `research_docs_drawer_ui`.
        let click_button = |state: &mut ReviewWorkspaceState, label: &str| -> Vec<ReviewAction> {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut rect_found = None;
            let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
                let _ = research_docs_drawer_ui(ui, state);
            });
            // Locate button rect by inspecting rendered accesskit output.
            let out = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
                let _ = research_docs_drawer_ui(ui, state);
            });
            if let Some(update) = out.platform_output.accesskit_update {
                for (_, node) in update.nodes {
                    if node.role() == egui::Role::Button
                        && node.label() == Some(label)
                        && let Some(bounds) = node.bounds()
                    {
                        rect_found = Some(pos2(
                            ((bounds.x0 + bounds.x1) * 0.5) as f32,
                            ((bounds.y0 + bounds.y1) * 0.5) as f32,
                        ));
                    }
                }
            }
            let Some(pt) = rect_found else {
                return Vec::new();
            };
            let mut actions = Vec::new();
            let down = egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(pt),
                    egui::Event::PointerButton {
                        pos: pt,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            };
            let _ = crate::test_frame::run(&ctx, down, |ui| {
                actions.extend(research_docs_drawer_ui(ui, state));
            });
            let up = egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(pt),
                    egui::Event::PointerButton {
                        pos: pt,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            };
            let _ = crate::test_frame::run(&ctx, up, |ui| {
                actions.extend(research_docs_drawer_ui(ui, state));
            });
            actions
        };

        // 1. Create doc emits DocWriteCondition::CreateOnly and keeps draft intact.
        let mut create_state = ReviewWorkspaceState {
            signed_in: true,
            summary: Some(editor_summary.clone()),
            docs_drawer_open: true,
            doc_slug_draft: "thermal-notes".into(),
            doc_title_draft: "Thermal Budget".into(),
            doc_body_draft: "Max 85C".into(),
            ..Default::default()
        };
        let create_actions = click_button(&mut create_state, "Create doc");
        assert_eq!(
            create_actions,
            vec![ReviewAction::SaveDoc {
                slug: "thermal-notes".into(),
                title: "Thermal Budget".into(),
                body_md: "Max 85C".into(),
                condition: DocWriteCondition::CreateOnly,
            }]
        );
        assert_eq!(create_state.doc_slug_draft, "thermal-notes");
        assert_eq!(create_state.doc_body_draft, "Max 85C");

        // 2. Edit + Save doc emits ExpectedDoc(id, version, updated_at) and KEEPS editing_doc OPEN until server replies!
        let mut edit_state = ReviewWorkspaceState {
            signed_in: true,
            summary: Some(editor_summary.clone()),
            docs_drawer_open: true,
            active_doc: Some(doc.clone()),
            editing_doc: true,
            doc_title_draft: "Power Tree Rev 2".into(),
            doc_body_draft: "My unsaved draft edit".into(),
            ..Default::default()
        };
        let save_actions = click_button(&mut edit_state, "Save doc");
        assert_eq!(
            save_actions,
            vec![ReviewAction::SaveDoc {
                slug: "power-tree".into(),
                title: "Power Tree Rev 2".into(),
                body_md: "My unsaved draft edit".into(),
                condition: DocWriteCondition::ExpectedDoc {
                    id: 42,
                    version: 3,
                    updated_at: Some(1_765_200_500),
                },
            }]
        );
        assert!(
            edit_state.editing_doc,
            "Save doc must NOT close edit form before Hub confirms the write"
        );

        // 3. Conflict keeps edit form & draft open and offers Save as copy + Reload latest.
        edit_state.set_doc_conflict(
            DocConflictKind::StaleVersion,
            "power-tree".into(),
            "Document changed concurrently.".into(),
        );
        assert!(edit_state.editing_doc);
        assert_eq!(edit_state.doc_body_draft, "My unsaved draft edit");
        assert_eq!(
            edit_state
                .doc_conflict
                .as_ref()
                .map(|c| c.copy_slug.as_str()),
            Some("power-tree-copy")
        );
        let copy_actions = click_button(&mut edit_state, "Save as copy");
        assert_eq!(
            copy_actions,
            vec![ReviewAction::SaveDoc {
                slug: "power-tree-copy".into(),
                title: "Power Tree Rev 2".into(),
                body_md: "My unsaved draft edit".into(),
                condition: DocWriteCondition::CreateOnly,
            }]
        );

        // 4. Delete doc emits expected_id, expected_version, and expected_updated_at.
        let mut del_state = ReviewWorkspaceState {
            signed_in: true,
            summary: Some(editor_summary),
            docs_drawer_open: true,
            active_doc: Some(doc),
            editing_doc: false,
            ..Default::default()
        };
        let del_actions = click_button(&mut del_state, "Delete doc");
        assert_eq!(
            del_actions,
            vec![ReviewAction::DeleteDoc {
                slug: "power-tree".into(),
                expected_id: 42,
                expected_version: 3,
                expected_updated_at: 1_765_200_500,
            }]
        );
        Ok(())
    }
}
