//! Bindings: the explicit mapping from one component lineage's terminals to
//! one exact package revision, with the footprint variants it allows.
use super::component::unique_lineages;
use super::publish::{issue, object};
use super::{Library, MAX_FOOTPRINTS_PER_BINDING, MAX_PACKAGE_TERMINALS};
use crate::diagnostics::FindingCode;
use crate::diagnostics::{Finding, ObjectRef};
use crate::functions::MAX_UNAVAILABLE;
use crate::ids::{
    DefinitionId, DefinitionKind, FootprintRef, FunctionKey, PackageRef, PackageTerminalId,
    TerminalId,
};
use crate::units::Nm;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Package-internal die-to-pad propagation delay or equivalent electrical
/// length attached to a terminal mapping.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PinDelay {
    /// Equivalent package trace length, in integer nanometres.
    LengthNm { length_nm: Nm },
    /// Die-to-pad propagation delay, in integer femtoseconds.
    DelayFs { delay_fs: u64 },
}

/// Provenance of a pin-swap group: strictly library-declared, never inferred
/// from pin names or heuristics.
#[derive(
    Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord,
)]
#[serde(rename_all = "snake_case")]
pub enum SwapGroupSource {
    #[default]
    Declared,
}

/// An explicitly library-declared group of interchangeable electrical terminals
/// on a binding (e.g. equivalent resistor ends, MCU GPIO bank pins, or FPGA I/O
/// bank pins). Swappability is never guessed from pin names.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SwapGroup {
    pub name: String,
    #[serde(default)]
    pub source: SwapGroupSource,
    pub terminals: Vec<TerminalId>,
}

/// Maximum number of explicit swap groups declared on a single binding.
pub const MAX_SWAP_GROUPS_PER_BINDING: usize = 64;

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BindingDefinition {
    /// The owning component lineage. Only its revisions may list this binding.
    pub component: DefinitionId,
    pub package: PackageRef,
    pub mappings: Vec<TerminalMap>,
    /// Allowed footprint variants, each pinning `package`.
    pub footprints: Vec<FootprintRef>,
    /// Functions this implementation cannot provide. Whether each names a
    /// real function is checked by the owning component's publication.
    pub unavailable: Vec<FunctionKey>,
    /// Explicitly library-declared swappable terminal groups (never inferred).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub swap_groups: Vec<SwapGroup>,
}

/// One package terminal carries one electrical terminal. Several package
/// terminals may carry the same electrical terminal.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TerminalMap {
    pub package_terminal: PackageTerminalId,
    pub terminal: TerminalId,
    /// Optional die-to-pad package delay or equivalent electrical length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_delay: Option<PinDelay>,
}

impl BindingDefinition {
    /// The electrical terminal a package terminal carries.
    pub fn terminal_of(&self, package_terminal: PackageTerminalId) -> Option<TerminalId> {
        self.mappings
            .iter()
            .find(|m| m.package_terminal == package_terminal)
            .map(|m| m.terminal)
    }

    /// The package-internal pin delay for `package_terminal`, if declared.
    pub fn pin_delay_of(&self, package_terminal: PackageTerminalId) -> Option<PinDelay> {
        self.mappings
            .iter()
            .find(|m| m.package_terminal == package_terminal)
            .and_then(|m| m.pin_delay)
    }
    /// The listed revision of a footprint lineage.
    pub fn footprint(&self, lineage: DefinitionId) -> Option<FootprintRef> {
        self.footprints.iter().copied().find(|f| f.id == lineage)
    }

    /// The declared swap group containing both `a` and `b` (`a != b`), if any.
    /// Strictly honours `SwapGroupSource::Declared` entries only.
    pub fn swap_group_for(&self, a: TerminalId, b: TerminalId) -> Option<&SwapGroup> {
        if a == b {
            return None;
        }
        self.swap_groups.iter().find(|g| {
            g.source == SwapGroupSource::Declared
                && g.terminals.contains(&a)
                && g.terminals.contains(&b)
        })
    }

    /// Whether `a` and `b` are explicitly declared swappable on this binding.
    pub fn can_swap(&self, a: TerminalId, b: TerminalId) -> bool {
        self.swap_group_for(a, b).is_some()
    }

