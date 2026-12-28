//! The one generic runner (`docs/assistant-panel.md` §2.3, W1): it drives a
//! workflow's steps in order on a session, as the caller's principal held
//! to the workflow's reach, inside one turn so the run undoes as one step.
//!
//! - **input** asks the person ([`Person::answer`]) to confirm the step's
//!   inputs when a required one was not given, on one set of cards with
//!   the given values filled in; a `files` input is attached to the session as
//!   its documents when its step completes, and pointers read it as the
//!   attached documents, `[{title, pages}]`, never as paths (so the run's
//!   reads stay out of the `files` module).
//! - **tool** is one call through the front door (`each` repeats it per
//!   item of a list), with its parameters' pointers filled in.
//! - **model** is one conversation on the model ([`crate::run::converse`])
//!   with the step's goal, its section of `method.md`, the inputs and the
//!   earlier steps' results; it ends when `assist.step_result` accepts the
//!   answer.
//! - **review** shows a card: `confirm` waits for Apply (then makes its
//!   call) or Decline; `notify` goes on unless the person changes the
//!   choice, which sends the run back to the step `change` names.
//! - **result** shows the result card and ends the run.
//!
//! A step's `check` names a later tool step whose refusal sends the run
//! back to the step with the refusal's text, at most `retries` times. A
//! tool step refuses when its call fails; one a check names also when its
//! reply says `"accepted": false` or lists a finding that blocks.
//!
//! The run's limits are the smaller of the budget its workflow declares, if
//! it declares one, and the configured limits ([`RunConfig::budget`]),
//! counted over all its model steps; with neither, nothing limits it. A
//! model step's `requests` caps that step. The runner has no rights of its
//! own: every call, its own and the model's, is the caller's principal.
use super::control::{
    Action, Choice, ControlAnswer, ControlCard, Count, Field, Finding, Gauge, Item,
};
use super::event::{RunEnd, StepRow, WorkflowEvent};
use super::resume::{self, StartStep};
use super::{
    Catalog, DEFAULT_RETRIES, HostCatalog, InputType, Loaded, Pointer, Step, StepKind,
    method_section,
};
use crate::desk::{self, Desk};
use crate::documents;
use crate::model::record::WorkflowMark;
use crate::model::{Budget, DesignPhase, Message, ModelBackend, Part, Role};
use crate::report::{self, RunFacts};
use crate::run::{self, Conversation, Driver, Finished, RunConfig, ToolContext};
use crate::usage::Tally;
use crate::{Datasheet, Error, Event, Result, Stop};
use serde_json::{Map, Value, json};
use sparksmith_automation::Grant;
use sparksmith_automation::session::assist::{Documents, OpenStep};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Characters of one earlier step's result a model step is given; longer
/// results are cut with a note (the model can read more with the verbs).
pub const MAX_EARLIER_CHARS: usize = run::MAX_RESULT_CHARS;
/// Runs started in this process, so each run's id is its own.
static RUNS: AtomicU64 = AtomicU64::new(0);
/// How often an input step asks again for values that do not pass.
const MAX_ASKS: u32 = 3;

/// The person a run reaches: the chat's cards, a headless host's answers.
pub trait Person {
    /// What happens in the run, cards included.
    fn event(&mut self, event: &WorkflowEvent);
    /// What the model loop reports (requests, tool calls, text).
    fn model_event(&mut self, _event: &Event) {}
    /// The person's answer to `cards` of `step`: an input step's values
    /// (or Decline, Stop), a confirm gate's Apply, Decline or Stop, a
    /// notify card's Change. `None`: no answer, which goes on past a
    /// notify card and ends the run at any other.
    fn answer(&mut self, step: &str, cards: &[ControlCard]) -> Option<ControlAnswer>;
    /// Optional shared [`crate::run::LoopControl`] for live Pause/Resume &
    /// mid-run steering inside model tool loops without blocking event streaming.
    fn loop_control(&self) -> Option<std::sync::Arc<crate::run::LoopControl>> {
        None
    }
    /// Wait while the run is paused. Returns `false` if cancelled while paused.
    fn wait_if_paused(&mut self) -> bool {
        true
    }
    /// Drain any mid-run user steering messages queued while running.
    fn drain_steer(&mut self) -> Vec<String> {
        Vec::new()
    }
    /// Whether this run pauses at interactive engineering checkpoints (`Guided` mode).
    fn guided_checkpoints(&self) -> bool {
        false
    }
    /// Live run-mode override (`Some(true)` = Guided, `Some(false)` = Full auto).
    /// When `None`, the runner falls back to `guided_checkpoints()` and `RunConfig::is_guided()`.
    fn guided_mode(&self) -> Option<bool> {
        None
    }
    /// Block at an interactive checkpoint in `Guided` mode after `step` finishes,
    /// returning the person's decision (`Resume`, `CheckpointDecision`, `Steer`, or `Stop`).
    fn wait_checkpoint(&mut self, _step: &str, _summary: &str) -> Option<ControlAnswer> {
        None
    }
}

/// Steps in `build-board` / `plan-and-route` that act as interactive engineering
/// checkpoints in `Guided` mode (Requirements & Blocks, Mechanical Anchor &
/// Floorplan Lock, Placement Picker, and Routing Review).
pub fn is_guided_checkpoint_step(step_id: &str) -> bool {
    matches!(
        step_id,
        "requirements_and_parts"
            | "floorplan_anchor_lock"
            | "anchor_lock"
            | "placement_picker"
            | "autoroute_repair"
    )
}

/// A workflow run to start.
pub struct WorkflowRun<'a> {
    pub loaded: &'a Loaded,
    /// Inputs already known (an offer's), by name; the input steps ask for
    /// the rest. A `files` input is a list of file paths.
    pub inputs: Map<String, Value>,
    /// The chat's grant; the run's is this held to the workflow's reach.
    pub grant: Grant,
    /// The model, its run profile, the base prompt, and the configured
    /// limits as `budget`.
    pub config: &'a RunConfig,
    /// Optional starting stage (`AutoDetect` or explicit model step ID).
    /// `None` runs the workflow from the beginning.
    pub start_step: Option<StartStep>,
}

/// How a run ended and what it made. What completed stays in the session
/// as one undo step under `label`.
#[derive(Clone, Debug)]
pub struct WorkflowOutcome {
    pub end: RunEnd,
    /// Each step's result, by id: a tool step's reply (a list with `each`),
    /// a model step's accepted answer, a gate's plan or choice, the result
    /// card.
    pub results: Map<String, Value>,
    /// The inputs as the run read them (files as attached documents).
    pub inputs: Map<String, Value>,
    /// The turn's label, which its undo step reads.
    pub label: String,
    /// Requests, tokens and the model's facts over every model step.
    pub facts: RunFacts,
}

