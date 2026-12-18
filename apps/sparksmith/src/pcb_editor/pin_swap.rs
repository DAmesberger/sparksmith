//! Interactive PCB Pin-Swap Mode (`Shift+P` or right-click pad -> "Swap pin…").
//!
//! Queries `sparksmith_core::layout::pin_swap::compatible_swap_targets`, highlights
//! legally compatible target pads on the same component with crisp green rings
//! (dimming incompatible/locked pads), previews the untangled ratsnest and delta
//! tooltip on hover, and commits `Operation::pin_swap` in one atomic undoable step
//! with live schematic backpropagation.
use super::{BoardView, PcbEditor, Tool};
use crate::kit::{self, ToolCard, severity::Level, toast::ToastAction};
use egui::{Color32, CornerRadius, Painter, Pos2, Rect, Stroke, StrokeKind, Ui, vec2};
use sparksmith_core::layout::connectivity::CopperGraph;
use sparksmith_core::layout::pin_swap::{
    self, PinSwapCandidate, PinSwapPair, PinSwapRequest, PinSwapScope,
};
use sparksmith_core::layout::WorldPad;
use sparksmith_core::{Id, Operation, Point, Project, TerminalId};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button, type_face};

/// Live interactive state while `Tool::PinSwap` is active.
#[derive(Clone, Debug)]
pub(super) struct PinSwapState {
    pub instance: Id,
    pub designator: String,
    pub source_terminal: TerminalId,
    pub source_pin_name: String,
    pub candidates: Vec<PinSwapCandidate>,
    pub hovered_terminal: Option<TerminalId>,
    pub preview_airwires: Option<(TerminalId, Vec<(WorldPad, WorldPad)>)>,
    pub list_all: bool,
}

impl PinSwapState {
    pub(super) fn candidate_for(&self, terminal: TerminalId) -> Option<&PinSwapCandidate> {
        self.candidates
            .iter()
            .find(|c| c.target_terminal == terminal)
    }

    pub(super) fn tooltip_text(&self, cand: &PinSwapCandidate) -> String {
        let fn_part = match (&cand.matched_function, &cand.scope) {
            (Some(f), _) if !f.is_empty() => format!(" ({f})"),
            (_, PinSwapScope::DeclaredGroup(g)) if !g.is_empty() => format!(" ({g})"),
            _ => String::new(),
        };
        let hpwl_str = format_signed_mm(cand.hpwl_delta_mm);
        let cross_str = format_signed_crossings(cand.crossing_delta);
        format!(
            "Swap {}:{} ↔ {}:{}{} · {}, {} · updates schematic",
            self.designator,
            self.source_pin_name,
            self.designator,
            cand.target_pin_name,
            fn_part,
            hpwl_str,
            cross_str,
        )
    }
}

fn format_signed_mm(delta: f64) -> String {
    if delta.abs() < 0.05 {
        "0.0 mm".into()
    } else if delta < 0.0 {
        format!("−{:.1} mm", delta.abs())
    } else {
        format!("+{delta:.1} mm")
    }
}

fn format_signed_crossings(delta: i32) -> String {
    let abs = delta.unsigned_abs();
    let noun = if abs == 1 { "crossing" } else { "crossings" };
    if delta == 0 {
        "0 crossings".into()
    } else if delta < 0 {
        format!("−{abs} {noun}")
    } else {
        format!("+{abs} {noun}")
    }
}

