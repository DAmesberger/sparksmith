//! Purchasing completeness, the BOM and Resolve-parts groups (S2). All
//! derived from the instances, their Parts and `fields::satisfies`; nothing
//! here is stored.
use crate::diagnostics::{Finding, Result};
use crate::fields::{self, FieldValue, Requirement, ValueType};
use crate::ids::{
    ComponentRef, DefinitionId, DefinitionKind, DefinitionRef, FootprintRef, Id, PartRef,
};
use crate::instances;
use crate::library::bundle::Direction;
use crate::library::{Library, Origin};
use crate::model::{ComponentInstance, PhysicalChoice, Project};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_hub_contract::hash::bytes_hash;
use std::collections::BTreeMap;

/// Whether an instance names an exact orderable part that agrees with it.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PurchasingState {
    /// Generic: no Part is chosen yet.
    NoPart,
    /// A Part is chosen but a finding remains (component or binding
    /// mismatch, an unmet requirement, a stale Part revision).
    Unresolved,
    /// A Part is chosen and nothing disagrees with it.
    Resolved,
}

/// The purchasing part of `component.inspect`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct PurchasingReport {
    pub state: PurchasingState,
    pub part: Option<PartRef>,
    pub manufacturer: Option<String>,
    pub mpn: Option<String>,
    /// Why the state is not `resolved`; advisory, they block no stage.
    pub findings: Vec<Finding>,
}

/// Purchasing completeness of one instance.
pub fn purchasing(project: &Project, instance: &ComponentInstance) -> PurchasingReport {
    let Some(r) = instance.part else {
        return PurchasingReport {
            state: PurchasingState::NoPart,
            part: None,
            manufacturer: None,
            mpn: None,
            findings: Vec::new(),
        };
    };
    let part = project.library.part(r);
    let findings = instances::part_findings(&project.library, instance);
    PurchasingReport {
        state: if findings.is_empty() {
            PurchasingState::Resolved
        } else {
            PurchasingState::Unresolved
        },
        part: Some(r),
        manufacturer: part.map(|p| p.definition.manufacturer.clone()),
        mpn: part.map(|p| p.definition.mpn.clone()),
        findings,
    }
}

/// One effective value printed on a BOM line.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct BomValue {
    pub field: DefinitionId,
    pub label: String,
    pub text: String,
}

/// One BOM line: instances that buy the same thing. Resolved instances
/// group by Part; unresolved ones by component revision, footprint and
/// identical requirements, exactly as Resolve parts groups them.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct BomLine {
    pub component: ComponentRef,
    pub footprint: Option<FootprintRef>,
    pub part: Option<PartRef>,
    pub manufacturer: Option<String>,
    pub mpn: Option<String>,
    pub values: Vec<BomValue>,
    /// In designator order.
    pub designators: Vec<String>,
    pub instances: Vec<Id>,
    pub quantity: u32,
    /// The line has no Part, or its Part has a purchasing finding.
    pub unresolved: bool,
    pub state: PurchasingState,
    /// Fitted under the active assembly variant; a line of parts not
    /// fitted (do not populate) is listed but not bought.
    pub fitted: bool,
}

impl BomLine {
    /// Exact library/registry [`Origin`] of this line's [`PartRef`], when the
    /// part revision was imported from or promoted to a library source.
    pub fn part_origin(&self, project: &Project) -> Option<Origin> {
        let part = self.part?;
        definition_origin(
            &project.library,
            DefinitionRef {
                kind: DefinitionKind::Part,
                id: part.id,
                revision: part.revision,
            },
        )
    }

    /// Exact library/registry [`Origin`] of this line's [`ComponentRef`], when
    /// the component revision has a recorded origin.
    pub fn component_origin(&self, project: &Project) -> Option<Origin> {
        definition_origin(
            &project.library,
            DefinitionRef {
                kind: DefinitionKind::Component,
                id: self.component.id,
                revision: self.component.revision,
            },
        )
    }

