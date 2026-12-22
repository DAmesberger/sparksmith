//! The chat's loop (`docs/assistant-panel.md` §1, §7): one message of the
//! person is one turn of the model with the six verbs, on any backend,
//! until the model answers without a tool call, the person stops it, a
//! limit is reached or the backend fails.
//!
//! The loop knows no session: every tool call goes to the host's [`Tools`],
//! which runs it through the front door as the built-in agent (the desktop
//! app runs it on the window's engine, in the turn the message opened). The
//! conversation's history is the host's and only grows, so earlier turns
//! reach the model unchanged.
//!
//! What the chat draws arrives as [`Event`]s in the order it happens: per
//! request [`Event::Request`], the reply's reasoning and text, then each
//! tool call's row from `Running` to how it ended, and [`Event::Usage`]
//! against the turn's [`Budget`].
use crate::harness::{
    CondenseHistory, HistoryStrategy, ReplyStrategy, ShapeReply, SurfaceStrategy,
};
use crate::model::{
    AiPrivacyMode, Budget, DesignPhase, Message, ModelBackend, ModelProfile, ModelReply,
    ModelRequest, Part, Role, StopReason, ToolSpec,
};
use crate::usage::Tally;
use crate::{Error, Result};
use serde_json::Value;
use sparksmith_io::shipped::{Shelf, ShippedLibrary};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

pub use crate::profile::ReachProfile;
pub use crate::run::{LoopControl, LoopControlHandle, loop_control};
pub use context::{Condensed, Policy};

pub mod context;

/// The chat's base system prompt, in the library's `assist/` folder.
pub const PROMPT_FILE: &str = "chat-prompt.md";
/// The playbook for building a board, after the prompt.
pub const PLAYBOOK_FILE: &str = "chat-playbook.md";
/// The summariser's instructions for condensing earlier turns.
pub const CONDENSE_FILE: &str = "condense-prompt.md";
/// The note a turn that reads without changing anything is sent.
pub const NUDGE_FILE: &str = "nudge-prompt.md";
/// The chat's reach profile, `assist/reach/chat.json`.
pub const REACH: &str = "chat";
/// A plugin run's reach profile, `assist/reach/plugin-run.json`: the app's,
/// not a plugin's. A run gets the smaller of it and the plugin's manifest
/// reach.
pub const PLUGIN_REACH: &str = "plugin-run";
/// Largest shipped file read.
const MAX_FILE_BYTES: u64 = 256 * 1024;
/// `{product}` in the prompt stands for the program's name.
const PRODUCT_PLACEHOLDER: &str = "{product}";

/// What ships for the chat: its system prompt and its reach.
#[derive(Clone, Debug)]
pub struct ChatLibrary {
    run_profiles: crate::AssistLibrary,
    /// The prompt, then the playbook.
    pub system: String,
    pub reach: ReachProfile,
    /// What a plugin run started from the chat may reach ([`PLUGIN_REACH`]).
    pub plugin_reach: ReachProfile,
    /// The summariser's instructions ([`context::summarise`]).
    pub condense: String,
    /// The harness's note after a long read-only stretch.
    pub nudge: String,
}

impl ChatLibrary {
    /// Locate the shipped library and read the chat's data from it.
    pub fn locate() -> Result<Self> {
        let shipped = ShippedLibrary::locate().map_err(|e| Error::Config(e.to_string()))?;
        Self::load(&shipped)
    }

