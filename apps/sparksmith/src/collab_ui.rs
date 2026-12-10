//! Cooperative editing presence overlays and live-session header indicator.
//!
//! Designed to mount into the Schematic, Layout, and Floorplan canvases with
//! zero conflicts and strict offline-first silence: when
//! [`LiveSessionStatus::Offline`] is active, nothing is painted and no
//! paywall or account prompt is ever shown.
use egui::{
    Color32, CornerRadius, FontId, Painter, Pos2, Rect, Shape, Stroke, StrokeKind, Ui, Vec2,
};
use sparksmith_core::collab::{CollabPresence, CollabRole};
use sparksmith_ui::theme;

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
    Reconnecting {
        last_server_seq: u64,
        pending_ops: usize,
    },
    /// Non-blocking Team-tier notice shown only after an explicit user click
    /// returned `collab.plan`.
    PlanNotice { message: String },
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
pub fn show_session_pill(ui: &mut Ui, status: &LiveSessionStatus) -> bool {
    let (dot_color, text) = match status {
        LiveSessionStatus::Offline => return false,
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
            let suffix = if *role == CollabRole::Viewer {
                " (Read-only)"
            } else {
                ""
            };
            let count = (*peer_count).max(1);
            let label = if *pending_ops > 0 {
                format!("Live{suffix} · {count} · syncing")
            } else {
                format!("Live{suffix} · {count}")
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
    let galley = ui.painter().layout_no_wrap(text, font, fg);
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
    response.clicked()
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
}
