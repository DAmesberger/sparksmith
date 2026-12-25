//! Slice C3: turning a checked [`PinoutDocument`] into draft bodies, the
//! planned changes and the review items. Pure over the library and the
//! drafts; the command layer allocates lineages and stores the result.
use super::{
    ChangeKind, ClockEdge, MAX_PINOUT_NOTE, MAX_PINOUT_PERIPHERALS, MAX_PINOUT_PINS,
    MAX_PINOUT_RULES, MAX_PINOUT_VARIANTS, MAX_ROW_NUMBERS, PINOUT_FORMAT, PinPolarity,
    PinoutAccept, PinoutChange, PinoutClass, PinoutDocument, PinoutPin, PinoutTarget,
    RULE_ROW_PREFIX, ReviewItem, ReviewReason,
};
use crate::diagnostics::FindingCode;
use crate::diagnostics::{Error, Finding, ObjectRef, Result, Stage};
use crate::functions::rules::{MAX_RULE_SOURCE, PinRule, PinRuleScript};
use crate::functions::{
    Drive, EnablePolarity, Function, MAX_FUNCTIONS, MAX_INTERFACE_ID, MAX_ROLES, MuxCode,
    OutputEnable, PinElectrical, PinOption, Resource, ResourceRole, Role, TerminalFunctions,
};
use crate::ids::{
    BindingRef, DefinitionId, FunctionId, MAX_LABEL, PackageRef, PackageTerminalId, ResourceId,
    Revision, RoleId, RuleId, SymbolRef, TerminalId,
};
use crate::library::{
    BindingDefinition, ComponentDefinition, Decorations, Definition, DefinitionMeta, Drafts,
    Library, MAX_NOTE, PackageDefinition, PackageTerminal, SymbolDefinition, Terminal,
    TerminalClass, TerminalMap,
};
use std::collections::{BTreeMap, BTreeSet};

/// One draft body the import writes.
#[derive(Clone, Debug, PartialEq)]
pub struct StagedDraft {
    pub id: DefinitionId,
    /// A new lineage (`true`) or a replacement of the existing draft.
    pub create: bool,
    pub meta: DefinitionMeta,
    pub definition: Definition,
}

/// Everything an import would write and report, before findings of the
/// resulting drafts are added.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StagedImport {
    /// Component first, then (for a new component) its symbol, and one
    /// package and binding per variant.
    pub drafts: Vec<StagedDraft>,
    pub changes: Vec<PinoutChange>,
    /// Findings of the document itself (rows, numbers, peripherals).
    pub findings: Vec<Finding>,
    pub review: Vec<ReviewItem>,
    /// Rows written, in document order.
    pub written: Vec<String>,
}

fn invalid(message: String) -> Error {
    Error::Invalid(format!("pinout.document: {message}"))
}

fn text_ok(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && text.len() <= max
}

/// Structural checks of a document: its format, bounds, unique keys and
/// labels, and numbers keyed by declared variants. Anything here makes
/// the document unreadable as a plan, so it refuses rather than reports.
pub fn check_document(document: &PinoutDocument, accept: &PinoutAccept) -> Result<()> {
    if document.format != PINOUT_FORMAT {
        return Err(Error::Unsupported(format!(
            "pinout.format: this build reads pinout documents of format {PINOUT_FORMAT}, not {}",
            document.format
        )));
    }
    if document.pins.is_empty() || document.pins.len() > MAX_PINOUT_PINS {
        return Err(Error::Limit(format!(
            "pinout.document: a pinout lists 1–{MAX_PINOUT_PINS} pins"
        )));
    }
    if document.variants.is_empty() || document.variants.len() > MAX_PINOUT_VARIANTS {
        return Err(Error::Limit(format!(
            "pinout.document: a pinout lists 1–{MAX_PINOUT_VARIANTS} package variants"
        )));
    }
    if document.peripherals.len() > MAX_PINOUT_PERIPHERALS {
        return Err(Error::Limit(format!(
            "pinout.document: a pinout lists at most {MAX_PINOUT_PERIPHERALS} peripherals"
        )));
    }
    if document.rules.len() > MAX_PINOUT_RULES {
        return Err(Error::Limit(format!(
            "pinout.document: a pinout lists at most {MAX_PINOUT_RULES} rules"
        )));
    }
    let device = &document.device;
    let reference = &device.reference;
    if !text_ok(&device.name, MAX_LABEL)
        || !text_ok(&reference.title, MAX_LABEL)
        || reference
            .document_revision
            .as_ref()
            .is_some_and(|r| r.len() > MAX_LABEL)
        || reference
            .url
            .as_ref()
            .is_some_and(|u| u.len() > crate::library::MAX_URL)
    {
        return Err(invalid(
            "the device needs a name and a reference title of 1–256 bytes".into(),
        ));
    }
    let mut variants = BTreeSet::new();
    for variant in &document.variants {
        if !text_ok(&variant.name, MAX_LABEL) || !variants.insert(variant.name.as_str()) {
            return Err(invalid(format!(
                "package variant ‘{}’ needs a unique name of 1–256 bytes",
                variant.name
            )));
        }
        if variant.terminal_count as usize > crate::library::MAX_PACKAGE_TERMINALS {
            return Err(Error::Limit(format!(
                "pinout.document: variant ‘{}’ has more than {} terminals",
                variant.name,
                crate::library::MAX_PACKAGE_TERMINALS
            )));
        }
    }
    let mut peripherals = BTreeSet::new();
    for peripheral in &document.peripherals {
        if !text_ok(&peripheral.label, MAX_LABEL) || !peripherals.insert(peripheral.label.as_str())
        {
            return Err(invalid(format!(
                "peripheral ‘{}’ needs a unique label of 1–256 bytes",
                peripheral.label
            )));
        }
        if peripheral.roles.len() > MAX_ROLES {
            return Err(Error::Limit(format!(
                "pinout.document: peripheral ‘{}’ has more than {MAX_ROLES} roles",
                peripheral.label
            )));
        }
        if let Some(iface) = &peripheral.interface
            && !text_ok(iface, MAX_INTERFACE_ID)
        {
            return Err(invalid(format!(
                "peripheral ‘{}’ needs an interface id of 1–{MAX_INTERFACE_ID} bytes",
                peripheral.label
            )));
        }
        let mut roles = BTreeSet::new();
        for role in &peripheral.roles {
            if !text_ok(&role.label, MAX_LABEL) || !roles.insert(role.label.as_str()) {
                return Err(invalid(format!(
                    "role ‘{}’ of peripheral ‘{}’ needs a unique label",
                    role.label, peripheral.label
                )));
            }
            if let Some(iface_role) = &role.interface_role
                && !text_ok(iface_role, MAX_INTERFACE_ID)
            {
                return Err(invalid(format!(
                    "role ‘{}’ of peripheral ‘{}’ needs an interface_role id of 1–{MAX_INTERFACE_ID} bytes",
                    role.label, peripheral.label
                )));
            }
        }
    }
    let mut rows = BTreeSet::new();
    for pin in &document.pins {
        let row = pin.row.as_str();
        if !text_ok(row, MAX_LABEL) || row.starts_with(RULE_ROW_PREFIX) || !rows.insert(row) {
            return Err(invalid(format!(
                "row key ‘{row}’ must be unique, 1–256 bytes and not start with ‘{RULE_ROW_PREFIX}’"
            )));
        }
        if pin.name.len() > MAX_LABEL
            || pin.note.as_ref().is_some_and(|n| n.len() > MAX_PINOUT_NOTE)
        {
            return Err(Error::Limit(format!(
                "pinout.document: row ‘{row}’ has a name or note that is too long"
            )));
        }
        for (variant, numbers) in &pin.number {
            if !variants.contains(variant.as_str()) {
                return Err(invalid(format!(
                    "row ‘{row}’ numbers variant ‘{variant}’, which the document does not declare"
                )));
            }
            if numbers.is_empty() || numbers.len() > MAX_ROW_NUMBERS {
                return Err(invalid(format!(
                    "row ‘{row}’ gives 1–{MAX_ROW_NUMBERS} numbers in variant ‘{variant}’"
                )));
            }
            if pin.class != PinoutClass::Electrical && numbers.len() > 1 {
                let class = match pin.class {
                    PinoutClass::DeviceNc => "device_nc",
                    _ => "reserved",
                };
                return Err(Error::Invalid(format!(
                    "pinout.class_numbers: row ‘{row}’ is class {class} with {} pin numbers in variant ‘{variant}’: \
                     device_nc and reserved pins are not electrically tied and must each have their own row (one pin number per row)",
                    numbers.len()
                )));
            }
            let mut seen = BTreeSet::new();
            for number in numbers.iter() {
                if !text_ok(number, MAX_LABEL) {
                    return Err(invalid(format!(
                        "row ‘{row}’ needs numbers of 1–256 bytes in variant ‘{variant}’"
                    )));
                }
                if !seen.insert(number.as_str()) {
                    return Err(invalid(format!(
                        "row ‘{row}’ gives number {number} twice in variant ‘{variant}’"
                    )));
                }
            }
        }
        if pin.class != PinoutClass::Electrical && !pin.functions.is_empty() {
            let class = match pin.class {
                PinoutClass::DeviceNc => "device_nc",
                _ => "reserved",
            };
            return Err(Error::Invalid(format!(
                "pinout.class_functions: row ‘{row}’ is class {class}, which lists no functions: \
                 give it \"functions\": [] and say how to treat the pin in its note \
                 ({{\"row\": \"{row}\", \"class\": \"{class}\", \"functions\": [], \"note\": \"Reserved: connect to ground or leave open.\"}}). \
                 Only an electrical row lists functions; make it \"class\": \"electrical\" when the datasheet gives the pin a use"
            )));
        }
        if pin.functions.len() > MAX_FUNCTIONS {
            return Err(Error::Limit(format!(
                "pinout.document: row ‘{row}’ lists more than {MAX_FUNCTIONS} functions"
            )));
        }
        for f in &pin.functions {
            if let (Some(min), Some(max)) = (f.voltage_min_mv, f.voltage_max_mv)
                && min > max
            {
                return Err(invalid(format!(
                    "row ‘{row}’ function ‘{}’ has voltage_min_mv ({min}) above voltage_max_mv ({max})",
                    f.label
                )));
            }
            if f.electrical_conditions.len() > crate::functions::MAX_ELECTRICAL_CONDITIONS
                || f.electrical_conditions.iter().any(|c| {
                    c.trim().is_empty()
                        || c.len() > crate::functions::MAX_ELECTRICAL_SOURCE
                        || c.chars()
                            .any(|ch| ch.is_control() || crate::ids::is_private_use(ch))
                })
            {
                return Err(invalid(format!(
                    "row ‘{row}’ function ‘{}’ has invalid electrical_conditions",
                    f.label
                )));
            }
            if f.electrical_facts.len() > crate::functions::MAX_ELECTRICAL_FACTS
                || f.electrical_facts
                    .iter()
                    .any(|fact| !fact.within_bounds())
            {
                return Err(invalid(format!(
                    "row ‘{row}’ function ‘{}’ has invalid electrical_facts",
                    f.label
                )));
            }
        }
    }
    let mut labels = BTreeSet::new();
    for rule in &document.rules {
        if !text_ok(&rule.label, MAX_LABEL) || !labels.insert(rule.label.as_str()) {
            return Err(invalid(format!(
                "rule ‘{}’ needs a unique label of 1–256 bytes",
                rule.label
            )));
        }
        if rule.script.len() > MAX_RULE_SOURCE {
            return Err(Error::Limit(format!(
                "pinout.document: rule ‘{}’ is longer than {MAX_RULE_SOURCE} bytes",
                rule.label
            )));
        }
    }
    if let PinoutAccept::Except(excepted) = accept {
        for key in excepted {
            let known = match key.strip_prefix(RULE_ROW_PREFIX) {
                Some(label) => labels.contains(label),
                None => rows.contains(key.as_str()),
            };
            if !known {
                return Err(invalid(format!(
                    "‘{key}’ is neither a row nor a ‘{RULE_ROW_PREFIX}’ label of the document"
                )));
            }
        }
    }
    Ok(())
}

