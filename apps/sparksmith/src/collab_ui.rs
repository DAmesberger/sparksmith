//! Cooperative editing presence overlays and live-session header indicator.
//!
//! Designed to mount into the Schematic, Layout, and Floorplan canvases with
//! zero conflicts and strict offline-first silence: when
//! [`LiveSessionStatus::Offline`] is active, nothing is painted and no
//! paywall or account prompt is ever shown.
use egui::{
    Align2, Color32, CornerRadius, FontId, Painter, Pos2, Rect, Response, Shape, Stroke,
    StrokeKind, Ui, Vec2, pos2, vec2,
};
use sparksmith_core::collab::{CollabPresence, CollabRole};
use sparksmith_ui::theme;
use sparksmith_ui::ui_kit::{self, Button, Container, Surface};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

/// Curated peer accent palette (dark-mode, light-mode) chosen for readability
/// over both schematic sheets and dark copper canvases.
const PEER_COLORS: [([u8; 3], [u8; 3]); 8] = [
    ([94, 178, 255], [26, 108, 196]),  // cobalt
    ([102, 214, 162], [22, 134, 88]),  // emerald
    ([248, 168, 86], [186, 98, 18]),   // amber
    ([212, 134, 248], [136, 56, 178]), // orchid
    ([244, 118, 146], [184, 44, 78]),  // rose
    ([92, 206, 214], [18, 126, 138]),  // teal
    ([196, 198, 88], [122, 124, 18]),  // olive
    ([168, 152, 255], [84, 68, 188]),  // indigo
];

/// Advisory soft-lock indicator shown when a peer is actively editing an item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SoftLock {
    pub session_id: String,
    pub display_name: String,
    pub item_id: String,
}

/// Live-session state shown in the optional header pill.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LiveSessionStatus {
    /// Local-only project: renders nothing (offline-first invariant).
    #[default]
    Offline,
    /// Connected to a cooperative editing room.
    Connected {
        room_id: String,
        role: CollabRole,
        peer_count: usize,
        pending_ops: usize,
        server_seq: u64,
    },
    /// Temporarily reconnecting and catching up from `last_server_seq`.
    #[allow(dead_code)]
    Reconnecting {
        last_server_seq: u64,
        pending_ops: usize,
    },
    /// Non-blocking Team-tier notice shown only after an explicit user click
    /// returned `collab.plan`.
    PlanNotice { message: String },
}

/// User actions triggered from the top-bar live collaborator presence popover.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TopBarCollabAction {
    #[default]
    None,
    CopyInviteLink,
    LeaveRoom,
    OpenRoomPanel,
}

/// Process-local snapshot of active cooperative room peer presence shared with
/// the Schematic, PCB Layout, and Floorplan canvas painters.
#[derive(Clone, Debug, Default)]
struct CanvasPresenceSnapshot {
    local_session_id: String,
    peers: Vec<CollabPresence>,
}

/// Lock-free fast-path flag so local/offline canvases incur zero mutex overhead
/// and zero allocations per frame when no remote peers are present.
static HAS_ACTIVE_PEERS: AtomicBool = AtomicBool::new(false);

static CANVAS_PRESENCE: Mutex<CanvasPresenceSnapshot> = Mutex::new(CanvasPresenceSnapshot {
    local_session_id: String::new(),
    peers: Vec::new(),
});

/// Publish the active cooperative room's peer presence list for canvas overlays.
pub fn sync_canvas_presence(local_session_id: String, peers: Vec<CollabPresence>) {
    let has_remote = peers.iter().any(|p| p.session_id != local_session_id);
    let mut guard = CANVAS_PRESENCE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    guard.local_session_id = local_session_id;
    guard.peers = peers;
    HAS_ACTIVE_PEERS.store(has_remote, Ordering::Release);
}

/// Clear all active canvas peer presence overlays (e.g. on Leave Room or close).
pub fn clear_canvas_presence() {
    HAS_ACTIVE_PEERS.store(false, Ordering::Release);
    let mut guard = CANVAS_PRESENCE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    guard.local_session_id.clear();
    guard.peers.clear();
}

/// Human-readable badge label for a cooperative editing role.
pub fn role_badge_label(role: CollabRole) -> &'static str {
    match role {
        CollabRole::Owner => "Owner",
        CollabRole::Editor => "Editor",
        CollabRole::Viewer => "Viewer",
    }
}

