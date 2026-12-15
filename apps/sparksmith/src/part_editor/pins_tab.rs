//! Slice C5: the Pins tab (between Symbol and Footprint) with its Table,
//! Peripherals and Rules sub-views, and its Properties card for the
//! selected terminal, function, peripheral or rule. Owned by C5, with
//! `pins_table.rs` and `rules_editor.rs` (docs/component-model.md, pin functions as built).
//!
//! Every edit changes the working copy and travels through the editor's
//! one commit (`library.edit`, one undo step per finished edit), exactly as
//! the Symbol tab's cards do. Paste table… plans with
//! `library.pinout_preview` and applies with `library.pinout_apply`, the
//! commands agents use. Confirming an imported row removes it from the
//! component's import review (founder decision F8).
use super::pin_metadata;
use super::pins_table::{self, Filter, Lit, PasteFlow, PinsTable, TableEvent};
use super::rules_editor::{self, RulesEditor, RulesEvent};
use super::symbol_card::{
    CLASS_CHOICES, ClassChoice, DIRECTIONS, SIGNALS, add_function, allocate_local, set_class,
};
use super::{PartEditor, sentence};
use crate::kit::{self, severity::Level};
use crate::refusal::{self, Origin};
use egui::{Rect, Ui, UiBuilder, vec2};
use sparksmith_core::functions::rules::{MAX_PIN_RULES, PinRule, PinRuleScript};
use sparksmith_core::functions::{
    GpioRef, MAX_KIND, MAX_RESOURCES, MAX_ROLES, MuxCode, PinOption, Pull, Resource, ResourceRole,
    Role,
    pin_config::{MAX_GPIO_PORT, MAX_MUX_CODE, MAX_MUX_TABLE, MAX_OPTION_VALUES},
};
use sparksmith_core::ids::MAX_LABEL;
use sparksmith_core::library::ComponentDefinition;
use sparksmith_core::library::pinout::{PinoutApply, PinoutTarget};
use sparksmith_core::{
    Engine, FunctionId, LibraryCommand, Operation, Query, QueryResult, ResourceId, RoleId, RuleId,
    TerminalId,
};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button};

/// The tab's three sub-views.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SubView {
    #[default]
    Table,
    Peripherals,
    Rules,
}

impl SubView {
    const ALL: [(SubView, &'static str); 3] = [
        (SubView::Table, "Table"),
        (SubView::Peripherals, "Peripherals"),
        (SubView::Rules, "Rules"),
    ];
}

/// What the Pins card edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Subject {
    Terminal(TerminalId),
    Function(TerminalId, FunctionId),
    Peripheral(ResourceId),
    Rule(RuleId),
}

/// The tab's state.
#[derive(Default)]
pub struct PinsTab {
    pub table: PinsTable,
    pub rules: RulesEditor,
    pub view: SubView,
    pub subject: Option<Subject>,
}

impl PinsTab {
    /// Show `terminal` in the table with its card (the Symbol tab's
    /// terminal card hands off here).
    pub fn show_terminal(&mut self, terminal: TerminalId) {
        self.view = SubView::Table;
        self.subject = Some(Subject::Terminal(terminal));
        self.table.paste = None;
    }

    fn lit(&self) -> Lit {
        match self.subject {
            Some(Subject::Terminal(t)) => Lit {
                terminal: Some(t),
                ..Lit::default()
            },
            Some(Subject::Function(t, f)) => Lit {
                terminal: Some(t),
                function: Some(f),
                ..Lit::default()
            },
            Some(Subject::Peripheral(p)) => Lit {
                peripheral: Some(p),
                ..Lit::default()
            },
            Some(Subject::Rule(_)) | None => Lit::default(),
        }
    }
}

/// Whether `subject` still names an object of `component`.
fn exists(component: &ComponentDefinition, subject: Subject) -> bool {
    match subject {
        Subject::Terminal(t) => component.terminal(t).is_some(),
        Subject::Function(t, f) => component
            .terminal(t)
            .and_then(|t| t.functions())
            .is_some_and(|d| d.function(f).is_some()),
        Subject::Peripheral(p) => component.resources.iter().any(|r| r.id == p),
        Subject::Rule(r) => component.pin_rules.iter().any(|rule| rule.id == r),
    }
}

/// A label `stem N` not used by `taken`.
fn unique_label<'a>(stem: &str, taken: impl Iterator<Item = &'a str> + Clone) -> String {
    (1..)
        .map(|n| format!("{stem} {n}"))
        .find(|label| !taken.clone().any(|t| t.eq_ignore_ascii_case(label)))
        .unwrap_or_default()
}

/// Add a peripheral with one role, both with fresh IDs.
pub fn add_peripheral(component: &mut ComponentDefinition) -> Result<ResourceId, &'static str> {
    if component.resources.len() >= MAX_RESOURCES {
        return Err("A component has at most 256 peripherals");
    }
    let id = ResourceId(allocate_local(component).ok_or("Peripheral identity exhausted")?);
    let role = RoleId(allocate_local(component).ok_or("Role identity exhausted")?);
    let label = unique_label(
        "peripheral",
        component.resources.iter().map(|r| r.label.as_str()),
    );
    component.resources.push(Resource {
        id,
        label,
        kind: None,
        interface: None,
        roles: vec![Role {
            id: role,
            label: "role 1".into(),
            capacity: 1,
            required_when_used: false,
            signal: None,
            interface_role: None,
        }],
    });
    Ok(id)
}

/// Add a role to a peripheral with a fresh ID.
pub fn add_role(component: &mut ComponentDefinition, resource: ResourceId) -> Result<(), String> {
    let count = component
        .resources
        .iter()
        .find(|r| r.id == resource)
        .map(|r| r.roles.len())
        .ok_or("No such peripheral")?;
    if count >= MAX_ROLES {
        return Err(format!("A peripheral has at most {MAX_ROLES} roles"));
    }
    let id = RoleId(allocate_local(component).ok_or("Role identity exhausted")?);
    let resource = component
        .resources
        .iter_mut()
        .find(|r| r.id == resource)
        .ok_or("No such peripheral")?;
    let label = unique_label("role", resource.roles.iter().map(|r| r.label.as_str()));
    resource.roles.push(Role {
        id,
        label,
        capacity: 1,
        required_when_used: false,
        signal: None,
        interface_role: None,
    });
    Ok(())
}

/// Remove a peripheral, or one of its roles, and every function's claim on
/// what was removed, so no function names a role that is gone.
pub fn remove_peripheral(
    component: &mut ComponentDefinition,
    resource: ResourceId,
    role: Option<RoleId>,
) {
    match role {
        None => component.resources.retain(|r| r.id != resource),
        Some(role) => {
            if let Some(r) = component.resources.iter_mut().find(|r| r.id == resource) {
                r.roles.retain(|x| x.id != role);
            }
        }
    }
    for terminal in &mut component.terminals {
        if let sparksmith_core::library::TerminalClass::Electrical(functions) = &mut terminal.class
        {
            for function in &mut functions.functions {
                let gone = function.resource_role.is_some_and(|rr| {
                    rr.resource == resource && role.is_none_or(|role| rr.role == role)
                });
                if gone {
                    function.resource_role = None;
                }
            }
        }
    }
}

