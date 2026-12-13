//! Crisp multi-segment horizontal stage progress bar for guided workflows.
use crate::chat_cards::StepState;
use crate::kit::BackingTooltipExt as _;
use crate::kit::metrics::dimension;
use crate::kit::type_face;
use crate::tokens::Tokens;
use egui::{Color32, Response, Sense, Ui, vec2};

/// One named stage with an explicit [`StepState`] for [`stage_progress_bar_with_states`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StageSegment<'a> {
    pub label: &'a str,
    pub state: StepState,
}

/// Theme-aware fill colour for one bar segment based on its [`StepState`].
pub fn stage_segment_color(state: StepState, t: &Tokens) -> Color32 {
    match state {
        StepState::Done => t.form_success,
        StepState::Running => t.form_primary,
        StepState::Check => t.warning,
        StepState::Failed => t.form_error,
        StepState::Pending | StepState::Skipped => t.border,
    }
}

/// Crisp N-segment horizontal stage bar (typically 6 stages) with active stage caption and
/// completed-stage summary line underneath.
#[derive(Clone, Copy, Debug)]
pub struct StageProgressBar<'a> {
    pub stages: &'a [&'a str],
    pub active_index: usize,
}

impl<'a> StageProgressBar<'a> {
    pub const fn new(stages: &'a [&'a str], active_index: usize) -> Self {
        Self { stages, active_index }
    }

    pub fn show(self, ui: &mut Ui) -> Response {
        stage_progress_bar(ui, self.stages, self.active_index)
    }
}

/// Render a crisp N-segment horizontal stage progress bar from stage names and `active_index`.
/// Stages before `active_index` render as [`StepState::Done`], `active_index` renders as
/// [`StepState::Running`], and later stages render as [`StepState::Pending`].
pub fn stage_progress_bar(ui: &mut Ui, stages: &[&str], active_index: usize) -> Response {
    let segments: Vec<StageSegment<'_>> = stages
        .iter()
        .enumerate()
        .map(|(i, &label)| {
            let state = if i < active_index {
                StepState::Done
            } else if i == active_index {
                StepState::Running
            } else {
                StepState::Pending
            };
            StageSegment { label, state }
        })
        .collect();
    stage_progress_bar_with_states(ui, &segments)
}

/// Render a crisp N-segment horizontal stage progress bar with explicit per-stage [`StepState`]s.
pub fn stage_progress_bar_with_states(ui: &mut Ui, stages: &[StageSegment<'_>]) -> Response {
    let t = Tokens::get();
    let total = stages.len();
    let full_w = dimension(ui.available_width());
    if total == 0 {
        return ui.allocate_response(egui::Vec2::ZERO, Sense::hover());
    }

    ui.vertical(|ui| {
        ui.set_width(full_w);
        ui.set_max_width(full_w);
        ui.spacing_mut().item_spacing.y = t.space_4;

        // Row 1: N equal-width rounded capsules spanning the available width.
        let gap = t.space_4;
        let bar_h = 4.0_f32;
        let total_gaps = gap * (total.saturating_sub(1) as f32);
        let seg_w = ((full_w - total_gaps) / (total as f32)).max(4.0);
        ui.horizontal(|ui| {
            ui.set_width(full_w);
            ui.spacing_mut().item_spacing.x = gap;
            for (index, stage) in stages.iter().enumerate() {
                let (rect, resp) = ui.allocate_exact_size(vec2(seg_w, bar_h), Sense::hover());
                let fill = stage_segment_color(stage.state, &t);
                ui.painter().rect_filled(rect, 2, fill);
                let tip = format!("Stage {} of {total} · {} ({})", index + 1, stage.label, stage.state.label());
                let _ = resp.backing_on_hover_text(tip);
            }
        });

        // Row 2: Active stage headline on the left, compact completed trail on the right.
        let active_pos = stages.iter().position(|s| s.state == StepState::Running);
        let caption = if let Some(idx) = active_pos {
            format!("Stage {} of {total} · {}", idx + 1, stages[idx].label)
        } else {
            let done_count = stages.iter().filter(|s| s.state == StepState::Done).count();
            if done_count == total { format!("{total} of {total} stages · Done") } else { format!("{done_count} of {total} stages done") }
        };

        let completed_trail: String = stages
            .iter()
            .filter(|s| s.state == StepState::Done)
            .map(|s| format!("{} {}", s.label, StepState::Done.glyph()))
            .collect::<Vec<_>>()
            .join(" · ");

        ui.horizontal(|ui| {
            ui.set_width(full_w);
            ui.spacing_mut().item_spacing.x = t.space_6;
            if completed_trail.is_empty() || full_w < 240.0 {
                ui.add(egui::Label::new(egui::RichText::new(&caption).font(type_face::semibold(t.font_small)).color(t.form_ink)).truncate());
            } else {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(&completed_trail).size(t.font_small).color(t.form_dim)).truncate().selectable(false));
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(egui::RichText::new(&caption).font(type_face::semibold(t.font_small)).color(t.form_ink)).truncate());
                    });
                });
            }
        });
    })
    .response
}