/// Paint active remote peer cursors, selection halos, and soft-lock badges for
/// `active_workspace` (`"schematic"`, `"layout"`, or `"floorplan"`).
///
/// Zero-overhead invariant: when no remote peers are connected, returns `0`
/// immediately without locking or allocating.
pub fn paint_active_workspace_presence(
    painter: &Painter,
    active_workspace: &str,
    world_nm_to_screen: impl Fn([i64; 2]) -> Option<Pos2>,
    item_rect_screen: impl Fn(&str) -> Option<Rect>,
) -> usize {
    if !HAS_ACTIVE_PEERS.load(Ordering::Acquire) {
        return 0;
    }
    let snapshot = CANVAS_PRESENCE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if snapshot.peers.is_empty() {
        return 0;
    }
    let painted = snapshot
        .peers
        .iter()
        .filter(|p| {
            p.session_id != snapshot.local_session_id
                && p.workspace.as_deref() == Some(active_workspace)
        })
        .count();
    if painted == 0 {
        return 0;
    }
    paint_workspace_presence(
        painter,
        active_workspace,
        &snapshot.peers,
        &snapshot.local_session_id,
        world_nm_to_screen,
        item_rect_screen,
    );
    painted
}

/// Deterministic, theme-aware accent colour for one peer session.
pub fn peer_color(session_id: &str) -> Color32 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in session_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let idx = (hash as usize) % PEER_COLORS.len();
    let (dark_rgb, light_rgb) = PEER_COLORS[idx];
    let [r, g, b] = if theme::is_dark() {
        dark_rgb
    } else {
        light_rgb
    };
    Color32::from_rgb(r, g, b)
}

/// Format a peer's `@handle` pill text cleanly, stripping control characters
/// and falling back to `"@peer"` when blank.
pub fn peer_handle(display_name: &str) -> String {
    let cleaned: String = display_name.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return "@peer".into();
    }
    let bare = trimmed.trim_start_matches('@');
    if bare.is_empty() {
        "@peer".into()
    } else {
        format!("@{bare}")
    }
}

/// Paint one peer's live cursor pointer and `@handle` pill at `screen_pos`.
pub fn paint_peer_cursor(painter: &Painter, screen_pos: Pos2, peer: &CollabPresence) {
    let accent = peer_color(&peer.session_id);
    let outline = if theme::is_dark() {
        Color32::from_rgba_unmultiplied(16, 18, 22, 220)
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 235)
    };

    // Crisp cursor arrow triangle anchored at `screen_pos`.
    let arrow = vec![
        screen_pos,
        screen_pos + Vec2::new(0.0, 14.0),
        screen_pos + Vec2::new(4.0, 10.5),
        screen_pos + Vec2::new(10.5, 10.5),
    ];
    painter.add(Shape::convex_polygon(
        arrow,
        accent,
        Stroke::new(1.25, outline),
    ));

    // Subtle `@handle` pill offset slightly down-right from the pointer tip.
    let label = peer_handle(&peer.display_name);
    let font = FontId::proportional(11.0);
    let text_color = Color32::WHITE;
    let galley = painter.layout_no_wrap(label, font, text_color);
    let pad = Vec2::new(6.0, 2.5);
    let pill_min = screen_pos + Vec2::new(10.0, 11.0);
    let pill_rect = Rect::from_min_size(pill_min, galley.size() + pad * 2.0);
    painter.rect_filled(pill_rect, CornerRadius::same(6), accent);
    painter.rect_stroke(
        pill_rect,
        CornerRadius::same(6),
        Stroke::new(1.0, outline),
        StrokeKind::Outside,
    );
    painter.galley(pill_min + pad, galley, text_color);
}

/// Paint a subtle peer selection halo around `screen_rect` with a small
/// `@handle` corner tag.
pub fn paint_selection_halo(painter: &Painter, screen_rect: Rect, peer: &CollabPresence) {
    let accent = peer_color(&peer.session_id);
    let expanded = screen_rect.expand(3.0);
    let fill = accent.gamma_multiply(0.10);
    let radius = CornerRadius::same(4);
    painter.rect_filled(expanded, radius, fill);
    painter.rect_stroke(
        expanded,
        radius,
        Stroke::new(1.5, accent.gamma_multiply(0.85)),
        StrokeKind::Outside,
    );

    let handle = peer_handle(&peer.display_name);
    let font = FontId::proportional(10.0);
    let galley = painter.layout_no_wrap(handle, font, Color32::WHITE);
    let pad = Vec2::new(4.0, 1.5);
    let tag_size = galley.size() + pad * 2.0;
    let tag_min = Pos2::new(expanded.left(), expanded.top() - tag_size.y - 2.0);
    let tag_rect = Rect::from_min_size(tag_min, tag_size);
    painter.rect_filled(tag_rect, CornerRadius::same(4), accent);
    painter.galley(tag_min + pad, galley, Color32::WHITE);
}