impl WorkflowOutcome {
    /// The run as a datasheet run's outcome, for the review written beside
    /// a saved project: the review report a model step answered (once the
    /// run is done, so the review check accepted it), and the drafts, pins
    /// and findings in `session`; of a run that ended early, also the steps
    /// answered and the working pinouts.
    pub fn review(&self, session: &sparksmith_automation::Session) -> crate::Outcome {
        let report = match self.end {
            RunEnd::Done => self.results.values().find_map(|value| {
                serde_json::from_value::<report::ReviewReport>(value.get("report")?.clone()).ok()
            }),
            _ => None,
        };
        let stop = match &self.end {
            RunEnd::Done if report.is_some() => crate::Stop::Submitted,
            RunEnd::Done => crate::Stop::Ended,
            RunEnd::Stopped => crate::Stop::Cancelled,
            RunEnd::Limit { why } => crate::Stop::Budget(why.clone()),
            other => crate::Stop::Failed(describe(other)),
        };
        let mut facts = self.facts.clone();
        facts.stop = stop.to_string();
        report::session_facts(&mut facts, session);
        if self.end != RunEnd::Done {
            facts.unfinished.pinouts = session.working_pinouts();
        }
        crate::Outcome {
            report,
            stop,
            facts,
        }
    }
}

/// The mark a recording of a run of `loaded` carries.
pub fn mark(loaded: &Loaded) -> WorkflowMark {
    WorkflowMark {
        id: loaded.workflow.id.clone(),
        version: loaded.workflow.version.clone(),
        digest: loaded.digest.clone(),
    }
}

/// The budget of a run: the one the workflow declares held within
/// `limits`, or `limits` alone.
pub fn budget(workflow: Option<&super::Budget>, limits: &Budget) -> Budget {
    workflow.map_or(*limits, |own| {
        Budget {
            max_requests: Some(own.requests),
            max_output_tokens: Some(own.output_tokens),
            max_total_tokens: own.total_tokens,
            max_duration: Some(Duration::from_secs(u64::from(own.minutes) * 60)),
        }
        .within(*limits)
    })
}

/// Run `run` on the session at `desk` (the run's own, or the window's):
/// its model steps on `backend`, its cards and events through `person`,
/// until the result step, a decline, Stop, a limit or a failure. Refused
/// before anything runs: a workflow this host
/// cannot run, a given input it does not have or that does not pass, and a
/// replay recorded with another workflow or version.
pub fn run_workflow(
    run: WorkflowRun<'_>,
    backend: &mut dyn ModelBackend,
    desk: &mut dyn Desk,
    person: &mut dyn Person,
    cancel: &AtomicBool,
) -> Result<WorkflowOutcome> {
    let loaded = run.loaded;
    let workflow = &loaded.workflow;
    let ours = mark(loaded);
    if let Some(recorded) = backend.recorded_workflow()
        && *recorded != ours
    {
        return Err(Error::Config(format!(
            "the recording is of workflow {} {} ({}), and this is {} {} ({}): a replay runs only against the workflow it was recorded with",
            recorded.id, recorded.version, recorded.digest, ours.id, ours.version, ours.digest
        )));
    }
    let why_not = workflow.availability(&HostCatalog);
    if !why_not.is_empty() {
        return Err(Error::Config(format!(
            "workflow {} cannot run here: {}",
            workflow.id,
            why_not.join("; ")
        )));
    }
    let mut given_inputs = run.inputs;
    let resume_plan = if let Some(start_step) = run.start_step {
        let assessment = desk::with(desk, |session| resume::analyze_session_progress(session))
            .ok_or_else(|| {
                Error::Config("could not inspect the open board to resolve start_step".into())
            })?;
        let target_id = match start_step {
            StartStep::AutoDetect => assessment.recommended_step.clone(),
            StartStep::Stage(id) => id,
        };
        let target_index = workflow
            .steps
            .iter()
            .position(|step| step.id == target_id && step.kind == StepKind::Model)
            .ok_or_else(|| {
                Error::Config(format!(
                    "workflow {} has no model step {target_id}",
                    workflow.id
                ))
            })?;
        let skips_earlier_model_step = workflow
            .steps
            .iter()
            .take(target_index)
            .any(|step| step.kind == StepKind::Model);
        if skips_earlier_model_step
            && workflow
                .input("brief")
                .is_some_and(|i| !i.optional && i.ty == InputType::Text)
        {
            let brief_blank = given_inputs
                .get("brief")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty());
            if brief_blank {
                given_inputs.insert(
                    "brief".to_owned(),
                    Value::String(assessment.synthesized_brief_for(&target_id)),
                );
            }
        }
        Some(ResumePlan {
            target_index,
            synthesized_earlier_steps: assessment.synthesized_earlier_steps,
        })
    } else {
        None
    };
    for (name, value) in &given_inputs {
        let input = workflow.input(name).ok_or_else(|| {
            Error::Config(format!("workflow {} has no input {name}", workflow.id))
        })?;
        input
            .check_value(value)
            .map_err(|why| Error::Config(format!("input {name}: {why}")))?;
    }
    let mut config = run.config.clone();
    config.budget = budget(workflow.budget.as_ref(), &run.config.budget);
    config.profile.check()?;
    let system = run::system_prompt(&config)?;
    let mut specs = run::tool_specs(&config.run_profile);
    if config.subagents.is_some() {
        crate::subagent::append_subagent_tools(&mut specs);
    }
    // Resolve every selected profile before the workflow opens a turn.
    let mut step_harnesses = HashMap::new();
    for step in workflow
        .steps
        .iter()
        .filter(|step| step.kind == StepKind::Model)
    {
        let harness = config.harness_for(
            workflow.harness_profile.as_deref(),
            step.harness_profile.as_deref(),
        )?;
        step_harnesses.insert(step.id.clone(), harness);
    }
    let has_files_input = workflow.inputs.values().any(|i| i.ty == InputType::Files);
    let has_granted_folders = !run.grant.folders.is_empty();
    let vision = config.profile.capabilities.vision;
    let lent = desk::with(desk, move |session| {
        session.ensure_generators();
        let prev_step = session.open_step(None);
        let prev_docs = if has_files_input {
            Some(session.attach_documents(None))
        } else if !session.has_documents() && has_granted_folders {
            Some(session.attach_documents(Some(Box::new(crate::documents::PageStore::new(vision)))))
        } else {
            None
        };
        (prev_docs, prev_step)
    });
    let start = desk::with(desk, |session| session.engine().revision());
    let mut facts = run::run_facts(&config, backend);
    let mut runner = Runner {
        loaded,
        config: &config,
        step_harnesses,
        system,
        specs,
        context: ToolContext {
            desk,
            grant: run.grant.narrowed(&workflow.reach),
            turn: None,
            facts: Vec::new(),
            pages: None,
        },
        given: given_inputs,
        inputs: Map::new(),
        results: Map::new(),
        resume: resume_plan,
        tally: Tally::default(),
        started: Instant::now(),
        run_id: format!(
            "run_{}_{}",
            ours.digest.get(7..19).unwrap_or("0"),
            RUNS.fetch_add(1, Ordering::Relaxed) + 1
        ),
        label: workflow.title.clone(),
    };
    let end = runner.steps(backend, person, cancel, &mut facts);
    let closed = runner.close_turn();
    runner.unfinished(&end, start, person);
    let Runner {
        context,
        tally,
        started,
        results,
        inputs,
        label,
        run_id,
        ..
    } = runner;
    if let Some((prev_docs, opened)) = lent {
        desk::with(context.desk, move |session| {
            session.open_step(opened);
            if let Some(documents) = prev_docs {
                session.attach_documents(documents);
            }
        });
    }
    let end = match (end, closed) {
        (RunEnd::Done, Err(why)) => RunEnd::Failed {
            step: "turn".into(),
            why,
        },
        (end, _) => end,
    };
    person.event(&WorkflowEvent::Ended {
        run: run_id,
        end: end.clone(),
    });
    facts.elapsed_seconds = started.elapsed().as_secs_f64();
    facts.documents = context.facts;
    report::tally_facts(&mut facts, &tally);
    facts.stop = describe(&end);
    if end != RunEnd::Done {
        facts.unfinished.answers = workflow
            .steps
            .iter()
            .filter(|step| step.kind == StepKind::Model)
            .filter_map(|step| Some((step.id.clone(), results.get(&step.id)?.clone())))
            .collect();
    }
    Ok(WorkflowOutcome {
        end,
        results,
        inputs,
        label,
        facts,
    })
}