/// Add a pin rule with a fresh ID, a unique label and the starter script.
pub fn add_rule(component: &mut ComponentDefinition) -> Result<RuleId, &'static str> {
    if component.pin_rules.len() >= MAX_PIN_RULES {
        return Err("A component has at most 1024 pin rules");
    }
    let id = RuleId(allocate_local(component).ok_or("Rule identity exhausted")?);
    let label = unique_label("rule", component.pin_rules.iter().map(|r| r.label.as_str()));
    component.pin_rules.push(PinRule {
        id,
        label,
        script: PinRuleScript {
            source: rules_editor::NEW_RULE_SOURCE.into(),
        },
        source: None,
    });
    Ok(id)
}

/// What Confirm shown rows confirms, named: the rows by terminal name, at
/// most twelve, and how many of them the import flagged uncertain.
pub fn confirm_shown_tip(rows: &[&sparksmith_core::library::Terminal], flagged: usize) -> String {
    const NAMED: usize = 12;
    let names: Vec<&str> = rows.iter().take(NAMED).map(|t| t.name.as_str()).collect();
    let more = rows.len().saturating_sub(NAMED);
    let more = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    let flagged = match flagged {
        0 => String::new(),
        1 => "; 1 of them was flagged uncertain".to_owned(),
        n => format!("; {n} of them were flagged uncertain"),
    };
    format!(
        "You checked these rows against the datasheet: {}{more}{flagged}",
        names.join(", ")
    )
}

/// Confirm an imported row: it leaves the import review (F8). An empty
/// review is removed.
pub fn confirm_row(component: &mut ComponentDefinition, terminal: TerminalId) {
    if let Some(review) = component.review.as_deref_mut() {
        review.unreviewed.remove(&terminal);
        review.uncertain.remove(&terminal);
        if review.is_empty() {
            component.review = None;
        }
    }
}

/// Move function `index` of a terminal one place earlier (`-1`) or later
/// (`1`); IDs are kept, order is presentation only.
pub fn move_function(
    component: &mut ComponentDefinition,
    terminal: TerminalId,
    function: FunctionId,
    later: bool,
) {
    let Some(sparksmith_core::library::TerminalClass::Electrical(functions)) = component
        .terminals
        .iter_mut()
        .find(|t| t.id == terminal)
        .map(|t| &mut t.class)
    else {
        return;
    };
    let Some(index) = functions.functions.iter().position(|f| f.id == function) else {
        return;
    };
    let other = if later {
        index.checked_add(1)
    } else {
        index.checked_sub(1)
    };
    if let Some(other) = other.filter(|o| *o < functions.functions.len()) {
        functions.functions.swap(index, other);
    }
}

/// A text row whose value is stored only when `problem` finds none:
/// invalid text stays in the field, marked, until fixed or Esc. Returns
/// the new valid text when it differs from `current`.
pub(super) fn checked_row(
    ui: &mut Ui,
    label: &str,
    current: &str,
    hint: &str,
    problem: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let key = ui.scope_id().with(("checked", label));
    let mut text = ui
        .data(|d| d.get_temp::<String>(key))
        .unwrap_or_else(|| current.to_owned());
    let invalid = problem(&text).is_some();
    let response = kit::row(ui, label, |ui| {
        kit::text_field(ui, label, &mut text, hint, invalid)
    });
    let escaped = response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape));
    if escaped {
        ui.data_mut(|d| d.remove::<String>(key));
        return None;
    }
    match problem(&text) {
        None => {
            if response.has_focus() {
                ui.data_mut(|d| d.insert_temp(key, text.clone()));
            } else {
                ui.data_mut(|d| d.remove::<String>(key));
            }
            (text != current).then_some(text)
        }
        Some(message) => {
            ui.data_mut(|d| d.insert_temp(key, text.clone()));
            kit::field_error(ui, &response, &message, true);
            None
        }
    }
}

fn byte_limit(limit: usize, what: &'static str) -> impl Fn(&str) -> Option<String> {
    move |text: &str| {
        (text.trim().len() > limit).then(|| format!("{what} has at most {limit} bytes"))
    }
}

impl PartEditor {
    /// Drop a Pins subject that no longer exists (undo, another component).
    fn pins_validate(&mut self) {
        let Some(set) = &self.draft else {
            self.pins.subject = None;
            return;
        };
        if let Some(subject) = self.pins.subject
            && !exists(&set.component, subject)
        {
            self.pins.subject = None;
        }
    }