/// Paint an advisory soft-lock badge (`"Editing: @handle"`) above an item
/// currently held by a peer.
pub fn paint_soft_lock_badge(painter: &Painter, anchor: Pos2, lock: &SoftLock) {
    let accent = peer_color(&lock.session_id);
    let text = format!("Editing: {}", peer_handle(&lock.display_name));
    let font = FontId::proportional(10.5);
    let bg = if theme::is_dark() {
        Color32::from_rgba_unmultiplied(24, 26, 32, 232)
    } else {
        Color32::from_rgba_unmultiplied(250, 250, 252, 238)
    };
    let fg = if theme::is_dark() {
        Color32::from_rgb(236, 238, 244)
    } else {
        Color32::from_rgb(28, 30, 36)
    };
    let galley = painter.layout_no_wrap(text, font, fg);
    let pad = Vec2::new(6.0, 2.5);
    let dot_space = 10.0;
    let size = Vec2::new(
        galley.size().x + pad.x * 2.0 + dot_space,
        galley.size().y + pad.y * 2.0,
    );
    let rect = Rect::from_min_size(Pos2::new(anchor.x, anchor.y - size.y - 4.0), size);

    painter.rect_filled(rect, CornerRadius::same(6), bg);
    painter.rect_stroke(
        rect,
        CornerRadius::same(6),
        Stroke::new(1.0, accent),
        StrokeKind::Outside,
    );
    let dot_center = Pos2::new(rect.left() + pad.x + 3.5, rect.center().y);
    painter.circle_filled(dot_center, 3.0, accent);
    painter.galley(
        Pos2::new(rect.left() + pad.x + dot_space, rect.top() + pad.y),
        galley,
        fg,
    );
}

/// Paint all remote peer presence overlays (selection halos, advisory soft
/// locks, and live cursors) for `active_workspace` (`"schematic"`, `"layout"`,
/// or `"floorplan"`).
pub fn paint_workspace_presence(
    painter: &Painter,
    active_workspace: &str,
    peers: &[CollabPresence],
    local_session_id: &str,
    world_nm_to_screen: impl Fn([i64; 2]) -> Option<Pos2>,
    item_rect_screen: impl Fn(&str) -> Option<Rect>,
) {
    for peer in peers {
        if peer.session_id == local_session_id {
            continue;
        }
        if peer.workspace.as_deref() != Some(active_workspace) {
            continue;
        }
        for item_id in &peer.selection {
            if let Some(rect) = item_rect_screen(item_id) {
                paint_selection_halo(painter, rect, peer);
                if peer.role.can_edit() {
                    let lock = SoftLock {
                        session_id: peer.session_id.clone(),
                        display_name: peer.display_name.clone(),
                        item_id: item_id.clone(),
                    };
                    paint_soft_lock_badge(
                        painter,
                        Pos2::new(rect.right() - 80.0, rect.top()),
                        &lock,
                    );
                }
            }
        }
        if let Some(cursor_nm) = peer.cursor_nm
            && let Some(screen_pos) = world_nm_to_screen(cursor_nm)
        {
            paint_peer_cursor(painter, screen_pos, peer);
        }
    }
}

/// Render the compact live-session header pill when a cooperative session is
/// active. Returns `true` if the user clicked the pill.
///
/// Offline-first invariant: renders nothing and returns `false` for
/// [`LiveSessionStatus::Offline`].
#[cfg_attr(not(test), allow(dead_code))]
pub fn show_session_pill(ui: &mut Ui, status: &LiveSessionStatus) -> bool {
    show_session_pill_response(ui, status).is_some_and(|r| r.clicked())
}

