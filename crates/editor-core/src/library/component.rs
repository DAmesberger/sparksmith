//! Component definitions: electrical terminals and the exact symbols,
//! bindings and fields a revision allows.
use super::publish::{issue, object};
use super::{Library, MAX_COMPONENT_LISTS, MAX_LABEL, MAX_TERMINALS, printable};
use crate::diagnostics::FindingCode;
use crate::diagnostics::{Finding, ObjectRef};
use crate::fields::{self, FieldSelection, MAX_FIELDS};
use crate::functions::{
    self, FunctionConstraint, Resource, TerminalDeclaration, TerminalFunctions,
};
use crate::ids::{BindingRef, ContentHash, DefinitionId, DefinitionRef, SymbolRef, TerminalId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Longest designator prefix, in letters.
pub const MAX_DESIGNATOR_PREFIX: usize = 8;

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ComponentDefinition {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ties: Vec<super::tie::TieSpec>,
    #[serde(default, skip_serializing_if = "super::tie::Assembly::is_bought")]
    pub assembly: super::tie::Assembly,
    /// Next unused local ID. Retired IDs are never reused.
    pub next_local: u32,
    /// The letters `component.place` numbers new instances under when no
    /// designator is given (`R` → R1, R2, …): 1–8 uppercase ASCII letters,
    /// for example `R`, `C`, `L`, `D`, `Q`, `U` or `J`. Authored data; the
    /// editor never derives it from names or values.
    pub designator_prefix: String,
    pub terminals: Vec<Terminal>,
    /// Shared resources whose roles terminal functions take.
    pub resources: Vec<Resource>,
    /// Rules between functions, scoped to one instance.
    pub constraints: Vec<FunctionConstraint>,
    /// Allowed representations, at most one revision per symbol lineage.
    pub representations: Vec<SymbolRef>,
    /// Allowed physical implementations, at most one revision per binding
    /// lineage. A revision with none is schematic-usable only.
    pub implementations: Vec<BindingRef>,
    /// Selected fields, at most one revision per field lineage, with
    /// component defaults.
    pub fields: Vec<FieldSelection>,
    /// What a placed part shows as its value (schematic, BOM, placement
    /// file): alternatives over the selected fields, the first filled one
    /// winning. Without one, every field with a value is shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_template: Option<fields::ValueTemplate>,
    /// C1: sandboxed Rhai pin rules, part of the revision (F2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pin_rules: Vec<functions::PinRule>,
    /// D4: the generic marking of every instance (an exact Part's top mark
    /// takes precedence).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marking: Option<Box<super::marking::MarkingSpec>>,
    /// C3/C5: import review state (F8); `None` when nothing is pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<Box<super::pinout::ImportReview>>,
    /// Simulation models (SPICE, IBIS, Touchstone S-parameters, digital / HDL) attached to this component.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sim_models: Vec<SimModelRef>,
    /// Thermal ratings and junction-to-ambient/board/case resistances.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thermal: Option<ThermalSpec>,
}

/// Simulation model format for [`SimModelRef`].
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SimModelKind {
    Spice,
    Ibis,
    Touchstone,
    Digital,
    VerilogAms,
    Verilog,
    Vhdl,
}

impl SimModelKind {
    /// Whether this simulation model is a digital or mixed-signal HDL format.
    pub fn is_digital(self) -> bool {
        matches!(
            self,
            Self::Digital | Self::VerilogAms | Self::Verilog | Self::Vhdl
        )
    }
}

/// A simulation model attached to a component definition.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SimModelRef {
    pub kind: SimModelKind,
    pub asset: ContentHash,
    pub model_name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pin_map: Vec<TerminalId>,
}

/// Thermal ratings for a component definition (non-length SI quantities).
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ThermalSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tj_max_c: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r_theta_ja_c_per_w: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r_theta_jb_c_per_w: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r_theta_jc_c_per_w: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_power_mw: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Terminal {
    pub id: TerminalId,
    pub name: String,
    pub class: TerminalClass,
    /// Optional pin-level handling or datasheet note (e.g. active-low behavior,
    /// must-not-float constraints, internal connections, or reserved/NC guidance).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// What a terminal is, as the definition classifies it.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TerminalClass {
    /// An electrical terminal with one or more alternative functions.
    Electrical(TerminalFunctions),
    /// Device-declared not connected: no functions, never wired, needs no
    /// project decision.
    DeviceNc,
    /// Reserved by the device: no functions, never wired, needs no project
    /// decision.
    Reserved,
}

