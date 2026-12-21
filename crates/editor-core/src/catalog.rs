//! The parts catalog: search entries derived from library data, the query
//! language, deterministic ranking and data-derived facets.
//!
//! Entries are derived, never stored. There is one entry per component
//! lineage and one per manufacturer Part lineage, each at its latest
//! published revision (plus, on request, lineages that exist only as
//! drafts), from the project snapshot and from each library folder the host
//! loaded ([`SourceCatalog`], tagged by [`Source`]). Nothing
//! here branches on a component category, field name or unit: filters come
//! from the field definitions and quantity kinds the data carries.
pub mod generic;
pub mod models;
pub mod package_norm;
pub mod preview;
mod query;
pub mod rank;
pub mod synthetic;

pub use query::{
    BODY_TOLERANCE_MM, Badge, CatalogQuery, FieldTest, MAX_QUERY, MAX_TERMS, Op,
    PITCH_TOLERANCE_MM, QueryError, RESERVED, SizeSystem, Term, Test, Vocabulary, VocabularyField,
    VocabularyKind, fold, parse, parse_query, term_spans,
};
pub use rank::{MatchChip, MatchChipKind};
mod shape;
pub mod words;
pub use shape::PackageShape;

use crate::diagnostics::FindingCode;
use crate::diagnostics::{Error, Result};
use crate::fields::{
    self, FieldSelection, FieldValue, RatedSpec, Requirement, SpecMeaning, ToleranceBasis,
    ValueType,
};
use crate::ids::{
    BindingRef, ComponentRef, ContentHash, DefinitionId, DefinitionKind, DefinitionRef,
    FootprintRef, LibraryId, PackageRef, PartRef, Revision, SourceLineageId, SymbolRef,
};
use crate::library::bundle::{Link, Origin, RevisionRecord, content_hash, local_library};
use crate::library::{ComponentDefinition, DefinitionMeta, Drafts, Library, PartDefinition};
use crate::model::Project;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
pub use sparksmith_hub_contract::publish::{AdvisorySeverity, EntryRef, RevisionAdvisory};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Results one search returns.
pub const MAX_RESULTS: usize = sparksmith_hub_contract::limits::MAX_SEARCH_ROWS;
/// Results returned when the caller gives no limit.
pub const DEFAULT_LIMIT: usize = sparksmith_hub_contract::limits::DEFAULT_SEARCH_ROWS;
/// Distinct values listed per facet.
pub const MAX_FACET_VALUES: usize = 12;
/// Entries one index holds.
pub const MAX_INDEX_ENTRIES: usize = 200_000;
/// Favourite and recent lineages a search context carries.
pub const MAX_CONTEXT: usize = 256;

/// Where an entry comes from.
#[derive(
    Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord,
)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    #[default]
    Project,
    /// A local library folder (S3), by its manifest identity.
    Library(LibraryId),
    /// An online registry's library (part-search §6, registry R0): its
    /// entries are searched by the registry with this same index and
    /// ranked after every local source. Placing one imports an exact
    /// snapshot, as a folder's does.
    Online(LibraryId),
}

impl Source {
    /// The library a folder or online entry comes from.
    pub fn library(self) -> Option<LibraryId> {
        match self {
            Self::Project => None,
            Self::Library(library) | Self::Online(library) => Some(library),
        }
    }
}

/// A lineage's identity across sources: how favourites and recents are
/// keyed (never by path or name), and what `CatalogEntry::key` returns.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub enum EntryKey {
    /// A lineage of the open project.
    Project { lineage: DefinitionId },
    /// A lineage of a library folder.
    Library {
        library: LibraryId,
        lineage: SourceLineageId,
    },
}

/// What one library folder offers the catalog (S3). io builds it with
/// [`source_catalog`] from the folder's records and caches it per source;
/// the host passes it in through [`CatalogContext::sources`]. Never
/// authoritative and never written into a project or folder.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SourceCatalog {
    pub library: LibraryId,
    pub name: String,
    /// Catalog-local `DefinitionId`s and the source lineages they stand
    /// for. Entry `lineage`s and every reference inside `fields` use them.
    pub lineages: Vec<Link>,
    /// One entry per component and Part lineage at its latest revision,
    /// with `source = Library(library)` and `source_lineage` set.
    pub entries: Vec<CatalogEntry>,
    /// The source's quantity kinds and fields in catalog-local ids: the
    /// vocabulary its entries' field predicates resolve against.
    pub fields: Library,
    /// Every record the folder holds, with its content hash: what
    /// update-available and modified-record findings compare against.
    pub revisions: Vec<SourceRecordInfo>,
    /// The Part entries' rated readings. [`EntryField::rated`] is never on
    /// the wire, so the catalog keeps them here (and its entries without
    /// them) to survive io's cache; [`Index::with_sources`] puts them back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ratings: Vec<EntryRating>,
}

/// One rated reading of a [`SourceCatalog`] entry field.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EntryRating {
    /// Index into `entries`.
    pub entry: usize,
    /// Index into that entry's `fields`.
    pub field: usize,
    pub reading: RatedReading,
}

/// One record a source holds.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct SourceRecordInfo {
    pub lineage: SourceLineageId,
    pub revision: Revision,
    pub kind: DefinitionKind,
    pub content_hash: ContentHash,
    /// Optional faulty-part advisory or yank notice attached to this revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisory: Option<RevisionAdvisory>,
}

