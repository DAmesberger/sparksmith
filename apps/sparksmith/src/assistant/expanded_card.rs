//! Reusable "Expand to Window" (`⤢`) host for rich chat cards.
//!
//! Stored directly on [`super::Assistant`] (never a process-global static) so
//! any multi-option or review card in the narrow chat sidebar can pop out into
//! a spacious, centered, resizable [`sparksmith_ui::ui_kit::Window`] rendering
//! the exact same live card state. Submitting, applying, skipping, pressing
//! `Esc`, or clicking Close returns smoothly to the chat transcript.
use super::conversation::{AnchorKind, Conversation, Item};
use super::{Action, questions};
use sparksmith_ui::chat_cards::{self, CardVariant, FooterButton};
use sparksmith_ui::mission_cards;
use sparksmith_ui::ui_kit;

/// Default width of an expanded chat card window (points), inside the
/// `720–920 px` spacious comparison range and clamped to the viewport.
pub const DEFAULT_WIDTH: f32 = 840.0;
/// Minimum resizable width of an expanded chat card window (points).
pub const MIN_WIDTH: f32 = 560.0;
/// Maximum resizable width of an expanded chat card window (points).
pub const MAX_WIDTH: f32 = 1040.0;

/// Stable identity of a rich chat card currently popped out into a spacious
/// desktop [`ui_kit::Window`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExpandedCardId {
    /// Model question / guided part-selection card (`assist.ask`), keyed by card id.
    Question(String),
    /// 3-option scored `L5` placement picker card, keyed by card id.
    PlacementPicker(u64),
    /// Mechanical anchor lock checkpoint card, keyed by card id.
    AnchorLock(u64),
    /// Live autoroute diagnostics & repair card, keyed by card id.
    AutorouteRepair(u64),
}

/// Host state for whichever chat card (if any) is currently expanded into a
/// spacious desktop window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExpandedCardHost {
    active: Option<ExpandedCardId>,
}

impl ExpandedCardHost {
    /// Pop `id` out into the spacious desktop window.
    pub fn open(&mut self, id: ExpandedCardId) {
        self.active = Some(id);
    }

    /// Close the expanded window and return smoothly to the inline chat card.
    pub fn close(&mut self) {
        self.active = None;
    }

    /// Currently expanded card id, if any.
    pub fn active(&self) -> Option<&ExpandedCardId> {
        self.active.as_ref()
    }

    /// Whether any chat card is currently expanded.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_open(&self) -> bool {
        self.active.is_some()
    }
}

/// Compact inline placeholder shown in the narrow chat sidebar while a card is
/// popped out into the expanded window (avoids duplicate controls and keyboard
/// focus stealing). Returns `true` when the person clicks "Return to chat".
pub fn inline_placeholder(ui: &mut egui::Ui, title: &str) -> bool {
    chat_cards::card_with_variant(ui, CardVariant::Running, title, "Expanded", |ui| {
        chat_cards::note(ui, "Open in expanded window.");
        chat_cards::footer(ui, &[FooterButton::new("Return to chat")]) == Some(0)
    })
}

