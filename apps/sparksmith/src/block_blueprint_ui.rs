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
//! 5. **Blueprint Rules** — on a block with its own blueprint, add, change and
//!    remove its parameters, checks and suggested-value formulas
//!    (`block.set_blueprint` with the edited blueprint, one undo step each).
use crate::kit;
use crate::kit::severity::Level;
use egui::Ui;
use sparksmith_core::instances::blocks::{
    BlockCommand, BlueprintVerdictKind, effective_blueprint, evaluate_blueprint, matcher, rules,
};
use sparksmith_core::model::Block;
use sparksmith_core::model::block::{
    BlockBlueprint, BlueprintCompute, BlueprintParam, BlueprintRule,
};
use sparksmith_core::{Id, Operation, Project};
use sparksmith_ui::ui_kit::{self, Button};
use std::collections::BTreeMap;

/// Persistent UI edit buffers for parametric blueprint fields on the selected block.
#[derive(Debug, Default)]
pub(crate) struct BlueprintUiState {
    block: Option<Id>,
    /// `param_name -> (last_formatted_si, edit_buffer)`
    param_bufs: BTreeMap<String, (String, String)>,
    /// The Blueprint Rules section's forms.
    draft: RuleDraft,
}

/// What the Blueprint Rules forms hold until Add or Save.
#[derive(Debug, Default)]
struct RuleDraft {
    param_name: String,
    param_label: String,
    param_unit: String,
    param_default: String,
    param_min: String,
    param_max: String,
    check_id: String,
    check_summary: String,
    check_script: String,
    check_source: String,
    suggest_slot: Option<String>,
    suggest_label: String,
    suggest_unit: String,
    suggest_script: String,
    suggest_source: String,
    /// Why the last Add was not sent, shown under its form.
    problem: Option<(DraftKind, String)>,
    /// A sent edit: its form clears once the blueprint holds it.
    sent: Option<DraftKind>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DraftKind {
    Param,
    Check,
    Suggest,
}

impl BlueprintUiState {
    fn sync_block(&mut self, block_id: Id) {
        if self.block != Some(block_id) {
            self.block = Some(block_id);
            self.param_bufs.clear();
            self.draft = RuleDraft::default();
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
                    let wrong_kind = eval.rules.iter().any(|r| {
                        r.id.strip_prefix(rules::SLOT_ROLE_CHECK)
                            .and_then(|rest| rest.strip_prefix('.'))
                            == Some(slot.name.as_str())
                    });
                    let (chip_level, chip_text) = if wrong_kind {
                        (Some(Level::Warning), "Wrong kind")
                    } else if current.is_some() {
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
    if !eval.rules.is_empty() || !eval.unbound_required_slots.is_empty() {
        let sec_id = format!("{id_prefix}-bp-checks");
        let check_count = eval.rules.len() + eval.unbound_required_slots.len();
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
    let suggest_action = suggested_values_section(ui, id_prefix, block, &eval);
    // 5. Blueprint Rules: author the parameters, checks and suggestions.
    let rules_action = match block.blueprint.as_ref() {
        Some(own) => blueprint_rules_section(ui, id_prefix, state, block, own),
        None => {
            if let Some(template) = block
                .template
                .as_ref()
                .and_then(|link| project.block(link.template_block))
            {
                kit::note_line(
                    ui,
                    &format!(
                        "Parameters, checks and suggestions are edited on {}",
                        template.name
                    ),
                );
            }
            None
        }
    };
    action.or(suggest_action).or(rules_action)
}

/// The advisory Suggested Values section: each compute's value beside the
/// bound part's, and an explicit Apply. Showing them changes nothing.
fn suggested_values_section(
    ui: &mut Ui,
    id_prefix: &str,
    block: &Block,
    eval: &sparksmith_core::instances::blocks::BlueprintEvaluation,
) -> Option<Operation> {
    let mut action = None;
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

/// What a check's script and a suggestion's formula can read and return.
const SCRIPT_HINT: &str = "Scripts read param(\"name\"), value(\"slot\") (the bound part's value in SI units), \
bound(\"slot\"), has_value(\"slot\") and field(\"slot\", \"Field\"). A check ends with ok(), \
warn(\"…\", [\"slot\"]), require(…) or forbid(…): Pass, Warn, Unmet or Forbid. A suggestion \
returns a number, e.g. snap_e24((param(\"v_in\") - 2.0) / param(\"i\")).";

/// `text` trimmed, or `None` when it is empty.
fn optional_text(text: &str) -> Option<String> {
    let t = text.trim();
    (!t.is_empty()).then(|| t.to_owned())
}

/// An optional SI number: empty is `None`, anything else must parse.
fn optional_si(text: &str, what: &str) -> Result<Option<f64>, String> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    matcher::parse_si_text(text)
        .map(Some)
        .ok_or_else(|| format!("{what} is not a number: {}", text.trim()))
}

/// Put `item` in place of the entry `same` picks, else add it last.
fn upsert<T>(list: &mut Vec<T>, item: T, same: impl Fn(&T) -> bool) {
    match list.iter_mut().find(|x| same(x)) {
        Some(slot) => *slot = item,
        None => list.push(item),
    }
}

fn set_blueprint(block: &Block, blueprint: BlockBlueprint) -> Operation {
    Operation::Block(BlockCommand::SetBlueprint {
        id: block.id,
        blueprint: Some(blueprint),
    })
}

impl RuleDraft {
    /// The parameter the form describes, or why it cannot be added.
    fn param(&self) -> Result<BlueprintParam, String> {
        let name = self.param_name.trim();
        if name.is_empty() {
            return Err("A parameter needs a name, such as v_in".into());
        }
        let default_si = matcher::parse_si_text(&self.param_default)
            .ok_or_else(|| "A parameter needs a default value, such as 3.3 or 2 m".to_owned())?;
        Ok(BlueprintParam {
            name: name.to_owned(),
            label: self.param_label.trim().to_owned(),
            unit: self.param_unit.trim().to_owned(),
            default_si,
            min_si: optional_si(&self.param_min, "Minimum")?,
            max_si: optional_si(&self.param_max, "Maximum")?,
        })
    }

    fn check(&self) -> Result<BlueprintRule, String> {
        let id = self.check_id.trim();
        if id.is_empty() {
            return Err("A check needs a name, such as current".into());
        }
        if self.check_script.trim().is_empty() {
            return Err(
                "A check needs a script that ends with ok(), warn(…), require(…) or forbid(…)"
                    .into(),
            );
        }
        Ok(BlueprintRule {
            id: id.to_owned(),
            summary: self.check_summary.trim().to_owned(),
            script: self.check_script.trim().to_owned(),
            source: optional_text(&self.check_source),
        })
    }

    fn suggestion(&self) -> Result<BlueprintCompute, String> {
        let slot = self
            .suggest_slot
            .clone()
            .ok_or_else(|| "Choose the slot whose value is suggested".to_owned())?;
        if self.suggest_script.trim().is_empty() {
            return Err("A suggestion needs a formula that returns a number".into());
        }
        Ok(BlueprintCompute {
            slot,
            label: self.suggest_label.trim().to_owned(),
            unit: self.suggest_unit.trim().to_owned(),
            script: self.suggest_script.trim().to_owned(),
            source: optional_text(&self.suggest_source),
        })
    }

    fn load_param(&mut self, p: &BlueprintParam) {
        self.param_name.clone_from(&p.name);
        self.param_label.clone_from(&p.label);
        self.param_unit.clone_from(&p.unit);
        self.param_default = matcher::format_si_value(p.default_si, "");
        self.param_min = p
            .min_si
            .map(|v| matcher::format_si_value(v, ""))
            .unwrap_or_default();
        self.param_max = p
            .max_si
            .map(|v| matcher::format_si_value(v, ""))
            .unwrap_or_default();
    }

    fn load_check(&mut self, r: &BlueprintRule) {
        self.check_id.clone_from(&r.id);
        self.check_summary.clone_from(&r.summary);
        self.check_script.clone_from(&r.script);
        self.check_source = r.source.clone().unwrap_or_default();
    }

    fn load_suggestion(&mut self, c: &BlueprintCompute) {
        self.suggest_slot = Some(c.slot.clone());
        self.suggest_label.clone_from(&c.label);
        self.suggest_unit.clone_from(&c.unit);
        self.suggest_script.clone_from(&c.script);
        self.suggest_source = c.source.clone().unwrap_or_default();
    }

    /// Clear a form whose sent edit the blueprint now holds as sent.
    fn settle(&mut self, bp: &BlockBlueprint) {
        let Some(kind) = self.sent else {
            return;
        };
        let held = match kind {
            DraftKind::Param => self.param().ok().is_some_and(|p| bp.params.contains(&p)),
            DraftKind::Check => self.check().ok().is_some_and(|r| bp.rules.contains(&r)),
            DraftKind::Suggest => self
                .suggestion()
                .ok()
                .is_some_and(|c| bp.computes.contains(&c)),
        };
        if !held {
            return;
        }
        self.sent = None;
        match kind {
            DraftKind::Param => {
                for f in [
                    &mut self.param_name,
                    &mut self.param_label,
                    &mut self.param_unit,
                    &mut self.param_default,
                    &mut self.param_min,
                    &mut self.param_max,
                ] {
                    f.clear();
                }
            }
            DraftKind::Check => {
                for f in [
                    &mut self.check_id,
                    &mut self.check_summary,
                    &mut self.check_script,
                    &mut self.check_source,
                ] {
                    f.clear();
                }
            }
            DraftKind::Suggest => {
                self.suggest_slot = None;
                for f in [
                    &mut self.suggest_label,
                    &mut self.suggest_unit,
                    &mut self.suggest_script,
                    &mut self.suggest_source,
                ] {
                    f.clear();
                }
            }
        }
    }

    fn problem_for(&self, kind: DraftKind) -> Option<&str> {
        self.problem
            .as_ref()
            .filter(|(k, _)| *k == kind)
            .map(|(_, m)| m.as_str())
    }
}

/// The Blueprint Rules section of a block with its own blueprint: its
/// parameters, checks and suggested-value formulas, each with Edit and
/// Remove, and a form to add (or, under an existing name, change) one.
/// Every change is one `block.set_blueprint`; nothing here touches a part.
fn blueprint_rules_section(
    ui: &mut Ui,
    id_prefix: &str,
    state: &mut BlueprintUiState,
    block: &Block,
    bp: &BlockBlueprint,
) -> Option<Operation> {
    state.draft.settle(bp);
    let draft = &mut state.draft;
    let mut action = None;
    let count = bp.params.len() + bp.rules.len() + bp.computes.len();
    kit::section(
        ui,
        format!("{id_prefix}-bp-author"),
        "Blueprint Rules",
        false,
        Some(count),
        |ui| {
            kit::hint(ui, SCRIPT_HINT, SCRIPT_HINT);

            // Parameters.
            for (i, p) in bp.params.iter().enumerate() {
                let label = if p.label.trim().is_empty() {
                    p.name.clone()
                } else {
                    format!("{} ({})", p.label, p.name)
                };
                let shown = matcher::format_si_value(p.default_si, &p.unit);
                ui.push_id(("param", i), |ui| {
                    kit::value_row(ui, &label, &shown);
                    let (edit, remove) = edit_remove(ui, &p.name);
                    if edit {
                        draft.load_param(p);
                    }
                    if remove {
                        let mut next = bp.clone();
                        next.params.retain(|x| x.name != p.name);
                        action = Some(set_blueprint(block, next));
                    }
                });
            }
            kit::text_row(ui, "Parameter name", &mut draft.param_name);
            kit::text_row(ui, "Label", &mut draft.param_label);
            kit::text_row(ui, "Unit", &mut draft.param_unit);
            kit::text_row(ui, "Default", &mut draft.param_default);
            kit::text_row(ui, "Minimum", &mut draft.param_min);
            kit::text_row(ui, "Maximum", &mut draft.param_max);
            if let Some(problem) = draft.problem_for(DraftKind::Param) {
                kit::warning_row(ui, problem);
            }
            let exists = bp.params.iter().any(|p| p.name == draft.param_name.trim());
            if ui_kit::button(
                ui,
                if exists {
                    "Save parameter"
                } else {
                    "Add parameter"
                },
                Button::Normal,
            )
            .clicked()
            {
                match draft.param() {
                    Ok(p) => {
                        let mut next = bp.clone();
                        let name = p.name.clone();
                        upsert(&mut next.params, p, |x| x.name == name);
                        draft.problem = None;
                        draft.sent = Some(DraftKind::Param);
                        action = Some(set_blueprint(block, next));
                    }
                    Err(e) => draft.problem = Some((DraftKind::Param, e)),
                }
            }
            kit::rule(ui);

            // Checks.
            for (i, r) in bp.rules.iter().enumerate() {
                let label = if r.summary.trim().is_empty() {
                    r.id.clone()
                } else {
                    r.summary.clone()
                };
                ui.push_id(("check", i), |ui| {
                    kit::value_row(ui, "Check", &label);
                    let (edit, remove) = edit_remove(ui, &r.id);
                    if edit {
                        draft.load_check(r);
                    }
                    if remove {
                        let mut next = bp.clone();
                        next.rules.retain(|x| x.id != r.id);
                        action = Some(set_blueprint(block, next));
                    }
                });
            }
            kit::text_row(ui, "Check name", &mut draft.check_id);
            kit::text_row(ui, "Summary", &mut draft.check_summary);
            kit::multiline_row(ui, "Check script", &mut draft.check_script, false);
            kit::text_row(ui, "Check source", &mut draft.check_source);
            if let Some(problem) = draft.problem_for(DraftKind::Check) {
                kit::warning_row(ui, problem);
            }
            let exists = bp.rules.iter().any(|r| r.id == draft.check_id.trim());
            if ui_kit::button(
                ui,
                if exists { "Save check" } else { "Add check" },
                Button::Normal,
            )
            .clicked()
            {
                match draft.check() {
                    Ok(r) => {
                        let mut next = bp.clone();
                        let id = r.id.clone();
                        upsert(&mut next.rules, r, |x| x.id == id);
                        draft.problem = None;
                        draft.sent = Some(DraftKind::Check);
                        action = Some(set_blueprint(block, next));
                    }
                    Err(e) => draft.problem = Some((DraftKind::Check, e)),
                }
            }
            kit::rule(ui);

            // Suggested-value formulas.
            for (i, c) in bp.computes.iter().enumerate() {
                let label = if c.label.trim().is_empty() {
                    c.slot.clone()
                } else {
                    c.label.clone()
                };
                ui.push_id(("suggest", i), |ui| {
                    kit::value_row(ui, &label, &format!("for {}", c.slot));
                    let (edit, remove) = edit_remove(ui, &c.slot);
                    if edit {
                        draft.load_suggestion(c);
                    }
                    if remove {
                        let mut next = bp.clone();
                        next.computes.retain(|x| x.slot != c.slot);
                        action = Some(set_blueprint(block, next));
                    }
                });
            }
            // The first slot with no suggestion yet, until one is chosen.
            if draft
                .suggest_slot
                .as_ref()
                .is_none_or(|s| !bp.slots.iter().any(|x| &x.name == s))
            {
                draft.suggest_slot = bp
                    .slots
                    .iter()
                    .find(|s| !bp.computes.iter().any(|c| c.slot == s.name))
                    .or_else(|| bp.slots.first())
                    .map(|s| s.name.clone());
            }
            let slots: Vec<(Option<String>, String)> = bp
                .slots
                .iter()
                .map(|s| (Some(s.name.clone()), s.name.clone()))
                .collect();
            kit::choice_row(ui, "Suggest for slot", &mut draft.suggest_slot, &slots);
            kit::text_row(ui, "Suggestion label", &mut draft.suggest_label);
            kit::text_row(ui, "Suggestion unit", &mut draft.suggest_unit);
            kit::multiline_row(ui, "Formula", &mut draft.suggest_script, false);
            kit::text_row(ui, "Formula source", &mut draft.suggest_source);
            if let Some(problem) = draft.problem_for(DraftKind::Suggest) {
                kit::warning_row(ui, problem);
            }
            let exists = draft
                .suggest_slot
                .as_ref()
                .is_some_and(|s| bp.computes.iter().any(|c| &c.slot == s));
            if ui_kit::button(
                ui,
                if exists {
                    "Save suggestion"
                } else {
                    "Add suggestion"
                },
                Button::Normal,
            )
            .clicked()
            {
                match draft.suggestion() {
                    Ok(c) => {
                        let mut next = bp.clone();
                        let slot = c.slot.clone();
                        upsert(&mut next.computes, c, |x| x.slot == slot);
                        draft.problem = None;
                        draft.sent = Some(DraftKind::Suggest);
                        action = Some(set_blueprint(block, next));
                    }
                    Err(e) => draft.problem = Some((DraftKind::Suggest, e)),
                }
            }
        },
    );
    action
}

/// Edit and Remove for one listed entry `name`; which was clicked.
fn edit_remove(ui: &mut Ui, name: &str) -> (bool, bool) {
    let mut out = (false, false);
    ui.horizontal(|ui| {
        out.0 = ui_kit::button(ui, "Edit", Button::Small)
            .on_hover_text(format!("Load {name} into the form below to change it"))
            .clicked();
        out.1 = ui_kit::button(ui, "Remove", Button::Small)
            .on_hover_text(format!("Remove {name} from the blueprint"))
            .clicked();
    });
    out
}
