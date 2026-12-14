//! The Instance card of the selected instance: INSTANCE (designator,
//! component, position, orientation, units), PROPERTIES, PART and PIN
//! FUNCTIONS. Every field commits live as one typed command and one undo
//! step (docs/sidebar-ia.md, principle 13); there is no Apply. Remove… is
//! the card's footer, and findings are counted in its issue slot.
use super::{FieldBuffer, Live, SchematicEditor, focus_left, live};
use crate::kit;
use crate::refusal::{self, Origin};
use crate::resolve_parts;
use sparksmith_core::completeness::{PurchasingState, purchasing};
use sparksmith_core::fields::{PropertyEdit, PropertyInput};
use sparksmith_core::functions::{FunctionEdit, TerminalFunctions};
use sparksmith_core::instances::UnitState;
use sparksmith_core::library::{Rotation, Terminal};
use sparksmith_core::model::CompanionTarget;
use sparksmith_core::{
    ComponentRef, Engine, Id, InstanceCommand, Operation, Project, schematic::SchematicCommand,
    updates::Change,
};
use sparksmith_ui::ui_kit::{self, Button};

/// The occurrence rotations the instance properties offer.
const ROTATIONS: [(Rotation, &str); 4] = [
    (Rotation::R0, "0°"),
    (Rotation::R90, "90°"),
    (Rotation::R180, "180°"),
    (Rotation::R270, "270°"),
];

/// Format a typed [`CompanionTarget`] as `"U1"` or `"U1:VDD"` for the text row.
pub(super) fn format_companion_target(
    project: &Project,
    target: Option<CompanionTarget>,
) -> String {
    let Some(target) = target else {
        return String::new();
    };
    let Some(host) = project.instance(target.instance) else {
        return String::new();
    };
    if let Some(tid) = target.terminal
        && let Some(comp) = project.library.component(host.component)
        && let Some(term) = comp.definition.terminal(tid)
    {
        return format!("{}:{}", host.designator, term.name);
    }
    host.designator.clone()
}

/// Parse `"U1"` or `"U1:VDD"` into a typed [`CompanionTarget`].
fn parse_companion_target(
    project: &Project,
    self_id: Id,
    self_des: &str,
    raw: &str,
) -> Result<Option<CompanionTarget>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let (des_part, term_part) = match trimmed.split_once(':') {
        Some((d, t)) => (d.trim(), Some(t.trim())),
        None => (trimmed, None),
    };
    if des_part.is_empty() {
        return Err("Enter a designator such as U1 or U1:VDD".into());
    }
    let host = project
        .instances
        .iter()
        .find(|i| i.designator.eq_ignore_ascii_case(des_part))
        .ok_or_else(|| format!("No component named {des_part}"))?;
    if host.id == self_id {
        return Err(format!("{self_des} cannot be a companion of itself"));
    }
    let terminal = if let Some(term_name) = term_part {
        if term_name.is_empty() {
            return Err("Enter a pin name after ':'".into());
        }
        let comp = project
            .library
            .component(host.component)
            .ok_or_else(|| format!("Component {} is missing from library", host.designator))?;
        let found = comp
            .definition
            .terminals
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(term_name))
            .ok_or_else(|| format!("{} has no pin named {term_name}", host.designator))?;
        Some(found.id)
    } else {
        None
    };
    Ok(Some(CompanionTarget {
        instance: host.id,
        terminal,
    }))
}

