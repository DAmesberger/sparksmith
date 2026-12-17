//! Unified Spatial Spot Tool (`Shift+C`): single-click point or click-drag
//! rectangle across Schematic, PCB 2D, and 3D views.
//!
//! Opens a compact inline [`ui_kit::Window`] popover with a two-way segmented
//! toggle:
//! - **`AI Chat` (default — strictly non-persistent):** Captures an ephemeral
//!   [`ChatSnapshotAttachment`] into the Assistant composer (`Add to chat` or
//!   `Send`) and automatically clears the temporary canvas overlay on send —
//!   zero lingering canvas pins and zero `.sparksmith` mutation.
//! - **`Team Note` (persistent — Hub review layer):** Uses the exact same
//!   spatial pick & resolver to draft and queue a Hub `ProjectNote` through
//!   [`crate::review_pins_ui`].

use crate::kit;
use crate::review_pins_ui;
use egui::{
    Align2, CornerRadius, FontId, Id, Painter, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, pos2,
    vec2,
};
use sparksmith_assist::chat_snapshot::{
    ChatSnapshotAttachment, NearbyFootprint, SnapshotTarget, ThreeDSpatialPick,
};
use sparksmith_assist::hub_review::NoteView;
use sparksmith_core::ids::SheetId;
use sparksmith_core::model::Project;
use sparksmith_core::spatial::{
    SpatialHits, SpatialQuery, SpatialView, query_pcb, query_schematic,
};
use sparksmith_core::units::PointNm;
use sparksmith_core::{ContentHash, CopperLayer};
use sparksmith_hub_contract::ids::BoardSlug;
use sparksmith_hub_contract::project::ProjectRef;
use sparksmith_ui::chat_cards::{self, ChipTone};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button};
use std::cell::RefCell;

/// Minimum pointer drag distance in screen points to classify a gesture as a
/// selection rectangle instead of a point click.
const RECT_DRAG_THRESHOLD_PT: f32 = 6.0;

/// Two-way lifecycle mode in the unified Spot Tool popover.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SpotMode {
    /// Ephemeral, session-only snapshot queued into the AI Assistant composer.
    #[default]
    AiChat,
    /// Persistent revision-pinned Hub Team Review Note.
    TeamNote,
}

/// Actions emitted by the Spot Tool popover for the desktop host to execute.
#[derive(Clone, Debug, PartialEq)]
pub enum SpotAction {
    /// Queue an ephemeral snapshot in the Assistant composer (optionally
    /// prefilling `prompt` and/or sending immediately).
    AttachToChat {
        snapshot: Box<ChatSnapshotAttachment>,
        prompt: String,
        send_now: bool,
    },
    /// Inform the user via toast / status feedback (e.g. saved Team Note or
    /// offline notice).
    Toast(String),
}

/// In-progress pointer drag on a canvas while the Spot Tool is armed.
#[derive(Clone, Debug)]
struct ActiveDrag {
    view: SpatialView,
    start_screen: Pos2,
    current_screen: Pos2,
    start_world_nm: PointNm,
    current_world_nm: PointNm,
}

/// Delivery lifecycle state of a captured Team Note inside the Spot Tool popover.
///
/// The draft and structured 2D/3D anchor MUST remain preserved across `Pending`
/// and `Failed` states until Hub explicitly acknowledges the exact `(board,
/// revision_sha)` target.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TeamNoteSubmissionState {
    #[default]
    Idle,
    Pending {
        submission_id: u64,
        target_board: Option<BoardSlug>,
        target_revision: Option<ContentHash>,
    },
    Failed {
        submission_id: u64,
        error: String,
    },
}

/// Captured spot currently displayed in the inline popover.
#[derive(Clone, Debug)]
struct CapturedSpot {
    view: SpatialView,
    screen_anchor: Pos2,
    screen_rect: Option<Rect>,
    hits: SpatialHits,
    three_d_pick: Option<ThreeDSpatialPick>,
    nearby_footprints: Vec<NearbyFootprint>,
    png_bytes: Option<Vec<u8>>,
    project: Option<ProjectRef>,
    board_slug: Option<BoardSlug>,
    revision_sha: Option<ContentHash>,
    /// Popover draft text for `AI Chat` mode.
    ai_prompt: String,
    /// Popover draft text for `Team Note` mode.
    team_note_body: String,
    /// Optional inline validation / refusal message.
    validation_error: Option<String>,
    /// Hub submission lifecycle state for Team Note mode.
    submission: TeamNoteSubmissionState,
}

/// Lightweight canvas marker for ephemeral snapshots queued in the Assistant
/// composer (cleared immediately when the turn is sent).
#[derive(Clone, Debug)]
struct QueuedMarker {
    id: u32,
    view: SpatialView,
    sheet_id: Option<SheetId>,
    query: SpatialQuery,
    three_d_pos_mm: Option<[f64; 3]>,
}

#[derive(Clone, Debug, Default)]
struct SpotToolState {
    armed: bool,
    mode: SpotMode,
    next_snapshot_id: u32,
    drag: Option<ActiveDrag>,
    captured: Option<CapturedSpot>,
    queued_markers: Vec<QueuedMarker>,
    pending_actions: Vec<SpotAction>,
}

thread_local! {
    static SPOT_STATE: RefCell<SpotToolState> = const { RefCell::new(SpotToolState {
        armed: false,
        mode: SpotMode::AiChat,
        next_snapshot_id: 1,
        drag: None,
        captured: None,
        queued_markers: Vec::new(),
        pending_actions: Vec::new(),
    }) };
}

fn with_state<R>(f: impl FnOnce(&SpotToolState) -> R) -> R {
    SPOT_STATE.with(|cell| f(&cell.borrow()))
}

fn with_state_mut<R>(f: impl FnOnce(&mut SpotToolState) -> R) -> R {
    SPOT_STATE.with(|cell| f(&mut cell.borrow_mut()))
}

/// Reset all thread-local Spot Tool state (for deterministic unit/UI tests).
#[cfg(test)]
pub fn reset_for_tests() {
    with_state_mut(|guard| {
        *guard = SpotToolState {
            armed: false,
            mode: SpotMode::AiChat,
            next_snapshot_id: 1,
            drag: None,
            captured: None,
            queued_markers: Vec::new(),
            pending_actions: Vec::new(),
        };
    });
}

/// Whether the unified Spot Tool (`Shift+C`) is currently armed for a canvas
/// point click or rectangle drag.
pub fn is_armed() -> bool {
    with_state(|g| g.armed)
}

/// Whether the Spot Tool popover is currently open over a captured spot.
#[cfg(test)]
pub fn has_popover() -> bool {
    with_state(|g| g.captured.is_some())
}

/// Current mode of the Spot Tool popover (`AI Chat` by default).
#[cfg(test)]
pub fn mode() -> SpotMode {
    with_state(|g| g.mode)
}

/// Toggle the unified Spot Tool armed state (`Shift+C` or toolbar button).
/// Always resets the popover mode back to `AI Chat` (the non-persistent default)
/// when arming.
pub fn toggle() -> bool {
    with_state_mut(|guard| {
        guard.armed = !guard.armed;
        if guard.armed {
            guard.mode = SpotMode::AiChat;
            guard.drag = None;
        } else {
            guard.drag = None;
            guard.captured = None;
        }
        guard.armed
    })
}