    /// Exact library/registry [`Origin`] of this line's [`FootprintRef`], when
    /// the footprint revision has a recorded origin.
    pub fn footprint_origin(&self, project: &Project) -> Option<Origin> {
        let footprint = self.footprint?;
        definition_origin(
            &project.library,
            DefinitionRef {
                kind: DefinitionKind::Footprint,
                id: footprint.id,
                revision: footprint.revision,
            },
        )
    }

    /// Deterministic structured purchasing identity for this BOM line, derived
    /// from `(state, part/component/footprint identity, normalized requirements,
    /// fitted)` so Hub rollup never collapses distinct footprints, components,
    /// or requirements by display text alone.
    pub fn purchasing_key(&self, project: &Project) -> String {
        let part_origin = self.part_origin(project);
        let comp_origin = self.component_origin(project);
        let fp_origin = self.footprint_origin(project);

        let comp_name = project
            .library
            .component(self.component)
            .map(|c| c.meta.name.as_str())
            .unwrap_or("");
        let fp_name = self
            .footprint
            .and_then(|f| project.library.footprint(f))
            .map(|f| f.meta.name.as_str())
            .unwrap_or("");

        let comp_id = match comp_origin {
            Some(o) => format!(
                "origin:{}:{}:r{}:{}",
                o.library, o.lineage, o.revision.0, o.content_hash
            ),
            None => format!(
                "local:{}:{}:r{}",
                comp_name, self.component.id.0, self.component.revision.0
            ),
        };
        let fp_id = match (fp_origin, self.footprint) {
            (Some(o), _) => format!(
                "origin:{}:{}:r{}:{}",
                o.library, o.lineage, o.revision.0, o.content_hash
            ),
            (None, Some(f)) => format!("local:{fp_name}:{}:r{}", f.id.0, f.revision.0),
            (None, None) => "none".to_owned(),
        };
        let part_id = match (part_origin, self.part) {
            (Some(o), _) => format!(
                "origin:{}:{}:r{}:{}",
                o.library, o.lineage, o.revision.0, o.content_hash
            ),
            (None, Some(p)) => format!(
                "local:{}:r{}:{}:{}",
                p.id.0,
                p.revision.0,
                self.manufacturer.as_deref().unwrap_or(""),
                self.mpn.as_deref().unwrap_or("")
            ),
            (None, None) => "none".to_owned(),
        };
        let fit = if self.fitted { "1" } else { "0" };

        if self.state == PurchasingState::Resolved {
            let preimage = format!("v1\0resolved\0part={part_id}\0fp={fp_id}\0fitted={fit}");
            let digest = bytes_hash(preimage.as_bytes()).to_string();
            if let Some(o) = part_origin {
                let hash16 = digest.get(..16).unwrap_or(&digest);
                return format!(
                    "part:origin:{}:{}:r{}:fit={fit}:{hash16}",
                    o.library, o.lineage, o.revision.0
                );
            }
            let hash32 = digest.get(..32).unwrap_or(&digest);
            return format!(
                "part:local:fp={}:fit={fit}:{hash32}",
                slug_tag(fp_name, "none")
            );
        }

        let req_key = self
            .instances
            .first()
            .and_then(|id| project.instances.iter().find(|inst| inst.id == *id))
            .filter(|inst| !super::assembly(project, inst).fitted.substituted)
            .and_then(|inst| instances::requirements(&project.library, inst).ok())
            .map(|reqs| normalized_requirements_key(&reqs))
            .unwrap_or_else(|| {
                self.values
                    .iter()
                    .map(|v| format!("{}={}={}", v.field.0, v.label, v.text))
                    .collect::<Vec<_>>()
                    .join("\x1f")
            });
        let state_tag = match self.state {
            PurchasingState::NoPart => "no_part",
            PurchasingState::Unresolved => "unresolved",
            PurchasingState::Resolved => "resolved",
        };
        let preimage = format!(
            "v1\0{state_tag}\0comp={comp_id}\0fp={fp_id}\0part={part_id}\0req={req_key}\0fitted={fit}"
        );
        let digest = bytes_hash(preimage.as_bytes()).to_string();
        let hash32 = digest.get(..32).unwrap_or(&digest);
        format!(
            "generic:c={}:fp={}:fit={fit}:{hash32}",
            slug_tag(comp_name, "component"),
            slug_tag(fp_name, "none")
        )
    }
}