/// Build a source's catalog from its revision records (pure; io calls it
/// off the UI thread and caches the result). Deterministic: the same
/// records in any order give an equal catalog, so a deleted index rebuilds
/// identically. Source lineages get catalog-local ids 1, 2, … in id order.
/// A record that does not resolve inside the source (a link to a lineage it
/// lacks, a repeated revision) gives no entry but is still listed in
/// `revisions` with its hash.
pub fn source_catalog(
    library: LibraryId,
    name: &str,
    records: &[RevisionRecord],
) -> Result<SourceCatalog> {
    if records.len() > MAX_INDEX_ENTRIES {
        return Err(Error::Limit(format!(
            "a library source holds at most {MAX_INDEX_ENTRIES} revision records"
        )));
    }
    let mut revisions = records
        .iter()
        .map(|r| {
            Ok(SourceRecordInfo {
                lineage: r.lineage,
                revision: r.revision,
                kind: r.kind,
                content_hash: content_hash(r)?,
                advisory: None,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    revisions.sort();
    let local = local_library(records)?;
    let source_of = |id: DefinitionId| {
        local
            .lineages
            .iter()
            .find(|l| l.local == id)
            .map(|l| l.lineage)
    };
    let held = &local.library;
    let implemented: BTreeSet<DefinitionId> = held
        .latest_parts()
        .iter()
        .map(|p| p.definition.component.id)
        .collect();
    let mut entries: Vec<CatalogEntry> = held
        .latest_components()
        .into_iter()
        .map(|c| {
            let mut entry = entry_of(
                CatalogLookup::published(held),
                c.id,
                Some(c.revision),
                &c.meta,
                &c.definition,
            );
            entry.badges.mpn = implemented.contains(&c.id);
            // The recipe its newest record carries (a generated part's).
            let recipe = source_of(c.id).and_then(|lineage| {
                records
                    .iter()
                    .filter(|r| r.lineage == lineage && r.kind == DefinitionKind::Component)
                    .max_by_key(|r| r.revision)
                    .and_then(|r| r.generated.as_ref())
            });
            entry.takes = unset_fields(&c.definition, &entry.fields);
            set_generated(&mut entry, recipe);
            entry
        })
        .collect();
    entries.extend(held.latest_parts().into_iter().map(|p| {
        let mut entry = part_entry(
            CatalogLookup::published(held),
            p.id,
            Some(p.revision),
            &p.meta,
            &p.definition,
        );
        // The recipe of the generated component the Part pins.
        let component = p.definition.component;
        entry.recipe = source_of(component.id).and_then(|lineage| {
            records
                .iter()
                .find(|r| {
                    r.lineage == lineage
                        && r.revision == component.revision
                        && r.kind == DefinitionKind::Component
                })
                .and_then(|r| r.generated.as_ref())
                .and_then(|g| {
                    crate::library::generated::recipe_hash(&g.generator, g.version, &g.params).ok()
                })
        });
        entry
    }));
    let mut ratings = Vec::new();
    for (index, entry) in entries.iter_mut().enumerate() {
        entry.source = Source::Library(library);
        entry.source_lineage = source_of(entry.lineage);
        for (field, value) in entry.fields.iter_mut().enumerate() {
            if let Some(reading) = value.rated.take() {
                ratings.push(EntryRating {
                    entry: index,
                    field,
                    reading,
                });
            }
        }
    }
    let fields = Library {
        quantity_kinds: held.quantity_kinds.clone(),
        fields: held.fields.clone(),
        ..Library::default()
    };
    Ok(SourceCatalog {
        library,
        name: name.to_owned(),
        lineages: local.lineages,
        entries,
        fields,
        revisions,
        ratings,
    })
}

/// A project lineage copied from a source that now holds a newer revision,
/// or whose recorded revision changed on disk.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct UpdateAvailable {
    /// The project's latest copy of the lineage.
    pub local: DefinitionRef,
    pub origin: Origin,
    /// The source's display name.
    pub source: String,
    /// The newest revision the source holds of `origin.lineage`.
    pub latest: Revision,
    /// Source revisions of `origin.lineage` the project copied whose record
    /// no longer hashes to the recorded `content_hash`, ascending (finding
    /// `library.source_modified`). Empty when every copied record matches.
    #[serde(default)]
    pub modified: Vec<Revision>,
    /// Optional revision advisory or yank notice on a copied revision
    /// (`library.advisory` / `library.yanked`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisory: Option<RevisionAdvisory>,
}

/// `library.updates_available`: every project lineage whose origin source
/// holds a newer revision or a modified record, in project lineage order
/// (then source order). A lineage's newest recorded origin in a library is
/// compared with the newest revision that source holds of its source
/// lineage; every recorded origin of the lineage is checked for a modified
/// record. A source the host did not load reports nothing.
pub fn updates_available(
    library: &Library,
    sources: &[Arc<SourceCatalog>],
) -> Result<Vec<UpdateAvailable>> {
    if sources.is_empty() || library.origins.is_empty() {
        return Ok(Vec::new());
    }
    let mut by_lineage: BTreeMap<(DefinitionId, LibraryId), Vec<&Origin>> = BTreeMap::new();
    for record in &library.origins {
        by_lineage
            .entry((record.local.id, record.origin.library))
            .or_default()
            .push(&record.origin);
    }
    let mut out = Vec::new();
    for ((lineage, source_id), origins) in by_lineage {
        let Some((kind, latest_local)) = library.latest(lineage) else {
            continue;
        };
        let Some(newest) = origins.iter().max_by_key(|o| o.revision).copied() else {
            continue;
        };
        for source in sources.iter().filter(|s| s.library == source_id) {
            let held: Vec<&SourceRecordInfo> = source
                .revisions
                .iter()
                .filter(|r| r.lineage == newest.lineage)
                .collect();
            let Some(latest) = held.iter().map(|r| r.revision).max() else {
                continue;
            };
            let mut modified: Vec<Revision> = origins
                .iter()
                .filter(|o| {
                    held.iter()
                        .any(|r| r.revision == o.revision && r.content_hash != o.content_hash)
                })
                .map(|o| o.revision)
                .collect();
            modified.sort();
            modified.dedup();
            // Pick the most severe advisory among any copied revision of this lineage
            // (yanked/error outranks warning), even when `latest == newest.revision`.
            let advisory = origins
                .iter()
                .filter_map(|o| {
                    held.iter()
                        .find(|r| r.revision == o.revision)
                        .and_then(|r| r.advisory.as_ref())
                })
                .max_by_key(|a| (a.is_yanked_or_error(), a.severity))
                .cloned();
            if latest > newest.revision || !modified.is_empty() || advisory.is_some() {
                out.push(UpdateAvailable {
                    local: DefinitionRef {
                        kind,
                        id: lineage,
                        revision: latest_local,
                    },
                    origin: *newest,
                    source: source.name.clone(),
                    latest,
                    modified,
                    advisory,
                });
            }
        }
    }
    Ok(out)
}

/// Advisory findings of [`updates_available`]: `library.yanked` /
/// `library.advisory` for faulty-part revision advisories,
/// `library.update_available` for a newer source revision, and
/// `library.source_modified` for a source record that no longer hashes to what
/// the project copied.
pub fn update_findings(
    library: &Library,
    updates: &[UpdateAvailable],
) -> Vec<crate::diagnostics::Finding> {
    use crate::diagnostics::{Finding, ObjectRef};
    let mut out = Vec::new();
    for update in updates {
        let objects = vec![ObjectRef::Definition {
            id: update.local.id,
        }];
        if let Some(advisory) = &update.advisory {
            let code = if advisory.is_yanked_or_error() {
                FindingCode::LibraryYanked
            } else {
                FindingCode::LibraryAdvisory
            };
            let fixed = advisory
                .fixed_in
                .map(|v| format!(" Fixed in {v}."))
                .unwrap_or_default();
            out.push(Finding::new(
                code,
                format!(
                    "{} ({} from ‘{}’): {}{fixed}",
                    library.describe_lineage(update.local.kind, update.local.id),
                    update.origin.revision,
                    update.source,
                    advisory.message.trim(),
                ),
                objects.clone(),
            ));
        }
        if update.latest > update.origin.revision {
            out.push(Finding::new(
                FindingCode::LibraryUpdateAvailable,
                format!(
                    "‘{}’ holds {} of {}; the project copied {}.",
                    update.source,
                    update.latest,
                    library.describe_lineage(update.local.kind, update.local.id),
                    update.origin.revision
                ),
                objects.clone(),
            ));
        }
        if !update.modified.is_empty() {
            let revisions: Vec<String> = update.modified.iter().map(Revision::to_string).collect();
            out.push(Finding::new(
                FindingCode::LibrarySourceModified,
                format!(
                    "{} of {} in ‘{}’ changed after the project copied it; the project keeps its copy.",
                    revisions.join(", "),
                    library.describe_lineage(update.local.kind, update.local.id),
                    update.source
                ),
                objects,
            ));
        }
    }
    out
}

/// Where a folder field's catalog-local id lands in a merged index: the
/// project lineage that copied it, else an index-local id above every
/// project id (`SOURCE_FIELD_BASE` + source index × 2³² + local id).
const SOURCE_FIELD_BASE: u64 = 1 << 62;

fn merged_field_id(
    project: &Library,
    source: &SourceCatalog,
    index: usize,
    local: DefinitionId,
) -> Option<DefinitionId> {
    let lineage = source
        .lineages
        .iter()
        .find(|l| l.local == local)
        .map(|l| l.lineage)?;
    if let Some(id) = crate::library::import::project_lineage(project, source.library, lineage) {
        return Some(id);
    }
    let index = u64::try_from(index).ok()?;
    let id = SOURCE_FIELD_BASE
        .checked_add(index.checked_mul(1 << 32)?)?
        .checked_add(local.0)?;
    Some(DefinitionId(id))
}

/// Separate completeness and smart-part capability badges. There is no single "complete" flag.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct Badges {
    /// A listed symbol revision resolves.
    pub symbol: bool,
    /// A listed binding resolves with at least one footprint.
    pub footprint: bool,
    /// A bound package has a valid envelope, the native 3D model.
    pub model: bool,
    /// A manufacturer part number: the entry is a Part, or a component that
    /// a published Part implements.
    pub mpn: bool,
    /// The component defines electrical or mechanical terminals (pinout metadata).
    #[serde(default)]
    pub pinout: bool,
    /// The entry links datasheet reference layout blocks / blueprints.
    #[serde(default)]
    pub blueprint: bool,
    /// The component attaches sandboxed pin rules.
    #[serde(default)]
    pub pin_rules: bool,
    /// A linked package declares first-class mating ports.
    #[serde(default)]
    pub mating_ports: bool,
    /// The component attaches a SPICE simulation model.
    #[serde(default)]
    pub spice: bool,
    /// The component attaches a digital or HDL simulation model (`digital`, `verilog_ams`, `verilog`, `vhdl`).
    #[serde(default)]
    pub digital_sim: bool,
    /// The component attaches an IBIS simulation model.
    #[serde(default)]
    pub ibis: bool,
    /// The component attaches a Touchstone S-parameter simulation model.
    #[serde(default)]
    pub touchstone: bool,
    /// The component defines thermal ratings.
    #[serde(default)]
    pub thermal: bool,
}

impl Badges {
    pub fn get(&self, badge: Badge) -> bool {
        match badge {
            Badge::Symbol => self.symbol,
            Badge::Footprint => self.footprint,
            Badge::Model => self.model,
            Badge::Mpn => self.mpn,
            Badge::Pinout => self.pinout,
            Badge::Blueprint => self.blueprint,
            Badge::PinRules => self.pin_rules,
            Badge::MatingPorts => self.mating_ports,
            Badge::Spice => self.spice,
            Badge::DigitalSim => self.digital_sim,
            Badge::Ibis => self.ibis,
            Badge::Touchstone => self.touchstone,
            Badge::Thermal => self.thermal,
        }
    }
}

fn populate_component_badges(badges: &mut Badges, component: &ComponentDefinition) {
    badges.pinout = !component.terminals.is_empty();
    badges.pin_rules = !component.pin_rules.is_empty();
    badges.spice = component
        .sim_models
        .iter()
        .any(|m| m.kind == crate::library::SimModelKind::Spice);
    badges.digital_sim = component.sim_models.iter().any(|m| m.kind.is_digital());
    badges.ibis = component
        .sim_models
        .iter()
        .any(|m| m.kind == crate::library::SimModelKind::Ibis);
    badges.touchstone = component
        .sim_models
        .iter()
        .any(|m| m.kind == crate::library::SimModelKind::Touchstone);
    badges.thermal = component.thermal.is_some();
}

/// One effective field value of an entry: the component default, else the
/// field default.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct EntryField {
    /// The field lineage.
    pub field: DefinitionId,
    pub label: String,
    pub value: FieldValue,
    /// The value formatted in core.
    pub text: String,
    /// Whether the component shows this field on its symbol: a key value.
    pub shown: bool,
    /// On a Part entry, how the rated value meets a requirement. A field
    /// predicate with `:` or a bare value then means "meets": a minimum
    /// rating of 25 V meets `16V`, a maximum tolerance of ±0.5 % meets
    /// `±1%`. Explicit comparisons keep their literal meaning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meaning: Option<SpecMeaning>,
    /// On a Part entry, what `fields::satisfies` needs to compare the rated
    /// value with a query predicate.
    #[serde(skip)]
    pub rated: Option<RatedReading>,
}

/// A Part's rated value as `fields::satisfies` reads it.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct RatedReading {
    pub spec: RatedSpec,
    /// The value type of the spec's own field revision.
    pub value_type: ValueType,
    /// For a tolerance: the Part's one rated quantity in the absolute
    /// basis's quantity kind, the nominal a cross-basis comparison needs.
    pub nominal: Option<f64>,
}

/// One searchable lineage.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct CatalogEntry {
    pub source: Source,
    pub kind: DefinitionKind,
    pub lineage: DefinitionId,
    /// The latest published revision; `None` for a lineage that exists only
    /// as a draft and cannot be placed yet.
    pub revision: Option<Revision>,
    pub name: String,
    pub description: String,
    /// The lineage has unpublished draft changes.
    pub draft: bool,
    pub fields: Vec<EntryField>,
    /// Package names, as text labels only.
    pub packages: Vec<String>,
    pub badges: Badges,
    /// Instances in the project that pin any revision of this lineage.
    pub used: usize,
    /// A Part entry's manufacturer, as the user wrote it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    /// A Part entry's complete manufacturer part number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mpn: Option<String>,
    /// A Part entry's pinned generic component revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub implements: Option<ComponentRef>,
    /// A folder entry's own lineage identity; `lineage` is then
    /// catalog-local (see [`SourceCatalog::lineages`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_lineage: Option<SourceLineageId>,
    /// A project entry copied from a source that has a newer revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<UpdateAvailable>,
    /// A project entry imported from (or promoted to) a library source: the
    /// origin of its newest copied revision. Favourites and recents of the
    /// entry are kept under this library identity (see [`Self::user_key`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
    /// The shapes of the entry's packages (lead count, pitch, body), in
    /// `packages` order: what the `pins:`, `pitch:` and `body:` filters
    /// test.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shapes: Vec<PackageShape>,
    /// The generator that made the part, its generic family and preset:
    /// what `gen:` tests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated: Option<EntryGenerator>,
    /// The fields of a generic family's part that each placed part sets
    /// (a chip resistor's resistance): a value of one of them matches, as
    /// the part takes any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub takes: Vec<DefinitionId>,
    /// On a folder Part whose component a generator made, the hash of that
    /// recipe ([`crate::library::generated::recipe_hash`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe: Option<ContentHash>,
    /// On a folder Part, the project's component revisions the generator
    /// made from the same recipe: importing the Part pins them, so
    /// `implements:` lists it for those components.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fits: Vec<ComponentRef>,
    /// Optional datasheet reference layout blocks attached to this part.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reference_blocks: Vec<EntryRef>,
    /// Optional faulty-part advisory or yank notice on this entry's latest revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisory: Option<RevisionAdvisory>,
}

/// How a generator made an entry's part.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EntryGenerator {
    /// The generator's id (`chip`, `header`).
    pub generator: String,
    /// The generic family its parameters read as (`resistor`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    /// The preset its parameters started from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
}

impl EntryGenerator {
    fn of(recipe: &crate::library::bundle::GeneratedRecipe) -> Self {
        Self {
            generator: recipe.generator.clone(),
            family: recipe.family.clone(),
            preset: recipe.preset.clone(),
        }
    }
}

/// Set an entry's generator from `recipe`, and keep the fields it takes
/// only for a generic family's part.
fn set_generated(
    entry: &mut CatalogEntry,
    recipe: Option<&crate::library::bundle::GeneratedRecipe>,
) {
    entry.generated = recipe.map(EntryGenerator::of);
    if entry.generated.as_ref().is_none_or(|g| g.family.is_none()) {
        entry.takes.clear();
    }
}

