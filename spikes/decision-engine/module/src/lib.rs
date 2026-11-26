//! Spike: a harness plugin as one pure function on the contract's wire
//! (`sparksmith_generator_abi::step`, `docs/decision-engine.md`).
//!
//! The module imports nothing. The host calls `sparksmith_invoke` with the
//! ABI's own `Invoke` (`capability: "step"`, the state and the event as two
//! text parameters) and reads back the next state and the requests it
//! should carry out. Loops, retries and the policy's use live here; every
//! effect is the host's.
//!
//! The plugin is a toy part design: read two datasheet pages (a parallel
//! group), ask the model for a pin table, check it with a rule of its own
//! and with an engine check, ask again with the refusal while the policy
//! allows, hand the case to the person when it does not, let the person
//! choose the generator, then make the part. Settled decisions go to the
//! host's ledger; the state keeps what is open.
#![cfg_attr(target_arch = "wasm32", no_std)]

extern crate alloc;
// The module's allocator and panic handler on wasm32.
extern crate sparksmith_generator_sdk as _;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use serde::{Deserialize, Serialize};
use sparksmith_generator_abi::codec;
use sparksmith_generator_abi::step::{
    Answer, Candidate, Confidence, Decision, Event, Evidence, Outcome, Request, Source, Status,
    Usage, Verified,
};

/// The state format this module writes.
pub const STATE_VERSION: u32 = 1;
/// The decision kinds this plugin makes.
pub const KIND_PIN_TABLE: &str = "pin.table";
pub const KIND_GENERATOR: &str = "package.generator";

/// The run's inputs, as the `start` event's `inputs` text holds them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inputs {
    pub part: String,
    pub document: String,
    /// The package's terminals: what the plugin's own rule checks.
    pub terminals: u32,
    pub pages: Vec<u32>,
    /// The generators that could make the package, with what speaks for
    /// each.
    pub candidates: Vec<Choice>,
    /// Ballast carried in the state, for the size measurements only.
    pub pad: String,
}

/// A generator the person may choose.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub value: String,
    pub title: String,
    pub page: u32,
    pub quote: String,
}

/// The part of a harness's policies this plugin reads: per decision kind,
/// how many attempts a method gets before the next is tried.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
struct Policies {
    #[serde(default)]
    decisions: BTreeMap<String, Policy>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
struct Policy {
    #[serde(default)]
    attempts: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Reading,
    Proposing,
    Checking,
    Escalated,
    Choosing,
    Applying,
    Done,
    Cancelled,
    Failed,
}

/// A request the plugin waits on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Open {
    pub id: u32,
    /// `read`, `model`, `check`, `choose`, `escalate` or `apply`.
    pub what: String,
    /// The page of a `read`.
    pub page: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageRead {
    pub page: u32,
    pub handle: String,
}

/// Everything the plugin remembers: what is open and the handles and few
/// values later logic needs. No content, no settled decisions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub v: u32,
    pub phase: Phase,
    pub part: String,
    pub document: String,
    pub terminals: u32,
    /// Model attempts at the pin table before the case goes to the person.
    pub max_attempts: u32,
    pub candidates: Vec<Choice>,
    pub next_id: u32,
    pub open: Vec<Open>,
    pub pages: Vec<PageRead>,
    pub attempt: u32,
    /// Attempts over the whole run, across the person's "try again".
    pub attempts_total: u32,
    pub proposal: String,
    pub problems: Vec<String>,
    /// The generator the person chose; empty until then.
    pub generator: String,
    pub tokens: u64,
    pub pad: String,
}

fn open(state: &mut State, what: &str, page: u32) -> Open {
    let entry = Open {
        id: state.next_id,
        what: what.to_string(),
        page,
    };
    state.next_id += 1;
    state.open.push(entry.clone());
    entry
}

fn json<T: Serialize>(value: &T) -> String {
    codec::encode(value)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_default()
}

fn text_map(pairs: &[(&str, String)]) -> String {
    let map: BTreeMap<&str, &str> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    json(&map)
}

fn generator_decision(state: &State, answer: Option<Answer>, status: Status) -> Decision {
    Decision {
        id: "package/generator".into(),
        kind: KIND_GENERATOR.into(),
        question: format!("Which generator makes the package of {}?", state.part),
        candidates: state
            .candidates
            .iter()
            .map(|c| Candidate {
                value: c.value.clone(),
                title: c.title.clone(),
                evidence: vec![Evidence {
                    source: Source::Document,
                    reference: state.document.clone(),
                    page: c.page,
                    location: String::new(),
                    quote: c.quote.clone(),
                }],
            })
            .collect(),
        answer,
        status,
    }
}

