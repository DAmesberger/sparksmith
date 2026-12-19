//! The one-line catalog query: free text, reserved filters and unit-aware
//! field predicates.
//!
//! Field keys are data. A key resolves against the names of the field
//! definitions in the indexed library and against the unit texts of their
//! quantity kinds; the code has no field names, units or categories of its
//! own. Values are read by [`quantity::parse`] and [`fields::parse_value`],
//! including RKM notation whose letters come from the field's own unit set.
use crate::diagnostics::{Error, Result};
use crate::fields::{self, FieldValue, QuantityKind, ValueType};
use crate::ids::{ChoiceId, DefinitionId, Revision};
use crate::library::{Definition, Drafts, Library};
use crate::quantity;
use crate::units::{LengthUnit, parse_length};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// Bytes of one query, checked before parsing.
pub const MAX_QUERY: usize = sparksmith_hub_contract::limits::MAX_QUERY;
/// Terms of one query.
pub const MAX_TERMS: usize = 16;
/// Field names listed in an unknown-key message.
const MAX_LISTED: usize = 8;

/// Relative tolerance of an equality test between two SI values, so that
/// `4k7` and `4.7 kΩ` compare equal after floating-point scaling.
const EQUAL_RELATIVE: f64 = 1e-9;

/// A failed parse: the offending term and why. Displayed as
/// `term: message`, e.g. `V>=10k: 10 k has no unit of voltage`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct QueryError {
    pub term: String,
    pub message: String,
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.term, self.message)
    }
}

impl std::error::Error for QueryError {}

impl From<QueryError> for Error {
    fn from(error: QueryError) -> Self {
        Error::Invalid(error.to_string())
    }
}

/// A quantity kind as the query sees it: its unit set and display name.
#[derive(Clone, Debug)]
pub struct VocabularyKind {
    pub name: String,
    pub quantity: QuantityKind,
}

/// One field lineage the query can name, at its latest revision.
#[derive(Clone, Debug)]
pub struct VocabularyField {
    pub field: DefinitionId,
    pub name: String,
    pub value_type: ValueType,
    pub kind: Option<VocabularyKind>,
}

/// The field definitions a query resolves keys against.
#[derive(Clone, Debug, Default)]
pub struct Vocabulary {
    pub fields: Vec<VocabularyField>,
}

impl Vocabulary {
    /// Every field lineage of a library at its latest revision, with the
    /// quantity kind that revision names. Fields whose kind is missing are
    /// left out; they cannot be compared.
    pub fn of(library: &Library) -> Self {
        let mut latest: BTreeMap<DefinitionId, &crate::library::Published<_>> = BTreeMap::new();
        for field in &library.fields {
            let newer = latest
                .get(&field.id)
                .is_none_or(|known| known.revision < field.revision);
            if newer {
                latest.insert(field.id, field);
            }
        }
        let fields = latest
            .into_values()
            .filter_map(|field| {
                let kind = match field.definition.value_type.kind() {
                    Some(r) => {
                        let kind = library.quantity_kind(r)?;
                        Some(VocabularyKind {
                            name: kind.meta.name.clone(),
                            quantity: kind.definition.clone(),
                        })
                    }
                    None => None,
                };
                Some(VocabularyField {
                    field: field.id,
                    name: field.meta.name.clone(),
                    value_type: field.definition.value_type.clone(),
                    kind,
                })
            })
            .collect();
        Self { fields }
    }

    /// Like [`Self::of`], also including draft-only field lineages from `drafts`
    /// so typed predicates (e.g. `V:3.3V`) resolve against unpublished draft
    /// Part specs that reference pending draft fields.
    pub fn of_with_drafts(library: &Library, drafts: &Drafts) -> Self {
        let mut vocab = Self::of(library);
        for draft in &drafts.items {
            let Definition::Field(field) = &draft.definition else {
                continue;
            };
            if vocab.field(draft.id).is_some() {
                continue;
            }
            let kind = match field.value_type.kind() {
                Some(r) => {
                    let Some((name, quantity)) = library
                        .quantity_kind(r)
                        .map(|k| (k.meta.name.clone(), k.definition.clone()))
                        .or_else(|| {
                            drafts
                                .get(r.id)
                                .filter(|d| d.pending() == Some(r.revision))
                                .and_then(|d| match &d.definition {
                                    Definition::QuantityKind(k) => {
                                        Some((d.meta.name.clone(), k.clone()))
                                    }
                                    _ => None,
                                })
                        })
                    else {
                        continue;
                    };
                    Some(VocabularyKind { name, quantity })
                }
                None => None,
            };
            vocab.fields.push(VocabularyField {
                field: draft.id,
                name: draft.meta.name.clone(),
                value_type: field.value_type.clone(),
                kind,
            });
        }
        vocab
    }

    pub fn field(&self, id: DefinitionId) -> Option<&VocabularyField> {
        self.fields.iter().find(|f| f.field == id)
    }
}

/// A comparison operator of a field predicate.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Eq,
    Lt,
    Le,
    Gt,
    Ge,
}

impl Op {
    fn symbol(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::Lt => "<",
            Self::Le => "≤",
            Self::Gt => ">",
            Self::Ge => "≥",
        }
    }
    /// `value op bound`.
    pub fn holds(self, value: f64, bound: f64) -> bool {
        match self {
            Self::Eq => approx_equal(value, bound),
            Self::Lt => value < bound && !approx_equal(value, bound),
            Self::Le => value <= bound || approx_equal(value, bound),
            Self::Gt => value > bound && !approx_equal(value, bound),
            Self::Ge => value >= bound || approx_equal(value, bound),
        }
    }
}

pub(crate) fn approx_equal(a: f64, b: f64) -> bool {
    a == b || (a - b).abs() <= EQUAL_RELATIVE * a.abs().max(b.abs())
}

/// What a predicate checks on one field value. Quantities and bounds are SI.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(tag = "test", rename_all = "snake_case")]
pub enum Test {
    /// A quantity or integer compared with a bound; a range field's
    /// interval reaches the bound (`≥` its maximum, `≤` its minimum).
    Compare {
        op: Op,
        value: f64,
    },
    /// A quantity or integer inside `min ..= max`; a range field's
    /// interval covers it.
    Between {
        min: f64,
        max: f64,
    },
    /// Tolerance magnitudes compared side by side: `tol≤1%` is met by ±0.5 %.
    Tolerance {
        op: Op,
        minus: f64,
        plus: f64,
    },
    Choice {
        choice: ChoiceId,
    },
    Boolean {
        value: bool,
    },
    /// Case-folded substring of a text field.
    Contains {
        text: String,
    },
}