    /// The Pins tab canvas: sub-view switch and actions, then the table,
    /// the peripherals or the rules, or the open Paste table… flow.
    pub(super) fn pins_canvas(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        engine: &Engine,
    ) -> Option<Operation> {
        self.pins_validate();
        if self.draft.is_none() {
            ui.put(rect, egui::Label::new("No component draft"));
            return None;
        }
        let t = Tokens::get();
        let inner = rect.shrink2(vec2(t.space_16, t.space_12));
        let mut child = ui.new_child(
            UiBuilder::new()
                .max_rect(inner)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        child.set_clip_rect(inner.intersect(ui.clip_rect()));
        self.pins_toolbar(&mut child);
        child.add_space(t.space_8);
        if self.pins.table.paste.is_some() {
            return self.paste_dialog(&mut child, engine);
        }
        match self.pins.view {
            SubView::Table => self.pins_table_view(&mut child),
            SubView::Peripherals => self.peripherals_view(&mut child),
            SubView::Rules => self.rules_view(&mut child),
        }
        None
    }

    fn pins_toolbar(&mut self, ui: &mut Ui) {
        let t = Tokens::get();
        let paste_open = self.pins.table.paste.is_some();
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), t.control_height),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                for (view, label) in SubView::ALL {
                    let on = self.pins.view == view && !paste_open;
                    let look = if on {
                        Button::SmallSelected
                    } else {
                        Button::Small
                    };
                    if ui_kit::button(ui, label, look).clicked() {
                        self.pins.view = view;
                        self.pins.table.paste = None;
                    }
                }
                // The canvas keeps its top-right corner for the issue pill.
                ui.add_space(t.space_24);
                {
                    match self.pins.view {
                        SubView::Table => {
                            let open = ui_kit::button(
                                ui,
                                "Paste table…",
                                Button::Enabled(!paste_open),
                            )
                            .on_hover_text(
                                "Map the columns of a pasted pin table, preview, then apply",
                            )
                            .clicked();
                            if open {
                                self.pins.table.paste = Some(PasteFlow::new());
                            }
                        }
                        SubView::Peripherals => {
                            let add = ui_kit::button(ui, "Add peripheral", Button::Enabled(true))
                                .on_hover_text("A hardware instance, such as USART1, with roles")
                                .clicked();
                            if add && let Some(set) = self.draft.as_mut() {
                                match add_peripheral(&mut set.component) {
                                    Ok(id) => self.pins.subject = Some(Subject::Peripheral(id)),
                                    Err(message) => self.tell(Level::Error, message),
                                }
                            }
                        }
                        SubView::Rules => {
                            let add = ui_kit::button(ui, "Add rule", Button::Enabled(true))
                                .on_hover_text("A Rhai script over the pin assignment")
                                .clicked();
                            if add && let Some(set) = self.draft.as_mut() {
                                match add_rule(&mut set.component) {
                                    Ok(id) => self.pins.subject = Some(Subject::Rule(id)),
                                    Err(message) => self.tell(Level::Error, message),
                                }
                            }
                        }
                    }
                }
            },
        );
    }

    fn pins_table_view(&mut self, ui: &mut Ui) {
        let t = Tokens::get();
        let Some(set) = self.draft.as_ref() else {
            return;
        };
        let component = &set.component;
        let waiting = pins_table::unreviewed_count(component);
        let wide = ui.available_width() >= 720.0;
        let field_width = if wide { 240.0 } else { ui.available_width() };
        let mut filter = self.pins.table.filter;
        let chips = |ui: &mut Ui, filter: &mut Filter| {
            for choice in Filter::ALL {
                let label = if choice == Filter::Unreviewed {
                    format!("{} {waiting}", choice.label())
                } else {
                    choice.label().to_owned()
                };
                let look = if *filter == choice {
                    Button::SmallSelected
                } else {
                    Button::Small
                };
                if ui_kit::button(ui, label, look).clicked() {
                    *filter = choice;
                }
            }
        };
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), t.control_height),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.allocate_ui(vec2(field_width, t.control_height), |ui| {
                    kit::filter_field(
                        ui,
                        ui.scope_id().with("pins-filter"),
                        &mut self.pins.table.query,
                        "Filter pins and functions",
                        false,
                        pins_table::MAX_QUERY,
                    );
                });
                if wide {
                    ui.add_space(t.space_8);
                    chips(ui, &mut filter);
                }
            },
        );
        if !wide {
            ui.add_space(t.space_4);
            ui.allocate_ui_with_layout(
                vec2(ui.available_width(), t.control_height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| chips(ui, &mut filter),
            );
        }
        self.pins.table.filter = filter;
        ui.add_space(t.space_4);
        let rows: Vec<usize> = component
            .terminals
            .iter()
            .enumerate()
            .filter(|(_, terminal)| {
                pins_table::matches(
                    component,
                    terminal,
                    self.pins.table.filter,
                    &self.pins.table.query,
                )
            })
            .map(|(i, _)| i)
            .collect();
        if rows.is_empty() {
            kit::hint(
                ui,
                if component.terminals.is_empty() {
                    "No terminals yet: place pins on the Symbol tab or paste a table"
                } else {
                    "No pin matches this filter"
                },
                "Choose All to see every terminal",
            );
            return;
        }
        // Run 4, C4: the shown rows that wait for review, confirmed at once.
        let review = component.review.as_deref();
        let pending: Vec<&sparksmith_core::library::Terminal> = rows
            .iter()
            .filter_map(|i| component.terminals.get(*i))
            .filter(|t| pins_table::unreviewed(review, t.id))
            .collect();
        let mut confirm_shown = Vec::new();
        if !pending.is_empty() {
            let flagged = pending
                .iter()
                .filter(|t| review.is_some_and(|r| r.uncertain.contains(&t.id)))
                .count();
            let label = match pending.len() {
                1 => "Confirm 1 shown row".to_owned(),
                n => format!("Confirm {n} shown rows"),
            };
            let clicked = ui_kit::button(ui, label, Button::Small)
                .on_hover_text(confirm_shown_tip(&pending, flagged))
                .clicked();
            if clicked {
                confirm_shown = pending.iter().map(|t| t.id).collect();
            }
            ui.add_space(t.space_4);
        }
        let pads = pins_table::pads_by_terminal(set);
        let event = pins_table::table(ui, component, &pads, &rows, self.pins.lit());
        if !confirm_shown.is_empty()
            && let Some(set) = self.draft.as_mut()
        {
            for terminal in confirm_shown {
                confirm_row(&mut set.component, terminal);
            }
        }
        self.pins_event(event);
    }

    fn peripherals_view(&mut self, ui: &mut Ui) {
        let Some(set) = self.draft.as_ref() else {
            return;
        };
        let event = pins_table::peripherals(ui, &set.component, self.pins.lit());
        self.pins_event(event);
    }

    fn pins_event(&mut self, event: Option<TableEvent>) {
        match event {
            None => {}
            Some(TableEvent::Terminal(t)) => self.pins.subject = Some(Subject::Terminal(t)),
            Some(TableEvent::Function(t, f)) => self.pins.subject = Some(Subject::Function(t, f)),
            Some(TableEvent::Peripheral(p)) => self.pins.subject = Some(Subject::Peripheral(p)),
            Some(TableEvent::AddFunction(t)) => {
                let Some(set) = self.draft.as_mut() else {
                    return;
                };
                match add_function(&mut set.component, t) {
                    Ok(f) => self.pins.subject = Some(Subject::Function(t, f)),
                    Err(message) => self.tell(Level::Error, message),
                }
            }
        }
    }

    fn rules_view(&mut self, ui: &mut Ui) {
        let t = Tokens::get();
        let Some(set) = self.draft.as_mut() else {
            return;
        };
        let full = ui.available_rect_before_wrap();
        let list_width = (full.width() * 0.3).clamp(160.0, 280.0);
        let list = Rect::from_min_size(full.min, vec2(list_width, full.height()));
        let body = Rect::from_min_max(
            egui::pos2((list.right() + t.space_16).min(full.right()), full.top()),
            full.max,
        );
        let selected = match self.pins.subject {
            Some(Subject::Rule(r)) => Some(r),
            _ => None,
        };
        let event = ui
            .scope_builder(UiBuilder::new().max_rect(list), |ui| {
                rules_editor::rule_list(ui, &set.component, &mut self.pins.rules, selected)
            })
            .inner;
        if let Some(RulesEvent::Select(r)) = event {
            self.pins.subject = Some(Subject::Rule(r));
        }
        ui.scope_builder(UiBuilder::new().max_rect(body), |ui| {
            egui::ScrollArea::vertical()
                .id_salt("pins-rule-body")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let selected = match self.pins.subject {
                        Some(Subject::Rule(r)) => Some(r),
                        _ => None,
                    };
                    match selected
                        .and_then(|r| set.component.pin_rules.iter_mut().find(|rule| rule.id == r))
                    {
                        Some(rule) => {
                            kit::form(ui, |ui| {
                                kit::section(ui, "script", "Script", true, None, |ui| {
                                    rules_editor::script_editor(ui, rule, &mut self.pins.rules);
                                });
                            });
                        }
                        None => {
                            kit::form(ui, |ui| {
                                kit::hint(
                                    ui,
                                    "Choose a rule to edit its script",
                                    "Each rule returns ok(), forbid(), require() or warn()",
                                );
                            });
                        }
                    }
                    rules_editor::explain_panel(ui, &set.component, &mut self.pins.rules);
                });
        });
    }

    /// The Paste table… flow in the canvas: paste, map the columns, then
    /// Preview (`library.pinout_preview`) and Apply (`library.pinout_apply`).
    fn paste_dialog(&mut self, ui: &mut Ui, engine: &Engine) -> Option<Operation> {
        let id = egui::Id::unique("pins-paste-table");
        if let Some(refs) = self.pins.table.paste.as_mut().and_then(|f| f.locate.take()) {
            crate::issues::Locate::locate(self, engine, &refs);
            return None;
        }
        let set = self.draft.as_ref()?;
        let lineage = self.lineage?;
        let device = set.metas.component.name.clone();
        let variant = Some(set.metas.package.name.trim())
            .filter(|n| !n.is_empty())
            .unwrap_or("package")
            .to_owned();
        let clean = self.draft == self.baseline && !self.awaiting;
        let ctx = ui.ctx().clone();
        let flow = self.pins.table.paste.as_mut()?;
        if let Some(message) = refusal::claim(&ctx, Origin::Dialog(id)) {
            flow.refusal = Some(message);
            flow.sent = None;
        }
        let rows = flow.rows();
        // Which preview findings name something the draft shows now: those
        // offer Locate. A finding on an object of the draft (a pin, a pad)
        // locates it; one on a whole draft (the designator prefix, the
        // body size) opens the tab that sets it. One naming a pin the
        // import would add has nothing to show yet.
        let parts = super::part_props::PartProps::draft_ids(engine, set.ids.component);
        let locatable: Vec<bool> = flow.plan.as_ref().map_or_else(Vec::new, |(_, plan)| {
            plan.findings
                .iter()
                .map(|f| {
                    let targets: Vec<_> = f
                        .objects
                        .iter()
                        .map(|r| super::target(set, &parts, r))
                        .collect();
                    let object = targets
                        .iter()
                        .flatten()
                        .any(|t| !matches!(t, super::Target::Tab(_)));
                    let whole = !targets.is_empty() && targets.iter().all(Option::is_some);
                    object || whole
                })
                .collect()
        });
        let (document, problems) = match &rows {
            Ok(rows) => pins_table::document(rows, &flow.mapping, &device, &variant),
            Err(_) => (None, Vec::new()),
        };
        if let Some(sent) = flow.sent
            && !engine.still_at(sent)
        {
            let rows = flow.plan.as_ref().map_or(0, |(d, _)| {
                d.pins
                    .iter()
                    .filter(|p| !flow.rejected.contains(&p.row))
                    .count()
            });
            let summary = pins_table::problem_summary(&problems);
            let (level, problems) = if summary.is_empty() {
                (Level::Ok, String::new())
            } else {
                (Level::Warning, format!("; {summary}"))
            };
            self.pins.table.paste = None;
            self.pins.table.filter = Filter::Unreviewed;
            self.tell(
                level,
                format!("Imported {rows} pin rows{problems}; confirm each under Unreviewed"),
            );
            return None;
        }
        if flow
            .plan
            .as_ref()
            .is_some_and(|(planned, _)| Some(planned) != document.as_ref())
        {
            flow.plan = None;
            flow.rejected.clear();
        }
        let planned = flow.plan.is_some();
        let disabled = match (&rows, &document) {
            (Err(_), _) => Some("Paste a table the mapping can read"),
            _ if flow.mapping.source_title.trim().is_empty() => {
                Some("Name the datasheet the table comes from")
            }
            (_, None) => Some("Map a Number column and paste at least one pin row"),
            _ if !clean => Some("Wait until your last edit is saved"),
            _ if flow.sent.is_some() => Some("Applying…"),
            _ if planned
                && flow.plan.as_ref().is_some_and(|(d, _)| {
                    d.pins.iter().all(|p| flow.rejected.contains(&p.row))
                }) =>
            {
                Some("Tick at least one row to import")
            }
            _ => None,
        };
        let primary = if planned { "Apply" } else { "Preview" };
        let mut panel = kit::DialogPanel::new(id, "component", "Paste pin table", primary);
        panel.kind = "Import";
        panel.body_rows = 32.0;
        panel.primary_disabled = disabled;
        let shown_refusal = flow.refusal.clone();
        panel.refusal = shown_refusal.as_deref();
        panel.reset_scroll = std::mem::take(&mut flow.opened);
        let action = panel.show(ui, |ui| {
            paste_body(ui, flow, &rows, document.as_ref(), &problems, &locatable);
        });
        // A pasted table is not thrown away by one Esc or Cancel: the
        // person says so first.
        if matches!(action, Some(kit::dialog::DialogAction::Cancel)) && !flow.text.trim().is_empty()
        {
            flow.discarding = true;
            return None;
        }
        if flow.discarding {
            match kit::dialog::confirm(
                &ctx,
                id.with("discard"),
                "Discard the pasted table",
                "The pasted rows and the column mapping are lost.",
                "Discard",
            ) {
                Some(true) => self.pins.table.paste = None,
                Some(false) => flow.discarding = false,
                None => {}
            }
            return None;
        }
        match action {
            Some(kit::dialog::DialogAction::Cancel) => {
                self.pins.table.paste = None;
                None
            }
            Some(kit::dialog::DialogAction::Primary) if disabled.is_none() => {
                let document = document?;
                let target = PinoutTarget::Draft { id: lineage };
                match flow.plan.take() {
                    None => {
                        flow.refusal = None;
                        let query = Query::PinoutPreview {
                            target,
                            document: Box::new(document.clone()),
                            detail: true,
                        };
                        match engine.query(query) {
                            Ok(QueryResult::PinoutPlan(plan)) => {
                                flow.plan = Some((document, *plan))
                            }
                            Ok(_) => flow.refusal = Some("The preview returned no plan".into()),
                            Err(error) => flow.refusal = Some(refusal::shown_error(&error)),
                        }
                        None
                    }
                    Some((document, plan)) => {
                        let base = plan.base;
                        flow.plan = Some((document.clone(), plan));
                        flow.refusal = None;
                        flow.sent = Some(engine.revision());
                        refusal::mark(&ctx, Origin::Dialog(id));
                        let accept = flow.accept();
                        Some(Operation::Library(LibraryCommand::PinoutApply(Box::new(
                            PinoutApply {
                                target,
                                document,
                                base,
                                accept,
                            },
                        ))))
                    }
                }
            }
            _ => None,
        }
    }

    /// The Pins tab's Properties card: the selected terminal, function,
    /// peripheral or rule, or the component's pin summary.
    pub(super) fn pins_card(&mut self, ui: &mut Ui, _engine: &Engine) -> Option<Operation> {
        self.pins_validate();
        match self.pins.subject {
            None => self.pins_summary(ui),
            Some(Subject::Terminal(t)) => self.terminal_props(ui, t),
            Some(Subject::Function(t, f)) => self.function_props(ui, t, f),
            Some(Subject::Peripheral(p)) => self.peripheral_props(ui, p),
            Some(Subject::Rule(r)) => self.rule_props(ui, r),
        }
        None
    }

    fn pins_summary(&mut self, ui: &mut Ui) {
        let Some(set) = self.draft.as_ref() else {
            return;
        };
        let c = &set.component;
        let functions: usize = c
            .terminals
            .iter()
            .filter_map(|t| t.functions())
            .map(|f| f.functions.len())
            .sum();
        let multi = c
            .terminals
            .iter()
            .filter(|t| t.functions().is_some_and(|f| f.functions.len() > 1))
            .count();
        kit::section(ui, "pins-summary", "Pins", true, None, |ui| {
            kit::value_row(ui, "Terminals", &c.terminals.len().to_string());
            kit::value_row(ui, "Muxed", &multi.to_string());
            kit::value_row(ui, "Functions", &functions.to_string());
            kit::value_row(ui, "Peripherals", &c.resources.len().to_string());
            kit::value_row(ui, "Rules", &c.pin_rules.len().to_string());
            kit::value_row(
                ui,
                "Unreviewed",
                &pins_table::unreviewed_count(c).to_string(),
            );
            kit::hint(
                ui,
                "Click a row or a function chip to edit it",
                "Peripherals and Rules are the other two views",
            );
        });
    }

    fn terminal_props(&mut self, ui: &mut Ui, terminal: TerminalId) {
        let mut refused = None;
        let mut confirm = false;
        let editable = ui.is_enabled();
        let Some(set) = self.draft.as_mut() else {
            return;
        };
        let component = &mut set.component;
        let control_pins = component.terminal_labels();
        let terminal_source = component
            .terminal(terminal)
            .and_then(pin_metadata::terminal_source_summary);
        let review = component.review.as_deref().cloned().unwrap_or_default();
        kit::section(ui, "pins-terminal", "Terminal", true, None, |ui| {
            if let Some(t) = component.terminals.iter_mut().find(|t| t.id == terminal) {
                if editable {
                    kit::text_row(ui, "Name", &mut t.name)
                        .on_hover_text("The terminal's name, shown at the pin");
                } else {
                    kit::value_row(ui, "Name", &t.name);
                }
            }
            if let Some(mut class) = component.terminal(terminal).map(ClassChoice::of) {
                if editable {
                    let options: Vec<_> = CLASS_CHOICES
                        .iter()
                        .map(|(c, label)| (*c, (*label).to_owned()))
                        .collect();
                    if kit::choice_row(ui, "Class", &mut class, &options)
                        && let Err(message) = set_class(component, terminal, class)
                    {
                        refused = Some(message);
                    }
                } else {
                    let label = CLASS_CHOICES
                        .iter()
                        .find(|(c, _)| *c == class)
                        .map_or("Electrical", |(_, l)| *l);
                    kit::value_row(ui, "Class", label);
                }
            }
            if let Some(t) = component.terminal(terminal) {
                pin_metadata::class_audit_row(ui, t);
            }
            let Some(functions) = component
                .terminals
                .iter_mut()
                .find(|t| t.id == terminal)
                .and_then(|t| match &mut t.class {
                    sparksmith_core::library::TerminalClass::Electrical(f) => Some(f),
                    _ => None,
                })
            else {
                return;
            };
            if let [only] = functions.functions.as_mut_slice() {
                pin_metadata::direction_signal_drive_rows(ui, only, &control_pins, editable);
                pin_metadata::source_span_rows(ui, &mut only.source, editable);
            } else if let Some(source) = terminal_source.as_deref() {
                kit::value_row(ui, "Source", source);
            }
            if !has_gpio(functions) {
                kit::hint(
                    ui,
                    &function_count(functions.functions.len()),
                    "GPIO port and pin options show for a digital input, output or bidirectional function",
                );
                return;
            }
            if editable {
                let port = functions
                    .gpio
                    .as_ref()
                    .map_or("", |g| g.port.as_str())
                    .to_owned();
                let port_problem = |text: &str| {
                    (text.trim().len() > MAX_GPIO_PORT)
                        .then(|| format!("A GPIO port has at most {MAX_GPIO_PORT} bytes"))
                };
                if let Some(port) = checked_row(ui, "GPIO port", &port, "A, P0", port_problem) {
                    let port = port.trim().to_owned();
                    functions.gpio = if port.is_empty() {
                        None
                    } else {
                        Some(GpioRef {
                            port,
                            index: functions.gpio.as_ref().map_or(0, |g| g.index),
                        })
                    };
                }
                if let Some(gpio) = functions.gpio.as_mut() {
                    let mut index = f64::from(gpio.index);
                    if kit::number_row(ui, "GPIO index", &mut index, "", 0.0..=65535.0) {
                        gpio.index = index.round().clamp(0.0, 65535.0) as u16;
                    }
                }
            } else if let Some(gpio) = functions.gpio.as_ref() {
                kit::value_row(ui, "GPIO", &format!("{}·{}", gpio.port, gpio.index));
            }
            kit::hint(
                ui,
                &function_count(functions.functions.len()),
                "The GPIO identity is stated here, never read from the name",
            );
        });
        if let Some(sparksmith_core::library::TerminalClass::Electrical(functions)) = component
            .terminals
            .iter_mut()
            .find(|t| t.id == terminal)
            .map(|t| &mut t.class)
            && let [only] = functions.functions.as_mut_slice()
        {
            let has_ratings = only.electrical.as_ref().is_some_and(|e| !e.is_empty());
            if editable || has_ratings {
                kit::section(
                    ui,
                    "pins-terminal-electrical",
                    "Electrical ratings",
                    has_ratings,
                    None,
                    |ui| {
                        pin_metadata::electrical_ratings_rows(ui, only, editable);
                    },
                );
            }
        }
        if let Some(functions) = component
            .terminals
            .iter_mut()
            .find(|t| t.id == terminal)
            .and_then(|t| match &mut t.class {
                sparksmith_core::library::TerminalClass::Electrical(f) => Some(f),
                _ => None,
            })
            .filter(|f| has_gpio(f))
        {
            kit::section(ui, "pins-options", "Options", true, None, |ui| {
                options_rows(ui, &mut functions.options);
            });
        }
        let pending = review.unreviewed.contains(&terminal) || review.uncertain.contains(&terminal);
        if pending {
            kit::section(ui, "pins-review", "Review", true, None, |ui| {
                let text = if review.uncertain.contains(&terminal) {
                    "The import flagged this row uncertain: check it against the datasheet"
                } else {
                    "Imported and not reviewed yet"
                };
                kit::status(ui, text, kit::Tone::Dim);
                kit::actions(ui, |ui| {
                    confirm = ui_kit::button(ui, "Confirm row", Button::Enabled(true))
                        .on_hover_text("You checked this row's functions against the datasheet")
                        .clicked();
                });
            });
        }
        if confirm {
            confirm_row(component, terminal);
        }
        if let Some(message) = refused {
            self.tell(Level::Error, message);
        }
    }

    fn function_props(&mut self, ui: &mut Ui, terminal: TerminalId, function: FunctionId) {
        let mut action = None;
        let editable = ui.is_enabled();
        let Some(set) = self.draft.as_mut() else {
            return;
        };
        let component = &mut set.component;
        let control_pins = component.terminal_labels();
        let roles: Vec<(Option<ResourceRole>, String)> = std::iter::once((None, "None".to_owned()))
            .chain(component.resources.iter().flat_map(|r| {
                r.roles.iter().map(move |role| {
                    (
                        Some(ResourceRole {
                            resource: r.id,
                            role: role.id,
                        }),
                        format!("{} · {}", r.label, role.label),
                    )
                })
            }))
            .collect();
        let Some(table) = component
            .terminals
            .iter_mut()
            .find(|t| t.id == terminal)
            .and_then(|t| match &mut t.class {
                sparksmith_core::library::TerminalClass::Electrical(f) => Some(f),
                _ => None,
            })
        else {
            return;
        };
        let count = table.functions.len();
        let mut default = table.design_default == Some(function);
        let Some(f) = table.functions.iter_mut().find(|f| f.id == function) else {
            return;
        };
        kit::section(ui, "pins-function", "Function", true, None, |ui| {
            if editable {
                kit::text_row(ui, "Label", &mut f.label)
                    .on_hover_text("Function label, unique on this terminal");
            } else {
                kit::value_row(ui, "Label", &f.label);
            }
            pin_metadata::direction_signal_drive_rows(ui, f, &control_pins, editable);
            if editable {
                kit::choice_row(ui, "Peripheral", &mut f.resource_role, &roles);
                let mux = f.mux.as_ref().map_or("", |m| m.0.as_str()).to_owned();
                if let Some(mux) = checked_row(
                    ui,
                    "Mux code",
                    &mux,
                    "AF7, ALT2",
                    byte_limit(MAX_MUX_CODE, "A mux code"),
                ) {
                    let mux = mux.trim().to_owned();
                    f.mux = (!mux.is_empty()).then_some(MuxCode(mux));
                }
                let table_name = f.mux_table.clone().unwrap_or_default();
                if let Some(table_name) = checked_row(
                    ui,
                    "Mux table",
                    &table_name,
                    "LP IO MUX",
                    byte_limit(MAX_MUX_TABLE, "A mux table name"),
                ) {
                    let table_name = table_name.trim().to_owned();
                    f.mux_table = (!table_name.is_empty()).then_some(table_name);
                }
            } else {
                let role_label = roles
                    .iter()
                    .find(|(r, _)| *r == f.resource_role)
                    .map_or("None", |(_, l)| l.as_str());
                kit::value_row(ui, "Peripheral", role_label);
                if let Some(mux) = f.mux.as_ref() {
                    kit::value_row(ui, "Mux code", &mux.0);
                }
                if let Some(table_name) = f.mux_table.as_deref() {
                    kit::value_row(ui, "Mux table", table_name);
                }
            }
            pin_metadata::source_span_rows(ui, &mut f.source, editable);
            if editable {
                if count > 1 && kit::check_row(ui, "Design default", &mut default) {
                    action = Some(FunctionAction::Default(default));
                }
                kit::actions(ui, |ui| {
                    if ui_kit::button(ui, "Remove", Button::Enabled(count > 1))
                        .on_hover_text("A terminal keeps at least one function")
                        .clicked()
                    {
                        action = Some(FunctionAction::Remove);
                    }
                    if ui_kit::button(ui, "Later", Button::Enabled(count > 1))
                        .on_hover_text("Move the chip one place right")
                        .clicked()
                    {
                        action = Some(FunctionAction::Move(true));
                    }
                    if ui_kit::button(ui, "Earlier", Button::Enabled(count > 1))
                        .on_hover_text("Move the chip one place left")
                        .clicked()
                    {
                        action = Some(FunctionAction::Move(false));
                    }
                });
            } else if count > 1 && default {
                kit::value_row(ui, "Design default", "Yes");
            }
        });
        kit::section(
            ui,
            "pins-electrical-ratings",
            "Electrical ratings",
            true,
            None,
            |ui| {
                pin_metadata::electrical_ratings_rows(ui, f, editable);
            },
        );
        match action {
            None => {}
            Some(FunctionAction::Default(on)) => {
                table.design_default = if on {
                    Some(function)
                } else if table.design_default == Some(function) {
                    None
                } else {
                    table.design_default
                };
            }
            Some(FunctionAction::Remove) if table.functions.len() > 1 => {
                table.functions.retain(|f| f.id != function);
                if table.design_default == Some(function) {
                    table.design_default = None;
                }
                self.pins.subject = Some(Subject::Terminal(terminal));
            }
            Some(FunctionAction::Remove) => {}
            Some(FunctionAction::Move(later)) => {
                move_function(component, terminal, function, later);
            }
        }
    }

    fn peripheral_props(&mut self, ui: &mut Ui, resource: ResourceId) {
        let mut add = false;
        let mut remove: Option<Option<RoleId>> = None;
        let Some(set) = self.draft.as_mut() else {
            return;
        };
        let component = &mut set.component;
        let Some(r) = component.resources.iter_mut().find(|r| r.id == resource) else {
            return;
        };
        kit::section(ui, "pins-peripheral", "Peripheral", true, None, |ui| {
            kit::text_row(ui, "Label", &mut r.label)
                .on_hover_text("The peripheral instance, such as USART1");
            let kind = r.kind.clone().unwrap_or_default();
            if let Some(kind) = checked_row(
                ui,
                "Kind",
                &kind,
                "uart, spi",
                byte_limit(MAX_KIND, "A kind"),
            ) {
                let kind = kind.trim().to_owned();
                r.kind = (!kind.is_empty()).then_some(kind);
            }
            kit::hint(
                ui,
                "Kind groups peripherals for search and firmware",
                "It is never used to decide electrical compatibility",
            );
        });
        let roles = r.roles.len();
        kit::section(ui, "pins-roles", "Roles", true, Some(roles), |ui| {
            for role in &mut r.roles {
                ui.push_id(("role", role.id.0), |ui| {
                    kit::rule(ui);
                    kit::text_row(ui, "Role", &mut role.label)
                        .on_hover_text("The role a function takes, such as tx");
                    let signal = role.signal.clone().unwrap_or_default();
                    if let Some(signal) = checked_row(
                        ui,
                        "Signal",
                        &signal,
                        "TX, SCK",
                        byte_limit(MAX_KIND, "A signal name"),
                    ) {
                        let signal = signal.trim().to_owned();
                        role.signal = (!signal.is_empty()).then_some(signal);
                    }
                    let mut capacity = f64::from(role.capacity);
                    if kit::number_row(ui, "Capacity", &mut capacity, "", 1.0..=65535.0) {
                        role.capacity = capacity.round().clamp(1.0, 65535.0) as u16;
                    }
                    kit::check_row(ui, "Required when used", &mut role.required_when_used);
                    kit::actions(ui, |ui| {
                        if ui_kit::button(ui, "Remove role", Button::Enabled(roles > 1))
                            .on_hover_text("Functions that take it lose their peripheral")
                            .clicked()
                        {
                            remove = Some(Some(role.id));
                        }
                    });
                });
            }
            kit::rule(ui);
            kit::actions(ui, |ui| {
                if ui_kit::button(ui, "Remove peripheral", Button::Enabled(true))
                    .on_hover_text("Functions that take its roles lose their peripheral")
                    .clicked()
                {
                    remove = Some(None);
                }
                add = ui_kit::button(ui, "Add role", Button::Enabled(roles < MAX_ROLES)).clicked();
            });
        });
        let refused = if add {
            add_role(component, resource).err()
        } else {
            None
        };
        if let Some(role) = remove {
            remove_peripheral(component, resource, role);
            if role.is_none() {
                self.pins.subject = None;
            }
        }
        if let Some(message) = refused {
            self.tell(Level::Error, message);
        }
    }

    fn rule_props(&mut self, ui: &mut Ui, rule: RuleId) {
        let mut remove = false;
        let Some(set) = self.draft.as_mut() else {
            return;
        };
        let component = &mut set.component;
        let others: Vec<String> = component
            .pin_rules
            .iter()
            .filter(|r| r.id != rule)
            .map(|r| r.label.trim().to_lowercase())
            .collect();
        let Some(r) = component.pin_rules.iter_mut().find(|r| r.id == rule) else {
            return;
        };
        kit::section(ui, "pins-rule", "Rule", true, None, |ui| {
            let problem = |text: &str| {
                if !sparksmith_core::ids::printable(text) {
                    Some("A rule label is printable text".to_owned())
                } else if text.len() > MAX_LABEL {
                    Some(format!("A rule label has at most {MAX_LABEL} bytes"))
                } else if others.contains(&text.trim().to_lowercase()) {
                    Some("Another rule has this label".to_owned())
                } else {
                    None
                }
            };
            let label = r.label.clone();
            if let Some(label) = checked_row(ui, "Label", &label, "usart1_map", problem) {
                r.label = label.trim().to_owned();
            }
            kit::value_row(
                ui,
                "Script",
                &format!(
                    "{} of {} bytes",
                    r.script.source.len(),
                    sparksmith_core::functions::rules::MAX_RULE_SOURCE
                ),
            );
            if let Some(source) = &r.source {
                let text = match (source.page, &source.table) {
                    (Some(page), Some(table)) => format!("p. {page} · {table}"),
                    (Some(page), None) => format!("p. {page}"),
                    (None, Some(table)) => table.clone(),
                    (None, None) => "Imported".into(),
                };
                kit::value_row(ui, "Source", &text);
            }
            kit::hint(
                ui,
                "Edit the script in the canvas; Explain tries it",
                "Rules are stored with the component revision",
            );
            kit::actions(ui, |ui| {
                remove = ui_kit::button(ui, "Remove rule", Button::Enabled(true)).clicked();
            });
        });
        if remove {
            component.pin_rules.retain(|r| r.id != rule);
            self.pins.subject = None;
        }
    }
}

