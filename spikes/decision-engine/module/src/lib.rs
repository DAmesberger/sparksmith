//! Spike: a decision-engine plugin as one pure function,
//! `step(state, event) -> (state, requests)`, on the generator ABI as built.
//!
//! The module imports nothing. The host calls `sparksmith_invoke` with the
//! ABI's own `Invoke` envelope (`capability: "step"`, the state and the
//! event as two text parameters) and reads back the next state and the
//! requests it should carry out: calls through the surface, a model
//! request, a decision for the person, a chat item, or the end. Loops,
//! retries and the policy live here; every effect is the host's.
//!
//! The plugin is a toy part design: read two datasheet pages (a parallel
//! group), ask a model for a pin table, check it with a rule of its own
//! and with an engine check, ask again with the refusal while the policy
//! allows, hand the case to the person when it does not, let the person
//! choose the generator, then make the part.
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

/// The capability this plugin offers.
pub const STEP: &str = "step";
/// The text parameters of the `Invoke` envelope.
pub const PARAM_STATE: &str = "state";
pub const PARAM_EVENT: &str = "event";
/// The state format this module writes.
pub const STATE_VERSION: u32 = 1;

/// How the run reacts to refusals: data the host gives at the start, not
/// logic in the module.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// Model attempts at the pin table before the case goes to the person.
    pub max_attempts: u32,
}

/// One answer a decision may take, with what speaks for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    pub value: String,
    pub title: String,
    pub evidence: String,
}

/// What the host tells the plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    /// The run starts.
    Start {
        part: String,
        document: String,
        /// The package's terminals: what the plugin's own rule checks.
        terminals: u32,
        pages: Vec<u32>,
        policy: Policy,
        candidates: Vec<Candidate>,
        /// Ballast carried in the state, for the size measurements only.
        pad: String,
    },
    /// The reply to the request `id`. Content stays with the host: the
    /// plugin gets a handle and the few facts it decides on.
    Reply {
        id: u32,
        ok: bool,
        handle: String,
        /// A model reply's pin count.
        count: u32,
        problems: Vec<String>,
    },
    /// The person's answer to the decision `id`.
    Answer { id: u32, choice: String },
    /// The person pressed Stop.
    Cancel,
    /// The host lost what it had open (a restart): say again what is open.
    Resume,
}

/// What the plugin asks the host to do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// One call through the front door.
    Call {
        id: u32,
        entry: String,
        params: BTreeMap<String, String>,
    },
    /// One model request: the tier, the goal, the handles it may read, the
    /// answer's schema by name, and what the last attempt was refused for.
    Model {
        id: u32,
        tier: String,
        goal: String,
        context: Vec<String>,
        schema: String,
        attempt: u32,
        note: String,
    },
    /// A decision for the person.
    Decide {
        id: u32,
        decision: String,
        question: String,
        candidates: Vec<Candidate>,
        recommended: String,
    },
    /// A chat item that takes no answer.
    Item { kind: String, text: String },
    /// The run ended.
    Done { outcome: String, summary: String },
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

/// One settled decision: what was asked, the answer, who gave it and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub decision: String,
    pub answer: String,
    pub by: String,
    pub why: String,
}

/// Everything the plugin remembers. Handles and decisions, no content.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub v: u32,
    pub phase: Phase,
    pub part: String,
    pub document: String,
    pub terminals: u32,
    pub policy: Policy,
    pub candidates: Vec<Candidate>,
    pub next_id: u32,
    pub open: Vec<Open>,
    pub pages: Vec<PageRead>,
    pub attempt: u32,
    /// Attempts over the whole run, across the person's "try again".
    pub attempts_total: u32,
    pub proposal: String,
    pub problems: Vec<String>,
    pub decisions: Vec<Decision>,
    pub pad: String,
}

/// What one step returns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepOut {
    pub state: State,
    pub requests: Vec<Request>,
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

fn decided(state: &State, decision: &str) -> String {
    state
        .decisions
        .iter()
        .rev()
        .find(|d| d.decision == decision)
        .map(|d| d.answer.clone())
        .unwrap_or_default()
}

