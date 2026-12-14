//! The standards and conventions Sparksmith follows, as data from the
//! shipped library (`docs/shipped-library.md`): the standard fields, the
//! value marking codes, the generic-part search grammar and the schematic
//! symbol drawings. The core holds none of them in code and reads no file:
//! `sparksmith-io` loads them into a [`Context`], the host's explicit data
//! for an engine, which the host hands to each engine it makes
//! ([`crate::Engine::set_context`]). Nothing is installed for the process:
//! two engines in one process may carry different standards.
//!
//! While an engine applies an operation or answers a query, its context is
//! the current one on that thread ([`Context::enter`]); everything that
//! needs a standard asks [`get`], which refuses when no context is current
//! rather than falling back to a value written here. A host that draws or
//! builds outside the engine (a symbol preview, a 3D build on a worker
//! thread) enters the context it holds first.
use super::categories::Categories;
use super::marking::codes::MarkingCodes;
use super::standard_fields::StandardFields;
use super::symbol_style::SymbolDrawings;
use crate::diagnostics::{Error, Result};
use crate::ids::DefinitionId;
use crate::materials::MaterialLibrary;
use crate::quantity::{self, Decimal, UnitOfMeasure, UnitSet};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::sync::Arc;

/// The data-file format every standards file states.
pub const FORMAT: u32 = 1;

/// Refuse a file of another format version, naming what it is.
pub fn check_format(format: u32, what: &str) -> Result<()> {
    if format == FORMAT {
        Ok(())
    } else {
        Err(Error::Unsupported(format!(
            "{what} is format {format}; this build reads format {FORMAT}"
        )))
    }
}

/// Every standard the core uses, checked against each other.
#[derive(Clone, Debug, PartialEq)]
pub struct Standards {
    pub fields: StandardFields,
    pub marking: MarkingCodes,
    pub generic: GenericGrammar,
    pub symbols: SymbolDrawings,
    /// The part categories (`catalog/categories.json`).
    pub categories: Categories,
    pub pairs: crate::rules::signal::PairCatalog,
    /// The curated search ontology (`catalog/search-ontology.json`):
    /// electronics synonym groups, package aliases and families, and
    /// search-mode unit aliases.
    pub search_ontology: SearchOntology,
}

impl Standards {
    /// The standards, after checking that the grammar's value slots and
    /// colour list name standard fields that have units and choices, and
    /// that each family's category is one of `categories`.
    pub fn new(
        fields: StandardFields,
        marking: MarkingCodes,
        generic: GenericGrammar,
        symbols: SymbolDrawings,
        categories: Categories,
        pairs: crate::rules::signal::PairCatalog,
        search_ontology: SearchOntology,
    ) -> Result<Self> {
        pairs.check()?;
        categories.check()?;
        search_ontology.check()?;
        for family in &generic.families {
            if let Some(path) = &family.category
                && categories.find(path).is_none()
            {
                return Err(Error::Invalid(format!(
                    "the generic family ‘{}’ names the category ‘{}’, which is not in the category tree",
                    family.label,
                    path.chars().take(80).collect::<String>()
                )));
            }
        }
        for slot in &generic.value_slots {
            if fields.units(&slot.field).is_none() {
                return Err(Error::Invalid(format!(
                    "the generic-part grammar's {} slot names {}, which is not a standard quantity field",
                    slot.slot, slot.field
                )));
            }
        }
        for family in &generic.families {
            if family.fields.len() > crate::fields::MAX_FIELDS {
                return Err(Error::Limit(format!(
                    "the generic family ‘{}’ selects more than {} fields",
                    family.label,
                    crate::fields::MAX_FIELDS
                )));
            }
            if let Some(name) = family.fields.iter().find(|f| fields.lineage(f).is_none()) {
                return Err(Error::Invalid(format!(
                    "the generic family ‘{}’ selects {name}, which is not a standard field",
                    family.label
                )));
            }
            if !family.value_template.is_empty() {
                crate::fields::ValueTemplate::parse(&family.value_template, |name| {
                    family
                        .fields
                        .iter()
                        .position(|f| f == name)
                        .map(|i| DefinitionId(u64::try_from(i).unwrap_or(u64::MAX)))
                })
                .map_err(|e| {
                    Error::Invalid(format!("the generic family ‘{}’: {e}", family.label))
                })?;
            }
        }
        if fields.choices(&generic.colour_field).is_none() {
            return Err(Error::Invalid(format!(
                "the generic-part grammar's colour field {} is not a standard field of choices",
                generic.colour_field
            )));
        }
        Ok(Self {
            fields,
            marking,
            generic,
            symbols,
            categories,
            pairs,
            search_ontology,
        })
    }
}

/// The host's data an engine works with: the standards and, for 3D, the
/// material library and the shipped generators. Explicit: the host builds
/// one from the shipped library and hands it to each engine and session;
/// nothing in the process holds one for everybody.
#[derive(Clone, Debug)]
pub struct Context {
    help: std::result::Result<Arc<crate::help::Index>, String>,
    standards: Arc<Standards>,
    /// The material library, or why loading it failed: a host without 3D
    /// still runs every request that does not build a model. Built models
    /// keep references into it, so it lives as long as the program: a host
    /// makes one context at startup, not one per request.
    materials: std::result::Result<&'static MaterialLibrary, String>,
    /// The shipped generator bundles, or why reading them failed.
    generators: std::result::Result<Arc<Vec<ShippedGenerator>>, String>,
    /// The shipped part files (`library/parts/<name>.solidcraft`) by name,
    /// or why reading them failed: the 3D build of a package that stored a
    /// retired builder's model whose shape now ships as a library part (the
    /// USB-C receptacle) evaluates that part file.
    parts: std::result::Result<Arc<Vec<ShippedPart>>, String>,
    /// The PCB realism showcase's parts (`library/showcase/parts.json`),
    /// or why reading them failed.
    showcase: std::result::Result<Arc<crate::library::showcase_parts::ShowcaseParts>, String>,
    /// Marking artwork installed with the library (`artwork/<id>.svg`), by
    /// id, which artwork templates name (`<use data-art="ID">`). Optional:
    /// a template draws without artwork that is not installed.
    artwork: Arc<std::collections::BTreeMap<String, Arc<str>>>,
}

/// A shipped part file as the host read it: its name (the file's stem)
/// and bytes. Bytes only: the core never evaluates a part file.
#[derive(Clone, PartialEq, Eq)]
pub struct ShippedPart {
    pub name: String,
    pub bytes: Arc<[u8]>,
}

