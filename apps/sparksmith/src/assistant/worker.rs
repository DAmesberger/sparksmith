//! One turn of the chat, or one workflow run, off the UI thread: the
//! model's requests (and a run's steps) run here, and each tool call goes
//! back to the window, which runs it on its engine between frames and
//! answers. Stop sets the flag; a call the window holds for the person's
//! answer is given up when they stop.
use serde_json::{Map, Value, json};
use sparksmith_assist::RunConfig;
use sparksmith_assist::chat::{self, ChatConfig, Event, Outcome, Tools};
use sparksmith_assist::desk::{Called, Desk, Work};
use sparksmith_assist::model::{Message, ModelBackend, Part};
use sparksmith_assist::workflow::Loaded;
use sparksmith_assist::workflow::control::{ControlAnswer, ControlCard};
use sparksmith_assist::workflow::event::WorkflowEvent;
use sparksmith_assist::workflow::resume::StartStep;
use sparksmith_assist::workflow::runner::{self, Person, WorkflowOutcome, WorkflowRun};
use sparksmith_automation::Grant;
use sparksmith_automation::cancel::Cancel;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

/// How long a waiting tool call sleeps between looks at Stop.
const POLL: Duration = Duration::from_millis(50);

/// Connects to the model, on the turn's thread (a backend need not be
/// `Send`).
pub type Connect = Arc<dyn Fn() -> Result<Box<dyn ModelBackend>, String> + Send + Sync>;

/// The model a chat uses: what it is declared to do, and how to reach it.
#[derive(Clone)]
pub struct ChatModel {
    pub profile: sparksmith_assist::model::ModelProfile,
    pub connect: Connect,
}

/// A tool call for the window to run; it answers on `reply`.
pub struct ToolRequest {
    pub verb: String,
    pub input: Value,
    pub reply: Sender<Called>,
    /// A workflow run's call; `None` for the chat's own turn.
    pub run: Option<RunCall>,
}

/// What a workflow run's call runs under: the chat's grant held to the
/// workflow's reach, and the run's turn once open. `entry`: the runner's own
/// call of the entry `verb` names, with `input` as its parameters.
#[derive(Clone, Debug)]
pub struct RunCall {
    pub grant: Grant,
    pub turn: Option<String>,
    pub entry: bool,
    /// An entry rehearsed on a fork, with nothing kept (`dry_run`).
    pub dry_run: bool,
}

/// What the turn's thread tells the window.
pub enum FromTurn {
    Event(Event),
    Tool(ToolRequest),
    /// Request a cheap forked `Engine` + `Grant` snapshot for `spawn_agents`.
    Snapshot(Sender<Result<sparksmith_assist::subagent::SubagentSnapshot, String>>),
    /// Request atomic 1-step application of a `board_clone` candidate ChangeSet.
    ApplyCandidate {
        changeset: Box<sparksmith_assist::subagent::ChangeSet>,
        reply: Sender<Result<sparksmith_assist::subagent::ApplyResult, String>>,
    },
    /// The turn ended; the history, grown by it, comes back.
    Done {
        outcome: Outcome,
        history: Vec<Message>,
    },
}

/// A turn running.
pub struct Job {
    pub rx: Receiver<FromTurn>,
    pub cancel: Arc<AtomicBool>,
    pub control: sparksmith_assist::chat::LoopControlHandle,
}

impl Job {
    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.control.wake_for_cancel();
    }

    pub fn set_paused(&self, paused: bool) {
        self.control.set_paused(paused);
    }

    pub fn steer(&self, message: String) -> bool {
        self.control.steer(message)
    }
}

/// The tool calls of a turn, sent to the window.
struct ToWindow<'a> {
    tx: &'a Sender<FromTurn>,
    cancel: &'a AtomicBool,
    wake: &'a (dyn Fn() + Send + Sync),
}

impl Tools for ToWindow<'_> {
    fn call(&mut self, verb: &str, input: &Value) -> Value {
        let (reply, answer) = channel();
        let request = ToolRequest {
            verb: verb.to_owned(),
            input: input.clone(),
            reply,
            run: None,
        };
        if self.tx.send(FromTurn::Tool(request)).is_err() {
            return stopped();
        }
        (self.wake)();
        loop {
            match answer.recv_timeout(POLL) {
                Ok(called) => return called.envelope,
                Err(RecvTimeoutError::Timeout) if !self.cancel.load(Ordering::Relaxed) => {}
                Err(_) => return stopped(),
            }
        }
    }
}

