//! The tool loop of a workflow's model step, on any backend: the six
//! verbs, a budget, events and a recording. Every tool call goes through
//! [`dispatch_tool_call`] into the verbs ([`crate::verbs`]), and so through
//! the front door and its gate as the built-in agent. The loop
//! ([`converse`]) runs each model step of a workflow
//! ([`crate::workflow::runner`]) and of a plugin's harness, and ends when
//! `assist.step_result` accepts the step's answer.

use crate::desk::{self, Called, Desk};
use crate::documents;
use crate::harness::{CondenseHistory, ShapeReply, SurfaceStrategy};
use crate::model::{
    Budget, DesignPhase, Image, Message, ModelBackend, ModelProfile, ModelRequest, Part, Role,
    StopReason, ToolSpec, appended_chars,
};
use crate::profile::{AssistLibrary, ReachProfile, RunProfile};
use crate::report::{RequestFacts, RunFacts};
use crate::settings::PluginLimits;
use crate::usage::Tally;
use crate::verbs;
use crate::{CallState, Error, Event, Result, Stop};
use serde_json::{Value, json};
use sparksmith_automation::Grant;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

/// Cooperative Pause/Resume + mid-run steering handle held by the UI thread
/// while a chat turn or workflow run executes off-thread.
#[derive(Clone)]
pub struct LoopControlHandle {
    paused: Arc<AtomicBool>,
    gate: Arc<(Mutex<bool>, Condvar)>,
    steer_tx: mpsc::Sender<String>,
}

impl LoopControlHandle {
    /// Pause or resume the loop at its next tool/step boundary.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
        if let Ok(mut guard) = self.gate.0.lock() {
            *guard = paused;
            self.gate.1.notify_all();
        }
    }

    /// Whether the loop is currently paused.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Wake any thread blocked in [`LoopControl::wait_if_paused`] so cancel
    /// completes immediately.
    pub fn wake_for_cancel(&self) {
        self.set_paused(false);
    }

    /// Queue a mid-run steering message and wake the loop if paused.
    pub fn steer(&self, message: String) -> bool {
        let trimmed = message.trim();
        if trimmed.is_empty() {
            return false;
        }
        let sent = self.steer_tx.send(trimmed.to_owned()).is_ok();
        if sent && self.is_paused() {
            self.set_paused(false);
        }
        sent
    }
}

/// Worker-side receiver paired with [`LoopControlHandle`].
pub struct LoopControl {
    paused: Arc<AtomicBool>,
    gate: Arc<(Mutex<bool>, Condvar)>,
    steer_rx: Mutex<mpsc::Receiver<String>>,
}

impl LoopControl {
    /// Wait while paused, polling `cancel` every 50 ms. Returns `false` if
    /// `cancel` became true while paused.
    pub fn wait_if_paused(&self, cancel: &AtomicBool) -> bool {
        if !self.paused.load(Ordering::Relaxed) {
            return !cancel.load(Ordering::Relaxed);
        }
        let Ok(mut guard) = self.gate.0.lock() else {
            return !cancel.load(Ordering::Relaxed);
        };
        while *guard && self.paused.load(Ordering::Relaxed) {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            let Ok((next, _)) = self.gate.1.wait_timeout(guard, Duration::from_millis(50)) else {
                return !cancel.load(Ordering::Relaxed);
            };
            guard = next;
        }
        !cancel.load(Ordering::Relaxed)
    }

    /// Drain all queued mid-run user steering messages without blocking.
    pub fn drain_steer(&self) -> Vec<String> {
        let mut notes = Vec::new();
        if let Ok(rx) = self.steer_rx.lock() {
            while let Ok(msg) = rx.try_recv() {
                let trimmed = msg.trim();
                if !trimmed.is_empty() {
                    notes.push(trimmed.to_owned());
                }
            }
        }
        notes
    }
}

/// Create a paired UI-side [`LoopControlHandle`] and worker-side [`LoopControl`].
pub fn loop_control() -> (LoopControlHandle, Arc<LoopControl>) {
    let paused = Arc::new(AtomicBool::new(false));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let (steer_tx, steer_rx) = mpsc::channel();
    (
        LoopControlHandle {
            paused: Arc::clone(&paused),
            gate: Arc::clone(&gate),
            steer_tx,
        },
        Arc::new(LoopControl {
            paused,
            gate,
            steer_rx: Mutex::new(steer_rx),
        }),
    )
}

/// Model text answers before a nudge to submit stops being sent.
const MAX_NUDGES: u32 = 2;
/// Replies in a row cut off at the output limit before the run gives up: the
/// model is making no progress, and that is reported as what it is.
const MAX_CUTS_IN_A_ROW: u32 = 3;
/// Least room for output worth sending a request: a tool call took 806 tokens
/// on a local model, reasoning included, and even that was a simple one.
pub(crate) const MIN_OUTPUT_ROOM: u64 = 4_000;
/// Characters of one tool result sent back; longer results are cut with a
/// note (the model can ask for a narrower view).
pub const MAX_RESULT_CHARS: usize = 120_000;
/// Added to the estimate of the next prompt.
pub(crate) const ESTIMATE_MARGIN: u64 = 4_000;

/// What a run may use, on which model.
#[derive(Clone, Debug)]
pub struct RunConfig {
    pub profile: ModelProfile,
    /// What the model is told and how the loop reacts ([`crate::profile`]).
    pub run_profile: RunProfile,
    /// The installed and user harness profiles available to the selected connection.
    pub harnesses: crate::harness::HarnessLibrary,
    /// The shipped base system prompt the run profile builds on
    /// ([`AssistLibrary::system`]).
    pub base_prompt: String,
    pub budget: Budget,
    /// What the run may reach: the catalog filter whose modules are the
    /// grant the gate holds every call to ([`ReachProfile`]).
    pub reach: ReachProfile,
    /// The plugin run limits the person set, by plugin id (Settings ›
    /// Plugins); a plugin not here runs under the defaults.
    pub plugins: BTreeMap<String, PluginLimits>,
    /// A bench case's reasoning level per prompt name, over the harness's;
    /// empty: the harness decides.
    pub reasoning_by_prompt: BTreeMap<String, crate::model::reasoning::Reasoning>,
    /// Optional AI privacy mode (`X-Sparksmith-Mode`) for Sparksmith account.
    pub ai_mode: Option<crate::model::AiPrivacyMode>,
    /// Optional `{publisher}/{project}` slug (`X-Sparksmith-Project`).
    pub hub_project: Option<String>,
    /// Optional prompt-free harness telemetry headers (SparksmithAccount only).
    pub harness: crate::model::HarnessHeaders,
    /// Optional phase-aware hybrid escalation policy (overrides harness default).
    pub escalation: Option<crate::escalation::EscalationPolicy>,
    /// Optional parallel subagent runtime (`spawn_agents` + `apply_candidate`).
    pub subagents: Option<Arc<crate::subagent::SubagentRuntime>>,
}

impl RunConfig {
    /// A run of `profile` with the run profile it selects from `shipped`
    /// and the user's profile `folder`, and no limits. The profile's
    /// declarations are set on the model.
    pub fn new(
        shipped: &AssistLibrary,
        mut profile: ModelProfile,
        run_profile: Option<&str>,
        folder: Option<&std::path::Path>,
    ) -> Result<Self> {
        let run_profile = shipped.select(run_profile, &profile.model, folder)?;
        run_profile.declare(&mut profile);
        let mut harnesses = shipped.harnesses.clone();
        harnesses.user_folder = folder
            .and_then(std::path::Path::parent)
            .map(|config| config.join("assist-harness"));
        Ok(Self {
            profile,
            run_profile,
            harnesses,
            base_prompt: shipped.system.clone(),
            budget: Budget::default(),
            reach: shipped.reach.clone(),
            plugins: BTreeMap::new(),
            reasoning_by_prompt: BTreeMap::new(),
            ai_mode: None,
            hub_project: None,
            harness: crate::model::HarnessHeaders::default(),
            escalation: None,
            subagents: None,
        })
    }

    /// Attach a [`crate::subagent::SubagentRuntime`] so workflow model steps
    /// expose and execute `spawn_agents` and `apply_candidate`.
    pub fn with_subagents(mut self, runtime: Arc<crate::subagent::SubagentRuntime>) -> Self {
        self.subagents = Some(runtime);
        self
    }

    /// Whether this run is configured in interactive `Guided` mode (`autonomy == "guided"`).
    pub fn is_guided(&self) -> bool {
        self.harness.autonomy.as_deref() == Some("guided")
    }

    /// The limits plugin `id`'s runs are held to.
    pub fn plugin_limits(&self, id: &str) -> PluginLimits {
        self.plugins.get(id).copied().unwrap_or_default()
    }

    /// A workflow step resolves its profile before opening a turn. An
    /// older run profile's repeat override belongs to the model level.
    pub fn harness_for(
        &self,
        workflow: Option<&str>,
        step: Option<&str>,
    ) -> Result<crate::harness::HarnessProfile> {
        let selection = crate::harness::HarnessSelection {
            model: self.run_profile.harness_profile.as_deref(),
            workflow,
            step,
            connection: self.profile.harness_profile.as_deref(),
        };
        let mut harness = self.harnesses.select(selection)?;
        if workflow.is_none()
            && step.is_none()
            && selection.connection.is_none()
            && let Some(repeat) = self.run_profile.harness.repeat_limit
        {
            harness.recover.repeat_limit = repeat;
        }
        Ok(harness)
    }

    /// A run of the shipped default model on the Messages API.
    pub fn shipped_default(shipped: &AssistLibrary) -> Result<Self> {
        Self::new(
            shipped,
            ModelProfile::anthropic(&shipped.default_model),
            None,
            None,
        )
    }
}