fn definition_origin(library: &Library, target: DefinitionRef) -> Option<Origin> {
    if let Some(record) = library
        .origins
        .iter()
        .find(|r| r.local == target && r.direction == Direction::Imported)
        .or_else(|| library.origins.iter().find(|r| r.local == target))
    {
        return Some(record.origin);
    }
    if target.kind == DefinitionKind::Part {
        let part_ref = PartRef::new(target.id, target.revision);
        return library
            .part(part_ref)
            .and_then(|p| p.definition.provenance.origin);
    }
    None
}

fn normalized_requirements_key(requirements: &[Requirement]) -> String {
    let normal: Vec<Requirement> = requirements
        .iter()
        .cloned()
        .map(|mut r| {
            if let FieldValue::Quantity { display_unit, .. } = &mut r.value {
                *display_unit = None;
            }
            r.label.clear();
            // Derived from the pinned Part's tolerance basis, not a
            // requirement of the instance.
            r.nominal = None;
            r
        })
        .collect();
    format!("{normal:?}")
}

fn slug_tag(raw: &str, fallback: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            prev_dash = false;
        } else if !prev_dash && out.len() < 23 {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 24 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        fallback.to_owned()
    } else {
        out
    }
}

/// `project.bom`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct BomReport {
    pub lines: Vec<BomLine>,
    /// Fitted lines with `unresolved`.
    pub unresolved: usize,
    /// The assembly variant the report follows; `None` is the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