/// Clear all temporary canvas overlays, active drag state, popover, and queued
/// snapshot markers (called automatically when an AI chat turn is sent or a
/// document closes — guaranteeing zero lingering pins on canvas).
pub fn clear_overlay() {
    with_state_mut(|guard| {
        guard.armed = false;
        guard.drag = None;
        guard.captured = None;
        guard.queued_markers.clear();
    });
}

/// Close any unsubmitted Spot Tool popover and cancel any active drag when
/// switching boards or documents so a `Spot · 3D` / 2D card never floats over
/// a different board's workspace. Preserves in-flight (`Pending`) or retryable
/// (`Failed`) Team Note submissions so retries still target their original
/// `(project, board, revision_sha)`.
pub fn on_board_switch(active_board: Option<&BoardSlug>) {
    with_state_mut(|guard| {
        guard.drag = None;
        if let Some(cap) = &guard.captured
            && matches!(cap.submission, TeamNoteSubmissionState::Idle)
            && (cap.board_slug.as_ref() != active_board || active_board.is_none())
        {
            guard.captured = None;
        }
    });
}

/// Synchronize temporary canvas markers with the Assistant composer's current
/// ephemeral snapshot queue (so removing `#1` in the composer immediately clears
/// its temporary canvas highlight too).
pub fn sync_queued_markers(snapshots: &[ChatSnapshotAttachment]) {
    with_state_mut(|guard| {
        guard.queued_markers = snapshots
            .iter()
            .map(|s| QueuedMarker {
                id: s.id,
                view: s.view,
                sheet_id: s.hits.sheet_id,
                query: s.hits.query,
                three_d_pos_mm: match s.target {
                    SnapshotTarget::ThreeD { pos_mm, .. } => Some(pos_mm),
                    _ => None,
                },
            })
            .collect();
    });
}

/// Drain pending Spot Tool actions emitted by the popover.
pub fn drain_actions() -> Vec<SpotAction> {
    with_state_mut(|guard| std::mem::take(&mut guard.pending_actions))
}

/// Open the Spot Tool popover directly for a resolved 2D pick/rect, binding
/// the capture to the currently active Hub `(project, board, revision_sha)`.
pub fn open_with_2d_hits(
    hits: SpatialHits,
    screen_anchor: Pos2,
    screen_rect: Option<Rect>,
    png_bytes: Option<Vec<u8>>,
) {
    let (project, board_slug, revision_sha) = review_pins_ui::active_review_target();
    open_with_2d_hits_for_target(
        hits,
        screen_anchor,
        screen_rect,
        png_bytes,
        project,
        board_slug,
        revision_sha,
    );
}

/// Open the Spot Tool popover for a resolved 2D pick/rect with an explicit
/// `(project, board, revision_sha)` target.
pub fn open_with_2d_hits_for_target(
    hits: SpatialHits,
    screen_anchor: Pos2,
    screen_rect: Option<Rect>,
    png_bytes: Option<Vec<u8>>,
    project: Option<ProjectRef>,
    board_slug: Option<BoardSlug>,
    revision_sha: Option<ContentHash>,
) {
    with_state_mut(|guard| {
        guard.drag = None;
        guard.mode = SpotMode::AiChat;
        guard.captured = Some(CapturedSpot {
            view: hits.view,
            screen_anchor,
            screen_rect,
            hits,
            three_d_pick: None,
            nearby_footprints: Vec::new(),
            png_bytes,
            project,
            board_slug,
            revision_sha,
            ai_prompt: String::new(),
            team_note_body: String::new(),
            validation_error: None,
            submission: TeamNoteSubmissionState::Idle,
        });
    });
}

/// Open the Spot Tool popover directly for a 3D viewport raycast pick, binding
/// the capture to the currently active Hub `(project, board, revision_sha)`.
pub fn open_with_3d_pick(
    pick: ThreeDSpatialPick,
    hits: SpatialHits,
    screen_anchor: Pos2,
    screen_rect: Option<Rect>,
    png_bytes: Option<Vec<u8>>,
) {
    let (project, board_slug, revision_sha) = review_pins_ui::active_review_target();
    open_with_3d_pick_for_target(
        pick,
        hits,
        screen_anchor,
        screen_rect,
        png_bytes,
        project,
        board_slug,
        revision_sha,
    );
}

/// Open the Spot Tool popover for a 3D viewport raycast pick with an explicit
/// `(project, board, revision_sha)` target.
#[allow(clippy::too_many_arguments)]
pub fn open_with_3d_pick_for_target(
    pick: ThreeDSpatialPick,
    hits: SpatialHits,
    screen_anchor: Pos2,
    screen_rect: Option<Rect>,
    png_bytes: Option<Vec<u8>>,
    project: Option<ProjectRef>,
    board_slug: Option<BoardSlug>,
    revision_sha: Option<ContentHash>,
) {
    with_state_mut(|guard| {
        guard.drag = None;
        guard.mode = SpotMode::AiChat;
        guard.captured = Some(CapturedSpot {
            view: SpatialView::ThreeD,
            screen_anchor,
            screen_rect,
            hits,
            three_d_pick: Some(pick),
            nearby_footprints: Vec::new(),
            png_bytes,
            project,
            board_slug,
            revision_sha,
            ai_prompt: String::new(),
            team_note_body: String::new(),
            validation_error: None,
            submission: TeamNoteSubmissionState::Idle,
        });
    });
}

/// Acknowledge a Hub-confirmed Team Note submission.
///
/// Clears the captured popover and emits a "saved" toast ONLY when
/// `submission_id` and the confirmed `(board, revision_sha)` match the pending
/// capture — never prematurely on enqueue and never for a mismatched target.
pub fn acknowledge_team_note_submission(
    submission_id: u64,
    acked_board: Option<&BoardSlug>,
    acked_revision: Option<ContentHash>,
) -> bool {
    if submission_id == 0 {
        return false;
    }
    with_state_mut(|guard| {
        let matches_pending = guard.captured.as_ref().is_some_and(|cap| {
            matches!(
                &cap.submission,
                TeamNoteSubmissionState::Pending {
                    submission_id: id,
                    target_board,
                    target_revision,
                } if *id == submission_id
                    && target_board.as_ref() == acked_board
                    && *target_revision == acked_revision
            )
        });
        if matches_pending {
            guard.armed = false;
            guard.drag = None;
            guard.captured = None;
            guard.queued_markers.clear();
            guard.pending_actions.push(SpotAction::Toast(
                "Team note saved to Hub review layer.".to_owned(),
            ));
            true
        } else {
            false
        }
    })
}

/// Record a Hub submission failure (HTTP refusal, permission denial, or network
/// drop) for `submission_id`, transitioning the popover to `Failed` while
/// preserving the full draft text and structured 2D/3D anchor for Retry or Copy.
pub fn fail_team_note_submission(submission_id: u64, error: String) -> bool {
    if submission_id == 0 {
        return false;
    }
    with_state_mut(|guard| {
        if let Some(cap) = guard.captured.as_mut()
            && matches!(
                cap.submission,
                TeamNoteSubmissionState::Pending { submission_id: id, .. } if id == submission_id
            )
        {
            cap.submission = TeamNoteSubmissionState::Failed {
                submission_id,
                error,
            };
            true
        } else {
            false
        }
    })
}