fn stopped() -> Value {
    json!({"ok": false, "error": {"code": "chat.stopped",
        "message": "Not run: the person stopped the turn. Nothing was changed."}})
}

/// Run one turn of `config` on the model `connect` reaches, with
/// `history` and the person's `message`, on a thread of its own. `wake`
/// asks the window for a frame when there is something to show.
pub fn start(
    config: ChatConfig,
    connect: Connect,
    candidates: Arc<sparksmith_assist::subagent::CandidateStore>,
    mut history: Vec<Message>,
    message: Vec<Part>,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> Result<Job, String> {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    let (control, worker_control) = sparksmith_assist::chat::loop_control();
    std::thread::Builder::new()
        .name("assistant-turn".into())
        .spawn(sparksmith_core::library::standards::carried(move || {
            // Build host subagent runtime sharing this turn's connection factory,
            // bounded candidate store, and cancellation token.
            let connect_sub = Arc::clone(&connect);
            let tx_snap = tx.clone();
            let flag_snap = Arc::clone(&flag);
            let wake_snap = Arc::clone(&wake);
            let tx_apply = tx.clone();
            let flag_apply = Arc::clone(&flag);
            let wake_apply = Arc::clone(&wake);
            let subagent_runtime = Arc::new(sparksmith_assist::subagent::SubagentRuntime {
                connect: Arc::new(move || connect_sub().map_err(sparksmith_assist::Error::Config)),
                snapshot: Arc::new(move || {
                    let (reply_tx, reply_rx) = channel();
                    if tx_snap.send(FromTurn::Snapshot(reply_tx)).is_err() {
                        return Err(sparksmith_assist::Error::Config(
                            "the turn ended before snapshot could be taken".into(),
                        ));
                    }
                    wake_snap();
                    loop {
                        match reply_rx.recv_timeout(POLL) {
                            Ok(Ok(snap)) => return Ok(snap),
                            Ok(Err(why)) => return Err(sparksmith_assist::Error::Config(why)),
                            Err(RecvTimeoutError::Timeout)
                                if !flag_snap.load(Ordering::Relaxed) => {}
                            Err(_) => {
                                return Err(sparksmith_assist::Error::Config(
                                    "snapshot cancelled when parent turn stopped".into(),
                                ));
                            }
                        }
                    }
                }),
                candidates,
                apply_changeset: Some(Arc::new(move |changeset| {
                    let (reply_tx, reply_rx) = channel();
                    if tx_apply
                        .send(FromTurn::ApplyCandidate {
                            changeset: Box::new(changeset.clone()),
                            reply: reply_tx,
                        })
                        .is_err()
                    {
                        return Err(sparksmith_assist::Error::Config(
                            "the turn ended before candidate could be applied".into(),
                        ));
                    }
                    wake_apply();
                    loop {
                        match reply_rx.recv_timeout(POLL) {
                            Ok(Ok(res)) => return Ok(res),
                            Ok(Err(why)) => return Err(sparksmith_assist::Error::Config(why)),
                            Err(RecvTimeoutError::Timeout)
                                if !flag_apply.load(Ordering::Relaxed) => {}
                            Err(_) => {
                                return Err(sparksmith_assist::Error::Config(
                                    "candidate apply cancelled when parent turn stopped".into(),
                                ));
                            }
                        }
                    }
                })),
            });
            let config = config.with_subagents(subagent_runtime);

            // Stop ends what the turn's thread waits for, the model included.
            let stop = Cancel::from(Arc::clone(&flag));
            let outcome = stop.scope(|| match connect() {
                Ok(mut backend) => {
                    let events = tx.clone();
                    let waker = Arc::clone(&wake);
                    let mut tools = ToWindow {
                        tx: &tx,
                        cancel: &flag,
                        wake: wake.as_ref(),
                    };
                    chat::turn_controlled(
                        &config,
                        backend.as_mut(),
                        &mut history,
                        message,
                        &mut tools,
                        &mut |event| {
                            let _ = events.send(FromTurn::Event(event));
                            waker();
                        },
                        &flag,
                        Some(worker_control.as_ref()),
                    )
                }
                Err(why) => Outcome {
                    end: chat::End::Failed(why),
                    usage: chat::Use::default(),
                },
            });
            let _ = tx.send(FromTurn::Done { outcome, history });
            wake();
        }))
        .map_err(|e| format!("could not start the turn: {e}"))?;
    Ok(Job {
        rx,
        cancel,
        control,
    })
}

/// What a workflow run's thread tells the window.
pub enum FromRun {
    Workflow(WorkflowEvent),
    ModelEvent(Event),
    Tool(ToolRequest),
    /// Work on the chat's session; `done` once it ran.
    Work(Work, Sender<()>),
    /// A Guided-mode checkpoint is actively blocking the runner until the user
    /// confirms, applies a card action, steers, or switches to Full Auto.
    CheckpointWaiting {
        step: String,
        summary: String,
    },
    /// The run ended, or was refused before anything ran.
    Done(Box<Result<WorkflowOutcome, String>>),
    /// A plugin run's news (`super::plugin_worker`).
    Plugin(super::plugin_worker::FromPlugin),
}

/// A workflow run in the chat.
pub struct RunJob {
    pub rx: Receiver<FromRun>,
    /// The person's answers, by step.
    pub answers: Sender<(String, ControlAnswer)>,
    pub cancel: Arc<AtomicBool>,
    pub control: sparksmith_assist::chat::LoopControlHandle,
    pub guided: Arc<AtomicBool>,
    /// The run's id, once it started.
    pub run: Option<String>,
    /// The workflow's result step, whose result the model is told.
    pub result_step: String,
    /// A plugin run: what the person did in its items, or Stop. `None`
    /// for a run of the steps runner, whose answers go on `answers`.
    pub waited: Option<Sender<sparksmith_assist::engine::Waited>>,
    /// The document opening and undo stack depth when this run started.
    pub started_opening: u64,
    pub started_undo_len: usize,
}

impl RunJob {
    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.control.wake_for_cancel();
        let _ = self.answers.send((String::new(), ControlAnswer::Stop));
    }

    pub fn set_paused(&self, paused: bool) {
        self.control.set_paused(paused);
    }

    pub fn steer(&self, message: String) -> bool {
        let trimmed = message.trim().to_owned();
        if trimmed.is_empty() {
            return false;
        }
        // Send both to the loop steer queue AND to `answers` in case the
        // workflow is currently blocked at a Guided checkpoint.
        let _ = self.answers.send((
            String::new(),
            ControlAnswer::Steer {
                message: trimmed.clone(),
            },
        ));
        self.control.steer(trimmed)
    }

    pub fn set_guided(&self, guided: bool) {
        self.guided.store(guided, Ordering::Relaxed);
        if !guided {
            let _ = self.answers.send((String::new(), ControlAnswer::Resume));
        }
    }
}