fn accepted(accept: &PinoutAccept, key: &str) -> bool {
    match accept {
        PinoutAccept::All => true,
        PinoutAccept::Except(rows) => !rows.iter().any(|r| r == key),
    }
}

fn local(definition: DefinitionId, local: u32) -> ObjectRef {
    ObjectRef::LibraryObject { definition, local }
}

/// The component-local ID counter.
struct Locals(u32);

impl Locals {
    fn next(&mut self) -> Result<u32> {
        let id = self.0;
        self.0 = id
            .checked_add(1)
            .ok_or_else(|| Error::Limit("the component's local identities are exhausted".into()))?;
        Ok(id)
    }
}

/// Designation → terminal over every binding of `component` (its drafts
/// and the published implementations it lists); `None` where two bindings
/// disagree.
fn numbered_terminals(
    library: &Library,
    drafts: &Drafts,
    component: DefinitionId,
    existing: &ComponentDefinition,
) -> BTreeMap<String, Option<TerminalId>> {
    let mut bindings: Vec<BindingDefinition> = drafts
        .items
        .iter()
        .filter_map(|d| match &d.definition {
            Definition::Binding(b) if b.component == component => Some(b.clone()),
            _ => None,
        })
        .collect();
    for r in &existing.implementations {
        if drafts.get(r.id).is_none()
            && let Some(published) = library.binding(*r)
        {
            bindings.push(published.definition.clone());
        }
    }
    let mut map: BTreeMap<String, Option<TerminalId>> = BTreeMap::new();
    for binding in &bindings {
        let package = match drafts.get(binding.package.id).map(|d| &d.definition) {
            Some(Definition::Package(p)) => Some(p),
            _ => library.package(binding.package).map(|p| &p.definition),
        };
        let Some(package) = package else {
            continue;
        };
        for mapping in &binding.mappings {
            let Some(terminal) = package
                .terminals
                .iter()
                .find(|t| t.id == mapping.package_terminal)
            else {
                continue;
            };
            let entry = map
                .entry(terminal.designation.clone())
                .or_insert(Some(mapping.terminal));
            if *entry != Some(mapping.terminal) {
                *entry = None;
            }
        }
    }
    map
}

/// Rows matched to existing terminals.
#[derive(Default)]
struct Matches {
    /// Row → existing terminal.
    matched: BTreeMap<String, TerminalId>,
    /// A row whose number lands, through a binding, a terminal an earlier
    /// row already matched (VOUT on pads 8, 9 and 10 written as three
    /// rows): row → (the earlier row, the terminal). Such a row adds no
    /// terminal, so the terminal is never split.
    split: BTreeMap<String, (String, TerminalId)>,
}

/// Row → existing terminal: by any of its numbers through the component's
/// bindings, or, for a component with no binding at all, by exact terminal
/// name. Each terminal matches at most one row, the first.
fn match_rows(
    library: &Library,
    drafts: &Drafts,
    component: DefinitionId,
    existing: &ComponentDefinition,
    document: &PinoutDocument,
) -> Matches {
    let numbers = numbered_terminals(library, drafts, component, existing);
    let mut used: BTreeMap<TerminalId, String> = BTreeMap::new();
    let mut out = Matches::default();
    for pin in &document.pins {
        let found = if numbers.is_empty() {
            existing
                .terminals
                .iter()
                .find(|t| t.name == pin.name && !used.contains_key(&t.id))
                .map(|t| t.id)
        } else {
            document.variants.iter().find_map(|v| {
                pin.number.get(&v.name).and_then(|list| {
                    list.iter()
                        .find_map(|n| numbers.get(n).copied().flatten())
                        .filter(|t| existing.terminal(*t).is_some())
                })
            })
        };
        let Some(terminal) = found else {
            continue;
        };
        match used.get(&terminal) {
            Some(first) => {
                out.split.insert(pin.row.clone(), (first.clone(), terminal));
            }
            None => {
                used.insert(terminal, pin.row.clone());
                out.matched.insert(pin.row.clone(), terminal);
            }
        }
    }
    out
}

fn class_kind(class: &TerminalClass) -> u8 {
    match class {
        TerminalClass::Electrical(_) => 0,
        TerminalClass::DeviceNc => 1,
        TerminalClass::Reserved => 2,
    }
}

/// The options a row declares, in a fixed order.
fn options(pin: &PinoutPin) -> Vec<PinOption> {
    let mut out = Vec::new();
    if let Some(pull) = &pin.options.pull {
        out.push(PinOption::Pull(pull.clone()));
    }
    if let Some(speed) = &pin.options.speed {
        out.push(PinOption::Speed(speed.clone()));
    }
    if pin.options.initial_level {
        out.push(PinOption::InitialLevel);
    }
    if pin.options.schmitt {
        out.push(PinOption::Schmitt);
    }
    out
}

/// Build [`PinElectrical`] from a [`PinoutFunction`]'s optional columns; `None`
/// when none of the electrical fields is stated.
///
/// Citation priority keeps electrical limits distinct from the pin table page:
/// 1. Explicit `f.electrical_source` (e.g. §5.3 p. 4, §9.6 p. 65, Table 6-2 p. 27).
/// 2. Per-fact page/location entries on `f.electrical_facts`.
/// 3. Fallback to the pin row's `span` only when no electrical citation was given.
fn pinout_electrical(
    f: &super::PinoutFunction,
    span: Option<&crate::functions::SourceSpan>,
    reference_title: &str,
) -> Option<PinElectrical> {
    if f.voltage_min_mv.is_none()
        && f.voltage_max_mv.is_none()
        && f.current_max_ua.is_none()
        && f.max_rate_khz.is_none()
        && f.min_edge_ps.is_none()
        && f.electrical_conditions.is_empty()
        && f.electrical_facts.is_empty()
    {
        return None;
    }
    let mut parts = Vec::new();
    let title = reference_title.trim();
    if !title.is_empty() {
        parts.push(title.to_owned());
    }
    let mut push_span = |s: &crate::functions::SourceSpan| {
        if let Some(table) = s
            .table
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            parts.push(table.to_owned());
        }
        if let Some(page) = s.page {
            parts.push(format!("p. {page}"));
        }
    };
    if let Some(elec_span) = f.electrical_source.as_ref() {
        push_span(elec_span);
    } else if f
        .electrical_facts
        .iter()
        .any(|fact| fact.page.is_some() || fact.location.as_deref().is_some_and(|l| !l.trim().is_empty()))
    {
        let mut seen_locs = BTreeSet::new();
        let mut seen_pages = BTreeSet::new();
        for fact in &f.electrical_facts {
            if let Some(loc) = fact
                .location
                .as_deref()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                && seen_locs.insert(loc.to_owned())
            {
                parts.push(loc.to_owned());
            }
            if let Some(page) = fact.page {
                seen_pages.insert(page);
            }
        }
        for page in seen_pages {
            parts.push(format!("p. {page}"));
        }
    } else if let Some(span) = span {
        push_span(span);
    }
    let source = if parts.is_empty() {
        None
    } else {
        let mut text = parts.join(", ");
        let limit = crate::functions::MAX_ELECTRICAL_SOURCE;
        if text.len() > limit {
            let mut end = limit;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
        }
        Some(text)
    };
    Some(PinElectrical {
        voltage_min_mv: f.voltage_min_mv,
        voltage_max_mv: f.voltage_max_mv,
        current_max_ua: f.current_max_ua,
        current_kind: f.current_kind,
        max_rate_khz: f.max_rate_khz,
        min_edge_ps: f.min_edge_ps,
        source,
        conditions: f.electrical_conditions.clone(),
        facts: f.electrical_facts.clone(),
    })
}

struct Builder<'a> {
    id: DefinitionId,
    document: &'a PinoutDocument,
    existing: Option<&'a ComponentDefinition>,
    locals: Locals,
    findings: Vec<Finding>,
}