impl Test {
    /// Whether `value` meets this test.
    pub fn accepts(&self, value: &FieldValue) -> bool {
        match (self, value) {
            (Self::Compare { op, value: bound }, FieldValue::Quantity { si, .. }) => {
                op.holds(si.to_f64(), *bound)
            }
            (Self::Compare { op, value: bound }, FieldValue::Integer(v)) => {
                op.holds(*v as f64, *bound)
            }
            (Self::Compare { op, value: bound }, FieldValue::Range { min, max }) => match op {
                Op::Eq => min.to_f64() <= *bound && max.to_f64() >= *bound,
                Op::Gt | Op::Ge => op.holds(max.to_f64(), *bound),
                Op::Lt | Op::Le => op.holds(min.to_f64(), *bound),
            },
            (Self::Between { min, max }, FieldValue::Quantity { si, .. }) => {
                Op::Ge.holds(si.to_f64(), *min) && Op::Le.holds(si.to_f64(), *max)
            }
            (Self::Between { min, max }, FieldValue::Integer(v)) => {
                Op::Ge.holds(*v as f64, *min) && Op::Le.holds(*v as f64, *max)
            }
            (
                Self::Between { min, max },
                FieldValue::Range {
                    min: low,
                    max: high,
                },
            ) => Op::Le.holds(low.to_f64(), *min) && Op::Ge.holds(high.to_f64(), *max),
            (Self::Tolerance { op, minus, plus }, FieldValue::Tolerance { minus: m, plus: p }) => {
                op.holds(m.to_f64(), *minus) && op.holds(p.to_f64(), *plus)
            }
            (Self::Choice { choice }, FieldValue::Enum(id)) => choice == id,
            (Self::Boolean { value }, FieldValue::Boolean(v)) => value == v,
            (Self::Contains { text }, FieldValue::Text(v)) => fold(v).contains(text.as_str()),
            _ => false,
        }
    }
}

/// One field a predicate or bare value applies to.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct FieldTest {
    pub field: DefinitionId,
    pub test: Test,
    /// The value type the predicate value was read in (the field's latest
    /// revision). A Part's rated value is compared with it through
    /// `fields::satisfies`.
    #[serde(skip)]
    pub value_type: Option<ValueType>,
    /// How the chip shows this reading, e.g. `Resistance ≥ 10 kΩ`.
    pub display: String,
    /// A bare value written without its unit (`100n`, `10k`): it names a
    /// value, so on a Part it meets an exact nominal only, never a rating
    /// (`100n` is not "rated at least 100 nV").
    #[serde(skip)]
    pub unitless: bool,
}

/// The reserved completeness and smart-part capability badges `has:` and `missing:` name.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Badge {
    Symbol,
    Footprint,
    Model,
    Mpn,
    Pinout,
    Blueprint,
    PinRules,
    MatingPorts,
    Spice,
    DigitalSim,
    Ibis,
    Touchstone,
    Thermal,
}

impl Badge {
    /// Core readiness badges always shown in compact UI rows.
    pub const CORE: [Self; 4] = [Self::Symbol, Self::Footprint, Self::Model, Self::Mpn];
    /// Additive smart-part capability badges shown when present.
    pub const CAPABILITIES: [Self; 9] = [
        Self::Pinout,
        Self::Blueprint,
        Self::PinRules,
        Self::MatingPorts,
        Self::Spice,
        Self::DigitalSim,
        Self::Ibis,
        Self::Touchstone,
        Self::Thermal,
    ];
    pub const ALL: [Self; 13] = [
        Self::Symbol,
        Self::Footprint,
        Self::Model,
        Self::Mpn,
        Self::Pinout,
        Self::Blueprint,
        Self::PinRules,
        Self::MatingPorts,
        Self::Spice,
        Self::DigitalSim,
        Self::Ibis,
        Self::Touchstone,
        Self::Thermal,
    ];

    /// Canonical snake_case key matching [`super::Badges`] field names.
    pub fn key(self) -> &'static str {
        match self {
            Self::Symbol => "symbol",
            Self::Footprint => "footprint",
            Self::Model => "model",
            Self::Mpn => "mpn",
            Self::Pinout => "pinout",
            Self::Blueprint => "blueprint",
            Self::PinRules => "pin_rules",
            Self::MatingPorts => "mating_ports",
            Self::Spice => "spice",
            Self::DigitalSim => "digital_sim",
            Self::Ibis => "ibis",
            Self::Touchstone => "touchstone",
            Self::Thermal => "thermal",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Symbol => "sym",
            Self::Footprint => "fp",
            Self::Model => "3D",
            Self::Mpn => "MPN",
            Self::Pinout => "Pinout",
            Self::Blueprint => "Blueprint",
            Self::PinRules => "Pin rules",
            Self::MatingPorts => "Ports",
            Self::Spice => "SPICE",
            Self::DigitalSim => "Digital",
            Self::Ibis => "IBIS",
            Self::Touchstone => "S-param",
            Self::Thermal => "Thermal",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match fold(text).as_str() {
            "symbol" | "sym" => Some(Self::Symbol),
            "footprint" | "fp" => Some(Self::Footprint),
            "3d" | "model" => Some(Self::Model),
            "mpn" => Some(Self::Mpn),
            "pinout" | "pins" | "pin" => Some(Self::Pinout),
            "blueprint" | "blueprints" | "bp" | "block" => Some(Self::Blueprint),
            "pin_rules" | "pin-rules" | "pinrules" | "rules" => Some(Self::PinRules),
            "mating_ports" | "mating-ports" | "matingports" | "ports" | "port" => {
                Some(Self::MatingPorts)
            }
            "spice" => Some(Self::Spice),
            "digital_sim" | "digital-sim" | "digitalsim" | "digital" | "verilog" | "vhdl"
            | "verilog_ams" | "verilog-ams" => Some(Self::DigitalSim),
            "ibis" => Some(Self::Ibis),
            "touchstone" | "sparam" | "s-param" | "s_param" => Some(Self::Touchstone),
            "thermal" => Some(Self::Thermal),
            _ => None,
        }
    }
}