/// The request an open entry stands for, from the state alone: what makes
/// `Resume` possible without the host keeping anything but the state.
fn request_for(state: &State, entry: &Open) -> Request {
    let params = |pairs: &[(&str, String)]| -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect()
    };
    match entry.what.as_str() {
        "read" => Request::Call {
            id: entry.id,
            entry: "assist.document_text".into(),
            params: params(&[
                ("document", state.document.clone()),
                ("pages", entry.page.to_string()),
            ]),
        },
        "model" => Request::Model {
            id: entry.id,
            tier: if state.attempt > 1 { "large" } else { "small" }.into(),
            goal: format!(
                "Give the pin table of {}: {} terminals, each with number and name.",
                state.part, state.terminals
            ),
            context: state.pages.iter().map(|p| p.handle.clone()).collect(),
            schema: "pin_table".into(),
            attempt: state.attempt,
            note: state.problems.join(" "),
        },
        "check" => Request::Call {
            id: entry.id,
            entry: "library.pinout_preview".into(),
            params: params(&[("document", state.proposal.clone())]),
        },
        "choose" => Request::Decide {
            id: entry.id,
            decision: "generator".into(),
            question: format!("Which generator makes the package of {}?", state.part),
            candidates: state.candidates.clone(),
            recommended: state
                .candidates
                .first()
                .map(|c| c.value.clone())
                .unwrap_or_default(),
        },
        "escalate" => Request::Decide {
            id: entry.id,
            decision: "pin_table".into(),
            question: format!(
                "The pin table is still refused after {} tries: {}",
                state.attempt,
                state.problems.join(" ")
            ),
            candidates: vec![
                Candidate {
                    value: "again".into(),
                    title: "Try again".into(),
                    evidence: "The larger model, with the refusal.".into(),
                },
                Candidate {
                    value: "stop".into(),
                    title: "Stop".into(),
                    evidence: "Nothing is made.".into(),
                },
            ],
            recommended: "again".into(),
        },
        _ => Request::Call {
            id: entry.id,
            entry: "library.generate_part".into(),
            params: params(&[
                ("generator", decided(state, "generator")),
                ("document", state.proposal.clone()),
                ("name", state.part.clone()),
            ]),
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
    if state.attempt < state.policy.max_attempts {
        propose(state)
    } else {
        ask(state, "escalate", Phase::Escalated)
    }
}

fn end(state: &mut State, phase: Phase, outcome: &str, summary: String) -> Vec<Request> {
    state.phase = phase;
    state.open.clear();
    vec![Request::Done {
        outcome: outcome.into(),
        summary,
    }]
}

fn finished(state: &State) -> bool {
    matches!(state.phase, Phase::Done | Phase::Cancelled | Phase::Failed)
}

/// The whole plugin: the next state and the requests, from the state and
/// one event. No clock, no randomness, no host call.
pub fn step(state: Option<State>, event: Event) -> Result<StepOut, String> {
    let (mut state, requests) = match (state, event) {
        (
            None,
            Event::Start {
                part,
                document,
                terminals,
                pages,
                policy,
                candidates,
                pad,
            },
        ) => {
            let mut state = State {
                v: STATE_VERSION,
                phase: Phase::Reading,
                part,
                document,
                terminals,
                policy,
                candidates,
                next_id: 1,
                open: Vec::new(),
                pages: Vec::new(),
                attempt: 0,
                attempts_total: 0,
                proposal: String::new(),
                problems: Vec::new(),
                decisions: Vec::new(),
                pad,
            };
            let mut requests = vec![Request::Item {
                kind: "progress".into(),
                text: format!("Reading {} pages", pages.len()),
            }];
            // A parallel group: the replies may come in any order.
            for page in pages {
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
                    "cancelled",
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
                ok,
                handle,
                count,
                problems,
            },
        ) => {
            // A reply nothing waits for (it came after Stop) changes nothing.
            let Some(at) = state.open.iter().position(|o| o.id == id) else {
                return Ok(StepOut {
                    state,
                    requests: Vec::new(),
                });
            };
            let entry = state.open.remove(at);
            let requests = match entry.what.as_str() {
                "read" if !ok => end(
                    &mut state,
                    Phase::Failed,
                    "failed",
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
                "model" if !ok => refused(&mut state, problems),
                // The plugin's own rule, before any engine call: exact
                // values are never the model's alone.
                "model" if count != state.terminals => {
                    let why = format!(
                        "The table has {count} pins; the package has {} terminals.",
                        state.terminals
                    );
                    refused(&mut state, vec![why])
                }
                "model" => {
                    state.proposal = handle;
                    ask(&mut state, "check", Phase::Checking)
                }
                "check" if ok => {
                    state.problems.clear();
                    state.decisions.push(Decision {
                        decision: "pin_table".into(),
                        answer: state.proposal.clone(),
                        by: "model+rule+check".into(),
                        why: format!("Accepted on attempt {}.", state.attempts_total),
                    });
                    ask(&mut state, "choose", Phase::Choosing)
                }
                "check" => refused(&mut state, problems),
                "apply" if ok => {
                    let summary = format!("Made {}.", state.part);
                    end(&mut state, Phase::Done, "made", summary)
                }
                _ => end(&mut state, Phase::Failed, "failed", problems.join(" ")),
            };
            (state, requests)
        }
        (Some(mut state), Event::Answer { id, choice }) => {
            let Some(at) = state.open.iter().position(|o| o.id == id) else {
                return Ok(StepOut {
                    state,
                    requests: Vec::new(),
                });
            };
            let entry = state.open.remove(at);
            let requests = match (entry.what.as_str(), choice.as_str()) {
                ("choose", _) if state.candidates.iter().any(|c| c.value == choice) => {
                    state.decisions.push(Decision {
                        decision: "generator".into(),
                        answer: choice,
                        by: "person".into(),
                        why: "Chosen on the card.".into(),
                    });
                    ask(&mut state, "apply", Phase::Applying)
                }
                ("escalate", "again") => {
                    state.decisions.push(Decision {
                        decision: "pin_table.retry".into(),
                        answer: "again".into(),
                        by: "person".into(),
                        why: state.problems.join(" "),
                    });
                    state.attempt = 0;
                    propose(&mut state)
                }
                ("escalate", "stop") => end(
                    &mut state,
                    Phase::Failed,
                    "failed",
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
    };
    state.open.sort_by_key(|o| o.id);
    Ok(StepOut { state, requests })
}

/// The ABI's exports. `step` rides in the ABI's own `Invoke`: its state and
/// event are two text parameters, so no wire type changes.
pub mod abi {
    use super::{Event, PARAM_EVENT, PARAM_STATE, STEP, State, step};
    use alloc::string::ToString;
    use alloc::vec;
    use alloc::vec::Vec;
    use sparksmith_generator_abi::{codec, v1};
    use spin::Mutex;
    use v1::{Capability, Description, Effect, ErrorBody, Invoke, ParamValue, Problem};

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
                name: STEP.into(),
                effect: Effect::None,
                title: Some("One step of a decision run".into()),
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

    fn text<'a>(invoke: &'a Invoke, key: &str) -> Result<&'a str, Problem> {
        match invoke.params.get(key) {
            Some(ParamValue::Text(text)) => Ok(text),
            _ => Err(problem(
                "request.invalid",
                alloc::format!("The step needs the text parameter \"{key}\"."),
            )),
        }
    }

    fn problem(code: &str, message: alloc::string::String) -> Problem {
        Problem {
            code: code.into(),
            field: None,
            message,
        }
    }

    /// One step, from request bytes to reply bytes (status byte first).
    pub fn run(request: &[u8]) -> Vec<u8> {
        let limit = v1::limits::REQUEST_BYTES;
        let answer = (|| -> Result<Vec<u8>, Problem> {
            let invoke: Invoke = codec::decode(request, limit)
                .map_err(|e| problem("request.invalid", e.to_string()))?;
            if invoke.capability != STEP {
                return Err(problem(
                    "capability.unknown",
                    alloc::format!("This plugin offers \"{STEP}\" only."),
                ));
            }
            let state = match text(&invoke, PARAM_STATE)? {
                "" => None,
                bytes => Some(
                    codec::decode::<State>(bytes.as_bytes(), limit)
                        .map_err(|e| problem("state.invalid", e.to_string()))?,
                ),
            };
            let event: Event = codec::decode(text(&invoke, PARAM_EVENT)?.as_bytes(), limit)
                .map_err(|e| problem("event.invalid", e.to_string()))?;
            let out = step(state, event).map_err(|why| problem("step.refused", why))?;
            codec::encode(&out).map_err(|e| problem("step.encode", e.to_string()))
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