impl Builder<'_> {
    fn resources(&mut self) -> Result<Vec<Resource>> {
        let mut out = Vec::new();
        for peripheral in &self.document.peripherals {
            let old = self
                .existing
                .and_then(|c| c.resources.iter().find(|r| r.label == peripheral.label));
            let id = match old {
                Some(r) => r.id,
                None => ResourceId(self.locals.next()?),
            };
            let mut roles = Vec::new();
            for role in &peripheral.roles {
                let id = match old.and_then(|r| r.roles.iter().find(|x| x.label == role.label)) {
                    Some(r) => r.id,
                    None => RoleId(self.locals.next()?),
                };
                roles.push(Role {
                    id,
                    label: role.label.clone(),
                    capacity: role.capacity,
                    required_when_used: role.required_when_used,
                    signal: role.signal.clone(),
                    interface_role: role.interface_role.clone(),
                });
            }
            out.push(Resource {
                id,
                label: peripheral.label.clone(),
                kind: peripheral.kind.clone(),
                interface: peripheral.interface.clone(),
                roles,
            });
        }
        Ok(out)
    }

    /// The terminal a row describes, keeping `old`'s terminal and function
    /// IDs where labels match.
    fn terminal(
        &mut self,
        pin: &PinoutPin,
        old: Option<&Terminal>,
        resources: &[Resource],
    ) -> Result<Terminal> {
        let id = match old {
            Some(t) => t.id,
            None => TerminalId(self.locals.next()?),
        };
        let class = match pin.class {
            PinoutClass::DeviceNc => TerminalClass::DeviceNc,
            PinoutClass::Reserved => TerminalClass::Reserved,
            PinoutClass::Electrical => {
                let previous = old.and_then(Terminal::functions);
                let mut functions = Vec::new();
                for f in &pin.functions {
                    let fid = match previous
                        .and_then(|p| p.functions.iter().find(|x| x.label == f.label))
                    {
                        Some(x) => x.id,
                        None => FunctionId(self.locals.next()?),
                    };
                    let resource_role = self.resource_role(pin, id, fid, f, resources);
                    let electrical = pinout_electrical(
                        f,
                        pin.source.as_ref(),
                        &self.document.device.reference.title,
                    );
                    functions.push(Function {
                        id: fid,
                        label: f.label.clone(),
                        direction: f.direction,
                        signal: f.signal,
                        drive: f.drive,
                        resource_role,
                        mux: f.mux.clone().map(MuxCode),
                        mux_table: f.mux_table.clone(),
                        source: pin.source.clone(),
                        electrical,
                        output_enable: None,
                    });
                }
                let design_default = match &pin.default {
                    None => None,
                    Some(label) => {
                        let found = functions.iter().find(|f| &f.label == label).map(|f| f.id);
                        if found.is_none() {
                            self.findings.push(Finding::blocking(
                                FindingCode::FunctionDesignDefault,
                                format!(
                                    "Row ‘{}’ names ‘{label}’ as its default, which is not one of its functions.",
                                    pin.row
                                ),
                                vec![local(self.id, id.0)],
                                Stage::Publish,
                            ));
                        }
                        found
                    }
                };
                TerminalClass::Electrical(TerminalFunctions {
                    functions,
                    design_default,
                    gpio: pin.gpio.clone(),
                    options: options(pin),
                })
            }
        };
        let note = pin
            .note
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_owned);
        Ok(Terminal {
            id,
            name: pin.name.clone(),
            class,
            note,
        })
    }

    /// The explicit peripheral and role of a function. A label the
    /// document does not declare is a finding; it is never guessed.
    fn resource_role(
        &mut self,
        pin: &PinoutPin,
        terminal: TerminalId,
        function: FunctionId,
        f: &super::PinoutFunction,
        resources: &[Resource],
    ) -> Option<ResourceRole> {
        let (peripheral, role) = match (&f.peripheral, &f.role) {
            (None, None) => return None,
            (Some(p), Some(r)) => (p, r),
            _ => {
                self.findings.push(Finding::blocking(
                    FindingCode::FunctionResourceUnknown,
                    format!(
                        "Function ‘{}’ of row ‘{}’ names a peripheral or a role but not both.",
                        f.label, pin.row
                    ),
                    vec![local(self.id, function.0)],
                    Stage::Publish,
                ));
                return None;
            }
        };
        let found = resources
            .iter()
            .find(|r| &r.label == peripheral)
            .and_then(|r| {
                r.roles
                    .iter()
                    .find(|x| &x.label == role)
                    .map(|x| ResourceRole {
                        resource: r.id,
                        role: x.id,
                    })
            });
        if found.is_none() {
            self.findings.push(Finding::blocking(
                FindingCode::FunctionResourceUnknown,
                format!(
                    "Function ‘{}’ of row ‘{}’ takes role ‘{role}’ of peripheral ‘{peripheral}’, which the document does not declare.",
                    f.label, pin.row
                ),
                vec![local(self.id, function.0), local(self.id, terminal.0)],
                Stage::Publish,
            ));
        }
        found
    }

    fn rules(&mut self, accept: &PinoutAccept) -> Result<Vec<PinRule>> {
        let mut out = Vec::new();
        for rule in &self.document.rules {
            let old = self
                .existing
                .and_then(|c| c.pin_rules.iter().find(|r| r.label == rule.label));
            if !accepted(accept, &format!("{RULE_ROW_PREFIX}{}", rule.label)) {
                out.extend(old.cloned());
                continue;
            }
            let id = match old {
                Some(r) => r.id,
                None => RuleId(self.locals.next()?),
            };
            out.push(PinRule {
                id,
                label: rule.label.clone(),
                script: PinRuleScript {
                    source: rule.script.clone(),
                },
                source: rule.source.clone(),
            });
        }
        Ok(out)
    }
}

fn change(
    kind: ChangeKind,
    object: &str,
    row: Option<&str>,
    terminal: Option<TerminalId>,
    summary: String,
) -> PinoutChange {
    PinoutChange {
        kind,
        object: object.into(),
        row: row.map(str::to_owned),
        terminal,
        summary,
    }
}

/// Function-level changes of one terminal.
fn function_changes(
    row: &str,
    old: Option<&Terminal>,
    new: &Terminal,
    out: &mut Vec<PinoutChange>,
) -> bool {
    let empty = Vec::new();
    let before = old
        .and_then(Terminal::functions)
        .map_or(&empty, |f| &f.functions);
    let after = new.functions().map_or(&empty, |f| &f.functions);
    let mut any = false;
    for f in after {
        let summary = |verb: &str| format!("Function ‘{}’ of ‘{}’ {verb}", f.label, new.name);
        match before.iter().find(|x| x.id == f.id) {
            None => {
                out.push(change(
                    ChangeKind::Added,
                    "function",
                    Some(row),
                    Some(new.id),
                    summary("added"),
                ));
                any = true;
            }
            Some(x) if x != f => {
                out.push(change(
                    ChangeKind::Changed,
                    "function",
                    Some(row),
                    Some(new.id),
                    summary("changed"),
                ));
                any = true;
            }
            Some(_) => {}
        }
    }
    for f in before {
        if !after.iter().any(|x| x.id == f.id) {
            out.push(change(
                ChangeKind::Removed,
                "function",
                Some(row),
                Some(new.id),
                format!("Function ‘{}’ of ‘{}’ removed", f.label, new.name),
            ));
            any = true;
        }
    }
    any
}

/// Whether two terminals differ apart from their function lists.
fn terminal_differs(old: &Terminal, new: &Terminal) -> bool {
    if old.name != new.name
        || old.note != new.note
        || class_kind(&old.class) != class_kind(&new.class)
    {
        return true;
    }
    match (old.functions(), new.functions()) {
        (Some(a), Some(b)) => {
            a.gpio != b.gpio || a.options != b.options || a.design_default != b.design_default
        }
        _ => false,
    }
}