    /// Read the chat's data from `shipped`; a missing or broken file is
    /// refused with its path.
    pub fn load(shipped: &ShippedLibrary) -> Result<Self> {
        let folder = shipped.shelf(Shelf::Assist);
        let read = |name: &str| -> Result<String> {
            let path = folder.join(name);
            let bytes = shipped
                .read(Shelf::Assist, name, MAX_FILE_BYTES)
                .map_err(|e| Error::Config(format!("{}: {e}", path.display())))?;
            String::from_utf8(bytes)
                .map_err(|_| Error::Config(format!("{}: not UTF-8 text", path.display())))
        };
        let nonempty = |name: &str| -> Result<String> {
            let text = read(name)?;
            if text.trim().is_empty() {
                return Err(Error::Config(format!(
                    "{}: the file is empty",
                    folder.join(name).display()
                )));
            }
            Ok(text)
        };
        let system = format!(
            "{}\n\n{}\n\n{}",
            sparksmith_automation::mcp::agent_method(shipped).map_err(Error::Config)?,
            nonempty(PROMPT_FILE)?.trim_end(),
            nonempty(PLAYBOOK_FILE)?.trim_end()
        );
        let condense = nonempty(CONDENSE_FILE)?;
        let nudge = nonempty(NUDGE_FILE)?;
        let profile = |name: &str| -> Result<ReachProfile> {
            let file = format!("{}/{name}.json", crate::profile::REACH_FOLDER);
            let origin = folder.join(&file).display().to_string();
            let reach = ReachProfile::parse(&read(&file)?, &origin)?;
            if reach.name != name {
                return Err(Error::Config(format!(
                    "reach profile {origin}: its name is {:?}; the file must be {}.json",
                    reach.name, reach.name
                )));
            }
            Ok(reach)
        };
        let reach = profile(REACH)?;
        let plugin_reach = profile(PLUGIN_REACH)?;
        let product = |text: &str| {
            text.trim_end()
                .replace(PRODUCT_PLACEHOLDER, sparksmith_core::product_name!())
        };
        Ok(Self {
            run_profiles: crate::AssistLibrary::load(shipped)?,
            system: product(&system),
            reach,
            plugin_reach,
            condense: product(&condense),
            nudge: product(&nudge),
        })
    }
}

/// What a turn may use, on which model.
#[derive(Clone, Debug)]
pub struct ChatConfig {
    pub profile: ModelProfile,
    pub system: String,
    pub budget: Budget,
    /// The six verbs, as MCP's `tools/list` defines them.
    pub tools: Vec<ToolSpec>,
    /// How much of the conversation the model is sent.
    pub policy: Policy,
    pub surface_view: crate::harness::SurfaceView,
    reply_strategy: ReplyStrategy,
    history_strategy: HistoryStrategy,
    /// The summariser's instructions.
    pub condense: String,
    /// The note after a long read-only stretch ([`Policy::nudge_tokens`]).
    pub nudge: String,
    /// Optional starting design phase for this turn (`X-Sparksmith-Phase`).
    pub initial_phase: Option<DesignPhase>,
    /// Optional AI privacy mode (`X-Sparksmith-Mode`) for Sparksmith account.
    pub ai_mode: Option<AiPrivacyMode>,
    /// Optional `{publisher}/{project}` slug (`X-Sparksmith-Project`).
    pub hub_project: Option<String>,
    /// Optional prompt-free harness telemetry headers (SparksmithAccount only).
    pub harness: crate::model::HarnessHeaders,
    /// Optional phase-aware hybrid escalation policy.
    pub escalation: Option<crate::escalation::EscalationPolicy>,
    /// Optional parallel subagent runtime (`spawn_agents` + `apply_candidate`).
    pub subagents: Option<std::sync::Arc<crate::subagent::SubagentRuntime>>,
}

impl ChatConfig {
    /// A chat on `profile` with the shipped prompt, the six verbs and
    /// `budget` per turn (the person's limits, or none).
    pub fn new(library: &ChatLibrary, profile: ModelProfile, budget: Budget) -> Result<Self> {
        Self::with_profiles(library, profile, budget, None)
    }

    pub fn with_profiles(
        library: &ChatLibrary,
        profile: ModelProfile,
        budget: Budget,
        user_profiles: Option<&std::path::Path>,
    ) -> Result<Self> {
        let run =
            crate::RunConfig::new(&library.run_profiles, profile.clone(), None, user_profiles)?;
        let harness = run.harness_for(None, None)?;
        let policy = harness.policy();
        Ok(Self {
            profile,
            system: library.system.clone(),
            budget,
            tools: crate::verbs::tools(),
            policy,
            surface_view: harness.surface_view,
            history_strategy: harness.history_strategy(),
            reply_strategy: harness.reply_strategy(),
            condense: library.condense.clone(),
            nudge: library.nudge.clone(),
            initial_phase: None,
            ai_mode: None,
            hub_project: None,
            harness: crate::model::HarnessHeaders::default(),
            escalation: harness.escalation.clone(),
            subagents: None,
        })
    }

