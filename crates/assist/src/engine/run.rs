//! One run of a plugin, as the host holds it (`docs/decision-engine.md`,
//! "The wire"): the plugin's state, what is open, the ledger, the content
//! behind handles and the record of every step. [`Run::deliver`] is the one
//! way a run moves: an event in, the plugin's requests out, with the wire's
//! rules held on both.
use super::store::{Blobs, Ledger};
use crate::settings::PluginLimits;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sparksmith_generator_abi::step::{Event, Outcome, Output, Request, Waits};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

/// What one step returned and took.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stepped {
    pub output: Output,
    /// The fuel the step took; 0 where nothing meters it.
    pub fuel: u64,
}

/// A plugin's `step`: the same state and event give the same output.
pub trait Stepper {
    /// One step. An error is the plugin's own refusal or a broken bound,
    /// in plain words; the run ends failed with it.
    fn step(&self, state: &str, event: &Event) -> Result<Stepped, String>;
}

impl Stepper for sparksmith_generators::Loaded<'_> {
    fn step(&self, state: &str, event: &Event) -> Result<Stepped, String> {
        sparksmith_generators::Loaded::step(self, state, event)
            .map(|stepped| Stepped {
                output: stepped.output,
                fuel: stepped.fuel_used,
            })
            .map_err(|failure| failure.to_string())
    }
}

/// What a request that is still open waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Open {
    Call,
    Data,
    Model,
    Decide,
    Sub,
    /// An item that waits once, or stays open.
    Item(Waits),
    Listen,
}

/// One row of the run's record: what a step was given and what it gave.
/// A replay feeds `event` to the module and must get the same
/// `state_sha256` and `requests`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StepRow {
    /// Always `step`: the row's kind among the recording's rows.
    pub record: String,
    /// From 1.
    pub n: u64,
    pub event: Event,
    pub state_sha256: String,
    /// The state's size after the step, bytes (0 in records made before
    /// it was kept): what a plugin keeps, against the step's bound.
    #[serde(default)]
    pub state_bytes: usize,
    pub requests: Vec<Request>,
    pub fuel: u64,
    pub ms: f64,
}

/// How a run ended, as its plugin said it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ended {
    pub outcome: Outcome,
    /// One line for the folded block.
    pub summary: String,
    /// The result item's data, as canonical JSON text.
    pub result: String,
}

/// A run. Everything but the record's rows is what a host keeps to go on
/// after a restart ([`Run::resume`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Run {
    state: String,
    open: BTreeMap<u32, Open>,
    pub ledger: Ledger,
    pub blobs: Blobs,
    /// Each (state, answering event) the run has met, by hash: meeting one
    /// again is a loop that cannot end.
    met: BTreeSet<String>,
    ended: Option<Ended>,
    steps: u64,
    #[serde(skip)]
    rows: Vec<StepRow>,
    /// The plugin's limits, the person's (Settings › Plugins): set when
    /// the run starts or goes on, never kept with it.
    #[serde(skip)]
    limits: PluginLimits,
}

fn sha256(parts: &[&[u8]]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// What the plugin can tell of an answering event, for the guard against
/// a run that goes round for ever: the event without what the host
/// numbers afresh each time (handles, the revision, what a model request
/// used). `None` for an event that answers no single request.
/// `event` with every text in it in Unicode NFC. Unchanged when it already
/// is, which is nearly always: the round trip is taken only otherwise.
pub(crate) fn nfc_event(event: Event) -> Result<Event, String> {
    use unicode_normalization::{UnicodeNormalization, is_nfc};
    fn all_nfc(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::String(s) => is_nfc(s),
            serde_json::Value::Array(items) => items.iter().all(all_nfc),
            serde_json::Value::Object(map) => map.iter().all(|(k, v)| is_nfc(k) && all_nfc(v)),
            _ => true,
        }
    }
    fn to_nfc(value: serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::String(s) => serde_json::Value::String(s.nfc().collect()),
            serde_json::Value::Array(items) => {
                serde_json::Value::Array(items.into_iter().map(to_nfc).collect())
            }
            serde_json::Value::Object(map) => serde_json::Value::Object(
                map.into_iter()
                    .map(|(k, v)| (k.nfc().collect(), to_nfc(v)))
                    .collect(),
            ),
            other => other,
        }
    }
    let value = serde_json::to_value(&event).map_err(|e| e.to_string())?;
    if all_nfc(&value) {
        return Ok(event);
    }
    serde_json::from_value(to_nfc(value))
        .map_err(|e| format!("The event could not be put in Unicode NFC: {e}"))
}

fn seen_as(event: &Event) -> Option<String> {
    let seen = match event {
        Event::Reply {
            id,
            view,
            cut,
            refusal,
            ..
        } => serde_json::json!({"reply": id, "view": view, "cut": cut, "refusal": refusal}),
        Event::Model {
            id,
            answers,
            refusals,
            ..
        } => serde_json::json!({"model": id, "answers": answers, "refusals": refusals}),
        Event::Answer {
            id,
            action,
            values,
            actor,
        } => {
            if actor.is_empty() {
                serde_json::json!({"answer": id, "action": action, "values": values})
            } else {
                serde_json::json!({"answer": id, "action": action, "values": values, "actor": actor})
            }
        }
        Event::Child {
            id,
            outcome,
            result,
            ..
        } => serde_json::json!({"child": id, "outcome": outcome, "result": result}),
        _ => return None,
    };
    Some(seen.to_string())
}