/// The component an import produces, with its changes against `existing`
/// and the review items. `matches` maps rows to existing terminals; a row
/// that only numbers more pads of an earlier row's terminal adds none.
fn build_component(
    id: DefinitionId,
    document: &PinoutDocument,
    accept: &PinoutAccept,
    existing: Option<&ComponentDefinition>,
    matches: &Matches,
    out: &mut StagedImport,
) -> Result<ComponentDefinition> {
    let matched = &matches.matched;
    let mut builder = Builder {
        id,
        document,
        existing,
        locals: Locals(existing.map_or(1, |c| c.next_local.max(1))),
        findings: Vec::new(),
    };
    let mut resources = builder.resources()?;
    struct BuiltRow<'a> {
        pin: Option<&'a PinoutPin>,
        old: Option<&'a Terminal>,
        terminal: Terminal,
    }
    let mut built: Vec<BuiltRow<'_>> = Vec::new();
    let mut review = existing
        .and_then(|c| c.review.as_deref().cloned())
        .unwrap_or_default();
    for pin in &document.pins {
        if matches.split.contains_key(&pin.row) {
            continue;
        }
        let old = matched
            .get(&pin.row)
            .and_then(|t| existing.and_then(|c| c.terminal(*t)));
        if !accepted(accept, &pin.row) {
            // An excluded row keeps what the draft had.
            if let Some(old) = old {
                built.push(BuiltRow {
                    pin: None,
                    old: Some(old),
                    terminal: old.clone(),
                });
            }
            continue;
        }
        let mut terminal = builder.terminal(pin, old, &resources)?;
        // A name typed with an ASCII hyphen is the draft's name written
        // with a minus sign ("-" for a generator's "−"): the draft's stays.
        if let Some(old) = old
            && old.name != terminal.name
            && same_typed(&old.name, &terminal.name)
        {
            terminal.name.clone_from(&old.name);
        }
        built.push(BuiltRow {
            pin: Some(pin),
            old,
            terminal,
        });
    }
    // Resolve `PinoutOutputEnable::control` by exact pin name against the
    // component's terminals now that every terminal has its final ID.
    let mut by_name: BTreeMap<String, (TerminalId, bool)> = BTreeMap::new();
    for row in &built {
        let is_electrical = row.terminal.functions().is_some();
        by_name
            .entry(row.terminal.name.clone())
            .or_insert((row.terminal.id, is_electrical));
        if let Some(pin) = row.pin {
            by_name
                .entry(pin.name.clone())
                .or_insert((row.terminal.id, is_electrical));
        }
    }
    for row in &mut built {
        let Some(pin) = row.pin else {
            continue;
        };
        let term_id = row.terminal.id;
        let term_name = row.terminal.name.clone();
        let TerminalClass::Electrical(tf) = &mut row.terminal.class else {
            continue;
        };
        for (pin_fn, func) in pin.functions.iter().zip(tf.functions.iter_mut()) {
            let Some(oe) = &pin_fn.output_enable else {
                continue;
            };
            match by_name.get(&oe.control) {
                None => {
                    builder.findings.push(Finding::blocking(
                        FindingCode::FunctionOutputEnable,
                        format!(
                            "Function ‘{}’ of row ‘{}’ names output enable control ‘{}’, which no pin on this device has.",
                            pin_fn.label, pin.row, oe.control
                        ),
                        vec![local(id, func.id.0), local(id, term_id.0)],
                        Stage::Publish,
                    ));
                }
                Some(&(control_id, _)) if control_id == term_id => {
                    builder.findings.push(Finding::blocking(
                        FindingCode::FunctionOutputEnable,
                        format!(
                            "Function ‘{}’ of row ‘{}’ cannot use its own pin ‘{}’ as its output enable control.",
                            pin_fn.label, pin.row, oe.control
                        ),
                        vec![local(id, func.id.0), local(id, term_id.0)],
                        Stage::Publish,
                    ));
                }
                Some(&(control_id, false)) => {
                    builder.findings.push(Finding::blocking(
                        FindingCode::FunctionOutputEnable,
                        format!(
                            "Function ‘{}’ of row ‘{}’ names output enable control ‘{}’, which is not an electrical pin.",
                            pin_fn.label, pin.row, oe.control
                        ),
                        vec![
                            local(id, func.id.0),
                            local(id, term_id.0),
                            local(id, control_id.0),
                        ],
                        Stage::Publish,
                    ));
                }
                Some(&(control_id, true)) => {
                    func.output_enable = Some(OutputEnable {
                        control: control_id,
                        polarity: oe.polarity,
                    });
                }
            }
            if func.drive != Drive::TriState {
                if func.output_enable.is_some() {
                    builder.findings.push(crate::functions::combination_finding(
                        id, term_id, &term_name, func,
                    ));
                } else {
                    let mut preview_fn = func.clone();
                    preview_fn.output_enable = Some(OutputEnable {
                        control: term_id,
                        polarity: oe.polarity,
                    });
                    builder.findings.push(crate::functions::combination_finding(
                        id,
                        term_id,
                        &term_name,
                        &preview_fn,
                    ));
                }
            }
        }
    }
    let mut terminals = Vec::with_capacity(built.len());
    for BuiltRow { pin, old, terminal } in built {
        if let Some(pin) = pin {
            let mut written = false;
            match old {
                None => {
                    out.changes.push(change(
                        ChangeKind::Added,
                        "terminal",
                        Some(&pin.row),
                        Some(terminal.id),
                        format!("Terminal ‘{}’ added", terminal.name),
                    ));
                    written = true;
                }
                Some(old) => {
                    if terminal_differs(old, &terminal) {
                        out.changes.push(change(
                            ChangeKind::Changed,
                            "terminal",
                            Some(&pin.row),
                            Some(terminal.id),
                            format!("Terminal ‘{}’ changed", terminal.name),
                        ));
                        written = true;
                    }
                    if old.name != terminal.name
                        || class_kind(&old.class) != class_kind(&terminal.class)
                    {
                        out.review.push(ReviewItem {
                            row: pin.row.clone(),
                            reason: ReviewReason::ContradictsDraft,
                            message: format!(
                                "The draft's terminal ‘{}’ has this row's number but a different name or class (‘{}’).",
                                old.name, terminal.name
                            ),
                        });
                    }
                }
            }
            written |= function_changes(&pin.row, old, &terminal, &mut out.changes);
            if written {
                review.unreviewed.insert(terminal.id);
                out.written.push(pin.row.clone());
            }
            // An accepted row states the row's certainty afresh: a corrected
            // re-import that no longer flags it clears the flag (F8).
            if pin.uncertain {
                review.uncertain.insert(terminal.id);
            } else {
                review.uncertain.remove(&terminal.id);
            }
        }
        terminals.push(terminal);
    }
    // Resources of the draft the document no longer lists stay while a
    // kept terminal still takes one of their roles.
    if let Some(existing) = existing {
        let taken: BTreeSet<ResourceId> = terminals
            .iter()
            .filter_map(Terminal::functions)
            .flat_map(|f| f.functions.iter().filter_map(|x| x.resource_role))
            .map(|rr| rr.resource)
            .collect();
        for old in &existing.resources {
            if !resources.iter().any(|r| r.id == old.id) && taken.contains(&old.id) {
                resources.push(old.clone());
            }
        }
    }
    let rules = builder.rules(accept)?;
    let before_resources = existing.map_or(&[][..], |c| c.resources.as_slice());
    for r in &resources {
        match before_resources.iter().find(|x| x.id == r.id) {
            None => out.changes.push(change(
                ChangeKind::Added,
                "peripheral",
                None,
                None,
                format!("Peripheral ‘{}’ added", r.label),
            )),
            Some(x) if x != r => out.changes.push(change(
                ChangeKind::Changed,
                "peripheral",
                None,
                None,
                format!("Peripheral ‘{}’ changed", r.label),
            )),
            Some(_) => {}
        }
    }
    for x in before_resources {
        if !resources.iter().any(|r| r.id == x.id) {
            out.changes.push(change(
                ChangeKind::Removed,
                "peripheral",
                None,
                None,
                format!("Peripheral ‘{}’ removed", x.label),
            ));
        }
    }
    let before_rules = existing.map_or(&[][..], |c| c.pin_rules.as_slice());
    for r in &rules {
        let row = format!("{RULE_ROW_PREFIX}{}", r.label);
        match before_rules.iter().find(|x| x.id == r.id) {
            None => out.changes.push(change(
                ChangeKind::Added,
                "rule",
                Some(&row),
                None,
                format!("Rule ‘{}’ added", r.label),
            )),
            Some(x) if x != r => out.changes.push(change(
                ChangeKind::Changed,
                "rule",
                Some(&row),
                None,
                format!("Rule ‘{}’ changed", r.label),
            )),
            Some(_) => {}
        }
    }
    for x in before_rules {
        if !rules.iter().any(|r| r.id == x.id) {
            out.changes.push(change(
                ChangeKind::Removed,
                "rule",
                Some(&format!("{RULE_ROW_PREFIX}{}", x.label)),
                None,
                format!("Rule ‘{}’ removed", x.label),
            ));
        }
    }
    if let Some(existing) = existing {
        for old in &existing.terminals {
            if !terminals.iter().any(|t| t.id == old.id) {
                out.changes.push(change(
                    ChangeKind::Removed,
                    "terminal",
                    None,
                    Some(old.id),
                    format!("Terminal ‘{}’ removed", old.name),
                ));
            }
        }
    }
    let present: BTreeSet<TerminalId> = terminals.iter().map(|t| t.id).collect();
    review.unreviewed.retain(|t| present.contains(t));
    review.uncertain.retain(|t| present.contains(t));
    out.findings.append(&mut builder.findings);
    let base = existing.cloned().unwrap_or_else(|| ComponentDefinition {
        designator_prefix: "U".into(),
        ..ComponentDefinition::default()
    });
    Ok(ComponentDefinition {
        next_local: builder.locals.0,
        terminals,
        resources,
        pin_rules: rules,
        review: (!review.is_empty()).then(|| Box::new(review)),
        ..base
    })
}

/// Rows the document flags, and rows numbered in some variants only.
fn document_review(document: &PinoutDocument, accept: &PinoutAccept, out: &mut StagedImport) {
    for pin in document.pins.iter().filter(|p| accepted(accept, &p.row)) {
        if pin.uncertain {
            out.review.push(ReviewItem {
                row: pin.row.clone(),
                reason: ReviewReason::Uncertain,
                message: match &pin.note {
                    Some(note) => format!("‘{}’ is flagged uncertain: {note}", pin.name),
                    None => format!("‘{}’ is flagged uncertain.", pin.name),
                },
            });
        }
        let missing: Vec<&str> = document
            .variants
            .iter()
            .filter(|v| !pin.number.contains_key(&v.name))
            .map(|v| v.name.as_str())
            .collect();
        if !missing.is_empty() && missing.len() < document.variants.len() {
            out.review.push(ReviewItem {
                row: pin.row.clone(),
                reason: ReviewReason::VariantsDisagree,
                message: format!("‘{}’ has no number in {}.", pin.name, missing.join(", ")),
            });
        }
    }
}

/// Numbers used twice in one variant, and variants whose stated terminal
/// count disagrees with the rows numbered in them.
fn number_findings(document: &PinoutDocument, component: DefinitionId, out: &mut StagedImport) {
    let this = vec![ObjectRef::Definition { id: component }];
    for variant in &document.variants {
        let mut seen: BTreeMap<&str, &str> = BTreeMap::new();
        let mut count = 0usize;
        for pin in &document.pins {
            let Some(numbers) = pin.number.get(&variant.name) else {
                continue;
            };
            // Each number is a package terminal.
            count += numbers.len();
            for number in numbers.iter() {
                if let Some(first) = seen.insert(number, &pin.row) {
                    out.findings.push(Finding::blocking(
                        FindingCode::PackageDesignation,
                        format!(
                            "Rows ‘{first}’ and ‘{}’ both use number {number} in {}.",
                            pin.row, variant.name
                        ),
                        this.clone(),
                        Stage::Publish,
                    ));
                }
            }
        }
        if count != variant.terminal_count as usize {
            out.findings.push(Finding::blocking(
                FindingCode::PackageTerminalCount,
                format!(
                    "{} states {} terminals but {count} {} numbered in it.",
                    variant.name,
                    variant.terminal_count,
                    if count == 1 { "row is" } else { "rows are" }
                ),
                this.clone(),
                Stage::Publish,
            ));
        }
    }
}

/// The provenance text of an imported draft.
fn provenance(document: &PinoutDocument) -> String {
    let reference = &document.device.reference;
    let mut text = format!("Imported from a typed pinout of ‘{}’", reference.title);
    if let Some(revision) = &reference.document_revision {
        text.push_str(&format!(", revision {revision}"));
    }
    if let Some(url) = &reference.url {
        text.push_str(&format!(" ({url})"));
    }
    text.push_str(". Imported rows stay unreviewed until a person confirms them.");
    text.chars().take(MAX_NOTE / 4).collect()
}