    /// Expose `spawn_agents` and `apply_candidate` in this coordinator turn's tool catalog.
    pub fn enable_subagent_tools(&mut self) {
        crate::subagent::append_subagent_tools(&mut self.tools);
    }

    /// Attach a [`crate::subagent::SubagentRuntime`] and enable the coordinator's
    /// `spawn_agents` and `apply_candidate` tools.
    pub fn with_subagents(
        mut self,
        runtime: std::sync::Arc<crate::subagent::SubagentRuntime>,
    ) -> Self {
        self.subagents = Some(runtime);
        self.enable_subagent_tools();
        self
    }

    /// Why this model can't chat, if it can't: the chat works through
    /// tools.
    pub fn check(&self) -> Result<()> {
        self.profile.check()?;
        if !self.profile.capabilities.tool_calling {
            return Err(Error::Unsupported(format!(
                "the chat works through tools, and {} is declared without tool calling",
                self.profile.model
            )));
        }
        Ok(())
    }
}

/// Where the model's tool calls run: the host's front door, as the
/// built-in agent. Answers in the transport envelope (`{"ok", "result"}`
/// or `{"ok": false, "error"}`).
pub trait Tools {
    fn call(&mut self, verb: &str, input: &Value) -> Value;
}

/// What a turn's events are: the loop's own (`crate::Event`), the same the
/// datasheet run sends, so the chat draws both alike.
pub use crate::{CallState, Event, Meter};

/// A turn's use.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Use {
    pub requests: u32,
    pub output_tokens: u64,
    /// Prompt plus output tokens, every request counted.
    pub tokens: u64,
    pub seconds: f64,
    pub usage_estimated: bool,
    /// Accounted tokens: uncached, cache written,
    /// cache read and output.
    pub reported: crate::usage::Usage,
}

/// Which limit ended a turn or a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    Requests,
    OutputTokens,
    /// Prompt plus output tokens.
    Tokens,
    Time,
    /// The model sent nothing for as long as its connection allows.
    Silence,
}

/// How a turn ended. What its calls changed stays, as one undo step.
#[derive(Clone, Debug, PartialEq)]
pub enum End {
    /// The model answered without a tool call.
    Answered,
    /// The person pressed Stop.
    Stopped,
    /// A limit of the turn was reached: which, and the numbers in words.
    Limit { hit: Hit, why: String },
    /// The reply stopped at the output limit before it was complete.
    CutOff(String),
    /// The model declined.
    Declined(String),
    /// The backend or the transport failed.
    Failed(String),
}

impl From<crate::request::Stopped> for End {
    fn from(stop: crate::request::Stopped) -> Self {
        match stop {
            crate::request::Stopped::Cancelled => Self::Stopped,
            crate::request::Stopped::Limit(hit, why) => Self::Limit { hit, why },
            crate::request::Stopped::Silent(why) => Self::Limit {
                hit: Hit::Silence,
                why,
            },
            crate::request::Stopped::Failed(why) => Self::Failed(why),
        }
    }
}

impl std::fmt::Display for End {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Answered => write!(f, "answered"),
            Self::Stopped => write!(f, "stopped"),
            Self::Limit { why, .. } => write!(f, "limit reached: {why}"),
            Self::CutOff(why) => write!(f, "cut off: {why}"),
            Self::Declined(why) => write!(f, "the model declined: {why}"),
            Self::Failed(why) => write!(f, "failed: {why}"),
        }
    }
}

/// A turn's end and its use.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    pub end: End,
    pub usage: Use,
}

/// Add the person's `message` to `history` and run the model with the
/// verbs until it answers, `cancel` is set, the budget is reached or the
/// backend fails. `history` ends ready for the next message: every tool
/// call it holds has its result.
pub fn turn(
    config: &ChatConfig,
    backend: &mut dyn ModelBackend,
    history: &mut Vec<Message>,
    message: Vec<Part>,
    tools: &mut dyn Tools,
    events: &mut dyn FnMut(Event),
    cancel: &AtomicBool,
) -> Outcome {
    turn_controlled(
        config, backend, history, message, tools, events, cancel, None,
    )
}