impl PcbEditor {
    /// Enter Interactive Pin-Swap Mode for `(instance, terminal)`.
    /// Returns `Err(reason)` if no compatible swap targets exist (locked,
    /// power/dedicated pin, or single-function part without a declared swap group).
    pub fn enter_pin_swap(
        &mut self,
        project: &Project,
        instance: Id,
        terminal: TerminalId,
    ) -> Result<usize, String> {
        let Some(inst) = project.instance(instance) else {
            return Err("Select a pad on a placed part to swap pins".into());
        };
        let designator = inst.designator.clone();
        let pin_name = sparksmith_core::instances::resolve(&project.library, inst)
            .ok()
            .and_then(|r| {
                r.component
                    .definition
                    .terminal(terminal)
                    .map(|t| t.name.clone())
            })
            .unwrap_or_else(|| format!("{}", terminal.0));

        if inst.pin_config.get(&terminal).is_some_and(|c| c.locked) {
            return Err(format!(
                "Can't swap {designator}:{pin_name}: this pin is locked"
            ));
        }

        let candidates = pin_swap::compatible_swap_targets(project, instance, terminal, false)
            .map_err(|e| e.to_string())?;
        if candidates.is_empty() {
            return Err(format!(
                "No compatible swap targets for {designator}:{pin_name} (fixed, protected, or locked)"
            ));
        }

        let count = candidates.len();
        self.end_route();
        self.selected_pad = Some((instance, terminal));
        self.set_selection(
            Some(instance),
            None,
            project
                .net_of(sparksmith_core::ids::Endpoint { instance, terminal })
                .map(|n| n.id),
        );
        self.pin_swap = Some(PinSwapState {
            instance,
            designator,
            source_terminal: terminal,
            source_pin_name: pin_name,
            candidates,
            hovered_terminal: None,
            preview_airwires: None,
            list_all: false,
        });
        self.tool = Tool::PinSwap;
        Ok(count)
    }

    /// Exit Interactive Pin-Swap Mode cleanly back to Select.
    pub fn exit_pin_swap(&mut self) {
        self.pin_swap = None;
        if self.tool == Tool::PinSwap {
            self.tool = Tool::Select;
        }
    }

    /// Whether Interactive Pin-Swap Mode is currently active.
    #[cfg(test)]
    pub(super) fn is_pin_swap_active(&self) -> bool {
        self.tool == Tool::PinSwap && self.pin_swap.is_some()
    }

    /// Compatible candidate terminals currently highlighted in Pin-Swap Mode.
    #[cfg(test)]
    pub(super) fn pin_swap_candidates(&self) -> &[PinSwapCandidate] {
        self.pin_swap
            .as_ref()
            .map(|s| s.candidates.as_slice())
            .unwrap_or(&[])
    }

    /// Trigger pin-swap from keyboard shortcut (`Shift+P`) or palette command:
    /// uses the selected pad, falling back to the pad currently under the pointer.
    pub(super) fn trigger_pin_swap_command(&mut self, project: &Project) {
        let target = self.selected_pad.or_else(|| {
            let at = self.hovered_board_at?;
            let layers = self.seen();
            let pad = self.pick_pad(at, |p| layers.pad(p))?;
            Some((pad.instance, pad.terminal?.terminal))
        });
        let Some((instance, terminal)) = target else {
            self.tool_refused =
                Some("Select or hover a pad on a placed part to swap pins".to_owned());
            return;
        };
        if let Err(why) = self.enter_pin_swap(project, instance, terminal) {
            self.tool_refused = Some(why);
        }
    }

    /// Update hovered candidate pad & untangled ratsnest preview during Pin-Swap Mode.
    pub(super) fn update_pin_swap_hover(&mut self, project: &Project, cursor: Option<Point>) {
        if self.tool != Tool::PinSwap {
            return;
        }
        let Some(instance) = self.pin_swap.as_ref().map(|s| s.instance) else {
            return;
        };
        let hovered = cursor.and_then(|at| {
            let layers = self.seen();
            self.pick_pad(at, |p| layers.pad(p) && p.instance == instance)
                .and_then(|p| p.terminal.map(|ep| ep.terminal))
        });
        let Some(state) = self.pin_swap.as_mut() else {
            return;
        };
        let valid_hover = hovered.filter(|t| state.candidate_for(*t).is_some());
        state.hovered_terminal = valid_hover;

        match valid_hover {
            Some(target_term) => {
                let already_cached = state
                    .preview_airwires
                    .as_ref()
                    .is_some_and(|(cached_t, _)| *cached_t == target_term);
                if !already_cached
                    && let Some(cand) = state.candidate_for(target_term).cloned()
                {
                    let req = PinSwapRequest {
                        instance: state.instance,
                        scope: cand.scope,
                        swaps: vec![PinSwapPair {
                            terminal_a: state.source_terminal,
                            terminal_b: target_term,
                        }],
                        allow_strapping: false,
                    };
                    let mut trial = project.clone();
                    if pin_swap::apply_pin_swap(&mut trial, &req).is_ok() {
                        let airwires = CopperGraph::of(&trial).airwires();
                        state.preview_airwires = Some((target_term, airwires));
                    } else {
                        state.preview_airwires = None;
                    }
                }
            }
            None => {
                state.preview_airwires = None;
            }
        }
    }

