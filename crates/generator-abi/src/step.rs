//! The `step` capability: the wire of a harness plugin
//! (`docs/decision-engine.md`).
//!
//! A harness plugin is one pure function, `step(state, event) -> (state,
//! requests)`, offered as the capability [`STEP`] of effect `none`. It
//! imports nothing. The host calls `sparksmith_invoke` with the ABI's own
//! [`Invoke`]: the state and the event are its two text parameters
//! ([`PARAM_STATE`], [`PARAM_EVENT`]), so no ABI 1 type changes and the
//! shipped generator modules stay the bytes they are. The reply is a status
//! byte and the canonical [`Output`].
//!
//! - **The state is the plugin's own.** The host keeps it as text between
//!   steps and never reads it. It is canonical JSON of whatever shape the
//!   module chooses, at most [`limits::STATE_BYTES`], and names its own
//!   format version so a module can refuse a state it does not read.
//! - **The event** is a canonical [`Event`]: what the host tells the plugin.
//! - **The requests** are what the plugin asks of the host ([`Request`]).
//!   Requests of one step may be carried out at once; each that takes an
//!   answer has an `id`, unique among the run's open requests. A call, a
//!   model request, a decision, a child and an item that waits once are
//!   answered by exactly one event naming the id. An item that stays open
//!   and a [`Request::Listen`] are answered by any number of events until
//!   the plugin closes them ([`Request::Close`]).
//!
//! Everything is canonical JSON ([`crate::codec`]): integers and text only.
//! A value that is JSON of another shape (a command's parameters, the part
//! of a reply the plugin asked to see, an item's data) travels as text
//! holding canonical JSON, which the module decodes into its own types. A
//! number that is not an integer reaches a plugin as text in its shortest
//! decimal form (`"1.68"`), so no float is ever in a module.
use crate::codec::{self, CodecError};
use crate::v1::{self, Invoke, ParamValue, Params, Problem};
use alloc::string::String;
use alloc::vec::Vec;
use serde::{Deserialize, Serialize};

/// The capability a harness plugin offers.
pub const STEP: &str = "step";
/// The [`Invoke`] parameter holding the state as text; empty at the start.
pub const PARAM_STATE: &str = "state";
/// The [`Invoke`] parameter holding the canonical [`Event`] as text.
pub const PARAM_EVENT: &str = "event";

/// Bounds of the wire that both sides hold. The host's execution bounds
/// (fuel, memory, the request and response sizes) are
/// `sparksmith_generators::Limits`, unchanged for this capability: the
/// envelope with the state and the event must fit
/// [`v1::limits::REQUEST_BYTES`], which these two leave room for.
pub mod limits {
    /// Largest state a plugin may return. A step decodes and encodes the
    /// whole state (measured: about 2.4 M fuel and 0.6 ms per kilobyte),
    /// so it holds what is open, never content or history.
    pub const STATE_BYTES: usize = 24 * 1024;
    /// Largest event the host builds; a view that would pass it is cut and
    /// flagged ([`super::Event::Reply`]'s `cut`).
    pub const EVENT_BYTES: usize = 24 * 1024;
    /// Most requests of one step.
    pub const REQUESTS: usize = 256;
    /// Largest text of one request field holding canonical JSON
    /// (parameters, item data, inputs, a result).
    pub const TEXT_BYTES: usize = 16 * 1024;
    /// Most bytes of a name: an entry, a file, a handle, a decision id.
    pub const NAME_BYTES: usize = 256;
    /// Most decisions in one [`super::Request::Record`].
    pub const DECISIONS: usize = 64;
    /// Most candidates of a decision.
    pub const CANDIDATES: usize = 32;
    /// Most pieces of evidence of a candidate.
    pub const EVIDENCE: usize = 8;
    /// Most handles in a model request's context, pointers in a `want`,
    /// read entries in `tools`, objects in a `changed` event, signals of
    /// a `listen`.
    pub const LIST: usize = 64;
    /// Most samples of one model request.
    pub const SAMPLES: u32 = 9;
}

/// What the host has, as far as a plugin's logic may depend on it. Never
/// a model's name: what differs per model is the harness's data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Host {
    /// A window that draws items, in the chat and in the app's other
    /// places. Without one (an MCP client) an item reaches the person as
    /// its text form.
    pub window: bool,
    /// The run's model is declared to take images.
    pub vision: bool,
}