/// Format the captured Team Note and its structured anchor as plain text for
/// one-click Copy (available in Idle, Pending, and Failed states).
fn format_copyable_team_note(cap: &CapturedSpot) -> String {
    let mut lines = Vec::new();
    let mut target_parts = Vec::new();
    if let Some(proj) = &cap.project {
        target_parts.push(format!(
            "{}/{}",
            proj.publisher.as_str(),
            proj.project.as_str()
        ));
    }
    if let Some(board) = &cap.board_slug {
        target_parts.push(format!("board {}", board.as_str()));
    }
    if let Some(rev) = cap.revision_sha {
        let hex = rev.to_string();
        let short = hex.get(..8).unwrap_or(&hex);
        target_parts.push(format!("rev {short}"));
    }
    if !target_parts.is_empty() {
        lines.push(format!("Target: {}", target_parts.join(" · ")));
    }
    lines.push(format!("Anchor: {}", format_team_anchor(cap)));
    if let Some(pick) = &cap.three_d_pick {
        lines.push(format!(
            "3D Normal: ({:.3}, {:.3}, {:.3})",
            pick.normal_dir[0], pick.normal_dir[1], pick.normal_dir[2]
        ));
    }
    let body = cap.team_note_body.trim();
    if !body.is_empty() {
        lines.push(body.to_owned());
    }
    lines.join("\n")
}

/// Attempt to submit (or retry) the captured Team Note through `review_pins_ui`.
/// Keeps `cap` intact in `Pending` on enqueue or `Failed` on local refusal.
fn submit_captured_team_note(cap: &mut CapturedSpot) {
    cap.validation_error = None;
    if cap.board_slug.is_none() || cap.revision_sha.is_none() {
        cap.submission = TeamNoteSubmissionState::Failed {
            submission_id: 0,
            error: "Sync this board to Sparksmith Hub before saving a persistent Team Note.".into(),
        };
        return;
    }
    match build_team_note_from_capture(cap) {
        Ok(req) => match review_pins_ui::enqueue_team_note(cap.project.clone(), &req) {
            Ok(submission_id) => {
                cap.submission = TeamNoteSubmissionState::Pending {
                    submission_id,
                    target_board: req.board.clone(),
                    target_revision: req.revision_sha,
                };
            }
            Err(why) => {
                cap.submission = TeamNoteSubmissionState::Failed {
                    submission_id: 0,
                    error: why,
                };
            }
        },
        Err(why) => {
            cap.validation_error = Some(why);
        }
    }
}

/// Compute the nearest `1..=limit` placed footprints in `project` to `xy_mm`
/// with exact `(designator, instance_id, (x, y) mm, layer, distance mm)`.
pub fn nearest_placed_footprints(
    project: &Project,
    xy_mm: [f64; 2],
    limit: usize,
) -> Vec<NearbyFootprint> {
    if limit == 0 || !xy_mm[0].is_finite() || !xy_mm[1].is_finite() {
        return Vec::new();
    }
    let mut ranked: Vec<NearbyFootprint> = project
        .placements
        .iter()
        .filter_map(|p| {
            let inst = project.instance(p.instance)?;
            let pos = p.position_mm();
            let dx = pos[0] - xy_mm[0];
            let dy = pos[1] - xy_mm[1];
            let distance_mm = (dx * dx + dy * dy).sqrt();
            if !distance_mm.is_finite() {
                return None;
            }
            let layer = match p.layer {
                sparksmith_core::Layer::Top => "Top",
                sparksmith_core::Layer::Bottom => "Bottom",
            };
            Some(NearbyFootprint {
                designator: inst.designator.clone(),
                instance_id: inst.id,
                x_mm: pos[0],
                y_mm: pos[1],
                layer: layer.to_owned(),
                distance_mm,
            })
        })
        .collect();
    ranked.sort_by(|a, b| {
        a.distance_mm
            .total_cmp(&b.distance_mm)
            .then_with(|| a.designator.cmp(&b.designator))
            .then_with(|| a.instance_id.cmp(&b.instance_id))
    });
    ranked.truncate(limit.min(3));
    ranked
}

/// Automatically enrich an active captured spot with the nearest 1–3 placed
/// PCB footprints from `project` (when not yet populated), so every Spot
/// location chip sent to AI Chat includes exact nearby footprint coordinates.
pub fn enrich_captured_from_project(project: &Project) {
    with_state_mut(|guard| {
        let Some(cap) = guard.captured.as_mut() else {
            return;
        };
        if !cap.nearby_footprints.is_empty() {
            return;
        }
        let target_xy = if let Some(pick) = &cap.three_d_pick {
            [pick.local_pos_mm[0], pick.local_pos_mm[1]]
        } else {
            cap.hits.query.center_nm().to_mm_f64()
        };
        // On schematic hits, prefer placed footprints matching the directly clicked
        // schematic instances first; otherwise fall back to nearest board placements.
        if cap.view == SpatialView::Schematic && !cap.hits.instances.is_empty() {
            let mut matched = Vec::new();
            for hit in &cap.hits.instances {
                if let Some(p) = project.placements.iter().find(|p| p.instance == hit.id) {
                    let pos = p.position_mm();
                    let layer = match p.layer {
                        sparksmith_core::Layer::Top => "Top",
                        sparksmith_core::Layer::Bottom => "Bottom",
                    };
                    matched.push(NearbyFootprint {
                        designator: hit.designator.clone(),
                        instance_id: hit.id,
                        x_mm: pos[0],
                        y_mm: pos[1],
                        layer: layer.to_owned(),
                        distance_mm: hit.distance_mm,
                    });
                    if matched.len() >= 3 {
                        break;
                    }
                }
            }
            if !matched.is_empty() {
                cap.nearby_footprints = matched;
                return;
            }
        }
        cap.nearby_footprints = nearest_placed_footprints(project, target_xy, 3);
    });
}

/// Compact toolbar/composer toggle button for the Spot Tool (`Shift+C`).
pub fn toolbar_button(ui: &mut Ui) -> bool {
    let armed = is_armed();
    let label = if armed { "Spot ●" } else { "Spot" };
    let resp = ui_kit::button(
        ui,
        label,
        if armed {
            Button::SmallSelected
        } else {
            Button::Small
        },
    )
    .on_hover_text("Spatial Spot Tool (Shift+C): click or drag on canvas to attach a spot to AI Chat or Team Note");
    if resp.clicked() {
        toggle();
        return true;
    }
    false
}

/// Schematic canvas hook: intercepts primary click/drag while the Spot Tool is
/// armed, draws the temporary drag rectangle and queued snapshot badges, and
/// returns `true` when the Spot Tool consumed pointer interaction this frame.
pub fn handle_schematic_canvas(
    ui: &mut Ui,
    painter: &Painter,
    rect: Rect,
    project: &Project,
    sheet_id: SheetId,
    to_world_mm: impl Fn(Pos2) -> [f64; 2],
    to_screen: impl Fn([f64; 2]) -> Pos2,
) -> bool {
    paint_2d_queued_markers(
        painter,
        rect,
        SpatialView::Schematic,
        Some(sheet_id),
        &to_screen,
    );
    let consumed = handle_2d_gesture(
        ui,
        painter,
        rect,
        SpatialView::Schematic,
        &to_world_mm,
        &to_screen,
        |query| query_schematic(project, sheet_id, query, 1.5, None),
    );
    if consumed {
        enrich_captured_from_project(project);
    }
    consumed
}