/// The project BOM under the active assembly variant, lines in designator
/// order of their first instance. Each instance is listed with the Part the
/// variant fits; parts it does not fit group in lines of their own.
pub fn bom(project: &Project) -> Result<BomReport> {
    let rows: Vec<Row<'_>> = rows(project)?
        .into_iter()
        .map(|row| fitted_row(project, row))
        .collect::<Result<_>>()?;
    let mut lines: Vec<(String, Vec<&Row<'_>>)> = Vec::new();
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    for row in &rows {
        let key = match row.report.state {
            PurchasingState::Resolved => {
                format!("part {:?} {:?} {}", row.part, row.footprint, row.fitted)
            }
            _ => format!(
                "generic {:?} {:?} {:?} {} {}",
                row.component, row.footprint, row.part, row.key, row.fitted
            ),
        };
        group(&mut lines, &mut index, key, row);
    }
    let lines: Vec<BomLine> = lines
        .into_iter()
        .filter_map(|(_, members)| {
            let first = members.first()?;
            let state = members
                .iter()
                .map(|m| m.report.state)
                .find(|s| *s != PurchasingState::Resolved)
                .unwrap_or(PurchasingState::Resolved);
            Some(BomLine {
                component: first.component,
                footprint: first.footprint,
                part: first.part,
                manufacturer: first.report.manufacturer.clone(),
                mpn: first.report.mpn.clone(),
                values: first
                    .values
                    .clone()
                    .unwrap_or_else(|| values(&project.library, &first.requirements)),
                designators: members
                    .iter()
                    .map(|m| m.instance.designator.clone())
                    .collect(),
                instances: members.iter().map(|m| m.instance.id).collect(),
                quantity: u32::try_from(members.len()).unwrap_or(u32::MAX),
                unresolved: state != PurchasingState::Resolved,
                state,
                fitted: first.fitted,
            })
        })
        .collect();
    Ok(BomReport {
        unresolved: lines.iter().filter(|l| l.unresolved && l.fitted).count(),
        lines,
        variant: project.variants.active().map(|v| v.name.clone()),
    })
}

/// `row` as the active variant fits it ([`super::assembly`]): not fitted,
/// or another Part on the same footprint (listed by the Part and its rated
/// values).
fn fitted_row<'a>(project: &'a Project, mut row: Row<'a>) -> Result<Row<'a>> {
    let decision = super::assembly(project, row.instance);
    let fitted = decision.fitted;
    row.fitted = fitted.populated();
    if !fitted.substituted {
        return Ok(row);
    }
    let library = &project.library;
    let part = fitted.part.and_then(|r| library.part(r));
    row.component = fitted.component;
    row.part = fitted.part;
    row.footprint = fitted.footprint();
    row.requirements = Vec::new();
    row.key = String::new();
    row.values = Some(
        part.map(|p| spec_values(library, &p.definition.specs))
            .unwrap_or_default(),
    );
    row.report = decision.purchase;
    Ok(row)
}

/// A Part's rated values as BOM values.
fn spec_values(library: &Library, specs: &[fields::RatedSpec]) -> Vec<BomValue> {
    specs
        .iter()
        .filter_map(|spec| {
            let view = library.field_view(spec.field)?;
            Some(BomValue {
                field: spec.field.id,
                label: view.field.meta.name.clone(),
                text: fields::display(
                    &spec.value,
                    &view.field.definition.value_type,
                    view.kind_body(),
                ),
            })
        })
        .collect()
}

/// One instance with what grouping needs.
struct Row<'a> {
    instance: &'a ComponentInstance,
    /// The component revision and Part bought: the instance's own, or a
    /// variant's substitute ([`fitted_row`]).
    component: ComponentRef,
    part: Option<PartRef>,
    /// Fitted under the active variant.
    fitted: bool,
    /// The substitute's rated values, which replace the requirements.
    values: Option<Vec<BomValue>>,
    report: PurchasingReport,
    requirements: Vec<Requirement>,
    footprint: Option<FootprintRef>,
    /// The requirements with presentation and the Part-derived nominal
    /// removed, so equal values group together.
    key: String,
}

/// Every instance in designator order (prefix, then number, then text),
/// without parts kept off the BOM ([`instances::on_bom`]).
fn rows(project: &Project) -> Result<Vec<Row<'_>>> {
    let mut out = Vec::with_capacity(project.instances.len());
    for instance in &project.instances {
        if !instances::on_bom(&project.library, instance) {
            continue;
        }
        let resolved = instances::resolve(&project.library, instance)?;
        let requirements = instances::requirements(&project.library, instance)?;
        let key = normalized_requirements_key(&requirements);
        out.push(Row {
            instance,
            component: instance.component,
            part: instance.part,
            fitted: true,
            values: None,
            report: purchasing(project, instance),
            footprint: resolved
                .physical
                .map(|p| FootprintRef::new(p.footprint.id, p.footprint.revision)),
            key,
            requirements,
        });
    }
    out.sort_by(|a, b| {
        crate::instances::designator_key(&a.instance.designator)
            .cmp(&crate::instances::designator_key(&b.instance.designator))
            .then_with(|| a.instance.id.cmp(&b.instance.id))
    });
    Ok(out)
}

fn group<'a, 'b>(
    groups: &mut Vec<(String, Vec<&'b Row<'a>>)>,
    index: &mut BTreeMap<String, usize>,
    key: String,
    row: &'b Row<'a>,
) {
    match index.get(&key) {
        Some(&i) => {
            if let Some((_, members)) = groups.get_mut(i) {
                members.push(row);
            }
        }
        None => {
            index.insert(key.clone(), groups.len());
            groups.push((key, vec![row]));
        }
    }
}

/// The value type and quantity kind of a requirement, for formatting.
fn display(library: &Library, requirement: &Requirement) -> String {
    let kind = requirement
        .value_type
        .kind()
        .and_then(|k| library.quantity_kind(k))
        .map(|k| &k.definition);
    fields::display(&requirement.value, &requirement.value_type, kind)
}