impl CatalogEntry {
    /// The identity a per-user favourite or recent keeps: a folder entry's
    /// own key, a project entry's library origin, and `None` for a
    /// project-only entry, whose lineage id means something else in every
    /// other project.
    pub fn user_key(&self) -> Option<EntryKey> {
        match (self.source, self.origin) {
            (Source::Library(_) | Source::Online(_), _) => Some(self.key()),
            (Source::Project, Some(origin)) => Some(EntryKey::Library {
                library: origin.library,
                lineage: origin.lineage,
            }),
            (Source::Project, None) => None,
        }
    }
    /// Whether `keys` names this entry, by its own key or its origin's.
    pub fn named_by(&self, keys: &BTreeSet<EntryKey>) -> bool {
        keys.contains(&self.key()) || self.user_key().is_some_and(|k| keys.contains(&k))
    }
    /// The lineage's identity across sources.
    pub fn key(&self) -> EntryKey {
        match (self.source.library(), self.source_lineage) {
            (Some(library), Some(lineage)) => EntryKey::Library { library, lineage },
            _ => EntryKey::Project {
                lineage: self.lineage,
            },
        }
    }
    /// The placeable exact revision of a project component entry; `None`
    /// for a Part or a folder entry (place those with `library.place_from`).
    pub fn component(&self) -> Option<ComponentRef> {
        (self.kind == DefinitionKind::Component && self.source == Source::Project)
            .then_some(self.revision)
            .flatten()
            .map(|r| ComponentRef::new(self.lineage, r))
    }
    /// The assignable exact revision of a Part entry.
    pub fn part(&self) -> Option<PartRef> {
        (self.kind == DefinitionKind::Part && self.source == Source::Project)
            .then_some(self.revision)
            .flatten()
            .map(|r| PartRef::new(self.lineage, r))
    }
    /// Shown field values, then the first package: what a result row lists.
    pub fn key_values(&self) -> Vec<&str> {
        let mut out: Vec<&str> = self
            .fields
            .iter()
            .filter(|f| f.shown)
            .chain(self.fields.iter().filter(|f| !f.shown))
            .map(|f| f.text.as_str())
            .collect();
        out.extend(self.packages.first().map(String::as_str));
        out
    }
}

/// Read definitions from the published library, falling back to pending drafts
/// when indexing project entries that reference unpublished draft revisions.
#[derive(Clone, Copy)]
struct CatalogLookup<'a> {
    library: &'a Library,
    drafts: Option<&'a Drafts>,
}

struct ResolvedField<'a> {
    meta: &'a DefinitionMeta,
    definition: &'a crate::fields::FieldDefinition,
    kind: Option<&'a crate::fields::QuantityKind>,
}

impl<'a> CatalogLookup<'a> {
    fn published(library: &'a Library) -> Self {
        Self {
            library,
            drafts: None,
        }
    }

    fn with_drafts(library: &'a Library, drafts: &'a Drafts) -> Self {
        Self {
            library,
            drafts: Some(drafts),
        }
    }

    fn pending_draft(
        &self,
        id: DefinitionId,
        revision: Revision,
    ) -> Option<&'a crate::library::Draft> {
        self.drafts?
            .get(id)
            .filter(|draft| draft.pending() == Some(revision))
    }

    fn component(&self, r: ComponentRef) -> Option<&'a ComponentDefinition> {
        if let Some(published) = self.library.component(r) {
            return Some(&published.definition);
        }
        match &self.pending_draft(r.id, r.revision)?.definition {
            crate::library::Definition::Component(component) => Some(component),
            _ => None,
        }
    }

    fn symbol(&self, r: SymbolRef) -> Option<&'a crate::library::SymbolDefinition> {
        if let Some(published) = self.library.symbol(r) {
            return Some(&published.definition);
        }
        match &self.pending_draft(r.id, r.revision)?.definition {
            crate::library::Definition::Symbol(symbol) => Some(symbol),
            _ => None,
        }
    }

    fn binding(&self, r: BindingRef) -> Option<&'a crate::library::BindingDefinition> {
        if let Some(published) = self.library.binding(r) {
            return Some(&published.definition);
        }
        match &self.pending_draft(r.id, r.revision)?.definition {
            crate::library::Definition::Binding(binding) => Some(binding),
            _ => None,
        }
    }

    fn package(
        &self,
        r: PackageRef,
    ) -> Option<(&'a DefinitionMeta, &'a crate::library::PackageDefinition)> {
        if let Some(published) = self.library.package(r) {
            return Some((&published.meta, &published.definition));
        }
        let draft = self.pending_draft(r.id, r.revision)?;
        match &draft.definition {
            crate::library::Definition::Package(package) => Some((&draft.meta, package)),
            _ => None,
        }
    }

    fn package_generated(
        &self,
        r: PackageRef,
    ) -> Option<&'a crate::library::generated::GeneratedPart> {
        let exact = DefinitionRef {
            kind: DefinitionKind::Package,
            id: r.id,
            revision: r.revision,
        };
        if let Some(found) = self
            .library
            .generated
            .iter()
            .find(|g| g.expansion.contains(&exact))
        {
            return Some(found);
        }
        // Draft revisions edited from a generated package keep the same package
        // lineage id even though their pending revision is newer than the
        // recorded expansion revision.
        self.library
            .generated
            .iter()
            .filter(|g| {
                g.expansion
                    .iter()
                    .any(|e| e.kind == DefinitionKind::Package && e.id == r.id)
            })
            .max_by_key(|g| (g.from.version, g.root.revision))
    }

    fn footprint(&self, r: FootprintRef) -> Option<&'a crate::library::FootprintDefinition> {
        if let Some(published) = self.library.footprint(r) {
            return Some(&published.definition);
        }
        match &self.pending_draft(r.id, r.revision)?.definition {
            crate::library::Definition::Footprint(footprint) => Some(footprint),
            _ => None,
        }
    }

    fn quantity_kind(
        &self,
        r: crate::ids::QuantityKindRef,
    ) -> Option<&'a crate::fields::QuantityKind> {
        if let Some(published) = self.library.quantity_kind(r) {
            return Some(&published.definition);
        }
        match &self.pending_draft(r.id, r.revision)?.definition {
            crate::library::Definition::QuantityKind(kind) => Some(kind),
            _ => None,
        }
    }

    fn field(&self, r: crate::ids::FieldRef) -> Option<ResolvedField<'a>> {
        if let Some(view) = self.library.field_view(r) {
            return Some(ResolvedField {
                meta: &view.field.meta,
                definition: &view.field.definition,
                kind: view.kind.map(|k| &k.definition),
            });
        }
        let draft = self.pending_draft(r.id, r.revision)?;
        let crate::library::Definition::Field(definition) = &draft.definition else {
            return None;
        };
        let kind = match definition.value_type.kind() {
            Some(k) => Some(self.quantity_kind(k)?),
            None => None,
        };
        Some(ResolvedField {
            meta: &draft.meta,
            definition,
            kind,
        })
    }
}

/// Extract the preset name from a generator provenance sentence:
/// `"… from the preset ‘SOT-666’ (…)"` -> `Some("SOT-666")`.
fn preset_from_provenance(provenance: &str) -> Option<&str> {
    let marker = "from the preset \u{2018}";
    let start = provenance.find(marker)? + marker.len();
    let rest = provenance.get(start..)?;
    let end = rest.find('\u{2019}')?;
    let name = rest.get(..end)?.trim();
    (!name.is_empty()).then_some(name)
}