impl Terminal {
    /// The terminal's functions; `None` for device-NC and reserved terminals.
    pub fn functions(&self) -> Option<&TerminalFunctions> {
        match &self.class {
            TerminalClass::Electrical(functions) => Some(functions),
            TerminalClass::DeviceNc | TerminalClass::Reserved => None,
        }
    }
    pub fn is_electrical(&self) -> bool {
        self.functions().is_some()
    }
}

impl ComponentDefinition {
    pub fn terminal(&self, id: TerminalId) -> Option<&Terminal> {
        self.terminals.iter().find(|t| t.id == id)
    }
    /// Every terminal with a label that tells it apart from the others, in
    /// declaration order: its name, and where several share a name (a
    /// module's GND terminals are separate connection points), the name
    /// with its place among them ("GND · 2"). For a list to choose a
    /// terminal from, where equal names would read as one choice.
    pub fn terminal_labels(&self) -> Vec<(TerminalId, String)> {
        let mut count: std::collections::BTreeMap<&str, usize> = Default::default();
        for t in &self.terminals {
            *count.entry(t.name.trim()).or_default() += 1;
        }
        let mut seen: std::collections::BTreeMap<&str, usize> = Default::default();
        self.terminals
            .iter()
            .map(|t| {
                let name = t.name.trim();
                let label = if count.get(name).copied().unwrap_or(0) > 1 {
                    let n = seen.entry(name).or_default();
                    *n += 1;
                    format!("{name} · {n}")
                } else {
                    name.to_owned()
                };
                (t.id, label)
            })
            .collect()
    }
    /// Every terminal as the function resolver sees it.
    pub fn declarations(&self) -> Vec<TerminalDeclaration<'_>> {
        self.terminals
            .iter()
            .map(|t| TerminalDeclaration {
                terminal: t.id,
                name: &t.name,
                functions: t.functions(),
            })
            .collect()
    }
    /// `scratch` without the selections that no longer name a declared
    /// function of their terminal.
    pub fn valid_scratch(
        &self,
        scratch: &functions::FunctionSelections,
    ) -> functions::FunctionSelections {
        scratch
            .iter()
            .filter(|(t, f)| {
                self.terminal(**t)
                    .and_then(|t| t.functions())
                    .is_some_and(|d| d.function(**f).is_some())
            })
            .map(|(t, f)| (*t, *f))
            .collect()
    }
    /// Resolve with the scratch selection `scratch` (its stale selections
    /// left out) and give each rule's own verdict: the one explain pipeline,
    /// [`functions::explain_rules`], shared by the rules panel and
    /// `library.explain_rules`.
    pub fn explain_rules(
        &self,
        scratch: &functions::FunctionSelections,
    ) -> crate::diagnostics::Result<(functions::Resolution, functions::rules::RuleExplanations)>
    {
        functions::explain_rules(
            &self.declarations(),
            &self.resources,
            &self.constraints,
            &self.valid_scratch(scratch),
            &self.pin_rules,
            &functions::PinConfigs::default(),
        )
    }
    /// The over-blocking sweep of this component's rules
    /// ([`functions::rules::sweep`]).
    pub fn sweep_rules(&self) -> crate::diagnostics::Result<functions::rules::RuleSweep> {
        functions::rules::sweep(
            &self.declarations(),
            &self.resources,
            &self.constraints,
            &self.pin_rules,
        )
    }
    /// The listed revision of a symbol lineage.
    pub fn representation(&self, lineage: DefinitionId) -> Option<SymbolRef> {
        self.representations
            .iter()
            .copied()
            .find(|r| r.id == lineage)
    }
    /// The listed revision of a binding lineage.
    pub fn implementation(&self, lineage: DefinitionId) -> Option<BindingRef> {
        self.implementations
            .iter()
            .copied()
            .find(|r| r.id == lineage)
    }

    /// The selection of a field lineage.
    pub fn field(&self, lineage: DefinitionId) -> Option<&FieldSelection> {
        self.fields.iter().find(|f| f.field.id == lineage)
    }

    pub(super) fn within_bounds(&self) -> bool {
        self.ties.len() <= MAX_TERMINALS / 2
            && self.ties.iter().all(|s| s.ends.len() <= 8)
            && self.designator_prefix.len() <= MAX_LABEL
            && self.terminals.len() <= MAX_TERMINALS
            && self.representations.len() <= MAX_COMPONENT_LISTS
            && self.implementations.len() <= MAX_COMPONENT_LISTS
            && self.fields.len() <= MAX_FIELDS
            && self.terminals.iter().all(|t| {
                t.name.len() <= MAX_LABEL
                    && t.note
                        .as_ref()
                        .is_none_or(|n| n.len() <= super::pinout::MAX_PINOUT_NOTE)
                    && t.functions().is_none_or(|f| f.within_bounds())
            })
            && functions::declarations_within_bounds(&self.resources, &self.constraints)
            && functions::rules::within_bounds(&self.pin_rules)
            && self.marking.as_ref().is_none_or(|m| m.within_bounds())
            && self
                .value_template
                .as_ref()
                .is_none_or(fields::ValueTemplate::within_bounds)
            && self
                .fields
                .iter()
                .all(|f| f.default.as_ref().is_none_or(|d| d.within_bounds()))
            && self.sim_models.len() <= MAX_COMPONENT_LISTS
            && self
                .sim_models
                .iter()
                .all(|m| m.model_name.len() <= MAX_LABEL && m.pin_map.len() <= MAX_TERMINALS)
    }

    pub(super) fn values_finite(&self) -> bool {
        let thermal_ok = self.thermal.is_none_or(|t| {
            [
                t.tj_max_c,
                t.r_theta_ja_c_per_w,
                t.r_theta_jb_c_per_w,
                t.r_theta_jc_c_per_w,
            ]
            .into_iter()
            .flatten()
            .all(f64::is_finite)
        });
        thermal_ok
            && self
                .fields
                .iter()
                .all(|f| f.default.as_ref().is_none_or(|d| d.values_finite()))
    }

    /// Terminal, function, resource and role IDs: one namespace.
    pub(super) fn local_ids(&self) -> Vec<u32> {
        let mut ids: Vec<u32> = self.terminals.iter().map(|t| t.id.0).collect();
        for terminal in &self.terminals {
            ids.extend(terminal.functions().into_iter().flat_map(|f| f.ids()));
        }
        ids.extend(self.resources.iter().flat_map(|r| r.ids()));
        ids.extend(self.pin_rules.iter().map(|r| r.id.0));
        ids
    }

    /// Terminals this component no longer has, each named by the pads its
    /// bindings still map to it (`terminal #2 (pad 2)`); at most eight,
    /// then how many more.
    fn unknown_words(&self, library: &Library, unknown: &BTreeSet<TerminalId>) -> String {
        const SHOWN: usize = 8;
        let mut pads: BTreeMap<TerminalId, Vec<String>> = BTreeMap::new();
        for r in &self.implementations {
            let Some(binding) = library.binding(*r) else {
                continue;
            };
            let Some(package) = library.package(binding.definition.package) else {
                continue;
            };
            for mapping in &binding.definition.mappings {
                if !unknown.contains(&mapping.terminal) {
                    continue;
                }
                if let Some(pad) = package
                    .definition
                    .terminals
                    .iter()
                    .find(|t| t.id == mapping.package_terminal)
                {
                    let list = pads.entry(mapping.terminal).or_default();
                    if !list.contains(&pad.designation) {
                        list.push(pad.designation.clone());
                    }
                }
            }
        }
        let mut words: Vec<String> = unknown
            .iter()
            .take(SHOWN)
            .map(|t| match pads.get(t) {
                Some(list) if !list.is_empty() => {
                    let noun = if list.len() == 1 { "pad" } else { "pads" };
                    format!("terminal #{} ({noun} {})", t.0, list.join(", "))
                }
                _ => format!("terminal #{}", t.0),
            })
            .collect();
        if unknown.len() > SHOWN {
            words.push(format!("and {} more", unknown.len() - SHOWN));
        }
        words.join(", ")
    }

    pub(super) fn findings(&self, id: DefinitionId, library: &Library, out: &mut Vec<Finding>) {
        let this = ObjectRef::Definition { id };
        let named = |r: DefinitionRef| super::names::capitalised(&library.describe(r));
        super::tie::findings(self, id, library, out);
        if !designator_prefix_valid(&self.designator_prefix) {
            out.push(issue(
                FindingCode::ComponentDesignatorPrefix,
                "A component needs a designator prefix of 1–8 uppercase letters A–Z, such as R, C or U."
                    .into(),
                vec![this],
            ));
        }
        // A part may have no electrical terminal at all: a fiducial, a
        // mounting hole, a logo or a mechanical part (docs/mechanical-parts.md).
        if self.terminals.len() > MAX_TERMINALS {
            out.push(issue(
                FindingCode::ComponentTerminalCount,
                format!("A component has at most {MAX_TERMINALS} electrical terminals."),
                vec![this],
            ));
        }
        for terminal in &self.terminals {
            if !printable(&terminal.name) {
                out.push(issue(
                    FindingCode::ComponentTerminalName,
                    "A terminal needs a printable name.".into(),
                    vec![object(id, terminal.id.0)],
                ));
            }
        }
        let terminals: BTreeSet<TerminalId> = self.terminals.iter().map(|t| t.id).collect();
        let declarations = self.declarations();
        out.extend(functions::declaration_findings(
            id,
            &declarations,
            &self.resources,
            &self.constraints,
        ));
        out.extend(
            functions::pin_config::declaration_problems(&declarations, &self.resources)
                .into_iter()
                .map(|p| issue(p.code, p.message, vec![object(id, p.local)])),
        );
        // Compilation, references and evaluation: without selections and
        // over the samples each rule names.
        out.extend(functions::rules::publish_findings(
            id,
            Some((&declarations, &self.resources)),
            &self.pin_rules,
        ));
        if let Some(marking) = &self.marking {
            out.extend(super::marking::spec_findings(id, marking));
            out.extend(super::marking::artwork_findings(library, id, marking));
        }
        if let Some(review) = &self.review {
            out.extend(super::pinout::review_findings(id, review));
        }
        if self.representations.is_empty() {
            out.push(issue(
                FindingCode::ComponentNoRepresentation,
                "A component needs at least one symbol representation.".into(),
                vec![this],
            ));
        }
        if !unique_lineages(self.representations.iter().map(|r| r.id)) {
            out.push(issue(
                FindingCode::ComponentDuplicateSymbolLineage,
                "A component lists at most one revision of each symbol lineage.".into(),
                vec![this],
            ));
        }
        for r in &self.representations {
            let Some(symbol) = library.symbol(*r) else {
                out.push(issue(
                    FindingCode::ReferenceMissing,
                    format!("{} is missing from the project library.", named(r.erased())),
                    vec![this, ObjectRef::Definition { id: r.id }],
                ));
                continue;
            };
            if symbol.definition.component != id {
                out.push(issue(
                    FindingCode::ReferenceOwnerMismatch,
                    format!("{} belongs to another component.", named(r.erased())),
                    vec![this, ObjectRef::Definition { id: r.id }],
                ));
            }
            let pinned: BTreeSet<TerminalId> = symbol
                .definition
                .units
                .iter()
                .flat_map(|u| u.pins.iter().map(|p| p.terminal))
                .collect();
            for terminal in &self.terminals {
                if !pinned.contains(&terminal.id) {
                    out.push(issue(
                        FindingCode::ComponentPinMissing,
                        // The terminal first: the rows of one symbol
                        // differ at their start.
                        format!(
                            "Terminal ‘{}’ has no pin in {}.",
                            terminal.name,
                            library.describe(r.erased())
                        ),
                        vec![
                            object(id, terminal.id.0),
                            ObjectRef::Definition { id: r.id },
                        ],
                    ));
                }
            }
            let unknown: BTreeSet<TerminalId> = pinned.difference(&terminals).copied().collect();
            if !unknown.is_empty() {
                out.push(issue(
                    FindingCode::ComponentPinUnknown,
                    format!(
                        "{} has pins for terminals this component does not have: {}.",
                        named(r.erased()),
                        self.unknown_words(library, &unknown)
                    ),
                    vec![this, ObjectRef::Definition { id: r.id }],
                ));
            }
            for field in symbol.definition.text_fields() {
                if self.field(field).is_none() {
                    out.push(issue(
                        FindingCode::ComponentTextFieldUnknown,
                        format!(
                            "{} shows {}, which this component does not select.",
                            named(r.erased()),
                            library.describe_lineage(crate::ids::DefinitionKind::Field, field)
                        ),
                        vec![this, ObjectRef::Definition { id: field }],
                    ));
                }
            }
        }
        if !unique_lineages(self.implementations.iter().map(|r| r.id)) {
            out.push(issue(
                FindingCode::ComponentDuplicateBindingLineage,
                "A component lists at most one revision of each binding lineage.".into(),
                vec![this],
            ));
        }
        for r in &self.implementations {
            let Some(binding) = library.binding(*r) else {
                out.push(issue(
                    FindingCode::ReferenceMissing,
                    format!("{} is missing from the project library.", named(r.erased())),
                    vec![this, ObjectRef::Definition { id: r.id }],
                ));
                continue;
            };
            if binding.definition.component != id {
                out.push(issue(
                    FindingCode::ReferenceOwnerMismatch,
                    format!("{} belongs to another component.", named(r.erased())),
                    vec![this, ObjectRef::Definition { id: r.id }],
                ));
            }
            let mapped: BTreeSet<TerminalId> = binding
                .definition
                .mappings
                .iter()
                .map(|m| m.terminal)
                .collect();
            let anchored_ends: BTreeSet<_> =
                if super::tie::anchored(self, &binding.definition, library) {
                    self.ties
                        .iter()
                        .flat_map(|tie| tie.ends.iter().copied())
                        .collect()
                } else {
                    BTreeSet::new()
                };
            for terminal in &self.terminals {
                if !mapped.contains(&terminal.id) && !anchored_ends.contains(&terminal.id) {
                    out.push(issue(
                        FindingCode::ComponentMappingMissing,
                        format!(
                            "{} maps no package terminal to terminal ‘{}’.",
                            named(r.erased()),
                            terminal.name
                        ),
                        vec![
                            object(id, terminal.id.0),
                            ObjectRef::Definition { id: r.id },
                        ],
                    ));
                }
            }
            let unknown: BTreeSet<TerminalId> = mapped.difference(&terminals).copied().collect();
            if !unknown.is_empty() {
                out.push(issue(
                    FindingCode::ComponentMappingUnknown,
                    format!(
                        "{} maps pads to terminals this component does not have: {}.",
                        named(r.erased()),
                        self.unknown_words(library, &unknown)
                    ),
                    vec![this, ObjectRef::Definition { id: r.id }],
                ));
            }
            out.extend(functions::binding_findings(
                id,
                r.id,
                &declarations,
                &binding.definition.unavailable,
            ));
        }
        self.field_findings(id, library, out);
        if self.implementations.is_empty() {
            out.push(Finding::new(
                FindingCode::ComponentNoImplementation,
                "No physical implementation: instances are schematic-only until one is added."
                    .into(),
                vec![this],
            ));
        }
    }
}