/// Why a call or a model request gave no answer: the engine's one error
/// (`code`, `message`), or where a model's answer broke against its schema.
/// A call's `code` is the rule the refusal names when it names one (a
/// generator's own `param.*`), else the error's code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refusal {
    pub code: String,
    pub message: String,
}

/// What a model request used.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Usage {
    pub requests: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// How a run, or a child run, ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Made,
    /// Something was made and kept; decisions are still open.
    Partial,
    Cancelled,
    Failed,
}

/// What the host tells the plugin: exactly one per step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    /// The run starts; the state parameter is empty.
    Start {
        /// The run's inputs by name, as canonical JSON text. A `files`
        /// input is its attached documents (`[{"pages":…,"title":…}]`),
        /// never a path.
        inputs: String,
        /// The selected harness's `policies.json`, as canonical JSON text.
        policies: String,
        host: Host,
        /// What started the run: empty for the chat (an offer, `/`, the
        /// palette, a parent's `sub`), else the id of the manifest's
        /// contribution (a command, a tool, an importer, a resident run).
        via: String,
    },
    /// The answer to [`Request::Call`] or [`Request::Data`] `id`.
    Reply {
        id: u32,
        /// The whole reply stays with the host under this handle, which a
        /// later model request's `context` or an item's data may name.
        handle: String,
        /// The parts the request's `want` named, as canonical JSON text:
        /// an object from each pointer to what it reads. Empty on refusal.
        view: String,
        /// The view was cut to fit [`limits::EVENT_BYTES`]: lists keep
        /// their first items. Ask for less with a narrower `want`.
        cut: bool,
        /// The document's revision after the call, when it has one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<u64>,
        /// The call was refused; nothing changed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refusal: Option<Refusal>,
    },
    /// The answer to [`Request::Model`] `id`.
    Model {
        id: u32,
        /// One answer per sample that fits the schema, each canonical JSON
        /// text; the host has checked each against the schema.
        answers: Vec<String>,
        /// Handles of the answers, in the same order.
        handles: Vec<String>,
        /// Samples that gave no fitting answer, each with where it broke.
        refusals: Vec<Refusal>,
        usage: Usage,
        /// What each sample cost, in the order they were asked; its sum is
        /// `usage`. Empty from a host that does not count them apart.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        samples: Vec<Usage>,
    },
    /// The person's or agent's answer to [`Request::Item`] or
    /// [`Request::Decide`] `id`.
    Answer {
        id: u32,
        /// The action taken: an item's action id, or `choose` for a
        /// decision.
        action: String,
        /// The typed values as canonical JSON text: a decision's
        /// `{"value":…}`, an item's values, changed cells and chosen rows
        /// (`docs/decision-engine.md`, "Items").
        values: String,
        /// Who answered: `"person"` (interactive UI) or `"agent"`
        /// (external CLI/MCP driver). Empty/omitted for legacy hosts or
        /// recordings (treated as `"person"` for backward compatibility).
        #[serde(default, skip_serializing_if = "String::is_empty")]
        actor: String,
    },
    /// Something the person or agent did in the item `id`, which stays open
    /// ([`Waits::Open`]): a changed field, a picked row, a button, a
    /// pointer on a canvas. Any number of these follow one item.
    Input {
        id: u32,
        /// The action's id, or the part's id for a change in that part.
        action: String,
        /// What changed, as canonical JSON text, in the shape of an item's
        /// answer (`docs/decision-engine.md`, "Items").
        values: String,
        /// Who sent the input: `"person"` or `"agent"`. Empty/omitted for
        /// legacy hosts or recordings.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        actor: String,
    },
    /// A signal the run listens for ([`Request::Listen`] `id`): the
    /// selection moved, a file was opened or saved, the workspace changed.
    Signal {
        id: u32,
        /// The signal's name, one of the listen's.
        name: String,
        /// What it carries, as canonical JSON text.
        values: String,
    },
    /// The document moved under the run by another hand.
    Changed {
        revision: u64,
        /// Ids of the objects touched, at most [`limits::LIST`]; `more`
        /// says the list is not complete.
        touched: Vec<String>,
        more: bool,
    },
    /// The child run of [`Request::Sub`] `id` ended.
    Child {
        id: u32,
        outcome: Outcome,
        /// Its `done` result, as canonical JSON text.
        result: String,
        /// The handle of its ledger.
        ledger: String,
    },
    /// The person pressed Stop. Answer with [`Request::Done`]; what is
    /// open is given up and its replies are not delivered.
    Cancel,
    /// The host lost what it had open (a restart): say again every open
    /// request, from the state alone, changing nothing.
    Resume,
}

