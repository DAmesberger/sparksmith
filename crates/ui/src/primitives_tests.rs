//! Headless unit & contrast tests for the consolidated UI primitives:
//! `StepState`, `CardVariant`, `ChipTone`, `StageProgressBar`, `ModeSegment`,
//! `StarterRow`, `ToggleSwitch`, `disclosure`, `file_view::RecentRow`, and `settings_search`.
use crate::chat_cards::{
    CardRowTone, CardVariant, ChipTone, StepState, card_frame, card_row, card_with_variant, chip, metric_chip, paint_step_mark, render_step_mark,
};
use crate::mission_cards::MissionStepStatus;
use crate::subagent_cards::SubagentTaskStatus;
use crate::theme::{self, Tokens};
use crate::ui_kit::file_view::RecentRow;
use crate::ui_kit::settings_search::{matches_query, score_query};
use crate::ui_kit::{
    ModeSegment, ModeTooltips, StageProgressBar, StageSegment, StarterRow, ToggleSwitch, chevron, disclosure, disclosure_button, disclosure_header,
    mode_control_style, mode_segmented_control, stage_progress_bar, stage_progress_bar_with_states, stage_segment_color, starter_list_row,
    toggle_style, toggle_switch,
};
use egui::accesskit::{NodeId, Role, TreeUpdate};
use std::cell::Cell;
use std::collections::HashMap;

#[derive(Clone, Debug)]
struct Node {
    role: Role,
    name: String,
    rect: egui::Rect,
    disabled: bool,
    expanded: Option<bool>,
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

    fn frame(&mut self, events: Vec<egui::Event>, draw: &mut dyn FnMut(&mut egui::Ui)) {
        self.time += 0.25;
        self.ctx.enable_accesskit();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0))),
            time: Some(self.time),
            events,
            ..Default::default()
        };
        let inner = self.column_rect.shrink(8.0);
        let mut out = crate::test_frame::run(&self.ctx, input, |ui| {
            ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| draw(ui));
        });
        if let Some(update) = out.platform_output.accesskit_update.take() {
            self.nodes = collect_nodes(&update);
        }
    }

    fn settle(&mut self, draw: &mut dyn FnMut(&mut egui::Ui)) {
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

    fn click(&mut self, role: Role, name: &str, draw: &mut dyn FnMut(&mut egui::Ui)) {
        let node = self.find(role, name);
        assert!(!node.disabled, "{name} is disabled");
        let at = node.rect.center();
        self.frame(vec![egui::Event::PointerMoved(at)], draw);
        for pressed in [true, false] {
            self.frame(
                vec![egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE }],
                draw,
            );
        }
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
            Some(Node { role: node.role(), name, rect, disabled: node.is_disabled(), expanded: node.is_expanded() })
        })
        .collect()
}

#[test]
fn step_state_canonical_mappings_and_conversions() {
    assert_eq!(StepState::Waiting, StepState::Pending);
    assert_eq!(StepState::ALL.len(), 6);
    for state in StepState::ALL {
        assert!(!state.glyph().is_empty(), "{state:?} glyph");
        assert!(!state.label().is_empty(), "{state:?} label");
    }
    assert_eq!(StepState::Pending.glyph(), "○");
    assert_eq!(StepState::Running.glyph(), "◌");
    assert_eq!(StepState::Done.glyph(), "✓");
    assert_eq!(StepState::Check.glyph(), "!");
    assert_eq!(StepState::Failed.glyph(), "×");
    assert_eq!(StepState::Skipped.glyph(), "–");

    assert_eq!(StepState::from(MissionStepStatus::Pending), StepState::Pending);
    assert_eq!(StepState::from(MissionStepStatus::Active), StepState::Running);
    assert_eq!(StepState::from(MissionStepStatus::Done), StepState::Done);
    assert_eq!(StepState::from(MissionStepStatus::Warning), StepState::Check);

    assert_eq!(StepState::from(SubagentTaskStatus::Queued), StepState::Pending);
    assert_eq!(StepState::from(SubagentTaskStatus::Running), StepState::Running);
    assert_eq!(StepState::from(SubagentTaskStatus::Completed), StepState::Done);
    assert_eq!(StepState::from(SubagentTaskStatus::Failed), StepState::Failed);
    assert_eq!(StepState::from(SubagentTaskStatus::Cancelled), StepState::Skipped);
}