impl ComponentDefinition {
    /// Selections are unique per field lineage, resolve in the snapshot and
    /// have defaults that satisfy their field.
    fn field_findings(&self, id: DefinitionId, library: &Library, out: &mut Vec<Finding>) {
        let named = |r: DefinitionRef| super::names::capitalised(&library.describe(r));
        let this = ObjectRef::Definition { id };
        if !unique_lineages(self.fields.iter().map(|f| f.field.id)) {
            out.push(issue(
                FindingCode::ComponentDuplicateFieldLineage,
                "A component selects at most one revision of each field lineage.".into(),
                vec![this],
            ));
        }
        if let Some(template) = &self.value_template
            && let Some(missing) = template.fields().find(|f| self.field(*f).is_none())
        {
            out.push(issue(
                FindingCode::ComponentValueTemplate,
                format!(
                    "The value template names field {missing}, which the component does not select."
                ),
                vec![this],
            ));
        }
        for selection in &self.fields {
            let r = selection.field;
            let Some(view) = library.field_view(r) else {
                out.push(issue(
                    FindingCode::ReferenceMissing,
                    format!(
                        "{} or its quantity kind is missing from the project library.",
                        named(r.erased())
                    ),
                    vec![this, ObjectRef::Definition { id: r.id }],
                ));
                continue;
            };
            if let Some(default) = &selection.default
                && let Err(error) = fields::check_value(
                    default,
                    &view.field.definition.value_type,
                    view.kind_body(),
                )
            {
                out.push(issue(
                    FindingCode::ComponentFieldDefaultInvalid,
                    format!(
                        "The component default for field ‘{}’ is invalid: {error}.",
                        view.field.meta.name
                    ),
                    vec![this, ObjectRef::Definition { id: r.id }],
                ));
            }
        }
    }
}

