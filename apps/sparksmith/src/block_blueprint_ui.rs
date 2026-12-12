//! Shared Smart Parametric Blueprint Inspector sections for both Schematic and
//! PCB Block Inspector cards.
//!
//! Shows:
//! 1. **Parameters** — editable SI design parameters (`block.set_param`).
//! 2. **Slot Bindings** — auto-matched slot status + "Match from Schematic"
//!    button (`block.match_blueprint`) + per-slot dropdown override
//!    (`block.set_slot_binding`).
//! 3. **Datasheet Checks** — live sandboxed Rhai rule verdicts with datasheet
//!    equation/page citations (read-only).
//! 4. **Suggested Values** — advisory E12/E24/E96 value suggestions with an
//!    explicit **"Apply Suggested Values"** button (`block.apply_suggested_values`);
//!    never mutates BOM values silently.
use crate::kit;
use crate::kit::severity::Level;
use egui::Ui;
use sparksmith_core::instances::blocks::{
    BlockCommand, BlueprintVerdictKind, effective_blueprint, evaluate_blueprint, matcher,
};
use sparksmith_core::model::Block;
use sparksmith_core::{Id, Operation, Project};
use sparksmith_ui::ui_kit::{self, Button};
use std::collections::BTreeMap;

/// Persistent UI edit buffers for parametric blueprint fields on the selected block.
#[derive(Debug, Default)]
pub(crate) struct BlueprintUiState {
    block: Option<Id>,
    /// `param_name -> (last_formatted_si, edit_buffer)`
    param_bufs: BTreeMap<String, (String, String)>,
}

impl BlueprintUiState {
    fn sync_block(&mut self, block_id: Id) {
        if self.block != Some(block_id) {
            self.block = Some(block_id);
            self.param_bufs.clear();
        }
    }
}

fn member_option_label(project: &Project, id: Id) -> String {
    let Some(inst) = project.instance(id) else {
        return format!("#{id}");
    };
    let val = sparksmith_core::instances::value_text(&project.library, inst)
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty());
    match val {
        Some(v) => format!("{} ({v})", inst.designator),
        None => inst.designator.clone(),
    }
}