/// One parsed term. Terms are ANDed.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(tag = "term", rename_all = "snake_case")]
pub enum Term {
    /// Case-folded text matched against names, descriptions, package labels
    /// and field texts.
    Text { text: String },
    /// A bare value such as `10k`: its text, or any field reading it fits.
    Value {
        text: String,
        readings: Vec<FieldTest>,
    },
    /// `key op value`: any of the fields the key resolves to meets its test.
    Field { key: String, tests: Vec<FieldTest> },
    /// `pkg:` — a text match on package names only; it implies nothing
    /// about compatibility.
    Package { text: String },
    /// `has:` and `missing:`.
    Has { badge: Badge, present: bool },
    /// `src:project`: the open project's own lineages.
    Project,
    /// `src:library`: local library folders' entries.
    Library,
    /// `src:online`: an online registry's entries.
    Online,
    /// `kind:component` — generic component entries only.
    Components,
    /// `kind:part` — exact manufacturer Part entries only.
    Parts,
    /// `mpn:` — a case-folded text match on the manufacturer part number
    /// only.
    Mpn { text: String },
    /// `gen:header`, `gen:resistor`, `gen:chip`: parts a
    /// generator made, by the generator's id, the generic family or the
    /// preset, each matched whole and case-folded.
    Generator { text: String },
    /// `implements:12/3` or `implements:12`: project Parts pinning that
    /// exact component revision, or any revision of that lineage. Identity,
    /// never a name; a folder entry's ids are catalog-local and never match.
    Implements {
        component: DefinitionId,
        revision: Option<Revision>,
    },
    /// `pins:14`, `pins>=8`: the package's lead count (an exposed pad is
    /// not a lead).
    Pins { op: Op, count: u32 },
    /// `pitch:0.5`, `pitch<=0.65mm`, `pitch:50mil`: the lead pitch in mm.
    Pitch { op: Op, mm: f64 },
    /// `body:5x5`, `body:4.9x3.9x1.75`: the body length × width (×
    /// height) in mm, within [`BODY_TOLERANCE_MM`], either way round in
    /// the plane.
    Body { size: Vec<f64> },
    /// `pkg:i0402` or `pkg:m0402`: a chip size code in one system only.
    /// A bare `pkg:0402` matches both meanings (and package labels).
    SizeCode { system: SizeSystem, code: String },
    /// Soft/preferred pin count hint from natural tokens like `16-pin` or `16 pin`.
    /// Boosts entries matching `count` pins without hard-rejecting when other
    /// terms match.
    PinHint { count: u32, text: String },
}

/// Which size-code system a `pkg:i…` / `pkg:m…` filter names.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SizeSystem {
    Imperial,
    Metric,
}

/// How far a `body:` size may be from the typed body, in mm.
pub const BODY_TOLERANCE_MM: f64 = 0.05;
/// How far a `pitch:` value may be from the typed pitch, in mm.
pub const PITCH_TOLERANCE_MM: f64 = 0.005;

impl Op {
    /// `value op bound` with an absolute tolerance on equality and at the
    /// bound.
    pub fn holds_within(self, value: f64, bound: f64, tolerance: f64) -> bool {
        let near = (value - bound).abs() <= tolerance;
        match self {
            Self::Eq => near,
            Self::Lt => value < bound && !near,
            Self::Le => value <= bound || near,
            Self::Gt => value > bound && !near,
            Self::Ge => value >= bound || near,
        }
    }
}

impl Term {
    /// How the palette shows this term as a chip.
    pub fn chip(&self) -> String {
        match self {
            Self::Text { text } => format!("“{text}”"),
            Self::Value { text, readings } => {
                let mut shown: Vec<&str> = readings.iter().map(|r| r.display.as_str()).collect();
                shown.dedup();
                shown.push(text);
                shown.join(" or ")
            }
            Self::Field { tests, .. } => {
                let mut shown: Vec<&str> = tests.iter().map(|t| t.display.as_str()).collect();
                shown.dedup();
                shown.join(" or ")
            }
            Self::Package { text } => format!("pkg: {text}"),
            Self::Has { badge, present } => {
                format!(
                    "{} {}",
                    if *present { "has" } else { "missing" },
                    badge.label()
                )
            }
            Self::Project => "in this project".into(),
            Self::Library => "in library folders".into(),
            Self::Online => "online".into(),
            Self::Components => "components".into(),
            Self::Parts => "Parts".into(),
            Self::Mpn { text } => format!("MPN: {text}"),
            Self::Generator { text } => format!("made by {text}"),
            Self::Implements {
                component,
                revision,
            } => match revision {
                Some(revision) => format!("implements {component} {revision}"),
                None => format!("implements {component}"),
            },
            Self::Pins { op, count } => format!("pins {} {count}", op_text(*op)),
            Self::Pitch { op, mm } => format!("pitch {} {} mm", op_text(*op), short(*mm)),
            Self::Body { size } => format!(
                "body {} mm",
                size.iter()
                    .map(|v| short(*v))
                    .collect::<Vec<_>>()
                    .join(" × ")
            ),
            Self::SizeCode { system, code } => format!(
                "pkg: {code} {}",
                match system {
                    SizeSystem::Imperial => "imperial",
                    SizeSystem::Metric => "metric",
                }
            ),
            Self::PinHint { count, .. } => format!("{count}-pin"),
        }
    }
}

/// `:` reads as equality in a chip.
fn op_text(op: Op) -> &'static str {
    match op {
        Op::Eq => "=",
        other => other.symbol(),
    }
}

/// A length without trailing zeros.
fn short(v: f64) -> String {
    let text = format!("{v:.4}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    text.to_owned()
}

/// A parsed query.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct CatalogQuery {
    pub terms: Vec<Term>,
}

impl CatalogQuery {
    pub fn chips(&self) -> Vec<String> {
        self.terms.iter().map(Term::chip).collect()
    }
    /// Whether any term ranks by text.
    pub fn has_text(&self) -> bool {
        self.terms
            .iter()
            .any(|t| matches!(t, Term::Text { .. } | Term::Value { .. }))
    }
}

/// Case folding for matching: lower case, with the micro sign and the Greek
/// small letter mu treated as one letter, and the multiplication sign as
/// the letter x ("2x5" finds "Pin header 2×5").
pub fn fold(text: &str) -> String {
    text.to_lowercase()
        .replace('\u{b5}', "\u{3bc}")
        .replace('\u{d7}', "x")
}