impl std::fmt::Debug for ShippedPart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShippedPart")
            .field("name", &self.name)
            .field("bytes", &self.bytes.len())
            .finish()
    }
}

/// A shipped generator bundle as the host read and checked it: the module
/// and the part files it may name, by SHA-256. Bytes only: the core never
/// runs a module or evaluates a part file.
#[derive(Clone, PartialEq, Eq)]
pub struct ShippedGenerator {
    /// The bundle's folder name (`library/generators/<name>/`).
    pub name: String,
    pub module: Arc<[u8]>,
    pub parts: Vec<(crate::ids::ContentHash, Arc<[u8]>)>,
}

impl std::fmt::Debug for ShippedGenerator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShippedGenerator")
            .field("name", &self.name)
            .field("module_bytes", &self.module.len())
            .field("parts", &self.parts.len())
            .finish()
    }
}

impl ShippedGenerator {
    /// The part file of SHA-256 `hash`, if the bundle ships it.
    pub fn part(&self, hash: crate::ids::ContentHash) -> Option<&Arc<[u8]>> {
        self.parts.iter().find(|(h, _)| *h == hash).map(|(_, b)| b)
    }
}

thread_local! {
    /// The contexts entered on this thread, innermost last.
    static CURRENT: RefCell<Vec<Arc<Context>>> = const { RefCell::new(Vec::new()) };
}

/// A context entered on this thread ([`Context::enter`]); leaving the
/// scope restores the one before.
#[must_use = "the context is current only while the scope lives"]
pub struct Scope {
    /// Not `Send`: a scope belongs to the thread that entered it.
    _thread: std::marker::PhantomData<*const ()>,
}

impl Drop for Scope {
    fn drop(&mut self) {
        CURRENT.with(|current| {
            current.borrow_mut().pop();
        });
    }
}

impl Context {
    /// A context with `standards` and no material library yet.
    pub fn new(standards: Standards) -> Self {
        Self {
            standards: Arc::new(standards),
            help: Err("The shipped help/ folder has not been loaded".into()),
            materials: Err(
                "the material library was not loaded: the program loads the shipped library's materials/ folder before it builds a 3D model"
                    .into(),
            ),
            generators: Err(
                "the shipped generators were not loaded: the program reads the shipped library's generators/ folder before it builds a 3D model"
                    .into(),
            ),
            parts: Err(
                "the shipped part files were not loaded: the program reads the shipped library's parts/ folder before it builds a 3D model"
                    .into(),
            ),
            showcase: Err(
                "the showcase parts were not loaded: the program reads the shipped library's showcase/ folder before it builds the showcase"
                    .into(),
            ),
            artwork: Arc::default(),
        }
    }

    #[must_use]
    pub fn with_help(mut self, help: std::result::Result<crate::help::Index, String>) -> Self {
        self.help = help.map(Arc::new);
        self
    }

    pub fn help(&self) -> Result<&crate::help::Index> {
        self.help
            .as_deref()
            .map_err(|why| Error::Invalid(why.clone()))
    }

    /// This context with the installed marking artwork, by id.
    #[must_use]
    pub fn with_artwork(mut self, artwork: std::collections::BTreeMap<String, Arc<str>>) -> Self {
        self.artwork = Arc::new(artwork);
        self
    }

    /// The installed marking artwork `id` (SVG text), if any.
    pub fn artwork(&self, id: &str) -> Option<&Arc<str>> {
        self.artwork.get(id)
    }

    /// This context with the showcase's parts, or why reading them failed.
    #[must_use]
    pub fn with_showcase(
        mut self,
        showcase: std::result::Result<crate::library::showcase_parts::ShowcaseParts, String>,
    ) -> Self {
        self.showcase = showcase.map(Arc::new);
        self
    }

    /// The showcase's parts, or why they are not there.
    pub fn showcase(&self) -> Result<&crate::library::showcase_parts::ShowcaseParts> {
        self.showcase
            .as_deref()
            .map_err(|why| Error::Invalid(why.clone()))
    }

    /// The bytes of the shipped part file of SHA-256 `hash`, from any
    /// shipped generator bundle.
    pub fn bundled_part(&self, hash: crate::ids::ContentHash) -> Option<&Arc<[u8]>> {
        self.generators
            .as_ref()
            .ok()?
            .iter()
            .find_map(|g| g.part(hash))
    }

    /// This context with the shipped part files, or why reading them
    /// failed.
    #[must_use]
    pub fn with_parts(mut self, parts: std::result::Result<Vec<ShippedPart>, String>) -> Self {
        self.parts = parts.map(Arc::new);
        self
    }

    /// The shipped part file `name`, or why it is not there.
    pub fn part(&self, name: &str) -> Result<&ShippedPart> {
        let shipped = self
            .parts
            .as_ref()
            .map_err(|why| Error::Invalid(why.clone()))?;
        shipped.iter().find(|p| p.name == name).ok_or_else(|| {
            Error::NotFound(format!(
                "no part file {name} is shipped in the library's parts/ folder"
            ))
        })
    }

    /// This context with the shipped generator bundles, or why reading
    /// them failed.
    #[must_use]
    pub fn with_generators(
        mut self,
        generators: std::result::Result<Vec<ShippedGenerator>, String>,
    ) -> Self {
        self.generators = generators.map(Arc::new);
        self
    }

    /// The shipped generator bundle `name`, or why it is not there.
    pub fn generator(&self, name: &str) -> Result<&ShippedGenerator> {
        let shipped = self
            .generators
            .as_ref()
            .map_err(|why| Error::Invalid(why.clone()))?;
        shipped.iter().find(|g| g.name == name).ok_or_else(|| {
            let names: Vec<&str> = shipped.iter().map(|g| g.name.as_str()).collect();
            Error::NotFound(format!(
                "no generator {name} is shipped; shipped: {}",
                if names.is_empty() {
                    "none".to_owned()
                } else {
                    names.join(", ")
                }
            ))
        })
    }

    /// This context with the material library, or why it failed to load.
    /// The library is kept for the rest of the program (see `materials`).
    #[must_use]
    pub fn with_materials(
        mut self,
        materials: std::result::Result<MaterialLibrary, String>,
    ) -> Self {
        self.materials = materials.map(|library| &*Box::leak(Box::new(library)));
        self
    }

    pub fn standards(&self) -> &Arc<Standards> {
        &self.standards
    }