/// Render Parameters, Slot Bindings, Datasheet Checks, and advisory Suggested
/// Values sections for `block` if it has an effective [`BlockBlueprint`].
pub(crate) fn smart_blueprint_sections(
    ui: &mut Ui,
    id_prefix: &str,
    state: &mut BlueprintUiState,
    project: &Project,
    block: &Block,
) -> Option<Operation> {
    let bp = effective_blueprint(project, block)?;
    state.sync_block(block.id);

    let eval = evaluate_blueprint(project, block);
    let mut action: Option<Operation> = None;

    // 1. Parameters section
    if !bp.params.is_empty() {
        let sec_id = format!("{id_prefix}-bp-params");
        kit::section(
            ui,
            &sec_id,
            "Parameters",
            true,
            Some(bp.params.len()),
            |ui| {
                for param in &bp.params {
                    let effective_si = block
                        .param_values
                        .get(&param.name)
                        .copied()
                        .unwrap_or(param.default_si);
                    let formatted = matcher::format_si_value(effective_si, &param.unit);
                    let entry = state
                        .param_bufs
                        .entry(param.name.clone())
                        .or_insert_with(|| (formatted.clone(), formatted.clone()));
                    if entry.0 != formatted {
                        entry.0 = formatted.clone();
                        entry.1 = formatted.clone();
                    }

                    let label = if param.label.trim().is_empty() {
                        param.name.as_str()
                    } else {
                        param.label.as_str()
                    };
                    let resp = kit::text_row(ui, label, &mut entry.1);
                    // The cell editor gives up focus on Enter as on Tab or a
                    // click elsewhere, so losing focus is the commit.
                    let committed = resp.lost_focus();
                    if committed && entry.1.trim() != entry.0.trim() {
                        if let Some(parsed) = matcher::parse_si_text(&entry.1) {
                            action = Some(Operation::Block(BlockCommand::SetParam {
                                id: block.id,
                                name: param.name.clone(),
                                value_si: Some(parsed),
                            }));
                        } else {
                            // Revert invalid text cleanly on focus loss.
                            entry.1 = entry.0.clone();
                        }
                    }
                    if block.param_values.contains_key(&param.name) {
                        ui.horizontal(|ui| {
                            kit::note_line(
                                ui,
                                &format!(
                                    "Default: {}",
                                    matcher::format_si_value(param.default_si, &param.unit)
                                ),
                            );
                            if ui_kit::button(ui, "Reset", Button::Small)
                                .on_hover_text("Reset parameter to blueprint default")
                                .clicked()
                            {
                                action = Some(Operation::Block(BlockCommand::SetParam {
                                    id: block.id,
                                    name: param.name.clone(),
                                    value_si: None,
                                }));
                            }
                        });
                    }
                }
            },
        );
    }

    // 2. Slot Bindings section
    if !bp.slots.is_empty() {
        let sec_id = format!("{id_prefix}-bp-slots");
        let bound_count = bp
            .slots
            .iter()
            .filter(|s| {
                block
                    .slot_bindings
                    .get(&s.name)
                    .is_some_and(|id| block.members.binary_search(id).is_ok())
            })
            .count();
        kit::section(
            ui,
            &sec_id,
            "Slot Bindings",
            true,
            Some(bp.slots.len()),
            |ui| {
                ui.horizontal_wrapped(|ui| {
                if ui_kit::button(ui, "Match from Schematic", Button::Normal)
                    .on_hover_text(
                        "Automatically bind blueprint slots to block members by schematic netlist topology",
                    )
                    .clicked()
                {
                    action = Some(Operation::Block(BlockCommand::MatchBlueprint {
                        id: block.id,
                    }));
                }
                kit::note_line(ui, &format!("{bound_count}/{} bound", bp.slots.len()));
            });

                let mut options: Vec<(Option<Id>, String)> =
                    Vec::with_capacity(block.members.len() + 1);
                options.push((None, "(Unbound)".to_owned()));
                for &member_id in &block.members {
                    options.push((Some(member_id), member_option_label(project, member_id)));
                }

                for slot in &bp.slots {
                    let mut current = block
                        .slot_bindings
                        .get(&slot.name)
                        .copied()
                        .filter(|id| block.members.binary_search(id).is_ok());
                    let (chip_level, chip_text) = if current.is_some() {
                        (Some(Level::Ok), "Bound")
                    } else if slot.optional {
                        (None, "Optional")
                    } else {
                        (Some(Level::Warning), "Unbound")
                    };
                    ui.horizontal(|ui| {
                        kit::status_chip(ui, chip_level, chip_text);
                        kit::note_line(ui, &slot.name);
                    });
                    if kit::choice_row(ui, &slot.name, &mut current, &options) {
                        action = Some(Operation::Block(BlockCommand::SetSlotBinding {
                            id: block.id,
                            slot: slot.name.clone(),
                            instance: current,
                        }));
                    }
                }
            },
        );
    }

    // 3. Datasheet Checks section
    if !bp.rules.is_empty() || !eval.unbound_required_slots.is_empty() {
        let sec_id = format!("{id_prefix}-bp-checks");
        let check_count = bp.rules.len() + eval.unbound_required_slots.len();
        kit::section(
            ui,
            &sec_id,
            "Datasheet Checks",
            true,
            Some(check_count),
            |ui| {
                for slot_name in &eval.unbound_required_slots {
                    ui.horizontal(|ui| {
                        kit::status_chip(ui, Some(Level::Warning), "Unbound");
                        kit::note_line(ui, &format!("Required slot '{slot_name}' is unbound"));
                    });
                }
                for rule in &eval.rules {
                    let (level, badge) = match rule.kind {
                        BlueprintVerdictKind::Ok => (Some(Level::Ok), "Pass"),
                        BlueprintVerdictKind::Warn => (Some(Level::Warning), "Warn"),
                        BlueprintVerdictKind::Require => (Some(Level::Error), "Unmet"),
                        BlueprintVerdictKind::Forbid => (Some(Level::Error), "Forbid"),
                        BlueprintVerdictKind::Error => (Some(Level::Error), "Error"),
                    };
                    ui.horizontal_wrapped(|ui| {
                        kit::status_chip(ui, level, badge);
                        let title = if rule.summary.trim().is_empty() {
                            rule.id.as_str()
                        } else {
                            rule.summary.as_str()
                        };
                        ui.label(title);
                    });
                    if let Some(msg) = rule.message.as_deref().filter(|m| !m.trim().is_empty()) {
                        kit::note(ui, msg);
                    }
                    if let Some(src) = rule.source.as_deref().filter(|s| !s.trim().is_empty()) {
                        kit::note_line(ui, &format!("Source: {src}"));
                    }
                }
            },
        );
    }

    // 4. Advisory Suggested Values section (explicit Apply only — never auto-mutates BOM!)
    if !eval.suggestions.is_empty() {
        let sec_id = format!("{id_prefix}-bp-suggest");
        let applicable_count = eval
            .suggestions
            .iter()
            .filter(|s| s.differs && s.instance.is_some())
            .count();
        kit::section(
            ui,
            &sec_id,
            "Suggested Values",
            true,
            Some(eval.suggestions.len()),
            |ui| {
                for s in &eval.suggestions {
                    let target = s.designator.as_deref().unwrap_or(s.slot.as_str());
                    let current_str = s
                        .current_si
                        .map(|v| matcher::format_si_value(v, &s.unit))
                        .unwrap_or_else(|| "unset".to_owned());
                    let detail = if s.differs {
                        format!("{current_str} → {}", s.suggested_text)
                    } else {
                        format!("{} (matches)", s.suggested_text)
                    };
                    kit::value_row(ui, &format!("{} ({target})", s.label), &detail);
                    if let Some(src) = s.source.as_deref().filter(|s| !s.trim().is_empty()) {
                        kit::note_line(ui, &format!("Source: {src}"));
                    }
                }
                let can_apply = applicable_count > 0;
                let style = if can_apply {
                    Button::Primary
                } else {
                    Button::Enabled(false)
                };
                if ui_kit::button(ui, "Apply Suggested Values", style)
                    .on_hover_text(
                        "Explicitly write suggested standard-series values into the bound BOM components",
                    )
                    .on_disabled_hover_text("All bound components already match suggested values")
                    .clicked()
                    && can_apply
                {
                    action = Some(Operation::Block(BlockCommand::ApplySuggestedValues {
                        id: block.id,
                        slots: Vec::new(),
                    }));
                }
            },
        );
    }

    action
}
