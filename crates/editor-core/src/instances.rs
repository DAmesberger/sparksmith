//! Instance configuration rules and choice resolution. An instance pins one
//! exact component revision; [`resolve`] turns its lineage choices into the
//! exact symbol, binding, footprint and package revisions it uses, so there is
//! one source of truth for each. [`check_instance`] is the one owner of the
//! per-instance invariants that commands, update plans and document
//! validation all apply. Field values are checked, applied and resolved
//! through `fields`, and function selections through `functions`; this
//! module only looks up the definitions they need.
use crate::diagnostics::{Error, ObjectRef, Result};
use crate::fields::{
    self, EffectiveField, FieldOverride, InstanceFields, MAX_FIELDS, MAX_PROPERTY_EDITS,
    PropertyEdit, PropertyInput,
};
use crate::functions::{self, FunctionEdit, FunctionSelections, Resolution};
use crate::ids::{
    ComponentRef, DefinitionId, Endpoint, FieldRef, Id, PartRef, SheetId, TerminalId, UnitId,
};
use crate::library::{
    BindingDefinition, ComponentDefinition, FieldView, FootprintDefinition, Library,
    PackageDefinition, Published, Rotation, SymbolDefinition, designator_prefix_valid,
};
use crate::model::{ComponentInstance, PhysicalChoice, Project, SymbolOccurrence, WireEnd};
use crate::units::PointNm;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub mod blocks;
pub mod marking;
mod part;
pub mod pins;
pub mod text;
pub mod ties;
pub mod variants;
pub use part::{
    assign_part, binding_name, part_findings, rating_findings, republished_part, requirements,
};

/// Terminals one `instance.set_no_connect` changes.
pub const MAX_NO_CONNECT_EDIT: usize = 256;

/// The exact revisions an instance uses.
#[derive(Clone, Copy)]
pub struct Resolved<'a> {
    pub component: &'a Published<ComponentDefinition>,
    pub symbol: &'a Published<SymbolDefinition>,
    pub physical: Option<PhysicalView<'a>>,
}

/// The exact physical implementation of a physical choice.
#[derive(Clone, Copy)]
pub struct PhysicalView<'a> {
    pub binding: &'a Published<BindingDefinition>,
    pub footprint: &'a Published<FootprintDefinition>,
    pub package: &'a Published<PackageDefinition>,
}

/// A unit's derived state. Placed and unused are exclusive.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UnitState {
    Placed { occurrence: Id },
    Unplaced,
    Unused,
}

fn invalid(message: String) -> Error {
    Error::Invalid(message)
}

/// Resolve every choice through the pinned component revision. Fails when a
/// choice is not offered by that revision or a revision is missing.
pub fn resolve<'a>(library: &'a Library, instance: &ComponentInstance) -> Result<Resolved<'a>> {
    let component = library.component(instance.component).ok_or_else(|| {
        invalid(format!(
            "{} pins component {}, which is not in the project library.",
            instance.designator, instance.component
        ))
    })?;
    let symbol = representation(library, component, instance.representation)?;
    let physical = instance
        .physical
        .map(|choice| resolve_physical(library, &component.definition, choice))
        .transpose()?;
    Ok(Resolved {
        component,
        symbol,
        physical,
    })
}

/// The exact symbol revision a component revision lists for a lineage.
pub fn representation<'a>(
    library: &'a Library,
    component: &Published<ComponentDefinition>,
    lineage: DefinitionId,
) -> Result<&'a Published<SymbolDefinition>> {
    let r = component
        .definition
        .representation(lineage)
        .ok_or_else(|| {
            Error::Conflict(format!(
                "{} does not offer {}.",
                crate::library::names::capitalised(&library.describe(crate::ids::DefinitionRef {
                    kind: crate::ids::DefinitionKind::Component,
                    id: component.id,
                    revision: component.revision,
                })),
                library.describe_lineage(crate::ids::DefinitionKind::Symbol, lineage)
            ))
        })?;
    library
        .symbol(r)
        .ok_or_else(|| invalid(format!("Symbol {r} is not in the project library.")))
}

/// The exact binding, footprint and package of a physical choice offered by
/// `component`.
pub fn resolve_physical<'a>(
    library: &'a Library,
    component: &ComponentDefinition,
    choice: PhysicalChoice,
) -> Result<PhysicalView<'a>> {
    let binding_ref = component.implementation(choice.binding).ok_or_else(|| {
        Error::Conflict(format!(
            "The component revision does not offer implementation {}.",
            choice.binding
        ))
    })?;
    let binding = library.binding(binding_ref).ok_or_else(|| {
        invalid(format!(
            "Binding {binding_ref} is not in the project library."
        ))
    })?;
    let footprint_ref = binding
        .definition
        .footprint(choice.footprint)
        .ok_or_else(|| {
            Error::Conflict(format!(
                "Implementation {binding_ref} does not offer footprint {}.",
                choice.footprint
            ))
        })?;
    let footprint = library.footprint(footprint_ref).ok_or_else(|| {
        invalid(format!(
            "Footprint {footprint_ref} is not in the project library."
        ))
    })?;
    let package = library.package(binding.definition.package).ok_or_else(|| {
        invalid(format!(
            "Package {} is not in the project library.",
            binding.definition.package
        ))
    })?;
    Ok(PhysicalView {
        binding,
        footprint,
        package,
    })
}

/// The footprint (its lineage) of each pad among `objects`, in order. A
/// pad's id is its footprint's: on another footprint it names other copper.
pub fn pad_footprints(project: &Project, objects: &[ObjectRef]) -> Vec<DefinitionId> {
    objects
        .iter()
        .filter_map(|object| match object {
            ObjectRef::Pad { instance, .. } | ObjectRef::PadVia { instance, .. } => {
                project.instance(*instance)
            }
            _ => None,
        })
        .filter_map(|instance| {
            let physical = resolve(&project.library, instance).ok()?.physical?;
            Some(physical.footprint.id)
        })
        .collect()
}

/// Whether `instance` is listed on the bill of materials: its component
/// belongs there (`library::mechanical::in_bom`) and the instance is not
/// excluded from it. Population is a separate answer.
pub fn on_bom(library: &Library, instance: &ComponentInstance) -> bool {
    !instance.bom_excluded && crate::library::mechanical::in_bom(library, instance.component)
}

/// Whether `instance` belongs in the pick-and-place files when it is
/// fitted: its component is placed by machine
/// (`library::mechanical::in_pick_and_place`) and the instance is not
/// excluded from the position files.
pub fn in_placement(library: &Library, instance: &ComponentInstance) -> bool {
    !instance.placement_excluded
        && crate::library::mechanical::in_pick_and_place(library, instance.component)
}

/// Whether a terminal of `component` may carry wires or a project no-connect:
/// it exists and is electrical (not device NC or reserved).
pub fn wirable(component: &ComponentDefinition, terminal: TerminalId) -> bool {
    component
        .terminal(terminal)
        .is_some_and(|t| t.is_electrical())
}

/// Resolve an instance's function selections against its pinned component
/// and, when it has one, its chosen binding's unavailable functions. This is
/// the one place that builds the resolver's input from library data.
pub fn function_resolution(library: &Library, instance: &ComponentInstance) -> Result<Resolution> {
    let resolved = resolve(library, instance)?;
    resolve_functions(
        &resolved.component.definition,
        resolved.physical.as_ref(),
        &instance.functions,
        &instance.pin_config,
    )
}