impl Run {
    pub fn new() -> Self {
        Self::default()
    }

    /// The plugin's state, as it last returned it.
    pub fn state(&self) -> &str {
        &self.state
    }

    /// The requests that wait for an answer, by id.
    pub fn open(&self) -> &BTreeMap<u32, Open> {
        &self.open
    }

    pub fn ended(&self) -> Option<&Ended> {
        self.ended.as_ref()
    }

    /// The rows recorded since this value was made or restored.
    pub fn rows(&self) -> &[StepRow] {
        &self.rows
    }

    /// Steps taken over the run's whole life.
    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// Hold the run to `limits` from its next step.
    pub fn set_limits(&mut self, limits: PluginLimits) {
        self.limits = limits;
    }

    /// The limits the run is held to.
    pub fn limits(&self) -> PluginLimits {
        self.limits
    }

    /// Whether `event` is delivered now: the start of a run that has not
    /// started, an answer to a request that waits for that kind of answer,
    /// or one of the events every run gets.
    fn awaited(&self, event: &Event) -> Result<bool, String> {
        let open = |id: &u32| self.open.get(id).copied();
        Ok(match event {
            Event::Start { .. } => {
                if self.steps > 0 {
                    return Err("The run has already started.".into());
                }
                true
            }
            Event::Reply { id, .. } => matches!(open(id), Some(Open::Call | Open::Data)),
            Event::Model { id, .. } => open(id) == Some(Open::Model),
            Event::Child { id, .. } => open(id) == Some(Open::Sub),
            Event::Answer { id, .. } => {
                matches!(open(id), Some(Open::Decide | Open::Item(Waits::Once)))
            }
            Event::Input { id, .. } => open(id) == Some(Open::Item(Waits::Open)),
            Event::Signal { id, .. } => open(id) == Some(Open::Listen),
            Event::Changed { .. } | Event::Cancel | Event::Resume => self.steps > 0,
        })
    }

    /// Deliver `event`: one step of the plugin, with the wire's rules held.
    /// The answer is the step's requests, for the host to carry out (the
    /// ledger's `record` is already applied). An event nothing waits for is
    /// not delivered and answers no requests. An error ends the run: the
    /// plugin broke a rule or a bound, or refused the step.
    pub fn deliver(&mut self, stepper: &dyn Stepper, event: Event) -> Result<Vec<Request>, String> {
        // The step wire carries text in Unicode NFC only; a datasheet's
        // page text or a model's answer may not be (an ohm sign, U+2126,
        // for the Greek capital omega), so the event is made NFC first.
        let event = nfc_event(event)?;
        if self.ended.is_some() || !self.awaited(&event)? {
            return Ok(Vec::new());
        }
        let answers = match &event {
            Event::Reply { id, .. }
            | Event::Model { id, .. }
            | Event::Child { id, .. }
            | Event::Answer { id, .. } => Some(*id),
            _ => None,
        };
        if self.steps >= self.limits.steps {
            return Err(format!(
                "The run took {} steps, the most this plugin may take, so it was stopped. The limit is set in Settings › Plugins.",
                self.limits.steps
            ));
        }
        if self.blobs.bytes() > self.limits.content_bytes() {
            return Err(format!(
                "The run keeps {} MiB of replies, answers and files, more than the {} MiB this plugin may keep, so it was stopped. The limit is set in Settings › Plugins.",
                self.blobs.bytes().div_ceil(1024 * 1024),
                self.limits.content_mib
            ));
        }
        let seen_key =
            seen_as(&event).map(|seen| sha256(&[self.state.as_bytes(), seen.as_bytes()]));
        if let Some(ref key) = seen_key
            && self.met.contains(key)
        {
            return Err(
                "The plugin got the same answer in the same state a second time, so it would go round for ever. The run was stopped."
                    .into(),
            );
        }
        let started = Instant::now();
        let Stepped { output, fuel } = step_compat(stepper, &self.state, &event)?;
        if let Some(key) = seen_key {
            self.met.insert(key);
        }
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        output.check().map_err(|problem| problem.message)?;
        // The step is taken: what it answered is closed, and a restart or a
        // Stop has given up everything that was open.
        match &event {
            Event::Cancel | Event::Resume => self.open.clear(),
            _ => {
                if let Some(id) = answers {
                    self.open.remove(&id);
                }
            }
        }
        for request in &output.requests {
            self.take(request)?;
        }
        if matches!(event, Event::Cancel) && self.ended.is_none() {
            // Stop holds whatever the plugin answered.
            self.open.clear();
            self.ended = Some(Ended {
                outcome: Outcome::Cancelled,
                summary: "Stopped.".into(),
                result: "{}".into(),
            });
        }
        if self.ended.is_none() && self.open.is_empty() {
            return Err(
                "The plugin asked for nothing and did not end the run, so nothing could ever wake it. The run was stopped."
                    .into(),
            );
        }
        self.state = output.state;
        self.steps += 1;
        self.rows.push(StepRow {
            record: "step".into(),
            n: self.steps,
            event,
            state_sha256: sha256(&[self.state.as_bytes()]),
            state_bytes: self.state.len(),
            requests: output.requests.clone(),
            fuel,
            ms,
        });
        Ok(output.requests)
    }