/// Derive a conventional package code (e.g. `"QFN-56"`, `"DFN-8"`, `"DIP-18"`,
/// `"PLCC-4"`, `"QFP-48"`) from a generated part's recorded parameters when no
/// preset name already carries it.
fn derived_generator_package_code(
    from: &crate::library::generated::GeneratedFrom,
) -> Option<String> {
    use crate::library::generated::ParamValue;
    let int_param = |k: &str| match from.params.get(k) {
        Some(ParamValue::Int(v)) if *v >= 0 => Some(*v),
        _ => None,
    };
    let text_param = |k: &str| match from.params.get(k) {
        Some(ParamValue::Text(s)) => Some(s.as_str()),
        _ => None,
    };
    match from.generator.as_str() {
        "no-lead" => {
            let n = int_param("terminals")?;
            let four = text_param("sides") == Some("four");
            let m = if four {
                int_param("terminals_short").filter(|&v| v > 0).unwrap_or(n)
            } else {
                0
            };
            let leads = 2_i64.checked_mul(n.checked_add(m)?)?;
            if leads <= 0 {
                return None;
            }
            let family = match text_param("construction") {
                Some("lga") => "LGA",
                _ if four => "QFN",
                _ => "DFN",
            };
            Some(format!("{family}-{leads}"))
        }
        "tabbed" => match text_param("construction") {
            Some("led_plcc") => {
                let leads = int_param("leads_s")?.checked_add(int_param("leads_n")?)?;
                (leads > 0).then(|| format!("PLCC-{leads}"))
            }
            _ => None,
        },
        "tht" => match text_param("form").or_else(|| text_param("body")) {
            Some("dip") => {
                let pins = int_param("pins")
                    .or_else(|| int_param("leads").and_then(|n| n.checked_mul(2)))?;
                (pins > 0).then(|| format!("DIP-{pins}"))
            }
            _ => None,
        },
        "gull-wing" => {
            if text_param("sides") == Some("four") {
                let n = int_param("leads")?;
                let m = int_param("leads_short").filter(|&v| v > 0).unwrap_or(n);
                let leads = 2_i64.checked_mul(n.checked_add(m)?)?;
                (leads > 0).then(|| format!("QFP-{leads}"))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn push_package_label_if_new(packages: &mut Vec<String>, candidate: &str) {
    let trimmed = candidate.trim();
    if trimmed.is_empty() {
        return;
    }
    if packages.iter().any(|existing| existing == trimmed) {
        return;
    }
    if package_norm::match_entry(packages, &[], trimmed).is_some() {
        return;
    }
    packages.push(trimmed.to_owned());
}

/// Index a package's primary name plus any conventional package family/code
/// labels carried by its generator preset, generator parameters, provenance, or
/// description (when not already covered by an existing label).
fn append_package_labels(
    packages: &mut Vec<String>,
    lookup: CatalogLookup<'_>,
    pkg_ref: PackageRef,
    pkg_meta: &DefinitionMeta,
) {
    let name = pkg_meta.name.trim();
    if !name.is_empty() && !packages.iter().any(|p| p == name) {
        packages.push(name.to_owned());
    }
    let generated = lookup.package_generated(pkg_ref);
    if let Some(preset) = generated
        .and_then(|g| g.from.preset.as_deref())
        .or_else(|| preset_from_provenance(&pkg_meta.provenance))
    {
        push_package_label_if_new(packages, preset);
    }
    if let Some(code) = generated.and_then(|g| derived_generator_package_code(&g.from)) {
        push_package_label_if_new(packages, &code);
    }
    for code in package_norm::extract_declared_package_codes(&pkg_meta.description) {
        push_package_label_if_new(packages, &code);
    }
    // Fall back to scraping free-text package codes from the description ONLY
    // when structured sources (name, preset, generator params, or explicit
    // `"Package code:"` lines) did not already establish a recognized package
    // family — preventing generic generator headlines like `"SO-10 ..."` or
    // `"SO-24 ..."` from polluting specific MSOP-10 / VSSOP-10 / TSSOP-24 parts.
    let has_structured_family = packages
        .iter()
        .any(|label| !package_norm::extract_codes(label).is_empty());
    if !has_structured_family {
        for code in package_norm::extract_codes(&pkg_meta.description) {
            push_package_label_if_new(packages, &code);
        }
    }
}

/// Build the entry of one component body. `meta` names it.
fn entry_of(
    lookup: CatalogLookup<'_>,
    lineage: DefinitionId,
    revision: Option<Revision>,
    meta: &DefinitionMeta,
    component: &ComponentDefinition,
) -> CatalogEntry {
    let fields: Vec<EntryField> = component
        .fields
        .iter()
        .filter_map(|selection| entry_field(lookup, selection))
        .collect();
    let takes = unset_fields(component, &fields);
    let mut packages = Vec::new();
    let mut shapes = Vec::new();
    let mut badges = Badges {
        symbol: component
            .representations
            .iter()
            .any(|s| lookup.symbol(*s).is_some()),
        ..Badges::default()
    };
    populate_component_badges(&mut badges, component);
    for binding in component
        .implementations
        .iter()
        .filter_map(|b| lookup.binding(*b))
    {
        if binding
            .footprints
            .iter()
            .any(|f| lookup.footprint(*f).is_some())
        {
            badges.footprint = true;
        }
        if let Some((pkg_meta, package)) = lookup.package(binding.package) {
            badges.model |= package.envelope_valid();
            badges.mating_ports |= !package.ports.is_empty();
            append_package_labels(&mut packages, lookup, binding.package, pkg_meta);
            if let Some(shape) = PackageShape::of(package)
                && !shapes.contains(&shape)
            {
                shapes.push(shape);
            }
        }
    }
    let mut entry = CatalogEntry {
        source: Source::Project,
        kind: DefinitionKind::Component,
        lineage,
        revision,
        name: meta.name.clone(),
        description: meta.description.clone(),
        draft: false,
        fields,
        packages,
        badges,
        used: 0,
        manufacturer: None,
        mpn: None,
        implements: None,
        source_lineage: None,
        update: None,
        origin: None,
        shapes,
        generated: None,
        takes,
        recipe: None,
        fits: Vec::new(),
        reference_blocks: Vec::new(),
        advisory: None,
    };
    let recipe = revision.and_then(|revision| {
        crate::library::generated::recipe(
            lookup.library,
            DefinitionRef {
                kind: DefinitionKind::Component,
                id: lineage,
                revision,
            },
        )
    });
    set_generated(&mut entry, recipe.as_ref());
    entry
}

/// The fields `component` selects with no value, which each placed part
/// sets on its own (kept only for a generic family's part,
/// [`set_generated`]).
fn unset_fields(component: &ComponentDefinition, valued: &[EntryField]) -> Vec<DefinitionId> {
    component
        .fields
        .iter()
        .map(|s| s.field.id)
        .filter(|id| !valued.iter().any(|f| f.field == *id))
        .collect()
}

/// Build the entry of one Part body: its rated values as fields, badges
/// and packages from the pinned component and binding.
fn part_entry(
    lookup: CatalogLookup<'_>,
    lineage: DefinitionId,
    revision: Option<Revision>,
    meta: &DefinitionMeta,
    part: &PartDefinition,
) -> CatalogEntry {
    let component = lookup.component(part.component);
    let fields = part
        .specs
        .iter()
        .filter_map(|spec| {
            let view = lookup.field(spec.field)?;
            let value_type = view.definition.value_type.clone();
            Some(EntryField {
                field: spec.field.id,
                label: view.meta.name.clone(),
                text: fields::display(&spec.value, &value_type, view.kind),
                value: spec.value.clone(),
                shown: component
                    .and_then(|c| c.field(spec.field.id))
                    .is_some_and(|s| s.show_on_symbol),
                meaning: Some(spec.meaning),
                rated: Some(RatedReading {
                    nominal: rated_nominal(lookup, part, spec, &value_type),
                    spec: spec.clone(),
                    value_type,
                }),
            })
        })
        .collect();
    let mut badges = Badges {
        symbol: component.is_some_and(|c| {
            c.representations
                .iter()
                .any(|s| lookup.symbol(*s).is_some())
        }),
        mpn: true,
        ..Badges::default()
    };
    if let Some(component) = component {
        populate_component_badges(&mut badges, component);
    }
    let mut packages = Vec::new();
    let mut shapes = Vec::new();
    if let Some(binding) = lookup.binding(part.binding) {
        badges.footprint = binding
            .footprints
            .iter()
            .any(|f| lookup.footprint(*f).is_some());
        if let Some((pkg_meta, package)) = lookup.package(binding.package) {
            badges.model = package.envelope_valid();
            badges.mating_ports = !package.ports.is_empty();
            append_package_labels(&mut packages, lookup, binding.package, pkg_meta);
            shapes.extend(PackageShape::of(package));
        }
    }
    CatalogEntry {
        source: Source::Project,
        kind: DefinitionKind::Part,
        lineage,
        revision,
        name: meta.name.clone(),
        description: meta.description.clone(),
        draft: false,
        fields,
        packages,
        badges,
        used: 0,
        manufacturer: Some(part.manufacturer.clone()),
        mpn: Some(part.mpn.clone()),
        implements: Some(part.component),
        source_lineage: None,
        update: None,
        origin: None,
        shapes,
        generated: None,
        takes: Vec::new(),
        recipe: None,
        fits: Vec::new(),
        reference_blocks: Vec::new(),
        advisory: None,
    }
}

fn entry_field(lookup: CatalogLookup<'_>, selection: &FieldSelection) -> Option<EntryField> {
    let view = lookup.field(selection.field)?;
    let value = selection
        .default
        .clone()
        .or_else(|| view.definition.default.clone())?;
    Some(EntryField {
        field: selection.field.id,
        label: view.meta.name.clone(),
        text: fields::display(&value, &view.definition.value_type, view.kind),
        value,
        shown: selection.show_on_symbol,
        meaning: None,
        rated: None,
    })
}

/// The nominal a rated tolerance applies to: the Part's one rated quantity
/// measured in the absolute basis's quantity kind (the spec's own basis or
/// that of the field's latest revision).
fn rated_nominal(
    lookup: CatalogLookup<'_>,
    part: &PartDefinition,
    spec: &RatedSpec,
    value_type: &ValueType,
) -> Option<f64> {
    let absolute = |t: &ValueType| match t {
        ValueType::Tolerance {
            basis: ToleranceBasis::Absolute { kind },
        } => Some(kind.id),
        _ => None,
    };
    let latest = lookup
        .library
        .latest(spec.field.id)
        .and_then(|(_, revision)| {
            lookup.field(crate::ids::FieldRef::new(spec.field.id, revision))
        })
        .and_then(|v| absolute(&v.definition.value_type));
    let kind = absolute(value_type).or(latest)?;
    let mut measured = part.specs.iter().filter_map(|s| {
        let view = lookup.field(s.field)?;
        match (&view.definition.value_type, &s.value) {
            (ValueType::Quantity { kind: k, .. }, FieldValue::Quantity { si, .. })
                if k.id == kind && s.meaning == SpecMeaning::ExactNominal =>
            {
                Some(si.to_f64())
            }
            _ => None,
        }
    });
    match (measured.next(), measured.next()) {
        (Some(si), None) => Some(si),
        _ => None,
    }
}

/// Whether lineage `id` has unpublished draft changes: a draft that
/// differs from its base revision, or has none. A draft kept open after
/// publishing equals its base and is no change.
fn unpublished(library: &Library, drafts: &Drafts, id: DefinitionId) -> bool {
    drafts.get(id).is_some_and(|draft| {
        let Some(revision) = draft.base else {
            return true;
        };
        library
            .definition(DefinitionRef {
                kind: draft.definition.kind(),
                id,
                revision,
            })
            .is_none_or(|(meta, definition)| meta != draft.meta || definition != draft.definition)
    })
}

/// Every component lineage of the project, then every Part lineage:
/// published lineages at their latest revision, then draft-only lineages,
/// each in lineage order.
pub fn entries(project: &Project, drafts: &Drafts) -> Vec<CatalogEntry> {
    let library = &project.library;
    let mut used: BTreeMap<DefinitionId, usize> = BTreeMap::new();
    for instance in &project.instances {
        *used.entry(instance.component.id).or_default() += 1;
        if let Some(part) = instance.part {
            *used.entry(part.id).or_default() += 1;
        }
    }
    let latest_parts = library.latest_parts();
    let implemented: BTreeSet<DefinitionId> = latest_parts
        .iter()
        .map(|p| p.definition.component.id)
        .collect();
    let lookup = CatalogLookup::with_drafts(library, drafts);
    let mut out: Vec<CatalogEntry> = library
        .latest_components()
        .into_iter()
        .map(|c| {
            let mut entry = entry_of(lookup, c.id, Some(c.revision), &c.meta, &c.definition);
            entry.draft = unpublished(library, drafts, c.id);
            entry.used = used.get(&c.id).copied().unwrap_or(0);
            entry.badges.mpn = implemented.contains(&c.id);
            entry
        })
        .collect();
    let published: BTreeSet<DefinitionId> = out.iter().map(|e| e.lineage).collect();
    for draft in &drafts.items {
        if let crate::library::Definition::Component(component) = &draft.definition
            && !published.contains(&draft.id)
        {
            let mut entry = entry_of(lookup, draft.id, None, &draft.meta, component);
            entry.draft = true;
            out.push(entry);
        }
    }
    for p in latest_parts {
        let mut entry = part_entry(lookup, p.id, Some(p.revision), &p.meta, &p.definition);
        entry.draft = unpublished(library, drafts, p.id);
        entry.used = used.get(&p.id).copied().unwrap_or(0);
        out.push(entry);
    }
    let published: BTreeSet<DefinitionId> = library.parts.iter().map(|p| p.id).collect();
    for draft in &drafts.items {
        if let crate::library::Definition::Part(part) = &draft.definition
            && !published.contains(&draft.id)
        {
            let mut entry = part_entry(lookup, draft.id, None, &draft.meta, part);
            entry.draft = true;
            out.push(entry);
        }
    }
    // The origin of each lineage's newest copied revision.
    let mut origins: BTreeMap<DefinitionId, &crate::library::bundle::OriginRecord> =
        BTreeMap::new();
    for record in &library.origins {
        let slot = origins.entry(record.local.id).or_insert(record);
        if record.local.revision > slot.local.revision {
            *slot = record;
        }
    }
    for entry in &mut out {
        entry.origin = origins.get(&entry.lineage).map(|r| r.origin);
    }
    out
}

/// Build draft-overlay entries for published project lineages that ALSO have
/// unpublished draft changes in `drafts`. Each pair `(pub_idx, overlay)`
/// identifies the published entry in `base` that `overlay` replaces when
/// searching with `include_drafts: true`, indexing the pending draft's updated
/// `meta`, `specs`, `fields`, `packages`, `shapes`, `badges`, `manufacturer`,
/// `mpn`, and `implements`.
fn draft_overlays(
    project: &Project,
    drafts: &Drafts,
    base: &[CatalogEntry],
) -> Vec<(usize, CatalogEntry)> {
    let library = &project.library;
    let lookup = CatalogLookup::with_drafts(library, drafts);
    let draft_implemented: BTreeSet<DefinitionId> = drafts
        .items
        .iter()
        .filter_map(|d| match &d.definition {
            crate::library::Definition::Part(part) => Some(part.component.id),
            _ => None,
        })
        .collect();
    let mut overlays = Vec::new();
    for (idx, pub_entry) in base.iter().enumerate() {
        if pub_entry.source != Source::Project || pub_entry.revision.is_none() || !pub_entry.draft {
            continue;
        }
        let Some(draft) = drafts.get(pub_entry.lineage) else {
            continue;
        };
        let mut overlay = match (pub_entry.kind, &draft.definition) {
            (DefinitionKind::Part, crate::library::Definition::Part(part)) => {
                part_entry(lookup, draft.id, pub_entry.revision, &draft.meta, part)
            }
            (DefinitionKind::Component, crate::library::Definition::Component(component)) => {
                let mut e = entry_of(lookup, draft.id, pub_entry.revision, &draft.meta, component);
                e.badges.mpn = pub_entry.badges.mpn || draft_implemented.contains(&draft.id);
                e
            }
            _ => continue,
        };
        overlay.draft = true;
        overlay.used = pub_entry.used;
        overlay.origin = pub_entry.origin;
        overlay.update = pub_entry.update.clone();
        overlays.push((idx, overlay));
    }
    overlays
}

/// How a result matched its text, best first.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord,
)]
#[serde(rename_all = "snake_case")]
pub enum MatchTier {
    /// The name or lineage ID equals the text.
    Exact,
    /// The name starts with the text.
    Prefix,
    /// A word of the name equals the text.
    Word,
    /// The name, description or a package label contains the text.
    Substring,
    /// Only a field value matched.
    Field,
    /// The query has no text terms; filters alone selected the entry.
    Filter,
}

/// Lineages the host marks, ranked after the match tier. The core never
/// reads settings; the host passes these in.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct CatalogContext {
    pub favourites: BTreeSet<EntryKey>,
    /// Most recent first.
    pub recent: Vec<EntryKey>,
    /// Library folder catalogs (S3), loaded by io. Searched with the
    /// project's own entries; never part of a request on the wire.
    #[serde(skip)]
    pub sources: Vec<Arc<SourceCatalog>>,
}

impl CatalogContext {
    /// Favourites and recents of project lineages only (S1 hosts).
    pub fn of_project(favourites: &[DefinitionId], recent: &[DefinitionId]) -> Self {
        let key = |lineage: &DefinitionId| EntryKey::Project { lineage: *lineage };
        Self {
            favourites: favourites.iter().map(key).collect(),
            recent: recent.iter().map(key).collect(),
            sources: Vec::new(),
        }
    }
}

/// Case-folded text of one entry, built once per index.
struct Folded {
    name: String,
    /// A Part's MPN; an exact MPN ranks as an exact name.
    mpn: Option<String>,
    words: Vec<String>,
    lineage: String,
    other: String,
    fields: String,
}

impl Folded {
    fn of(entry: &CatalogEntry) -> Self {
        let name = fold(entry.name.trim());
        let words = name
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .collect();
        let mut other = fold(&entry.description);
        for text in entry.mpn.iter().chain(&entry.manufacturer) {
            other.push('\n');
            other.push_str(&fold(text));
        }
        for package in &entry.packages {
            other.push('\n');
            other.push_str(&fold(package));
        }
        let fields = entry
            .fields
            .iter()
            .map(|f| fold(&f.text))
            .collect::<Vec<_>>()
            .join("\n");
        Self {
            name,
            mpn: entry.mpn.as_deref().map(|m| fold(m.trim())),
            words,
            lineage: fold(&match entry.source_lineage {
                Some(lineage) => lineage.to_string(),
                None => entry.lineage.to_string(),
            }),
            other,
            fields,
        }
    }

    fn text_tier(&self, text: &str) -> Option<MatchTier> {
        let is_plain_chip =
            (4..=5).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit());
        let other_matches = || {
            if is_plain_chip {
                let metric_phrase = format!("{text} metric");
                let metric_short = format!("{text}m");
                let scrubbed = self
                    .other
                    .replace(&metric_phrase, "")
                    .replace(&metric_short, "");
                words::starts_word(&scrubbed, text)
            } else {
                words::starts_word(&self.other, text)
            }
        };
        if self.name == text || self.lineage == text || self.mpn.as_deref() == Some(text) {
            Some(MatchTier::Exact)
        } else if self.name.starts_with(text)
            || self.mpn.as_ref().is_some_and(|m| m.starts_with(text))
        {
            Some(MatchTier::Prefix)
        } else if self.words.iter().any(|w| w == text) {
            Some(MatchTier::Word)
        } else if words::starts_word(&self.name, text) || other_matches() {
            Some(MatchTier::Substring)
        } else if words::starts_word(&self.fields, text) {
            Some(MatchTier::Field)
        } else {
            None
        }
    }
}