/// Active electrical facts summarized per terminal of an instance, exposed so
/// `layout::signal_class` can read resolved terminal functions without
/// depending directly on `crate::functions`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TerminalElectricalSummary {
    pub is_power: bool,
    pub is_analog: bool,
    pub interface: Option<String>,
    pub interface_role: Option<String>,
    pub max_rate_khz: Option<u64>,
    pub min_edge_ps: Option<u32>,
}

/// Resolve every active terminal of `instance` into its electrical summary.
/// Returns an empty map when the component or function resolution is absent.
pub fn resolve_terminal_electrical(
    library: &Library,
    instance: &ComponentInstance,
) -> BTreeMap<TerminalId, TerminalElectricalSummary> {
    let mut out = BTreeMap::new();
    let Some(comp) = library.component(instance.component) else {
        return out;
    };
    let Ok(res) = function_resolution(library, instance) else {
        return out;
    };
    let def = &comp.definition;
    for term in &def.terminals {
        let Some(active) = res.active(term.id) else {
            continue;
        };
        let is_power = matches!(
            active.direction,
            functions::Direction::PowerInput | functions::Direction::PowerOutput
        ) || active.signal == functions::SignalKind::Power;
        let is_analog = active.signal == functions::SignalKind::Analog;
        let func_def = term.functions().and_then(|tf| tf.function(active.function));
        let mut interface = None;
        let mut interface_role = None;
        if let Some(rr) = func_def.and_then(|f| f.resource_role)
            && let Some(resource) = def.resources.iter().find(|r| r.id == rr.resource)
        {
            interface = resource.interface.clone();
            interface_role = resource
                .role(rr.role)
                .and_then(|role| role.interface_role.clone());
        }
        let elec = func_def.and_then(|f| f.electrical.as_ref());
        out.insert(
            term.id,
            TerminalElectricalSummary {
                is_power,
                is_analog,
                interface,
                interface_role,
                max_rate_khz: elec.and_then(|e| e.max_rate_khz),
                min_edge_ps: elec.and_then(|e| e.min_edge_ps),
            },
        );
    }
    out
}

fn resolve_functions(
    component: &ComponentDefinition,
    physical: Option<&PhysicalView<'_>>,
    selections: &FunctionSelections,
    config: &functions::PinConfigs,
) -> Result<Resolution> {
    functions::resolve_with_rules(
        &component.declarations(),
        &component.resources,
        &component.constraints,
        physical.map(|p| p.binding.definition.unavailable.as_slice()),
        selections,
        &component.pin_rules,
        config,
    )
}

/// The unit that draws `terminal`.
pub fn owning_unit(symbol: &SymbolDefinition, terminal: TerminalId) -> Option<UnitId> {
    symbol.pin(terminal).map(|(unit, _)| unit.id)
}

/// Every unit of the resolved representation with its derived state.
pub fn unit_states(
    project: &Project,
    instance: &ComponentInstance,
) -> Result<Vec<(UnitId, UnitState)>> {
    let resolved = resolve(&project.library, instance)?;
    Ok(resolved
        .symbol
        .definition
        .units
        .iter()
        .map(|unit| {
            let state = match project
                .physical_units(instance.id)
                .find(|o| o.unit == unit.id)
            {
                Some(o) => UnitState::Placed { occurrence: o.id },
                None if instance.unused_units.contains(&unit.id) => UnitState::Unused,
                None => UnitState::Unplaced,
            };
            (unit.id, state)
        })
        .collect())
}

/// Designator plus unit label (`Q7` + `A` → `Q7A`) when the representation
/// has more than one unit. The label is presentation only.
pub fn display_label(project: &Project, instance: &ComponentInstance, unit: UnitId) -> String {
    match resolve(&project.library, instance) {
        Ok(resolved) if resolved.symbol.definition.units.len() > 1 => {
            let label = resolved
                .symbol
                .definition
                .unit(unit)
                .map(|u| u.label.as_str())
                .unwrap_or("?");
            format!("{}{label}", instance.designator)
        }
        _ => instance.designator.clone(),
    }
}

/// Why a wire can't touch `pin` of `designator`: the part says to leave
/// it unconnected (device NC or reserved). Plain words, no final stop.
pub fn unwireable(designator: &str, pin: &str) -> String {
    format!("{designator} pin ‘{pin}’ must stay unconnected, so it cannot be wired")
}

/// Designators in natural order, `R10` after `R9`: sort by this key (the
/// letter prefix, then the number, then the text). Every designator list
/// (BOM, placement, purchasing, staging, the update review) orders by it.
pub fn designator_key(designator: &str) -> (String, u64, String) {
    let digits = designator
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_ascii_digit())
        .last()
        .map_or(designator.len(), |(i, _)| i);
    let (prefix, number) = designator.split_at(digits);
    (
        prefix.to_owned(),
        number.parse().unwrap_or(u64::MAX),
        designator.to_owned(),
    )
}

/// 1–64 bytes without whitespace or control characters.
pub fn designator_valid(designator: &str) -> bool {
    !designator.is_empty()
        && designator.len() <= 64
        && !designator
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
}

/// Maximum number of alternate manufacturer Parts recorded on one instance.
pub const MAX_ALTERNATES: usize = 32;

fn check_companion(
    project: &Project,
    self_id: Id,
    self_designator: &str,
    target: Option<crate::model::CompanionTarget>,
) -> Result<()> {
    let Some(target) = target else {
        return Ok(());
    };
    if target.instance == self_id {
        return Err(invalid(format!(
            "{self_designator} cannot be a companion of itself."
        )));
    }
    let Some(host) = project.instance(target.instance) else {
        return Err(Error::NotFound(format!(
            "{self_designator}: companion target instance {} does not exist.",
            target.instance
        )));
    };
    if let Some(terminal) = target.terminal {
        let has_terminal = project
            .library
            .component(host.component)
            .is_some_and(|c| c.definition.terminal(terminal).is_some());
        if !has_terminal {
            return Err(invalid(format!(
                "{self_designator}: companion target {} has no terminal {}.",
                host.designator, terminal
            )));
        }
    }
    Ok(())
}

fn check_alternates(
    library: &Library,
    instance: &ComponentInstance,
    alternates: &[PartRef],
) -> Result<()> {
    let name = &instance.designator;
    if alternates.len() > MAX_ALTERNATES {
        return Err(Error::Limit(format!(
            "{name}: at most {MAX_ALTERNATES} alternate parts per instance."
        )));
    }
    let mut seen = BTreeSet::new();
    for part_ref in alternates {
        if !seen.insert(*part_ref) {
            return Err(invalid(format!(
                "{name}: alternate part {part_ref} is listed twice."
            )));
        }
        let Some(published) = library.part(*part_ref) else {
            return Err(Error::NotFound(format!(
                "{name}: alternate part {part_ref} is not in the project library."
            )));
        };
        if published.definition.component != instance.component {
            return Err(invalid(format!(
                "{name}: alternate part {} does not implement component {}.",
                published.definition.mpn, instance.component
            )));
        }
        if let Some(physical) = instance.physical
            && published.definition.binding.id != physical.binding
        {
            return Err(invalid(format!(
                "{name}: alternate part {} uses a different footprint binding.",
                published.definition.mpn
            )));
        }
    }
    Ok(())
}

