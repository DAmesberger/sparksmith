//! Step 2 of the flow, the pins and their functions
//! (`docs/design/decision-engine.md` §7.1): the model reads the pin table
//! in chunks of at most [`CHUNK`] rows as typed rows, each chunk as many
//! rows as fit the wire (measured on the last, halved when one did not);
//! the plugin writes
//! them into a working pinout document (`assist.pinout_edit`) and holds it
//! to the package the generator made (`library.compare_pins`): every
//! terminal numbered once, and no other number. A refusal goes back to
//! the model in the engine's words while the policy allows.
use crate::{Phase, Request, State, ask, decision, json, verified};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::abi::codec;
use sparksmith_generator_sdk::step::serde::{Deserialize, Serialize};
use sparksmith_generator_sdk::step::wire::{
    Answer, Candidate, Confidence, Evidence, Source, Status, Usage, limits,
};

/// The decision kind of the pin table, as the manifest declares it.
pub const KIND_PINS: &str = "pin.table";
/// The decision kind of one function's direction.
pub const KIND_DIRECTION: &str = "pin.direction";
/// The bundle's map from a type as a pin table prints it to the directions
/// its functions may take.
pub const TYPE_MAP: &str = "data/maps/type-codes.json";
/// The prompt of the vote on the rows the rules leave unsettled.
pub const VOTE_PROMPT: &str = "pin-vote";

/// The bundle's map of peripheral kinds and their single-signal roles.
pub const ROLE_MAP: &str = "data/maps/role-kinds.json";

/// A peripheral kind of the role map: the labels it goes by and the roles
/// that carry one signal (a UART's TX), so are held by one pin at a time.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct RoleKind {
    #[serde(default)]
    pub names: Vec<String>,
    #[serde(default)]
    pub single: Vec<String>,
}
/// Most rows one model request reads.
pub const CHUNK: u32 = 40;
/// Most bytes of a pin note (`editor-core::library::pinout::MAX_PINOUT_NOTE`).
const MAX_PINOUT_NOTE: usize = 1024;
/// Most functions one row lists (`library.pinout_preview`'s bound).
const MAX_FUNCTIONS: usize = 32;
/// Most operating conditions one function or electrical fact may carry (`editor-core::functions::MAX_ELECTRICAL_CONDITIONS`).
const MAX_ELECTRICAL_CONDITIONS: usize = 16;
/// Most per-fact electrical citations one function may carry (`editor-core::functions::MAX_ELECTRICAL_FACTS`).
const MAX_ELECTRICAL_FACTS: usize = 16;
/// Most bytes of an electrical source/table/location/condition (`editor-core::functions::MAX_ELECTRICAL_SOURCE`).
const MAX_ELECTRICAL_SOURCE: usize = 256;
/// Most bytes of an electrical fact quote (`editor-core::functions::MAX_ELECTRICAL_QUOTE`).
const MAX_ELECTRICAL_QUOTE: usize = 512;
/// Most bytes of an electrical fact parameter or value (`editor-core::functions::MAX_INTERFACE_ID`).
const MAX_INTERFACE_ID: usize = 64;
/// The directions a pinout function takes.
const DIRECTIONS: [&str; 6] = [
    "input",
    "output",
    "bidirectional",
    "passive",
    "power_input",
    "power_output",
];

/// Structured erratum override when the datasheet's printed pin I/O type
/// column contradicts the electrical description elsewhere in the document
/// (e.g. LM555 p. 3 prints GND as `O` and Discharge as `I`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct PinErratum {
    pub reason: String,
    pub support_page: u32,
    pub quote: String,
}

/// One row as the model reads it off the pin table.
#[derive(Clone, Debug, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Row {
    number: Number,
    name: String,
    /// The pin's type as the table prints it (`I`, `O`, `I/O`, `P`).
    #[serde(default, rename = "type")]
    code: String,
    #[serde(default)]
    functions: Vec<Function>,
    #[serde(default)]
    class: String,
    #[serde(default)]
    page: Option<u32>,
    #[serde(default)]
    gpio: Option<Gpio>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    options: Option<Options>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    polarity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clock_edge: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    erratum: Option<PinErratum>,
    #[serde(default)]
    unnamed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Gpio {
    port: String,
    index: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Options {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pull: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    speed: Option<Vec<String>>,
    #[serde(default)]
    initial_level: bool,
    #[serde(default)]
    schmitt: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct OutputEnable {
    control: String,
    polarity: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct ElectricalSource {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    page: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    table: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct ElectricalFact {
    parameter: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) page: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quote: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    conditions: Vec<String>,
}

/// A pin's number, as text or as a whole number. Read by hand, not as an
/// untagged enum: that buffers through serde's content, which brings
/// floating-point code into the module.
#[derive(Clone, Debug)]
enum Number {
    Text(String),
    Whole(u64),
}

impl<'de> Deserialize<'de> for Number {
    fn deserialize<D: sparksmith_generator_sdk::step::serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        struct Seen;
        impl sparksmith_generator_sdk::step::serde::de::Visitor<'_> for Seen {
            type Value = Number;
            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("a pin number, as text or a whole number")
            }
            fn visit_str<E>(self, v: &str) -> Result<Number, E> {
                Ok(Number::Text(v.to_string()))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Number, E> {
                Ok(Number::Whole(v))
            }
            fn visit_i64<E: sparksmith_generator_sdk::step::serde::de::Error>(
                self,
                v: i64,
            ) -> Result<Number, E> {
                u64::try_from(v)
                    .map(Number::Whole)
                    .map_err(|_| E::custom("a pin number is not negative"))
            }
        }
        deserializer.deserialize_any(Seen)
    }
}

impl Number {
    fn text(&self) -> String {
        match self {
            Self::Text(text) => text.trim().to_string(),
            Self::Whole(n) => n.to_string(),
        }
    }
}

/// Shared by the extraction answer, the first edit and subsequent corrections.
/// The printed code and its page are evidence, not fields of PinoutFunction.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Function {
    label: String,
    direction: String,
    /// The type the function table prints for this function (`I1/O/T`);
    /// empty when it gives none.
    #[serde(default, rename = "type", skip_serializing)]
    code: String,
    #[serde(default, skip_serializing)]
    page: u32,
    #[serde(default)]
    signal: String,
    #[serde(default)]
    drive: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    peripheral: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    role: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    mux: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    mux_table: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output_enable: Option<OutputEnable>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    voltage_min_mv: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    voltage_max_mv: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current_max_ua: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_rate_khz: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_edge_ps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    electrical_source: Option<ElectricalSource>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    electrical_conditions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    electrical_facts: Vec<ElectricalFact>,
    #[serde(default, skip_serializing)]
    erratum: Option<PinErratum>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Peripheral {
    label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    interface: Option<String>,
    #[serde(default)]
    roles: Vec<Role>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Role {
    label: String,
    #[serde(default = "one")]
    capacity: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    interface_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    required_when_used: Option<bool>,
}

fn one() -> u16 {
    1
}

/// Where an edit's reply says how many terminals the working document's
/// rows number (its one variant's count).
pub const NUMBERED: &str = "/document/variants/*/numbered";

/// Normalize Unicode dashes (en-dash, em-dash, minus) to ASCII hyphen so
/// typographic dash differences (`1D-` vs `1D–`) are not flagged as conflicts.
fn normalize_dash(s: &str) -> String {
    s.trim().replace(['\u{2013}', '\u{2014}', '\u{2212}'], "-")
}

/// The rows an edit's reply says it replaced under another name: each a
/// conflict between two answers for one row, kept for the person.
pub fn note_renamed(state: &mut State, view: &str) {
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Renamed {
        #[serde(rename = "/renamed", default)]
        renamed: Vec<String>,
    }
    let Ok(read) = codec::read::<Renamed>(view.as_bytes(), limits::EVENT_BYTES) else {
        return;
    };
    for row in read.renamed {
        if let Some((_, rest)) = row.split_once(": ")
            && let Some((old, new)) = rest.rsplit_once(", now ")
            && normalize_dash(old).eq_ignore_ascii_case(&normalize_dash(new))
        {
            continue;
        }
        add_conflict(state, &format!("row {row}"));
    }
}

/// A number the count says two or more rows give, with their names.
#[derive(Default, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Duplicated {
    #[serde(default)]
    number: String,
    #[serde(default)]
    names: Vec<String>,
}

/// A number given by rows of other names (pin 26 as GND and as IO26), in
/// words; None when the rows share a name (one row given twice).
pub fn named_twice(twice: &Duplicated) -> Option<String> {
    let first = twice.names.first()?.trim();
    twice
        .names
        .iter()
        .any(|name| !name.trim().eq_ignore_ascii_case(first))
        .then(|| format!("pin {} in rows {}", twice.number, twice.names.join(" and ")))
}

/// Two answers disagree on a row or a number: the rows written stay, and
/// the person settles which stands; the table is not read again.
pub fn conflicted(state: &mut State) -> Vec<Request> {
    let why = cut(format!(
        "Conflicting rows, for the person to settle: {}.",
        state.conflicts
    ));
    let mut requests = vec![Request::Record {
        decisions: vec![pins_decision(state, false, &why)],
    }];
    requests.extend(finish(state, "partial", &why));
    requests
}

/// One conflict more, the list held to the bound of a note.
pub fn add_conflict(state: &mut State, conflict: &str) {
    if state.conflicts.len() >= limits::NAME_BYTES {
        return;
    }
    if !state.conflicts.is_empty() {
        state.conflicts.push_str("; ");
    }
    state.conflicts.push_str(conflict);
}

/// The count `NUMBERED` reads off an edit's reply view, when it is there.
pub fn numbered_of(view: &str) -> Option<u32> {
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Numbered {
        #[serde(rename = "/document/variants/*/numbered", default)]
        numbered: Vec<u64>,
    }
    let read: Numbered = codec::read(view.as_bytes(), limits::EVENT_BYTES).ok()?;
    read.numbered
        .first()
        .map(|n| u32::try_from(*n).unwrap_or(u32::MAX))
}

/// The model's answer for one chunk.
#[derive(Clone, Debug, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Chunk {
    pins: Vec<Row>,
    #[serde(default)]
    peripherals: Vec<Peripheral>,
}

/// The most bytes one chunk's edit may take: it is kept in the state while
/// it is out, beside the rest of the state, within the step's bound.
pub const EDIT_BYTES: usize = limits::TEXT_BYTES / 2;

/// Largest edit kept inline in State while waiting for `pin-cite`: larger
/// edits are rebuilt from the host-stored chunk answer (`pin-reread`) once
/// `pin-cite` clears `chunk_rows`, keeping State bounded.
pub const INLINE_EDIT_BYTES: usize = 6 * 1024;

/// Most bytes of `Seen` rows kept in State for one `pin-vote` batch.
pub const VOTE_BATCH_BYTES: usize = 4 * 1024;

/// Most bytes of `Request::Item` (`pin-check`) data for one review card batch,
/// leaving headroom below `limits::TEXT_BYTES`.
pub const CHECK_DATA_BYTES: usize = limits::TEXT_BYTES * 3 / 4;

/// Maximum pin rows one `assist.pinout_edit` call accepts (`MAX_EDIT_PINS`).
const MAX_EDIT_ROWS: usize = 40;

/// FNV-1a 64-bit hash used to deduplicate unchanged peripheral definitions
/// across chunks without storing full peripheral bodies in State.
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Unsettled pin rows from one extraction chunk, held by host blob handle so
/// State stays O(1) regardless of pin count or function richness.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct DoubtBatch {
    /// Host blob handle of the extraction chunk answer.
    pub handle: String,
    /// Printed pin numbers in that chunk whose directions need voting.
    pub numbers: Vec<String>,
}

/// Split rows from one vote batch, held by host blob handles so State stays O(1).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct SplitBatch {
    /// Host blob handle of the original extraction chunk answer.
    pub handle: String,
    /// Host blob handles of the vote samples for this batch.
    pub vote_handles: Vec<String>,
    /// Printed pin numbers in this batch that split and need person review.
    pub numbers: Vec<String>,
}

/// One vote sample's parsed directions per pin number (used when reading
/// oversized single-row vote samples one handle at a time via `Request::Data`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct SampleReading {
    #[serde(default)]
    pub directions: BTreeMap<String, Vec<String>>,
}

/// Accumulated progress across chunked `pin-vote` batches.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct VoteProgress {
    #[serde(default)]
    pub batches: u32,
    #[serde(default)]
    pub agreed: u32,
    #[serde(default)]
    pub split: u32,
    #[serde(default)]
    pub total: u32,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default)]
    pub samples: Vec<Usage>,
}

impl VoteProgress {
    pub fn is_empty(&self) -> bool {
        self.batches == 0
            && self.agreed == 0
            && self.split == 0
            && self.total == 0
            && self.usage == Usage::default()
            && self.samples.is_empty()
    }

    fn add_usage(&mut self, usage: Usage, samples: &[Usage]) {
        self.usage.requests = self.usage.requests.saturating_add(usage.requests);
        self.usage.input_tokens = self.usage.input_tokens.saturating_add(usage.input_tokens);
        self.usage.output_tokens = self.usage.output_tokens.saturating_add(usage.output_tokens);
        if self.samples.len() < samples.len() {
            self.samples.resize(samples.len(), Usage::default());
        }
        for (acc, one) in self.samples.iter_mut().zip(samples) {
            acc.requests = acc.requests.saturating_add(one.requests);
            acc.input_tokens = acc.input_tokens.saturating_add(one.input_tokens);
            acc.output_tokens = acc.output_tokens.saturating_add(one.output_tokens);
        }
    }
}

/// In-flight hydration of one `SplitBatch` from host blobs into `state.split`
/// for the next `pin-check` review card.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct CheckLoading {
    pub batch: SplitBatch,
    #[serde(default)]
    pub sample_idx: u32,
    #[serde(default)]
    pub sample_dirs: Vec<BTreeMap<String, Vec<String>>>,
}

/// Strip heavy function/pin metadata from `chunk_rows` once the full chunk
/// payload is safely stored on the host under `state.pin_answer`.
/// `PinCite` only inspects `number`, `name`, `code`, `page`, `labels`, `codes`,
/// `pages`, and `directions`.
pub fn strip_for_cite(rows: &mut [Seen]) {
    for row in rows {
        row.functions.clear();
        row.gpio = None;
        row.options = None;
        row.clock_edge = None;
        if !row.unnamed {
            row.note = None;
        }
    }
}

/// Validate and normalize optional pin polarity (`active_low` / `active_high`).
fn clean_polarity(value: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let lower = raw.to_ascii_lowercase();
    match lower.as_str() {
        "active_low" | "active_high" => Ok(Some(lower)),
        _ => Err(format!(
            "polarity must be active_low or active_high, not \"{raw}\"."
        )),
    }
}

/// Validate and normalize optional clock-edge sensitivity (`rising` / `falling` / `both`).
fn clean_clock_edge(value: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let lower = raw.to_ascii_lowercase();
    match lower.as_str() {
        "rising" | "falling" | "both" => Ok(Some(lower)),
        _ => Err(format!(
            "clock_edge must be rising, falling or both, not \"{raw}\"."
        )),
    }
}

fn pin_name_looks_active_low(
    name: &str,
    all_upper_names: &[String],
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
        let has_channel_sibling = ["_A", "_C", "_D"].iter().any(|suffix| {
            let sibling = format!("{prefix}{suffix}");
            all_upper_names.iter().any(|n| n == &sibling)
        });
        return !has_channel_sibling;
    }
    false
}

fn pin_note_hints_active_low(note: &str) -> bool {
    let lower = note.to_ascii_lowercase();
    [
        "active-low",
        "active low",
        "low-active",
        "active when low",
        "when low",
        "low-level",
        "low level",
        "complementary",
        "inverted",
        "overbar",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn pin_name_looks_clock(name: &str) -> bool {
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

fn role_looks_clock(role: &str) -> bool {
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

/// Collect bounded review messages for pins in `chunk` whose polarity or
/// clock-edge symbol decoration is ambiguous or conflicting.
fn ambiguous_decorations(chunk: &Chunk) -> Vec<(String, String)> {
    let mut oe_active_low: Vec<&str> = Vec::new();
    for row in &chunk.pins {
        for func in &row.functions {
            if let Some(oe) = &func.output_enable
                && oe.polarity.trim().eq_ignore_ascii_case("active_low")
            {
                oe_active_low.push(oe.control.trim());
            }
        }
    }
    let all_upper_names: Vec<String> = chunk
        .pins
        .iter()
        .map(|p| p.name.trim().to_ascii_uppercase())
        .collect();
    let mut notes = Vec::new();
    for row in &chunk.pins {
        let number = row.number.text();
        let name = row.name.trim();
        let non_digital_only = !row.functions.is_empty()
            && row.functions.iter().all(|f| {
                !f.signal.trim().eq_ignore_ascii_case("digital") && !f.signal.trim().is_empty()
            });
        let name_low = pin_name_looks_active_low(name, &all_upper_names, non_digital_only);
        let oe_low = oe_active_low.contains(&name);
        let pol = clean_polarity(row.polarity.as_deref()).ok().flatten();
        let edge = clean_clock_edge(row.clock_edge.as_deref()).ok().flatten();
        let falling = edge.as_deref() == Some("falling");
        let role_clock = row.functions.iter().any(|f| role_looks_clock(&f.role));
        if pol.as_deref() == Some("active_high") && (name_low || oe_low || falling) {
            notes.push((
                number.clone(),
                format!(
                    "Pin {number} ({name}) declares polarity active_high despite active-low naming, output_enable, or falling clock edge; confirm symbol inversion bubble."
                ),
            ));
        } else if pol.is_none()
            && !name_low
            && !oe_low
            && !falling
            && row.note.as_deref().is_some_and(pin_note_hints_active_low)
        {
            notes.push((
                number.clone(),
                format!(
                    "Pin {number} ({name}) mentions active-low behavior in its note without explicit polarity; confirm symbol inversion bubble."
                ),
            ));
        }
        if edge.is_none() && !role_clock && pin_name_looks_clock(name) {
            notes.push((
                number,
                format!(
                    "Pin ({name}) looks like a clock pin without clock_edge or clock role; confirm symbol clock triangle."
                ),
            ));
        }
    }
    notes
}

/// Compact per-peripheral summary of metadata and role hashes already sent to
/// the working pinout document, so later chunks union new roles, skip identical
/// repeats, and reject conflicting role definitions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct PeripheralTrack {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interface: Option<String>,
    /// Role label -> FNV-1a 64-bit hash of the canonical `Role` JSON.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub roles: BTreeMap<String, u64>,
}

/// Commit a completed chunk's newly sent peripheral metadata and role hashes
/// so later chunks union new roles and skip identical repeats.
pub fn commit_peripherals(state: &mut State) {
    for (label, delta) in core::mem::take(&mut state.peripherals_pending) {
        let entry = state.peripherals_sent.entry(label).or_default();
        if entry.kind.is_empty() && !delta.kind.is_empty() {
            entry.kind = delta.kind;
        }
        if entry.interface.is_none() && delta.interface.is_some() {
            entry.interface = delta.interface;
        }
        for (role_label, hash) in delta.roles {
            entry.roles.insert(role_label, hash);
        }
    }
}

/// Whether any unsettled pin rows still await voting (either by host blob
/// handle or legacy inline `state.doubt`).
pub fn has_doubt(state: &State) -> bool {
    !state.doubt_batches.is_empty() || !state.doubt.is_empty()
}

/// Rows a chunk asks for now: [`CHUNK`] at first, then as many as the
/// last chunk's encoded size says fit, halved when one did not.
fn per(state: &State) -> u32 {
    if state.rows_per == 0 {
        CHUNK
    } else {
        state.rows_per.min(CHUNK)
    }
}

/// The rows the next chunk reads, 1-based and inclusive (`1 to 40`).
pub fn rows_span(state: &State) -> (u32, u32) {
    let from = state.chunk + 1;
    (from, (from + per(state) - 1).min(state.terminals.max(from)))
}

/// A chunk read and written: how many rows the next may ask for, so that
/// its answer fits the event and its edit a request, each with a quarter
/// to spare, measured on this chunk's encoded bytes.
pub fn measured(state: &mut State, answer_bytes: usize, edit_bytes: usize, rows: usize) {
    state.next_per = fit(
        rows,
        &[
            (answer_bytes, limits::EVENT_BYTES),
            (edit_bytes, EDIT_BYTES),
        ],
    );
}

/// How many rows of the pin table the next chunk may span: as many as
/// `rows` rows took of each budget (bytes spent, bytes there are) allow,
/// with a quarter to spare; at least one, at most [`CHUNK`]. The pin
/// table, its device modes and its rules are read in chunks so sized.
pub fn fit(rows: usize, spent: &[(usize, usize)]) -> u32 {
    let rows = rows.max(1);
    let fit = spent
        .iter()
        .map(|(used, budget)| (budget * 3 / 4) / (used / rows).max(1))
        .min()
        .unwrap_or(rows)
        .max(1);
    u32::try_from(fit).unwrap_or(CHUNK).min(CHUNK)
}

/// A chunk too large for the wire (`what`): asked again in halves, down
/// to one row. A row that alone does not fit goes to the person with why.
pub fn too_large(state: &mut State, what: &str) -> Vec<Request> {
    let (from, to) = rows_span(state);
    let rows = to.saturating_sub(from) + 1;
    if rows > 1 {
        state.rows_per = (rows / 2).max(1);
        ask(state, "pins", Phase::Pins)
    } else {
        state.note = cut(format!(
            "Row {from} of the pin table alone {what}: it cannot be read in one answer."
        ));
        ask(state, "pin-large", Phase::Asking)
    }
}

/// Normalize a single-line electrical citation/condition string by collapsing
/// line-wrap whitespace control characters and trimming.
fn clean_electrical_text(raw: &str) -> String {
    raw.replace(['\r', '\n', '\t'], " ").trim().to_string()
}

/// Validate a bounded, single-line electrical text field after normalization.
fn check_electrical_text(field: &str, text: &str, max_bytes: usize) -> Result<(), String> {
    if text.len() > max_bytes {
        return Err(format!("{field} exceeds {max_bytes} bytes"));
    }
    if text.chars().any(char::is_control) {
        return Err(format!("{field} contains control characters"));
    }
    Ok(())
}

/// Keep unknown output drive explicit for the core's
/// `function.drive_unspecified` finding, including for legacy answers.
fn electrical(function: &mut Function, code: &str) -> Result<(), String> {
    let power = matches!(function.direction.as_str(), "power_input" | "power_output");
    let drives = matches!(function.direction.as_str(), "output" | "bidirectional");
    let signal = match (power, function.signal.as_str()) {
        (true, "" | "power") => "power",
        (false, "") if matches!(code, "AI" | "AO") => "analog",
        (false, "") => "unspecified",
        (false, s @ ("analog" | "digital" | "unspecified")) => s,
        _ => {
            return Err(format!(
                "signal {} conflicts with direction {}",
                function.signal, function.direction
            ));
        }
    };
    function.signal = signal.into();
    let drive = match (drives, function.drive.as_str()) {
        (false, "" | "none") => "none",
        (true, "" | "unspecified") if code == "OD" => "open_drain",
        (true, "" | "unknown" | "conditional" | "unspecified") => "unspecified",
        (true, "open_collector" | "open-collector" | "open collector") => "open_drain",
        (true, d @ ("open_drain" | "open_source" | "push_pull" | "tri_state")) => d,
        _ => {
            return Err(format!(
                "drive {} conflicts with direction {}",
                function.drive, function.direction
            ));
        }
    };
    if drives && code == "OD" && drive != "open_drain" {
        return Err("OD requires open_drain".into());
    }
    if let Some(enable) = &function.output_enable
        && (drive != "tri_state"
            || enable.control.trim().is_empty()
            || !matches!(enable.polarity.as_str(), "active_low" | "active_high"))
    {
        return Err("output_enable needs tri_state, a control pin name and active_low or active_high polarity".into());
    }
    if let (Some(min), Some(max)) = (function.voltage_min_mv, function.voltage_max_mv)
        && min > max
    {
        return Err("voltage_min_mv exceeds voltage_max_mv".into());
    }
    if let Some(raw_kind) = function.current_kind.take() {
        let trimmed = raw_kind.trim();
        if !trimmed.is_empty() {
            let lower = trimmed.to_ascii_lowercase();
            match lower.as_str() {
                "capability" | "limit" => function.current_kind = Some(lower),
                _ => {
                    return Err(format!(
                        "current_kind must be capability or limit, not \"{trimmed}\""
                    ));
                }
            }
        }
    }
    if let Some(mut source) = function.electrical_source.take() {
        let table = source
            .table
            .take()
            .map(|t| clean_electrical_text(&t))
            .filter(|t| !t.is_empty());
        if let Some(ref t) = table {
            check_electrical_text("electrical_source.table", t, MAX_ELECTRICAL_SOURCE)?;
        }
        let page = source.page.filter(|&p| p > 0);
        if page.is_some() || table.is_some() {
            function.electrical_source = Some(ElectricalSource { page, table });
        }
    }
    let mut cleaned_conditions = Vec::new();
    for raw in core::mem::take(&mut function.electrical_conditions) {
        let text = clean_electrical_text(&raw);
        if text.is_empty() {
            continue;
        }
        check_electrical_text("electrical_conditions", &text, MAX_ELECTRICAL_SOURCE)?;
        cleaned_conditions.push(text);
    }
    if cleaned_conditions.len() > MAX_ELECTRICAL_CONDITIONS {
        return Err(format!(
            "electrical_conditions lists more than {MAX_ELECTRICAL_CONDITIONS} entries"
        ));
    }
    function.electrical_conditions = cleaned_conditions;
    let mut cleaned_facts = Vec::new();
    for mut fact in core::mem::take(&mut function.electrical_facts) {
        let parameter = clean_electrical_text(&fact.parameter);
        if parameter.is_empty() {
            return Err("electrical_facts entry needs a non-empty parameter".into());
        }
        check_electrical_text("electrical_facts.parameter", &parameter, MAX_INTERFACE_ID)?;
        let value = fact
            .value
            .take()
            .map(|v| clean_electrical_text(&v))
            .filter(|v| !v.is_empty());
        if let Some(ref v) = value {
            check_electrical_text("electrical_facts.value", v, MAX_INTERFACE_ID)?;
        }
        let location = fact
            .location
            .take()
            .map(|l| clean_electrical_text(&l))
            .filter(|l| !l.is_empty());
        if let Some(ref l) = location {
            check_electrical_text("electrical_facts.location", l, MAX_ELECTRICAL_SOURCE)?;
        }
        let quote = fact
            .quote
            .take()
            .map(|q| clean_electrical_text(&q))
            .filter(|q| !q.is_empty());
        if let Some(ref q) = quote {
            check_electrical_text("electrical_facts.quote", q, MAX_ELECTRICAL_QUOTE)?;
        }
        let mut conditions = Vec::new();
        for raw_c in core::mem::take(&mut fact.conditions) {
            let c = clean_electrical_text(&raw_c);
            if c.is_empty() {
                continue;
            }
            check_electrical_text("electrical_facts.conditions", &c, MAX_ELECTRICAL_SOURCE)?;
            conditions.push(c);
        }
        if conditions.len() > MAX_ELECTRICAL_CONDITIONS {
            return Err(format!(
                "electrical_facts entry lists more than {MAX_ELECTRICAL_CONDITIONS} conditions"
            ));
        }
        cleaned_facts.push(ElectricalFact {
            parameter,
            value,
            page: fact.page.filter(|&p| p > 0),
            location,
            quote,
            conditions,
        });
    }
    if cleaned_facts.len() > MAX_ELECTRICAL_FACTS {
        return Err(format!(
            "electrical_facts lists more than {MAX_ELECTRICAL_FACTS} entries"
        ));
    }
    function.electrical_facts = cleaned_facts;
    function.drive = drive.into();
    Ok(())
}

/// A row key the working document keeps (`r12`, `rA3`).
pub(crate) fn row_key(number: &str) -> String {
    // A row is keyed by its lowest number, however its numbers are
    // spelled ("1, 2, 26, 72~90" and "1, 2, 26, 72 ~90" are one row): a row
    // given again replaces itself instead of adding a second. Numbers that
    // are not all digits (A3) key by the first, as printed.
    let firsts: Vec<&str> = number
        .split([',', ';'])
        .filter_map(|token| token.split(['~', '-']).next())
        .map(str::trim)
        .filter(|first| !first.is_empty())
        .collect();
    let lowest = firsts
        .iter()
        .map(|first| first.parse::<u64>().ok())
        .collect::<Option<Vec<u64>>>()
        .and_then(|all| all.into_iter().min());
    let kept: String = match lowest {
        Some(lowest) => lowest.to_string(),
        None => firsts
            .first()
            .copied()
            .unwrap_or(number)
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect(),
    };
    format!("r{kept}")
}

/// A row as the next chunk names it: its name and its numbers, as printed
/// (`SD_D3 (30)`); empty for none.
pub fn row_words(row: Option<&Seen>) -> String {
    row.map(|row| cut(format!("{} ({})", row.name, row.number)))
        .unwrap_or_default()
}

/// A row as written. It carries no default: a row's default is what the
/// pin table prints for it, which only the pins' defaults write
/// ([`crate::modes`]); a row the table prints none for has none.
#[derive(Clone, Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct EditPin<'a> {
    row: String,
    number: BTreeMap<&'a str, String>,
    name: String,
    class: &'static str,
    functions: Vec<Function>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gpio: Option<Gpio>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    options: Option<Options>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    polarity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clock_edge: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,

    /// The pin table's page, which every function of the row is read off:
    /// the review holds each imported function to it.
    source: Span,
}

#[derive(Clone, Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Span {
    page: u32,
    table: &'static str,
}

fn span(state: &State, page: Option<u32>) -> Span {
    Span {
        page: page.filter(|&p| p > 0).unwrap_or(state.pages.pin_table),
        table: "pin table",
    }
}

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Reference<'a> {
    title: &'a str,
}

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Device<'a> {
    name: &'a str,
    reference: Reference<'a>,
}

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Variant<'a> {
    name: &'a str,
    terminal_count: u32,
}

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct EditDoc<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    handle: Option<&'a str>,
    new: bool,
    clear: bool,
}

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct EditHeader<'a> {
    format: u32,
    device: Device<'a>,
    variants: Vec<Variant<'a>>,
    peripherals: Vec<Peripheral>,
}

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct EditPins<'a> {
    upsert: Vec<EditPin<'a>>,
}

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Edit<'a> {
    doc: EditDoc<'a>,
    header: EditHeader<'a>,
    pins: EditPins<'a>,
}

/// A function added to a row already in the working document: what does
/// not fit one edit of a row with many functions.
#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Patch {
    row: String,
    function: Function,
}

/// A row as read, kept while its chunk is checked against the page.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Seen {
    pub number: String,
    pub name: String,
    /// The type as printed; empty when the table gives none.
    pub code: String,
    /// The labels of its functions, in order.
    #[serde(default)]
    pub labels: Vec<String>,
    /// The type each function's own table prints for it; empty for one
    /// without.
    #[serde(default)]
    pub codes: Vec<String>,
    /// The function table page each function's type is cited to; 0 for one
    /// without.
    #[serde(default)]
    pub pages: Vec<u32>,
    /// The directions of its functions as written, in order.
    pub directions: Vec<String>,
    /// Its functions whole, kept only for a row whose type the map does not
    /// settle: the person may change a direction, and the row is written
    /// again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    functions: Vec<Function>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) page: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gpio: Option<Gpio>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    options: Option<Options>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    polarity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clock_edge: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub erratum: Option<PinErratum>,
    /// True when the datasheet prints no name or function for this terminal.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub unnamed: bool,
    /// True when this row's printed name and type were verified in extracted
    /// page text even during a `page_image` fallback chunk.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub text_verified: bool,
    /// True when this row's bare name is printed in extracted text, but its
    /// overbar could not be confirmed from text alone and requires visual review.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub overbar_unverified: bool,
    /// Cached active-low / complementary hint from `row.note` preserved across `strip_for_cite`.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    note_active_low: bool,
}

/// The kind of the role map a peripheral is: its stated kind, or the kind
/// whose names its label starts with, followed by a number or nothing
/// (`UART0`, `USART2`, `SPI`).
fn kind_of<'m>(state: &'m State, peripheral: &Peripheral) -> Option<(&'m str, &'m RoleKind)> {
    let label = peripheral.label.trim();
    state.role_kinds.iter().find_map(|(kind, of)| {
        let stated = peripheral.kind.trim().eq_ignore_ascii_case(kind);
        let named = of.names.iter().any(|name| {
            label.len() >= name.len()
                && label.is_char_boundary(name.len())
                && label[..name.len()].eq_ignore_ascii_case(name)
                && label[name.len()..]
                    .trim_start_matches(['_', '-', ' '])
                    .chars()
                    .all(|c| c.is_ascii_digit())
        });
        (stated || named).then_some((kind.as_str(), of))
    })
}

/// Why a peripheral's single-signal role is given room for more than one
/// pin: a UART's TX is one signal, so one pin holds it at a time. A
/// capacity set to the pads that can carry it would let the preview pass
/// two pins on it without a conflict.
fn wide_role(state: &State, peripherals: &[Peripheral]) -> Option<String> {
    let mut wide = Vec::new();
    for peripheral in peripherals {
        let Some((kind, of)) = kind_of(state, peripheral) else {
            continue;
        };
        let prefix = format!("{}_", peripheral.label.trim());
        for role in &peripheral.roles {
            let label = role.label.trim();
            // A role may carry its peripheral's name (`SPI2_CK` of `SPI2`).
            let bare = match label.get(..prefix.len()) {
                Some(head) if head.eq_ignore_ascii_case(&prefix) => &label[prefix.len()..],
                _ => label,
            };
            if role.capacity > 1 && of.single.iter().any(|s| s.eq_ignore_ascii_case(bare)) {
                wide.push(format!(
                    "role {label} of {} (a {} {bare}) has capacity {}",
                    peripheral.label.trim(),
                    kind.to_ascii_uppercase(),
                    role.capacity
                ));
            }
        }
    }
    (!wide.is_empty()).then(|| {
        format!(
            "A role that carries one signal is held by one pin at a time, so its capacity is 1: {}. List every pin that can carry it as a function; give the role capacity 1.",
            wide.join("; ")
        )
    })
}

/// Whether `word` is printed on the page as a word of its own (a cell of a
/// table), whatever the case: `IN` is not found in `PIN`.
pub fn printed(text: &str, word: &str) -> bool {
    // The words as every page check reads them ([`crate::modes::stated`]):
    // a type "I/O" is the words I and O one after the other.
    crate::modes::stated(text, word)
}

/// A type the table prints for no pin (a dash), which no map needs.
fn no_type(code: &str) -> bool {
    matches!(code, "" | "-" | "\u{2014}" | "\u{2013}")
}

/// Whether `code` is a datasheet no-connect marker in any letter case.
fn is_nc_code(code: &str) -> bool {
    let trimmed = code.trim();
    trimmed.eq_ignore_ascii_case("nc")
        || trimmed.eq_ignore_ascii_case("n/c")
        || trimmed.eq_ignore_ascii_case("n.c.")
        || trimmed.eq_ignore_ascii_case("dnc")
        || trimmed.eq_ignore_ascii_case("nc/dnc")
        || trimmed.eq_ignore_ascii_case("no connect")
        || trimmed.eq_ignore_ascii_case("not connected")
}

/// Look up `code` in `map`, matching no-connect spellings in any case.
fn lookup_type<'a>(map: &'a BTreeMap<String, Vec<String>>, code: &str) -> Option<&'a Vec<String>> {
    map.get(code).or_else(|| {
        if is_nc_code(code) {
            map.get("NC")
        } else {
            None
        }
    })
}

/// Unwrap KiCad pin-name markup (`~{...}` overbar, `_{...}` subscript,
/// `^{...}` superscript, including nested `~{Q}_{H}` -> `("QH", true)` and
/// `V_{CC}` -> `("VCC", false)`), Unicode overline/macron chars, and legacy
/// active-low affixes (leading `~`/`/`/`!`, trailing `#`).
///
/// Strictly rejects unbalanced braces (e.g. `~{ENABLE` returns `None`).
/// Returns `Some((base, has_overbar))` only when markup was actually unwrapped.
fn strip_kicad_markup(name: &str) -> Option<(String, bool)> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let has_braces = trimmed.contains('{') || trimmed.contains('}');
    let mut work = String::with_capacity(trimmed.len());
    let mut stripped_any = false;
    let mut has_overbar = false;
    if has_braces {
        let bytes = trimmed.as_bytes();
        let mut i = 0usize;
        let mut depth = 0usize;
        while i < bytes.len() {
            if i + 1 < bytes.len() && matches!(bytes[i], b'~' | b'_' | b'^') && bytes[i + 1] == b'{'
            {
                if bytes[i] == b'~' {
                    has_overbar = true;
                }
                depth += 1;
                stripped_any = true;
                i += 2;
                continue;
            }
            if bytes[i] == b'{' {
                // Bare `{` without `~`/`_`/`^` is invalid KiCad markup.
                return None;
            }
            if bytes[i] == b'}' {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
                i += 1;
                continue;
            }
            if let Some(ch) = trimmed[i..].chars().next() {
                if crate::modes::is_overbar_char(ch) {
                    has_overbar = true;
                    stripped_any = true;
                } else {
                    work.push(ch);
                }
                i += ch.len_utf8();
            } else {
                break;
            }
        }
        if depth != 0 || !stripped_any || work.trim().is_empty() {
            return None;
        }
        return Some((work, has_overbar));
    }
    if trimmed.chars().any(crate::modes::is_overbar_char) {
        let stripped: String = trimmed
            .chars()
            .filter(|c| !crate::modes::is_overbar_char(*c))
            .collect();
        if !stripped.trim().is_empty() {
            return Some((stripped, true));
        }
    }
    if let Some(rest) = trimmed
        .strip_prefix(['~', '/', '!'])
        .or_else(|| trimmed.strip_suffix('#'))
        && !rest.trim().is_empty()
    {
        return Some((rest.trim().to_string(), true));
    }
    None
}

/// Whether `row` (or `base`) is a standard power/ground rail that should never
/// carry an invented overbar unless raw `page_text` literally prints an overbar
/// on/adjacent to that token.
fn is_power_or_ground_pin(row: &Seen, base: &str) -> bool {
    if !row.directions.is_empty()
        && row
            .directions
            .iter()
            .all(|d| matches!(d.trim(), "power_input" | "power_output"))
    {
        return true;
    }
    let upper = base.trim().to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "GND"
            | "VCC"
            | "VDD"
            | "VSS"
            | "AVDD"
            | "AVSS"
            | "DVDD"
            | "DVSS"
            | "VBUS"
            | "VBAT"
            | "PGND"
            | "AGND"
            | "DGND"
    )
}

/// Whether raw `page_text` literally prints a Unicode overbar/macron character
/// (`\u{0304}`, `\u{0305}`, `\u{00AF}`, `\u{203E}`) on or immediately adjacent
/// to `base` (including spaced single-letter macron runs like `¯R¯ ¯E¯ ¯S¯ ¯E¯ ¯T¯`).
fn page_has_overbar_for_token(page_text: &str, base: &str) -> bool {
    if !page_text.chars().any(crate::modes::is_overbar_char) {
        return false;
    }
    let base_low = base.trim().to_ascii_lowercase();
    if base_low.is_empty() {
        return false;
    }
    let base_parts: Vec<&str> = base_low.split('/').filter(|p| !p.is_empty()).collect();
    let matches_target = |candidate: &str| -> bool {
        let stripped = crate::modes::strip_trailing_footnote(candidate)
            .trim_matches(crate::modes::is_edge_punct)
            .to_ascii_lowercase();
        !stripped.is_empty() && (stripped == base_low || base_parts.iter().any(|p| *p == stripped))
    };
    let clean_single = |tok: &str| -> Option<char> {
        if !tok.chars().any(crate::modes::is_overbar_char) {
            return None;
        }
        let mut iter = tok.chars().filter(|c| !crate::modes::is_overbar_char(*c));
        let ch = iter.next()?;
        (iter.next().is_none() && (ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '/')))
            .then_some(ch)
    };
    for line in page_text.lines() {
        if !line.chars().any(crate::modes::is_overbar_char) {
            continue;
        }
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let mut i = 0usize;
        while i < tokens.len() {
            // 1. Spaced single-letter overbar run (e.g. `¯R¯ ¯E¯ ¯S¯ ¯E¯ ¯T¯` -> `RESET`).
            if let Some(ch0) = clean_single(tokens[i]) {
                let mut run = String::new();
                run.push(ch0);
                let mut j = i + 1;
                while j < tokens.len() {
                    if let Some(ch_j) = clean_single(tokens[j]) {
                        run.push(ch_j);
                        j += 1;
                    } else {
                        break;
                    }
                }
                if matches_target(&run) {
                    return true;
                }
                i = j;
                continue;
            }
            let tok = tokens[i];
            // 2. Token itself carries an overbar char (`R̄ĒS̄ĒT̄`, `Q̄H`, `SH/L̄D̄`).
            if tok.chars().any(crate::modes::is_overbar_char) {
                let cleaned: String = tok
                    .chars()
                    .filter(|c| !crate::modes::is_overbar_char(*c))
                    .collect();
                if matches_target(&cleaned)
                    || cleaned
                        .split('/')
                        .any(|seg| !seg.is_empty() && matches_target(seg))
                {
                    return true;
                }
                // 3. Standalone overbar token directly adjacent to `base` (`¯ RESET` or `RESET ¯`).
                if cleaned.is_empty()
                    && (i
                        .checked_sub(1)
                        .and_then(|p| tokens.get(p))
                        .is_some_and(|prev| matches_target(prev))
                        || tokens.get(i + 1).is_some_and(|next| matches_target(next)))
                {
                    return true;
                }
            }
            i += 1;
        }
    }
    false
}

/// True when `name` is a slash-compound dual-polarity pin with at least one
/// barred branch and at least one unbarred branch (e.g. `SH/~{LD}`, `R/~{W}`).
fn is_partial_slash_overbar(name: &str) -> bool {
    let parts: Vec<&str> = name.trim().split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() < 2 {
        return false;
    }
    let has_barred = parts
        .iter()
        .any(|p| strip_kicad_markup(p).is_some_and(|(_, ov)| ov));
    let has_plain = parts
        .iter()
        .any(|p| !strip_kicad_markup(p).is_some_and(|(_, ov)| ov));
    has_barred && has_plain
}

/// Per-page lazy text index shared across every check in a single `pin-cite`
/// step so each page slice is tokenized, lowercased, normalized, and parsed
/// for structured pin rows at most once per step (O(pages + rows) instead of
/// O(pages * rows * checks)).
struct CachedPage<'a> {
    raw: &'a str,
    words: Option<crate::modes::PageWords<'a>>,
    lower: Option<String>,
    norm_lower: Option<String>,
    has_overbar_char: Option<bool>,
    has_active_low_wording: Option<bool>,
    has_sign_plus: Option<bool>,
    has_sign_minus: Option<bool>,
    uses_dash_list: Option<bool>,
    has_exposed_pad_desc: Option<bool>,
    structured_rows: Option<Vec<String>>,
    range_tokens: Option<Vec<Vec<&'a str>>>,
}

impl<'a> CachedPage<'a> {
    fn new(raw: &'a str) -> Self {
        Self {
            raw,
            words: None,
            lower: None,
            norm_lower: None,
            has_overbar_char: None,
            has_active_low_wording: None,
            has_sign_plus: None,
            has_sign_minus: None,
            uses_dash_list: None,
            has_exposed_pad_desc: None,
            structured_rows: None,
            range_tokens: None,
        }
    }

    fn printed(&mut self, phrase: &str) -> bool {
        if self.raw.is_empty() {
            return false;
        }
        self.words
            .get_or_insert_with(|| crate::modes::PageWords::new(self.raw))
            .contains_phrase(phrase)
    }

    fn lower(&mut self) -> &str {
        self.lower
            .get_or_insert_with(|| self.raw.to_ascii_lowercase())
            .as_str()
    }

    fn norm_lower(&mut self) -> &str {
        self.norm_lower
            .get_or_insert_with(|| {
                crate::modes::normalize_page_for_pin_match(self.raw).to_ascii_lowercase()
            })
            .as_str()
    }

    fn has_overbar_char(&mut self) -> bool {
        *self
            .has_overbar_char
            .get_or_insert_with(|| self.raw.chars().any(crate::modes::is_overbar_char))
    }

    fn has_active_low_wording(&mut self) -> bool {
        if let Some(v) = self.has_active_low_wording {
            return v;
        }
        let low = self.lower();
        let v = [
            "active low",
            "active-low",
            "low-active",
            "complementary",
            "when low",
            "low-level",
            "low level",
            "inverted",
            "overbar",
            "active when low",
            "logic low",
            "held low",
        ]
        .iter()
        .any(|kw| low.contains(kw));
        self.has_active_low_wording = Some(v);
        v
    }

    fn has_sign(&mut self, sign: char) -> bool {
        match sign {
            '+' => *self
                .has_sign_plus
                .get_or_insert_with(|| page_has_sign_token(self.raw, '+')),
            '-' => *self
                .has_sign_minus
                .get_or_insert_with(|| page_has_sign_token(self.raw, '-')),
            _ => false,
        }
    }

    fn uses_dash_list(&mut self) -> bool {
        *self.uses_dash_list.get_or_insert_with(|| {
            self.raw.lines().any(|line| {
                let mut toks = line.split_whitespace();
                let Some(first) = toks.next() else {
                    return false;
                };
                let Some(sep) = toks.next() else {
                    return false;
                };
                let Some(third) = toks.next() else {
                    return false;
                };
                first.bytes().all(|b| b.is_ascii_digit())
                    && matches!(sep, "-" | "\u{2013}" | "\u{2014}" | "\u{2212}" | ":")
                    && third.chars().any(char::is_alphabetic)
            })
        })
    }

    fn has_exposed_pad_desc(&mut self) -> bool {
        if let Some(v) = self.has_exposed_pad_desc {
            return v;
        }
        let low = self.lower();
        let v = [
            "exposed pad",
            "thermal pad",
            "metal pad",
            "die attach pad",
            "exposed die pad",
            "exposed thermal pad",
            "center pad",
            "centre pad",
            "epad",
            "e-pad",
            "powerpad",
        ]
        .iter()
        .any(|phrase| low.contains(phrase));
        self.has_exposed_pad_desc = Some(v);
        v
    }

    fn diode_polarity_evidence(&mut self) -> Option<&'static str> {
        diode_polarity_evidence_lower(self.lower())
    }

    fn bidirectional_evidence(&mut self) -> Option<&'static str> {
        bidirectional_evidence_lower(self.lower())
    }

    fn structured_rows(&mut self, terminal_count: u32) -> &[String] {
        self.structured_rows
            .get_or_insert_with(|| structured_pin_table_row_numbers(self.raw, terminal_count))
            .as_slice()
    }

    fn page_names_terminal_number(&mut self, number: &str, terminal_count: u32) -> bool {
        let num = number.trim();
        if num.is_empty() {
            return false;
        }
        let rows = self.structured_rows(terminal_count);
        rows.len() >= 2 && rows.iter().any(|r| r.eq_ignore_ascii_case(num))
    }

    fn page_has_overbar_for_token(&mut self, base: &str) -> bool {
        if !self.has_overbar_char() {
            return false;
        }
        page_has_overbar_for_token(self.raw, base)
    }

    fn matches_shared_label_base(&mut self, base: &str) -> bool {
        if base.is_empty() {
            return false;
        }
        if self.printed(base) {
            return true;
        }
        let lower = base.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("input ")
            && self.printed(&format!("Inputs {rest}"))
        {
            return true;
        }
        if let Some(rest) = lower.strip_prefix("output ")
            && self.printed(&format!("Outputs {rest}"))
        {
            return true;
        }
        if let Some(ch) = lower.strip_prefix("in")
            && (1..=2).contains(&ch.len())
            && ch.bytes().all(|b| b.is_ascii_alphanumeric())
            && (self.printed(&format!("Inputs {ch}")) || self.printed(&format!("Input {ch}")))
        {
            return true;
        }
        false
    }

    fn matches_shared_label_sign_parts(&mut self, base: &str, sign: char) -> bool {
        if base.is_empty() || !self.has_sign(sign) {
            return false;
        }
        self.matches_shared_label_base(base)
    }

    fn matches_shared_label_sign(&mut self, name: &str) -> bool {
        let trimmed = name.trim();
        if let Some(last) = trimmed.chars().next_back() {
            let sign = match last {
                '+' => Some('+'),
                '-' | '\u{2212}' | '\u{2013}' => Some('-'),
                _ => None,
            };
            if let Some(sign) = sign {
                let base = trimmed[..trimmed.len() - last.len_utf8()].trim();
                if self.matches_shared_label_sign_parts(base, sign) {
                    return true;
                }
            }
        }
        if let Some(first) = trimmed.chars().next() {
            let sign = match first {
                '+' => Some('+'),
                '-' | '\u{2212}' | '\u{2013}' => Some('-'),
                _ => None,
            };
            if let Some(sign) = sign {
                let base = trimmed[first.len_utf8()..].trim();
                if self.matches_shared_label_sign_parts(base, sign) {
                    return true;
                }
            }
        }
        false
    }

    fn matches_number_attached_separator(&mut self, number: &str, name: &str) -> bool {
        let num = number.trim();
        let name_trim = name.trim();
        if num.is_empty()
            || name_trim.is_empty()
            || name_trim.starts_with(['-', '\u{2013}', '\u{2014}', '\u{2212}', ':'])
        {
            return false;
        }
        let name_words = crate::modes::words(name_trim);
        if name_words.is_empty() {
            return false;
        }
        if name_words.len() < 2 && !self.uses_dash_list() {
            return false;
        }
        for line in self.raw.lines() {
            let trimmed = line.trim_start();
            let Some(after_num) = trimmed.strip_prefix(num) else {
                continue;
            };
            if !after_num.starts_with(char::is_whitespace) {
                continue;
            }
            let after_ws = after_num.trim_start();
            let Some(first_ch) = after_ws.chars().next() else {
                continue;
            };
            if !matches!(first_ch, '-' | '\u{2013}' | '\u{2014}' | '\u{2212}' | ':') {
                continue;
            }
            let after_sep = &after_ws[first_ch.len_utf8()..];
            if after_sep.is_empty() || after_sep.starts_with(char::is_whitespace) {
                continue;
            }
            let line_words = crate::modes::words(after_sep);
            if line_words.len() >= name_words.len()
                && line_words[..name_words.len()] == name_words[..]
            {
                return true;
            }
        }
        false
    }

    fn matches_printed_name_range(&mut self, name: &str) -> bool {
        let trimmed = name.trim();
        if trimmed.contains(char::is_whitespace) {
            return false;
        }
        let num_target = split_indexed_pin_name(trimmed);
        let alpha_target = if num_target.is_none() {
            split_alpha_pin_name(trimmed)
        } else {
            None
        };
        if num_target.is_none() && alpha_target.is_none() {
            return false;
        }
        let pair_matches = |a: &str, b: &str| -> bool {
            if let Some((ref prefix, target)) = num_target
                && range_contains(prefix, target, a, b)
            {
                return true;
            }
            if let Some((ref prefix, target_c)) = alpha_target
                && alpha_range_contains(prefix, target_c, a, b)
            {
                return true;
            }
            false
        };
        let lines = self.range_tokens.get_or_insert_with(|| {
            self.raw
                .lines()
                .map(|line| line.split_whitespace().collect::<Vec<_>>())
                .filter(|toks| !toks.is_empty())
                .collect()
        });
        for toks in lines.iter() {
            for tok in toks {
                for sep in [
                    "...", "..", "~", "\u{2013}", "\u{2014}", "\u{2212}", "-", ":",
                ] {
                    if let Some((a, b)) = tok.split_once(sep)
                        && !a.is_empty()
                        && !b.is_empty()
                        && pair_matches(a, b)
                    {
                        return true;
                    }
                }
            }
            for win in toks.windows(3) {
                let sep = win[1].trim();
                if matches!(
                    sep,
                    "~" | "-"
                        | "\u{2013}"
                        | "\u{2014}"
                        | "\u{2212}"
                        | ".."
                        | "..."
                        | ":"
                        | "to"
                        | "TO"
                        | "To"
                ) && pair_matches(win[0], win[2])
                {
                    return true;
                }
            }
            for win in toks.windows(2) {
                if let Some(a) =
                    win[0].strip_suffix(['~', '\u{2013}', '\u{2014}', '\u{2212}', '-', ':'])
                    && pair_matches(a, win[1])
                {
                    return true;
                }
                if let Some(b) =
                    win[1].strip_prefix(['~', '\u{2013}', '\u{2014}', '\u{2212}', '-', ':'])
                    && pair_matches(win[0], b)
                {
                    return true;
                }
            }
        }
        false
    }

    fn matches_name_with_pin_parens(&mut self, number: &str, name: &str) -> bool {
        let num = number.trim();
        let name_trim = name.trim();
        if num.is_empty() || name_trim.is_empty() || name_trim.contains(char::is_whitespace) {
            return false;
        }
        let needle = format!("{}(", name_trim.to_ascii_lowercase());
        let low = self.lower();
        let mut offset = 0usize;
        while let Some(rel) = low[offset..].find(&needle) {
            let start = offset + rel;
            let left_ok = low[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
            let after_paren = start + needle.len();
            if left_ok && let Some(close_rel) = low[after_paren..].find(')') {
                let inside = &low[after_paren..after_paren + close_rel];
                if inside
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|tok| tok.eq_ignore_ascii_case(num))
                {
                    return true;
                }
            }
            offset = after_paren;
        }
        false
    }

    fn matches_name_before_paren(&mut self, name: &str) -> bool {
        let name_trim = name.trim();
        if name_trim.is_empty()
            || name_trim.contains('(')
            || name_trim.contains(char::is_whitespace)
        {
            return false;
        }
        let low = self.norm_lower();
        let needle = format!("{}(", name_trim.to_ascii_lowercase());
        let mut offset = 0usize;
        while let Some(rel) = low[offset..].find(&needle) {
            let start = offset + rel;
            let left_ok = low[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_' && c != '-');
            let after_paren = start + needle.len();
            if left_ok && let Some(close_rel) = low[after_paren..].find(')') {
                let inside = &low[after_paren..after_paren + close_rel];
                if !inside.is_empty()
                    && inside.len() <= 32
                    && !inside.contains("\n\n")
                    && inside.bytes().filter(|&b| b == b'\n').count() <= 1
                {
                    return true;
                }
            }
            offset = after_paren;
        }
        false
    }
}

struct CitePageCache<'a> {
    pages: BTreeMap<(usize, usize), CachedPage<'a>>,
}

impl<'a> CitePageCache<'a> {
    fn new() -> Self {
        Self {
            pages: BTreeMap::new(),
        }
    }

    fn page(&mut self, pt: &'a str) -> &mut CachedPage<'a> {
        self.pages
            .entry((pt.as_ptr() as usize, pt.len()))
            .or_insert_with(|| CachedPage::new(pt))
    }

    fn printed(&mut self, pt: &'a str, phrase: &str) -> bool {
        self.page(pt).printed(phrase)
    }
}

/// Whether `page_text` contains an explicit standalone `+` or `-` polarity
/// marker token (e.g. `2 - Inputs A`, `3 + Inputs A`, `(+)` / `(-)` / `+/-`).
fn page_has_sign_token(page_text: &str, sign: char) -> bool {
    page_text.split_whitespace().any(|tok| {
        let t = tok.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | ':'));
        match sign {
            '+' => matches!(t, "+" | "+/-" | "+/\u{2212}" | "\u{00B1}"),
            '-' => matches!(
                t,
                "-" | "\u{2212}" | "\u{2013}" | "+/-" | "+/\u{2212}" | "\u{00B1}"
            ),
            _ => false,
        }
    })
}

/// Split an indexed pin name like `"CB2"` or `"PA12"` into `(prefix, index)`.
fn split_indexed_pin_name(token: &str) -> Option<(String, u32)> {
    let cleaned =
        token.trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']'));
    let digit_start = cleaned
        .char_indices()
        .rfind(|&(_, c)| !c.is_ascii_digit())
        .map(|(i, c)| i + c.len_utf8())?;
    if digit_start == 0 || digit_start >= cleaned.len() {
        return None;
    }
    let prefix = &cleaned[..digit_start];
    let digits = &cleaned[digit_start..];
    if !(1..=12).contains(&prefix.len())
        || !(1..=4).contains(&digits.len())
        || !prefix.bytes().next()?.is_ascii_alphabetic()
        || !prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return None;
    }
    let idx = digits.parse::<u32>().ok()?;
    Some((prefix.to_ascii_lowercase(), idx))
}

fn range_contains(prefix: &str, target: u32, start_tok: &str, end_tok: &str) -> bool {
    let Some((p_start, start)) = split_indexed_pin_name(start_tok) else {
        return false;
    };
    if p_start != prefix {
        return false;
    }
    let end = if let Some((p_end, e)) = split_indexed_pin_name(end_tok) {
        if p_end != prefix {
            return false;
        }
        e
    } else if let Ok(e) = end_tok
        .trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '(' | ')'))
        .parse::<u32>()
    {
        e
    } else {
        return false;
    };
    start < end && end - start <= 128 && (start..=end).contains(&target)
}

/// Split an alphabetic-indexed pin name like `"SEGA"` into `("seg", b'a')`
/// (requiring an ASCII prefix of length >= 2 plus a single trailing ASCII letter).
fn split_alpha_pin_name(token: &str) -> Option<(String, u8)> {
    let cleaned =
        token.trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']'));
    if cleaned.len() < 3 || !cleaned.is_ascii() {
        return None;
    }
    let bytes = cleaned.as_bytes();
    let last = bytes[bytes.len() - 1];
    if !last.is_ascii_alphabetic() {
        return None;
    }
    let prefix = &cleaned[..cleaned.len() - 1];
    if !(2..=12).contains(&prefix.len())
        || !prefix.as_bytes()[0].is_ascii_alphabetic()
        || !prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return None;
    }
    Some((prefix.to_ascii_lowercase(), last.to_ascii_lowercase()))
}

fn alpha_range_contains(prefix: &str, target_c: u8, start_tok: &str, end_tok: &str) -> bool {
    let Some((p_start, start_c)) = split_alpha_pin_name(start_tok) else {
        return false;
    };
    let Some((p_end, end_c)) = split_alpha_pin_name(end_tok) else {
        return false;
    };
    p_start == prefix && p_end == prefix && start_c < end_c && (start_c..=end_c).contains(&target_c)
}

#[cfg(test)]
fn matches_name_before_paren(page_text: &str, name: &str) -> bool {
    CachedPage::new(page_text).matches_name_before_paren(name)
}

/// Bounded stray-space matching on raw `page_text`:
/// - Collapses spaces/newlines adjacent to `-`/`_`/`/` (`PC15- OSC32_OUT`,
///   `TIM2_ CH1`, `UART1 _CK`, `PC15-\nOSC32_OUT`).
/// - Allows `<= 2` single interior spaces inside a token (`O utput2`,
///   `V BUSON`, `OSC32_O UT`) ONLY when:
///   (a) strict non-alphanumeric / non-underscore outer boundaries in raw text,
///   (b) for an interior alnum-to-alnum space, target `name` has length >= 5
///   and neither piece is a standalone numeric pin number,
///   (c) never crosses `>= 2` consecutive spaces (`  `), `\t`, or blank lines (`\n\n`).
fn matches_with_stray_spaces(
    page_text: &str,
    name: &str,
    chunk_rows: &[Seen],
    self_num: &str,
) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return false;
    }
    let target_chars: Vec<char> = trimmed.chars().map(|c| c.to_ascii_lowercase()).collect();
    if target_chars.len() < 2 {
        return false;
    }
    let has_compound_punct = trimmed.contains(['-', '_', '/']);
    let first_target = target_chars[0];
    let is_outer_ident = |c: char| c.is_alphanumeric() || c == '_';
    for (start, ch) in page_text.char_indices() {
        if ch.to_ascii_lowercase() != first_target {
            continue;
        }
        // (a) Strict left outer boundary in raw text.
        if page_text[..start]
            .chars()
            .next_back()
            .is_some_and(is_outer_ident)
        {
            continue;
        }
        let mut pos = start + ch.len_utf8();
        let mut interior_spaces = 0usize;
        let mut saw_any_ws = false;
        let mut saw_interior_nl = false;
        let mut piece_start = start;
        let mut pieces: Vec<&str> = Vec::new();
        let mut ok = true;
        for ti in 1..target_chars.len() {
            let ws_start = pos;
            while let Some(next_c) = page_text[pos..].chars().next() {
                if next_c.is_whitespace() {
                    pos += next_c.len_utf8();
                } else {
                    break;
                }
            }
            if pos > ws_start {
                saw_any_ws = true;
                let ws = &page_text[ws_start..pos];
                // (c) Never cross >= 2 consecutive spaces, tabs, or blank lines.
                let nl_count = ws.chars().filter(|&c| c == '\n').count();
                if ws.contains("  ") || ws.contains('\t') || nl_count >= 2 {
                    ok = false;
                    break;
                }
                let adj_punct = matches!(target_chars[ti - 1], '-' | '_' | '/')
                    || matches!(target_chars[ti], '-' | '_' | '/');
                if !adj_punct {
                    // Interior alnum-to-alnum break: single ASCII space or single newline
                    // (for compound names with `-`/`_`/`/`), <= 2 total, target length >= 5.
                    let is_single_nl = ws == "\n" || ws == "\r\n";
                    if (ws != " " && !is_single_nl) || target_chars.len() < 5 {
                        ok = false;
                        break;
                    }
                    if is_single_nl {
                        if !has_compound_punct {
                            ok = false;
                            break;
                        }
                        saw_interior_nl = true;
                    }
                    interior_spaces += 1;
                    if interior_spaces > 2 {
                        ok = false;
                        break;
                    }
                    pieces.push(&page_text[piece_start..ws_start]);
                    piece_start = pos;
                }
            }
            let Some(next_c) = page_text[pos..].chars().next() else {
                ok = false;
                break;
            };
            if next_c.to_ascii_lowercase() != target_chars[ti] {
                ok = false;
                break;
            }
            pos += next_c.len_utf8();
        }
        if !ok || !saw_any_ws {
            continue;
        }
        // (a) Strict right outer boundary in raw text.
        if page_text[pos..].chars().next().is_some_and(is_outer_ident) {
            continue;
        }
        // (b) When interior alnum-to-alnum breaks were crossed, neither piece
        //     may be a standalone numeric pin number (all ASCII digits).
        if interior_spaces > 0 {
            pieces.push(&page_text[piece_start..pos]);
            let has_numeric_piece = pieces.iter().any(|p| {
                let p = p.trim();
                !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())
            });
            if has_numeric_piece {
                continue;
            }
        }
        // (d) For mid-word newline wraps (e.g. `PC14-\nOSC32_I\nN`), reject if any
        //     line piece equals another pin's name in `chunk_rows` (prevents joining
        //     adjacent rows like `IN1_A\nIN2_B` -> `IN1_AIN2_B`).
        if saw_interior_nl {
            let collides_with_sibling = page_text[start..pos].split('\n').any(|seg| {
                let seg = seg.trim();
                !seg.is_empty()
                    && chunk_rows.iter().any(|other| {
                        other.number != self_num
                            && !other.name.trim().is_empty()
                            && other.name.trim().eq_ignore_ascii_case(seg)
                    })
            });
            if collides_with_sibling {
                continue;
            }
        }
        return true;
    }
    false
}

/// Cached version of [`row_name_printed`] that reuses per-page tokenized,
/// lowercased, and normalized views across every row in a `pin-cite` step.
fn row_name_printed_cached<'a>(
    cache: &mut CitePageCache<'a>,
    state: &State,
    row: &Seen,
    page_text: &'a str,
) -> bool {
    let page = cache.page(page_text);
    if page.printed(&row.name) {
        return true;
    }
    if page.matches_number_attached_separator(&row.number, &row.name) {
        return true;
    }
    if page.matches_printed_name_range(&row.name) {
        return true;
    }
    if page.matches_name_with_pin_parens(&row.number, &row.name) {
        return true;
    }
    if page.matches_name_before_paren(&row.name) {
        return true;
    }
    if matches_with_stray_spaces(page_text, &row.name, &state.chunk_rows, &row.number) {
        return true;
    }
    if let Some((base, has_overbar)) = strip_kicad_markup(&row.name) {
        let base_printed = page.printed(&base)
            || page.matches_name_before_paren(&base)
            || matches_with_stray_spaces(page_text, &base, &state.chunk_rows, &row.number);
        if base_printed {
            if !has_overbar {
                return true;
            }
            if is_power_or_ground_pin(row, &base) {
                return page.page_has_overbar_for_token(&base);
            }
            if page.page_has_overbar_for_token(&base) {
                return true;
            }
            let row_hints_active_low = row.polarity.as_deref() == Some("active_low")
                || row.note_active_low
                || row.note.as_deref().is_some_and(pin_note_hints_active_low);
            let has_sibling_unbarred = state.chunk_rows.iter().any(|other| {
                other.number != row.number && other.name.trim().eq_ignore_ascii_case(&base)
            });
            if row_hints_active_low && (page.has_active_low_wording() || has_sibling_unbarred) {
                return true;
            }
            if is_partial_slash_overbar(&row.name) {
                let has_wording = page.has_active_low_wording();
                let low = page.lower();
                if has_wording || low.contains("shift or load") || low.contains("shift/load") {
                    return true;
                }
            }
        }
    }
    let trimmed = row.name.trim();
    if let Some(base) = trimmed
        .strip_suffix("_N")
        .or_else(|| trimmed.strip_suffix("_n"))
        && !base.is_empty()
        && page.printed(base)
    {
        let active_low_indicated = row.polarity.as_deref() == Some("active_low")
            || row.note_active_low
            || row.note.as_deref().is_some_and(pin_note_hints_active_low)
            || page.has_overbar_char()
            || page.has_active_low_wording()
            || state.chunk_rows.iter().any(|other| {
                other.number != row.number && other.name.trim().eq_ignore_ascii_case(base)
            });
        if active_low_indicated {
            return true;
        }
    }
    page.matches_shared_label_sign(&row.name)
}

/// True when `row` carries valid KiCad overbar markup on a non-power,
/// non-active_high signal pin whose bare `base` name IS printed in `page_text`,
/// assuming `row_name_printed` is already known to be false for `row`.
fn row_has_unverified_overbar_base_cached<'a>(
    cache: &mut CitePageCache<'a>,
    state: &State,
    row: &Seen,
    page_text: &'a str,
) -> bool {
    if row.unnamed || row.polarity.as_deref() == Some("active_high") {
        return false;
    }
    let Some((base, true)) = strip_kicad_markup(&row.name) else {
        return false;
    };
    if is_power_or_ground_pin(row, &base) {
        return false;
    }
    let page = cache.page(page_text);
    page.printed(&base)
        || page.matches_name_before_paren(&base)
        || matches_with_stray_spaces(page_text, &base, &state.chunk_rows, &row.number)
}

/// True when `row` carries a leading or trailing `+` / `-` sign qualifier
/// (e.g. `Inputs 1 +`, `Inputs 2 +`, `INA+`, `VCC+`) whose stripped `base`
/// (`base.len() >= 2`) IS printed in `page_text`, assuming `row_name_printed`
/// is already known to be false for `row`.
fn row_has_unverified_shared_sign_base_cached<'a>(
    cache: &mut CitePageCache<'a>,
    row: &Seen,
    page_text: &'a str,
) -> bool {
    if row.unnamed {
        return false;
    }
    let trimmed = row.name.trim();
    let page = cache.page(page_text);
    if let Some(last) = trimmed.chars().next_back()
        && matches!(last, '+' | '-' | '\u{2212}' | '\u{2013}')
    {
        let base = trimmed[..trimmed.len() - last.len_utf8()].trim();
        if base.len() >= 2 && page.matches_shared_label_base(base) {
            return true;
        }
    }
    if let Some(first) = trimmed.chars().next()
        && matches!(first, '+' | '-' | '\u{2212}' | '\u{2013}')
    {
        let base = trimmed[first.len_utf8()..].trim();
        if base.len() >= 2 && page.matches_shared_label_base(base) {
            return true;
        }
    }
    false
}

fn row_is_unverified_overbar_cached<'a>(
    cache: &mut CitePageCache<'a>,
    state: &State,
    row: &Seen,
    pin_pages: &[u32],
    pages: &'a BTreeMap<u32, String>,
    raw_text: &'a str,
) -> bool {
    let page_text = pin_page_text_for_row(pin_pages, pages, raw_text, row);
    row_has_unverified_overbar_base_cached(cache, state, row, page_text)
        || (row.page.is_none()
            && !pages.is_empty()
            && pin_pages.len() > 1
            && pin_pages.iter().any(|p| {
                pages
                    .get(p)
                    .is_some_and(|t| row_has_unverified_overbar_base_cached(cache, state, row, t))
            }))
}

fn row_is_unverified_shared_sign_cached<'a>(
    cache: &mut CitePageCache<'a>,
    row: &Seen,
    pin_pages: &[u32],
    pages: &'a BTreeMap<u32, String>,
    raw_text: &'a str,
) -> bool {
    let page_text = pin_page_text_for_row(pin_pages, pages, raw_text, row);
    row_has_unverified_shared_sign_base_cached(cache, row, page_text)
        || (row.page.is_none()
            && !pages.is_empty()
            && pin_pages.len() > 1
            && pin_pages.iter().any(|p| {
                pages
                    .get(p)
                    .is_some_and(|t| row_has_unverified_shared_sign_base_cached(cache, row, t))
            }))
}

struct RowEval {
    primary_name_ok: bool,
    primary_type_ok: bool,
    name_ok: bool,
    type_ok: bool,
    unnamed_named: bool,
    ep_page: Option<u32>,
    two_term_ev: Option<&'static str>,
}

fn evaluate_chunk_rows<'a>(
    cache: &mut CitePageCache<'a>,
    state: &State,
    pin_pages: &[u32],
    pages: &'a BTreeMap<u32, String>,
    raw_text: &'a str,
) -> Vec<RowEval> {
    let mut evals = Vec::with_capacity(state.chunk_rows.len());
    for row in &state.chunk_rows {
        let page_text = pin_page_text_for_row(pin_pages, pages, raw_text, row);
        if row.unnamed {
            let unnamed_named = cache
                .page(page_text)
                .page_names_terminal_number(&row.number, state.terminals);
            let primary_name_ok = row_name_printed_cached(cache, state, row, page_text)
                || two_terminal_evidence_cached(cache, state, row, page_text).is_some();
            let primary_type_ok = no_type(&row.code) || cache.printed(page_text, &row.code);
            evals.push(RowEval {
                primary_name_ok,
                primary_type_ok,
                name_ok: false,
                type_ok: true,
                unnamed_named,
                ep_page: None,
                two_term_ev: None,
            });
            continue;
        }
        let name_printed = row_name_printed_cached(cache, state, row, page_text);
        let two_term_ev = if name_printed {
            None
        } else {
            two_terminal_evidence_cached(cache, state, row, page_text)
        };
        let primary_name_ok = name_printed || two_term_ev.is_some();
        let ep_page = if !primary_name_ok && is_exposed_pad_row(row) {
            find_exposed_pad_page_cached(cache, state, row, pages, raw_text)
        } else {
            None
        };
        let name_on_other = !primary_name_ok
            && ep_page.is_none()
            && row.page.is_none()
            && !pages.is_empty()
            && pin_pages.len() > 1
            && pin_pages.iter().any(|p| {
                pages
                    .get(p)
                    .is_some_and(|t| row_name_printed_cached(cache, state, row, t))
            });
        let name_ok = primary_name_ok || ep_page.is_some() || name_on_other;

        let primary_type_ok = no_type(&row.code) || cache.printed(page_text, &row.code);
        let type_ok = primary_type_ok
            || (row.page.is_none()
                && !pages.is_empty()
                && pin_pages.len() > 1
                && pin_pages
                    .iter()
                    .any(|p| pages.get(p).is_some_and(|t| cache.printed(t, &row.code))));
        evals.push(RowEval {
            primary_name_ok,
            primary_type_ok,
            name_ok,
            type_ok,
            unnamed_named: false,
            ep_page,
            two_term_ev,
        });
    }
    evals
}

struct VisualQualifiers {
    has_overbar: bool,
    has_shared_sign: bool,
    flags: Vec<(bool, bool)>,
}

fn unverified_visual_qualifiers_from_evals<'a>(
    cache: &mut CitePageCache<'a>,
    state: &State,
    pin_pages: &[u32],
    pages: &'a BTreeMap<u32, String>,
    raw_text: &'a str,
    evals: &[RowEval],
) -> Option<VisualQualifiers> {
    if state.chunk_rows.is_empty() {
        return None;
    }
    let mut saw_overbar = false;
    let mut saw_shared_sign = false;
    let mut flags = Vec::with_capacity(state.chunk_rows.len());
    for (row, ev) in state.chunk_rows.iter().zip(evals) {
        if row.unnamed {
            if ev.unnamed_named {
                return None;
            }
            flags.push((false, false));
            continue;
        }
        if !ev.type_ok {
            return None;
        }
        if ev.name_ok {
            flags.push((false, false));
            continue;
        }
        if row_is_unverified_overbar_cached(cache, state, row, pin_pages, pages, raw_text) {
            saw_overbar = true;
            flags.push((true, false));
        } else if row_is_unverified_shared_sign_cached(cache, row, pin_pages, pages, raw_text) {
            saw_shared_sign = true;
            flags.push((false, true));
        } else {
            return None;
        }
    }
    (saw_overbar || saw_shared_sign).then_some(VisualQualifiers {
        has_overbar: saw_overbar,
        has_shared_sign: saw_shared_sign,
        flags,
    })
}

fn only_erratum_unprinted_from_evals(state: &State, evals: &[RowEval]) -> bool {
    if state.chunk_rows.is_empty() {
        return false;
    }
    let mut saw_erratum_unprinted = false;
    for (row, ev) in state.chunk_rows.iter().zip(evals) {
        if row.unnamed {
            if ev.unnamed_named {
                return false;
            }
            continue;
        }
        if ev.name_ok && ev.type_ok {
            continue;
        }
        if row.erratum.is_some() {
            saw_erratum_unprinted = true;
        } else {
            return false;
        }
    }
    saw_erratum_unprinted
}

fn missing_only_exposed_pad_from_evals(state: &State, evals: &[RowEval]) -> bool {
    if state.pages.package_page_list().is_empty() {
        return false;
    }
    let mut saw_missing_ep = false;
    for (row, ev) in state.chunk_rows.iter().zip(evals) {
        if !ev.primary_name_ok || !ev.primary_type_ok {
            if is_exposed_pad_row(row) && ev.primary_type_ok {
                saw_missing_ep = true;
            } else {
                return false;
            }
        }
    }
    saw_missing_ep
}

fn page_lacks_usable_pin_table_from_evals<'a>(
    cache: &mut CitePageCache<'a>,
    state: &State,
    pin_pages: &[u32],
    pages: &'a BTreeMap<u32, String>,
    raw_text: &'a str,
    evals: &[RowEval],
) -> bool {
    if state.chunk_rows.is_empty() {
        return false;
    }
    if !crate::searchable(raw_text) {
        return true;
    }
    let mut checked_pages: Vec<&'a str> = Vec::new();
    let mut distinct_names: Vec<String> = Vec::new();
    let mut matched_distinct = 0usize;
    let mut chunk_pin_nums: Vec<String> = Vec::new();
    for (row, ev) in state.chunk_rows.iter().zip(evals) {
        let pt = pin_page_text_for_row(pin_pages, pages, raw_text, row);
        if !checked_pages.contains(&pt) {
            checked_pages.push(pt);
        }
        let num = row.number.trim().to_ascii_lowercase();
        if !num.is_empty() && !chunk_pin_nums.contains(&num) {
            chunk_pin_nums.push(num);
        }
        if row.unnamed {
            continue;
        }
        let key = row.name.trim().to_ascii_lowercase();
        if key.is_empty() || distinct_names.contains(&key) {
            continue;
        }
        distinct_names.push(key);
        if ev.primary_name_ok {
            matched_distinct += 1;
        }
    }
    let total = distinct_names.len();
    if total == 0 {
        return false;
    }
    let has_relevant_structured_table = checked_pages.iter().any(|pt| {
        let detected = cache.page(pt).structured_rows(state.terminals);
        if detected.len() < 2 {
            return false;
        }
        if matched_distinct > 0 {
            return true;
        }
        let overlap = chunk_pin_nums
            .iter()
            .filter(|n| detected.iter().any(|d| d.eq_ignore_ascii_case(n)))
            .count();
        !chunk_pin_nums.is_empty() && overlap * 2 >= chunk_pin_nums.len()
    });
    if has_relevant_structured_table {
        return false;
    }
    if total <= 3 {
        matched_distinct < total
    } else {
        matched_distinct * 2 < total
    }
}

fn visual_qualifier_pages_from_flags(state: &State, flags: &[(bool, bool)]) -> Vec<u32> {
    let pin_pages = state.pages.pin_page_list();
    let mut cited: Vec<u32> = state
        .chunk_rows
        .iter()
        .zip(flags)
        .filter(|(_, (is_ov, is_sign))| *is_ov || *is_sign)
        .filter_map(|(r, _)| r.page)
        .filter(|p| pin_pages.is_empty() || pin_pages.contains(p))
        .collect();
    cited.sort_unstable();
    cited.dedup();
    if cited.is_empty() {
        cited = pages_to_render_for_chunk(state);
    }
    cited.truncate(4);
    cited
}

fn accept_unverified_visual_qualifiers_from_flags(
    state: &mut State,
    text: &str,
    flags: &[(bool, bool)],
) -> Vec<Request> {
    let mut overbar_pins: Vec<String> = Vec::new();
    let mut sign_pins: Vec<String> = Vec::new();
    for (row, &(is_ov, is_sign)) in state.chunk_rows.iter_mut().zip(flags) {
        if is_ov {
            row.overbar_unverified = true;
            row.text_verified = false;
            overbar_pins.push(format!("{} ({})", row.number, row.name));
        } else if is_sign {
            row.overbar_unverified = false;
            row.text_verified = false;
            sign_pins.push(format!("{} ({})", row.number, row.name));
        } else {
            row.overbar_unverified = false;
            row.text_verified = !row.unnamed;
        }
    }
    state.pin_page_blind = false;
    state.pin_page_diagram = false;
    if !overbar_pins.is_empty() {
        state.flag(
            "pin.overbar_unverified",
            None,
            format!(
                "Overbar pin(s) {} have bare names in extracted text without explicit active-low wording; overbar requires visual confirmation.",
                overbar_pins.join(", ")
            ),
        );
    }
    if !sign_pins.is_empty() {
        state.flag(
            "pin.page_image",
            None,
            format!(
                "Sign-qualified pin(s) {} have base names in extracted text without printed +/- tokens; confirmed from rendered page image (page_image; unverified visual reading requires person confirmation).",
                sign_pins.join(", ")
            ),
        );
    }
    check_errata_and_advance(state, text)
}

fn is_unit_or_heading_word(tok: &str) -> bool {
    let trimmed = tok.trim_matches(|c: char| matches!(c, '.' | ':' | ',' | ';' | '(' | ')'));
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("http") || lower.contains("www.") || lower.starts_with("www") {
        return true;
    }
    // Common short English prose prepositions/conjunctions when NOT written as
    // ALL-CAPS pin names (so uppercase `IN` / `ON` / `OR` remain valid pin names
    // in real tables while prose `of`/`in`/`on`/`to`/`at`/`by`/`or`/`is` are rejected).
    let is_all_caps = trimmed.len() >= 2 && trimmed.bytes().all(|b| b.is_ascii_uppercase());
    if !is_all_caps
        && matches!(
            lower.as_str(),
            "of" | "is" | "or" | "to" | "by" | "at" | "on" | "in"
        )
    {
        return true;
    }
    matches!(
        lower.as_str(),
        "v" | "mv"
            | "kv"
            | "a"
            | "ma"
            | "ua"
            | "µa"
            | "na"
            | "w"
            | "mw"
            | "uw"
            | "hz"
            | "khz"
            | "mhz"
            | "ghz"
            | "ns"
            | "us"
            | "µs"
            | "ms"
            | "s"
            | "ps"
            | "mm"
            | "cm"
            | "mil"
            | "°c"
            | "c"
            | "k"
            | "pf"
            | "nf"
            | "uf"
            | "µf"
            | "ohm"
            | "ω"
            | "kω"
            | "mω"
            | "%"
            | "db"
            | "min"
            | "typ"
            | "max"
            | "pin"
            | "pins"
            | "figure"
            | "fig"
            | "table"
            | "section"
            | "note"
            | "notes"
            | "page"
            | "rev"
            | "revision"
            | "features"
            | "description"
            | "applications"
            | "package"
            | "ordering"
            | "electrical"
            | "absolute"
            | "maximum"
            | "recommended"
            | "typical"
            | "general"
            | "introduction"
            | "overview"
            | "history"
            | "mechanical"
            | "dimensions"
            | "thermal"
            | "switching"
            | "timing"
            | "functional"
            | "block"
            | "diagram"
            | "schematic"
            | "layout"
            | "copyright"
            | "specifications"
            | "characteristics"
            | "configuration"
            | "connections"
            | "box"
            | "edition"
            | "version"
            | "chapter"
            | "sheet"
            | "part"
            | "step"
            | "docid"
            | "top"
            | "bottom"
            | "view"
            | "of"
            | "the"
            | "see"
            | "for"
            | "all"
            | "please"
            | "this"
            | "these"
            | "are"
            | "with"
            | "and"
            | "from"
            | "halogen"
            | "luminous"
            | "mounted"
            | "tested"
            | "valid"
            | "subject"
            | "unless"
            | "amps"
            | "amp"
            | "volts"
            | "volt"
            | "ohms"
            | "mohm"
            | "mohms"
            | "vac"
            | "vdc"
            | "watts"
            | "watt"
            | "nts"
            | "scale"
            | "dwg"
            | "rms"
            | "position"
            | "positions"
            | "pos"
            | "plcs"
            | "uses"
            | "use"
            | "molded"
            | "staked"
            | "each"
            | "qty"
            | "req"
            | "lead"
            | "leads"
            | "style"
            | "styles"
            | "option"
            | "options"
            | "series"
            | "type"
            | "types"
            | "only"
            | "complementary"
    )
}

fn has_unbalanced_close_paren(line: &str) -> bool {
    let mut depth: usize = 0;
    for b in line.bytes() {
        match b {
            b'(' => depth += 1,
            b')' => {
                if depth == 0 {
                    return true;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    false
}

fn starts_with_part_num_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    digits >= 2 && bytes.get(digits) == Some(&b'-')
}

fn looks_like_pin_ident(tok: &str) -> bool {
    let t = tok.trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '(' | ')'));
    !t.is_empty()
        && t.len() <= 24
        && !is_unit_or_heading_word(t)
        && !starts_with_part_num_prefix(t)
        && t.chars().any(|c| c.is_ascii_alphabetic())
        && t.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '_' | '-' | '/' | '+' | '~' | '{' | '}' | '#' | '.' | '^')
        })
}

fn parse_small_pin_num(tok: &str, max_pin: u32) -> Option<String> {
    // Do NOT strip trailing `.` so numbered prose lines (`1. See ...`, `2. The ...`)
    // are never misread as pin-table rows, and only unwrap balanced `(...)` so list
    // bullets (`1)`, `2)`) and unclosed leading `(` (`(6`, `(3`) are rejected.
    let mut t = tok.trim_matches(|c: char| matches!(c, ':' | ',' | ';'));
    while t.starts_with('(') && t.ends_with(')') && t.len() >= 2 {
        t = &t[1..t.len() - 1];
    }
    if t.is_empty() || t.contains('.') {
        return None;
    }
    if let Ok(n) = t.parse::<u32>()
        && (1..=max_pin).contains(&n)
    {
        return Some(n.to_string());
    }
    let bytes = t.as_bytes();
    if (2..=4).contains(&bytes.len())
        && bytes[0].is_ascii_uppercase()
        && let Some(pos) = bytes.iter().position(u8::is_ascii_digit)
        && (1..=2).contains(&pos)
        && bytes[..pos].iter().all(u8::is_ascii_uppercase)
        && bytes[pos..].iter().all(u8::is_ascii_digit)
    {
        return Some(t.to_string());
    }
    None
}

fn is_title_case_word(tok: &str) -> bool {
    let clean = tok.trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '(' | ')' | '.'));
    let mut parts = clean.split('-');
    let Some(first_part) = parts.next() else {
        return false;
    };
    let is_cap = |seg: &str| {
        let mut chars = seg.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        let rest: Vec<char> = chars.collect();
        first.is_ascii_uppercase()
            && !rest.is_empty()
            && rest.iter().all(|c| c.is_ascii_lowercase())
    };
    let is_low = |seg: &str| !seg.is_empty() && seg.chars().all(|c| c.is_ascii_lowercase());
    is_cap(first_part) && parts.all(|part| is_cap(part) || is_low(part))
}

fn is_lowercase_prose_word(tok: &str) -> bool {
    let clean = tok.trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '(' | ')' | '.'));
    !clean.is_empty()
        && clean
            .chars()
            .all(|c| c.is_ascii_lowercase() || matches!(c, '-' | '/'))
        && clean.chars().any(|c| c.is_ascii_lowercase())
}

/// True when `toks[start..]` looks like an English sentence (a Title-case word
/// followed immediately by 3+ lowercase words) or contains a URL.
fn is_prose_or_url_line(toks: &[&str], start: usize) -> bool {
    if toks.iter().any(|t| {
        let low = t.to_ascii_lowercase();
        low.contains("http://") || low.contains("https://") || low.contains("www.")
    }) {
        return true;
    }
    if let Some(&head) = toks.get(start)
        && is_title_case_word(head)
        && toks.len() >= start + 4
        && toks[start + 1..start + 4]
            .iter()
            .all(|w| is_lowercase_prose_word(w))
    {
        return true;
    }
    false
}

/// Extract structured pin numbers from `page_text`, rejecting numbered prose
/// (`1. See ...`), `"N of M"` page headers, URLs, prose words, and sentence-like runs.
fn structured_pin_table_row_numbers(page_text: &str, terminal_count: u32) -> Vec<String> {
    let max_pin = if terminal_count > 0 {
        terminal_count.min(1024)
    } else {
        16
    };
    let mut num_first: Vec<String> = Vec::new();
    let mut ident_first: Vec<String> = Vec::new();
    for line in page_text.lines() {
        let toks: Vec<&str> = line.split_whitespace().collect();
        if toks.len() < 2 {
            continue;
        }
        let (num_idx, name_idx) = if toks[0].eq_ignore_ascii_case("pin") && toks.len() >= 3 {
            (1, 2)
        } else {
            (0, 1)
        };
        // Reject `"N of M"` page headers (e.g. `1 of 12`, `Page 2 of 14`).
        if toks
            .get(num_idx + 1)
            .is_some_and(|w| w.eq_ignore_ascii_case("of"))
        {
            continue;
        }
        if is_prose_or_url_line(&toks, name_idx) {
            continue;
        }
        let followed_by_spec_word = toks.get(name_idx + 1).is_some_and(|w| {
            let clean = w.trim_matches(|c: char| matches!(c, '.' | ':' | ',' | ';' | '(' | ')'));
            clean.eq_ignore_ascii_case("max")
                || clean.eq_ignore_ascii_case("min")
                || clean.eq_ignore_ascii_case("typ")
                || clean.eq_ignore_ascii_case("rms")
        });
        if !followed_by_spec_word
            && let Some(num) = parse_small_pin_num(toks[num_idx], max_pin)
            && looks_like_pin_ident(toks[name_idx])
        {
            if !num_first.contains(&num) {
                num_first.push(num);
            }
            continue;
        }
        if !is_prose_or_url_line(&toks, 0)
            && !toks[0].starts_with('(')
            && !toks[0].ends_with(':')
            && !has_unbalanced_close_paren(line)
            && looks_like_pin_ident(toks[0])
            && let Some(num) = parse_small_pin_num(toks[1], max_pin)
            && !toks
                .get(2)
                .is_some_and(|w| *w == "&" || w.eq_ignore_ascii_case("of"))
            && toks.get(2).is_none_or(|t| !is_unit_or_heading_word(t))
            && !ident_first.contains(&num)
        {
            ident_first.push(num);
        }
    }
    let mut distinct_nums: Vec<String> = Vec::new();
    if num_first.len() >= 2 {
        distinct_nums.extend(num_first);
    }
    if ident_first.len() >= 2 {
        for num in ident_first {
            if !distinct_nums.contains(&num) {
                distinct_nums.push(num);
            }
        }
    }
    if distinct_nums.len() < 2 {
        // Some PDF extractors flatten a pin table onto one line (e.g.
        // `PIN NAME TYPE 1 IN P 2 GND P ...` or `PIN 1 IN PIN 2 GND ...`).
        // Detect inline `PIN <num> <ident>` tuples while rejecting prose/URL
        // lines and `"N of M"` headers.
        let mut inline_nums: Vec<String> = Vec::new();
        for line in page_text.lines() {
            let toks: Vec<&str> = line.split_whitespace().collect();
            if toks.len() < 4 || is_prose_or_url_line(&toks, 0) {
                continue;
            }
            for i in 0..toks.len().saturating_sub(2) {
                if toks[i].eq_ignore_ascii_case("pin")
                    && !toks
                        .get(i + 2)
                        .is_some_and(|w| w.eq_ignore_ascii_case("of"))
                    && let Some(num) = parse_small_pin_num(toks[i + 1], max_pin)
                    && looks_like_pin_ident(toks[i + 2])
                    && !inline_nums.contains(&num)
                {
                    inline_nums.push(num);
                }
            }
        }
        if inline_nums.len() >= 2 {
            distinct_nums = inline_nums;
        }
    }
    distinct_nums
}

#[cfg(test)]
fn has_structured_pin_table_rows(page_text: &str, terminal_count: u32) -> bool {
    structured_pin_table_row_numbers(page_text, terminal_count).len() >= 2
}

/// Per-table / per-figure usability check: returns `true` ONLY when the cited
/// pin page's extracted text lacks structured pin-table rows AND too few
/// submitted distinct (non-unnamed) pin names appear in the page text.
#[cfg(test)]
pub fn page_lacks_usable_pin_table(state: &State, text: &str) -> bool {
    if state.chunk_rows.is_empty() {
        return false;
    }
    if !crate::searchable(text) {
        return true;
    }
    let pages = crate::rules::sections(text);
    let pin_pages = state.pages.pin_page_list();
    let mut cache = CitePageCache::new();
    let evals = evaluate_chunk_rows(&mut cache, state, &pin_pages, &pages, text);
    page_lacks_usable_pin_table_from_evals(&mut cache, state, &pin_pages, &pages, text, &evals)
}

pub(crate) fn pages_to_render_for_chunk(state: &State) -> Vec<u32> {
    let pin_pages = state.pages.pin_page_list();
    let mut cited: Vec<u32> = state
        .chunk_rows
        .iter()
        .filter_map(|r| r.page)
        .filter(|p| pin_pages.is_empty() || pin_pages.contains(p))
        .collect();
    cited.sort_unstable();
    cited.dedup();
    if cited.is_empty() {
        cited = pin_pages;
    }
    if cited.is_empty() && state.pages.pin_table > 0 {
        cited.push(state.pages.pin_table);
    }
    cited.truncate(4);
    cited
}

pub(crate) fn erratum_pages_to_read(state: &State) -> Vec<u32> {
    let mut pages: Vec<u32> = state
        .chunk_rows
        .iter()
        .filter_map(|r| r.erratum.as_ref().map(|e| e.support_page))
        .filter(|&p| p > 0)
        .collect();
    pages.sort_unstable();
    pages.dedup();
    pages
}

fn validate_erratum(
    state: &State,
    erratum: &PinErratum,
    number: &str,
) -> Result<PinErratum, String> {
    let reason = clean_electrical_text(&erratum.reason);
    let quote = clean_electrical_text(&erratum.quote);
    if reason.is_empty() {
        return Err(format!(
            "Pin {number}: erratum requires a non-empty reason."
        ));
    }
    if quote.is_empty() {
        return Err(format!(
            "Pin {number}: erratum requires a non-empty verbatim quote printed on support_page."
        ));
    }
    if reason.len() > 512 || quote.len() > 512 {
        return Err(format!(
            "Pin {number}: erratum reason and quote must each be at most 512 bytes."
        ));
    }
    if reason.chars().any(char::is_control)
        || quote.chars().any(char::is_control)
        || crate::ratings::has_private_use(&reason)
        || crate::ratings::has_private_use(&quote)
    {
        return Err(format!(
            "Pin {number}: erratum reason and quote must not contain control or private-use characters."
        ));
    }
    let max_page = state
        .sheets
        .iter()
        .find(|s| s.title == state.pages.document)
        .or_else(|| state.sheets.first())
        .map_or(0, |s| s.pages);
    if erratum.support_page == 0 || (max_page > 0 && erratum.support_page > max_page) {
        return Err(format!(
            "Pin {number}: erratum support_page {} is outside {}.",
            erratum.support_page, state.pages.document
        ));
    }
    Ok(PinErratum {
        reason,
        support_page: erratum.support_page,
        quote,
    })
}

pub(crate) fn verify_errata_on_pages(
    state: &State,
    pages: &BTreeMap<u32, String>,
    raw_text: &str,
) -> Result<Vec<u32>, String> {
    let mut pending: Vec<u32> = Vec::new();
    for row in &state.chunk_rows {
        let Some(ref erratum) = row.erratum else {
            continue;
        };
        let loaded = if pages.is_empty() {
            (erratum.support_page == state.pages.pin_table).then_some(raw_text)
        } else {
            pages.get(&erratum.support_page).map(String::as_str)
        };
        if let Some(page_text) = loaded {
            if page_text.trim().is_empty() || !crate::written(page_text, &erratum.quote) {
                return Err(format!(
                    "Pin {} ({}) erratum quote \"{}\" is not printed on support page {}.",
                    row.number, row.name, erratum.quote, erratum.support_page
                ));
            }
        } else if !pending.contains(&erratum.support_page) {
            pending.push(erratum.support_page);
        }
    }
    pending.sort_unstable();
    Ok(pending)
}

pub(crate) fn verify_errata_fetched(state: &State, text: &str) -> Result<(), String> {
    let pages = crate::rules::sections(text);
    let wanted = erratum_pages_to_read(state);
    for row in &state.chunk_rows {
        let Some(ref erratum) = row.erratum else {
            continue;
        };
        let page_text =
            if pages.is_empty() && wanted.len() == 1 && wanted[0] == erratum.support_page {
                text
            } else {
                pages
                    .get(&erratum.support_page)
                    .map(String::as_str)
                    .unwrap_or_default()
            };
        if page_text.trim().is_empty() || !crate::written(page_text, &erratum.quote) {
            return Err(format!(
                "Pin {} ({}) erratum quote \"{}\" is not printed on support page {}.",
                row.number, row.name, erratum.quote, erratum.support_page
            ));
        }
    }
    Ok(())
}

/// Handle `assist.document_page` reply for `"pin-page-image"`.
pub fn page_image_replied(
    state: &mut State,
    handle: String,
    refusal: Option<&sparksmith_generator_sdk::step::wire::Refusal>,
) -> Vec<Request> {
    if let Some(refusal) = refusal {
        state.pin_image_pages.clear();
        state.pin_images.clear();
        state.pin_page_image_read = false;
        state.pin_page_image_forced = false;
        let prev = state.note.clone();
        return refused(
            state,
            format!(
                "Page image could not be rendered ({}) and extracted text lacked a usable pin table: {prev}",
                refusal.message
            ),
        );
    }
    state.pin_images.push(handle);
    if state.pin_images.len() < state.pin_image_pages.len() {
        return ask(state, "pin-page-image", Phase::PinText);
    }
    let note_low = state.note.to_ascii_lowercase();
    if !state.pin_page_image_forced
        && !note_low.contains("overbar")
        && !note_low.contains("exposed pad")
        && !note_low.contains("sign qualifier")
        && !note_low.contains("erratum")
    {
        state.note = format!(
            "The extracted text of {} lacks a usable printed pin table. Read every pin number, name, and type directly from the rendered page image(s).",
            state.pages.pin_pages_words()
        );
    }
    state.chunk_attempt = 1;
    ask(state, "pins", Phase::Pins)
}

/// Handle `pin-cite` / `pin-cite-chunk` reply.
pub fn handle_cite(state: &mut State, text: &str, allow_ep_fallback: bool) -> Vec<Request> {
    let pages = crate::rules::sections(text);
    let pin_pages = state.pages.pin_page_list();
    let mut cache = CitePageCache::new();
    let evals = evaluate_chunk_rows(&mut cache, state, &pin_pages, &pages, text);

    let needed_pages = pages_to_render_for_chunk(state);
    let image_covers_chunk = state.pin_page_image_read
        && !state.pin_images.is_empty()
        && needed_pages
            .iter()
            .all(|p| state.pin_image_pages.contains(p));
    let pkg_pages: Vec<u32> = state
        .pages
        .package_page_list()
        .into_iter()
        .take(4)
        .collect();
    let image_covers_ep = state.pin_page_image_read
        && !state.pin_images.is_empty()
        && !pkg_pages.is_empty()
        && pkg_pages.iter().all(|p| state.pin_image_pages.contains(p));

    if image_covers_chunk || image_covers_ep {
        let ep_only_missing = missing_only_exposed_pad_from_evals(state, &evals);
        let lacks_table = if image_covers_chunk {
            page_lacks_usable_pin_table_from_evals(
                &mut cache, state, &pin_pages, &pages, text, &evals,
            )
        } else {
            false
        };
        let erratum_unprinted = if image_covers_chunk {
            only_erratum_unprinted_from_evals(state, &evals)
        } else {
            false
        };
        if (image_covers_chunk && (lacks_table || state.pin_page_image_forced || erratum_unprinted))
            || ep_only_missing
        {
            if let Some(why) = footnote_refusal_cached(&mut cache, state, text) {
                return refused(state, why);
            }
            if let Some(why) =
                duplicate_pin_refusal_cached(&mut cache, state, &pin_pages, &pages, text)
            {
                return refused(state, why);
            }
            for (row, ev) in state.chunk_rows.iter_mut().zip(&evals) {
                row.text_verified = !row.unnamed && ev.name_ok && ev.type_ok;
                row.overbar_unverified = false;
            }
            state.pin_page_blind = false;
            state.pin_page_diagram = false;
            state.any_pin_page_image = true;
            let flag_msg = if state.pin_page_image_forced {
                format!(
                    "Pin names on {} were escalated via pages/revise to rendered page image reading (page_image; unverified visual reading requires person confirmation).",
                    state.pages.pin_pages_words()
                )
            } else if erratum_unprinted && !lacks_table {
                format!(
                    "Erratum pin name(s) on {} were confirmed from rendered page image with verified erratum citation (page_image; unverified visual reading requires person confirmation).",
                    state.pages.pin_pages_words()
                )
            } else if ep_only_missing && !lacks_table {
                format!(
                    "Exposed pad on {} was confirmed from rendered package page image (page_image; unverified visual reading requires person confirmation).",
                    state.pages.pin_pages_words()
                )
            } else {
                format!(
                    "{} lacked a usable printed pin table; pin names were read from rendered page image (page_image; unverified visual reading requires person confirmation).",
                    state.pages.pin_pages_words()
                )
            };
            state.flag("pin.page_image", None, flag_msg);
            return check_errata_and_advance(state, text);
        }
    }

    if state.pin_page_image_read
        && !state.pin_images.is_empty()
        && let Some(qual) = unverified_visual_qualifiers_from_evals(
            &mut cache, state, &pin_pages, &pages, text, &evals,
        )
    {
        let qual_pages = visual_qualifier_pages_from_flags(state, &qual.flags);
        let image_covers_qualifiers =
            !qual_pages.is_empty() && qual_pages.iter().all(|p| state.pin_image_pages.contains(p));
        if image_covers_chunk || image_covers_qualifiers {
            if let Some(why) = footnote_refusal_cached(&mut cache, state, text) {
                return refused(state, why);
            }
            if let Some(why) =
                duplicate_pin_refusal_cached(&mut cache, state, &pin_pages, &pages, text)
            {
                return refused(state, why);
            }
            state.any_pin_page_image = true;
            return accept_unverified_visual_qualifiers_from_flags(state, text, &qual.flags);
        }
    }

    let check = not_on_page_from_evals(&mut cache, state, &pin_pages, &pages, text, &evals);
    match check {
        None => {
            if let Some(why) = footnote_refusal_cached(&mut cache, state, text) {
                return refused(state, why);
            }
            state.pin_page_blind = false;
            state.pin_page_diagram = false;
            state.pin_page_image_read = false;
            record_cite_evidence_from_evals(state, &evals);
            check_errata_and_advance(state, text)
        }
        Some(why) => {
            let ep_only_missing = missing_only_exposed_pad_from_evals(state, &evals);
            if allow_ep_fallback && ep_only_missing {
                return ask(state, "pin-ep-cite", Phase::PinCite);
            }
            let blind = !crate::searchable(text);
            if blind {
                state.pin_page_blind = true;
                state.pin_page_diagram = false;
                state.flag(
                    "pin.visual_only",
                    None,
                    format!(
                        "{} has no searchable text; pin names rely on visual review.",
                        state.pages.pin_pages_words()
                    ),
                );
                return check_errata_and_advance(state, text);
            }
            if let Some(qual) = unverified_visual_qualifiers_from_evals(
                &mut cache, state, &pin_pages, &pages, text, &evals,
            ) {
                if let Some(fwhy) = footnote_refusal_cached(&mut cache, state, text) {
                    return refused(state, fwhy);
                }
                if let Some(dwhy) =
                    duplicate_pin_refusal_cached(&mut cache, state, &pin_pages, &pages, text)
                {
                    return refused(state, dwhy);
                }
                if state.host_vision {
                    let qual_pages = visual_qualifier_pages_from_flags(state, &qual.flags);
                    state.pin_image_pages = qual_pages;
                    state.pin_images.clear();
                    state.pin_page_image_read = false;
                    state.note = match (qual.has_overbar, qual.has_shared_sign) {
                        (true, false) => format!(
                            "The extracted text of {} prints bare pin names without overbar characters. Confirm visually from the rendered page image(s) whether each overbarred pin actually has a printed overbar, and return the rows.",
                            state.pages.pin_pages_words()
                        ),
                        (false, true) => format!(
                            "The extracted text of {} prints base pin names without +/- sign qualifier characters. Confirm visually from the rendered page image(s) whether each +/- pin sign qualifier is printed on the pinout, and return the rows.",
                            state.pages.pin_pages_words()
                        ),
                        _ => format!(
                            "The extracted text of {} prints bare pin names without overbar or +/- sign qualifier characters. Confirm visually from the rendered page image(s) each overbar and +/- sign qualifier, and return the rows.",
                            state.pages.pin_pages_words()
                        ),
                    };
                    return ask(state, "pin-page-image", Phase::PinText);
                }
                if !qual.has_shared_sign {
                    return accept_unverified_visual_qualifiers_from_flags(
                        state,
                        text,
                        &qual.flags,
                    );
                }
            }
            let erratum_unprinted = only_erratum_unprinted_from_evals(state, &evals);
            if erratum_unprinted && state.host_vision {
                if let Some(fwhy) = footnote_refusal_cached(&mut cache, state, text) {
                    return refused(state, fwhy);
                }
                if let Some(dwhy) =
                    duplicate_pin_refusal_cached(&mut cache, state, &pin_pages, &pages, text)
                {
                    return refused(state, dwhy);
                }
                return match verify_errata_on_pages(state, &pages, text) {
                    Ok(pending) if !pending.is_empty() => {
                        ask(state, "pin-erratum-image-cite", Phase::PinCite)
                    }
                    Ok(_) => {
                        state.pin_image_pages = needed_pages;
                        state.pin_images.clear();
                        state.pin_page_image_read = false;
                        state.note = format!(
                            "Verified erratum citation for {} of {}; confirm the erratum pin name(s) visually from the rendered page image(s) and return the rows.",
                            state.pages.pin_pages_words(),
                            state.pages.document
                        );
                        ask(state, "pin-page-image", Phase::PinText)
                    }
                    Err(ewhy) => refused(state, ewhy),
                };
            }
            let lacks_table = page_lacks_usable_pin_table_from_evals(
                &mut cache, state, &pin_pages, &pages, text, &evals,
            );
            if (lacks_table || (!allow_ep_fallback && ep_only_missing)) && state.host_vision {
                state.note = why;
                state.pin_image_pages =
                    if !allow_ep_fallback && ep_only_missing && state.pages.drawing > 0 {
                        let mut pages = needed_pages;
                        if !pages.contains(&state.pages.drawing) {
                            pages.push(state.pages.drawing);
                        }
                        pages.truncate(4);
                        pages
                    } else {
                        needed_pages
                    };
                state.pin_images.clear();
                state.pin_page_image_read = false;
                return ask(state, "pin-page-image", Phase::PinText);
            }
            if is_diagram_only_cached(&mut cache, state, &pages, text) {
                state.pin_page_blind = false;
                state.pin_page_diagram = true;
                state.flag(
                    "pin.diagram_only",
                    None,
                    format!(
                        "{} has only diagram headings without searchable pin labels; pin names rely on visual review.",
                        state.pages.pin_pages_words()
                    ),
                );
                return check_errata_and_advance(state, text);
            }
            refused(state, why)
        }
    }
}

pub(crate) fn check_errata_and_advance(state: &mut State, text: &str) -> Vec<Request> {
    let unnamed_nums: Vec<String> = state
        .chunk_rows
        .iter()
        .filter(|row| row.unnamed)
        .map(|row| row.number.clone())
        .collect();
    if !unnamed_nums.is_empty() {
        let msg = if unnamed_nums.len() == 1 {
            let reason = state
                .chunk_rows
                .iter()
                .find(|row| row.unnamed)
                .and_then(|row| row.note.as_deref())
                .filter(|n| !n.trim().is_empty());
            match reason {
                Some(r) => format!(
                    "Terminal {} is unnamed in the datasheet: {r}",
                    unnamed_nums[0]
                ),
                None => format!("Terminal {} is unnamed in the datasheet.", unnamed_nums[0]),
            }
        } else {
            format!(
                "Terminals {} are unnamed in the datasheet.",
                unnamed_nums.join(", ")
            )
        };
        state.flag("pin.unnamed_terminal", None, msg);
    }
    let pages = crate::rules::sections(text);
    match verify_errata_on_pages(state, &pages, text) {
        Ok(pending) if !pending.is_empty() => ask(state, "pin-erratum-cite", Phase::PinCite),
        Ok(_) => crate::advance_after_pin_cite(state),
        Err(why) => refused(state, why),
    }
}

/// Handle `pin-erratum-cite` / `pin-erratum-image-cite` reply.
pub fn erratum_cite_replied(
    state: &mut State,
    text: &str,
    refusal: Option<&sparksmith_generator_sdk::step::wire::Refusal>,
    needs_page_image: bool,
) -> Vec<Request> {
    if let Some(refusal) = refusal {
        return refused(
            state,
            format!(
                "Erratum support page could not be read: {}",
                refusal.message
            ),
        );
    }
    match verify_errata_fetched(state, text) {
        Ok(()) if needs_page_image => {
            state.pin_image_pages = pages_to_render_for_chunk(state);
            state.pin_images.clear();
            state.pin_page_image_read = false;
            state.note = format!(
                "Verified erratum citation for {} of {}; confirm the erratum pin name(s) visually from the rendered page image(s) and return the rows.",
                state.pages.pin_pages_words(),
                state.pages.document
            );
            ask(state, "pin-page-image", Phase::PinText)
        }
        Ok(()) => crate::advance_after_pin_cite(state),
        Err(why) => refused(state, why),
    }
}

fn is_diagram_only_cached<'a>(
    cache: &mut CitePageCache<'a>,
    state: &State,
    pages: &'a BTreeMap<u32, String>,
    text: &'a str,
) -> bool {
    if state.chunk_rows.len() < 2 {
        return false;
    }
    let page_count = pages.len().max(1);
    if crate::non_marker_chars(text) >= 320 * page_count {
        return false;
    }
    state.chunk_rows.iter().all(|row| {
        let page_text = match row.page {
            Some(p) if !pages.is_empty() => pages.get(&p).map(String::as_str).unwrap_or_default(),
            _ => text,
        };
        !cache.printed(page_text, &row.name)
    })
}

/// Whether the cited pinout page(s) are a diagram-only / sparse-text figure
/// whose extracted text contains only headings or captions (no pin labels), so
/// rejecting every pin name against empty text would loop and fail.
///
/// Requires at least 2 extracted rows, ZERO pin names matching the page text,
/// and sparse page text (< 320 non-whitespace chars per cited page).
#[cfg(test)]
pub fn is_diagram_only(state: &State, text: &str) -> bool {
    let pages = crate::rules::sections(text);
    let mut cache = CitePageCache::new();
    is_diagram_only_cached(&mut cache, state, &pages, text)
}

/// Whether a terminal row is an exposed / thermal / metal pad (`EP`, `PAD`,
/// `DAP`, `TAB`, `THERMAL PAD`, `EXPOSED PAD`, etc.) whose name/description
/// may appear on the package drawing or land-pattern page rather than the
/// pin-table page.
pub(crate) fn is_exposed_pad_tokens(number: &str, name: &str) -> bool {
    fn is_ep_token(s: &str) -> bool {
        let norm = s.trim().to_ascii_lowercase();
        matches!(
            norm.as_str(),
            "ep" | "epad"
                | "e-pad"
                | "pad"
                | "dap"
                | "tab"
                | "thermal pad"
                | "exposed pad"
                | "exposed thermal pad"
                | "exposed die pad"
                | "metal pad"
                | "center pad"
                | "centre pad"
                | "heatsink"
                | "heat sink"
                | "slug"
        ) || norm.starts_with("ep ")
            || norm.starts_with("ep(")
            || norm.starts_with("ep/")
            || norm.contains("exposed pad")
            || norm.contains("thermal pad")
            || norm.contains("metal pad")
    }
    is_ep_token(number) || is_ep_token(name)
}

pub(crate) fn is_exposed_pad_row(row: &Seen) -> bool {
    is_exposed_pad_tokens(&row.number, &row.name)
}

fn diode_polarity_evidence_lower(lower: &str) -> Option<&'static str> {
    for phrase in [
        "cathode band",
        "cathode bar",
        "color band denotes cathode",
        "colour band denotes cathode",
        "polarity band",
        "cathode mark",
        "cathode indicator",
        "cathode identification",
        "band indicates cathode",
        "stripe indicates cathode",
        "cathode end",
        "cathode line",
        "cathode polarity",
    ] {
        if lower.contains(phrase) {
            return Some(phrase);
        }
    }
    if lower.contains("cathode")
        && [
            "band",
            "bar",
            "stripe",
            "mark",
            "polarity",
            "unidirectional",
            "identification",
            "side",
            "lead",
            "terminal",
            "pin",
        ]
        .iter()
        .any(|kw| lower.contains(kw))
    {
        return Some("cathode polarity");
    }
    None
}

/// Explicit cathode polarity phrasing printed on a 2-terminal diode/TVS page.
#[cfg(test)]
pub(crate) fn diode_polarity_evidence(text: &str) -> Option<&'static str> {
    diode_polarity_evidence_lower(&text.to_ascii_lowercase())
}

fn bidirectional_evidence_lower(lower: &str) -> Option<&'static str> {
    [
        "bidirectional",
        "bi-directional",
        "non-polarized",
        "nonpolarized",
        "no polarity",
    ]
    .into_iter()
    .find(|&phrase| lower.contains(phrase))
}

fn is_diode_terminal_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "cathode" | "anode" | "k" | "a")
}

fn is_unnamed_passive_terminal_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "1" | "2" | "a1" | "a2" | "p1" | "p2" | "t1" | "t2" | "io1" | "io2" | "term1" | "term2"
    )
}

fn two_terminal_evidence_cached<'a>(
    cache: &mut CitePageCache<'a>,
    state: &State,
    row: &Seen,
    page_text: &'a str,
) -> Option<&'static str> {
    if state.terminals != 2 || state.chunk_rows.len() > 2 {
        return None;
    }
    if is_diode_terminal_name(&row.name) {
        return cache.page(page_text).diode_polarity_evidence();
    }
    let all_passive = row.directions.is_empty()
        || row
            .directions
            .iter()
            .all(|d| d.trim().eq_ignore_ascii_case("passive"));
    if all_passive && is_unnamed_passive_terminal_name(&row.name) {
        return cache.page(page_text).bidirectional_evidence();
    }
    None
}

fn find_exposed_pad_page_cached<'a>(
    cache: &mut CitePageCache<'a>,
    state: &State,
    row: &Seen,
    pages: &'a BTreeMap<u32, String>,
    raw_text: &'a str,
) -> Option<u32> {
    if !is_exposed_pad_row(row) {
        return None;
    }
    let pin_pages = state.pages.pin_page_list();
    let pkg_pages = state.pages.package_page_list();
    if pages.is_empty() {
        let p = cache.page(raw_text);
        return (p.printed(&row.name) || p.has_exposed_pad_desc())
            .then_some(row.page.unwrap_or(state.pages.pin_table));
    }
    if let Some(p) = row.page
        && (pin_pages.contains(&p) || pkg_pages.contains(&p))
        && let Some(t) = pages.get(&p)
    {
        let cp = cache.page(t);
        if cp.printed(&row.name) || (pkg_pages.contains(&p) && cp.has_exposed_pad_desc()) {
            return Some(p);
        }
    }
    for p in pin_pages.iter().copied() {
        if let Some(t) = pages.get(&p)
            && cache.printed(t, &row.name)
        {
            return Some(p);
        }
    }
    for p in pkg_pages.iter().copied() {
        if let Some(t) = pages.get(&p) {
            let cp = cache.page(t);
            if cp.printed(&row.name) || cp.has_exposed_pad_desc() {
                return Some(p);
            }
        }
    }
    None
}

/// Page text strictly scoped to `pin_pages` for a non-EP pin row.
fn pin_page_text_for_row<'a>(
    pin_pages: &[u32],
    pages: &'a BTreeMap<u32, String>,
    raw_text: &'a str,
    row: &Seen,
) -> &'a str {
    if pages.is_empty() {
        return raw_text;
    }
    match row.page {
        Some(p) if pin_pages.is_empty() || pin_pages.contains(&p) => {
            pages.get(&p).map(String::as_str).unwrap_or_default()
        }
        Some(_) => "",
        None => {
            if let Some(first) = pin_pages.first() {
                pages.get(first).map(String::as_str).unwrap_or_default()
            } else {
                raw_text
            }
        }
    }
}

/// Verify every exposed-pad row in `state.chunk_rows` against package/drawing/
/// land-pattern page text (`pkg_text`), updating each verified EP row's page
/// citation. Returns `None` when every EP row is substantiated, or `Some(why)`
/// naming the unsubstantiated EP row(s).
pub(crate) fn verify_exposed_pad_on_package_pages(
    state: &mut State,
    pkg_text: &str,
) -> Option<String> {
    let pages = crate::rules::sections(pkg_text);
    let mut cache = CitePageCache::new();
    let mut missing = Vec::new();
    let mut ep_pages: Vec<(usize, u32)> = Vec::new();
    for (idx, row) in state.chunk_rows.iter().enumerate() {
        if !is_exposed_pad_row(row) {
            continue;
        }
        if let Some(ep_page) =
            find_exposed_pad_page_cached(&mut cache, state, row, &pages, pkg_text)
        {
            ep_pages.push((idx, ep_page));
        } else {
            missing.push(format!("pin {}'s name {}", row.number, row.name));
        }
    }
    if !missing.is_empty() {
        return Some(format!(
            "Not printed on {} or package drawing pages as given: {}.",
            state.pages.pin_pages_words(),
            missing.join(", ")
        ));
    }
    for (idx, ep_page) in ep_pages {
        if let Some(row) = state.chunk_rows.get_mut(idx) {
            row.page = Some(ep_page);
        }
    }
    None
}

fn record_cite_evidence_from_evals(state: &mut State, evals: &[RowEval]) {
    let check_two_term = state.terminals == 2;
    let mut polarity_note = String::new();
    for (row, ev) in state.chunk_rows.iter_mut().zip(evals) {
        if check_two_term
            && polarity_note.is_empty()
            && let Some(word) = ev.two_term_ev
        {
            polarity_note = word.to_string();
        }
        if let Some(ep_page) = ev.ep_page {
            row.page = Some(ep_page);
        }
    }
    if !polarity_note.is_empty() {
        state.pin_polarity_evidence = polarity_note;
    }
}

fn is_duplicate_exempt_rail_or_nc(row: &Seen) -> bool {
    let trimmed = row.name.trim();
    if trimmed.is_empty() || row.unnamed {
        return true;
    }
    let upper = trimmed.to_ascii_uppercase();
    if is_nc_code(trimmed)
        || is_nc_code(&row.code)
        || matches!(
            upper.as_str(),
            "RESERVED" | "RSVD" | "DNC" | "DO NOT CONNECT" | "TAB" | "EP" | "PAD"
        )
    {
        return true;
    }
    if !row.directions.is_empty()
        && row
            .directions
            .iter()
            .all(|d| matches!(d.trim(), "power_input" | "power_output"))
    {
        return true;
    }
    let base = strip_kicad_markup(trimmed)
        .map(|(b, _)| b.to_ascii_uppercase())
        .unwrap_or(upper);
    matches!(
        base.as_str(),
        "GND"
            | "VCC"
            | "VDD"
            | "VSS"
            | "AVDD"
            | "AVSS"
            | "DVDD"
            | "DVSS"
            | "PVDD"
            | "PGND"
            | "AGND"
            | "DGND"
            | "VBUS"
            | "VBAT"
            | "VEE"
            | "VREF"
            | "IOVDD"
            | "VDDIO"
            | "VDDA"
            | "VSSA"
            | "VIN"
            | "VOUT"
    ) || base.starts_with("VDD_")
        || base.starts_with("VSS_")
        || base.starts_with("VCC_")
        || base.starts_with("GND_")
}

fn page_mentions_complementary_for_name(page_text: &str, name: &str) -> bool {
    let lines: Vec<&str> = page_text.lines().collect();
    for i in 0..lines.len() {
        let cur = lines[i];
        if !crate::modes::stated(cur, name) {
            continue;
        }
        if cur.to_ascii_lowercase().contains("complementary") {
            return true;
        }
        if let Some(next) = lines.get(i + 1)
            && next.to_ascii_lowercase().contains("complementary")
        {
            return true;
        }
    }
    false
}

fn row_is_active_low(row: &Seen) -> bool {
    row.polarity.as_deref() == Some("active_low")
        || row.note_active_low
        || row.note.as_deref().is_some_and(pin_note_hints_active_low)
}

fn commit_chunk_pins(state: &mut State) {
    for row in &state.chunk_rows {
        let num = row.number.trim();
        let name = row.name.trim();
        if num.is_empty() {
            continue;
        }
        if is_duplicate_exempt_rail_or_nc(row) {
            state.committed_pins.retain(|(n, _, _)| n != num);
            continue;
        }
        let entry = (num.to_string(), name.to_string(), row_is_active_low(row));
        if let Some(existing) = state.committed_pins.iter_mut().find(|(n, _, _)| n == num) {
            *existing = entry;
        } else {
            state.committed_pins.push(entry);
        }
    }
}

fn line_has_group_pin_number(line: &str, group_nums: &[&str]) -> bool {
    line.split_whitespace().any(|tok| {
        let clean =
            tok.trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '.' | '(' | ')' | '[' | ']'));
        !clean.is_empty() && group_nums.iter().any(|n| n.eq_ignore_ascii_case(clean))
    })
}

/// True when `pt` prints a distinct decorated/variant form of `display_name`
/// (prime/apostrophe suffix like `QH'` / `QH′` / `QH’`, Unicode overbar, or
/// active-low affix `/<name>`, `~<name>`, `!<name>`, `<name>#`, `<name>_N`,
/// `<name>_B`), guarded by `display_name.len() >= 2` OR the variant appearing
/// on a line containing one of `group_nums` (so 1-letter pin `"I"` never
/// false-triggers on prose).
fn page_prints_distinct_variant_of(pt: &str, display_name: &str, group_nums: &[&str]) -> bool {
    let name_clean = display_name.trim();
    if name_clean.is_empty() {
        return false;
    }
    let long_enough = name_clean.len() >= 2;
    let n_low = name_clean.to_ascii_lowercase();
    let prime_ascii = format!("{n_low}'");
    let prime_math = format!("{n_low}\u{2032}");
    let prime_curly = format!("{n_low}\u{2019}");
    let slash_pref = format!("/{n_low}");
    let tilde_pref = format!("~{n_low}");
    let bang_pref = format!("!{n_low}");
    let hash_suf = format!("{n_low}#");
    let und_n_suf = format!("{n_low}_n");
    let und_b_suf = format!("{n_low}_b");
    for line in pt.lines() {
        if !long_enough && !line_has_group_pin_number(line, group_nums) {
            continue;
        }
        if page_has_overbar_for_token(line, name_clean) {
            return true;
        }
        for raw_tok in line.split_whitespace() {
            let trimmed = raw_tok.trim_matches(|c: char| {
                matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']' | '"' | '.')
            });
            if trimmed.is_empty() {
                continue;
            }
            let t_low = trimmed.to_ascii_lowercase();
            if t_low == prime_ascii
                || t_low == prime_math
                || t_low == prime_curly
                || t_low == slash_pref
                || t_low == tilde_pref
                || t_low == bang_pref
                || t_low == hash_suf
                || t_low == und_n_suf
                || t_low == und_b_suf
            {
                return true;
            }
        }
    }
    false
}

/// Reject ambiguous shared group labels and colliding non-power, non-NC/reserved
/// signal pin names across both `state.committed_pins` and `state.chunk_rows`
/// when pins differ in polarity, the page mentions a complementary signal, or
/// the page prints a distinct decorated/variant form (`QH'`, overbar, `/NAME`,
/// `NAME_N`, etc.).
fn duplicate_pin_refusal_cached<'a>(
    cache: &mut CitePageCache<'a>,
    state: &State,
    pin_pages: &[u32],
    pages: &'a BTreeMap<u32, String>,
    text: &'a str,
) -> Option<String> {
    // 1. Reject ambiguous duplicate plural group labels (e.g. LM393 "Inputs A"
    // assigned identically to both pin 2 and pin 3) when the page prints
    // separate `+` and `-` polarity signs beside that group label.
    let mut group_pins: BTreeMap<String, (String, Vec<String>, bool)> = BTreeMap::new();
    for row in &state.chunk_rows {
        let trimmed = row.name.trim();
        let low = trimmed.to_ascii_lowercase();
        if !(low.starts_with("inputs ") || low.starts_with("outputs ")) {
            continue;
        }
        let page_text = pin_page_text_for_row(pin_pages, pages, text, row);
        let cp = cache.page(page_text);
        let has_signs = cp.has_sign('+') && cp.has_sign('-');
        let entry = group_pins
            .entry(low)
            .or_insert_with(|| (trimmed.to_string(), Vec::new(), false));
        if !entry.1.contains(&row.number) {
            entry.1.push(row.number.clone());
        }
        entry.2 |= has_signs;
    }
    for (_, (label, nums, has_signs)) in group_pins {
        if nums.len() >= 2 && has_signs {
            return Some(format!(
                "Pins {} share the group label \"{label}\" on a page with separate +/- polarity marks; include each pin's sign in its name (for example \"{label}-\" and \"{label}+\").",
                nums.join(", ")
            ));
        }
    }
    // 2. Reject colliding non-power, non-NC/reserved signal pin names across
    // committed chunks + the current chunk when polarity differs, the page
    // mentions a complementary signal, or the page prints a distinct decorated
    // variant (`QH'`, overbar, `/NAME`, `NAME_N`, etc.), while permitting
    // genuine shared pin names (`MAIN TERM.`, `GAIN`, `I`, `CT`, `BO1`, `D+`,
    // `I/O1`, `OFFSET NULL`, `RG`, `PHOTOCELL`, `S(1,2,3)`).
    struct DupMember<'b> {
        number: &'b str,
        display_name: &'b str,
        active_low: bool,
        chunk_row: Option<&'b Seen>,
    }
    let mut dup_groups: BTreeMap<String, Vec<DupMember<'_>>> = BTreeMap::new();
    for (num, name, active_low) in &state.committed_pins {
        let num_trim = num.trim();
        let name_trim = name.trim();
        if num_trim.is_empty() || name_trim.is_empty() {
            continue;
        }
        if state
            .chunk_rows
            .iter()
            .any(|row| row.number.trim() == num_trim)
        {
            continue;
        }
        let key = name_trim.to_string();
        let entry = dup_groups.entry(key).or_default();
        if !entry.iter().any(|existing| existing.number == num_trim) {
            entry.push(DupMember {
                number: num_trim,
                display_name: name_trim,
                active_low: *active_low,
                chunk_row: None,
            });
        }
    }
    for row in &state.chunk_rows {
        if is_duplicate_exempt_rail_or_nc(row) {
            continue;
        }
        let num_trim = row.number.trim();
        let name_trim = row.name.trim();
        let key = name_trim.to_string();
        let entry = dup_groups.entry(key).or_default();
        if !entry.iter().any(|existing| existing.number == num_trim) {
            entry.push(DupMember {
                number: num_trim,
                display_name: name_trim,
                active_low: row_is_active_low(row),
                chunk_row: Some(row),
            });
        }
    }
    for (_, group) in dup_groups {
        if group.len() < 2 || !group.iter().any(|m| m.chunk_row.is_some()) {
            continue;
        }
        let display_name = group
            .iter()
            .find_map(|m| m.chunk_row.map(|_| m.display_name))
            .unwrap_or(group[0].display_name);
        let nums: Vec<&str> = group.iter().map(|m| m.number).collect();
        let polarity_mismatch =
            group.iter().any(|m| m.active_low) && group.iter().any(|m| !m.active_low);
        if polarity_mismatch {
            return Some(format!(
                "Pins {} share the signal name \"{display_name}\" but differ in active-low/complementary polarity; distinguish the inverted pin with overbar markup (for example \"~{{{display_name}}}\").",
                nums.join(", ")
            ));
        }
        let page_has_complementary = group.iter().filter_map(|m| m.chunk_row).any(|row| {
            let pt = pin_page_text_for_row(pin_pages, pages, text, row);
            cache.page(pt).lower().contains("complementary")
                && page_mentions_complementary_for_name(pt, display_name)
        });
        if page_has_complementary {
            return Some(format!(
                "Pins {} share the signal name \"{display_name}\" on a page describing a complementary output/signal; distinguish the complementary pin with overbar markup (for example \"~{{{display_name}}}\").",
                nums.join(", ")
            ));
        }
        let page_has_variant = group.iter().filter_map(|m| m.chunk_row).any(|row| {
            let pt = pin_page_text_for_row(pin_pages, pages, text, row);
            page_prints_distinct_variant_of(pt, display_name, &nums)
        });
        if page_has_variant {
            return Some(format!(
                "Pins {} share the signal name \"{display_name}\", but the page prints a distinct variant (such as prime, overbar, or active-low affix); give each pin its distinct printed name.",
                nums.join(", ")
            ));
        }
    }
    None
}

#[cfg(test)]
fn duplicate_pin_refusal(state: &State, text: &str) -> Option<String> {
    let pages = crate::rules::sections(text);
    let pin_pages = state.pages.pin_page_list();
    let mut cache = CitePageCache::new();
    duplicate_pin_refusal_cached(&mut cache, state, &pin_pages, &pages, text)
}

fn not_on_page_from_evals<'a>(
    cache: &mut CitePageCache<'a>,
    state: &State,
    pin_pages: &[u32],
    pages: &'a BTreeMap<u32, String>,
    text: &'a str,
    evals: &[RowEval],
) -> Option<String> {
    let mut missing = Vec::new();
    for (row, ev) in state.chunk_rows.iter().zip(evals) {
        if row.unnamed {
            if ev.unnamed_named {
                return Some(format!(
                    "Pin {} was marked unnamed, but {} prints a structured pin-table row naming terminal {}. Give the printed pin name instead.",
                    row.number,
                    state.pages.pin_pages_words(),
                    row.number
                ));
            }
            continue;
        }
        if !ev.name_ok {
            missing.push(format!("pin {}'s name {}", row.number, row.name));
        }
        if !ev.type_ok {
            missing.push(format!("pin {}'s type {}", row.number, row.code));
        }
    }
    if !missing.is_empty() {
        return Some(format!(
            "Not printed on {} as given: {}. Give each name and type exactly as the pin table prints them.",
            state.pages.pin_pages_words(),
            missing.join(", ")
        ));
    }
    duplicate_pin_refusal_cached(cache, state, pin_pages, pages, text)
}

/// Why the rows of a chunk are not as the page prints them: each name and
/// type that is not on the pin table's page (or package page for an exposed
/// pad, or explicit polarity/bidirectional evidence for a 2-terminal device).
/// None when every one is substantiated.
#[cfg(test)]
pub fn not_on_page(state: &State, text: &str) -> Option<String> {
    let pages = crate::rules::sections(text);
    let pin_pages = state.pages.pin_page_list();
    let mut cache = CitePageCache::new();
    let evals = evaluate_chunk_rows(&mut cache, state, &pin_pages, &pages, text);
    not_on_page_from_evals(&mut cache, state, &pin_pages, &pages, text, &evals)
}

fn footnote_refusal_cached<'a>(
    cache: &mut CitePageCache<'a>,
    state: &State,
    text: &'a str,
) -> Option<String> {
    let mut cached_words: Option<Vec<String>> = None;
    for row in &state.chunk_rows {
        let raw_name = row.name.trim();
        if let Some(ft) = crate::modes::split_trailing_footnote(raw_name)
            && is_confirmed_footnote_cached(cache, text, &mut cached_words, &ft)
        {
            return Some(format!(
                "Pin {} name \"{raw_name}\" includes a datasheet footnote marker; give the clean pin name \"{}\" without the footnote mark.",
                row.number, ft.clean
            ));
        }
        for label in &row.labels {
            let raw_label = label.trim();
            if let Some(ft) = crate::modes::split_trailing_footnote(raw_label)
                && is_confirmed_footnote_cached(cache, text, &mut cached_words, &ft)
            {
                return Some(format!(
                    "Pin {}, function \"{raw_label}\" includes a datasheet footnote marker; give the clean function label \"{}\" without the footnote mark.",
                    row.number, ft.clean
                ));
            }
        }
    }
    None
}

/// Refuse submitted pin names or function labels that retain a datasheet
/// footnote marker (Unicode superscript digit or confirmed parenthesized
/// footnote number like `PC14-OSC32_IN(5)`), while preserving punctuated pin
/// names (`QH'`, `PD[3]`, `Coll.`, `D1(0)`) and real indexed pins (`D(1)`).
#[cfg(test)]
pub fn footnote_refusal(state: &State, text: &str) -> Option<String> {
    let mut cache = CitePageCache::new();
    footnote_refusal_cached(&mut cache, state, text)
}

fn is_confirmed_footnote_cached<'a>(
    cache: &mut CitePageCache<'a>,
    text: &'a str,
    cached_words: &mut Option<Vec<String>>,
    ft: &crate::modes::TrailingFootnote<'_>,
) -> bool {
    if ft.is_superscript || ft.nums.len() > 1 {
        return true;
    }
    ft.nums
        .first()
        .is_some_and(|&num| page_confirms_footnote_cached(cache, text, cached_words, ft.clean, num))
}

fn has_exact_indexed_token(norm_text: &str, clean_low: &str, idx: u32) -> bool {
    let needle = format!("{clean_low}({idx})");
    norm_text.split(crate::modes::is_word_separator).any(|tok| {
        let trimmed = tok.trim_matches(|c: char| crate::modes::is_edge_punct(c) && c != ')');
        trimmed.eq_ignore_ascii_case(&needle)
    })
}

fn line_has_two_alpha_words(rest: &str) -> bool {
    let mut alpha_words = 0usize;
    for tok in rest.split_whitespace() {
        let letters = tok.bytes().filter(u8::is_ascii_alphabetic).count();
        if letters >= 2 {
            alpha_words += 1;
            if alpha_words >= 2 {
                return true;
            }
        }
    }
    false
}

fn page_has_footnote_definition(text: &str, num: u32) -> bool {
    let num_s = num.to_string();
    let dotted = format!("{num_s}.");
    let paren = format!("({num_s})");
    let note_prefix = format!("note {num_s}");
    let fn_prefix = format!("footnote {num_s}");
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix(&dotted)
            && rest.starts_with(char::is_whitespace)
            && line_has_two_alpha_words(rest)
        {
            return true;
        }
        if let Some(rest) = line.strip_prefix(&paren)
            && rest.starts_with(char::is_whitespace)
            && line_has_two_alpha_words(rest)
        {
            return true;
        }
        let low = line.to_ascii_lowercase();
        for prefix in [&note_prefix, &fn_prefix] {
            if let Some(rest) = low.strip_prefix(prefix)
                && rest.starts_with(['.', ':', ')', ' ', '\t'])
            {
                return true;
            }
        }
    }
    false
}

fn page_confirms_footnote_cached<'a>(
    cache: &mut CitePageCache<'a>,
    text: &'a str,
    cached_words: &mut Option<Vec<String>>,
    clean: &str,
    num: u32,
) -> bool {
    let norm = cache.page(text).norm_lower();
    let clean_low = clean.to_ascii_lowercase();
    // Guard: an adjacent indexed sibling like `D(0)` or `D(2)` beside `D(1)`
    // indicates a real indexed bus/channel pin name, not a footnote mark.
    if has_exact_indexed_token(norm, &clean_low, num.saturating_sub(1))
        || has_exact_indexed_token(norm, &clean_low, num.saturating_add(1))
    {
        return false;
    }
    // 1. Clean name printed without the footnote mark on the pin-table page(s).
    let clean_words = crate::modes::words(clean);
    if !clean_words.is_empty() {
        let words = cached_words.get_or_insert_with(|| crate::modes::words(text));
        if words
            .windows(clean_words.len())
            .any(|win| win == clean_words.as_slice())
        {
            return true;
        }
    }
    // 2. Pin-table page(s) carry a footnote definition for `num`.
    if page_has_footnote_definition(text, num) {
        return true;
    }
    // 3. Same `({num})` footnote mark appears on another distinct identifier
    //    on the page (covers multi-page tables where `pin-cite-chunk` reads
    //    only the chunk's page and not the table's final footnote page).
    for tok in norm.split(crate::modes::is_word_separator) {
        let trimmed = tok.trim_matches(|c: char| crate::modes::is_edge_punct(c) && c != ')');
        if let Some(other) = crate::modes::split_trailing_footnote(trimmed)
            && !other.is_superscript
            && other.nums.contains(&num)
            && !other.clean.eq_ignore_ascii_case(clean)
        {
            let other_low = other.clean.to_ascii_lowercase();
            if !has_exact_indexed_token(norm, &other_low, 0) {
                return true;
            }
        }
    }
    false
}

/// Each row of the chunk as decisions: `pin/<n>`, its name and printed
/// type as read off the page, and `pin/<n>/function/<label>/direction` for
/// each function, its direction by the model. A direction is settled when
/// the printed type is one the map knows (it was held to it); unverified
/// when the table prints none or one the map does not know.
pub fn row_decisions(state: &State) -> Vec<crate::Decision> {
    state
        .chunk_rows
        .iter()
        .flat_map(|row| {
            let (ok, note) = type_check(state, row);
            let row_from_image = state.pin_page_image_read && !row.text_verified;
            let mut made = vec![pin_decision(state, row)];
            let mut dir_checks = vec![verified("type-direction", ok, &cut(note))];
            if row_from_image {
                dir_checks.push(verified(
                    "page_image",
                    false,
                    "read_from_page_image; unverified visual reading requires confirmation",
                ));
            }
            if let Some(ref erratum) = row.erratum {
                dir_checks.push(verified(
                    "erratum_override",
                    true,
                    &cut(format!(
                        "support_page {}: {}",
                        erratum.support_page, erratum.reason
                    )),
                ));
            }
            made.extend(direction_decisions(
                state,
                row,
                if row_from_image {
                    "page_image"
                } else {
                    "model"
                },
                ok && !row_from_image && !row.unnamed,
                dir_checks,
            ));
            made
        })
        .collect()
}

/// Whether the printed type settles the row's directions, and why not.
pub fn type_check(state: &State, row: &Seen) -> (bool, String) {
    if row.unnamed || row.erratum.is_some() {
        return (true, String::new());
    }
    // A function with its own printed type is settled by it; the others
    // by the row's.
    if let Some(code) = row
        .codes
        .iter()
        .find(|c| !c.is_empty() && !state.fn_map.contains_key(c.as_str()))
    {
        return (
            false,
            format!("the function type {code} is not in the type-code map"),
        );
    }
    let own = row.codes.len() == row.directions.len() && row.codes.iter().all(|c| !c.is_empty());
    let note = if own || lookup_type(&state.type_map, &row.code).is_some() {
        String::new()
    } else if (no_type(&row.code) || is_nc_code(&row.code)) && row.directions.is_empty() {
        // A pin with no function (or marked NC) needs no type.
        String::new()
    } else if no_type(&row.code) {
        "the table prints no type for this pin".into()
    } else {
        format!("the type {} is not in the type-code map", row.code)
    };
    (note.is_empty(), note)
}

/// The printed type (or, without one, the name) on the pin table's page.
fn printed_evidence(state: &State, row: &Seen) -> Evidence {
    let mut evidence = row_page(state, row);
    if row.unnamed {
        evidence.quote = format!("terminal {} unnamed in datasheet", row.number);
    }
    if state.pin_page_image_read && !row.text_verified {
        evidence.location = "read_from_page_image".into();
    } else if state.pin_page_diagram {
        evidence.location = "pin diagram (visual)".into();
    } else if !state.pin_polarity_evidence.is_empty() && state.terminals == 2 {
        evidence.location = "polarity specification".into();
        if !row.unnamed {
            evidence.quote = state.pin_polarity_evidence.clone();
        }
    } else if is_exposed_pad_row(row)
        && row
            .page
            .is_some_and(|p| state.pages.package_page_list().contains(&p))
    {
        evidence.location = "package drawing".into();
    } else if !row.unnamed && !no_type(&row.code) {
        evidence.location = "pin table, type".into();
        evidence.quote = row.code.clone();
    }
    evidence
}

/// `pin/<n>`: the pin's name, with its printed type as evidence. Both were
/// found on the cited page as printed, so it is settled.
fn pin_decision(state: &State, row: &Seen) -> crate::Decision {
    let row_from_image = state.pin_page_image_read && !row.text_verified;
    let (mut verified_list, confidence, status, by) = if row.unnamed {
        (
            vec![verified(
                "unnamed-terminal",
                false,
                "no name or function printed in datasheet",
            )],
            Confidence::Low,
            Status::Unverified,
            "model",
        )
    } else if row.overbar_unverified {
        let mut checks = vec![verified(
            "overbar-on-page",
            false,
            "bare name printed in text; overbar requires visual confirmation",
        )];
        if state.pin_page_image_read {
            checks.push(verified(
                "page_image",
                false,
                "read_from_page_image; unverified visual reading requires confirmation",
            ));
        }
        (
            checks,
            Confidence::Low,
            Status::Unverified,
            if state.pin_page_image_read {
                "page_image"
            } else {
                "model"
            },
        )
    } else if row_from_image {
        (
            vec![verified(
                "page_image",
                false,
                "read_from_page_image; unverified visual reading requires confirmation",
            )],
            Confidence::Low,
            Status::Unverified,
            "page_image",
        )
    } else if state.pin_page_blind {
        (
            vec![verified(
                "on-page",
                false,
                &cut(format!(
                    "{} has no text to hold the rows to",
                    state.pages.pin_pages_words()
                )),
            )],
            Confidence::Low,
            Status::Unverified,
            "model",
        )
    } else if state.pin_page_diagram {
        (
            vec![verified(
                "on-page",
                false,
                &cut(format!(
                    "{} is a pin diagram without searchable pin labels; verified visually",
                    state.pages.pin_pages_words()
                )),
            )],
            Confidence::Low,
            Status::Unverified,
            "model",
        )
    } else {
        (
            vec![verified("on-page", true, "")],
            Confidence::Medium,
            Status::Settled,
            "model",
        )
    };
    if let Some(ref erratum) = row.erratum {
        verified_list.push(verified(
            "erratum_override",
            true,
            &cut(format!(
                "support_page {}: {}",
                erratum.support_page, erratum.reason
            )),
        ));
    }
    let display_value = if row.unnamed {
        row.number.clone()
    } else {
        row.name.clone()
    };
    let mut made = decision(
        &format!("pin/{}", row.number),
        KIND_PINS,
        cut(format!("What is pin {} of {}?", row.number, state.part)),
        Answer {
            value: display_value.clone(),
            by: by.into(),
            why: cut(if row.unnamed {
                format!(
                    "No name or function printed in datasheet ({} of {}).",
                    state.pages.pin_pages_words(),
                    state.pages.document
                )
            } else if let Some(ref erratum) = row.erratum {
                format!(
                    "Read off {} of {}; erratum_override (printed type {}, corrected per page {}): {}",
                    state.pages.pin_pages_words(),
                    state.pages.document,
                    row.code,
                    erratum.support_page,
                    erratum.reason
                )
            } else if row_from_image {
                format!(
                    "Read from rendered page image of {} of {} (page_image); type {} as read.",
                    state.pages.pin_pages_words(),
                    state.pages.document,
                    row.code
                )
            } else if !state.pin_polarity_evidence.is_empty() && state.terminals == 2 {
                format!(
                    "Read off {} of {}; substantiated by printed \"{}\".",
                    state.pages.pin_pages_words(),
                    state.pages.document,
                    state.pin_polarity_evidence
                )
            } else if is_exposed_pad_row(row)
                && let Some(ep_page) = row
                    .page
                    .filter(|p| state.pages.package_page_list().contains(p))
            {
                format!(
                    "Exposed pad read off page {} of {}.",
                    ep_page, state.pages.document
                )
            } else {
                format!(
                    "Read off {} of {}; type {} as printed.",
                    state.pages.pin_pages_words(),
                    state.pages.document,
                    row.code
                )
            }),
            verified: verified_list,
            confidence,
            usage: Usage::default(),
            revision: 0,
        },
        status,
    );
    let mut evidence = vec![printed_evidence(state, row)];
    if let Some(ref erratum) = row.erratum {
        evidence.push(Evidence {
            source: Source::Document,
            reference: state.pages.document.clone(),
            page: erratum.support_page,
            location: "erratum_override".into(),
            quote: cut(erratum.quote.clone()),
        });
    }
    made.candidates = vec![Candidate {
        value: display_value,
        title: cut(if row.unnamed {
            format!("terminal {} (unnamed)", row.number)
        } else {
            format!("{} (type {})", row.name, row.code)
        }),
        evidence,
    }];
    made
}

/// A function's label as one segment of a decision id: `~` and `/`
/// escaped as in a JSON pointer.
fn segment(label: &str) -> String {
    label.replace('~', "~0").replace('/', "~1")
}

/// `pin/<n>/function/<label>/direction` for each function of `row`: its
/// direction as the row now has it, answered `by` (model, vote, person),
/// settled when `ok`.
pub fn direction_decisions(
    state: &State,
    row: &Seen,
    by: &str,
    ok: bool,
    checks: Vec<crate::Verified>,
) -> Vec<crate::Decision> {
    row.labels
        .iter()
        .zip(&row.directions)
        .enumerate()
        .map(|(n, (label, direction))| {
            let own = row.codes.get(n).filter(|c| !c.is_empty());
            let mut made = decision(
                &format!("pin/{}/function/{}/direction", row.number, segment(label)),
                KIND_DIRECTION,
                cut(format!(
                    "Which way does {label} on pin {} of {} go?",
                    row.number, state.part
                )),
                Answer {
                    value: direction.clone(),
                    by: by.into(),
                    why: cut(if let Some(ref erratum) = row.erratum {
                        format!(
                            "Pin {} ({}) erratum_override (printed type {} on {} of {}, corrected per page {}): {}",
                            row.number,
                            row.name,
                            row.code,
                            state.pages.pin_pages_words(),
                            state.pages.document,
                            erratum.support_page,
                            erratum.reason
                        )
                    } else {
                        format!(
                            "Pin {} ({}) is printed as type {} on {} of {}.",
                            row.number,
                            row.name,
                            row.code,
                            state.pages.pin_pages_words(),
                            state.pages.document
                        )
                    }),
                    verified: checks.clone(),
                    confidence: match (by, ok) {
                        ("person", _) => Confidence::High,
                        (_, true) => Confidence::Medium,
                        _ => Confidence::Low,
                    },
                    usage: Usage::default(),
                    revision: 0,
                },
                if ok {
                    Status::Settled
                } else {
                    Status::Unverified
                },
            );
            // The function's own printed type, on the function table's page,
            // else the row's on the pin table's.
            let table = state
                .pages
                .function_table(row.pages.get(n).copied().unwrap_or(0));
            let mut evidence = vec![match (own, table) {
                (Some(code), Some(table)) => Evidence {
                    source: Source::Document,
                    reference: table.document.clone(),
                    page: table.page,
                    location: "function table, type".into(),
                    quote: code.clone(),
                },
                _ => printed_evidence(state, row),
            }];
            if let Some(ref erratum) = row.erratum {
                evidence.push(Evidence {
                    source: Source::Document,
                    reference: state.pages.document.clone(),
                    page: erratum.support_page,
                    location: "erratum_override".into(),
                    quote: cut(erratum.quote.clone()),
                });
            }
            made.candidates = vec![Candidate {
                value: direction.clone(),
                title: cut(format!("{label}: {direction}")),
                evidence,
            }];
            made
        })
        .collect()
}

/// `decisions` as Record requests, each within the wire's bound.
pub fn records(decisions: Vec<crate::Decision>) -> Vec<Request> {
    decisions
        .chunks(limits::DECISIONS)
        .map(|chunk| Request::Record {
            decisions: chunk.to_vec(),
        })
        .collect()
}

/// Follow-up `assist.pinout_edit` payload for a single chunk whose peripherals,
/// pins, or functions exceed `EDIT_BYTES`.
enum MoreEdit {
    Peripherals(String),
    Upsert(String),
    Functions(String),
}

/// A chunk's rows as `assist.pinout_edit` takes them.
pub struct Edited {
    /// The first edit's parameters.
    pub params: String,
    /// Encoded edit bytes of the pin rows alone (excluding one-time new
    /// peripherals), used to size the next chunk accurately once peripherals
    /// are deduplicated.
    pub pin_bytes: usize,
    /// How many of a too-large row's functions the first edit carries
    /// (all of them when the row fits).
    pub kept: u32,
    /// How many edits add the row's other peripherals/functions after it.
    pub more: u32,
    /// New or updated peripheral deltas included in this chunk, committed into
    /// `state.peripherals_sent` once the chunk finishes.
    pub pending_peripherals: Vec<(String, PeripheralTrack)>,
    /// Ambiguous polarity/clock-edge review prompts `(pin_number, message)`.
    pub decoration_notes: Vec<(String, String)>,
    pub seen: Vec<Seen>,
}

/// The rows of a chunk as `assist.pinout_edit` takes them, or why the
/// answer is refused, in words the model reads.
pub fn edit_params(state: &State, answer: &str) -> Result<Edited, String> {
    let chunk: Chunk = codec::read(answer.as_bytes(), limits::EVENT_BYTES)
        .map_err(|e| format!("The answer does not read as rows: {e}."))?;
    let (params, pin_bytes, kept, more, pending_peripherals, seen) =
        chunk_edit(state, &chunk, None)?;
    let decoration_notes = ambiguous_decorations(&chunk);
    Ok(Edited {
        params,
        pin_bytes,
        kept,
        more: u32::try_from(more.len()).unwrap_or(u32::MAX),
        pending_peripherals,
        decoration_notes,
        seen,
    })
}

/// The next edit of a chunk whose edit was deferred or split, from its answer
/// read again (`view`, the reply to `pin-reread`): the first edit with the
/// peripherals/functions that fit, then each follow-up edit.
pub fn more_params(state: &State, view: &str, cut: bool) -> Result<String, String> {
    #[derive(Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Again {
        #[serde(rename = "")]
        chunk: Chunk,
    }
    if cut {
        return Err("The rows' answer could not be read again whole.".into());
    }
    let again: Again = codec::read(view.as_bytes(), limits::EVENT_BYTES)
        .map_err(|e| format!("The rows' answer does not read again as rows: {e}."))?;
    let kept = (state.pin_more > 0).then_some(state.pin_kept);
    let (first, _, _, more, _, _) = chunk_edit(state, &again.chunk, kept)?;
    let Some(at) = state.pin_more_sent.checked_sub(1) else {
        return Ok(first);
    };
    let next = more
        .get(usize::try_from(at).unwrap_or(usize::MAX))
        .ok_or("The rows' answer read again has fewer follow-up edits than it had.")?;
    // Keys in canonical order: doc, then header/pins.
    Ok(match next {
        MoreEdit::Peripherals(peripherals) => format!(
            "{{\"doc\":{{\"handle\":{}}},\"header\":{{\"peripherals\":{peripherals}}}}}",
            json(&state.pin_doc)
        ),
        MoreEdit::Upsert(upsert) => format!(
            "{{\"doc\":{{\"handle\":{}}},\"pins\":{{\"upsert\":{upsert}}}}}",
            json(&state.pin_doc)
        ),
        MoreEdit::Functions(functions) => format!(
            "{{\"doc\":{{\"handle\":{}}},\"pins\":{{\"add_functions\":{functions}}}}}",
            json(&state.pin_doc)
        ),
    })
}

/// Canonical hash of a normalized `Role` (trimmed strings).
fn role_hash(role: &Role) -> u64 {
    fnv1a_64(json(role).as_bytes())
}

/// Normalize a `Role` by trimming its text fields so comparisons are stable.
fn normalize_role(role: &Role) -> Role {
    Role {
        label: role.label.trim().to_string(),
        capacity: role.capacity,
        signal: role
            .signal
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
        interface_role: role
            .interface_role
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
        required_when_used: role.required_when_used,
    }
}

/// True when `text` names more than one pin number, matching the expansion
/// rules of `assist::expand_numbers`: splits on `,` / `;` and expands `~` or
/// `<alpha><digits>-<alpha><digits>` ranges with identical alpha prefix
/// (`"1, 5, 6"`, `"1-3"`, `"1~4"`, `"A1-A4"`), while single hyphenated
/// designations like `"EP-1"`, `"NC-1"`, `"TAB-A"` have length 1.
fn is_grouped_pin_number(text: &str) -> bool {
    fn split(token: &str) -> Option<(&str, u32)> {
        let at = token.find(|c: char| c.is_ascii_digit())?;
        let (letters, digits) = token.split_at(at);
        if letters.chars().any(|c| c.is_ascii_digit()) {
            return None;
        }
        Some((letters, digits.parse().ok()?))
    }
    let mut count: usize = 0;
    for token in text
        .split([',', ';'])
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        let ranged = token.split_once('~').or_else(|| {
            token
                .split_once('-')
                .filter(|(a, b)| split(a.trim()).is_some() && split(b.trim()).is_some())
        });
        if let Some((a, b)) = ranged {
            if let (Some((la, from)), Some((lb, to))) = (split(a.trim()), split(b.trim()))
                && la == lb
                && to >= from
            {
                count = count.saturating_add(usize::try_from(to - from + 1).unwrap_or(usize::MAX));
            } else {
                count = count.saturating_add(1);
            }
        } else {
            count = count.saturating_add(1);
        }
        if count > 1 {
            return true;
        }
    }
    false
}

/// Merge two definitions of the same `(peripheral, role)` within a chunk,
/// filling omitted optional fields and returning an explicit error on conflict.
fn merge_chunk_role(peripheral: &str, existing: &mut Role, incoming: Role) -> Result<(), String> {
    if existing.capacity != incoming.capacity {
        return Err(format!(
            "Peripheral {peripheral} role {} has conflicting capacities ({} vs {}).",
            existing.label, existing.capacity, incoming.capacity
        ));
    }
    match (&existing.signal, incoming.signal) {
        (None, Some(s)) => existing.signal = Some(s),
        (Some(a), Some(b)) if a != &b => {
            return Err(format!(
                "Peripheral {peripheral} role {} has conflicting signals ({a} vs {b}).",
                existing.label
            ));
        }
        _ => {}
    }
    match (&existing.interface_role, incoming.interface_role) {
        (None, Some(r)) => existing.interface_role = Some(r),
        (Some(a), Some(b)) if a != &b => {
            return Err(format!(
                "Peripheral {peripheral} role {} has conflicting interface roles ({a} vs {b}).",
                existing.label
            ));
        }
        _ => {}
    }
    match (existing.required_when_used, incoming.required_when_used) {
        (None, Some(req)) => existing.required_when_used = Some(req),
        (Some(a), Some(b)) if a != b => {
            return Err(format!(
                "Peripheral {peripheral} role {} has conflicting required_when_used ({a} vs {b}).",
                existing.label
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Union peripheral roles within a chunk and against previously sent chunks:
/// - New peripherals and new roles on existing peripherals are sent so
///   `assist.pinout_edit` unions them without ever losing earlier chunks' roles.
/// - Identical previously sent peripherals/roles are skipped (0 wire bytes).
/// - Conflicting `kind`, `interface`, or `(peripheral, role)` definitions
///   return an explicit error.
#[allow(clippy::type_complexity)]
fn dedup_peripherals(
    state: &State,
    peripherals: &[Peripheral],
) -> Result<(Vec<Peripheral>, Vec<(String, PeripheralTrack)>), String> {
    let mut order: Vec<String> = Vec::new();
    let mut merged: BTreeMap<String, Peripheral> = BTreeMap::new();
    for raw in peripherals {
        let key = raw.label.trim().to_string();
        if key.is_empty() {
            continue;
        }
        let kind = raw.kind.trim().to_string();
        let interface = raw
            .interface
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if !merged.contains_key(&key) {
            order.push(key.clone());
        }
        let slot = merged.entry(key.clone()).or_insert_with(|| Peripheral {
            label: key.clone(),
            kind: String::new(),
            interface: None,
            roles: Vec::new(),
        });
        if !kind.is_empty() {
            if !slot.kind.is_empty() && slot.kind != kind {
                return Err(format!(
                    "Peripheral {key} has conflicting kinds ({} vs {kind}).",
                    slot.kind
                ));
            }
            slot.kind = kind;
        }
        if let Some(iface) = interface {
            if let Some(prev) = &slot.interface
                && prev != &iface
            {
                return Err(format!(
                    "Peripheral {key} has conflicting interfaces ({prev} vs {iface})."
                ));
            }
            slot.interface = Some(iface);
        }
        for role in &raw.roles {
            let norm = normalize_role(role);
            if norm.label.is_empty() {
                continue;
            }
            if let Some(existing) = slot.roles.iter_mut().find(|r| r.label == norm.label) {
                merge_chunk_role(&key, existing, norm)?;
            } else {
                slot.roles.push(norm);
            }
        }
    }

    let mut fresh = Vec::new();
    let mut pending = Vec::new();
    for key in order {
        let Some(peripheral) = merged.remove(&key) else {
            continue;
        };
        let prev = state.peripherals_sent.get(&key);
        let mut kind_changed = false;
        let mut iface_changed = false;
        if let Some(sent) = prev {
            if !peripheral.kind.is_empty() {
                if !sent.kind.is_empty() && sent.kind != peripheral.kind {
                    return Err(format!(
                        "Peripheral {key} conflicts with an earlier chunk on kind ({} vs {}).",
                        sent.kind, peripheral.kind
                    ));
                }
                if sent.kind.is_empty() {
                    kind_changed = true;
                }
            }
            if let Some(iface) = &peripheral.interface {
                if let Some(sent_iface) = &sent.interface
                    && sent_iface != iface
                {
                    return Err(format!(
                        "Peripheral {key} conflicts with an earlier chunk on interface ({sent_iface} vs {iface})."
                    ));
                }
                if sent.interface.is_none() {
                    iface_changed = true;
                }
            }
        }
        let mut new_roles = Vec::new();
        let mut delta_roles = BTreeMap::new();
        for role in peripheral.roles {
            let hash = role_hash(&role);
            if let Some(sent) = prev
                && let Some(&prev_hash) = sent.roles.get(&role.label)
            {
                if prev_hash != hash {
                    return Err(format!(
                        "Peripheral {key} role {} conflicts with an earlier chunk; keep role definitions consistent across chunks.",
                        role.label
                    ));
                }
                continue;
            }
            delta_roles.insert(role.label.clone(), hash);
            new_roles.push(role);
        }
        if prev.is_none() || kind_changed || iface_changed || !new_roles.is_empty() {
            let delta = PeripheralTrack {
                kind: peripheral.kind.clone(),
                interface: peripheral.interface.clone(),
                roles: delta_roles,
            };
            fresh.push(Peripheral {
                label: peripheral.label,
                kind: peripheral.kind,
                interface: peripheral.interface,
                roles: new_roles,
            });
            pending.push((key, delta));
        }
    }
    Ok((fresh, pending))
}

/// Reconstruct normalized `Seen` rows (with full `Function`, `gpio`, `options`,
/// and `note` metadata) for `wanted_numbers` from a host-stored `Chunk`.
fn rows_from_chunk(chunk: &Chunk, wanted_numbers: &[String]) -> Vec<Seen> {
    let mut by_number: BTreeMap<String, Seen> = BTreeMap::new();
    for row in &chunk.pins {
        let number = row.number.text();
        if !wanted_numbers.iter().any(|w| w == &number) {
            continue;
        }
        let mut functions = Vec::new();
        let mut codes: Vec<String> = Vec::new();
        let mut cited: Vec<u32> = Vec::new();
        let code = row.code.trim();
        for function in &row.functions {
            let direction = function.direction.trim();
            let own = function.code.trim();
            let mut written = function.clone();
            written.label = function.label.trim().into();
            written.direction = direction.into();
            written.peripheral = function.peripheral.trim().into();
            written.role = function.role.trim().into();
            written.mux = function.mux.trim().into();
            written.mux_table = function.mux_table.trim().into();
            let printed = if own.is_empty() { code } else { own };
            let _ = electrical(&mut written, printed);
            written.code.clear();
            written.page = 0;
            functions.push(written);
            codes.push(own.to_string());
            cited.push(if own.is_empty() { 0 } else { function.page });
        }
        let cleaned_note = row
            .note
            .as_deref()
            .map(clean_electrical_text)
            .filter(|n| !n.is_empty());
        let note_active_low = cleaned_note
            .as_deref()
            .is_some_and(pin_note_hints_active_low);
        let seen = Seen {
            number: number.clone(),
            name: row.name.trim().to_string(),
            code: code.to_string(),
            labels: functions.iter().map(|f| f.label.clone()).collect(),
            codes,
            pages: cited,
            directions: functions.iter().map(|f| f.direction.clone()).collect(),
            functions,
            page: row.page,
            gpio: row.gpio.clone(),
            options: row.options.clone(),
            polarity: clean_polarity(row.polarity.as_deref()).ok().flatten(),
            clock_edge: clean_clock_edge(row.clock_edge.as_deref()).ok().flatten(),
            note: cleaned_note,
            erratum: row
                .erratum
                .clone()
                .or_else(|| row.functions.iter().find_map(|f| f.erratum.clone())),
            unnamed: row.unnamed,
            text_verified: false,
            overbar_unverified: false,
            note_active_low,
        };
        by_number.insert(number, seen);
    }
    wanted_numbers
        .iter()
        .filter_map(|num| by_number.remove(num))
        .collect()
}

/// A chunk's first edit, pin-only edit bytes, how many of a too-large row's
/// functions it keeps, follow-up edits for excess peripherals/functions,
/// newly sent peripheral hashes, and the rows seen. With `kept`, the row is
/// split there, as it was when the answer first came.
#[allow(clippy::type_complexity)]
fn chunk_edit(
    state: &State,
    chunk: &Chunk,
    kept: Option<u32>,
) -> Result<
    (
        String,
        usize,
        u32,
        Vec<MoreEdit>,
        Vec<(String, PeripheralTrack)>,
        Vec<Seen>,
    ),
    String,
> {
    let (from, to) = rows_span(state);
    if chunk.pins.is_empty() {
        return Err(format!("Give the rows {from} to {to} of the pin table."));
    }
    if let Some(why) = wide_role(state, &chunk.peripherals) {
        return Err(why);
    }
    let mut pins = Vec::new();
    let mut seen = Vec::new();
    let present_nums: Vec<u32> = chunk
        .pins
        .iter()
        .filter_map(|r| r.number.text().parse::<u32>().ok())
        .collect();
    for row in &chunk.pins {
        let number = row.number.text();
        if number.is_empty() {
            return Err("Give every row its number and its name as the table prints them.".into());
        }
        if row.unnamed {
            let note_ok = row
                .note
                .as_deref()
                .map(clean_electrical_text)
                .is_some_and(|n| !n.is_empty());
            let fns_ok = row.functions.is_empty()
                || row
                    .functions
                    .iter()
                    .all(|f| f.direction.trim() == "passive");
            if !row.name.trim().is_empty() || !no_type(row.code.trim()) || !fns_ok || !note_ok {
                return Err(format!(
                    "Pin {number}: an unnamed terminal must have an empty name, no printed type, no functions (or passive-only), and a non-empty factual note."
                ));
            }
        } else if row.name.trim().is_empty() {
            return Err("Give every row its number and its name as the table prints them.".into());
        }
        if no_type(&number) {
            let missing_hint = if state.terminals > 0 {
                let missing: Vec<String> = (1..=state.terminals)
                    .filter(|n| !present_nums.contains(n))
                    .map(|n| n.to_string())
                    .collect();
                if missing.is_empty() {
                    " All terminals of this package are already numbered, so omit rows that print a dash in this package's column.".into()
                } else {
                    format!(
                        " Unnumbered terminal(s) on this {}-pin package: {}. Give the actual pin number from the pinout diagram if this row belongs to this package, or omit the row if this package does not have it.",
                        state.terminals,
                        missing.join(", ")
                    )
                }
            } else {
                " Give the actual pin number from the package pinout diagram, or omit the row if this package does not have it.".into()
            };
            return Err(format!(
                "Row '{}' has placeholder pin number '{}', not a package terminal number.{missing_hint}",
                row.name.trim(),
                number
            ));
        }
        let raw_name = row.name.trim();
        if let Some(ft) = crate::modes::split_trailing_footnote(raw_name)
            && ft.is_superscript
        {
            return Err(format!(
                "Pin {number} name \"{raw_name}\" includes a datasheet footnote marker; give the clean pin name \"{}\" without the footnote mark.",
                ft.clean
            ));
        }
        if let Some(page) = row.page {
            let in_pin_table = (state.pages.pin_table
                ..=state.pages.pin_table_last.max(state.pages.pin_table))
                .contains(&page);
            let allowed_ep_page = is_exposed_pad_tokens(&number, &row.name)
                && state.pages.package_page_list().contains(&page);
            if !in_pin_table && !allowed_ep_page {
                return Err(format!(
                    "Pin {number}: page {page} is outside the pin table."
                ));
            }
        }
        if row.functions.len() > MAX_FUNCTIONS {
            return Err(format!(
                "Pin {number} lists {} functions; a pin has at most {MAX_FUNCTIONS}.",
                row.functions.len()
            ));
        }
        if let Some(why) = split_function(state, row) {
            return Err(why);
        }
        let mut functions = Vec::new();
        let mut codes: Vec<&str> = Vec::new();
        let mut cited: Vec<u32> = Vec::new();
        let mut validated_erratum: Option<PinErratum> = if let Some(ref e) = row.erratum {
            Some(validate_erratum(state, e, &number)?)
        } else {
            None
        };
        for function in &row.functions {
            let raw_label = function.label.trim();
            if let Some(ft) = crate::modes::split_trailing_footnote(raw_label)
                && ft.is_superscript
            {
                return Err(format!(
                    "Pin {number}, function \"{raw_label}\" includes a datasheet footnote marker; give the clean function label \"{}\" without the footnote mark.",
                    ft.clean
                ));
            }
            let direction = function.direction.trim();
            if !DIRECTIONS.contains(&direction) {
                return Err(format!(
                    "Pin {number}, function {}: the direction is one of {}, not \"{direction}\".",
                    function.label,
                    DIRECTIONS.join(", ")
                ));
            }
            let fn_erratum = if let Some(ref e) = function.erratum {
                let valid = validate_erratum(state, e, &number)?;
                if validated_erratum.is_none() {
                    validated_erratum = Some(valid.clone());
                }
                Some(valid)
            } else {
                validated_erratum.clone()
            };
            // The direction the function's own printed type allows, read
            // strictly (a type that reads both ways is bidirectional).
            let own = function.code.trim();
            if !own.is_empty()
                && let Some(allowed) = state.fn_map.get(own)
                && !allowed.iter().any(|a| a == direction)
                && fn_erratum.is_none()
            {
                return Err(format!(
                    "Pin {number} ({}): its function {} is printed as type {own}, which allows {}: it cannot be {direction}. If the datasheet misprints this type, provide erratum {{reason, support_page, quote}}.",
                    row.name.trim(),
                    function.label.trim(),
                    allowed.join(" or ")
                ));
            }
            // The direction the row's printed type allows (the bundle's map).
            let code = row.code.trim();
            if own.is_empty()
                && let Some(allowed) = lookup_type(&state.type_map, code)
                && !allowed.iter().any(|a| a == direction)
                && fn_erratum.is_none()
            {
                return Err(format!(
                    "Pin {number} ({}) is printed as type {code}, which allows {}: its function {} cannot be {direction}. If the datasheet misprints this type, provide erratum {{reason, support_page, quote}}.",
                    row.name.trim(),
                    if allowed.is_empty() {
                        "no function".into()
                    } else {
                        allowed.join(" or ")
                    },
                    function.label.trim(),
                ));
            }
            let mut written = function.clone();
            written.label = function.label.trim().into();
            written.direction = direction.into();
            written.peripheral = function.peripheral.trim().into();
            written.role = function.role.trim().into();
            written.mux = function.mux.trim().into();
            written.mux_table = function.mux_table.trim().into();
            let printed = if own.is_empty() { code } else { own };
            electrical(&mut written, printed)
                .map_err(|why| format!("Pin {number}, function {}: {why}.", written.label))?;
            written.code.clear();
            written.page = 0;
            functions.push(written);
            codes.push(own);
            cited.push(if own.is_empty() { 0 } else { function.page });
        }
        let class = if row.unnamed {
            match (row.class.trim(), functions.is_empty()) {
                ("" | "electrical", _) => "electrical",
                ("device_nc", true) => "device_nc",
                ("reserved", true) => "reserved",
                ("device_nc" | "reserved", false) => {
                    return Err(format!(
                        "Pin {number}: device_nc and reserved pins have no functions."
                    ));
                }
                _ => {
                    return Err(format!(
                        "Pin {number}: unnamed terminal class must be electrical, device_nc, or reserved."
                    ));
                }
            }
        } else {
            match (row.class.as_str(), functions.is_empty()) {
                ("" | "electrical", false) => "electrical",
                ("reserved", true) => "reserved",
                ("", true)
                    if [row.name.trim(), row.code.trim()].iter().any(|name| {
                        matches!(
                            name.to_ascii_uppercase().as_str(),
                            "RESERVED" | "RSVD" | "DNC" | "DO NOT CONNECT"
                        )
                    }) =>
                {
                    "reserved"
                }
                ("device_nc", true) => "device_nc",
                ("", true) if is_nc_code(&row.code) || is_nc_code(&row.name) => "device_nc",
                _ => {
                    return Err(format!(
                        "Pin {number}: electrical pins need functions, device_nc and reserved pins have none."
                    ));
                }
            }
        };
        if class != "electrical" && is_grouped_pin_number(&number) {
            return Err(format!(
                "Pin {number} ({}): {class} pins must not be grouped on one row because grouping declares them electrically tied; emit one separate row per pin number.",
                row.name.trim()
            ));
        }
        if row.unnamed && class == "electrical" && functions.is_empty() {
            functions.push(Function {
                label: number.clone(),
                direction: "passive".into(),
                signal: "unspecified".into(),
                drive: "none".into(),
                ..Function::default()
            });
            codes.push("");
            cited.push(0);
        }
        let polarity = clean_polarity(row.polarity.as_deref())
            .map_err(|why| format!("Pin {number}: {why}"))?;
        let clock_edge = clean_clock_edge(row.clock_edge.as_deref())
            .map_err(|why| format!("Pin {number}: {why}"))?;
        let note = row
            .note
            .as_deref()
            .map(clean_electrical_text)
            .filter(|n| !n.is_empty());
        if let Some(ref n) = note {
            check_electrical_text("note", n, MAX_PINOUT_NOTE)
                .map_err(|why| format!("Pin {number}: {why}."))?;
        }
        if class != "electrical" && (row.gpio.is_some() || row.options.is_some()) {
            return Err(format!(
                "Pin {number}: only electrical pins take GPIO or options."
            ));
        }
        let note_active_low = note.as_deref().is_some_and(pin_note_hints_active_low);
        let mut read = Seen {
            number: number.clone(),
            name: row.name.trim().to_string(),
            code: row.code.trim().to_string(),
            labels: functions.iter().map(|f| f.label.clone()).collect(),
            codes: codes.iter().map(|c| (*c).to_string()).collect(),
            pages: cited,
            directions: functions.iter().map(|f| f.direction.clone()).collect(),
            page: row.page,
            polarity: polarity.clone(),
            clock_edge: clock_edge.clone(),
            erratum: validated_erratum,
            unnamed: row.unnamed,
            text_verified: false,
            overbar_unverified: false,
            note_active_low,
            ..Seen::default()
        };
        if row.unnamed || !type_check(state, &read).0 {
            read.note = note.clone();
        }
        if !type_check(state, &read).0 {
            read.functions = functions.clone();
            read.gpio = row.gpio.clone();
            read.options = row.options.clone();
        }
        seen.push(read);
        let edit_name = if row.unnamed {
            number.clone()
        } else {
            row.name.trim().to_string()
        };
        pins.push(EditPin {
            row: row_key(&number),
            number: BTreeMap::from([(state.code.as_str(), number)]),
            name: edit_name,
            class,
            functions,
            gpio: row.gpio.clone(),
            options: row.options.clone(),
            polarity,
            clock_edge,
            note,
            source: span(state, row.page),
        });
    }
    let rows = pins.len();
    let span_rows = to.saturating_sub(from) + 1;
    let first = state.chunk == 0;
    let terminal_count = if state.terminals > 0 {
        state.terminals
    } else {
        u32::try_from(rows).unwrap_or(u32::MAX)
    };
    let edit_of = |pins: Vec<EditPin>, peripherals: &[Peripheral]| {
        json(&Edit {
            doc: EditDoc {
                handle: (!first).then_some(state.pin_doc.as_str()),
                new: first && state.pin_doc.is_empty(),
                clear: first && !state.pin_doc.is_empty(),
            },
            header: EditHeader {
                format: 1,
                device: Device {
                    name: &state.part,
                    reference: Reference {
                        title: &state.pages.document,
                    },
                },
                variants: vec![Variant {
                    name: &state.code,
                    // The package's count when the model gave one, else the rows'.
                    terminal_count,
                }],
                peripherals: peripherals.to_vec(),
            },
            pins: EditPins { upsert: pins },
        })
    };
    let (mut fresh_peripherals, pending_peripherals) =
        dedup_peripherals(state, &chunk.peripherals)?;
    let pin_bytes = edit_of(pins.clone(), &[]).len();
    let mut params = edit_of(pins.clone(), &fresh_peripherals);
    // Whenever `params` exceeds `EDIT_BYTES`, first split excess peripherals into
    // follow-up `MoreEdit::Peripherals` regardless of `rows`. If `params` still
    // exceeds `EDIT_BYTES` and the chunk is already down to a 1-row span with
    // multiple pins, split excess `EditPin`s into `MoreEdit::Upsert`. Finally,
    // if a single remaining pin still exceeds `EDIT_BYTES`, split its functions
    // into `MoreEdit::Functions`.
    let mut more: Vec<MoreEdit> = Vec::new();
    let mut extra_peripherals: Vec<Peripheral> = Vec::new();
    while params.len() > EDIT_BYTES {
        let Some(peripheral) = fresh_peripherals.pop() else {
            break;
        };
        extra_peripherals.insert(0, peripheral);
        params = edit_of(pins.clone(), &fresh_peripherals);
    }
    let mut extra_pins: Vec<EditPin<'_>> = Vec::new();
    if params.len() > EDIT_BYTES && pins.len() > 1 && span_rows == 1 {
        while params.len() > EDIT_BYTES && pins.len() > 1 {
            let Some(pin) = pins.pop() else {
                break;
            };
            extra_pins.insert(0, pin);
            params = edit_of(pins.clone(), &fresh_peripherals);
        }
    }
    let all = pins.first().map_or(0, |pin| pin.functions.len());
    let split_fns = pins.len() == 1
        && match kept {
            Some(kept) => {
                usize::try_from(kept).unwrap_or(usize::MAX) < all || params.len() > EDIT_BYTES
            }
            None => params.len() > EDIT_BYTES,
        };
    let mut kept_now = all;
    let mut rest_fns: Vec<Patch> = Vec::new();
    if split_fns && let Some(first_pin) = pins.first_mut() {
        let rest = match kept {
            Some(kept) => {
                let rest = first_pin
                    .functions
                    .split_off(usize::try_from(kept).unwrap_or(usize::MAX).min(all));
                params = edit_of(vec![first_pin.clone()], &fresh_peripherals);
                rest
            }
            None => {
                let mut rest = Vec::new();
                while params.len() > EDIT_BYTES {
                    let Some(function) = first_pin.functions.pop() else {
                        break;
                    };
                    rest.insert(0, function);
                    params = edit_of(vec![first_pin.clone()], &fresh_peripherals);
                }
                rest
            }
        };
        kept_now = first_pin.functions.len();
        let row = first_pin.row.clone();
        for function in rest {
            rest_fns.push(Patch {
                row: row.clone(),
                function,
            });
        }
    }
    if !extra_peripherals.is_empty() {
        let mut batch: Vec<Peripheral> = Vec::new();
        for peripheral in extra_peripherals {
            batch.push(peripheral);
            if json(&batch).len() > EDIT_BYTES && batch.len() > 1 {
                let last = batch.pop();
                more.push(MoreEdit::Peripherals(json(&batch)));
                batch = last.into_iter().collect();
            }
        }
        if !batch.is_empty() {
            more.push(MoreEdit::Peripherals(json(&batch)));
        }
    }
    if !extra_pins.is_empty() {
        let upsert_budget = EDIT_BYTES.saturating_sub(128);
        let mut batch: Vec<EditPin<'_>> = Vec::new();
        for mut pin in extra_pins {
            let mut pin_rest = Vec::new();
            while json(&[&pin]).len() > upsert_budget {
                let Some(function) = pin.functions.pop() else {
                    break;
                };
                pin_rest.insert(0, function);
            }
            let row = pin.row.clone();
            for function in pin_rest {
                rest_fns.push(Patch {
                    row: row.clone(),
                    function,
                });
            }
            batch.push(pin);
            if json(&batch).len() > upsert_budget && batch.len() > 1 {
                let last = batch.pop();
                more.push(MoreEdit::Upsert(json(&batch)));
                batch = last.into_iter().collect();
            }
        }
        if !batch.is_empty() {
            more.push(MoreEdit::Upsert(json(&batch)));
        }
    }
    if !rest_fns.is_empty() {
        let mut batch: Vec<Patch> = Vec::new();
        for patch in rest_fns {
            batch.push(patch);
            if json(&batch).len() > EDIT_BYTES && batch.len() > 1 {
                let last = batch.pop();
                more.push(MoreEdit::Functions(json(&batch)));
                batch = last.into_iter().collect();
            }
        }
        if !batch.is_empty() {
            more.push(MoreEdit::Functions(json(&batch)));
        }
    }
    Ok((
        params,
        pin_bytes,
        u32::try_from(kept_now).unwrap_or(u32::MAX),
        more,
        pending_peripherals,
        seen,
    ))
}

/// The request of an open pin step.
/// The decision kind of the made part's drafts found already.
pub const KIND_DRAFTS: &str = "part.drafts";
/// The drafts card's values: drop them and start from the published
/// revision, go on with them, or stop with them kept.
pub const DRAFTS_DISCARD: &str = "discard";
pub const DRAFTS_CONTINUE: &str = "continue";
pub const DRAFTS_STOP: &str = "stop";

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Exact {
    id: u64,
    revision: u64,
}

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Closure {
    component: Exact,
}

/// The made part's working set to draft (`library.draft_closure`).
fn closure(state: &State) -> Closure {
    Closure {
        component: Exact {
            id: state.root_id,
            revision: state.root_revision,
        },
    }
}

/// The made part has drafts already: an earlier run left them, or the
/// person edited it. Going on would apply this run's pins over them, so
/// the person chooses.
pub fn drafts_decision(state: &State) -> crate::Decision {
    let found = Evidence {
        source: Source::Check,
        reference: "library.draft_closure".into(),
        page: 0,
        location: format!("{} drafts", state.drafts_kept.len()),
        quote: "drafts the part has already".into(),
    };
    let candidate = |value: &str, title: String| Candidate {
        value: value.into(),
        title: cut(title),
        evidence: vec![found.clone()],
    };
    crate::Decision {
        id: "part/drafts".into(),
        kind: KIND_DRAFTS.into(),
        question: cut(format!(
            "{} has unpublished drafts: an earlier run left them, or you edited it. What should this run do with them?",
            state.part
        )),
        candidates: vec![
            candidate(
                DRAFTS_DISCARD,
                format!(
                    "Discard them and start from revision {}",
                    state.root_revision
                ),
            ),
            candidate(
                DRAFTS_CONTINUE,
                "Continue on them; this run applies its pins and rules over them".into(),
            ),
            candidate(DRAFTS_STOP, "Stop; the drafts stay as they are".into()),
        ],
        answer: None,
        status: Status::Person,
    }
}

pub fn request(state: &State, what: &str, id: u32) -> Option<Request> {
    let call = |entry: &str, params: String, want: &[&str]| Request::Call {
        id,
        entry: entry.into(),
        params,
        want: want.iter().map(|w| (*w).to_string()).collect(),
        dry_run: false,
    };
    Some(match what {
        "pin-read" => call(
            "assist.document_text",
            crate::text_map(&[
                ("document", state.pages.document.clone()),
                ("pages", state.pages.pin_pages()),
            ]),
            &[],
        ),
        "pin-page-image" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Image<'a> {
                document: &'a str,
                page: u32,
            }
            let page = state
                .pin_image_pages
                .get(state.pin_images.len())
                .copied()
                .unwrap_or(state.pages.pin_table.max(1));
            call(
                "assist.document_page",
                json(&Image {
                    document: &state.pages.document,
                    page,
                }),
                &[],
            )
        }
        "pin-erratum-cite" | "pin-erratum-image-cite" => {
            let pages = erratum_pages_to_read(state)
                .into_iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(",");
            call(
                "assist.document_text",
                crate::text_map(&[("document", state.pages.document.clone()), ("pages", pages)]),
                &["/text"],
            )
        }
        "pin-fread" => {
            let reads = state.pages.function_reads();
            let (document, pages) = reads.get(state.fn_texts.len()).cloned().unwrap_or_default();
            call(
                "assist.document_text",
                crate::text_map(&[("document", document), ("pages", pages)]),
                &[],
            )
        }
        "pin-fcite" => Request::Data {
            id,
            file: state
                .fn_texts
                .get(usize::try_from(state.fn_cited).unwrap_or(usize::MAX))
                .cloned()
                .unwrap_or_default(),
            want: vec!["/text".into()],
        },
        "pins" => {
            let (from, to) = rows_span(state);
            Request::Model {
                id,
                prompt: "pin-table".into(),
                values: crate::text_map(&[
                    (
                        "after",
                        if state.after_row.is_empty() {
                            String::new()
                        } else {
                            format!(", the rows that follow the row {}", state.after_row)
                        },
                    ),
                    ("attempt", state.attempt.to_string()),
                    ("from", from.to_string()),
                    ("note", state.note.clone()),
                    ("package", state.code.clone()),
                    ("part", state.part.clone()),
                    ("terminals", state.terminals.to_string()),
                    ("to", to.to_string()),
                ]),
                context: pin_context(state),
                schema: "pin-table".into(),
                tools: Vec::new(),
                samples: 1,
            }
        }
        "pin-large" => Request::Decide {
            id,
            decision: crate::Decision {
                id: "pins/table".into(),
                kind: KIND_PINS.into(),
                question: cut(format!(
                    "{} How do the pins of {} go on?",
                    state.note, state.part
                )),
                candidates: vec![Candidate {
                    value: "unread".into(),
                    title: "Leave the pins unread: enter them in the part editor".into(),
                    evidence: vec![page(state, &state.part)],
                }],
                answer: None,
                status: Status::Person,
            },
            recommended: "unread".into(),
        },
        "pin-check" => Request::Item {
            id,
            layout: PINS_LAYOUT.into(),
            data: check_data(state),
            waits: sparksmith_generator_sdk::step::wire::Waits::Once,
            place: crate::PLACE_CHAT.into(),
        },
        "pin-fix" => call("assist.pinout_edit", state.pin_edit.clone(), &["/handle"]),
        "pin-apply" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Apply<'a> {
                handle: &'a str,
                expected_revision: u64,
            }
            call(
                "assist.pinout_apply",
                json(&Apply {
                    handle: &state.pin_doc,
                    expected_revision: state.revision,
                }),
                &[],
            )
        }
        "pin-vote-read" => Request::Data {
            id,
            file: state
                .doubt_batches
                .first()
                .map(|b| b.handle.clone())
                .unwrap_or_default(),
            want: vec![String::new()],
        },
        "pin-vote-sample" => Request::Data {
            id,
            file: state
                .vote_sample_handles
                .get(state.vote_sample_readings.len())
                .cloned()
                .unwrap_or_default(),
            want: vec![String::new()],
        },
        "pin-check-vote" => Request::Data {
            id,
            file: state
                .check_loading
                .as_ref()
                .and_then(|l| {
                    l.batch
                        .vote_handles
                        .get(usize::try_from(l.sample_idx).unwrap_or(usize::MAX))
                })
                .cloned()
                .unwrap_or_default(),
            want: vec![String::new()],
        },
        "pin-check-orig" => Request::Data {
            id,
            file: state
                .check_loading
                .as_ref()
                .map(|l| l.batch.handle.clone())
                .unwrap_or_default(),
            want: vec![String::new()],
        },
        "pin-vote" => {
            let rows = if !state.vote_rows.is_empty() {
                &state.vote_rows
            } else {
                &state.doubt
            };
            Request::Model {
                id,
                prompt: VOTE_PROMPT.into(),
                values: crate::text_map(&[
                    (
                        "numbers",
                        rows.iter()
                            .map(|row| row.number.as_str())
                            .collect::<Vec<_>>()
                            .join(", "),
                    ),
                    ("package", state.code.clone()),
                    ("part", state.part.clone()),
                ]),
                context: pin_context(state),
                schema: "pin-table".into(),
                tools: Vec::new(),
                samples: state.vote_samples,
            }
        }
        "pin-map" => Request::Data {
            id,
            file: TYPE_MAP.into(),
            want: vec!["/codes".into(), "/functions".into()],
        },
        "pin-roles" => Request::Data {
            id,
            file: ROLE_MAP.into(),
            want: vec!["/kinds".into()],
        },
        // The made part drafted, and the drafts it had already (an earlier
        // run left them, or the person's edits), kept as they are.
        "pin-draft" => call(
            "library.draft_closure",
            json(&closure(state)),
            &["/outcome/ids", "/outcome/kept"],
        ),
        "drafts-ask" => Request::Decide {
            id,
            decision: state.asking.clone()?,
            recommended: DRAFTS_DISCARD.into(),
        },
        // The person chose to start again: the drafts are dropped and the
        // part drafted from its published revision, as one undo step. Or
        // they stopped: only the drafts this run added are dropped, so
        // theirs stay exactly as they were.
        "drafts-discard" | "drafts-undo" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Discard {
                id: u64,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            #[serde(untagged)]
            enum Params {
                Discard(Discard),
                Closure(Closure),
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Command {
                command: &'static str,
                params: Params,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Operation {
                editor: &'static str,
                operation: Command,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct ApplyAll {
                expected_revision: u64,
                operations: Vec<Operation>,
            }
            let library = |command, params| Operation {
                editor: "Library",
                operation: Command { command, params },
            };
            let undo = what == "drafts-undo";
            let dropped = if undo {
                &state.drafts_created
            } else {
                &state.drafts_kept
            };
            let mut operations: Vec<Operation> = dropped
                .iter()
                .map(|&id| library("library.discard_draft", Params::Discard(Discard { id })))
                .collect();
            if !undo {
                operations.push(library(
                    "library.draft_closure",
                    Params::Closure(closure(state)),
                ));
            }
            call(
                "project.apply_all",
                json(&ApplyAll {
                    expected_revision: state.revision,
                    operations,
                }),
                &["/outcomes/*/ids"],
            )
        }
        "pin-preview" => call(
            "assist.pinout_preview",
            json(&Preview {
                handle: &state.pin_doc,
                // The made component's draft: the pins go onto its package.
                target: Target {
                    target: "draft",
                    id: state.component_draft,
                },
            }),
            &["/findings"],
        ),
        "pin-cite" => Request::Data {
            id,
            file: state.pin_text.clone(),
            want: vec!["/text".into()],
        },
        "pin-cite-chunk" => {
            // Bounded chunk read for multi-page pin tables whose combined text
            // exceeded EVENT_BYTES: read only the distinct pages cited by this chunk.
            let mut cited: Vec<u32> = state
                .chunk_rows
                .iter()
                .filter_map(|r| r.page)
                .filter(|p| state.pages.pin_page_list().contains(p))
                .collect();
            cited.sort_unstable();
            cited.dedup();
            cited.truncate(4);
            let pages = if cited.is_empty() {
                state.pages.pin_table.to_string()
            } else {
                cited
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            };
            call(
                "assist.document_text",
                crate::text_map(&[("document", state.pages.document.clone()), ("pages", pages)]),
                &["/text"],
            )
        }
        "pin-ep-cite" => {
            let pages = state
                .pages
                .package_page_list()
                .into_iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(",");
            call(
                "assist.document_text",
                crate::text_map(&[("document", state.pages.document.clone()), ("pages", pages)]),
                &["/text"],
            )
        }
        "pages-revise" => {
            let mut candidates = vec![
                Candidate {
                    value: "give_up".into(),
                    title: "Leave the pins unread".into(),
                    evidence: Vec::new(),
                },
                Candidate {
                    value: "revise_pages".into(),
                    title: "Revise pin-table pages (reply with \"18-20\" or fields pin_table/pin_table_last)".into(),
                    evidence: Vec::new(),
                },
            ];
            if state.host_vision {
                candidates.push(Candidate {
                    value: "page_image".into(),
                    title: "Read pin names from rendered page image (stored as unverified; requires visual confirmation)".into(),
                    evidence: Vec::new(),
                });
            }
            Request::Decide {
                id,
                decision: crate::Decision {
                    id: "pages/revise".into(),
                    kind: crate::KIND_PAGES.into(),
                    question: cut(format!(
                        "Pin table on {} of {} failed ({}). Revise page range or give up?",
                        state.pages.pin_pages_words(),
                        state.pages.document,
                        crate::cut_to(&state.note, 96)
                    )),
                    candidates,
                    answer: None,
                    status: Status::Person,
                },
                recommended: String::new(),
            }
        }
        "pin-edit" => call(
            "assist.pinout_edit",
            state.pin_edit.clone(),
            &["/handle", NUMBERED, "/renamed"],
        ),
        // The answer of a row too large for one edit, read again whole.
        "pin-reread" => Request::Data {
            id,
            file: state.pin_answer.clone(),
            want: vec![String::new()],
        },
        "pin-more" => call(
            "assist.pinout_edit",
            state.pin_edit.clone(),
            &["/handle", NUMBERED, "/renamed"],
        ),
        "pin-count" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Exact {
                id: u64,
                revision: u64,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            #[serde(rename_all = "snake_case")]
            enum Package {
                Draft(u64),
                Revision(Exact),
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Compare<'a> {
                handle: &'a str,
                package: Package,
                variant: &'a str,
            }
            let package = if state.custom.active {
                Package::Draft(state.package_id)
            } else {
                Package::Revision(Exact {
                    id: state.package_id,
                    revision: state.package_revision,
                })
            };
            call(
                "library.compare_pins",
                json(&Compare {
                    handle: &state.pin_doc,
                    package,
                    variant: &state.code,
                }),
                &["/duplicated", "/missing", "/ok", "/terminals", "/words"],
            )
        }
        // The made package's terminal count: an empty pinout compared with
        // it reports how many terminals it has.
        "pin-terminals" => {
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Exact {
                id: u64,
                revision: u64,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            #[serde(rename_all = "snake_case")]
            enum Package {
                Draft(u64),
                Revision(Exact),
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Reference<'a> {
                title: &'a str,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Device<'a> {
                name: &'a str,
                reference: Reference<'a>,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Variant<'a> {
                name: &'a str,
                terminal_count: u32,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Document<'a> {
                format: u32,
                device: Device<'a>,
                variants: Vec<Variant<'a>>,
                pins: Vec<u32>,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Compare<'a> {
                document: Document<'a>,
                package: Package,
                variant: &'a str,
            }
            let package = if state.custom.active {
                Package::Draft(state.package_id)
            } else {
                Package::Revision(Exact {
                    id: state.package_id,
                    revision: state.package_revision,
                })
            };
            call(
                "library.compare_pins",
                json(&Compare {
                    document: Document {
                        format: 1,
                        device: Device {
                            name: &state.part,
                            reference: Reference {
                                title: &state.pages.document,
                            },
                        },
                        variants: vec![Variant {
                            name: &state.code,
                            terminal_count: 0,
                        }],
                        pins: Vec::new(),
                    },
                    package,
                    variant: &state.code,
                }),
                &["/terminals"],
            )
        }
        _ => return None,
    })
}

/// The package is made: on to the pins, or the run ends where there is no
/// pin table to read or no package to hold the pins to.
pub fn start(state: &mut State) -> Vec<Request> {
    state.param_list.clear();
    state.lengths.clear();
    state.printed.clear();
    state.not_printed.clear();
    state.unchecked.clear();
    state.drawn_check.clear();
    state.drawn_bounds.clear();
    if state.pages.pin_table == 0 {
        return finish(state, "unread", "The datasheet has no pin table to read.");
    }
    if state.package_id == 0 {
        return finish(
            state,
            "unread",
            "The generator's report names no package to hold the pins to.",
        );
    }
    state.attempt = 1;
    state.note.clear();
    state.chunk = 0;
    state.numbered = 0;
    state.after_row.clear();
    state.after_next.clear();
    state.conflicts.clear();
    state.chunk_attempt = 1;
    state.table_asks = 0;
    state.gave_up.clear();
    state.pin_images.clear();
    state.pin_image_pages.clear();
    state.pin_page_image_read = false;
    state.pin_page_image_forced = false;
    state.committed_pins.clear();
    // The pins are held to the made package's own count; the one read off
    // the pages (none for a module, or a wrong one) is kept to say so.
    state.count_said = state.terminals;
    ask(state, "pin-terminals", Phase::PinText)
}

/// The pages' count, when it is not the made package's: a finding the pin
/// check settles against the package.
pub fn count_finding(state: &State) -> Option<String> {
    (state.count_said > 0 && state.count_said != state.terminals).then(|| {
        format!(
            "The pages' count of {} terminals is not the made package's {}; the pins are held to the package's.",
            state.count_said, state.terminals
        )
    })
}

/// The rows the model gave did not hold: ask again with the reason while
/// the policy allows (from the first chunk), else end with the package
/// made and the pins unread.
pub fn refused(state: &mut State, why: String) -> Vec<Request> {
    state.note = why.clone();
    // The chunk is asked again on its own; the rows already written stay.
    if state.chunk_attempt < state.attempts_pins && state.table_asks < table_bound(state) {
        state.chunk_attempt += 1;
        return ask(state, "pins", Phase::Pins);
    }
    // Before exhausting into `unread`/`partial`, allow revising/widening the
    // cited pin-table page range up to twice without losing settled stages.
    if state.page_revisions < 2 && state.pages.pin_table > 0 && !state.sheets.is_empty() {
        return ask(state, "pages-revise", Phase::Pins);
    }
    // The chunk's attempts, or the table's, are spent: what is written
    // stays, and the count names what is still missing for the person.
    let (from, _) = rows_span(state);
    state.gave_up = cut(format!("rows from {from} could not be read: {why}"));
    if state.pin_doc.is_empty() {
        return recount(state, String::new());
    }
    ask(state, "pin-count", Phase::PinCount)
}

/// Complete giving up on the pin step after a `pages-revise` decline.
pub fn give_up_after_revise(state: &mut State) -> Vec<Request> {
    let (from, _) = rows_span(state);
    state.gave_up = cut(format!(
        "rows from {from} could not be read: {}",
        state.note
    ));
    if state.pin_doc.is_empty() {
        return recount(state, String::new());
    }
    ask(state, "pin-count", Phase::PinCount)
}

/// Terminal designations as runs: `102-144, 150` when they are numbers,
/// else as given, comma-separated.
pub fn runs(designations: &[String]) -> String {
    let numbers: Option<Vec<u32>> = designations.iter().map(|d| d.trim().parse().ok()).collect();
    let Some(mut numbers) = numbers else {
        return designations.join(", ");
    };
    numbers.sort_unstable();
    numbers.dedup();
    let mut out: Vec<String> = Vec::new();
    let mut at = 0;
    while at < numbers.len() {
        let first = numbers[at];
        let mut last = first;
        while at + 1 < numbers.len() && numbers[at + 1] == last + 1 {
            at += 1;
            last = numbers[at];
        }
        out.push(if last > first {
            format!("{first}-{last}")
        } else {
            first.to_string()
        });
        at += 1;
    }
    out.join(", ")
}

/// A pin-table answer, counted toward the table's bound: the first
/// sample's text, unless it is empty.
pub fn counted_answer<'a>(state: &mut State, answers: &'a [String]) -> Option<&'a String> {
    state.table_asks = state.table_asks.saturating_add(1);
    answers.first().filter(|text| !text.is_empty())
}

/// The most pin-table answers one table may take, its retries and its
/// rereads together: a table never retries without end, chunk by chunk.
pub fn table_bound(state: &State) -> u32 {
    16 + state.terminals / 2
}

/// The whole table did not hold (its count, or the preview): it is read
/// again from its first row while the attempts and the table's bound
/// allow; else the rows written stay and the person is told what is open.
pub fn recount(state: &mut State, why: String) -> Vec<Request> {
    state.note = why.clone();
    if state.gave_up.is_empty()
        && state.attempt < state.attempts_pins
        && state.table_asks < table_bound(state)
    {
        state.attempt += 1;
        state.chunk = 0;
        state.chunk_attempt = 1;
        state.numbered = 0;
        state.after_row.clear();
        state.after_next.clear();
        state.conflicts.clear();
        // The rows are read again from the first: what was in doubt too.
        state.doubt.clear();
        state.doubt_batches.clear();
        state.vote_handle.clear();
        state.vote_rows.clear();
        state.vote_progress = VoteProgress::default();
        state.vote_sample_handles.clear();
        state.vote_sample_readings.clear();
        state.peripherals_sent.clear();
        state.peripherals_pending.clear();
        state.committed_pins.clear();
        state
            .review_notes
            .retain(|flag| flag.code != "pin.electrical_conflict");
        state.split.clear();
        state.said.clear();
        state.split_batches.clear();
        state.check_loading = None;
        return ask(state, "pins", Phase::Pins);
    }
    // What is open (the count's missing terminals) leads, then why the
    // reading stopped.
    let why = match (state.gave_up.is_empty(), why.split_once(". ")) {
        (true, _) => why,
        (false, _) if why.is_empty() => format!("The {}.", state.gave_up),
        (false, Some((open, rest))) if open.starts_with("Terminals with no row yet") => {
            format!("{open}. The {}. {rest}", state.gave_up)
        }
        (false, _) => format!("The {}. {why}", state.gave_up),
    };
    let mut requests = vec![Request::Record {
        decisions: vec![pins_decision(state, false, &why)],
    }];
    let pins = if state.pin_doc.is_empty() {
        "unread"
    } else {
        "partial"
    };
    requests.extend(finish(state, pins, &why));
    requests
}

/// An answer of no rows for a chunk after the first: the pin table has no
/// more rows (one row may stand on many pads, so a table can end before
/// its count of terminals).
pub fn past_the_end(state: &State, answer: &str) -> bool {
    state.chunk > 0
        && codec::read::<Chunk>(answer.as_bytes(), limits::EVENT_BYTES)
            .is_ok_and(|chunk| chunk.pins.is_empty())
}

/// A chunk was written: the next chunk, filled as the last one measured,
/// or the count once every row is in.
pub fn written(state: &mut State) -> Vec<Request> {
    commit_peripherals(state);
    commit_chunk_pins(state);
    state.pin_answer.clear();
    let (_, to) = rows_span(state);
    state.chunk = to;
    state.rows_per = state.next_per;
    // The next chunk starts its own attempts, with no reason from the last.
    state.chunk_attempt = 1;
    state.note.clear();
    state.after_row = core::mem::take(&mut state.after_next);
    // The table has ended once its rows number every terminal (a row on
    // many pads leaves fewer rows than terminals), or at the last row the
    // count allows. A chunk with fewer rows than asked does not end it: the
    // model leaves out pins an earlier row already numbers.
    let counted = state.terminals > 0 && state.numbered >= state.terminals;
    if state.chunk < state.terminals && !counted {
        ask(state, "pins", Phase::Pins)
    } else {
        ask(state, "pin-count", Phase::PinCount)
    }
}

/// `text` within the wire's bound on a name or summary, cut at a character
/// with an ellipsis.
pub fn cut(text: String) -> String {
    const MAX: usize = limits::NAME_BYTES;
    if text.len() <= MAX {
        return text;
    }
    let mut end = MAX - 3;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\u{2026}", &text[..end])
}

/// The table's decision: the working document's handle, with how it was
/// held to the package.
pub fn pins_decision(state: &State, ok: bool, note: &str) -> crate::Decision {
    let from_image = state.pin_page_image_read || state.any_pin_page_image;
    let settled = ok && !from_image;
    decision(
        "pins/table",
        KIND_PINS,
        format!(
            "What are the {} pins of {} and their functions?",
            state.terminals, state.part
        ),
        Answer {
            value: state.pin_doc.clone(),
            by: if from_image {
                "page_image".into()
            } else {
                "model".into()
            },
            why: if from_image {
                format!(
                    "Read from rendered page image of {} of {} (page_image; unverified visual reading requires confirmation).",
                    state.pages.pin_pages_words(),
                    state.pages.document
                )
            } else {
                format!(
                    "Read off {} of {}.",
                    state.pages.pin_pages_words(),
                    state.pages.document
                )
            },
            verified: {
                let mut checks = if ok {
                    vec![
                        verified("pin-count", true, ""),
                        verified("role-capacity", true, ""),
                        verified("pin-preview", true, ""),
                    ]
                } else {
                    vec![verified("pin-count", false, &cut(note.to_string()))]
                };
                if from_image {
                    checks.push(verified(
                        "page_image",
                        false,
                        "read_from_page_image; unverified visual reading requires confirmation",
                    ));
                }
                if let Some(finding) = count_finding(state) {
                    checks.push(verified("package-count", ok, &finding));
                }
                checks
            },
            confidence: if settled {
                Confidence::Medium
            } else {
                Confidence::Low
            },
            usage: Usage::default(),
            revision: 0,
        },
        if settled {
            Status::Settled
        } else {
            Status::Unverified
        },
    )
}

/// The count held: the table is settled. Rows the vote split go to the
/// person (in wire-bounded batches when many rows split); then the pinout
/// is applied to the made part's draft.
pub fn counted(state: &mut State) -> Vec<Request> {
    state.peripherals_sent.clear();
    state.peripherals_pending.clear();
    state.committed_pins.clear();
    state.chunk_rows.clear();
    state.fn_texts.clear();
    state.fn_found.clear();
    state.pin_edit.clear();
    state.pin_answer.clear();
    let mut requests = vec![Request::Record {
        decisions: vec![pins_decision(state, true, "")],
    }];
    requests.extend(if !state.split.is_empty() {
        crate::ask(state, "pin-check", Phase::PinCheck)
    } else if !state.split_batches.is_empty() {
        start_check_batch(state)
    } else {
        crate::ask(state, "pin-apply", Phase::PinApply)
    });
    requests
}

/// End the run with the package made and the pins as they stand: `read`,
/// or `unread` with why.
pub fn finish(state: &mut State, pins: &str, why: &str) -> Vec<Request> {
    state.peripherals_sent.clear();
    state.peripherals_pending.clear();
    state.committed_pins.clear();
    state.chunk_rows.clear();
    state.fn_texts.clear();
    state.fn_found.clear();
    state.pin_edit.clear();
    state.pin_answer.clear();
    state.type_map.clear();
    state.fn_map.clear();
    state.role_kinds.clear();
    state.pins = pins.to_string();
    let (status, reason) = if pins == "applied" {
        (
            crate::STATUS_DONE,
            format!(
                "Its {} pins are read, numbered as the package and applied to its draft.",
                state.terminals
            ),
        )
    } else if pins == "read" {
        (
            crate::STATUS_OPEN,
            format!(
                "Its {} pins are read and numbered as the package; they are not applied: {why}",
                state.terminals
            ),
        )
    } else if pins == "partial" {
        (
            crate::STATUS_OPEN,
            format!(
                "Its pins are read in part, the rows read kept in the pinout for the person to finish: {why}"
            ),
        )
    } else {
        (
            crate::STATUS_FAILED,
            format!("The pins were not read: {why}"),
        )
    };
    crate::report(state, crate::STAGE_PINS, status, &reason);
    // The later stages report theirs; the last ends the run (`crate::next`).
    crate::next(state, None)
}

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Target {
    target: &'static str,
    id: u64,
}

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Preview<'a> {
    handle: &'a str,
    target: Target,
}

/// A finding of the preview that refuses the rows: the fixed functions
/// and defaults take a role more often than it holds (two pins on one
/// UART TX).
pub const DOUBLE_USE: &str = "function.default_conflict";

/// What the preview found against the rows, in its own words; None when
/// nothing.
pub fn previewed(findings: &[(String, String)]) -> Option<String> {
    let found: Vec<&str> = findings
        .iter()
        .filter(|(code, _)| code == DOUBLE_USE)
        .map(|(_, message)| message.as_str())
        .collect();
    (!found.is_empty()).then(|| {
        format!(
            "The preview of the rows finds: {} Give each pin only the functions the table lists for it.",
            found.join(" ")
        )
    })
}

/// How one row fared in the vote.
#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Vote<'a> {
    number: &'a str,
    /// The directions as written, then as each sample gives them; a sample
    /// that gave no row for the pin gives none.
    written: &'a [String],
    samples: Vec<Vec<String>>,
    agree: bool,
}

/// What the vote cost and what it settled, for the bench: every sample's
/// tokens and every row's agreement.
#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Tally<'a> {
    rows: Vec<Vote<'a>>,
    samples: &'a [Usage],
    agreed: usize,
    split: usize,
}

/// Direction votes cannot change a function's electrical attributes. Keep
/// explicit disagreements visible even when the directions agree.
fn conflicting_electrical(row: &Seen, sample: &Row) -> bool {
    fn differs<T: PartialEq>(left: Option<T>, right: Option<T>) -> bool {
        left.zip(right).is_some_and(|(a, b)| a != b)
    }
    sample.functions.iter().any(|answer| {
        let Some(written) = row
            .functions
            .iter()
            .find(|f| f.label == answer.label.trim())
        else {
            return false;
        };
        if written.direction != answer.direction.trim() {
            return false;
        }
        let mut candidate = answer.clone();
        let code = if answer.code.is_empty() {
            &sample.code
        } else {
            &answer.code
        };
        if electrical(&mut candidate, code).is_err() {
            return true;
        }
        (candidate.signal != "unspecified" && candidate.signal != written.signal)
            || (candidate.drive != "unspecified" && candidate.drive != written.drive)
            || (candidate.drive == "tri_state" && candidate.output_enable != written.output_enable)
            || differs(candidate.voltage_min_mv, written.voltage_min_mv)
            || differs(candidate.voltage_max_mv, written.voltage_max_mv)
            || differs(candidate.current_max_ua, written.current_max_ua)
            || differs(
                candidate.current_kind.as_deref(),
                written.current_kind.as_deref(),
            )
            || differs(candidate.max_rate_khz, written.max_rate_khz)
            || differs(candidate.min_edge_ps, written.min_edge_ps)
    })
}

/// Begin voting on all unsettled rows (by host blob batch or legacy inline
/// `state.doubt`).
pub fn start_vote(state: &mut State) -> Vec<Request> {
    state.vote_progress = VoteProgress::default();
    state.vote_rows.clear();
    state.vote_handle.clear();
    state.vote_sample_handles.clear();
    state.vote_sample_readings.clear();
    state.split_batches.clear();
    state.check_loading = None;
    if !state.doubt.is_empty() {
        state.vote_rows = core::mem::take(&mut state.doubt);
        return ask(state, "pin-vote", Phase::PinVote);
    }
    if !state.doubt_batches.is_empty() {
        return ask(state, "pin-vote-read", Phase::PinVote);
    }
    counted(state)
}

/// Expand a row's printed pin-number expression (`"1, 10, 22"`, `"72~74"`,
/// `"A1-A3; B2"`, `"EP-1"`) into individual member designations.
fn row_members(text: &str) -> Vec<String> {
    const MAX_MEMBERS: usize = 256;
    fn split_alpha_num(token: &str) -> Option<(&str, u32)> {
        let at = token.find(|c: char| c.is_ascii_digit())?;
        let (letters, digits) = token.split_at(at);
        if letters.chars().any(|c| c.is_ascii_digit()) {
            return None;
        }
        Some((letters, digits.parse().ok()?))
    }
    let mut out = Vec::new();
    for token in text
        .split([',', ';'])
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        let ranged = token.split_once('~').or_else(|| {
            token.split_once('-').filter(|(a, b)| {
                split_alpha_num(a.trim()).is_some() && split_alpha_num(b.trim()).is_some()
            })
        });
        if let Some((a, b)) = ranged
            && let (Some((la, from)), Some((lb, to))) =
                (split_alpha_num(a.trim()), split_alpha_num(b.trim()))
            && la == lb
            && to >= from
        {
            let count = usize::try_from(to - from + 1).unwrap_or(usize::MAX);
            if out.len().saturating_add(count) <= MAX_MEMBERS {
                out.extend((from..=to).map(|n| format!("{la}{n}")));
                continue;
            }
        }
        if out.len() < MAX_MEMBERS {
            out.push(token.to_string());
        }
    }
    if out.is_empty() && !text.trim().is_empty() {
        out.push(text.trim().to_string());
    }
    out
}

/// Whether two pin-number expressions share at least one member designation.
fn numbers_overlap(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let ma = row_members(a);
    let mb = row_members(b);
    ma.iter().any(|x| mb.iter().any(|y| x == y))
}

/// Look up a single vote sample's directions for `row_number`, expanding
/// grouped rows (`"1, 10, 22, 33, 42, 49"`) across individual member keys.
/// Returns `(Some(dirs), summary)` only when EVERY member is present in
/// `sample` and all members agree on the exact same sorted direction list.
fn sample_row_vote(
    sample: &BTreeMap<String, Vec<String>>,
    row_number: &str,
) -> (Option<Vec<String>>, String) {
    let members = row_members(row_number);
    if members.len() <= 1 {
        let direct = sample
            .get(row_number)
            .or_else(|| members.first().and_then(|m| sample.get(m)));
        return match direct {
            Some(dirs) => (
                Some(dirs.clone()),
                if dirs.is_empty() {
                    "nothing".into()
                } else {
                    dirs.join(", ")
                },
            ),
            None => (None, "nothing".into()),
        };
    }
    if let Some(dirs) = sample.get(row_number) {
        return (
            Some(dirs.clone()),
            if dirs.is_empty() {
                "nothing".into()
            } else {
                dirs.join(", ")
            },
        );
    }
    let mut per_member: BTreeMap<&str, Vec<&Vec<String>>> = BTreeMap::new();
    for member in &members {
        per_member.insert(member.as_str(), Vec::new());
    }
    for (sample_key, dirs) in sample {
        for sk in row_members(sample_key) {
            if let Some(slot) = per_member.get_mut(sk.as_str()) {
                slot.push(dirs);
            }
        }
    }
    let mut missing: Vec<&str> = Vec::new();
    let mut unified: Option<&Vec<String>> = None;
    let mut conflicting = false;
    let mut present_summary: Vec<String> = Vec::new();
    for member in &members {
        let hits = per_member
            .get(member.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let Some(&first) = hits.first() else {
            missing.push(member.as_str());
            continue;
        };
        if hits.iter().any(|d| *d != first) {
            conflicting = true;
            present_summary.push(format!("{member}: conflict"));
            continue;
        }
        match unified {
            None => unified = Some(first),
            Some(prev) if prev != first => conflicting = true,
            Some(_) => {}
        }
        let label = if first.is_empty() {
            "nothing".to_string()
        } else {
            first.join(", ")
        };
        present_summary.push(format!("{member}: {label}"));
    }
    if missing.is_empty() && !conflicting {
        if let Some(dirs) = unified {
            return (
                Some(dirs.clone()),
                if dirs.is_empty() {
                    "nothing".into()
                } else {
                    dirs.join(", ")
                },
            );
        }
        return (None, "nothing".into());
    }
    if present_summary.is_empty() {
        return (None, "nothing".into());
    }
    if !conflicting && let Some(dirs) = unified {
        let label = if dirs.is_empty() {
            "nothing".to_string()
        } else {
            dirs.join(", ")
        };
        return (None, format!("{label} (missing {})", missing.join(", ")));
    }
    let mut parts = present_summary;
    if !missing.is_empty() {
        parts.push(format!("missing {}", missing.join(", ")));
    }
    (None, parts.join("; "))
}

/// Extract one vote sample's directions per pin number from a decoded `Chunk`,
/// flagging electrical conflicts against `vote_rows`.
fn read_sample_chunk(state: &mut State, chunk: &Chunk, vote_rows: &[Seen]) -> SampleReading {
    let mut directions: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in &chunk.pins {
        let number = row.number.text();
        if vote_rows
            .iter()
            .any(|seen| numbers_overlap(&seen.number, &number) && conflicting_electrical(seen, row))
        {
            let note = format!(
                "Pin {number} has conflicting readings for signal, drive, output enable or operating limits."
            );
            state.flag("pin.electrical_conflict", Some(number.clone()), note);
        }
        let mut dirs: Vec<String> = row
            .functions
            .iter()
            .map(|f| f.direction.trim().to_string())
            .collect();
        dirs.sort();
        directions.insert(number, dirs);
    }
    SampleReading { directions }
}

/// Reply to `"pin-vote-read"`: hydrate a wire-bounded slice of the next
/// `DoubtBatch` from its host blob handle and ask the model to vote on it.
pub fn vote_chunk_loaded(state: &mut State, view: &str, cut: bool) -> Vec<Request> {
    #[derive(Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Again {
        #[serde(rename = "")]
        chunk: Chunk,
    }
    if state.doubt_batches.is_empty() {
        return finalize_vote(state, Vec::new(), Vec::new());
    }
    let batch = state.doubt_batches.remove(0);
    let rows = if cut {
        Vec::new()
    } else {
        codec::read::<Again>(view.as_bytes(), limits::EVENT_BYTES)
            .map(|again| rows_from_chunk(&again.chunk, &batch.numbers))
            .unwrap_or_default()
    };
    if rows.is_empty() {
        return if !state.doubt_batches.is_empty() {
            ask(state, "pin-vote-read", Phase::PinVote)
        } else {
            finalize_vote(state, Vec::new(), Vec::new())
        };
    }
    // Keep the active vote batch within VOTE_BATCH_BYTES in State and sized
    // so `vote_samples` copies of the vote answer fit comfortably inside EVENT_BYTES.
    let samples_budget = usize::try_from(state.vote_samples.max(1)).unwrap_or(1);
    let per_sample_budget = (limits::EVENT_BYTES * 3 / 4) / samples_budget;
    let mut taken: Vec<Seen> = Vec::new();
    let mut remaining_numbers: Vec<String> = Vec::new();
    for row in rows {
        if !taken.is_empty() {
            let mut probe = taken.clone();
            probe.push(row.clone());
            let probe_bytes = json(&probe).len();
            if probe_bytes > VOTE_BATCH_BYTES || probe_bytes > per_sample_budget {
                remaining_numbers.push(row.number);
                continue;
            }
        }
        taken.push(row);
    }
    if !remaining_numbers.is_empty() {
        state.doubt_batches.insert(
            0,
            DoubtBatch {
                handle: batch.handle.clone(),
                numbers: remaining_numbers,
            },
        );
    }
    state.vote_handle = batch.handle;
    state.vote_rows = taken;
    ask(state, "pin-vote", Phase::PinVote)
}

/// Reply to `"pin-vote-sample"`: read one oversized single-row vote sample
/// from its host blob handle, then score once all samples are collected.
pub fn vote_sample_loaded(state: &mut State, view: &str, cut: bool) -> Vec<Request> {
    #[derive(Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Again {
        #[serde(rename = "")]
        chunk: Chunk,
    }
    let vote_rows = state.vote_rows.clone();
    let reading = if cut {
        SampleReading::default()
    } else {
        codec::read::<Again>(view.as_bytes(), limits::EVENT_BYTES)
            .map(|again| read_sample_chunk(state, &again.chunk, &vote_rows))
            .unwrap_or_default()
    };
    state.vote_sample_readings.push(reading);
    if state.vote_sample_readings.len() < state.vote_sample_handles.len() {
        return ask(state, "pin-vote-sample", Phase::PinVote);
    }
    let handles = core::mem::take(&mut state.vote_sample_handles);
    let readings = core::mem::take(&mut state.vote_sample_readings);
    // Usage was already accumulated when `Event::Model` arrived.
    score_vote_batch(state, &readings, &handles, Usage::default(), &[])
}

/// The vote's answers for the active batch: a row is settled when every sample
/// gives its functions the directions written; any other row stays unverified,
/// for the person. Handles oversized multi-sample answers by halving the batch
/// or reading each sample handle sequentially via `Request::Data`.
pub fn voted(
    state: &mut State,
    answers: &[String],
    handles: &[String],
    usage: Usage,
    samples: &[Usage],
) -> Vec<Request> {
    // Support direct unit tests that populate `state.doubt` without `start_vote`.
    if state.vote_rows.is_empty() && !state.doubt.is_empty() {
        state.vote_rows = core::mem::take(&mut state.doubt);
    }
    // If the host omitted any sample's inline text because it exceeded
    // `EVENT_BYTES / samples`, halve the batch (or read handles one by one for 1 row).
    let truncated = answers.iter().any(String::is_empty)
        && handles.len() == answers.len()
        && !handles.is_empty();
    if truncated {
        if state.vote_rows.len() > 1 {
            state.vote_progress.add_usage(usage, samples);
            let mid = state.vote_rows.len() / 2;
            let rest = state.vote_rows.split_off(mid);
            state.doubt_batches.insert(
                0,
                DoubtBatch {
                    handle: state.vote_handle.clone(),
                    numbers: rest.into_iter().map(|r| r.number).collect(),
                },
            );
            return ask(state, "pin-vote", Phase::PinVote);
        }
        state.vote_progress.add_usage(usage, samples);
        state.vote_sample_handles = handles.to_vec();
        state.vote_sample_readings.clear();
        return ask(state, "pin-vote-sample", Phase::PinVote);
    }

    let vote_rows = state.vote_rows.clone();
    let readings: Vec<SampleReading> = answers
        .iter()
        .map(|answer| {
            codec::read::<Chunk>(answer.as_bytes(), limits::EVENT_BYTES)
                .map(|chunk| read_sample_chunk(state, &chunk, &vote_rows))
                .unwrap_or_default()
        })
        .collect();
    score_vote_batch(state, &readings, handles, usage, samples)
}

fn score_vote_batch(
    state: &mut State,
    readings: &[SampleReading],
    handles: &[String],
    usage: Usage,
    samples: &[Usage],
) -> Vec<Request> {
    let batch_rows = core::mem::take(&mut state.vote_rows);
    let batch_handle = core::mem::take(&mut state.vote_handle);
    state.vote_progress.add_usage(usage, samples);
    state.vote_progress.batches = state.vote_progress.batches.saturating_add(1);

    let asked = usize::try_from(state.vote_samples).unwrap_or(usize::MAX);
    let mut rows = Vec::new();
    let mut decisions = Vec::new();
    let mut split_nums = Vec::new();
    for row in &batch_rows {
        let mut written = row.directions.clone();
        written.sort();
        let outcomes: Vec<(Option<Vec<String>>, String)> = readings
            .iter()
            .map(|sample| sample_row_vote(&sample.directions, &row.number))
            .collect();
        let given: Vec<Vec<String>> = outcomes
            .iter()
            .map(|(dirs, _)| dirs.clone().unwrap_or_default())
            .collect();
        // Every sample asked answered, covered every member of the row, and
        // gave what was written.
        let agree = readings.len() == asked
            && outcomes
                .iter()
                .all(|(dirs, _)| dirs.as_ref() == Some(&written));
        let said = outcomes
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<&str>>()
            .join(" / ");
        let note = if agree {
            format!(
                "{} of {} samples give {}",
                readings.len(),
                asked,
                written.join(", ")
            )
        } else {
            format!("written {}; the samples give {said}", written.join(", "))
        };
        let (_, typed) = type_check(state, row);
        decisions.extend(direction_decisions(
            state,
            row,
            if agree { "vote" } else { "model" },
            agree,
            vec![
                verified("type-direction", false, &cut(typed)),
                verified("vote", agree, &cut(note)),
            ],
        ));
        if !agree {
            if !batch_handle.is_empty() && !handles.is_empty() {
                split_nums.push(row.number.clone());
            } else {
                state.split.push(row.clone());
                state.said.push(said);
            }
        }
        rows.push(Vote {
            number: &row.number,
            written: &row.directions,
            samples: given,
            agree,
        });
    }
    if !split_nums.is_empty() {
        state.split_batches.push(SplitBatch {
            handle: batch_handle,
            vote_handles: handles.to_vec(),
            numbers: split_nums,
        });
    }
    let agreed = rows.iter().filter(|r| r.agree).count();
    let split = rows.len() - agreed;
    state.vote_progress.agreed = state
        .vote_progress
        .agreed
        .saturating_add(u32::try_from(agreed).unwrap_or(u32::MAX));
    state.vote_progress.split = state
        .vote_progress
        .split
        .saturating_add(u32::try_from(split).unwrap_or(u32::MAX));
    state.vote_progress.total = state
        .vote_progress
        .total
        .saturating_add(u32::try_from(rows.len()).unwrap_or(u32::MAX));

    if !state.doubt_batches.is_empty() {
        let batch_no = state.vote_progress.batches;
        let tally = json(&Tally {
            rows,
            samples,
            agreed,
            split,
        });
        decisions.push(decision(
            &format!("pins/vote/batch/{batch_no}"),
            KIND_PINS,
            cut(format!(
                "Do {asked} samples agree on batch {batch_no} ({} pins)?",
                batch_rows.len()
            )),
            Answer {
                value: tally,
                by: "vote".into(),
                why: cut(format!("{agreed} agree, {split} split.")),
                verified: Vec::new(),
                confidence: if split == 0 {
                    Confidence::Medium
                } else {
                    Confidence::Low
                },
                usage,
                revision: 0,
            },
            if split == 0 {
                Status::Settled
            } else {
                Status::Unverified
            },
        ));
        let mut requests = records(decisions);
        requests.extend(ask(state, "pin-vote-read", Phase::PinVote));
        return requests;
    }

    finalize_vote(state, decisions, rows)
}

fn finalize_vote(
    state: &mut State,
    mut decisions: Vec<crate::Decision>,
    last_rows: Vec<Vote<'_>>,
) -> Vec<Request> {
    let progress = core::mem::take(&mut state.vote_progress);
    let asked = usize::try_from(state.vote_samples).unwrap_or(usize::MAX);
    let agreed = usize::try_from(progress.agreed).unwrap_or(usize::MAX);
    let split = usize::try_from(progress.split).unwrap_or(usize::MAX);
    let total = usize::try_from(progress.total).unwrap_or(usize::MAX);
    let rows_for_summary = if progress.batches <= 1 {
        last_rows
    } else {
        if !last_rows.is_empty() {
            let batch_no = progress.batches;
            let batch_agreed = last_rows.iter().filter(|r| r.agree).count();
            let batch_split = last_rows.len() - batch_agreed;
            let batch_tally = json(&Tally {
                rows: last_rows,
                samples: &[],
                agreed: batch_agreed,
                split: batch_split,
            });
            decisions.push(decision(
                &format!("pins/vote/batch/{batch_no}"),
                KIND_PINS,
                cut(format!(
                    "Do {asked} samples agree on batch {batch_no} ({} pins)?",
                    batch_agreed + batch_split
                )),
                Answer {
                    value: batch_tally,
                    by: "vote".into(),
                    why: cut(format!("{batch_agreed} agree, {batch_split} split.")),
                    verified: Vec::new(),
                    confidence: if batch_split == 0 {
                        Confidence::Medium
                    } else {
                        Confidence::Low
                    },
                    usage: Usage::default(),
                    revision: 0,
                },
                if batch_split == 0 {
                    Status::Settled
                } else {
                    Status::Unverified
                },
            ));
        }
        Vec::new()
    };
    let tally = json(&Tally {
        rows: rows_for_summary,
        samples: &progress.samples,
        agreed,
        split,
    });
    decisions.push(decision(
        "pins/vote",
        KIND_PINS,
        cut(format!(
            "Do {asked} samples agree on the {total} pins the rules left open?"
        )),
        Answer {
            value: tally,
            by: "vote".into(),
            why: cut(format!("{agreed} agree, {split} split.")),
            verified: Vec::new(),
            confidence: if split == 0 {
                Confidence::Medium
            } else {
                Confidence::Low
            },
            usage: progress.usage,
            revision: 0,
        },
        if split == 0 {
            Status::Settled
        } else {
            Status::Unverified
        },
    ));
    let mut requests = records(decisions);
    requests.extend(counted(state));
    requests
}

/// Start loading the next `SplitBatch` from host blobs into `state.split` for
/// a wire-bounded `pin-check` review card.
pub fn start_check_batch(state: &mut State) -> Vec<Request> {
    if state.split_batches.is_empty() {
        return ask(state, "pin-preview", Phase::PinPreview);
    }
    let batch = state.split_batches.remove(0);
    let has_votes = !batch.vote_handles.is_empty();
    state.check_loading = Some(CheckLoading {
        batch,
        sample_idx: 0,
        sample_dirs: Vec::new(),
    });
    if has_votes {
        ask(state, "pin-check-vote", Phase::PinCheck)
    } else {
        ask(state, "pin-check-orig", Phase::PinCheck)
    }
}

/// Reply to `"pin-check-vote"`: collect one vote sample's directions for the
/// current `SplitBatch` being hydrated for `pin-check`.
pub fn check_vote_loaded(state: &mut State, view: &str, cut: bool) -> Vec<Request> {
    #[derive(Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Again {
        #[serde(rename = "")]
        chunk: Chunk,
    }
    let Some(loading) = state.check_loading.as_mut() else {
        return start_check_batch(state);
    };
    let mut dirs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if !cut && let Ok(again) = codec::read::<Again>(view.as_bytes(), limits::EVENT_BYTES) {
        for row in &again.chunk.pins {
            let number = row.number.text();
            if loading
                .batch
                .numbers
                .iter()
                .any(|n| numbers_overlap(n, &number))
            {
                let mut d: Vec<String> = row
                    .functions
                    .iter()
                    .map(|f| f.direction.trim().to_string())
                    .collect();
                d.sort();
                dirs.insert(number, d);
            }
        }
    }
    loading.sample_dirs.push(dirs);
    loading.sample_idx = loading.sample_idx.saturating_add(1);
    let idx = usize::try_from(loading.sample_idx).unwrap_or(usize::MAX);
    if idx < loading.batch.vote_handles.len() {
        ask(state, "pin-check-vote", Phase::PinCheck)
    } else {
        ask(state, "pin-check-orig", Phase::PinCheck)
    }
}

/// Reply to `"pin-check-orig"`: hydrate a wire-bounded slice of split rows into
/// `state.split` + `state.said` so both `pin-check` (`Request::Item` <= `TEXT_BYTES`)
/// and `pin-fix` (`assist.pinout_edit` <= `EDIT_BYTES` and <= 40 rows) stay within
/// wire bounds, returning any overflow rows back to `state.split_batches`.
pub fn check_orig_loaded(state: &mut State, view: &str, cut: bool) -> Vec<Request> {
    #[derive(Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Again {
        #[serde(rename = "")]
        chunk: Chunk,
    }
    let Some(loading) = state.check_loading.take() else {
        return start_check_batch(state);
    };
    let rows = if cut {
        Vec::new()
    } else {
        codec::read::<Again>(view.as_bytes(), limits::EVENT_BYTES)
            .map(|again| rows_from_chunk(&again.chunk, &loading.batch.numbers))
            .unwrap_or_default()
    };
    if rows.is_empty() {
        return start_check_batch(state);
    }
    state.split.clear();
    state.said.clear();
    let mut remaining_numbers = Vec::new();
    for row in rows {
        let said = loading
            .sample_dirs
            .iter()
            .map(|sample| sample_row_vote(sample, &row.number).1)
            .collect::<Vec<String>>()
            .join(" / ");
        if !state.split.is_empty() {
            if state.split.len() >= MAX_EDIT_ROWS {
                remaining_numbers.push(row.number);
                continue;
            }
            state.split.push(row.clone());
            state.said.push(said.clone());
            let card_bytes = check_data(state).len();
            let fix_bytes = fix_params(state, &state.split).len();
            if card_bytes > CHECK_DATA_BYTES || fix_bytes > EDIT_BYTES {
                state.split.pop();
                state.said.pop();
                remaining_numbers.push(row.number);
                continue;
            }
        } else {
            state.split.push(row);
            state.said.push(said);
        }
    }
    if !remaining_numbers.is_empty() {
        state.split_batches.insert(
            0,
            SplitBatch {
                handle: loading.batch.handle,
                vote_handles: loading.batch.vote_handles,
                numbers: remaining_numbers,
            },
        );
    }
    ask(state, "pin-check", Phase::PinCheck)
}

/// The layout of the item that asks the person about the rows the vote
/// split (`data/items/pins.json`).
pub const PINS_LAYOUT: &str = "pins";

/// A function of a split row as the pins item shows it.
#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct CheckRow<'a> {
    /// The table's key: the pin's number, with the function's place
    /// after the first (`6`, `6 (2)`).
    pin: String,
    /// The pin's number, which the pin map colours.
    number: &'a str,
    name: &'a str,
    #[serde(rename = "type")]
    code: &'a str,
    function: &'a str,
    /// What each sample of the vote gave the pin.
    samples: String,
    direction: &'a str,
    state: &'static str,
    detail: Evidence,
}

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Check<'a> {
    title: String,
    summary: String,
    /// The made part's component draft: the pin map draws its package.
    package: String,
    rows: Vec<CheckRow<'a>>,
    /// The pin table's page, beside the table.
    source: Evidence,
}

/// The pin table's first page as evidence, quoting `quote`.
fn page(state: &State, quote: &str) -> Evidence {
    Evidence {
        source: Source::Document,
        reference: state.pages.document.clone(),
        page: state.pages.pin_table,
        location: "pin table".into(),
        quote: quote.into(),
    }
}

/// A row's recorded pin-table page as evidence, falling back to the first
/// pin-table page only when the row has no positive page recorded.
fn row_page(state: &State, row: &Seen) -> Evidence {
    let mut ev = page(state, &row.name);
    if let Some(p) = row.page.filter(|&p| p > 0) {
        ev.page = p;
    }
    ev
}

/// The pins item's data: each function of each split row, its direction
/// as written and editable, what the samples gave, the pin map of the made
/// part and the pin table's page.
fn check_data(state: &State) -> String {
    let mut rows = Vec::new();
    for (row, said) in state.split.iter().zip(&state.said) {
        let shown_said = crate::cut_to(said, 120);
        for (n, function) in row.functions.iter().enumerate() {
            rows.push(CheckRow {
                pin: if n == 0 {
                    row.number.clone()
                } else {
                    format!("{} ({})", row.number, n + 1)
                },
                number: &row.number,
                name: &row.name,
                code: &row.code,
                function: &function.label,
                samples: shown_said.clone(),
                direction: &function.direction,
                state: "check",
                detail: row_page(state, row),
            });
        }
    }
    let remaining: usize = state.split_batches.iter().map(|b| b.numbers.len()).sum();
    let summary = if remaining == 0 {
        format!(
            "The table's type does not settle {} of the pins, and the model's samples disagree on them. Set each direction as {} gives it, then apply the pins to the made part.",
            state.split.len(),
            state.pages.pin_pages_words()
        )
    } else {
        format!(
            "Showing {} unsettled pins ({} more to review next). Set each direction as {} gives it, then apply.",
            state.split.len(),
            remaining,
            state.pages.pin_pages_words()
        )
    };
    json(&Check {
        title: cut(format!("Pins of {} to check", state.part)),
        summary: cut(summary),
        package: format!("draft:{}", state.component_draft),
        rows,
        source: state
            .split
            .first()
            .map_or_else(|| page(state, ""), |row| row_page(state, row)),
    })
}

/// A table cell the person changed, as the item answers it.
#[derive(Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Cell {
    row: String,
    column: String,
    value: String,
}

#[derive(Default, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Answered {
    #[serde(default)]
    cells: Vec<Cell>,
}

/// The person's answer to the pins item: `apply` writes each split row
/// again with the directions as the person left them, records them as the
/// person's, and previews again before the pins are applied; any other
/// action leaves the pins read and not applied.
#[cfg(test)]
pub fn answered(state: &mut State, action: &str, values: &str) -> Vec<Request> {
    answered_by(state, action, values, "person")
}

pub fn answered_by(state: &mut State, action: &str, values: &str, actor: &str) -> Vec<Request> {
    if action != "apply" {
        state.split.clear();
        state.said.clear();
        state.split_batches.clear();
        state.check_loading = None;
        return finish(
            state,
            "read",
            &format!("{} left them unapplied.", crate::actor_phrase(actor)),
        );
    }
    if crate::is_agent(actor) {
        state.note = "An agent cannot override a refused pin-direction check; fix the evidence, choose 'leave', or have a person confirm it.".into();
        return crate::ask(state, "pin-check", Phase::PinCheck);
    }
    let answer: Answered = decode!(state, values, "the person's answer");
    let mut split = core::mem::take(&mut state.split);
    state.said.clear();
    for cell in answer.cells.iter().filter(|c| c.column == "direction") {
        let value = cell.value.trim();
        if !DIRECTIONS.contains(&value) {
            continue;
        }
        // `6` is the first function of pin 6, `6 (2)` its second.
        let (number, place) = match cell.row.split_once(" (") {
            Some((number, rest)) => (
                number,
                rest.trim_end_matches(')').parse::<usize>().unwrap_or(1),
            ),
            None => (cell.row.as_str(), 1),
        };
        if let Some(function) = split
            .iter_mut()
            .find(|row| row.number == number)
            .and_then(|row| row.functions.get_mut(place.saturating_sub(1)))
            && function.direction != value
        {
            function.direction = value.into();
            // Preserve attributes unless the corrected direction makes them invalid.
            if matches!(value, "power_input" | "power_output") || function.signal == "power" {
                function.signal.clear();
            }
            if !matches!(value, "output" | "bidirectional") || function.drive == "none" {
                function.drive.clear();
                function.output_enable = None;
            }
            if let Err(why) = electrical(function, "") {
                return finish(state, "read", &why);
            }
        }
    }
    let mut decisions = Vec::new();
    for row in &mut split {
        row.directions = row.functions.iter().map(|f| f.direction.clone()).collect();
        row.labels = row.functions.iter().map(|f| f.label.clone()).collect();
        for mut made in direction_decisions(
            state,
            row,
            "person",
            true,
            vec![verified("person", true, "")],
        ) {
            if let Some(answer) = made.answer.as_mut() {
                answer.why = cut(format!(
                    "Set by the person from {} of {}.",
                    state.pages.pin_pages_words(),
                    state.pages.document
                ));
            }
            decisions.push(made);
        }
    }
    state.pin_edit = fix_params(state, &split);
    let mut requests = records(decisions);
    requests.extend(crate::ask(state, "pin-fix", Phase::PinFix));
    requests
}

/// `assist.pinout_edit` writing `rows` again into the working document.
fn fix_params(state: &State, rows: &[Seen]) -> String {
    let pins = rows
        .iter()
        .map(|row| {
            let functions = row.functions.clone();
            EditPin {
                row: row_key(&row.number),
                number: BTreeMap::from([(state.code.as_str(), row.number.clone())]),
                name: if row.unnamed {
                    row.number.clone()
                } else {
                    row.name.clone()
                },
                class: if functions.is_empty() {
                    "device_nc"
                } else {
                    "electrical"
                },
                functions,
                gpio: row.gpio.clone(),
                options: row.options.clone(),
                polarity: row.polarity.clone(),
                clock_edge: row.clock_edge.clone(),
                note: row.note.clone(),
                source: span(state, row.page),
            }
        })
        .collect();
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Doc<'a> {
        handle: &'a str,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Pins<'a> {
        upsert: Vec<EditPin<'a>>,
    }
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Fix<'a> {
        doc: Doc<'a>,
        pins: Pins<'a>,
    }
    json(&Fix {
        doc: Doc {
            handle: &state.pin_doc,
        },
        pins: Pins { upsert: pins },
    })
}

/// The person's answer on a row too large to read: the pins stay unread,
/// with why.
pub fn large_answered(state: &mut State) -> Vec<Request> {
    let why = state.note.clone();
    let mut requests = vec![Request::Record {
        decisions: vec![pins_decision(state, false, &why)],
    }];
    requests.extend(finish(state, "unread", &why));
    requests
}

/// What a pin-table request reads: the pin table's page, and the function
/// table's when the pages name one.
fn pin_context(state: &State) -> Vec<String> {
    let mut context = vec![state.pin_text.clone()];
    context.extend(state.pin_images.iter().filter(|t| !t.is_empty()).cloned());
    context.extend(state.fn_texts.iter().filter(|t| !t.is_empty()).cloned());
    context
}

/// One function table's text read: each function type of the chunk found
/// on it is marked; the next table is read, and once all are, a type found
/// on none goes back to the model.
pub fn fcited(state: &mut State, text: &str) -> Vec<Request> {
    let typed: Vec<(String, String)> = state
        .chunk_rows
        .iter()
        .flat_map(|row| row.labels.iter().cloned().zip(row.codes.iter().cloned()))
        .filter(|(_, code)| !code.is_empty())
        .collect();
    if state.fn_found.len() != typed.len() {
        state.fn_found = vec![false; typed.len()];
    }
    let blind = !crate::searchable(text);
    for (found, (_, code)) in state.fn_found.iter_mut().zip(&typed) {
        if blind || crate::written(text, code) {
            *found = true;
        }
    }
    state.fn_cited += 1;
    let at = |state: &State| usize::try_from(state.fn_cited).unwrap_or(usize::MAX);
    while at(state) < state.fn_texts.len() && state.fn_texts[at(state)].is_empty() {
        state.fn_cited += 1;
    }
    if at(state) < state.fn_texts.len() {
        return ask(state, "pin-fcite", Phase::PinCite);
    }
    let missing: Vec<String> = typed
        .iter()
        .zip(&state.fn_found)
        .filter(|(_, found)| !**found)
        .map(|((label, code), _)| format!("{label}'s type {code}"))
        .collect();
    state.fn_found.clear();
    if missing.is_empty() {
        return cited(state);
    }
    let tables: Vec<String> = state
        .pages
        .function_tables
        .iter()
        .map(|t| format!("page {} of {}", t.page, t.document))
        .collect();
    refused(
        state,
        cut(format!(
            "Not printed on the function tables ({}) as given: {}. Give each function's type exactly as its table prints it.",
            tables.join(", "),
            missing.join(", ")
        )),
    )
}

/// The chunk's rows are as their pages print them: each recorded, the
/// ones the rules leave open kept by host blob handle for the vote, and the
/// chunk written.
pub fn cited(state: &mut State) -> Vec<Request> {
    let decisions = row_decisions(state);
    let mut doubt_numbers = Vec::new();
    for row in &state.chunk_rows {
        if !type_check(state, row).0 {
            if state.pin_answer.is_empty() {
                state.doubt.push(row.clone());
            } else {
                doubt_numbers.push(row.number.clone());
            }
        }
    }
    if !doubt_numbers.is_empty() {
        state.doubt_batches.push(DoubtBatch {
            handle: state.pin_answer.clone(),
            numbers: doubt_numbers,
        });
    }
    let mut requests = records(decisions);
    commit_chunk_pins(state);
    state.chunk_rows.clear();
    // A deferred or split edit is built from the host-stored chunk answer
    // once `chunk_rows` is cleared, keeping State small.
    let next = if state.pin_more > 0 || (state.pin_edit.is_empty() && !state.pin_answer.is_empty())
    {
        "pin-reread"
    } else {
        "pin-edit"
    };
    requests.extend(ask(state, next, Phase::PinEdit));
    requests
}

/// A signal that goes both ways given as two functions, one input and one
/// output (`GPIO5` and `GPIO5 (output)`), where its printed type reads both
/// ways: it is one bidirectional function. Its words, when so.
fn split_function(state: &State, row: &Row) -> Option<String> {
    let base = |label: &str| -> String {
        label
            .split(|c: char| c == '(' || c.is_whitespace())
            .next()
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    for (n, function) in row.functions.iter().enumerate() {
        let name = base(&function.label);
        let pair: Vec<&Function> = row
            .functions
            .iter()
            .skip(n)
            .filter(|f| base(&f.label) == name)
            .collect();
        let has = |d: &str| pair.iter().any(|f| f.direction.trim() == d);
        if pair.len() < 2 || !has("input") || !has("output") {
            continue;
        }
        let code = pair
            .iter()
            .map(|f| f.code.trim())
            .find(|c| !c.is_empty())
            .unwrap_or(row.code.trim());
        if state.fn_map.get(code).is_some_and(|allowed| {
            !allowed.is_empty() && allowed.iter().all(|a| a == "bidirectional")
        }) {
            return Some(format!(
                "{name} is printed {code}: give it as one bidirectional function, not separate input and output."
            ));
        }
    }
    None
}

/// A row of the made part's working pinout, as `assist.pinout_rows` gives
/// it: what a later stage needs of the pins in the chunk of rows it is on,
/// read when it needs them, so the state holds only that chunk.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Pin {
    /// Its place in the pin table, 1-based.
    pub at: u32,
    /// Its row key (`r12`).
    pub row: String,
    pub name: String,
    /// Its function labels, in order.
    #[serde(default)]
    pub functions: Vec<String>,
    /// Its default function, when it has one.
    #[serde(default)]
    pub default: Option<String>,
}

impl Pin {
    /// The function it takes with nothing selected: its default, or its
    /// only function.
    pub fn implicit(&self) -> Option<&str> {
        self.default.as_deref().or(match self.functions.as_slice() {
            [only] => Some(only.as_str()),
            _ => None,
        })
    }
}

/// `assist.pinout_rows` for rows `from` to `to` of the working pinout.
pub fn rows_call(state: &State, id: u32, from: u32, to: u32) -> Request {
    #[derive(Serialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Rows<'a> {
        handle: &'a str,
        from: u32,
        count: u32,
    }
    Request::Call {
        id,
        entry: "assist.pinout_rows".into(),
        params: crate::json(&Rows {
            handle: &state.pin_doc,
            from,
            count: to.saturating_sub(from) + 1,
        }),
        want: vec!["/rows".into()],
        dry_run: false,
    }
}

/// The rows `assist.pinout_rows` answered with.
pub fn rows_read(view: &str) -> Result<Vec<Pin>, String> {
    #[derive(Default, Deserialize)]
    #[serde(crate = "sparksmith_generator_sdk::step::serde")]
    struct Rows {
        #[serde(rename = "/rows", default)]
        rows: Vec<Pin>,
    }
    crate::decoded::<Rows>(view, "the pinout's rows").map(|read| read.rows)
}

/// The rows `from` to `to` (1-based, inclusive) of a table of `terminals`
/// rows, chunks of `per`: the chunk starting at `from`.
pub fn span_of(from: u32, per: u32, terminals: u32) -> (u32, u32) {
    let from = from.max(1);
    let to = from
        .saturating_add(per.clamp(1, CHUNK))
        .saturating_sub(1)
        .min(terminals.max(from));
    (from, to)
}

/// The most bytes the pins of one chunk may take in the state, beside
/// the rest of it: a quarter of the step's bound.
pub const PINS_BYTES: usize = limits::STATE_BYTES / 4;

/// How many rows a chunk may span when its pins, as read, take more than
/// [`PINS_BYTES`] (with a quarter to spare); None when they fit.
pub fn pins_fit(pins: &[Pin]) -> Option<u32> {
    let bytes = json(&pins).len();
    (bytes > PINS_BYTES && pins.len() > 1).then(|| fit(pins.len(), &[(bytes, PINS_BYTES)]))
}

#[cfg(test)]
mod nc_tests {
    use super::*;

    #[test]
    fn nc_variants_resolve_through_type_map() {
        let mut map = BTreeMap::new();
        map.insert("NC".into(), Vec::new());
        for code in [
            "NC",
            "N/C",
            "N.C.",
            "DNC",
            "NC/DNC",
            "No Connect",
            "Not Connected",
            "nc",
        ] {
            assert!(is_nc_code(code), "expected {code:?} to be recognized as NC");
            assert_eq!(
                lookup_type(&map, code),
                Some(&Vec::new()),
                "expected {code:?} to resolve to empty allowed directions"
            );
        }
        assert!(!is_nc_code("I/O"));
        assert!(lookup_type(&map, "I/O").is_none());
    }

    #[test]
    fn placeholder_dash_pin_number_is_refused_with_missing_terminal_hint() {
        assert!(no_type("\u{2014}"));
        assert!(no_type("-"));
        assert!(!no_type("4"));
    }

    #[test]
    fn typed_function_survives_vote_state_and_direction_correction() -> Result<(), String> {
        let mut state = crate::tests::started("EXR-6")?;
        state.code = "Q6".into();
        state.pin_doc = "pin_1".into();
        let answer = r#"{"peripherals":[{"label":"I2C1","interface":"i2c","roles":[{"label":"SDA","signal":"SDA","capacity":1,"interface_role":"sda","required_when_used":true}]}],
            "pins":[{"number":"1","name":"PB2","gpio":{"port":"B","index":2},
              "options":{"pull":["none","up"],"speed":["fast"],"initial_level":true,"schmitt":true},
              "functions":[{"label":"SDA","direction":"output","signal":"digital","drive":"open_collector",
                "peripheral":"I2C1","role":"SDA","mux":"AF1","mux_table":"IO",
                "voltage_min_mv":-100,"voltage_max_mv":3300,"current_max_ua":500,"max_rate_khz":400,"min_edge_ps":100}]}]}"#;
        let edited = edit_params(&state, answer)?;
        for attr in [
            r#""interface":"i2c""#,
            r#""interface_role":"sda""#,
            r#""signal":"SDA""#,
            r#""required_when_used":true"#,
        ] {
            assert!(edited.params.contains(attr), "{}", edited.params);
        }
        let saved = json(&edited.seen);
        state.split =
            codec::read(saved.as_bytes(), limits::EVENT_BYTES).map_err(|e| format!("{e}"))?;
        let _ = answered(
            &mut state,
            "apply",
            r#"{"cells":[{"row":"1","column":"direction","value":"bidirectional"}]}"#,
        );
        assert!(
            state.pin_edit.contains("bidirectional"),
            "{}",
            state.pin_edit
        );
        for attr in [
            r#""drive":"open_drain""#,
            r#""signal":"digital""#,
            r#""gpio":{"index":2,"port":"B"}"#,
            r#""pull":["none","up"]"#,
            r#""speed":["fast"]"#,
            r#""initial_level":true"#,
            r#""schmitt":true"#,
            r#""peripheral":"I2C1""#,
            r#""role":"SDA""#,
            r#""mux":"AF1""#,
            r#""mux_table":"IO""#,
            r#""voltage_min_mv":-100"#,
            r#""voltage_max_mv":3300"#,
            r#""current_max_ua":500"#,
            r#""max_rate_khz":400"#,
            r#""min_edge_ps":100"#,
        ] {
            assert!(edited.params.contains(attr), "{}", edited.params);
            assert!(state.pin_edit.contains(attr), "{}", state.pin_edit);
        }
        Ok(())
    }

    #[test]
    fn output_enable_is_typed_and_removed_when_corrected_to_input() -> Result<(), String> {
        let mut state = crate::tests::started("EXR-6")?;
        let answer = r##"{"pins":[{"number":"1","name":"Q","functions":[{"label":"Q","direction":"output","signal":"digital","drive":"tri_state","output_enable":{"control":"OE#","polarity":"active_low"}}]}]}"##;
        let edited = edit_params(&state, answer)?;
        assert!(
            edited
                .params
                .contains(r##""output_enable":{"control":"OE#","polarity":"active_low"}"##)
        );
        assert!(edit_params(&state, &answer.replace("tri_state", "push_pull")).is_err());
        assert!(edit_params(&state, &answer.replace("active_low", "low")).is_err());
        state.vote_samples = 2;
        state.doubt = edited.seen;
        let _ = voted(
            &mut state,
            &[answer.replace("active_low", "active_high"),r#"{"pins":[{"number":"1","name":"Q","functions":[{"label":"Q","direction":"input"}]}]}"#.into()],
            &[],
            Usage::default(),
            &[],
        );
        assert_eq!(state.review_notes[0].code, "pin.electrical_conflict");
        assert_eq!(state.review_notes[0].pin.as_deref(), Some("1"));
        assert_eq!(state.split.len(), 1);
        let _ = answered(
            &mut state,
            "apply",
            r#"{"cells":[{"row":"1","column":"direction","value":"input"}]}"#,
        );
        assert!(!state.pin_edit.contains("output_enable"));
        assert!(state.pin_edit.contains(r#""drive":"none""#));
        Ok(())
    }

    #[test]
    fn classes_and_drives_are_distinct_and_unknowns_stay_unknown() -> Result<(), String> {
        let state = crate::tests::started("EXR-6")?;
        let edited = edit_params(
            &state,
            r#"{"pins":[
          {"number":"1","name":"RSVD","class":"reserved","note":"Leave open."},
          {"number":"2","name":"NC","class":"device_nc"},
          {"number":"3","name":"CONT","functions":[{"label":"CONT","direction":"input","signal":"analog"}]},
          {"number":"4","name":"IRQ","type":"OD","functions":[{"label":"IRQ","direction":"output"}]},
          {"number":"5","name":"OUT","functions":[{"label":"OUT","direction":"output","drive":"open_source"}]},
          {"number":"6","name":"A","functions":[{"label":"A","direction":"output","drive":"unspecified"},{"label":"B","direction":"bidirectional"}]}]}"#,
        )?;
        for attr in [
            r#""class":"reserved""#,
            r#""note":"Leave open.""#,
            r#""class":"device_nc""#,
            r#""signal":"analog""#,
            r#""drive":"open_drain""#,
            r#""drive":"open_source""#,
        ] {
            assert!(edited.params.contains(attr), "{}", edited.params);
        }
        assert_eq!(edited.params.matches(r#""drive":"unspecified""#).count(), 2);
        assert!(!edited.params.contains("push_pull"));
        Ok(())
    }

    #[test]
    fn function_limits_cite_the_actual_pin_table_page() -> Result<(), String> {
        let mut state = crate::tests::started("EXR-6")?;
        state.pages.pin_table = 2;
        state.pages.pin_table_last = 3;
        let answer = r#"{"pins":[{"number":"2","name":"RX","page":3,"functions":[{"label":"RX","direction":"input","voltage_max_mv":3300}]}]}"#;
        let edited = edit_params(&state, answer)?;
        state.chunk_rows = edited.seen;
        assert!(
            edited
                .params
                .contains(r#""source":{"page":3,"table":"pin table"}"#)
        );
        assert!(not_on_page(&state, "=== page 2 ===\nTX\n=== page 3 ===\nRX").is_none());
        assert!(not_on_page(&state, "=== page 2 ===\nRX\n=== page 3 ===\nTX").is_some());
        assert!(edit_params(&state, &answer.replace(r#""page":3"#, r#""page":4"#)).is_err());
        assert!(
            edit_params(
                &state,
                r#"{"pins":[{"number":"1","name":"GND","functions":[]}]}"#
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn pinout_edit_emits_nested_v02_schema() -> Result<(), String> {
        let mut state = crate::tests::started("EXR-6")?;
        state.code = "SOT-23-6".into();
        state.terminals = 6;
        state.pages.pin_table = 3;
        state.pin_doc = "pin_1".into();
        let answer =
            r#"{"peripherals":[],"pins":[{"code":"","functions":[],"name":"NC","number":"1"}]}"#;
        let edited = edit_params(&state, answer)?;
        assert!(
            edited
                .params
                .contains(r#""doc":{"clear":true,"new":false}"#),
            "{}",
            edited.params
        );
        assert!(edited.params.contains(r#""header":{"#), "{}", edited.params);
        assert!(
            edited.params.contains(r#""pins":{"upsert":["#),
            "{}",
            edited.params
        );

        let fixed = fix_params(
            &state,
            &[Seen {
                number: "1".into(),
                name: "NC".into(),
                ..Seen::default()
            }],
        );
        assert!(fixed.contains(r#""doc":{"handle":"pin_1"}"#), "{fixed}");
        assert!(fixed.contains(r#""pins":{"upsert":["#), "{fixed}");
        Ok(())
    }

    #[test]
    fn dedup_peripherals_unions_roles_across_chunks_and_rejects_conflicts() -> Result<(), String> {
        let mut state = crate::tests::started("GEN-MCU")?;
        state.code = "QFN-16".into();
        state.terminals = 16;
        state.pages.pin_table = 2;

        // Chunk 1 defines UART0 with RTS and CTS.
        let chunk1 = r#"{
            "peripherals":[{"label":"UART0","kind":"uart","interface":"uart","roles":[
                {"label":"RTS","capacity":1,"signal":"U0RTS","interface_role":"rts"},
                {"label":"CTS","capacity":1,"signal":"U0CTS","interface_role":"cts"}
            ]}],
            "pins":[{"number":"1","name":"P1","type":"I/O","functions":[
                {"label":"U0RTS","direction":"output","signal":"digital","drive":"push_pull","peripheral":"UART0","role":"RTS"}
            ]}]
        }"#;
        let e1 = edit_params(&state, chunk1)?;
        assert!(e1.params.contains(r#""label":"RTS""#));
        assert!(e1.params.contains(r#""label":"CTS""#));
        state.peripherals_pending = e1.pending_peripherals;
        commit_peripherals(&mut state);
        state.chunk = 1;

        // Chunk 2 sends UART0 with RTS (identical repeat) + new RX and TX roles.
        let chunk2 = r#"{
            "peripherals":[{"label":"UART0","kind":"uart","roles":[
                {"label":"RTS","capacity":1,"signal":"U0RTS","interface_role":"rts"},
                {"label":"RX","capacity":1,"signal":"U0RXD","interface_role":"rx"},
                {"label":"TX","capacity":1,"signal":"U0TXD","interface_role":"tx"}
            ]}],
            "pins":[{"number":"2","name":"P2","type":"I/O","functions":[
                {"label":"U0TXD","direction":"output","signal":"digital","drive":"push_pull","peripheral":"UART0","role":"TX"}
            ]}]
        }"#;
        let e2 = edit_params(&state, chunk2)?;
        // Only the NEW roles RX and TX are transmitted; RTS is skipped as already sent.
        assert!(e2.params.contains(r#""label":"RX""#), "{}", e2.params);
        assert!(e2.params.contains(r#""label":"TX""#), "{}", e2.params);
        assert!(!e2.params.contains(r#""label":"RTS""#), "{}", e2.params);
        state.peripherals_pending = e2.pending_peripherals;
        commit_peripherals(&mut state);

        let track = state.peripherals_sent.get("UART0").ok_or("UART0 tracked")?;
        assert_eq!(track.roles.len(), 4, "all 4 unioned roles tracked");

        // Chunk 3 sends conflicting role definition for UART0.RTS -> rejected!
        let chunk3 = r#"{
            "peripherals":[{"label":"UART0","kind":"uart","roles":[
                {"label":"RTS","capacity":2,"signal":"U0RTS"}
            ]}],
            "pins":[{"number":"3","name":"P3","type":"I/O","functions":[
                {"label":"U0RTS","direction":"output","signal":"digital","drive":"push_pull","peripheral":"UART0","role":"RTS"}
            ]}]
        }"#;
        let err = edit_params(&state, chunk3)
            .err()
            .ok_or("expected conflict error")?;
        assert!(err.contains("conflicts"), "{err}");
        Ok(())
    }

    #[test]
    fn diagram_only_pinout_page_is_detected_without_masking_dense_hallucinations()
    -> Result<(), String> {
        let mut state = crate::tests::started("GEN-DRV")?;
        state.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "IN1".into(),
                ..Seen::default()
            },
            Seen {
                number: "2".into(),
                name: "IN2".into(),
                ..Seen::default()
            },
        ];
        // Heading-only diagram page (searchable >= 40 chars, < 320 chars, 0 matching pin names).
        let diagram_text = "=== page 3 ===\n5. Pin Configuration and Functions\nFigure 5-1. Package Top View Diagram\nSee mechanical drawing for dimensions.\n";
        assert!(crate::searchable(diagram_text));
        assert!(is_diagram_only(&state, diagram_text));

        // If even one pin name matches, it is a real text table, NOT diagram-only.
        let partial_text =
            "=== page 3 ===\n5. Pin Configuration and Functions\nPin 1 IN1 Input channel one.\n";
        assert!(!is_diagram_only(&state, partial_text));

        // If the page is dense text (>= 320 non-whitespace chars), 0 matches is a real hallucination.
        let dense_text = format!(
            "=== page 3 ===\n{}",
            "This datasheet page contains a complete table of pin descriptions. ".repeat(10)
        );
        assert!(!is_diagram_only(&state, &dense_text));
        Ok(())
    }

    #[test]
    fn polarity_and_clock_edge_validate_forward_and_flag_ambiguity() -> Result<(), String> {
        let mut state = crate::tests::started("GEN-SR8")?;
        state.code = "SOIC-8".into();
        state.terminals = 8;
        state.pages.pin_table = 2;
        state.pin_doc = "pin_1".into();

        let chunk = r#"{
            "peripherals":[],
            "pins":[
                {"number":"1","name":"CLR","type":"I","polarity":"active_low","note":"Active-low clear","functions":[{"label":"CLR","direction":"input","signal":"digital"}]},
                {"number":"2","name":"SRCLK","type":"I","clock_edge":"rising","functions":[{"label":"SRCLK","direction":"input","signal":"digital"}]},
                {"number":"3","name":"ENABLE","type":"I","note":"Active low enable","functions":[{"label":"ENABLE","direction":"input","signal":"digital"}]},
                {"number":"4","name":"RCLK","type":"I","functions":[{"label":"RCLK","direction":"input","signal":"digital"}]}
            ]
        }"#;
        let edited = edit_params(&state, chunk)?;
        assert!(
            edited.params.contains(r#""polarity":"active_low""#),
            "{}",
            edited.params
        );
        assert!(
            edited.params.contains(r#""clock_edge":"rising""#),
            "{}",
            edited.params
        );
        let flagged_pins: Vec<&str> = edited
            .decoration_notes
            .iter()
            .map(|(p, _)| p.as_str())
            .collect();
        assert_eq!(
            flagged_pins,
            vec!["3", "4"],
            "{:?}",
            edited.decoration_notes
        );

        // Invalid polarity or clock_edge is cleanly refused.
        let bad_pol = r#"{"peripherals":[],"pins":[{"number":"1","name":"CLR","type":"I","polarity":"negative","functions":[{"label":"CLR","direction":"input","signal":"digital"}]}]}"#;
        assert!(edit_params(&state, bad_pol).is_err());
        let bad_edge = r#"{"peripherals":[],"pins":[{"number":"1","name":"CLK","type":"I","clock_edge":"level","functions":[{"label":"CLK","direction":"input","signal":"digital"}]}]}"#;
        assert!(edit_params(&state, bad_edge).is_err());
        Ok(())
    }

    /// Build a generic 51-row / 57-terminal / 277-function / 19-peripheral MCU
    /// pinout dataset matching the scale and mux density of a complex 56-pin QFN
    /// microcontroller, with descriptive non-type-map types so every row enters
    /// the doubt/vote/check/fix pipeline.
    fn large_mux_fixture() -> (Vec<String>, String, String) {
        let peripherals_json = concat!(
            r#"[{"label":"SPI0","kind":"spi","interface":"spi","roles":[{"label":"RX","capacity":1,"signal":"RX","interface_role":"miso"},{"label":"CSN","capacity":1,"signal":"CSN","interface_role":"cs"},{"label":"SCK","capacity":1,"signal":"SCK","interface_role":"sck"},{"label":"TX","capacity":1,"signal":"TX","interface_role":"mosi"}]},"#,
            r#"{"label":"SPI1","kind":"spi","interface":"spi","roles":[{"label":"RX","capacity":1,"signal":"RX","interface_role":"miso"},{"label":"CSN","capacity":1,"signal":"CSN","interface_role":"cs"},{"label":"SCK","capacity":1,"signal":"SCK","interface_role":"sck"},{"label":"TX","capacity":1,"signal":"TX","interface_role":"mosi"}]},"#,
            r#"{"label":"UART0","kind":"uart","interface":"uart","roles":[{"label":"TX","capacity":1,"signal":"TX","interface_role":"tx"},{"label":"RX","capacity":1,"signal":"RX","interface_role":"rx"},{"label":"CTS","capacity":1,"signal":"CTS","interface_role":"cts"},{"label":"RTS","capacity":1,"signal":"RTS","interface_role":"rts"}]},"#,
            r#"{"label":"UART1","kind":"uart","interface":"uart","roles":[{"label":"TX","capacity":1,"signal":"TX","interface_role":"tx"},{"label":"RX","capacity":1,"signal":"RX","interface_role":"rx"},{"label":"CTS","capacity":1,"signal":"CTS","interface_role":"cts"},{"label":"RTS","capacity":1,"signal":"RTS","interface_role":"rts"}]},"#,
            r#"{"label":"I2C0","kind":"i2c","interface":"i2c","roles":[{"label":"SDA","capacity":1,"signal":"SDA","interface_role":"sda"},{"label":"SCL","capacity":1,"signal":"SCL","interface_role":"scl"}]},"#,
            r#"{"label":"I2C1","kind":"i2c","interface":"i2c","roles":[{"label":"SDA","capacity":1,"signal":"SDA","interface_role":"sda"},{"label":"SCL","capacity":1,"signal":"SCL","interface_role":"scl"}]},"#,
            r#"{"label":"PWM0","kind":"pwm","roles":[{"label":"A","capacity":1},{"label":"B","capacity":1}]},"#,
            r#"{"label":"PWM1","kind":"pwm","roles":[{"label":"A","capacity":1},{"label":"B","capacity":1}]},"#,
            r#"{"label":"PWM2","kind":"pwm","roles":[{"label":"A","capacity":1},{"label":"B","capacity":1}]},"#,
            r#"{"label":"PWM3","kind":"pwm","roles":[{"label":"A","capacity":1},{"label":"B","capacity":1}]},"#,
            r#"{"label":"PWM4","kind":"pwm","roles":[{"label":"A","capacity":1},{"label":"B","capacity":1}]},"#,
            r#"{"label":"PWM5","kind":"pwm","roles":[{"label":"A","capacity":1},{"label":"B","capacity":1}]},"#,
            r#"{"label":"PWM6","kind":"pwm","roles":[{"label":"A","capacity":1},{"label":"B","capacity":1}]},"#,
            r#"{"label":"PWM7","kind":"pwm","roles":[{"label":"A","capacity":1},{"label":"B","capacity":1}]},"#,
            r#"{"label":"USB","kind":"usb","interface":"usb2","roles":[{"label":"DP","capacity":1,"signal":"DP","interface_role":"dp"},{"label":"DM","capacity":1,"signal":"DM","interface_role":"dn"}]},"#,
            r#"{"label":"CLOCK","kind":"clock","roles":[{"label":"GPIN0","capacity":1},{"label":"GPIN1","capacity":1},{"label":"GPOUT0","capacity":1},{"label":"GPOUT1","capacity":1}]},"#,
            r#"{"label":"ADC","kind":"adc","roles":[{"label":"CH0","capacity":1},{"label":"CH1","capacity":1},{"label":"CH2","capacity":1},{"label":"CH3","capacity":1}]},"#,
            r#"{"label":"XIP","kind":"spi","roles":[{"label":"SCLK","capacity":1},{"label":"SS","capacity":1},{"label":"SD0","capacity":1},{"label":"SD1","capacity":1},{"label":"SD2","capacity":1},{"label":"SD3","capacity":1}]},"#,
            r#"{"label":"SWD","kind":"debug","roles":[{"label":"SWCLK","capacity":1},{"label":"SWDIO","capacity":1}]}]"#
        );

        let multi_pads: [u32; 8] = [1, 10, 22, 23, 33, 42, 49, 50];
        let single_pads: Vec<u32> = (1..=57).filter(|p| !multi_pads.contains(p)).collect();
        assert_eq!(single_pads.len(), 49);

        let mut rows: Vec<String> = Vec::with_capacity(51);
        let mut page_text = String::from(
            "=== page 12 ===\nGEN-MCU56 PIN DESCRIPTIONS Digital IO (FT) Digital IO Digital IO / Analogue Analogue (XOSC) USB IO Digital In\n",
        );

        // 2 multi-pad power rows (8 pads total, 2 functions).
        rows.push(
            r#"{"number":"1, 10, 22, 33, 42, 49","name":"IOVDD","type":"","class":"electrical","functions":[{"label":"IOVDD","direction":"power_input","signal":"power","drive":"none"}]}"#.into(),
        );
        page_text.push_str("1, 10, 22, 33, 42, 49 IOVDD Digital IO supply\n");
        rows.push(
            r#"{"number":"23, 50","name":"DVDD","type":"","class":"electrical","functions":[{"label":"DVDD","direction":"power_input","signal":"power","drive":"none"}]}"#.into(),
        );
        page_text.push_str("23, 50 DVDD Digital core supply\n");

        let spi_roles = ["RX", "CSN", "SCK", "TX"];
        let uart_roles = ["TX", "RX", "CTS", "RTS"];
        let i2c_roles = ["SDA", "SCL"];
        let clk_roles = ["GPIN0", "GPIN1", "GPOUT0", "GPOUT1"];
        let adc_roles = ["CH0", "CH1", "CH2", "CH3"];
        let xip_roles = ["SCLK", "SS", "SD0", "SD1", "SD2", "SD3"];

        let mut total_fns = 2usize;

        // 30 GPIO rows: first 17 have 8 mux functions, last 13 have 9 mux functions (253 functions).
        for g in 0..30usize {
            let pad = single_pads[g];
            let name = format!("GPIO{g}");
            let pin_type = if g >= 26 {
                "Digital IO / Analogue"
            } else {
                "Digital IO (FT)"
            };
            page_text.push_str(&format!("{pad} {name} {pin_type}\n"));

            let spi_p = if (g / 4) % 2 == 0 { "SPI0" } else { "SPI1" };
            let spi_r = spi_roles[g % 4];
            let uart_p = if (g / 4) % 2 == 0 { "UART0" } else { "UART1" };
            let uart_r = uart_roles[g % 4];
            let i2c_p = if (g / 2) % 2 == 0 { "I2C0" } else { "I2C1" };
            let i2c_r = i2c_roles[g % 2];
            let pwm_p = format!("PWM{}", (g / 2) % 8);
            let pwm_r = if g % 2 == 0 { "A" } else { "B" };
            let clk_r = clk_roles[g % 4];

            let mut fns = vec![
                format!(
                    r#"{{"label":"{spi_p}_{spi_r}","direction":"bidirectional","signal":"digital","drive":"push_pull","peripheral":"{spi_p}","role":"{spi_r}","mux":"F1"}}"#
                ),
                format!(
                    r#"{{"label":"{uart_p}_{uart_r}","direction":"bidirectional","signal":"digital","drive":"push_pull","peripheral":"{uart_p}","role":"{uart_r}","mux":"F2"}}"#
                ),
                format!(
                    r#"{{"label":"{i2c_p}_{i2c_r}","direction":"bidirectional","signal":"digital","drive":"open_drain","peripheral":"{i2c_p}","role":"{i2c_r}","mux":"F3"}}"#
                ),
                format!(
                    r#"{{"label":"{pwm_p}_{pwm_r}","direction":"bidirectional","signal":"digital","drive":"push_pull","peripheral":"{pwm_p}","role":"{pwm_r}","mux":"F4"}}"#
                ),
                format!(
                    r#"{{"label":"SIO_GPIO{g}","direction":"bidirectional","signal":"digital","drive":"push_pull","mux":"F5"}}"#
                ),
                format!(
                    r#"{{"label":"PIO0_GPIO{g}","direction":"bidirectional","signal":"digital","drive":"push_pull","mux":"F6"}}"#
                ),
                format!(
                    r#"{{"label":"PIO1_GPIO{g}","direction":"bidirectional","signal":"digital","drive":"push_pull","mux":"F7"}}"#
                ),
                format!(
                    r#"{{"label":"USB_OVCUR{g}","direction":"input","signal":"digital","drive":"none","mux":"F9"}}"#
                ),
            ];
            if g >= 17 {
                if g >= 26 {
                    let adc_r = adc_roles[g - 26];
                    fns.push(format!(
                        r#"{{"label":"ADC_{adc_r}","direction":"input","signal":"analog","drive":"none","peripheral":"ADC","role":"{adc_r}","mux":"F8"}}"#
                    ));
                } else {
                    fns.push(format!(
                        r#"{{"label":"CLK_{clk_r}_{g}","direction":"bidirectional","signal":"digital","drive":"push_pull","peripheral":"CLOCK","role":"{clk_r}","mux":"F8"}}"#
                    ));
                }
            }
            total_fns += fns.len();
            rows.push(format!(
                r#"{{"number":"{pad}","name":"{name}","type":"{pin_type}","class":"electrical","gpio":{{"port":"GPIO","index":{g}}},"options":{{"pull":["up","down","none"],"speed":["slow","fast"],"initial_level":false,"schmitt":true}},"functions":[{}]}}"#,
                fns.join(",")
            ));
        }

        type DedicatedPin<'a> = (
            &'a str,
            &'a str,
            &'a str,
            Option<(&'a str, &'a str)>,
            Option<&'a str>,
        );
        // Remaining 19 single-pad dedicated rows: 16 with 1 function + 3 with 2 functions (22 functions).
        let dedicated: [DedicatedPin<'_>; 19] = [
            ("XIN", "Analogue (XOSC)", "input", None, None),
            ("XOUT", "Analogue (XOSC)", "passive", None, None),
            ("SWCLK", "Digital In", "input", Some(("SWD", "SWCLK")), None),
            (
                "SWD",
                "Digital IO",
                "bidirectional",
                Some(("SWD", "SWDIO")),
                None,
            ),
            ("RUN", "Digital In (FT)", "input", None, Some("RUN_ALT")),
            (
                "USB_DM",
                "USB IO",
                "bidirectional",
                Some(("USB", "DM")),
                None,
            ),
            (
                "USB_DP",
                "USB IO",
                "bidirectional",
                Some(("USB", "DP")),
                None,
            ),
            ("USB_VDD", "", "power_input", None, None),
            ("ADC_AVDD", "", "power_input", None, None),
            ("VREG_IN", "", "power_input", None, None),
            ("VREG_VOUT", "", "power_output", None, None),
            ("TESTEN", "Digital In", "input", None, None),
            (
                "QSPI_SCLK",
                "Digital IO",
                "output",
                Some(("XIP", "SCLK")),
                None,
            ),
            (
                "QSPI_SS",
                "Digital IO",
                "bidirectional",
                Some(("XIP", "SS")),
                Some("BOOTSEL"),
            ),
            (
                "QSPI_SD0",
                "Digital IO",
                "bidirectional",
                Some(("XIP", "SD0")),
                None,
            ),
            (
                "QSPI_SD1",
                "Digital IO",
                "bidirectional",
                Some(("XIP", "SD1")),
                None,
            ),
            (
                "QSPI_SD2",
                "Digital IO",
                "bidirectional",
                Some(("XIP", "SD2")),
                Some("WP_N"),
            ),
            (
                "QSPI_SD3",
                "Digital IO",
                "bidirectional",
                Some(("XIP", "SD3")),
                None,
            ),
            ("GND", "", "power_input", None, None),
        ];
        for (idx, (name, pin_type, dir, periph, extra_fn)) in dedicated.iter().enumerate() {
            let pad = single_pads[30 + idx];
            let _ = xip_roles;
            page_text.push_str(&format!("{pad} {name} {pin_type}\n"));
            let (sig, drv) = match *dir {
                "power_input" | "power_output" => ("power", "none"),
                "passive" => ("analog", "none"),
                "input" if pin_type.contains("Analogue") => ("analog", "none"),
                "input" => ("digital", "none"),
                _ => ("digital", "push_pull"),
            };
            let p_fields = match periph {
                Some((p, r)) => format!(r#","peripheral":"{p}","role":"{r}""#),
                None => String::new(),
            };
            let mut fns = vec![format!(
                r#"{{"label":"{name}","direction":"{dir}","signal":"{sig}","drive":"{drv}"{p_fields}}}"#
            )];
            if let Some(alt) = extra_fn {
                fns.push(format!(
                    r#"{{"label":"{alt}","direction":"input","signal":"digital","drive":"none"}}"#
                ));
            }
            total_fns += fns.len();
            rows.push(format!(
                r#"{{"number":"{pad}","name":"{name}","type":"{pin_type}","class":"electrical","functions":[{}]}}"#,
                fns.join(",")
            ));
        }

        assert_eq!(rows.len(), 51);
        assert_eq!(total_fns, 277);
        (rows, peripherals_json.to_string(), page_text)
    }

    #[test]
    fn full_mux_table_57_terminals_277_functions_19_peripherals_stays_within_all_wire_limits()
    -> Result<(), String> {
        use sparksmith_generator_sdk::step::wire::{Event, Output, Request};

        let (all_rows, peripherals_json, page_text) = large_mux_fixture();

        // Run BOTH Scenario A (all 51 vote rows agree) and Scenario B (worst-case:
        // ALL 51 rows split -> paginated ShowCard + paginated pin-fix).
        for split_all in [false, true] {
            let mut state = crate::tests::started("GenericCorp GEN-MCU56")?;
            state.open.clear();
            state.code = "QFN-56".into();
            state.terminals = 57;
            state.attempts_pins = 3;
            state.vote_samples = 2;
            state.component_draft = 10;
            state.package_id = 11;
            state.package_revision = 1;
            state.pages.document = "gen-mcu56.pdf".into();
            state.pages.pin_table = 12;
            state.pages.pin_table_last = 12;
            state.pin_text = "blob:pin_text".into();
            state.phase = Phase::Pins;

            let mut blobs: BTreeMap<String, String> = BTreeMap::new();
            blobs.insert(
                "blob:pin_text".into(),
                format!(r#"{{"/text":{}}}"#, json(&page_text)),
            );

            // Track simulated working pinout document (rows + unioned peripherals).
            let mut doc_rows: BTreeMap<String, usize> = BTreeMap::new();
            let mut doc_peripherals: BTreeMap<String, BTreeMap<String, bool>> = BTreeMap::new();

            let mut peak_state = 0usize;
            let mut peak_event = 0usize;
            let mut peak_call_params = 0usize;
            let mut peak_show_card = 0usize;
            let mut peak_envelope = 0usize;
            let mut show_cards_seen = 0usize;
            let mut pin_edits_seen = 0usize;
            let mut vote_batches_seen = 0usize;
            let mut blob_seq = 1u32;

            let mut pending: Vec<Request> = crate::ask(&mut state, "pins", Phase::Pins);
            let mut state_text = json(&state);
            peak_state = peak_state.max(state_text.len());

            let mut steps = 0usize;
            let mut reached_apply = false;

            while !pending.is_empty() && steps < 400 {
                steps += 1;
                let mut next_events: Vec<Event> = Vec::new();
                for req in pending.drain(..) {
                    match &req {
                        Request::Call { params, .. } => {
                            peak_call_params = peak_call_params.max(params.len());
                        }
                        Request::Item { data, .. } => {
                            peak_show_card = peak_show_card.max(data.len());
                        }
                        _ => {}
                    }
                    match req {
                        Request::Record { .. } => {}
                        Request::Model {
                            id,
                            prompt,
                            values,
                            samples,
                            ..
                        } => {
                            if prompt == "pin-table" {
                                #[derive(Deserialize)]
                                #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                                struct Vals {
                                    from: String,
                                    to: String,
                                }
                                let v: Vals = codec::read(values.as_bytes(), limits::EVENT_BYTES)
                                    .map_err(|e| format!("values: {e}"))?;
                                let from: usize = v.from.parse().unwrap_or(1);
                                let to: usize = v.to.parse().unwrap_or(from);
                                let slice: Vec<&str> = all_rows
                                    .iter()
                                    .skip(from.saturating_sub(1))
                                    .take(to.saturating_sub(from).saturating_add(1))
                                    .map(String::as_str)
                                    .collect();
                                let body = format!(
                                    r#"{{"peripherals":{peripherals_json},"pins":[{}]}}"#,
                                    slice.join(",")
                                );
                                let h = format!("blob:ans_{blob_seq}");
                                blob_seq += 1;
                                blobs.insert(h.clone(), format!(r#"{{"":{body}}}"#));
                                // Mirror Engine::drive: each sample carries inline text iff its
                                // JSON-escaped size fits `(EVENT_BYTES - 1024) / samples`, else `""`.
                                let room = limits::EVENT_BYTES - 1024;
                                let answers = if json(&body).len() <= room {
                                    vec![body]
                                } else {
                                    vec![String::new()]
                                };
                                next_events.push(Event::Model {
                                    id,
                                    answers,
                                    handles: vec![h],
                                    refusals: Vec::new(),
                                    usage: Usage::default(),
                                    samples: Vec::new(),
                                });
                            } else if prompt == VOTE_PROMPT {
                                vote_batches_seen += 1;
                                #[derive(Deserialize)]
                                #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                                struct Vals {
                                    numbers: String,
                                }
                                let v: Vals = codec::read(values.as_bytes(), limits::EVENT_BYTES)
                                    .map_err(|e| format!("vote values: {e}"))?;
                                // Match rows whose number appears in `numbers`.
                                let selected: Vec<&str> = all_rows
                                    .iter()
                                    .filter(|r| {
                                        let parsed: Row =
                                            codec::read(r.as_bytes(), limits::EVENT_BYTES)
                                                .ok()
                                                .unwrap_or(Row {
                                                    number: Number::Whole(0),
                                                    name: String::new(),
                                                    code: String::new(),
                                                    functions: Vec::new(),
                                                    class: String::new(),
                                                    page: None,
                                                    gpio: None,
                                                    options: None,
                                                    polarity: None,
                                                    clock_edge: None,
                                                    note: None,
                                                    erratum: None,
                                                    unnamed: false,
                                                });
                                        let num = parsed.number.text();
                                        v.numbers.split(", ").any(|tok| tok == num)
                                            || v.numbers.contains(&num)
                                    })
                                    .map(String::as_str)
                                    .collect();
                                let mut handles = Vec::new();
                                let mut answers = Vec::new();
                                for s_idx in 0..samples {
                                    let sample_rows: Vec<String> = selected
                                        .iter()
                                        .map(|r| {
                                            if split_all && s_idx == 1 {
                                                // Flip first direction on sample 2 to force every row to split.
                                                if r.contains(r#""direction":"bidirectional""#) {
                                                    r.replacen(
                                                        r#""direction":"bidirectional""#,
                                                        r#""direction":"input""#,
                                                        1,
                                                    )
                                                } else if r.contains(r#""direction":"input""#) {
                                                    r.replacen(
                                                        r#""direction":"input""#,
                                                        r#""direction":"output""#,
                                                        1,
                                                    )
                                                } else if r.contains(r#""direction":"power_input""#)
                                                {
                                                    r.replacen(
                                                        r#""direction":"power_input""#,
                                                        r#""direction":"power_output""#,
                                                        1,
                                                    )
                                                } else if r.contains(r#""direction":"output""#) {
                                                    r.replacen(
                                                        r#""direction":"output""#,
                                                        r#""direction":"input""#,
                                                        1,
                                                    )
                                                } else if r.contains(r#""direction":"passive""#) {
                                                    r.replacen(
                                                        r#""direction":"passive""#,
                                                        r#""direction":"input""#,
                                                        1,
                                                    )
                                                } else {
                                                    r.replacen(
                                                        r#""direction":"power_output""#,
                                                        r#""direction":"power_input""#,
                                                        1,
                                                    )
                                                }
                                            } else {
                                                (*r).to_string()
                                            }
                                        })
                                        .collect();
                                    let body = format!(
                                        r#"{{"peripherals":[],"pins":[{}]}}"#,
                                        sample_rows.join(",")
                                    );
                                    let h = format!("blob:vote_{blob_seq}");
                                    blob_seq += 1;
                                    blobs.insert(h.clone(), format!(r#"{{"":{body}}}"#));
                                    handles.push(h);
                                    answers.push(body);
                                }
                                let room = (limits::EVENT_BYTES - 1024) / answers.len().max(1);
                                let inline: Vec<String> = answers
                                    .into_iter()
                                    .map(|a| {
                                        if json(&a).len() <= room {
                                            a
                                        } else {
                                            String::new()
                                        }
                                    })
                                    .collect();
                                next_events.push(Event::Model {
                                    id,
                                    answers: inline,
                                    handles,
                                    refusals: Vec::new(),
                                    usage: Usage::default(),
                                    samples: Vec::new(),
                                });
                            } else {
                                return Err(format!("unexpected prompt {prompt}"));
                            }
                        }
                        Request::Data { id, file, .. } => {
                            let view = blobs
                                .get(&file)
                                .cloned()
                                .ok_or_else(|| format!("missing blob {file}"))?;
                            next_events.push(Event::Reply {
                                id,
                                handle: String::new(),
                                view,
                                refusal: None,
                                revision: None,
                                cut: false,
                            });
                        }
                        Request::Call {
                            id, entry, params, ..
                        } => {
                            if entry == "assist.pinout_edit" {
                                pin_edits_seen += 1;
                                // Parse written pins & peripherals to verify zero lost data.
                                #[derive(Default, Deserialize)]
                                #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                                struct EditHeaderIn {
                                    #[serde(default)]
                                    peripherals: Vec<Peripheral>,
                                }
                                #[derive(Default, Deserialize)]
                                #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                                struct EditPinIn {
                                    row: String,
                                    #[serde(default)]
                                    functions: Vec<Function>,
                                }
                                #[derive(Default, Deserialize)]
                                #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                                struct EditPatchIn {
                                    row: String,
                                }
                                #[derive(Default, Deserialize)]
                                #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                                struct EditPinsIn {
                                    #[serde(default)]
                                    upsert: Vec<EditPinIn>,
                                    #[serde(default)]
                                    add_functions: Vec<EditPatchIn>,
                                }
                                #[derive(Default, Deserialize)]
                                #[serde(crate = "sparksmith_generator_sdk::step::serde")]
                                struct EditIn {
                                    #[serde(default)]
                                    header: EditHeaderIn,
                                    #[serde(default)]
                                    pins: EditPinsIn,
                                }
                                let parsed: EditIn =
                                    codec::read(params.as_bytes(), limits::TEXT_BYTES)
                                        .map_err(|e| format!("pinout_edit parse: {e}"))?;
                                for p in parsed.header.peripherals {
                                    let entry = doc_peripherals.entry(p.label).or_default();
                                    for r in p.roles {
                                        entry.insert(r.label, true);
                                    }
                                }
                                for pin in parsed.pins.upsert {
                                    doc_rows.insert(pin.row, pin.functions.len());
                                }
                                for add in parsed.pins.add_functions {
                                    *doc_rows.entry(add.row).or_insert(0) += 1;
                                }
                                next_events.push(Event::Reply {
                                    id,
                                    handle: "pin_doc_1".into(),
                                    view: format!(
                                        r#"{{"/handle":"pin_doc_1","/summary/variants/0/numbered":{}}}"#,
                                        doc_rows.len()
                                    ),
                                    refusal: None,
                                    revision: Some(1),
                                    cut: false,
                                });
                            } else if entry == "library.compare_pins" {
                                next_events.push(Event::Reply {
                                    id,
                                    handle: String::new(),
                                    view: r#"{"/duplicated":[],"/missing":[],"/ok":true,"/terminals":57,"/words":["57 terminals matched"]}"#.into(),
                                    refusal: None,
                                    revision: Some(1),
                                    cut: false,
                                });
                            } else if entry == "library.draft_closure" {
                                next_events.push(Event::Reply {
                                    id,
                                    handle: String::new(),
                                    view: r#"{"/outcome/ids":[10,11],"/outcome/kept":[]}"#.into(),
                                    refusal: None,
                                    revision: Some(1),
                                    cut: false,
                                });
                            } else if entry == "assist.pinout_preview" {
                                next_events.push(Event::Reply {
                                    id,
                                    handle: String::new(),
                                    view: r#"{"/findings":[]}"#.into(),
                                    refusal: None,
                                    revision: Some(1),
                                    cut: false,
                                });
                            } else if entry == "assist.pinout_apply" {
                                reached_apply = true;
                                break;
                            } else {
                                return Err(format!("unexpected call {entry}"));
                            }
                        }
                        Request::Item { id, layout, .. } => {
                            assert_eq!(layout, PINS_LAYOUT);
                            show_cards_seen += 1;
                            next_events.push(Event::Answer {
                                id,
                                action: "apply".into(),
                                values: r#"{"cells":[]}"#.into(),
                                actor: "person".into(),
                            });
                        }
                        other => return Err(format!("unexpected request {other:?}")),
                    }
                }
                if reached_apply {
                    break;
                }
                for ev in next_events {
                    let ev_bytes = json(&ev).len();
                    peak_event = peak_event.max(ev_bytes);
                    assert!(
                        ev_bytes <= limits::EVENT_BYTES,
                        "event exceeded EVENT_BYTES: {ev_bytes} > {}",
                        limits::EVENT_BYTES
                    );
                    let cur_state: State = codec::read(state_text.as_bytes(), limits::STATE_BYTES)
                        .map_err(|e| format!("state decode: {e}"))?;
                    let (next_state, requests) = crate::step(Some(cur_state), ev)?;
                    let output = Output {
                        state: json(&next_state),
                        requests,
                    };
                    output.check().map_err(|p| {
                        format!(
                            "wire check failed (split_all={split_all}, step={steps}): {}",
                            p.message
                        )
                    })?;
                    let env_bytes = json(&output).len();
                    peak_envelope = peak_envelope.max(env_bytes);
                    peak_state = peak_state.max(output.state.len());
                    state_text = output.state;
                    pending.extend(output.requests);
                }
            }

            assert!(
                reached_apply,
                "did not reach assist.pinout_apply (split_all={split_all}, steps={steps})"
            );
            assert_eq!(doc_rows.len(), 51, "all 51 pin rows must survive");
            let total_written_fns: usize = doc_rows.values().sum();
            assert_eq!(
                total_written_fns, 277,
                "all 277 functions must survive (split_all={split_all})"
            );
            assert_eq!(
                doc_peripherals.len(),
                19,
                "all 19 peripherals must survive (split_all={split_all})"
            );
            assert!(
                vote_batches_seen >= 2,
                "51 non-type-map rows must run across multiple chunked pin-vote batches (saw {vote_batches_seen})"
            );
            if split_all {
                assert!(
                    show_cards_seen >= 2,
                    "51 split rows must paginate across ShowCards within TEXT_BYTES (saw {show_cards_seen})"
                );
            }
            assert!(peak_state <= limits::STATE_BYTES);
            assert!(peak_event <= limits::EVENT_BYTES);
            assert!(peak_call_params <= limits::TEXT_BYTES);
            assert!(peak_show_card <= limits::TEXT_BYTES);
            assert!(peak_envelope <= sparksmith_generator_sdk::abi::v1::limits::REQUEST_BYTES);
            eprintln!(
                "RP2040-SCALE METRICS (split_all={split_all}): peak_state={peak_state}/{} peak_event={peak_event}/{} peak_call_params={peak_call_params}/{} peak_show_card={peak_show_card}/{} peak_envelope={peak_envelope}/{} vote_batches={vote_batches_seen} pin_edits={pin_edits_seen} show_cards={show_cards_seen}",
                limits::STATE_BYTES,
                limits::EVENT_BYTES,
                limits::TEXT_BYTES,
                limits::TEXT_BYTES,
                sparksmith_generator_sdk::abi::v1::limits::REQUEST_BYTES
            );
        }
        Ok(())
    }

    #[test]
    fn electrical_citations_and_current_kind_roundtrip_validate_and_detect_conflicts()
    -> Result<(), String> {
        let mut state = crate::tests::started("GEN-FLASH")?;
        state.code = "SOIC-8".into();
        state.terminals = 8;
        state.pages.pin_table = 11;
        state.pin_doc = "pin_1".into();

        // 1. Valid function with all 4 electrical citation fields, including case/whitespace
        //    normalization and empty condition filtering.
        let answer = r#"{
            "pins": [{
                "number": "1",
                "name": "IO0",
                "functions": [{
                    "label": "IO0",
                    "direction": "bidirectional",
                    "signal": "digital",
                    "drive": "push_pull",
                    "voltage_min_mv": 2700,
                    "voltage_max_mv": 3600,
                    "current_max_ua": 12000,
                    "current_kind": " Capability ",
                    "max_rate_khz": 133000,
                    "min_edge_ps": 1500,
                    "electrical_source": { "page": 27, "table": " Table 6-2 " },
                    "electrical_conditions": [" VCC = 3.0–3.6 V ", "", "  ", "CL = 30 pF"],
                    "electrical_facts": [
                        {
                            "parameter": " max_rate ",
                            "value": " 133 MHz ",
                            "page": 27,
                            "location": " Table 6-2 ",
                            "quote": "Fast Read\n133 MHz",
                            "conditions": ["VCC = 3.0–3.6 V", "  "]
                        },
                        {
                            "parameter": "max_rate",
                            "value": "104 MHz",
                            "page": 27,
                            "location": "Table 6-2",
                            "conditions": ["VCC = 2.7–3.0 V"]
                        }
                    ]
                }]
            }]
        }"#;
        let edited = edit_params(&state, answer)?;
        for expected in [
            r#""current_kind":"capability""#,
            r#""electrical_source":{"page":27,"table":"Table 6-2"}"#,
            r#""electrical_conditions":["VCC = 3.0–3.6 V","CL = 30 pF"]"#,
            r#""parameter":"max_rate""#,
            r#""value":"133 MHz""#,
            r#""quote":"Fast Read 133 MHz""#,
            r#""value":"104 MHz""#,
            r#""source":{"page":11,"table":"pin table"}"#,
        ] {
            assert!(
                edited.params.contains(expected),
                "missing {expected} in {}",
                edited.params
            );
        }

        // 2. Round-trip through Seen serialization & person direction correction (`fix_params`).
        let saved = json(&edited.seen);
        state.split =
            codec::read(saved.as_bytes(), limits::EVENT_BYTES).map_err(|e| format!("{e}"))?;
        let _ = answered(
            &mut state,
            "apply",
            r#"{"cells":[{"row":"1","column":"direction","value":"output"}]}"#,
        );
        for expected in [
            r#""current_kind":"capability""#,
            r#""electrical_source":{"page":27,"table":"Table 6-2"}"#,
            r#""electrical_conditions":["VCC = 3.0–3.6 V","CL = 30 pF"]"#,
            r#""value":"133 MHz""#,
            r#""value":"104 MHz""#,
        ] {
            assert!(
                state.pin_edit.contains(expected),
                "fix_params lost {expected} in {}",
                state.pin_edit
            );
        }

        // 3. Empty electrical_source drops cleanly to None (zero extra JSON keys), and rows
        //    without electrical citations omit all 4 keys completely.
        let empty_src = r#"{
            "pins": [{
                "number": "2",
                "name": "GND",
                "functions": [{
                    "label": "GND",
                    "direction": "power_input",
                    "signal": "power",
                    "current_kind": "  ",
                    "electrical_source": { "table": "   " },
                    "electrical_conditions": ["  "]
                }]
            }]
        }"#;
        let clean = edit_params(&state, empty_src)?;
        for omitted in [
            "current_kind",
            "electrical_source",
            "electrical_conditions",
            "electrical_facts",
        ] {
            assert!(
                !clean.params.contains(omitted),
                "empty {omitted} should be omitted in {}",
                clean.params
            );
        }

        // 4. Validation rejects invalid current_kind and empty electrical_facts.parameter.
        let bad_kind = answer.replace(" Capability ", "maximum");
        let err_kind = edit_params(&state, &bad_kind)
            .err()
            .ok_or("expected invalid current_kind error")?;
        assert!(err_kind.contains("current_kind"), "{err_kind}");

        let bad_fact = r#"{
            "pins": [{
                "number": "1",
                "name": "IO0",
                "functions": [{
                    "label": "IO0",
                    "direction": "input",
                    "signal": "digital",
                    "electrical_facts": [{ "parameter": "   ", "value": "3.3 V" }]
                }]
            }]
        }"#;
        let err_fact = edit_params(&state, bad_fact)
            .err()
            .ok_or("expected empty parameter error")?;
        assert!(err_fact.contains("parameter"), "{err_fact}");

        // 5. conflicting_electrical flags current_kind disagreements on direction votes.
        let mut vote_state = crate::tests::started("GEN-FLASH")?;
        vote_state.vote_samples = 2;
        vote_state.doubt = edited.seen;
        let sample_conflict = answer.replace(" Capability ", "limit");
        let _ = voted(
            &mut vote_state,
            &[answer.into(), sample_conflict],
            &[],
            Usage::default(),
            &[],
        );
        assert!(
            vote_state
                .review_notes
                .iter()
                .any(|n| n.code == "pin.electrical_conflict" && n.pin.as_deref() == Some("1")),
            "expected pin.electrical_conflict for current_kind mismatch: {:?}",
            vote_state.review_notes
        );

        Ok(())
    }

    #[test]
    fn grouped_row_vote_expands_member_keys_and_check_data_uses_row_page() -> Result<(), String> {
        // 1. Grouped power rows ("1, 10, 22, 33, 42, 49" and "23, 50") printed on page 591
        //    of a pin table starting on page 589; both vote samples return one object per
        //    individual pin -> every member matches, so BOTH rows agree and zero rows split!
        let mut state = crate::tests::started("GEN-MCU56")?;
        state.code = "QFN-56".into();
        state.terminals = 57;
        state.pages.document = "mcu56.pdf".into();
        state.pages.pin_table = 589;
        state.pages.pin_table_last = 591;
        state.vote_samples = 2;

        let extracted = r#"{
            "pins": [
                {
                    "number": "1, 10, 22, 33, 42, 49",
                    "name": "IOVDD",
                    "page": 591,
                    "type": "",
                    "note": "IO supply domain; decouple each pin.",
                    "functions": [{"label": "IOVDD", "direction": "power_input", "signal": "power", "drive": "none"}]
                },
                {
                    "number": "23, 50",
                    "name": "DVDD",
                    "page": 591,
                    "type": "",
                    "functions": [{"label": "DVDD", "direction": "power_input", "signal": "power", "drive": "none"}]
                }
            ]
        }"#;
        let edited = edit_params(&state, extracted)?;
        assert!(
            edited
                .params
                .contains(r#""note":"IO supply domain; decouple each pin.""#),
            "{}",
            edited.params
        );

        let individual_sample = r#"{
            "pins": [
                {"number": "1", "name": "IOVDD", "page": 591, "functions": [{"label": "IOVDD", "direction": "power_input", "signal": "power"}]},
                {"number": "10", "name": "IOVDD", "page": 591, "functions": [{"label": "IOVDD", "direction": "power_input", "signal": "power"}]},
                {"number": "22", "name": "IOVDD", "page": 591, "functions": [{"label": "IOVDD", "direction": "power_input", "signal": "power"}]},
                {"number": "33", "name": "IOVDD", "page": 591, "functions": [{"label": "IOVDD", "direction": "power_input", "signal": "power"}]},
                {"number": "42", "name": "IOVDD", "page": 591, "functions": [{"label": "IOVDD", "direction": "power_input", "signal": "power"}]},
                {"number": "49", "name": "IOVDD", "page": 591, "functions": [{"label": "IOVDD", "direction": "power_input", "signal": "power"}]},
                {"number": "23", "name": "DVDD", "page": 591, "functions": [{"label": "DVDD", "direction": "power_input", "signal": "power"}]},
                {"number": "50", "name": "DVDD", "page": 591, "functions": [{"label": "DVDD", "direction": "power_input", "signal": "power"}]}
            ]
        }"#;

        state.doubt = edited.seen.clone();
        let _ = voted(
            &mut state,
            &[individual_sample.into(), individual_sample.into()],
            &[],
            Usage::default(),
            &[],
        );
        assert!(
            state.split.is_empty(),
            "all grouped-row members agreed across both samples, expected 0 splits: {:?}",
            state.split
        );

        // 2. When a member is missing (pin 49 omitted on IOVDD) OR conflicts (pin 50
        //    changes to power_output on DVDD), both rows MUST split, never falsely agree,
        //    and `check_data` MUST cite page 591 (the row's actual page), NOT page 589!
        let sample_with_disagreement = r#"{
            "pins": [
                {"number": "1", "name": "IOVDD", "page": 591, "functions": [{"label": "IOVDD", "direction": "power_input", "signal": "power"}]},
                {"number": "10", "name": "IOVDD", "page": 591, "functions": [{"label": "IOVDD", "direction": "power_input", "signal": "power"}]},
                {"number": "22", "name": "IOVDD", "page": 591, "functions": [{"label": "IOVDD", "direction": "power_input", "signal": "power"}]},
                {"number": "33", "name": "IOVDD", "page": 591, "functions": [{"label": "IOVDD", "direction": "power_input", "signal": "power"}]},
                {"number": "42", "name": "IOVDD", "page": 591, "functions": [{"label": "IOVDD", "direction": "power_input", "signal": "power"}]},
                {"number": "23", "name": "DVDD", "page": 591, "functions": [{"label": "DVDD", "direction": "power_input", "signal": "power"}]},
                {"number": "50", "name": "DVDD", "page": 591, "functions": [{"label": "DVDD", "direction": "power_output", "signal": "power"}]}
            ]
        }"#;
        let mut split_state = crate::tests::started("GEN-MCU56")?;
        split_state.code = "QFN-56".into();
        split_state.terminals = 57;
        split_state.pages.document = "mcu56.pdf".into();
        split_state.pages.pin_table = 589;
        split_state.pages.pin_table_last = 591;
        split_state.vote_samples = 2;
        split_state.doubt = edited.seen.clone();
        let _ = voted(
            &mut split_state,
            &[individual_sample.into(), sample_with_disagreement.into()],
            &[],
            Usage::default(),
            &[],
        );
        assert_eq!(split_state.split.len(), 2);
        assert!(
            split_state.said[0].contains("missing 49"),
            "IOVDD summary should name missing member 49: {}",
            split_state.said[0]
        );
        assert!(
            split_state.said[1].contains("50: power_output"),
            "DVDD summary should name conflicting member 50: {}",
            split_state.said[1]
        );

        // Add a row with page=Some(0) to verify fallback to pin_table (589) only when page==0.
        let mut zero_page_row = edited.seen[1].clone();
        zero_page_row.number = "44".into();
        zero_page_row.name = "VREG_VIN".into();
        zero_page_row.page = Some(0);
        split_state.split.push(zero_page_row);
        split_state.said.push("power_input / input".into());

        let card = check_data(&split_state);
        assert!(
            card.contains(r#""page":591,"quote":"IOVDD""#),
            "IOVDD detail must cite row page 591: {card}"
        );
        assert!(
            card.contains(r#""page":591,"quote":"DVDD""#),
            "DVDD detail must cite row page 591: {card}"
        );
        assert!(
            card.contains(r#""page":589,"quote":"VREG_VIN""#),
            "page=0 row must fall back to pin_table page 589: {card}"
        );

        // 3. Blob-backed check hydration (`check_vote_loaded` -> `check_orig_loaded`)
        //    preserves grouped-row sample summaries AND pin notes into `fix_params`.
        let mut blob_state = crate::tests::started("GEN-MCU56")?;
        blob_state.code = "QFN-56".into();
        blob_state.pin_doc = "pin_1".into();
        blob_state.pages.document = "mcu56.pdf".into();
        blob_state.pages.pin_table = 589;
        blob_state.pages.pin_table_last = 591;
        blob_state.split_batches.push(SplitBatch {
            handle: "blob:orig".into(),
            vote_handles: vec!["blob:v1".into(), "blob:v2".into()],
            numbers: vec!["1, 10, 22, 33, 42, 49".into()],
        });
        let _ = start_check_batch(&mut blob_state);
        let _ = check_vote_loaded(
            &mut blob_state,
            &format!(r#"{{"":{individual_sample}}}"#),
            false,
        );
        let _ = check_vote_loaded(
            &mut blob_state,
            &format!(r#"{{"":{sample_with_disagreement}}}"#),
            false,
        );
        let _ = check_orig_loaded(&mut blob_state, &format!(r#"{{"":{extracted}}}"#), false);
        assert_eq!(blob_state.split.len(), 1);
        assert_eq!(
            blob_state.split[0].note.as_deref(),
            Some("IO supply domain; decouple each pin.")
        );
        assert!(
            blob_state.said[0].contains("missing 49")
                && !blob_state.said[0].contains("nothing / nothing"),
            "blob-hydrated grouped row summary: {}",
            blob_state.said[0]
        );
        let _ = answered(&mut blob_state, "apply", r#"{"cells":[]}"#);
        assert!(
            blob_state
                .pin_edit
                .contains(r#""note":"IO supply domain; decouple each pin.""#),
            "fix_params must preserve pin note: {}",
            blob_state.pin_edit
        );
        Ok(())
    }

    #[test]
    fn d3_agent_cannot_override_refused_pin_directions() -> Result<(), String> {
        let mut pin_state = crate::tests::started("Bosch BMI270")?;
        pin_state.pages.document = "bmi270.pdf".into();
        pin_state.pages.pin_table = 135;
        pin_state.split = vec![Seen {
            number: "2".into(),
            name: "SDX".into(),
            code: String::new(),
            directions: vec!["bidirectional".into()],
            labels: vec!["Aux SDA".into()],
            codes: Vec::new(),
            functions: vec![Function {
                label: "Aux SDA".into(),
                direction: "bidirectional".into(),
                code: String::new(),
                page: 135,
                signal: String::new(),
                drive: String::new(),
                peripheral: String::new(),
                role: String::new(),
                mux: String::new(),
                mux_table: String::new(),
                output_enable: None,
                voltage_min_mv: None,
                voltage_max_mv: None,
                current_max_ua: None,
                current_kind: None,
                max_rate_khz: None,
                min_edge_ps: None,
                electrical_source: None,
                electrical_conditions: Vec::new(),
                electrical_facts: Vec::new(),
                erratum: None,
            }],
            page: Some(135),
            ..Default::default()
        }];
        pin_state.open.clear();
        pin_state.open.push(crate::Open {
            id: 33,
            what: "pin-check".into(),
            sheet: 0,
        });
        let (after_agent_pins, pin_reqs) = crate::step(
            Some(pin_state),
            sparksmith_generator_sdk::step::wire::Event::Answer {
                id: 33,
                action: "apply".into(),
                values: r#"{"cells":[]}"#.into(),
                actor: "agent".into(),
            },
        )?;
        assert!(
            !pin_reqs.iter().any(|r| matches!(r, Request::Record { .. })),
            "agent override of refused pin directions must never record a decision: {pin_reqs:?}"
        );
        assert!(
            pin_reqs
                .iter()
                .any(|r| matches!(r, Request::Item { layout, .. } if layout == "pins")),
            "agent override must re-open pins check item: {pin_reqs:?}"
        );
        assert!(
            after_agent_pins.note.to_ascii_lowercase().contains("agent"),
            "refusal note should explain agent cannot override pin directions: {}",
            after_agent_pins.note
        );
        Ok(())
    }

    #[test]
    fn b5_exposed_pad_verified_against_package_page_while_regular_pins_stay_strict()
    -> Result<(), String> {
        let mut state = crate::tests::started("Winbond W25Q128JVPIQ")?;
        state.pages.document = "w25q128.pdf".into();
        state.pages.pin_table = 6;
        state.pages.pin_table_last = 6;
        state.pages.drawing = 70;
        state.terminals = 9;
        state.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "/CS".into(),
                code: "I".into(),
                page: Some(6),
                ..Default::default()
            },
            Seen {
                number: "EP".into(),
                name: "EP".into(),
                code: String::new(),
                page: Some(70),
                ..Default::default()
            },
        ];
        // Page 6 has only pins 1..8, while page 70 (drawing/package page) describes the metal pad / EP.
        let combined = "=== page 6 ===\n1 /CS I Chip Select\n=== page 70 ===\nSection 10.3 WSON-8 Package Outline\nThe metal pad area (EP) on the bottom center of the package is not connected to any internal electrical signals.\n";
        assert_eq!(
            not_on_page(&state, combined),
            None,
            "EP on package drawing page 70 should pass"
        );

        // Negative control: a fake non-EP pin printed ONLY on package page 70 must still be refused!
        state.chunk_rows[1] = Seen {
            number: "2".into(),
            name: "SECTION".into(),
            code: String::new(),
            page: Some(70),
            ..Default::default()
        };
        assert!(
            not_on_page(&state, combined).is_some(),
            "regular non-EP pin printed only on package page must still be refused"
        );

        // Also test edit_params page-range check: EP citing package drawing page 70 passes,
        // while a non-EP pin citing package drawing page 70 is rejected!
        let ep_json = r#"{"pins":[{"number":"EP","name":"EP","type":"","page":70,"functions":[{"label":"EP","direction":"passive"}]}]}"#;
        assert!(
            edit_params(&state, ep_json).is_ok(),
            "EP row citing package drawing page 70 must pass edit_params"
        );
        let non_ep_json = r#"{"pins":[{"number":"2","name":"DO","type":"I/O","page":70,"functions":[{"label":"DO","direction":"bidirectional"}]}]}"#;
        assert!(
            edit_params(&state, non_ep_json).is_err(),
            "non-EP row citing package drawing page 70 must be rejected by edit_params"
        );
        Ok(())
    }

    #[test]
    fn b8_two_terminal_diode_polarity_and_bidirectional_passive_with_negative_controls()
    -> Result<(), String> {
        let bourns_p3 = "=== page 3 ===\nSMAJ Transient Voltage Suppressor Diode Series\nPhysical Specifications\nCase Molded plastic per UL Class 94V-0\nPolarity Cathode band indicates unidirectional device\nNo cathode band indicates bidirectional device\n";

        // 1. Unidirectional diode (SMAJ6.0A): Cathode / Anode accepted from explicit cathode band text.
        let mut uni = crate::tests::started("Bourns SMAJ6.0A")?;
        uni.pages.document = "smaj.pdf".into();
        uni.pages.pin_table = 3;
        uni.terminals = 2;
        uni.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "Cathode".into(),
                code: String::new(),
                directions: vec!["passive".into()],
                labels: vec!["Cathode".into()],
                page: Some(3),
                ..Default::default()
            },
            Seen {
                number: "2".into(),
                name: "Anode".into(),
                code: String::new(),
                directions: vec!["passive".into()],
                labels: vec!["Anode".into()],
                page: Some(3),
                ..Default::default()
            },
        ];
        assert_eq!(
            not_on_page(&uni, bourns_p3),
            None,
            "2-terminal diode with explicit 'Cathode band' should accept Cathode/Anode"
        );

        // 2. Bidirectional TVS (SMAJ24CA): unnamed passive terminals 1 & 2 accepted from explicit bidirectional text.
        let mut bi = crate::tests::started("Bourns SMAJ24CA")?;
        bi.pages.document = "smaj.pdf".into();
        bi.pages.pin_table = 3;
        bi.terminals = 2;
        bi.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "1".into(),
                code: String::new(),
                directions: vec!["passive".into()],
                labels: vec!["1".into()],
                page: Some(3),
                ..Default::default()
            },
            Seen {
                number: "2".into(),
                name: "2".into(),
                code: String::new(),
                directions: vec!["passive".into()],
                labels: vec!["2".into()],
                page: Some(3),
                ..Default::default()
            },
        ];
        assert_eq!(
            not_on_page(&bi, bourns_p3),
            None,
            "2-terminal bidirectional TVS with explicit 'bidirectional' text should accept passive 1/2"
        );

        // 3. Negative control: 2-terminal page with NO polarity or bidirectional evidence MUST refuse.
        let blank_p3 =
            "=== page 3 ===\nPackage Outline Dimensions\nA 3.99 - 4.50 mm\nB 2.54 - 2.79 mm\n";
        assert!(
            not_on_page(&uni, blank_p3).is_some(),
            "2-terminal diode without polarity evidence must fail closed"
        );
        assert!(
            not_on_page(&bi, blank_p3).is_some(),
            "2-terminal passive without bidirectional evidence must fail closed"
        );

        // 4. Negative control: 3-terminal part MUST still refuse even when page mentions cathode band.
        uni.terminals = 3;
        assert!(
            not_on_page(&uni, bourns_p3).is_some(),
            "3-terminal part must never use 2-terminal diode fallback"
        );
        Ok(())
    }

    #[test]
    fn b3_footnotes_overbars_and_shared_label_signs() -> Result<(), String> {
        // 1. Footnote stripping: VDD(1), NC(2), PC14-OSC32_IN(5), PC13-TAMPER-\nRTC(5), VDD¹
        let mut st = crate::tests::started("STMicroelectronics STM32F103C8T6")?;
        st.pages.document = "stm32.pdf".into();
        st.pages.pin_table = 28;
        st.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "VDD".into(),
                page: Some(28),
                ..Default::default()
            },
            Seen {
                number: "2".into(),
                name: "PC13-TAMPER-RTC".into(),
                page: Some(28),
                ..Default::default()
            },
            Seen {
                number: "3".into(),
                name: "PC14-OSC32_IN".into(),
                page: Some(28),
                ..Default::default()
            },
            Seen {
                number: "4".into(),
                name: "NC".into(),
                page: Some(28),
                ..Default::default()
            },
            Seen {
                number: "5".into(),
                name: "VREF".into(),
                page: Some(28),
                ..Default::default()
            },
        ];
        let fn_page = "=== page 28 ===\n1 VDD(1) P Supply\n2 PC13-TAMPER-\nRTC(5) I/O Tamper\n3 PC14-OSC32_IN(5) I/O Osc\n4 NC(2) - Not connected\n5 VREF\u{00B9} P Ref\n6 VIN1 I Input\n7 VDDA P Analog\n";
        assert_eq!(
            not_on_page(&st, fn_page),
            None,
            "footnote-stripped names must match"
        );

        // Strict negative controls: VIN must NEVER match VIN1, VDD must NEVER match VDDA, VDD(2) != VDD(1).
        st.chunk_rows = vec![Seen {
            number: "6".into(),
            name: "VIN".into(),
            page: Some(28),
            ..Default::default()
        }];
        assert!(
            not_on_page(&st, fn_page).is_some(),
            "VIN must NEVER match VIN1"
        );
        let vdda_only = "=== page 28 ===\n1 VDDA P Analog supply\n";
        st.chunk_rows = vec![Seen {
            number: "1".into(),
            name: "VDD".into(),
            page: Some(28),
            ..Default::default()
        }];
        assert!(
            not_on_page(&st, vdda_only).is_some(),
            "VDD must NEVER match VDDA"
        );

        // 2. Overbars: A4988 spaced macron `¯R¯ ¯E¯ ¯S¯ ¯E¯ ¯T¯` & SN74HC165DR distinct ~{Q}H vs QH
        let a4988_page = "=== page 18 ===\n \u{00AF}R\u{00AF}  \u{00AF}E\u{00AF}  \u{00AF}S\u{00AF}  \u{00AF}E\u{00AF}  \u{00AF}T\u{00AF}  12 Logic input\n \u{00AF}S\u{00AF}  \u{00AF}L\u{00AF}  \u{00AF}E\u{00AF}  \u{00AF}E\u{00AF}  \u{00AF}P\u{00AF}  14 Logic input\n";
        st.pages.pin_table = 18;
        st.chunk_rows = vec![
            Seen {
                number: "12".into(),
                name: "~{RESET}".into(),
                page: Some(18),
                ..Default::default()
            },
            Seen {
                number: "14".into(),
                name: "/SLEEP".into(),
                page: Some(18),
                ..Default::default()
            },
        ];
        assert_eq!(
            not_on_page(&st, a4988_page),
            None,
            "overbarred A4988 RESET/SLEEP must match"
        );

        let hc165_page = "=== page 3 ===\n1 SH/LD I Shift or load\n7 QH O Complementary Serial Output\n9 QH O Serial Output\n";
        st.pages.pin_table = 3;
        st.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "SH/~{LD}".into(),
                page: Some(3),
                ..Default::default()
            },
            Seen {
                number: "7".into(),
                name: "~{Q}H".into(),
                polarity: Some("active_low".into()),
                page: Some(3),
                ..Default::default()
            },
            Seen {
                number: "9".into(),
                name: "QH".into(),
                page: Some(3),
                ..Default::default()
            },
        ];
        assert_eq!(
            not_on_page(&st, hc165_page),
            None,
            "SN74HC165DR ~{{Q}}H, QH, SH/~{{LD}} must all match distinctly"
        );
        assert_ne!(
            st.chunk_rows[1].name, st.chunk_rows[2].name,
            "pin 7 and pin 9 must keep distinct stored names"
        );

        // 3. Shared-label signs: LM393 "Inputs A" with - and + marks
        let lm393_page = "=== page 1 ===\nPin 1 Output A\n2 - Inputs A\n3 + Inputs A\n4 GND\n";
        st.pages.pin_table = 1;
        st.chunk_rows = vec![
            Seen {
                number: "2".into(),
                name: "Inputs A-".into(),
                page: Some(1),
                ..Default::default()
            },
            Seen {
                number: "3".into(),
                name: "Inputs A+".into(),
                page: Some(1),
                ..Default::default()
            },
        ];
        assert_eq!(
            not_on_page(&st, lm393_page),
            None,
            "shared-label signed Inputs A-/A+ must match"
        );
        st.chunk_rows = vec![
            Seen {
                number: "2".into(),
                name: "INA-".into(),
                page: Some(1),
                ..Default::default()
            },
            Seen {
                number: "3".into(),
                name: "INA+".into(),
                page: Some(1),
                ..Default::default()
            },
        ];
        assert_eq!(
            not_on_page(&st, lm393_page),
            None,
            "shorthand INA-/INA+ for Inputs A with -/+ must match"
        );
        // Negative controls for shared-label signs:
        st.chunk_rows = vec![Seen {
            number: "2".into(),
            name: "Inputs C+".into(),
            page: Some(1),
            ..Default::default()
        }];
        assert!(
            not_on_page(&st, lm393_page).is_some(),
            "unprinted channel Inputs C+ must be refused"
        );
        let no_sign_page = "=== page 1 ===\n2 Inputs A\n3 Inputs A\n";
        st.chunk_rows = vec![Seen {
            number: "2".into(),
            name: "Inputs A+".into(),
            page: Some(1),
            ..Default::default()
        }];
        assert!(
            not_on_page(&st, no_sign_page).is_some(),
            "signed pin without + on page must be refused"
        );
        Ok(())
    }

    #[test]
    fn b6_cited_erratum_overrides_misprinted_io_type_and_refuses_unverified_override()
    -> Result<(), String> {
        let mut st = crate::tests::started("TI LM555CN/NOPB")?;
        st.code = "PDIP-8".into();
        st.terminals = 8;
        st.pages.document = "lm555.pdf".into();
        st.pages.pin_table = 3;
        st.sheets = vec![crate::Sheet {
            title: "lm555.pdf".into(),
            pages: 20,
        }];
        st.type_map
            .insert("O".into(), vec!["output".into(), "power_output".into()]);
        st.type_map.insert(
            "I".into(),
            vec!["input".into(), "power_input".into(), "passive".into()],
        );
        st.pin_doc = "pin_1".into();

        // Negative control 1: overriding printed O -> power_input WITHOUT erratum MUST be refused!
        let no_erratum = r#"{
            "peripherals":[],
            "pins":[
                {"number":"1","name":"GND","type":"O","page":3,"functions":[{"label":"GND","direction":"power_input","signal":"power"}]}
            ]
        }"#;
        assert!(
            edit_params(&st, no_erratum).is_err(),
            "contradicting printed type O without erratum must be refused"
        );

        // Positive case: GND printed as O on p. 3, corrected to power_input with erratum citing p. 1 quote.
        let with_erratum = r#"{
            "peripherals":[],
            "pins":[
                {
                    "number":"1","name":"GND","type":"O","page":3,
                    "erratum":{"reason":"Datasheet table misprints GND as O; p. 1 confirms ground reference","support_page":1,"quote":"Ground reference voltage"},
                    "functions":[{"label":"GND","direction":"power_input","signal":"power"}]
                }
            ]
        }"#;
        let edited = edit_params(&st, with_erratum)?;
        st.chunk_rows = edited.seen;
        st.open.clear();

        // Step through pin-cite (p. 3 text prints GND O, support_page is 1 -> must request assist.document_text for page 1!)
        let cite_entry = crate::open(&mut st, "pin-cite", 0);
        let p3_text = "=== page 3 ===\n1 GND O Ground\n7 Discharge I Open collector\n";
        let (st, reqs) = crate::step(
            Some(st),
            sparksmith_generator_sdk::step::wire::Event::Reply {
                id: cite_entry.id,
                handle: String::new(),
                view: crate::text_map(&[("/text", p3_text.into())]),
                cut: false,
                refusal: None,
                revision: None,
            },
        )?;
        let erratum_call_id = reqs
            .iter()
            .find_map(|r| match r {
                Request::Call {
                    id, entry, params, ..
                } if entry == "assist.document_text" && params.contains("\"pages\":\"1\"") => {
                    Some(*id)
                }
                _ => None,
            })
            .ok_or_else(|| {
                format!(
                    "erratum citing support_page 1 must fetch page 1 text to verify quote: {reqs:?}"
                )
            })?;

        // Negative control 2: fabricated quote NOT on support_page 1 MUST be refused!
        let (_st_fake, reqs_fake) = crate::step(
            Some(st.clone()),
            sparksmith_generator_sdk::step::wire::Event::Reply {
                id: erratum_call_id,
                handle: String::new(),
                view: crate::text_map(&[(
                    "/text",
                    "=== page 1 ===\nLM555 Precision Timer Overview\n".into(),
                )]),
                cut: false,
                refusal: None,
                revision: None,
            },
        )?;
        assert!(
            reqs_fake
                .iter()
                .any(|r| matches!(r, Request::Model { prompt, .. } if prompt == "pin-table")),
            "fabricated erratum quote not printed on support_page must be refused back to pin-table: {reqs_fake:?}"
        );

        // Positive verification: support_page 1 actually prints "Ground reference voltage" -> succeeds with erratum provenance!
        let (_st, reqs_ok) = crate::step(
            Some(st),
            sparksmith_generator_sdk::step::wire::Event::Reply {
                id: erratum_call_id,
                handle: String::new(),
                view: crate::text_map(&[(
                    "/text",
                    "=== page 1 ===\nPin 1 GND: Ground reference voltage for the timer circuit.\n"
                        .into(),
                )]),
                cut: false,
                refusal: None,
                revision: None,
            },
        )?;
        let decisions: Vec<_> = reqs_ok
            .iter()
            .flat_map(|r| match r {
                Request::Record { decisions } => decisions.to_vec(),
                _ => Vec::new(),
            })
            .collect();
        let has_erratum_prov = decisions.iter().any(|d| {
            d.answer.as_ref().is_some_and(|a| {
                a.verified
                    .iter()
                    .any(|v| v.by == "erratum_override" && v.ok)
                    && a.why.contains("page 1")
                    && a.why.contains("Datasheet table misprints GND as O")
            })
        });
        assert!(
            has_erratum_prov,
            "verified erratum override must store erratum_override + support_page + reason provenance: {decisions:?}"
        );
        Ok(())
    }

    #[test]
    fn b1_per_figure_pin_page_image_fallback_and_strict_text_table_refusal() -> Result<(), String> {
        use sparksmith_generator_sdk::step::wire::Event;

        // Case A: Scanned page with text header (0077 SN74LS08DR p. 1) -> must call assist.document_page,
        // pass rendered image to pins model, and record explicit page_image provenance.
        let mut st = crate::tests::started("TI SN74LS08DR")?;
        st.host_vision = true;
        st.code = "SOIC-14".into();
        st.terminals = 4;
        st.pages.document = "sn74ls08.pdf".into();
        st.pages.pin_table = 1;
        st.pin_text = "blob:p1_text".into();
        st.sheets = vec![crate::Sheet {
            title: "sn74ls08.pdf".into(),
            pages: 12,
        }];
        st.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "1A".into(),
                code: "I".into(),
                labels: vec!["1A".into()],
                directions: vec!["input".into()],
                page: Some(1),
                ..Default::default()
            },
            Seen {
                number: "2".into(),
                name: "1B".into(),
                code: "I".into(),
                labels: vec!["1B".into()],
                directions: vec!["input".into()],
                page: Some(1),
                ..Default::default()
            },
            Seen {
                number: "3".into(),
                name: "1Y".into(),
                code: "O".into(),
                labels: vec!["1Y".into()],
                directions: vec!["output".into()],
                page: Some(1),
                ..Default::default()
            },
            Seen {
                number: "4".into(),
                name: "GND".into(),
                code: "P".into(),
                labels: vec!["GND".into()],
                directions: vec!["power_input".into()],
                page: Some(1),
                ..Default::default()
            },
        ];
        st.open.clear();
        let header_only = "=== page 1 ===\nSN74LS08, SN74S08 QUADRUPLE 2-INPUT POSITIVE-AND GATES\nSDLS033 - DECEMBER 1983 - REVISED MARCH 1988\nPOST OFFICE BOX 655303 DALLAS TEXAS 75265\n";
        let cite_entry = crate::open(&mut st, "pin-cite", 0);
        let (st, reqs) = crate::step(
            Some(st),
            Event::Reply {
                id: cite_entry.id,
                handle: String::new(),
                view: crate::text_map(&[("/text", header_only.into())]),
                cut: false,
                refusal: None,
                revision: None,
            },
        )?;
        let img_id = reqs
            .iter()
            .find_map(|r| match r {
                Request::Call {
                    id, entry, params, ..
                } if entry == "assist.document_page" && params.contains("\"page\":1") => Some(*id),
                _ => None,
            })
            .ok_or_else(|| {
                format!("scanned header page must trigger assist.document_page: {reqs:?}")
            })?;

        let (st, reqs) = crate::step(
            Some(st),
            Event::Reply {
                id: img_id,
                handle: "blob:p1_image".into(),
                view: "{}".into(),
                cut: false,
                refusal: None,
                revision: None,
            },
        )?;
        let model_id = reqs
            .iter()
            .find_map(|r| match r {
                Request::Model {
                    id,
                    prompt,
                    context,
                    ..
                } if prompt == "pin-table" && context.iter().any(|c| c == "blob:p1_image") => {
                    Some(*id)
                }
                _ => None,
            })
            .ok_or_else(|| {
                format!(
                    "expected pin-table model request with rendered page image in context: {reqs:?}"
                )
            })?;

        let img_answer = r#"{
            "peripherals":[],
            "pins":[
                {"number":"1","name":"1A","type":"I","page":1,"functions":[{"label":"1A","direction":"input","signal":"digital"}]},
                {"number":"2","name":"1B","type":"I","page":1,"functions":[{"label":"1B","direction":"input","signal":"digital"}]},
                {"number":"3","name":"1Y","type":"O","page":1,"functions":[{"label":"1Y","direction":"output","signal":"digital"}]},
                {"number":"4","name":"GND","type":"P","page":1,"functions":[{"label":"GND","direction":"power_input","signal":"power"}]}
            ]
        }"#;
        let (st, reqs) = crate::step(
            Some(st),
            Event::Model {
                id: model_id,
                answers: vec![img_answer.into()],
                handles: vec!["blob:ans_img".into()],
                refusals: Vec::new(),
                usage: Default::default(),
                samples: Vec::new(),
            },
        )?;
        let cite_id = reqs
            .iter()
            .find_map(|r| match r {
                Request::Data { id, .. } => Some(*id),
                _ => None,
            })
            .ok_or_else(|| format!("expected pin-cite after image read: {reqs:?}"))?;
        let (st, reqs) = crate::step(
            Some(st),
            Event::Reply {
                id: cite_id,
                handle: String::new(),
                view: crate::text_map(&[("/text", header_only.into())]),
                cut: false,
                refusal: None,
                revision: None,
            },
        )?;
        assert!(
            st.review_notes
                .iter()
                .any(|n| n.code == "pin.page_image" && n.message.contains("page_image")),
            "draft review metadata must record page_image provenance: {:?}",
            st.review_notes
        );
        let decisions: Vec<_> = reqs
            .iter()
            .flat_map(|r| match r {
                Request::Record { decisions } => decisions.to_vec(),
                _ => Vec::new(),
            })
            .collect();
        assert!(
            decisions.iter().any(|d| {
                d.id == "pin/1"
                    && d.status == Status::Unverified
                    && d.answer.as_ref().is_some_and(|a| {
                        a.by == "page_image"
                            && a.confidence == Confidence::Low
                            && a.verified.iter().any(|v| v.by == "page_image" && !v.ok)
                    })
            }),
            "page_image pin decisions must record by: page_image, status: Unverified, ok: false: {decisions:?}"
        );
        assert!(
            decisions
                .iter()
                .all(|d| d.answer.as_ref().is_none_or(|a| a.by != "person")),
            "page_image read must NEVER claim by: person: {decisions:?}"
        );
        assert!(
            reqs.iter().any(|r| matches!(r, Request::Record { .. })
                || matches!(r, Request::Call { entry, .. } if entry == "assist.pinout_edit")),
            "image-read pins must proceed to record/edit: {reqs:?}"
        );

        // Case B: Artwork pinout on dense text page (0246 LD1117 p. 6 where note mentions VOUT).
        let mut st_ld = crate::tests::started("STMicroelectronics LD1117S50TR")?;
        st_ld.host_vision = true;
        st_ld.code = "SOT-223".into();
        st_ld.terminals = 3;
        st_ld.pages.document = "ld1117.pdf".into();
        st_ld.pages.pin_table = 6;
        st_ld.pin_text = "blob:ld_p6".into();
        st_ld.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "ADJ/GND".into(),
                page: Some(6),
                ..Default::default()
            },
            Seen {
                number: "2".into(),
                name: "VOUT".into(),
                page: Some(6),
                ..Default::default()
            },
            Seen {
                number: "3".into(),
                name: "VIN".into(),
                page: Some(6),
                ..Default::default()
            },
        ];
        st_ld.open.clear();
        let ld_p6 = format!(
            "=== page 6 ===\n2 Pin configuration\nFigure 2. Pin connections (top view)\nSOT-223 DPAK SO-8 TO-220\nNote: The TAB is connected to the VOUT.\n{}\n",
            "Electrical performance and package overview notes for the low drop voltage regulator family. ".repeat(6)
        );
        let cite_ld = crate::open(&mut st_ld, "pin-cite", 0);
        let (_st_ld, reqs_ld) = crate::step(
            Some(st_ld),
            Event::Reply {
                id: cite_ld.id,
                handle: String::new(),
                view: crate::text_map(&[("/text", ld_p6)]),
                cut: false,
                refusal: None,
                revision: None,
            },
        )?;
        assert!(
            reqs_ld.iter().any(|r| matches!(r, Request::Call { entry, params, .. } if entry == "assist.document_page" && params.contains("\"page\":6"))),
            "LD1117 artwork figure on dense text page must trigger assist.document_page: {reqs_ld:?}"
        );

        // Case C (STRICT NEGATIVE CONTROL): Normal text pin table with wrong pin name VOUT ->
        // MUST strictly refuse "Not printed on page 2 as given" and NEVER call assist.document_page!
        let mut st_neg = crate::tests::started("TI DEMO-IC")?;
        st_neg.host_vision = true;
        st_neg.code = "SOIC-4".into();
        st_neg.terminals = 4;
        st_neg.pages.document = "demo.pdf".into();
        st_neg.pages.pin_table = 2;
        st_neg.pin_text = "blob:demo_p2".into();
        st_neg.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "VCC".into(),
                code: "P".into(),
                page: Some(2),
                ..Default::default()
            },
            Seen {
                number: "2".into(),
                name: "GND".into(),
                code: "P".into(),
                page: Some(2),
                ..Default::default()
            },
            Seen {
                number: "3".into(),
                name: "VOUT".into(),
                code: "O".into(),
                page: Some(2),
                ..Default::default()
            },
            Seen {
                number: "4".into(),
                name: "IN".into(),
                code: "I".into(),
                page: Some(2),
                ..Default::default()
            },
        ];
        st_neg.open.clear();
        let real_table = "=== page 2 ===\nPin  Name  Type  Description\n1    VCC   P     Power supply\n2    GND   P     Ground\n3    OUT   O     Output pin\n4    IN    I     Input pin\n";
        let cite_neg = crate::open(&mut st_neg, "pin-cite", 0);
        let (st_neg, reqs_neg) = crate::step(
            Some(st_neg),
            Event::Reply {
                id: cite_neg.id,
                handle: String::new(),
                view: crate::text_map(&[("/text", real_table.into())]),
                cut: false,
                refusal: None,
                revision: None,
            },
        )?;
        assert!(
            !reqs_neg.iter().any(
                |r| matches!(r, Request::Call { entry, .. } if entry == "assist.document_page")
            ),
            "normal text pin table with wrong pin name VOUT must NEVER fall back to assist.document_page: {reqs_neg:?}"
        );
        assert!(
            st_neg.note.contains("Not printed on page 2 as given") && st_neg.note.contains("VOUT"),
            "wrong pin name VOUT must be strictly refused: {}",
            st_neg.note
        );
        Ok(())
    }

    #[test]
    fn rc2_b2_b3_attached_separator_name_ranges_and_duplicate_shared_inputs() -> Result<(), String>
    {
        // 1. 2684 TL072CDT: `6 -Inverting input 2` (attached separator dash after pin number).
        let mut st_2684 = crate::tests::started("STMicroelectronics TL072CDT")?;
        st_2684.pages.pin_table = 1;
        let tl072_p1 = "=== page 1 ===\nPin connections (top view)\n1 - Output 1\n2 - Inverting input 1\n3 - Non-inverting input 1\n4 - VCC-\n5 - Non-inverting input 2\n6 -Inverting input 2\n7 - Output 2\n8 - VCC+\n";
        st_2684.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "Output 1".into(),
                page: Some(1),
                ..Default::default()
            },
            Seen {
                number: "6".into(),
                name: "Inverting input 2".into(),
                page: Some(1),
                ..Default::default()
            },
        ];
        assert_eq!(
            not_on_page(&st_2684, tl072_p1),
            None,
            "attached separator in `6 -Inverting input 2` must accept `Inverting input 2`"
        );
        // Negative control: invented name on pin 6 must still be refused!
        st_2684.chunk_rows[1].name = "QZX7".into();
        assert!(
            not_on_page(&st_2684, tl072_p1).is_some(),
            "invented pin name QZX7 must still be refused"
        );

        // 2. 2669 IS31FL3731: `7 ~ 15 CB1 ~ CB9` and `21 ~ 28 CA1 ~ CA8`.
        let mut st_2669 = crate::tests::started("Lumissil Microsystems IS31FL3731-QFLS2-TR")?;
        st_2669.pages.pin_table = 3;
        let is31_p3 = "=== page 3 ===\nPIN DESCRIPTION\n7 ~ 15 CB1 ~ CB9 LED matrix B current output/input port.\n21 ~ 28 CA1 ~ CA8 LED matrix A current output/input port.\n";
        st_2669.chunk_rows = (2..=8)
            .map(|i| Seen {
                number: (6 + i).to_string(),
                name: format!("CB{i}"),
                page: Some(3),
                ..Default::default()
            })
            .collect();
        assert_eq!(
            not_on_page(&st_2669, is31_p3),
            None,
            "CB2..CB8 from printed range `CB1 ~ CB9` must be accepted"
        );
        // Out-of-range CB10 and CB0 must be strictly refused!
        st_2669.chunk_rows = vec![Seen {
            number: "16".into(),
            name: "CB10".into(),
            page: Some(3),
            ..Default::default()
        }];
        assert!(
            not_on_page(&st_2669, is31_p3).is_some(),
            "out-of-range CB10 must be refused"
        );
        st_2669.chunk_rows = vec![Seen {
            number: "6".into(),
            name: "CB0".into(),
            page: Some(3),
            ..Default::default()
        }];
        assert!(
            not_on_page(&st_2669, is31_p3).is_some(),
            "out-of-range CB0 must be refused"
        );

        // 3. 2468 MOSFET parenthesized pin numbers: `S(1, 2, 3)`, `G(4)`, `D(5, 6, 7, 8)`.
        let mut st_2468 = crate::tests::started("Example FET")?;
        st_2468.pages.pin_table = 1;
        let fet_p1 = "=== page 1 ===\nPinout: S(1, 2, 3) G(4) D(5, 6, 7, 8)\n";
        st_2468.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "S".into(),
                page: Some(1),
                ..Default::default()
            },
            Seen {
                number: "4".into(),
                name: "G".into(),
                page: Some(1),
                ..Default::default()
            },
            Seen {
                number: "5".into(),
                name: "D".into(),
                page: Some(1),
                ..Default::default()
            },
        ];
        assert_eq!(not_on_page(&st_2468, fet_p1), None);

        // 4. 2412 LM393NG: duplicate bare `Inputs A` on both pin 2 and pin 3 MUST be refused,
        //    while disambiguated `Inputs A-` and `Inputs A+` MUST be accepted!
        let mut st_2412 = crate::tests::started("onsemi LM393NG")?;
        st_2412.pages.pin_table = 1;
        let lm393_p1 = "=== page 1 ===\nPIN CONNECTIONS\nGND\nInputs A\nInputs B\nOutput A\nOutput B\nVCC\n−\n−\n+\n+\n1 2 3 4 8 7 6 5\n";
        st_2412.chunk_rows = vec![
            Seen {
                number: "2".into(),
                name: "Inputs A".into(),
                page: Some(1),
                ..Default::default()
            },
            Seen {
                number: "3".into(),
                name: "Inputs A".into(),
                page: Some(1),
                ..Default::default()
            },
        ];
        let dup_err = not_on_page(&st_2412, lm393_p1);
        assert!(
            dup_err
                .as_deref()
                .is_some_and(|e| e.contains("share the group label") && e.contains("Inputs A")),
            "duplicate bare `Inputs A` on pins 2 and 3 must be refused: {dup_err:?}"
        );
        st_2412.chunk_rows[0].name = "Inputs A-".into();
        st_2412.chunk_rows[1].name = "Inputs A+".into();
        assert_eq!(
            not_on_page(&st_2412, lm393_p1),
            None,
            "signed `Inputs A-` and `Inputs A+` must be accepted"
        );
        Ok(())
    }

    #[test]
    fn rc3_b3_refuses_pin_name_and_function_with_trailing_footnote_marker() -> Result<(), String> {
        let mut st = crate::tests::started("STMicroelectronics STM32F103C8T6")?;
        st.code = "LQFP48".into();
        st.terminals = 48;
        st.pages.document = "stm32f103.pdf".into();
        st.pages.pin_table = 28;
        st.pages.pin_table_last = 33;
        // Real STM32F103 (`0068`) pin-table text: p. 28 carries `(5)` on PC13/PC14/PC15
        // and p. 33 carries `5. PC13, PC14 and PC15 are supplied through the power switch...`
        let p28_only = "=== page 28 ===\nPin  Pin name  Type(1)\n2  PC13-TAMPER-\nRTC(5)  I/O\n3  PC14-OSC32_IN(5)  I/O\n4  PC15-OSC32_OUT(5)  I/O\n";
        let p28_to_33 = format!(
            "{p28_only}=== page 29 ===\n10  PA0-WKUP  I/O  USART2_CTS(9)\n=== page 33 ===\n5. PC13, PC14 and PC15 are supplied through the power switch.\n9. This alternate function can be remapped by software to some other port pins.\n"
        );
        // 1. Submitting `PC14-OSC32_IN(5)` MUST be refused both with full p. 28..33 AND chunk-only p. 28.
        let bad_chunk = r#"{
            "peripherals": [],
            "pins": [{
                "number": "3",
                "name": "PC14-OSC32_IN(5)",
                "type": "I/O",
                "page": 28,
                "functions": [{"label": "PC14-OSC32_IN", "direction": "bidirectional", "signal": "digital"}]
            }]
        }"#;
        let edited_bad = edit_params(&st, bad_chunk)?;
        st.chunk_rows = edited_bad.seen;
        assert_eq!(not_on_page(&st, &p28_to_33), None);
        let err = footnote_refusal(&st, &p28_to_33)
            .ok_or("pin name with trailing footnote (5) must be refused on full pin table")?;
        assert!(
            err.contains("footnote") && err.contains("PC14-OSC32_IN"),
            "refusal should guide author to clean PC14-OSC32_IN: {err}"
        );
        let chunk_err = footnote_refusal(&st, p28_only).ok_or(
            "pin name with shared trailing footnote (5) must be refused on chunk-only p. 28",
        )?;
        assert!(
            chunk_err.contains("footnote") && chunk_err.contains("PC14-OSC32_IN"),
            "{chunk_err}"
        );

        // 2. Submitting footnote mark on a function label (`USART2_CTS(9)`) MUST also be refused.
        let bad_fn = r#"{
            "peripherals": [],
            "pins": [{
                "number": "10",
                "name": "PA0-WKUP",
                "type": "I/O",
                "page": 29,
                "functions": [{"label": "USART2_CTS(9)", "direction": "input", "signal": "digital"}]
            }]
        }"#;
        let edited_bad_fn = edit_params(&st, bad_fn)?;
        st.chunk_rows = edited_bad_fn.seen;
        let fn_err = footnote_refusal(&st, &p28_to_33)
            .ok_or("function label with trailing footnote (9) must be refused")?;
        assert!(
            fn_err.contains("footnote") && fn_err.contains("USART2_CTS"),
            "{fn_err}"
        );

        // 3. Unicode superscript (`VDD¹`) and multi-number (`VDD(1,2)`) footnotes MUST be refused.
        let bad_sup = r#"{
            "peripherals": [],
            "pins": [{
                "number": "1",
                "name": "VDD¹",
                "type": "S",
                "page": 28,
                "functions": [{"label": "VDD", "direction": "power_input", "signal": "power"}]
            }]
        }"#;
        let sup_err = edit_params(&st, bad_sup)
            .err()
            .ok_or("superscript footnote VDD¹ must be refused")?;
        assert!(
            sup_err.contains("footnote") && sup_err.contains("VDD"),
            "{sup_err}"
        );
        let bad_multi = r#"{
            "peripherals": [],
            "pins": [{
                "number": "1",
                "name": "VDD(1,2)",
                "type": "S",
                "page": 28,
                "functions": [{"label": "VDD", "direction": "power_input", "signal": "power"}]
            }]
        }"#;
        let edited_multi = edit_params(&st, bad_multi)?;
        st.chunk_rows = edited_multi.seen;
        let multi_err = footnote_refusal(&st, "=== page 28 ===\n1  VDD(1,2)  S\n")
            .ok_or("multi-number footnote VDD(1,2) must be refused")?;
        assert!(
            multi_err.contains("footnote") && multi_err.contains("VDD"),
            "{multi_err}"
        );

        // 4. Clean `PC14-OSC32_IN` parses cleanly, matches printed `PC14-OSC32_IN(5)`, and has no footnote refusal.
        let ok_chunk = r#"{
            "peripherals": [],
            "pins": [{
                "number": "3",
                "name": "PC14-OSC32_IN",
                "type": "I/O",
                "page": 28,
                "functions": [{"label": "PC14-OSC32_IN", "direction": "bidirectional", "signal": "digital"}]
            }]
        }"#;
        let edited = edit_params(&st, ok_chunk)?;
        st.chunk_rows = edited.seen;
        assert_eq!(
            not_on_page(&st, &p28_to_33),
            None,
            "clean PC14-OSC32_IN must match printed PC14-OSC32_IN(5)"
        );
        assert_eq!(footnote_refusal(&st, &p28_to_33), None);
        Ok(())
    }

    #[test]
    fn rc4_real_pin_names_json_never_refused_and_indexed_d1_preserved()
    -> Result<(), Box<dyn std::error::Error>> {
        const REAL_PIN_NAMES_JSON: &str = include_str!("fixtures/real-pin-names.json");
        let real_names: BTreeMap<String, String> =
            codec::read(REAL_PIN_NAMES_JSON.as_bytes(), 128 * 1024)
                .map_err(|e| format!("failed to parse real-pin-names.json: {e:?}"))?;
        assert!(
            real_names.len() >= 250,
            "expected full real-pin-names.json fixture, got {}",
            real_names.len()
        );

        #[derive(Serialize)]
        #[serde(crate = "sparksmith_generator_sdk::step::serde")]
        struct TestFn<'a> {
            label: &'a str,
            direction: &'static str,
            signal: &'static str,
        }
        #[derive(Serialize)]
        #[serde(crate = "sparksmith_generator_sdk::step::serde")]
        struct TestPin<'a> {
            number: &'static str,
            name: &'a str,
            #[serde(rename = "type")]
            kind: &'static str,
            page: u32,
            functions: Vec<TestFn<'a>>,
        }
        #[derive(Serialize)]
        #[serde(crate = "sparksmith_generator_sdk::step::serde")]
        struct TestChunk<'a> {
            peripherals: Vec<&'static str>,
            pins: Vec<TestPin<'a>>,
        }

        let mut st = crate::tests::started("TestChip")?;
        st.code = "SOIC-8".into();
        st.terminals = 8;
        st.pages.document = "test.pdf".into();
        st.pages.pin_table = 2;
        st.pages.pin_table_last = 2;
        st.type_map
            .insert("I/O".into(), vec!["bidirectional".into()]);

        // Every real punctuated pin name / function label in real-pin-names.json
        // (plus the 10 rc3-reported examples and true-overbar names) MUST NOT be flagged as a footnote.
        let extra = [
            "QH'",
            "PD[3]",
            "SO/SIO[1]",
            "P0.14/TRACEDATA[3]",
            "ASO[0]",
            "Coll.",
            "~{Q}H",
            "~{SLEEP}",
            "~{ENABLE}",
            "~{SRCLR}",
        ];
        for name in real_names.keys().map(String::as_str).chain(extra) {
            assert_eq!(
                crate::modes::split_trailing_footnote(name),
                None,
                "real pin name {name:?} must never be split as a footnote"
            );
            let chunk = crate::json(&TestChunk {
                peripherals: Vec::new(),
                pins: vec![TestPin {
                    number: "1",
                    name,
                    kind: "I/O",
                    page: 2,
                    functions: vec![TestFn {
                        label: name,
                        direction: "bidirectional",
                        signal: "digital",
                    }],
                }],
            });
            let edited = edit_params(&st, &chunk)
                .map_err(|why| format!("edit_params refused real pin name {name:?}: {why}"))?;
            st.chunk_rows = edited.seen;
            let page = format!("=== page 2 ===\nPin  Name  Type\n1  {name}  I/O\n");
            assert_eq!(
                footnote_refusal(&st, &page),
                None,
                "footnote_refusal must not refuse real pin name {name:?}"
            );
        }

        // Real indexed pin name `D(1)` (with sibling `D(0)`/`D(2)`, or standalone without
        // footnote 1 / bare `D`) MUST be preserved; when footnote `1.` or bare `D` confirms
        // `(1)` is a footnote, it MUST be refused.
        let d1_chunk = r#"{
            "peripherals": [],
            "pins": [{
                "number": "2",
                "name": "D(1)",
                "type": "I/O",
                "page": 2,
                "functions": [{"label": "D(1)", "direction": "bidirectional", "signal": "digital"}]
            }]
        }"#;
        let edited_d1 = edit_params(&st, d1_chunk)?;
        st.chunk_rows = edited_d1.seen;
        let bus_page = "=== page 2 ===\n1  D(0)  I/O\n2  D(1)  I/O\n3  D(2)  I/O\n1. Pull unused inputs low.\n";
        assert_eq!(
            footnote_refusal(&st, bus_page),
            None,
            "indexed bus D(0)/D(1)/D(2) must not be refused"
        );
        let solo_d1_page = "=== page 2 ===\n2  D(1)  I/O\n";
        assert_eq!(
            footnote_refusal(&st, solo_d1_page),
            None,
            "unconfirmed D(1) without footnote or bare D must not be refused"
        );
        let fn_d1_page =
            "=== page 2 ===\n2  D(1)  I/O\n1. Connect through external pull-up resistor.\n";
        assert!(
            footnote_refusal(&st, fn_d1_page).is_some(),
            "D(1) on a page with footnote 1. and no D(0)/D(2) sibling must be refused"
        );
        let clean_d_page =
            "=== page 2 ===\n2  D(1)  I/O\nDescription: D is the serial data line.\n";
        assert!(
            footnote_refusal(&st, clean_d_page).is_some(),
            "D(1) on a page that also prints bare D must be refused"
        );
        Ok(())
    }

    #[test]
    fn rc5_multibyte_trailing_chars_never_panic_matched_or_unmatched()
    -> Result<(), Box<dyn std::error::Error>> {
        // 1. Direct split_indexed_pin_name with en dash, em dash, U+2212 minus, and ohm signs
        //    (both trailing and followed by digits) must return None without panicking.
        for tok in [
            "D\u{2013}",
            "D\u{2014}",
            "IN\u{2013}",
            "V\u{2212}",
            "R\u{03A9}",
            "R\u{2126}",
            "D\u{2013}1",
            "V\u{2212}2",
            "R\u{03A9}10",
            "\u{2013}",
            "\u{03A9}",
        ] {
            assert_eq!(
                split_indexed_pin_name(tok),
                None,
                "multi-byte token {tok:?} must return None without panicking"
            );
        }
        assert_eq!(split_indexed_pin_name("CB2"), Some(("cb".into(), 2)));
        assert_eq!(split_indexed_pin_name("PA12"), Some(("pa".into(), 12)));

        let mut st = crate::tests::started("TS3USB221A")?;
        st.code = "UQFN-10".into();
        st.terminals = 10;
        st.pages.document = "ts3usb221a.pdf".into();
        st.pages.pin_table = 3;
        st.pages.pin_table_last = 3;

        // 2. Unmatched multi-byte trailing pin names (including real 2204 TS3USB221A case:
        //    D(en dash) submitted when page prints D(em dash), plus IN(en dash), V(U+2212), R(ohm))
        //    must produce a normal refusal (Some) and never panic.
        let unmatched_cases = [
            ("7", "D\u{2013}", "=== page 3 ===\n7  D\u{2014}  I/O\n"),
            ("1", "IN\u{2013}", "=== page 3 ===\n1  PIN1  I/O\n"),
            ("1", "V\u{2212}", "=== page 3 ===\n1  VDD  I/O\n"),
            ("1", "R\u{03A9}", "=== page 3 ===\n1  RES  I/O\n"),
            ("1", "R\u{2126}", "=== page 3 ===\n1  RES  I/O\n"),
        ];
        for (num, submitted, page) in unmatched_cases {
            st.chunk_rows = vec![Seen {
                number: num.into(),
                name: submitted.into(),
                code: "I/O".into(),
                page: Some(3),
                ..Seen::default()
            }];
            assert!(
                not_on_page(&st, page).is_some(),
                "unmatched multi-byte pin name {submitted:?} must return a normal refusal"
            );
        }

        // 3. Matched multi-byte trailing pin names must pass not_on_page cleanly.
        for (num, printed_name) in [
            ("7", "D\u{2013}"),
            ("7", "D\u{2014}"),
            ("1", "IN\u{2013}"),
            ("1", "V\u{2212}"),
            ("1", "R\u{03A9}"),
            ("1", "R\u{2126}"),
        ] {
            st.chunk_rows = vec![Seen {
                number: num.into(),
                name: printed_name.into(),
                code: "I/O".into(),
                page: Some(3),
                ..Seen::default()
            }];
            let page = format!("=== page 3 ===\n{num}  {printed_name}  I/O\n");
            assert_eq!(
                not_on_page(&st, &page),
                None,
                "matched multi-byte pin name {printed_name:?} must be accepted"
            );
        }

        // 4. Page range tokens containing multi-byte characters routed into range_contains
        //    (both start_tok and end_tok) must never panic and still match real ranges.
        st.chunk_rows = vec![Seen {
            number: "2".into(),
            name: "CB2".into(),
            code: "I/O".into(),
            page: Some(3),
            ..Seen::default()
        }];
        let range_noise_page = "=== page 3 ===\nD\u{2013} ~ R\u{03A9}  V\u{2212}-D\u{2014}  CB1 ~ R\u{03A9}  R\u{2126} ~ CB9\n1-9  CB1 ~ CB9  I/O\n";
        assert_eq!(
            not_on_page(&st, range_noise_page),
            None,
            "multi-byte range tokens must not panic and valid CB1 ~ CB9 must still match"
        );
        let range_no_match = "=== page 3 ===\nD\u{2013} ~ R\u{03A9}  V\u{2212}-D\u{2014}  CB1 ~ R\u{03A9}  R\u{2126} ~ CB9  I/O\n";
        assert!(
            not_on_page(&st, range_no_match).is_some(),
            "unmatched CB2 on page with multi-byte range tokens must refuse normally without panicking"
        );
        Ok(())
    }

    #[test]
    fn f3_f9_kicad_stray_spaces_ranges_prose_diodes_unnamed_and_markup_guards()
    -> Result<(), Box<dyn std::error::Error>> {
        // 1. F3: stray spaces, glued (ALT) suffixes, cell wraps, and footnote stars.
        let mut st = crate::tests::started("STMicroelectronics STM32H743VIT6")?;
        st.code = "LQFP100".into();
        st.terminals = 100;
        st.pages.document = "stm32.pdf".into();
        st.pages.pin_table = 12;
        let f3_page = "=== page 12 ===\n1  PH1-OSC_OUT(PH1)  I/O\n2  PC15- OSC32_OUT  I/O\n3  TIM2_ CH1  I/O\n4  UART1 _CK  I/O\n5  O utput2  O\n6  V BUSON  O\n7  OSC32_O UT  I/O\n8  OSC32_\nOUT  I/O\n9  NC\u{F02A}  -\n10  NC\u{2217}  -\n";
        st.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "PH1-OSC_OUT".into(),
                page: Some(12),
                ..Default::default()
            },
            Seen {
                number: "2".into(),
                name: "PC15-OSC32_OUT".into(),
                page: Some(12),
                ..Default::default()
            },
            Seen {
                number: "3".into(),
                name: "TIM2_CH1".into(),
                page: Some(12),
                ..Default::default()
            },
            Seen {
                number: "4".into(),
                name: "UART1_CK".into(),
                page: Some(12),
                ..Default::default()
            },
            Seen {
                number: "5".into(),
                name: "Output2".into(),
                page: Some(12),
                ..Default::default()
            },
            Seen {
                number: "6".into(),
                name: "VBUSON".into(),
                page: Some(12),
                ..Default::default()
            },
            Seen {
                number: "7".into(),
                name: "OSC32_OUT".into(),
                page: Some(12),
                ..Default::default()
            },
            Seen {
                number: "9".into(),
                name: "NC".into(),
                page: Some(12),
                ..Default::default()
            },
        ];
        assert_eq!(
            not_on_page(&st, f3_page),
            None,
            "F3 stray spaces, glued (ALT), and footnote stars must pass"
        );

        // Strict negative controls for stray spaces & glued parens:
        // - Double spaces (`V  BUSON`) and blank lines (`PC15-\n\nOSC32_OUT`) must NOT match.
        // - Short interior space (`OUT O` -> `OUTO`, len 4) and numeric pin piece (`3 OUT` -> `3OUT`) must NOT match.
        // - `VDD` must NOT match `VDDA` or `VDD1(2)`.
        let bad_ws_page = "=== page 12 ===\n1  V  BUSON  O\n2  PC15-\n\nOSC32_OUT  I/O\n3  OUT  O\n4  VDDA  P\n5  VDD1(2)  P\n";
        for bad_name in ["VBUSON", "PC15-OSC32_OUT", "VOUT", "OUTO", "3OUT", "VDD"] {
            st.chunk_rows = vec![Seen {
                number: "1".into(),
                name: bad_name.into(),
                page: Some(12),
                ..Default::default()
            }];
            assert!(
                not_on_page(&st, bad_ws_page).is_some(),
                "stray-space/boundary negative control `{bad_name}` must be strictly refused"
            );
        }

        // 2. F9: colon & alphabetic ranges (`2956` `DIG0:DIG7`, `SEGA:SEGG`).
        let range_page =
            "=== page 12 ===\nDIG0:DIG7  Digit drive lines\nSEGA:SEGG  Segment drive lines\n";
        st.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "DIG0".into(),
                page: Some(12),
                ..Default::default()
            },
            Seen {
                number: "2".into(),
                name: "DIG5".into(),
                page: Some(12),
                ..Default::default()
            },
            Seen {
                number: "3".into(),
                name: "DIG7".into(),
                page: Some(12),
                ..Default::default()
            },
            Seen {
                number: "4".into(),
                name: "SEGA".into(),
                page: Some(12),
                ..Default::default()
            },
            Seen {
                number: "5".into(),
                name: "SEGD".into(),
                page: Some(12),
                ..Default::default()
            },
            Seen {
                number: "6".into(),
                name: "SEGG".into(),
                page: Some(12),
                ..Default::default()
            },
        ];
        assert_eq!(
            not_on_page(&st, range_page),
            None,
            "DIG0:DIG7 and SEGA:SEGG must match"
        );
        for oob in ["DIG8", "SEGH"] {
            st.chunk_rows = vec![Seen {
                number: "9".into(),
                name: oob.into(),
                page: Some(12),
                ..Default::default()
            }];
            assert!(
                not_on_page(&st, range_page).is_some(),
                "out-of-range {oob} must be refused"
            );
        }

        // 3. F9: prose lines (`1. See ...`, `2. The ...`, `1 of 12`, URLs, sentence runs)
        //    must NOT fool `has_structured_pin_table_rows`, while a 2-pin page with 1 missing
        //    name triggers `page_lacks_usable_pin_table` and hybrid `pin_decision` keeps
        //    text-verified rows Settled while marking drawing-only rows Unverified/page_image.
        let prose_page = "\
Page 1 of 12
1. See the mechanical drawing for package outline.
2. The device is halogen free and tested per IEC standard.
3. Mounted on a standard FR4 board at https://example.com/spec
4. Valid unless otherwise noted for luminous intensity.
Cathode
";
        assert!(
            !has_structured_pin_table_rows(prose_page, 2),
            "prose/numbered-notes page must not be classified as structured pin table"
        );
        let mut st_hybrid = crate::tests::started("LED-2PIN")?;
        st_hybrid.host_vision = true;
        st_hybrid.terminals = 2;
        st_hybrid.pages.document = "led.pdf".into();
        st_hybrid.pages.pin_table = 1;
        st_hybrid.pin_image_pages = vec![1];
        st_hybrid.pin_images = vec!["blob:img1".into()];
        st_hybrid.pin_page_image_read = true;
        st_hybrid.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "Cathode".into(),
                page: Some(1),
                ..Default::default()
            },
            Seen {
                number: "2".into(),
                name: "Anode".into(),
                page: Some(1),
                ..Default::default()
            },
        ];
        assert!(
            page_lacks_usable_pin_table(&st_hybrid, prose_page),
            "drawing page missing 1 of 2 submitted pin names must trigger page_image fallback"
        );
        let reqs_hybrid = handle_cite(&mut st_hybrid, prose_page, false);
        let hybrid_decisions: Vec<_> = reqs_hybrid
            .iter()
            .flat_map(|r| match r {
                Request::Record { decisions } => decisions.iter(),
                _ => [].iter(),
            })
            .collect();
        let d_cathode = hybrid_decisions
            .iter()
            .find(|d| d.id == "pin/1")
            .ok_or("expected recorded decision for pin/1 (Cathode)")?;
        let d_anode = hybrid_decisions
            .iter()
            .find(|d| d.id == "pin/2")
            .ok_or("expected recorded decision for pin/2 (Anode)")?;
        assert_eq!(
            d_cathode.status,
            Status::Settled,
            "text-verified Cathode must stay Settled: {d_cathode:?}"
        );
        assert_eq!(
            d_cathode.answer.as_ref().map(|a| a.by.as_str()),
            Some("model")
        );
        assert_eq!(
            d_anode.status,
            Status::Unverified,
            "image-only Anode must stay Unverified: {d_anode:?}"
        );
        assert_eq!(
            d_anode.answer.as_ref().map(|a| a.by.as_str()),
            Some("page_image")
        );
        assert!(
            d_anode
                .answer
                .as_ref()
                .is_some_and(|a| a.verified.iter().any(|v| v.by == "page_image" && !v.ok)),
            "image-only Anode must carry page_image: false check: {d_anode:?}"
        );

        // 4. F9: diode_polarity_evidence accepts "cathode identification" & companion words.
        assert!(
            diode_polarity_evidence("Marking: Cathode identification notch on lead 1").is_some()
        );
        assert!(diode_polarity_evidence("Pin 1 is the cathode side of the diode").is_some());
        assert!(diode_polarity_evidence("Package outline dimensions 3.0 x 2.0 mm").is_none());

        // 5. F9: explicitly unnamed terminals (`2568`, `2899`).
        let mut st_un = crate::tests::started("UnnamedPart")?;
        st_un.code = "SOT-23".into();
        st_un.terminals = 3;
        st_un.pages.document = "un.pdf".into();
        st_un.pages.pin_table = 1;
        let bad_un = r#"{"peripherals":[],"pins":[{"number":"3","name":"","unnamed":true,"type":"","functions":[]}]}"#;
        assert!(
            edit_params(&st_un, bad_un).is_err(),
            "unnamed terminal without factual note must fail"
        );
        let ok_un = r#"{"peripherals":[],"pins":[{"number":"3","name":"","unnamed":true,"type":"","note":"Terminal 3 has no name or function printed in the datasheet.","functions":[]}]}"#;
        let edited_un = edit_params(&st_un, ok_un)?;
        st_un.chunk_rows = edited_un.seen;
        assert_eq!(
            not_on_page(&st_un, "=== page 1 ===\nMechanical outline only\n"),
            None
        );
        let named_table =
            "=== page 1 ===\n1  VDD  P  Supply\n2  GND  P  Ground\n3  OUT  O  Output\n";
        assert!(
            not_on_page(&st_un, named_table).is_some(),
            "unnamed terminal must be refused when page has structured pin-table row naming terminal 3"
        );
        let d_un = pin_decision(&st_un, &st_un.chunk_rows[0]);
        assert_eq!(d_un.status, Status::Unverified);
        assert!(
            d_un.answer.as_ref().is_some_and(|a| a
                .verified
                .iter()
                .any(|v| v.by == "unnamed-terminal" && !v.ok)),
            "unnamed terminal decision must carry unnamed-terminal unverified check: {d_un:?}"
        );
        let _ = check_errata_and_advance(&mut st_un, "=== page 1 ===\nMechanical outline only\n");
        assert!(
            st_un
                .review_notes
                .iter()
                .any(|n| n.code == "pin.unnamed_terminal"),
            "unnamed terminal must emit pin.unnamed_terminal flag: {:?}",
            st_un.review_notes
        );

        // 6. KiCad markup (`strip_kicad_markup`, overbar guards, duplicate signal names).
        assert_eq!(strip_kicad_markup("~{Q}_{H}"), Some(("QH".into(), true)));
        assert_eq!(strip_kicad_markup("V_{CC}"), Some(("VCC".into(), false)));
        assert_eq!(strip_kicad_markup("I^{2}C"), Some(("I2C".into(), false)));
        assert_eq!(
            strip_kicad_markup("~{ENABLE"),
            None,
            "unbalanced ~{{ENABLE must be rejected"
        );
        assert!(looks_like_pin_ident("I^{2}C"));

        let mut st_k = crate::tests::started("TI SN74HC595DR")?;
        st_k.pages.pin_table = 3;
        // `V_{CC}` (non-overbar subscript) passes when `VCC` is printed; `~{GND}` is REFUSED!
        let hc595_page = "=== page 3 ===\n8  GND  P  Ground\n16  VCC  P  Supply\n10  SRCLR  I  Direct overriding clear, active low\n13  OE  I  Output enable, active low\n15  QA  O  Parallel output A\n";
        st_k.chunk_rows = vec![
            Seen {
                number: "16".into(),
                name: "V_{CC}".into(),
                directions: vec!["power_input".into()],
                page: Some(3),
                ..Default::default()
            },
            Seen {
                number: "10".into(),
                name: "~{SRCLR}".into(),
                polarity: Some("active_low".into()),
                directions: vec!["input".into()],
                page: Some(3),
                ..Default::default()
            },
            Seen {
                number: "13".into(),
                name: "~{OE}".into(),
                polarity: Some("active_low".into()),
                directions: vec!["input".into()],
                page: Some(3),
                ..Default::default()
            },
        ];
        assert_eq!(
            not_on_page(&st_k, hc595_page),
            None,
            "V_{{CC}}, ~{{SRCLR}}, ~{{OE}} must pass"
        );

        // Power/ground pin `~{GND}` must be refused unless raw page has overbar on GND.
        st_k.chunk_rows = vec![Seen {
            number: "8".into(),
            name: "~{GND}".into(),
            polarity: Some("active_low".into()),
            directions: vec!["power_input".into()],
            page: Some(3),
            ..Default::default()
        }];
        assert!(
            not_on_page(&st_k, hc595_page).is_some(),
            "~{{GND}} must be strictly refused"
        );

        // Gratuitous overbar on non-active-low signal `~{QA}` must be refused!
        st_k.chunk_rows = vec![Seen {
            number: "15".into(),
            name: "~{QA}".into(),
            directions: vec!["output".into()],
            page: Some(3),
            ..Default::default()
        }];
        assert!(
            not_on_page(&st_k, hc595_page).is_some(),
            "gratuitous ~{{QA}} without active-low evidence must be refused"
        );

        // Duplicate complementary signal `QH` on 0123 SN74HC165DR MUST be refused,
        // while paralleled MOSFET `S(1,2,3)` and tied `VDD` remain allowed!
        let hc165_p =
            "=== page 3 ===\n7  QH  O  Complementary Serial Output\n9  QH  O  Serial Output\n";
        st_k.chunk_rows = vec![
            Seen {
                number: "7".into(),
                name: "QH".into(),
                directions: vec!["output".into()],
                page: Some(3),
                ..Default::default()
            },
            Seen {
                number: "9".into(),
                name: "QH".into(),
                directions: vec!["output".into()],
                page: Some(3),
                ..Default::default()
            },
        ];
        assert!(
            not_on_page(&st_k, hc165_p).is_some(),
            "duplicate QH with complementary output must be refused"
        );
        let fet_p = "=== page 3 ===\n1  S  P  Source\n2  S  P  Source\n3  S  P  Source\n";
        st_k.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "S".into(),
                labels: vec!["S".into()],
                directions: vec!["passive".into()],
                page: Some(3),
                ..Default::default()
            },
            Seen {
                number: "2".into(),
                name: "S".into(),
                labels: vec!["S".into()],
                directions: vec!["passive".into()],
                page: Some(3),
                ..Default::default()
            },
            Seen {
                number: "3".into(),
                name: "S".into(),
                labels: vec!["S".into()],
                directions: vec!["passive".into()],
                page: Some(3),
                ..Default::default()
            },
        ];
        assert_eq!(
            not_on_page(&st_k, fet_p),
            None,
            "identical paralleled MOSFET S(1,2,3) must stay allowed"
        );
        Ok(())
    }

    #[test]
    fn rc2_must_fix_3_shared_pin_names_and_cross_chunk_variant_refusal()
    -> Result<(), Box<dyn std::error::Error>> {
        // 1. Shared signal pin names with differing functions/notes (`MAIN TERM.`, `CT`,
        //    `GAIN`, `OFFSET NULL`, `D+`, `I/O1`, `RG`, `PHOTOCELL`, `I`) MUST be accepted!
        let mut st = crate::tests::started("TriacAndAmp")?;
        st.pages.pin_table = 2;
        let shared_page = "=== page 2 ===\n1  MAIN TERM.  P  Main terminal 1\n2  MAIN TERM.  P  Main terminal 2\n3  CT  P  Center tap A\n4  CT  P  Center tap B\n5  I  I  Current sense A (I'm in prose, I/O)\n6  I  I  Current sense B\n";
        st.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "MAIN TERM.".into(),
                labels: vec!["MT1".into()],
                directions: vec!["passive".into()],
                note: Some("Main terminal 1".into()),
                page: Some(2),
                ..Default::default()
            },
            Seen {
                number: "2".into(),
                name: "MAIN TERM.".into(),
                labels: vec!["MT2".into()],
                directions: vec!["passive".into()],
                note: Some("Main terminal 2".into()),
                page: Some(2),
                ..Default::default()
            },
            Seen {
                number: "3".into(),
                name: "CT".into(),
                labels: vec!["CTA".into()],
                directions: vec!["passive".into()],
                note: Some("Center tap A".into()),
                page: Some(2),
                ..Default::default()
            },
            Seen {
                number: "4".into(),
                name: "CT".into(),
                labels: vec!["CTB".into()],
                directions: vec!["passive".into()],
                note: Some("Center tap B".into()),
                page: Some(2),
                ..Default::default()
            },
            Seen {
                number: "5".into(),
                name: "I".into(),
                labels: vec!["IA".into()],
                directions: vec!["input".into()],
                page: Some(2),
                ..Default::default()
            },
            Seen {
                number: "6".into(),
                name: "I".into(),
                labels: vec!["IB".into()],
                directions: vec!["input".into()],
                page: Some(2),
                ..Default::default()
            },
        ];
        assert_eq!(
            not_on_page(&st, shared_page),
            None,
            "genuine shared pin names (MAIN TERM., CT, 1-letter I with prose I'm) must pass"
        );

        // 2. Cross-chunk `0022` `QH` (chunk 1) vs `QH` (chunk 2) when page prints `QH'` MUST be refused
        //    even with identical notes/functions!
        let mut st_cc = crate::tests::started("TI SN74HC595")?;
        st_cc.pages.pin_table = 3;
        st_cc.terminals = 16;
        st_cc.chunk_rows = vec![Seen {
            number: "9".into(),
            name: "QH".into(),
            labels: vec!["QH".into()],
            directions: vec!["output".into()],
            page: Some(3),
            ..Default::default()
        }];
        let _ = written(&mut st_cc);
        assert!(
            st_cc
                .committed_pins
                .iter()
                .any(|(n, name, _)| n == "9" && name == "QH"),
            "written() must commit chunk pins into state.committed_pins"
        );
        // Chunk 2 submits pin 7 as `QH` while page prints `7  QH'  O  Serial output`.
        st_cc.chunk_rows = vec![Seen {
            number: "7".into(),
            name: "QH".into(),
            labels: vec!["QH".into()],
            directions: vec!["output".into()],
            page: Some(3),
            ..Default::default()
        }];
        let qh_prime_page = "=== page 3 ===\n7  QH'  O  Serial output\n9  QH  O  Serial output\n";
        assert!(
            not_on_page(&st_cc, qh_prime_page).is_some(),
            "cross-chunk duplicate QH when page prints QH' must be refused"
        );
        // Also catches Unicode prime `\u{2032}`, curly apostrophe `\u{2019}`, overbar, and `/QH` / `QH_N`.
        for variant_line in [
            "=== page 3 ===\n7  QH\u{2032}  O\n9  QH  O\n",
            "=== page 3 ===\n7  QH\u{2019}  O\n9  QH  O\n",
            "=== page 3 ===\n7  /QH  O\n9  QH  O\n",
            "=== page 3 ===\n7  QH_N  O\n9  QH  O\n",
            "=== page 3 ===\n7  Q\u{0305}H\u{0305}  O\n9  QH  O\n",
        ] {
            assert!(
                not_on_page(&st_cc, variant_line).is_some(),
                "variant line {variant_line:?} must refuse duplicate QH"
            );
        }
        // `pins::start` clears `committed_pins`.
        st_cc.package_id = 1;
        let _ = start(&mut st_cc);
        assert!(st_cc.committed_pins.is_empty());
        Ok(())
    }

    #[test]
    fn rc2_must_fix_5_overbar_without_active_low_wording_and_power_guard()
    -> Result<(), Box<dyn std::error::Error>> {
        let eeprom_page = "=== page 4 ===\n1  VDD  P  Supply\n2  GND  P  Ground\n3  WC  I  Write control\n4  RESET  I  Reset input\n";

        // 1. Vision host: `~{WC}` and `~{RESET}` with bare names in text (no "active low" wording)
        //    trigger `pin-page-image`, preserve the overbar note in `page_image_replied`, and then
        //    mark ONLY the overbar rows `Unverified` / `page_image` / `overbar-on-page: false`
        //    while keeping normal rows `Settled` / `model`!
        let mut st_vis = crate::tests::started("ST M24C64")?;
        st_vis.host_vision = true;
        st_vis.terminals = 8;
        st_vis.pages.document = "m24c64.pdf".into();
        st_vis.pages.pin_table = 4;
        st_vis.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "VDD".into(),
                code: "P".into(),
                directions: vec!["power_input".into()],
                page: Some(4),
                ..Default::default()
            },
            Seen {
                number: "3".into(),
                name: "~{WC}".into(),
                code: "I".into(),
                directions: vec!["input".into()],
                page: Some(4),
                ..Default::default()
            },
            Seen {
                number: "4".into(),
                name: "~{RESET}".into(),
                code: "I".into(),
                directions: vec!["input".into()],
                page: Some(4),
                ..Default::default()
            },
        ];
        let reqs1 = handle_cite(&mut st_vis, eeprom_page, true);
        assert!(
            reqs1.iter().any(
                |r| matches!(r, Request::Call { entry, .. } if entry == "assist.document_page")
            ),
            "vision host must request pin-page-image for unverified overbar rows: {reqs1:?}"
        );
        assert_eq!(st_vis.pin_image_pages, vec![4]);
        assert!(st_vis.note.to_ascii_lowercase().contains("overbar"));

        let reqs2 = page_image_replied(&mut st_vis, "blob:img4".into(), None);
        assert!(
            reqs2
                .iter()
                .any(|r| matches!(r, Request::Model { prompt, .. } if prompt == "pin-table"))
        );
        assert!(
            st_vis.note.to_ascii_lowercase().contains("overbar"),
            "page_image_replied must preserve overbar-confirmation note: {}",
            st_vis.note
        );

        st_vis.pin_page_image_read = true;
        let reqs3 = handle_cite(&mut st_vis, eeprom_page, true);
        let decs: Vec<_> = reqs3
            .iter()
            .flat_map(|r| match r {
                Request::Record { decisions } => decisions.iter(),
                _ => [].iter(),
            })
            .collect();
        let d_vdd = decs
            .iter()
            .find(|d| d.id == "pin/1")
            .ok_or("missing pin/1")?;
        let d_wc = decs
            .iter()
            .find(|d| d.id == "pin/3")
            .ok_or("missing pin/3")?;
        assert_eq!(d_vdd.status, Status::Settled);
        assert_eq!(d_vdd.answer.as_ref().map(|a| a.by.as_str()), Some("model"));
        assert_eq!(d_wc.status, Status::Unverified);
        assert_eq!(
            d_wc.answer.as_ref().map(|a| a.by.as_str()),
            Some("page_image")
        );
        assert!(d_wc.answer.as_ref().is_some_and(|a| {
            a.confidence == Confidence::Low
                && a.verified
                    .iter()
                    .any(|v| v.by == "overbar-on-page" && !v.ok)
        }));
        assert!(
            st_vis
                .review_notes
                .iter()
                .any(|n| n.code == "pin.overbar_unverified"),
            "must flag pin.overbar_unverified: {:?}",
            st_vis.review_notes
        );

        // 2. Non-vision host: advances directly with `by = "model"` and `overbar-on-page: false`.
        let mut st_novis = crate::tests::started("ST M24C64")?;
        st_novis.host_vision = false;
        st_novis.terminals = 8;
        st_novis.pages.document = "m24c64.pdf".into();
        st_novis.pages.pin_table = 4;
        st_novis.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "VDD".into(),
                code: "P".into(),
                directions: vec!["power_input".into()],
                page: Some(4),
                ..Default::default()
            },
            Seen {
                number: "3".into(),
                name: "~{WC}".into(),
                code: "I".into(),
                directions: vec!["input".into()],
                page: Some(4),
                ..Default::default()
            },
        ];
        let reqs_nv = handle_cite(&mut st_novis, eeprom_page, true);
        let decs_nv: Vec<_> = reqs_nv
            .iter()
            .flat_map(|r| match r {
                Request::Record { decisions } => decisions.iter(),
                _ => [].iter(),
            })
            .collect();
        let d_wc_nv = decs_nv
            .iter()
            .find(|d| d.id == "pin/3")
            .ok_or("missing pin/3 (no vision)")?;
        assert_eq!(d_wc_nv.status, Status::Unverified);
        assert_eq!(
            d_wc_nv.answer.as_ref().map(|a| a.by.as_str()),
            Some("model")
        );
        assert!(d_wc_nv.answer.as_ref().is_some_and(|a| {
            a.verified
                .iter()
                .any(|v| v.by == "overbar-on-page" && !v.ok)
        }));

        // 3. Power/ground overbars (`~{GND}`, `~{VCC}`), malformed `~{ENABLE`, and `active_high`
        //    must remain STRICTLY REFUSED (never trigger `pin-page-image` or `overbar_unverified`).
        for (num, bad_name, pol, dir) in [
            ("2", "~{GND}", None, "power_input"),
            ("1", "~{VDD}", None, "power_input"),
            ("3", "~{WC", None, "input"),
            ("3", "~{WC}", Some("active_high"), "input"),
        ] {
            let mut st_bad = crate::tests::started("ST M24C64")?;
            st_bad.host_vision = true;
            st_bad.attempts_pins = 3;
            st_bad.chunk_attempt = 1;
            st_bad.pages.pin_table = 4;
            st_bad.chunk_rows = vec![Seen {
                number: num.into(),
                name: bad_name.into(),
                polarity: pol.map(String::from),
                directions: vec![dir.into()],
                page: Some(4),
                ..Default::default()
            }];
            let reqs_bad = handle_cite(&mut st_bad, eeprom_page, true);
            assert!(
                reqs_bad
                    .iter()
                    .any(|r| matches!(r, Request::Model { prompt, .. } if prompt == "pin-table")),
                "invalid overbar {bad_name} (pol={pol:?}) must be strictly refused: {reqs_bad:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn rc2_must_fix_6_unnamed_publishable_1421_table_hardening_and_grouped_flag()
    -> Result<(), Box<dyn std::error::Error>> {
        // 1. Unnamed terminals default to `electrical` with passive function and printable
        //    `EditPin.name == number`, skip `pin-vote`, stay Unverified, and group into 1 flag.
        let mut st = crate::tests::started("Switch9Pin")?;
        st.code = "SW-9".into();
        st.terminals = 9;
        st.pages.document = "sw.pdf".into();
        st.pages.pin_table = 1;
        let chunk_json = r#"{
            "peripherals": [],
            "pins": [
                {"number":"2","name":"","unnamed":true,"type":"","note":"Mechanical switch terminal 2","functions":[]},
                {"number":"3","name":"","unnamed":true,"type":"","class":"device_nc","note":"Unconnected terminal 3","functions":[]},
                {"number":"4","name":"","unnamed":true,"type":"","class":"reserved","note":"Reserved terminal 4","functions":[]}
            ]
        }"#;
        let edited = edit_params(&st, chunk_json)?;
        assert!(
            edited.params.contains(r#""name":"2""#),
            "EditPin.name must use terminal number: {}",
            edited.params
        );
        assert!(
            edited.params.contains(r#""class":"electrical""#),
            "unnamed default class must be electrical: {}",
            edited.params
        );
        assert!(
            edited.params.contains(r#""direction":"passive""#),
            "unnamed electrical must synthesize passive fn: {}",
            edited.params
        );
        assert!(
            edited.params.contains(r#""name":"3""#)
                && edited.params.contains(r#""class":"device_nc""#)
        );
        assert!(
            edited.params.contains(r#""name":"4""#)
                && edited.params.contains(r#""class":"reserved""#)
        );
        assert_eq!(edited.seen[0].name, "");
        assert!(edited.seen[0].unnamed);
        assert!(
            type_check(&st, &edited.seen[0]).0,
            "unnamed terminal must skip pin-vote"
        );
        st.chunk_rows = edited.seen;
        let _ = check_errata_and_advance(&mut st, "=== page 1 ===\nMechanical drawing only\n");
        let unnamed_flags: Vec<_> = st
            .review_notes
            .iter()
            .filter(|n| n.code == "pin.unnamed_terminal")
            .collect();
        assert_eq!(
            unnamed_flags.len(),
            1,
            "multiple unnamed terminals must collapse into ONE summary flag: {unnamed_flags:?}"
        );
        assert_eq!(unnamed_flags[0].pin, None);
        assert!(
            unnamed_flags[0].message.contains("2, 3, 4"),
            "grouped unnamed flag must list all terminal numbers: {}",
            unnamed_flags[0].message
        );

        // 2. `1421` table hardening: `5 AMPS MAX`, `NTS 16`, `182-YYY-1`, and mixed single rows
        //    must NOT be misclassified as a structured pin table!
        let drawing_1421 = "\
5 AMPS MAX
NTS 16
182-YYY-1 2
DWG 2
100 OHMS MAX
3 AC MAX
";
        assert!(
            !has_structured_pin_table_rows(drawing_1421, 9),
            "1421 mechanical drawing text must not trigger structured pin table detection"
        );
        let mixed_orient = "1 SIGA\nSIGB 2\n";
        assert!(
            !has_structured_pin_table_rows(mixed_orient, 4),
            "mixed single <num><ident> + single <ident><num> must not count as 2 same-orientation rows"
        );
        let same_orient = "1 SIGA\n2 SIGB\n";
        assert!(
            has_structured_pin_table_rows(same_orient, 4),
            "2 same-orientation rows must still be detected"
        );
        Ok(())
    }

    #[test]
    fn rc2_misc_1525_0404_f3_newline_and_f9_drawing_only() -> Result<(), Box<dyn std::error::Error>>
    {
        // 1. `1525` `-In`: accepted on `−In` / `–In` / `- In` pages!
        let mut st_1525 = crate::tests::started("OpAmp1525")?;
        st_1525.pages.pin_table = 2;
        st_1525.chunk_rows = vec![Seen {
            number: "2".into(),
            name: "-In".into(),
            page: Some(2),
            ..Default::default()
        }];
        assert_eq!(
            not_on_page(&st_1525, "=== page 2 ===\n2  \u{2212}In  I\n"),
            None
        );
        assert_eq!(not_on_page(&st_1525, "=== page 2 ===\n2  -  In  I\n"), None);

        // 2. F3 mid-word newline wraps (`PC14-\nOSC32_I\nN`) accepted; `IN1\nIN2` and sibling
        //    `IN1_A\nIN2_B` strictly rejected!
        let mut st_f3 = crate::tests::started("STM32")?;
        st_f3.pages.pin_table = 5;
        st_f3.chunk_rows = vec![Seen {
            number: "3".into(),
            name: "PC14-OSC32_IN".into(),
            page: Some(5),
            ..Default::default()
        }];
        assert_eq!(
            not_on_page(&st_f3, "=== page 5 ===\n3  PC14-\nOSC32_I\nN  I/O\n"),
            None,
            "mid-word wrap PC14-\\nOSC32_I\\nN must match"
        );
        st_f3.chunk_rows = vec![Seen {
            number: "1".into(),
            name: "IN1IN2".into(),
            page: Some(5),
            ..Default::default()
        }];
        assert!(
            not_on_page(&st_f3, "=== page 5 ===\n1  IN1\n2  IN2\n").is_some(),
            "non-compound IN1\\nIN2 join must be rejected"
        );
        st_f3.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "IN1_A".into(),
                page: Some(5),
                ..Default::default()
            },
            Seen {
                number: "2".into(),
                name: "IN2_B".into(),
                page: Some(5),
                ..Default::default()
            },
            Seen {
                number: "3".into(),
                name: "IN1_AIN2_B".into(),
                page: Some(5),
                ..Default::default()
            },
        ];
        assert!(
            not_on_page(&st_f3, "=== page 5 ===\nIN1_A\nIN2_B\n").is_some(),
            "newline join matching sibling pin names must be rejected"
        );

        // 3. F9 drawing-only `1102`: unrelated structured numbers (`10 Foo`, `12 Bar`) with 0
        //    matched names and < half overlap with pins 1..8 returns `true`, while overlapping
        //    table (`1..4`) returns `false`!
        let mut st_1102 = crate::tests::started("Conn1102")?;
        st_1102.terminals = 16;
        st_1102.pages.pin_table = 1;
        st_1102.chunk_rows = (1..=8)
            .map(|n| Seen {
                number: n.to_string(),
                name: format!("PIN_LABEL_{n}"),
                page: Some(1),
                ..Default::default()
            })
            .collect();
        let unrelated_page = "=== page 1 ===\nMechanical drawing\n10 REV_A\n12 REV_B\nNotes: see dimensional outline on figure 1 for pin arrangement.\n";
        assert!(
            page_lacks_usable_pin_table(&st_1102, unrelated_page),
            "unrelated structured numbers with 0 overlap must not block page_image fallback"
        );
        let overlapping_page = "=== page 1 ===\nPin Table Summary for Connector Device\n1 REAL_A Power supply input terminal\n2 REAL_B Ground return terminal\n3 REAL_C Clock input signal\n4 REAL_D Data input signal\n5 REAL_E Output enable control\n";
        assert!(
            !page_lacks_usable_pin_table(&st_1102, overlapping_page),
            "overlapping structured pin table (>= half of chunk pin numbers) must refuse invented names"
        );

        // 4. `0404` Row 62 oversized multi-pin edit split (`MoreEdit::Peripherals` + `MoreEdit::Upsert`).
        #[derive(Serialize)]
        #[serde(crate = "sparksmith_generator_sdk::step::serde")]
        struct BigFn {
            label: String,
            direction: &'static str,
            signal: &'static str,
            drive: &'static str,
            peripheral: String,
            role: String,
            mux: String,
            mux_table: &'static str,
        }
        #[derive(Serialize)]
        #[serde(crate = "sparksmith_generator_sdk::step::serde")]
        struct BigRole {
            label: String,
            capacity: u16,
            signal: String,
        }
        #[derive(Serialize)]
        #[serde(crate = "sparksmith_generator_sdk::step::serde")]
        struct BigPeriph {
            label: String,
            kind: &'static str,
            roles: Vec<BigRole>,
        }
        #[derive(Serialize)]
        #[serde(crate = "sparksmith_generator_sdk::step::serde")]
        struct BigPin {
            number: &'static str,
            name: &'static str,
            #[serde(rename = "type")]
            kind: &'static str,
            page: u32,
            note: String,
            functions: Vec<BigFn>,
        }
        #[derive(Serialize)]
        #[serde(crate = "sparksmith_generator_sdk::step::serde")]
        struct BigChunk {
            peripherals: Vec<BigPeriph>,
            pins: Vec<BigPin>,
        }

        let mut st_0404 = crate::tests::started("STM32Big")?;
        st_0404.code = "LQFP100".into();
        st_0404.terminals = 100;
        st_0404.pages.document = "big.pdf".into();
        st_0404.pages.pin_table = 10;
        st_0404.pin_doc = "doc:1".into();
        st_0404.chunk = 61;
        st_0404.rows_per = 1; // Halved down to 1-row span: Row 62..62!

        let long_note = "N".repeat(600);
        let make_fns = |prefix: &str| -> Vec<BigFn> {
            (0..12)
                .map(|i| BigFn {
                    label: format!("{prefix}_FN_{i}"),
                    direction: "bidirectional",
                    signal: "digital",
                    drive: "push_pull",
                    peripheral: format!("PERIPH_{i}"),
                    role: format!("ROLE_{i}"),
                    mux: format!("AF{i}"),
                    mux_table: "AFIO_TABLE_LONG_NAME",
                })
                .collect()
        };
        let peripherals: Vec<BigPeriph> = (0..16)
            .map(|i| BigPeriph {
                label: format!("PERIPH_{i}"),
                kind: "spi",
                roles: vec![BigRole {
                    label: format!("ROLE_{i}"),
                    capacity: 1,
                    signal: format!("SIG_{i}"),
                }],
            })
            .collect();
        let big_chunk = crate::json(&BigChunk {
            peripherals,
            pins: vec![
                BigPin {
                    number: "62",
                    name: "PB10",
                    kind: "I/O",
                    page: 10,
                    note: long_note.clone(),
                    functions: make_fns("PB10"),
                },
                BigPin {
                    number: "63",
                    name: "PB11",
                    kind: "I/O",
                    page: 10,
                    note: long_note.clone(),
                    functions: make_fns("PB11"),
                },
                BigPin {
                    number: "64",
                    name: "PB12",
                    kind: "I/O",
                    page: 10,
                    note: long_note.clone(),
                    functions: make_fns("PB12"),
                },
                BigPin {
                    number: "65",
                    name: "PB13",
                    kind: "I/O",
                    page: 10,
                    note: long_note,
                    functions: make_fns("PB13"),
                },
            ],
        });
        let edited_big = edit_params(&st_0404, &big_chunk)?;
        assert!(
            edited_big.params.len() <= EDIT_BYTES,
            "oversized 1-row-span multi-pin edit must split below EDIT_BYTES ({} > {EDIT_BYTES})",
            edited_big.params.len()
        );
        assert!(
            edited_big.more >= 2,
            "must emit follow-up Peripherals/Upsert edits: more={}",
            edited_big.more
        );

        // Replay every follow-up edit through `more_params` and verify Upsert payload is emitted.
        st_0404.pin_kept = edited_big.kept;
        st_0404.pin_more = edited_big.more;
        let view = format!("{{\"\":{big_chunk}}}");
        let mut saw_upsert = false;
        for sent in 0..=st_0404.pin_more {
            st_0404.pin_more_sent = sent;
            let payload = more_params(&st_0404, &view, false)?;
            assert!(
                payload.len() <= EDIT_BYTES + 256,
                "follow-up edit {sent} must stay bounded: len={}",
                payload.len()
            );
            if sent > 0 && payload.contains(r#""upsert""#) {
                saw_upsert = true;
            }
        }
        assert!(
            saw_upsert,
            "follow-up edits must include MoreEdit::Upsert for split pins"
        );
        Ok(())
    }

    #[test]
    fn rc3_2_unnamed_decision_dash_rename_case_sensitive_dup_and_paren_wrap()
    -> Result<(), Box<dyn std::error::Error>> {
        // 1. Must Fix #2: `unnamed: true` pin_decision has non-empty value == row.number
        //    and non-empty quote, while staying Unverified / Low / by = "model".
        let mut st_un = crate::tests::started("UnnamedPart")?;
        st_un.pages.document = "un.pdf".into();
        st_un.pages.pin_table = 2;
        let row_un = Seen {
            number: "3".into(),
            name: String::new(),
            unnamed: true,
            page: Some(2),
            ..Default::default()
        };
        let dec = pin_decision(&st_un, &row_un);
        assert_eq!(dec.status, Status::Unverified);
        let ans = dec
            .answer
            .as_ref()
            .ok_or("missing answer on unnamed pin_decision")?;
        assert_eq!(ans.value, "3");
        assert_eq!(ans.by, "model");
        assert_eq!(ans.confidence, Confidence::Low);
        assert!(
            ans.verified
                .iter()
                .any(|v| v.by == "unnamed-terminal" && !v.ok)
        );
        let cand = dec
            .candidates
            .first()
            .ok_or("missing candidate on unnamed pin_decision")?;
        assert_eq!(cand.value, "3");
        let ev = cand
            .evidence
            .first()
            .ok_or("missing evidence on unnamed pin_decision")?;
        assert_eq!(ev.quote, "terminal 3 unnamed in datasheet");

        // 2. Must Fix #4a: `note_renamed` ignores Unicode dash differences (`1D-` vs `1D–`)
        //    while still flagging genuine renames (`IO26` vs `GND`).
        let mut st_ren = crate::tests::started("DashPart")?;
        note_renamed(
            &mut st_ren,
            r#"{"/renamed":["r1: 1D-, now 1D\u2013","r2: 2D\u2014, now 2D-","r3: 3D\u2212, now 3D-"]}"#,
        );
        assert!(
            st_ren.conflicts.is_empty(),
            "dash-only renames must not record conflicts: {}",
            st_ren.conflicts
        );
        note_renamed(&mut st_ren, r#"{"/renamed":["r26: IO26, now GND"]}"#);
        assert!(
            st_ren.conflicts.contains("IO26") && st_ren.conflicts.contains("GND"),
            "genuine rename must still be recorded as conflict: {}",
            st_ren.conflicts
        );

        // 3. Must Fix #4b: `duplicate_pin_refusal` is case-sensitive (`1490` SN74LS47 pin 7 "A"
        //    and pin 13 "a" are distinct), while identical `"QH"` + `"QH"` (`0022`) stays caught.
        let mut st_1490 = crate::tests::started("TI SN74LS47")?;
        st_1490.pages.pin_table = 2;
        let ls47_page = "=== page 2 ===\n7  A  I  BCD input A\n13  a  O  Segment a output (active low, complementary)\n";
        st_1490.chunk_rows = vec![
            Seen {
                number: "7".into(),
                name: "A".into(),
                directions: vec!["input".into()],
                page: Some(2),
                ..Default::default()
            },
            Seen {
                number: "13".into(),
                name: "a".into(),
                polarity: Some("active_low".into()),
                directions: vec!["output".into()],
                page: Some(2),
                ..Default::default()
            },
        ];
        assert_eq!(
            duplicate_pin_refusal(&st_1490, ls47_page),
            None,
            "case-distinct pins \"A\" and \"a\" must not be flagged as duplicates"
        );
        let mut st_0022 = crate::tests::started("TI SN74HC165DR")?;
        st_0022.pages.pin_table = 3;
        let hc165_page =
            "=== page 3 ===\n7  QH  O  Complementary Serial Output\n9  QH  O  Serial Output\n";
        st_0022.chunk_rows = vec![
            Seen {
                number: "7".into(),
                name: "QH".into(),
                directions: vec!["output".into()],
                page: Some(3),
                ..Default::default()
            },
            Seen {
                number: "9".into(),
                name: "QH".into(),
                directions: vec!["output".into()],
                page: Some(3),
                ..Default::default()
            },
        ];
        assert!(
            duplicate_pin_refusal(&st_0022, hc165_page).is_some(),
            "identical case duplicate \"QH\" + \"QH\" must remain refused"
        );

        // 4. Should Fix #3: `matches_name_before_paren` accepts single wrapped newline
        //    `PB3(JTDO/TRACES\nWO)` (`0404`) and rejects `\n\n` or multi-line spans.
        assert!(matches_name_before_paren(
            "55  PB3(JTDO/TRACES\nWO)  I/O",
            "PB3"
        ));
        assert!(!matches_name_before_paren(
            "55  PB3(JTDO/TRACES\n\nWO)  I/O",
            "PB3"
        ));
        assert!(!matches_name_before_paren(
            "55  PB3(JTDO\nTRACE\nSWO)  I/O",
            "PB3"
        ));
        Ok(())
    }

    #[test]
    fn g1a_refuses_grouped_nc_and_reserved_rows_allows_single_hyphenated_and_electrical()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut st = crate::tests::started("Maxim MAX30102")?;
        st.code = "OLGA-14".into();
        st.terminals = 14;
        st.pages.document = "max30102.pdf".into();
        st.pages.pin_table = 12;

        // 1. 0411 MAX30102 grouped reserved N.C. row MUST be refused.
        let grouped_reserved = r#"{
            "peripherals": [],
            "pins": [
                {"number":"1, 5, 6, 7, 8, 14","name":"N.C.","class":"reserved","functions":[]}
            ]
        }"#;
        let Err(err) = edit_params(&st, grouped_reserved) else {
            return Err("grouped reserved N.C. row must be refused".into());
        };
        assert!(
            err.contains("reserved") && err.contains("must not be grouped"),
            "unexpected error: {err}"
        );

        // 2. Range forms on device_nc / reserved (`1-3`, `1~4`, `A1-A4`, implicit NC `5, 6`) MUST be refused.
        for bad_json in [
            r#"{"peripherals":[],"pins":[{"number":"1-3","name":"NC","class":"device_nc","functions":[]}]}"#,
            r#"{"peripherals":[],"pins":[{"number":"1~4","name":"NC","class":"device_nc","functions":[]}]}"#,
            r#"{"peripherals":[],"pins":[{"number":"A1-A4","name":"DNC","class":"reserved","functions":[]}]}"#,
            r#"{"peripherals":[],"pins":[{"number":"5, 6","name":"NC","functions":[]}]}"#,
        ] {
            assert!(
                edit_params(&st, bad_json).is_err(),
                "grouped non-electrical pin row must be refused: {bad_json}"
            );
        }

        // 3. Single hyphenated designations (`NC-1`, `EP-1`, `TAB-A`) on device_nc/reserved MUST pass.
        let single_hyphen = r#"{
            "peripherals": [],
            "pins": [
                {"number":"NC-1","name":"NC","class":"device_nc","functions":[]},
                {"number":"EP-1","name":"N.C.","class":"reserved","functions":[]},
                {"number":"TAB-A","name":"NC","class":"device_nc","functions":[]}
            ]
        }"#;
        let ok = edit_params(&st, single_hyphen)?;
        assert_eq!(ok.seen.len(), 3);

        // 4. Grouped electrical row (`"1, 2"` GND) MUST still pass.
        let grouped_elec = r#"{
            "peripherals": [],
            "pins": [
                {"number":"1, 2","name":"GND","class":"electrical","functions":[{"label":"GND","direction":"power_input","signal":"power"}]}
            ]
        }"#;
        let ok_elec = edit_params(&st, grouped_elec)?;
        assert_eq!(ok_elec.seen.len(), 1);
        Ok(())
    }

    #[test]
    fn g5b_hardens_structured_pin_table_for_1640_and_2507_keeps_real_tables() {
        // 1640 p.1 / p.2 mechanical/CAD callout lines must NOT be misclassified as pin rows.
        let page_1640 = "\
USES 1 EHA-02 & 1 FTSH-EJ)
(POSITION 13, 17, 20 & 25 AVAILABLE WITH
(6 POSITION MINIMUM FOR EJECTOR SHROUD)
(MOLDED: 3 POS MIN; STAKED: 6 POS MIN)
(3 PLCS TYP)
(2 REQ PER ASSEMBLY)
";
        assert!(
            structured_pin_table_row_numbers(page_1640, 25).is_empty(),
            "1640 mechanical callout lines must return empty: {:?}",
            structured_pin_table_row_numbers(page_1640, 25)
        );

        // 2507 p.1 numbered feature/prose bullets must NOT be misclassified as pin rows.
        let page_2507 = "\
Features
1) Built-In Biasing Resistors Enable the Configuration of an Inverter Circuit
2) Built-in bias resistors enable easy circuit design
3) Only the on/off conditions need to be set for operation
";
        assert!(
            structured_pin_table_row_numbers(page_2507, 3).is_empty(),
            "2507 numbered feature bullets must return empty: {:?}",
            structured_pin_table_row_numbers(page_2507, 3)
        );

        // Existing positive pin-table layouts must stay intact.
        assert_eq!(
            structured_pin_table_row_numbers("1 SIGA\n2 SIGB\n", 4),
            vec!["1", "2"]
        );
        assert_eq!(
            structured_pin_table_row_numbers("1 VDD P Supply\n2 GND P Ground\n", 4),
            vec!["1", "2"]
        );
        assert_eq!(
            structured_pin_table_row_numbers("GND 1, 2, 3\nVCC 4, 5, 6\n", 8),
            vec!["1", "4"]
        );
        assert_eq!(
            structured_pin_table_row_numbers("1OE 1 I\n2OE 19 I\n", 20),
            vec!["1", "19"]
        );
    }

    #[test]
    fn g5a_unverified_shared_label_sign_triggers_page_image_and_keeps_text_rows_settled()
    -> Result<(), Box<dyn std::error::Error>> {
        // 2925 LM833DR2G: page text prints `Output 1`, `Inputs 1`, `VEE`, `Inputs 2`, `Output 2`, `VCC`,
        // while `+`/`-` polarity markers are vector artwork missing from extracted text.
        let lm833_page = "=== page 2 ===\nPin Connections\n1 Output 1\n2 Inputs 1\n3 Inputs 1\n4 VEE\n5 Inputs 2\n6 Inputs 2\n7 Output 2\n8 VCC\n";
        let make_rows = || {
            vec![
                Seen {
                    number: "1".into(),
                    name: "Output 1".into(),
                    directions: vec!["output".into()],
                    page: Some(2),
                    ..Default::default()
                },
                Seen {
                    number: "2".into(),
                    name: "Inputs 1 -".into(),
                    directions: vec!["input".into()],
                    page: Some(2),
                    ..Default::default()
                },
                Seen {
                    number: "3".into(),
                    name: "Inputs 1 +".into(),
                    directions: vec!["input".into()],
                    page: Some(2),
                    ..Default::default()
                },
                Seen {
                    number: "4".into(),
                    name: "VEE".into(),
                    directions: vec!["power_input".into()],
                    page: Some(2),
                    ..Default::default()
                },
                Seen {
                    number: "5".into(),
                    name: "Inputs 2 +".into(),
                    directions: vec!["input".into()],
                    page: Some(2),
                    ..Default::default()
                },
                Seen {
                    number: "6".into(),
                    name: "Inputs 2 -".into(),
                    directions: vec!["input".into()],
                    page: Some(2),
                    ..Default::default()
                },
                Seen {
                    number: "7".into(),
                    name: "Output 2".into(),
                    directions: vec!["output".into()],
                    page: Some(2),
                    ..Default::default()
                },
                Seen {
                    number: "8".into(),
                    name: "VCC".into(),
                    directions: vec!["power_input".into()],
                    page: Some(2),
                    ..Default::default()
                },
            ]
        };

        // 1. `not_on_page` stays STRICT (must NOT be weakened).
        let mut st = crate::tests::started("onsemi LM833DR2G")?;
        st.host_vision = true;
        st.terminals = 8;
        st.pages.document = "lm833.pdf".into();
        st.pages.pin_table = 2;
        st.chunk_rows = make_rows();
        assert!(
            not_on_page(&st, lm833_page).is_some(),
            "not_on_page must stay strict when +/- tokens are absent from text"
        );

        // 2. Inside `handle_cite` with `host_vision = true`, requests `pin-page-image` for ONLY page 2.
        let reqs1 = handle_cite(&mut st, lm833_page, true);
        assert!(
            reqs1.iter().any(|r| matches!(r, Request::Call { entry, params, .. } if entry == "assist.document_page" && params.contains("\"page\":2"))),
            "vision host must request pin-page-image for unverified shared-label signs: {reqs1:?}"
        );
        assert_eq!(st.pin_image_pages, vec![2]);

        let reqs2 = page_image_replied(&mut st, "blob:lm833_p2".into(), None);
        assert!(
            reqs2
                .iter()
                .any(|r| matches!(r, Request::Model { prompt, .. } if prompt == "pin-table"))
        );
        assert!(
            st.note.to_ascii_lowercase().contains("sign qualifier"),
            "page_image_replied must preserve sign-qualifier note: {}",
            st.note
        );

        st.pin_page_image_read = true;
        let reqs3 = handle_cite(&mut st, lm833_page, true);
        let decs: Vec<_> = reqs3
            .iter()
            .flat_map(|r| match r {
                Request::Record { decisions } => decisions.iter(),
                _ => [].iter(),
            })
            .collect();
        for settled_id in ["pin/1", "pin/4", "pin/7", "pin/8"] {
            let d = decs.iter().find(|d| d.id == settled_id).ok_or(settled_id)?;
            assert_eq!(d.status, Status::Settled, "{settled_id} must stay Settled");
            assert_eq!(d.answer.as_ref().map(|a| a.by.as_str()), Some("model"));
        }
        for unverified_id in ["pin/2", "pin/3", "pin/5", "pin/6"] {
            let d = decs
                .iter()
                .find(|d| d.id == unverified_id)
                .ok_or(unverified_id)?;
            assert_eq!(
                d.status,
                Status::Unverified,
                "{unverified_id} must be Unverified"
            );
            assert!(d.answer.as_ref().is_some_and(|a| {
                a.by == "page_image"
                    && a.confidence == Confidence::Low
                    && a.verified.iter().any(|v| v.by == "page_image" && !v.ok)
            }));
        }
        assert!(st.review_notes.iter().any(|n| n.code == "pin.page_image"));

        // 3. Negative control: non-vision host MUST strictly refuse shared-label sign without +/- on page.
        let mut st_nv = crate::tests::started("onsemi LM833DR2G")?;
        st_nv.host_vision = false;
        st_nv.attempts_pins = 3;
        st_nv.chunk_attempt = 1;
        st_nv.terminals = 8;
        st_nv.pages.pin_table = 2;
        st_nv.chunk_rows = make_rows();
        let reqs_nv = handle_cite(&mut st_nv, lm833_page, true);
        assert!(
            reqs_nv
                .iter()
                .any(|r| matches!(r, Request::Model { prompt, .. } if prompt == "pin-table")),
            "non-vision host must refuse unverified +/- signs: {reqs_nv:?}"
        );

        // 4. Negative control: unprinted channel `Inputs 3 +` MUST be strictly refused even with vision.
        let mut st_bad = crate::tests::started("onsemi LM833DR2G")?;
        st_bad.host_vision = true;
        st_bad.attempts_pins = 3;
        st_bad.chunk_attempt = 1;
        st_bad.terminals = 8;
        st_bad.pages.pin_table = 2;
        st_bad.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "Output 1".into(),
                page: Some(2),
                ..Default::default()
            },
            Seen {
                number: "3".into(),
                name: "Inputs 3 +".into(),
                page: Some(2),
                ..Default::default()
            },
        ];
        let reqs_bad = handle_cite(&mut st_bad, lm833_page, true);
        assert!(
            reqs_bad
                .iter()
                .any(|r| matches!(r, Request::Model { prompt, .. } if prompt == "pin-table")),
            "unprinted base channel Inputs 3 + must be strictly refused: {reqs_bad:?}"
        );
        Ok(())
    }

    #[test]
    fn g5b_verified_erratum_name_row_enters_page_image_and_refuses_fabricated_quote()
    -> Result<(), Box<dyn std::error::Error>> {
        use sparksmith_generator_sdk::step::wire::Event;

        let mut st = crate::tests::started("TI SN74HCT574DWR")?;
        st.host_vision = true;
        st.code = "SOIC-20".into();
        st.terminals = 4;
        st.attempts_pins = 3;
        st.chunk_attempt = 1;
        st.pages.document = "sn74hct574.pdf".into();
        st.pages.pin_table = 4;
        st.pin_text = "blob:p4_text".into();
        st.sheets = vec![crate::Sheet {
            title: "sn74hct574.pdf".into(),
            pages: 24,
        }];
        st.chunk_rows = vec![
            Seen {
                number: "1".into(),
                name: "OE".into(),
                code: "I".into(),
                labels: vec!["OE".into()],
                directions: vec!["input".into()],
                page: Some(4),
                ..Default::default()
            },
            Seen {
                number: "2".into(),
                name: "1D".into(),
                code: "I".into(),
                labels: vec!["1D".into()],
                directions: vec!["input".into()],
                page: Some(4),
                erratum: Some(PinErratum {
                    reason: "Page 4 table garbles 1D; page 3 pinout diagram labels pin 2 as 1D"
                        .into(),
                    support_page: 3,
                    quote: "1D data input".into(),
                }),
                ..Default::default()
            },
            Seen {
                number: "3".into(),
                name: "GND".into(),
                code: "P".into(),
                labels: vec!["GND".into()],
                directions: vec!["power_input".into()],
                page: Some(4),
                ..Default::default()
            },
            Seen {
                number: "4".into(),
                name: "VCC".into(),
                code: "P".into(),
                labels: vec!["VCC".into()],
                directions: vec!["power_input".into()],
                page: Some(4),
                ..Default::default()
            },
        ];
        st.open.clear();

        // Page 4 prints a normal structured table for OE, GND, VCC, but misprints pin 2 as `D_ERR`.
        let p4_text = "=== page 4 ===\nPin  Name   Type  Description\n1    OE     I     Output enable\n2    D_ERR  I     Garbled input\n3    GND    P     Ground\n4    VCC    P     Supply\n";
        let cite_entry = crate::open(&mut st, "pin-cite", 0);
        let (st_pending, reqs) = crate::step(
            Some(st),
            Event::Reply {
                id: cite_entry.id,
                handle: String::new(),
                view: crate::text_map(&[("/text", p4_text.into())]),
                cut: false,
                refusal: None,
                revision: None,
            },
        )?;
        let err_cite_id = reqs
            .iter()
            .find_map(|r| match r {
                Request::Call {
                    id, entry, params, ..
                } if entry == "assist.document_text" && params.contains("\"pages\":\"3\"") => {
                    Some(*id)
                }
                _ => None,
            })
            .ok_or_else(|| format!("erratum name row must fetch support_page 3 first: {reqs:?}"))?;

        // Negative control: fabricated erratum quote on page 3 MUST be refused and NEVER call assist.document_page!
        let (_st_bad, reqs_bad) = crate::step(
            Some(st_pending.clone()),
            Event::Reply {
                id: err_cite_id,
                handle: String::new(),
                view: crate::text_map(&[(
                    "/text",
                    "=== page 3 ===\nPackage overview only\n".into(),
                )]),
                cut: false,
                refusal: None,
                revision: None,
            },
        )?;
        assert!(
            !reqs_bad.iter().any(
                |r| matches!(r, Request::Call { entry, .. } if entry == "assist.document_page")
            ),
            "fabricated erratum quote must NEVER trigger assist.document_page: {reqs_bad:?}"
        );
        assert!(
            reqs_bad
                .iter()
                .any(|r| matches!(r, Request::Model { prompt, .. } if prompt == "pin-table")),
            "fabricated erratum quote must be refused back to pin-table: {reqs_bad:?}"
        );

        // Positive path: verified erratum quote on page 3 -> triggers `assist.document_page` on page 4!
        let (st_img, reqs_img) = crate::step(
            Some(st_pending),
            Event::Reply {
                id: err_cite_id,
                handle: String::new(),
                view: crate::text_map(&[(
                    "/text",
                    "=== page 3 ===\nPin 2: 1D data input for flip-flop 1.\n".into(),
                )]),
                cut: false,
                refusal: None,
                revision: None,
            },
        )?;
        let img_id = reqs_img
            .iter()
            .find_map(|r| match r {
                Request::Call { id, entry, params, .. }
                    if entry == "assist.document_page" && params.contains("\"page\":4") =>
                {
                    Some(*id)
                }
                _ => None,
            })
            .ok_or_else(|| format!("verified erratum must trigger assist.document_page on pin table page 4: {reqs_img:?}"))?;

        let (mut st_after_img, reqs_model) = crate::step(
            Some(st_img),
            Event::Reply {
                id: img_id,
                handle: "blob:p4_img".into(),
                view: "{}".into(),
                cut: false,
                refusal: None,
                revision: None,
            },
        )?;
        assert!(
            reqs_model.iter().any(|r| matches!(r, Request::Model { prompt, context, .. } if prompt == "pin-table" && context.iter().any(|c| c == "blob:p4_img"))),
            "must re-ask pin-table with rendered page 4 image: {reqs_model:?}"
        );
        assert!(st_after_img.note.to_ascii_lowercase().contains("erratum"));

        // After image read, `pin-cite` verifies erratum again, keeps text rows Settled, and marks
        // erratum row Unverified with BOTH `page_image: false` and `erratum_override: true`!
        st_after_img.pin_page_image_read = true;
        st_after_img.open.clear();
        let cite2 = crate::open(&mut st_after_img, "pin-cite", 0);
        let (st_cite2, reqs_cite2) = crate::step(
            Some(st_after_img),
            Event::Reply {
                id: cite2.id,
                handle: String::new(),
                view: crate::text_map(&[("/text", p4_text.into())]),
                cut: false,
                refusal: None,
                revision: None,
            },
        )?;
        let err_cite2 = reqs_cite2
            .iter()
            .find_map(|r| match r {
                Request::Call {
                    id, entry, params, ..
                } if entry == "assist.document_text" && params.contains("\"pages\":\"3\"") => {
                    Some(*id)
                }
                _ => None,
            })
            .ok_or_else(|| {
                format!(
                    "expected erratum support page verification before advancing: {reqs_cite2:?}"
                )
            })?;
        let (_st_done, reqs_done) = crate::step(
            Some(st_cite2),
            Event::Reply {
                id: err_cite2,
                handle: String::new(),
                view: crate::text_map(&[(
                    "/text",
                    "=== page 3 ===\nPin 2: 1D data input for flip-flop 1.\n".into(),
                )]),
                cut: false,
                refusal: None,
                revision: None,
            },
        )?;
        let decs: Vec<_> = reqs_done
            .iter()
            .flat_map(|r| match r {
                Request::Record { decisions } => decisions.iter(),
                _ => [].iter(),
            })
            .collect();
        let d_oe = decs
            .iter()
            .find(|d| d.id == "pin/1")
            .ok_or("missing pin/1")?;
        let d_1d = decs
            .iter()
            .find(|d| d.id == "pin/2")
            .ok_or("missing pin/2")?;
        assert_eq!(d_oe.status, Status::Settled);
        assert_eq!(d_oe.answer.as_ref().map(|a| a.by.as_str()), Some("model"));
        assert_eq!(d_1d.status, Status::Unverified);
        assert!(d_1d.answer.as_ref().is_some_and(|a| {
            a.by == "page_image"
                && a.confidence == Confidence::Low
                && a.verified.iter().any(|v| v.by == "page_image" && !v.ok)
                && a.verified
                    .iter()
                    .any(|v| v.by == "erratum_override" && v.ok)
        }));
        Ok(())
    }

    #[test]
    fn rc2_cached_handle_cite_handles_multi_overbar_and_unverified_overbar_image_flow()
    -> Result<(), Box<dyn std::error::Error>> {
        // 1. MCP2515-style 20-pin table with 8 KiCad overbarred active-low pins (`1050@r2`):
        //    single-pass CitePageCache settles cleanly on a multi-kilobyte page.
        let mut st = crate::tests::started("Microchip MCP2515")?;
        st.pages.document = "mcp2515.pdf".into();
        st.pages.pin_table = 4;
        st.terminals = 20;
        st.host_vision = true;
        st.chunk_rows = [
            ("1", "TXCAN", "O", false),
            ("2", "RXCAN", "I", false),
            ("3", "CLKOUT", "O", false),
            ("4", "~{TX0RTS}", "I", true),
            ("5", "~{TX1RTS}", "I", true),
            ("6", "NC", "—", false),
            ("7", "~{TX2RTS}", "I", true),
            ("8", "OSC2", "O", false),
            ("9", "OSC1", "I", false),
            ("10", "VSS", "P", false),
            ("11", "~{RX1BF}", "O", true),
            ("12", "~{RX0BF}", "O", true),
            ("13", "~{INT}", "O", true),
            ("14", "SCK", "I", false),
            ("15", "NC", "—", false),
            ("16", "SI", "I", false),
            ("17", "SO", "O", false),
            ("18", "~{CS}", "I", true),
            ("19", "~{RESET}", "I", true),
            ("20", "VDD", "P", false),
        ]
        .into_iter()
        .map(|(num, name, code, active_low)| Seen {
            number: num.into(),
            name: name.into(),
            code: code.into(),
            page: Some(4),
            polarity: active_low.then(|| "active_low".into()),
            note_active_low: active_low,
            ..Seen::default()
        })
        .collect();
        let mut page = String::from(
            "=== page 4 ===\nPIN DESCRIPTION (active-low inputs indicated by overbar)\n",
        );
        for line in [
            "1 TXCAN O Transmit output pin to CAN bus",
            "2 RXCAN I Receive input pin from CAN bus",
            "3 CLKOUT O Clock output pin",
            "4 TX0RTS I Request-to-send input, active low",
            "5 TX1RTS I Request-to-send input, active low",
            "6 NC — No internal connection",
            "7 TX2RTS I Request-to-send input, active low",
            "8 OSC2 O Oscillator output",
            "9 OSC1 I Oscillator input",
            "10 VSS P Ground reference",
            "11 RX1BF O Receive buffer 1 full interrupt, active low",
            "12 RX0BF O Receive buffer 0 full interrupt, active low",
            "13 INT O Interrupt output, active low",
            "14 SCK I Clock input for SPI interface",
            "15 NC — No internal connection",
            "16 SI I Data input for SPI interface",
            "17 SO O Data output for SPI interface",
            "18 CS I Chip select input for SPI interface, active low",
            "19 RESET I Active-low reset input",
            "20 VDD P Positive supply",
        ] {
            page.push_str(line);
            page.push('\n');
        }
        assert_eq!(not_on_page(&st, &page), None);

        // 2. AD8232-style bare-name overbar page (`2160@r1`, no "active low" wording):
        //    first cite requests `assist.document_page`; second cite after image read accepts
        //    with `overbar_unverified = true` on `~{SDN}` and `AC/~{DC}` only!
        let mut st_ad = crate::tests::started("Analog Devices AD8232")?;
        st_ad.pages.document = "ad8232.pdf".into();
        st_ad.pages.pin_table = 8;
        st_ad.terminals = 4;
        st_ad.host_vision = true;
        st_ad.chunk_rows = [
            ("1", "HPDRIVE"),
            ("13", "~{SDN}"),
            ("14", "AC/~{DC}"),
            ("16", "GND"),
        ]
        .into_iter()
        .map(|(num, name)| Seen {
            number: num.into(),
            name: name.into(),
            page: Some(8),
            ..Seen::default()
        })
        .collect();
        let ad_page = "=== page 8 ===\n1 HPDRIVE Amplifier output\n13 SDN Shutdown control\n14 AC/DC Lead-off mode\n16 GND Ground\n";
        let reqs1 = handle_cite(&mut st_ad, ad_page, true);
        assert!(
            reqs1.iter().any(
                |r| matches!(r, Request::Call { entry, .. } if entry == "assist.document_page")
            ),
            "unverified overbars must escalate to page image: {reqs1:?}"
        );
        st_ad.pin_page_image_read = true;
        st_ad.pin_images = vec!["blob:p8".into()];
        let reqs2 = handle_cite(&mut st_ad, ad_page, true);
        assert!(st_ad.any_pin_page_image);
        assert!(
            st_ad
                .review_notes
                .iter()
                .any(|n| n.code == "pin.overbar_unverified"),
            "expected pin.overbar_unverified flag: {:?}",
            st_ad.review_notes
        );
        let decs: Vec<_> = reqs2
            .iter()
            .flat_map(|r| match r {
                Request::Record { decisions } => decisions.iter(),
                _ => [].iter(),
            })
            .collect();
        let status_of = |id: &str| decs.iter().find(|d| d.id == id).map(|d| d.status);
        assert_eq!(status_of("pin/1"), Some(Status::Settled));
        assert_eq!(status_of("pin/13"), Some(Status::Unverified));
        assert_eq!(status_of("pin/14"), Some(Status::Unverified));
        assert_eq!(status_of("pin/16"), Some(Status::Settled));
        Ok(())
    }
}