/// Where a piece of evidence comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// A page of an attached document: `reference` is its title.
    Document,
    /// An object of the design or of a source file: `reference` is its id.
    Object,
    /// An engine check or solver: `reference` is the entry.
    Check,
    /// A rule of the plugin: `reference` is the rule's id.
    Rule,
    /// A model answer: `reference` is its handle.
    Model,
    Person,
}

/// One thing that speaks for a candidate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    pub source: Source,
    pub reference: String,
    /// The 1-based page of a document; 0 otherwise.
    pub page: u32,
    /// The table, figure, section or cell, as a person would name it.
    pub location: String,
    /// The words or the value as the source has them.
    pub quote: String,
}

/// One answer a decision may take.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    /// The value as text (a number in its unit's integer form or as the
    /// source writes it; the decision's kind says which).
    pub value: String,
    pub title: String,
    pub evidence: Vec<Evidence>,
}

/// What a verifier found.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Verified {
    /// The verifier, as the manifest names it.
    pub by: String,
    pub ok: bool,
    pub note: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    High,
    Medium,
    Low,
}

/// A decision's answer: the value, who gave it and why, what verified it
/// and what it cost.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    pub value: String,
    /// The method that answered: `rule:<id>`, `check:<entry>`,
    /// `generate:<generator>`, `model`, `vote:<agreeing>/<samples>` or
    /// `person`.
    pub by: String,
    pub why: String,
    pub verified: Vec<Verified>,
    pub confidence: Confidence,
    pub usage: Usage,
    /// The document's revision the answer was verified at; 0 when the
    /// decision is about no document.
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Open,
    Settled,
    /// Waiting for the person.
    Person,
    /// Answered, and no verifier passed or none exists. What follows is
    /// the plugin's policy.
    Unverified,
    /// Its evidence changed since it was answered.
    Stale,
}

/// One decision: a question, candidates with evidence, and its answer once
/// it has one. The run's ledger, which the host keeps, is a list of these.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    /// Stable within the run and path-like: `pin/14/function/SPI2_D/direction`.
    pub id: String,
    /// One of the manifest's `decisions`.
    pub kind: String,
    /// The question in a person's words.
    pub question: String,
    pub candidates: Vec<Candidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<Answer>,
    pub status: Status,
}

/// Whether an item takes an answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Waits {
    /// Shown and left as it is; no answer.
    No,
    /// One [`Event::Answer`] closes it.
    Once,
    /// It stays open: each thing the person does in it is an
    /// [`Event::Input`], an `item` request with its id replaces its data,
    /// and [`Request::Close`] ends it.
    Open,
}

/// The place an item is drawn when the request names none.
pub const PLACE_CHAT: &str = "chat";