#[test]
fn step_marks_are_drawn_vectors_and_accessible() {
    let ctx = egui::Context::default();
    for state in StepState::ALL {
        let output = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            paint_step_mark(ui.painter(), egui::pos2(20.0, 20.0), 14.0, state);
            // Degenerate sizes draw nothing.
            paint_step_mark(ui.painter(), egui::pos2(60.0, 20.0), f32::NAN, state);
            paint_step_mark(ui.painter(), egui::pos2(80.0, 20.0), 0.0, state);
        });
        let shapes: Vec<_> = output.shapes.iter().filter(|s| !matches!(s.shape, egui::Shape::Noop)).collect();
        assert!(!shapes.is_empty(), "{state:?} drew nothing");
        assert!(shapes.iter().all(|s| !matches!(s.shape, egui::Shape::Text(_)) && s.shape.visual_bounding_rect().max.x < 40.0), "{state:?}");
    }

    let mut h = Harness::new(320.0);
    let mut draw = |ui: &mut egui::Ui| {
        for state in StepState::ALL {
            let _ = render_step_mark(ui, state);
        }
    };
    h.settle(&mut draw);
    for state in StepState::ALL {
        assert!(h.nodes.iter().any(|n| n.name == state.label()), "missing accessible label for {state:?}");
    }
}

#[test]
fn card_variant_and_chip_tone_contrast_in_dark_and_light_themes() {
    for (name, t) in [("dark", Tokens::dark()), ("light", Tokens::light())] {
        for variant in CardVariant::ALL {
            let style = variant.style(&t);
            let ink_ratio = theme::contrast(t.form_ink, style.fill);
            let dim_ratio = theme::contrast(t.form_dim, style.fill);
            assert!(ink_ratio >= 4.5, "{name} {variant:?} form_ink contrast {ink_ratio:.2} < 4.5");
            assert!(dim_ratio >= 4.5, "{name} {variant:?} form_dim contrast {dim_ratio:.2} < 4.5");
        }
        assert_eq!(CardVariant::Running.style(&t).stroke.color, t.form_primary);

        for tone in ChipTone::ALL {
            let style = tone.style(&t);
            let ratio = theme::contrast(style.ink, style.fill);
            assert!(ratio >= 4.5, "{name} {tone:?} chip contrast {ratio:.2} < 4.5 (ink={:?}, fill={:?})", style.ink, style.fill);
        }
    }
}

#[test]
fn card_variants_rows_and_chips_render_without_clipping() {
    for width in [300.0_f32, 480.0_f32] {
        let mut h = Harness::new(width);
        let mut draw = |ui: &mut egui::Ui| {
            card_with_variant(ui, CardVariant::Decision, "Review floorplan", "v1", |ui| {
                let _ = card_row(ui, CardRowTone::Accent, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        let _ = chip(ui, "Recommended", ChipTone::Accent);
                        let _ = metric_chip(ui, "0", "ERC", ChipTone::Success);
                        let _ = metric_chip(ui, "HPWL", "42.5 mm", ChipTone::Neutral);
                    });
                });
            });
            let _ = card_frame(ui, CardVariant::Running, |ui| {
                ui.label("Running body");
            });
        };
        h.settle(&mut draw);
        h.assert_no_horizontal_clipping();
        assert!(h.nodes.iter().any(|n| n.name == "Recommended"));
        assert!(h.nodes.iter().any(|n| n.name == "0 ERC"));
        assert!(h.nodes.iter().any(|n| n.name == "HPWL 42.5 mm"));
    }
}