/// Reserved filter keys, checked before field names and units: a field
/// named like one of them is reached through a shorter prefix (`kin:`).
pub const RESERVED: &[&str] = &[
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
/// Reserved keys that name data arriving with library labels and
/// lifecycle records.
const LATER: &[&str] = &["tag", "shelf", "life"];

/// Parse one query line against a vocabulary.
pub fn parse_query(
    text: &str,
    vocabulary: &Vocabulary,
) -> std::result::Result<CatalogQuery, QueryError> {
    if text.len() > MAX_QUERY {
        return Err(QueryError {
            term: String::new(),
            message: format!("a query is at most {MAX_QUERY} bytes"),
        });
    }
    let tokens = reglued_tokens(text).map_err(|message| QueryError {
        term: text.trim().into(),
        message,
    })?;
    if tokens.len() > MAX_TERMS {
        return Err(QueryError {
            term: String::new(),
            message: format!("a query has at most {MAX_TERMS} terms"),
        });
    }
    let mut terms = Vec::new();
    for (token, quoted, _) in tokens {
        let fail = |message: String| QueryError {
            term: token.clone(),
            message,
        };
        let term = if quoted {
            Term::Text { text: fold(&token) }
        } else if let Some((key, op, value)) = split_predicate(&token) {
            predicate(key, op, value, vocabulary).map_err(fail)?
        } else if let Some(count) = parse_pin_hint(&token) {
            Term::PinHint {
                count,
                text: fold(&token),
            }
        } else {
            bare(&token, vocabulary)
        };
        terms.push(term);
    }
    Ok(CatalogQuery { terms })
}

/// The byte range of each term of `text` in the source, in the order
/// [`parse_query`] reads them; a quoted text's range takes its quotes. A
/// filter bar removes one term (its chip) or sets aside a term it cannot
/// read by these ranges, so the query keeps one tokenizer.
pub fn term_spans(text: &str) -> std::result::Result<Vec<std::ops::Range<usize>>, String> {
    Ok(reglued_tokens(text)?
        .into_iter()
        .map(|token| token.2)
        .collect())
}

/// One token: its text, whether it was quoted, and its source range.
type Token = (String, bool, std::ops::Range<usize>);

/// Whether `token` is a standalone comparison operator (`<`, `<=`, `>`, `>=`, `≤`, `≥`).
fn is_standalone_op(token: &str) -> bool {
    matches!(token, "<" | "<=" | ">" | ">=" | "≤" | "≥")
}

/// Whether `token` is a plain positive/signed number that is NOT a leading-zero
/// chip size code (like `0402` or `0603`), suitable for gluing with a following unit.
fn is_glueable_number(token: &str) -> bool {
    let trimmed = token.trim_start_matches(['+', '-', '−', '±']);
    if trimmed.is_empty() {
        return false;
    }
    // Preserve leading-zero chip size codes (`0201`, `0402`, `0603`, `0805`).
    if trimmed.starts_with('0') && trimmed.len() >= 3 && !trimmed.contains('.') {
        return false;
    }
    let mut seen_dot = false;
    let mut digits = 0usize;
    for b in trimmed.bytes() {
        if b.is_ascii_digit() {
            digits += 1;
        } else if b == b'.' && !seen_dot {
            seen_dot = true;
        } else {
            return false;
        }
    }
    digits > 0 && !trimmed.ends_with('.')
}

/// Whether `token` is a standalone unit token suitable for gluing to a preceding number
/// (`uF`, `µF`, `V`, `mA`, `mOhm`, `kΩ`, `Hz`, `MHz`, `%`, etc.).
fn is_standalone_unit(token: &str) -> bool {
    if token == "%" {
        return true;
    }
    if token.is_empty() || token.len() > 8 {
        return false;
    }
    let lower = token.to_lowercase();
    if matches!(
        lower.as_str(),
        "v" | "mv"
            | "kv"
            | "uv"
            | "µv"
            | "a"
            | "ma"
            | "ua"
            | "µa"
            | "na"
            | "f"
            | "pf"
            | "nf"
            | "uf"
            | "µf"
            | "mf"
            | "h"
            | "nh"
            | "uh"
            | "µh"
            | "mh"
            | "w"
            | "mw"
            | "kw"
            | "uw"
            | "µw"
            | "hz"
            | "khz"
            | "mhz"
            | "ghz"
            | "ohm"
            | "ohms"
            | "mohm"
            | "kohm"
            | "gohm"
            | "Ω"
            | "mΩ"
            | "kΩ"
            | "gΩ"
            | "ω"
            | "mω"
            | "kω"
            | "gω"
            | "ppm"
    ) {
        return true;
    }
    false
}

/// Parse `"16-pin"`, `"16pin"`, `"16-pins"`, `"16pins"` as a soft pin count hint.
fn parse_pin_hint(token: &str) -> Option<u32> {
    let lower = token.to_ascii_lowercase();
    let num = lower
        .strip_suffix("-pins")
        .or_else(|| lower.strip_suffix("-pin"))
        .or_else(|| lower.strip_suffix("pins"))
        .or_else(|| lower.strip_suffix("pin"))?;
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    num.parse::<u32>()
        .ok()
        .filter(|&n| n > 0 && n <= MAX_PINS_TERM)
}

/// Tokenize and apply smart re-gluing:
/// - `"<"` + `"20mOhm"` (or `"<"` + `"20"` + `"mOhm"`) -> `"<20mOhm"`
/// - `"10"` + `"uF"` -> `"10uF"`, `"3.3"` + `"V"` -> `"3.3V"`
/// - `"16"` + `"pin"` / `"pins"` -> `"16-pin"`
fn reglued_tokens(text: &str) -> std::result::Result<Vec<Token>, String> {
    let raw = tokens(text)?;
    let mut out: Vec<Token> = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let (tok, quoted, span) = &raw[i];
        if *quoted {
            out.push((tok.clone(), true, span.clone()));
            i += 1;
            continue;
        }
        // Glue `"16"` + `"pin"` / `"pins"` -> `"16-pin"`.
        if !tok.is_empty()
            && tok.bytes().all(|b| b.is_ascii_digit())
            && !tok.starts_with('0')
            && let Some((next_tok, false, next_span)) = raw.get(i + 1)
            && (next_tok.eq_ignore_ascii_case("pin") || next_tok.eq_ignore_ascii_case("pins"))
            && tok
                .parse::<u32>()
                .ok()
                .is_some_and(|n| n > 0 && n <= MAX_PINS_TERM)
        {
            out.push((format!("{tok}-pin"), false, span.start..next_span.end));
            i += 2;
            continue;
        }
        // Glue standalone operator (`<`, `<=`, `>`, `>=`, `≤`, `≥`) + value (+ optional unit).
        if is_standalone_op(tok)
            && let Some((next_tok, false, next_span)) = raw.get(i + 1)
            && next_tok
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit() || matches!(c, '.' | '+' | '-' | '−' | '±'))
        {
            if is_glueable_number(next_tok)
                && let Some((unit_tok, false, unit_span)) = raw.get(i + 2)
                && is_standalone_unit(unit_tok)
            {
                out.push((
                    format!("{tok}{next_tok}{unit_tok}"),
                    false,
                    span.start..unit_span.end,
                ));
                i += 3;
                continue;
            }
            out.push((format!("{tok}{next_tok}"), false, span.start..next_span.end));
            i += 2;
            continue;
        }
        // Glue number + standalone unit (`10` + `uF` -> `10uF`, `3.3` + `V` -> `3.3V`).
        if is_glueable_number(tok)
            && let Some((next_tok, false, next_span)) = raw.get(i + 1)
            && is_standalone_unit(next_tok)
        {
            out.push((format!("{tok}{next_tok}"), false, span.start..next_span.end));
            i += 2;
            continue;
        }
        out.push((tok.clone(), false, span.clone()));
        i += 1;
    }
    Ok(out)
}