fn pin_table_decision(state: &State, answer: Option<Answer>, status: Status) -> Decision {
    Decision {
        id: "pins/table".into(),
        kind: KIND_PIN_TABLE.into(),
        question: format!("What are the {} pins of {}?", state.terminals, state.part),
        candidates: vec![
            Candidate {
                value: "again".into(),
                title: "Try again".into(),
                evidence: Vec::new(),
            },
            Candidate {
                value: "stop".into(),
                title: "Stop: nothing is made".into(),
                evidence: Vec::new(),
            },
        ],
        answer,
        status,
    }
}

/// The request an open entry stands for, from the state alone: what makes
/// `resume` possible without the host keeping anything but the state.
fn request_for(state: &State, entry: &Open) -> Request {
    match entry.what.as_str() {
        "read" => Request::Call {
            id: entry.id,
            entry: "assist.document_text".into(),
            params: text_map(&[
                ("document", state.document.clone()),
                ("pages", entry.page.to_string()),
            ]),
            want: Vec::new(),
            dry_run: false,
        },
        "model" => Request::Model {
            id: entry.id,
            prompt: "pin-table".into(),
            values: text_map(&[
                ("attempt", state.attempt.to_string()),
                ("note", state.problems.join(" ")),
                ("part", state.part.clone()),
                ("terminals", state.terminals.to_string()),
            ]),
            context: state.pages.iter().map(|p| p.handle.clone()).collect(),
            schema: "pin-table".into(),
            tools: Vec::new(),
            samples: 1,
        },
        "check" => Request::Call {
            id: entry.id,
            entry: "library.pinout_preview".into(),
            params: text_map(&[("document", state.proposal.clone())]),
            want: vec!["/findings".into()],
            dry_run: false,
        },
        "choose" => Request::Decide {
            id: entry.id,
            decision: generator_decision(state, None, Status::Person),
            recommended: state
                .candidates
                .first()
                .map(|c| c.value.clone())
                .unwrap_or_default(),
        },
        "escalate" => Request::Decide {
            id: entry.id,
            decision: Decision {
                question: format!(
                    "The pin table is still refused after {} tries: {}",
                    state.attempt,
                    state.problems.join(" ")
                ),
                ..pin_table_decision(state, None, Status::Person)
            },
            recommended: "again".into(),
        },
        _ => Request::Call {
            id: entry.id,
            entry: "library.generate_part".into(),
            params: text_map(&[
                ("document", state.proposal.clone()),
                ("generator", state.generator.clone()),
                ("name", state.part.clone()),
            ]),
            want: Vec::new(),
            dry_run: false,
        },
    }
}

fn ask(state: &mut State, what: &str, phase: Phase) -> Vec<Request> {
    state.phase = phase;
    let entry = open(state, what, 0);
    vec![request_for(state, &entry)]
}

fn propose(state: &mut State) -> Vec<Request> {
    state.attempt += 1;
    state.attempts_total += 1;
    ask(state, "model", Phase::Proposing)
}

/// A refusal of the pin table, by the plugin's rule or the engine's check:
/// ask again while the policy allows, else hand it to the person.
fn refused(state: &mut State, problems: Vec<String>) -> Vec<Request> {
    state.problems = problems;
    if state.attempt < state.max_attempts {
        propose(state)
    } else {
        ask(state, "escalate", Phase::Escalated)
    }
}

fn end(state: &mut State, phase: Phase, outcome: Outcome, summary: String) -> Vec<Request> {
    state.phase = phase;
    state.open.clear();
    vec![Request::Done {
        outcome,
        summary,
        result: "{}".into(),
    }]
}

fn finished(state: &State) -> bool {
    matches!(state.phase, Phase::Done | Phase::Cancelled | Phase::Failed)
}

fn answer(value: &str, by: &str, why: String, verified: Vec<Verified>, tokens: u64) -> Answer {
    Answer {
        value: value.into(),
        by: by.into(),
        why,
        verified,
        confidence: Confidence::High,
        usage: Usage {
            requests: 0,
            input_tokens: 0,
            output_tokens: tokens,
        },
        revision: 0,
    }
}