#[test]
fn stage_progress_bar_renders_six_stages_and_colors_in_both_themes() {
    let stages = ["Requirements", "Schematic", "Floorplan", "Placement", "Routing", "Fab"];
    for (name, t) in [("dark", Tokens::dark()), ("light", Tokens::light())] {
        assert_eq!(stage_segment_color(StepState::Done, &t), t.form_success, "{name}");
        assert_eq!(stage_segment_color(StepState::Running, &t), t.form_primary, "{name}");
        assert_eq!(stage_segment_color(StepState::Check, &t), t.warning, "{name}");
        assert_eq!(stage_segment_color(StepState::Failed, &t), t.form_error, "{name}");
        assert_eq!(stage_segment_color(StepState::Pending, &t), t.border, "{name}");
    }

    for width in [300.0_f32, 480.0_f32] {
        let mut h = Harness::new(width);
        let mut draw = |ui: &mut egui::Ui| {
            let _ = StageProgressBar::new(&stages, 2).show(ui);
        };
        h.settle(&mut draw);
        h.assert_no_horizontal_clipping();
        assert!(h.nodes.iter().any(|n| n.name == "Stage 3 of 6 · Floorplan"), "{:#?}", h.names());
        assert!(h.nodes.iter().any(|n| n.name.contains("Requirements ✓")), "{:#?}", h.names());
    }

    // All-done and explicit-states variants render cleanly.
    let mut h = Harness::new(360.0);
    let explicit = [
        StageSegment { label: "Spec", state: StepState::Done },
        StageSegment { label: "Check", state: StepState::Check },
        StageSegment { label: "Build", state: StepState::Pending },
    ];
    let mut draw = |ui: &mut egui::Ui| {
        let _ = stage_progress_bar(ui, &stages, 6);
        let _ = stage_progress_bar_with_states(ui, &explicit);
        let _ = stage_progress_bar(ui, &[], 0);
    };
    h.settle(&mut draw);
    h.assert_no_horizontal_clipping();
    assert!(h.nodes.iter().any(|n| n.name == "6 of 6 stages · Done"));
}

#[test]
fn mode_segmented_control_toggles_and_has_contrast_in_both_themes() {
    for (name, t) in [("dark", Tokens::dark()), ("light", Tokens::light())] {
        let style = mode_control_style(&t);
        let active_ratio = theme::contrast(style.active_ink, style.active_fill);
        let inactive_ratio = theme::contrast(style.inactive_ink, style.well_fill);
        assert!(active_ratio >= 4.5, "{name} active contrast {active_ratio:.2} < 4.5");
        assert!(inactive_ratio >= 4.5, "{name} inactive contrast {inactive_ratio:.2} < 4.5");
    }

    let mut h = Harness::new(360.0);
    let guided = Cell::new(true);
    let changed_count = Cell::new(0u32);
    let mut draw = |ui: &mut egui::Ui| {
        let mut val = guided.get();
        if mode_segmented_control(ui, &mut val, ModeTooltips::default()).changed() {
            changed_count.set(changed_count.get() + 1);
        }
        guided.set(val);
    };
    h.settle(&mut draw);
    h.assert_no_horizontal_clipping();
    assert!(guided.get());
    assert_eq!(ModeSegment::from_guided(true), ModeSegment::Guided);
    assert_eq!(ModeSegment::from_guided(false), ModeSegment::FullAuto);

    h.click(Role::RadioButton, "Full auto", &mut draw);
    assert!(!guided.get());
    assert_eq!(changed_count.get(), 1);

    h.click(Role::RadioButton, "Guided", &mut draw);
    assert!(guided.get());
    assert_eq!(changed_count.get(), 2);
}

#[test]
fn starter_list_row_clicks_and_respects_disabled() {
    for width in [300.0_f32, 480.0_f32] {
        let mut h = Harness::new(width);
        let clicks = Cell::new(0u32);
        let mut draw = |ui: &mut egui::Ui| {
            if starter_list_row(ui, "bolt", "Build a complete PCB", "Requirements → schematic → layout → fab, 6 stages").clicked() {
                clicks.set(clicks.get() + 1);
            }
            let _ = StarterRow::new("board", "Disabled action", "Needs parts placed first").enabled(false).show(ui);
        };
        h.settle(&mut draw);
        h.assert_no_horizontal_clipping();
        assert!(h.find(Role::Button, "Disabled action").disabled);
        h.click(Role::Button, "Build a complete PCB", &mut draw);
        assert_eq!(clicks.get(), 1);
    }
}