    /// Hold one request to the rules of what is open, and apply what is the
    /// run's own: the ledger and the end.
    fn take(&mut self, request: &Request) -> Result<(), String> {
        let mut wait = |id: u32, kind: Open| match self.open.insert(id, kind) {
            // An item with the id of an open item replaces it.
            Some(Open::Item(_)) if matches!(kind, Open::Item(_)) => Ok(()),
            Some(_) => Err(format!(
                "The plugin gave the id {id} to a request while another with that id was still open."
            )),
            None => Ok(()),
        };
        match request {
            Request::Call { id, .. } => wait(*id, Open::Call),
            Request::Data { id, .. } => wait(*id, Open::Data),
            Request::Model { id, .. } => wait(*id, Open::Model),
            Request::Decide { id, .. } => wait(*id, Open::Decide),
            Request::Sub { id, .. } => wait(*id, Open::Sub),
            Request::Listen { id, .. } => wait(*id, Open::Listen),
            Request::Item {
                waits: Waits::No, ..
            } => Ok(()),
            Request::Item { id, waits, .. } => wait(*id, Open::Item(*waits)),
            Request::Close { id } => match self.open.get(id) {
                Some(Open::Item(_) | Open::Listen) => {
                    self.open.remove(id);
                    Ok(())
                }
                _ => Err(format!(
                    "The plugin closed {id}, which is no open item and no listen."
                )),
            },
            Request::Record { decisions } => {
                self.ledger.record(decisions);
                Ok(())
            }
            Request::Checkpoint { .. } => Ok(()),
            Request::Done {
                outcome,
                summary,
                result,
            } => {
                let given_up = matches!(outcome, Outcome::Cancelled | Outcome::Failed);
                if !given_up && !self.open.is_empty() {
                    let ids: Vec<String> = self.open.keys().map(u32::to_string).collect();
                    return Err(format!(
                        "The plugin ended the run with requests still open ({}).",
                        ids.join(", ")
                    ));
                }
                self.open.clear();
                self.ended = Some(Ended {
                    outcome: *outcome,
                    summary: summary.clone(),
                    result: result.clone(),
                });
                Ok(())
            }
        }
    }

    /// After a restart: the plugin says again what is open, from its state
    /// alone, and the host carries those requests out anew.
    pub fn resume(&mut self, stepper: &dyn Stepper) -> Result<Vec<Request>, String> {
        let state = self.state.clone();
        let requests = self.deliver(stepper, Event::Resume)?;
        if self.state != state {
            return Err(
                "The plugin changed its state on resume; it may only say again what is open."
                    .into(),
            );
        }
        Ok(requests)
    }
}

/// Step `stepper` with a single compatibility retry for legacy prebuilt WASM
/// bundles compiled before `actor` was added to `Event::Answer`/`Event::Input`.
fn step_compat(stepper: &dyn Stepper, state: &str, event: &Event) -> Result<Stepped, String> {
    match stepper.step(state, event) {
        Ok(stepped) => Ok(stepped),
        Err(why) if why.contains("unknown field `actor`") => {
            let legacy = match event {
                Event::Answer {
                    id, action, values, ..
                } => Some(Event::Answer {
                    id: *id,
                    action: action.clone(),
                    values: values.clone(),
                    actor: String::new(),
                }),
                Event::Input {
                    id, action, values, ..
                } => Some(Event::Input {
                    id: *id,
                    action: action.clone(),
                    values: values.clone(),
                    actor: String::new(),
                }),
                _ => None,
            };
            match legacy {
                Some(legacy_event) => stepper.step(state, &legacy_event),
                None => Err(why),
            }
        }
        Err(why) => Err(why),
    }
}

/// Replay recorded rows on `stepper`: each row's event, on the state the
/// row before it left, must give the recorded state and requests again. No
/// model and no entry is called. The first difference, in words.
pub fn replay(stepper: &dyn Stepper, rows: &[StepRow]) -> Result<(), String> {
    let mut state = String::new();
    for row in rows {
        let Stepped { output, .. } = step_compat(stepper, &state, &row.event)
            .map_err(|why| format!("step {}: {why}", row.n))?;
        if sha256(&[output.state.as_bytes()]) != row.state_sha256 {
            return Err(format!(
                "step {}: the plugin's state differs from the recorded one",
                row.n
            ));
        }
        if output.requests != row.requests {
            return Err(format!(
                "step {}: the plugin's requests differ from the recorded ones",
                row.n
            ));
        }
        state = output.state;
    }
    Ok(())
}