/// The whole plugin: the next state and the requests, from the state and
/// one event. No clock, no randomness, no host call.
pub fn step(state: Option<State>, event: Event) -> Result<(State, Vec<Request>), String> {
    let (mut state, requests) = match (state, event) {
        (
            None,
            Event::Start {
                inputs, policies, ..
            },
        ) => {
            let limit = sparksmith_generator_abi::step::limits::EVENT_BYTES;
            let inputs: Inputs = codec::read(inputs.as_bytes(), limit)
                .map_err(|e| format!("the inputs do not read: {e}"))?;
            let policies: Policies = codec::read(policies.as_bytes(), limit)
                .map_err(|e| format!("the policies do not read: {e}"))?;
            let max_attempts = policies
                .decisions
                .get(KIND_PIN_TABLE)
                .map_or(1, |p| p.attempts.max(1));
            let mut state = State {
                v: STATE_VERSION,
                phase: Phase::Reading,
                part: inputs.part,
                document: inputs.document,
                terminals: inputs.terminals,
                max_attempts,
                candidates: inputs.candidates,
                next_id: 1,
                open: Vec::new(),
                pages: Vec::new(),
                attempt: 0,
                attempts_total: 0,
                proposal: String::new(),
                problems: Vec::new(),
                generator: String::new(),
                tokens: 0,
                pad: inputs.pad,
            };
            let mut requests = Vec::new();
            // A parallel group: the replies may come in any order.
            for page in inputs.pages {
                let entry = open(&mut state, "read", page);
                requests.push(request_for(&state, &entry));
            }
            if state.open.is_empty() {
                requests.extend(propose(&mut state));
            }
            (state, requests)
        }
        (None, _) => return Err("the run has no state: it starts with a start event".into()),
        (Some(_), Event::Start { .. }) => return Err("the run has already started".into()),
        (Some(state), _) if state.v != STATE_VERSION => {
            return Err(format!(
                "the state is of format {}; this plugin reads format {STATE_VERSION}",
                state.v
            ));
        }
        (Some(mut state), Event::Cancel) => {
            let requests = if finished(&state) {
                Vec::new()
            } else {
                end(
                    &mut state,
                    Phase::Cancelled,
                    Outcome::Cancelled,
                    "Stopped. Nothing was made.".into(),
                )
            };
            (state, requests)
        }
        (Some(state), Event::Resume) => {
            let requests = state
                .open
                .iter()
                .map(|entry| request_for(&state, entry))
                .collect();
            (state, requests)
        }
        (
            Some(mut state),
            Event::Reply {
                id,
                handle,
                refusal,
                ..
            },
        ) => {
            // A reply nothing waits for (it came after Stop) changes nothing.
            let Some(at) = state.open.iter().position(|o| o.id == id) else {
                return Ok((state, Vec::new()));
            };
            let entry = state.open.remove(at);
            let problems: Vec<String> = refusal.iter().map(|r| r.message.clone()).collect();
            let ok = refusal.is_none();
            let requests = match entry.what.as_str() {
                "read" if !ok => end(
                    &mut state,
                    Phase::Failed,
                    Outcome::Failed,
                    format!("Page {} could not be read.", entry.page),
                ),
                "read" => {
                    state.pages.push(PageRead {
                        page: entry.page,
                        handle,
                    });
                    // One order whatever order the replies came in.
                    state.pages.sort_by_key(|p| p.page);
                    if state.open.iter().any(|o| o.what == "read") {
                        Vec::new()
                    } else {
                        propose(&mut state)
                    }
                }
                "check" if ok => {
                    state.problems.clear();
                    // Settled: it goes to the host's ledger, not the state.
                    let settled = pin_table_decision(
                        &state,
                        Some(answer(
                            &state.proposal,
                            "model",
                            format!("Accepted on attempt {}.", state.attempts_total),
                            vec![
                                Verified {
                                    by: "terminal-count".into(),
                                    ok: true,
                                    note: String::new(),
                                },
                                Verified {
                                    by: "pinout-preview".into(),
                                    ok: true,
                                    note: String::new(),
                                },
                            ],
                            state.tokens,
                        )),
                        Status::Settled,
                    );
                    let mut requests = vec![Request::Record {
                        decisions: vec![settled],
                    }];
                    requests.extend(ask(&mut state, "choose", Phase::Choosing));
                    requests
                }
                "check" => refused(&mut state, problems),
                "apply" if ok => {
                    let summary = format!("Made {}.", state.part);
                    end(&mut state, Phase::Done, Outcome::Made, summary)
                }
                _ => end(
                    &mut state,
                    Phase::Failed,
                    Outcome::Failed,
                    problems.join(" "),
                ),
            };
            (state, requests)
        }
        (
            Some(mut state),
            Event::Model {
                id,
                answers,
                handles,
                refusals,
                usage,
            },
        ) => {
            let Some(at) = state.open.iter().position(|o| o.id == id) else {
                return Ok((state, Vec::new()));
            };
            state.open.remove(at);
            state.tokens += usage.output_tokens;
            #[derive(Deserialize)]
            struct PinTable {
                count: u32,
            }
            let limit = sparksmith_generator_abi::step::limits::EVENT_BYTES;
            let table = answers
                .first()
                .and_then(|text| codec::read::<PinTable>(text.as_bytes(), limit).ok());
            let requests = match (table, handles.first()) {
                // The plugin's own rule, before any engine call: an exact
                // value is never the model's alone.
                (Some(table), _) if table.count != state.terminals => {
                    let why = format!(
                        "The table has {} pins; the package has {} terminals.",
                        table.count, state.terminals
                    );
                    refused(&mut state, vec![why])
                }
                (Some(_), Some(handle)) => {
                    state.proposal = handle.clone();
                    ask(&mut state, "check", Phase::Checking)
                }
                _ => refused(
                    &mut state,
                    refusals.iter().map(|r| r.message.clone()).collect(),
                ),
            };
            (state, requests)
        }
        (Some(mut state), Event::Answer { id, values, .. }) => {
            let Some(at) = state.open.iter().position(|o| o.id == id) else {
                return Ok((state, Vec::new()));
            };
            let entry = state.open.remove(at);
            #[derive(Deserialize)]
            struct Chosen {
                value: String,
            }
            let limit = sparksmith_generator_abi::step::limits::EVENT_BYTES;
            let choice = codec::read::<Chosen>(values.as_bytes(), limit)
                .map(|c| c.value)
                .unwrap_or_default();
            let by_person = |value: &str, why: String| answer(value, "person", why, Vec::new(), 0);
            let requests = match (entry.what.as_str(), choice.as_str()) {
                ("choose", _) if state.candidates.iter().any(|c| c.value == choice) => {
                    state.generator = choice.clone();
                    let settled = generator_decision(
                        &state,
                        Some(by_person(&choice, "Chosen on the card.".into())),
                        Status::Settled,
                    );
                    let mut requests = vec![
                        Request::Record {
                            decisions: vec![settled],
                        },
                        Request::Checkpoint {
                            label: format!("Part design: {}", state.part),
                        },
                    ];
                    requests.extend(ask(&mut state, "apply", Phase::Applying));
                    requests
                }
                ("escalate", "again") => {
                    let noted = Decision {
                        id: "pins/table/retry".into(),
                        ..pin_table_decision(
                            &state,
                            Some(by_person("again", state.problems.join(" "))),
                            Status::Settled,
                        )
                    };
                    state.attempt = 0;
                    let mut requests = vec![Request::Record {
                        decisions: vec![noted],
                    }];
                    requests.extend(propose(&mut state));
                    requests
                }
                ("escalate", "stop") => end(
                    &mut state,
                    Phase::Failed,
                    Outcome::Failed,
                    "Stopped at the pin table. Nothing was made.".into(),
                ),
                // An answer that is no candidate: ask again, changing nothing.
                _ => {
                    state.open.insert(at, entry.clone());
                    vec![request_for(&state, &entry)]
                }
            };
            (state, requests)
        }
        // This toy has no child and reads no object the person can touch.
        (
            Some(state),
            Event::Changed { .. }
            | Event::Child { .. }
            | Event::Input { .. }
            | Event::Signal { .. },
        ) => (state, Vec::new()),
    };
    state.open.sort_by_key(|o| o.id);
    Ok((state, requests))
}

