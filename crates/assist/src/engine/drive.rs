//! The host loop (`docs/decision-engine.md`): it delivers events to a run
//! and carries out the plugin's requests through a [`Host`], until the
//! plugin ends the run, the person stops it, or a rule is broken.
//!
//! The plugin has no rights and no effects of its own. Everything it asks
//! for goes through the [`Host`], which is where the app's grants and gates
//! decide: a call is one call through the front door as the run's caller.
//!
//! Requests of one step are carried out in the order given, and their
//! answers are delivered in that order.
use super::run::{Ended, Open, Run, Stepper};
use super::store::LEDGER;
use super::view;
use serde_json::{Value, json};
use sparksmith_generator_abi::step::{
    Decision, Event, Host as HostFacts, Outcome, Refusal, Request, Usage, Waits, limits,
};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};

/// Bytes of an event beside its view or its answers: the names, the
/// handles and the envelope.
pub(crate) const EVENT_OVERHEAD: usize = 1024;

/// What a call through the front door answered.
#[derive(Clone, Debug, PartialEq)]
pub struct Called {
    /// The entry's result, or its one error.
    pub result: Result<Value, Refusal>,
    /// The document's revision after the call, when the host has one.
    pub revision: Option<u64>,
}

/// One request to the run's model, with everything the host needs
/// resolved to content.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelAsk<'a> {
    /// The harness's prompt and schema, by name.
    pub prompt: &'a str,
    pub schema: &'a str,
    /// What the prompt's placeholders take.
    pub values: &'a Value,
    /// What the model is given to read, each as untrusted data.
    pub context: Vec<&'a Value>,
    /// Read entries the model may call while it answers; none: one typed
    /// answer.
    pub tools: &'a [String],
    pub samples: u32,
}

/// Of a model request's output, what was reasoning and what the answer:
/// reasoning tokens as the server reports them (0 when it reports none),
/// and the characters of each always.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Reasoning {
    pub tokens: u64,
    pub chars: u64,
    pub answer_chars: u64,
}

impl Reasoning {
    pub fn add(&mut self, other: Reasoning) {
        self.tokens = self.tokens.saturating_add(other.tokens);
        self.chars = self.chars.saturating_add(other.chars);
        self.answer_chars = self.answer_chars.saturating_add(other.answer_chars);
    }
}

/// What a model request answered: each sample either fits the schema or
/// says where it broke.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ModelAnswered {
    pub answers: Vec<Value>,
    pub refusals: Vec<Refusal>,
    pub usage: Usage,
    /// What each sample cost, in the order asked.
    #[serde(default)]
    pub samples: Vec<Usage>,
    /// Of its output, the reasoning and the answer.
    #[serde(default)]
    pub reasoning: Reasoning,
    /// Characters the model was sent beside the system text: the filled
    /// prompt and the context; 0 from a host that does not count them.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub sent_chars: u64,
    /// Each sample's conversation, in the order asked: its requests, the
    /// calls refused in it, its condensings and why it ended. Empty from a
    /// host that keeps none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub turns: Vec<Turn>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Most refused calls a [`Turn`] keeps, and the characters of each reply.
pub const TURN_REFUSED: usize = 16;
pub const TURN_REPLY_CHARS: usize = 2048;

/// One sample's conversation with the model, as the record keeps it.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Turn {
    /// Each request sent: why it stopped, its tokens (cache written and
    /// read apart), its time and the tools it called (`name!` refused).
    #[serde(default)]
    pub requests: Vec<crate::report::RequestFacts>,
    /// The calls refused or not run, in order, with what the model read
    /// (at most [`TURN_REFUSED`], each reply at most [`TURN_REPLY_CHARS`]).
    #[serde(default)]
    pub refused: Vec<RefusedCall>,
    /// Each time what the model is sent was condensed.
    #[serde(default)]
    pub condensed: Vec<Condensing>,
    /// Why the conversation ended, in the loop's words (`step answered`,
    /// `cap reached: …`).
    #[serde(default)]
    pub stop: String,
}

/// A call the model made that was refused or never ran.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RefusedCall {
    /// The request of the conversation it was made in, from 1.
    pub request: u32,
    pub tool: String,
    /// What the model read back, cut to [`TURN_REPLY_CHARS`].
    pub reply: String,
}

/// One condensing of what the model is sent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Condensing {
    pub cleared: u64,
    pub before_tokens: u64,
    pub after_tokens: u64,
}