enum FunctionAction {
    Default(bool),
    Remove,
    Move(bool),
}

/// The settable options of a terminal and their allowed values.
fn options_rows(ui: &mut Ui, options: &mut Vec<PinOption>) {
    let mut pulls: Vec<Pull> = options
        .iter()
        .find_map(|o| match o {
            PinOption::Pull(v) => Some(v.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let mut changed_pull = false;
    for (pull, label) in [
        (Pull::Up, "Pull-up"),
        (Pull::Down, "Pull-down"),
        (Pull::None, "No pull"),
    ] {
        let mut on = pulls.contains(&pull);
        if kit::check_row(ui, label, &mut on) {
            changed_pull = true;
            if on {
                pulls.push(pull);
            } else {
                pulls.retain(|p| *p != pull);
            }
        }
    }
    if changed_pull {
        options.retain(|o| !matches!(o, PinOption::Pull(_)));
        if !pulls.is_empty() {
            options.push(PinOption::Pull(pulls));
        }
    }
    let speeds = options
        .iter()
        .find_map(|o| match o {
            PinOption::Speed(v) => Some(v.join(", ")),
            _ => None,
        })
        .unwrap_or_default();
    let problem = |text: &str| {
        let values = speed_values(text);
        if values.len() > MAX_OPTION_VALUES {
            Some(format!("At most {MAX_OPTION_VALUES} speeds"))
        } else if values.iter().any(|v| v.len() > MAX_LABEL) {
            Some(format!("A speed has at most {MAX_LABEL} bytes"))
        } else {
            None
        }
    };
    if let Some(text) = checked_row(ui, "Speeds", &speeds, "low, high", problem) {
        options.retain(|o| !matches!(o, PinOption::Speed(_)));
        let values = speed_values(&text);
        if !values.is_empty() {
            options.push(PinOption::Speed(values));
        }
    }
    for (option, label) in [
        (PinOption::InitialLevel, "Initial level"),
        (PinOption::Schmitt, "Schmitt trigger"),
    ] {
        let mut on = options.contains(&option);
        if kit::check_row(ui, label, &mut on) {
            options.retain(|o| *o != option);
            if on {
                options.push(option);
            }
        }
    }
}

/// The terminal is a GPIO: it states a GPIO identity or options, or one of
/// its functions is a digital input, output or bidirectional line. Only
/// then does its card offer the GPIO port and the pin options (a passive or
/// power pin has neither).
fn has_gpio(functions: &sparksmith_core::functions::TerminalFunctions) -> bool {
    use sparksmith_core::functions::{Direction, SignalKind};
    functions.gpio.is_some()
        || !functions.options.is_empty()
        || functions.functions.iter().any(|f| {
            f.signal == SignalKind::Digital
                && matches!(
                    f.direction,
                    Direction::Input | Direction::Output | Direction::Bidirectional
                )
        })
}

/// "3 functions: click a chip to edit one".
fn function_count(n: usize) -> String {
    let noun = if n == 1 { "function" } else { "functions" };
    format!("{n} {noun}: click a chip to edit one")
}

/// Speed grades from comma-separated text, as data.
pub fn speed_values(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The Paste table… body: pasted text, delimiter and header, provenance,
/// the column mapping, problems and the last plan.
/// One imported row as the preview shows it: class or direction and
/// signal, GPIO, and each function with its role and mux code.
fn pin_summary(pin: &sparksmith_core::library::pinout::PinoutPin) -> String {
    use sparksmith_core::library::pinout::PinoutClass;
    let mut parts = vec![pin.name.clone()];
    match pin.class {
        PinoutClass::DeviceNc => parts.push("not connected".into()),
        PinoutClass::Reserved => parts.push("reserved".into()),
        PinoutClass::Electrical => {}
    }
    if let Some(gpio) = &pin.gpio {
        parts.push(format!("GPIO {}·{}", gpio.port, gpio.index));
    }
    if let Some(first) = pin.functions.first() {
        parts.push(pins_table::kind_text(first.direction, first.signal));
    }
    let functions: Vec<String> = pin
        .functions
        .iter()
        .map(|f| {
            let mut text = f.label.clone();
            if let (Some(p), Some(r)) = (&f.peripheral, &f.role) {
                text.push_str(&format!(" → {p} · {r}"));
            }
            if let Some(mux) =
                sparksmith_core::functions::mux_text(f.mux_table.as_deref(), f.mux.as_deref())
            {
                text.push_str(&format!(" [{mux}]"));
            }
            text
        })
        .collect();
    if functions.is_empty() {
        parts.push("no functions".into());
    } else {
        parts.push(functions.join(", "));
    }
    parts.join(" · ")
}

fn paste_body(
    ui: &mut Ui,
    flow: &mut PasteFlow,
    rows: &Result<Vec<Vec<String>>, String>,
    document: Option<&sparksmith_core::library::pinout::PinoutDocument>,
    problems: &[pins_table::RowProblem],
    locatable: &[bool],
) {
    let text_id = ui.scope_id().with("paste-text");
    kit::note(
        ui,
        "Paste the pin table; imported rows stay unreviewed until confirmed",
    );
    let response = ui.add(
        egui::TextEdit::multiline(&mut flow.text)
            .id(text_id)
            .font(egui::TextStyle::Monospace)
            .desired_rows(5)
            .desired_width(ui.available_width())
            .hint_text("12\tPA9\tUSART1_TX\tTIM1_CH2"),
    );
    if flow.text.len() > pins_table::MAX_PASTE {
        let mut end = pins_table::MAX_PASTE;
        while !flow.text.is_char_boundary(end) {
            end -= 1;
        }
        flow.text.truncate(end);
    }
    if let Err(message) = rows {
        kit::field_error(ui, &response, message, false);
    }
    let delimiters: Vec<_> = pins_table::Delimiter::ALL
        .iter()
        .map(|(d, l)| (*d, (*l).to_owned()))
        .collect();
    kit::choice_row(ui, "Separator", &mut flow.delimiter, &delimiters);
    kit::check_row(ui, "First row holds captions", &mut flow.mapping.header);
    let m = &mut flow.mapping;
    kit::row(ui, "Datasheet", |ui| {
        kit::text_field(ui, "Datasheet", &mut m.source_title, "Required", false)
    })
    .on_hover_text("The document the table comes from, recorded as provenance");
    kit::text_row(ui, "Revision", &mut m.source_revision);
    kit::text_row(ui, "Page", &mut m.page);
    let directions: Vec<_> = DIRECTIONS
        .iter()
        .map(|d| (*d, sentence(d.label())))
        .collect();
    let signals: Vec<_> = SIGNALS.iter().map(|(s, l)| (*s, (*l).to_owned())).collect();
    kit::choice_row(ui, "Direction", &mut m.direction, &directions);
    kit::choice_row(ui, "Signal", &mut m.signal, &signals);
    kit::text_row(ui, "Split cells at", &mut m.list_separator)
        .on_hover_text("Split a cell into several functions at this text; empty for one per cell");
    kit::text_row(ui, "Split role at", &mut m.role_separator).on_hover_text(
        "Split a function into peripheral and role at this text, such as _; empty for none",
    );
    kit::text_row(ui, "Split mux code at", &mut m.mux_separator).on_hover_text(
        "Split a function into label and mux code at the last occurrence of this text, such as : in USART1_TX:AF7; empty for none",
    );
    let Ok(rows) = rows else {
        return;
    };
    let captions = m.header;
    kit::section(
        ui,
        "paste-columns",
        "Columns",
        true,
        Some(m.columns.len()),
        |ui| {
            let header = rows.first();
            let sample = rows.get(usize::from(captions));
            let maps: Vec<_> = pins_table::ColumnMap::ALL
                .iter()
                .map(|(c, l)| (*c, (*l).to_owned()))
                .collect();
            for (index, column) in m.columns.iter_mut().enumerate() {
                let caption = header
                    .filter(|_| captions)
                    .and_then(|h| h.get(index))
                    .filter(|c| !c.is_empty())
                    .cloned()
                    .unwrap_or_else(|| format!("Column {}", index + 1));
                let example = sample
                    .and_then(|r| r.get(index))
                    .cloned()
                    .unwrap_or_default();
                ui.push_id(("column", index), |ui| {
                    kit::choice_row(ui, &format!("{caption} ({example})"), column, &maps);
                });
            }
        },
    );
    if let Some(first) = document.and_then(|d| d.pins.first()) {
        kit::value_row(ui, "First pin", &pin_summary(first));
    }
    let summary = pins_table::problem_summary(problems);
    if !summary.is_empty() {
        kit::status(ui, &summary, kit::Tone::Note);
    }
    let max = if flow.all_problems {
        problems.len()
    } else {
        kit::LIST_MAX_ROWS
    };
    let listed = kit::list_frame(ui, problems.len(), max, |ui, index| {
        if let Some(problem) = problems.get(index) {
            kit::status(ui, &problem.message, kit::Tone::Dim);
        }
    });
    if listed.show_all {
        flow.all_problems = true;
    }
    let Some((document, plan)) = &flow.plan else {
        return;
    };
    let rejected = &mut flow.rejected;
    let all_rows = flow.all_rows;
    let mut show_all = false;
    let mut locate = None;
    kit::section(ui, "paste-plan", "Preview", true, None, |ui| {
        kit::value_row(ui, "Pins", &document.pins.len().to_string());
        kit::value_row(ui, "Peripherals", &document.peripherals.len().to_string());
        kit::value_row(ui, "Changes", &plan.changes.len().to_string());
        kit::value_row(ui, "Findings", &plan.findings.len().to_string());
        // Run 4, C5: what the findings are, not only how many.
        let shown = if all_rows {
            plan.findings.len()
        } else {
            kit::LIST_MAX_ROWS
        };
        let listed = kit::list_frame(ui, plan.findings.len(), shown, |ui, index| {
            let Some(finding) = plan.findings.get(index) else {
                return;
            };
            if finding.blocks.is_some() {
                kit::refusal(ui, &finding.message);
            } else {
                kit::warning_row(ui, &finding.message);
            }
            if locatable.get(index).copied().unwrap_or(false) {
                kit::actions(ui, |ui| {
                    if ui_kit::button(ui, "Locate", Button::Small)
                        .on_hover_text("Show it in the draft")
                        .clicked()
                    {
                        locate = Some(finding.objects.clone());
                    }
                });
            }
        });
        show_all |= listed.show_all;
        kit::value_row(ui, "Flagged rows", &plan.review.len().to_string());
        kit::note(ui, "Untick a row to leave it out of the import");
        let count = document.pins.len();
        let max = if flow.all_rows {
            count
        } else {
            kit::LIST_MAX_ROWS
        };
        let listed = kit::list_frame(ui, count, max, |ui, index| {
            let Some(pin) = document.pins.get(index) else {
                return;
            };
            let changes = plan
                .changes
                .iter()
                .filter(|c| c.row.as_deref() == Some(pin.row.as_str()))
                .count();
            let review = plan.review.iter().find(|r| r.row == pin.row);
            let mut label = format!("{} · {}", pin.row, pin_summary(pin));
            if changes > 0 {
                label.push_str(&format!(
                    " · {changes} change{}",
                    if changes == 1 { "" } else { "s" }
                ));
            }
            if let Some(review) = review {
                label.push_str(" · ");
                label.push_str(&review.message);
            }
            let mut on = !rejected.contains(&pin.row);
            if ui
                .push_id(("paste-row", index), |ui| {
                    kit::check_row(ui, &label, &mut on)
                })
                .inner
            {
                if on {
                    rejected.remove(&pin.row);
                } else {
                    rejected.insert(pin.row.clone());
                }
            }
        });
        show_all |= listed.show_all;
    });
    if show_all {
        flow.all_rows = true;
    }
    if locate.is_some() {
        flow.locate = locate;
    }
}

#[cfg(test)]
#[path = "pins_tests.rs"]
mod tests;