/// PCB 2D canvas hook: intercepts primary click/drag while the Spot Tool is
/// armed, draws the temporary drag rectangle and queued snapshot badges, and
/// returns `true` when the Spot Tool consumed pointer interaction this frame.
#[allow(clippy::too_many_arguments)]
pub fn handle_pcb_canvas(
    ui: &mut Ui,
    painter: &Painter,
    rect: Rect,
    project: &Project,
    active_layer: Option<CopperLayer>,
    visible_layers: &[CopperLayer],
    to_world_mm: impl Fn(Pos2) -> [f64; 2],
    to_screen: impl Fn([f64; 2]) -> Pos2,
) -> bool {
    paint_2d_queued_markers(painter, rect, SpatialView::Layout, None, &to_screen);
    let consumed = handle_2d_gesture(
        ui,
        painter,
        rect,
        SpatialView::Layout,
        &to_world_mm,
        &to_screen,
        |query| query_pcb(project, query, active_layer, visible_layers, 1.0, None),
    );
    if consumed {
        enrich_captured_from_project(project);
    }
    consumed
}

/// 3D viewport hook: intercepts primary click/drag while the Spot Tool is armed,
/// resolves a 3D raycast pick `(node_key, local_pos_mm, normal_dir)` via
/// `pick_3d`, and paints temporary drag / queued markers projected through
/// `view_proj`. Returns `true` when the Spot Tool consumed pointer input.
pub fn handle_3d_viewport(
    ui: &mut Ui,
    painter: &Painter,
    rect: Rect,
    view_proj: &[[f32; 4]; 4],
    pick_3d: impl Fn(Pos2) -> Option<(ThreeDSpatialPick, SpatialHits)>,
) -> bool {
    paint_3d_queued_markers(painter, rect, view_proj);
    let (armed, has_pop) = with_state(|g| (g.armed, g.captured.is_some()));
    if !armed {
        return false;
    }

    paint_armed_banner(painter, rect);
    if has_pop {
        paint_active_capture_highlight(
            painter,
            rect,
            SpatialView::ThreeD,
            None::<&fn([f64; 2]) -> Pos2>,
        );
        return false;
    }

    let resp = ui.interact(
        rect,
        Id::unique("spot-tool-3d-overlay"),
        Sense::click_and_drag(),
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
    }

    if resp.drag_started_by(egui::PointerButton::Primary)
        && let Some(pos) = resp.interact_pointer_pos()
    {
        with_state_mut(|guard| {
            guard.drag = Some(ActiveDrag {
                view: SpatialView::ThreeD,
                start_screen: pos,
                current_screen: pos,
                start_world_nm: PointNm::ORIGIN,
                current_world_nm: PointNm::ORIGIN,
            });
        });
    } else if resp.dragged_by(egui::PointerButton::Primary)
        && let Some(pos) = resp.interact_pointer_pos()
    {
        with_state_mut(|guard| {
            if let Some(drag) = guard.drag.as_mut() {
                drag.current_screen = pos;
            }
        });
    }

    if resp.drag_stopped_by(egui::PointerButton::Primary) {
        let finished = with_state_mut(|guard| guard.drag.take());
        if let Some(drag) = finished {
            let dist = drag.start_screen.distance(drag.current_screen);
            let sel_rect = (dist > RECT_DRAG_THRESHOLD_PT)
                .then(|| Rect::from_two_pos(drag.start_screen, drag.current_screen));
            let sample_pos = sel_rect.map_or(drag.current_screen, |r| r.center());
            if let Some((pick, hits)) = pick_3d(sample_pos) {
                open_with_3d_pick(pick, hits, drag.current_screen, sel_rect, None);
            } else {
                let fallback_pick = ThreeDSpatialPick {
                    node_key: "pcb__board".into(),
                    local_pos_mm: [0.0, 0.0, 0.0],
                    normal_dir: [0.0, 0.0, 1.0],
                };
                let hits =
                    SpatialHits::empty(SpatialView::ThreeD, SpatialQuery::Point(PointNm::ORIGIN));
                open_with_3d_pick(fallback_pick, hits, drag.current_screen, sel_rect, None);
            }
            return true;
        }
    } else if resp.clicked_by(egui::PointerButton::Primary)
        && let Some(pos) = resp.interact_pointer_pos()
    {
        if let Some((pick, hits)) = pick_3d(pos) {
            open_with_3d_pick(pick, hits, pos, None, None);
        } else {
            let fallback_pick = ThreeDSpatialPick {
                node_key: "pcb__board".into(),
                local_pos_mm: [0.0, 0.0, 0.0],
                normal_dir: [0.0, 0.0, 1.0],
            };
            let hits =
                SpatialHits::empty(SpatialView::ThreeD, SpatialQuery::Point(PointNm::ORIGIN));
            open_with_3d_pick(fallback_pick, hits, pos, None, None);
        }
        return true;
    }

    paint_active_drag(painter, SpatialView::ThreeD);
    true
}

fn handle_2d_gesture(
    ui: &mut Ui,
    painter: &Painter,
    rect: Rect,
    view: SpatialView,
    to_world_mm: &impl Fn(Pos2) -> [f64; 2],
    to_screen: &impl Fn([f64; 2]) -> Pos2,
    resolve: impl FnOnce(SpatialQuery) -> SpatialHits,
) -> bool {
    let (armed, has_pop) = with_state(|g| (g.armed, g.captured.is_some()));
    if !armed {
        return false;
    }

    paint_armed_banner(painter, rect);
    if has_pop {
        paint_active_capture_highlight(painter, rect, view, Some(to_screen));
        return false;
    }

    let resp = ui.interact(
        rect,
        Id::unique(("spot-tool-2d-overlay", view as u8)),
        Sense::click_and_drag(),
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
    }

    if resp.drag_started_by(egui::PointerButton::Primary)
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let world = to_world_nm(to_world_mm(pos));
        with_state_mut(|guard| {
            guard.drag = Some(ActiveDrag {
                view,
                start_screen: pos,
                current_screen: pos,
                start_world_nm: world,
                current_world_nm: world,
            });
        });
    } else if resp.dragged_by(egui::PointerButton::Primary)
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let world = to_world_nm(to_world_mm(pos));
        with_state_mut(|guard| {
            if let Some(drag) = guard.drag.as_mut() {
                drag.current_screen = pos;
                drag.current_world_nm = world;
            }
        });
    }

    if resp.drag_stopped_by(egui::PointerButton::Primary) {
        let finished = with_state_mut(|guard| guard.drag.take());
        if let Some(drag) = finished {
            let dist = drag.start_screen.distance(drag.current_screen);
            let (query, sel_rect) = if dist > RECT_DRAG_THRESHOLD_PT {
                (
                    SpatialQuery::rect_normalized(drag.start_world_nm, drag.current_world_nm),
                    Some(Rect::from_two_pos(drag.start_screen, drag.current_screen)),
                )
            } else {
                (SpatialQuery::Point(drag.current_world_nm), None)
            };
            let hits = resolve(query);
            open_with_2d_hits(hits, drag.current_screen, sel_rect, None);
            return true;
        }
    } else if resp.clicked_by(egui::PointerButton::Primary)
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let world = to_world_nm(to_world_mm(pos));
        let hits = resolve(SpatialQuery::Point(world));
        open_with_2d_hits(hits, pos, None, None);
        return true;
    }

    paint_active_drag(painter, view);
    true
}

fn to_world_nm(mm: [f64; 2]) -> PointNm {
    PointNm::from_mm_f64_rounded(mm).unwrap_or(PointNm::ORIGIN)
}