/// `text` cut to at most `chars` characters, marked when cut.
pub(crate) fn cut_text(text: &str, chars: usize) -> String {
    match text.char_indices().nth(chars) {
        None => text.to_owned(),
        Some((at, _)) => format!("{}…", &text[..at]),
    }
}

/// Something a plugin shows.
#[derive(Clone, Debug, PartialEq)]
pub enum Shown<'a> {
    /// A layout of the bundle with its data. An item with the id of one
    /// already shown replaces that item's data and place.
    Item {
        id: u32,
        layout: &'a str,
        data: &'a Value,
        waits: Waits,
        place: &'a str,
    },
    /// A decision for the person, as the standard options item.
    Decision {
        id: u32,
        decision: &'a Decision,
        recommended: &'a str,
    },
}

/// What a run does while a call is refused because the window is busy
/// (`live.busy`: the person is asked, or a file opens or saves).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowWait {
    /// Try the call again: the window may be free.
    Retry,
    /// The person stopped the run while it waited.
    Stop,
    /// This host does not wait (no window): the refusal stands.
    Unsupported,
}

/// The refusal code of a call the window was too busy to take.
pub const WINDOW_BUSY: &str = "live.busy";

/// What the host tells the loop while nothing is left to carry out.
#[derive(Clone, Debug, PartialEq)]
pub enum Waited {
    /// The person did something in the item or decision `id`. For a
    /// decision, `action` is `choose` and `values` is `{"value": …}`; for
    /// an item, `values` is its answer (`items::ItemAnswer`).
    Did {
        id: u32,
        action: String,
        values: Value,
    },
    /// A signal a listen named.
    Signal {
        id: u32,
        name: String,
        values: Value,
    },
    /// The person pressed Stop.
    Stop,
    /// Nobody will answer: a host without a person, or one that has gone.
    Gone,
}

/// What a run reaches: the app, through its own doors.
pub trait Host {
    /// One call of `entry` through the front door, as the run's caller
    /// under the run's grant, in the run's turn.
    fn call(&mut self, entry: &str, params: Value, dry_run: bool) -> Called;
    /// A file of the bundle (`data/…`) or of the selected harness
    /// (`harness:…`), as JSON; a file that is not JSON as its text.
    fn data(&mut self, file: &str) -> Result<Value, Refusal>;
    /// One request to the run's model.
    fn model(&mut self, ask: &ModelAsk<'_>) -> ModelAnswered;
    /// Draw an item or a decision.
    fn show(&mut self, shown: &Shown<'_>);
    /// An open item or a listen was closed.
    fn close(&mut self, id: u32);
    /// Wait until the person does something, a signal arrives, or nobody
    /// will answer. `open` is what waits.
    fn wait(&mut self, open: &[(u32, Open)]) -> Waited;
    /// Run another plugin as a child and wait for its end: its outcome,
    /// its result and its ledger (`{"decisions": [...]}`), which the run
    /// keeps under a handle. A host that runs no children answers so.
    fn sub(&mut self, plugin: &str, inputs: Value) -> (Outcome, Value, Value) {
        let _ = inputs;
        (
            Outcome::Failed,
            json!({"error": format!("This host does not run {plugin} as a child.")}),
            Value::Null,
        )
    }
    /// Close the run's undo step and open the next under `label`.
    fn checkpoint(&mut self, label: &str) -> Result<(), String>;
    /// The document's revision now, when the host has one.
    fn revision(&mut self) -> Option<u64>;
    /// What another hand touched since the document was at `revision`:
    /// each object as its collection's path and its id. `None` when the
    /// host cannot say; the plugin then hears only that the document moved.
    fn touched(&mut self, revision: u64) -> Option<Vec<String>> {
        let _ = revision;
        None
    }
    /// A call was refused because the window is busy (`why`, in its
    /// words): wait a little, then say whether to try it again. A host
    /// without a window does not wait.
    fn window_busy(&mut self, _why: &str) -> WindowWait {
        WindowWait::Unsupported
    }
    /// The call the run waited on went through: the window is free.
    fn window_free(&mut self) {}
    /// A step was taken: `n`, the requests it made and what it cost. For
    /// progress and for the record; the default keeps nothing.
    fn stepped(&mut self, run: &Run) {
        let _ = run;
    }
}

/// How a drive ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum End {
    /// The plugin ended the run.
    Ended(Ended),
    /// The run waits for a person and nobody will answer: its state is
    /// kept, and it goes on when it is resumed.
    Waiting,
    /// A rule or a bound was broken, or the plugin refused a step. The
    /// reason is in plain words; what was made stays in the run's undo
    /// steps.
    Failed(String),
}

fn refused(code: &str, message: impl Into<String>) -> Refusal {
    Refusal {
        code: code.into(),
        message: message.into(),
    }
}

/// The loop over one run.
struct Drive<'a> {
    run: &'a mut Run,
    stepper: &'a dyn Stepper,
    host: &'a mut dyn Host,
    /// Requests the plugin made that are not carried out yet.
    queue: VecDeque<Request>,
    /// The document's revision as the run last left or saw it.
    revision: Option<u64>,
    /// The person stopped the run while a call waited for the window.
    stop_asked: bool,
}

