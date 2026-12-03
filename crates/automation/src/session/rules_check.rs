//! The pin-mode rule script's verifiers (decision engine §7.1 step 2):
//! `library.explain_rules` gives each rule's own verdict on a made
//! selection through the core's one explain pipeline (the rules panel's,
//! [`ComponentDefinition::explain_rules`]), and `library.rule_sweep` lists
//! what each rule blocks over every function and pair
//! ([`ComponentDefinition::sweep_rules`]). Both read a pinout document (as
//! the new part it would make, nothing stored) or a component draft or
//! revision, and change nothing.
use super::{Error, Result, Session};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sparksmith_core::functions::rules::{RuleExplanation, RuleFailure, RuleNote};
use sparksmith_core::functions::{Conflict, FunctionSelections, Requirement};
use sparksmith_core::ids::{ComponentRef, DefinitionId, TerminalId};
use sparksmith_core::library::pinout::PinoutDocument;
use sparksmith_core::library::{ComponentDefinition, Definition};
use std::collections::BTreeMap;

/// Selections one made case gives at most.
const MAX_SELECT: usize = 256;
/// The longest pin or function name a selection gives, bytes.
const MAX_NAME: usize = 256;

fn refused(code: &str, message: String) -> Error {
    Error::refused(Box::new(crate::front::Error {
        code: code.to_owned(),
        message,
        ..crate::front::Error::default()
    }))
}

/// A component to check: a draft, or a published revision.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ComponentTarget {
    Draft(DefinitionId),
    Revision(ComponentRef),
}

/// One function made active in a made case.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Pick {
    /// A pinout row key, or a terminal's name when it is unique.
    pub pin: String,
    /// The function's label on that pin.
    pub function: String,
}

/// `library.explain_rules`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExplainRulesParams {
    /// A pinout document; with neither `document` nor `component`, the
    /// working pinout document `handle` names, or the only one open.
    #[serde(default)]
    pub document: Option<PinoutDocument>,
    #[serde(default)]
    pub handle: Option<String>,
    #[serde(default)]
    pub component: Option<ComponentTarget>,
    /// The made case: functions made active, every other pin at its
    /// default. Empty: nothing selected.
    #[serde(default)]
    pub select: Vec<Pick>,
}

/// `library.rule_sweep`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuleSweepParams {
    #[serde(default)]
    pub document: Option<PinoutDocument>,
    #[serde(default)]
    pub handle: Option<String>,
    #[serde(default)]
    pub component: Option<ComponentTarget>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct ExplainRulesReply {
    /// Each rule's own verdict or failure, in declaration order.
    rules: Vec<RuleExplanation>,
    /// The resolution with the rules folded in, as a design would see it.
    conflicts: Vec<Conflict>,
    incomplete: Vec<Requirement>,
    notes: Vec<RuleNote>,
    rule_failures: Vec<RuleFailure>,
    operations: u64,
}

/// The component checked, and each pinout row's terminal (empty for a
/// component).
type Checked = (ComponentDefinition, BTreeMap<String, TerminalId>);

impl Session {
    fn rules_component(
        &self,
        code: &str,
        document: Option<PinoutDocument>,
        handle: Option<&str>,
        component: Option<ComponentTarget>,
    ) -> Result<Checked> {
        match (document, component) {
            (Some(_), Some(_)) => Err(refused(code, "give document or component, not both".into())),
            (_, Some(_)) if handle.is_some() => {
                Err(refused(code, "give handle or component, not both".into()))
            }
            (Some(_), None) if handle.is_some() => {
                Err(refused(code, "give document or handle, not both".into()))
            }
            (None, Some(ComponentTarget::Draft(id))) => {
                match self.engine.drafts().get(id).map(|d| &d.definition) {
                    Some(Definition::Component(c)) => Ok((c.clone(), BTreeMap::new())),
                    Some(_) => Err(refused(code, format!("draft {} is not a component", id.0))),
                    None => Err(refused(code, format!("no draft {}", id.0))),
                }
            }
            (None, Some(ComponentTarget::Revision(r))) => self
                .engine
                .project()
                .library
                .component(r)
                .map(|p| (p.definition.clone(), BTreeMap::new()))
                .ok_or_else(|| {
                    refused(
                        code,
                        "no such component revision in this project's library".into(),
                    )
                }),
            (Some(document), None) => Ok(self.engine.pinout_component(&document)?),
            (None, None) => {
                let working = self.working_document(handle)?;
                let document: PinoutDocument = serde_json::from_value(Value::Object(working))
                    .map_err(|why| {
                        refused(
                            code,
                            format!("the working pinout document is not complete yet: {why}"),
                        )
                    })?;
                Ok(self.engine.pinout_component(&document)?)
            }
        }
    }

    /// `library.explain_rules`.
    pub(super) fn explain_rules(&mut self, params: ExplainRulesParams) -> Result<Value> {
        let code = "library.explain_rules";
        if params.select.len() > MAX_SELECT
            || params
                .select
                .iter()
                .any(|p| p.pin.len() > MAX_NAME || p.function.len() > MAX_NAME)
        {
            return Err(refused(
                code,
                format!("select at most {MAX_SELECT} functions, names of at most {MAX_NAME} bytes"),
            ));
        }
        let (component, rows) = self.rules_component(
            code,
            params.document,
            params.handle.as_deref(),
            params.component,
        )?;
        let mut scratch = FunctionSelections::new();
        for pick in &params.select {
            let terminal = match rows.get(&pick.pin) {
                Some(t) => *t,
                None => {
                    let named: Vec<TerminalId> = component
                        .terminals
                        .iter()
                        .filter(|t| t.name == pick.pin)
                        .map(|t| t.id)
                        .collect();
                    match named.as_slice() {
                        [one] => *one,
                        [] => {
                            return Err(refused(
                                code,
                                format!("no row or terminal is named {}", pick.pin),
                            ));
                        }
                        _ => {
                            return Err(refused(
                                code,
                                format!(
                                    "{} terminals are named {}: give the row key",
                                    named.len(),
                                    pick.pin
                                ),
                            ));
                        }
                    }
                }
            };
            let function = component
                .terminal(terminal)
                .and_then(|t| t.functions())
                .and_then(|d| d.functions.iter().find(|f| f.label == pick.function))
                .map(|f| f.id)
                .ok_or_else(|| {
                    refused(
                        code,
                        format!("pin {} has no function {}", pick.pin, pick.function),
                    )
                })?;
            if scratch.insert(terminal, function).is_some() {
                return Err(refused(code, format!("pin {} is selected twice", pick.pin)));
            }
        }
        let (resolution, explained) = component.explain_rules(&scratch)?;
        Ok(serde_json::to_value(ExplainRulesReply {
            rules: explained.rules,
            conflicts: resolution.conflicts,
            incomplete: resolution.incomplete,
            notes: resolution.notes,
            rule_failures: resolution.rule_failures,
            operations: explained.operations,
        })?)
    }

    /// `library.rule_sweep`.
    pub(super) fn rule_sweep(&mut self, params: RuleSweepParams) -> Result<Value> {
        let (component, _) = self.rules_component(
            "library.rule_sweep",
            params.document,
            params.handle.as_deref(),
            params.component,
        )?;
        Ok(serde_json::to_value(component.sweep_rules()?)?)
    }
}

#[cfg(test)]
#[path = "rules_check_tests.rs"]
mod tests;