fn paint_armed_banner(painter: &Painter, rect: Rect) {
    let t = Tokens::get();
    let text = "Spot tool (Shift+C) · Click a point or drag a rectangle";
    let galley = painter.layout_no_wrap(
        text.to_owned(),
        FontId::proportional(t.font_small),
        t.selected_ink,
    );
    let pad = vec2(t.space_8, t.space_4);
    let size = galley.size() + pad * 2.0;
    let min = pos2(
        (rect.center().x - size.x * 0.5).clamp(
            rect.left() + 8.0,
            (rect.right() - size.x - 8.0).max(rect.left() + 8.0),
        ),
        rect.top() + t.space_8,
    );
    let pill_rect = Rect::from_min_size(min, size);
    painter.rect(
        pill_rect,
        CornerRadius::same(t.radius_lg),
        t.selected_bg,
        Stroke::new(1.0, t.form_primary),
        StrokeKind::Inside,
    );
    painter.galley(min + pad, galley, t.selected_ink);
}

fn paint_active_drag(painter: &Painter, view: SpatialView) {
    let drag = with_state(|g| g.drag.clone());
    let Some(drag) = drag else {
        return;
    };
    if drag.view != view {
        return;
    }
    let t = Tokens::get();
    let dist = drag.start_screen.distance(drag.current_screen);
    if dist > RECT_DRAG_THRESHOLD_PT {
        let r = Rect::from_two_pos(drag.start_screen, drag.current_screen);
        let fill = t.form_primary.gamma_multiply(0.14);
        painter.rect(
            r,
            CornerRadius::same(2),
            fill,
            Stroke::new(1.5, t.form_primary),
            StrokeKind::Inside,
        );
    } else {
        painter.circle(
            drag.current_screen,
            8.0,
            t.form_primary.gamma_multiply(0.18),
            Stroke::new(1.5, t.form_primary),
        );
    }
}

fn paint_active_capture_highlight(
    painter: &Painter,
    rect: Rect,
    view: SpatialView,
    to_screen: Option<&impl Fn([f64; 2]) -> Pos2>,
) {
    let captured = with_state(|g| g.captured.clone());
    let Some(cap) = captured else {
        return;
    };
    if cap.view != view {
        return;
    }
    let t = Tokens::get();
    if let Some(sel) = cap.screen_rect {
        let clipped = sel.intersect(rect);
        if clipped.is_positive() {
            painter.rect(
                clipped,
                CornerRadius::same(2),
                t.form_primary.gamma_multiply(0.12),
                Stroke::new(1.5, t.form_primary),
                StrokeKind::Inside,
            );
        }
        return;
    }
    let pt = if let Some(project_fn) = to_screen {
        project_fn(cap.hits.query.center_nm().to_mm_f64())
    } else {
        cap.screen_anchor
    };
    if rect.expand(16.0).contains(pt) {
        painter.circle(
            pt,
            9.0,
            t.form_primary.gamma_multiply(0.2),
            Stroke::new(1.75, t.form_primary),
        );
    }
}

fn paint_2d_queued_markers(
    painter: &Painter,
    rect: Rect,
    view: SpatialView,
    sheet_id: Option<SheetId>,
    to_screen: &impl Fn([f64; 2]) -> Pos2,
) {
    let markers: Vec<QueuedMarker> = with_state(|g| g.queued_markers.clone());
    if markers.is_empty() {
        return;
    }
    let t = Tokens::get();
    for m in markers {
        if m.view != view {
            continue;
        }
        if view == SpatialView::Schematic && m.sheet_id != sheet_id {
            continue;
        }
        match m.query {
            SpatialQuery::Point(p) => {
                let s = to_screen(p.to_mm_f64());
                if rect.expand(16.0).contains(s) {
                    paint_ephemeral_badge(painter, s, m.id, &t);
                }
            }
            SpatialQuery::Rect { min, max } => {
                let p0 = to_screen(min.to_mm_f64());
                let p1 = to_screen(max.to_mm_f64());
                let r = Rect::from_two_pos(p0, p1);
                if r.intersects(rect) {
                    painter.rect(
                        r,
                        CornerRadius::same(2),
                        t.form_primary.gamma_multiply(0.08),
                        Stroke::new(1.25, t.form_primary),
                        StrokeKind::Inside,
                    );
                    paint_ephemeral_badge(painter, r.left_top() + vec2(10.0, 10.0), m.id, &t);
                }
            }
        }
    }
}

fn paint_3d_queued_markers(painter: &Painter, rect: Rect, view_proj: &[[f32; 4]; 4]) {
    let markers: Vec<QueuedMarker> = with_state(|g| g.queued_markers.clone());
    if markers.is_empty() {
        return;
    }
    let t = Tokens::get();
    for m in markers {
        if m.view != SpatialView::ThreeD {
            continue;
        }
        if let Some([x, y, z]) = m.three_d_pos_mm
            && let Some(pos) = review_pins_ui::project_3d_to_screen(
                [x as f32, y as f32, z as f32],
                view_proj,
                rect,
            )
            && rect.contains(pos)
        {
            paint_ephemeral_badge(painter, pos, m.id, &t);
        }
    }
}

fn paint_ephemeral_badge(painter: &Painter, pos: Pos2, id: u32, t: &Tokens) {
    let radius = 10.0;
    painter.circle(pos, radius, t.selected_bg, Stroke::new(1.5, t.form_primary));
    let galley =
        painter.layout_no_wrap(format!("#{id}"), FontId::proportional(9.5), t.selected_ink);
    painter.galley(pos - galley.size() * 0.5, galley, t.selected_ink);
}