    pub(super) fn within_bounds(&self) -> bool {
        self.mappings.len() <= MAX_PACKAGE_TERMINALS
            && self.footprints.len() <= MAX_FOOTPRINTS_PER_BINDING
            && self.unavailable.len() <= MAX_UNAVAILABLE
            && self.swap_groups.len() <= MAX_SWAP_GROUPS_PER_BINDING
    }

    pub(super) fn findings(&self, id: DefinitionId, library: &Library, out: &mut Vec<Finding>) {
        let this = ObjectRef::Definition { id };
        let named = |r: crate::ids::DefinitionRef| super::names::capitalised(&library.describe(r));
        // The owner is a component lineage that is published, or staged in
        // the same publish set; never unset, unknown or this lineage itself.
        if !matches!(
            library.latest(self.component),
            Some((DefinitionKind::Component, _))
        ) || self.component == id
        {
            out.push(issue(
                FindingCode::ReferenceOwnerMismatch,
                "The owner is not a component that is published or published with it.".into(),
                vec![this],
            ));
        }
        let mut keys = BTreeSet::new();
        if !self.unavailable.iter().all(|k| keys.insert(*k)) {
            out.push(issue(
                FindingCode::BindingUnavailableDuplicate,
                "A binding lists each unavailable function once.".into(),
                vec![this],
            ));
        }
        if !(1..=MAX_FOOTPRINTS_PER_BINDING).contains(&self.footprints.len()) {
            out.push(issue(
                FindingCode::BindingFootprintCount,
                "A binding lists 1–16 footprint variants.".into(),
                vec![this],
            ));
        }
        if !unique_lineages(self.footprints.iter().map(|f| f.id)) {
            out.push(issue(
                FindingCode::BindingDuplicateFootprintLineage,
                "A binding lists at most one revision of each footprint lineage.".into(),
                vec![this],
            ));
        }
        for r in &self.footprints {
            match library.footprint(*r) {
                None => out.push(issue(
                    FindingCode::ReferenceMissing,
                    format!("{} is missing from the project library.", named(r.erased())),
                    vec![this, ObjectRef::Definition { id: r.id }],
                )),
                Some(footprint) if footprint.definition.package != self.package => out.push(issue(
                    FindingCode::BindingFootprintPackage,
                    format!(
                        "{} lands {}, not this binding's {}.",
                        named(r.erased()),
                        library.describe(footprint.definition.package.erased()),
                        library.describe(self.package.erased())
                    ),
                    vec![this, ObjectRef::Definition { id: r.id }],
                )),
                Some(_) => {}
            }
        }
        let Some(package) = library.package(self.package) else {
            out.push(issue(
                FindingCode::ReferenceMissing,
                format!(
                    "{} is missing from the project library.",
                    named(self.package.erased())
                ),
                vec![
                    this,
                    ObjectRef::Definition {
                        id: self.package.id,
                    },
                ],
            ));
            return;
        };
        let mut mapped: BTreeMap<PackageTerminalId, usize> = BTreeMap::new();
        for mapping in &self.mappings {
            if package
                .definition
                .terminal(mapping.package_terminal)
                .is_none()
            {
                out.push(issue(
                    FindingCode::BindingMappingUnknown,
                    "A mapping names a package terminal the package does not have.".into(),
                    vec![this],
                ));
            }
            *mapped.entry(mapping.package_terminal).or_default() += 1;
        }
        for terminal in &package.definition.terminals {
            let objects = vec![this, object(self.package.id, terminal.id.0)];
            match mapped.get(&terminal.id).copied().unwrap_or(0) {
                1 => {}
                // Not mapped yet (a package change added it): the next
                // step of the work, still blocking publishing.
                0 => out.push(issue(
                    FindingCode::BindingMappingMissing,
                    format!(
                        "Package terminal ‘{}’ has no electrical terminal.",
                        terminal.designation
                    ),
                    objects,
                )),
                count => out.push(issue(
                    FindingCode::BindingMappingDuplicate,
                    format!(
                        "Package terminal ‘{}’ is mapped to {count} electrical terminals.",
                        terminal.designation
                    ),
                    objects,
                )),
            }
        }
    }
}