fn describe(end: &RunEnd) -> String {
    match end {
        RunEnd::Done => "done".into(),
        RunEnd::Stopped => "stopped".into(),
        RunEnd::Declined { step } => format!("declined at {step}"),
        RunEnd::Limit { why } => format!("limit reached: {why}"),
        RunEnd::Failed { step, why } => format!("{step} failed: {why}"),
    }
}

/// A step's result as a model step reads it: cut at [`MAX_EARLIER_CHARS`]
/// with a note.
fn shown(result: &Value) -> String {
    let mut shown = result.to_string();
    if shown.len() > MAX_EARLIER_CHARS {
        let mut end = MAX_EARLIER_CHARS;
        while !shown.is_char_boundary(end) {
            end -= 1;
        }
        shown.truncate(end);
        shown.push_str("… [cut: read more with the tools]");
    }
    shown
}

/// `text` with a capital first letter.
fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// Whether every pointer of `declared` read something in `filled` (a
/// pointer to nothing leaves its field out).
fn resolved(declared: &Value, filled: &Value) -> bool {
    match declared {
        Value::Object(map) if !(map.len() == 1 && map.contains_key("literal")) => map
            .iter()
            .all(|(key, inner)| filled.get(key).is_some_and(|value| resolved(inner, value))),
        Value::Array(list) => filled.as_array().is_some_and(|got| got.len() == list.len()),
        _ => true,
    }
}

/// Resolved resume target and synthesized context for skipped model steps.
struct ResumePlan {
    target_index: usize,
    synthesized_earlier_steps: Map<String, Value>,
}

/// A run in progress.
struct Runner<'a, 's> {
    loaded: &'a Loaded,
    config: &'a RunConfig,
    step_harnesses: HashMap<String, crate::harness::HarnessProfile>,
    system: String,
    specs: Vec<crate::model::ToolSpec>,
    context: ToolContext<'s>,
    /// Inputs given and not yet asked for by their step.
    given: Map<String, Value>,
    /// Inputs asked for so far, as pointers read them.
    inputs: Map<String, Value>,
    results: Map<String, Value>,
    /// Optional resume plan skipping model steps strictly before `target_index`.
    resume: Option<ResumePlan>,
    tally: Tally,
    started: Instant,
    run_id: String,
    label: String,
}

/// What one step did.
enum Next {
    /// Go on to the next step.
    On,
    /// Run the step once more.
    Again,
    /// Go back to the step at this index, with this text for it.
    Back(usize, String),
    /// The run ends.
    End(RunEnd),
}