/// Validate an instance's marking variables, bounds, spec and artwork
/// references. Enforced both on `instance.set_marking` and on document load.
pub(crate) fn check_marking(
    library: &Library,
    instance: Id,
    designator: &str,
    marking: &crate::library::marking::InstanceMarking,
) -> Result<()> {
    use crate::library::marking as lib_marking;
    if marking.vars.len() > lib_marking::MAX_MARKING_VARS {
        return Err(invalid(format!(
            "marking.template: {designator} sets more than {} marking variables",
            lib_marking::MAX_MARKING_VARS
        )));
    }
    if !marking.within_bounds() {
        return Err(invalid(format!(
            "marking.template: {designator}: marking variable names are a-z, 0-9 and _ \
             and names and values are at most {} bytes without control characters, and a \
             replacing marking has at most {} items",
            lib_marking::MAX_MARKING_VAR,
            lib_marking::MAX_MARKING_ITEMS
        )));
    }
    if let Some(spec) = &marking.replace
        && let Some(finding) = lib_marking::spec_findings(crate::ids::DefinitionId(instance), spec)
            .into_iter()
            .next()
    {
        return Err(invalid(format!(
            "marking.template: {designator}: {}",
            finding.message
        )));
    }
    if let Some(spec) = &marking.replace
        && let Some(finding) =
            lib_marking::artwork_findings(library, crate::ids::DefinitionId(instance), spec)
                .into_iter()
                .next()
    {
        return Err(invalid(format!(
            "marking.artwork: {designator}: {}",
            finding.message
        )));
    }
    Ok(())
}

fn check_with<'a>(
    project: &Project,
    instance: &ComponentInstance,
    occurrences: impl Iterator<Item = &'a SymbolOccurrence>,
    endpoints: impl Iterator<Item = Endpoint>,
) -> Result<()> {
    let resolved = resolve(&project.library, instance)?;
    let component = &resolved.component.definition;
    let symbol = &resolved.symbol.definition;
    let name = &instance.designator;
    if component.ties.len() != instance.ties.len() {
        return Err(invalid(format!(
            "The tie groups on {name} must agree with its component."
        )));
    }
    for spec in &component.ties {
        let usage = instance
            .ties
            .get(&spec.id)
            .ok_or_else(|| invalid(format!("Missing tie group on {name}.")))?;
        if spec.form == crate::library::tie::TieForm::Copper && !instance.population.is_populated()
        {
            return Err(invalid(format!(
                "{name} is fabricated copper and is always closed."
            )));
        }
        let landless = resolved
            .physical
            .is_some_and(|p| p.footprint.definition.pads.is_empty());
        if resolved.physical.is_some()
            && (usage.purpose == crate::library::tie::TiePurpose::KelvinSense) != landless
        {
            return Err(invalid(format!(
                "{name} needs a landless copper implementation for Kelvin sense."
            )));
        }
        if usage.anchors.values().any(|a| a.instance == instance.id) {
            return Err(invalid(format!("Anchor {name} on another part.")));
        }
        if usage.anchors.keys().any(|end| !spec.ends.contains(end))
            || (!usage.anchors.is_empty()
                && usage.purpose != crate::library::tie::TiePurpose::KelvinSense)
        {
            return Err(invalid(format!(
                "Choose a Kelvin sense end of {name} to anchor."
            )));
        }
        for anchor in usage.anchors.values() {
            let valid_target = project
                .drawing_instance(anchor.instance)
                .filter(|other| other.id != instance.id)
                .and_then(|other| resolve(&project.library, other).ok()?.physical)
                .and_then(|p| {
                    p.binding
                        .definition
                        .terminal_of(p.footprint.definition.pad(anchor.pad)?.terminal?)
                })
                .is_some();
            if !valid_target {
                return Err(invalid(format!(
                    "Anchor {name} on an electrical pad of another part."
                )));
            }
        }
    }
    check_properties(&project.library, component, instance)?;
    part::check_part(&project.library, instance)?;
    check_alternates(&project.library, instance, &instance.alternates)?;
    check_marking(&project.library, instance.id, name, &instance.marking)?;
    check_companion(project, instance.id, name, instance.companion_of)?;
    let mut placed = BTreeSet::new();
    for occurrence in occurrences {
        if symbol.unit(occurrence.unit).is_none() {
            return Err(invalid(format!(
                "{name}: unit {} is not a unit of its representation.",
                occurrence.unit
            )));
        }
        if !placed.insert(occurrence.unit) {
            return Err(Error::Conflict(format!(
                "{name}: unit {} is already placed.",
                occurrence.unit
            )));
        }
    }
    for unit in &instance.unused_units {
        if symbol.unit(*unit).is_none() {
            return Err(invalid(format!(
                "{name}: unit {unit} is not a unit of its representation."
            )));
        }
        if placed.contains(unit) {
            return Err(Error::Conflict(format!(
                "{name}: unit {unit} cannot be both placed and unused; clear the unused flag first."
            )));
        }
    }
    for terminal in &instance.no_connect {
        match component.terminal(*terminal) {
            None => {
                return Err(invalid(format!(
                    "{name}: no-connect names unknown terminal {terminal}."
                )));
            }
            Some(t) if !t.is_electrical() => {
                return Err(invalid(format!(
                    "{name}: terminal ‘{}’ is device NC or reserved and needs no project no-connect.",
                    t.name
                )));
            }
            Some(_) => {}
        }
    }
    for endpoint in endpoints {
        let terminal = component
            .terminal(endpoint.terminal)
            .ok_or_else(|| invalid("A wire references a missing terminal.".into()))?;
        if !terminal.is_electrical() {
            return Err(Error::Conflict(format!(
                "{}.",
                unwireable(name, &terminal.name)
            )));
        }
        let unit = owning_unit(symbol, terminal.id).ok_or_else(|| {
            invalid(format!(
                "{name}: terminal ‘{}’ has no pin in its representation.",
                terminal.name
            ))
        })?;
        if !placed.contains(&unit) {
            return Err(Error::Conflict(format!(
                "Place {} before wiring terminal ‘{}’.",
                display_label(project, instance, unit),
                terminal.name
            )));
        }
    }
    pins::check_configs(name, component, &instance.pin_config)?;
    check_functions(
        name,
        component,
        resolved.physical.as_ref(),
        &instance.functions,
        &instance.pin_config,
    )
}

/// Selections are structurally valid and the resolution has no conflicts:
/// capacity, exclusion and availability in the chosen binding are
/// invariants, never findings.
fn check_functions(
    name: &str,
    component: &ComponentDefinition,
    physical: Option<&PhysicalView<'_>>,
    selections: &FunctionSelections,
    config: &functions::PinConfigs,
) -> Result<()> {
    if selections.len() > component.terminals.len() {
        return Err(invalid(format!(
            "{name}: more function selections than terminals."
        )));
    }
    let resolution = resolve_functions(component, physical, selections, config)
        .map_err(|e| invalid(format!("{name}: {e}")))?;
    if resolution.conflicts.is_empty() {
        return Ok(());
    }
    let messages: Vec<&str> = resolution.conflicts.iter().map(|c| c.message()).collect();
    Err(Error::Conflict(format!("{name}: {}", messages.join(" "))))
}

fn field_view(library: &Library, r: FieldRef) -> Result<FieldView<'_>> {
    library.field_view(r).ok_or_else(|| {
        invalid(format!(
            "Field {r} or its quantity kind is not in the project library."
        ))
    })
}

