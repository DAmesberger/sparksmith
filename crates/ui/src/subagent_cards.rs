//! Compact collapsible Subagent Group Card for parallel specialist fan-outs
//! (`spawn_agents`).
//!
//! Built strictly on [`crate::kit`], [`crate::severity`], and [`crate::tokens::Tokens`]
//! using pure borrowed view structs so it works identically offline, with BYO
//! models, local Ollama, or `ai.sparksmith.io`, with zero horizontal clipping
//! from narrow (`320px`) to wide (`480px+`) assistant widths.
use crate::chat_cards::{self, CardRowTone, CardVariant, ChipTone, StepState};
use crate::kit::{Button, button, disclosure_button, type_face};
use crate::tokens::Tokens;
use egui::{RichText, Ui, vec2};

/// Specialist role badge shown on a subagent row and collapsed header chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SubagentRoleTag {
    Coordinator,
    Research,
    PartAuthor,
    Review,
    LayoutSandbox,
    Summarize,
}

impl SubagentRoleTag {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Coordinator => "Coordinator",
            Self::Research => "Research",
            Self::PartAuthor => "Part Author",
            Self::Review => "Review",
            Self::LayoutSandbox => "Layout",
            Self::Summarize => "Summarize",
        }
    }
}

/// Isolation mode tag shown beside a subagent's role badge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SubagentIsolationTag {
    ReadOnly,
    BoardClone,
}

impl SubagentIsolationTag {
    pub const fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::BoardClone => "board_clone",
        }
    }
}

/// Execution state of one subagent task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SubagentTaskStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl SubagentTaskStatus {
    pub const fn is_done(self) -> bool {
        matches!(self, Self::Completed)
    }

    pub const fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }

    /// Map this subagent task status to the canonical [`StepState`].
    pub const fn step_state(self) -> StepState {
        match self {
            Self::Queued => StepState::Pending,
            Self::Running => StepState::Running,
            Self::Completed => StepState::Done,
            Self::Failed => StepState::Failed,
            Self::Cancelled => StepState::Skipped,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

impl From<SubagentTaskStatus> for StepState {
    fn from(status: SubagentTaskStatus) -> Self {
        status.step_state()
    }
}

/// Deterministic ERC/DRC scorecard displayed on `board_clone` subagent rows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SubagentScorecardView {
    pub erc_errors: u32,
    pub drc_errors: u32,
    pub unrouted_nets: u32,
    pub total_wire_length_mm: f64,
    pub via_count: u32,
    pub ops_count: u32,
    pub score: f64,
}

/// Borrowed view of one task inside [`SubagentGroupView`].
#[derive(Clone, Copy, Debug)]
pub struct SubagentTaskRowView<'a> {
    pub id: &'a str,
    pub role: SubagentRoleTag,
    pub isolation: SubagentIsolationTag,
    pub status: SubagentTaskStatus,
    pub turns_used: u32,
    pub summary: &'a str,
    pub scorecard: Option<SubagentScorecardView>,
    pub changeset_id: Option<&'a str>,
    pub is_winner: bool,
    pub applied: bool,
}

/// Borrowed view for [`subagent_group_card`].
#[derive(Clone, Copy, Debug)]
pub struct SubagentGroupView<'a> {
    pub group_id: &'a str,
    pub tasks: &'a [SubagentTaskRowView<'a>],
    pub expanded: bool,
    pub applied_note: Option<&'a str>,
}

/// User action emitted by [`subagent_group_card`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubagentGroupAction {
    ToggleExpanded,
    ApplyCandidate(String),
}