/// Render the compact live-session header pill and return its [`Response`]
/// (`None` when [`LiveSessionStatus::Offline`]).
pub fn show_session_pill_response(ui: &mut Ui, status: &LiveSessionStatus) -> Option<Response> {
    let (dot_color, text) = match status {
        LiveSessionStatus::Offline => return None,
        LiveSessionStatus::Connected {
            role,
            peer_count,
            pending_ops,
            ..
        } => {
            let dot = if *pending_ops > 0 {
                Color32::from_rgb(236, 174, 62)
            } else {
                Color32::from_rgb(74, 198, 126)
            };
            let badge = role_badge_label(*role);
            let count = (*peer_count).max(1);
            let label = if *pending_ops > 0 {
                format!("Live · {badge} · {count} · syncing")
            } else {
                format!("Live · {badge} · {count}")
            };
            (dot, label)
        }
        LiveSessionStatus::Reconnecting { pending_ops, .. } => {
            let label = if *pending_ops > 0 {
                format!("Reconnecting ({pending_ops} queued)")
            } else {
                "Reconnecting".into()
            };
            (Color32::from_rgb(236, 174, 62), label)
        }
        LiveSessionStatus::PlanNotice { message } => {
            let short = if message.len() > 64 {
                "Team plan required for live editing"
            } else {
                message.as_str()
            };
            (Color32::from_rgb(132, 146, 170), short.to_owned())
        }
    };

    let bg = if theme::is_dark() {
        Color32::from_rgba_unmultiplied(36, 40, 48, 220)
    } else {
        Color32::from_rgba_unmultiplied(238, 241, 246, 235)
    };
    let border = if theme::is_dark() {
        Color32::from_rgba_unmultiplied(92, 102, 118, 120)
    } else {
        Color32::from_rgba_unmultiplied(178, 186, 200, 160)
    };
    let fg = if theme::is_dark() {
        Color32::from_rgb(232, 236, 242)
    } else {
        Color32::from_rgb(30, 34, 42)
    };

    let font = FontId::proportional(11.5);
    let galley = ui.painter().layout_no_wrap(text.clone(), font, fg);
    let pad = Vec2::new(8.0, 4.0);
    let dot_w = 12.0;
    let desired = Vec2::new(
        galley.size().x + pad.x * 2.0 + dot_w,
        galley.size().y + pad.y * 2.0,
    );
    let (rect, response) = ui.allocate_exact_size(desired, egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(10), bg);
        p.rect_stroke(
            rect,
            CornerRadius::same(10),
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        p.circle_filled(
            Pos2::new(rect.left() + pad.x + 3.5, rect.center().y),
            3.5,
            dot_color,
        );
        p.galley(
            Pos2::new(rect.left() + pad.x + dot_w, rect.top() + pad.y),
            galley,
            fg,
        );
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &text));
    Some(response)
}