/// A field error naming the instance, the field and its quantity kind.
fn in_field(name: &str, view: &FieldView<'_>, error: Error) -> Error {
    let kind = view
        .kind
        .map(|k| format!(" ({})", k.meta.name))
        .unwrap_or_default();
    let message = format!("{name} {}{kind}: {error}", view.field.meta.name);
    match error {
        Error::Limit(_) => Error::Limit(message),
        _ => Error::Invalid(message),
    }
}

/// Overrides name fields the pinned component selects, and assigned values
/// satisfy those field revisions.
fn check_properties(
    library: &Library,
    component: &ComponentDefinition,
    instance: &ComponentInstance,
) -> Result<()> {
    let name = &instance.designator;
    if instance.properties.len() > MAX_FIELDS {
        return Err(invalid(format!("{name}: at most 64 field overrides.")));
    }
    for (lineage, value) in &instance.properties {
        let selection = component.field(*lineage).ok_or_else(|| {
            invalid(format!(
                "{name}: field {lineage} is not selected by component {}.",
                instance.component
            ))
        })?;
        if let FieldOverride::Assigned(value) = value {
            let view = field_view(library, selection.field)?;
            fields::check_value(value, &view.field.definition.value_type, view.kind_body())
                .map_err(|e| in_field(name, &view, e))?;
        }
    }
    Ok(())
}

/// The effective value of every field the pinned component selects, in
/// selection order.
pub fn effective_fields(
    library: &Library,
    instance: &ComponentInstance,
) -> Result<Vec<EffectiveField>> {
    let component = library.component(instance.component).ok_or_else(|| {
        invalid(format!(
            "{} pins component {}, which is not in the project library.",
            instance.designator, instance.component
        ))
    })?;
    component
        .definition
        .fields
        .iter()
        .map(|selection| {
            let view = field_view(library, selection.field)?;
            Ok(fields::effective(
                &view.field.meta.name,
                &view.field.definition,
                view.kind_body(),
                selection,
                instance.properties.get(&selection.field.id),
            ))
        })
        .collect()
}

/// An instance's value text: its component's value template filled from
/// the instance's effective fields (`{Resistance}` → "4.7 kΩ"), else the
/// effective text of every typed field its component selects that has a
/// value, in selection order and space-separated, as the instance shows
/// them ("10 µF 16 V", "22 kΩ ±1%"). The one value source of the
/// schematic, the BOM and the placement file. `None` when nothing is
/// filled; never the component name.
pub fn value_text(library: &Library, instance: &ComponentInstance) -> Result<Option<String>> {
    let effective = effective_fields(library, instance)?;
    let component = library.component(instance.component).map(|c| &c.definition);
    Ok(value_of(component, &effective))
}

/// The value text `effective` fields give a component: [`value_text`]'s
/// rule, shared by a placed instance and the component editor's preview
/// (with [`default_fields`]), so both show the same value. A field with
/// no value adds nothing; its name is never a value.
pub fn value_of(
    component: Option<&ComponentDefinition>,
    effective: &[EffectiveField],
) -> Option<String> {
    if let Some(template) = component.and_then(|c| c.value_template.as_ref()) {
        return template.render(|lineage| {
            effective
                .iter()
                .find(|f| f.field.id == lineage)
                .and_then(|f| f.text.clone())
        });
    }
    let texts: Vec<String> = effective
        .iter()
        .filter_map(|f| f.text.as_deref())
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect();
    (!texts.is_empty()).then(|| texts.join(" "))
}

/// The effective value of every field `component` selects when nothing is
/// assigned, in selection order: what an instance placed now would show.
pub fn default_fields(
    library: &Library,
    component: &ComponentDefinition,
) -> Result<Vec<EffectiveField>> {
    component
        .fields
        .iter()
        .map(|selection| {
            let view = field_view(library, selection.field)?;
            Ok(fields::effective(
                &view.field.meta.name,
                &view.field.definition,
                view.kind_body(),
                selection,
                None,
            ))
        })
        .collect()
}

/// Choices offered by the pinned component; unit IDs exist in the resolved
/// representation; placed and unused exclusive; no-connect only on
/// electrical terminals; every wire endpoint's unit placed and electrical
/// (a wired no-connect terminal is a completeness error, not a refusal:
/// `instance.no_connect_connected`);
/// field values valid; function selections structurally valid and
/// conflict-free, including availability in the chosen binding.
pub fn check_instance(project: &Project, id: Id) -> Result<()> {
    let instance = project
        .drawing_instance(id)
        .ok_or_else(|| Error::NotFound("Unknown component instance.".into()))?;
    let local = project.sheet_binding(id).map_or(id, |(_, local)| local);
    let endpoints = project
        .wires
        .iter()
        .flat_map(|w| [w.from, w.to])
        .filter_map(WireEnd::terminal);
    check_with(
        project,
        instance,
        project.occurrences_of(local),
        endpoints.filter(move |e| e.instance == local),
    )
}

/// [`check_instance`] for every instance, with one pass over occurrences and
/// wires.
pub fn check_all(project: &Project) -> Result<()> {
    let mut occurrences: BTreeMap<Id, Vec<&SymbolOccurrence>> = BTreeMap::new();
    for occurrence in &project.occurrences {
        occurrences
            .entry(occurrence.instance)
            .or_default()
            .push(occurrence);
    }
    let mut endpoints: BTreeMap<Id, Vec<Endpoint>> = BTreeMap::new();
    for wire in &project.wires {
        for endpoint in [wire.from, wire.to]
            .into_iter()
            .filter_map(WireEnd::terminal)
        {
            endpoints
                .entry(endpoint.instance)
                .or_default()
                .push(endpoint);
        }
    }
    for instance in project.instances.iter().chain(&project.sheets.locals) {
        check_with(
            project,
            instance,
            occurrences.get(&instance.id).into_iter().flatten().copied(),
            endpoints.get(&instance.id).into_iter().flatten().copied(),
        )?;
    }
    Ok(())
}

/// Designators are well formed and unique case-insensitively.
pub fn check_designators(project: &Project) -> Result<()> {
    let mut seen = BTreeSet::new();
    for instance in &project.instances {
        if !designator_valid(&instance.designator) {
            return Err(invalid(
                "Designators must be 1–64 bytes without spaces or control characters.".into(),
            ));
        }
        if !seen.insert(instance.designator.to_lowercase()) {
            return Err(Error::Conflict(format!(
                "Designator {} is already used.",
                instance.designator
            )));
        }
    }
    Ok(())
}

/// What `component.place` creates: one instance and its first occurrence.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NewInstance {
    pub component: ComponentRef,
    /// An explicit designator, validated like `instance.set_designator`.
    /// Omitted, the core numbers the instance under the pinned component
    /// revision's designator prefix: the lowest free `{prefix}{n}`, n ≥ 1,
    /// unique case-insensitively within the project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub designator: Option<String>,
    /// Initial field values, applied as one `instance.set_properties` batch.
    #[serde(default)]
    pub properties: Vec<PropertyEdit>,
    /// The symbol drawn; the component's first representation when
    /// omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub representation: Option<DefinitionId>,
    /// The unit drawn first; the symbol's first unit when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<UnitId>,
    /// Where the first unit's origin goes on its sheet, `[x, y]` mm with y
    /// up; the page spans x from −30 to width − 30 and y from 30 − height to
    /// 30. An agent's position must lie inside that frame. Omitted, the
    /// unit goes to the next free spot inside the frame.
    #[serde(
        default,
        with = "crate::units::option_point_mm",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<[crate::units::Length; 2]>")]
    pub position: Option<PointNm>,
    pub physical: Option<PhysicalChoice>,
    /// The sheet the first unit is drawn on; the first sheet when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet: Option<SheetId>,
}