/// Whitespace-separated tokens; `"…"` keeps spaces and is always text.
fn tokens(text: &str) -> std::result::Result<Vec<Token>, String> {
    let mut out = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some(&(start, c)) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else if c == '"' {
            chars.next();
            let mut quoted = String::new();
            let mut end = None;
            for (at, c) in chars.by_ref() {
                if c == '"' {
                    end = Some(at + 1);
                    break;
                }
                quoted.push(c);
            }
            let Some(end) = end else {
                return Err("a quoted text needs its closing \"".into());
            };
            if !quoted.trim().is_empty() {
                out.push((quoted.trim().to_owned(), true, start..end));
            }
        } else {
            let mut token = String::new();
            let mut end = start;
            while let Some(&(at, c)) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                token.push(c);
                end = at + c.len_utf8();
                chars.next();
            }
            out.push((token, false, start..end));
        }
    }
    Ok(out)
}

/// `key op value`, where op is the first of `>= <= ≥ ≤ > < = :` after a
/// non-empty key.
fn split_predicate(token: &str) -> Option<(&str, Op, &str)> {
    let at = token
        .find(['>', '<', '≥', '≤', '=', ':'])
        .filter(|&i| i > 0)?;
    let (key, rest) = token.split_at(at);
    let (op, value) = if let Some(v) = rest.strip_prefix(">=") {
        (Op::Ge, v)
    } else if let Some(v) = rest.strip_prefix("<=") {
        (Op::Le, v)
    } else if let Some(v) = rest.strip_prefix('≥') {
        (Op::Ge, v)
    } else if let Some(v) = rest.strip_prefix('≤') {
        (Op::Le, v)
    } else if let Some(v) = rest.strip_prefix('>') {
        (Op::Gt, v)
    } else if let Some(v) = rest.strip_prefix('<') {
        (Op::Lt, v)
    } else {
        (Op::Eq, rest.get(1..).unwrap_or_default())
    };
    Some((key, op, value))
}

/// Leading-operator bare predicate (`<20mOhm`, `>=500mA`, `<=1%`).
fn split_leading_op(token: &str) -> Option<(Op, &str)> {
    let (op, rest) = if let Some(v) = token.strip_prefix(">=") {
        (Op::Ge, v)
    } else if let Some(v) = token.strip_prefix("<=") {
        (Op::Le, v)
    } else if let Some(v) = token.strip_prefix('≥') {
        (Op::Ge, v)
    } else if let Some(v) = token.strip_prefix('≤') {
        (Op::Le, v)
    } else if let Some(v) = token.strip_prefix('>') {
        (Op::Gt, v)
    } else if let Some(v) = token.strip_prefix('<') {
        (Op::Lt, v)
    } else {
        return None;
    };
    (!rest.is_empty()).then_some((op, rest))
}