/// What the plugin asks of the host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// One call through the front door, as the run's caller under the
    /// run's grant, in the run's turn. Answered by [`Event::Reply`].
    Call {
        id: u32,
        entry: String,
        /// The parameters as canonical JSON text; a length is integer
        /// nanometres or unit text (`"0.25mm"`).
        params: String,
        /// JSON pointers into the reply the plugin wants to see; empty:
        /// nothing but the handle.
        want: Vec<String>,
        dry_run: bool,
    },
    /// Read a file of the plugin's `data/` folder or of the selected
    /// harness. Answered by [`Event::Reply`].
    Data {
        id: u32,
        /// The file, relative to the bundle (`data/maps/type-codes.json`)
        /// or to the harness (`harness:examples/pins.json`).
        file: String,
        want: Vec<String>,
    },
    /// One request to the run's model. Answered by [`Event::Model`].
    Model {
        id: u32,
        /// A prompt file of the harness, by name (`prompts/<name>.md`).
        prompt: String,
        /// Values the prompt's placeholders take, as canonical JSON text.
        values: String,
        /// Handles of what the model is given to read, each as untrusted
        /// data.
        context: Vec<String>,
        /// The answer's schema, a file of the harness by name
        /// (`schemas/<name>.json`).
        schema: String,
        /// Read entries the model may call while it answers; empty: one
        /// typed answer and no tools. Only entries the harness lists.
        tools: Vec<String>,
        /// How many independent answers to get, from 1.
        samples: u32,
    },
    /// Draw an item from a layout of the bundle (`data/items/<layout>.json`)
    /// and this data. Answered as its `waits` says. An item whose id is
    /// that of one still open replaces that item's data and place.
    Item {
        id: u32,
        layout: String,
        /// The item's data as canonical JSON text; its layout's pointers
        /// read it. Handles and evidence in it are resolved by the host.
        data: String,
        waits: Waits,
        /// Where the app draws it: [`PLACE_CHAT`] (in the run's block of
        /// the conversation), `window` (opened as its own larger window,
        /// and kept in the conversation too), or the id of a place the
        /// manifest contributes (a panel, a Browser section, a tool's
        /// options). The host refuses a place it does not have.
        place: String,
    },
    /// A decision for the person, drawn as the standard options item.
    /// Answered by [`Event::Answer`] with `{"value":…}`.
    Decide {
        id: u32,
        decision: Decision,
        /// The candidate chosen when the card appears; empty for none.
        recommended: String,
    },
    /// Run another plugin as a child with its own state, under the
    /// smaller of its reach and this run's. Answered by [`Event::Child`].
    Sub {
        id: u32,
        plugin: String,
        /// Its inputs as canonical JSON text; a document is named by its
        /// handle.
        inputs: String,
    },
    /// Wake the run on signals of the app, each by its name
    /// (`docs/decision-engine.md`, "Signals"). Answered by any number of
    /// [`Event::Signal`] until it is closed. A run with a listen open and
    /// nothing else waits without cost.
    Listen { id: u32, signals: Vec<String> },
    /// End an item that stays open, or a listen. No answer.
    Close { id: u32 },
    /// Append decisions to the run's ledger, replacing those of the same
    /// id. No answer.
    Record { decisions: Vec<Decision> },
    /// Close the current undo step and open the next under this label. No
    /// answer.
    Checkpoint { label: String },
    /// The run ended. No answer; nothing may be open afterwards.
    Done {
        outcome: Outcome,
        /// One line for the result card.
        summary: String,
        /// The result card's content as canonical JSON text: the data of
        /// the bundle's `result` item layout.
        result: String,
    },
}

impl Request {
    /// The id an event answers this request by, when it takes an answer.
    pub fn id(&self) -> Option<u32> {
        match self {
            Self::Call { id, .. }
            | Self::Data { id, .. }
            | Self::Model { id, .. }
            | Self::Decide { id, .. }
            | Self::Sub { id, .. }
            | Self::Listen { id, .. } => Some(*id),
            Self::Item { id, waits, .. } => (*waits != Waits::No).then_some(*id),
            Self::Close { .. }
            | Self::Record { .. }
            | Self::Checkpoint { .. }
            | Self::Done { .. } => None,
        }
    }
}

/// What one step returns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    /// The plugin's state as canonical JSON text, opaque to the host.
    pub state: String,
    pub requests: Vec<Request>,
}

fn problem(code: &str, message: String) -> Problem {
    Problem {
        code: code.into(),
        field: None,
        message,
    }
}

/// The [`Invoke`] of one step: the state as it was returned (empty at the
/// start) and the event.
pub fn invoke(state: &str, event: &Event) -> Result<Invoke, CodecError> {
    let event = codec::encode(event)?;
    let event = String::from_utf8(event).map_err(|_| CodecError::NotCanonical)?;
    let mut params = Params::new();
    params.insert(PARAM_STATE.into(), ParamValue::Text(state.into()));
    params.insert(PARAM_EVENT.into(), ParamValue::Text(event));
    Ok(Invoke {
        abi: v1::ABI,
        capability: STEP.into(),
        params,
        scope: None,
    })
}

/// The state (`None` at the start) and the event of a step's [`Invoke`].
pub fn read(invoke: &Invoke) -> Result<(Option<&str>, Event), Problem> {
    if invoke.capability != STEP {
        return Err(problem(
            "capability.unknown",
            alloc::format!(
                "This request is for \"{}\", not \"{STEP}\".",
                invoke.capability
            ),
        ));
    }
    let text = |key: &str| match invoke.params.get(key) {
        Some(ParamValue::Text(text)) => Ok(text.as_str()),
        _ => Err(problem(
            "step.request",
            alloc::format!("A step needs the text parameter \"{key}\"."),
        )),
    };
    let state = text(PARAM_STATE)?;
    if state.len() > limits::STATE_BYTES {
        return Err(problem(
            "step.state_too_large",
            alloc::format!(
                "The state is {} bytes, more than the {} a step carries.",
                state.len(),
                limits::STATE_BYTES
            ),
        ));
    }
    let event = codec::decode(text(PARAM_EVENT)?.as_bytes(), limits::EVENT_BYTES).map_err(|e| {
        problem(
            "step.event",
            alloc::format!("The event does not read: {e}."),
        )
    })?;
    Ok(((!state.is_empty()).then_some(state), event))
}