    /// The material library, or why it is not there.
    pub fn materials(&self) -> Result<&'static MaterialLibrary> {
        self.materials
            .as_ref()
            .copied()
            .map_err(|why| Error::Invalid(why.clone()))
    }

    /// Make this context current on this thread until the scope ends.
    pub fn enter(self: &Arc<Self>) -> Scope {
        CURRENT.with(|current| current.borrow_mut().push(Arc::clone(self)));
        Scope {
            _thread: std::marker::PhantomData,
        }
    }

    /// The context current on this thread: what a worker thread enters to
    /// go on with its parent's.
    pub fn current() -> Result<Arc<Self>> {
        CURRENT
            .with(|current| current.borrow().last().cloned())
            .ok_or_else(|| {
                Error::NotFound(
                    "no context: the program hands its engine the shipped standards and materials before it uses them"
                        .into(),
                )
            })
    }

    /// The repository's shipped standards and materials as test builds
    /// compile them in, made once per test process: a fixture, never in
    /// the product.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn fixture() -> Result<Arc<Self>> {
        static FIXTURE: std::sync::OnceLock<std::result::Result<Arc<Context>, String>> =
            std::sync::OnceLock::new();
        FIXTURE
            .get_or_init(|| {
                let materials = fixture::materials().map_err(|e| e.to_string());
                fixture::shipped()
                    .map(|standards| {
                        Arc::new(
                            Context::new(standards)
                                .with_help(fixture::finding_help())
                                .with_materials(materials)
                                .with_generators(Ok(fixture::generators()))
                                .with_parts(Ok(fixture::parts()))
                                .with_showcase(fixture::showcase()),
                        )
                    })
                    .map_err(|e| e.to_string())
            })
            .clone()
            .map_err(Error::Invalid)
    }
}

/// `work` with this thread's current context entered, for another thread
/// to run: a worker reads the same standards and materials as the thread
/// that started it.
pub fn carried<T>(work: impl FnOnce() -> T + Send) -> impl FnOnce() -> T + Send {
    let context = Context::current().ok();
    move || {
        let _context = context.as_ref().map(|c| c.enter());
        work()
    }
}

/// The standards of the current context ([`Context::current`]).
pub fn get() -> Result<Arc<Standards>> {
    Context::current().map(|context| Arc::clone(&context.standards))
}

/// The families that build on demand.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GenericFamily {
    Tie,
    ZeroOhm,
    Header,
    Resistor,
    Capacitor,
    Inductor,
    Led,
    Diode,
    /// Aluminium electrolytic capacitors, SMD and radial.
    Electrolytic,
    /// Moulded tantalum chip capacitors, cases A to E.
    Tantalum,
}

impl GenericFamily {
    /// The family's name as the grammar writes it (`header`).
    pub fn name(self) -> &'static str {
        match self {
            Self::Tie => "tie",
            Self::ZeroOhm => "zero_ohm",
            Self::Header => "header",
            Self::Resistor => "resistor",
            Self::Capacitor => "capacitor",
            Self::Inductor => "inductor",
            Self::Led => "led",
            Self::Diode => "diode",
            Self::Electrolytic => "electrolytic",
            Self::Tantalum => "tantalum",
        }
    }
}

/// One family's declared patterns, and example texts each building a part.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FamilyPatterns {
    pub family: GenericFamily,
    /// The generator that makes this family's parts: its description's
    /// `id`.
    pub generator: String,
    /// The category path (`categories.json`) a part of the family is
    /// filed under.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// The parameters a preset of the generator must have to serve this
    /// family: a size code or a listed package chooses among these.
    #[serde(default)]
    pub presets: crate::library::generated::GeneratorParams,
    /// Parameters every part of the family is given on top of its preset
    /// (an inductor on the ferrite bead's body: `part` = `inductor`).
    #[serde(default)]
    pub params: crate::library::generated::GeneratorParams,
    /// The parameters a count or length slot fills, by slot name; a slot
    /// not listed fills the parameter of its own name.
    #[serde(default)]
    pub slots: std::collections::BTreeMap<String, Vec<String>>,
    /// The part's name, with `{slot}` for what the text gave
    /// (`Pin header {rows}×{columns} {pitch} mm`).
    pub label: String,
    /// The two length parameters a body badge shows as `length × width`.
    #[serde(default)]
    pub body: Vec<String>,
    pub patterns: Vec<String>,
    pub examples: Vec<String>,
    /// The standard fields, by name, a part of the family selects: each
    /// placed part holds its own values of them (the chat's and the Place
    /// palette's "4.7k").
    #[serde(default)]
    pub fields: Vec<String>,
    /// What a placed part shows as its value: alternatives over `fields`
    /// (`{Capacitance} {Rated voltage}`, then `{Capacitance}`), the first
    /// filled one winning.
    #[serde(default)]
    pub value_template: Vec<String>,
}

/// A value slot type (`{value:ohm}`): the standard field it fills, and the
/// suffixes it reads without a unit, so "10k" is a resistance and "100n" a
/// capacitance (`""` is a plain number).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ValueSlot {
    pub slot: String,
    pub field: String,
    pub bare: Vec<String>,
}

/// A word of a search and the words it also means ("button": "tactile").
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Synonym {
    pub word: String,
    pub means: Vec<String>,
}

/// One package alias group: a canonical package name, its equivalent JEDEC,
/// imperial/metric or vendor aliases, and optional nominal body size in µm.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PackageAliasGroup {
    pub canonical: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_um: Option<[u32; 2]>,
}

/// Curated electronics search ontology (`catalog/search-ontology.json`).
/// Uses its own generous bounds ([`MAX_ONTOLOGY_ITEMS`]) independent of the
/// generic-part grammar's 32-item cap.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SearchOntology {
    pub format: u32,
    #[serde(default)]
    pub about: String,
    /// Bidirectional synonym/acronym groups: every term in a group expands to
    /// the other terms in the group.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub equivalents: Vec<Vec<String>>,
    /// Directional query expansions (`"decoupling"` -> `["capacitor", "mlcc"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expansions: Vec<Synonym>,
    /// Package equivalence classes (imperial<->metric chip codes, JEDEC/vendor aliases).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub package_aliases: Vec<PackageAliasGroup>,
    /// Package family prefixes treated as related (e.g. `qfn`/`vqfn`/`wqfn`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub package_families: Vec<Vec<String>>,
    /// Case-insensitive search-mode base unit aliases (e.g. `"v"` -> `"V"`, `"ohm"` -> `"Ω"`).
    /// Prefix case (`m` vs `M`) is preserved separately during search unit parsing.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub unit_aliases: std::collections::BTreeMap<String, String>,
}