pub(crate) fn instance_mut(project: &mut Project, id: Id) -> Result<&mut ComponentInstance> {
    project
        .instances
        .iter_mut()
        .find(|i| i.id == id)
        .ok_or_else(|| Error::NotFound("Unknown component instance.".into()))
}

/// The one occurrence constructor: allocate and record an occurrence.
/// Callers check the instance afterwards.
pub(crate) fn add_occurrence(
    project: &mut Project,
    instance: Id,
    unit: UnitId,
    position: PointNm,
    sheet: SheetId,
) -> Result<Id> {
    if project.sheet(sheet).is_none() {
        return Err(Error::NotFound("Unknown sheet.".into()));
    }
    let id = project.allocate()?;
    project.occurrences.push(SymbolOccurrence {
        id,
        sheet,
        instance,
        unit,
        position,
        rotation: Rotation::R0,
        mirror: false,
    });
    Ok(id)
}

/// What placing a component draws and builds when the request leaves it
/// open: its first representation, that symbol's first unit, and its first
/// offered implementation with that binding's first footprint, if any.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FirstChoices {
    pub representation: DefinitionId,
    pub unit: UnitId,
    pub physical: Option<PhysicalChoice>,
}

/// [`FirstChoices`] of `component`; `None` when the project holds no such
/// published revision, or it has no representation with a unit.
pub fn first_choices(project: &Project, component: ComponentRef) -> Option<FirstChoices> {
    let library = &project.library;
    let published = library.component(component)?;
    let symbol_ref = *published.definition.representations.first()?;
    let symbol = library.symbol(symbol_ref)?;
    let unit = symbol.definition.units.first()?;
    let physical = published.definition.implementations.first().and_then(|b| {
        let binding = library.binding(*b)?;
        let footprint = binding.definition.footprints.first()?;
        Some(PhysicalChoice {
            binding: b.id,
            footprint: footprint.id,
        })
    });
    Some(FirstChoices {
        representation: symbol_ref.id,
        unit: unit.id,
        physical,
    })
}

/// Create an instance and the occurrence of its first unit. Callers stage
/// this on a candidate project they discard on failure. An omitted
/// representation or unit is the component's first ([`first_choices`]); an
/// omitted position is the sheet's origin, which `component.place` then
/// moves to a free spot (`schematic::spot`).
pub fn place(project: &mut Project, request: NewInstance) -> Result<(Id, Id)> {
    let Some(component) = project.library.component(request.component) else {
        return Err(Error::NotFound(
            "Choose a published component revision first.".into(),
        ));
    };
    let first = first_choices(project, request.component);
    let (representation, unit) = match (request.representation, request.unit) {
        (Some(representation), Some(unit)) => (representation, unit),
        (representation, unit) => {
            let first = first.as_ref().ok_or_else(|| {
                Error::Invalid(format!(
                    "{} has no symbol with a unit to draw, so it cannot be placed on a sheet. Place it on the board only (component.place_board_only), or add a symbol to the component first.",
                    component.meta.name
                ))
            })?;
            (
                representation.unwrap_or(first.representation),
                unit.unwrap_or(first.unit),
            )
        }
    };
    let physical = request.physical.or_else(|| first.and_then(|f| f.physical));
    let designator = match request.designator {
        Some(designator) => designator,
        None => next_designator(project, &component.definition.designator_prefix)?,
    };
    let tie = component.definition.ties.first();
    let population = tie
        .map(|s| crate::model::Population::from(s.form))
        .unwrap_or_default();
    let ties = ties::initial_usage(&project.library, &component.definition, physical);
    let id = project.allocate()?;
    project.instances.push(ComponentInstance {
        ties,
        id,
        component: request.component,
        designator,
        properties: InstanceFields::new(),
        representation,
        physical,
        unused_units: BTreeSet::new(),
        no_connect: BTreeSet::new(),
        functions: FunctionSelections::new(),
        part: None,
        alternates: Vec::new(),
        pin_config: Default::default(),
        marking: Default::default(),
        text_placements: Default::default(),
        board_only: false,
        population,
        bom_excluded: false,
        placement_excluded: false,
        companion_of: None,
    });
    let sheet = request.sheet.unwrap_or_else(|| project.sheets.first());
    let position = request.position.unwrap_or(PointNm::ORIGIN);
    let occurrence = add_occurrence(project, id, unit, position, sheet)?;
    apply_properties(project, id, &request.properties)?;
    fit_sole_orderable(project, id)?;
    check_instance(project, id)?;
    check_designators(project)?;
    Ok((id, occurrence))
}

/// A generated part made for exactly one orderable part number is fitted
/// with that manufacturer Part when placed, so the BOM names it without a
/// further choice; it is left generic when the Part would not agree with
/// the instance (another physical choice).
fn fit_sole_orderable(project: &mut Project, id: Id) -> Result<()> {
    let component = instance_mut(project, id)?.component;
    let Some(part) = crate::library::generated::sole_orderable(&project.library, component) else {
        return Ok(());
    };
    instance_mut(project, id)?.part = Some(part);
    let fits = project
        .instance(id)
        .is_some_and(|i| part_findings(&project.library, i).is_empty());
    if !fits {
        instance_mut(project, id)?.part = None;
    }
    Ok(())
}

/// Create one instance with no occurrence: every unit of its
/// representation unused (a mechanical part placed on the board,
/// docs/mechanical-parts.md). Without a designator the core numbers it
/// under the component's prefix.
pub fn place_off_sheet(
    project: &mut Project,
    component: ComponentRef,
    representation: crate::ids::SymbolRef,
    physical: PhysicalChoice,
    designator: Option<String>,
) -> Result<Id> {
    let Some(published) = project.library.component(component) else {
        return Err(Error::NotFound(
            "Choose a published component revision first.".into(),
        ));
    };
    let prefix = published.definition.designator_prefix.clone();
    let units: BTreeSet<UnitId> = project
        .library
        .symbol(representation)
        .map(|s| s.definition.units.iter().map(|u| u.id).collect())
        .unwrap_or_default();
    let designator = match designator {
        Some(designator) => designator,
        None => next_designator(project, &prefix)?,
    };
    let tie = published.definition.ties.first();
    let population = tie
        .map(|s| crate::model::Population::from(s.form))
        .unwrap_or_default();
    let ties = ties::initial_usage(&project.library, &published.definition, Some(physical));
    let id = project.allocate()?;
    project.instances.push(ComponentInstance {
        ties,
        id,
        component,
        designator,
        properties: InstanceFields::new(),
        representation: representation.id,
        physical: Some(physical),
        unused_units: units,
        no_connect: BTreeSet::new(),
        functions: FunctionSelections::new(),
        part: None,
        alternates: Vec::new(),
        pin_config: Default::default(),
        marking: Default::default(),
        text_placements: Default::default(),
        board_only: false,
        population,
        bom_excluded: false,
        placement_excluded: false,
        companion_of: None,
    });
    check_instance(project, id)?;
    check_designators(project)?;
    Ok(id)
}