/// What a tool call produced.
#[derive(Debug)]
pub(crate) enum ToolOutcome {
    /// Text for the model, whether it is an error, and a one-line step
    /// for the run log when the call changed the document.
    Reply {
        text: String,
        error: bool,
        step: Option<String>,
        /// Images that go with the text (a rendered datasheet page).
        images: Vec<Image>,
    },
    /// `assist.step_result` accepted the answer of a workflow's model step.
    Step(Value),
}

/// What a finished conversation produced.
#[derive(Debug)]
pub(crate) enum Finished {
    /// The step's accepted answer.
    Step(Value),
}

/// What tools act on during a run.
pub(crate) struct ToolContext<'a> {
    /// Where the calls run: the run's own session, or the window's.
    pub(crate) desk: &'a mut dyn Desk,
    pub(crate) grant: Grant,
    /// The open turn every call joins (a workflow run's).
    pub(crate) turn: Option<String>,
    /// Reported in the review: which document's pages the model looked at.
    pub(crate) facts: Vec<documents::DocumentFacts>,

    /// Renders a page ahead of the call that views it.
    pub(crate) pages: Option<documents::PageRenderer>,
}

/// Minimum placed-component count before the routing-phase destructive-unplace
/// guard activates (small 1–3 part boards remain unrestricted).
pub(crate) const MIN_PLACED_FOR_ROUTING_GUARD: usize = 4;

/// Whether the active workflow/subagent phase is a routing or routing-repair
/// phase where wholesale placement wiping must be refused.
pub(crate) fn is_routing_phase(phase: Option<DesignPhase>, phase_label: Option<&str>) -> bool {
    match phase {
        Some(p) => p == DesignPhase::Routing,
        None => phase_label.is_some_and(|label| {
            DesignPhase::infer_from_workflow_step("", label) == DesignPhase::Routing
        }),
    }
}

/// Whether `verb` with `input` can potentially unplace or delete placed board
/// components (skipping `read_only` / `dry_run` calls and pure routing/copper
/// operations so normal routing edits stay in the open workflow undo group).
pub(crate) fn verb_may_remove_placements(verb: &str, input: &Value) -> bool {
    if input.get("dry_run").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    match verb {
        verbs::SCRIPT => input.get("read_only").and_then(Value::as_bool) != Some(true),
        verbs::APPLY => {
            let Some(ops) = input.get("operations").and_then(Value::as_array) else {
                return true;
            };
            ops.iter().any(|op| {
                op.get("op").and_then(Value::as_str).is_none_or(|name| {
                    let lower = name.to_ascii_lowercase();
                    lower.contains("unplace")
                        || lower.contains("delete")
                        || lower.contains("remove")
                        || lower.contains("clear")
                        || lower.contains("reset")
                        || lower.contains("undo")
                        || lower.contains("apply_update")
                        || lower.contains("new")
                })
            })
        }
        verbs::ACT => input
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| {
                let lower = name.to_ascii_lowercase();
                lower.contains("unplace")
                    || lower.contains("delete")
                    || lower.contains("remove")
                    || lower.contains("clear")
                    || lower.contains("reset")
                    || lower.contains("undo")
                    || lower.contains("apply_update")
                    || lower == "project.new"
                    || lower == "project.open"
            }),
        _ => false,
    }
}

/// Returns the structured refusal message when a routing-phase mutation
/// unplaced or deleted more than 50% of placed components (`after * 2 < before`
/// with `before >= 4`).
pub(crate) fn destructive_unplace_refusal_message(
    before_placed: usize,
    after_placed: usize,
) -> Option<String> {
    if before_placed >= MIN_PLACED_FOR_ROUTING_GUARD
        && after_placed.saturating_mul(2) < before_placed
    {
        let removed = before_placed.saturating_sub(after_placed);
        Some(format!(
            "Refused destructive routing-repair script: unplaced {removed} of {before_placed} placed components (>50%). Keep existing placements and adjust only local obstacles or routing parameters."
        ))
    } else {
        None
    }
}

/// Roll back the history changes introduced by a refused routing-phase call
/// (`project.undo` if undo depth grew; `project.redo` if the script called
/// `project.undo` past placement), preserving all earlier workflow stages intact.
fn rollback_desk_undo_steps(
    desk: &mut dyn Desk,
    grant: &Grant,
    before_undo_len: usize,
    after_undo_len: usize,
) {
    let fallback_grant = Grant::default();
    if after_undo_len > before_undo_len {
        let steps = after_undo_len.saturating_sub(before_undo_len);
        for _ in 0..steps {
            let cur_len = desk::with(desk, |s| s.engine().undo_len()).unwrap_or(0);
            if cur_len <= before_undo_len {
                break;
            }
            let res = desk.call(grant, None, "project.undo", json!({}));
            if res["ok"] != true {
                let retry = desk.call(&fallback_grant, None, "project.undo", json!({}));
                if retry["ok"] != true {
                    break;
                }
            }
        }
    } else if after_undo_len < before_undo_len {
        let steps = before_undo_len.saturating_sub(after_undo_len);
        for _ in 0..steps {
            let cur_len = desk::with(desk, |s| s.engine().undo_len()).unwrap_or(usize::MAX);
            if cur_len >= before_undo_len {
                break;
            }
            let res = desk.call(grant, None, "project.redo", json!({}));
            if res["ok"] != true {
                let retry = desk.call(&fallback_grant, None, "project.redo", json!({}));
                if retry["ok"] != true {
                    break;
                }
            }
        }
    }
}

/// One tool call, whatever the model asked: the one door between a model and
/// the session, answering with the label the run log gives the call. A call
/// whose arguments could not be read never runs; its error goes back so the
/// model can send it again.
#[allow(clippy::too_many_arguments)]
fn dispatch_tool_call(
    context: &mut ToolContext<'_>,
    name: &str,
    input: &Value,
    malformed: Option<&str>,
    harness: &crate::harness::HarnessProfile,
    reply_chars: usize,
    inspect_dedupe: &mut crate::chat::InspectDedupe,
    phase: Option<DesignPhase>,
    phase_label: Option<&str>,
) -> (String, ToolOutcome) {
    if let Some(why) = malformed {
        return (
            name.to_owned(),
            ToolOutcome::Reply {
                text: format!("This call was not run: {why}. Send it again with valid arguments."),
                error: true,
                step: None,
                images: Vec::new(),
            },
        );
    }
    let (verb, arguments, label) = if verbs::NAMES.contains(&name) {
        (name, input.clone(), label(name, input))
    } else {
        let refused = verb_call(context, name, input.clone()).envelope;
        return (name.to_owned(), reply(refused["error"].clone(), true, None));
    };
    if inspect_dedupe.has_candidate(verb, &arguments) {
        let live_rev = desk::with(context.desk, |session| session.engine().revision());
        if let Some(cached) = inspect_dedupe.check_cached(verb, &arguments, live_rev) {
            let mut body = cached["result"].clone();
            integers_as_text(&mut body);
            let text = harness
                .reply_strategy()
                .render(verb, &arguments, body, reply_chars);
            return (
                label,
                ToolOutcome::Reply {
                    text,
                    error: false,
                    step: None,
                    images: Vec::new(),
                },
            );
        }
    }
    let pre_guard_state =
        if is_routing_phase(phase, phase_label) && verb_may_remove_placements(verb, &arguments) {
            desk::with(context.desk, |session| {
                (
                    session.engine().project().placements.len(),
                    session.engine().undo_len(),
                )
            })
            .filter(|&(placed, _)| placed >= MIN_PLACED_FOR_ROUTING_GUARD)
        } else {
            None
        };
    let Called {
        envelope: answer,
        before,
        after,
    } = if pre_guard_state.is_some() {
        // Isolate the guarded routing-phase call in its own undo step so a
        // destructive placement wipe can be rolled back cleanly without
        // disturbing earlier stages in the workflow's open turn.
        verb_call_with_turn(context, None, verb, arguments.clone())
    } else {
        verb_call(context, verb, arguments.clone())
    };
    if let Some((before_placed, before_undo_len)) = pre_guard_state
        && let Some((after_placed, after_undo_len)) = desk::with(context.desk, |session| {
            (
                session.engine().project().placements.len(),
                session.engine().undo_len(),
            )
        })
        && let Some(msg) = destructive_unplace_refusal_message(before_placed, after_placed)
    {
        rollback_desk_undo_steps(
            context.desk,
            &context.grant,
            before_undo_len,
            after_undo_len,
        );
        let removed = before_placed.saturating_sub(after_placed);
        let err = json!({
            "code": "routing.destructive_unplace",
            "message": msg,
            "before_placed": before_placed,
            "after_placed": after_placed,
            "removed": removed,
        });
        return (label, reply(err, true, None));
    }
    let ok = answer["ok"] == true;
    inspect_dedupe.observe(
        verb,
        &arguments,
        ok,
        &answer["result"],
        Some(before),
        Some(after),
    );
    if !ok {
        let mut err = answer["error"].clone();
        crate::chat::context::enrich_tool_error(verb, &arguments, &mut err);
        return (label, reply(err, true, None));
    }
    let mut result = answer["result"].clone();
    let entry = arguments["name"].as_str().unwrap_or_default();
    if verb == verbs::QUERY && entry == "assist.step_result" && result["accepted"] == true {
        let mut params = arguments["params"].clone();
        if sparksmith_automation::mcp::lenient::read_params(entry, &mut params).is_ok() {
            return (label, ToolOutcome::Step(params["result"].clone()));
        }
    }
    if verb == verbs::QUERY && entry == documents::DOCUMENT_PAGE {
        let mut images = Vec::new();
        if let Some(image) = result.as_object_mut().and_then(|r| r.remove("image")) {
            images.push(Image {
                media_type: image["media_type"].as_str().unwrap_or_default().to_owned(),
                data: image["data"].as_str().unwrap_or_default().to_owned(),
            });
        }
        let viewed = context
            .facts
            .iter_mut()
            .find(|f| result["document"].as_str() == Some(f.title.as_str()));
        if let (Some(facts), Some(page)) = (viewed, result["page"].as_u64()) {
            facts
                .pages_viewed
                .push(u32::try_from(page).unwrap_or(u32::MAX));
        }
        let text = result["text"].as_str().unwrap_or_default().to_owned();
        return (
            label,
            ToolOutcome::Reply {
                text,
                error: false,
                step: None,
                images,
            },
        );
    }
    let step = (after != before).then(|| {
        format!(
            "{label}: revision {after} ({})",
            summary(result.get("outcome").unwrap_or(&result["outcomes"][0]))
        )
    });
    integers_as_text(&mut result);
    let text = harness
        .reply_strategy()
        .render(verb, &arguments, result, reply_chars);
    (
        label,
        ToolOutcome::Reply {
            text,
            error: false,
            step,
            images: Vec::new(),
        },
    )
}