/// Whether a pin name uses standard active-low notation (leading `/`, `~`, `!`;
/// trailing `#`, `/`, `\`, `_N`; combining overbar `\u{0304}`/`\u{0305}`;
/// or leading lowercase `n` followed by an ASCII uppercase letter such as `nCS`).
///
/// A trailing `_B` suffix is NOT treated as active-low when the pinout has a
/// sibling channel/differential pair `<PREFIX>_A` (or `_C`/`_D`), e.g.
/// `RS485_A`/`RS485_B`, `TXRXP_A`/`TXRXP_B`, `SDA_A`/`SDA_B`, `SIG_A`/`SIG_B`,
/// or when the pin carries only non-digital (analog/power/unspecified) signals.
fn name_looks_active_low(
    name: &str,
    all_upper_names: &BTreeSet<String>,
    non_digital_only: bool,
) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains('\u{0304}') || trimmed.contains('\u{0305}') {
        return true;
    }
    if trimmed.starts_with(['/', '~', '!']) || trimmed.ends_with(['#', '/', '\\']) {
        return true;
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0] == b'n' && bytes[1].is_ascii_uppercase() {
        return true;
    }
    let upper = trimmed.to_ascii_uppercase();
    if upper.ends_with("_N") && upper.len() > 2 {
        return true;
    }
    if let Some(prefix) = upper.strip_suffix("_B")
        && !prefix.is_empty()
    {
        if non_digital_only {
            return false;
        }
        let has_channel_sibling = ["_A", "_C", "_D"]
            .iter()
            .any(|suffix| all_upper_names.contains(&format!("{prefix}{suffix}")));
        return !has_channel_sibling;
    }
    false
}