/// The window's session, as a run's desk: each call and each piece of work
/// is sent to the window and waited for, polling `cancel` every 50 ms so Stop
/// never deadlocks a workflow thread.
pub(super) struct WindowDesk<'a> {
    pub(super) tx: &'a Sender<FromRun>,
    pub(super) cancel: &'a AtomicBool,
    pub(super) wake: &'a (dyn Fn() + Send + Sync),
}

impl WindowDesk<'_> {
    fn ask(&mut self, run: RunCall, verb: &str, input: Value) -> Called {
        if self.cancel.load(Ordering::Relaxed) {
            return Called::refused(gone());
        }
        let (reply, answer) = channel();
        let request = ToolRequest {
            verb: verb.to_owned(),
            input,
            reply,
            run: Some(run),
        };
        if self.tx.send(FromRun::Tool(request)).is_err() {
            return Called::refused(gone());
        }
        (self.wake)();
        loop {
            match answer.recv_timeout(POLL) {
                Ok(called) => return called,
                Err(RecvTimeoutError::Timeout) if !self.cancel.load(Ordering::Relaxed) => {}
                Err(_) => return Called::refused(gone()),
            }
        }
    }
}

impl Desk for WindowDesk<'_> {
    fn verb(&mut self, grant: &Grant, turn: Option<&str>, verb: &str, input: Value) -> Called {
        let run = RunCall {
            grant: grant.clone(),
            turn: turn.map(str::to_owned),
            entry: false,
            dry_run: false,
        };
        self.ask(run, verb, input)
    }

    fn call(&mut self, grant: &Grant, turn: Option<&str>, entry: &str, params: Value) -> Value {
        let run = RunCall {
            grant: grant.clone(),
            turn: turn.map(str::to_owned),
            entry: true,
            dry_run: false,
        };
        self.ask(run, entry, params).envelope
    }

    fn rehearse(&mut self, grant: &Grant, turn: Option<&str>, entry: &str, params: Value) -> Value {
        let run = RunCall {
            grant: grant.clone(),
            turn: turn.map(str::to_owned),
            entry: true,
            dry_run: true,
        };
        self.ask(run, entry, params).envelope
    }

    fn session(&mut self, work: Work) {
        if self.cancel.load(Ordering::Relaxed) {
            return;
        }
        let (done, wait) = channel();
        if self.tx.send(FromRun::Work(work, done)).is_ok() {
            (self.wake)();
            loop {
                match wait.recv_timeout(POLL) {
                    Ok(()) => break,
                    Err(RecvTimeoutError::Timeout) if !self.cancel.load(Ordering::Relaxed) => {}
                    Err(_) => break,
                }
            }
        }
    }
}