fn field_hit(entry: &CatalogEntry, test: &FieldTest) -> bool {
    // A generic family's part takes any value of the fields each placed
    // part sets: "4.7k 0603" finds the 0603 chip resistor.
    entry.takes.contains(&test.field)
        || entry
            .fields
            .iter()
            .any(|f| f.field == test.field && meets(f, test))
}

/// The matching [`EntryField`] when `entry` satisfies `test` through a concrete
/// field value (rather than a generic `takes` placeholder).
fn field_match<'a>(entry: &'a CatalogEntry, test: &FieldTest) -> Option<&'a EntryField> {
    entry
        .fields
        .iter()
        .find(|f| f.field == test.field && meets(f, test))
}

/// A test on one entry value. On a Part's rated value an equality (`:` or a
/// bare value) means "meets", decided by `fields::satisfies` exactly as
/// `instance.assign_part` and purchasing decide it; other operators keep
/// their literal sense.
fn meets(field: &EntryField, test: &FieldTest) -> bool {
    let Some(rated) = &field.rated else {
        return test.test.accepts(&field.value);
    };
    if test.unitless && rated.spec.meaning != SpecMeaning::ExactNominal {
        return false;
    }
    match requirement_of(field, rated, test) {
        Some(requirement) => requirement
            .satisfied_by(&rated.spec, &rated.value_type)
            .is_empty(),
        None => test.test.accepts(&field.value),
    }
}

/// The requirement an equality predicate states, read in the predicate's
/// value type; `None` for explicit comparisons and text, which keep their
/// literal meaning.
fn requirement_of(
    field: &EntryField,
    rated: &RatedReading,
    test: &FieldTest,
) -> Option<Requirement> {
    let value_type = test
        .value_type
        .clone()
        .unwrap_or_else(|| rated.value_type.clone());
    let decimal = |v: &f64| crate::quantity::Decimal::from_f64(*v).ok();
    let value = match (&test.test, &value_type) {
        (Test::Compare { op: Op::Eq, value }, ValueType::Quantity { .. }) => FieldValue::Quantity {
            si: decimal(value)?,
            display_unit: None,
        },
        (Test::Compare { op: Op::Eq, value }, ValueType::Integer { .. })
            if value.fract() == 0.0 && value.abs() < 9.0e15 =>
        {
            FieldValue::Integer(*value as i64)
        }
        (Test::Compare { op: Op::Eq, value }, ValueType::Range { .. }) => FieldValue::Range {
            min: decimal(value)?,
            max: decimal(value)?,
        },
        (Test::Between { min, max }, ValueType::Range { .. }) => FieldValue::Range {
            min: decimal(min)?,
            max: decimal(max)?,
        },
        (
            Test::Tolerance {
                op: Op::Eq,
                minus,
                plus,
            },
            ValueType::Tolerance { .. },
        ) => FieldValue::Tolerance {
            minus: decimal(minus)?,
            plus: decimal(plus)?,
        },

        (Test::Choice { choice }, ValueType::Enum { .. }) => FieldValue::Enum(*choice),
        (Test::Boolean { value }, ValueType::Boolean) => FieldValue::Boolean(*value),
        _ => return None,
    };
    Some(Requirement {
        field: rated.spec.field,
        label: field.label.clone(),
        value,
        value_type,
        nominal: rated.nominal,
    })
}

/// What each text term of `query` also means ([`words::expanded_meanings`]),
/// in term order; empty for other terms. Read once per search.
fn meanings_of(query: &CatalogQuery) -> Vec<Vec<words::Meaning>> {
    query
        .terms
        .iter()
        .map(|term| match term {
            Term::Text { text } => words::expanded_meanings(text),
            _ => Vec::new(),
        })
        .collect()
}

/// Fuzzy override for one text term during typo/fuzzy-MPN fallback.
enum FuzzyOverride {
    Word {
        corrected: String,
        meanings: Vec<words::Meaning>,
    },
    CompactMpns(Vec<String>),
}

/// Result of evaluating one entry against a query.
struct EvalHit {
    tier: MatchTier,
    score: f64,
    chips: Vec<MatchChip>,
}

/// Query evaluation context shared across entries in one search pass.
struct EvalPlan<'a> {
    query: &'a CatalogQuery,
    meanings: &'a [Vec<words::Meaning>],
    overrides: &'a BTreeMap<usize, FuzzyOverride>,
    skip: &'a [usize],
}