impl Runner<'_, '_> {
    fn steps(
        &mut self,
        backend: &mut dyn ModelBackend,
        person: &mut dyn Person,
        cancel: &AtomicBool,
        facts: &mut RunFacts,
    ) -> RunEnd {
        let loaded = self.loaded;
        let steps = &loaded.workflow.steps;
        let total = u32::try_from(steps.len()).unwrap_or(u32::MAX);
        person.event(&WorkflowEvent::Started {
            run: self.run_id.clone(),
            workflow: self.loaded.workflow.id.clone(),
            version: self.loaded.workflow.version.clone(),
            digest: self.loaded.digest.clone(),
            label: self.label.clone(),
            steps: steps
                .iter()
                .map(|s| StepRow {
                    id: s.id.clone(),
                    title: s.title.clone(),
                })
                .collect(),
        });
        let mut attempts: HashMap<usize, u8> = HashMap::new();
        let mut notes: HashMap<usize, String> = HashMap::new();
        let mut k = 0;
        while let Some(step) = steps.get(k) {
            if cancel.load(Ordering::Relaxed) || !person.wait_if_paused() {
                return RunEnd::Stopped;
            }
            if step.kind == StepKind::Model
                && let Some(resume) = &self.resume
                && k < resume.target_index
            {
                let synthesized = resume
                    .synthesized_earlier_steps
                    .get(&step.id)
                    .cloned()
                    .unwrap_or_else(|| json!({"summary": resume::SKIPPED_SUMMARY_PREFIX}));
                let detail = synthesized
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default();
                let summary = if detail.is_empty() || detail == resume::SKIPPED_SUMMARY_PREFIX {
                    resume::SKIPPED_SUMMARY_PREFIX.to_owned()
                } else {
                    format!("{} · {detail}", resume::SKIPPED_SUMMARY_PREFIX)
                };
                self.results.insert(step.id.clone(), synthesized);
                person.event(&WorkflowEvent::StepDone {
                    run: self.run_id.clone(),
                    step: step.id.clone(),
                    summary,
                });
                k += 1;
                continue;
            }
            let pending_steers = person.drain_steer();
            if !pending_steers.is_empty() {
                let steer_note = pending_steers.join("\n");
                notes
                    .entry(k)
                    .and_modify(|existing| {
                        existing.push('\n');
                        existing.push_str(&steer_note);
                    })
                    .or_insert(steer_note);
            }
            person.event(&WorkflowEvent::Step {
                run: self.run_id.clone(),
                step: step.id.clone(),
                done: u32::try_from(k).unwrap_or(u32::MAX),
                total,
            });
            if step.kind != StepKind::Input
                && let Err(why) = self.open_turn()
            {
                return RunEnd::Failed {
                    step: step.id.clone(),
                    why,
                };
            }
            let note = notes.remove(&k);
            let next = match step.kind {
                StepKind::Input => self.input(step, person),
                StepKind::Tool => self.tool(k, step),
                StepKind::Model => {
                    self.model(step, note.as_deref(), backend, person, cancel, facts)
                }
                StepKind::Review => self.review(k, step, person),
                StepKind::Result => self.result(step, person),
            };
            match next {
                Next::On => {
                    let summary = self
                        .results
                        .get(&step.id)
                        .map(super::control::readable)
                        .unwrap_or_default();
                    person.event(&WorkflowEvent::StepDone {
                        run: self.run_id.clone(),
                        step: step.id.clone(),
                        summary: summary.clone(),
                    });
                    if step.kind == StepKind::Result {
                        return RunEnd::Done;
                    }
                    // In Guided mode, block at key engineering checkpoint gates so
                    // the engineer can inspect, drag parts on canvas, lock anchors,
                    // pick placement options, or steer before the next stage runs.
                    if is_guided_checkpoint_step(&step.id) && person.guided_checkpoints() {
                        let brief = self
                            .results
                            .get(&step.id)
                            .map(super::control::checkpoint_brief)
                            .filter(|b| !b.is_empty())
                            .unwrap_or_else(|| summary.clone());
                        match person.wait_checkpoint(&step.id, &brief) {
                            Some(ControlAnswer::Stop) => return RunEnd::Stopped,
                            Some(ControlAnswer::Decline) => {
                                return RunEnd::Declined {
                                    step: step.id.clone(),
                                };
                            }
                            Some(ControlAnswer::Steer { message }) => {
                                let trimmed = message.trim();
                                if !trimmed.is_empty() {
                                    notes.insert(
                                        k,
                                        format!("User steering at checkpoint: {trimmed}"),
                                    );
                                    continue;
                                }
                            }
                            Some(ControlAnswer::CheckpointDecision { decision }) => {
                                self.results
                                    .insert(format!("{}_checkpoint", step.id), decision);
                            }
                            Some(ControlAnswer::Resume) | None => {}
                            _ => {}
                        }
                    }
                    k += 1;
                }
                Next::Again => {
                    if let Some(note) = note {
                        notes.insert(k, note);
                    }
                }
                Next::Back(to, why) => {
                    let Some(target) = steps.get(to) else {
                        return RunEnd::Failed {
                            step: step.id.clone(),
                            why,
                        };
                    };
                    let of = target.retries.unwrap_or(DEFAULT_RETRIES);
                    let attempt = attempts.entry(to).or_insert(0);
                    if *attempt >= of {
                        return RunEnd::Failed {
                            step: step.id.clone(),
                            why: format!("still refused after {of} tries: {why}"),
                        };
                    }
                    *attempt += 1;
                    person.event(&WorkflowEvent::Retry {
                        run: self.run_id.clone(),
                        step: target.id.clone(),
                        attempt: *attempt,
                        of,
                        why: why.clone(),
                    });
                    notes.insert(to, why);
                    k = to;
                }
                // A call given up because the person stopped the run.
                Next::End(RunEnd::Failed { .. }) if cancel.load(Ordering::Relaxed) => {
                    return RunEnd::Stopped;
                }
                Next::End(end) => return end,
            }
        }
        RunEnd::Failed {
            step: String::new(),
            why: "the workflow has no result step".into(),
        }
    }

    /// The turn the run's calls join, opened before its first step that
    /// can change something, under the workflow's title and its first
    /// text input ("Datasheet → component: TLV75733PDBVR").
    fn open_turn(&mut self) -> std::result::Result<(), String> {
        if self.context.turn.is_some() {
            return Ok(());
        }
        let loaded = self.loaded;
        let workflow = &loaded.workflow;
        let subject = workflow
            .steps
            .iter()
            .filter(|s| s.kind == StepKind::Input)
            .flat_map(|s| s.inputs.iter())
            .find(|name| {
                workflow
                    .input(name)
                    .is_some_and(|i| i.ty == InputType::Text)
            })
            .and_then(|name| self.inputs.get(name))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        if let Some(subject) = subject {
            let first_line = subject
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or_default();
            let raw = format!("{}: {first_line}", workflow.title);
            const MAX_TURN_LABEL_CHARS: usize = 160;
            self.label = if raw.chars().count() > MAX_TURN_LABEL_CHARS {
                let mut clipped: String = raw.chars().take(MAX_TURN_LABEL_CHARS - 1).collect();
                clipped.push('…');
                clipped
            } else {
                raw
            };
        }
        let reply = self.call("project.turn_begin", json!({"label": self.label}))?;
        let turn = reply["turn"]
            .as_str()
            .ok_or_else(|| format!("project.turn_begin answered no turn: {reply}"))?;
        self.context.turn = Some(turn.to_owned());
        Ok(())
    }

    fn close_turn(&mut self) -> std::result::Result<(), String> {
        let Some(turn) = self.context.turn.take() else {
            return Ok(());
        };
        self.call("project.turn_end", json!({"turn": turn}))
            .map(|_| ())
    }

    /// One call through the front door as the run's principal, in its turn:
    /// the result, or the error as text.
    fn call(&mut self, entry: &str, params: Value) -> std::result::Result<Value, String> {
        if entry == documents::DOCUMENT_PAGE
            && let Some(pages) = &self.context.pages
        {
            pages.prepare(&params);
            if sparksmith_automation::cancel::requested() {
                return Err("the run was stopped".into());
            }
        }
        let reply = self.context.desk.call(
            &self.context.grant,
            self.context.turn.as_deref(),
            entry,
            params,
        );
        if reply["ok"] == true {
            Ok(reply["result"].clone())
        } else {
            Err(reply["error"].to_string())
        }
    }

    /// What a pointer reads now; `None` when it reads nothing.
    fn read(&self, text: &str, item: Option<&Value>) -> Option<Value> {
        let (base, rest) = match Pointer::parse(text).ok()? {
            Pointer::Input { name, rest } => (self.inputs.get(name)?, rest),
            Pointer::Step { id, rest } => (self.results.get(id)?, rest),
            Pointer::Item { rest } => (item?, rest),
        };
        base.pointer(rest).cloned()
    }

    /// `value` with its pointers filled in; a pointer to nothing leaves its
    /// field out.
    fn fill(&self, value: &Value, item: Option<&Value>) -> Option<Value> {
        match value {
            Value::String(text) if text.starts_with('/') => self.read(text, item),
            Value::Object(map) if map.len() == 1 && map.contains_key("literal") => {
                map.get("literal").cloned()
            }
            Value::Object(map) => Some(Value::Object(
                map.iter()
                    .filter_map(|(k, v)| Some((k.clone(), self.fill(v, item)?)))
                    .collect(),
            )),
            Value::Array(list) => Some(Value::Array(
                list.iter().filter_map(|v| self.fill(v, item)).collect(),
            )),
            other => Some(other.clone()),
        }
    }