/// The ABI's exports. `step` rides in the ABI's own `Invoke`
/// (`sparksmith_generator_abi::step::read`), so no wire type changes.
pub mod abi {
    use super::{State, step};
    use alloc::string::{String, ToString};
    use alloc::vec;
    use alloc::vec::Vec;
    use sparksmith_generator_abi::step::{self as wire, Output};
    use sparksmith_generator_abi::{codec, v1};
    use spin::Mutex;
    use v1::{Capability, Description, Effect, ErrorBody, Invoke, Problem};

    static INPUT: Mutex<Vec<u8>> = Mutex::new(Vec::new());
    static OUTPUT: Mutex<Vec<u8>> = Mutex::new(Vec::new());

    pub fn version() -> u32 {
        v1::ABI
    }

    /// A zeroed buffer for the request, as the SDK's (`entry::alloc`).
    pub fn alloc(len: u32) -> u32 {
        let Ok(len) = usize::try_from(len) else {
            return 0;
        };
        if len == 0 || len > v1::limits::REQUEST_BYTES {
            return 0;
        }
        let buffer = vec![0u8; len];
        let Ok(address) = u32::try_from(buffer.as_ptr() as usize) else {
            return 0;
        };
        *INPUT.lock() = buffer;
        address
    }

    pub fn description() -> Description {
        Description {
            abi: v1::ABI,
            id: "spike-part-design".into(),
            version: 1,
            title: "Decision step spike".into(),
            licence: "MIT OR Apache-2.0".into(),
            deterministic: true,
            capabilities: vec![Capability {
                name: wire::STEP.into(),
                effect: Effect::None,
                title: Some("One step of a harness run".into()),
                params: Vec::new(),
                rules: Vec::new(),
                presets: Vec::new(),
                part: None,
            }],
            needs: Vec::new(),
        }
    }