    /// Commit a swap with `target_terminal`, post confirmation toast, and exit mode.
    pub(super) fn commit_pin_swap_target(
        &mut self,
        ctx: &egui::Context,
        target_terminal: TerminalId,
    ) -> Option<Operation> {
        let state = self.pin_swap.as_ref()?;
        let cand = state.candidate_for(target_terminal)?.clone();
        let req = PinSwapRequest {
            instance: state.instance,
            scope: cand.scope.clone(),
            swaps: vec![PinSwapPair {
                terminal_a: state.source_terminal,
                terminal_b: target_terminal,
            }],
            allow_strapping: false,
        };
        let toast = format!(
            "Swapped {}:{} ↔ {}:{} · Schematic & pin config updated",
            state.designator, state.source_pin_name, state.designator, cand.target_pin_name,
        );
        self.selected_pad = Some((state.instance, target_terminal));
        self.exit_pin_swap();
        kit::toast::post(ctx, Level::Ok, toast, vec![ToastAction::Undo]);
        Some(Operation::pin_swap(req))
    }

    /// Handle primary click while `Tool::PinSwap` is active.
    pub(super) fn pin_swap_click(
        &mut self,
        ctx: &egui::Context,
        _project: &Project,
        at: Point,
    ) -> Option<Operation> {
        let instance = self.pin_swap.as_ref()?.instance;
        let layers = self.seen();
        let clicked_term = self
            .pick_pad(at, |p| layers.pad(p) && p.instance == instance)
            .and_then(|p| p.terminal.map(|ep| ep.terminal));
        if let Some(target_term) = clicked_term
            && self
                .pin_swap
                .as_ref()
                .is_some_and(|s| s.candidate_for(target_term).is_some())
        {
            return self.commit_pin_swap_target(ctx, target_term);
        }
        self.exit_pin_swap();
        None
    }

    /// Paint green compatible-pad highlight rings, incompatible pad dimming,
    /// untangled hover ratsnest preview, and delta tooltip pill on the PCB canvas.
    pub(super) fn paint_pin_swap(
        &self,
        painter: &Painter,
        view: BoardView,
        _project: &Project,
        pointer: Option<Pos2>,
    ) {
        if self.tool != Tool::PinSwap {
            return;
        }
        let Some(state) = self.pin_swap.as_ref() else {
            return;
        };
        let t = Tokens::get();
        let green = Color32::from_rgb(34, 197, 94);
        let green_bright = Color32::from_rgb(74, 222, 128);
        let source_ring = t.body_selected;
        let dim_mask = Color32::from_rgba_unmultiplied(12, 14, 18, 135);

        // 1. If hovering a compatible pad, draw the untangled preview airwires first.
        if let Some((_, preview_wires)) = &state.preview_airwires {
            for (a, b) in preview_wires {
                let touches_instance =
                    a.instance == state.instance || b.instance == state.instance;
                if touches_instance {
                    painter.line_segment(
                        [view.screen(a.position), view.screen(b.position)],
                        Stroke::new(1.8, green_bright.gamma_multiply(0.9)),
                    );
                }
            }
        }

        // 2. Highlight source pad, green rings on compatible candidate pads,
        //    and dim incompatible/locked pads on the same component.
        let mut hovered_pad_center: Option<Pos2> = None;
        for bp in &self.board_pads {
            if bp.placed.instance != state.instance {
                continue;
            }
            let center = view.screen(bp.placed.center());
            let bounds = bp.outline.bounds(0.0);
            let half_w =
                ((bounds.max[0] - bounds.min[0]) as f32 * view.view.scale * 0.5).max(5.0);
            let half_h =
                ((bounds.max[1] - bounds.min[1]) as f32 * view.view.scale * 0.5).max(5.0);
            let radius = half_w.max(half_h) + 3.5;

            let Some(term) = bp.placed.terminal.map(|ep| ep.terminal) else {
                painter.circle_filled(center, radius - 2.0, dim_mask);
                continue;
            };

            if term == state.source_terminal {
                painter.circle_stroke(center, radius + 1.5, Stroke::new(2.5, source_ring));
            } else if state.candidate_for(term).is_some() {
                let is_hovered = state.hovered_terminal == Some(term);
                if is_hovered {
                    hovered_pad_center = Some(center);
                    painter.circle_filled(
                        center,
                        radius + 3.0,
                        green.gamma_multiply(0.22),
                    );
                    painter.circle_stroke(center, radius + 2.5, Stroke::new(2.8, green_bright));
                } else {
                    painter.circle_filled(center, radius + 1.0, green.gamma_multiply(0.12));
                    painter.circle_stroke(center, radius + 1.0, Stroke::new(2.0, green));
                }
            } else {
                painter.circle_filled(center, radius - 1.5, dim_mask);
            }
        }

        // 3. Draw crisp delta tooltip pill near hovered candidate pad.
        if let Some(ht) = state.hovered_terminal
            && let Some(cand) = state.candidate_for(ht)
        {
            let text = state.tooltip_text(cand);
            let anchor = pointer
                .or(hovered_pad_center)
                .unwrap_or(Pos2::new(16.0, 16.0));
            let font = type_face::medium(t.font_small);
            let galley = painter.layout_no_wrap(text, font, t.text);
            let pad = vec2(8.0, 5.0);
            let size = galley.size() + pad * 2.0;
            let mut pos = Pos2::new(anchor.x + 14.0, anchor.y - size.y - 12.0);
            let clip = painter.clip_rect();
            if pos.x + size.x > clip.right() - 8.0 {
                pos.x = (anchor.x - size.x - 14.0).max(clip.left() + 8.0);
            }
            if pos.y < clip.top() + 8.0 {
                pos.y = anchor.y + 18.0;
            }
            let bg_rect = Rect::from_min_size(pos, size);
            painter.rect(
                bg_rect,
                CornerRadius::same(6),
                t.toolbar.gamma_multiply(0.96),
                Stroke::new(1.2, green),
                StrokeKind::Inside,
            );
            painter.galley(pos + pad, galley, t.text);
        }
    }