    fn input(&mut self, step: &Step, person: &mut dyn Person) -> Next {
        let loaded = self.loaded;
        let workflow = &loaded.workflow;
        let mut values: Map<String, Value> = Map::new();
        for name in &step.inputs {
            let given = self
                .given
                .remove(name)
                .or_else(|| workflow.input(name).and_then(|i| i.default.clone()));
            if let Some(value) = given {
                values.insert(name.clone(), value);
            }
        }
        let mut asks = 0;
        loop {
            let missing: Vec<&String> = step
                .inputs
                .iter()
                .filter(|name| {
                    !values.contains_key(*name) && workflow.input(name).is_some_and(|i| !i.optional)
                })
                .collect();
            if missing.is_empty() {
                break;
            }
            if asks >= MAX_ASKS {
                return Next::End(RunEnd::Failed {
                    step: step.id.clone(),
                    why: format!(
                        "no value for {}",
                        missing
                            .iter()
                            .map(|s| s.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                });
            }
            asks += 1;
            // One confirmation of the whole step: what was given shows as
            // its value, what is missing is to be filled.
            let cards: Vec<ControlCard> = step
                .inputs
                .iter()
                .filter_map(|name| {
                    let input = workflow.input(name)?;
                    let options = input
                        .from
                        .as_ref()
                        .map(|from| self.resolve_options(from))
                        .unwrap_or_default();
                    Some(ControlCard::for_input(
                        name,
                        input,
                        values.get(name),
                        options,
                    ))
                })
                .collect();
            for card in &cards {
                person.event(&WorkflowEvent::Card {
                    run: self.run_id.clone(),
                    step: step.id.clone(),
                    card: card.clone(),
                });
            }
            match person.answer(&step.id, &cards) {
                Some(ControlAnswer::Inputs { values: given }) => {
                    for (name, value) in given {
                        let fits = step.inputs.contains(&name)
                            && workflow
                                .input(&name)
                                .is_some_and(|i| i.check_value(&value).is_ok());
                        if fits {
                            values.insert(name, value);
                        }
                    }
                }
                Some(ControlAnswer::Stop) => return Next::End(RunEnd::Stopped),
                Some(ControlAnswer::Decline) => {
                    return Next::End(RunEnd::Declined {
                        step: step.id.clone(),
                    });
                }
                _ => {
                    return Next::End(RunEnd::Failed {
                        step: step.id.clone(),
                        why: format!(
                            "no one gave {}",
                            missing
                                .iter()
                                .map(|s| s.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    });
                }
            }
        }
        let attach = step.inputs.iter().any(|name| {
            workflow
                .input(name)
                .is_some_and(|i| i.ty == InputType::Files)
        });
        self.inputs.extend(values);
        if attach && let Err(why) = self.attach() {
            if sparksmith_automation::cancel::requested() {
                return Next::End(RunEnd::Stopped);
            }
            return Next::End(RunEnd::Failed {
                step: step.id.clone(),
                why,
            });
        }
        self.results
            .insert(step.id.clone(), Value::Object(self.inputs.clone()));
        Next::On
    }

    /// Attach every `files` input given so far as the session's documents,
    /// their text read on this computer, and read each as its documents.
    fn attach(&mut self) -> std::result::Result<(), String> {
        let loaded = self.loaded;
        let workflow = &loaded.workflow;
        let names: Vec<String> = workflow
            .inputs
            .iter()
            .filter(|(name, i)| i.ty == InputType::Files && self.inputs.contains_key(*name))
            .map(|(name, _)| name.clone())
            .collect();
        let mut sheets = Vec::new();
        let mut owners = Vec::new();
        for name in &names {
            let paths = self
                .inputs
                .get(name)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for path in paths {
                let Some(text) = path.as_str() else {
                    return Err(format!("{name}: give file paths"));
                };
                sheets.push(Datasheet::parse(text));
                owners.push(name.clone());
            }
        }
        if sheets.is_empty() {
            return Ok(());
        }
        // Read on this computer: assist.document_text serves the text, by
        // title.
        let mut prepared = documents::prepare(&sheets, &self.config.profile.capabilities)
            .map_err(|e| e.to_string())?;
        let mut attached: Map<String, Value> = Map::new();
        for (owner, fact) in owners.iter().zip(&prepared.facts) {
            let entry = attached
                .entry(owner.clone())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Value::Array(list) = entry {
                list.push(json!({"title": fact.title, "pages": fact.pages}));
            }
        }
        for name in names {
            let documents = attached.remove(&name).unwrap_or(Value::Array(Vec::new()));
            self.inputs.insert(name, documents);
        }
        self.context.facts = std::mem::take(&mut prepared.facts);
        self.context.pages = Some(prepared.pages.renderer());
        let store: Box<dyn Documents> = Box::new(std::mem::take(&mut prepared.pages));
        desk::with(self.context.desk, move |session| {
            session.attach_documents(Some(store));
        })
        .ok_or_else(|| "the documents could not be attached".to_owned())
    }

    /// The text of a refusal by a tool step's reply, when it refuses. A
    /// query's reply is tagged (`{report, result}`): both levels count.
    fn refusal(reply: &Value) -> Option<String> {
        let refuses = |value: &Value| {
            value["accepted"] == false
                || value["findings"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|f| f["blocks"] == true || f["blocking"] == true)
        };
        (refuses(reply) || reply.get("result").is_some_and(refuses)).then(|| reply.to_string())
    }

    /// The earlier step whose `check` is the step at `k`.
    fn checked_by(&self, k: usize) -> Option<usize> {
        let steps = &self.loaded.workflow.steps;
        let id = &steps.get(k)?.id;
        steps
            .iter()
            .take(k)
            .rposition(|s| s.check.as_deref() == Some(id.as_str()))
    }

    fn tool(&mut self, k: usize, step: &Step) -> Next {
        let Some(entry) = step.call.clone() else {
            return Next::End(RunEnd::Failed {
                step: step.id.clone(),
                why: "a tool step without a call".into(),
            });
        };
        let params = step.params.clone().unwrap_or_else(|| json!({}));
        let outcome = match &step.each {
            Some(each) => {
                let items = self
                    .read(each, None)
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default();
                let mut replies = Vec::new();
                let mut failed = None;
                for item in &items {
                    let filled = self.fill(&params, Some(item)).unwrap_or_else(|| json!({}));
                    match self.call(&entry, filled) {
                        Ok(reply) => replies.push(reply),
                        Err(why) => {
                            failed = Some(why);
                            break;
                        }
                    }
                }
                match failed {
                    Some(why) => Err(why),
                    None => Ok(Value::Array(replies)),
                }
            }
            None => {
                let filled = self.fill(&params, None).unwrap_or_else(|| json!({}));
                self.call(&entry, filled)
            }
        };
        // A reply that answers "not yet" refuses only where a check waits
        // for it; elsewhere it is the step's result.
        let refused = match &outcome {
            Ok(reply) => self.checked_by(k).and_then(|_| Self::refusal(reply)),
            Err(why) => Some(why.clone()),
        };
        if let Ok(reply) = outcome {
            self.results.insert(step.id.clone(), reply);
        }
        match refused {
            None => Next::On,
            Some(why) => match self.checked_by(k) {
                Some(back) => Next::Back(back, format!("{entry} refused it: {why}")),
                None => Next::End(RunEnd::Failed {
                    step: step.id.clone(),
                    why,
                }),
            },
        }
    }

    /// The first message of a model step.
    fn brief(&self, step: &Step, note: Option<&str>, guided: bool) -> String {
        let workflow = &self.loaded.workflow;
        let stage_one = step.id == "requirements_and_parts";
        let mut text = format!(
            "You are doing one step of the workflow \"{}\": {}.\n\nGoal: {}\n\n{}\n",
            workflow.title,
            step.title,
            step.goal.as_deref().unwrap_or_default(),
            run::run_mode_context(guided, stage_one),
        );
        if let Some(output) = step.output.as_ref().and_then(|o| workflow.outputs.get(o)) {
            text.push_str(&format!(
                "\nWhen you are done, call query assist.step_result with {{\"step\": \"{}\", \"result\": {{…}}}}: {}\nThe result's fields:\n",
                step.id, output.help
            ));
            for (name, field) in &output.fields {
                text.push_str(&format!(
                    "- {name} ({}{}){}{}\n",
                    field.ty.name(),
                    if field.optional { ", optional" } else { "" },
                    if field.help.is_empty() { "" } else { ": " },
                    field.help
                ));
            }
            if let Some(example) = &output.example {
                text.push_str(&format!("For example: {example}\n"));
            }
        }
        text.push_str("\nInputs:\n");
        for (name, value) in &self.inputs {
            let title = workflow
                .input(name)
                .map_or(name.as_str(), |i| i.title.as_str());
            text.push_str(&format!("- {title} ({name}): {value}\n"));
        }
        let earlier: Vec<&Step> = workflow
            .steps
            .iter()
            .take_while(|s| s.id != step.id)
            .filter(|s| matches!(s.kind, StepKind::Tool | StepKind::Model | StepKind::Review))
            .collect();
        if !earlier.is_empty() {
            text.push_str("\nWhat the earlier steps returned:\n");
        }
        for s in earlier {
            let Some(result) = self.results.get(&s.id) else {
                continue;
            };
            text.push_str(&format!(
                "\n### {} ({})\n{}\n",
                s.id,
                s.title,
                shown(result)
            ));
        }
        if let Some(note) = note {
            text.push_str(&format!(
                "\nYour last answer to this step was sent back: {note}\n"
            ));
            // The answer the refusal is about: the step keeps nothing else
            // of its last conversation, and would write it all again.
            if let Some(last) = self.results.get(&step.id) {
                text.push_str(&format!("Your last answer was:\n{}\n", shown(last)));
            }
            text.push_str("Fix what it names and answer again.\n");
        }
        let section = step
            .method
            .as_deref()
            .and_then(|m| m.split_once('#'))
            .and_then(|(_, anchor)| method_section(&self.loaded.method, anchor));
        if let Some(section) = section {
            text.push_str(&format!("\nThe method for this step:\n\n{section}"));
        }
        text
    }

    fn model(
        &mut self,
        step: &Step,
        note: Option<&str>,
        backend: &mut dyn ModelBackend,
        person: &mut dyn Person,
        cancel: &AtomicBool,
        facts: &mut RunFacts,
    ) -> Next {
        let loaded = self.loaded;
        let workflow = &loaded.workflow;
        let Some(output) = step.output.as_ref().and_then(|o| workflow.outputs.get(o)) else {
            return Next::End(RunEnd::Failed {
                step: step.id.clone(),
                why: "a model step without its output".into(),
            });
        };
        let guided = person
            .guided_mode()
            .unwrap_or_else(|| person.guided_checkpoints() || self.config.is_guided());
        let brief = self.brief(step, note, guided);
        let budget = &self.config.budget;
        let max_requests = match step.requests {
            Some(cap) => {
                let cap = self.tally.requests.saturating_add(cap);
                Some(budget.max_requests.map_or(cap, |max| max.min(cap)))
            }
            None => budget.max_requests,
        };
        let open = OpenStep {
            step: step.id.clone(),
            output: output.clone(),
        };
        desk::with(self.context.desk, move |session| {
            session.open_step(Some(open));
        });
        let estimate = run::first_estimate(&self.system, &self.specs, 0)
            .saturating_add(crate::usage::estimated_tokens(brief.len() as u64));
        let Some(harness) = self.step_harnesses.get(&step.id) else {
            return Next::End(RunEnd::Failed {
                step: step.id.clone(),
                why: "missing harness profile".into(),
            });
        };
        let phase = DesignPhase::infer_from_workflow_step(&workflow.id, &step.id);
        let conversation = Conversation {
            harness,
            system: &self.system,
            specs: &self.specs,
            messages: vec![Message {
                role: Role::User,
                content: vec![Part::text(brief)],
            }],
            first_estimate: estimate,
            document_tokens: 0,
            max_requests,
            retry_refused_answer: 0,
            reasoning: None,
            phase: Some(phase),
            phase_label: Some(&step.id),
        };
        let loop_ctrl = person.loop_control();
        let mut events = |event: Event| person.model_event(&event);
        let (stop, finished) = run::converse_controlled(
            &mut Driver {
                config: self.config,
                backend,
                context: &mut self.context,
                tally: &mut self.tally,
                facts,
                started: self.started,
                events: &mut events,
                cancel,
            },
            conversation,
            loop_ctrl.as_deref(),
        );
        desk::with(self.context.desk, |session| {
            session.open_step(None);
        });
        person.event(&self.meter());
        match (stop, finished) {
            (_, Some(Finished::Step(answer))) => {
                self.results.insert(step.id.clone(), answer);
                Next::On
            }
            (Stop::Cancelled, _) => Next::End(RunEnd::Stopped),
            (Stop::Budget(why), _) => Next::End(RunEnd::Limit { why }),
            (Stop::Silent(why), _) => self.try_again(step, why, person),
            (stop, _) => Next::End(RunEnd::Failed {
                step: step.id.clone(),
                why: stop.to_string(),
            }),
        }
    }

    /// The model went silent in `step`: the person has it run again, or
    /// the run ends, as it does with no one to ask.
    fn try_again(&mut self, step: &Step, why: String, person: &mut dyn Person) -> Next {
        const AGAIN: &str = "again";
        let card = ControlCard::Choice {
            field: Field {
                input: step.id.clone(),
                title: step.title.clone(),
                help: why.clone(),
                optional: false,
            },
            multiple: false,
            options: vec![Choice {
                value: AGAIN.into(),
                title: "Try this step again".into(),
            }],
            value: vec![AGAIN.into()],
        };
        person.event(&WorkflowEvent::Card {
            run: self.run_id.clone(),
            step: step.id.clone(),
            card: card.clone(),
        });
        match person.answer(&step.id, &[card]) {
            Some(ControlAnswer::Change { .. }) => Next::Again,
            Some(ControlAnswer::Stop) => Next::End(RunEnd::Stopped),
            _ => Next::End(RunEnd::Limit { why }),
        }
    }

    /// Use against the run's limits.
    fn meter(&self) -> WorkflowEvent {
        let budget = &self.config.budget;
        WorkflowEvent::Meter {
            run: self.run_id.clone(),
            requests: Gauge {
                used: u64::from(self.tally.requests),
                limit: budget.max_requests.map(u64::from),
            },
            output_tokens: Gauge {
                used: self.tally.usage.output_tokens,
                limit: budget.max_output_tokens,
            },
            minutes: Gauge {
                used: self.started.elapsed().as_secs() / 60,
                limit: budget.max_duration.map(|d| d.as_secs() / 60),
            },
        }
    }

    fn review(&mut self, k: usize, step: &Step, person: &mut dyn Person) -> Next {
        match step.gate {
            Some(super::Gate::Confirm) => self.confirm(k, step, person),
            _ => self.notify(step, person),
        }
    }

    /// Resolve an `enum_from` / notify `OptionsFrom` either via its read-only
    /// query (`from.query`) or from an earlier step's result (`from.list`).
    fn resolve_options(&mut self, from: &super::OptionsFrom) -> Vec<Choice> {
        let root = match &from.query {
            Some(query) => {
                if HostCatalog
                    .entry(query)
                    .is_none_or(|(_, class)| class != sparksmith_core::Class::Read)
                {
                    return Vec::new();
                }
                match self.call(query, json!({})) {
                    Ok(reply) => reply,
                    Err(_) => return Vec::new(),
                }
            }
            None => match self.read(&from.list, None) {
                Some(value) => value,
                None => return Vec::new(),
            },
        };
        super::extract_choices(&root, from)
    }

    fn notify(&mut self, step: &Step, person: &mut dyn Person) -> Next {
        let shown = step
            .show
            .as_deref()
            .and_then(|p| self.read(p, None))
            .unwrap_or(Value::Null);
        let options = step
            .options
            .as_ref()
            .map(|from| self.resolve_options(from))
            .unwrap_or_default();
        // The step a change goes back to says why it chose so.
        let why = step
            .change
            .as_deref()
            .and_then(|id| self.results.get(id))
            .and_then(|r| r.get("why"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let field = Field {
            input: step.id.clone(),
            title: step.title.clone(),
            help: why.to_owned(),
            optional: false,
        };
        let card = ControlCard::Choice {
            field,
            multiple: false,
            options,
            value: shown.as_str().map(str::to_owned).into_iter().collect(),
        };
        person.event(&WorkflowEvent::Card {
            run: self.run_id.clone(),
            step: step.id.clone(),
            card: card.clone(),
        });
        self.results.insert(step.id.clone(), shown.clone());
        match person.answer(&step.id, &[card]) {
            Some(ControlAnswer::Stop) => Next::End(RunEnd::Stopped),
            Some(ControlAnswer::Change { value }) if value != shown => {
                let loaded = self.loaded;
                let steps = &loaded.workflow.steps;
                match step
                    .change
                    .as_deref()
                    .and_then(|id| steps.iter().position(|s| s.id == id))
                {
                    Some(back) => Next::Back(
                        back,
                        format!("the person chose {value} instead of {shown}; use their choice"),
                    ),
                    None => Next::On,
                }
            }
            _ => Next::On,
        }
    }

    fn confirm(&mut self, k: usize, step: &Step, person: &mut dyn Person) -> Next {
        let plan = step
            .plan
            .as_deref()
            .and_then(|p| self.read(p, None))
            .unwrap_or(Value::Null);
        // A count's label in the number it takes: "4 functions added".
        let count = |label: &str, n: u64| Count {
            label: super::control::counted_label(n, label)
                .split_once(' ')
                .map_or_else(|| label.to_owned(), |(_, l)| l.to_owned()),
            n,
        };
        let counts = match plan.get("change_counts").and_then(Value::as_object) {
            Some(map) => map
                .iter()
                .map(|(label, n)| count(label, n.as_u64().unwrap_or(0)))
                .collect(),
            None => plan
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(label, v)| Some(count(label, v.as_array()?.len() as u64)))
                .collect(),
        };
        let findings = plan["findings"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|f| Finding {
                blocking: f["blocks"] == true || f["blocking"] == true,
                message: f["message"].as_str().unwrap_or_default().to_owned(),
            })
            .collect();
        // What the plan is about: a part this run made is new, said by its
        // pins and package as the plan gives them ("New part: 5 pins,
        // SOT-23-5").
        let made = self
            .results
            .values()
            .filter_map(|r| r.get("drafts").and_then(Value::as_array))
            .flatten()
            .any(|d| d.get("name").and_then(Value::as_str).is_some());
        let part = &plan["part"];
        let what: Vec<String> = part["pins"]
            .as_u64()
            .map(|n| super::control::counted_label(n, "pin"))
            .into_iter()
            .chain(part["package"].as_str().map(str::to_owned))
            .collect();
        let card = ControlCard::Impact {
            title: match (made, what.is_empty()) {
                (true, false) => format!("New part: {}", what.join(", ")),
                (true, true) => "New part".to_owned(),
                (false, _) => step.title.clone(),
            },
            counts,
            findings,
            rows: Vec::new(),
        };
        person.event(&WorkflowEvent::Card {
            run: self.run_id.clone(),
            step: step.id.clone(),
            card: card.clone(),
        });
        match person.answer(&step.id, &[card]) {
            Some(ControlAnswer::Apply { .. }) => {}
            Some(ControlAnswer::Stop) => return Next::End(RunEnd::Stopped),
            _ => {
                return Next::End(RunEnd::Declined {
                    step: step.id.clone(),
                });
            }
        }
        let Some(then) = &step.then else {
            return Next::On;
        };
        let params = self.fill(&then.params, None).unwrap_or_else(|| json!({}));
        match self.call(&then.call, params) {
            Ok(reply) => {
                self.results.insert(step.id.clone(), reply);
                Next::On
            }
            Err(why) => match self.checked_by(k) {
                Some(back) => Next::Back(back, format!("{} refused it: {why}", then.call)),
                None => Next::End(RunEnd::Failed {
                    step: step.id.clone(),
                    why,
                }),
            },
        }
    }

    /// A run that ended before its result step and left the document
    /// changed: a result card titled as unfinished says how it ended, what
    /// the result step's items read so far, and offers its actions whose
    /// pointers all read something (Open in editor on the drafts) and Undo
    /// run, so what it made is never left unnamed.
    fn unfinished(&mut self, end: &RunEnd, start: Option<u64>, person: &mut dyn Person) {
        if *end == RunEnd::Done {
            return;
        }
        let now = desk::with(self.context.desk, |session| session.engine().revision());
        if now.is_none() || now == start {
            return;
        }
        let loaded = self.loaded;
        let Some(step) = loaded
            .workflow
            .steps
            .iter()
            .find(|s| s.kind == StepKind::Result)
        else {
            return;
        };
        let mut items = vec![Item {
            title: "Unfinished".into(),
            value: Value::String(format!(
                "{}. What it made so far stays in the project, as one undo step: open it to finish it yourself or in the chat, or Undo run to remove it.",
                sentence(&describe(end))
            )),
        }];
        items.extend(step.items.iter().filter_map(|item| {
            let value = self.read(&item.from, None)?;
            Some(Item {
                title: item.title.clone(),
                value: Value::String(super::control::readable(&value)),
            })
        }));
        let actions: Vec<Action> = step
            .actions
            .iter()
            .filter(|a| HostCatalog.entry(&a.call).is_some())
            .filter_map(|a| {
                let params = self.fill(&a.params, None)?;
                resolved(&a.params, &params).then(|| Action {
                    title: a.title.clone(),
                    call: a.call.clone(),
                    params,
                })
            })
            .collect();
        person.event(&WorkflowEvent::Card {
            run: self.run_id.clone(),
            step: step.id.clone(),
            card: ControlCard::Result {
                title: format!("{}: unfinished", self.label),
                items,
                findings: Vec::new(),
                actions,
                undo: true,
            },
        });
    }

    fn result(&mut self, step: &Step, person: &mut dyn Person) -> Next {
        let items: Vec<Item> = step
            .items
            .iter()
            .map(|item| Item {
                title: item.title.clone(),
                value: self.read(&item.from, None).unwrap_or(Value::Null),
            })
            .collect();
        // The card says each in a person's words: findings as rows, a
        // report's Markdown as itself, the rest one line.
        let mut findings: Vec<Finding> = Vec::new();
        for item in &items {
            for finding in super::control::findings_of(&item.value) {
                if !findings.contains(&finding) {
                    findings.push(finding);
                }
            }
        }
        let shown: Vec<Item> = items
            .iter()
            .map(|item| Item {
                title: item.title.clone(),
                value: match item.value.get("markdown").and_then(Value::as_str) {
                    Some(markdown) => Value::String(markdown.to_owned()),
                    None => Value::String(super::control::readable(&item.value)),
                },
            })
            .collect();
        // A button whose entry this host lacks (view.open headless) is left
        // off the card.
        let actions: Vec<Action> = step
            .actions
            .iter()
            .filter(|a| HostCatalog.entry(&a.call).is_some())
            .map(|a| Action {
                title: a.title.clone(),
                call: a.call.clone(),
                params: self.fill(&a.params, None).unwrap_or_else(|| json!({})),
            })
            .collect();
        let card = ControlCard::Result {
            title: self.label.clone(),
            items: shown,
            findings,
            actions,
            undo: true,
        };
        self.results.insert(
            step.id.clone(),
            Value::Object(
                items
                    .into_iter()
                    .map(|item| (item.title, item.value))
                    .collect(),
            ),
        );
        person.event(&WorkflowEvent::Card {
            run: self.run_id.clone(),
            step: step.id.clone(),
            card,
        });
        Next::On
    }
}

#[cfg(test)]
mod build_board_tests {
    use super::*;
    use crate::workflow::{Need, Workflow};
    use std::path::PathBuf;

    #[test]
    fn build_board_workflow_parses_passes_checks_and_maps_all_six_phases() -> Result<()> {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../library/assist/workflows/build-board");
        let wf_text = std::fs::read_to_string(dir.join("workflow.json"))?;
        let method_text = std::fs::read_to_string(dir.join("method.md"))?;
        let workflow = Workflow::parse(&wf_text, "build-board/workflow.json")
            .map_err(|e| Error::Config(format!("build-board parse: {e}")))?;
        assert_eq!(workflow.format, 1);
        assert_eq!(workflow.id, "build-board");
        assert_eq!(workflow.version, "1.30");
        let fab = workflow
            .input("fab_profile")
            .ok_or_else(|| Error::Config("missing fab_profile input".into()))?;
        assert_eq!(fab.ty, InputType::EnumFrom);
        assert!(fab.optional);
        assert_eq!(
            fab.from.as_ref().and_then(|f| f.query.as_deref()),
            Some("rules.fab_profiles")
        );
        assert!(
            workflow.input("profile").is_none(),
            "legacy free-text profile input should be removed"
        );
        assert_eq!(
            workflow.check(),
            Ok(()),
            "build-board workflow.json check failed"
        );
        assert_eq!(
            workflow.check_method(&method_text),
            Ok(()),
            "build-board method.md check failed"
        );
        for expected_need in [
            Need {
                module: "project".into(),
                major: 6,
                minor: 0,
            },
            Need {
                module: "schematic".into(),
                major: 6,
                minor: 0,
            },
            Need {
                module: "rules".into(),
                major: 6,
                minor: 0,
            },
            Need {
                module: "plan".into(),
                major: 6,
                minor: 1,
            },
            Need {
                module: "layout".into(),
                major: 7,
                minor: 0,
            },
            Need {
                module: "model3d".into(),
                major: 7,
                minor: 0,
            },
            Need {
                module: "checks".into(),
                major: 6,
                minor: 0,
            },
            Need {
                module: "fab".into(),
                major: 6,
                minor: 0,
            },
            Need {
                module: "assist".into(),
                major: 1,
                minor: 3,
            },
            Need {
                module: "view".into(),
                major: 1,
                minor: 2,
            },
        ] {
            assert!(
                workflow.needs.contains(&expected_need),
                "missing need {expected_need:?}"
            );
        }
        let phases: Vec<(&str, DesignPhase)> = [
            ("requirements_and_parts", DesignPhase::PartDesign),
            ("schematic_and_erc", DesignPhase::Schematic),
            ("floorplan_anchor_lock", DesignPhase::Floorplan),
            ("placement_picker", DesignPhase::Placement),
            ("autoroute_repair", DesignPhase::Routing),
            ("visual_critique_fab", DesignPhase::VisualCritique),
        ]
        .into_iter()
        .collect();
        for (step_id, expected_phase) in phases {
            assert_eq!(
                DesignPhase::infer_from_workflow_step(&workflow.id, step_id),
                expected_phase,
                "step {step_id}"
            );
        }
        Ok(())
    }
}
