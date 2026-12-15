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
/// Most functions one row lists (`library.pinout_preview`'s bound).
const MAX_FUNCTIONS: usize = 32;
/// The directions a pinout function takes.
const DIRECTIONS: [&str; 6] = [
    "input",
    "output",
    "bidirectional",
    "passive",
    "power_input",
    "power_output",
];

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
    note: Option<String>,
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
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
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
    max_rate_khz: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_edge_ps: Option<u32>,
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
    name: &'a str,
    class: &'static str,
    functions: Vec<Function>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gpio: Option<Gpio>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    options: Option<Options>,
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
        page: page.unwrap_or(state.pages.pin_table),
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
    page: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gpio: Option<Gpio>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    options: Option<Options>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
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

/// Why the rows of a chunk are not as the page prints them: each name and
/// type that is not on the pin table's page. None when every one is.
pub fn not_on_page(state: &State, text: &str) -> Option<String> {
    let mut missing = Vec::new();
    let pages = crate::rules::sections(text);
    for row in &state.chunk_rows {
        let text = match row.page {
            Some(page) if !pages.is_empty() => {
                pages.get(&page).map(String::as_str).unwrap_or_default()
            }
            _ => text,
        };
        if !printed(text, &row.name) {
            missing.push(format!("pin {}'s name {}", row.number, row.name));
        }
        if !no_type(&row.code) && !printed(text, &row.code) {
            missing.push(format!("pin {}'s type {}", row.number, row.code));
        }
    }
    (!missing.is_empty()).then(|| {
        format!(
            "Not printed on {} as given: {}. Give each name and type exactly as the pin table prints them.",
            state.pages.pin_pages_words(),
            missing.join(", ")
        )
    })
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
            let mut made = vec![pin_decision(state, row)];
            made.extend(direction_decisions(
                state,
                row,
                "model",
                ok,
                vec![verified("type-direction", ok, &cut(note))],
            ));
            made
        })
        .collect()
}

/// Whether the printed type settles the row's directions, and why not.
pub fn type_check(state: &State, row: &Seen) -> (bool, String) {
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
    let mut evidence = page(state, &row.name);
    evidence.page = row.page.unwrap_or(evidence.page);
    if !no_type(&row.code) {
        evidence.location = "pin table, type".into();
        evidence.quote = row.code.clone();
    }
    evidence
}