/// Whether a pin note describes active-low polarity in prose.
fn note_hints_active_low(note: &str) -> bool {
    let lower = note.to_ascii_lowercase();
    [
        "active-low",
        "active low",
        "low-active",
        "active when low",
        "inverted",
        "overbar",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Whether a peripheral role label designates a clock signal.
fn role_is_clock(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "clk"
            | "sclk"
            | "sck"
            | "scl"
            | "bclk"
            | "mclk"
            | "lrclk"
            | "pclk"
            | "xclk"
            | "rclk"
            | "srclk"
            | "clock"
            | "tck"
            | "swclk"
            | "refclk"
            | "lclk"
    )
}

/// Whether a pin name clearly looks like a clock pin (token-level check).
fn name_looks_clock(name: &str) -> bool {
    name.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .any(|tok| {
            let up = tok.to_ascii_uppercase();
            matches!(
                up.as_str(),
                "CLK"
                    | "CLOCK"
                    | "SCK"
                    | "SCLK"
                    | "SCL"
                    | "TCK"
                    | "SWCLK"
                    | "RCLK"
                    | "SRCLK"
                    | "BCLK"
                    | "MCLK"
                    | "PCLK"
                    | "XCLK"
                    | "LRCLK"
                    | "REFCLK"
                    | "LCLK"
                    | "CP"
                    | "SHCP"
                    | "STCP"
            ) || (up.len() > 3 && up.ends_with("CLK"))
        })
}

/// Derive symbol [`Decorations`] (`inverted`, `clock`) for each mapped terminal
/// from structured pinout metadata (`polarity`, `clock_edge`, `output_enable`,
/// naming conventions, and clock roles), and emit explicit
/// [`ReviewReason::AmbiguousDecoration`] items when decoration semantics are
/// conflicting or underspecified.
fn derive_pin_decorations(
    document: &PinoutDocument,
    rows: &[(&PinoutPin, TerminalId)],
    out_review: &mut Vec<ReviewItem>,
) -> BTreeMap<TerminalId, Decorations> {
    let mut oe_active_low: BTreeSet<&str> = BTreeSet::new();
    for pin in &document.pins {
        for func in &pin.functions {
            if let Some(oe) = &func.output_enable
                && oe.polarity == EnablePolarity::ActiveLow
            {
                oe_active_low.insert(oe.control.trim());
            }
        }
    }
    let all_upper_names: BTreeSet<String> = document
        .pins
        .iter()
        .map(|p| p.name.trim().to_ascii_uppercase())
        .collect();
    let mut out = BTreeMap::new();
    for (pin, terminal) in rows {
        let non_digital_only = !pin.functions.is_empty()
            && pin
                .functions
                .iter()
                .all(|f| !matches!(f.signal, crate::functions::SignalKind::Digital));
        let name_low = name_looks_active_low(&pin.name, &all_upper_names, non_digital_only);
        let oe_low = oe_active_low.contains(pin.name.trim());
        let falling = pin.clock_edge == Some(ClockEdge::Falling);
        let role_clock = pin
            .functions
            .iter()
            .filter_map(|f| f.role.as_deref())
            .any(role_is_clock);
        let inverted = match pin.polarity {
            Some(PinPolarity::ActiveLow) => true,
            Some(PinPolarity::ActiveHigh) => false,
            None => falling || oe_low || name_low,
        };
        let clock = pin.clock_edge.is_some() || role_clock;

        if pin.polarity == Some(PinPolarity::ActiveHigh) && (name_low || oe_low || falling) {
            out_review.push(ReviewItem {
                row: pin.row.clone(),
                reason: ReviewReason::Uncertain,
                message: format!(
                    "Ambiguous decoration: ‘{}’ declares polarity active_high, which conflicts with its active-low name, falling clock edge, or active-low output_enable reference; confirm symbol inversion bubble.",
                    pin.name
                ),
            });
        } else if pin.polarity.is_none()
            && !inverted
            && pin.note.as_deref().is_some_and(note_hints_active_low)
        {
            out_review.push(ReviewItem {
                row: pin.row.clone(),
                reason: ReviewReason::Uncertain,
                message: format!(
                    "Ambiguous decoration: ‘{}’ mentions active-low/inverted behavior in its note without an explicit polarity field; confirm whether the symbol pin should have an inversion bubble.",
                    pin.name
                ),
            });
        }
        if pin.clock_edge.is_none() && !clock && name_looks_clock(&pin.name) {
            out_review.push(ReviewItem {
                row: pin.row.clone(),
                reason: ReviewReason::Uncertain,
                message: format!(
                    "Ambiguous decoration: ‘{}’ looks like a clock pin without an explicit clock_edge or clock peripheral role; confirm whether the symbol pin should have a clock triangle.",
                    pin.name
                ),
            });
        }

        if inverted || clock {
            out.insert(*terminal, Decorations { inverted, clock });
        }
    }
    out
}

/// Apply derived pin [`Decorations`] to every matching pin in `symbol`.
/// Returns `true` if any pin decoration changed.
fn apply_pin_decorations(
    symbol: &mut SymbolDefinition,
    decorations: &BTreeMap<TerminalId, Decorations>,
) -> bool {
    let mut changed = false;
    for unit in &mut symbol.units {
        for pin in &mut unit.pins {
            let want = decorations.get(&pin.terminal).copied().unwrap_or_default();
            if pin.decorations != want {
                pin.decorations = want;
                changed = true;
            }
        }
    }
    changed
}

/// The generated block symbol, wide enough for the pin names.
fn block_symbol(
    component: DefinitionId,
    terminals: &[Terminal],
    decorations: &BTreeMap<TerminalId, Decorations>,
) -> Result<SymbolDefinition> {
    let named: Vec<(TerminalId, &str)> =
        terminals.iter().map(|t| (t.id, t.name.as_str())).collect();
    let mut symbol = crate::library::symbol_blocks::named_block_symbol(component, &named)?;
    apply_pin_decorations(&mut symbol, decorations);
    Ok(symbol)
}

/// Stage an import. `allocate` reserves a new lineage; it is called only
/// for a [`PinoutTarget::New`] target, in a fixed order (component,
/// symbol, then a package and a binding per variant).
pub fn stage(
    library: &Library,
    drafts: &Drafts,
    target: &PinoutTarget,
    document: &PinoutDocument,
    accept: &PinoutAccept,
    allocate: &mut dyn FnMut() -> Result<DefinitionId>,
) -> Result<StagedImport> {
    check_document(document, accept)?;
    let mut out = StagedImport::default();
    match target {
        PinoutTarget::Draft { id } => {
            let draft = drafts
                .get(*id)
                .ok_or_else(|| Error::NotFound("That draft no longer exists".into()))?;
            let Definition::Component(existing) = &draft.definition else {
                return Err(Error::Invalid(
                    "a pinout imports into a component draft".into(),
                ));
            };
            let matched = match_rows(library, drafts, *id, existing, document);
            // Without a binding, terminal identity was kept by equal name
            // only: never trusted silently.
            if numbered_terminals(library, drafts, *id, existing).is_empty() {
                for pin in document
                    .pins
                    .iter()
                    .filter(|p| matched.matched.contains_key(&p.row))
                {
                    out.review.push(ReviewItem {
                        row: pin.row.clone(),
                        reason: ReviewReason::MatchedByName,
                        message: format!(
                            "The draft has no binding, so this row kept terminal ‘{}’ only because the names are equal; confirm it is the same pin.",
                            pin.name
                        ),
                    });
                }
            }
            for (row, (first, terminal)) in &matched.split {
                let name = existing
                    .terminal(*terminal)
                    .map_or_else(|| terminal.to_string(), |t| t.name.clone());
                out.findings.push(Finding::blocking(
                    FindingCode::PinoutSplitTerminal,
                    format!(
                        "Row ‘{row}’ numbers a pad of terminal ‘{name}’, which row ‘{first}’ already describes; the terminal is kept whole and the row adds nothing. List every number of the terminal in one row (number: {{variant: [\"8\", \"9\"]}})."
                    ),
                    vec![local(*id, terminal.0)],
                    Stage::Publish,
                ));
            }
            number_findings(document, *id, &mut out);
            document_review(document, accept, &mut out);
            let component =
                build_component(*id, document, accept, Some(existing), &matched, &mut out)?;
            let mut meta = draft.meta.clone();
            if meta.provenance.trim().is_empty() {
                meta.provenance = provenance(document);
            }
            let present_ids: BTreeSet<TerminalId> =
                component.terminals.iter().map(|t| t.id).collect();
            let draft_rows: Vec<(&PinoutPin, TerminalId)> = document
                .pins
                .iter()
                .filter(|p| accepted(accept, &p.row))
                .filter_map(|p| {
                    let tid = matched
                        .matched
                        .get(&p.row)
                        .copied()
                        .or_else(|| matched.split.get(&p.row).map(|(_, t)| *t))
                        .or_else(|| {
                            out.changes
                                .iter()
                                .find(|c| {
                                    c.object == "terminal" && c.row.as_deref() == Some(&p.row)
                                })
                                .and_then(|c| c.terminal)
                        })
                        .filter(|t| present_ids.contains(t))?;
                    Some((p, tid))
                })
                .collect();
            let decorations = derive_pin_decorations(document, &draft_rows, &mut out.review);
            // Renamed pins may no longer fit a box drawn for the old
            // names ("RESET" over "USB_DM"): the component's symbol drafts
            // widen to fit them, in the same import.
            let mut symbols = Vec::new();
            for representation in &component.representations {
                let Some(symbol_draft) = drafts.get(representation.id) else {
                    continue;
                };
                let Definition::Symbol(symbol) = &symbol_draft.definition else {
                    continue;
                };
                // A symbol not drawn yet has no unit to draw on: it gets
                // the block symbol a new import makes, a pin per terminal.
                if symbol.units.is_empty() && !component.terminals.is_empty() {
                    symbols.push(StagedDraft {
                        id: representation.id,
                        create: false,
                        meta: symbol_draft.meta.clone(),
                        definition: Definition::Symbol(block_symbol(
                            symbol.component,
                            &component.terminals,
                            &decorations,
                        )?),
                    });
                    continue;
                }
                // A symbol with pins for terminals the import removed (a row
                // on many pads keeps one terminal of the several a generator
                // drew; the others are gone): it is drawn again from the
                // component's terminals, one pin each. A symbol that only
                // lacks a pin for an added terminal keeps its drawing.
                let present: BTreeSet<TerminalId> =
                    component.terminals.iter().map(|t| t.id).collect();
                let pinned: BTreeSet<TerminalId> = symbol
                    .units
                    .iter()
                    .flat_map(|u| u.pins.iter().map(|p| p.terminal))
                    .collect();
                if !component.terminals.is_empty() && !pinned.is_subset(&present) {
                    out.changes.push(change(
                        ChangeKind::Changed,
                        "symbol",
                        None,
                        None,
                        format!(
                            "Symbol ‘{}’ drawn again: a pin for each of the {} terminals",
                            symbol_draft.meta.name,
                            component.terminals.len()
                        ),
                    ));
                    symbols.push(StagedDraft {
                        id: representation.id,
                        create: false,
                        meta: symbol_draft.meta.clone(),
                        definition: Definition::Symbol(block_symbol(
                            symbol.component,
                            &component.terminals,
                            &decorations,
                        )?),
                    });
                    continue;
                }
                let mut symbol = symbol.clone();
                let name = |terminal: TerminalId| {
                    component
                        .terminals
                        .iter()
                        .find(|t| t.id == terminal)
                        .map(|t| t.name.clone())
                };
                let resized = crate::library::symbol_blocks::fit_pin_names(&mut symbol, name);
                let decorated = apply_pin_decorations(&mut symbol, &decorations);
                if resized || decorated {
                    symbols.push(StagedDraft {
                        id: representation.id,
                        create: false,
                        meta: symbol_draft.meta.clone(),
                        definition: Definition::Symbol(symbol),
                    });
                }
            }
            let numbered =
                number_empty_package(drafts, &component, document, accept, &matched, &mut out)?;
            let rebound = rebind(
                library, drafts, &component, document, accept, &matched, &mut out,
            );
            out.drafts.push(StagedDraft {
                id: *id,
                create: false,
                meta,
                definition: Definition::Component(component),
            });
            out.drafts.extend(symbols);
            out.drafts.extend(numbered);
            out.drafts.extend(rebound);
        }
        PinoutTarget::New { name, row } => {
            if !text_ok(name, MAX_LABEL) {
                return Err(Error::Invalid(
                    "a new component needs a name of 1–256 bytes".into(),
                ));
            }
            refuse_rows(document, *row)?;
            let id = allocate()?;
            let symbol_id = allocate()?;
            let mut lineages = Vec::new();
            for _ in &document.variants {
                lineages.push((allocate()?, allocate()?));
            }
            number_findings(document, id, &mut out);
            document_review(document, accept, &mut out);
            let mut component =
                build_component(id, document, accept, None, &Matches::default(), &mut out)?;
            let symbol = SymbolRef::new(symbol_id, Revision::FIRST);
            component.representations = vec![symbol];
            component.implementations = lineages
                .iter()
                .map(|(_, binding)| BindingRef::new(*binding, Revision::FIRST))
                .collect();
            let meta = |name: String| DefinitionMeta {
                name,
                description: document.device.name.clone(),
                provenance: provenance(document),
            };
            // Rows map to terminals in document order; an excluded row has
            // no terminal and so no package terminal.
            let rows: Vec<(&PinoutPin, &Terminal)> = document
                .pins
                .iter()
                .filter(|p| accepted(accept, &p.row))
                .zip(&component.terminals)
                .collect();
            let row_ids: Vec<(&PinoutPin, TerminalId)> =
                rows.iter().map(|(p, t)| (*p, t.id)).collect();
            let decorations = derive_pin_decorations(document, &row_ids, &mut out.review);
            let mut staged = vec![
                StagedDraft {
                    id,
                    create: true,
                    meta: meta(name.clone()),
                    definition: Definition::Component(component.clone()),
                },
                StagedDraft {
                    id: symbol_id,
                    create: true,
                    meta: meta(format!("{name} symbol")),
                    definition: Definition::Symbol(block_symbol(
                        id,
                        &component.terminals,
                        &decorations,
                    )?),
                },
            ];
            for (variant, (package_id, binding_id)) in document.variants.iter().zip(&lineages) {
                let mut terminals = Vec::new();
                let mut mappings = Vec::new();
                for (pin, terminal) in &rows {
                    let Some(numbers) = pin.number.get(&variant.name) else {
                        continue;
                    };
                    // One package terminal per number, each carrying the
                    // row's one terminal.
                    for number in numbers.iter() {
                        if terminals.len() >= crate::library::MAX_PACKAGE_TERMINALS {
                            return Err(Error::Limit(format!(
                                "pinout.document: {} has more than {} package terminals",
                                variant.name,
                                crate::library::MAX_PACKAGE_TERMINALS
                            )));
                        }
                        let next = PackageTerminalId(
                            u32::try_from(terminals.len() + 1)
                                .map_err(|_| Error::Limit("too many package terminals".into()))?,
                        );
                        terminals.push(PackageTerminal {
                            id: next,
                            designation: number.clone(),
                        });
                        mappings.push(TerminalMap {
                            package_terminal: next,
                            terminal: terminal.id,
                            pin_delay: None,
                        });
                        out.changes.push(change(
                            ChangeKind::Added,
                            "package_terminal",
                            Some(&pin.row),
                            Some(terminal.id),
                            format!("{} terminal {number} carries ‘{}’", variant.name, pin.name),
                        ));
                    }
                }
                let next_local = u32::try_from(terminals.len() + 1)
                    .map_err(|_| Error::Limit("too many package terminals".into()))?;
                staged.push(StagedDraft {
                    id: *package_id,
                    create: true,
                    meta: meta(format!("{name} {}", variant.name)),
                    definition: Definition::Package(PackageDefinition {
                        next_local,
                        terminals,
                        ..PackageDefinition::default()
                    }),
                });
                staged.push(StagedDraft {
                    id: *binding_id,
                    create: true,
                    meta: meta(format!("{name} {} binding", variant.name)),
                    definition: Definition::Binding(BindingDefinition {
                        component: id,
                        package: PackageRef::new(*package_id, Revision::FIRST),
                        mappings,
                        footprints: Vec::new(),
                        unavailable: Vec::new(),
                        swap_groups: Vec::new(),
                    }),
                });
            }
            out.drafts = staged;
        }
    }
    Ok(out)
}

/// The package and binding drafts of a component's working set whose
/// package has no terminals yet and whose binding maps nothing (Blank
/// component, then Paste table…): the rows' numbers become the package's
/// terminals and the binding maps each to its row's terminal, as a new
/// import's package and binding do. Only with one variant, whose numbers
/// are then the package's; with several, no package is guessed.
fn number_empty_package(
    drafts: &Drafts,
    component: &ComponentDefinition,
    document: &PinoutDocument,
    accept: &PinoutAccept,
    matched: &Matches,
    out: &mut StagedImport,
) -> Result<Vec<StagedDraft>> {
    let [variant] = document.variants.as_slice() else {
        return Ok(Vec::new());
    };
    // Each accepted row's terminal: kept by the match, or added now.
    let terminal_of = |row: &str| {
        matched.matched.get(row).copied().or_else(|| {
            out.changes
                .iter()
                .find(|c| c.object == "terminal" && c.row.as_deref() == Some(row))
                .and_then(|c| c.terminal)
        })
    };
    let mut staged = Vec::new();
    let mut added = Vec::new();
    for implementation in &component.implementations {
        let Some(binding_draft) = drafts.get(implementation.id) else {
            continue;
        };
        let Definition::Binding(binding) = &binding_draft.definition else {
            continue;
        };
        let Some(package_draft) = drafts.get(binding.package.id) else {
            continue;
        };
        let Definition::Package(package) = &package_draft.definition else {
            continue;
        };
        if !binding.mappings.is_empty() || !package.terminals.is_empty() {
            continue;
        }
        let mut package = package.clone();
        let mut binding = binding.clone();
        for pin in document.pins.iter().filter(|p| accepted(accept, &p.row)) {
            let (Some(numbers), Some(terminal)) =
                (pin.number.get(&variant.name), terminal_of(&pin.row))
            else {
                continue;
            };
            for number in numbers.iter() {
                if package.terminals.len() >= crate::library::MAX_PACKAGE_TERMINALS {
                    return Err(Error::Limit(format!(
                        "pinout.document: {} has more than {} package terminals",
                        variant.name,
                        crate::library::MAX_PACKAGE_TERMINALS
                    )));
                }
                let id = PackageTerminalId(package.next_local);
                package.next_local = package
                    .next_local
                    .checked_add(1)
                    .ok_or_else(|| Error::Limit("too many package terminals".into()))?;
                package.terminals.push(PackageTerminal {
                    id,
                    designation: number.clone(),
                });
                binding.mappings.push(TerminalMap {
                    package_terminal: id,
                    terminal,
                    pin_delay: None,
                });
                added.push(change(
                    ChangeKind::Added,
                    "package_terminal",
                    Some(&pin.row),
                    Some(terminal),
                    format!("{} terminal {number} carries ‘{}’", variant.name, pin.name),
                ));
            }
        }
        if package.terminals.is_empty() {
            continue;
        }
        staged.push(StagedDraft {
            id: package_draft.id,
            create: false,
            meta: package_draft.meta.clone(),
            definition: Definition::Package(package),
        });
        staged.push(StagedDraft {
            id: binding_draft.id,
            create: false,
            meta: binding_draft.meta.clone(),
            definition: Definition::Binding(binding),
        });
    }
    out.changes.extend(added);
    Ok(staged)
}

/// The component's binding drafts that already map pads, mapped again from
/// the rows: each pad to the terminal of the row that numbers it, so a row
/// on many pads (GND on 32) is one terminal every one of those pads maps
/// to. The variant is the document's that numbers the most of the
/// package's pads; a pad no row numbers keeps its terminal while the
/// component still has it, else it is left unmapped (a finding). A binding
/// that maps nothing yet is [`number_empty_package`]'s.
fn rebind(
    library: &Library,
    drafts: &Drafts,
    component: &ComponentDefinition,
    document: &PinoutDocument,
    accept: &PinoutAccept,
    matched: &Matches,
    out: &mut StagedImport,
) -> Vec<StagedDraft> {
    let present: BTreeSet<TerminalId> = component.terminals.iter().map(|t| t.id).collect();
    // Each row's terminal: kept by the match, kept whole for a row that
    // repeats another's terminal, or added now.
    let terminal_of = |row: &str| {
        matched
            .matched
            .get(row)
            .copied()
            .or_else(|| matched.split.get(row).map(|(_, t)| *t))
            .or_else(|| {
                out.changes
                    .iter()
                    .find(|c| c.object == "terminal" && c.row.as_deref() == Some(row))
                    .and_then(|c| c.terminal)
            })
            .filter(|t| present.contains(t))
    };
    let mut staged = Vec::new();
    let mut remapped = Vec::new();
    for implementation in &component.implementations {
        let Some(binding_draft) = drafts.get(implementation.id) else {
            continue;
        };
        let Definition::Binding(binding) = &binding_draft.definition else {
            continue;
        };
        if binding.mappings.is_empty() {
            continue;
        }
        let package = match drafts.get(binding.package.id).map(|d| &d.definition) {
            Some(Definition::Package(p)) => Some(p),
            _ => library.package(binding.package).map(|p| &p.definition),
        };
        let Some(package) = package else {
            continue;
        };
        let pads: BTreeSet<&str> = package
            .terminals
            .iter()
            .map(|t| t.designation.trim())
            .collect();
        // Designation → terminal in each variant, keeping the one that
        // numbers the most of this package's pads.
        let mut best: BTreeMap<String, TerminalId> = BTreeMap::new();
        for variant in &document.variants {
            let mut numbered: BTreeMap<String, TerminalId> = BTreeMap::new();
            for pin in &document.pins {
                let (Some(numbers), Some(terminal)) =
                    (pin.number.get(&variant.name), terminal_of(&pin.row))
                else {
                    continue;
                };
                if !accepted(accept, &pin.row) && !matched.matched.contains_key(&pin.row) {
                    continue;
                }
                for number in numbers.iter() {
                    numbered.entry(number.trim().to_owned()).or_insert(terminal);
                }
            }
            let hits = |m: &BTreeMap<String, TerminalId>| {
                m.keys().filter(|d| pads.contains(d.as_str())).count()
            };
            if hits(&numbered) > hits(&best) {
                best = numbered;
            }
        }
        if best.is_empty() {
            continue;
        }
        let mut mappings = Vec::with_capacity(package.terminals.len());
        for pad in &package.terminals {
            let terminal = best.get(pad.designation.trim()).copied().or_else(|| {
                binding
                    .mappings
                    .iter()
                    .find(|m| m.package_terminal == pad.id)
                    .map(|m| m.terminal)
                    .filter(|t| present.contains(t))
            });
            if let Some(terminal) = terminal {
                mappings.push(TerminalMap {
                    package_terminal: pad.id,
                    terminal,
                    pin_delay: binding.pin_delay_of(pad.id),
                });
            }
        }
        let pairs = |list: &[TerminalMap]| {
            list.iter()
                .map(|m| (m.package_terminal, m.terminal))
                .collect::<BTreeSet<_>>()
        };
        if pairs(&mappings) == pairs(&binding.mappings) {
            continue;
        }
        remapped.push(change(
            ChangeKind::Changed,
            "binding",
            None,
            None,
            format!(
                "Binding ‘{}’ mapped again: {} pads onto {} terminals",
                binding_draft.meta.name,
                mappings.len(),
                mappings
                    .iter()
                    .map(|m| m.terminal)
                    .collect::<BTreeSet<_>>()
                    .len()
            ),
        ));
        let mut binding = binding.clone();
        binding.mappings = mappings;
        staged.push(StagedDraft {
            id: binding_draft.id,
            create: false,
            meta: binding_draft.meta.clone(),
            definition: Definition::Binding(binding),
        });
    }
    out.changes.extend(remapped);
    staged
}

/// A pinout names no package row: a row is a generator's values now
/// (format 5), so its package is made with `library.generate_part` and the
/// pinout imported onto it (`target: draft`).
fn refuse_rows(
    document: &PinoutDocument,
    target_row: Option<crate::ids::PackageRowRef>,
) -> Result<()> {
    let named = target_row.is_some() || document.variants.iter().any(|v| v.package_row.is_some());
    if named {
        return Err(Error::Invalid(
            "pinout.package_row: a package row holds a generator's values; make the package with library.generate_part and import the pinout onto its drafts".into(),
        ));
    }
    Ok(())
}

/// Whether two pin names are the same but for how a sign was typed: the
/// minus sign (U+2212) or dash (U+2013) against an ASCII hyphen.
fn same_typed(a: &str, b: &str) -> bool {
    let plain = |s: &str| s.trim().replace(['\u{2212}', '\u{2013}'], "-");
    plain(a) == plain(b)
}

#[cfg(test)]
mod typed_tests {
    use super::*;
    use crate::functions::PinCurrentKind;

    /// A name typed with an ASCII hyphen is the draft's minus sign.
    #[test]
    fn a_hyphen_matches_a_minus_sign() {
        assert!(super::same_typed("\u{2212}", "-"));
        assert!(super::same_typed(" V\u{2212} ", "V-"));
        assert!(!super::same_typed("+", "-"));
    }

    /// Wire JSON matching `plugins/part-design/src/pins.rs` (`EditPin` / `Function`
    /// with `current_kind`, `electrical_source`, `electrical_conditions`, and
    /// `electrical_facts`) must deserialize strictly into `PinoutDocument`
    /// (`deny_unknown_fields`) and stage `PinElectrical` citing page 27 rather
    /// than the pin table's page 11.
    #[test]
    fn plugin_wire_electrical_fields_deserialize_strictly_and_stage_distinct_source()
    -> Result<()> {
        let wire_json = r#"{
            "format": 1,
            "device": {
                "name": "GEN-FLASH",
                "reference": { "title": "GEN-FLASH Datasheet" }
            },
            "variants": [
                { "name": "SOIC-8", "terminal_count": 2 }
            ],
            "peripherals": [],
            "pins": [
                {
                    "row": "r1",
                    "number": { "SOIC-8": "1" },
                    "name": "IO0",
                    "class": "electrical",
                    "source": { "page": 11, "table": "pin table" },
                    "functions": [
                        {
                            "label": "IO0",
                            "direction": "bidirectional",
                            "signal": "digital",
                            "drive": "push_pull",
                            "voltage_min_mv": 2700,
                            "voltage_max_mv": 3600,
                            "current_max_ua": 12000,
                            "current_kind": "capability",
                            "max_rate_khz": 133000,
                            "min_edge_ps": 1500,
                            "electrical_source": { "page": 27, "table": "Table 6-2" },
                            "electrical_conditions": ["VCC = 3.0–3.6 V", "CL = 30 pF"],
                            "electrical_facts": [
                                {
                                    "parameter": "max_rate",
                                    "value": "133 MHz",
                                    "page": 27,
                                    "location": "Table 6-2",
                                    "quote": "Fast Read clock frequency max 133 MHz",
                                    "conditions": ["VCC = 3.0–3.6 V", "Fast Read 0Bh"]
                                },
                                {
                                    "parameter": "max_rate",
                                    "value": "104 MHz",
                                    "page": 27,
                                    "location": "Table 6-2",
                                    "quote": "Dual/Quad Read clock frequency max 104 MHz",
                                    "conditions": ["VCC = 2.7–3.0 V"]
                                }
                            ]
                        }
                    ]
                },
                {
                    "row": "r2",
                    "number": { "SOIC-8": "2" },
                    "name": "VOUT",
                    "class": "electrical",
                    "source": { "page": 11, "table": "pin table" },
                    "functions": [
                        {
                            "label": "VOUT",
                            "direction": "power_output",
                            "signal": "power",
                            "drive": "none",
                            "current_max_ua": 500000,
                            "current_kind": "limit",
                            "electrical_source": { "page": 27, "table": "§6.4" },
                            "electrical_conditions": ["TJ = 25 °C"],
                            "electrical_facts": [
                                {
                                    "parameter": "current",
                                    "value": "500 mA",
                                    "page": 27,
                                    "location": "§6.4",
                                    "quote": "Short-circuit current limit 500 mA"
                                }
                            ]
                        }
                    ]
                }
            ],
            "rules": []
        }"#;

        let doc: PinoutDocument = serde_json::from_str(wire_json)?;
        check_document(&doc, &PinoutAccept::All)?;

        let mut next_id = 100u64;
        let staged = stage(
            &Library::default(),
            &Drafts::default(),
            &PinoutTarget::New {
                name: "GEN-FLASH".into(),
                row: None,
            },
            &doc,
            &PinoutAccept::All,
            &mut || {
                next_id += 1;
                Ok(DefinitionId(next_id))
            },
        )?;

        let Definition::Component(comp) = &staged.drafts[0].definition else {
            return Err(Error::Invalid("expected Component draft".into()));
        };

        let io0_fn = &comp.terminals[0]
            .functions()
            .ok_or_else(|| Error::NotFound("IO0 functions".into()))?
            .functions[0];
        assert_eq!(io0_fn.source.as_ref().and_then(|s| s.page), Some(11));
        let io0_elec = io0_fn
            .electrical
            .as_ref()
            .ok_or_else(|| Error::NotFound("IO0 electrical".into()))?;
        assert_eq!(io0_elec.current_kind, Some(PinCurrentKind::Capability));
        assert_eq!(
            io0_elec.source.as_deref(),
            Some("GEN-FLASH Datasheet, Table 6-2, p. 27")
        );
        assert!(
            !io0_elec
                .source
                .as_deref()
                .is_some_and(|s| s.contains("p. 11")),
            "electrical source must cite page 27, not pin table page 11: {:?}",
            io0_elec.source
        );
        assert_eq!(
            io0_elec.conditions,
            vec!["VCC = 3.0–3.6 V".to_string(), "CL = 30 pF".to_string()]
        );
        assert_eq!(io0_elec.facts.len(), 2);
        assert_eq!(io0_elec.facts[0].parameter, "max_rate");
        assert_eq!(io0_elec.facts[0].value.as_deref(), Some("133 MHz"));
        assert_eq!(io0_elec.facts[0].page, Some(27));
        assert_eq!(io0_elec.facts[1].value.as_deref(), Some("104 MHz"));
        assert_eq!(io0_elec.facts[1].conditions, vec!["VCC = 2.7–3.0 V"]);

        let vout_fn = &comp.terminals[1]
            .functions()
            .ok_or_else(|| Error::NotFound("VOUT functions".into()))?
            .functions[0];
        let vout_elec = vout_fn
            .electrical
            .as_ref()
            .ok_or_else(|| Error::NotFound("VOUT electrical".into()))?;
        assert_eq!(vout_elec.current_kind, Some(PinCurrentKind::Limit));
        assert_eq!(
            vout_elec.source.as_deref(),
            Some("GEN-FLASH Datasheet, §6.4, p. 27")
        );
        assert_eq!(vout_elec.conditions, vec!["TJ = 25 °C".to_string()]);
        assert_eq!(vout_elec.facts.len(), 1);
        assert_eq!(vout_elec.facts[0].page, Some(27));
        Ok(())
    }

    /// Pin-level `note` on `PinoutPin` survives staging onto `Terminal::note`
    /// and full `.sparksmith` tree save & reopen (both draft and published).
    #[test]
    fn pin_note_survives_stage_and_tree_save_reopen() -> Result<()> {
        use crate::format::{EditorFile, FILE_VERSION, LoadMode, decode_tree, encode_tree};
        use crate::library::Published;
        use crate::model::Project;

        let wire_json = r#"{
            "format": 1,
            "device": {
                "name": "GEN-MOD",
                "reference": { "title": "GEN-MOD Datasheet" }
            },
            "variants": [
                { "name": "MOD-3", "terminal_count": 3 }
            ],
            "peripherals": [],
            "pins": [
                {
                    "row": "r1",
                    "number": { "MOD-3": "1" },
                    "name": "EN",
                    "class": "electrical",
                    "note": "  Active high chip enable; must not float.  ",
                    "source": { "page": 11, "table": "pin table" },
                    "functions": [
                        {
                            "label": "EN",
                            "direction": "input",
                            "signal": "digital",
                            "drive": "none"
                        }
                    ]
                },
                {
                    "row": "r2",
                    "number": { "MOD-3": "2" },
                    "name": "IO1",
                    "class": "electrical",
                    "note": "Internally connected to pin 6.",
                    "source": { "page": 11, "table": "pin table" },
                    "functions": [
                        {
                            "label": "IO1",
                            "direction": "passive",
                            "signal": "digital",
                            "drive": "none"
                        }
                    ]
                },
                {
                    "row": "r3",
                    "number": { "MOD-3": "3" },
                    "name": "RSVD",
                    "class": "reserved",
                    "note": "   ",
                    "source": { "page": 11, "table": "pin table" },
                    "functions": []
                }
            ],
            "rules": []
        }"#;

        let doc: PinoutDocument = serde_json::from_str(wire_json)?;
        check_document(&doc, &PinoutAccept::All)?;

        let mut project = Project::new(&crate::NewBoard::fixture());
        let staged = stage(
            &Library::default(),
            &Drafts::default(),
            &PinoutTarget::New {
                name: "GEN-MOD".into(),
                row: None,
            },
            &doc,
            &PinoutAccept::All,
            &mut || project.allocate_definition(),
        )?;

        let comp_draft = &staged.drafts[0];
        let pub_id = comp_draft.id;
        let Definition::Component(comp) = &comp_draft.definition else {
            return Err(Error::Invalid("expected Component draft".into()));
        };
        assert_eq!(
            comp.terminals[0].note.as_deref(),
            Some("Active high chip enable; must not float.")
        );
        assert_eq!(
            comp.terminals[1].note.as_deref(),
            Some("Internally connected to pin 6.")
        );
        assert_eq!(comp.terminals[2].note, None);

        // Save & reopen both as a published component (with its staged symbol) and as a draft.
        for item in &staged.drafts {
            match &item.definition {
                Definition::Component(d) => {
                    let mut published_comp = d.clone();
                    published_comp.implementations.clear();
                    project.library.components.push(Published {
                        id: item.id,
                        revision: Revision::FIRST,
                        meta: item.meta.clone(),
                        definition: published_comp,
                    });
                }
                Definition::Symbol(d) => project.library.symbols.push(Published {
                    id: item.id,
                    revision: Revision::FIRST,
                    meta: item.meta.clone(),
                    definition: d.clone(),
                }),
                _ => {}
            }
        }
        let draft_id = project.allocate_definition()?;
        let mut drafts = Drafts::default();
        crate::library::drafts::create(
            &mut drafts,
            &project.library,
            draft_id,
            None,
            comp_draft.meta.clone(),
            Definition::Component(comp.clone()),
        )?;

        let file = EditorFile {
            version: FILE_VERSION,
            project,
            drafts,
        };
        let tree = encode_tree(&file)?;
        let reopened = decode_tree(&tree, LoadMode::Full)?;

        let reopened_pub = reopened
            .project
            .library
            .components
            .iter()
            .find(|c| c.id == pub_id)
            .ok_or_else(|| Error::NotFound("reopened published component".into()))?;
        assert_eq!(
            reopened_pub.definition.terminals[0].note.as_deref(),
            Some("Active high chip enable; must not float.")
        );
        assert_eq!(
            reopened_pub.definition.terminals[1].note.as_deref(),
            Some("Internally connected to pin 6.")
        );
        assert_eq!(reopened_pub.definition.terminals[2].note, None);

        let reopened_draft = reopened
            .drafts
            .get(draft_id)
            .ok_or_else(|| Error::NotFound("reopened draft component".into()))?;
        let Definition::Component(reopened_draft_comp) = &reopened_draft.definition else {
            return Err(Error::Invalid("expected Component draft".into()));
        };
        assert_eq!(
            reopened_draft_comp.terminals[0].note.as_deref(),
            Some("Active high chip enable; must not float.")
        );
        assert_eq!(
            reopened_draft_comp.terminals[1].note.as_deref(),
            Some("Internally connected to pin 6.")
        );
        assert_eq!(reopened_draft_comp.terminals[2].note, None);

        // Changing a terminal note is detected by `terminal_differs`.
        let mut modified = comp.terminals[0].clone();
        assert!(!terminal_differs(&comp.terminals[0], &modified));
        modified.note = Some("Pull up to 3V3 via 10k.".into());
        assert!(terminal_differs(&comp.terminals[0], &modified));
        Ok(())
    }

    #[test]
    fn check_document_refuses_grouped_nc_and_reserved_allows_grouped_electrical_and_single_hyphenated()
    -> Result<()> {
        let valid_json = r#"{
            "format": 1,
            "device": {
                "name": "GEN-IC",
                "reference": { "title": "GEN-IC Datasheet" }
            },
            "variants": [
                { "name": "QFN-8", "terminal_count": 8 }
            ],
            "peripherals": [],
            "pins": [
                {
                    "row": "gnd",
                    "number": { "QFN-8": ["1", "2", "EP-1"] },
                    "name": "GND",
                    "class": "electrical",
                    "functions": [
                        {
                            "label": "GND",
                            "direction": "power_input",
                            "signal": "power",
                            "drive": "none"
                        }
                    ]
                },
                {
                    "row": "nc1",
                    "number": { "QFN-8": "NC-1" },
                    "name": "NC",
                    "class": "device_nc",
                    "note": "Internally unconnected.",
                    "functions": []
                },
                {
                    "row": "rsvd1",
                    "number": { "QFN-8": "4" },
                    "name": "RSVD",
                    "class": "reserved",
                    "note": "Leave open.",
                    "functions": []
                }
            ],
            "rules": []
        }"#;
        let doc: PinoutDocument = serde_json::from_str(valid_json)?;
        check_document(&doc, &PinoutAccept::All)?;

        // Grouped device_nc pin row must be refused.
        let mut grouped_nc = doc.clone();
        grouped_nc.pins[1].number.insert(
            "QFN-8".into(),
            crate::library::pinout::PinNumbers::Several(vec!["3".into(), "5".into()]),
        );
        let err = check_document(&grouped_nc, &PinoutAccept::All);
        assert!(
            matches!(&err, Err(Error::Invalid(msg)) if msg.contains("device_nc") && msg.contains("own row")),
            "expected grouped device_nc refusal, got: {err:?}"
        );

        // Grouped reserved pin row must be refused.
        let mut grouped_rsvd = doc.clone();
        grouped_rsvd.pins[2].number.insert(
            "QFN-8".into(),
            crate::library::pinout::PinNumbers::Several(vec!["4".into(), "6".into()]),
        );
        let err = check_document(&grouped_rsvd, &PinoutAccept::All);
        assert!(
            matches!(&err, Err(Error::Invalid(msg)) if msg.contains("reserved") && msg.contains("own row")),
            "expected grouped reserved refusal, got: {err:?}"
        );
        Ok(())
    }
}