/// Like [`turn`], with cooperative Pause/Resume and mid-run user steering
/// checked between every inner tool round.
#[allow(clippy::too_many_arguments)]
pub fn turn_controlled(
    config: &ChatConfig,
    backend: &mut dyn ModelBackend,
    history: &mut Vec<Message>,
    message: Vec<Part>,
    tools: &mut dyn Tools,
    events: &mut dyn FnMut(Event),
    cancel: &AtomicBool,
    control: Option<&crate::run::LoopControl>,
) -> Outcome {
    push_user(history, message);
    let started = Instant::now();
    let mut tally = Tally::default();
    let usage = |tally: &Tally| Use {
        requests: tally.requests,
        output_tokens: tally.usage.output_tokens,
        tokens: tally
            .usage
            .prompt()
            .saturating_add(tally.usage.output_tokens),
        seconds: started.elapsed().as_secs_f64(),
        reported: tally.usage,
        usage_estimated: tally.usage_estimated,
    };
    if let Err(error) = config.check() {
        return Outcome {
            end: End::Failed(error.to_string()),
            usage: usage(&tally),
        };
    }
    let budget = &config.budget;
    let profile = &config.profile;
    let policy = &config.policy;
    let fixed =
        (config.system.len() + serde_json::to_string(&config.tools).map_or(0, |t| t.len())) as u64;
    let estimate = |history: &[Message]| -> u64 {
        crate::usage::estimated_tokens(
            history
                .iter()
                .map(|m| crate::model::appended_chars(&m.content))
                .fold(fixed, u64::saturating_add),
        )
    };
    let mut context = profile.capabilities.context_tokens;
    let window = policy.window(context);
    // At the turn's start, a boundary: condense, and summarise the earlier
    // turns if even that leaves too much.
    let share = |history: &[Message]| estimate(history) as f64 / window.max(1) as f64;
    let before = estimate(history);
    let over = share(history) > policy.trigger;
    let mut condensed = config
        .history_strategy
        .condense(history, policy, context, &estimate);
    if (over || condensed.is_some())
        && share(history) > policy.target
        && let Some((turns, record)) = context::summarise(
            history,
            &config.condense,
            crate::request::Allowance {
                output: budget.max_output_tokens,
                duration: None,
            }
            .output_within(profile.output.per_request),
            config.ai_mode,
            config.hub_project.as_deref(),
            |request| {
                let prompt = crate::usage::estimated_tokens(
                    request
                        .messages
                        .iter()
                        .map(|message| crate::model::appended_chars(&message.content))
                        .fold(request.system.len() as u64, u64::saturating_add),
                );
                crate::request::Driver {
                    backend,
                    budget,
                    started,
                    tally: &mut tally,
                    cancel,
                    events,
                }
                .send_chat(*request, prompt, context, false)
                .ok()
                .filter(|received| received.terminal.is_none())
                .map(|received| received.reply)
            },
        )
    {
        let shown = condensed.get_or_insert(Condensed {
            cleared: 0,
            turns: 0,
            before_tokens: before,
            after_tokens: 0,
            record: None,
        });
        shown.turns = turns;
        shown.record = Some(record);
        shown.after_tokens = estimate(history);
    }
    if let Some(condensed) = condensed {
        events(Event::Condensed(condensed));
    }
    // Tokens at the turn's last change (or nudge): reading past the
    // policy's allowance with nothing changed sends the model the nudge,
    // with the tool results it reads next; the turn goes on.
    let mut changed_at = 0u64;
    let mut active_phase = config
        .initial_phase
        .unwrap_or_else(|| DesignPhase::infer_from_messages(history));
    // Ensure X-Sparksmith-Run-Id is always populated for every turn and its
    // spawned subagents (`X-Sparksmith-Parent-Run-Id`) so `ai_turns.run_id`
    // joins 1:1 with `turn_metrics_ext.run_id`.
    let effective_run_id = config
        .harness
        .run_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(crate::model::new_harness_run_id);
    // Increment X-Sparksmith-Turn on every inner tool-loop LLM round-trip.
    let mut step_turn = config.harness.turn.unwrap_or(0);
    let mut inspect_dedupe = InspectDedupe::default();
    let mut prefix_watermark = context::PrefixWatermark::default();
    let mut kv_tracker = crate::kv_cache::KvCacheTracker::default();
    let mut prefix_guard = crate::kv_cache::PrefixStabilityGuard::default();
    let mut escalation_tracker = config.escalation.clone().map(|policy| {
        let mode = config.ai_mode.unwrap_or(AiPrivacyMode::EuHybrid);
        let mut tracker = crate::escalation::PhaseEscalationTracker::new(mode, policy);
        tracker.enter_phase(active_phase.as_header());
        tracker
    });
    let mut last_escalation_reason: Option<String> = None;
    let mut phase_turn: u32 = 0;
    let mut tracked_phase = active_phase;
    let end = loop {
        if let Some(ctrl) = control {
            if !ctrl.wait_if_paused(cancel) {
                break End::Stopped;
            }
            let steers = ctrl.drain_steer();
            if !steers.is_empty() {
                let parts: Vec<Part> = steers
                    .into_iter()
                    .map(|note| Part::text(format!("[User steering mid-run]: {note}")))
                    .collect();
                push_user(history, parts);
            }
        }
        let spent = usage(&tally).tokens;
        if spent.saturating_sub(changed_at) > policy.nudge_tokens
            && let Some(last) = history.last_mut()
            && last.role == Role::User
        {
            last.content.push(Part::text(config.nudge.clone()));
            events(Event::Nudged {
                tokens: spent.saturating_sub(changed_at),
                note: config.nudge.clone(),
            });
            changed_at = spent;
        }
        let allowance = match (crate::request::Driver {
            backend,
            budget,
            started,
            tally: &mut tally,
            cancel,
            events,
        })
        .allowance()
        {
            Ok(allowance) => allowance,
            Err(stop) => break stop.into(),
        };
        // Between requests: advance stride-aligned KV-cache watermark so
        // `history[0..watermark]` remains byte-identical across turns.
        let before = estimate(history);
        let cleared = config.history_strategy.clear_settled_with_watermark(
            history,
            policy,
            &mut prefix_watermark,
        );
        if let Some(condensed) = config
            .history_strategy
            .condense(history, policy, context, &estimate)
        {
            inspect_dedupe.clear();
            prefix_watermark.reset();
            events(Event::Condensed(Condensed {
                cleared: condensed.cleared + cleared,
                before_tokens: before,
                ..condensed
            }));
        } else if cleared > 0 {
            inspect_dedupe.clear();
            events(Event::Condensed(Condensed {
                cleared,
                turns: 0,
                before_tokens: before,
                after_tokens: estimate(history),
                record: None,
            }));
        }
        step_turn = step_turn.saturating_add(1);
        if active_phase != tracked_phase {
            tracked_phase = active_phase;
            phase_turn = 0;
            last_escalation_reason = None;
            if let Some(ref mut tracker) = escalation_tracker {
                tracker.enter_phase(active_phase.as_header());
            }
        }
        phase_turn = phase_turn.saturating_add(1);
        let tier_label = escalation_tracker
            .as_ref()
            .map_or("default", |t| t.active_tier().as_str());
        if let Some(drift) = prefix_guard.check(
            profile.provider.label(),
            tier_label,
            step_turn,
            &config.system,
            &config.tools,
        ) {
            events(Event::Warning(drift.message));
        }
        let mut turn_harness = config.harness.clone();
        turn_harness.run_id = Some(effective_run_id.clone());
        turn_harness.turn = Some(step_turn);
        turn_harness.phase_turn = Some(phase_turn);
        if let Some(ref tracker) = escalation_tracker
            && tracker.active_tier() == crate::escalation::Tier::Frontier
            && tracker.mode() == AiPrivacyMode::EuHybrid
        {
            turn_harness.escalate_tier = Some("frontier".to_owned());
            turn_harness.escalate_reason = last_escalation_reason.clone();
        }
        backend.set_harness_headers(turn_harness);
        let prompt = estimate(history);
        let apply_sovereign_cap = profile.provider == crate::model::Provider::OpenAiCompatible
            || config.ai_mode == Some(AiPrivacyMode::EuSovereign);
        let per_request_cap = profile
            .thinking_budget
            .effective_max_output(profile.output.per_request, apply_sovereign_cap);
        let request = ModelRequest {
            system: &config.system,
            tools: &config.tools,
            messages: history,
            max_output_tokens: allowance.output_within(per_request_cap),
            timeout: allowance.duration,
            reasoning: None,
            phase: Some(active_phase.as_header()),
            ai_mode: config.ai_mode.map(AiPrivacyMode::as_header),
            hub_project: config.hub_project.as_deref(),
        };
        let received = match (crate::request::Driver {
            backend,
            budget,
            started,
            tally: &mut tally,
            cancel,
            events,
        })
        .send_chat(request, prompt, context, true)
        {
            Ok(received) => received,
            Err(stop) => break stop.into(),
        };
        if let Some(stop) = received.terminal {
            if matches!(received.reply.stop, StopReason::Silent { .. }) {
                keep_text(received.reply, history, events);
            }
            break stop.into();
        }
        let n = received.n;
        let seconds = received.seconds;
        let limit = received.output_limit;
        let reply = received.reply;
        if let Some(diag) = kv_tracker.record_turn(
            profile.provider.label(),
            tier_label,
            n,
            &reply.usage,
            reply.usage_estimated,
        ) && (profile.capabilities.caching
            || diag.anomaly != crate::kv_cache::KvCacheAnomaly::ZeroCacheHitsStreak)
        {
            events(Event::Warning(diag.message));
        }
        let reply_usage = reply.usage;
        if let Some(ctx) = reply
            .relay_meta
            .as_ref()
            .and_then(|m| m.context_tokens)
            .filter(|n| crate::settings::CONTEXT_RANGE.contains(n))
        {
            context = ctx;
        }
        if reply.stop == StopReason::Stopped || cancel.load(Ordering::Relaxed) {
            // Stopped while the reply arrived: it is never used.
            break End::Stopped;
        }
        let text: Vec<&str> = reply
            .content
            .iter()
            .filter_map(|part| match part {
                Part::Text { text, .. } if !text.trim().is_empty() => Some(text.as_str()),
                _ => None,
            })
            .collect();
        if !text.is_empty() {
            events(Event::Text(text.join("\n\n")));
        }
        if let StopReason::Refusal { category } = &reply.stop {
            break End::Declined(category.clone());
        }
        let cut = reply.stop == StopReason::CutOff;
        let calls: Vec<(String, String, Value, Option<String>)> = reply
            .content
            .iter()
            .filter_map(|part| match part {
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
        history.push(Message {
            role: Role::Assistant,
            content: reply.content,
        });
        if calls.is_empty() {
            if !cut && let Some(ctrl) = control {
                let steers = ctrl.drain_steer();
                if !steers.is_empty() {
                    let parts: Vec<Part> = steers
                        .into_iter()
                        .map(|note| Part::text(format!("[User steering mid-run]: {note}")))
                        .collect();
                    push_user(history, parts);
                    continue;
                }
            }
            break if cut {
                End::CutOff(format!(
                    "the reply stopped at the output limit of {limit} tokens"
                ))
            } else {
                End::Answered
            };
        }
        let mut results: Vec<Part> = Vec::with_capacity(calls.len());
        let mut turn_had_tool_error = false;
        let mut left = calls.len();
        for (call, (id, name, mut input, malformed)) in (0u32..).zip(calls) {
            left -= 1;
            let row = |state| Event::Call {
                request: n,
                call,
                name: name.clone(),
                state,
            };
            let not_run = if cut {
                Some((
                    "cut off at the output limit",
                    "Cut off at the output limit before this call was complete; send it again in smaller pieces.",
                ))
            } else if cancel.load(Ordering::Relaxed) {
                Some(("stopped", "Not run: the person stopped the turn."))
            } else {
                None
            };
            if let Some((why, text)) = not_run {
                events(row(CallState::NotRun { why: why.into() }));
                results.push(result(id, text.to_owned(), true));
                continue;
            }
            if let Some(why) = malformed {
                turn_had_tool_error = true;
                let text =
                    format!("This call was not run: {why}. Send it again with valid arguments.");
                events(row(CallState::Refused {
                    reply: text.clone(),
                }));
                results.push(result(id, text, true));
                continue;
            }
            config.surface_view.apply(&name, &mut input);
            let tool_entry = input["name"].as_str().or_else(|| {
                input["operations"]
                    .as_array()
                    .and_then(|ops| ops.last())
                    .and_then(|op| op["op"].as_str())
            });
            if let Some(inferred) = DesignPhase::infer_from_tool_call(&name, tool_entry) {
                active_phase = inferred;
            }
            events(row(CallState::Running {
                input: input.clone(),
            }));
            let (answer, deduped) = if name == crate::subagent::SPAWN_AGENTS_TOOL {
                let ans = if let Some(runtime) = &config.subagents {
                    let mut parent_harness = config.harness.clone();
                    parent_harness.run_id = Some(effective_run_id.clone());
                    let parent = crate::subagent::ParentContext {
                        profile: config.profile.clone(),
                        harness: parent_harness,
                        phase: Some(active_phase),
                        ai_mode: config.ai_mode,
                        hub_project: config.hub_project.clone(),
                        max_turns_override: None,
                        budget: *budget,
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
                        events(Event::Usage(crate::request::meter(&tally, budget, started)));
                    }
                    out.envelope
                } else {
                    tools.call(&name, &input)
                };
                (ans, false)
            } else if name == crate::subagent::APPLY_CANDIDATE_TOOL {
                let ans = if let Some(runtime) = &config.subagents {
                    crate::subagent::execute_apply_candidate(&input, runtime.as_ref())
                } else {
                    tools.call(&name, &input)
                };
                (ans, false)
            } else if let Some(cached) = inspect_dedupe.check_cached(&name, &input, None) {
                (cached, true)
            } else {
                (tools.call(&name, &input), false)
            };
            let ok = answer["ok"] == true;
            if !ok {
                turn_had_tool_error = true;
            }
            if !deduped {
                inspect_dedupe.observe(&name, &input, ok, &answer["result"], None, None);
            }
            if ok
                && (context::made_progress(&name, &input, &answer["result"])
                    || (name == crate::subagent::APPLY_CANDIDATE_TOOL
                        && answer["result"]["applied"] == true))
            {
                changed_at = usage(&tally).tokens;
            }
            let mut body = if ok {
                answer["result"].clone()
            } else {
                let mut err = answer["error"].clone();
                context::enrich_tool_error(&name, &input, &mut err);
                err
            };
            crate::run::integers_as_text(&mut body);
            let used = estimate(history)
                .saturating_add(crate::usage::estimated_tokens(
                    crate::model::appended_chars(&results),
                ))
                .saturating_add(crate::run::ESTIMATE_MARGIN)
                .saturating_add(Policy::notes_tokens(left));
            let text = config.reply_strategy.render(
                &name,
                &input,
                body,
                policy.reply_limit(context, used),
            );
            events(row(if ok {
                CallState::Done {
                    reply: text.clone(),
                    step: None,
                }
            } else {
                CallState::Refused {
                    reply: text.clone(),
                }
            }));
            results.push(result(id, text, !ok));
        }
        if let Some(ref mut tracker) = escalation_tracker
            && let Some(ev) = tracker.record_turn(&crate::escalation::TurnObservation {
                usage: reply_usage,
                seconds,
                was_cut_off: cut,
                had_tool_calls: true,
                had_tool_error: turn_had_tool_error,
            })
        {
            last_escalation_reason = Some(ev.reason.code().to_owned());
            events(Event::Warning(format!(
                "Hybrid escalation -> frontier ({}): {}",
                ev.phase,
                ev.reason.describe()
            )));
        }
        history.push(Message {
            role: Role::User,
            content: results,
        });
        if cut {
            break End::CutOff(format!(
                "the reply stopped at the output limit of {limit} tokens"
            ));
        }
    };
    Outcome {
        end,
        usage: usage(&tally),
    }
}

/// What a reply that went silent had said: shown, and the history's for the
/// next message. A call it began is not, for it may be incomplete.
fn keep_text(reply: ModelReply, history: &mut Vec<Message>, events: &mut dyn FnMut(Event)) {
    let content: Vec<Part> = reply
        .content
        .into_iter()
        .filter(|part| matches!(part, Part::Text { text, .. } if !text.trim().is_empty()))
        .collect();
    if content.is_empty() {
        return;
    }
    let text: Vec<&str> = content
        .iter()
        .filter_map(|part| match part {
            Part::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    events(Event::Text(text.join("\n\n")));
    history.push(Message {
        role: Role::Assistant,
        content,
    });
}

/// The person's message after the history: joined to the last message when
/// that is the person's too (tool results of a stopped turn), so roles
/// alternate as every provider requires.
fn push_user(history: &mut Vec<Message>, message: Vec<Part>) {
    match history.last_mut() {
        Some(last) if last.role == Role::User => last.content.extend(message),
        _ => history.push(Message {
            role: Role::User,
            content: message,
        }),
    }
}

fn result(call_id: String, text: String, error: bool) -> Part {
    Part::ToolResult {
        call_id,
        text,
        error,
        images: Vec::new(),
    }
}

/// Deduplicates identical `query project.inspect` calls at the same document
/// revision within a single chat turn or workflow model step, preventing
/// redundant 10-30 KB snapshot payloads from repeatedly flooding context.
#[derive(Default)]
pub(crate) struct InspectDedupe {
    revision: Option<u64>,
    seen: std::collections::HashSet<String>,
}

impl InspectDedupe {
    /// Whether this call is a `query project.inspect` that matches an entry we
    /// already served at our cached revision.
    pub(crate) fn has_candidate(&self, verb: &str, input: &Value) -> bool {
        self.revision.is_some()
            && Self::canonical_inspect_args(verb, input).is_some_and(|key| self.seen.contains(&key))
    }

    /// Return a compact cached envelope if this `query project.inspect` matches
    /// one already served at the same unchanged revision.
    pub(crate) fn check_cached(
        &self,
        verb: &str,
        input: &Value,
        live_revision: Option<u64>,
    ) -> Option<Value> {
        let key = Self::canonical_inspect_args(verb, input)?;
        let cached_rev = self.revision?;
        if live_revision.is_some_and(|rev| rev != cached_rev) {
            return None;
        }
        if !self.seen.contains(&key) {
            return None;
        }
        Some(serde_json::json!({
            "ok": true,
            "result": {
                "cached": true,
                "revision": cached_rev,
                "note": format!(
                    "Unchanged since your previous project.inspect at revision {cached_rev}; proceed with your next edit or query a specific sub-path."
                ),
            }
        }))
    }

    /// Update state after a real (non-deduped) tool call returns.
    pub(crate) fn observe(
        &mut self,
        verb: &str,
        input: &Value,
        ok: bool,
        result: &Value,
        before_rev: Option<u64>,
        after_rev: Option<u64>,
    ) {
        if before_rev.zip(after_rev).is_some_and(|(b, a)| b != a) {
            self.clear();
        }
        let is_mutating_verb = matches!(
            verb,
            crate::verbs::APPLY
                | crate::verbs::ACT
                | crate::verbs::SCRIPT
                | crate::subagent::APPLY_CANDIDATE_TOOL
        );
        if is_mutating_verb {
            let dry_run = input.get("dry_run") == Some(&Value::Bool(true))
                || input.get("read_only") == Some(&Value::Bool(true))
                || result.get("dry_run") == Some(&Value::Bool(true));
            if ok && !dry_run {
                self.clear();
            }
            return;
        }
        if !ok {
            return;
        }
        let Some(key) = Self::canonical_inspect_args(verb, input) else {
            return;
        };
        let rev = parse_revision(&result["revision"]).or(after_rev);
        if let Some(rev) = rev {
            if self.revision != Some(rev) {
                self.seen.clear();
                self.revision = Some(rev);
            }
            self.seen.insert(key);
        }
    }

    /// Clear all cached inspect entries (e.g., after mutation or history condensing).
    pub(crate) fn clear(&mut self) {
        self.revision = None;
        self.seen.clear();
    }

    fn canonical_inspect_args(verb: &str, input: &Value) -> Option<String> {
        if verb != crate::verbs::QUERY {
            return None;
        }
        if input.get("name").and_then(Value::as_str) != Some("project.inspect") {
            return None;
        }
        let params = match input.get("params") {
            None | Some(Value::Null) => Value::Object(serde_json::Map::new()),
            Some(other) => canonicalize_json(other),
        };
        serde_json::to_string(&params).ok()
    }
}

fn parse_revision(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
}

fn canonicalize_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = serde_json::Map::with_capacity(map.len());
            for k in keys {
                out.insert(k.clone(), canonicalize_json(&map[k]));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
#[path = "chat/tests.rs"]
mod tests;