/// Render the compact inline Spot Tool popover (`ui_kit::Window`) when a point
/// or rectangle has been captured. Call once per frame from the app host.
pub fn show_popover(ctx: &egui::Context) {
    let (mut mode, Some(mut cap), next_id) =
        with_state(|guard| (guard.mode, guard.captured.clone(), guard.next_snapshot_id))
    else {
        return;
    };

    let viewport = ctx.input(|i| i.viewport_rect());
    let pop_w = (Tokens::get().form_card_width * 1.15).clamp(280.0, 360.0);
    let placed_x = (cap.screen_anchor.x + 18.0).clamp(
        viewport.left() + 12.0,
        (viewport.right() - pop_w - 12.0).max(viewport.left() + 12.0),
    );
    let placed_y = (cap.screen_anchor.y - 24.0).clamp(
        viewport.top() + 48.0,
        (viewport.bottom() - 280.0).max(viewport.top() + 48.0),
    );

    let mut close_popover = false;
    let mut emitted_action: Option<SpotAction> = None;

    let title = format!("Spot · {}", cap.view.label());
    let closed = ui_kit::Window::new(Id::unique("spot-tool-popover"), "inspect", &title)
        .placed(Align2::LEFT_TOP, pos2(placed_x, placed_y))
        .cards(1.15)
        .show_body(ctx, |ui| {
            let t = Tokens::get();
            // Two-way segmented toggle: AI Chat (default, ephemeral) vs Team Note (persistent Hub).
            let mut is_team = mode == SpotMode::TeamNote;
            if chat_cards::segmented_pair(
                ui,
                "AI Chat",
                "Team Note",
                &mut is_team,
                "Ephemeral session snapshot attached to AI chat — never saved in .sparksmith",
                "Persistent revision-pinned Hub Team Review Note",
            ) {
                mode = if is_team {
                    SpotMode::TeamNote
                } else {
                    SpotMode::AiChat
                };
                cap.validation_error = None;
            }
            ui.add_space(t.space_6);

            // Shared structured spatial summary strip.
            render_hit_summary_chips(ui, &cap);
            ui.add_space(t.space_6);

            match mode {
                SpotMode::AiChat => {
                    kit::note(ui, "Session-only snapshot · Not saved in .sparksmith");
                    ui.add_space(t.space_4);
                    chat_cards::text_input(
                        ui,
                        Id::unique("spot-tool-ai-prompt"),
                        &mut cap.ai_prompt,
                        false,
                        400,
                        false,
                    )
                    .on_hover_text("Ask AI to fix this spot…");
                    ui.add_space(t.space_8);
                    ui.horizontal(|ui| {
                        if ui_kit::button(ui, "Add to chat", Button::Normal).clicked() {
                            let snap = build_attachment(next_id, &cap);
                            emitted_action = Some(SpotAction::AttachToChat {
                                snapshot: Box::new(snap),
                                prompt: cap.ai_prompt.trim().to_owned(),
                                send_now: false,
                            });
                            close_popover = true;
                        }
                        if kit::primary(ui, "Send", true).clicked() {
                            let snap = build_attachment(next_id, &cap);
                            let prompt = if cap.ai_prompt.trim().is_empty() {
                                format!(
                                    "Inspect and fix spot #{next_id} ({}).",
                                    cap.hits.summary_line()
                                )
                            } else {
                                cap.ai_prompt.trim().to_owned()
                            };
                            emitted_action = Some(SpotAction::AttachToChat {
                                snapshot: Box::new(snap),
                                prompt,
                                send_now: true,
                            });
                            close_popover = true;
                        }
                    });
                }
                SpotMode::TeamNote => {
                    let signed_in = review_pins_ui::can_submit_team_notes();
                    let anchor_text = format_team_anchor(&cap);
                    kit::note(ui, &anchor_text);
                    if let (Some(board), Some(rev)) = (&cap.board_slug, cap.revision_sha) {
                        let hex = rev.to_string();
                        let short = hex.get(..8).unwrap_or(&hex);
                        kit::note(ui, &format!("Target: board {} · rev {short}", board.as_str()));
                    } else {
                        kit::note(
                            ui,
                            "Sync this board to Hub to bind persistent Team Notes to a board & revision.",
                        );
                    }
                    if !signed_in {
                        kit::note(
                            ui,
                            "Sign in to Sparksmith Hub to sync persistent Team Notes.",
                        );
                    }
                    ui.add_space(t.space_4);
                    let is_pending = matches!(
                        cap.submission,
                        TeamNoteSubmissionState::Pending { .. }
                    );
                    let failed_error = match &cap.submission {
                        TeamNoteSubmissionState::Failed { error, .. } => Some(error.clone()),
                        _ => None,
                    };
                    let invalid = cap.validation_error.is_some() || failed_error.is_some();
                    ui.add_enabled_ui(!is_pending, |ui| {
                        chat_cards::text_input(
                            ui,
                            Id::unique("spot-tool-team-note"),
                            &mut cap.team_note_body,
                            true,
                            1000,
                            invalid,
                        );
                    });
                    if is_pending {
                        kit::note(ui, "Pending · Sending Team Note to Sparksmith Hub…");
                    }
                    if let Some(err) = cap.validation_error.as_deref() {
                        kit::refusal(ui, err);
                    } else if let Some(err) = failed_error.as_deref() {
                        kit::refusal(ui, err);
                    }
                    ui.add_space(t.space_8);
                    ui.horizontal(|ui| {
                        let has_body = !cap.team_note_body.trim().is_empty();
                        if is_pending {
                            let _ = kit::primary(ui, "Sending…", false);
                        } else if failed_error.is_some() {
                            if kit::primary(ui, "Retry", has_body).clicked() {
                                submit_captured_team_note(&mut cap);
                            }
                        } else if kit::primary(ui, "Save team note", has_body).clicked() {
                            submit_captured_team_note(&mut cap);
                        }
                        if ui_kit::button(ui, "Copy", Button::Normal).clicked() {
                            let text = format_copyable_team_note(&cap);
                            ui.ctx().copy_text(text);
                            emitted_action =
                                Some(SpotAction::Toast("Copied Team Note draft.".to_owned()));
                        }
                    });
                }
            }
        });

    with_state_mut(|guard| {
        guard.mode = mode;
        if let Some(action) = emitted_action {
            let should_clear = matches!(action, SpotAction::AttachToChat { send_now: true, .. });
            if matches!(action, SpotAction::AttachToChat { .. }) {
                guard.next_snapshot_id = guard.next_snapshot_id.saturating_add(1).max(1);
            }
            guard.pending_actions.push(action);
            if should_clear {
                guard.armed = false;
                guard.drag = None;
                guard.captured = None;
                guard.queued_markers.clear();
                return;
            }
        }
        if closed || close_popover {
            guard.captured = None;
            if closed {
                guard.armed = false;
                guard.drag = None;
            }
        } else {
            guard.captured = Some(cap);
        }
    });
}

fn build_attachment(id: u32, cap: &CapturedSpot) -> ChatSnapshotAttachment {
    let base = if let Some(pick) = &cap.three_d_pick {
        ChatSnapshotAttachment::from_3d_pick(
            id,
            pick.clone(),
            cap.hits.clone(),
            cap.png_bytes.clone(),
        )
    } else {
        ChatSnapshotAttachment::from_2d_hits(id, cap.hits.clone(), cap.png_bytes.clone())
    };
    base.with_nearby_footprints(cap.nearby_footprints.clone())
}

fn build_team_note_from_capture(
    cap: &CapturedSpot,
) -> Result<sparksmith_assist::hub_review::CreateNoteRequest, String> {
    let view = match cap.view {
        SpatialView::Schematic => NoteView::Schematic,
        SpatialView::Layout => NoteView::Layout,
        SpatialView::ThreeD => NoteView::ThreeD,
    };
    let center = cap.hits.query.center_nm();
    let (x_nm, y_nm) = if cap.view == SpatialView::ThreeD {
        (None, None)
    } else {
        (Some(center.x_nm.get()), Some(center.y_nm.get()))
    };
    let layer = cap.hits.active_layer.map(|l| l.name());
    let refdes = cap.hits.primary_refdes().map(str::to_owned);
    let (node_key, local_pos_mm, normal_dir) = match &cap.three_d_pick {
        Some(p) => (
            Some(p.node_key.clone()),
            Some(p.local_pos_mm),
            Some(p.normal_dir),
        ),
        None => (None, None, None),
    };
    review_pins_ui::build_team_note_request(
        cap.board_slug.clone(),
        cap.revision_sha,
        view,
        x_nm,
        y_nm,
        layer,
        refdes,
        node_key,
        local_pos_mm,
        normal_dir,
        cap.team_note_body.clone(),
    )
}

fn format_team_anchor(cap: &CapturedSpot) -> String {
    let mut parts = vec![cap.view.label().to_owned()];
    if let Some(refdes) = cap.hits.primary_refdes() {
        parts.push(refdes.to_owned());
    }
    if let Some(layer) = cap.hits.active_layer {
        parts.push(layer.name());
    }
    if let Some(pick) = &cap.three_d_pick {
        parts.push(format!(
            "{} ({:.2}, {:.2}, {:.2}) mm",
            pick.node_key, pick.local_pos_mm[0], pick.local_pos_mm[1], pick.local_pos_mm[2]
        ));
    } else {
        parts.push(cap.hits.query.format_mm());
    }
    parts.join(" · ")
}