/// The lowest free designator `{prefix}{n}`, n ≥ 1, compared
/// case-insensitively with every designator in the project. Fails for a
/// prefix that is not 1–8 uppercase letters.
pub fn next_designator(project: &Project, prefix: &str) -> Result<String> {
    if !designator_prefix_valid(prefix) {
        return Err(invalid(format!(
            "The component's designator prefix ‘{prefix}’ is not 1–8 uppercase letters; give a designator."
        )));
    }
    // Numbers already taken under this prefix (using Unicode case folding to
    // match `check_designators`). At most one per instance is taken, so a free
    // number lies within 1..=instances + 1.
    let taken: BTreeSet<String> = project
        .instances
        .iter()
        .map(|i| i.designator.to_lowercase())
        .collect();
    (1..=project.instances.len().saturating_add(1))
        .map(|n| format!("{prefix}{n}"))
        .find(|candidate| !taken.contains(&candidate.to_lowercase()))
        .ok_or_else(|| Error::Limit("No free designator number is left.".into()))
}

/// Remove an instance with nothing attached. Occurrences, wires and the
/// placement are detached first by `schematic` and `layout`.
pub fn remove(project: &mut Project, id: Id) -> Result<()> {
    if project.instance(id).is_none() {
        return Err(Error::NotFound("Unknown component instance.".into()));
    }
    if project.occurrences_of(id).next().is_some()
        || project.placement_of(id).is_some()
        || project
            .wires
            .iter()
            .flat_map(|w| [w.from, w.to])
            .filter_map(WireEnd::terminal)
            .any(|e| e.instance == id)
    {
        return Err(Error::Conflict(
            "Detach the instance's occurrences, wires and placement before removing it.".into(),
        ));
    }
    project.instances.retain(|i| i.id != id);
    for other in project.instances.iter_mut() {
        for usage in other.ties.values_mut() {
            usage.anchors.retain(|_, anchor| anchor.instance != id);
        }
    }
    Ok(())
}

/// The configuration an instance takes on in another revision of its
/// component lineage, with its units already mapped by the caller.
pub(crate) struct Retarget {
    pub component: ComponentRef,
    pub representation: DefinitionId,
    pub physical: Option<PhysicalChoice>,
    pub unused_units: BTreeSet<UnitId>,
    /// Each remaining occurrence of the instance and the target unit it draws.
    pub units: Vec<(Id, UnitId)>,
    /// Field overrides carried by [`carry_properties`].
    pub properties: InstanceFields,
    /// Function selections carried by [`carry_functions`].
    pub functions: FunctionSelections,
}

/// Pin an instance to another revision of its lineage. Project no-connect
/// markers and pin configurations on terminals the target removes or
/// declares NC are dropped ([`pins::carry_pin_config`]); the
/// caller has already unplaced dropped units and removed wires on such
/// terminals through `schematic`, and checks the instance once its schematic
/// is regrouped.
pub(crate) fn retarget(project: &mut Project, id: Id, target: Retarget) -> Result<()> {
    let component = project
        .library
        .component(target.component)
        .map(|c| c.definition.clone())
        .ok_or_else(|| {
            Error::NotFound(
                "Target exact component revision is not in the project snapshot.".into(),
            )
        })?;
    if let Some(stray) = target
        .units
        .iter()
        .find(|(o, _)| project.occurrence(*o).is_none_or(|o| o.instance != id))
    {
        return Err(Error::Invalid(format!(
            "Occurrence {} is not an occurrence of this instance.",
            stray.0
        )));
    }
    for occurrence in &mut project.occurrences {
        if let Some((_, unit)) = target.units.iter().find(|(o, _)| *o == occurrence.id) {
            occurrence.unit = *unit;
        }
    }
    let mut ties = ties::initial_usage(&project.library, &component, target.physical);
    let instance = instance_mut(project, id)?;
    if instance.component.id == target.component.id {
        for (group, usage) in &mut ties {
            if let Some(previous) = instance.ties.get(group) {
                *usage = previous.clone();
            }
        }
    }
    if instance.ties.is_empty()
        && !ties.is_empty()
        && let Some(spec) = component.ties.first()
    {
        instance.population = spec.form.into();
    }
    instance.ties = ties;
    let old_footprint = instance.physical.map(|p| p.footprint);
    instance.component = target.component;
    instance.representation = target.representation;
    instance.physical = target.physical;
    instance.unused_units = target.unused_units;
    instance.properties = target.properties;
    instance.functions = target.functions;
    instance.no_connect.retain(|t| wirable(&component, *t));
    instance.pin_config = pins::carry_pin_config(&instance.pin_config, &component);
    text::follow_footprint(project, id, old_footprint);
    Ok(())
}

/// Reannotate. Every identity stays; only the label changes.
pub fn set_designator(project: &mut Project, id: Id, designator: String) -> Result<()> {
    instance_mut(project, id)?.designator = designator;
    check_designators(project)
}

/// Tag an instance as a physical companion / decoupling part of another
/// instance (and optional terminal), or clear the tag with `None`.
pub fn set_companion(
    project: &mut Project,
    id: Id,
    target: Option<crate::model::CompanionTarget>,
) -> Result<()> {
    let self_des = project
        .instance(id)
        .ok_or_else(|| Error::NotFound("Unknown component instance.".into()))?
        .designator
        .clone();
    check_companion(project, id, &self_des, target)?;
    instance_mut(project, id)?.companion_of = target;
    Ok(())
}

/// Whether `instance.set_companion` restates the instance's current companion tag.
pub(crate) fn companion_restated(
    project: &Project,
    id: Id,
    target: Option<crate::model::CompanionTarget>,
) -> Result<bool> {
    let inst = project
        .instance(id)
        .ok_or_else(|| Error::NotFound("Unknown component instance.".into()))?;
    check_companion(project, id, &inst.designator, target)?;
    Ok(inst.companion_of == target)
}

/// Set the ordered list of approved alternate manufacturer Parts for an instance.
pub fn set_alternates(project: &mut Project, id: Id, alternates: Vec<PartRef>) -> Result<()> {
    let inst = project
        .instance(id)
        .ok_or_else(|| Error::NotFound("Unknown component instance.".into()))?;
    check_alternates(&project.library, inst, &alternates)?;
    instance_mut(project, id)?.alternates = alternates;
    Ok(())
}

/// Whether `instance.set_alternates` restates the instance's current alternates list.
pub(crate) fn alternates_restated(
    project: &Project,
    id: Id,
    alternates: &[PartRef],
) -> Result<bool> {
    let inst = project
        .instance(id)
        .ok_or_else(|| Error::NotFound("Unknown component instance.".into()))?;
    check_alternates(&project.library, inst, alternates)?;
    Ok(inst.alternates == alternates)
}