    /// Right-column tool card shown while `Tool::PinSwap` is active.
    pub(super) fn pin_swap_card(&mut self, ui: &mut Ui, _project: &Project) -> Option<Operation> {
        let state = self.pin_swap.clone()?;
        let card = ToolCard {
            icon: "pattern_flip",
            name: "Swap pin",
            key: "",
            hint: "Click a highlighted green pad on the board or choose a target below",
            tip: "Swapping exchanges the two pins atomically across the PCB and schematic: \
                  net-label stubs re-anchor to the new pin, pin_config and alternate-function \
                  assignments update for firmware export, and unlocked copper on the swapped \
                  nets is unrouted cleanly. Press Esc to cancel.",
            finish: None,
        };
        let t = Tokens::get();
        let margin = egui::Margin::symmetric(t.space_8 as i8, 0);
        let mut chosen: Option<TerminalId> = None;
        let mut show_all = state.list_all;
        let response = egui::Frame::NONE
            .inner_margin(margin)
            .show(ui, |ui| {
                kit::tool_card(ui, &card, |ui| {
                    kit::value_row(
                        ui,
                        "Source",
                        &format!("{}:{}", state.designator, state.source_pin_name),
                    );
                    kit::value_row(ui, "Compatible", &format!("{}", state.candidates.len()));
                    let max = if show_all {
                        state.candidates.len()
                    } else {
                        kit::LIST_MAX_ROWS
                    };
                    let shown = kit::list_frame(ui, state.candidates.len(), max, |ui, idx| {
                        if let Some(cand) = state.candidates.get(idx) {
                            let label = format!(
                                "{} · {}, {}",
                                cand.target_pin_name,
                                format_signed_mm(cand.hpwl_delta_mm),
                                format_signed_crossings(cand.crossing_delta)
                            );
                            let tip = state.tooltip_text(cand);
                            if ui_kit::button(ui, &label, Button::Enabled(true))
                                .on_hover_text(tip)
                                .clicked()
                            {
                                chosen = Some(cand.target_terminal);
                            }
                        }
                    });
                    if shown.show_all {
                        show_all = true;
                    }
                })
            })
            .inner;

        if let Some(s) = self.pin_swap.as_mut() {
            s.list_all = show_all;
        }
        if let Some(target) = chosen {
            return self.commit_pin_swap_target(ui.ctx(), target);
        }
        if response.done {
            self.exit_pin_swap();
        }
        None
    }
}