fn render_hit_summary_chips(ui: &mut Ui, cap: &CapturedSpot) {
    ui.horizontal_wrapped(|ui| {
        chat_cards::chip(ui, &cap.hits.summary_line(), ChipTone::Accent);
        if !cap.hits.findings.is_empty() {
            let kind = match cap.view {
                SpatialView::Schematic => "ERC",
                SpatialView::Layout | SpatialView::ThreeD => "DRC",
            };
            chat_cards::chip(
                ui,
                &format!("{} {kind}", cap.hits.findings.len()),
                ChipTone::Warning,
            );
        }
        if let Some(pick) = &cap.three_d_pick {
            chat_cards::chip(ui, &pick.node_key, ChipTone::Neutral);
        }
        if !cap.nearby_footprints.is_empty() {
            let near_summary = cap
                .nearby_footprints
                .iter()
                .map(|f| format!("{} ({:.1}mm)", f.designator, f.distance_mm))
                .collect::<Vec<_>>()
                .join(", ");
            chat_cards::chip(ui, &format!("Near: {near_summary}"), ChipTone::Neutral);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::spatial::{SpatialInstanceHit, SpatialQuery};
    use sparksmith_core::units::PointNm;

    #[test]
    fn spot_tool_popover_defaults_to_ai_chat_and_switches_to_team_note_in_dark_and_light()
    -> Result<(), Box<dyn std::error::Error>> {
        for dark in [false, true] {
            sparksmith_ui::theme::set_dark(dark);
            reset_for_tests();
            assert!(!is_armed());
            assert!(toggle());
            assert!(is_armed());
            assert_eq!(mode(), SpotMode::AiChat);

            let mut hits = SpatialHits::empty(
                SpatialView::Layout,
                SpatialQuery::Point(PointNm::from_mm_f64_rounded([12.5, 8.0])?),
            );
            hits.active_layer = Some(CopperLayer::Top);
            hits.instances.push(SpatialInstanceHit {
                id: 42,
                designator: "U1".into(),
                distance_mm: 0.0,
            });
            open_with_2d_hits(hits, pos2(320.0, 240.0), None, None);
            assert!(has_popover());

            let ctx = egui::Context::default();
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0))),
                ..Default::default()
            };
            let _ = crate::test_frame::run(&ctx, input.clone(), |ui| {
                show_popover(ui.ctx());
            });
            assert_eq!(
                mode(),
                SpotMode::AiChat,
                "default mode must be AI Chat (dark={dark})"
            );

            // Switch to Team Note and verify Team Note request construction & routing.
            with_state_mut(|g| {
                g.mode = SpotMode::TeamNote;
                if let Some(c) = g.captured.as_mut() {
                    c.team_note_body = "Tighten U1 decoupling loop".into();
                }
            });
            let _ = crate::test_frame::run(&ctx, input, |ui| {
                show_popover(ui.ctx());
            });

            // Verify build_team_note_from_capture extracts exact 2D anchor fields.
            let req = with_state(|g| -> Result<_, Box<dyn std::error::Error>> {
                let c = g.captured.as_ref().ok_or("captured missing")?;
                Ok(build_team_note_from_capture(c)?)
            })?;
            assert_eq!(req.view, NoteView::Layout);
            assert_eq!(req.refdes.as_deref(), Some("U1"));
            assert_eq!(req.layer.as_deref(), Some("Top"));
            assert_eq!(req.x_nm, Some(12_500_000));
            assert_eq!(req.y_nm, Some(8_000_000));
            assert_eq!(req.body, "Tighten U1 decoupling loop");

            clear_overlay();
            assert!(!is_armed());
            assert!(!has_popover());
        }
        sparksmith_ui::theme::set_dark(false);
        reset_for_tests();
        Ok(())
    }

    #[test]
    fn spot_tool_3d_pick_builds_3d_team_note_and_ephemeral_chat_snapshot()
    -> Result<(), Box<dyn std::error::Error>> {
        reset_for_tests();
        let pick = ThreeDSpatialPick {
            node_key: "ic__J1".into(),
            local_pos_mm: [14.2, 5.5, 1.6],
            normal_dir: [0.0, 0.0, 1.0],
        };
        let hits = SpatialHits::empty(
            SpatialView::ThreeD,
            SpatialQuery::Point(PointNm::from_mm_f64_rounded([14.2, 5.5])?),
        );
        open_with_3d_pick(pick.clone(), hits, pos2(400.0, 300.0), None, None);

        let (snap, req) = with_state_mut(|g| -> Result<_, Box<dyn std::error::Error>> {
            let c = g.captured.as_mut().ok_or("missing capture")?;
            c.team_note_body = "Check connector clearance".into();
            Ok((build_attachment(1, c), build_team_note_from_capture(c)?))
        })?;

        assert_eq!(snap.id, 1);
        assert_eq!(snap.view, SpatialView::ThreeD);
        assert_eq!(snap.three_d_pick, Some(pick));
        assert_eq!(req.view, NoteView::ThreeD);
        assert_eq!(req.node_key.as_deref(), Some("ic__J1"));
        assert_eq!(req.local_pos_mm, Some([14.2, 5.5, 1.6]));
        assert_eq!(req.normal_dir, Some([0.0, 0.0, 1.0]));

        reset_for_tests();
        Ok(())
    }

    #[test]
    fn team_note_preserves_3d_anchor_and_draft_across_rejection_network_drop_and_board_switch()
    -> Result<(), Box<dyn std::error::Error>> {
        use sparksmith_assist::hub_review::WorkspaceRole;
        use sparksmith_hub_contract::publish::{EntryName, PublisherSlug};

        reset_for_tests();
        review_pins_ui::clear_canvas_pins();

        let project = ProjectRef {
            publisher: PublisherSlug::parse("acme").ok_or("pub")?,
            project: EntryName::parse("drone").ok_or("proj")?,
        };
        let sensor_slug = BoardSlug::parse("sensor").ok_or("sensor")?;
        let main_slug = BoardSlug::main();
        let sensor_rev =
            ContentHash::parse("1111111111111111111111111111111111111111111111111111111111111111")
                .ok_or("sensor rev")?;
        let main_rev =
            ContentHash::parse("2222222222222222222222222222222222222222222222222222222222222222")
                .ok_or("main rev")?;

        let pick = ThreeDSpatialPick {
            node_key: "pcb__sensor".into(),
            local_pos_mm: [18.5, -3.25, 1.6],
            normal_dir: [0.0, 0.0, 1.0],
        };
        let hits = SpatialHits::empty(
            SpatialView::ThreeD,
            SpatialQuery::Point(PointNm::from_mm_f64_rounded([18.5, -3.25])?),
        );

        // 1. Capture while active board is `sensor`, signed in as Viewer (rejected).
        review_pins_ui::sync_canvas_pins(true, WorkspaceRole::Viewer, &[], None);
        review_pins_ui::set_active_review_target(
            Some(project.clone()),
            Some(sensor_slug.clone()),
            Some(sensor_rev),
        );
        open_with_3d_pick(pick.clone(), hits, pos2(300.0, 220.0), None, None);
        with_state_mut(|g| {
            g.mode = SpotMode::TeamNote;
            if let Some(cap) = g.captured.as_mut() {
                cap.team_note_body = "Keep-out interference with linked design rib".into();
                submit_captured_team_note(cap);
            }
        });

        // Rejected request MUST keep popover open, draft intact, 3D anchor intact, and emit NO "saved" toast!
        assert!(has_popover(), "popover must stay open after refusal");
        assert!(
            drain_actions().is_empty(),
            "refused enqueue must NOT emit a saved toast"
        );
        with_state(|g| -> Result<(), Box<dyn std::error::Error>> {
            let cap = g.captured.as_ref().ok_or("captured lost on refusal")?;
            assert_eq!(
                cap.team_note_body,
                "Keep-out interference with linked design rib"
            );
            assert_eq!(cap.three_d_pick.as_ref(), Some(&pick));
            assert!(matches!(
                cap.submission,
                TeamNoteSubmissionState::Failed { .. }
            ));
            let copied = format_copyable_team_note(cap);
            assert!(copied.contains("board sensor"));
            assert!(copied.contains("pcb__sensor"));
            assert!(copied.contains("Keep-out interference with linked design rib"));
            Ok(())
        })?;

        // 2. Grant Reviewer permission and Retry -> enters Pending (still NOT cleared, NO "saved" toast!).
        review_pins_ui::sync_canvas_pins(true, WorkspaceRole::Reviewer, &[], None);
        review_pins_ui::set_active_review_target(
            Some(project.clone()),
            Some(sensor_slug.clone()),
            Some(sensor_rev),
        );
        with_state_mut(|g| {
            if let Some(cap) = g.captured.as_mut() {
                submit_captured_team_note(cap);
            }
        });
        assert!(has_popover(), "popover must remain open while Pending");
        assert!(
            drain_actions().is_empty(),
            "Pending enqueue must NOT claim success prematurely"
        );
        let queued = review_pins_ui::drain_canvas_actions();
        assert_eq!(queued.len(), 1);
        let first_sub_id = match &queued[0] {
            review_pins_ui::ReviewAction::CreateNote {
                submission_id,
                project: queued_proj,
                request,
            } => {
                assert_eq!(queued_proj.as_ref(), Some(&project));
                assert_eq!(request.board.as_ref(), Some(&sensor_slug));
                assert_eq!(request.revision_sha, Some(sensor_rev));
                assert_eq!(request.node_key.as_deref(), Some("pcb__sensor"));
                assert_eq!(request.local_pos_mm, Some([18.5, -3.25, 1.6]));
                assert_eq!(request.normal_dir, Some([0.0, 0.0, 1.0]));
                assert_eq!(request.body, "Keep-out interference with linked design rib");
                *submission_id
            }
            other => return Err(format!("expected CreateNote, got {other:?}").into()),
        };

        // 3. Simulate network drop while user switches active board to `main`!
        review_pins_ui::set_active_review_target(
            Some(project.clone()),
            Some(main_slug.clone()),
            Some(main_rev),
        );
        assert!(fail_team_note_submission(
            first_sub_id,
            "Network dropped: connection reset".into()
        ));
        assert!(has_popover(), "network drop must keep draft & anchor open");

        // 4. Retry after board switch -> MUST STILL target original `sensor` + `sensor_rev` + full 3D anchor!
        with_state_mut(|g| {
            if let Some(cap) = g.captured.as_mut() {
                submit_captured_team_note(cap);
            }
        });
        let retried = review_pins_ui::drain_canvas_actions();
        assert_eq!(retried.len(), 1);
        let retry_sub_id = match &retried[0] {
            review_pins_ui::ReviewAction::CreateNote {
                submission_id,
                request,
                ..
            } => {
                assert_eq!(request.board.as_ref(), Some(&sensor_slug));
                assert_eq!(request.revision_sha, Some(sensor_rev));
                assert_eq!(request.node_key.as_deref(), Some("pcb__sensor"));
                assert_eq!(request.local_pos_mm, Some([18.5, -3.25, 1.6]));
                assert_eq!(request.normal_dir, Some([0.0, 0.0, 1.0]));
                *submission_id
            }
            other => return Err(format!("expected retried CreateNote, got {other:?}").into()),
        };

        // Wrong-board acknowledgement is rejected; exact original target clears cleanly and emits toast!
        assert!(!acknowledge_team_note_submission(
            retry_sub_id,
            Some(&main_slug),
            Some(main_rev)
        ));
        assert!(has_popover());
        assert!(acknowledge_team_note_submission(
            retry_sub_id,
            Some(&sensor_slug),
            Some(sensor_rev)
        ));
        assert!(!has_popover());
        let toasts = drain_actions();
        assert_eq!(toasts.len(), 1);
        assert!(matches!(&toasts[0], SpotAction::Toast(msg) if msg.contains("saved")));

        review_pins_ui::clear_canvas_pins();
        reset_for_tests();
        Ok(())
    }

    #[test]
    fn spot_tool_automatically_attaches_nearest_placed_footprints_to_ai_chat_payload()
    -> Result<(), Box<dyn std::error::Error>> {
        use sparksmith_core::model::{Layer, Placement};
        use sparksmith_core::units::Angle;

        reset_for_tests();
        let demo = sparksmith_core::Engine::demo()?;
        let template = demo
            .project()
            .instances
            .first()
            .ok_or("demo project has no component instances")?
            .clone();
        let mut project = Project::default();
        let specs = [
            (1u64, "U1", [10.0, 10.0], Layer::Top),
            (2u64, "C1", [12.0, 10.0], Layer::Top),
            (3u64, "R1", [15.0, 10.0], Layer::Bottom),
            (4u64, "J1", [45.0, 40.0], Layer::Top),
        ];
        for (id, des, xy, layer) in specs {
            project.instances.push(template.duplicate(id, des.into()));
            project.placements.push(Placement {
                instance: id,
                position: PointNm::from_mm_f64_rounded(xy)?,
                rotation_mdeg: Angle::ZERO,
                layer,
                locked: false,
                fill_override: Default::default(),
                pad_fill_overrides: Vec::new(),
            });
        }

        let hits = SpatialHits::empty(
            SpatialView::Layout,
            SpatialQuery::Point(PointNm::from_mm_f64_rounded([11.0, 10.0])?),
        );
        open_with_2d_hits(hits, pos2(200.0, 200.0), None, None);
        enrich_captured_from_project(&project);

        let snap = with_state(|g| -> Result<ChatSnapshotAttachment, String> {
            let cap = g.captured.as_ref().ok_or("missing captured spot")?;
            Ok(build_attachment(1, cap))
        })?;
        assert_eq!(
            snap.nearby_footprints.len(),
            3,
            "must attach nearest 1-3 footprints"
        );
        assert_eq!(snap.nearby_footprints[0].designator, "C1");
        assert_eq!(snap.nearby_footprints[0].instance_id, 2);
        assert_eq!(snap.nearby_footprints[1].designator, "U1");
        assert_eq!(snap.nearby_footprints[2].designator, "R1");
        assert_eq!(snap.nearby_footprints[2].layer, "Bottom");

        let ctx_text = snap.structured_context();
        assert!(
            ctx_text.contains("Nearest placed footprints:"),
            "{ctx_text}"
        );
        assert!(ctx_text.contains("C1 (instance:2)"), "{ctx_text}");
        assert!(ctx_text.contains("R1 (instance:3)"), "{ctx_text}");
        assert!(ctx_text.contains("on Bottom"), "{ctx_text}");
        assert!(!ctx_text.contains("J1"), "4th distant footprint excluded");

        reset_for_tests();
        Ok(())
    }
}