impl Output {
    /// The bounds a host holds an output to before it acts on it: the
    /// state's size, the number of requests, each text and name, each list
    /// and distinct ids among the requests that take an answer. The first
    /// problem, in plain words.
    pub fn check(&self) -> Result<(), Problem> {
        let bad = |message: String| Err(problem("step.output", message));
        if self.state.len() > limits::STATE_BYTES {
            return Err(problem(
                "step.state_too_large",
                alloc::format!(
                    "The plugin's state is {} bytes, more than the {} a step carries.",
                    self.state.len(),
                    limits::STATE_BYTES
                ),
            ));
        }
        if self.requests.len() > limits::REQUESTS {
            return bad(alloc::format!(
                "The step makes {} requests, more than {}.",
                self.requests.len(),
                limits::REQUESTS
            ));
        }
        let mut ids: Vec<u32> = Vec::new();
        for request in &self.requests {
            if let Some(id) = request.id() {
                if ids.contains(&id) {
                    return bad(alloc::format!("Two requests of one step have the id {id}."));
                }
                ids.push(id);
            }
            let (names, texts, lists): (Vec<&str>, Vec<&str>, Vec<usize>) = match request {
                Request::Call {
                    entry,
                    params,
                    want,
                    ..
                } => (
                    core::iter::once(entry.as_str())
                        .chain(want.iter().map(String::as_str))
                        .collect(),
                    alloc::vec![params.as_str()],
                    alloc::vec![want.len()],
                ),
                Request::Data { file, want, .. } => (
                    core::iter::once(file.as_str())
                        .chain(want.iter().map(String::as_str))
                        .collect(),
                    Vec::new(),
                    alloc::vec![want.len()],
                ),
                Request::Model {
                    prompt,
                    values,
                    context,
                    schema,
                    tools,
                    samples,
                    ..
                } => {
                    if *samples == 0 || *samples > limits::SAMPLES {
                        return bad(alloc::format!(
                            "A model request asks for {samples} samples; from 1 to {}.",
                            limits::SAMPLES
                        ));
                    }
                    (
                        [prompt.as_str(), schema.as_str()]
                            .into_iter()
                            .chain(context.iter().map(String::as_str))
                            .chain(tools.iter().map(String::as_str))
                            .collect(),
                        alloc::vec![values.as_str()],
                        alloc::vec![context.len(), tools.len()],
                    )
                }
                Request::Item {
                    layout,
                    data,
                    place,
                    ..
                } => {
                    if place.is_empty() {
                        return bad(
                            "An item names its place; in the conversation it is \"chat\".".into(),
                        );
                    }
                    (
                        alloc::vec![layout.as_str(), place.as_str()],
                        alloc::vec![data.as_str()],
                        Vec::new(),
                    )
                }
                Request::Listen { signals, .. } => {
                    if signals.is_empty() {
                        return bad("A listen names the signals it waits for.".into());
                    }
                    (
                        signals.iter().map(String::as_str).collect(),
                        Vec::new(),
                        alloc::vec![signals.len()],
                    )
                }
                Request::Close { .. } => (Vec::new(), Vec::new(), Vec::new()),
                Request::Decide {
                    decision,
                    recommended,
                    ..
                } => {
                    decision.check()?;
                    (alloc::vec![recommended.as_str()], Vec::new(), Vec::new())
                }
                Request::Sub { plugin, inputs, .. } => (
                    alloc::vec![plugin.as_str()],
                    alloc::vec![inputs.as_str()],
                    Vec::new(),
                ),
                Request::Record { decisions } => {
                    if decisions.len() > limits::DECISIONS {
                        return bad(alloc::format!(
                            "A record holds {} decisions, more than {}.",
                            decisions.len(),
                            limits::DECISIONS
                        ));
                    }
                    for decision in decisions {
                        decision.check()?;
                    }
                    (Vec::new(), Vec::new(), Vec::new())
                }
                Request::Checkpoint { label } => {
                    (alloc::vec![label.as_str()], Vec::new(), Vec::new())
                }
                Request::Done {
                    summary, result, ..
                } => (
                    alloc::vec![summary.as_str()],
                    alloc::vec![result.as_str()],
                    Vec::new(),
                ),
            };
            if let Some(name) = names.iter().find(|n| n.len() > limits::NAME_BYTES) {
                return bad(alloc::format!(
                    "{} is {} bytes; at most {}.",
                    bounded_names(request),
                    name.len(),
                    limits::NAME_BYTES
                ));
            }
            if let Some(text) = texts.iter().find(|t| t.len() > limits::TEXT_BYTES) {
                return bad(alloc::format!(
                    "A request carries {} bytes of data; at most {}. Keep content with the host and name its handle.",
                    text.len(),
                    limits::TEXT_BYTES
                ));
            }
            if lists.iter().any(|n| *n > limits::LIST) {
                return bad(alloc::format!(
                    "A request lists more than {} names.",
                    limits::LIST
                ));
            }
        }
        if let Some(at) = self
            .requests
            .iter()
            .position(|r| matches!(r, Request::Done { .. }))
            && at + 1 != self.requests.len()
        {
            return bad("The end of the run must be the step's last request.".into());
        }
        Ok(())
    }
}