/// Render a sleek compact collapsible Subagent Group Card:
/// - Collapsed header: status dot, `"N parallel specialists · M/N done"`, role chips, and chevron.
/// - Expanded body: compact row per specialist with role badge, `read_only`/`board_clone` tag,
///   status dot, 1-line summary, deterministic ERC/DRC scorecard pills (when `board_clone`),
///   and 1-click **"Apply winning candidate"** CTA.
pub fn subagent_group_card(ui: &mut Ui, id: egui::Id, view: &SubagentGroupView<'_>) -> Option<SubagentGroupAction> {
    let t = Tokens::get();
    let mut action = None;

    let total = view.tasks.len();
    let done = view.tasks.iter().filter(|task| task.status.is_done()).count();
    let running = view.tasks.iter().any(|task| task.status.is_active());
    let has_warning = view.tasks.iter().any(|task| matches!(task.status, SubagentTaskStatus::Failed | SubagentTaskStatus::Cancelled));

    let group_state = if running {
        StepState::Running
    } else if has_warning {
        StepState::Check
    } else {
        StepState::Done
    };
    let variant = if running { CardVariant::Running } else { CardVariant::Decision };

    ui.push_id(id.with(view.group_id), |ui| {
        let _ = chat_cards::card_frame(ui, variant, |ui| {
            ui.spacing_mut().item_spacing.y = t.space_6;

            // Header row: status mark + headline + right-aligned unified disclosure chevron.
            let noun = if total == 1 { "parallel specialist" } else { "parallel specialists" };
            let headline = format!("{total} {noun} · {done}/{total} done");
            ui.horizontal(|ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.x = t.space_6;
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let toggle_tip = if view.expanded { "Collapse specialists" } else { "Expand specialists" };
                    if disclosure_button(ui, id.with(("toggle", view.group_id)), view.expanded, toggle_tip).clicked() {
                        action = Some(SubagentGroupAction::ToggleExpanded);
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let _ = chat_cards::render_step_mark_sized(ui, group_state, t.space_8);
                        ui.add(egui::Label::new(RichText::new(&headline).font(type_face::semibold(t.font_label)).color(t.form_ink)).truncate());
                    });
                });
            });

            // Role chips row (wraps cleanly even at 320px).
            if !view.tasks.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(t.space_4, t.space_4);
                    let mut seen_roles: Vec<SubagentRoleTag> = Vec::new();
                    for task in view.tasks {
                        if !seen_roles.contains(&task.role) {
                            seen_roles.push(task.role);
                        }
                    }
                    for role in seen_roles {
                        let count = view.tasks.iter().filter(|task| task.role == role).count();
                        let text = if count > 1 { format!("{} ×{count}", role.label()) } else { role.label().to_owned() };
                        let _ = chat_cards::chip(ui, &text, ChipTone::Muted);
                    }
                });
            }

            if let Some(note) = view.applied_note
                && !note.is_empty()
            {
                ui.add(egui::Label::new(RichText::new(note).size(t.font_small).color(t.form_success)).wrap());
            }

            // Expanded body: one compact row per task.
            if view.expanded {
                for task in view.tasks {
                    let row_tone = if task.is_winner { CardRowTone::Accent } else { CardRowTone::Neutral };
                    let _ = chat_cards::card_row(ui, row_tone, |ui| {
                        ui.spacing_mut().item_spacing.y = t.space_4;

                        // Task header: status mark + role badge + isolation tag + optional Winner + status.
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(t.space_4, t.space_2);
                            let _ = chat_cards::render_step_mark_sized(ui, task.status.step_state(), t.space_8);

                            let _ = chat_cards::chip(ui, task.role.label(), ChipTone::Accent);
                            let iso_tone = match task.isolation {
                                SubagentIsolationTag::ReadOnly => ChipTone::Muted,
                                SubagentIsolationTag::BoardClone => ChipTone::Neutral,
                            };
                            let _ = chat_cards::chip(ui, task.isolation.label(), iso_tone);
                            if task.is_winner {
                                let _ = chat_cards::chip(ui, "Winner", ChipTone::Success);
                            }
                            let meta = if task.turns_used > 0 {
                                format!("{} · {}t", task.status.label(), task.turns_used)
                            } else {
                                task.status.label().to_owned()
                            };
                            ui.add(egui::Label::new(RichText::new(meta).size(t.font_small).color(t.form_dim)));
                        });

                        // Compact 1-line summary (wrapped safely within card width, never clipped).
                        let summary_line = one_line_summary(task.summary, task.id);
                        ui.add(egui::Label::new(RichText::new(summary_line).size(t.font_small).color(t.form_ink)).wrap());

                        // Deterministic ERC/DRC scorecard pills for `board_clone` tasks.
                        if let Some(sc) = task.scorecard {
                            let ok_tone = |ok: bool| if ok { ChipTone::Success } else { ChipTone::Warning };
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = vec2(t.space_4, t.space_2);
                                let _ = chat_cards::metric_chip(ui, &sc.erc_errors.to_string(), "ERC", ok_tone(sc.erc_errors == 0));
                                let _ = chat_cards::metric_chip(ui, &sc.drc_errors.to_string(), "DRC", ok_tone(sc.drc_errors == 0));
                                let _ = chat_cards::metric_chip(ui, &sc.unrouted_nets.to_string(), "unrouted", ok_tone(sc.unrouted_nets == 0));
                                let tip = format!("Wire length: {:.2} mm · {} vias · {} ops", sc.total_wire_length_mm, sc.via_count, sc.ops_count);
                                let _ = chat_cards::metric_chip(ui, "score", &format!("{:.1}", sc.score), ChipTone::Neutral).on_hover_text(tip);
                            });
                        }

                        // 1-click Apply button for completed `board_clone` candidates with a changeset_id.
                        if task.isolation == SubagentIsolationTag::BoardClone
                            && task.status == SubagentTaskStatus::Completed
                            && let Some(cid) = task.changeset_id
                        {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                                if task.applied {
                                    let _ = button(ui, "Applied", Button::Enabled(false));
                                } else {
                                    let (btn_label, style) = if task.is_winner {
                                        ("Apply winning candidate", Button::Primary)
                                    } else {
                                        ("Apply candidate", Button::Small)
                                    };
                                    if button(ui, btn_label, style).clicked() {
                                        action = Some(SubagentGroupAction::ApplyCandidate(cid.to_owned()));
                                    }
                                }
                            });
                        }
                    });
                }
            }
        });
    });

    action
}