fn values(library: &Library, requirements: &[Requirement]) -> Vec<BomValue> {
    requirements
        .iter()
        .map(|r| BomValue {
            field: r.field.id,
            label: r.label.clone(),
            text: display(library, r),
        })
        .collect()
}

/// Unresolved instances with identical requirements and footprint, which one
/// `instance.assign_part` can resolve together.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct ResolveGroup {
    pub component: ComponentRef,
    pub physical: Option<PhysicalChoice>,
    pub footprint: Option<FootprintRef>,
    /// Shared by every instance of the group.
    pub requirements: Vec<Requirement>,
    /// In designator order.
    pub instances: Vec<Id>,
    pub designators: Vec<String>,
    /// A `library.search` query that finds Parts for the group: `kind:part`,
    /// `implements:` the group's exact component revision, and the
    /// requirements as field predicates. Pre-fills the Place palette's
    /// Choose….
    pub query: String,
}

/// `library.resolve_groups`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct ResolveReport {
    pub groups: Vec<ResolveGroup>,
}

/// Resolve-parts groups, in designator order of their first instance:
/// instances without a Part, or whose Part has a purchasing finding,
/// grouped by component revision, physical choice and identical
/// requirements.
pub fn resolve_groups(project: &Project) -> Result<ResolveReport> {
    let rows = rows(project)?;
    let mut groups: Vec<(String, Vec<&Row<'_>>)> = Vec::new();
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    for row in rows
        .iter()
        .filter(|r| r.report.state != PurchasingState::Resolved)
    {
        let key = format!(
            "{:?} {:?} {}",
            row.instance.component, row.instance.physical, row.key
        );
        group(&mut groups, &mut index, key, row);
    }
    let groups = groups
        .into_iter()
        .filter_map(|(_, members)| {
            let first = members.first()?;
            Some(ResolveGroup {
                component: first.instance.component,
                physical: first.instance.physical,
                footprint: first.footprint,
                query: requirement_query(
                    &project.library,
                    first.instance.component,
                    &first.requirements,
                ),
                requirements: first.requirements.clone(),
                instances: members.iter().map(|m| m.instance.id).collect(),
                designators: members
                    .iter()
                    .map(|m| m.instance.designator.clone())
                    .collect(),
            })
        })
        .collect();
    Ok(ResolveReport { groups })
}

/// Reserved catalog filter keys. They mirror `catalog::RESERVED`, which this
/// module may not name; a catalog test keeps the two equal.
const RESERVED_KEYS: &[&str] = &[
    "pkg",
    "has",
    "missing",
    "src",
    "kind",
    "tag",
    "shelf",
    "mpn",
    "gen",
    "life",
    "pins",
    "pitch",
    "body",
    "implements",
];
/// Terms and bytes of one catalog query (`catalog::MAX_TERMS`, `MAX_QUERY`).
const QUERY_TERMS: usize = 16;
const QUERY_BYTES: usize = 512;

/// Case folding as the catalog query applies it.
fn fold(text: &str) -> String {
    text.to_lowercase().replace('\u{b5}', "\u{3bc}")
}

/// A `library.search` query for Parts of `component` meeting `requirements`:
/// `kind:part`, `implements:` the exact component revision (by identity, so
/// a component without fields never matches every Part) and one `key:value`
/// predicate per requirement whose field the query can name unambiguously
/// and whose value it can write as one token. On a Part, `key:value` means
/// the rated value meets the value (catalog search reads it through the
/// spec's meaning). A requirement that cannot be written is left out, so the
/// query may find more Parts than satisfy; assignment still checks every
/// requirement.
pub fn requirement_query(
    library: &Library,
    component: ComponentRef,
    requirements: &[Requirement],
) -> String {
    let mut query = format!(
        "kind:part implements:{}/{}",
        component.id.0, component.revision.0
    );
    let mut terms = 2;
    for requirement in requirements {
        let Some(predicate) = predicate(library, requirement) else {
            continue;
        };
        if terms >= QUERY_TERMS || query.len() + 1 + predicate.len() > QUERY_BYTES {
            break;
        }
        query.push(' ');
        query.push_str(&predicate);
        terms += 1;
    }
    query
}

/// A field name the query resolves to exactly this field lineage: not
/// reserved, not a unit of any field's quantity kind, then an exact name or
/// a unique name prefix, as the catalog's key rules read it.
fn key(library: &Library, field: DefinitionId) -> Option<String> {
    let latest: BTreeMap<DefinitionId, &str> = library
        .fields
        .iter()
        .filter(|f| {
            library.latest(f.id).is_some_and(|(_, r)| r == f.revision)
                && f.definition
                    .value_type
                    .kind()
                    .is_none_or(|k| library.quantity_kind(k).is_some())
        })
        .map(|f| (f.id, f.meta.name.as_str()))
        .collect();
    let name = latest.get(&field)?.trim();
    let mut candidates = vec![name];
    candidates.extend(name.split_whitespace().next().filter(|w| *w != name));
    candidates.into_iter().find_map(|key| {
        let safe = !key.is_empty()
            && !key
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || "<>=:\"".contains(c));
        let folded = fold(key);
        let unit = library.fields.iter().any(|f| {
            latest.contains_key(&f.id)
                && f.definition
                    .value_type
                    .kind()
                    .and_then(|k| library.quantity_kind(k))
                    .is_some_and(|k| k.definition.units.resolve(key).is_some())
        });
        if !safe || unit || RESERVED_KEYS.contains(&folded.as_str()) {
            return None;
        }
        let named = |exact: bool| -> Vec<DefinitionId> {
            latest
                .iter()
                .filter(|(_, n)| {
                    let n = fold(n.trim());
                    if exact {
                        n == folded
                    } else {
                        n.starts_with(&folded)
                    }
                })
                .map(|(id, _)| *id)
                .collect()
        };
        let exact = named(true);
        let found = if exact.is_empty() {
            named(false)
        } else {
            exact
        };
        (found == [field]).then(|| key.to_owned())
    })
}