/// 1–[`MAX_DESIGNATOR_PREFIX`] uppercase ASCII letters.
pub fn designator_prefix_valid(prefix: &str) -> bool {
    (1..=MAX_DESIGNATOR_PREFIX).contains(&prefix.len())
        && prefix.bytes().all(|b| b.is_ascii_uppercase())
}

pub(super) fn unique_lineages(ids: impl Iterator<Item = DefinitionId>) -> bool {
    let mut seen = BTreeSet::new();
    ids.into_iter().all(|id| seen.insert(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Demo run 3: a module's GND and 3V3 terminals are separate
    /// connection points with one name each; a list to choose from tells
    /// them apart, and a unique name stays as it is.
    #[test]
    fn terminals_sharing_a_name_are_told_apart() {
        let terminal = |id: u32, name: &str| Terminal {
            id: TerminalId(id),
            name: name.into(),
            class: TerminalClass::DeviceNc,
            note: None,
        };
        let component = ComponentDefinition {
            terminals: vec![
                terminal(1, "GND"),
                terminal(2, "GND"),
                terminal(3, "3V3"),
                terminal(4, "EN"),
                terminal(5, "3V3"),
                terminal(6, "GND"),
            ],
            ..ComponentDefinition::default()
        };
        let labels: Vec<(u32, String)> = component
            .terminal_labels()
            .into_iter()
            .map(|(id, label)| (id.0, label))
            .collect();
        assert_eq!(
            labels,
            [
                (1, "GND · 1".to_owned()),
                (2, "GND · 2".to_owned()),
                (3, "3V3 · 1".to_owned()),
                (4, "EN".to_owned()),
                (5, "3V3 · 2".to_owned()),
                (6, "GND · 3".to_owned()),
            ]
        );
        let unique: BTreeSet<&str> = labels.iter().map(|(_, l)| l.as_str()).collect();
        assert_eq!(unique.len(), labels.len());
    }

    #[test]
    fn sim_model_kind_serde_roundtrip_and_digital_classification()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let cases = [
            (SimModelKind::Spice, "\"spice\"", false),
            (SimModelKind::Ibis, "\"ibis\"", false),
            (SimModelKind::Touchstone, "\"touchstone\"", false),
            (SimModelKind::Digital, "\"digital\"", true),
            (SimModelKind::VerilogAms, "\"verilog_ams\"", true),
            (SimModelKind::Verilog, "\"verilog\"", true),
            (SimModelKind::Vhdl, "\"vhdl\"", true),
        ];
        for (kind, expected_json, expected_digital) in cases {
            let encoded = serde_json::to_string(&kind)?;
            assert_eq!(encoded, expected_json);
            let decoded: SimModelKind = serde_json::from_str(&encoded)?;
            assert_eq!(decoded, kind);
            assert_eq!(kind.is_digital(), expected_digital);
        }
        Ok(())
    }
}