impl Drive<'_> {
    /// One call, made again while the window is busy (`live.busy`) and the
    /// host waits for it: the plugin never hears the window was busy, and
    /// no attempt of its own is spent. `None` when the person stopped the
    /// run while it waited.
    fn call_when_free(&mut self, entry: &str, params: &Value, dry_run: bool) -> Option<Called> {
        let mut called = self.host.call(entry, params.clone(), dry_run);
        let mut waited = false;
        while let Err(refusal) = &called.result {
            if refusal.code != WINDOW_BUSY {
                break;
            }
            match self.host.window_busy(&refusal.message) {
                WindowWait::Retry => {
                    waited = true;
                    called = self.host.call(entry, params.clone(), dry_run);
                }
                WindowWait::Stop => {
                    self.host.window_free();
                    self.stop_asked = true;
                    return None;
                }
                WindowWait::Unsupported => break,
            }
        }
        if waited {
            self.host.window_free();
        }
        Some(called)
    }

    fn deliver(&mut self, event: Event) -> Result<(), String> {
        // The document moved under the run by another hand: the plugin
        // hears of it before the next event.
        if !matches!(event, Event::Start { .. } | Event::Cancel)
            && let (Some(known), Some(now)) = (self.revision, self.host.revision())
            && known != now
        {
            self.revision = Some(now);
            // The objects, as far as an event lists them; `more` says the
            // list is not all of it.
            let (touched, more) = match self.host.touched(known) {
                Some(mut touched) => {
                    let more = touched.len() > limits::LIST;
                    touched.truncate(limits::LIST);
                    touched.retain(|name| name.len() <= limits::NAME_BYTES);
                    (touched, more)
                }
                None => (Vec::new(), true),
            };
            self.step(Event::Changed {
                revision: now,
                touched,
                more,
            })?;
        }
        self.step(event)
    }

    fn step(&mut self, event: Event) -> Result<(), String> {
        let steps = self.run.steps();
        let requests = self.run.deliver(self.stepper, event)?;
        if self.run.steps() > steps {
            self.host.stepped(self.run);
        }
        self.queue.extend(requests);
        Ok(())
    }

    /// A reply event: the whole reply behind a handle, and the view the
    /// request asked for.
    fn reply(&mut self, id: u32, want: &[String], called: Called) -> Result<Event, String> {
        if called.revision.is_some() {
            self.revision = called.revision;
        }
        Ok(match called.result {
            Ok(value) => {
                let (seen, cut) = view::view(&value, want, limits::EVENT_BYTES - EVENT_OVERHEAD)?;
                Event::Reply {
                    id,
                    handle: self.run.blobs.put(value),
                    view: seen,
                    cut,
                    revision: called.revision,
                    refusal: None,
                }
            }
            Err(refusal) => Event::Reply {
                id,
                handle: String::new(),
                view: String::new(),
                cut: false,
                revision: called.revision,
                refusal: Some(refusal),
            },
        })
    }

    /// Carry out one request; the event that answers it, when one does
    /// now.
    fn carry_out(&mut self, request: Request) -> Result<Option<Event>, String> {
        Ok(match request {
            Request::Call {
                id,
                entry,
                params,
                want,
                dry_run,
            } => {
                // The ledger is copied out only for a call that names it.
                let ledger = if params.contains(LEDGER) {
                    self.run.ledger.value()
                } else {
                    Value::Null
                };
                let called = match view::parse(&params, limits::TEXT_BYTES)
                    .and_then(|params| self.run.blobs.resolve(&params, &ledger))
                {
                    Ok(params) => match self.call_when_free(&entry, &params, dry_run) {
                        Some(called) => called,
                        // Stopped while it waited: no reply, the run stops.
                        None => return Ok(None),
                    },
                    Err(why) => Called {
                        result: Err(refused("malformed_request", why)),
                        revision: None,
                    },
                };
                Some(self.reply(id, &want, called)?)
            }
            Request::Data { id, file, want } => {
                let result = if file == LEDGER {
                    Ok(self.run.ledger.value())
                } else if let Some(held) = self.run.blobs.get(&file) {
                    Ok(held.clone())
                } else {
                    self.host.data(&file)
                };
                // A file read is not kept a second time: its view is all.
                let event = match result {
                    Ok(value) => {
                        let (seen, cut) =
                            view::view(&value, &want, limits::EVENT_BYTES - EVENT_OVERHEAD)?;
                        Event::Reply {
                            id,
                            handle: file,
                            view: seen,
                            cut,
                            revision: None,
                            refusal: None,
                        }
                    }
                    Err(refusal) => Event::Reply {
                        id,
                        handle: String::new(),
                        view: String::new(),
                        cut: false,
                        revision: None,
                        refusal: Some(refusal),
                    },
                };
                Some(event)
            }
            Request::Model {
                id,
                prompt,
                values,
                context,
                schema,
                tools,
                samples,
            } => {
                let values = view::parse(&values, limits::TEXT_BYTES);
                let held: Result<Vec<&Value>, String> = context
                    .iter()
                    .map(|handle| {
                        self.run.blobs.get(handle).ok_or_else(|| {
                            format!("The handle {handle} is not one this run holds.")
                        })
                    })
                    .collect();
                let answered = match (values, held) {
                    (Ok(values), Ok(context)) => self.host.model(&ModelAsk {
                        prompt: &prompt,
                        schema: &schema,
                        values: &values,
                        context,
                        tools: &tools,
                        samples,
                    }),
                    (Err(why), _) | (_, Err(why)) => ModelAnswered {
                        refusals: vec![refused("malformed_request", why)],
                        ..ModelAnswered::default()
                    },
                };
                // Each answer stays with the host; the event carries the
                // ones that fit beside each other, and the empty text for
                // one that does not (the plugin reads it by its handle).
                let room = (limits::EVENT_BYTES - EVENT_OVERHEAD) / answered.answers.len().max(1);
                let mut answers = Vec::new();
                let mut handles = Vec::new();
                for answer in answered.answers {
                    let written = view::text(&answer)?;
                    answers.push(if view::carried(&written)? <= room {
                        written
                    } else {
                        String::new()
                    });
                    handles.push(self.run.blobs.put(answer));
                }
                Some(Event::Model {
                    id,
                    answers,
                    handles,
                    refusals: answered.refusals,
                    usage: answered.usage,
                    samples: answered.samples,
                })
            }
            Request::Item {
                id,
                layout,
                data,
                waits,
                place,
            } => {
                // What the run holds is named by handle in the data, as in a
                // call's parameters: the host puts it in.
                let data = view::parse(&data, limits::TEXT_BYTES)?;
                let data = self.run.blobs.resolve(&data, &Value::Null)?;
                self.host.show(&Shown::Item {
                    id,
                    layout: &layout,
                    data: &data,
                    waits,
                    place: &place,
                });
                None
            }
            Request::Decide {
                id,
                decision,
                recommended,
            } => {
                self.host.show(&Shown::Decision {
                    id,
                    decision: &decision,
                    recommended: &recommended,
                });
                None
            }
            Request::Sub { id, plugin, inputs } => {
                let inputs = view::parse(&inputs, limits::TEXT_BYTES)?;
                let (outcome, result, ledger) = self.host.sub(&plugin, inputs);
                self.revision = self.host.revision().or(self.revision);
                // The child's ledger stays with the host, under a handle the
                // parent can cite and pass on.
                let ledger = if ledger.is_null() {
                    String::new()
                } else {
                    self.run.blobs.put(ledger)
                };
                Some(Event::Child {
                    id,
                    outcome,
                    result: view::text(&result)?,
                    ledger,
                })
            }
            Request::Close { id } => {
                self.host.close(id);
                None
            }
            Request::Checkpoint { label } => {
                self.host.checkpoint(&label)?;
                None
            }
            // The run has applied these itself; a listen waits.
            Request::Listen { .. } | Request::Record { .. } | Request::Done { .. } => None,
        })
    }

    fn drive(&mut self, cancel: &AtomicBool) -> Result<End, String> {
        loop {
            if let Some(ended) = self.run.ended().cloned() {
                // What the last step asked for beside the end and takes no
                // answer is still done: an item closed, a last item shown,
                // an undo step named. What would take an answer is given up.
                while let Some(request) = self.queue.pop_front() {
                    if request.id().is_none() {
                        self.carry_out(request)?;
                    }
                }
                return Ok(End::Ended(ended));
            }
            if cancel.load(Ordering::Relaxed) {
                // What the plugin asked for and was not carried out yet is
                // given up with everything else.
                self.queue.clear();
                self.step(Event::Cancel)?;
                continue;
            }
            if let Some(request) = self.queue.pop_front() {
                let event = self.carry_out(request)?;
                // Stopped while a call waited for the window: as Stop.
                if core::mem::take(&mut self.stop_asked) {
                    cancel.store(true, Ordering::Relaxed);
                }
                // Stop came while the request was out: its reply is late
                // and is not delivered.
                if !cancel.load(Ordering::Relaxed)
                    && let Some(event) = event
                {
                    self.deliver(event)?;
                }
                continue;
            }
            let open: Vec<(u32, Open)> = self
                .run
                .open()
                .iter()
                .filter(|(_, kind)| matches!(kind, Open::Decide | Open::Item(_) | Open::Listen))
                .map(|(id, kind)| (*id, *kind))
                .collect();
            if open.is_empty() {
                return Err(
                    "The run has requests open that nothing answers. The run was stopped.".into(),
                );
            }
            match self.host.wait(&open) {
                Waited::Did { id, action, values } => {
                    let values = view::text(&values)?;
                    let event = match self.run.open().get(&id) {
                        Some(Open::Item(Waits::Open)) => Event::Input {
                            id,
                            action,
                            values,
                            actor: "person".into(),
                        },
                        _ => Event::Answer {
                            id,
                            action,
                            values,
                            actor: "person".into(),
                        },
                    };
                    self.deliver(event)?;
                }
                Waited::Signal { id, name, values } => {
                    let values = view::text(&values)?;
                    self.deliver(Event::Signal { id, name, values })?;
                }
                Waited::Stop => cancel.store(true, Ordering::Relaxed),
                Waited::Gone => return Ok(End::Waiting),
            }
        }
    }
}