/// `pin/<n>`: the pin's name, with its printed type as evidence. Both were
/// found on the cited page as printed, so it is settled.
fn pin_decision(state: &State, row: &Seen) -> crate::Decision {
    let (verified_list, confidence, status) = if state.pin_page_blind {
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
        )
    } else {
        (
            vec![verified("on-page", true, "")],
            Confidence::Medium,
            Status::Settled,
        )
    };
    let mut made = decision(
        &format!("pin/{}", row.number),
        KIND_PINS,
        cut(format!("What is pin {} of {}?", row.number, state.part)),
        Answer {
            value: row.name.clone(),
            by: "model".into(),
            why: cut(format!(
                "Read off {} of {}; type {} as printed.",
                state.pages.pin_pages_words(),
                state.pages.document,
                row.code
            )),
            verified: verified_list,
            confidence,
            usage: Usage::default(),
            revision: 0,
        },
        status,
    );
    made.candidates = vec![Candidate {
        value: row.name.clone(),
        title: cut(format!("{} (type {})", row.name, row.code)),
        evidence: vec![printed_evidence(state, row)],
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
                    why: cut(format!(
                        "Pin {} ({}) is printed as type {} on {} of {}.",
                        row.number,
                        row.name,
                        row.code,
                        state.pages.pin_pages_words(),
                        state.pages.document
                    )),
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
            let evidence = match (own, table) {
                (Some(code), Some(table)) => Evidence {
                    source: Source::Document,
                    reference: table.document.clone(),
                    page: table.page,
                    location: "function table, type".into(),
                    quote: code.clone(),
                },
                _ => printed_evidence(state, row),
            };
            made.candidates = vec![Candidate {
                value: direction.clone(),
                title: cut(format!("{label}: {direction}")),
                evidence: vec![evidence],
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

/// A chunk's rows as `assist.pinout_edit` takes them.
pub struct Edited {
    /// The first edit's parameters.
    pub params: String,
    /// How many of a too-large row's functions the first edit carries
    /// (all of them when the row fits).
    pub kept: u32,
    /// How many edits add the row's other functions after it.
    pub more: u32,
    pub seen: Vec<Seen>,
}

/// The rows of a chunk as `assist.pinout_edit` takes them, or why the
/// answer is refused, in words the model reads.
pub fn edit_params(state: &State, answer: &str) -> Result<Edited, String> {
    let chunk: Chunk = codec::read(answer.as_bytes(), limits::EVENT_BYTES)
        .map_err(|e| format!("The answer does not read as rows: {e}."))?;
    let (params, kept, more, seen) = chunk_edit(state, &chunk, None)?;
    Ok(Edited {
        params,
        kept,
        more: u32::try_from(more.len()).unwrap_or(u32::MAX),
        seen,
    })
}

/// The next edit of a row too large for one, from its answer read again
/// (`view`, the reply to `pin-reread`): the first edit with the functions
/// that fit, then each that adds more. The row is split where it was when
/// the answer came, so each edit carries the functions it did then.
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
    let (first, _, more, _) = chunk_edit(state, &again.chunk, Some(state.pin_kept))?;
    let Some(at) = state.pin_more_sent.checked_sub(1) else {
        return Ok(first);
    };
    let functions = more
        .get(usize::try_from(at).unwrap_or(usize::MAX))
        .ok_or("The rows' answer read again has fewer functions than it had.")?;
    // Keys in canonical order: doc, then pins.
    Ok(format!(
        "{{\"doc\":{{\"handle\":{}}},\"pins\":{{\"add_functions\":{functions}}}}}",
        json(&state.pin_doc)
    ))
}

/// A chunk's first edit, how many of a too-large row's functions it keeps,
/// the edits (function lists) that add the rest, and the rows seen. With
/// `kept`, the row is split there, as it was when the answer first came.
fn chunk_edit(
    state: &State,
    chunk: &Chunk,
    kept: Option<u32>,
) -> Result<(String, u32, Vec<String>, Vec<Seen>), String> {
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
        if number.is_empty() || row.name.trim().is_empty() {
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
        if let Some(page) = row.page
            && !(state.pages.pin_table..=state.pages.pin_table_last.max(state.pages.pin_table))
                .contains(&page)
        {
            return Err(format!(
                "Pin {number}: page {page} is outside the pin table."
            ));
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
        for function in &row.functions {
            let direction = function.direction.trim();
            if !DIRECTIONS.contains(&direction) {
                return Err(format!(
                    "Pin {number}, function {}: the direction is one of {}, not \"{direction}\".",
                    function.label,
                    DIRECTIONS.join(", ")
                ));
            }
            // The direction the function's own printed type allows, read
            // strictly (a type that reads both ways is bidirectional).
            let own = function.code.trim();
            if !own.is_empty()
                && let Some(allowed) = state.fn_map.get(own)
                && !allowed.iter().any(|a| a == direction)
            {
                return Err(format!(
                    "Pin {number} ({}): its function {} is printed as type {own}, which allows {}: it cannot be {direction}.",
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
            {
                return Err(format!(
                    "Pin {number} ({}) is printed as type {code}, which allows {}: its function {} cannot be {direction}.",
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
        let class = match (row.class.as_str(), functions.is_empty()) {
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
        };
        if class != "electrical" && (row.gpio.is_some() || row.options.is_some()) {
            return Err(format!(
                "Pin {number}: only electrical pins take GPIO or options."
            ));
        }
        let mut read = Seen {
            number: number.clone(),
            name: row.name.trim().to_string(),
            code: row.code.trim().to_string(),
            labels: functions.iter().map(|f| f.label.clone()).collect(),
            codes: codes.iter().map(|c| (*c).to_string()).collect(),
            pages: cited,
            directions: functions.iter().map(|f| f.direction.clone()).collect(),
            page: row.page,
            ..Seen::default()
        };
        if !type_check(state, &read).0 {
            read.functions = functions.clone();
            read.gpio = row.gpio.clone();
            read.options = row.options.clone();
            read.note = row.note.clone();
        }
        seen.push(read);
        pins.push(EditPin {
            row: row_key(&number),
            number: BTreeMap::from([(state.code.as_str(), number)]),
            name: row.name.trim(),
            class,
            functions,
            gpio: row.gpio.clone(),
            options: row.options.clone(),
            note: row.note.clone(),
            source: span(state, row.page),
        });
    }
    let rows = pins.len();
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
    let mut params = edit_of(pins.clone(), &chunk.peripherals);
    // One row whose edit passes what a request carries keeps the functions
    // that fit; the rest follow in edits that add them to it, each sized by
    // the wire. A row is never refused for its size.
    let mut more = Vec::new();
    let all = pins.first().map_or(0, |pin| pin.functions.len());
    let split = match kept {
        Some(kept) => usize::try_from(kept).unwrap_or(usize::MAX) < all,
        None => params.len() > EDIT_BYTES && rows == 1,
    };
    let mut kept_now = all;
    if split && let Some(first) = pins.first_mut() {
        let rest = match kept {
            Some(kept) => {
                let rest = first
                    .functions
                    .split_off(usize::try_from(kept).unwrap_or(usize::MAX).min(all));
                params = edit_of(vec![first.clone()], &chunk.peripherals);
                rest
            }
            None => {
                let mut rest = Vec::new();
                while params.len() > EDIT_BYTES {
                    let Some(function) = first.functions.pop() else {
                        break;
                    };
                    rest.insert(0, function);
                    params = edit_of(vec![first.clone()], &chunk.peripherals);
                }
                rest
            }
        };
        kept_now = first.functions.len();
        let row = first.row.clone();
        let mut batch: Vec<Patch> = Vec::new();
        for function in rest {
            batch.push(Patch {
                row: row.clone(),
                function,
            });
            if json(&batch).len() > EDIT_BYTES && batch.len() > 1 {
                let last = batch.pop();
                more.push(json(&batch));
                batch = last.into_iter().collect();
            }
        }
        if !batch.is_empty() {
            more.push(json(&batch));
        }
    }
    Ok((
        params,
        u32::try_from(kept_now).unwrap_or(u32::MAX),
        more,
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
        "pin-vote" => Request::Model {
            id,
            prompt: VOTE_PROMPT.into(),
            values: crate::text_map(&[
                (
                    "numbers",
                    state
                        .doubt
                        .iter()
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
        },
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
            struct Package {
                revision: Exact,
            }
            #[derive(Serialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Compare<'a> {
                handle: &'a str,
                package: Package,
                variant: &'a str,
            }
            call(
                "library.compare_pins",
                json(&Compare {
                    handle: &state.pin_doc,
                    package: Package {
                        revision: Exact {
                            id: state.package_id,
                            revision: state.package_revision,
                        },
                    },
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
            struct Package {
                revision: Exact,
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
                    package: Package {
                        revision: Exact {
                            id: state.package_id,
                            revision: state.package_revision,
                        },
                    },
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
    // The chunk's attempts, or the table's, are spent: what is written
    // stays, and the count names what is still missing for the person.
    let (from, _) = rows_span(state);
    state.gave_up = cut(format!("rows from {from} could not be read: {why}"));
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
        state
            .review_notes
            .retain(|flag| flag.code != "pin.electrical_conflict");
        state.split.clear();
        state.said.clear();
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
    decision(
        "pins/table",
        KIND_PINS,
        format!(
            "What are the {} pins of {} and their functions?",
            state.terminals, state.part
        ),
        Answer {
            value: state.pin_doc.clone(),
            by: "model".into(),
            why: format!(
                "Read off {} of {}.",
                state.pages.pin_pages_words(),
                state.pages.document
            ),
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
                if let Some(finding) = count_finding(state) {
                    checks.push(verified("package-count", ok, &finding));
                }
                checks
            },
            confidence: if ok {
                Confidence::Medium
            } else {
                Confidence::Low
            },
            usage: Usage::default(),
            revision: 0,
        },
        if ok {
            Status::Settled
        } else {
            Status::Unverified
        },
    )
}

/// The count held: the table is settled. Rows the vote split go to the
/// person; then the pinout is applied to the made part's draft.
pub fn counted(state: &mut State) -> Vec<Request> {
    let mut requests = vec![Request::Record {
        decisions: vec![pins_decision(state, true, "")],
    }];
    requests.extend(if state.split.is_empty() {
        crate::ask(state, "pin-apply", Phase::PinApply)
    } else {
        crate::ask(state, "pin-check", Phase::PinCheck)
    });
    requests
}

/// End the run with the package made and the pins as they stand: `read`,
/// or `unread` with why.
pub fn finish(state: &mut State, pins: &str, why: &str) -> Vec<Request> {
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
            || differs(candidate.max_rate_khz, written.max_rate_khz)
            || differs(candidate.min_edge_ps, written.min_edge_ps)
    })
}

/// The vote's answers: a row is settled when every sample gives its
/// functions the directions written; any other row stays unverified, for
/// the person. Records each row and the vote's tally, then ends the pins.
pub fn voted(
    state: &mut State,
    answers: &[String],
    usage: Usage,
    samples: &[Usage],
) -> Vec<Request> {
    // Each sample's directions by pin number; a sample whose answer does
    // not read gives no rows.
    let doubt = core::mem::take(&mut state.doubt);
    let read: Vec<BTreeMap<String, Vec<String>>> = answers
        .iter()
        .map(|answer| {
            codec::read::<Chunk>(answer.as_bytes(), limits::EVENT_BYTES)
                .map(|chunk| {
                    chunk
                        .pins
                        .iter()
                        .map(|row| {
                            let number = row.number.text();
                            if doubt.iter().any(|seen| {
                                seen.number == number && conflicting_electrical(seen, row)
                            }) {
                                let note = format!("Pin {number} has conflicting readings for signal, drive, output enable or operating limits.");
                                state.flag("pin.electrical_conflict", Some(number.clone()), note);
                            }
                            let mut directions: Vec<String> = row
                                .functions
                                .iter()
                                .map(|f| f.direction.trim().to_string())
                                .collect();
                            directions.sort();
                            (number, directions)
                        })
                        .collect()
                })
                .unwrap_or_default()
        })
        .collect();
    let asked = usize::try_from(state.vote_samples).unwrap_or(usize::MAX);
    let mut rows = Vec::new();
    let mut decisions = Vec::new();
    for row in &doubt {
        let mut written = row.directions.clone();
        written.sort();
        let given: Vec<Vec<String>> = read
            .iter()
            .map(|sample| sample.get(&row.number).cloned().unwrap_or_default())
            .collect();
        // Every sample asked answered, and each gives what was written.
        let agree = read.len() == asked && given.iter().all(|g| *g == written);
        let said = given
            .iter()
            .map(|g| {
                if g.is_empty() {
                    "nothing".into()
                } else {
                    g.join(", ")
                }
            })
            .collect::<Vec<String>>()
            .join(" / ");
        let note = if agree {
            format!(
                "{} of {} samples give {}",
                read.len(),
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
            state.split.push(row.clone());
            state.said.push(said);
        }
        rows.push(Vote {
            number: &row.number,
            written: &row.directions,
            samples: given,
            agree,
        });
    }
    let agreed = rows.iter().filter(|r| r.agree).count();
    let split = rows.len() - agreed;
    let tally = json(&Tally {
        rows,
        samples,
        agreed,
        split,
    });
    decisions.push(decision(
        "pins/vote",
        KIND_PINS,
        cut(format!(
            "Do {} samples agree on the {} pins the rules left open?",
            asked,
            doubt.len()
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
    requests.extend(counted(state));
    requests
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

/// The pin table's page as evidence, quoting `quote`.
fn page(state: &State, quote: &str) -> Evidence {
    Evidence {
        source: Source::Document,
        reference: state.pages.document.clone(),
        page: state.pages.pin_table,
        location: "pin table".into(),
        quote: quote.into(),
    }
}

/// The pins item's data: each function of each split row, its direction
/// as written and editable, what the samples gave, the pin map of the made
/// part and the pin table's page.
fn check_data(state: &State) -> String {
    let mut rows = Vec::new();
    for (row, said) in state.split.iter().zip(&state.said) {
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
                samples: said.clone(),
                direction: &function.direction,
                state: "check",
                detail: page(state, &row.name),
            });
        }
    }
    let first = state.split.first().map_or("", |row| row.name.as_str());
    json(&Check {
        title: cut(format!("Pins of {} to check", state.part)),
        summary: cut(format!(
            "The table's type does not settle {} of the pins, and the model's samples disagree on them. Set each direction as {} gives it, then apply the pins to the made part.",
            state.split.len(),
            state.pages.pin_pages_words()
        )),
        package: format!("draft:{}", state.component_draft),
        rows,
        source: page(state, first),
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
pub fn answered(state: &mut State, action: &str, values: &str) -> Vec<Request> {
    if action != "apply" {
        state.split.clear();
        state.said.clear();
        return finish(state, "read", "the person left them unapplied.");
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
                name: &row.name,
                class: if functions.is_empty() {
                    "device_nc"
                } else {
                    "electrical"
                },
                functions,
                gpio: row.gpio.clone(),
                options: row.options.clone(),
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
/// ones the rules leave open kept for the vote, and the chunk written.
pub fn cited(state: &mut State) -> Vec<Request> {
    let decisions = row_decisions(state);
    for row in state.chunk_rows.clone() {
        if !type_check(state, &row).0 {
            state.doubt.push(row);
        }
    }
    let mut requests = records(decisions);
    state.chunk_rows.clear();
    // A row too large for one edit: its edits are made from its answer,
    // read again, one at a time.
    let next = if state.pin_more > 0 {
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
}