fn evaluate(
    entry: &CatalogEntry,
    folded: &Folded,
    doc_idx: usize,
    rank: &rank::RankIndex,
    plan: &EvalPlan<'_>,
) -> Option<EvalHit> {
    let query = plan.query;
    let meanings = plan.meanings;
    let overrides = plan.overrides;
    let skip = plan.skip;
    let mut text_worst = None::<MatchTier>;
    let mut value_worst = None::<MatchTier>;
    let mut score = 0.0f64;
    let mut chips: Vec<MatchChip> = Vec::new();
    let active_count = query.terms.len().saturating_sub(skip.len());

    for (k, term) in query.terms.iter().enumerate() {
        if skip.contains(&k) {
            continue;
        }
        match term {
            Term::Text { text } => {
                let mut matched_tier: Option<MatchTier> = None;
                let mut term_score = 0.0f64;
                let mut term_chip: Option<MatchChip> = None;

                // 1. Direct & expanded ontology meanings.
                let term_meanings = meanings.get(k).map_or(&[][..], Vec::as_slice);
                for m in term_meanings {
                    if let Some(t) = folded.text_tier(&m.text) {
                        let better = matched_tier.is_none_or(|cur| t < cur);
                        if better {
                            matched_tier = Some(t);
                            if m.is_synonym {
                                term_chip = Some(MatchChip {
                                    label: format!("{} ✓", m.text),
                                    kind: MatchChipKind::Synonym,
                                });
                            } else {
                                term_chip = None;
                            }
                        }
                    }
                }
                if matched_tier.is_none()
                    && let Some(t) = folded.text_tier(text)
                {
                    matched_tier = Some(t);
                }
                if matched_tier.is_some() {
                    let (bm, via_syn) = rank.bm25f_meanings(doc_idx, term_meanings);
                    term_score = bm;
                    if via_syn
                        && term_chip.is_none()
                        && let Some(syn) = term_meanings
                            .iter()
                            .find(|m| m.is_synonym && folded.text_tier(&m.text).is_some())
                    {
                        term_chip = Some(MatchChip {
                            label: format!("{} ✓", syn.text),
                            kind: MatchChipKind::Synonym,
                        });
                    }
                }

                // 2. Package alias / family / PackageShape body normalization (`0603` <-> `1608M`, `SOT-23` -> `SOT-23-5`/`SOT25`).
                if let Some(pkg) = package_norm::match_entry(&entry.packages, &entry.shapes, text) {
                    let pkg_tier = if entry.packages.iter().any(|p| fold(p) == *text) {
                        MatchTier::Word
                    } else {
                        MatchTier::Substring
                    };
                    if matched_tier.is_none_or(|cur| pkg_tier < cur) {
                        matched_tier = Some(pkg_tier);
                    }
                    term_score = term_score.max(3.0);
                    term_chip = Some(MatchChip {
                        label: format!("{pkg} ✓"),
                        kind: MatchChipKind::Package,
                    });
                }

                // 3. Compact MPN / compact alphanumeric name match (`AP2112K33` -> `AP2112K-3.3TRG1`).
                let compact_q = package_norm::compact(text);
                if rank.compact_mpn_matches(doc_idx, &compact_q) {
                    let matched_mpn = entry
                        .mpn
                        .as_deref()
                        .filter(|m| !m.trim().is_empty())
                        .filter(|_| rank.compact_mpn_only_matches(doc_idx, &compact_q));
                    let is_exact = rank.docs.get(doc_idx).is_some_and(|d| {
                        if matched_mpn.is_some() {
                            d.compact_mpn.as_deref() == Some(compact_q.as_str())
                        } else {
                            d.compact_name == compact_q
                        }
                    });
                    let mpn_tier = if is_exact {
                        MatchTier::Exact
                    } else {
                        MatchTier::Prefix
                    };
                    if matched_tier.is_none_or(|cur| mpn_tier < cur) {
                        matched_tier = Some(mpn_tier);
                    }
                    if let Some(mpn) = matched_mpn {
                        term_score = term_score.max(6.0);
                        term_chip = Some(MatchChip {
                            label: format!("{mpn} ✓"),
                            kind: MatchChipKind::Mpn,
                        });
                    } else {
                        // Compact alphanumeric name match on a Component with no
                        // MPN: preserve name-tier ranking without claiming an MPN
                        // match chip.
                        term_score = term_score.max(4.0);
                    }
                }

                // 4. Fuzzy override (only populated during typo / fuzzy-MPN fallback pass).
                if matched_tier.is_none()
                    && let Some(ov) = overrides.get(&k)
                {
                    match ov {
                        FuzzyOverride::Word {
                            corrected,
                            meanings: ov_meanings,
                        } => {
                            let best_t = ov_meanings
                                .iter()
                                .filter_map(|m| folded.text_tier(&m.text))
                                .min()
                                .or_else(|| folded.text_tier(corrected));
                            if let Some(t) = best_t {
                                matched_tier = Some(t.max(MatchTier::Substring));
                                let (bm, _) = rank.bm25f_meanings(doc_idx, ov_meanings);
                                term_score = bm * 0.7;
                                term_chip = Some(MatchChip {
                                    label: format!("≈ {corrected}"),
                                    kind: MatchChipKind::Fuzzy,
                                });
                            }
                        }
                        FuzzyOverride::CompactMpns(mpns) => {
                            let doc_mpn = rank
                                .docs
                                .get(doc_idx)
                                .and_then(|d| d.compact_mpn.as_deref());
                            let doc_name = rank.docs.get(doc_idx).map(|d| d.compact_name.as_str());
                            if mpns.iter().any(|m| {
                                doc_mpn == Some(m.as_str()) || doc_name == Some(m.as_str())
                            }) {
                                matched_tier = Some(MatchTier::Substring);
                                term_score = 4.2;
                                let label = entry.mpn.as_deref().unwrap_or(&entry.name);
                                term_chip = Some(MatchChip {
                                    label: format!("≈ {label}"),
                                    kind: MatchChipKind::Fuzzy,
                                });
                            }
                        }
                    }
                }

                let t = matched_tier?;
                text_worst = Some(text_worst.map_or(t, |w| w.max(t)));
                score += term_score;
                if let Some(chip) = term_chip {
                    rank::push_chip(&mut chips, chip);
                }
            }
            Term::Value { text, readings } => {
                // Check parametric field readings first to capture tightness bonus & match chip.
                let mut best_param: Option<(f64, MatchChip)> = None;
                let mut takes_matched = false;
                for r in readings {
                    if let Some(f) = field_match(entry, r) {
                        let (ps, chip) = rank::parametric_score_and_chip(f, r);
                        if best_param.as_ref().is_none_or(|(b, _)| ps > *b) {
                            best_param = Some((ps, chip));
                        }
                    } else if entry.takes.contains(&r.field) {
                        takes_matched = true;
                    }
                }
                let text_hit = folded.text_tier(text);
                let term_tier = match (text_hit, best_param.is_some() || takes_matched) {
                    (Some(t), _) if t < MatchTier::Field => Some(t),
                    (_, true) => Some(MatchTier::Field),
                    (Some(t), false) => Some(t),
                    (None, false) => None,
                }?;
                value_worst = Some(value_worst.map_or(term_tier, |w| w.max(term_tier)));
                if let Some((ps, chip)) = best_param {
                    score += ps;
                    rank::push_chip(&mut chips, chip);
                } else if takes_matched {
                    score += 0.5;
                }
                if text_hit.is_some() {
                    let text_meanings = words::expanded_meanings(text);
                    let (bm, _) = rank.bm25f_meanings(doc_idx, &text_meanings);
                    score += bm * 0.5;
                }
            }
            Term::Field { tests, .. } => {
                let mut best_param: Option<(f64, MatchChip)> = None;
                let mut matched = false;
                for t in tests {
                    if let Some(f) = field_match(entry, t) {
                        matched = true;
                        let (ps, chip) = rank::parametric_score_and_chip(f, t);
                        if best_param.as_ref().is_none_or(|(b, _)| ps > *b) {
                            best_param = Some((ps, chip));
                        }
                    } else if entry.takes.contains(&t.field) {
                        matched = true;
                    }
                }
                if !matched {
                    return None;
                }
                if let Some((ps, chip)) = best_param {
                    score += ps;
                    rank::push_chip(&mut chips, chip);
                }
            }
            Term::Package { text } => {
                let pkg = package_norm::match_entry(&entry.packages, &entry.shapes, text)?;
                score += 3.0;
                rank::push_chip(
                    &mut chips,
                    MatchChip {
                        label: format!("{pkg} ✓"),
                        kind: MatchChipKind::Package,
                    },
                );
            }
            Term::Has { badge, present } => {
                if entry.badges.get(*badge) != *present {
                    return None;
                }
            }
            Term::Project => {
                if entry.source != Source::Project {
                    return None;
                }
            }
            Term::Library => {
                if !matches!(entry.source, Source::Library(_)) {
                    return None;
                }
            }
            Term::Online => {
                if !matches!(entry.source, Source::Online(_)) {
                    return None;
                }
            }
            Term::Components | Term::Parts => {
                let kind = match term {
                    Term::Parts => DefinitionKind::Part,
                    _ => DefinitionKind::Component,
                };
                if entry.kind != kind {
                    return None;
                }
            }
            Term::Mpn { text } => {
                // Explicit `mpn:<value>` only matches entries that actually carry an
                // MPN (never a generic Component with `mpn: None` whose name happens
                // to resemble the query).
                let Some(mpn) = &entry.mpn else {
                    return None;
                };
                let compact_q = package_norm::compact(text);
                let direct = folded
                    .mpn
                    .as_ref()
                    .is_some_and(|m| m.contains(text.as_str()));
                let compact_hit = !direct && rank.compact_mpn_only_matches(doc_idx, &compact_q);
                if !direct && !compact_hit {
                    return None;
                }
                score += 6.0;
                rank::push_chip(
                    &mut chips,
                    MatchChip {
                        label: format!("{mpn} ✓"),
                        kind: MatchChipKind::Mpn,
                    },
                );
            }
            Term::Implements {
                component,
                revision,
            } => {
                let meets_comp = |c: &ComponentRef| {
                    c.id == *component && revision.is_none_or(|r| c.revision == r)
                };
                let pinned = match entry.source {
                    Source::Project => entry.implements.as_ref().is_some_and(meets_comp),
                    _ => entry.fits.iter().any(meets_comp),
                };
                if !pinned {
                    return None;
                }
            }
            Term::Pins { .. } | Term::Pitch { .. } | Term::Body { .. } => {
                if !entry.shapes.iter().any(|s| s.meets(term)) {
                    return None;
                }
            }
            Term::Generator { text } => {
                let made = entry.generated.as_ref().is_some_and(|g| {
                    fold(&g.generator) == *text
                        || g.family.as_deref().is_some_and(|f| fold(f) == *text)
                        || g.preset.as_deref().is_some_and(|p| fold(p) == *text)
                });
                if !made {
                    return None;
                }
            }
            // A component's package carries labels, not size codes: a code
            // in one system matches the label text, as `pkg:` does.
            Term::SizeCode { code, .. } => {
                if !entry
                    .packages
                    .iter()
                    .any(|p| fold(p).contains(code.as_str()))
                {
                    return None;
                }
            }
            Term::PinHint { count, .. } => {
                if let Some((bonus, chip)) = rank::pin_hint_score_and_chip(entry, *count) {
                    score += bonus;
                    rank::push_chip(&mut chips, chip);
                } else if active_count <= 1 {
                    // Only term in the query: require a pin match.
                    return None;
                }
            }
        }
    }

    let tier = rank::combine_tiers(text_worst, value_worst);
    score += rank::completeness_boost(entry);
    Some(EvalHit { tier, score, chips })
}

pub use sparksmith_hub_contract::documents::Hidden;

fn is_false(b: &bool) -> bool {
    !*b
}

/// One ranked result.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Hit {
    pub entry: CatalogEntry,
    pub tier: MatchTier,
    pub favourite: bool,
    /// Compact explanations of why this entry matched the query.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched: Vec<MatchChip>,
}

/// `library.search`: ranked results and how the query was read.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct SearchReport {
    /// The parsed terms, as the palette shows them.
    pub chips: Vec<String>,
    /// Matching visible entries, before the limit.
    pub total: usize,
    pub hidden: Vec<Hidden>,
    pub results: Vec<Hit>,
    /// True when the primary strict query returned zero hits and a typo-corrected
    /// or relaxed fallback produced these results.
    #[serde(default, skip_serializing_if = "is_false")]
    pub relaxed: bool,
    /// Suggested corrected query text when typo fallback fired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub did_you_mean: Option<String>,
    /// Query terms dropped by relaxed fallback when strict matching returned zero hits.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored: Vec<String>,
}

/// Search parameters beyond the query text.
#[derive(Clone, Copy, Debug)]
pub struct SearchOptions {
    /// Results on this page, at most [`MAX_RESULTS`].
    pub limit: usize,
    /// Ranked results before this page, skipped: a page past the first
    /// [`MAX_RESULTS`] holds the results ranked there, never none while
    /// `total` says more match.
    pub offset: usize,
    /// List lineages that exist only as drafts instead of counting them as
    /// hidden.
    pub include_drafts: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            limit: DEFAULT_LIMIT,
            offset: 0,
            include_drafts: false,
        }
    }
}

/// Visibility of one indexed entry depending on `include_drafts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryVisibility {
    /// Published entry without a draft overlay: visible regardless of `include_drafts`.
    Always,
    /// Published entry superseded by a draft overlay: visible only when `include_drafts == false`.
    PublishedOnly,
    /// Unpublished draft entry (draft-only lineage or draft overlay of a published lineage):
    /// visible only when `include_drafts == true`, counted as hidden otherwise (unless its
    /// published twin already matched).
    DraftOnly { replaces: Option<usize> },
}

/// Entries with their folded text, pre-built BM25F/trigram ranking index,
/// and the vocabulary their fields use.
pub struct Index {
    entries: Vec<CatalogEntry>,
    /// Number of base entries (published + draft-only); indices `base_len..`
    /// hold draft overlays for published lineages with unpublished changes.
    base_len: usize,
    visibility: Vec<EntryVisibility>,
    folded: Vec<Folded>,
    rank: rank::RankIndex,
    vocabulary: Vocabulary,
}

impl Index {
    pub fn new(entries: Vec<CatalogEntry>, vocabulary: Vocabulary) -> Result<Self> {
        Self::with_overlays(entries, Vec::new(), vocabulary)
    }