impl Decision {
    /// The bounds of one decision.
    pub fn check(&self) -> Result<(), Problem> {
        let bad = |message: String| Err(problem("step.decision", message));
        if self.id.is_empty() || self.id.len() > limits::NAME_BYTES {
            return bad(alloc::format!(
                "A decision's id is 1 to {} bytes.",
                limits::NAME_BYTES
            ));
        }
        if self.kind.is_empty() || self.kind.len() > limits::NAME_BYTES {
            return bad(alloc::format!("Decision {} names no kind.", self.id));
        }
        if self.candidates.len() > limits::CANDIDATES {
            return bad(alloc::format!(
                "Decision {} has {} candidates, more than {}.",
                self.id,
                self.candidates.len(),
                limits::CANDIDATES
            ));
        }
        if self
            .candidates
            .iter()
            .any(|c| c.evidence.len() > limits::EVIDENCE)
        {
            return bad(alloc::format!(
                "A candidate of decision {} has more than {} pieces of evidence.",
                self.id,
                limits::EVIDENCE
            ));
        }
        let answered = self.answer.is_some();
        let needs = matches!(
            self.status,
            Status::Settled | Status::Unverified | Status::Stale
        );
        if answered != needs {
            return bad(alloc::format!(
                "Decision {} is {:?} {} an answer.",
                self.id,
                self.status,
                if answered { "with" } else { "without" }
            ));
        }
        Ok(())
    }
}