#[test]
fn toggle_switch_flips_state_and_meets_contrast_in_both_themes() {
    for (name, t) in [("dark", Tokens::dark()), ("light", Tokens::light())] {
        for on in [false, true] {
            let style = toggle_style(&t, on, false);
            let ratio = theme::contrast(style.thumb_fill, style.track_fill);
            assert!(ratio >= 3.0, "{name} on={on} thumb/track contrast {ratio:.2} < 3.0");
        }
    }

    let mut h = Harness::new(320.0);
    let on = Cell::new(false);
    let changes = Cell::new(0u32);
    let mut draw = |ui: &mut egui::Ui| {
        let mut v = on.get();
        if ToggleSwitch::new("Ask before changing").show(ui, &mut v).changed() {
            changes.set(changes.get() + 1);
        }
        on.set(v);
        let mut bare = true;
        let _ = toggle_switch(ui, &mut bare);
    };
    h.settle(&mut draw);
    h.assert_no_horizontal_clipping();
    h.click(Role::Switch, "Ask before changing", &mut draw);
    assert!(on.get());
    assert_eq!(changes.get(), 1);
    h.click(Role::Switch, "Ask before changing", &mut draw);
    assert!(!on.get());
    assert_eq!(changes.get(), 2);
}

#[test]
fn disclosure_primitives_paint_and_toggle_expanded_state() {
    let ctx = egui::Context::default();
    for open in [false, true] {
        let output = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            let rect = egui::Rect::from_center_size(egui::pos2(20.0, 20.0), egui::vec2(12.0, 12.0));
            chevron(ui.painter(), rect, open, Tokens::get().form_ink);
            disclosure(ui.painter(), egui::pos2(40.0, 20.0), open, Tokens::get().form_dim);
            chevron(ui.painter(), egui::Rect::from_center_size(egui::pos2(80.0, 20.0), egui::vec2(0.0, 0.0)), open, Tokens::get().form_ink);
        });
        let shapes: Vec<_> = output.shapes.iter().filter(|s| !matches!(s.shape, egui::Shape::Noop)).collect();
        assert!(!shapes.is_empty());
        assert!(shapes.iter().all(|s| !matches!(s.shape, egui::Shape::Text(_))));
    }

    let mut h = Harness::new(320.0);
    let btn_open = Cell::new(false);
    let hdr_open = Cell::new(false);
    let mut draw = |ui: &mut egui::Ui| {
        if disclosure_button(ui, egui::Id::unique("disc-btn"), btn_open.get(), "Toggle details").clicked() {
            btn_open.set(!btn_open.get());
        }
        let mut open = hdr_open.get();
        let _ = disclosure_header(ui, egui::Id::unique("disc-hdr"), "Stages", &mut open);
        hdr_open.set(open);
    };
    h.settle(&mut draw);
    assert_eq!(h.find(Role::DisclosureTriangle, "Toggle details").expanded, Some(false));
    assert_eq!(h.find(Role::DisclosureTriangle, "Stages").expanded, Some(false));

    h.click(Role::DisclosureTriangle, "Toggle details", &mut draw);
    h.click(Role::DisclosureTriangle, "Stages", &mut draw);
    h.settle(&mut draw);
    assert!(btn_open.get());
    assert!(hdr_open.get());
    assert_eq!(h.find(Role::DisclosureTriangle, "Toggle details").expanded, Some(true));
    assert_eq!(h.find(Role::DisclosureTriangle, "Stages").expanded, Some(true));
}

#[test]
fn recent_row_and_settings_search_are_ready_for_wave3() {
    let mut h = Harness::new(300.0);
    let opened = Cell::new(false);
    let mut draw = |ui: &mut egui::Ui| {
        let row = RecentRow {
            title: "V4px-MAIN-latest",
            path: "~/Documents/sparksmith-private",
            when: "2 h ago",
            workspace: "PCB",
            thumbnail: None,
            thumbnail_failed: false,
        };
        if row.show(ui).clicked() {
            opened.set(true);
        }
    };
    h.settle(&mut draw);
    h.assert_no_horizontal_clipping();
    h.click(Role::Button, "V4px-MAIN-latest", &mut draw);
    assert!(opened.get());

    assert_eq!(score_query("routing", "Routing rules"), 1000);
    assert_eq!(score_query("rules", "Routing rules"), 800);
    assert_eq!(score_query("uti", "Routing rules"), 600);
    assert_eq!(score_query("xyz", "Routing rules"), 0);
    assert!(matches_query("preferences", "Préférences"));
}