fn verb_call(context: &mut ToolContext<'_>, verb: &str, input: Value) -> Called {
    let turn = context.turn.clone();
    verb_call_with_turn(context, turn.as_deref(), verb, input)
}

fn verb_call_with_turn(
    context: &mut ToolContext<'_>,
    turn: Option<&str>,
    verb: &str,
    input: Value,
) -> Called {
    if context.turn.is_some()
        && verb == verbs::ACT
        && matches!(input["name"].as_str(), Some("project.new" | "project.open"))
    {
        return Called::refused(json!({
            "ok": false,
            "error": {
                "code": "workflow.project_reset_refused",
                "message": "An active workflow is already running on the open project; project.new and project.open are refused so earlier stages are not wiped. Continue editing the active project."
            }
        }));
    }
    if verb == verbs::QUERY
        && input["name"] == documents::DOCUMENT_PAGE
        && let Some(pages) = &context.pages
    {
        pages.prepare(&input["params"]);
        if sparksmith_automation::cancel::requested() {
            return Called::refused(json!({"ok": false, "error": {"code": "assist.stopped",
                "message": "The run was stopped. Nothing was changed."}}));
        }
    }
    context.desk.verb(&context.grant, turn, verb, input)
}

/// How the run log names a verb call: the verb and the entries it names.
fn label(verb: &str, input: &Value) -> String {
    let names: Vec<&str> = if verb == verbs::APPLY {
        input["operations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|step| step["op"].as_str())
            .collect()
    } else {
        input["name"].as_str().into_iter().collect()
    };
    if names.is_empty() {
        verb.to_owned()
    } else {
        format!("{verb} {}", names.join(", "))
    }
}

fn reply(mut value: Value, error: bool, step: Option<String>) -> ToolOutcome {
    integers_as_text(&mut value);
    let mut text = value.to_string();
    if text.len() > MAX_RESULT_CHARS {
        let mut end = MAX_RESULT_CHARS;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("… [cut: the result exceeded the tool reply limit; ask for a narrower view]");
    }
    ToolOutcome::Reply {
        text,
        error,
        step,
        images: Vec::new(),
    }
}

/// Largest integer a JSON reader that parses numbers as doubles keeps exact.
const MAX_EXACT_INTEGER: u64 = 1 << 53;

/// Integers beyond [`MAX_EXACT_INTEGER`] as text, so a model (or a server
/// that parses JSON numbers as doubles) can't round them: a model once
/// copied a preview's 19-digit base as a float and was refused 54 times.
/// The verbs read such text back as the integer.
pub(crate) fn integers_as_text(value: &mut Value) {
    match value {
        Value::Number(n) => {
            let big = n.as_u64().is_some_and(|v| v > MAX_EXACT_INTEGER)
                || n.as_i64()
                    .is_some_and(|v| v.unsigned_abs() > MAX_EXACT_INTEGER);
            if big {
                *value = Value::String(n.to_string());
            }
        }
        Value::Array(items) => items.iter_mut().for_each(integers_as_text),
        Value::Object(map) => map.values_mut().for_each(integers_as_text),
        _ => {}
    }
}

/// A short description of an outcome for the run log: its keys, and how
/// a package replacement matched the terminals.
pub(crate) fn summary(outcome: &Value) -> String {
    match outcome {
        Value::Object(map) => {
            let keys = map.keys().take(4).cloned().collect::<Vec<_>>().join(", ");
            match map
                .get("plan")
                .and_then(|p| p["terminals"]["summary"].as_str())
            {
                Some(terminals) => format!("{keys}; {terminals}"),
                None => keys,
            }
        }
        Value::String(s) => s.clone(),
        Value::Null => "changed".into(),
        other => other.to_string().chars().take(80).collect(),
    }
}

/// Explicit run-mode context injected into workflow model step briefs so the
/// model knows whether to pause with rich part-selection cards (`Guided`) or
/// pick verified parts directly (`Full auto`).
pub fn run_mode_context(guided: bool, stage_one: bool) -> &'static str {
    match (guided, stage_one) {
        (true, true) => {
            "Run mode: Guided — after searching local libraries and Sparksmith Hub in parallel, present one grouped `show assist.ask` card with 2–3 real alternatives (`specs`, `pros`, `cons`, `source`, `recommended`) for each key unspecified active/architectural part (MCU/SoC, voltage regulators/PMICs, ESD/protection, sensors, wireless/transceivers, specialized connectors — skipping generic passives like resistors, decoupling caps, indicator LEDs, tactile switches) and wait for the engineer's selection before generating or placing parts."
        }
        (false, true) => {
            "Run mode: Full auto — pick the best verified local library or Sparksmith Hub part directly and proceed without pausing for part selection."
        }
        (true, false) => "Run mode: Guided",
        (false, false) => "Run mode: Full auto",
    }
}

/// The system prompt of a run: the run profile's additions on the shipped
/// base prompt.
pub(crate) fn system_prompt(config: &RunConfig) -> Result<String> {
    let system = config.run_profile.system_prompt(&config.base_prompt);
    if system.trim().is_empty() {
        return Err(Error::Config(
            "the run has no system prompt: the shipped base prompt was not loaded".into(),
        ));
    }
    Ok(system)
}

/// The six verbs, less what the run profile leaves out.
pub(crate) fn tool_specs(run_profile: &RunProfile) -> Vec<ToolSpec> {
    let mut specs = verbs::tools();
    specs.retain(|t| !run_profile.omit_tools.contains(&t.name));
    specs
}

/// A prompt estimate without a count: `document_tokens`, the tools and the
/// system prompt.
pub(crate) fn first_estimate(system: &str, specs: &[ToolSpec], document_tokens: u64) -> u64 {
    let tool_chars = serde_json::to_string(specs).map_or(0, |t| t.len() as u64);
    document_tokens
        .saturating_add(crate::usage::estimated_tokens(
            tool_chars.saturating_add(system.len() as u64),
        ))
        .saturating_add(ESTIMATE_MARGIN)
}

/// The facts a run starts with: the model, its declarations and the
/// transport.
pub(crate) fn run_facts(config: &RunConfig, backend: &dyn ModelBackend) -> RunFacts {
    let profile = &config.profile;
    RunFacts {
        model: profile.model.clone(),
        provider: profile.provider.label().to_owned(),
        capabilities: profile.declared(),
        transport: backend.label(),
        run_profile: config.run_profile.name.clone(),
        ..RunFacts::default()
    }
}

/// One conversation's opening: the system prompt, the tools, the first
/// messages, and what the loop estimates and stops by.
pub(crate) struct Conversation<'a> {
    pub(crate) harness: &'a crate::harness::HarnessProfile,
    pub(crate) system: &'a str,
    pub(crate) specs: &'a [ToolSpec],
    pub(crate) messages: Vec<Message>,
    /// The first prompt's size when the backend cannot count it.
    pub(crate) first_estimate: u64,
    /// The datasheets' tokens in the prompt, for the truncation warning.
    pub(crate) document_tokens: u64,
    /// The conversation stops once the tally reaches this many requests.
    pub(crate) max_requests: Option<u32>,
    /// Requests allowed past `max_requests`, one each time the answering
    /// call (`assist.step_result`), or any call, was refused, so the model
    /// reads the refusal and sends the call again corrected. Given to a
    /// step whose only call is its answer.
    pub(crate) retry_refused_answer: u32,
    /// How much each request reasons; none: the harness loop's level, else
    /// the connection's default.
    pub(crate) reasoning: Option<crate::model::reasoning::Reasoning>,
    /// Active workflow design phase (`X-Sparksmith-Phase`), when known.
    pub(crate) phase: Option<crate::model::DesignPhase>,
    /// Optional granular workflow step/phase key (e.g. `"schematic_and_erc"`)
    /// used by phase-aware escalation thresholds (`frontier_after_phase_turns`).
    pub(crate) phase_label: Option<&'a str>,
}

/// What drives conversations, shared by a workflow's model steps: the
/// run's model, budget and limits, its session through the verbs, and
/// what it has used so far.
pub(crate) struct Driver<'a, 'c> {
    pub(crate) config: &'a RunConfig,
    pub(crate) backend: &'a mut dyn ModelBackend,
    pub(crate) context: &'a mut ToolContext<'c>,
    pub(crate) tally: &'a mut Tally,
    pub(crate) facts: &'a mut RunFacts,
    /// When the run started: its time limit counts from here.
    pub(crate) started: Instant,
    pub(crate) events: &'a mut dyn FnMut(Event),
    pub(crate) cancel: &'a AtomicBool,
}