fn gone() -> Value {
    json!({"ok": false, "error": {"code": "chat.stopped",
        "message": "Not run: the person stopped the run or closed the project. Nothing was changed."}})
}

/// The person at the chat: the run's events become its cards; a card the
/// run waits on waits for the person's answer, or Stop.
struct ChatPerson<'a> {
    tx: &'a Sender<FromRun>,
    answers: &'a Receiver<(String, ControlAnswer)>,
    cancel: &'a AtomicBool,
    control: Arc<sparksmith_assist::chat::LoopControl>,
    guided: Arc<AtomicBool>,
    wake: &'a (dyn Fn() + Send + Sync),
}

impl Person for ChatPerson<'_> {
    fn event(&mut self, event: &WorkflowEvent) {
        let _ = self.tx.send(FromRun::Workflow(event.clone()));
        (self.wake)();
    }

    fn model_event(&mut self, event: &Event) {
        let _ = self.tx.send(FromRun::ModelEvent(event.clone()));
        (self.wake)();
    }

    fn loop_control(&self) -> Option<Arc<sparksmith_assist::chat::LoopControl>> {
        Some(Arc::clone(&self.control))
    }

    fn wait_if_paused(&mut self) -> bool {
        self.control.wait_if_paused(self.cancel)
    }

    fn drain_steer(&mut self) -> Vec<String> {
        self.control.drain_steer()
    }

    fn guided_checkpoints(&self) -> bool {
        self.guided.load(Ordering::Relaxed)
    }

    fn guided_mode(&self) -> Option<bool> {
        Some(self.guided.load(Ordering::Relaxed))
    }

    fn wait_checkpoint(&mut self, step: &str, summary: &str) -> Option<ControlAnswer> {
        if !self.guided.load(Ordering::Relaxed) {
            return Some(ControlAnswer::Resume);
        }
        let _ = self.tx.send(FromRun::CheckpointWaiting {
            step: step.to_owned(),
            summary: summary.to_owned(),
        });
        (self.wake)();
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                return Some(ControlAnswer::Stop);
            }
            if !self.guided.load(Ordering::Relaxed) {
                return Some(ControlAnswer::Resume);
            }
            let steers = self.control.drain_steer();
            if !steers.is_empty() {
                return Some(ControlAnswer::Steer {
                    message: steers.join("\n"),
                });
            }
            match self.answers.recv_timeout(POLL) {
                Ok((_, ControlAnswer::Stop)) => return Some(ControlAnswer::Stop),
                Ok((_, ControlAnswer::Resume)) => return Some(ControlAnswer::Resume),
                Ok((_, ControlAnswer::Steer { message })) => {
                    return Some(ControlAnswer::Steer { message });
                }
                Ok((at, answer @ ControlAnswer::CheckpointDecision { .. }))
                    if at.is_empty() || at == step =>
                {
                    return Some(answer);
                }
                Ok((at, answer)) if at == step => return Some(answer),
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Some(ControlAnswer::Stop),
            }
        }
    }

    fn answer(&mut self, step: &str, _cards: &[ControlCard]) -> Option<ControlAnswer> {
        loop {
            match self.answers.recv_timeout(POLL) {
                Ok((_, ControlAnswer::Stop)) => return Some(ControlAnswer::Stop),
                Ok((at, answer)) if at == step => return Some(answer),
                // An answer to a card the run is past.
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) if self.cancel.load(Ordering::Relaxed) => {
                    return Some(ControlAnswer::Stop);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Some(ControlAnswer::Stop),
            }
        }
    }
}

