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
use sparksmith_generator_sdk::step::wire::{Answer, Confidence, Outcome, Status, Usage, limits};

/// The decision kind of the pin table, as the manifest declares it.
pub const KIND_PINS: &str = "pin.table";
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
    #[allow(dead_code, reason = "the direction check reads it next")]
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

/// The rows of a chunk as `assist.pinout_edit` takes them, or why the
/// answer is refused, in words the model reads.
pub fn edit_params(state: &State, answer: &str) -> Result<String, String> {
    let chunk: Chunk = codec::read(answer.as_bytes(), limits::EVENT_BYTES)
        .map_err(|e| format!("The answer does not read as rows: {e}."))?;
    let (from, to) = rows_of(state.terminals, state.chunk);
    if chunk.pins.is_empty() {
        return Err(format!("Give the rows {from} to {to} of the pin table."));
    }
    let mut pins = Vec::new();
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
    Ok(json(&Edit {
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
    }))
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
fn pins_decision(state: &State, ok: bool, note: &str) -> crate::Decision {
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
            verified: vec![verified("pin-count", ok, &cut(note.to_string()))],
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