/// The tool loop of one conversation: requests until the finishing call is
/// accepted (`assist.step_result`), a cap is reached, it is cancelled or the backend
/// fails. Usage adds to the driver's tally and facts.
pub(crate) fn converse(
    driver: &mut Driver<'_, '_>,
    conversation: Conversation<'_>,
) -> (Stop, Option<Finished>) {
    converse_controlled(driver, conversation, None)
}

/// Like [`converse`], with cooperative Pause/Resume and mid-run user steering
/// checked between every inner tool round.
pub(crate) fn converse_controlled(
    driver: &mut Driver<'_, '_>,
    conversation: Conversation<'_>,
    control: Option<&LoopControl>,
) -> (Stop, Option<Finished>) {
    let config = driver.config;
    let profile = &config.profile;
    let budget = &config.budget;
    let Conversation {
        harness,
        system,
        specs,
        mut messages,
        first_estimate,
        document_tokens,
        max_requests,
        mut retry_refused_answer,
        reasoning,
        phase,
        phase_label,
    } = conversation;
    let reasoning = reasoning.or(harness.reasoning);
    let mut request_budget = Budget {
        max_requests,
        ..*budget
    };

    let started = driver.started;
    let cancel = driver.cancel;
    let events = &mut *driver.events;
    let backend = &mut *driver.backend;
    let mut finished: Option<Finished> = None;
    let effective_tb = harness
        .thinking_budget
        .map_or(profile.thinking_budget, |hb| {
            hb.merge_with(profile.thinking_budget)
        });
    let apply_sovereign_cap = profile.provider == crate::model::Provider::OpenAiCompatible
        || config.ai_mode == Some(crate::model::AiPrivacyMode::EuSovereign);
    let base_output_limit =
        effective_tb.effective_max_output(profile.output.per_request, apply_sovereign_cap);
    let mut limit = base_output_limit;
    let mut context_tokens = profile.capabilities.context_tokens;
    let mut nudges = 0;
    let mut cuts = 0;
    let mut last_prompt = 0u64;
    let mut appended = 0u64;
    let mut first = true;
    let fixed_chars = (system.len() + serde_json::to_string(specs).map_or(0, |t| t.len())) as u64;
    let mut kv_tracker = crate::kv_cache::KvCacheTracker::default();
    let mut prefix_guard = crate::kv_cache::PrefixStabilityGuard::default();
    let effective_phase_key = phase_label
        .or_else(|| phase.map(crate::model::DesignPhase::as_header))
        .unwrap_or("general_edit");
    let effective_escalation = config
        .escalation
        .clone()
        .or_else(|| harness.escalation.clone());
    let mut escalation_tracker = effective_escalation.map(|policy| {
        let mode = config
            .ai_mode
            .unwrap_or(crate::model::AiPrivacyMode::EuHybrid);
        let mut tracker = crate::escalation::PhaseEscalationTracker::new(mode, policy);
        tracker.enter_phase(effective_phase_key);
        tracker
    });
    let mut last_escalation_reason: Option<String> = None;
    let mut phase_turn: u32 = 0;
    // Refused calls by tool and exact input since the last call that
    // succeeded, to notice a model repeating one.
    let mut refused: HashMap<(String, String), u32> = HashMap::new();
    let mut repeated: Option<String> = None;
    // The last round's answering call was refused for its form.
    let mut answer_refused = false;
    // Ensure X-Sparksmith-Run-Id is always populated on every run step.
    let effective_run_id = config
        .harness
        .run_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(crate::model::new_harness_run_id);
    // Track 1-based inner LLM round-trip index (`X-Sparksmith-Turn`) across
    // rounds instead of resetting to 1 on every iteration.
    let mut step_turn = config.harness.turn.unwrap_or(0);
    let mut inspect_dedupe = crate::chat::InspectDedupe::default();
    let stop = loop {
        if let Some(ctrl) = control {
            if !ctrl.wait_if_paused(cancel) {
                break Stop::Cancelled;
            }
            let steers = ctrl.drain_steer();
            if !steers.is_empty() {
                let text = steers
                    .into_iter()
                    .map(|note| format!("[User steering mid-run]: {note}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                appended += text.len() as u64;
                match messages.last_mut() {
                    Some(last) if last.role == Role::User => {
                        last.content.push(Part::text(text));
                    }
                    _ => messages.push(Message {
                        role: Role::User,
                        content: vec![Part::text(text)],
                    }),
                }
            }
        }
        if answer_refused && retry_refused_answer > 0 {
            retry_refused_answer -= 1;
            request_budget.max_requests =
                request_budget.max_requests.map(|max| max.saturating_add(1));
        }
        answer_refused = false;
        let tally = &mut *driver.tally;
        let facts = &mut *driver.facts;
        let allowance = match (crate::request::Driver {
            backend,
            budget: &request_budget,
            started,
            tally,
            cancel,
            events,
        })
        .allowance()
        {
            Ok(allowance) => allowance,
            Err(stop) => break stop.into(),
        };
        if let (Some(left), Some(max)) = (allowance.output, budget.max_output_tokens)
            && left < u64::from(limit)
        {
            break Stop::Budget(format!("{max} output tokens"));
        }
        // Near the context's end, earlier tool replies give way to stubs
        // naming their calls, and if the prompt still exceeds 80% of the
        // window, the oldest complete rounds fold into `[Kept record]`.
        let mut condensed_now = false;
        if !first {
            let estimate_history = |h: &[Message]| -> u64 {
                crate::usage::estimated_tokens(
                    h.iter()
                        .map(|m| appended_chars(&m.content))
                        .fold(fixed_chars, u64::saturating_add),
                )
                .saturating_add(ESTIMATE_MARGIN)
            };
            let initial_est = estimate_history(&messages);
            let grown = last_prompt
                .saturating_add(crate::usage::estimated_tokens(appended))
                .saturating_add(ESTIMATE_MARGIN);
            let calibration = grown.saturating_sub(initial_est);
            let counted = |h: &[Message]| -> u64 {
                let cur = estimate_history(h);
                if cur == initial_est {
                    grown
                } else {
                    let scaled_cal = if initial_est > 0 {
                        ((u128::from(calibration) * u128::from(cur)) / u128::from(initial_est))
                            as u64
                    } else {
                        0
                    };
                    cur.saturating_add(scaled_cal)
                }
            };
            if let Some(condensed) = harness.history_strategy().condense(
                &mut messages,
                // Of the whole context: a run's history only grows, so its
                // prompt cache holds until the context truly fills.
                &crate::chat::Policy {
                    window_tokens: u64::MAX,
                    ..harness.policy()
                },
                context_tokens,
                &counted,
            ) {
                let after = crate::usage::estimated_tokens(
                    messages
                        .iter()
                        .map(|m| appended_chars(&m.content))
                        .fold(fixed_chars, u64::saturating_add),
                );
                events(Event::Condensed(crate::chat::Condensed {
                    after_tokens: after,
                    ..condensed
                }));
                inspect_dedupe.clear();
                last_prompt = after;
                appended = 0;
                condensed_now = true;
            }
        }
        step_turn = step_turn.saturating_add(1);
        phase_turn = phase_turn.saturating_add(1);
        let tier_label = escalation_tracker
            .as_ref()
            .map_or("default", |t| t.active_tier().as_str());
        if let Some(drift) = prefix_guard.check(
            profile.provider.label(),
            tier_label,
            step_turn,
            system,
            specs,
        ) {
            events(Event::Warning(drift.message.clone()));
            facts.warnings.push(drift.message);
        }
        let mut step_harness = config.harness.clone();
        step_harness.run_id = Some(effective_run_id.clone());
        step_harness.turn = Some(step_turn);
        step_harness.phase_turn = Some(phase_turn);
        if let Some(ref tracker) = escalation_tracker
            && tracker.active_tier() == crate::escalation::Tier::Frontier
            && tracker.mode() == crate::model::AiPrivacyMode::EuHybrid
        {
            step_harness.escalate_tier = Some("frontier".to_owned());
            step_harness.escalate_reason = last_escalation_reason.clone();
        }
        backend.set_harness_headers(step_harness);
        let mut request = ModelRequest {
            system,
            tools: specs,
            messages: &messages,
            max_output_tokens: limit,
            timeout: allowance.duration,
            reasoning,
            phase: phase.map(crate::model::DesignPhase::as_header),
            ai_mode: config.ai_mode.map(crate::model::AiPrivacyMode::as_header),
            hub_project: config.hub_project.as_deref(),
        };
        let prompt_tokens = if first {
            // Count exactly when the backend can; otherwise the estimate.
            match backend.count_prompt_tokens(&request) {
                Ok(Some(n)) => n,
                _ => first_estimate,
            }
        } else if condensed_now {
            last_prompt + ESTIMATE_MARGIN
        } else {
            last_prompt
                .saturating_add(crate::usage::estimated_tokens(appended))
                .saturating_add(ESTIMATE_MARGIN)
        };
        // The context holds prompt and output: never ask for more than fits.
        let room = context_tokens.saturating_sub(prompt_tokens);
        if room < MIN_OUTPUT_ROOM {
            break Stop::Budget(format!(
                "the conversation, about {prompt_tokens} tokens, leaves no room to answer in the {} tokens declared for {}",
                context_tokens, profile.model
            ));
        }
        request.fit_output(context_tokens, prompt_tokens);
        let requested = u64::from(request.max_output_tokens);
        let received = match (crate::request::Driver {
            backend,
            budget: &request_budget,
            started,
            tally,
            cancel,
            events,
        })
        .send(&request, prompt_tokens, true)
        {
            Ok(received) => received,
            Err(stop) => break stop.into(),
        };
        let n = received.n;
        let seconds = received.seconds;
        let reply = received.reply;
        first = false;
        facts.usage_estimated |= reply.usage_estimated;
        if let Some(ctx) = reply
            .relay_meta
            .as_ref()
            .and_then(|m| m.context_tokens)
            .filter(|n| crate::settings::CONTEXT_RANGE.contains(n))
        {
            context_tokens = ctx;
        }
        let server_compacted = reply
            .relay_meta
            .as_ref()
            .and_then(|m| m.compacted_tokens)
            .filter(|&n| n > 0);
        if server_compacted.is_none()
            && let Some(warning) = check_prompt(&reply, n, last_prompt, document_tokens)
        {
            events(Event::Warning(warning.clone()));
            facts.warnings.push(warning);
        }
        last_prompt = if let Some(compacted) = server_compacted {
            compacted
        } else if reply.usage.prompt() > 0 {
            reply.usage.prompt()
        } else {
            last_prompt
        };
        let stop_label = reply.stop.label();
        let was_cut = reply.stop == StopReason::CutOff;
        if let Some(diag) = kv_tracker.record_turn(
            profile.provider.label(),
            tier_label,
            n,
            &reply.usage,
            reply.usage_estimated,
        ) && (profile.capabilities.caching
            || diag.anomaly != crate::kv_cache::KvCacheAnomaly::ZeroCacheHitsStreak)
        {
            events(Event::Warning(diag.message.clone()));
            facts.warnings.push(diag.message);
        }
        let reply_usage = reply.usage;
        // One retry with room to finish after a cut-off, then back to the
        // normal limit.
        limit = if was_cut {
            effective_tb.effective_max_output(
                profile.output.after_cut.max(profile.output.per_request),
                apply_sovereign_cap,
            )
        } else {
            base_output_limit
        };
        facts.request_log.push(RequestFacts {
            n,
            stop_reason: stop_label.clone(),
            input_tokens: reply.usage.input_tokens,
            cache_write_tokens: reply.usage.cache_write_tokens,
            cache_read_tokens: reply.usage.cache_read_tokens,
            output_tokens: reply.usage.output_tokens,
            reasoning_tokens: reply.usage.reasoning_tokens,
            seconds,
            tools: Vec::new(),
        });
        if let Some(stop) = received.terminal {
            if matches!(reply.stop, StopReason::Silent { .. }) {
                // What had arrived stays shown.
                for part in &reply.content {
                    if let Part::Text { text, .. } = part {
                        events(Event::Text(text.clone()));
                    }
                }
            }
            break stop.into();
        }
        if reply.stop == StopReason::Stopped {
            // Stopped between chunks: the incomplete reply is never used.
            break Stop::Cancelled;
        }
        for part in &reply.content {
            if let Part::Text { text, .. } = part {
                events(Event::Text(text.clone()));
            }
        }
        if let StopReason::Refusal { category } = &reply.stop {
            break Stop::Refused(category.clone());
        }
        // The history is append-only: the reply goes back as it came.
        appended = appended_chars(&reply.content);
        let content = reply.content;
        let calls: Vec<(String, String, Value, Option<String>)> = content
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
            role: Role::Assistant,
            content,
        });
        cuts = if was_cut { cuts + 1 } else { 0 };
        if cuts >= MAX_CUTS_IN_A_ROW {
            break Stop::CutOff(format!(
                "{cuts} replies in a row stopped at the output limit (last {} tokens) before finishing; a cut-off reply is never used as an answer. Raise the model's output limit",
                requested
            ));
        }
        if calls.is_empty() {
            if let Some(ref mut tracker) = escalation_tracker
                && let Some(ev) = tracker.record_turn(&crate::escalation::TurnObservation {
                    usage: reply_usage,
                    seconds,
                    was_cut_off: was_cut,
                    had_tool_calls: false,
                    had_tool_error: false,
                })
            {
                last_escalation_reason = Some(ev.reason.code().to_owned());
                let msg = format!(
                    "Hybrid escalation -> frontier ({}): {}",
                    ev.phase,
                    ev.reason.describe()
                );
                events(Event::Warning(msg.clone()));
                facts.warnings.push(msg);
            }
            // A step whose only call is its answer, answered in text (the
            // answer written out instead of called): one more request, told
            // to make the call.
            let answered_in_text = !was_cut && retry_refused_answer > 0;
            answer_refused |= answered_in_text;
            if was_cut || nudges < MAX_NUDGES || answered_in_text {
                nudges += 1;
                let text = if was_cut {
                    "Your reply was cut off at the output limit. Continue with smaller steps (pin rows in chunks of at most 40 with assist.pinout_edit)."
                } else {
                    if answered_in_text {
                        "An answer written as text is not read: send it by calling query assist.step_result with {\"step\": …, \"result\": …}."
                    } else {
                        "Continue with the tools; finish with query assist.step_result."
                    }
                };
                appended += text.len() as u64;
                messages.push(Message {
                    role: Role::User,
                    content: vec![Part::text(text)],
                });
                continue;
            }
            break Stop::Ended;
        }
        let mut results = Vec::new();
        let mut turn_had_tool_error = false;
        let mut left = calls.len();
        for (call, (id, name, mut input, malformed)) in (0u32..).zip(calls) {
            left -= 1;
            let logged = facts.request_log.last_mut();
            let row = |state| Event::Call {
                request: n,
                call,
                name: name.clone(),
                state,
            };
            if cancel.load(Ordering::Relaxed) {
                // Stopped between two calls: the rest never run.
                events(row(CallState::NotRun {
                    why: "stopped".into(),
                }));
                results.push(result(
                    id,
                    "Not run: the person stopped the run.",
                    true,
                    Vec::new(),
                ));
                continue;
            }
            if was_cut {
                // The call's input may be incomplete: never run it.
                if let Some(r) = logged {
                    r.tools.push(format!("{name}!"));
                }
                events(row(CallState::NotRun {
                    why: "cut off at the output limit".into(),
                }));
                results.push(result(
                    id,
                    "Cut off at the output limit before this call was complete; send it again in smaller pieces (pin rows in chunks of at most 40 with assist.pinout_edit; assist.pinout_preview and assist.pinout_apply take no document).",
                    true,
                    Vec::new(),
                ));
                continue;
            }
            harness.surface_view.apply(&name, &mut input);
            let answering = name == verbs::QUERY && input["name"] == "assist.step_result";

            events(row(CallState::Running {
                input: input.clone(),
            }));
            // What the server counted, and what came since: this round's
            // replies and, for the calls after this one, their notes.
            let used = last_prompt
                .saturating_add(crate::usage::estimated_tokens(
                    appended.saturating_add(appended_chars(&results)),
                ))
                .saturating_add(ESTIMATE_MARGIN)
                .saturating_add(crate::chat::Policy::notes_tokens(left));
            let reply_chars = harness.policy().reply_limit(context_tokens, used);
            let (label, outcome) = if malformed.is_none()
                && name == crate::subagent::SPAWN_AGENTS_TOOL
                && let Some(runtime) = &config.subagents
            {
                let mut parent_harness = config.harness.clone();
                parent_harness.run_id = Some(effective_run_id.clone());
                let parent = crate::subagent::ParentContext {
                    profile: config.profile.clone(),
                    harness: parent_harness,
                    phase,
                    ai_mode: config.ai_mode,
                    hub_project: config.hub_project.clone(),
                    max_turns_override: None,
                    budget: request_budget,
                    spent_requests: tally.requests,
                    spent_usage: tally.usage,
                    started: Some(started),
                };
                let out = crate::subagent::execute_spawn_agents_accounted(
                    &input,
                    &parent,
                    runtime.as_ref(),
                    events,
                    cancel,
                );
                if out.requests > 0 || out.usage != crate::usage::Usage::default() {
                    tally.requests = tally.requests.saturating_add(out.requests);
                    tally.usage.add(&out.usage);
                    tally.usage_estimated |= out.usage_estimated;
                    facts.usage_estimated |= out.usage_estimated;
                    events(Event::Usage(crate::request::meter(
                        tally,
                        &request_budget,
                        started,
                    )));
                }
                let answer = out.envelope;
                let ok = answer["ok"] == true;
                let mut body = if ok {
                    answer["result"].clone()
                } else {
                    answer["error"].clone()
                };
                integers_as_text(&mut body);
                let text = harness
                    .reply_strategy()
                    .render(&name, &input, body, reply_chars);
                (
                    name.clone(),
                    ToolOutcome::Reply {
                        text,
                        error: !ok,
                        step: None,
                        images: Vec::new(),
                    },
                )
            } else if malformed.is_none()
                && name == crate::subagent::APPLY_CANDIDATE_TOOL
                && let Some(runtime) = &config.subagents
            {
                let answer = crate::subagent::execute_apply_candidate_on_desk(
                    &input,
                    runtime.as_ref(),
                    driver.context.desk,
                    &driver.context.grant,
                    driver.context.turn.as_deref(),
                );
                let ok = answer["ok"] == true;
                inspect_dedupe.observe(&name, &input, ok, &answer["result"], None, None);
                let step = (ok && answer["result"]["applied"] == true).then(|| {
                    let after = answer["result"]["after_revision"].as_u64().unwrap_or(0);
                    let label_text = answer["result"]["label"]
                        .as_str()
                        .unwrap_or("apply_candidate");
                    format!("{name}: revision {after} ({label_text})")
                });
                let mut body = if ok {
                    answer["result"].clone()
                } else {
                    answer["error"].clone()
                };
                integers_as_text(&mut body);
                let text = harness
                    .reply_strategy()
                    .render(&name, &input, body, reply_chars);
                (
                    name.clone(),
                    ToolOutcome::Reply {
                        text,
                        error: !ok,
                        step,
                        images: Vec::new(),
                    },
                )
            } else {
                dispatch_tool_call(
                    driver.context,
                    &name,
                    &input,
                    malformed.as_deref(),
                    harness,
                    reply_chars,
                    &mut inspect_dedupe,
                    phase,
                    phase_label,
                )
            };
            if let Some(r) = logged {
                let failed = matches!(outcome, ToolOutcome::Reply { error: true, .. });
                r.tools.push(if failed {
                    format!("{label}!")
                } else {
                    label.clone()
                });
            }
            match outcome {
                ToolOutcome::Step(answer) => {
                    let text = "Answer accepted.";
                    events(row(CallState::Done {
                        reply: text.into(),
                        step: None,
                    }));
                    finished = Some(Finished::Step(answer));
                    results.push(result(id, text, false, Vec::new()));
                }
                ToolOutcome::Reply {
                    mut text,
                    error,
                    step,
                    images,
                } => {
                    // In a step whose only call is the answer, any refused
                    // call (a malformed one, an entry it may not call) is
                    // a botched answer too.
                    answer_refused |= answering || error;
                    if error {
                        turn_had_tool_error = true;
                    }
                    if !error {
                        // Something may have changed (a preview refused, the
                        // document edited, the same preview fine): only
                        // refusals with nothing succeeding between count.
                        refused.clear();
                    } else {
                        let seen = refused
                            .entry((label.clone(), input.to_string()))
                            .or_insert(0);
                        *seen += 1;
                        if *seen > 1 {
                            text.push_str(&format!(
                                "\n\nThis exact call, with the same input, was refused {seen} times. Sending it again will not change the answer: change what the refusal names, or take another step."
                            ));
                        }
                        if *seen >= harness.recover.repeat_limit && repeated.is_none() {
                            repeated = Some(format!(
                                "the model sent the same refused {label} call {seen} times"
                            ));
                        }
                    }
                    if let Some(step) = &step {
                        facts.steps.push(step.clone());
                    }
                    events(row(if error {
                        CallState::Refused {
                            reply: text.clone(),
                        }
                    } else {
                        CallState::Done {
                            reply: text.clone(),
                            step,
                        }
                    }));
                    results.push(result(id, &text, error, images));
                }
            }
        }
        if let Some(ref mut tracker) = escalation_tracker
            && let Some(ev) = tracker.record_turn(&crate::escalation::TurnObservation {
                usage: reply_usage,
                seconds,
                was_cut_off: was_cut,
                had_tool_calls: true,
                had_tool_error: turn_had_tool_error,
            })
        {
            last_escalation_reason = Some(ev.reason.code().to_owned());
            let msg = format!(
                "Hybrid escalation -> frontier ({}): {}",
                ev.phase,
                ev.reason.describe()
            );
            events(Event::Warning(msg.clone()));
            facts.warnings.push(msg);
        }
        appended = appended.saturating_add(appended_chars(&results));
        messages.push(Message {
            role: Role::User,
            content: results,
        });
        if finished.is_some() {
            break Stop::Answered;
        }
        if let Some(why) = repeated.take() {
            break Stop::Repeated(why);
        }
    };
    let kv_summary = kv_tracker.summary();
    if kv_summary.total_prompt_tokens > 0 {
        driver.facts.kv_cache = Some(kv_summary);
    }
    if let Some(tracker) = escalation_tracker {
        let acc = tracker.accounting();
        if acc.total_requests() > 0 {
            match &mut driver.facts.tier_accounting {
                Some(existing) => {
                    existing.sovereign.requests = existing
                        .sovereign
                        .requests
                        .saturating_add(acc.sovereign.requests);
                    existing.sovereign.usage.add(&acc.sovereign.usage);
                    existing.sovereign.seconds += acc.sovereign.seconds;
                    existing.frontier.requests = existing
                        .frontier
                        .requests
                        .saturating_add(acc.frontier.requests);
                    existing.frontier.usage.add(&acc.frontier.usage);
                    existing.frontier.seconds += acc.frontier.seconds;
                    for (k, &v) in &acc.turns_by_phase {
                        *existing.turns_by_phase.entry(k.clone()).or_insert(0) += v;
                    }
                    for (k, &v) in &acc.sovereign_turns_by_phase {
                        *existing
                            .sovereign_turns_by_phase
                            .entry(k.clone())
                            .or_insert(0) += v;
                    }
                    for (k, &v) in &acc.frontier_turns_by_phase {
                        *existing
                            .frontier_turns_by_phase
                            .entry(k.clone())
                            .or_insert(0) += v;
                    }
                    existing.escalations.extend(acc.escalations.iter().cloned());
                }
                None => driver.facts.tier_accounting = Some(acc.clone()),
            }
        }
    }
    (stop, finished)
}