/// Render the expanded card window if one is open, mutating the exact live card
/// state inside `conversation.items` and returning any emitted [`Action`]s.
pub fn show_window(
    host: &mut ExpandedCardHost,
    ctx: &egui::Context,
    conversation: &mut Conversation,
    asking_card: Option<&str>,
    placement_hovered: &mut Option<(u64, usize)>,
) -> Vec<Action> {
    let Some(target) = host.active().cloned() else {
        return Vec::new();
    };

    let mut actions = Vec::new();
    let mut should_close = false;

    match target {
        ExpandedCardId::Question(ref card_id) => {
            let Some(card) = conversation.items.iter_mut().find_map(|item| match item {
                Item::Question(q) if q.card == *card_id && q.answer.is_none() => Some(q),
                _ => None,
            }) else {
                host.close();
                return actions;
            };
            let active = asking_card == Some(card.card.as_str());
            let title = card.title.clone();
            let id = egui::Id::unique(("expanded-chat-card-question", &card.card));
            let closed = ui_kit::Window::new(id, "component", &title)
                .resizable_width(DEFAULT_WIDTH, MIN_WIDTH, MAX_WIDTH)
                .show_body(ctx, |ui| {
                    if let Some(choice) = questions::show_expanded_body(ui, card, active) {
                        actions.push(Action::Question {
                            card: card.card.clone(),
                            choice,
                        });
                        should_close = true;
                    }
                });
            if closed {
                should_close = true;
            }
        }
        ExpandedCardId::PlacementPicker(card_id) => {
            let Some(card) = conversation.items.iter_mut().find_map(|item| match item {
                Item::PlacementPicker(c) if c.id == card_id && c.status_note.is_none() => Some(c),
                _ => None,
            }) else {
                host.close();
                return actions;
            };
            let title = card.title.clone();
            let id = egui::Id::unique(("expanded-chat-card-placement", card.id));
            let closed = ui_kit::Window::new(id, "inspect", &title)
                .resizable_width(DEFAULT_WIDTH, MIN_WIDTH, MAX_WIDTH)
                .show_body(ctx, |ui| {
                    let options: Vec<mission_cards::PlacementOptionView<'_>> = card
                        .options
                        .iter()
                        .map(|opt| mission_cards::PlacementOptionView {
                            label: &opt.label,
                            title: &opt.title,
                            hpwl_mm: opt.hpwl_mm,
                            airwire_crossings: opt.airwire_crossings,
                            routability_pct: opt.routability_pct,
                            plan_notes_short: opt.plan_notes_short,
                            plan_notes_label: &opt.plan_notes_label,
                            rationale: &opt.rationale,
                            recommended: opt.recommended,
                        })
                        .collect();
                    let view = mission_cards::PlacementPickerView {
                        title: &card.title,
                        summary: &card.summary,
                        options: &options,
                        status_note: card.status_note.as_deref(),
                    };
                    let (choice, hovered) = mission_cards::placement_picker_body(ui, &view, true);
                    if let Some(opt_idx) = hovered {
                        *placement_hovered = Some((card.id, opt_idx));
                    }
                    if let Some(mission_cards::PlacementPickerAction::Apply(option_index)) = choice
                    {
                        actions.push(Action::MissionPlacementApply {
                            card_id: card.id,
                            option_index,
                        });
                        should_close = true;
                    }
                });
            if closed {
                should_close = true;
            }
        }
        ExpandedCardId::AnchorLock(card_id) => {
            let Some(card) = conversation.items.iter_mut().find_map(|item| match item {
                Item::AnchorLock(c) if c.id == card_id && c.status_note.is_none() => Some(c),
                _ => None,
            }) else {
                host.close();
                return actions;
            };
            let title = card.title.clone();
            let win_id = egui::Id::unique(("expanded-chat-card-anchor-lock", card.id));
            let body_id = egui::Id::unique(("expanded-mission-anchor-lock", card.id));
            let closed = ui_kit::Window::new(win_id, "list", &title)
                .resizable_width(DEFAULT_WIDTH, MIN_WIDTH, MAX_WIDTH)
                .show_body(ctx, |ui| {
                    let rows: Vec<mission_cards::AnchorRow<'_>> = card
                        .anchors
                        .iter()
                        .map(|a| mission_cards::AnchorRow {
                            id: &a.id,
                            label: &a.label,
                            kind: match a.kind {
                                AnchorKind::Connector => mission_cards::AnchorKind::Connector,
                                AnchorKind::MountingHole => mission_cards::AnchorKind::MountingHole,
                                AnchorKind::BoardEdge => mission_cards::AnchorKind::BoardEdge,
                                AnchorKind::Keepout => mission_cards::AnchorKind::Keepout,
                            },
                            detail: &a.detail,
                            already_locked: a.already_locked,
                        })
                        .collect();
                    let view = mission_cards::AnchorLockView {
                        title: &card.title,
                        summary: &card.summary,
                        anchors: &rows,
                        status_note: card.status_note.as_deref(),
                    };
                    match mission_cards::anchor_lock_body(
                        ui,
                        body_id,
                        &view,
                        &mut card.selected,
                        true,
                        true,
                    ) {
                        Some(mission_cards::AnchorLockAction::LockSelected) => {
                            let refdes = card
                                .anchors
                                .iter()
                                .filter(|a| card.selected.contains(&a.id))
                                .filter_map(|a| a.refdes.clone())
                                .collect();
                            let edge_ids = card
                                .anchors
                                .iter()
                                .filter(|a| card.selected.contains(&a.id))
                                .filter_map(|a| a.edge_id)
                                .collect();
                            actions.push(Action::MissionAnchorLock {
                                card_id: card.id,
                                refdes,
                                edge_ids,
                                skip: false,
                            });
                            should_close = true;
                        }
                        Some(mission_cards::AnchorLockAction::Skip) => {
                            actions.push(Action::MissionAnchorLock {
                                card_id: card.id,
                                refdes: Vec::new(),
                                edge_ids: Vec::new(),
                                skip: true,
                            });
                            should_close = true;
                        }
                        None => {}
                    }
                });
            if closed {
                should_close = true;
            }
        }
        ExpandedCardId::AutorouteRepair(card_id) => {
            let stuck_blocked = if conversation.locked_sovereign {
                Some("Disabled: Hub project is locked to EU Sovereign / NDA mode.")
            } else if conversation.ai_privacy_mode
                == sparksmith_assist::model::AiPrivacyMode::EuSovereign
            {
                Some("Disabled while EU Sovereign privacy mode is active.")
            } else {
                None
            };
            let Some(card) = conversation.items.iter_mut().find_map(|item| match item {
                Item::AutorouteRepair(c) if c.id == card_id && c.status_note.is_none() => Some(c),
                _ => None,
            }) else {
                host.close();
                return actions;
            };
            let title = card.title.clone();
            let id = egui::Id::unique(("expanded-chat-card-autoroute", card.id));
            let closed = ui_kit::Window::new(id, "inspect", &title)
                .resizable_width(DEFAULT_WIDTH, MIN_WIDTH, MAX_WIDTH)
                .show_body(ctx, |ui| {
                    let cores: Vec<mission_cards::ConflictCoreRow<'_>> = card
                        .conflict_cores
                        .iter()
                        .map(|c| mission_cards::ConflictCoreRow {
                            id: &c.id,
                            nets: &c.nets,
                            region: &c.region,
                            detail: &c.detail,
                        })
                        .collect();
                    let view = mission_cards::AutorouteRepairView {
                        title: &card.title,
                        open_nets: card.open_nets,
                        portal_overflows: card.portal_overflows,
                        return_path_breaks: card.return_path_breaks,
                        drc_errors: card.drc_errors,
                        conflict_cores: &cores,
                        repair_summary: card.repair_summary.as_deref(),
                        can_apply_repair: card.proposal_id.is_some()
                            || card.repair_summary.is_some(),
                        report_stuck_route_blocked: stuck_blocked,
                        status_note: card.status_note.as_deref(),
                    };
                    match mission_cards::autoroute_repair_body(ui, &view, true, true) {
                        Some(mission_cards::AutorouteRepairAction::SuggestFixes) => {
                            actions.push(Action::MissionAutorouteSuggest { card_id: card.id });
                            should_close = true;
                        }
                        Some(mission_cards::AutorouteRepairAction::ApplyRepair) => {
                            actions.push(Action::MissionAutorouteApplyRepair {
                                card_id: card.id,
                                proposal_id: card.proposal_id,
                            });
                            should_close = true;
                        }
                        Some(mission_cards::AutorouteRepairAction::ReportStuckRoute) => {
                            actions.push(Action::MissionAutorouteReportStuck);
                            should_close = true;
                        }
                        None => {}
                    }
                });
            if closed {
                should_close = true;
            }
        }
    }

    if should_close {
        host.close();
    }
    actions
}