fn one_line_summary(summary: &str, fallback_id: &str) -> String {
    let first = summary.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or(fallback_id);
    let mut clipped: String = first.chars().take(140).collect();
    if first.chars().count() > 140 {
        clipped.push('\u{2026}');
    }
    clipped
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::accesskit::{NodeId, Role, TreeUpdate};
    use std::cell::Cell;
    use std::collections::HashMap;

    #[derive(Clone, Debug)]
    struct Node {
        role: Role,
        name: String,
        rect: egui::Rect,
        disabled: bool,
    }

    struct Harness {
        ctx: egui::Context,
        column: f32,
        time: f64,
        nodes: Vec<Node>,
        column_rect: egui::Rect,
    }

    impl Harness {
        fn new(column: f32) -> Self {
            let ctx = egui::Context::default();
            crate::fonts::setup_bundled_fonts(&ctx);
            let screen = egui::vec2(1280.0, 800.0);
            let column_rect = egui::Rect::from_min_max(egui::pos2(screen.x - column, 0.0), egui::pos2(screen.x, screen.y));
            Self { ctx, column, time: 0.0, nodes: Vec::new(), column_rect }
        }

        fn frame(&mut self, events: Vec<egui::Event>, draw: &mut dyn FnMut(&mut Ui)) {
            self.time += 0.25;
            self.ctx.enable_accesskit();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0))),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let inner_rect = self.column_rect.shrink(8.0);
            let mut out = crate::test_frame::run(&self.ctx, input, |ui| {
                ui.scope_builder(egui::UiBuilder::new().max_rect(inner_rect), |ui| draw(ui));
            });
            if let Some(update) = out.platform_output.accesskit_update.take() {
                self.nodes = collect_nodes(&update);
            }
        }

        fn settle(&mut self, draw: &mut dyn FnMut(&mut Ui)) {
            for _ in 0..3 {
                self.frame(vec![], draw);
            }
        }

        fn find(&self, role: Role, name: &str) -> Node {
            let found: Vec<&Node> = self.nodes.iter().filter(|n| n.role == role && n.name == name).collect();
            assert_eq!(found.len(), 1, "expected one {role:?} {name:?} at width {} in {:#?}", self.column, self.names());
            found[0].clone()
        }

        fn names(&self) -> Vec<(Role, String)> {
            self.nodes.iter().filter(|n| !n.name.is_empty()).map(|n| (n.role, n.name.clone())).collect()
        }

        fn click(&mut self, role: Role, name: &str, draw: &mut dyn FnMut(&mut Ui)) {
            let node = self.find(role, name);
            assert!(!node.disabled, "{name} is disabled");
            let at = node.rect.center();
            self.frame(
                vec![
                    egui::Event::PointerMoved(at),
                    egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
                ],
                draw,
            );
            self.frame(
                vec![
                    egui::Event::PointerMoved(at),
                    egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
                ],
                draw,
            );
        }

        fn assert_no_horizontal_clipping(&self) {
            let bounds = self.column_rect;
            for node in &self.nodes {
                if node.rect.width() <= 0.0 || node.rect.height() <= 0.0 {
                    continue;
                }
                assert!(
                    node.rect.left() >= bounds.left() - 1.0 && node.rect.right() <= bounds.right() + 1.0,
                    "node {:?} ({:?}) clipped outside column {:?} at width {}: rect={:?}",
                    node.name,
                    node.role,
                    bounds,
                    self.column,
                    node.rect
                );
            }
        }
    }

    fn collect_nodes(update: &TreeUpdate) -> Vec<Node> {
        let index: HashMap<NodeId, usize> = update.nodes.iter().enumerate().map(|(i, (id, _))| (*id, i)).collect();
        let own = |node: &egui::accesskit::Node| -> Option<String> {
            node.label().or_else(|| (node.role() == Role::Label).then(|| node.value()).flatten()).map(str::to_owned)
        };
        update
            .nodes
            .iter()
            .filter_map(|(_, node)| {
                let bounds = node.bounds()?;
                let rect = egui::Rect::from_min_max(egui::pos2(bounds.x0 as f32, bounds.y0 as f32), egui::pos2(bounds.x1 as f32, bounds.y1 as f32));
                let name = own(node)
                    .or_else(|| {
                        let names: Vec<String> =
                            node.labelled_by().iter().filter_map(|id| index.get(id)).filter_map(|i| own(&update.nodes[*i].1)).collect();
                        (!names.is_empty()).then(|| names.join(" "))
                    })
                    .unwrap_or_default();
                Some(Node { role: node.role(), name, rect, disabled: node.is_disabled() })
            })
            .collect()
    }

    fn sample_tasks() -> Vec<SubagentTaskRowView<'static>> {
        vec![
            SubagentTaskRowView {
                id: "research-1",
                role: SubagentRoleTag::Research,
                isolation: SubagentIsolationTag::ReadOnly,
                status: SubagentTaskStatus::Completed,
                turns_used: 3,
                summary: "Verified STM32H7 power decoupling and crystal load capacitance.",
                scorecard: None,
                changeset_id: None,
                is_winner: false,
                applied: false,
            },
            SubagentTaskRowView {
                id: "review-1",
                role: SubagentRoleTag::Review,
                isolation: SubagentIsolationTag::ReadOnly,
                status: SubagentTaskStatus::Completed,
                turns_used: 2,
                summary: "0 ERC errors across 14 nets; flagged 1 silkscreen overlap on R4.",
                scorecard: None,
                changeset_id: None,
                is_winner: false,
                applied: false,
            },
            SubagentTaskRowView {
                id: "layout-a",
                role: SubagentRoleTag::LayoutSandbox,
                isolation: SubagentIsolationTag::BoardClone,
                status: SubagentTaskStatus::Completed,
                turns_used: 5,
                summary: "Compact routing around U1 with clean ground return path.",
                scorecard: Some(SubagentScorecardView {
                    erc_errors: 0,
                    drc_errors: 0,
                    unrouted_nets: 0,
                    total_wire_length_mm: 42.5,
                    via_count: 4,
                    ops_count: 6,
                    score: 991.8,
                }),
                changeset_id: Some("cs-winner-001"),
                is_winner: true,
                applied: false,
            },
            SubagentTaskRowView {
                id: "layout-b",
                role: SubagentRoleTag::LayoutSandbox,
                isolation: SubagentIsolationTag::BoardClone,
                status: SubagentTaskStatus::Running,
                turns_used: 2,
                summary: "Exploring thermal spread variant...",
                scorecard: None,
                changeset_id: None,
                is_winner: false,
                applied: false,
            },
        ]
    }

    #[test]
    fn subagent_group_card_renders_collapsed_and_expanded_without_clipping_at_320_and_480() {
        let tasks = sample_tasks();
        for width in [320.0_f32, 480.0_f32] {
            let mut h = Harness::new(width);
            let expanded = Cell::new(false);
            let last_action: std::cell::RefCell<Option<SubagentGroupAction>> = std::cell::RefCell::new(None);

            let mut draw = |ui: &mut Ui| {
                let view = SubagentGroupView { group_id: "sg-demo", tasks: &tasks, expanded: expanded.get(), applied_note: None };
                if let Some(act) = subagent_group_card(ui, egui::Id::unique("test-sg"), &view) {
                    if act == SubagentGroupAction::ToggleExpanded {
                        expanded.set(!expanded.get());
                    }
                    *last_action.borrow_mut() = Some(act);
                }
            };

            // 1. Collapsed state: headline visible, zero horizontal clipping.
            h.settle(&mut draw);
            h.assert_no_horizontal_clipping();
            assert!(
                h.nodes.iter().any(|n| n.name.contains("4 parallel specialists · 3/4 done")),
                "collapsed headline missing at width {width}: {:?}",
                h.names()
            );

            // 2. Click unified disclosure chevron to expand.
            h.click(Role::DisclosureTriangle, "Expand specialists", &mut draw);
            assert!(expanded.get(), "card should expand on chevron click");
            assert_eq!(*last_action.borrow(), Some(SubagentGroupAction::ToggleExpanded));

            // 3. Expanded state: rows, scorecard, and Apply winning candidate button render cleanly.
            h.settle(&mut draw);
            h.assert_no_horizontal_clipping();
            assert!(h.nodes.iter().any(|n| n.name.contains("0 ERC")), "scorecard ERC badge missing at width {width}");
            assert!(h.nodes.iter().any(|n| n.name.contains("0 DRC")), "scorecard DRC badge missing at width {width}");
            assert!(h.nodes.iter().any(|n| n.name == "read_only"), "read_only tag missing at width {width}");
            assert!(h.nodes.iter().any(|n| n.name == "board_clone"), "board_clone tag missing at width {width}");

            // 4. Click "Apply winning candidate" CTA.
            h.click(Role::Button, "Apply winning candidate", &mut draw);
            assert_eq!(*last_action.borrow(), Some(SubagentGroupAction::ApplyCandidate("cs-winner-001".to_owned())));
        }
    }
}