impl Default for SearchOntology {
    fn default() -> Self {
        Self {
            format: FORMAT,
            about: String::new(),
            equivalents: Vec::new(),
            expansions: Vec::new(),
            package_aliases: Vec::new(),
            package_families: Vec::new(),
            unit_aliases: std::collections::BTreeMap::new(),
        }
    }
}

/// Bound on search ontology tables (lifted above the 32-item grammar cap).
const MAX_ONTOLOGY_ITEMS: usize = 512;

impl SearchOntology {
    pub fn check(&self) -> Result<()> {
        check_format(self.format, "the search ontology")?;
        let too_many = |what: &str| {
            Error::Limit(format!(
                "the search ontology lists more than {MAX_ONTOLOGY_ITEMS} {what}"
            ))
        };
        if self.equivalents.len() > MAX_ONTOLOGY_ITEMS {
            return Err(too_many("synonym groups"));
        }
        for group in &self.equivalents {
            if group.len() < 2
                || group.len() > MAX_ONTOLOGY_ITEMS
                || group.iter().any(|w| w.trim().is_empty())
            {
                return Err(Error::Invalid(
                    "each search ontology synonym group needs at least two non-empty terms".into(),
                ));
            }
        }
        if self.expansions.len() > MAX_ONTOLOGY_ITEMS {
            return Err(too_many("directional expansions"));
        }
        for exp in &self.expansions {
            if exp.word.trim().is_empty()
                || exp.means.is_empty()
                || exp.means.len() > MAX_ONTOLOGY_ITEMS
                || exp.means.iter().any(|m| m.trim().is_empty())
            {
                return Err(Error::Invalid(
                    "each search ontology expansion needs a word and non-empty target words".into(),
                ));
            }
        }
        if self.package_aliases.len() > MAX_ONTOLOGY_ITEMS {
            return Err(too_many("package alias groups"));
        }
        for pkg in &self.package_aliases {
            if pkg.canonical.trim().is_empty()
                || pkg.aliases.len() > MAX_ONTOLOGY_ITEMS
                || pkg.aliases.iter().any(|a| a.trim().is_empty())
            {
                return Err(Error::Invalid(
                    "each package alias group needs a canonical name and non-empty aliases".into(),
                ));
            }
            if let Some([l, w]) = pkg.body_um
                && (l == 0 || w == 0)
            {
                return Err(Error::Invalid(
                    "a package alias group's body_um dimensions must be positive".into(),
                ));
            }
        }
        if self.package_families.len() > MAX_ONTOLOGY_ITEMS {
            return Err(too_many("package families"));
        }
        for fam in &self.package_families {
            if fam.is_empty()
                || fam.len() > MAX_ONTOLOGY_ITEMS
                || fam.iter().any(|f| f.trim().is_empty())
            {
                return Err(Error::Invalid(
                    "each package family needs non-empty family names".into(),
                ));
            }
        }
        if self.unit_aliases.len() > MAX_ONTOLOGY_ITEMS {
            return Err(too_many("unit aliases"));
        }
        for (alias, canonical) in &self.unit_aliases {
            if alias.trim().is_empty() || canonical.trim().is_empty() {
                return Err(Error::Invalid(
                    "each unit alias needs a non-empty alias and canonical symbol".into(),
                ));
            }
        }
        Ok(())
    }
}

/// A unit a length slot reads, with its scale to metres.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LengthUnit {
    pub symbol: String,
    pub scale: f64,
}

/// The search grammar of generic parts built on demand
/// (`catalog::generic`): its vocabulary and defaults. The matcher that
/// reads it is code.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GenericGrammar {
    pub format: u32,
    #[serde(default)]
    pub about: String,
    pub families: Vec<FamilyPatterns>,
    pub value_slots: Vec<ValueSlot>,
    /// Words people search with that also mean other words
    /// (`catalog::words`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub synonyms: Vec<Synonym>,
    /// The standard field whose choices a `{colour:list}` slot reads.
    pub colour_field: String,
    pub length_units: Vec<LengthUnit>,
    /// A header's pitch when the text gives none, as an exact decimal.
    pub header_pitch_mm: String,
    /// The preset alias a metric size code goes by, `{code}` replaced
    /// (`1608M` is the preset alias `1608 metric`); an imperial code is an
    /// alias as it is written.
    pub metric_alias: String,
}

/// Families, patterns per family, value slots and bare suffixes a grammar
/// may declare.
const MAX_GRAMMAR_ITEMS: usize = 32;

impl GenericGrammar {
    /// Bounds, unique slot names, a parsable default pitch and a valid set
    /// of length units. The patterns themselves are checked by the matcher
    /// (`catalog::generic::check`).
    pub fn check(&self) -> Result<()> {
        check_format(self.format, "the generic-part grammar")?;
        let too_many = |what: &str| {
            Error::Limit(format!(
                "the generic-part grammar lists more than {MAX_GRAMMAR_ITEMS} {what}"
            ))
        };
        if self.families.len() > MAX_GRAMMAR_ITEMS {
            return Err(too_many("families"));
        }
        for family in &self.families {
            if family.patterns.is_empty() || family.patterns.len() > MAX_GRAMMAR_ITEMS {
                return Err(Error::Invalid(format!(
                    "each generic family needs 1–{MAX_GRAMMAR_ITEMS} patterns"
                )));
            }
            if family.examples.len() > MAX_GRAMMAR_ITEMS {
                return Err(too_many("examples of a family"));
            }
            if family.generator.trim().is_empty() || family.label.trim().is_empty() {
                return Err(Error::Invalid(
                    "each generic family names its generator and its part's label".into(),
                ));
            }
            if family.presets.len() + family.params.len() + family.slots.len() > MAX_GRAMMAR_ITEMS
                || family.slots.values().any(|p| p.len() > MAX_GRAMMAR_ITEMS)
                || !(family.body.is_empty() || family.body.len() == 2)
            {
                return Err(Error::Invalid(
                    "a generic family's presets, params and slots are bounded, and its body names two parameters or none".into(),
                ));
            }
        }
        if self.synonyms.len() > MAX_GRAMMAR_ITEMS
            || self.synonyms.iter().any(|s| {
                s.word.trim().is_empty()
                    || s.means.is_empty()
                    || s.means.len() > MAX_GRAMMAR_ITEMS
                    || s.means.iter().any(|m| m.trim().is_empty())
            })
        {
            return Err(Error::Invalid(
                "the generic-part grammar's synonyms need a word and the words it means".into(),
            ));
        }
        if !self.metric_alias.contains("{code}") {
            return Err(Error::Invalid(
                "the generic-part grammar's metric alias needs {code}".into(),
            ));
        }
        if self.value_slots.len() > MAX_GRAMMAR_ITEMS
            || self
                .value_slots
                .iter()
                .any(|s| s.bare.len() > MAX_GRAMMAR_ITEMS)
        {
            return Err(too_many("value slots or bare suffixes"));
        }
        let mut names: Vec<&str> = self.value_slots.iter().map(|s| s.slot.as_str()).collect();
        names.sort_unstable();
        let count = names.len();
        names.dedup();
        if names.len() != count
            || names
                .iter()
                .any(|n| matches!(*n, "" | "length" | "code" | "list"))
        {
            return Err(Error::Invalid(
                "the generic-part grammar's value slots need unique names other than length, code and list".into(),
            ));
        }
        let pitch: Decimal = self.header_pitch_mm.parse().map_err(|_| {
            Error::Invalid(format!(
                "the generic-part grammar's header pitch {} is not a number",
                self.header_pitch_mm
            ))
        })?;
        if pitch.is_zero() || pitch.is_negative() {
            return Err(Error::Invalid(
                "the generic-part grammar's header pitch must be positive".into(),
            ));
        }
        self.length_unit_set().check()
    }