fn predicate(library: &Library, requirement: &Requirement) -> Option<String> {
    let key = key(library, requirement.field.id)?;
    let value = match (&requirement.value_type, &requirement.value) {
        (ValueType::Enum { .. } | ValueType::Text { .. }, _) => display(library, requirement),
        (_, FieldValue::Integer(v)) => v.to_string(),
        (_, FieldValue::Boolean(v)) => v.to_string(),
        _ => display(library, requirement)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect(),
    };
    let writable = !value.is_empty()
        && !value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '"');
    writable.then(|| format!("{key}:{value}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::synthetic;
    use crate::fields::FieldOverride;
    use crate::ids::{ContentHash, LibraryId, Revision, SourceLineageId};
    use crate::library::bundle::{Direction, Origin, OriginRecord};
    use crate::model::{ComponentInstance, NewBoard, PhysicalChoice, Population};
    use std::collections::{BTreeMap, BTreeSet};

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    struct TestInstanceSpec<'a> {
        id: Id,
        designator: &'a str,
        component: ComponentRef,
        representation: DefinitionId,
        physical: Option<PhysicalChoice>,
        part: Option<PartRef>,
        properties: crate::fields::InstanceFields,
        population: Population,
    }

    fn test_instance(spec: TestInstanceSpec<'_>) -> ComponentInstance {
        ComponentInstance {
            ties: BTreeMap::new(),
            id: spec.id,
            component: spec.component,
            designator: spec.designator.into(),
            properties: spec.properties,
            representation: spec.representation,
            physical: spec.physical,
            unused_units: BTreeSet::new(),
            no_connect: BTreeSet::new(),
            functions: BTreeMap::new(),
            part: spec.part,
            pin_config: BTreeMap::new(),
            marking: crate::library::marking::InstanceMarking::default(),
            text_placements: BTreeMap::new(),
            board_only: false,
            population: spec.population,
            bom_excluded: false,
            placement_excluded: false,
            companion_of: None,
            alternates: Vec::new(),
        }
    }

    #[test]
    fn reserved_keys_mirror_the_catalog() {
        assert_eq!(super::RESERVED_KEYS, crate::catalog::RESERVED);
        assert_eq!(super::QUERY_TERMS, crate::catalog::MAX_TERMS);
        assert_eq!(super::QUERY_BYTES, crate::catalog::MAX_QUERY);
    }

    #[test]
    fn purchasing_key_distinguishes_equal_values_across_footprints_and_dnp() -> TestResult {
        let mut project = synthetic::project_with_parts(6, &NewBoard::fixture())?;
        // Find two resistor components with distinct footprints (0603 vs 0402) and identical 10 kΩ value.
        let comp_0603 = project
            .library
            .components
            .iter()
            .find(|c| c.meta.name.starts_with("EX-R0603"))
            .ok_or("missing EX-R0603 component")?
            .clone();
        let comp_0402 = project
            .library
            .components
            .iter()
            .find(|c| c.meta.name.starts_with("EX-R0402"))
            .ok_or("missing EX-R0402 component")?
            .clone();
        let bind_ref_0603 = comp_0603.definition.implementations[0];
        let bind_ref_0402 = comp_0402.definition.implementations[0];
        let bind_0603 = project
            .library
            .binding(bind_ref_0603)
            .ok_or("missing 0603 binding")?
            .clone();
        let bind_0402 = project
            .library
            .binding(bind_ref_0402)
            .ok_or("missing 0402 binding")?
            .clone();

        let res_field = comp_0603
            .definition
            .fields
            .first()
            .ok_or("missing resistance field")?
            .field
            .id;
        let ten_k = FieldValue::Quantity {
            si: crate::quantity::Decimal::from_f64(10_000.0)?,
            display_unit: None,
        };
        let mut props = BTreeMap::new();
        props.insert(res_field, FieldOverride::Assigned(ten_k));
        if let Some(tol_field) = comp_0603.definition.fields.get(1) {
            let one_pct = crate::quantity::Decimal::from_f64(0.01)?;
            props.insert(
                tol_field.field.id,
                FieldOverride::Assigned(FieldValue::Tolerance {
                    minus: one_pct,
                    plus: one_pct,
                }),
            );
        }

        let r1_id = project.allocate()?;
        let r2_id = project.allocate()?;
        let r3_id = project.allocate()?;
        project.instances.push(test_instance(TestInstanceSpec {
            id: r1_id,
            designator: "R1",
            component: ComponentRef::new(comp_0603.id, comp_0603.revision),
            representation: comp_0603.definition.representations[0].id,
            physical: Some(PhysicalChoice {
                binding: bind_ref_0603.id,
                footprint: bind_0603.definition.footprints[0].id,
            }),
            part: None,
            properties: props.clone(),
            population: Population::Populated,
        }));
        project.instances.push(test_instance(TestInstanceSpec {
            id: r2_id,
            designator: "R2",
            component: ComponentRef::new(comp_0402.id, comp_0402.revision),
            representation: comp_0402.definition.representations[0].id,
            physical: Some(PhysicalChoice {
                binding: bind_ref_0402.id,
                footprint: bind_0402.definition.footprints[0].id,
            }),
            part: None,
            properties: props.clone(),
            population: Population::Populated,
        }));
        project.instances.push(test_instance(TestInstanceSpec {
            id: r3_id,
            designator: "R3",
            component: ComponentRef::new(comp_0603.id, comp_0603.revision),
            representation: comp_0603.definition.representations[0].id,
            physical: Some(PhysicalChoice {
                binding: bind_ref_0603.id,
                footprint: bind_0603.definition.footprints[0].id,
            }),
            part: None,
            properties: props,
            population: Population::NotPopulated,
        }));

        let report = bom(&project)?;
        assert_eq!(report.lines.len(), 3);
        let line_r1 = report
            .lines
            .iter()
            .find(|l| l.designators == ["R1"])
            .ok_or("R1 line")?;
        let line_r2 = report
            .lines
            .iter()
            .find(|l| l.designators == ["R2"])
            .ok_or("R2 line")?;
        let line_r3 = report
            .lines
            .iter()
            .find(|l| l.designators == ["R3"])
            .ok_or("R3 line")?;

        // Both R1 and R2 display identical values ("10 kΩ", "±1%") with no MPN, yet have distinct footprints & purchasing_keys.
        assert_eq!(line_r1.values, line_r2.values);
        assert_eq!(line_r1.values[0].text, "10 kΩ");
        assert!(line_r1.mpn.is_none());
        assert!(line_r2.mpn.is_none());

        let k1 = line_r1.purchasing_key(&project);
        let k2 = line_r2.purchasing_key(&project);
        let k3 = line_r3.purchasing_key(&project);
        assert_ne!(k1, k2, "0603 and 0402 10k resistors must not collide");
        assert_ne!(k1, k3, "fitted and DNP 0603 10k resistors must not collide");
        assert!(k1.contains("fit=1") && k3.contains("fit=0"));
        assert!(k1.len() <= sparksmith_hub_contract::project::MAX_BOM_PURCHASING_KEY);
        assert!(k2.len() <= sparksmith_hub_contract::project::MAX_BOM_PURCHASING_KEY);
        assert!(k3.len() <= sparksmith_hub_contract::project::MAX_BOM_PURCHASING_KEY);
        Ok(())
    }

    #[test]
    fn part_origin_is_exposed_from_library_origins_and_encoded_in_purchasing_key() -> TestResult {
        let mut project = synthetic::project_with_parts(2, &NewBoard::fixture())?;
        let part = project.library.parts.first().ok_or("missing part")?.clone();
        let comp = project
            .library
            .component(part.definition.component)
            .ok_or("missing component")?
            .clone();
        let binding = project
            .library
            .binding(part.definition.binding)
            .ok_or("missing binding")?
            .clone();

        let origin = Origin {
            library: LibraryId(0x5eed),
            lineage: SourceLineageId(0xa008),
            revision: Revision(1),
            content_hash: ContentHash([0xab; 32]),
        };
        project.library.origins.push(OriginRecord {
            local: DefinitionRef {
                kind: DefinitionKind::Part,
                id: part.id,
                revision: part.revision,
            },
            origin,
            direction: Direction::Imported,
        });

        let r1_id = project.allocate()?;
        project.instances.push(test_instance(TestInstanceSpec {
            id: r1_id,
            designator: "R1",
            component: ComponentRef::new(comp.id, comp.revision),
            representation: comp.definition.representations[0].id,
            physical: Some(PhysicalChoice {
                binding: part.definition.binding.id,
                footprint: binding.definition.footprints[0].id,
            }),
            part: Some(PartRef::new(part.id, part.revision)),
            properties: BTreeMap::new(),
            population: Population::Populated,
        }));

        let report = bom(&project)?;
        assert_eq!(report.lines.len(), 1);
        let line = &report.lines[0];
        assert_eq!(line.state, PurchasingState::Resolved);
        assert_eq!(line.part_origin(&project), Some(origin));
        let key = line.purchasing_key(&project);
        assert!(
            key.starts_with(&format!(
                "part:origin:{}:{}:r1:fit=1:",
                origin.library, origin.lineage
            )),
            "expected origin-backed purchasing key, got: {key}"
        );
        assert!(key.len() <= sparksmith_hub_contract::project::MAX_BOM_PURCHASING_KEY);
        Ok(())
    }
}