    fn with_overlays(
        mut entries: Vec<CatalogEntry>,
        overlays: Vec<(usize, CatalogEntry)>,
        vocabulary: Vocabulary,
    ) -> Result<Self> {
        let base_len = entries.len();
        if base_len > MAX_INDEX_ENTRIES {
            return Err(Error::Limit(format!(
                "a catalog index holds at most {MAX_INDEX_ENTRIES} entries"
            )));
        }
        let mut visibility: Vec<EntryVisibility> = entries
            .iter()
            .map(|entry| {
                if entry.revision.is_none() {
                    EntryVisibility::DraftOnly { replaces: None }
                } else {
                    EntryVisibility::Always
                }
            })
            .collect();
        for (pub_idx, overlay) in overlays {
            if let Some(slot) = visibility.get_mut(pub_idx) {
                *slot = EntryVisibility::PublishedOnly;
                entries.push(overlay);
                visibility.push(EntryVisibility::DraftOnly {
                    replaces: Some(pub_idx),
                });
            }
        }
        for entry in &mut entries {
            if !entry.reference_blocks.is_empty() {
                entry.badges.blueprint = true;
            }
        }
        let folded = entries.iter().map(Folded::of).collect();
        let rank = rank::RankIndex::build(&entries);
        Ok(Self {
            entries,
            base_len,
            visibility,
            folded,
            rank,
            vocabulary,
        })
    }

    /// The project's own index.
    pub fn of_project(project: &Project, drafts: &Drafts) -> Result<Self> {
        let base = entries(project, drafts);
        let overlays = draft_overlays(project, drafts, &base);
        Self::with_overlays(
            base,
            overlays,
            Vocabulary::of_with_drafts(&project.library, drafts),
        )
    }

    /// The project's entries followed by each source's, in `sources` order,
    /// with one merged vocabulary: a folder field the project copied is the
    /// project's field; any other folder field joins under an index-local id
    /// (see `merged_field_id`), so field predicates reach folder entries and
    /// a key that names one field in two sources names both. Project
    /// entries copied from a source with a newer or modified revision carry
    /// its `update` mark.
    pub fn with_sources(
        project: &Project,
        drafts: &Drafts,
        sources: &[Arc<SourceCatalog>],
    ) -> Result<Self> {
        let library = &project.library;
        let mut all = entries(project, drafts);
        let updates = updates_available(library, sources)?;
        // The project's generated parts by recipe, for the folder Parts
        // that pin the same generic part.
        let mut made: BTreeMap<ContentHash, Vec<ComponentRef>> = BTreeMap::new();
        for part in library
            .generated
            .iter()
            .filter(|p| p.from.scope == crate::library::generated::GeneratorScope::Component)
        {
            let hash = crate::library::generated::recipe_hash(
                &part.from.generator,
                part.from.version,
                &part.from.params,
            )?;
            made.entry(hash)
                .or_default()
                .push(ComponentRef::new(part.root.id, part.root.revision));
        }
        for entry in &mut all {
            entry.update = updates
                .iter()
                .find(|u| u.local.id == entry.lineage && entry.source == Source::Project)
                .cloned();
        }
        let overlays = draft_overlays(project, drafts, &all);
        let mut vocabulary = Vocabulary::of_with_drafts(library, drafts);
        for (index, source) in sources.iter().enumerate() {
            for field in Vocabulary::of(&source.fields).fields {
                let Some(id) = merged_field_id(library, source, index, field.field) else {
                    continue;
                };
                if vocabulary.field(id).is_none() {
                    vocabulary
                        .fields
                        .push(VocabularyField { field: id, ..field });
                }
            }
            let mut entries = source.entries.clone();
            for rating in &source.ratings {
                if let Some(field) = entries
                    .get_mut(rating.entry)
                    .and_then(|e| e.fields.get_mut(rating.field))
                {
                    field.rated = Some(rating.reading.clone());
                }
            }
            for mut entry in entries {
                for field in &mut entry.fields {
                    if let Some(id) = merged_field_id(library, source, index, field.field) {
                        field.field = id;
                        if let Some(rated) = &mut field.rated {
                            rated.spec.field.id = id;
                        }
                    }
                }
                entry.takes = entry
                    .takes
                    .iter()
                    .filter_map(|id| merged_field_id(library, source, index, *id))
                    .collect();
                if let Some(components) = entry.recipe.and_then(|r| made.get(&r)) {
                    entry.fits = components.clone();
                }
                all.push(entry);
            }
        }
        Self::with_overlays(all, overlays, vocabulary)
    }

    pub fn entries(&self) -> &[CatalogEntry] {
        &self.entries[..self.base_len]
    }
    pub fn vocabulary(&self) -> &Vocabulary {
        &self.vocabulary
    }

    pub fn parse(&self, text: &str) -> std::result::Result<CatalogQuery, QueryError> {
        parse_query(text, &self.vocabulary)
    }

    /// Indices of matching visible entries with their evaluation details, and
    /// the hidden counts.
    fn matching_with(
        &self,
        query: &CatalogQuery,
        meanings: &[Vec<words::Meaning>],
        overrides: &BTreeMap<usize, FuzzyOverride>,
        skip: &[usize],
        include_drafts: bool,
    ) -> (Vec<(usize, EvalHit)>, Vec<Hidden>) {
        let mut out = Vec::new();
        let mut drafts = 0usize;
        let mut matched_published: BTreeSet<usize> = BTreeSet::new();
        let plan = EvalPlan {
            query,
            meanings,
            overrides,
            skip,
        };
        for (i, (entry, folded)) in self.entries.iter().zip(&self.folded).enumerate() {
            let vis = self.visibility[i];
            if include_drafts && matches!(vis, EntryVisibility::PublishedOnly) {
                continue;
            }
            let Some(eval) = evaluate(entry, folded, i, &self.rank, &plan) else {
                continue;
            };
            match vis {
                EntryVisibility::Always => {
                    out.push((i, eval));
                }
                EntryVisibility::PublishedOnly => {
                    matched_published.insert(i);
                    out.push((i, eval));
                }
                EntryVisibility::DraftOnly { replaces } => {
                    if include_drafts {
                        out.push((i, eval));
                    } else if replaces.is_none_or(|pub_idx| !matched_published.contains(&pub_idx)) {
                        drafts += 1;
                    }
                }
            }
        }
        let hidden = (drafts > 0)
            .then(|| Hidden {
                reason: "unpublished draft".into(),
                count: drafts,
            })
            .into_iter()
            .collect();
        (out, hidden)
    }

    fn matching(
        &self,
        query: &CatalogQuery,
        include_drafts: bool,
    ) -> (Vec<(usize, EvalHit)>, Vec<Hidden>) {
        let meanings = meanings_of(query);
        self.matching_with(query, &meanings, &BTreeMap::new(), &[], include_drafts)
    }

    /// Whether a single term at `idx` matches at least one entry on its own.
    fn term_matches_any(
        &self,
        query: &CatalogQuery,
        meanings: &[Vec<words::Meaning>],
        idx: usize,
        include_drafts: bool,
    ) -> bool {
        let skip: Vec<usize> = (0..query.terms.len()).filter(|&k| k != idx).collect();
        let (found, _) =
            self.matching_with(query, meanings, &BTreeMap::new(), &skip, include_drafts);
        !found.is_empty()
    }

