//! Step 2 of the flow, the pins and their functions
//! (`docs/design/decision-engine.md` §7.1): the model reads the pin table
//! in chunks of at most [`CHUNK`] rows as typed rows; the plugin writes
//! them into a working pinout document (`assist.pinout_edit`) and holds it
//! to the package the generator made (`library.compare_pins`): every
//! terminal numbered once, and no other number. A refusal goes back to
//! the model in the engine's words while the policy allows.
use crate::{Phase, Request, State, ask, decision, end, json, result, verified};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::abi::codec;
use sparksmith_generator_sdk::step::serde::{Deserialize, Serialize};
use sparksmith_generator_sdk::step::wire::{
    Answer, Candidate, Confidence, Evidence, Outcome, Source, Status, Usage, limits,
};

/// The decision kind of the pin table, as the manifest declares it.
pub const KIND_PINS: &str = "pin.table";
/// The bundle's map from a type as a pin table prints it to the directions
/// its functions may take.
pub const TYPE_MAP: &str = "data/maps/type-codes.json";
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

#[derive(Clone, Debug, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Function {
    label: String,
    direction: String,
    #[serde(default)]
    peripheral: String,
    #[serde(default)]
    role: String,
    #[serde(default)]
    mux: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Peripheral {
    label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    kind: String,
    #[serde(default)]
    roles: Vec<Role>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Role {
    label: String,
    #[serde(default = "one")]
    capacity: u32,
}

fn one() -> u32 {
    1
}

/// The model's answer for one chunk.
#[derive(Clone, Debug, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Chunk {
    pins: Vec<Row>,
    #[serde(default)]
    peripherals: Vec<Peripheral>,
}

/// How many chunks the table is read in.
pub fn chunks(terminals: u32) -> u32 {
    terminals.max(1).div_ceil(CHUNK)
}

/// The rows chunk `at` reads, 1-based and inclusive (`1 to 40`).
pub fn rows_of(terminals: u32, at: u32) -> (u32, u32) {
    let from = at * CHUNK + 1;
    (from, (from + CHUNK - 1).min(terminals.max(from)))
}

/// A function's signal and drive for its direction: the one combination
/// the pinout takes without a finding.
fn signal_and_drive(direction: &str) -> (&'static str, &'static str) {
    match direction {
        "power_input" | "power_output" => ("power", "none"),
        "output" | "bidirectional" => ("unspecified", "push_pull"),
        _ => ("unspecified", "none"),
    }
}

/// A row key the working document keeps (`r12`, `rA3`).
fn row_key(number: &str) -> String {
    let kept: String = number
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    format!("r{kept}")
}

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct EditFunction<'a> {
    label: &'a str,
    direction: &'a str,
    signal: &'static str,
    drive: &'static str,
    #[serde(skip_serializing_if = "str::is_empty")]
    peripheral: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    role: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    mux: &'a str,
}

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct EditPin<'a> {
    row: String,
    number: BTreeMap<&'a str, String>,
    name: &'a str,
    class: &'static str,
    functions: Vec<EditFunction<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    default: Option<&'a str>,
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
struct Edit<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    handle: Option<&'a str>,
    new: bool,
    clear: bool,
    format: u32,
    device: Device<'a>,
    variants: Vec<Variant<'a>>,
    peripherals: Vec<Peripheral>,
    pins: Vec<EditPin<'a>>,
}