    /// The family a part `generator` made from the complete `params`
    /// belongs to: its generator's, with every parameter of its presets
    /// (with its own params on top) equal; a generator's only family that
    /// names no parameters serves every part it makes.
    pub fn family_of(
        &self,
        generator: &str,
        params: &crate::library::generated::GeneratorParams,
    ) -> Option<&FamilyPatterns> {
        let only = self
            .families
            .iter()
            .filter(|f| f.generator == generator)
            .count()
            == 1;
        self.families.iter().find(|family| {
            let mut wanted = family.presets.clone();
            wanted.extend(family.params.clone());
            family.generator == generator
                && (only || !wanted.is_empty())
                && wanted.iter().all(|(k, v)| params.get(k) == Some(v))
        })
    }

    /// The family a part of `generator` made from `params` belongs to:
    /// [`Self::family_of`], else the one family of that generator that
    /// asks for no preset or parameter (every part of the header
    /// generator is a header).
    pub fn family_for(
        &self,
        generator: &str,
        params: &crate::library::generated::GeneratorParams,
    ) -> Option<&FamilyPatterns> {
        self.family_of(generator, params).or_else(|| {
            let mut open = self.families.iter().filter(|f| {
                f.generator == generator && f.presets.is_empty() && f.params.is_empty()
            });
            match (open.next(), open.next()) {
                (Some(only), None) => Some(only),
                _ => None,
            }
        })
    }

    /// The part's name the family's label gives for `params`: each
    /// `{slot}` filled from the parameter it names (a count as a number, a
    /// length in mm) and `{size}` from the preset's first alias; `None`
    /// when a placeholder has no value.
    pub fn label_for(
        &self,
        family: &FamilyPatterns,
        params: &crate::library::generated::GeneratorParams,
        size: Option<&str>,
    ) -> Option<String> {
        use crate::library::generated::ParamValue;
        let mut text = family.label.clone();
        while let Some(start) = text.find('{') {
            let end = start + text[start..].find('}')?;
            let slot = text[start + 1..end].to_owned();
            let key = family
                .slots
                .get(&slot)
                .and_then(|keys| keys.first())
                .cloned()
                .unwrap_or_else(|| slot.clone());
            let word = match (slot.as_str(), params.get(&key)) {
                ("size", _) => size?.to_owned(),
                (_, Some(ParamValue::Int(n))) if self.length_slot(family, &slot) => {
                    crate::quantity::Decimal::from_f64(*n as f64 / 1e6)
                        .ok()?
                        .to_string()
                }
                (_, Some(ParamValue::Int(n))) => n.to_string(),
                _ => return None,
            };
            text.replace_range(start..=end, &word);
        }
        Some(text)
    }

    /// Whether `slot` reads a length in one of `family`'s patterns.
    fn length_slot(&self, family: &FamilyPatterns, slot: &str) -> bool {
        family
            .patterns
            .iter()
            .any(|p| p.contains(&format!("{{{slot}:length}}")))
    }

    /// The units a length slot reads, the first being the unit a bare
    /// number is in.
    pub fn length_unit_set(&self) -> UnitSet {
        UnitSet {
            dimension: quantity::LENGTH,
            units: self
                .length_units
                .iter()
                .map(|u| UnitOfMeasure {
                    symbol: u.symbol.clone(),
                    aliases: Vec::new(),
                    scale: u.scale,
                    si_prefixes: false,
                })
                .collect(),
        }
    }
}

/// The repository's shipped library, compiled into test builds only.
#[cfg(any(test, feature = "test-fixtures"))]
pub mod fixture {
    use super::*;
    use crate::library::marking::codes::{
        ColourCode, Eia96Code, PreferredSeries, VoltageLetterTables,
    };
    use crate::library::standard_fields::FieldRoles;
    use crate::library::symbol_style::{KindDrawing, SymbolKind, SymbolStyle};

    macro_rules! shipped {
        ($path:literal) => {
            include_str!(concat!("../../../../library/", $path))
        };
    }

    fn parse<T: serde::de::DeserializeOwned>(name: &str, text: &str) -> Result<T> {
        serde_json::from_str(text).map_err(|e| Error::Invalid(format!("library/{name}: {e}")))
    }

    fn mm_to_nm_val(v: &serde_json::Value) -> Option<serde_json::Value> {
        let f = v.as_f64()?;
        crate::units::Nm::from_mm_f64_rounded(f)
            .ok()
            .map(|n| serde_json::Value::from(n.get()))
    }

    fn point_mm_to_nm_val(v: &serde_json::Value) -> Option<serde_json::Value> {
        let arr = v.as_array()?;
        if arr.len() != 2 {
            return None;
        }
        let pt = crate::units::PointNm::from_mm_f64_rounded([arr[0].as_f64()?, arr[1].as_f64()?])
            .ok()?;
        serde_json::to_value(pt).ok()
    }