/// Apply up to 64 field edits to one instance's overrides as one batch.
/// Each field must be selected by the pinned component; any invalid edit
/// fails the whole batch.
fn apply_properties(project: &mut Project, id: Id, edits: &[PropertyEdit]) -> Result<()> {
    if edits.len() > MAX_PROPERTY_EDITS {
        return Err(invalid("Change between 1 and 64 fields at a time.".into()));
    }
    let instance = project
        .instance(id)
        .ok_or_else(|| Error::NotFound("Unknown component instance.".into()))?;
    let library = &project.library;
    let component = library.component(instance.component).ok_or_else(|| {
        Error::NotFound("The pinned component revision is not in the project library.".into())
    })?;
    let mut overrides = instance.properties.clone();
    let mut seen = BTreeSet::new();
    for edit in edits {
        if !seen.insert(edit.field) {
            return Err(invalid(format!(
                "{}: field {} is edited twice.",
                instance.designator, edit.field
            )));
        }
        let selection = component.definition.field(edit.field).ok_or_else(|| {
            invalid(format!(
                "{}: field {} is not selected by component {}.",
                instance.designator, edit.field, instance.component
            ))
        })?;
        let view = field_view(library, selection.field)?;
        fields::apply_input(
            &mut overrides,
            edit.field,
            &edit.input,
            &view.field.definition,
            view.kind_body(),
        )
        .map_err(|e| in_field(&instance.designator, &view, e))?;
    }
    instance_mut(project, id)?.properties = overrides;
    Ok(())
}

/// `instance.set_properties`: apply 1–64 field edits atomically and return
/// every effective field of the instance.
pub fn set_properties(
    project: &mut Project,
    id: Id,
    edits: &[PropertyEdit],
) -> Result<Vec<EffectiveField>> {
    if edits.is_empty() {
        return Err(invalid("Change between 1 and 64 fields at a time.".into()));
    }
    apply_properties(project, id, edits)?;
    check_instance(project, id)?;
    let instance = project
        .instance(id)
        .ok_or_else(|| Error::NotFound("Unknown component instance.".into()))?;
    effective_fields(&project.library, instance)
}

/// The overrides an instance keeps when it moves to `target`, another
/// revision of its component lineage. A valid override is preserved. An
/// assigned value whose field the target no longer selects, whose value type
/// or quantity-kind lineage changes, or which no longer satisfies the target
/// field blocks until `resolutions` names that field; an explicit unset of a
/// removed field is dropped. Resolutions are applied as property edits
/// against the target fields; `Inherit` also resolves a removed field.
pub(crate) fn carry_properties(
    library: &Library,
    old: &ComponentInstance,
    target: &ComponentDefinition,
    resolutions: &[PropertyEdit],
) -> Result<InstanceFields> {
    let name = &old.designator;
    let current = library.component(old.component).ok_or_else(|| {
        Error::NotFound("The pinned component revision is not in the project library.".into())
    })?;
    let mut resolved = BTreeSet::new();
    for resolution in resolutions {
        if !resolved.insert(resolution.field) {
            return Err(invalid(format!(
                "{name}: field {} is resolved twice.",
                resolution.field
            )));
        }
    }
    let current_field = |lineage: DefinitionId| {
        current
            .definition
            .field(lineage)
            .and_then(|s| library.field(s.field))
    };
    let label = |lineage: DefinitionId| {
        current_field(lineage).map_or_else(|| lineage.to_string(), |f| f.meta.name.clone())
    };
    let mut next = InstanceFields::new();
    for (lineage, value) in &old.properties {
        if resolved.contains(lineage) {
            next.insert(*lineage, value.clone());
            continue;
        }
        let Some(selection) = target.field(*lineage) else {
            if matches!(value, FieldOverride::Assigned(_)) {
                return Err(Error::Conflict(format!(
                    "{name}: field ‘{}’ has a value of its own, but the new revision no longer has this field. Decide what happens to the value: drop it, or keep the field on the component (an update FieldResolution).",
                    label(*lineage)
                )));
            }
            continue;
        };
        if let FieldOverride::Assigned(assigned) = value {
            let view = field_view(library, selection.field)?;
            let new_type = &view.field.definition.value_type;
            let same_meaning = current_field(*lineage)
                .is_some_and(|f| fields::compatible(&f.definition.value_type, new_type));
            if !same_meaning || fields::check_value(assigned, new_type, view.kind_body()).is_err() {
                return Err(Error::Conflict(format!(
                    "{name}: the value of field ‘{}’ does not fit its new definition (field revision {}). Enter a value that fits, or drop it (an update FieldResolution).",
                    label(*lineage),
                    selection.field
                )));
            }
        }
        next.insert(*lineage, value.clone());
    }
    for resolution in resolutions {
        match target.field(resolution.field) {
            Some(selection) => {
                let view = field_view(library, selection.field)?;
                fields::apply_input(
                    &mut next,
                    resolution.field,
                    &resolution.input,
                    &view.field.definition,
                    view.kind_body(),
                )
                .map_err(|e| in_field(name, &view, e))?;
            }
            None if resolution.input == PropertyInput::Inherit => {
                next.remove(&resolution.field);
            }
            None => {
                return Err(invalid(format!(
                    "{name}: the target revision does not select field {}; only Inherit resolves it.",
                    resolution.field
                )));
            }
        }
    }
    Ok(next)
}

/// `instance.select_functions`: apply 1–256 selection edits atomically. The
/// final state is checked once, so a batch may move a resource role between
/// terminals without an intermediate state. Returns the new resolution.
pub fn select_functions(
    project: &mut Project,
    id: Id,
    edits: &[FunctionEdit],
) -> Result<Resolution> {
    let instance = project
        .instance(id)
        .ok_or_else(|| Error::NotFound("Unknown component instance.".into()))?;
    let selections = functions::apply_edits(&instance.functions, edits)?;
    instance_mut(project, id)?.functions = selections;
    check_instance(project, id)?;
    let instance = project
        .instance(id)
        .ok_or_else(|| Error::NotFound("Unknown component instance.".into()))?;
    function_resolution(&project.library, instance)
}

/// The selections an instance keeps when it moves to `target`, another
/// revision of its component lineage. Selections are keyed by ID, so a
/// reordered or relabeled function keeps its selection. A selection whose
/// function the target no longer offers on that terminal blocks until
/// `resolutions` names the terminal; resolutions are applied as selection
/// edits. Conflicts in the result are rejected by [`check_instance`].
pub(crate) fn carry_functions(
    old: &ComponentInstance,
    target: &ComponentDefinition,
    resolutions: &[FunctionEdit],
) -> Result<FunctionSelections> {
    let name = &old.designator;
    let mut next = FunctionSelections::new();
    for (terminal, function) in &old.functions {
        if resolutions.iter().any(|r| r.terminal == *terminal) {
            next.insert(*terminal, *function);
            continue;
        }
        let offered = target
            .terminal(*terminal)
            .and_then(|t| t.functions())
            .is_some_and(|f| f.function(*function).is_some());
        if !offered {
            return Err(Error::Conflict(format!(
                "{name} terminal {terminal}: selected function {function} is not offered by the target revision; supply a FunctionResolution."
            )));
        }
        next.insert(*terminal, *function);
    }
    if resolutions.is_empty() {
        return Ok(next);
    }
    functions::apply_edits(&next, resolutions).map_err(|e| invalid(format!("{name}: {e}")))
}

/// Carry a current unit's occurrence or unused flag to a unit of the target
/// representation, or drop it.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UnitTarget {
    Unit(UnitId),
    Drop,
}

/// Where an instance's occurrences and unused flags go in a target
/// representation.
pub(crate) struct UnitCarry {
    /// Occurrences that stay, with their target unit.
    pub moved: Vec<(Id, UnitId)>,
    /// Occurrences that leave the sheet.
    pub dropped: Vec<Id>,
    /// Unused flags in the target representation.
    pub unused: BTreeSet<UnitId>,
}