/// A row as read, kept while its chunk is checked against the page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Seen {
    pub number: String,
    pub name: String,
    /// The type as printed; empty when the table gives none.
    pub code: String,
    pub functions: usize,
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
        for role in &peripheral.roles {
            let label = role.label.trim();
            if role.capacity > 1 && of.single.iter().any(|s| s.eq_ignore_ascii_case(label)) {
                wide.push(format!(
                    "role {label} of {} (a {} {label}) has capacity {}",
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
    let word = word.trim();
    !word.is_empty()
        && text
            .split_whitespace()
            .map(|token| {
                token.trim_matches(|c: char| {
                    matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']' | '.')
                })
            })
            .any(|token| token.eq_ignore_ascii_case(word))
}

/// A type the table prints for no pin (a dash), which no map needs.
fn no_type(code: &str) -> bool {
    matches!(code, "" | "-" | "\u{2014}" | "\u{2013}")
}

/// Why the rows of a chunk are not as the page prints them: each name and
/// type that is not on the pin table's page. None when every one is.
pub fn not_on_page(state: &State, text: &str) -> Option<String> {
    let mut missing = Vec::new();
    for row in &state.chunk_rows {
        if !printed(text, &row.name) {
            missing.push(format!("pin {}'s name {}", row.number, row.name));
        }
        if !no_type(&row.code) && !printed(text, &row.code) {
            missing.push(format!("pin {}'s type {}", row.number, row.code));
        }
    }
    (!missing.is_empty()).then(|| {
        format!(
            "Not printed on page {} as given: {}. Give each name and type exactly as the pin table prints them.",
            state.pages.pin_table,
            missing.join(", ")
        )
    })
}

/// Each row of the chunk as a decision: its name as read, with the printed
/// type as the evidence the direction rests on. Settled when the type is
/// one the map knows (the directions were held to it); unverified when the
/// table prints none or one the map does not know.
pub fn row_decisions(state: &State) -> Vec<crate::Decision> {
    state
        .chunk_rows
        .iter()
        .map(|row| {
            let known = state.type_map.contains_key(&row.code);
            let note = if known {
                String::new()
            } else if no_type(&row.code) && row.functions == 0 {
                // A pin with no function needs no type.
                String::new()
            } else if no_type(&row.code) {
                "the table prints no type for this pin".into()
            } else {
                format!("the type {} is not in the type-code map", row.code)
            };
            let ok = note.is_empty();
            let mut evidence = Evidence {
                source: Source::Document,
                reference: state.pages.document.clone(),
                page: state.pages.pin_table,
                location: "pin table".into(),
                quote: row.name.clone(),
            };
            if !no_type(&row.code) {
                evidence.location = "pin table, type".into();
                evidence.quote = row.code.clone();
            }
            let mut made = decision(
                &format!("pin/{}", row.number),
                KIND_PINS,
                cut(format!("What is pin {} of {}?", row.number, state.part)),
                Answer {
                    value: row.name.clone(),
                    by: "model".into(),
                    why: cut(format!(
                        "Read off page {} of {}; type {} as printed.",
                        state.pages.pin_table, state.pages.document, row.code
                    )),
                    verified: vec![verified("type-direction", ok, &cut(note.clone()))],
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
            );
            made.candidates = vec![Candidate {
                value: row.name.clone(),
                title: cut(format!("{} (type {})", row.name, row.code)),
                evidence: vec![evidence],
            }];
            made
        })
        .collect()
}

/// The rows of a chunk as `assist.pinout_edit` takes them, or why the
/// answer is refused, in words the model reads.
pub fn edit_params(state: &State, answer: &str) -> Result<(String, Vec<Seen>), String> {
    let chunk: Chunk = codec::read(answer.as_bytes(), limits::EVENT_BYTES)
        .map_err(|e| format!("The answer does not read as rows: {e}."))?;
    let (from, to) = rows_of(state.terminals, state.chunk);
    if chunk.pins.is_empty() {
        return Err(format!("Give the rows {from} to {to} of the pin table."));
    }
    if let Some(why) = wide_role(state, &chunk.peripherals) {
        return Err(why);
    }
    let mut pins = Vec::new();
    let mut seen = Vec::new();
    for row in &chunk.pins {
        let number = row.number.text();
        if number.is_empty() || row.name.trim().is_empty() {
            return Err("Give every row its number and its name as the table prints them.".into());
        }
        if row.functions.len() > MAX_FUNCTIONS {
            return Err(format!(
                "Pin {number} lists {} functions; a pin has at most {MAX_FUNCTIONS}.",
                row.functions.len()
            ));
        }
        let mut functions = Vec::new();
        for function in &row.functions {
            let direction = function.direction.trim();
            if !DIRECTIONS.contains(&direction) {
                return Err(format!(
                    "Pin {number}, function {}: the direction is one of {}, not \"{direction}\".",
                    function.label,
                    DIRECTIONS.join(", ")
                ));
            }
            // The direction the printed type allows (the bundle's map).
            let code = row.code.trim();
            if let Some(allowed) = state.type_map.get(code)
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
            let (signal, drive) = signal_and_drive(direction);
            functions.push(EditFunction {
                label: function.label.trim(),
                direction,
                signal,
                drive,
                peripheral: function.peripheral.trim(),
                role: function.role.trim(),
                mux: function.mux.trim(),
            });
        }
        let default = (functions.len() > 1).then(|| functions[0].label);
        seen.push(Seen {
            number: number.clone(),
            name: row.name.trim().to_string(),
            code: row.code.trim().to_string(),
            functions: row.functions.len(),
        });
        pins.push(EditPin {
            row: row_key(&number),
            number: BTreeMap::from([(state.code.as_str(), number)]),
            name: row.name.trim(),
            class: if functions.is_empty() {
                "device_nc"
            } else {
                "electrical"
            },
            functions,
            default,
        });
    }
    let rows = pins.len();
    let first = state.chunk == 0;
    let params = json(&Edit {
        handle: (!first).then_some(state.pin_doc.as_str()),
        new: first && state.pin_doc.is_empty(),
        clear: first && !state.pin_doc.is_empty(),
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
            terminal_count: if state.terminals > 0 {
                state.terminals
            } else {
                u32::try_from(rows).unwrap_or(u32::MAX)
            },
        }],
        peripherals: chunk.peripherals,
        pins,
    });
    Ok((params, seen))
}

/// The request of an open pin step.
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
                ("pages", state.pages.pin_table.to_string()),
            ]),
            &[],
        ),
        "pins" => {
            let (from, to) = rows_of(state.terminals, state.chunk);
            Request::Model {
                id,
                prompt: "pin-table".into(),
                values: crate::text_map(&[
                    ("attempt", state.attempt.to_string()),
                    ("from", from.to_string()),
                    ("note", state.note.clone()),
                    ("package", state.code.clone()),
                    ("part", state.part.clone()),
                    ("terminals", state.terminals.to_string()),
                    ("to", to.to_string()),
                ]),
                context: vec![state.pin_text.clone()],
                schema: "pin-table".into(),
                tools: Vec::new(),
                samples: 1,
            }
        }
        "pin-map" => Request::Data {
            id,
            file: TYPE_MAP.into(),
            want: vec!["/codes".into()],
        },
        "pin-roles" => Request::Data {
            id,
            file: ROLE_MAP.into(),
            want: vec!["/kinds".into()],
        },
        "pin-draft" => {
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
            call(
                "library.draft_closure",
                json(&Closure {
                    component: Exact {
                        id: state.root_id,
                        revision: state.root_revision,
                    },
                }),
                &["/outcome/ids"],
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
        "pin-edit" => call("assist.pinout_edit", state.pin_edit.clone(), &["/handle"]),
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
                &["/ok", "/terminals", "/words"],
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
    ask(state, "pin-read", Phase::PinText)
}

/// The rows the model gave did not hold: ask again with the reason while
/// the policy allows (from the first chunk), else end with the package
/// made and the pins unread.
pub fn refused(state: &mut State, why: String) -> Vec<Request> {
    state.note = why.clone();
    if state.attempt < state.attempts_pins {
        state.attempt += 1;
        state.chunk = 0;
        ask(state, "pins", Phase::Pins)
    } else {
        let mut requests = vec![Request::Record {
            decisions: vec![pins_decision(state, false, &why)],
        }];
        requests.extend(finish(state, "unread", &why));
        requests
    }
}

/// A chunk was written: the next chunk, or the count once every row is in.
pub fn written(state: &mut State) -> Vec<Request> {
    state.chunk += 1;
    if state.chunk < chunks(state.terminals) {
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
                "Read off page {} of {}.",
                state.pages.pin_table, state.pages.document
            ),
            verified: if ok {
                vec![
                    verified("pin-count", true, ""),
                    verified("role-capacity", true, ""),
                    verified("pin-preview", true, ""),
                ]
            } else {
                vec![verified("pin-count", false, &cut(note.to_string()))]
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

/// The count held: the table is settled.
pub fn counted(state: &mut State) -> Vec<Request> {
    let mut requests = vec![Request::Record {
        decisions: vec![pins_decision(state, true, "")],
    }];
    requests.extend(finish(state, "read", ""));
    requests
}

/// End the run with the package made and the pins as they stand: `read`,
/// or `unread` with why.
pub fn finish(state: &mut State, pins: &str, why: &str) -> Vec<Request> {
    state.pins = pins.to_string();
    let summary = cut(if pins == "read" {
        format!(
            "{} Its {} pins are read and numbered as the package.",
            state.made_summary, state.terminals
        )
    } else {
        format!("{} The pins were not read: {why}", state.made_summary)
    });
    let (generator, preset) = (state.generator.clone(), state.preset.clone());
    let result = result(state, "generator", &generator, &preset);
    end(state, Phase::Done, Outcome::Partial, summary, result)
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