/// What of `request` is held to [`limits::NAME_BYTES`], in words for a
/// refusal that names it: a short text that never carries outside content.
fn bounded_names(request: &Request) -> &'static str {
    match request {
        Request::Call { .. } => "A call's entry or a wanted pointer",
        Request::Data { .. } => "A file's name or a wanted pointer",
        Request::Model { .. } => "A model request's prompt, schema, context or tool name",
        Request::Item { .. } => "An item's layout or place",
        Request::Decide { .. } => "A decision's recommended value",
        Request::Sub { .. } => "A child plugin's name",
        Request::Listen { .. } => "A signal's name",
        Request::Checkpoint { .. } => "An undo step's label",
        Request::Done { .. } => "The run's summary",
        Request::Close { .. } | Request::Record { .. } => "A name",
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    fn decision(status: Status, answered: bool) -> Decision {
        Decision {
            id: "pin/14/function/SPI2_D/direction".into(),
            kind: "pin.direction".into(),
            question: "Which way does SPI2_D on pin 14 go?".into(),
            candidates: vec![Candidate {
                value: "bidirectional".into(),
                title: "Bidirectional".into(),
                evidence: vec![Evidence {
                    source: Source::Document,
                    reference: "chip.pdf".into(),
                    page: 26,
                    location: "Table 2-3".into(),
                    quote: "I1/O/T".into(),
                }],
            }],
            answer: answered.then(|| Answer {
                value: "bidirectional".into(),
                by: "rule:type-code-map".into(),
                why: "I1/O/T is input, output and high impedance".into(),
                verified: vec![Verified {
                    by: "direction-against-table".into(),
                    ok: true,
                    note: String::new(),
                }],
                confidence: Confidence::High,
                usage: Usage::default(),
                revision: 41,
            }),
            status,
        }
    }

    fn events() -> Vec<Event> {
        vec![
            Event::Start {
                inputs: r#"{"part":"EX-1"}"#.into(),
                policies: "{}".into(),
                host: Host {
                    window: true,
                    vision: false,
                },
                via: "outline-tool".into(),
            },
            Event::Reply {
                id: 1,
                handle: "blob:1".into(),
                view: r#"{"/accepted":true}"#.into(),
                cut: false,
                revision: Some(4),
                refusal: None,
            },
            Event::Reply {
                id: 2,
                handle: String::new(),
                view: String::new(),
                cut: false,
                revision: None,
                refusal: Some(Refusal {
                    code: "invalid_input".into(),
                    message: "Lead thickness 0.01 mm is outside the range.".into(),
                }),
            },
            Event::Model {
                id: 3,
                answers: vec![r#"{"pins":5}"#.into()],
                handles: vec!["blob:2".into()],
                refusals: Vec::new(),
                usage: Usage {
                    requests: 1,
                    input_tokens: 9000,
                    output_tokens: 400,
                },
                samples: vec![Usage {
                    requests: 1,
                    input_tokens: 9000,
                    output_tokens: 400,
                }],
            },
            Event::Answer {
                id: 4,
                action: "choose".into(),
                values: r#"{"value":"tabbed"}"#.into(),
                actor: "person".into(),
            },
            Event::Input {
                id: 4,
                action: "pins".into(),
                values: r#"{"chosen":{"pins":["15"]}}"#.into(),
                actor: String::new(),
            },
            Event::Signal {
                id: 7,
                name: "selection".into(),
                values: r#"{"objects":["via:12"]}"#.into(),
            },
            Event::Changed {
                revision: 9,
                touched: vec!["draft:26".into()],
                more: false,
            },
            Event::Child {
                id: 5,
                outcome: Outcome::Partial,
                result: "{}".into(),
                ledger: "ledger:2".into(),
            },
            Event::Cancel,
            Event::Resume,
        ]
    }

    fn requests() -> Vec<Request> {
        vec![
            Request::Call {
                id: 1,
                entry: "library.pinout_preview".into(),
                params: r#"{"document":"blob:2"}"#.into(),
                want: vec!["/findings".into()],
                dry_run: false,
            },
            Request::Data {
                id: 2,
                file: "data/maps/type-codes.json".into(),
                want: vec![String::new()],
            },
            Request::Model {
                id: 3,
                prompt: "pin-table".into(),
                values: r#"{"terminals":5}"#.into(),
                context: vec!["blob:page-3".into()],
                schema: "pin-table".into(),
                tools: Vec::new(),
                samples: 3,
            },
            Request::Item {
                id: 4,
                layout: "pins".into(),
                data: r#"{"rows":[]}"#.into(),
                waits: Waits::Once,
                place: PLACE_CHAT.into(),
            },
            Request::Decide {
                id: 5,
                decision: decision(Status::Person, false),
                recommended: "bidirectional".into(),
            },
            Request::Sub {
                id: 6,
                plugin: "part-design".into(),
                inputs: r#"{"part":"EX-1"}"#.into(),
            },
            Request::Listen {
                id: 7,
                signals: vec!["selection".into()],
            },
            Request::Item {
                id: 0,
                layout: "progress".into(),
                data: "{}".into(),
                waits: Waits::No,
                place: "window".into(),
            },
            Request::Close { id: 7 },
            Request::Record {
                decisions: vec![decision(Status::Settled, true)],
            },
            Request::Checkpoint {
                label: "Import: parts".into(),
            },
            Request::Done {
                outcome: Outcome::Made,
                summary: "Made EX-1.".into(),
                result: "{}".into(),
            },
        ]
    }

    #[test]
    fn every_event_rides_in_the_abi_s_invoke_and_reads_back() -> Result<(), String> {
        for event in events() {
            let state = if matches!(event, Event::Start { .. }) {
                ""
            } else {
                r#"{"v":1}"#
            };
            let invoke = invoke(state, &event).map_err(|e| e.to_string())?;
            // The envelope is the ABI's own, canonical like any request.
            let bytes = codec::encode(&invoke).map_err(|e| e.to_string())?;
            let back: Invoke =
                codec::decode(&bytes, v1::limits::REQUEST_BYTES).map_err(|e| e.to_string())?;
            let (read_state, read_event) = read(&back).map_err(|p| p.message)?;
            assert_eq!(read_state, (!state.is_empty()).then_some(state));
            assert_eq!(read_event, event);
        }
        Ok(())
    }

    #[test]
    fn an_output_is_canonical_and_within_its_bounds() -> Result<(), String> {
        let output = Output {
            state: r#"{"v":1}"#.into(),
            requests: requests(),
        };
        let bytes = codec::encode(&output).map_err(|e| e.to_string())?;
        let back: Output =
            codec::decode(&bytes, v1::limits::RESPONSE_BYTES).map_err(|e| e.to_string())?;
        assert_eq!(back, output);
        output.check().map_err(|p| p.message)?;
        // What takes an answer has an id; what does not has none.
        let ids: Vec<Option<u32>> = output.requests.iter().map(Request::id).collect();
        assert_eq!(
            ids,
            [
                Some(1),
                Some(2),
                Some(3),
                Some(4),
                Some(5),
                Some(6),
                Some(7),
                None,
                None,
                None,
                None,
                None
            ]
        );
        Ok(())
    }

    #[test]
    fn outputs_past_a_bound_are_refused_in_plain_words() {
        let refused = |output: Output| output.check().err().map(|p| (p.code, p.message));
        // A summary past the name bound is refused naming the summary, not
        // "a name".
        let long = refused(Output {
            state: String::new(),
            requests: vec![Request::Done {
                outcome: Outcome::Failed,
                summary: "s".repeat(limits::NAME_BYTES + 33),
                result: "{}".into(),
            }],
        });
        assert!(
            long.as_ref()
                .is_some_and(|(_, m)| m.starts_with("The run's summary is 289 bytes")),
            "{long:?}"
        );
        let big = refused(Output {
            state: "x".repeat(limits::STATE_BYTES + 1),
            requests: Vec::new(),
        });
        assert_eq!(
            big.map(|(code, _)| code),
            Some("step.state_too_large".to_string())
        );
        let twice = refused(Output {
            state: String::new(),
            requests: vec![requests().remove(0), requests().remove(0)],
        });
        assert!(twice.is_some_and(|(_, m)| m.contains("the id 1")));
        let early = refused(Output {
            state: String::new(),
            requests: vec![requests().remove(11), requests().remove(10)],
        });
        assert!(early.is_some_and(|(_, m)| m.contains("last request")));
        let content = refused(Output {
            state: String::new(),
            requests: vec![Request::Item {
                id: 1,
                layout: "pins".into(),
                data: "x".repeat(limits::TEXT_BYTES + 1),
                waits: Waits::No,
                place: PLACE_CHAT.into(),
            }],
        });
        assert!(content.is_some_and(|(_, m)| m.contains("handle")));
        let nowhere = refused(Output {
            state: String::new(),
            requests: vec![Request::Item {
                id: 1,
                layout: "pins".into(),
                data: "{}".into(),
                waits: Waits::Open,
                place: String::new(),
            }],
        });
        assert!(nowhere.is_some_and(|(_, m)| m.contains("place")));
        let deaf = refused(Output {
            state: String::new(),
            requests: vec![Request::Listen {
                id: 1,
                signals: Vec::new(),
            }],
        });
        assert!(deaf.is_some_and(|(_, m)| m.contains("signals")));
        // A settled decision has its answer; an open one has none.
        assert!(decision(Status::Settled, false).check().is_err());
        assert!(decision(Status::Open, true).check().is_err());
        assert!(decision(Status::Unverified, true).check().is_ok());
    }

    #[test]
    fn a_request_for_another_capability_or_a_broken_event_is_refused() -> Result<(), String> {
        let mut other = invoke("", &Event::Cancel).map_err(|e| e.to_string())?;
        other.capability = v1::GENERATE_PART.into();
        assert_eq!(
            read(&other).err().map(|p| p.code),
            Some("capability.unknown".to_string())
        );
        let mut broken = invoke("", &Event::Cancel).map_err(|e| e.to_string())?;
        broken.params.insert(
            PARAM_EVENT.into(),
            ParamValue::Text(r#"{"start":{}}"#.into()),
        );
        assert_eq!(
            read(&broken).err().map(|p| p.code),
            Some("step.event".to_string())
        );
        Ok(())
    }
}