    fn normalize_legacy_symbol_style(root: &mut serde_json::Value) {
        let Some(obj) = root.as_object_mut() else {
            return;
        };
        for (olds, new) in [
            (&["plate_stroke_mm", "plate_stroke"][..], "plate_stroke_nm"),
            (&["arrow_stroke_mm", "arrow_stroke"][..], "arrow_stroke_nm"),
            (
                &["contact_radius_mm", "contact_radius"][..],
                "contact_radius_nm",
            ),
            (&["label_gap_mm", "label_gap"][..], "label_gap_nm"),
            (
                &["side_label_gap_mm", "side_label_gap"][..],
                "side_label_gap_nm",
            ),
        ] {
            for old in olds {
                if let Some(v) = obj.remove(*old)
                    && let Some(nm) = mm_to_nm_val(&v)
                {
                    obj.insert(new.into(), nm);
                }
            }
        }
        for old in ["arrow_mm", "arrow"] {
            if let Some(v) = obj.remove(old)
                && let Some(arr) = v.as_array()
                && arr.len() == 2
                && let (Some(a), Some(b)) = (mm_to_nm_val(&arr[0]), mm_to_nm_val(&arr[1]))
            {
                obj.insert("arrow_nm".into(), serde_json::Value::Array(vec![a, b]));
            }
        }
        if let Some(v) = obj.remove("rail_designator_mm")
            && let Some(pt) = point_mm_to_nm_val(&v)
        {
            obj.insert("rail_designator".into(), pt);
        } else if let Some(v) = obj.get_mut("rail_designator")
            && let Some(pt) = point_mm_to_nm_val(v)
        {
            *v = pt;
        }
    }

    fn normalize_legacy_draw_ops(ops: &mut [serde_json::Value]) {
        for op in ops {
            let Some(obj) = op.as_object_mut() else {
                continue;
            };
            let kind = obj
                .get("op")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            match kind.as_deref() {
                Some("two_pins") => {
                    for (old, new) in [("left", "left_nm"), ("right", "right_nm")] {
                        if let Some(v) = obj.remove(old)
                            && let Some(nm) = mm_to_nm_val(&v)
                        {
                            obj.insert(new.into(), nm);
                        }
                    }
                }
                Some("pin") => {
                    if let Some(v) = obj.get_mut("at")
                        && let Some(pt) = point_mm_to_nm_val(v)
                    {
                        *v = pt;
                    }
                    if let Some(v) = obj.remove("length")
                        && let Some(nm) = mm_to_nm_val(&v)
                    {
                        obj.insert("length_nm".into(), nm);
                    }
                }
                Some("shape") => {
                    if let Some(v) = obj.get_mut("shape")
                        && let Ok(mm_shape) =
                            serde_json::from_value::<crate::geometry::Shape>(v.clone())
                        && let Ok(nm_shape) =
                            crate::library::graphics::ShapeNm::from_mm_rounded(&mm_shape)
                        && let Ok(val) = serde_json::to_value(nm_shape)
                    {
                        *v = val;
                    }
                    if let Some(v) = obj.remove("width")
                        && let Some(nm) = mm_to_nm_val(&v)
                    {
                        obj.insert("width_nm".into(), nm);
                    }
                }
                Some("line") | Some("plate") => {
                    for key in ["a", "b"] {
                        if let Some(v) = obj.get_mut(key)
                            && let Some(pt) = point_mm_to_nm_val(v)
                        {
                            *v = pt;
                        }
                    }
                }
                Some("contact") => {
                    if let Some(v) = obj.get_mut("center")
                        && let Some(pt) = point_mm_to_nm_val(v)
                    {
                        *v = pt;
                    }
                }
                Some("arrow_head") | Some("arrow") => {
                    for key in ["from", "tip"] {
                        if let Some(v) = obj.get_mut(key)
                            && let Some(pt) = point_mm_to_nm_val(v)
                        {
                            *v = pt;
                        }
                    }
                }
                Some("labels") => {
                    for (old, new) in [("top", "top_nm"), ("bottom", "bottom_nm")] {
                        if let Some(v) = obj.remove(old)
                            && let Some(nm) = mm_to_nm_val(&v)
                        {
                            obj.insert(new.into(), nm);
                        }
                    }
                }
                Some("side_labels") => {
                    if let Some(v) = obj.get_mut("at")
                        && let Some(pt) = point_mm_to_nm_val(v)
                    {
                        *v = pt;
                    }
                }
                Some("rail_labels") => {
                    if let Some(v) = obj.remove("y")
                        && let Some(nm) = mm_to_nm_val(&v)
                    {
                        obj.insert("y_nm".into(), nm);
                    }
                }
                Some("styled") => {
                    if let Some(nested) =
                        obj.get_mut("ops").and_then(serde_json::Value::as_array_mut)
                    {
                        normalize_legacy_draw_ops(nested);
                    }
                }
                _ => {}
            }
        }
    }

    /// Parse `standards/symbols/style.json`, trying the migrated nm schema
    /// first and falling back to normalizing pre-migration mm fields in test
    /// builds only while `v02/library-data` is not yet merged.
    fn parse_symbol_style(name: &str, text: &str) -> Result<SymbolStyle> {
        if let Ok(style) = serde_json::from_str::<SymbolStyle>(text) {
            return Ok(style);
        }
        let mut val: serde_json::Value = serde_json::from_str(text)
            .map_err(|e| Error::Invalid(format!("library/{name}: {e}")))?;
        normalize_legacy_symbol_style(&mut val);
        serde_json::from_value::<SymbolStyle>(val)
            .map_err(|e| Error::Invalid(format!("library/{name}: {e}")))
    }

    /// Parse `standards/symbols/<kind>.json`, trying the migrated nm schema
    /// first and falling back to normalizing pre-migration mm fields in test
    /// builds only while `v02/library-data` is not yet merged.
    fn parse_kind_drawing(name: &str, text: &str) -> Result<KindDrawing> {
        if let Ok(drawing) = serde_json::from_str::<KindDrawing>(text) {
            return Ok(drawing);
        }
        let mut val: serde_json::Value = serde_json::from_str(text)
            .map_err(|e| Error::Invalid(format!("library/{name}: {e}")))?;
        if let Some(ops) = val.get_mut("ops").and_then(serde_json::Value::as_array_mut) {
            normalize_legacy_draw_ops(ops);
        }
        serde_json::from_value::<KindDrawing>(val)
            .map_err(|e| Error::Invalid(format!("library/{name}: {e}")))
    }