fn result(id: String, text: &str, error: bool, images: Vec<Image>) -> Part {
    Part::ToolResult {
        call_id: id,
        text: text.to_owned(),
        error,
        images,
    }
}

/// A warning when the server's prompt count shows it may have dropped part
/// of the conversation: the history only grows, and some servers silently
/// truncate a prompt that exceeds the context they gave the model.
fn check_prompt(
    reply: &crate::model::ModelReply,
    n: u32,
    last_prompt: u64,
    document_tokens: u64,
) -> Option<String> {
    if reply.usage_estimated {
        return None;
    }
    let prompt = reply.usage.prompt();
    let shrank = n > 1 && prompt.saturating_add(prompt / 10) < last_prompt;
    let far_below = n == 1 && prompt.saturating_mul(2) < document_tokens;
    (shrank || far_below).then(|| {
        format!(
            "Request {n}: the server counted {prompt} prompt tokens, less than this conversation holds (last request {last_prompt}, datasheets about {document_tokens}). It may have dropped part of it to fit its context, and a result from a truncated prompt can't be trusted. Check the context size the server gives this model."
        )
    })
}

#[cfg(test)]
mod control_tests {
    use super::*;

    #[test]
    fn loop_control_pause_resume_cancel_and_steer_delivery() {
        let (handle, worker) = loop_control();
        let cancel = Arc::new(AtomicBool::new(false));
        assert!(!handle.is_paused());
        assert!(worker.wait_if_paused(&cancel));

        // Pause blocks worker until resumed or steered.
        handle.set_paused(true);
        assert!(handle.is_paused());
        let handle_bg = handle.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(35));
            handle_bg.steer("  move J1 to west edge  ".into());
        });
        assert!(worker.wait_if_paused(&cancel));
        assert!(!handle.is_paused());
        assert_eq!(
            worker.drain_steer(),
            vec!["move J1 to west edge".to_owned()]
        );
        assert!(worker.drain_steer().is_empty());

        // Cancel wakes paused worker immediately and returns false.
        handle.set_paused(true);
        let cancel_bg = Arc::clone(&cancel);
        let handle_cancel = handle.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(35));
            cancel_bg.store(true, Ordering::Relaxed);
            handle_cancel.wake_for_cancel();
        });
        assert!(!worker.wait_if_paused(&cancel));
    }

    #[test]
    fn converse_updates_effective_context_and_compacted_prompt_from_relay_headers()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use crate::model::{ModelReply, RelayTelemetry};
        use crate::usage::Usage;
        use std::collections::VecDeque;

        struct RelayHeaderBackend {
            replies: VecDeque<ModelReply>,
            seen_max_output: Vec<u32>,
        }
        impl ModelBackend for RelayHeaderBackend {
            fn label(&self) -> String {
                "relay-test".into()
            }
            fn send(&mut self, request: &ModelRequest<'_>) -> Result<ModelReply> {
                self.seen_max_output.push(request.max_output_tokens);
                self.replies
                    .pop_front()
                    .ok_or_else(|| Error::Protocol("no more replies".into()))
            }
            fn count_prompt_tokens(&mut self, _: &ModelRequest<'_>) -> Result<Option<u64>> {
                Ok(None)
            }
        }

        let shipped = crate::profile::AssistLibrary::load(
            &sparksmith_io::shipped::ShippedLibrary::locate()?,
        )?;
        // Start with a tight 32k context window; reply 1 advertises a 200k relay
        // context and a server-compacted prompt count of 12_000 (down from 26_000).
        let mut profile = ModelProfile::sparksmith_account("");
        profile.capabilities.context_tokens = 32_768;
        let config = RunConfig::new(&shipped, profile, None, None)?;
        let harness = config.harness_for(None, None)?;
        let system = system_prompt(&config)?;
        let specs = tool_specs(&config.run_profile);

        let r1 = ModelReply {
            model: "auto".into(),
            content: vec![Part::ToolCall {
                id: "t1".into(),
                name: "query".into(),
                input: json!({"name": "project.issues", "params": {"scope": {"kind": "all"}}}),
                malformed: None,
                replay: None,
            }],
            stop: StopReason::ToolCalls,
            usage: Usage {
                input_tokens: 26_000,
                output_tokens: 40,
                ..Usage::default()
            },
            usage_estimated: false,
            relay_meta: Some(RelayTelemetry {
                mode: Some("eu-hybrid".into()),
                phase: Some("routing".into()),
                context_tokens: Some(200_000),
                compacted_tokens: Some(12_000),
            }),
        };
        let r2 = ModelReply {
            model: "auto".into(),
            content: vec![Part::text("Done.")],
            stop: StopReason::EndTurn,
            usage: Usage {
                input_tokens: 13_000,
                output_tokens: 10,
                ..Usage::default()
            },
            usage_estimated: false,
            relay_meta: Some(RelayTelemetry {
                mode: Some("eu-hybrid".into()),
                phase: Some("routing".into()),
                context_tokens: Some(200_000),
                compacted_tokens: Some(13_000),
            }),
        };

        let mut backend = RelayHeaderBackend {
            replies: VecDeque::from([r1, r2]),
            seen_max_output: Vec::new(),
        };
        let mut session = sparksmith_automation::Session::default();
        let mut context = ToolContext {
            desk: &mut session,
            grant: Grant::default(),
            turn: None,
            facts: Vec::new(),
            pages: None,
        };
        let mut tally = Tally::default();
        let mut facts = run_facts(&config, &backend);
        let cancel = AtomicBool::new(false);
        let mut warnings = Vec::new();
        let mut on_event = |ev: Event| {
            if let Event::Warning(w) = ev {
                warnings.push(w);
            }
        };
        let mut driver = Driver {
            config: &config,
            backend: &mut backend,
            context: &mut context,
            tally: &mut tally,
            facts: &mut facts,
            started: Instant::now(),
            events: &mut on_event,
            cancel: &cancel,
        };
        let conv = Conversation {
            harness: &harness,
            system: &system,
            specs: &specs,
            messages: vec![Message {
                role: Role::User,
                content: vec![Part::text("Inspect issues.")],
            }],
            first_estimate: 26_000,
            document_tokens: 0,
            max_requests: Some(2),
            retry_refused_answer: 0,
            reasoning: None,
            phase: Some(crate::model::DesignPhase::Routing),
            phase_label: Some("routing"),
        };
        let (stop, _) = converse(&mut driver, conv);
        assert!(
            !format!("{stop:?}").contains("leaves no room"),
            "dynamic 200k context must prevent premature context-window abort: {stop:?}"
        );
        assert!(
            warnings.is_empty(),
            "server-compacted reply must not trigger false truncation warnings: {warnings:?}"
        );
        // On turn 1 (32_768 - 26_000 = 6_768), max_output was clamped to 6_768;
        // on turn 2 after X-Sparksmith-Context-Tokens: 200000, full per_request (16_384) fits!
        assert_eq!(backend.seen_max_output.len(), 2);
        assert_eq!(backend.seen_max_output[0], 6_768);
        assert_eq!(backend.seen_max_output[1], 16_384);
        Ok(())
    }

    #[test]
    fn converse_tracks_phase_escalation_headers_and_kv_zero_cache_warnings()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use crate::escalation::EscalationPolicy;
        use crate::model::{AiPrivacyMode, HarnessHeaders, ModelReply};
        use crate::usage::Usage;
        use std::collections::VecDeque;

        struct SpyBackend {
            replies: VecDeque<ModelReply>,
            seen_headers: Vec<HarnessHeaders>,
            current: HarnessHeaders,
        }
        impl ModelBackend for SpyBackend {
            fn label(&self) -> String {
                "spy".into()
            }
            fn set_harness_headers(&mut self, headers: HarnessHeaders) {
                self.current = headers;
            }
            fn send(&mut self, _: &ModelRequest<'_>) -> Result<ModelReply> {
                self.seen_headers.push(self.current.clone());
                self.replies
                    .pop_front()
                    .ok_or_else(|| Error::Protocol("no more replies".into()))
            }
            fn count_prompt_tokens(&mut self, _: &ModelRequest<'_>) -> Result<Option<u64>> {
                Ok(None)
            }
        }

        let shipped = crate::profile::AssistLibrary::load(
            &sparksmith_io::shipped::ShippedLibrary::locate()?,
        )?;
        let profile = ModelProfile::sparksmith_account("");
        let mut config = RunConfig::new(&shipped, profile, None, None)?;
        config.ai_mode = Some(AiPrivacyMode::EuHybrid);
        let mut policy = EscalationPolicy::default();
        policy
            .frontier_after_phase_turns
            .insert("schematic_and_erc".into(), 4);
        config.escalation = Some(policy);

        let tool_reply = |id: &str| ModelReply {
            model: "auto".into(),
            content: vec![Part::ToolCall {
                id: id.into(),
                name: "query".into(),
                input: json!({"name": "project.issues", "params": {"scope": {"kind": "all"}}}),
                malformed: None,
                replay: None,
            }],
            stop: StopReason::ToolCalls,
            usage: Usage {
                input_tokens: 2_000,
                output_tokens: 60,
                cache_write_tokens: 0,
                cache_read_tokens: 0,
                reasoning_tokens: 0,
            },
            usage_estimated: false,
            relay_meta: None,
        };
        let end_reply = ModelReply {
            model: "auto".into(),
            content: vec![Part::text("Done.")],
            stop: StopReason::EndTurn,
            usage: Usage {
                input_tokens: 2_200,
                output_tokens: 20,
                cache_write_tokens: 0,
                cache_read_tokens: 0,
                reasoning_tokens: 0,
            },
            usage_estimated: false,
            relay_meta: None,
        };

        let mut backend = SpyBackend {
            replies: VecDeque::from([
                tool_reply("c1"),
                tool_reply("c2"),
                tool_reply("c3"),
                tool_reply("c4"),
                end_reply,
            ]),
            seen_headers: Vec::new(),
            current: HarnessHeaders::default(),
        };
        let harness = config.harness_for(None, None)?;
        let system = system_prompt(&config)?;
        let specs = tool_specs(&config.run_profile);
        let mut session = sparksmith_automation::Session::default();
        let mut context = ToolContext {
            desk: &mut session,
            grant: Grant::default(),
            turn: None,
            facts: Vec::new(),
            pages: None,
        };
        let mut tally = Tally::default();
        let mut facts = run_facts(&config, &backend);
        let cancel = AtomicBool::new(false);
        let mut warnings = Vec::new();
        let mut on_event = |ev: Event| {
            if let Event::Warning(w) = ev {
                warnings.push(w);
            }
        };
        let mut driver = Driver {
            config: &config,
            backend: &mut backend,
            context: &mut context,
            tally: &mut tally,
            facts: &mut facts,
            started: Instant::now(),
            events: &mut on_event,
            cancel: &cancel,
        };
        let conv = Conversation {
            harness: &harness,
            system: &system,
            specs: &specs,
            messages: vec![Message {
                role: Role::User,
                content: vec![Part::text("Build schematic")],
            }],
            first_estimate: 2_000,
            document_tokens: 0,
            max_requests: Some(5),
            retry_refused_answer: 0,
            reasoning: None,
            phase: Some(crate::model::DesignPhase::Schematic),
            phase_label: Some("schematic_and_erc"),
        };
        let _ = converse(&mut driver, conv);

        // Turns 1..=4 ran sovereign (turn 4 hits both 3rd consecutive multi-turn 0-cache warning
        // AND the phase turn limit of 4); Turn 5 escalated to frontier!
        assert_eq!(backend.seen_headers.len(), 5);
        assert_eq!(backend.seen_headers[0].phase_turn, Some(1));
        assert_eq!(backend.seen_headers[0].escalate_tier, None);
        assert_eq!(backend.seen_headers[3].phase_turn, Some(4));
        assert_eq!(backend.seen_headers[3].escalate_tier, None);
        assert_eq!(backend.seen_headers[4].phase_turn, Some(5));
        assert_eq!(
            backend.seen_headers[4].escalate_tier.as_deref(),
            Some("frontier")
        );
        assert_eq!(
            backend.seen_headers[4].escalate_reason.as_deref(),
            Some("phase_turn_limit")
        );

        let acc = facts
            .tier_accounting
            .as_ref()
            .ok_or("expected tier_accounting")?;
        assert_eq!(acc.sovereign.requests, 4);
        assert_eq!(acc.frontier.requests, 1);
        assert_eq!(acc.escalations.len(), 1);
        assert!(
            warnings.iter().any(|w| w.contains("Hybrid escalation")),
            "expected escalation warning: {warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("KV-cache warning")),
            "expected zero-cache-hits KV warning on caching-enabled profile: {warnings:?}"
        );
        assert!(
            facts.kv_cache.is_some(),
            "expected kv_cache summary on RunFacts"
        );
        Ok(())
    }

    #[test]
    fn run_mode_context_distinguishes_guided_and_full_auto_stage_one() -> Result<()> {
        let shipped = AssistLibrary::locate()?;
        let mut config = RunConfig::shipped_default(&shipped)?;
        assert!(!config.is_guided());
        config.harness.autonomy = Some("guided".to_owned());
        assert!(config.is_guided());
        config.harness.autonomy = Some("autonomous".to_owned());
        assert!(!config.is_guided());

        let guided_s1 = run_mode_context(true, true);
        assert!(guided_s1.contains("Run mode: Guided"));
        assert!(guided_s1.contains("show assist.ask"));
        assert!(guided_s1.contains("specs"));
        assert!(guided_s1.contains("pros"));
        assert!(guided_s1.contains("cons"));

        let auto_s1 = run_mode_context(false, true);
        assert!(auto_s1.contains("Run mode: Full auto"));
        assert!(auto_s1.contains("without pausing"));

        assert_eq!(run_mode_context(true, false), "Run mode: Guided");
        assert_eq!(run_mode_context(false, false), "Run mode: Full auto");
        Ok(())
    }

    fn placed_six_part_session()
    -> std::result::Result<sparksmith_automation::Session, Box<dyn std::error::Error>> {
        let mut engine = sparksmith_core::Engine::demo()?;
        let base = engine
            .project()
            .instances
            .first()
            .ok_or("demo missing base instance")?
            .clone();
        let comp = base.component;
        let repr = base.representation;
        let phys = base.physical;
        let mut x = 5.0;
        while engine.project().placements.len() < 6 {
            let rev = engine.revision();
            let outcome = engine.apply(
                rev,
                sparksmith_core::Operation::Instance(
                    sparksmith_core::commands::InstanceCommand::Place(
                        sparksmith_core::instances::NewInstance {
                            sheet: None,
                            component: comp,
                            designator: None,
                            properties: Vec::new(),
                            representation: Some(repr),
                            unit: Some(sparksmith_core::ids::UnitId(1)),
                            position: Some(sparksmith_core::units::PointNm::from_mm_f64_rounded(
                                [x, -10.0],
                            )?),
                            physical: phys,
                        },
                    ),
                ),
            )?;
            if let sparksmith_core::commands::Outcome::InstancePlaced { instance, .. } = outcome {
                let rev2 = engine.revision();
                engine.apply(
                    rev2,
                    sparksmith_core::Operation::Layout(
                        sparksmith_core::layout::LayoutCommand::Place {
                            instance,
                            position: [x, 12.0],
                            rotation_deg: 0.0,
                            layer: sparksmith_core::model::Layer::Top,
                        },
                    ),
                )?;
            }
            x += 8.0;
        }
        Ok(sparksmith_automation::Session::new(engine))
    }

    #[test]
    fn routing_phase_destructive_script_is_refused_and_rolled_back()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let shipped = crate::profile::AssistLibrary::load(
            &sparksmith_io::shipped::ShippedLibrary::locate()?,
        )?;
        let config = RunConfig::shipped_default(&shipped)?;
        let harness = config.harness_for(None, None)?;

        let mut session = placed_six_part_session()?;
        let before_placements = session.engine().project().placements.clone();
        assert_eq!(before_placements.len(), 6);

        // Open a workflow-style turn first so we verify rollback ONLY undoes
        // the destructive script and NEVER earlier workflow stages.
        let turn_reply = session.dispatch(json!({
            "command": "project.turn_begin",
            "params": {"label": "Build board"}
        }));
        assert_eq!(turn_reply["ok"], true, "{turn_reply}");
        let turn_id = turn_reply["result"]["turn"]
            .as_str()
            .ok_or("missing turn id")?
            .to_owned();

        // Build serialized Remove changes for 4 of 6 placed components (66.7% > 50%).
        let changes: Vec<Value> = before_placements
            .iter()
            .take(4)
            .map(|p| {
                serde_json::to_value(sparksmith_core::updates::Change::Instance {
                    edit: sparksmith_core::updates::InstanceChange::Remove {
                        instance: p.instance,
                    },
                })
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let destructive_script = json!({
            "input": { "changes": changes },
            "code": r#"
                for (const change of input.changes) {
                    api.apply([{
                        op: "project.apply_update",
                        params: {
                            change,
                            remove_conflicting_tracks: true
                        }
                    }]);
                }
                return { removed: input.changes.length };
            "#
        });

        let mut context = ToolContext {
            desk: &mut session,
            grant: Grant::new(sparksmith_automation::Mode::AutoAllowEdits, []),
            turn: Some(turn_id),
            facts: Vec::new(),
            pages: None,
        };
        let mut dedupe = crate::chat::InspectDedupe::default();
        let (_, outcome) = dispatch_tool_call(
            &mut context,
            verbs::SCRIPT,
            &destructive_script,
            None,
            &harness,
            16_384,
            &mut dedupe,
            Some(DesignPhase::Routing),
            Some("autoroute_repair"),
        );

        match outcome {
            ToolOutcome::Reply { text, error, .. } => {
                assert!(error, "destructive routing script must be refused: {text}");
                assert!(
                    text.contains(
                        "Refused destructive routing-repair script: unplaced 4 of 6 placed components (>50%). Keep existing placements and adjust only local obstacles or routing parameters."
                    ),
                    "unexpected refusal message: {text}"
                );
            }
            other => return Err(format!("expected refusal reply, got {other:?}").into()),
        }
        assert_eq!(
            session.engine().project().placements,
            before_placements,
            "all 6 placements must be completely rolled back and intact"
        );
        Ok(())
    }

    #[test]
    fn routing_phase_local_nudge_and_small_removal_are_permitted()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let shipped = crate::profile::AssistLibrary::load(
            &sparksmith_io::shipped::ShippedLibrary::locate()?,
        )?;
        let config = RunConfig::shipped_default(&shipped)?;
        let harness = config.harness_for(None, None)?;

        let mut session = placed_six_part_session()?;
        let first = session.engine().project().placements[0].clone();
        let first_pos = first.position.to_mm_f64();
        let new_pos = [first_pos[0] + 1.0, first_pos[1]];

        let nudge_script = json!({
            "input": { "instance": first.instance, "position": new_pos },
            "code": r#"
                return api.apply([{
                    op: "layout.move_parts",
                    params: {
                        moves: [{
                            instance: input.instance,
                            position: input.position,
                            rotation_deg: 0,
                            layer: "top"
                        }]
                    }
                }]);
            "#
        });

        let mut context = ToolContext {
            desk: &mut session,
            grant: Grant::new(sparksmith_automation::Mode::AutoAllowEdits, []),
            turn: None,
            facts: Vec::new(),
            pages: None,
        };
        let mut dedupe = crate::chat::InspectDedupe::default();
        let (_, outcome) = dispatch_tool_call(
            &mut context,
            verbs::SCRIPT,
            &nudge_script,
            None,
            &harness,
            16_384,
            &mut dedupe,
            Some(DesignPhase::Routing),
            Some("autoroute_repair"),
        );
        match outcome {
            ToolOutcome::Reply { text, error, .. } => {
                assert!(!error, "local move must succeed in routing phase: {text}");
            }
            other => return Err(format!("unexpected outcome: {other:?}").into()),
        }
        assert_eq!(session.engine().project().placements.len(), 6);
        let moved = session
            .engine()
            .project()
            .placement_of(first.instance)
            .ok_or("moved instance missing")?;
        assert!((moved.position.to_mm_f64()[0] - new_pos[0]).abs() < 1e-3);

        // Removing 1 of 6 placed components (16.7% <= 50%) is also allowed.
        let remove_one = serde_json::to_value(sparksmith_core::updates::Change::Instance {
            edit: sparksmith_core::updates::InstanceChange::Remove {
                instance: first.instance,
            },
        })?;
        let small_remove_script = json!({
            "input": { "change": remove_one },
            "code": r#"
                return api.apply([{
                    op: "project.apply_update",
                    params: {
                        change: input.change,
                        remove_conflicting_tracks: true
                    }
                }]);
            "#
        });
        let mut context = ToolContext {
            desk: &mut session,
            grant: Grant::new(sparksmith_automation::Mode::AutoAllowEdits, []),
            turn: None,
            facts: Vec::new(),
            pages: None,
        };
        let (_, outcome2) = dispatch_tool_call(
            &mut context,
            verbs::SCRIPT,
            &small_remove_script,
            None,
            &harness,
            16_384,
            &mut dedupe,
            Some(DesignPhase::Routing),
            Some("autoroute_repair"),
        );
        match outcome2 {
            ToolOutcome::Reply { text, error, .. } => {
                assert!(!error, "removing 1/6 (<=50%) must be allowed: {text}");
            }
            other => return Err(format!("unexpected outcome: {other:?}").into()),
        }
        assert_eq!(session.engine().project().placements.len(), 5);
        Ok(())
    }

    #[test]
    fn non_routing_phases_allow_full_replacement_scripts()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let shipped = crate::profile::AssistLibrary::load(
            &sparksmith_io::shipped::ShippedLibrary::locate()?,
        )?;
        let config = RunConfig::shipped_default(&shipped)?;
        let harness = config.harness_for(None, None)?;

        for &(phase, label) in &[
            (DesignPhase::Placement, "placement_picker"),
            (DesignPhase::Floorplan, "floorplan_anchor_lock"),
        ] {
            let mut session = placed_six_part_session()?;
            let before_placements = session.engine().project().placements.clone();
            assert_eq!(before_placements.len(), 6);
            let changes: Vec<Value> = before_placements
                .iter()
                .take(4)
                .map(|p| {
                    serde_json::to_value(sparksmith_core::updates::Change::Instance {
                        edit: sparksmith_core::updates::InstanceChange::Remove {
                            instance: p.instance,
                        },
                    })
                })
                .collect::<std::result::Result<Vec<_>, _>>()?;

            let full_wipe_script = json!({
                "input": { "changes": changes },
                "code": r#"
                    for (const change of input.changes) {
                        api.apply([{
                            op: "project.apply_update",
                            params: {
                                change,
                                remove_conflicting_tracks: true
                            }
                        }]);
                    }
                    return { removed: input.changes.length };
                "#
            });

            let mut context = ToolContext {
                desk: &mut session,
                grant: Grant::new(sparksmith_automation::Mode::AutoAllowEdits, []),
                turn: None,
                facts: Vec::new(),
                pages: None,
            };
            let mut dedupe = crate::chat::InspectDedupe::default();
            let (_, outcome) = dispatch_tool_call(
                &mut context,
                verbs::SCRIPT,
                &full_wipe_script,
                None,
                &harness,
                16_384,
                &mut dedupe,
                Some(phase),
                Some(label),
            );
            match outcome {
                ToolOutcome::Reply { text, error, .. } => {
                    assert!(
                        !error,
                        "phase {phase:?} must allow full replacement scripts: {text}"
                    );
                }
                other => return Err(format!("unexpected outcome: {other:?}").into()),
            }
            assert_eq!(
                session.engine().project().placements.len(),
                2,
                "phase {phase:?} must commit removal without rollback"
            );
        }
        Ok(())
    }
}