    /// Ranked results: match tier, field-weighted BM25F, parametric tightness,
    /// completeness, and project usage/favourite/recency priors, then folded
    /// name, source and lineage. Equal inputs always give the same order.
    pub fn search(
        &self,
        query: &CatalogQuery,
        context: &CatalogContext,
        options: SearchOptions,
    ) -> SearchReport {
        let meanings = meanings_of(query);
        let empty_overrides = BTreeMap::new();
        let (mut matched, mut hidden) = self.matching_with(
            query,
            &meanings,
            &empty_overrides,
            &[],
            options.include_drafts,
        );
        let mut relaxed = false;
        let mut did_you_mean: Option<String> = None;
        let mut ignored: Vec<String> = Vec::new();

        // Fallback 1: typo / fuzzy-MPN recovery when strict query returns 0 hits.
        if matched.is_empty() && query.terms.iter().any(|t| matches!(t, Term::Text { .. })) {
            let mut overrides: BTreeMap<usize, FuzzyOverride> = BTreeMap::new();
            let mut suggestion_parts: Vec<String> = Vec::new();
            let mut any_word_suggestion = false;
            for (k, term) in query.terms.iter().enumerate() {
                match term {
                    Term::Text { text } => {
                        if self.term_matches_any(query, &meanings, k, options.include_drafts) {
                            suggestion_parts.push(text.clone());
                        } else if let Some((corrected, _)) = self.rank.suggest_word(text) {
                            any_word_suggestion = true;
                            suggestion_parts.push(corrected.clone());
                            overrides.insert(
                                k,
                                FuzzyOverride::Word {
                                    meanings: words::expanded_meanings(&corrected),
                                    corrected,
                                },
                            );
                        } else {
                            let compact_q = package_norm::compact(text);
                            let fuzzy_mpns = self.rank.fuzzy_mpn_matches(&compact_q);
                            if !fuzzy_mpns.is_empty() {
                                overrides.insert(k, FuzzyOverride::CompactMpns(fuzzy_mpns));
                            }
                            suggestion_parts.push(text.clone());
                        }
                    }
                    Term::Value { text, .. } | Term::PinHint { text, .. } => {
                        suggestion_parts.push(text.clone());
                    }
                    other => {
                        suggestion_parts.push(other.chip());
                    }
                }
            }
            if !overrides.is_empty() {
                let (fuzzy_matched, fuzzy_hidden) =
                    self.matching_with(query, &meanings, &overrides, &[], options.include_drafts);
                if !fuzzy_matched.is_empty() {
                    matched = fuzzy_matched;
                    hidden = fuzzy_hidden;
                    relaxed = true;
                    if any_word_suggestion {
                        did_you_mean = Some(suggestion_parts.join(" "));
                    }
                }
            }
        }

        // Fallback 2: relaxed drop of unmatched soft terms (single pass over the
        // cached index; never drops explicit hard filters).
        if matched.is_empty() && query.terms.len() >= 2 {
            let unknown: Vec<usize> = query
                .terms
                .iter()
                .enumerate()
                .filter(|(k, t)| {
                    !rank::is_hard_filter(t)
                        && !self.term_matches_any(query, &meanings, *k, options.include_drafts)
                })
                .map(|(k, _)| k)
                .collect();
            if !unknown.is_empty() && unknown.len() < query.terms.len() {
                let mut candidates: Vec<Vec<usize>> = unknown.iter().map(|&k| vec![k]).collect();
                if unknown.len() > 1 {
                    candidates.push(unknown.clone());
                }
                for dropped in candidates {
                    // Require at least one remaining hard filter or alphabetic term so we
                    // never drop "ldo" and leave only a bare number like "3.3".
                    let meaningful_rest = query.terms.iter().enumerate().any(|(k, t)| {
                        !dropped.contains(&k)
                            && (rank::is_hard_filter(t)
                                || match t {
                                    Term::Text { text } | Term::Value { text, .. } => {
                                        text.chars().any(char::is_alphabetic)
                                    }
                                    Term::PinHint { .. } => true,
                                    _ => false,
                                })
                    });
                    if !meaningful_rest {
                        continue;
                    }
                    let (rel_matched, rel_hidden) = self.matching_with(
                        query,
                        &meanings,
                        &empty_overrides,
                        &dropped,
                        options.include_drafts,
                    );
                    if !rel_matched.is_empty() {
                        matched = rel_matched;
                        hidden = rel_hidden;
                        relaxed = true;
                        ignored = dropped
                            .iter()
                            .filter_map(|&k| match query.terms.get(k) {
                                Some(
                                    Term::Text { text }
                                    | Term::Value { text, .. }
                                    | Term::PinHint { text, .. },
                                ) => Some(text.clone()),
                                Some(other) => Some(other.chip()),
                                None => None,
                            })
                            .collect();
                        break;
                    }
                }
            }
        }

        let total = matched.len();
        // A bare value's chip lists only the readings that found something,
        // so `10k` shows "Resistance = 10 kΩ or 10k", not every kind it
        // could be read in.
        let chips = query
            .terms
            .iter()
            .map(|term| match term {
                Term::Value { text, readings } => Term::Value {
                    text: text.clone(),
                    readings: readings
                        .iter()
                        .filter(|r| matched.iter().any(|(i, _)| field_hit(&self.entries[*i], r)))
                        .cloned()
                        .collect(),
                }
                .chip(),
                other => other.chip(),
            })
            .collect();
        let recent: BTreeMap<EntryKey, usize> = context
            .recent
            .iter()
            .take(MAX_CONTEXT)
            .enumerate()
            .rev()
            .map(|(i, id)| (*id, i))
            .collect();

        let scored: Vec<(usize, MatchTier, i64, bool, Vec<MatchChip>)> = matched
            .into_iter()
            .map(|(i, eval)| {
                let entry = &self.entries[i];
                let favourite = entry.named_by(&context.favourites);
                let recency = |k: &EntryKey| recent.get(k).copied();
                let recent_pos = match (
                    recency(&entry.key()),
                    entry.user_key().as_ref().and_then(recency),
                ) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                let total_score = eval.score + rank::prior_boost(entry, favourite, recent_pos);
                (
                    i,
                    eval.tier,
                    rank::quantize(total_score),
                    favourite,
                    eval.chips,
                )
            })
            .collect();
        let mut ranked = scored;

        let compare = |a: &(usize, MatchTier, i64, bool, Vec<MatchChip>),
                       b: &(usize, MatchTier, i64, bool, Vec<MatchChip>)| {
            a.1.cmp(&b.1)
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| self.folded[a.0].name.cmp(&self.folded[b.0].name))
                .then_with(|| self.entries[a.0].source.cmp(&self.entries[b.0].source))
                .then_with(|| self.entries[a.0].key().cmp(&self.entries[b.0].key()))
        };
        let limit = options.limit.clamp(1, MAX_RESULTS);
        // The page ends `limit` after its offset; the results ranked before
        // it are ordered too, then skipped.
        let end = options.offset.saturating_add(limit);
        if ranked.len() > end {
            ranked.select_nth_unstable_by(end - 1, compare);
            ranked.truncate(end);
        }
        ranked.sort_unstable_by(compare);
        ranked.drain(..options.offset.min(ranked.len()));
        SearchReport {
            chips,
            total,
            hidden,
            results: ranked
                .into_iter()
                .map(|(i, tier, _, favourite, matched)| Hit {
                    entry: self.entries[i].clone(),
                    tier,
                    favourite,
                    matched,
                })
                .collect(),
            relaxed,
            did_you_mean,
            ignored,
        }
    }

    /// Filters the matching entries offer: the fields they actually carry,
    /// their package labels and badge counts.
    pub fn facets(&self, query: &CatalogQuery, include_drafts: bool) -> FacetReport {
        let (matched, _) = self.matching(query, include_drafts);
        let mut by_field: BTreeMap<DefinitionId, FieldTally> = BTreeMap::new();
        let mut packages: BTreeMap<String, usize> = BTreeMap::new();
        let mut badges = BadgeCounts::default();
        for (i, _) in &matched {
            let entry = &self.entries[*i];
            for field in &entry.fields {
                let tally = by_field.entry(field.field).or_insert_with(|| FieldTally {
                    label: field.label.clone(),
                    ..FieldTally::default()
                });
                tally.entries += 1;
                *tally.values.entry(field.text.clone()).or_default() += 1;
                if let FieldValue::Quantity { si, .. } = field.value {
                    let si = si.to_f64();

                    tally.min = Some(tally.min.map_or(si, |m: f64| m.min(si)));
                    tally.max = Some(tally.max.map_or(si, |m: f64| m.max(si)));
                }
            }
            for package in &entry.packages {
                *packages.entry(package.clone()).or_default() += 1;
            }
            for badge in Badge::ALL {
                if entry.badges.get(badge) {
                    *badges.slot(badge) += 1;
                }
            }
        }
        let mut fields: Vec<FieldFacet> = by_field
            .into_iter()
            .map(|(field, tally)| {
                let known = self.vocabulary.field(field);
                let kind = known.and_then(|f| f.kind.as_ref());
                let text = |si: f64| {
                    kind.map(|k| {
                        crate::quantity::format(
                            si,
                            &k.quantity.units,
                            &k.quantity.default_unit,
                            None,
                        )
                    })
                };
                FieldFacet {
                    field,
                    label: tally.label,
                    kind: kind.map(|k| k.name.clone()),
                    entries: tally.entries,
                    values: top(tally.values),
                    min: tally.min.and_then(text),
                    max: tally.max.and_then(text),
                }
            })
            .collect();
        fields.sort_by(|a, b| {
            b.entries
                .cmp(&a.entries)
                .then_with(|| a.label.cmp(&b.label))
                .then_with(|| a.field.cmp(&b.field))
        });
        FacetReport {
            total: matched.len(),
            fields,
            packages: top(packages),
            badges,
        }
    }
}

#[derive(Default)]
struct FieldTally {
    label: String,
    entries: usize,
    values: BTreeMap<String, usize>,
    min: Option<f64>,
    max: Option<f64>,
}

/// The most frequent values, ties in text order.
fn top(values: BTreeMap<String, usize>) -> Vec<FacetValue> {
    let mut values: Vec<FacetValue> = values
        .into_iter()
        .map(|(text, count)| FacetValue { text, count })
        .collect();
    values.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.text.cmp(&b.text)));
    values.truncate(MAX_FACET_VALUES);
    values
}

/// One value of a facet and how many matching entries carry it.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct FacetValue {
    pub text: String,
    pub count: usize,
}

/// A field the matching entries carry.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct FieldFacet {
    pub field: DefinitionId,
    pub label: String,
    /// The quantity kind's name, for quantity fields.
    pub kind: Option<String>,
    pub entries: usize,
    pub values: Vec<FacetValue>,
    pub min: Option<String>,
    pub max: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct BadgeCounts {
    pub symbol: usize,
    pub footprint: usize,
    pub model: usize,
    pub mpn: usize,
    #[serde(default)]
    pub pinout: usize,
    #[serde(default)]
    pub blueprint: usize,
    #[serde(default)]
    pub pin_rules: usize,
    #[serde(default)]
    pub mating_ports: usize,
    #[serde(default)]
    pub spice: usize,
    #[serde(default)]
    pub digital_sim: usize,
    #[serde(default)]
    pub ibis: usize,
    #[serde(default)]
    pub touchstone: usize,
    #[serde(default)]
    pub thermal: usize,
}

impl BadgeCounts {
    fn slot(&mut self, badge: Badge) -> &mut usize {
        match badge {
            Badge::Symbol => &mut self.symbol,
            Badge::Footprint => &mut self.footprint,
            Badge::Model => &mut self.model,
            Badge::Mpn => &mut self.mpn,
            Badge::Pinout => &mut self.pinout,
            Badge::Blueprint => &mut self.blueprint,
            Badge::PinRules => &mut self.pin_rules,
            Badge::MatingPorts => &mut self.mating_ports,
            Badge::Spice => &mut self.spice,
            Badge::DigitalSim => &mut self.digital_sim,
            Badge::Ibis => &mut self.ibis,
            Badge::Touchstone => &mut self.touchstone,
            Badge::Thermal => &mut self.thermal,
        }
    }
}

/// `library.facets`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct FacetReport {
    pub total: usize,
    pub fields: Vec<FieldFacet>,
    pub packages: Vec<FacetValue>,
    pub badges: BadgeCounts,
}

/// One revision of a lineage, for `library.inspect`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct RevisionSummary {
    pub revision: Revision,
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct SymbolSummary {
    pub symbol: SymbolRef,
    pub name: String,
    pub units: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct FootprintSummary {
    pub footprint: FootprintRef,
    pub name: String,
    pub pads: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct ImplementationSummary {
    pub binding: BindingRef,
    pub name: String,
    pub package: PackageRef,
    pub package_name: String,
    /// Envelope length, width and height in mm.
    pub envelope: [f64; 3],
    pub footprints: Vec<FootprintSummary>,
}

/// `library.inspect`: one revision of a lineage with what it pins, for the
/// preview beside the Place palette.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct ItemReport {
    pub entry: CatalogEntry,
    /// Whether this is the lineage's latest published revision.
    pub latest: bool,
    pub revisions: Vec<RevisionSummary>,
    pub provenance: String,
    pub terminals: usize,
    pub symbols: Vec<SymbolSummary>,
    pub implementations: Vec<ImplementationSummary>,
}

/// Inspect one published component revision, the latest when `revision`
/// is `None`.
pub fn inspect(
    project: &Project,
    drafts: &Drafts,
    lineage: DefinitionId,
    revision: Option<Revision>,
) -> Result<ItemReport> {
    let library = &project.library;
    let mut revisions: Vec<_> = library
        .components
        .iter()
        .filter(|c| c.id == lineage)
        .collect();
    revisions.sort_by_key(|c| c.revision);
    let latest = revisions
        .last()
        .map(|c| c.revision)
        .ok_or_else(|| Error::NotFound("That component has no published revision".into()))?;
    let wanted = revision.unwrap_or(latest);
    let published = revisions
        .iter()
        .find(|c| c.revision == wanted)
        .ok_or_else(|| {
            Error::NotFound(format!(
                "{} has no revision {wanted}",
                crate::library::names::capitalised(
                    &library.describe_lineage(DefinitionKind::Component, lineage)
                )
            ))
        })?;
    let definition = &published.definition;
    let mut entry = entry_of(
        CatalogLookup::with_drafts(library, drafts),
        lineage,
        Some(wanted),
        &published.meta,
        definition,
    );
    entry.draft = unpublished(library, drafts, lineage);
    entry.used = project
        .instances
        .iter()
        .filter(|i| i.component.id == lineage)
        .count();
    let symbols = definition
        .representations
        .iter()
        .filter_map(|r| library.symbol(*r))
        .map(|s| SymbolSummary {
            symbol: SymbolRef::new(s.id, s.revision),
            name: s.meta.name.clone(),
            units: s.definition.units.iter().map(|u| u.label.clone()).collect(),
        })
        .collect();
    let implementations = definition
        .implementations
        .iter()
        .filter_map(|r| library.binding(*r))
        .map(|b| {
            let package = library.package(b.definition.package);
            ImplementationSummary {
                binding: BindingRef::new(b.id, b.revision),
                name: b.meta.name.clone(),
                package: b.definition.package,
                package_name: package.map_or_else(String::new, |p| p.meta.name.clone()),
                envelope: package.map_or([0.0; 3], |p| p.definition.envelope()),
                footprints: b
                    .definition
                    .footprints
                    .iter()
                    .filter_map(|f| library.footprint(*f))
                    .map(|f| FootprintSummary {
                        footprint: FootprintRef::new(f.id, f.revision),
                        name: f.meta.name.clone(),
                        pads: f.definition.pads.len(),
                    })
                    .collect(),
            }
        })
        .collect();
    Ok(ItemReport {
        latest: wanted == latest,
        revisions: revisions
            .iter()
            .map(|c| RevisionSummary {
                revision: c.revision,
                name: c.meta.name.clone(),
            })
            .collect(),
        provenance: published.meta.provenance.clone(),
        terminals: definition.terminals.len(),
        symbols,
        implementations,
        entry,
    })
}

#[cfg(test)]
mod tests;