/// What a run starts from: the workflow, the inputs its card gave, the
/// chat's grant and the run's configuration (model, run profile, the
/// person's limits).
pub struct RunStart {
    pub loaded: Loaded,
    pub inputs: Map<String, Value>,
    pub grant: Grant,
    pub config: RunConfig,
    /// Whether Guided checkpoints pause the run (`true` for Guided, `false` for Full Auto).
    pub guided: bool,
    /// Optional resume starting step (`AutoDetect` or explicit stage step ID).
    pub start_step: Option<StartStep>,
}

/// Run a workflow on the model `connect` reaches, on a thread of its own:
/// its calls and session work go to the window, its cards to the chat.
/// `wake` asks the window for a frame when there is something to do.
pub fn start_run(
    start: RunStart,
    connect: Connect,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> Result<RunJob, String> {
    let (tx, rx) = channel();
    let (answers, answered) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    let (control, worker_control) = sparksmith_assist::chat::loop_control();
    let guided = Arc::new(AtomicBool::new(start.guided));
    let guided_worker = Arc::clone(&guided);
    let result_step = start
        .loaded
        .workflow
        .steps
        .last()
        .map(|s| s.id.clone())
        .unwrap_or_default();
    std::thread::Builder::new()
        .name("assistant-run".into())
        .spawn(sparksmith_core::library::standards::carried(move || {
            let mut config = start.config;
            if config.subagents.is_none() {
                let connect_sub = Arc::clone(&connect);
                let tx_snap = tx.clone();
                let flag_snap = Arc::clone(&flag);
                let wake_snap = Arc::clone(&wake);
                let sub_grant = start.grant.clone().narrowed(&start.loaded.workflow.reach);
                let subagent_runtime = Arc::new(sparksmith_assist::subagent::SubagentRuntime {
                    connect: Arc::new(move || {
                        connect_sub().map_err(sparksmith_assist::Error::Config)
                    }),
                    snapshot: Arc::new(move || {
                        if flag_snap.load(Ordering::Relaxed) {
                            return Err(sparksmith_assist::Error::Config(
                                "snapshot cancelled when workflow run stopped".into(),
                            ));
                        }
                        let (reply_tx, reply_rx) = channel();
                        let (done_tx, done_rx) = channel();
                        let grant_copy = sub_grant.clone();
                        let work: Work = Box::new(move |session| {
                            let _ = reply_tx.send(sparksmith_assist::subagent::SubagentSnapshot {
                                engine: session.engine().fork(),
                                grant: grant_copy,
                                online: session.online_source(),
                            });
                        });
                        if tx_snap.send(FromRun::Work(work, done_tx)).is_err() {
                            return Err(sparksmith_assist::Error::Config(
                                "the workflow run ended before snapshot could be taken".into(),
                            ));
                        }
                        wake_snap();
                        loop {
                            match done_rx.recv_timeout(POLL) {
                                Ok(()) => break,
                                Err(RecvTimeoutError::Timeout)
                                    if !flag_snap.load(Ordering::Relaxed) => {}
                                Err(_) => {
                                    return Err(sparksmith_assist::Error::Config(
                                        "snapshot cancelled when workflow run stopped".into(),
                                    ));
                                }
                            }
                        }
                        reply_rx.try_recv().map_err(|_| {
                            sparksmith_assist::Error::Config(
                                "snapshot cancelled when workflow run stopped".into(),
                            )
                        })
                    }),
                    candidates: Arc::new(sparksmith_assist::subagent::CandidateStore::new()),
                    // Candidates replay through WindowDesk inside the workflow's open turn.
                    apply_changeset: None,
                });
                config = config.with_subagents(subagent_runtime);
            }
            let stop = Cancel::from(Arc::clone(&flag));
            let outcome = stop.scope(|| {
                connect().and_then(|mut backend| {
                    let run = WorkflowRun {
                        loaded: &start.loaded,
                        inputs: start.inputs,
                        grant: start.grant,
                        config: &config,
                        start_step: start.start_step,
                    };
                    runner::run_workflow(
                        run,
                        backend.as_mut(),
                        &mut WindowDesk {
                            tx: &tx,
                            cancel: &flag,
                            wake: wake.as_ref(),
                        },
                        &mut ChatPerson {
                            tx: &tx,
                            answers: &answered,
                            cancel: &flag,
                            control: worker_control,
                            guided: guided_worker,
                            wake: wake.as_ref(),
                        },
                        &flag,
                    )
                    .map_err(|e| e.to_string())
                })
            });
            let _ = tx.send(FromRun::Done(Box::new(outcome)));
            wake();
        }))
        .map_err(|e| format!("could not start the run: {e}"))?;
    Ok(RunJob {
        rx,
        answers,
        cancel,
        control,
        guided,
        run: None,
        result_step,
        waited: None,
        started_opening: 0,
        started_undo_len: 0,
    })
}

/// What an isolated ephemeral `"Quick Ask / Help"` turn sends back to the UI.
pub enum FromQuickAsk {
    TextDelta(String),
    Done {
        answer: String,
        error: Option<String>,
    },
}

/// Running ephemeral Quick Ask worker (completely independent of Design `Job`
/// and `RunJob`; works even while a Design build turn is actively running).
pub struct QuickAskJob {
    pub rx: Receiver<FromQuickAsk>,
    pub cancel: Arc<AtomicBool>,
}

impl QuickAskJob {
    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Inputs for starting a zero-pollution read-only Quick Ask turn or 1-shot
/// Quick Ask summary distillation pass.
pub struct QuickAskStart {
    pub profile: sparksmith_assist::model::ModelProfile,
    pub ai_mode: Option<sparksmith_assist::model::AiPrivacyMode>,
    pub hub_project: Option<String>,
    pub engine_snapshot: sparksmith_core::Engine,
    pub sources: Option<sparksmith_automation::session::sources::Sources>,
    pub online: Option<Arc<dyn sparksmith_automation::session::online::OnlineSource>>,
    pub grant: Grant,
    pub prior_messages: Vec<sparksmith_assist::model::Message>,
    pub prompt: String,
    pub system_prompt: &'static str,
    pub allow_tools: bool,
}

/// Maximum tool rounds allowed inside one Quick Ask Q&A turn (80%+ answer on turn 1).
const MAX_QUICK_ASK_TOOL_ROUNDS: u32 = 3;
/// Output token cap for 1-shot no-tools Quick Ask summary distillation.
const QUICK_ASK_SUMMARY_MAX_OUTPUT_TOKENS: u32 = 512;

/// Run a zero-pollution read-only `"Quick Ask / Help"` turn (or 1-shot no-tools
/// distillation pass when `start.allow_tools == false`) on an isolated forked
/// `Engine` snapshot (`AgentRole::QuickAsk`, `Isolation::ReadOnly`).
/// Never touches the active Design thread's `history`, never opens a
/// `project.turn_begin` undo step, and never mutates the live `Engine`.
pub fn start_quick_ask(
    start: QuickAskStart,
    connect: Connect,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> Result<QuickAskJob, String> {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    std::thread::Builder::new()
        .name("assistant-quick-ask".into())
        .spawn(sparksmith_core::library::standards::carried(move || {
            let stop = Cancel::from(Arc::clone(&flag));
            let (answer, error) = stop.scope(|| {
                let mut backend = match connect() {
                    Ok(b) => b,
                    Err(why) => return (String::new(), Some(why)),
                };
                let mut session = match start.sources {
                    Some(sources) => {
                        sparksmith_automation::Session::with_sources(start.engine_snapshot, sources)
                    }
                    None => sparksmith_automation::Session::new(start.engine_snapshot),
                };
                if let Some(online) = start.online {
                    session.set_online(Some(online));
                }
                let ro_grant = sparksmith_assist::subagent::read_only_grant(&start.grant);
                let ro_tools: Vec<sparksmith_assist::model::ToolSpec> = if start.allow_tools {
                    sparksmith_assist::verbs::tools()
                        .into_iter()
                        .filter(|t| {
                            matches!(
                                t.name.as_str(),
                                sparksmith_assist::verbs::FIND
                                    | sparksmith_assist::verbs::DESCRIBE
                                    | sparksmith_assist::verbs::QUERY
                            )
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let run_id = sparksmith_assist::model::new_harness_run_id();
                let apply_sov = start.profile.provider
                    == sparksmith_assist::model::Provider::OpenAiCompatible
                    || start.ai_mode == Some(sparksmith_assist::model::AiPrivacyMode::EuSovereign);
                let budget = if start.profile.thinking_budget.is_empty() && apply_sov {
                    sparksmith_assist::model::ThinkingBudget::sovereign_default()
                } else {
                    start.profile.thinking_budget
                };
                let output_cap = if start.allow_tools {
                    2_048
                } else {
                    QUICK_ASK_SUMMARY_MAX_OUTPUT_TOKENS
                };
                let max_output = budget
                    .effective_max_output(start.profile.output.per_request, apply_sov)
                    .min(output_cap);

                let mut messages = start.prior_messages;
                messages.push(Message {
                    role: sparksmith_assist::model::Role::User,
                    content: vec![Part::text(start.prompt)],
                });
                let mut final_text = String::new();
                let max_rounds = if start.allow_tools {
                    MAX_QUICK_ASK_TOOL_ROUNDS
                } else {
                    1
                };

                for round in 1..=max_rounds {
                    if flag.load(Ordering::Relaxed) {
                        return (final_text, Some("Stopped.".into()));
                    }
                    backend.set_harness_headers(sparksmith_assist::model::HarnessHeaders {
                        run_id: Some(run_id.clone()),
                        parent_run_id: None,
                        agent_role: Some(sparksmith_assist::model::AgentRole::QuickAsk),
                        turn: Some(round),
                        app_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
                        ..sparksmith_assist::model::HarnessHeaders::default()
                    });
                    let tools_slice = if !start.allow_tools || round == max_rounds {
                        &[]
                    } else {
                        ro_tools.as_slice()
                    };
                    let request = sparksmith_assist::model::ModelRequest {
                        system: start.system_prompt,
                        tools: tools_slice,
                        messages: &messages,
                        max_output_tokens: max_output,
                        timeout: Some(Duration::from_secs(60)),
                        reasoning: Some(sparksmith_assist::model::reasoning::Reasoning::Low),
                        phase: Some(sparksmith_assist::model::DesignPhase::Qa.as_header()),
                        ai_mode: start
                            .ai_mode
                            .map(sparksmith_assist::model::AiPrivacyMode::as_header),
                        hub_project: start.hub_project.as_deref(),
                    };
                    let tx_delta = tx.clone();
                    let wake_delta = Arc::clone(&wake);
                    let reply = match backend.stream(
                        &request,
                        &mut |delta| {
                            if let sparksmith_assist::model::Delta::Text(chunk) = delta {
                                let _ = tx_delta.send(FromQuickAsk::TextDelta(chunk));
                                wake_delta();
                            }
                        },
                        &flag,
                    ) {
                        Ok(r) => r,
                        Err(err) => {
                            if flag.load(Ordering::Relaxed) {
                                return (final_text, Some("Stopped.".into()));
                            }
                            return (final_text, Some(err.to_string()));
                        }
                    };
                    if reply.stop == sparksmith_assist::model::StopReason::Stopped
                        || flag.load(Ordering::Relaxed)
                    {
                        return (final_text, Some("Stopped.".into()));
                    }
                    let text_parts: Vec<&str> = reply
                        .content
                        .iter()
                        .filter_map(|p| match p {
                            Part::Text { text, .. } if !text.trim().is_empty() => {
                                Some(text.as_str())
                            }
                            _ => None,
                        })
                        .collect();
                    if !text_parts.is_empty() {
                        final_text = text_parts.join("\n\n");
                    }
                    let calls: Vec<(String, String, Value, Option<String>)> = reply
                        .content
                        .iter()
                        .filter_map(|p| match p {
                            Part::ToolCall {
                                id,
                                name,
                                input,
                                malformed,
                                ..
                            } => Some((id.clone(), name.clone(), input.clone(), malformed.clone())),
                            _ => None,
                        })
                        .collect();
                    messages.push(Message {
                        role: sparksmith_assist::model::Role::Assistant,
                        content: reply.content,
                    });
                    if !start.allow_tools || calls.is_empty() {
                        break;
                    }
                    let mut results = Vec::with_capacity(calls.len());
                    for (call_id, name, mut input, malformed) in calls {
                        if let Some(why) = malformed {
                            results.push(Part::ToolResult {
                                call_id,
                                text: format!("Invalid arguments: {why}"),
                                error: true,
                                images: Vec::new(),
                            });
                            continue;
                        }
                        if !matches!(
                            name.as_str(),
                            sparksmith_assist::verbs::FIND
                                | sparksmith_assist::verbs::DESCRIBE
                                | sparksmith_assist::verbs::QUERY
                        ) {
                            results.push(Part::ToolResult {
                                call_id,
                                text: format!(
                                    "Refused: {name:?} is not allowed in Quick Ask read-only mode."
                                ),
                                error: true,
                                images: Vec::new(),
                            });
                            continue;
                        }
                        if name == sparksmith_assist::verbs::DESCRIBE
                            && let Some(obj) = input.as_object_mut()
                            && obj.get("detail").and_then(Value::as_str) == Some("full")
                        {
                            obj.insert("detail".into(), Value::String("input".into()));
                        }
                        let envelope = sparksmith_assist::verbs::Agent {
                            session: &mut session,
                            grant: &ro_grant,
                            turn: None,
                            window: None,
                            asker: &mut sparksmith_automation::front::NoOne,
                        }
                        .verb(&name, input);
                        let ok = envelope["ok"] == true;
                        let body = if ok {
                            envelope["result"].clone()
                        } else {
                            envelope["error"].clone()
                        };
                        let text = sparksmith_assist::chat::context::shrink(
                            &body,
                            sparksmith_assist::subagent::SUBAGENT_REPLY_LIMIT_CHARS,
                        );
                        results.push(Part::ToolResult {
                            call_id,
                            text,
                            error: !ok,
                            images: Vec::new(),
                        });
                    }
                    messages.push(Message {
                        role: sparksmith_assist::model::Role::User,
                        content: results,
                    });
                }
                (final_text, None)
            });
            let _ = tx.send(FromQuickAsk::Done { answer, error });
            wake();
        }))
        .map_err(|e| format!("could not start Quick Ask: {e}"))?;
    Ok(QuickAskJob { rx, cancel })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn window_desk_exits_promptly_on_cancel_without_deadlock() {
        let (tx, _rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let wake = Arc::new(|| {});
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            cancel_bg.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let mut desk = WindowDesk {
            tx: &tx,
            cancel: &cancel,
            wake: wake.as_ref(),
        };
        let reply = desk.call(&Grant::default(), None, "project.issues", json!({}));
        assert_eq!(reply["ok"], false);
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "WindowDesk::ask should exit promptly when cancelled, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn window_desk_session_exits_promptly_on_cancel_without_deadlock() {
        let (tx, _rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let wake = Arc::new(|| {});
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            cancel_bg.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let mut desk = WindowDesk {
            tx: &tx,
            cancel: &cancel,
            wake: wake.as_ref(),
        };
        desk.session(Box::new(|_| {}));
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "WindowDesk::session should exit promptly when cancelled, took {:?}",
            started.elapsed()
        );
    }
}