impl SchematicEditor {
    pub(super) fn instance_sections(
        &mut self,
        ui: &mut egui::Ui,
        engine: &Engine,
        instance: &sparksmith_core::ComponentInstance,
    ) -> Option<Operation> {
        let project = engine.project();
        let units = self
            .report(engine)
            .map(|r| {
                r.units
                    .iter()
                    .map(|u| (u.label.clone(), u.state))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut output = None;
        let mut update_clicked = None;
        kit::section(ui, "instance", "Instance", true, None, |ui| {
            output = self.designator_row(ui, instance);
            let component = project.library.component(instance.component).map_or_else(
                || format!("missing · {}", instance.component.revision),
                |c| format!("{} · {}", c.meta.name, instance.component.revision),
            );
            kit::value_row(ui, "Component", &component);
            self.instance_block_row(ui, project, instance.id);
            let newer = project
                .library
                .latest(instance.component.id)
                .map(|(_, r)| r)
                .filter(|r| *r > instance.component.revision);
            let offered = self
                .updates
                .iter()
                .find(|u| {
                    u.local.id == instance.component.id
                        && (u.latest > u.origin.revision || u.advisory.is_some())
                })
                .cloned();
            if let Some(u) = &offered
                && u.advisory.is_some()
            {
                let comp_name = project
                    .library
                    .component(instance.component)
                    .map_or_else(String::new, |c| c.meta.name.clone());
                if let Some(pick) = crate::issues::render_advisory_banner(ui, u, &comp_name) {
                    self.library_update = Some((instance.id, pick));
                }
            }
            let text = match (newer, &offered) {
                (Some(r), _) => Some(format!("{r} available in the project")),
                (None, Some(u)) if u.latest > u.origin.revision => {
                    Some(format!("{} available from {}", u.latest, u.source))
                }
                _ => None,
            };
            if let Some(text) = text
                && kit::summary_row(ui, &text, Some("Update…"))
            {
                update_clicked = Some((newer, offered.clone()));
            }
            output = output.take().or(self.placement_rows(ui, project));
            output = output.take().or(self.companion_row(ui, project, instance));
            // Unit rows only when the component has several.
            if units.len() > 1 {
                for (label, state) in &units {
                    kit::value_row(
                        ui,
                        &format!("Unit {label}"),
                        match state {
                            UnitState::Placed { .. } => "placed",
                            UnitState::Unplaced => "not placed",
                            UnitState::Unused => "unused",
                        },
                    );
                }
            }
        });
        match update_clicked {
            Some((Some(revision), _)) => {
                let change = Change::ComponentRevision {
                    instances: vec![instance.id],
                    target: ComponentRef::new(instance.component.id, revision),
                    resolutions: Default::default(),
                };
                self.review_update(engine, change, None);
                return None;
            }
            Some((None, Some(update))) => {
                let name = project
                    .library
                    .component(instance.component)
                    .map_or_else(String::new, |c| c.meta.name.clone());
                self.library_update = Some((
                    instance.id,
                    crate::library_sources::FolderPick {
                        library: update.origin.library,
                        lineage: update.origin.lineage,
                        revision: update.latest,
                        name,
                    },
                ));
            }
            _ => {}
        }
        // ASSEMBLY right under PROPERTIES (the value stays first in reach,
        // even in a small window), ahead of PART, PIN FUNCTIONS and Marking,
        // so a normal-height window shows it without scrolling.
        output = output.or(self.property_rows(ui, project, instance));
        if let Some(Operation::Instance(InstanceCommand::SetProperties { instance, edits })) =
            &output
            && let Some((binding, local)) = project.sheet_binding(*instance)
            && project.sheets.uses.iter().any(|u| {
                u.definition == binding.definition
                    && u.parts.get(&local).is_some_and(|id| id != instance)
            })
        {
            let change = Change::Instance {
                edit: sparksmith_core::updates::InstanceChange::SetProperties {
                    instance: *instance,
                    edits: edits.clone(),
                },
            };
            return self.stage_update(engine, change);
        }
        if !instance.ties.is_empty() {
            let id = ui.make_persistent_id(("tie-group", instance.id));
            let mut group = ui.ctx().data(|d| d.get_temp::<sparksmith_core::TieId>(id));
            output = output.or(crate::ties::card(
                ui,
                engine,
                instance,
                &self.reports,
                &mut group,
                None,
            ));
            if let Some(group) = group {
                ui.ctx().data_mut(|d| d.insert_temp(id, group));
            }
        }
        output = output.or(crate::variants::assembly_section(ui, project, instance));
        output = output.or(self.part_section(ui, engine, instance));
        output = output.or(self.function_section(ui, engine, instance));
        // C6: the docked pin-mux panel, opened by Pin assignment… above;
        // D6: the Marking row.
        output = output.or(crate::pin_mux::entry(ui, engine, instance));
        output.or(super::marking_row::row(ui, engine, instance))
    }

    /// The designator field: `instance.set_designator` on Enter or focus
    /// loss; a refusal (a designator in use) shows under it.
    fn designator_row(
        &mut self,
        ui: &mut egui::Ui,
        instance: &sparksmith_core::ComponentInstance,
    ) -> Option<Operation> {
        let response = kit::text_row(ui, "Designator", &mut self.draft_reference);
        let changed = self.draft_reference.trim() != instance.designator;
        let invalid = self
            .draft_reference
            .trim()
            .is_empty()
            .then_some("Enter a designator, such as R1");
        match live(ui, &response, &mut self.refused, changed, invalid) {
            Live::Commit => {
                refusal::mark(ui.ctx(), Origin::Field(response.id));
                Some(Operation::Instance(InstanceCommand::SetDesignator {
                    instance: instance.id,
                    designator: self.draft_reference.trim().to_owned(),
                }))
            }
            Live::Revert => {
                self.draft_reference = instance.designator.clone();
                None
            }
            Live::Idle => None,
        }
    }

    /// The companion / decoupling target field (`"U1"` or `"U1:VDD"`):
    /// `instance.set_companion` on Enter or focus loss; empty clears it.
    fn companion_row(
        &mut self,
        ui: &mut egui::Ui,
        project: &Project,
        instance: &sparksmith_core::ComponentInstance,
    ) -> Option<Operation> {
        let initial_error = parse_companion_target(
            project,
            instance.id,
            &instance.designator,
            &self.draft_companion,
        )
        .err();
        let response = kit::checked_text_row(
            ui,
            "Companion of",
            &mut self.draft_companion,
            "e.g. U1 or U1:VDD",
            initial_error.is_some(),
        );
        crate::app::help_sheet::region(ui, response.rect, "entry/instance.set_companion", 3);
        let parsed = parse_companion_target(
            project,
            instance.id,
            &instance.designator,
            &self.draft_companion,
        );
        let error = parsed.as_ref().err().cloned();
        let current = format_companion_target(project, instance.companion_of);
        let changed = self.draft_companion.trim() != current.as_str();
        match live(ui, &response, &mut self.refused, changed, error.as_deref()) {
            Live::Commit => {
                if let Ok(target) = parsed {
                    refusal::mark(ui.ctx(), Origin::Field(response.id));
                    Some(Operation::Instance(InstanceCommand::SetCompanion {
                        instance: instance.id,
                        target,
                    }))
                } else {
                    None
                }
            }
            Live::Revert => {
                self.draft_companion = format_companion_target(project, instance.companion_of);
                None
            }
            Live::Idle => None,
        }
    }

    /// Position, rotation and mirror of the picked occurrence. The X/Y pair
    /// commits together as one `symbol.move_unit` when focus leaves the
    /// pair; rotation and mirror commit at once as `symbol.orient_unit`.
    fn placement_rows(&mut self, ui: &mut egui::Ui, project: &Project) -> Option<Operation> {
        let occurrence = self
            .selected_occurrence
            .and_then(|o| project.occurrence(o))?;
        let mut output = None;
        let row = ui
            .scope(|ui| {
                kit::pair_row(
                    ui,
                    "Position",
                    &mut self.draft_position,
                    "mm",
                    -10_000.0..=10_000.0,
                );
            })
            .response;
        let position_id = ui.scope_id().with("position");
        if let Some(message) = refusal::claim(ui.ctx(), Origin::Field(position_id)) {
            self.refused = Some((position_id, message));
        }
        match focus_left(ui, position_id.with("focus"), row.rect) {
            Some(true) => self.draft_position = occurrence.position.to_mm_f64(),
            Some(false) if self.draft_position != occurrence.position.to_mm_f64() => {
                refusal::mark(ui.ctx(), Origin::Field(position_id));
                output = super::sheet_nm(self.draft_position).map(|position| {
                    Operation::Schematic(SchematicCommand::MoveUnit {
                        occurrence: occurrence.id,
                        position,
                    })
                });
            }
            _ => {}
        }
        if let Some((id, message)) = &self.refused
            && *id == position_id
        {
            kit::field_error(ui, &row, message, false);
        }
        if kit::choice_row(
            ui,
            "Rotation",
            &mut self.draft_rotation,
            &ROTATIONS.map(|(r, l)| (r, l.to_owned())),
        ) {
            output = output.or(Some(Operation::Schematic(SchematicCommand::OrientUnit {
                occurrence: occurrence.id,
                rotation: self.draft_rotation,
                mirror: occurrence.mirror,
            })));
        }
        if kit::check_row(ui, "Mirror", &mut self.draft_mirror) {
            output = output.or(Some(Operation::Schematic(SchematicCommand::OrientUnit {
                occurrence: occurrence.id,
                rotation: occurrence.rotation,
                mirror: self.draft_mirror,
            })));
        }
        output
    }

    /// One field per shown property. A field commits its own
    /// `instance.set_properties` edit on Enter or focus loss; an empty box
    /// returns it to the component's default. Text the core parser rejects
    /// is marked under the field and never sent.
    fn property_rows(
        &mut self,
        ui: &mut egui::Ui,
        project: &Project,
        instance: &sparksmith_core::ComponentInstance,
    ) -> Option<Operation> {
        let mut output = None;
        let count = self.draft_fields.len();
        kit::section(ui, "properties", "Properties", true, Some(count), |ui| {
            if self.draft_fields.is_empty() {
                kit::hint(ui, "This component shows no fields on its symbol", "");
            }
            for index in 0..self.draft_fields.len() {
                let Some(buffer) = self.draft_fields.get_mut(index) else {
                    continue;
                };
                let marked = typed_error(project, buffer).is_some();
                let response =
                    kit::checked_text_row(ui, &buffer.label, &mut buffer.text, "default", marked);
                crate::app::help_sheet::region(
                    ui,
                    response.rect,
                    "entry/instance.set_properties",
                    3,
                );
                // Checked against this frame's text, so Enter never sends
                // what the parser rejects.
                let error = typed_error(project, buffer);
                let changed = buffer.text.trim() != buffer.loaded;
                let buffer = buffer.clone();
                match live(ui, &response, &mut self.refused, changed, error.as_deref()) {
                    Live::Commit => {
                        refusal::mark(ui.ctx(), Origin::Field(response.id));
                        self.purchasing_watch =
                            Some((instance.id, purchasing(project, instance).state));
                        output = Some(Operation::Instance(InstanceCommand::SetProperties {
                            instance: instance.id,
                            edits: vec![PropertyEdit {
                                field: buffer.field,
                                input: if buffer.text.trim().is_empty() {
                                    PropertyInput::Inherit
                                } else {
                                    PropertyInput::Text(buffer.text.clone())
                                },
                            }],
                        }));
                    }
                    Live::Revert => {
                        if let Some(b) = self.draft_fields.get_mut(index) {
                            b.text = b.loaded.clone();
                        }
                    }
                    Live::Idle => {
                        // Before it commits: whether the value contradicts
                        // the pinned Part (it then becomes an Issue).
                        if error.is_none()
                            && let Some(hint) = part_hint(project, instance, &buffer)
                        {
                            kit::warning_row(ui, &hint);
                        }
                    }
                }
            }
        });
        output
    }

    /// The instance's manufacturer part as one row with Choose… (the
    /// palette in assign mode), and Clear (`instance.assign_part` without
    /// a Part) when one is chosen. Why purchasing is unresolved is in
    /// Issues.
    fn part_section(
        &mut self,
        ui: &mut egui::Ui,
        engine: &Engine,
        instance: &sparksmith_core::ComponentInstance,
    ) -> Option<Operation> {
        let purchasing = self.report(engine).map(|r| r.purchasing.clone());
        let mut output = None;
        let mut choose = false;
        kit::section(ui, "part", "Part", true, None, |ui| {
            let named = match (&purchasing, instance.part) {
                (Some(p), Some(r)) => match (&p.manufacturer, &p.mpn) {
                    (Some(m), Some(mpn)) => format!("{m} {mpn} · {}", r.revision),
                    _ => r.to_string(),
                },
                (None, Some(r)) => r.to_string(),
                (_, None) => "None".to_owned(),
            };
            let shown = match purchasing.as_ref().map(|p| p.state) {
                Some(PurchasingState::Resolved) => named,
                _ => format!("{named} · unresolved"),
            };
            choose = kit::summary_row(ui, &shown, Some("Choose…"));
            if instance.part.is_some() {
                kit::actions(ui, |ui| {
                    if ui_kit::button(ui, "Clear", Button::Normal)
                        .on_hover_text("Return the instance to a generic component")
                        .clicked()
                    {
                        output = Some(resolve_parts::assign(vec![instance.id], None));
                    }
                });
            }
        });
        if choose {
            self.palette.open_assign(
                resolve_parts::query_for(engine, instance.id),
                vec![instance.id],
            );
        }
        output
    }

    /// PIN FUNCTIONS, folded by default unless the component declares
    /// peripherals: Pin assignment… (C6) when it does, a live choice per
    /// multi-function terminal, then the fixed terminals read-only. A terminal with no
    /// active function is an Issue, not a line here.
    fn function_section(
        &mut self,
        ui: &mut egui::Ui,
        engine: &Engine,
        instance: &sparksmith_core::ComponentInstance,
    ) -> Option<Operation> {
        let project = engine.project();
        let Ok(resolved) = sparksmith_core::instances::resolve(&project.library, instance) else {
            return None;
        };
        let terminals: Vec<(&Terminal, &TerminalFunctions)> = resolved
            .component
            .definition
            .terminals
            .iter()
            .filter_map(|t| t.functions().map(|f| (t, f)))
            .collect();
        if terminals.is_empty() {
            return None;
        }
        let (choices, fixed): (Vec<_>, Vec<_>) = terminals
            .into_iter()
            .partition(|(_, f)| f.functions.len() > 1);
        let mut output = None;
        let count = choices.len() + fixed.len();
        // C6: a component with peripherals opens on Pin assignment….
        let peripherals = !resolved.component.definition.resources.is_empty();
        kit::section(
            ui,
            "functions",
            "Pin functions",
            peripherals,
            Some(count),
            |ui| {
                crate::pin_mux::row(ui, engine, instance);
                for (terminal, functions) in &choices {
                    let default = functions
                        .design_default
                        .and_then(|d| functions.functions.iter().find(|f| f.id == d))
                        .map_or_else(
                            || "Unselected".to_owned(),
                            |f| format!("Default ({})", f.label),
                        );
                    let mut options = vec![(None, default)];
                    options.extend(
                        functions
                            .functions
                            .iter()
                            .map(|f| (Some(f.id), f.label.clone())),
                    );
                    let mut value = instance.functions.get(&terminal.id).copied();
                    if kit::choice_row(ui, &terminal.name, &mut value, &options) {
                        output = Some(Operation::Instance(InstanceCommand::SelectFunctions {
                            instance: instance.id,
                            edits: vec![FunctionEdit {
                                terminal: terminal.id,
                                function: value,
                            }],
                        }));
                    }
                }
                for (terminal, functions) in &fixed {
                    let label = functions
                        .functions
                        .first()
                        .map_or("—", |f| f.label.as_str());
                    kit::value_row(ui, &terminal.name, &format!("{label} · fixed"));
                }
            },
        );
        output
    }
}

/// While a value is typed and before it commits: whether it contradicts
/// the instance's pinned Part, through the same `fields::satisfies`
/// comparison purchasing uses ("EX-R0603-10K0-F is rated 10 kΩ").
fn part_hint(
    project: &Project,
    instance: &sparksmith_core::ComponentInstance,
    buffer: &FieldBuffer,
) -> Option<String> {
    let text = buffer.text.trim();
    if text.is_empty() || text == buffer.loaded {
        return None;
    }
    let library = &project.library;
    let part = &library.part(instance.part?)?.definition;
    let view = library.field_view(buffer.revision)?;
    let value_type = view.field.definition.value_type.clone();
    let value = sparksmith_core::fields::parse_value(text, &value_type, view.kind_body()).ok()?;
    let mpn = &part.mpn;
    let Some(spec) = part.specs.iter().find(|s| s.field.id == buffer.field) else {
        return Some(format!("{mpn} does not rate {}", buffer.label));
    };
    let spec_view = library.field_view(spec.field)?;
    let requirement = sparksmith_core::fields::Requirement {
        field: buffer.revision,
        label: buffer.label.clone(),
        value,
        value_type,
        nominal: None,
    };
    let findings = requirement.satisfied_by(spec, &spec_view.field.definition.value_type);
    let finding = findings.first()?;
    let rated = sparksmith_core::fields::display(
        &spec.value,
        &spec_view.field.definition.value_type,
        spec_view.kind_body(),
    );
    Some(match finding.code.as_str() {
        "part.spec_mismatch" => format!("{mpn} is rated {rated}"),
        _ => format!("{text} cannot be checked against {mpn}"),
    })
}

/// Why the typed text would be rejected, from the same core parser the
/// engine applies; the engine still decides when the edit is sent.
fn typed_error(project: &Project, buffer: &FieldBuffer) -> Option<String> {
    let text = buffer.text.trim();
    if text.is_empty() || text == buffer.loaded {
        return None;
    }
    let view = project.library.field_view(buffer.revision)?;
    sparksmith_core::fields::parse_value(
        &buffer.text,
        &view.field.definition.value_type,
        view.kind_body(),
    )
    .err()
    .map(|e| e.to_string())
}