/// The unit-carry rule for moving `old` to `symbol`, another revision of its
/// representation or (when `lineage_changed`) another representation lineage.
/// Unit IDs are lineage-local: within a lineage a unit keeps its meaning and a
/// removed unused unit only loses its flag; across lineages every occurrence
/// and unused flag needs an explicit resolution. Each target unit is claimed
/// once. Pure: the caller applies the result.
pub(crate) fn carry_units(
    project: &Project,
    old: &ComponentInstance,
    symbol: &SymbolDefinition,
    lineage_changed: bool,
    resolutions: &[(UnitId, UnitTarget)],
) -> Result<UnitCarry> {
    let name = &old.designator;
    let mut keys = BTreeSet::new();
    for (unit, _) in resolutions {
        if !keys.insert(*unit) {
            return Err(invalid("A unit is resolved twice.".into()));
        }
        let used = project.occurrences_of(old.id).any(|o| o.unit == *unit)
            || old.unused_units.contains(unit);
        if !used {
            return Err(invalid(format!(
                "{name}: unit {unit} has no occurrence or unused flag to resolve."
            )));
        }
    }
    let resolution_for = |unit: UnitId| {
        resolutions
            .iter()
            .find(|(u, _)| *u == unit)
            .map(|(_, t)| *t)
    };
    let mut claimed = BTreeSet::new();
    let mut claim = |unit: UnitId| -> Result<()> {
        if symbol.unit(unit).is_none() {
            return Err(invalid(format!(
                "{name}: unit {unit} is not a unit of the target representation."
            )));
        }
        if !claimed.insert(unit) {
            return Err(Error::Conflict(format!(
                "{name}: unit {unit} of the target representation is claimed twice."
            )));
        }
        Ok(())
    };
    let mut carry = UnitCarry {
        moved: Vec::new(),
        dropped: Vec::new(),
        unused: BTreeSet::new(),
    };
    for occurrence in project.occurrences_of(old.id) {
        let target = match resolution_for(occurrence.unit) {
            Some(UnitTarget::Unit(unit)) => Some(unit),
            Some(UnitTarget::Drop) => None,
            None if !lineage_changed && symbol.unit(occurrence.unit).is_some() => {
                Some(occurrence.unit)
            }
            None => {
                return Err(Error::Conflict(format!(
                    "{}: placed unit {} has no counterpart in the target representation; supply a UnitResolution.",
                    display_label(project, old, occurrence.unit),
                    occurrence.unit
                )));
            }
        };
        match target {
            Some(unit) => {
                claim(unit)?;
                carry.moved.push((occurrence.id, unit));
            }
            None => carry.dropped.push(occurrence.id),
        }
    }
    for unit in &old.unused_units {
        match resolution_for(*unit) {
            Some(UnitTarget::Unit(target)) => {
                claim(target)?;
                carry.unused.insert(target);
            }
            Some(UnitTarget::Drop) => {}
            None if !lineage_changed => {
                if symbol.unit(*unit).is_some() {
                    claim(*unit)?;
                    carry.unused.insert(*unit);
                }
            }
            None => {
                return Err(Error::Conflict(format!(
                    "{name}: unused unit {unit} has no counterpart in the target representation; supply a UnitResolution."
                )));
            }
        }
    }
    Ok(carry)
}

/// Terminals of instance `id` that carry at least one wire.
pub(crate) fn wired_terminals(project: &Project, id: Id) -> BTreeSet<TerminalId> {
    project
        .wires
        .iter()
        .flat_map(|w| [w.from, w.to])
        .filter_map(WireEnd::terminal)
        .filter(|e| e.instance == id)
        .map(|e| e.terminal)
        .collect()
}

/// The decision for a wired terminal whose pin moves into a unit that is
/// not placed.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum RegroupAction {
    /// Place the target unit here (clearing its unused flag).
    PlaceUnit {
        #[serde(with = "crate::units::point_mm")]
        #[schemars(with = "[crate::units::Length; 2]")]
        position: PointNm,
    },
    /// Remove the terminal's wires; the plan lists them.
    AcceptDisconnect,
}

/// The decisions [`regroup`] collects for one instance.
pub(crate) struct Regroup {
    /// Units to place; the first placement named for a unit wins.
    pub places: Vec<(UnitId, PointNm)>,
    /// Terminals whose wires are removed.
    pub disconnects: BTreeSet<TerminalId>,
}

/// The regroup rule: every wired terminal of instance `id` whose pin in
/// `symbol` lies in a unit outside `placed` needs an explicit decision from
/// `decide`, either placing that unit or accepting the disconnect. Pure: the
/// caller applies the result through `schematic`.
pub(crate) fn regroup<'a>(
    project: &Project,
    id: Id,
    symbol: &SymbolDefinition,
    placed: &BTreeSet<UnitId>,
    decide: impl Fn(TerminalId) -> Option<&'a RegroupAction>,
) -> Result<Regroup> {
    let name = project
        .instance(id)
        .map(|i| i.designator.as_str())
        .unwrap_or("?");
    let mut result = Regroup {
        places: Vec::new(),
        disconnects: BTreeSet::new(),
    };
    for terminal in wired_terminals(project, id) {
        let Some(unit) = owning_unit(symbol, terminal) else {
            continue;
        };
        if placed.contains(&unit) || result.places.iter().any(|(u, _)| *u == unit) {
            continue;
        }
        match decide(terminal) {
            Some(RegroupAction::PlaceUnit { position }) => result.places.push((unit, *position)),
            Some(RegroupAction::AcceptDisconnect) => {
                result.disconnects.insert(terminal);
            }
            None => {
                return Err(Error::Conflict(format!(
                    "{name} terminal {terminal} is wired and moves to unit {}, which is not placed; supply a RegroupResolution to place the unit or accept disconnecting its wires.",
                    symbol.unit(unit).map(|u| u.label.as_str()).unwrap_or("?")
                )));
            }
        }
    }
    Ok(result)
}

/// Mark a unit unused or clear the mark. Rejected while the unit is placed;
/// never changes no-connect markers.
pub fn set_unit_unused(project: &mut Project, id: Id, unit: UnitId, unused: bool) -> Result<()> {
    let instance = instance_mut(project, id)?;
    if unused {
        instance.unused_units.insert(unit);
    } else {
        instance.unused_units.remove(&unit);
    }
    check_instance(project, id)
}

/// Record or clear project no-connect decisions on terminals.
pub fn set_no_connect(
    project: &mut Project,
    id: Id,
    terminals: &[TerminalId],
    no_connect: bool,
) -> Result<()> {
    if terminals.is_empty() || terminals.len() > MAX_NO_CONNECT_EDIT {
        return Err(invalid(
            "Change between 1 and 256 no-connect markers at a time.".into(),
        ));
    }
    let instance = project
        .instance(id)
        .ok_or_else(|| Error::NotFound("Unknown component instance.".into()))?;
    let component = &resolve(&project.library, instance)?.component.definition;
    if let Some(unknown) = terminals.iter().find(|t| component.terminal(**t).is_none()) {
        return Err(invalid(format!("Unknown terminal {unknown}.")));
    }
    let instance = instance_mut(project, id)?;
    for terminal in terminals {
        if no_connect {
            instance.no_connect.insert(*terminal);
        } else {
            instance.no_connect.remove(terminal);
        }
    }
    check_instance(project, id)
}