/// Top-bar collaborator presence pill bar and interactive room popover.
///
/// Offline-first invariant: renders nothing and returns
/// [`TopBarCollabAction::None`] when `status` is [`LiveSessionStatus::Offline`].
pub fn show_top_bar_presence(
    ui: &mut Ui,
    status: &LiveSessionStatus,
    peers: &[CollabPresence],
    local_session_id: &str,
    invite_link: Option<&str>,
) -> TopBarCollabAction {
    let Some(pill_resp) = show_session_pill_response(ui, status) else {
        return TopBarCollabAction::None;
    };

    // Compact peer initial dots beside the pill when remote peers are present.
    let remote_peers: Vec<&CollabPresence> = peers
        .iter()
        .filter(|p| p.session_id != local_session_id)
        .collect();
    if !remote_peers.is_empty() {
        let shown = remote_peers.len().min(4);
        let overflow = remote_peers.len().saturating_sub(shown);
        for peer in &remote_peers[..shown] {
            let accent = peer_color(&peer.session_id);
            let initial = peer
                .display_name
                .trim()
                .trim_start_matches('@')
                .chars()
                .next()
                .unwrap_or('P')
                .to_ascii_uppercase()
                .to_string();
            let (dot_rect, dot_resp) =
                ui.allocate_exact_size(vec2(20.0, 20.0), egui::Sense::hover());
            if ui.is_rect_visible(dot_rect) {
                let p = ui.painter();
                p.circle_filled(dot_rect.center(), 9.0, accent);
                p.text(
                    dot_rect.center(),
                    Align2::CENTER_CENTER,
                    initial,
                    FontId::proportional(10.5),
                    Color32::WHITE,
                );
            }
            let tip = format!(
                "{} · {}",
                peer_handle(&peer.display_name),
                role_badge_label(peer.role)
            );
            dot_resp.on_hover_text(tip);
        }
        if overflow > 0 {
            let label = format!("+{overflow}");
            let (rect, _) = ui.allocate_exact_size(vec2(24.0, 20.0), egui::Sense::hover());
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                label,
                FontId::proportional(10.5),
                Color32::from_rgb(210, 216, 226),
            );
        }
    }

    let mut action = TopBarCollabAction::None;
    Container::new(ui.ctx(), Surface::Popup)
        .menu(&pill_resp)
        .align(egui::RectAlign::BOTTOM_END)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            crate::kit::form(ui, |ui| {
                ui.set_width(270.0);
                match status {
                    LiveSessionStatus::Connected {
                        room_id,
                        role,
                        peer_count,
                        pending_ops,
                        server_seq,
                    } => {
                        crate::kit::value_row(ui, "Room", room_id);
                        crate::kit::value_row(ui, "Role", role_badge_label(*role));
                        let sync_text = if *pending_ops > 0 {
                            format!(
                                "{} peers · seq {server_seq} ({pending_ops} queued)",
                                (*peer_count).max(1)
                            )
                        } else {
                            format!("{} peers · seq {server_seq}", (*peer_count).max(1))
                        };
                        crate::kit::value_row(ui, "Status", &sync_text);
                    }
                    LiveSessionStatus::Reconnecting {
                        last_server_seq,
                        pending_ops,
                    } => {
                        crate::kit::value_row(
                            ui,
                            "Status",
                            &format!(
                                "Reconnecting from seq {last_server_seq} ({pending_ops} queued)"
                            ),
                        );
                    }
                    LiveSessionStatus::PlanNotice { message } => {
                        crate::kit::note(ui, message);
                    }
                    LiveSessionStatus::Offline => {}
                }

                if !peers.is_empty() {
                    crate::kit::note(ui, "Connected peers");
                    for peer in peers {
                        let accent = peer_color(&peer.session_id);
                        let is_me = peer.session_id == local_session_id;
                        let ws = peer.workspace.as_deref().unwrap_or("active");
                        let who = if is_me {
                            format!("{} (you)", peer_handle(&peer.display_name))
                        } else {
                            peer_handle(&peer.display_name)
                        };
                        let detail = format!("{} · {ws}", role_badge_label(peer.role));
                        ui.horizontal(|ui| {
                            let (dot, _) =
                                ui.allocate_exact_size(vec2(10.0, 14.0), egui::Sense::hover());
                            ui.painter().circle_filled(
                                pos2(dot.center().x, dot.center().y),
                                3.5,
                                accent,
                            );
                            ui.label(who);
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    crate::kit::note(ui, &detail);
                                },
                            );
                        });
                    }
                }

                crate::kit::actions(ui, |ui| {
                    if ui_kit::button(
                        ui,
                        "Copy Invite Link",
                        Button::Enabled(invite_link.is_some()),
                    )
                    .clicked()
                    {
                        action = TopBarCollabAction::CopyInviteLink;
                    }
                    if ui_kit::button(ui, "Leave Room", Button::Normal).clicked() {
                        action = TopBarCollabAction::LeaveRoom;
                    }
                    if ui_kit::button(ui, "Co-op Room…", Button::Small).clicked() {
                        action = TopBarCollabAction::OpenRoomPanel;
                    }
                });
            });
        });

    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_handle_and_color_are_clean_and_deterministic() {
        assert_eq!(peer_handle("alice"), "@alice");
        assert_eq!(peer_handle("@bob"), "@bob");
        assert_eq!(peer_handle("  \n\t "), "@peer");
        assert_eq!(peer_handle("carol\x07"), "@carol");
        assert_eq!(peer_color("sess-1"), peer_color("sess-1"));
    }

    #[test]
    fn offline_session_pill_renders_nothing_and_presence_paints_cleanly() {
        let ctx = egui::Context::default();
        let peer = CollabPresence {
            session_id: "sess-2".into(),
            display_name: "bob".into(),
            role: CollabRole::Editor,
            workspace: Some("layout".into()),
            cursor_nm: Some([12_000_000, 8_000_000]),
            selection: vec!["R1".into()],
            updated_at: 100,
            e2ee_epoch: None,
            ciphertext_b64: None,
        };
        let status_live = LiveSessionStatus::Connected {
            room_id: "room-1".into(),
            role: CollabRole::Owner,
            peer_count: 2,
            pending_ops: 0,
            server_seq: 12,
        };

        let mut offline_clicked = true;
        let mut offline_width = -1.0f32;
        let mut live_width = 0.0f32;

        let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            let before = ui.cursor().left();
            offline_clicked = show_session_pill(ui, &LiveSessionStatus::Offline);
            offline_width = ui.cursor().left() - before;

            let resp = ui.horizontal(|ui| {
                let _ = show_session_pill(ui, &status_live);
            });
            live_width = resp.response.rect.width();

            paint_workspace_presence(
                ui.painter(),
                "layout",
                std::slice::from_ref(&peer),
                "sess-1",
                |_| Some(Pos2::new(120.0, 80.0)),
                |_| {
                    Some(Rect::from_min_size(
                        Pos2::new(60.0, 60.0),
                        Vec2::new(40.0, 24.0),
                    ))
                },
            );
        });

        assert!(!offline_clicked);
        assert_eq!(offline_width, 0.0);
        assert!(live_width > 20.0);
    }

    #[test]
    fn active_canvas_presence_draws_peers_and_zero_shapes_when_empty() {
        let ctx = egui::Context::default();
        // 1. Offline / empty peer list must produce zero draw shapes and return 0.
        clear_canvas_presence();
        let mut painted_empty = 99usize;
        let out_empty = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            painted_empty = paint_active_workspace_presence(
                ui.painter(),
                "layout",
                |_| Some(Pos2::new(100.0, 80.0)),
                |_| {
                    Some(Rect::from_min_size(
                        Pos2::new(40.0, 40.0),
                        Vec2::new(32.0, 20.0),
                    ))
                },
            );
        });
        assert_eq!(painted_empty, 0);
        assert!(
            out_empty.shapes.is_empty(),
            "empty peer presence must incur zero draw shapes"
        );

        // 2. When a remote peer is present on "layout", cursors + halos paint cleanly;
        //    on "schematic" (different workspace), zero shapes paint.
        let peer = CollabPresence {
            session_id: "peer-remote".into(),
            display_name: "alice".into(),
            role: CollabRole::Editor,
            workspace: Some("layout".into()),
            cursor_nm: Some([10_000_000, 12_000_000]),
            selection: vec!["U1".into()],
            updated_at: 200,
            e2ee_epoch: None,
            ciphertext_b64: None,
        };
        sync_canvas_presence("local-me".into(), vec![peer]);

        let mut painted_layout = 0usize;
        let out_layout = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            painted_layout = paint_active_workspace_presence(
                ui.painter(),
                "layout",
                |_| Some(Pos2::new(140.0, 90.0)),
                |id| {
                    (id == "U1")
                        .then(|| Rect::from_min_size(Pos2::new(60.0, 60.0), Vec2::new(42.0, 28.0)))
                },
            );
        });
        assert_eq!(painted_layout, 1);
        assert!(
            !out_layout.shapes.is_empty(),
            "remote peer cursor and selection halo must paint shapes"
        );

        let mut painted_sch = 99usize;
        let out_sch = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            painted_sch = paint_active_workspace_presence(
                ui.painter(),
                "schematic",
                |_| Some(Pos2::new(140.0, 90.0)),
                |_| {
                    Some(Rect::from_min_size(
                        Pos2::new(60.0, 60.0),
                        Vec2::new(42.0, 28.0),
                    ))
                },
            );
        });
        assert_eq!(painted_sch, 0);
        assert!(out_sch.shapes.is_empty());

        // Clean up global snapshot so sibling tests start offline.
        clear_canvas_presence();
    }

    #[test]
    fn top_bar_presence_is_silent_offline_and_shows_role_when_connected() {
        let ctx = egui::Context::default();
        let mut offline_width = -1.0f32;
        let mut offline_action = TopBarCollabAction::LeaveRoom;
        let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            let before = ui.cursor().left();
            offline_action = show_top_bar_presence(ui, &LiveSessionStatus::Offline, &[], "", None);
            offline_width = ui.cursor().left() - before;
        });
        assert_eq!(offline_action, TopBarCollabAction::None);
        assert_eq!(offline_width, 0.0);

        let peer = CollabPresence {
            session_id: "sess-bob".into(),
            display_name: "bob".into(),
            role: CollabRole::Viewer,
            workspace: Some("schematic".into()),
            cursor_nm: None,
            selection: vec![],
            updated_at: 10,
            e2ee_epoch: None,
            ciphertext_b64: None,
        };
        let status = LiveSessionStatus::Connected {
            room_id: "room-42".into(),
            role: CollabRole::Owner,
            peer_count: 2,
            pending_ops: 0,
            server_seq: 5,
        };
        let mut live_width = 0.0f32;
        let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            let resp = ui.horizontal(|ui| {
                let _ = show_top_bar_presence(
                    ui,
                    &status,
                    std::slice::from_ref(&peer),
                    "sess-me",
                    Some("sparksmith://open/project/acme/board?room=room-42"),
                );
            });
            live_width = resp.response.rect.width();
        });
        assert!(live_width > 40.0);
    }
}