/// What starts a run.
#[derive(Clone, Debug, PartialEq)]
pub struct Start {
    /// The run's inputs by name.
    pub inputs: Value,
    /// The selected harness's `policies.json`, canonical.
    pub policies: String,
    pub host: HostFacts,
    /// The contribution that started it; empty for the chat.
    pub via: String,
}

/// Start `run` and drive it to its end.
pub fn start(
    run: &mut Run,
    stepper: &dyn Stepper,
    host: &mut dyn Host,
    start: Start,
    cancel: &AtomicBool,
) -> End {
    let event = view::text(&start.inputs).map(|inputs| Event::Start {
        inputs,
        policies: start.policies,
        host: start.host,
        via: start.via,
    });
    go(run, stepper, host, cancel, event)
}

/// Go on with a run after a restart: the plugin says again what is open
/// and the host carries it out anew.
pub fn resume(
    run: &mut Run,
    stepper: &dyn Stepper,
    host: &mut dyn Host,
    cancel: &AtomicBool,
) -> End {
    go(run, stepper, host, cancel, Ok(Event::Resume))
}

fn go(
    run: &mut Run,
    stepper: &dyn Stepper,
    host: &mut dyn Host,
    cancel: &AtomicBool,
    first: Result<Event, String>,
) -> End {
    let revision = host.revision();
    let mut drive = Drive {
        run,
        stepper,
        host,
        queue: VecDeque::new(),
        revision,
        stop_asked: false,
    };
    let result = first
        .and_then(|event| match event {
            Event::Resume => drive.run.resume(drive.stepper).map(|requests| {
                drive.host.stepped(drive.run);
                drive.queue.extend(requests);
            }),
            event => drive.step(event),
        })
        .and_then(|()| drive.drive(cancel));
    match result {
        Ok(end) => end,
        Err(why) => End::Failed(why),
    }
}