    pub fn describe() -> u64 {
        reply(codec::encode(&description()).unwrap_or_default())
    }

    fn problem(code: &str, message: String) -> Problem {
        Problem {
            code: code.into(),
            field: None,
            message,
        }
    }

    /// One step, from request bytes to reply bytes (status byte first).
    pub fn run(request: &[u8]) -> Vec<u8> {
        let answer = (|| -> Result<Vec<u8>, Problem> {
            let invoke: Invoke = codec::decode(request, v1::limits::REQUEST_BYTES)
                .map_err(|e| problem("request.invalid", e.to_string()))?;
            let (state, event) = wire::read(&invoke)?;
            let state = state
                .map(|text| codec::decode::<State>(text.as_bytes(), wire::limits::STATE_BYTES))
                .transpose()
                .map_err(|e| problem("state.invalid", e.to_string()))?;
            let (state, requests) =
                step(state, event).map_err(|why| problem("step.refused", why))?;
            let state = codec::encode(&state)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .ok_or_else(|| problem("step.encode", "the state did not encode".into()))?;
            codec::encode(&Output { state, requests })
                .map_err(|e| problem("step.encode", e.to_string()))
        })();
        match answer {
            Ok(body) => {
                let mut bytes = Vec::with_capacity(body.len() + 1);
                bytes.push(v1::STATUS_OK);
                bytes.extend_from_slice(&body);
                bytes
            }
            Err(error) => {
                let mut bytes = vec![v1::STATUS_ERR];
                if let Ok(body) = codec::encode(&ErrorBody {
                    errors: vec![error],
                }) {
                    bytes.extend_from_slice(&body);
                }
                bytes
            }
        }
    }

    pub fn invoke(ptr: u32, len: u32) -> u64 {
        let request = core::mem::take(&mut *INPUT.lock());
        let named = usize::try_from(ptr).ok() == Some(request.as_ptr() as usize)
            && usize::try_from(len).ok() == Some(request.len());
        if !named {
            return reply(vec![v1::STATUS_ERR]);
        }
        reply(run(&request))
    }

    fn reply(bytes: Vec<u8>) -> u64 {
        let address = u64::try_from(bytes.as_ptr() as usize).unwrap_or(0);
        let len = u64::try_from(bytes.len()).unwrap_or(0);
        *OUTPUT.lock() = bytes;
        (address << 32) | (len & 0xffff_ffff)
    }
}

#[cfg(target_arch = "wasm32")]
mod exports {
    #[allow(unsafe_code)] // An exported symbol name.
    #[unsafe(no_mangle)]
    pub extern "C" fn sparksmith_abi() -> u32 {
        super::abi::version()
    }

    #[allow(unsafe_code)] // An exported symbol name.
    #[unsafe(no_mangle)]
    pub extern "C" fn sparksmith_alloc(len: u32) -> u32 {
        super::abi::alloc(len)
    }

    #[allow(unsafe_code)] // An exported symbol name.
    #[unsafe(no_mangle)]
    pub extern "C" fn sparksmith_describe() -> u64 {
        super::abi::describe()
    }

    #[allow(unsafe_code)] // An exported symbol name.
    #[unsafe(no_mangle)]
    pub extern "C" fn sparksmith_invoke(ptr: u32, len: u32) -> u64 {
        super::abi::invoke(ptr, len)
    }
}