    /// The symbol drawing file of each drawn kind (the box kinds are laid
    /// out from their pins).
    const SYMBOLS: [(SymbolKind, &str); 20] = [
        (
            SymbolKind::Resistor,
            shipped!("standards/symbols/resistor.json"),
        ),
        (
            SymbolKind::Capacitor,
            shipped!("standards/symbols/capacitor.json"),
        ),
        (
            SymbolKind::PolarisedCapacitor,
            shipped!("standards/symbols/polarised_capacitor.json"),
        ),
        (
            SymbolKind::Inductor,
            shipped!("standards/symbols/inductor.json"),
        ),
        (
            SymbolKind::FerriteBead,
            shipped!("standards/symbols/ferrite_bead.json"),
        ),
        (SymbolKind::Diode, shipped!("standards/symbols/diode.json")),
        (SymbolKind::Zener, shipped!("standards/symbols/zener.json")),
        (
            SymbolKind::Schottky,
            shipped!("standards/symbols/schottky.json"),
        ),
        (SymbolKind::Led, shipped!("standards/symbols/led.json")),
        (
            SymbolKind::Crystal,
            shipped!("standards/symbols/crystal.json"),
        ),
        (SymbolKind::Fuse, shipped!("standards/symbols/fuse.json")),
        (
            SymbolKind::Switch,
            shipped!("standards/symbols/switch.json"),
        ),
        (
            SymbolKind::Pushbutton,
            shipped!("standards/symbols/pushbutton.json"),
        ),
        (
            SymbolKind::TestPoint,
            shipped!("standards/symbols/test_point.json"),
        ),
        (
            SymbolKind::NpnBjt,
            shipped!("standards/symbols/npn_bjt.json"),
        ),
        (
            SymbolKind::PnpBjt,
            shipped!("standards/symbols/pnp_bjt.json"),
        ),
        (
            SymbolKind::NMosfet,
            shipped!("standards/symbols/n_mosfet.json"),
        ),
        (
            SymbolKind::PMosfet,
            shipped!("standards/symbols/p_mosfet.json"),
        ),
        (
            SymbolKind::Ground,
            shipped!("standards/symbols/ground.json"),
        ),
        (SymbolKind::Power, shipped!("standards/symbols/power.json")),
    ];

    /// The standards of the repository's `library/`, parsed as
    /// `sparksmith-io` parses the installed folder.
    /// The repository's shipped material library.
    // Core tests exercise the Issues query before an I/O host exists. Read
    // the same authored fix lines as the installed library. The generation
    // gate checks the complete topic, references and stamps.
    pub fn finding_help() -> std::result::Result<crate::help::Index, String> {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../library/help/topics/findings");
        let mut index = crate::help::Index::new();
        for mut entry in crate::help::finding_entries()? {
            let path = dir.join(format!("{}.md", entry.id.name()));
            let text =
                std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let (front, _) = text
                .strip_prefix("---\n")
                .and_then(|s| s.split_once("\n---\n"))
                .ok_or_else(|| format!("{} has no frontmatter", path.display()))?;
            #[derive(serde::Deserialize)]
            struct Wording {
                fix: String,
                cause: String,
            }
            let words: Wording =
                serde_json::from_str(front).map_err(|e| format!("{}: {e}", path.display()))?;
            if let crate::help::Facts::Finding { fix, cause, .. } = &mut entry.facts {
                *fix = words.fix;
                *cause = words.cause;
            }
            index.insert(entry.id.clone(), entry);
        }
        Ok(index)
    }

    pub fn materials() -> Result<MaterialLibrary> {
        MaterialLibrary::load(|name| match name {
            "package-materials.json" => Ok(shipped!("materials/package-materials.json").into()),
            "board-looks.json" => Ok(shipped!("materials/board-looks.json").into()),
            "finishes.json" => Ok(shipped!("materials/finishes.json").into()),
            "appearance.json" => Ok(shipped!("materials/appearance.json").into()),
            other => Err(Error::NotFound(format!(
                "library/materials/{other} is not a fixture file"
            ))),
        })
    }

    /// The repository's shipped part files a 3D build evaluates for a
    /// package that stored a retired builder's model, as committed.
    pub fn showcase() -> std::result::Result<crate::library::showcase_parts::ShowcaseParts, String>
    {
        crate::library::showcase_parts::ShowcaseParts::parse(include_str!(
            "../../../../library/showcase/parts.json"
        ))
        .map_err(|e| e.to_string())
    }

    /// The repository's shipped part files, as committed.
    pub fn parts() -> Vec<ShippedPart> {
        vec![ShippedPart {
            name: "gct-usb4105".into(),
            bytes: Arc::from(
                &include_bytes!("../../../../library/parts/gct-usb4105.solidcraft")[..],
            ),
        }]
    }