fn predicate(
    key: &str,
    op: Op,
    value: &str,
    vocabulary: &Vocabulary,
) -> std::result::Result<Term, String> {
    if value.is_empty() {
        return Err("needs a value after the operator".into());
    }
    let folded = fold(key);
    let filter_op = || {
        if op == Op::Eq {
            Ok(())
        } else {
            Err(format!("{key}: takes a value after ‘:’"))
        }
    };
    match folded.as_str() {
        "pkg" => {
            filter_op()?;
            let text = fold(value);
            let coded = |prefix: char| {
                text.strip_prefix(prefix)
                    .filter(|c| {
                        !c.is_empty() && c.len() <= 8 && c.bytes().all(|b| b.is_ascii_digit())
                    })
                    .map(str::to_owned)
            };
            if let Some(code) = coded('i') {
                return Ok(Term::SizeCode {
                    system: SizeSystem::Imperial,
                    code,
                });
            }
            if let Some(code) = coded('m') {
                return Ok(Term::SizeCode {
                    system: SizeSystem::Metric,
                    code,
                });
            }
            return Ok(Term::Package { text });
        }
        "pins" => {
            let count = value
                .parse::<u32>()
                .ok()
                .filter(|n| *n <= MAX_PINS_TERM)
                .ok_or_else(|| {
                    format!(
                        "pins: takes a whole lead count up to {} (is ‘{value}’)",
                        MAX_PINS_TERM
                    )
                })?;
            return Ok(Term::Pins { op, count });
        }
        "pitch" => {
            let mm = length_mm(value).ok_or_else(|| {
                format!("pitch: takes a length such as 0.5, 0.5mm or 50mil (is ‘{value}’)")
            })?;
            return Ok(Term::Pitch { op, mm });
        }
        "body" => {
            filter_op()?;
            let size = body_mm(value).ok_or_else(|| {
                format!("body: takes length × width (× height) in mm, such as 5x5 or 4.9x3.9x1.75 (is ‘{value}’)")
            })?;
            return Ok(Term::Body { size });
        }
        "has" | "missing" => {
            filter_op()?;
            let badge = Badge::parse(&fold(value)).ok_or_else(|| {
                format!(
                    "‘{value}’ is not a known badge (symbol, footprint, 3d, mpn, pinout, blueprint, pin_rules, mating_ports, spice, digital_sim, ibis, touchstone, thermal)"
                )
            })?;
            return Ok(Term::Has {
                badge,
                present: folded == "has",
            });
        }
        "src" => {
            filter_op()?;
            return match fold(value).as_str() {
                "project" => Ok(Term::Project),
                "library" => Ok(Term::Library),
                "online" => Ok(Term::Online),
                _ => Err("the sources are ‘project’, ‘library’ and ‘online’".into()),
            };
        }
        "kind" => {
            filter_op()?;
            return match fold(value).as_str() {
                "component" => Ok(Term::Components),
                "part" => Ok(Term::Parts),
                _ => Err("the entry kinds are ‘component’ and ‘part’".into()),
            };
        }
        "mpn" => {
            filter_op()?;
            return Ok(Term::Mpn { text: fold(value) });
        }
        "gen" => {
            filter_op()?;
            return Ok(Term::Generator { text: fold(value) });
        }
        "implements" => {
            filter_op()?;
            return implements_term(value).ok_or_else(|| {
                format!(
                    "implements: takes a component id, or id/revision, such as 12 or 12/3 (is ‘{value}’)"
                )
            });
        }
        reserved if LATER.contains(&reserved) => {
            return Err(format!(
                "‘{reserved}:’ is reserved for library labels and lifecycle records, which this project has none of yet"
            ));
        }
        _ => {}
    }
    let (fields, by_unit) = resolve_key(key, vocabulary)?;
    let mut tests = Vec::new();
    let mut first_error = None;
    for field in fields {
        match field_test(field, op, value, by_unit.then_some(key)) {
            Ok(test) => tests.push(test),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    if tests.is_empty() {
        return Err(first_error.unwrap_or_else(|| format!("‘{key}’ names no comparable field")));
    }
    Ok(Term::Field {
        key: key.into(),
        tests,
    })
}

/// The fields a key names. A key that spells a unit of some field's
/// quantity kind (`V`, `kV`, `Ω`, an alias such as `R`) is always a unit key
/// and names every field measured in that unit; only otherwise is it matched
/// against field names, exactly and then as a unique prefix. The order never
/// depends on which other fields exist, so adding a field cannot turn a unit
/// key into a name key or back. The flag is set for a unit key.
fn resolve_key<'a>(
    key: &str,
    vocabulary: &'a Vocabulary,
) -> std::result::Result<(Vec<&'a VocabularyField>, bool), String> {
    let measured: Vec<_> = vocabulary
        .fields
        .iter()
        .filter(|f| {
            f.kind
                .as_ref()
                .is_some_and(|k| k.quantity.units.resolve(key).is_some())
        })
        .collect();
    if !measured.is_empty() {
        return Ok((measured, true));
    }
    let folded = fold(key);
    let exact: Vec<_> = vocabulary
        .fields
        .iter()
        .filter(|f| fold(f.name.trim()) == folded)
        .collect();
    if !exact.is_empty() {
        return Ok((exact, false));
    }
    let prefixed: Vec<_> = vocabulary
        .fields
        .iter()
        .filter(|f| fold(f.name.trim()).starts_with(&folded))
        .collect();
    // One name, possibly held by several sources' fields, is one key.
    let one_name = prefixed.first().is_some_and(|first| {
        prefixed
            .iter()
            .all(|f| fold(f.name.trim()) == fold(first.name.trim()))
    });
    if one_name {
        return Ok((prefixed, false));
    }
    let names = |fields: &[&VocabularyField]| {
        let mut names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        names.truncate(MAX_LISTED);
        names.join(", ")
    };
    if prefixed.len() > 1 {
        return Err(format!(
            "‘{key}’ matches several fields: {}",
            names(&prefixed)
        ));
    }
    let all: Vec<&VocabularyField> = vocabulary.fields.iter().collect();
    if all.is_empty() {
        Err(format!(
            "‘{key}’ is not a field; this library has no fields"
        ))
    } else {
        Err(format!(
            "‘{key}’ is not a field or filter (fields: {}; filters: {})",
            names(&all),
            RESERVED.join(", ")
        ))
    }
}

/// The test one field gives a predicate value. `unit_key` is the key when it
/// spelled a unit rather than a field name.
fn field_test(
    field: &VocabularyField,
    op: Op,
    value: &str,
    unit_key: Option<&str>,
) -> std::result::Result<FieldTest, String> {
    let kind = field.kind.as_ref();
    let label = field.name.as_str();
    let make = |test: Test, shown: String| FieldTest {
        field: field.field,
        test,
        value_type: Some(field.value_type.clone()),
        display: format!("{label} {shown}"),
        unitless: false,
    };
    match &field.value_type {
        ValueType::Quantity { .. } | ValueType::Range { .. } => {
            let kind = kind.ok_or_else(|| format!("{label} has no quantity kind"))?;
            let format = |si: f64| {
                quantity::format(si, &kind.quantity.units, &kind.quantity.default_unit, None)
            };
            if let Some((low, high)) = value.split_once("..") {
                if op != Op::Eq {
                    return Err("a range takes ‘:’, as in key:min..max".into());
                }
                let min = quantity_value(low.trim(), kind, unit_key)?;
                let max = quantity_value(high.trim(), kind, unit_key)?;
                if min > max {
                    return Err("a range needs minimum ≤ maximum".into());
                }
                return Ok(make(
                    Test::Between { min, max },
                    format!("{} .. {}", format(min), format(max)),
                ));
            }
            let si = quantity_value(value, kind, unit_key)?;
            Ok(make(
                Test::Compare { op, value: si },
                format!("{} {}", op.symbol(), format(si)),
            ))
        }
        ValueType::Tolerance { .. } => {
            if value.contains("..") {
                return Err("tolerances compare with < ≤ ≥ > or ‘:’, not ranges".into());
            }
            let parsed = fields::parse_value(value, &field.value_type, kind.map(|k| &k.quantity))
                .map_err(|e| e.to_string())?;
            let FieldValue::Tolerance { minus, plus } = parsed else {
                return Err("this field expects a tolerance".into());
            };
            let shown = fields::display(&parsed, &field.value_type, kind.map(|k| &k.quantity));
            Ok(make(
                Test::Tolerance {
                    op,
                    minus: minus.to_f64(),
                    plus: plus.to_f64(),
                },
                format!("{} {shown}", op.symbol()),
            ))
        }
        ValueType::Integer { .. } => {
            let parse = |text: &str| {
                text.trim()
                    .parse::<i64>()
                    .map(|v| v as f64)
                    .map_err(|_| format!("‘{}’ is not an integer", text.trim()))
            };
            if let Some((low, high)) = value.split_once("..") {
                if op != Op::Eq {
                    return Err("a range takes ‘:’, as in key:min..max".into());
                }
                let (min, max) = (parse(low)?, parse(high)?);
                return Ok(make(Test::Between { min, max }, format!("{low} .. {high}")));
            }
            let v = parse(value)?;
            Ok(make(
                Test::Compare { op, value: v },
                format!("{} {value}", op.symbol()),
            ))
        }
        ValueType::Enum { .. } | ValueType::Boolean | ValueType::Text { .. } => {
            if op != Op::Eq {
                return Err(format!(
                    "{label} is not ordered; use ‘:’ as in {label}:value"
                ));
            }
            let test = match fields::parse_value(value, &field.value_type, None)
                .map_err(|e| e.to_string())?
            {
                FieldValue::Enum(choice) => Test::Choice { choice },
                FieldValue::Boolean(value) => Test::Boolean { value },
                _ => Test::Contains { text: fold(value) },
            };
            Ok(make(test, format!("= {value}")))
        }
    }
}

/// The shipped search-mode unit aliases, or an empty map when no standards
/// context is entered.
fn search_unit_aliases() -> BTreeMap<String, String> {
    crate::library::standards::get()
        .map(|s| s.search_ontology.unit_aliases.clone())
        .unwrap_or_default()
}

/// A predicate value as an SI quantity of `kind`, with search-mode case-insensitive
/// base unit resolution (preserving `m` vs `M`).
///
/// After a field-name key, the value reads like a property entry: a plain
/// number or a bare multiplier is in the kind's default unit. A unit key
/// (`V`, `kV`, `R`) filters every field measured in that unit, so its value
/// is a plain number in the key's unit or states a unit of the same kind; a
/// bare multiplier (`V>=10k`, `R>=10k`) is always refused rather than
/// guessed.
fn quantity_value(
    text: &str,
    kind: &VocabularyKind,
    unit_key: Option<&str>,
) -> std::result::Result<f64, String> {
    let aliases = search_unit_aliases();
    let units = &kind.quantity.units;
    let kind_name = if kind.name.trim().is_empty() {
        "this quantity kind".to_owned()
    } else {
        fold(kind.name.trim())
    };
    let parsed = quantity::parse_search_in_unit(
        text,
        units,
        &kind.quantity.default_unit,
        unit_key,
        &aliases,
    )
    .map_err(|e| {
        let message = e.to_string();
        if unit_key.is_some() {
            message.replace("this quantity kind", &kind_name)
        } else {
            message
        }
    })?;
    if unit_key.is_some()
        && !parsed.suffix.is_empty()
        && units.resolve_search(&parsed.suffix, &aliases).is_none()
    {
        return Err(format!(
            "{} {} has no unit of {kind_name}",
            parsed.number, parsed.suffix
        ));
    }
    Ok(parsed.quantity.value())
}

/// `12` or `12/3`: a component lineage, or one exact revision of it. Ids
/// and revisions start at 1.
fn implements_term(value: &str) -> Option<Term> {
    let (id, revision) = match value.split_once('/') {
        Some((id, revision)) => (id, Some(revision.parse::<u32>().ok().filter(|r| *r > 0)?)),
        None => (value, None),
    };
    Some(Term::Implements {
        component: DefinitionId(id.parse::<u64>().ok().filter(|id| *id > 0)?),
        revision: revision.map(Revision),
    })
}

/// The largest lead count `pins:` takes.
const MAX_PINS_TERM: u32 = 512;
/// The largest length `pitch:` and `body:` take, mm.
const MAX_LENGTH_TERM_MM: f64 = 1000.0;

/// A positive length in mm from `0.5`, `0.5mm`, `50mil`, `0.05in` or
/// `500um`; `None` otherwise.
fn length_mm(text: &str) -> Option<f64> {
    let mm = parse_length(text, LengthUnit::Mm).ok()?.to_mm_f64();
    (mm > 0.0 && mm <= MAX_LENGTH_TERM_MM).then_some(mm)
}

/// `LxW` or `LxWxH` in mm (`x`, `X`, `×` or `*` between, an optional
/// trailing `mm`).
fn body_mm(text: &str) -> Option<Vec<f64>> {
    let text = text.trim();
    let text = text
        .strip_suffix("mm")
        .or_else(|| text.strip_suffix("MM"))
        .unwrap_or(text);
    let parts: Vec<&str> = text.split(['x', 'X', '×', '*']).collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    parts
        .into_iter()
        .map(|p| {
            let v = p.trim().parse::<f64>().ok()?;
            (v.is_finite() && v > 0.0 && v <= MAX_LENGTH_TERM_MM).then_some(v)
        })
        .collect()
}

/// A token without an explicit `key:value` operator:
/// - Leading-operator bare predicates (`<20mOhm`, `>=500mA`, `<=1%`)
/// - Bare quantity ranges (`3.3V..5V`, `10k..100k`)
/// - Bare quantities with unit or allowed bare multiplier (`10k`, `4k7`, `100nF`, `3.3v`, `500ma`)
/// - Bare tolerances (`1%`, `±0.5%`, `100ppm`)
/// - Bare enum choices (`X7R`, `C0G`/`NP0`, `Red`)
///
/// Plain numbers such as `0603` stay text.
fn bare(token: &str, vocabulary: &Vocabulary) -> Term {
    let text = fold(token);
    let aliases = search_unit_aliases();
    let (op, value_str) = match split_leading_op(token) {
        Some((op, rest)) => (op, rest),
        None => (Op::Eq, token),
    };
    // Known package codes (including metric chip codes like `1608M`, `1005M`,
    // `3216M`) stay text so `1608M` is never hijacked as 1608 MΩ.
    if op == Op::Eq && super::package_norm::is_known_package(token) {
        return Term::Text { text };
    }
    let mut readings = Vec::new();

    // 1. Bare quantity range (`3.3V..5V`, `10k..100k`).
    if op == Op::Eq
        && let Some((low, high)) = value_str.split_once("..")
        && !low.trim().is_empty()
        && !high.trim().is_empty()
    {
        let (low, high) = (low.trim(), high.trim());
        for field in &vocabulary.fields {
            let (ValueType::Quantity { .. } | ValueType::Range { .. }, Some(kind)) =
                (&field.value_type, &field.kind)
            else {
                continue;
            };
            let Ok(lo) = quantity::parse_search_in_unit(
                low,
                &kind.quantity.units,
                &kind.quantity.default_unit,
                None,
                &aliases,
            ) else {
                continue;
            };
            let Ok(hi) = quantity::parse_search_in_unit(
                high,
                &kind.quantity.units,
                &kind.quantity.default_unit,
                None,
                &aliases,
            ) else {
                continue;
            };
            let lo_explicit = !lo.suffix.is_empty()
                && kind
                    .quantity
                    .units
                    .resolve_search(&lo.suffix, &aliases)
                    .is_some();
            let hi_explicit = !hi.suffix.is_empty()
                && kind
                    .quantity
                    .units
                    .resolve_search(&hi.suffix, &aliases)
                    .is_some();
            let lo_ok = lo_explicit || (!lo.suffix.is_empty() && takes_bare(low, field, kind));
            let hi_ok = hi_explicit || (!hi.suffix.is_empty() && takes_bare(high, field, kind));
            if !(lo_ok && hi_ok) {
                continue;
            }
            let min = lo.quantity.value();
            let max = hi.quantity.value();
            if min <= max {
                let fmt = |v| {
                    quantity::format(v, &kind.quantity.units, &kind.quantity.default_unit, None)
                };
                readings.push(FieldTest {
                    field: field.field,
                    unitless: !(lo_explicit || hi_explicit),
                    value_type: Some(field.value_type.clone()),
                    test: Test::Between { min, max },
                    display: format!("{} {} .. {}", field.name, fmt(min), fmt(max)),
                });
            }
        }
        if !readings.is_empty() {
            return Term::Value { text, readings };
        }
    }

    // 2. Bare tolerance (`1%`, `±0.5%`, `<=1%`, `100ppm`).
    let tol_like = value_str.contains('%')
        || value_str.contains('±')
        || value_str.to_ascii_lowercase().ends_with("ppm");
    if tol_like {
        for field in &vocabulary.fields {
            if !matches!(field.value_type, ValueType::Tolerance { .. }) {
                continue;
            }
            let kind = field.kind.as_ref().map(|k| &k.quantity);
            if let Ok(parsed) = fields::parse_value(value_str, &field.value_type, kind)
                && let FieldValue::Tolerance { minus, plus } = parsed
            {
                let shown = fields::display(&parsed, &field.value_type, kind);
                readings.push(FieldTest {
                    field: field.field,
                    unitless: false,
                    value_type: Some(field.value_type.clone()),
                    test: Test::Tolerance {
                        op,
                        minus: minus.to_f64(),
                        plus: plus.to_f64(),
                    },
                    display: format!("{} {} {shown}", field.name, op.symbol()),
                });
            }
        }
    }

    // 3. Bare quantity (`10k`, `4k7`, `100nF`, `3.3v`, `500ma`, `<20mOhm`, `>=500mA`).
    let starts = value_str.chars().next().is_some_and(|c| {
        c.is_ascii_digit() || matches!(c, '.' | '+' | '-' | '−') || c.is_alphabetic()
    });
    let lettered = value_str
        .chars()
        .any(|c| c.is_alphabetic() || c == 'Ω' || c == 'µ');
    if starts && lettered {
        for field in &vocabulary.fields {
            let (ValueType::Quantity { .. } | ValueType::Range { .. }, Some(kind)) =
                (&field.value_type, &field.kind)
            else {
                continue;
            };
            if let Ok(parsed) = quantity::parse_search_in_unit(
                value_str,
                &kind.quantity.units,
                &kind.quantity.default_unit,
                None,
                &aliases,
            ) {
                let explicit = !parsed.suffix.is_empty()
                    && kind
                        .quantity
                        .units
                        .resolve_search(&parsed.suffix, &aliases)
                        .is_some();
                let unitless = !explicit;
                if unitless && !takes_bare(value_str, field, kind) {
                    continue;
                }
                let si = parsed.quantity.value();
                readings.push(FieldTest {
                    field: field.field,
                    unitless,
                    value_type: Some(field.value_type.clone()),
                    test: Test::Compare { op, value: si },
                    display: format!(
                        "{} {} {}",
                        field.name,
                        op.symbol(),
                        quantity::format(
                            si,
                            &kind.quantity.units,
                            &kind.quantity.default_unit,
                            None
                        )
                    ),
                });
            }
        }
    }

    // 4. Bare enum choices (`X7R`, `C0G`/`NP0`, `Red`, etc.) when no operator.
    if op == Op::Eq && readings.is_empty() {
        let candidates = super::words::meanings(&text);
        for field in &vocabulary.fields {
            let ValueType::Enum { choices } = &field.value_type else {
                continue;
            };
            if let Some(choice) = choices.iter().find(|c| {
                let cf = fold(&c.label);
                candidates.iter().any(|m| m == &cf)
            }) {
                readings.push(FieldTest {
                    field: field.field,
                    unitless: false,
                    value_type: Some(field.value_type.clone()),
                    test: Test::Choice { choice: choice.id },
                    display: format!("{} = {}", field.name, choice.label),
                });
            }
        }
    }

    if readings.is_empty() {
        Term::Text { text }
    } else {
        Term::Value { text, readings }
    }
}

/// Whether `field` reads `token`, written without a unit, with the
/// multiplier it carries: the search vocabulary's value slot of the field
/// lists the multipliers its values are written with bare (a capacitance
/// in p, n or µ, a resistance in k or M; `generic-families.json`'s
/// `value_slots`). A field without a slot takes none. Without the shipped
/// standards every reading stays.
fn takes_bare(token: &str, field: &VocabularyField, kind: &VocabularyKind) -> bool {
    let Ok(standards) = crate::library::standards::get() else {
        return true;
    };
    let Some(slot) = standards
        .generic
        .value_slots
        .iter()
        .find(|s| s.field.eq_ignore_ascii_case(&field.name))
    else {
        return false;
    };
    let units = &kind.quantity.units;
    let Ok(parsed) = quantity::parse_search_in_unit(
        token,
        units,
        &kind.quantity.default_unit,
        None,
        &standards.search_ontology.unit_aliases,
    ) else {
        return false;
    };
    slot.bare.contains(&parsed.suffix)
}

/// Parse a full query and report a structured core error.
pub fn parse(text: &str, vocabulary: &Vocabulary) -> Result<CatalogQuery> {
    parse_query(text, vocabulary).map_err(Error::from)
}