    /// The repository's shipped generator bundles, as committed
    /// (`sparksmith-io` reads and checks the installed folder).
    pub fn generators() -> Vec<ShippedGenerator> {
        macro_rules! bytes {
            ($path:literal) => {
                include_bytes!(concat!("../../../../library/generators/", $path))
            };
        }
        let part = |bytes: &[u8]| (crate::library::bundle::asset_hash(bytes), Arc::from(bytes));
        vec![
            ShippedGenerator {
                name: "chip".into(),
                module: Arc::from(&bytes!("chip/chip.wasm")[..]),
                parts: vec![
                    part(bytes!("chip/parts/chip-capacitor.solidcraft")),
                    part(bytes!("chip/parts/chip-ferrite.solidcraft")),
                    part(bytes!("chip/parts/chip-led.solidcraft")),
                    part(bytes!("chip/parts/chip-resistor.solidcraft")),
                ],
            },
            ShippedGenerator {
                name: "header".into(),
                module: Arc::from(&bytes!("header/header.wasm")[..]),
                parts: vec![part(bytes!("header/parts/pin-header.solidcraft"))],
            },
            ShippedGenerator {
                name: "gull-wing".into(),
                module: Arc::from(&bytes!("gull-wing/gull-wing.wasm")[..]),
                parts: vec![
                    part(bytes!("gull-wing/parts/gull-wing-four-sided.solidcraft")),
                    part(bytes!("gull-wing/parts/gull-wing-two-sided.solidcraft")),
                ],
            },
            ShippedGenerator {
                name: "tht".into(),
                module: Arc::from(&bytes!("tht/tht.wasm")[..]),
                parts: vec![
                    part(bytes!("tht/parts/tht-axial.solidcraft")),
                    part(bytes!("tht/parts/tht-radial.solidcraft")),
                    part(bytes!("tht/parts/tht-radial-formed.solidcraft")),
                    part(bytes!("tht/parts/tht-dip.solidcraft")),
                    part(bytes!("tht/parts/tht-to.solidcraft")),
                    part(bytes!("tht/parts/tht-to-formed.solidcraft")),
                ],
            },
            ShippedGenerator {
                name: "no-lead".into(),
                module: Arc::from(&bytes!("no-lead/no-lead.wasm")[..]),
                parts: vec![
                    part(bytes!("no-lead/parts/dfn.solidcraft")),
                    part(bytes!("no-lead/parts/dfn-ep.solidcraft")),
                    part(bytes!("no-lead/parts/qfn.solidcraft")),
                    part(bytes!("no-lead/parts/qfn-ep.solidcraft")),
                ],
            },
            ShippedGenerator {
                name: "molded".into(),
                module: Arc::from(&bytes!("molded/molded.wasm")[..]),
                parts: vec![
                    part(bytes!("molded/parts/molded-flat.solidcraft")),
                    part(bytes!("molded/parts/molded-flat-band.solidcraft")),
                    part(bytes!("molded/parts/molded-bent.solidcraft")),
                    part(bytes!("molded/parts/molded-bent-band.solidcraft")),
                    part(bytes!("molded/parts/molded-j-lead.solidcraft")),
                    part(bytes!("molded/parts/molded-j-lead-band.solidcraft")),
                    part(bytes!("molded/parts/melf.solidcraft")),
                    part(bytes!("molded/parts/melf-band.solidcraft")),
                ],
            },
            ShippedGenerator {
                name: "grid".into(),
                module: Arc::from(&bytes!("grid/grid.wasm")[..]),
                parts: vec![
                    part(bytes!("grid/parts/grid-ball.solidcraft")),
                    part(bytes!("grid/parts/grid-ball-voids.solidcraft")),
                    part(bytes!("grid/parts/grid-land.solidcraft")),
                    part(bytes!("grid/parts/grid-land-voids.solidcraft")),
                ],
            },
            ShippedGenerator {
                name: "tabbed".into(),
                module: Arc::from(&bytes!("tabbed/tabbed.wasm")[..]),
                parts: vec![
                    part(bytes!("tabbed/parts/tabbed-rows.solidcraft")),
                    part(bytes!("tabbed/parts/tabbed-tab-lead.solidcraft")),
                    part(bytes!("tabbed/parts/tabbed-flange.solidcraft")),
                ],
            },
            ShippedGenerator {
                name: "module".into(),
                module: Arc::from(&bytes!("module/module.wasm")[..]),
                parts: vec![
                    part(bytes!("module/parts/module.solidcraft")),
                    part(bytes!("module/parts/module-castellated.solidcraft")),
                    part(bytes!(
                        "module/parts/module-castellated-diagonal.solidcraft"
                    )),
                    part(bytes!("module/parts/module-diagonal.solidcraft")),
                ],
            },
        ]
    }

    pub fn shipped() -> Result<Standards> {
        let fields = StandardFields::new(
            parse(
                "standard-fields/standard-fields.json",
                shipped!("standard-fields/standard-fields.json"),
            )?,
            parse::<FieldRoles>(
                "standard-fields/roles.json",
                shipped!("standard-fields/roles.json"),
            )?,
        )?;
        let marking = MarkingCodes::new(
            parse::<PreferredSeries>("standards/e96.json", shipped!("standards/e96.json"))?,
            parse::<Eia96Code>("standards/eia-96.json", shipped!("standards/eia-96.json"))?,
            parse::<VoltageLetterTables>(
                "standards/voltage-letters.json",
                shipped!("standards/voltage-letters.json"),
            )?,
            parse::<ColourCode>(
                "standards/colour-code.json",
                shipped!("standards/colour-code.json"),
            )?,
        )?;
        let generic: GenericGrammar = parse(
            "catalog/generic-families.json",
            shipped!("catalog/generic-families.json"),
        )?;
        generic.check()?;
        let style: SymbolStyle = parse_symbol_style(
            "standards/symbols/style.json",
            shipped!("standards/symbols/style.json"),
        )?;
        let kinds = SYMBOLS
            .iter()
            .map(|(kind, text)| parse_kind_drawing(kind.label(), text))
            .collect::<Result<Vec<_>>>()?;
        let symbols = SymbolDrawings::new(style, kinds)?;
        let categories: Categories = parse(
            "catalog/categories.json",
            shipped!("catalog/categories.json"),
        )?;
        let pairs = parse(
            "standards/differential-pairs.json",
            shipped!("standards/differential-pairs.json"),
        )?;
        let search_ontology: SearchOntology = parse(
            "catalog/search-ontology.json",
            shipped!("catalog/search-ontology.json"),
        )?;
        search_ontology.check()?;
        Standards::new(
            fields,
            marking,
            generic,
            symbols,
            categories,
            pairs,
            search_ontology,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;

    /// The resistor families the engine's own standards declare, read
    /// inside its context as its calls read them.
    fn resistors(engine: &Engine) -> Result<usize> {
        let _scope = engine.enter_context();
        Ok(get()?
            .generic
            .families
            .iter()
            .filter(|family| family.family == GenericFamily::Resistor)
            .count())
    }

    /// Two engines in one process, handed different standards, answer the
    /// same query each by its own.
    #[test]
    fn two_engines_with_different_standards_answer_differently() -> Result<()> {
        let shipped = Context::fixture()?;
        let mut fewer = (**shipped.standards()).clone();
        fewer
            .generic
            .families
            .retain(|family| family.family != GenericFamily::Resistor);
        let fewer = Arc::new(Context::new(fewer));
        let mut a = Engine::default();
        a.set_context(Arc::clone(&shipped));
        let mut b = Engine::default();
        b.set_context(fewer);
        assert!(resistors(&a)? > 0);
        assert_eq!(resistors(&b)?, 0);
        // And again, so neither changed what the other reads.
        assert!(resistors(&a)? > 0);
        Ok(())
    }

    /// Nothing is installed for the process: outside an engine's call and
    /// with no context entered, a standard is refused, not made up.
    #[test]
    fn without_a_context_a_standard_is_refused() -> Result<()> {
        assert!(get().is_err());
        let context = Context::fixture()?;
        {
            let _scope = context.enter();
            assert!(get().is_ok());
        }
        assert!(get().is_err());
        Ok(())
    }

    #[test]
    fn a_worker_carries_its_parents_context() -> Result<()> {
        let context = Context::fixture()?;
        let _scope = context.enter();
        let worker = std::thread::spawn(carried(|| get().is_ok()));
        assert_eq!(worker.join().ok(), Some(true));
        let bare = std::thread::spawn(|| get().is_ok());
        assert_eq!(bare.join().ok(), Some(false));
        Ok(())
    }
}
