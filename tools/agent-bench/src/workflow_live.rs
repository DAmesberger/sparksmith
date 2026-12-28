//! Live `SparksmithAccount` runners for Beta 2 QA & 4-model harness tuning:
//! - `workflow-live <BRIEF_FILE> <OUT_DIR> <MODE> [MAX_REQUESTS] [FLAGS...]` — runs the real
//!   shipped 6-stage `build-board` workflow through `SPARKSMITH_AI_URL` with
//!   `ModelProfile::sparksmith_account("auto")`, `X-Sparksmith-*` headers,
//!   `extended_telemetry = true`, live post-turn `TurnMetrics` pings, optional
//!   `--record` JSONL transcript capture (`record.jsonl`), and unconditional
//!   end-of-run visual (`renders/*.png`) + engineering (`issues.json`,
//!   `route_report.json`, `preflight.json`, `scorecard.json`) artifact dumps.
//! - `subagent-live <BOARD_FILE> <OUT_DIR> <MODE>` — runs a real coordinator
//!   turn with `SubagentRuntime` (`spawn_agents` + `apply_candidate`), measuring
//!   empirical un-truncated `AgentDecision` char sizes, verifying 1-step atomic
//!   apply + undo, and emitting PG 18.7 `run_trees` + `TurnMetrics`.
use crate::Result;
use crate::snapshot_host::BenchSnapshotHost;
use base64::Engine as _;
use serde::Serialize;
use serde_json::{Map, Number, Value, json};
use sha2::{Digest, Sha256};
use sparksmith_assist::attachments;
use sparksmith_assist::chat::{self, ChatConfig, ChatLibrary, Tools};
use sparksmith_assist::desk::{Called, Desk, Work, call_on, rehearse_on, verb_on};
use sparksmith_assist::documents::PageStore;
use sparksmith_assist::escalation::{EscalationPolicy, TierUsageAccounting};
use sparksmith_assist::http::Silence;
use sparksmith_assist::kv_cache::{KvCacheSummary, preflight_kv_cache};
use sparksmith_assist::model::account::SPARKSMITH_AI_MODEL;
use sparksmith_assist::model::record::WorkflowMark;
use sparksmith_assist::model::{
    self, AgentRole, AiPrivacyMode, Budget, Delta, Endpoint, HarnessHeaders, KeySource, Message,
    ModelBackend, ModelProfile, ModelReply, ModelRequest, Part, ThinkingBudget, new_harness_run_id,
};
use sparksmith_assist::profile::AssistLibrary;
use sparksmith_assist::registry::RegistryClient;
use sparksmith_assist::subagent::{
    AgentDecision, CandidateStore, SubagentRuntime, SubagentSnapshot,
};
use sparksmith_assist::turn_metrics::{
    DEFAULT_TURN_METRICS_TIMEOUT, TurnMetricsCollector, compute_board_scorecard,
    post_turn_metrics_with_project,
};
use sparksmith_assist::verbs::Agent;
use sparksmith_assist::workflow::control::{ControlAnswer, ControlCard};
use sparksmith_assist::workflow::event::{RunEnd, WorkflowEvent};
use sparksmith_assist::workflow::runner::{Person, WorkflowRun, run_workflow};
use sparksmith_assist::{CallState, Event, RunConfig};
use sparksmith_automation::front::NoOne;
use sparksmith_automation::session::RevisionParams;
use sparksmith_automation::view::{
    SnapshotCamera, SnapshotMode, SnapshotParams, SnapshotWorkspace,
};
use sparksmith_automation::workflow::Source;
use sparksmith_automation::workflow::ask::{AskParams, AskReply, Kind as AskKind};
use sparksmith_automation::workflow::load::load_folder;
use sparksmith_automation::{Grant, Mode, Request, Session};
use sparksmith_core::ids::{DefinitionKind, DefinitionRef};
use sparksmith_core::issues::IssueScope;
use sparksmith_core::layout::CheckSettings;
use sparksmith_core::layout::autoroute::report::RouteReport;
use sparksmith_core::library::bundle::Direction;
use sparksmith_core::{Engine, Project, Query, QueryResult};
use sparksmith_io::shipped::ShippedLibrary;
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default, Serialize)]
struct ArtifactPaths {
    #[serde(skip_serializing_if = "Option::is_none")]
    schematic_png: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pcb_layout_top_png: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pcb_copper_xray_png: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pcb_floorplan_png: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pcb_3d_iso_png: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    issues_json: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    route_report_json: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preflight_json: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    record_jsonl: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    asks_jsonl: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct StageMetrics {
    step: String,
    started_ms: u64,
    wall_ms: u64,
    requests: u32,
    tool_calls: u32,
    tool_refusals: u32,
    completed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
}

#[derive(Clone, Copy, Debug, Default)]
struct PartProvenanceCounts {
    hub_parts_reused: usize,
    library_parts_reused: usize,
    generated_parts: usize,
}

#[derive(Default)]
struct ArtifactDumpSummary {
    paths: ArtifactPaths,
    unrouted_nets: Option<u32>,
    open_connections: Option<usize>,
    preflight_ready: Option<bool>,
    preflight_blocking: Option<usize>,
    preflight_errors: Option<usize>,
    preflight_warnings: Option<usize>,
    preflight_waived: Option<usize>,
    preflight_profile: Option<String>,
}

#[derive(Serialize)]
struct BoardScoreReport {
    run_id: String,
    mode: String,
    end: String,
    wall_ms: u64,
    requests: u32,
    input_tokens: u64,
    output_tokens: u64,
    cached_tokens: u64,
    instances: usize,
    placed: usize,
    unplaced_components: u32,
    nets: usize,
    routed_nets: u32,
    open_nets: u32,
    unrouted_nets: u32,
    open_connections: usize,
    erc_errors: u32,
    drc_errors: u32,
    preflight_ready: bool,
    preflight_blocking: usize,
    preflight_errors: usize,
    preflight_warnings: usize,
    preflight_waived: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    preflight_profile: Option<String>,
    hub_parts_reused: usize,
    library_parts_reused: usize,
    generated_parts: usize,
    total_tool_calls: u32,
    tool_calls_refused: u32,
    assist_ask_calls: u32,
    fills_total: usize,
    fills_computed: usize,
    blocks: usize,
    blueprints: usize,
    corridors: usize,
    areas: usize,
    subagent_count: u32,
    subagent_decision_chars: u32,
    sandbox_winner_applied: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    kv_cache: Option<KvCacheSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tier_accounting: Option<TierUsageAccounting>,
    stage_breakdown: Vec<StageMetrics>,
    artifacts: ArtifactPaths,
    saved_path: String,
}

#[derive(Serialize)]
struct SubagentLiveReport {
    run_id: String,
    mode: String,
    wall_ms: u64,
    requests: u32,
    groups_started: usize,
    groups_finished: usize,
    total_subagents: usize,
    decision_chars: Vec<usize>,
    decisions_total_chars: usize,
    candidates_stored: usize,
    sandbox_winner_applied: bool,
    undo_restored_cleanly: bool,
    parent_messages_contain_raw_tool_trace: bool,
    end: String,
    reply_preview: String,
}

fn parse_ai_mode(word: &str) -> Result<AiPrivacyMode> {
    match word.trim().to_ascii_lowercase().as_str() {
        "eu-sovereign" | "sovereign" => Ok(AiPrivacyMode::EuSovereign),
        "eu-hybrid" | "hybrid" => Ok(AiPrivacyMode::EuHybrid),
        "frontier" => Ok(AiPrivacyMode::Frontier),
        other => Err(format!(
            "unknown AI mode {other:?} (expected eu-sovereign|eu-hybrid|frontier)"
        )
        .into()),
    }
}

fn relay_env() -> Result<(String, Endpoint, sparksmith_assist::model::keys::Secret)> {
    let url = std::env::var("SPARKSMITH_AI_URL")
        .map_err(|_| "SPARKSMITH_AI_URL must be set (run under sparksmith-harness exec)")?;
    let endpoint = Endpoint::parse(&url)?;
    let key = KeySource::Env("SPARKSMITH_ACCOUNT_TOKEN".into())
        .resolve(&endpoint)?
        .ok_or("SPARKSMITH_ACCOUNT_TOKEN resolved to None")?;
    Ok((url, endpoint, key))
}

fn full_session() -> Result<(Session, Option<Arc<RegistryClient>>)> {
    let defaults = sparksmith_io::new_project::shipped()?;
    let mut engine = Engine::new(&defaults.board);
    engine.set_context(sparksmith_io::standards::shipped_context()?);
    let mut session = Session::fixture(engine);
    let mut hub_client = None;
    if let Ok(url) = std::env::var("SPARKSMITH_HUB_URL")
        && !url.trim().is_empty()
        && let Ok(client) = RegistryClient::new(url.trim(), None)
    {
        let client = Arc::new(client);
        let online: Arc<dyn sparksmith_automation::session::online::OnlineSource> = client.clone();
        session.set_online(Some(online));
        hub_client = Some(client);
    }
    Ok((session, hub_client))
}

fn full_grant(out: &Path) -> Grant {
    let mut grant = Grant::local_agent([out.to_path_buf()]);
    grant.mode = Mode::AllowAll;
    grant
}

fn append_jsonl(path: &Path, value: &Value) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path)
        && let Ok(line) = serde_json::to_string(value)
    {
        let _ = writeln!(f, "{line}");
    }
}

struct ActiveStage {
    step: String,
    started_at: Instant,
    started_ms: u64,
    requests: u32,
    tool_calls: u32,
    tool_refusals: u32,
}

struct LivePerson {
    events_path: PathBuf,
    collector: TurnMetricsCollector,
    step_count: u32,
    started: Instant,
    total_tool_calls: u32,
    tool_calls_refused: u32,
    assist_ask_calls: u32,
    stages: Vec<StageMetrics>,
    active_stage: Option<ActiveStage>,
    /// The run's session and output folder, for the per-stage checkpoints.
    session: Arc<Mutex<Session>>,
    out: PathBuf,
    guided: bool,
}

/// The checkpoint file a finished `build-board` step is saved as, if any
/// (`checkpoints/00-requirements.sparksmith` .. `06-visual-fab`; the run writes
/// `07-final` after the workflow ends).
fn checkpoint_name(step: &str) -> Option<&'static str> {
    match step {
        "requirements_and_parts" => Some("00-requirements"),
        "schematic_and_erc" => Some("01-schematic"),
        "floorplan_anchor_lock" => Some("02-floorplan"),
        "placement_picker" => Some("03-placement"),
        "autoroute_repair" => Some("04-routing"),
        "route_report" => Some("05-route-report"),
        "visual_critique_fab" => Some("06-visual-fab"),
        _ => None,
    }
}

impl LivePerson {
    fn new(
        events_path: PathBuf,
        run_id: String,
        session: Arc<Mutex<Session>>,
        out: PathBuf,
        started: Instant,
        guided: bool,
    ) -> Self {
        Self {
            events_path,
            collector: TurnMetricsCollector::new(Some(run_id), 1),
            step_count: 0,
            started,
            total_tool_calls: 0,
            tool_calls_refused: 0,
            assist_ask_calls: 0,
            stages: Vec::new(),
            active_stage: None,
            session,
            out,
            guided,
        }
    }

    fn flush_active_stage(&mut self, completed: bool, summary: Option<String>) {
        if let Some(active) = self.active_stage.take() {
            let wall_ms =
                u64::try_from(active.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
            self.stages.push(StageMetrics {
                step: active.step,
                started_ms: active.started_ms,
                wall_ms,
                requests: active.requests,
                tool_calls: active.tool_calls,
                tool_refusals: active.tool_refusals,
                completed,
                summary,
            });
        }
    }

    fn finish_stages(&mut self) {
        self.flush_active_stage(false, None);
    }

    fn total_stage_requests(&self) -> u32 {
        self.stages
            .iter()
            .fold(0u32, |acc, s| acc.saturating_add(s.requests))
    }

    /// Save the board as it stands after `step`; a failure is logged, never fatal.
    fn save_checkpoint(&self, step: &str) {
        let Some(name) = checkpoint_name(step) else {
            return;
        };
        let dir = self.out.join("checkpoints");
        let saved = fs::create_dir_all(&dir)
            .map_err(|e| e.to_string())
            .and_then(|()| {
                let file = self
                    .session
                    .try_lock()
                    .map_err(|_| "session busy".to_owned())?
                    .engine()
                    .to_file();
                let path = dir.join(format!("{name}.sparksmith"));
                sparksmith_io::write_project(&path, &file).map_err(|e| e.to_string())?;
                Ok(path)
            });
        match saved {
            Ok(path) => {
                append_jsonl(
                    &self.events_path,
                    &json!({"kind": "checkpoint", "step": step, "file": path.to_string_lossy()}),
                );
                eprintln!("[workflow-live] checkpoint {}", path.display());
            }
            Err(why) => eprintln!("[workflow-live] checkpoint after {step} failed: {why}"),
        }
    }
}

impl Person for LivePerson {
    fn event(&mut self, event: &WorkflowEvent) {
        match event {
            WorkflowEvent::Step {
                step, done, total, ..
            } => {
                self.flush_active_stage(false, None);
                self.step_count = self.step_count.saturating_add(1);
                let started_ms =
                    u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
                self.active_stage = Some(ActiveStage {
                    step: step.clone(),
                    started_at: Instant::now(),
                    started_ms,
                    requests: 0,
                    tool_calls: 0,
                    tool_refusals: 0,
                });
                append_jsonl(
                    &self.events_path,
                    &json!({"kind": "step_started", "step": step, "done": done, "total": total}),
                );
                eprintln!("[workflow-live] step started: {step} ({done}/{total})");
            }
            WorkflowEvent::StepDone { step, summary, .. } => {
                self.flush_active_stage(true, Some(summary.clone()));
                append_jsonl(
                    &self.events_path,
                    &json!({"kind": "step_finished", "step": step, "summary": summary}),
                );
                eprintln!("[workflow-live] step finished: {step} — {summary}");
                self.save_checkpoint(step);
            }
            WorkflowEvent::Ended { end, .. } => {
                self.flush_active_stage(false, None);
                append_jsonl(
                    &self.events_path,
                    &json!({"kind": "run_ended", "end": format!("{end:?}")}),
                );
            }
            _ => {}
        }
    }

    fn model_event(&mut self, event: &Event) {
        match event {
            Event::Request { .. } => {
                if let Some(active) = &mut self.active_stage {
                    active.requests = active.requests.saturating_add(1);
                }
            }
            Event::Call {
                name,
                state: CallState::Running { input },
                ..
            } => {
                self.total_tool_calls = self.total_tool_calls.saturating_add(1);
                if let Some(active) = &mut self.active_stage {
                    active.tool_calls = active.tool_calls.saturating_add(1);
                }
                if name == "show" && input.get("name").and_then(Value::as_str) == Some("assist.ask")
                {
                    self.assist_ask_calls = self.assist_ask_calls.saturating_add(1);
                }
                if name == "describe"
                    && let Some(target) = input.get("name").and_then(Value::as_str)
                {
                    self.collector.record_describe(target);
                }
                append_jsonl(
                    &self.events_path,
                    &json!({"kind": "tool_call", "name": name, "entry": input.get("name")}),
                );
            }
            Event::Call {
                name,
                state: CallState::Done { reply, .. },
                ..
            } => {
                if name == sparksmith_assist::subagent::APPLY_CANDIDATE_TOOL
                    && serde_json::from_str::<Value>(reply)
                        .ok()
                        .and_then(|v| v.get("applied").and_then(Value::as_bool))
                        .unwrap_or(false)
                {
                    self.collector.record_sandbox_winner_applied();
                }
                append_jsonl(
                    &self.events_path,
                    &json!({"kind": "tool_result", "name": name, "ok": true}),
                );
            }
            Event::Call {
                name,
                state: CallState::Refused { reply },
                ..
            } => {
                self.tool_calls_refused = self.tool_calls_refused.saturating_add(1);
                if let Some(active) = &mut self.active_stage {
                    active.tool_refusals = active.tool_refusals.saturating_add(1);
                }
                append_jsonl(
                    &self.events_path,
                    &json!({"kind": "tool_result", "name": name, "ok": false, "reply": reply.chars().take(200).collect::<String>()}),
                );
            }
            Event::SubagentGroupStarted { group_id, tasks } => {
                append_jsonl(
                    &self.events_path,
                    &json!({
                        "kind": "subagent_group_started",
                        "group_id": group_id,
                        "task_count": tasks.len(),
                    }),
                );
                eprintln!(
                    "[workflow-live] subagent group started: {group_id} ({} tasks)",
                    tasks.len()
                );
            }
            Event::SubagentGroupFinished {
                group_id,
                decisions,
            } => {
                self.collector.record_subagent_group_finished(decisions);
                append_jsonl(
                    &self.events_path,
                    &json!({
                        "kind": "subagent_group_finished",
                        "group_id": group_id,
                        "decisions": decisions.len(),
                    }),
                );
                eprintln!(
                    "[workflow-live] subagent group finished: {group_id} ({} decisions)",
                    decisions.len()
                );
            }
            _ => {}
        }
    }

    fn answer(&mut self, _step: &str, _cards: &[ControlCard]) -> Option<ControlAnswer> {
        Some(ControlAnswer::Apply {
            leave_out: Vec::new(),
        })
    }

    fn guided_checkpoints(&self) -> bool {
        self.guided
    }

    fn guided_mode(&self) -> Option<bool> {
        Some(self.guided)
    }

    fn wait_checkpoint(&mut self, step: &str, summary: &str) -> Option<ControlAnswer> {
        append_jsonl(
            &self.events_path,
            &json!({
                "kind": "guided_checkpoint",
                "step": step,
                "summary": summary,
                "decision": "resume",
            }),
        );
        eprintln!("[workflow-live] guided checkpoint auto-resumed: {step} — {summary}");
        Some(ControlAnswer::Resume)
    }
}

/// Build an idiomatic `AskReply` for headless `Full auto` (`autonomy = "autonomous"`)
/// runs if the model calls `show assist.ask` on an underspecified prompt.
///
/// Pre-fills each question's `recommended` (or first) option, sets `skipped: true`,
/// and supplies a clear `said` directive telling the model to use sensible defaults
/// and proceed through all stages rather than stalling on a headless `host.unavailable`
/// window error.
fn autonomous_ask_reply(params: &Value) -> AskReply {
    let mut answers = Map::new();
    if let Ok(parsed) = serde_json::from_value::<AskParams>(params.clone()) {
        for question in parsed.questions {
            let default_val = match question.kind {
                AskKind::Single {
                    options,
                    recommended,
                } => recommended
                    .or_else(|| options.into_iter().next().map(|o| o.value))
                    .map(Value::String),
                AskKind::Multiple {
                    options,
                    recommended,
                } => {
                    let chosen = if !recommended.is_empty() {
                        recommended
                    } else {
                        options
                            .into_iter()
                            .next()
                            .map(|o| o.value)
                            .into_iter()
                            .collect()
                    };
                    (!chosen.is_empty())
                        .then(|| Value::Array(chosen.into_iter().map(Value::String).collect()))
                }
                AskKind::Number {
                    min, recommended, ..
                } => recommended.or(min).map(Value::Number),
                AskKind::Text { recommended } => recommended.map(Value::String),
            };
            if let Some(value) = default_val {
                answers.insert(question.id, value);
            }
        }
    }
    AskReply {
        card: "autonomous-auto-skip".to_owned(),
        answers,
        said: Some(
            "Autonomous Full-auto run (no interactive user): accept sensible engineering defaults (using the recommended options above) and proceed directly through all remaining stages without calling assist.ask again."
                .to_owned(),
        ),
        skipped: true,
    }
}

#[derive(Clone, Debug, Default)]
struct GuidedTurnOverride {
    answers: Map<String, Value>,
    said: Option<String>,
}

/// Simulated user persona responder for headless `--guided` runs.
///
/// Loads optional scripted answers from `--answers-file <JSON>` (supporting
/// either a flat `{ "<question_id>": <value> }` map or a structured
/// `{ "persona": "hobbyist"|"engineer", "answers": {...}, "said": "...",
/// "turns": [{"answers": {...}, "said": "..."}] }` document) and fills any
/// unanswered questions using sensible recommended / persona defaults so
/// Guided Q&A benchmarks run end-to-end without blocking.
#[derive(Clone, Debug)]
struct GuidedResponder {
    persona: String,
    default_answers: Map<String, Value>,
    default_said: Option<String>,
    turns: Vec<GuidedTurnOverride>,
    ask_count: u32,
}

impl Default for GuidedResponder {
    fn default() -> Self {
        Self {
            persona: "engineer".to_owned(),
            default_answers: Map::new(),
            default_said: None,
            turns: Vec::new(),
            ask_count: 0,
        }
    }
}

impl GuidedResponder {
    fn from_value(value: Value) -> Result<Self> {
        let Some(obj) = value.as_object() else {
            return Err("answers file must contain a JSON object".into());
        };
        let is_structured = obj.contains_key("answers")
            || obj.contains_key("turns")
            || obj.contains_key("persona")
            || obj.contains_key("said");
        if !is_structured {
            return Ok(Self {
                default_answers: obj.clone(),
                ..Self::default()
            });
        }
        let persona = obj
            .get("persona")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "engineer".to_owned());
        let default_answers = obj
            .get("answers")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let default_said = obj.get("said").and_then(Value::as_str).map(str::to_owned);
        let mut turns = Vec::new();
        if let Some(list) = obj.get("turns").and_then(Value::as_array) {
            for item in list {
                let Some(turn_obj) = item.as_object() else {
                    return Err("each entry in answers file `turns` must be a JSON object".into());
                };
                let turn_answers = turn_obj
                    .get("answers")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_else(|| {
                        turn_obj
                            .iter()
                            .filter(|(k, _)| k.as_str() != "said")
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect()
                    });
                let turn_said = turn_obj
                    .get("said")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                turns.push(GuidedTurnOverride {
                    answers: turn_answers,
                    said: turn_said,
                });
            }
        }
        Ok(Self {
            persona,
            default_answers,
            default_said,
            turns,
            ask_count: 0,
        })
    }

    fn from_file(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)?;
        let value: Value = serde_json::from_str(&text)?;
        Self::from_value(value)
    }

    fn text_default(&self, question_id: &str, title: &str) -> String {
        let lower = format!("{question_id} {title}").to_ascii_lowercase();
        if self.persona == "hobbyist" {
            if lower.contains("power") || lower.contains("supply") || lower.contains("voltage") {
                "USB-C 5V phone charger power, regulated to 3.3V on board".to_owned()
            } else if lower.contains("size")
                || lower.contains("enclosure")
                || lower.contains("dimension")
            {
                "Compact hand-held size, around 50x40 mm with M3 corner mounting holes".to_owned()
            } else {
                "Keep it simple, standard 2-layer FR-4, easy to order assembled with common parts"
                    .to_owned()
            }
        } else if lower.contains("power") || lower.contains("supply") || lower.contains("voltage") {
            "USB-C 5V VBUS input with high-efficiency 3.3V buck regulator".to_owned()
        } else if lower.contains("size")
            || lower.contains("enclosure")
            || lower.contains("dimension")
        {
            "Compact practical PCB footprint with 4 corner M3 mounting holes".to_owned()
        } else {
            "Use recommended engineering defaults with verified in-stock parts and clean 2- or 4-layer stackup".to_owned()
        }
    }

    fn answer(&mut self, params: &Value) -> AskReply {
        let turn_idx = self.ask_count as usize;
        self.ask_count = self.ask_count.saturating_add(1);
        let turn_override = self.turns.get(turn_idx);

        let mut answers = Map::new();
        if let Ok(parsed) = serde_json::from_value::<AskParams>(params.clone()) {
            for question in parsed.questions {
                if let Some(val) = turn_override
                    .and_then(|t| t.answers.get(&question.id))
                    .or_else(|| self.default_answers.get(&question.id))
                {
                    answers.insert(question.id, val.clone());
                    continue;
                }
                let chosen = match question.kind {
                    AskKind::Single {
                        options,
                        recommended,
                    } => recommended
                        .or_else(|| options.into_iter().next().map(|o| o.value))
                        .map(Value::String),
                    AskKind::Multiple {
                        options,
                        recommended,
                    } => {
                        let picked = if !recommended.is_empty() {
                            recommended
                        } else {
                            options
                                .into_iter()
                                .next()
                                .map(|o| o.value)
                                .into_iter()
                                .collect()
                        };
                        (!picked.is_empty())
                            .then(|| Value::Array(picked.into_iter().map(Value::String).collect()))
                    }
                    AskKind::Number {
                        min,
                        max,
                        recommended,
                        ..
                    } => {
                        let num = recommended
                            .or_else(|| {
                                match (
                                    min.as_ref().and_then(Number::as_f64),
                                    max.as_ref().and_then(Number::as_f64),
                                ) {
                                    (Some(lo), Some(hi)) => {
                                        let mid = f64::midpoint(lo, hi).round();
                                        Number::from_f64(mid)
                                    }
                                    _ => None,
                                }
                            })
                            .or(min)
                            .or(max)
                            .unwrap_or_else(|| Number::from(1));
                        Some(Value::Number(num))
                    }
                    AskKind::Text { recommended } => {
                        let text = recommended
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| self.text_default(&question.id, &question.title));
                        Some(Value::String(text))
                    }
                };
                if let Some(value) = chosen {
                    answers.insert(question.id, value);
                }
            }
        } else {
            for (k, v) in &self.default_answers {
                answers.insert(k.clone(), v.clone());
            }
            if let Some(turn) = turn_override {
                for (k, v) in &turn.answers {
                    answers.insert(k.clone(), v.clone());
                }
            }
        }

        let said = turn_override
            .and_then(|t| t.said.clone())
            .or_else(|| self.default_said.clone())
            .unwrap_or_else(|| {
                if self.persona == "hobbyist" {
                    "Those choices sound great to me — please go ahead and design the board with these selections.".to_owned()
                } else {
                    "Confirmed these selections — please proceed with the design using these parameters.".to_owned()
                }
            });

        AskReply {
            card: format!("guided-sim-{}", self.ask_count),
            answers,
            said: Some(said),
            skipped: false,
        }
    }
}

enum AskMode {
    Autonomous,
    Guided(GuidedResponder),
}

struct SharedSessionDesk {
    session: Arc<Mutex<Session>>,
    ask_mode: AskMode,
    asks_path: Option<PathBuf>,
    ask_seq: u32,
}

impl SharedSessionDesk {
    fn handle_ask(&mut self, params: &Value) -> AskReply {
        self.ask_seq = self.ask_seq.saturating_add(1);
        let (mode_label, reply) = match &mut self.ask_mode {
            AskMode::Autonomous => {
                let reply = autonomous_ask_reply(params);
                eprintln!(
                    "[workflow-live] auto-answered assist.ask in autonomous mode (skipped=true, {} defaults)",
                    reply.answers.len()
                );
                ("autonomous", reply)
            }
            AskMode::Guided(responder) => {
                let reply = responder.answer(params);
                eprintln!(
                    "[workflow-live] guided simulated-user answered assist.ask #{} (persona={}, {} answers)",
                    self.ask_seq,
                    responder.persona,
                    reply.answers.len()
                );
                ("guided", reply)
            }
        };
        if let Some(ref asks_path) = self.asks_path {
            append_jsonl(
                asks_path,
                &json!({
                    "seq": self.ask_seq,
                    "mode": mode_label,
                    "card": params,
                    "reply": reply,
                }),
            );
        }
        reply
    }
}

#[cfg(test)]
pub(crate) fn shared_desk_for_test(session: Arc<Mutex<Session>>) -> impl Desk {
    SharedSessionDesk {
        session,
        ask_mode: AskMode::Autonomous,
        asks_path: None,
        ask_seq: 0,
    }
}

impl Desk for SharedSessionDesk {
    fn verb(&mut self, grant: &Grant, turn: Option<&str>, verb: &str, input: Value) -> Called {
        if verb == "show" && input.get("name").and_then(Value::as_str) == Some("assist.ask") {
            let params = input.get("params").cloned().unwrap_or(Value::Null);
            let reply = self.handle_ask(&params);
            let rev = self
                .session
                .lock()
                .map(|s| s.engine().revision())
                .unwrap_or(0);
            return Called {
                envelope: json!({"ok": true, "result": reply}),
                before: rev,
                after: rev,
            };
        }
        match self.session.lock() {
            Ok(mut session) => {
                let mut host = BenchSnapshotHost;
                verb_on(
                    &mut session,
                    grant,
                    turn,
                    Some(&mut host),
                    &mut NoOne,
                    verb,
                    input,
                )
            }
            Err(_) => Called::refused(sparksmith_assist::verbs::failure(
                "lock.poisoned",
                "workflow session lock poisoned".into(),
            )),
        }
    }

    fn call(&mut self, grant: &Grant, turn: Option<&str>, entry: &str, params: Value) -> Value {
        if entry == "assist.ask" {
            let reply = self.handle_ask(&params);
            return json!({"ok": true, "result": reply});
        }
        match self.session.lock() {
            Ok(mut session) => {
                let mut host = BenchSnapshotHost;
                call_on(
                    &mut session,
                    grant,
                    turn,
                    Some(&mut host),
                    &mut NoOne,
                    entry,
                    params,
                )
            }
            Err(_) => sparksmith_assist::verbs::failure(
                "lock.poisoned",
                "workflow session lock poisoned".into(),
            ),
        }
    }

    fn rehearse(&mut self, grant: &Grant, turn: Option<&str>, entry: &str, params: Value) -> Value {
        match self.session.lock() {
            Ok(mut session) => {
                let mut host = BenchSnapshotHost;
                rehearse_on(
                    &mut session,
                    grant,
                    turn,
                    Some(&mut host),
                    &mut NoOne,
                    entry,
                    params,
                )
            }
            Err(_) => sparksmith_assist::verbs::failure(
                "lock.poisoned",
                "workflow session lock poisoned".into(),
            ),
        }
    }

    fn session(&mut self, work: Work) {
        if let Ok(mut session) = self.session.lock() {
            work(&mut session);
        }
    }
}

/// Belt-and-suspenders secret scrubber so `record.jsonl` never persists API keys
/// or bearer tokens even if echoed in an error or reply.
#[derive(Clone)]
struct SecretRedactor(Vec<String>);

impl std::fmt::Debug for SecretRedactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretRedactor([redacted])")
    }
}

impl SecretRedactor {
    fn from_env() -> Self {
        let mut secrets = Vec::new();
        for var in [
            "SPARKSMITH_ACCOUNT_TOKEN",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
        ] {
            if let Ok(val) = std::env::var(var) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    secrets.push(trimmed.to_owned());
                }
            }
        }
        Self(secrets)
    }

    #[cfg(test)]
    fn from_literals(literals: impl IntoIterator<Item = String>) -> Self {
        Self(
            literals
                .into_iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect(),
        )
    }

    fn redact(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for secret in &self.0 {
            if !secret.is_empty() && out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), "[redacted]");
            }
        }
        out
    }
}

struct RecordSink {
    path: PathBuf,
    redactor: SecretRedactor,
    seq: u64,
    last_system_sha256: Option<String>,
}

/// Wraps a `ModelBackend` to append full provider-neutral request/response
/// transcripts to `<OUT_DIR>/record.jsonl` when `--record` is enabled.
/// Auth headers and API keys are never recorded and are actively redacted.
struct TranscriptRecorder {
    inner: Box<dyn ModelBackend>,
    sink: Arc<Mutex<RecordSink>>,
    role: &'static str,
}

impl TranscriptRecorder {
    fn new(inner: Box<dyn ModelBackend>, sink: Arc<Mutex<RecordSink>>, role: &'static str) -> Self {
        Self { inner, sink, role }
    }

    fn record_exchange(
        &self,
        request: &ModelRequest<'_>,
        started: Instant,
        result: &sparksmith_assist::Result<ModelReply>,
    ) {
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        let prompt_bytes = request.prompt_bytes().unwrap_or(0);
        let system_sha256 = format!("{:x}", Sha256::digest(request.system.as_bytes()));
        let tool_names: Vec<&str> = request.tools.iter().map(|t| t.name.as_str()).collect();
        let messages = sanitize_messages_for_record(request.messages);

        let Ok(mut sink) = self.sink.lock() else {
            return;
        };
        sink.seq = sink.seq.saturating_add(1);
        let include_system = sink.last_system_sha256.as_deref() != Some(system_sha256.as_str());
        if include_system {
            sink.last_system_sha256 = Some(system_sha256.clone());
        }

        let mut row = Map::new();
        row.insert("seq".into(), json!(sink.seq));
        row.insert("role".into(), json!(self.role));
        row.insert("phase".into(), json!(request.phase));
        row.insert("ai_mode".into(), json!(request.ai_mode));
        row.insert("max_output_tokens".into(), json!(request.max_output_tokens));
        row.insert("prompt_bytes".into(), json!(prompt_bytes));
        row.insert("ms".into(), json!(ms));
        row.insert("tools".into(), json!(tool_names));
        row.insert("system_sha256".into(), json!(system_sha256));
        if include_system {
            row.insert("system".into(), json!(request.system));
        }
        row.insert("messages".into(), json!(messages));
        match result {
            Ok(reply) => {
                row.insert("ok".into(), json!(true));
                row.insert("reply".into(), json!(reply));
            }
            Err(err) => {
                row.insert("ok".into(), json!(false));
                row.insert("error".into(), json!(err.to_string()));
            }
        }

        match serde_json::to_string(&Value::Object(row)) {
            Ok(raw_line) => {
                let scrubbed = sink.redactor.redact(&raw_line);
                if let Ok(mut f) = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&sink.path)
                {
                    let _ = writeln!(f, "{scrubbed}");
                }
            }
            Err(why) => {
                eprintln!("[workflow-live] warning: failed to serialize record.jsonl row: {why}");
            }
        }
    }
}

impl ModelBackend for TranscriptRecorder {
    fn label(&self) -> String {
        format!("{} (recorded)", self.inner.label())
    }

    fn send(&mut self, request: &ModelRequest<'_>) -> sparksmith_assist::Result<ModelReply> {
        let started = Instant::now();
        let result = self.inner.send(request);
        self.record_exchange(request, started, &result);
        result
    }

    fn stream(
        &mut self,
        request: &ModelRequest<'_>,
        deltas: &mut dyn FnMut(Delta),
        cancel: &AtomicBool,
    ) -> sparksmith_assist::Result<ModelReply> {
        let started = Instant::now();
        let result = self.inner.stream(request, deltas, cancel);
        self.record_exchange(request, started, &result);
        result
    }

    fn count_prompt_tokens(
        &mut self,
        request: &ModelRequest<'_>,
    ) -> sparksmith_assist::Result<Option<u64>> {
        self.inner.count_prompt_tokens(request)
    }

    fn set_harness_headers(&mut self, headers: HarnessHeaders) {
        self.inner.set_harness_headers(headers);
    }

    fn recorded_workflow(&self) -> Option<&WorkflowMark> {
        self.inner.recorded_workflow()
    }
}

/// Replace large base64 image payloads in recorded message transcripts so
/// `record.jsonl` stays lightweight and readable while retaining all text,
/// reasoning, tool calls, and tool results.
fn sanitize_messages_for_record(messages: &[Message]) -> Vec<Message> {
    const MAX_INLINE_IMAGE_BYTES: usize = 512;
    messages
        .iter()
        .map(|msg| Message {
            role: msg.role,
            content: msg
                .content
                .iter()
                .map(|part| match part {
                    Part::Image { image } if image.data.len() > MAX_INLINE_IMAGE_BYTES => {
                        let mut slim = image.clone();
                        slim.data = format!("[image omitted: {} base64 bytes]", image.data.len());
                        Part::Image { image: slim }
                    }
                    Part::ToolResult {
                        call_id,
                        text,
                        error,
                        images,
                    } if images
                        .iter()
                        .any(|img| img.data.len() > MAX_INLINE_IMAGE_BYTES) =>
                    {
                        let slim_images = images
                            .iter()
                            .map(|img| {
                                if img.data.len() > MAX_INLINE_IMAGE_BYTES {
                                    let mut slim = img.clone();
                                    slim.data =
                                        format!("[image omitted: {} base64 bytes]", img.data.len());
                                    slim
                                } else {
                                    img.clone()
                                }
                            })
                            .collect();
                        Part::ToolResult {
                            call_id: call_id.clone(),
                            text: text.clone(),
                            error: *error,
                            images: slim_images,
                        }
                    }
                    other => other.clone(),
                })
                .collect(),
        })
        .collect()
}

fn count_part_provenance(
    project: &Project,
    hub_client: Option<&RegistryClient>,
) -> PartProvenanceCounts {
    let mut imported_all = BTreeSet::<DefinitionRef>::new();
    let mut imported_hub = BTreeSet::<DefinitionRef>::new();
    for rec in project.library.origins.iter() {
        if rec.direction == Direction::Imported && rec.local.kind == DefinitionKind::Component {
            imported_all.insert(rec.local);
            if hub_client.is_some_and(|client| client.holds(rec.origin.library)) {
                imported_hub.insert(rec.local);
            }
        }
    }
    let generated_roots: BTreeSet<DefinitionRef> =
        project.library.generated.iter().map(|g| g.root).collect();
    PartProvenanceCounts {
        hub_parts_reused: imported_hub.len(),
        library_parts_reused: imported_all.len(),
        generated_parts: generated_roots.len(),
    }
}

fn write_pretty_json(path: &Path, value: &impl Serialize) -> std::result::Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    fs::write(path, format!("{text}\n")).map_err(|e| e.to_string())
}

/// Dump all end-of-run visual renders (`renders/*.png`) and engineering reports
/// (`issues.json`, `route_report.json`, `preflight.json`) into `out`.
/// Every individual render/query logs a warning and continues on failure so
/// partial or empty boards still produce every available artifact.
fn dump_end_of_run_artifacts(
    session: &mut Session,
    grant: &Grant,
    out: &Path,
    record_path: Option<&Path>,
) -> ArtifactDumpSummary {
    let mut summary = ArtifactDumpSummary::default();
    if let Some(path) = record_path
        && path.exists()
    {
        summary.paths.record_jsonl = Some(path.to_string_lossy().into_owned());
    }

    let renders_dir = out.join("renders");
    if let Err(why) = fs::create_dir_all(&renders_dir) {
        eprintln!(
            "[workflow-live] warning: failed to create {}: {why}",
            renders_dir.display()
        );
    } else {
        let render_specs: [(&str, SnapshotParams); 5] = [
            (
                "schematic.png",
                SnapshotParams {
                    workspace: SnapshotWorkspace::Schematic,
                    mode: None,
                    width_px: Some(1280),
                    height_px: Some(960),
                    camera: None,
                    som_overlay: false,
                    highlight_nets: Vec::new(),
                    sheet: None,
                },
            ),
            (
                "pcb_layout_top.png",
                SnapshotParams {
                    workspace: SnapshotWorkspace::Pcb,
                    mode: Some(SnapshotMode::Layout),
                    width_px: Some(1280),
                    height_px: Some(960),
                    camera: Some(SnapshotCamera::Top),
                    som_overlay: false,
                    highlight_nets: Vec::new(),
                    sheet: None,
                },
            ),
            (
                "pcb_copper_xray.png",
                SnapshotParams {
                    workspace: SnapshotWorkspace::Pcb,
                    mode: Some(SnapshotMode::CopperXray),
                    width_px: Some(1280),
                    height_px: Some(960),
                    camera: Some(SnapshotCamera::Top),
                    som_overlay: false,
                    highlight_nets: Vec::new(),
                    sheet: None,
                },
            ),
            (
                "pcb_floorplan.png",
                SnapshotParams {
                    workspace: SnapshotWorkspace::Pcb,
                    mode: Some(SnapshotMode::Floorplan),
                    width_px: Some(1280),
                    height_px: Some(960),
                    camera: Some(SnapshotCamera::Top),
                    som_overlay: false,
                    highlight_nets: Vec::new(),
                    sheet: None,
                },
            ),
            (
                "pcb_3d_iso.png",
                SnapshotParams {
                    workspace: SnapshotWorkspace::Pcb,
                    mode: Some(SnapshotMode::ThreeD),
                    width_px: Some(1280),
                    height_px: Some(960),
                    camera: Some(SnapshotCamera::Iso),
                    som_overlay: false,
                    highlight_nets: Vec::new(),
                    sheet: None,
                },
            ),
        ];

        let _scope = session.engine().enter_context();
        let project = session.engine().project();
        for (filename, params) in render_specs {
            let dest = renders_dir.join(filename);
            match BenchSnapshotHost::render_headless_snapshot(project, &params) {
                Ok(reply) => {
                    match base64::engine::general_purpose::STANDARD.decode(&reply.png_base64) {
                        Ok(bytes) => match fs::write(&dest, bytes) {
                            Ok(()) => {
                                let saved = dest.to_string_lossy().into_owned();
                                match filename {
                                    "schematic.png" => summary.paths.schematic_png = Some(saved),
                                    "pcb_layout_top.png" => {
                                        summary.paths.pcb_layout_top_png = Some(saved);
                                    }
                                    "pcb_copper_xray.png" => {
                                        summary.paths.pcb_copper_xray_png = Some(saved);
                                    }
                                    "pcb_floorplan.png" => {
                                        summary.paths.pcb_floorplan_png = Some(saved);
                                    }
                                    "pcb_3d_iso.png" => summary.paths.pcb_3d_iso_png = Some(saved),
                                    _ => {}
                                }
                            }
                            Err(why) => eprintln!(
                                "[workflow-live] warning: failed to write {}: {why}",
                                dest.display()
                            ),
                        },
                        Err(why) => eprintln!(
                            "[workflow-live] warning: failed to decode PNG for {filename}: {why}"
                        ),
                    }
                }
                Err(why) => {
                    eprintln!(
                        "[workflow-live] warning: failed to render {filename}: {}",
                        why.message
                    );
                }
            }
        }
    }

    // 1. diagnostics / project.issues (ERC + DRC + component issues)
    let issues_path = out.join("issues.json");
    match session.engine().query(Query::Issues {
        scope: IssueScope::All,
    }) {
        Ok(QueryResult::Issues(report)) => match write_pretty_json(&issues_path, &report) {
            Ok(()) => summary.paths.issues_json = Some(issues_path.to_string_lossy().into_owned()),
            Err(why) => eprintln!("[workflow-live] warning: failed to write issues.json: {why}"),
        },
        Ok(_) => eprintln!("[workflow-live] warning: unexpected QueryResult for issues"),
        Err(why) => eprintln!("[workflow-live] warning: failed to compute issues.json: {why}"),
    }

    // 2. layout.route_report (unrouted nets, completion metrics, diagnostics)
    let route_report_path = out.join("route_report.json");
    let mut host = BenchSnapshotHost;
    let route_reply = call_on(
        session,
        grant,
        None,
        Some(&mut host),
        &mut NoOne,
        "layout.route_report",
        json!({}),
    );
    let route_payload = if route_reply["ok"] == true {
        if let Ok(parsed) = serde_json::from_value::<RouteReport>(route_reply["result"].clone()) {
            summary.unrouted_nets = Some(u32::try_from(parsed.nets_open).unwrap_or(u32::MAX));
            summary.open_connections = Some(parsed.open_connections);
        }
        &route_reply["result"]
    } else {
        eprintln!(
            "[workflow-live] warning: layout.route_report returned error: {}",
            route_reply["error"]
        );
        &route_reply
    };
    match write_pretty_json(&route_report_path, route_payload) {
        Ok(()) => {
            summary.paths.route_report_json = Some(route_report_path.to_string_lossy().into_owned())
        }
        Err(why) => eprintln!("[workflow-live] warning: failed to write route_report.json: {why}"),
    }

    // 3. fabrication.preflight
    let preflight_path = out.join("preflight.json");
    match session.engine().query(Query::Preflight { profile: None }) {
        Ok(QueryResult::Preflight(report)) => {
            summary.preflight_ready = Some(report.ready());
            summary.preflight_blocking = Some(report.blocking);
            summary.preflight_errors = Some(report.errors);
            summary.preflight_warnings = Some(report.warnings);
            summary.preflight_waived = Some(report.waived);
            summary.preflight_profile =
                (!report.profile.trim().is_empty()).then(|| report.profile.clone());
            match write_pretty_json(&preflight_path, report.as_ref()) {
                Ok(()) => {
                    summary.paths.preflight_json =
                        Some(preflight_path.to_string_lossy().into_owned())
                }
                Err(why) => {
                    eprintln!("[workflow-live] warning: failed to write preflight.json: {why}");
                }
            }
        }
        Ok(_) => eprintln!("[workflow-live] warning: unexpected QueryResult for preflight"),
        Err(why) => eprintln!("[workflow-live] warning: failed to compute preflight.json: {why}"),
    }

    summary
}

/// Append attached context-directory manifests generated by
/// [`attachments::append_attachments_to_parts`] to `brief`, bounding the total
/// byte length to `max_brief_bytes` so workflow input validation passes even on
/// large directory trees.
fn augment_brief_with_context_dirs(
    brief: &str,
    context_dirs: &[PathBuf],
    vision: bool,
    max_brief_bytes: usize,
) -> (String, attachments::AttachmentSummary) {
    let mut parts = Vec::new();
    let summary = attachments::append_attachments_to_parts(&mut parts, context_dirs, vision);
    let mut extra = String::new();
    for part in parts {
        if let Part::Text { text, .. } = part {
            if !extra.is_empty() {
                extra.push('\n');
            }
            extra.push_str(&text);
        }
    }
    if extra.is_empty() {
        return (brief.to_owned(), summary);
    }
    let sep = if brief.ends_with('\n') { "\n" } else { "\n\n" };
    let combined = format!("{brief}{sep}{extra}");
    if combined.len() <= max_brief_bytes {
        return (combined, summary);
    }
    const SUFFIX: &str = "\n... [folder manifest truncated to fit brief budget; call query assist.folder_list to inspect the full folder tree]";
    let budget = max_brief_bytes.saturating_sub(SUFFIX.len());
    let mut cut = budget.min(combined.len());
    while cut > 0 && !combined.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut bounded = combined[..cut].to_owned();
    bounded.push_str(SUFFIX);
    (bounded, summary)
}

/// Run `sparksmith-agent-bench workflow-live <BRIEF_FILE> <OUT_DIR> <MODE> [MAX_REQUESTS] [FLAGS...]`.
/// Optional flags:
/// - `--record` (write full sanitized request/response transcripts to `<OUT_DIR>/record.jsonl`)
/// - `--context-dir <DIR>` (repeatable; grant read access and attach folder manifest to initial brief)
/// - `--guided` (run in Guided mode with simulated-user `assist.ask` responder & `asks.jsonl` log)
/// - `--answers-file <JSON>` (scripted answers/persona overrides for `--guided` `assist.ask` cards)
/// - `--sovereign-max-output-tokens N`
/// - `--max-reasoning-tokens N`
/// - `--frontier-after-phase-turns PHASE=N[,PHASE=N...]`
/// - `--kv-preflight`
///
/// When `MAX_REQUESTS` is omitted or `0`/`unbounded`, runs with NO artificial request,
/// token, or wall-clock limit (matching the Desktop app's default unbounded behavior).
pub fn run_workflow_live(args: &[String]) -> Result<()> {
    let [brief_path, out_dir, mode_word, rest @ ..] = args else {
        return Err(
            "usage: sparksmith-agent-bench workflow-live BRIEF_FILE OUT_DIR MODE [MAX_REQUESTS] \
             [--record] [--context-dir DIR]... [--guided] [--answers-file JSON] \
             [--sovereign-max-output-tokens N] [--max-reasoning-tokens N] \
             [--frontier-after-phase-turns PHASE=N,...] [--kv-preflight]"
                .into(),
        );
    };
    let mut max_requests: Option<u32> = None;
    let mut cli_sovereign_max_output: Option<u32> = None;
    let mut cli_max_reasoning: Option<u32> = None;
    let mut cli_phase_turns: Option<String> = None;
    let mut run_kv_preflight = false;
    let mut record_transcript = false;
    let mut context_dirs: Vec<PathBuf> = Vec::new();
    let mut guided = false;
    let mut answers_file: Option<PathBuf> = None;
    let mut idx = 0usize;
    while idx < rest.len() {
        match rest[idx].as_str() {
            "--record" => {
                record_transcript = true;
            }
            "--context-dir" => {
                idx += 1;
                let v = rest
                    .get(idx)
                    .ok_or("--context-dir requires a directory path")?;
                let abs = std::path::absolute(Path::new(v))?;
                if !abs.exists() {
                    return Err(format!("--context-dir does not exist: {}", abs.display()).into());
                }
                context_dirs.push(abs);
            }
            "--guided" => {
                guided = true;
            }
            "--answers-file" => {
                idx += 1;
                let v = rest
                    .get(idx)
                    .ok_or("--answers-file requires a JSON file path")?;
                answers_file = Some(std::path::absolute(Path::new(v))?);
            }
            "--sovereign-max-output-tokens" => {
                idx += 1;
                let v = rest
                    .get(idx)
                    .ok_or("--sovereign-max-output-tokens requires a number")?;
                cli_sovereign_max_output = Some(v.parse()?);
            }
            "--max-reasoning-tokens" => {
                idx += 1;
                let v = rest
                    .get(idx)
                    .ok_or("--max-reasoning-tokens requires a number")?;
                cli_max_reasoning = Some(v.parse()?);
            }
            "--frontier-after-phase-turns" => {
                idx += 1;
                let v = rest
                    .get(idx)
                    .ok_or("--frontier-after-phase-turns requires PHASE=N,...")?;
                cli_phase_turns = Some(v.clone());
            }
            "--kv-preflight" => {
                run_kv_preflight = true;
            }
            word if idx == 0
                && (word == "0"
                    || word.eq_ignore_ascii_case("unbounded")
                    || word.eq_ignore_ascii_case("none")) =>
            {
                max_requests = None;
            }
            word if idx == 0 && !word.starts_with('-') => {
                max_requests = Some(word.parse()?);
            }
            other => {
                return Err(format!("unexpected workflow-live argument {other:?}").into());
            }
        }
        idx += 1;
    }
    let guided_responder = match answers_file.as_deref() {
        Some(path) => GuidedResponder::from_file(path)?,
        None => GuidedResponder::default(),
    };
    let ai_mode = parse_ai_mode(mode_word)?;
    let (ai_url, endpoint, token) = relay_env()?;
    let raw_brief = fs::read_to_string(brief_path)?;
    let out = std::path::absolute(Path::new(out_dir))?;
    fs::create_dir_all(&out)?;
    let events_path = out.join("events.jsonl");
    let _ = fs::remove_file(&events_path);
    let asks_path = out.join("asks.jsonl");
    let _ = fs::remove_file(&asks_path);

    let record_path = record_transcript.then(|| out.join("record.jsonl"));
    let record_sink = if let Some(ref path) = record_path {
        let _ = fs::remove_file(path);
        Some(Arc::new(Mutex::new(RecordSink {
            path: path.clone(),
            redactor: SecretRedactor::from_env(),
            seq: 0,
            last_system_sha256: None,
        })))
    } else {
        None
    };

    let shipped = ShippedLibrary::locate()?;
    let assist_lib = AssistLibrary::load(&shipped)?;
    let wf_dir = shipped.root().join("assist/workflows/build-board");
    let loaded = load_folder(&wf_dir, Source::Shipped)
        .map_err(|e| format!("failed to load build-board workflow: {e}"))?;

    let env_tb = ThinkingBudget::from_env()?;
    let cli_tb = ThinkingBudget {
        sovereign_max_output_tokens: cli_sovereign_max_output,
        max_reasoning_tokens: cli_max_reasoning,
    };
    let mut profile = ModelProfile::sparksmith_account(SPARKSMITH_AI_MODEL);
    profile.thinking_budget = profile
        .thinking_budget
        .merge_with(env_tb)
        .merge_with(cli_tb);
    profile.check()?;
    let run_id = new_harness_run_id();
    let mut run_cfg = RunConfig::new(&assist_lib, profile.clone(), None, None)?;
    run_cfg.ai_mode = Some(ai_mode);
    let mut escalation = EscalationPolicy::from_env()?;
    if let Some(spec) = cli_phase_turns.as_deref() {
        let parsed = EscalationPolicy::parse_phase_turns_spec(spec)?;
        let mut pol = escalation.unwrap_or_else(EscalationPolicy::hybrid_default);
        for (phase, limit) in parsed {
            pol.frontier_after_phase_turns.insert(phase, limit);
        }
        pol.check()?;
        escalation = Some(pol);
    }
    run_cfg.escalation = escalation;
    run_cfg.harness = HarnessHeaders {
        run_id: Some(run_id.clone()),
        parent_run_id: None,
        agent_role: Some(AgentRole::Coordinator),
        turn: Some(1),
        app_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        outcome: None,
        autonomy: Some(if guided { "guided" } else { "autonomous" }.to_owned()),
        extended_telemetry: true,
        stop_reason: None,
        ..HarnessHeaders::default()
    };
    run_cfg.budget = match max_requests {
        Some(n) => Budget {
            max_requests: Some(n),
            ..Budget::default()
        },
        None => Budget::default(),
    };

    let mut raw_backend = model::connect_with_key(&profile, &endpoint, Some(token.clone()))?;
    if run_kv_preflight {
        let preflight = preflight_kv_cache(raw_backend.as_mut())?;
        append_jsonl(
            &events_path,
            &json!({"kind": "kv_preflight", "report": preflight}),
        );
        if let Some(ref w) = preflight.warning {
            eprintln!("[workflow-live] {w}");
        } else {
            eprintln!(
                "[workflow-live] kv-preflight healthy: {:.1}% ({}/{} cached)",
                preflight.hit_rate_pct,
                preflight.probe2_cached_tokens,
                preflight.probe2_prompt_tokens
            );
        }
    }
    let mut backend: Box<dyn ModelBackend> = match &record_sink {
        Some(sink) => Box::new(TranscriptRecorder::new(
            raw_backend,
            Arc::clone(sink),
            "coordinator",
        )),
        None => raw_backend,
    };
    let (mut session, hub_client) = full_session()?;
    let mut grant = full_grant(&out);
    let brief = if context_dirs.is_empty() {
        raw_brief
    } else {
        attachments::merge_grant_paths(&mut grant.folders, &context_dirs);
        // Attach an empty PageStore ready for on-demand PDF reads inside granted folders.
        session.attach_documents(Some(Box::new(PageStore::new(profile.capabilities.vision))));
        let max_brief_bytes = loaded
            .workflow
            .input("brief")
            .and_then(|i| i.max.as_ref())
            .and_then(Number::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(8_192);
        let (augmented, summary) = augment_brief_with_context_dirs(
            &raw_brief,
            &context_dirs,
            profile.capabilities.vision,
            max_brief_bytes,
        );
        append_jsonl(
            &events_path,
            &json!({
                "kind": "context_dirs",
                "dirs": context_dirs.iter().map(|d| d.display().to_string()).collect::<Vec<_>>(),
                "folders": summary.folder_count,
                "pdfs": summary.pdf_count,
                "texts": summary.text_count,
                "images": summary.image_parts_attached,
                "binaries": summary.binary_count,
            }),
        );
        augmented
    };
    let shared_session = Arc::new(Mutex::new(session));
    let artifact_grant = grant.clone();

    let connect_ep = endpoint.clone();
    let connect_tok = token.clone();
    let connect_prof = profile.clone();
    let connect_sink = record_sink.clone();
    let snap_session = Arc::clone(&shared_session);
    let snap_grant = grant.clone().narrowed(&loaded.workflow.reach);
    let subagent_runtime = Arc::new(SubagentRuntime {
        connect: Arc::new(move || {
            let inner =
                model::connect_with_key(&connect_prof, &connect_ep, Some(connect_tok.clone()))?;
            Ok(match &connect_sink {
                Some(sink) => {
                    Box::new(TranscriptRecorder::new(inner, Arc::clone(sink), "subagent"))
                        as Box<dyn ModelBackend>
                }
                None => inner,
            })
        }),
        snapshot: Arc::new(move || {
            let guard = snap_session
                .lock()
                .map_err(|_| sparksmith_assist::Error::Config("session lock poisoned".into()))?;
            Ok(SubagentSnapshot {
                engine: guard.engine().fork(),
                grant: snap_grant.clone(),
                online: guard.online_source(),
            })
        }),
        candidates: Arc::new(CandidateStore::new()),
        // Candidates replay through SharedSessionDesk inside the workflow's open turn.
        apply_changeset: None,
    });
    run_cfg = run_cfg.with_subagents(subagent_runtime);

    let mut inputs = Map::new();
    inputs.insert("brief".into(), Value::String(brief));

    let started = Instant::now();
    let mut desk = SharedSessionDesk {
        session: Arc::clone(&shared_session),
        ask_mode: if run_cfg.is_guided() {
            AskMode::Guided(guided_responder)
        } else {
            AskMode::Autonomous
        },
        asks_path: Some(asks_path.clone()),
        ask_seq: 0,
    };
    let mut person = LivePerson::new(
        events_path,
        run_id.clone(),
        Arc::clone(&shared_session),
        out.clone(),
        started,
        run_cfg.is_guided(),
    );
    let cancel = AtomicBool::new(false);
    let run_result = run_workflow(
        WorkflowRun {
            loaded: &loaded,
            inputs,
            grant,
            config: &run_cfg,
            start_step: None,
        },
        backend.as_mut(),
        &mut desk,
        &mut person,
        &cancel,
    );
    let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    person.finish_stages();

    // Always dump final board, visual renders, engineering reports, and scorecard
    // whenever a project state exists — even if the workflow stopped early, hit a
    // budget limit, or returned an error.
    let mut session = shared_session
        .lock()
        .map_err(|_| "workflow session lock poisoned")?;
    let saved_path = out.join("final.sparksmith");
    let file = session.engine().to_file();
    if let Err(why) = sparksmith_io::write_project(&saved_path, &file) {
        eprintln!("[workflow-live] warning: failed to save final.sparksmith: {why}");
    }
    let checkpoints = out.join("checkpoints");
    if let Err(why) = fs::create_dir_all(&checkpoints)
        .map_err(|e| e.to_string())
        .and_then(|()| {
            sparksmith_io::write_project(&checkpoints.join("07-final.sparksmith"), &file)
                .map_err(|e| e.to_string())
        })
    {
        eprintln!("[workflow-live] warning: failed to save 07-final checkpoint: {why}");
    }

    let mut artifact_dump =
        dump_end_of_run_artifacts(&mut session, &artifact_grant, &out, record_path.as_deref());
    if asks_path.exists() {
        artifact_dump.paths.asks_jsonl = Some(asks_path.to_string_lossy().into_owned());
    }

    let project = session.engine().project();
    let scorecard = compute_board_scorecard(project, &CheckSettings::default());
    let provenance = count_part_provenance(project, hub_client.as_deref());

    let (
        end_label,
        stop_reason,
        requests,
        input_tokens,
        output_tokens,
        cached_tokens,
        kv_cache,
        tier_accounting,
    ) = match &run_result {
        Ok(outcome) => {
            let stop_reason = match &outcome.end {
                RunEnd::Done => "converged",
                RunEnd::Stopped => "user_stop",
                RunEnd::Limit { .. } => "max_steps",
                _ => "error",
            };
            (
                format!("{:?}", outcome.end),
                stop_reason,
                outcome.facts.requests,
                outcome.facts.input_tokens,
                outcome.facts.output_tokens,
                outcome.facts.cache_read_tokens,
                outcome.facts.kv_cache.clone(),
                outcome.facts.tier_accounting.clone(),
            )
        }
        Err(err) => (
            format!("Error({err})"),
            "error",
            person.total_stage_requests(),
            0,
            0,
            0,
            None,
            None,
        ),
    };

    let total_tool_calls = person.total_tool_calls;
    let tool_calls_refused = person.tool_calls_refused;
    let assist_ask_calls = person.assist_ask_calls;
    let stage_breakdown = person.stages;
    let mut collector = person.collector;
    collector.apply_board_scorecard(scorecard);
    let metrics = collector.finish(Some(stop_reason.to_owned()));
    let silence = Silence {
        after: Some(DEFAULT_TURN_METRICS_TIMEOUT),
        set_in: "agent-bench",
    };
    let _ = post_turn_metrics_with_project(&ai_url, &token, None, &metrics, silence);

    let report = BoardScoreReport {
        run_id,
        mode: mode_word.to_owned(),
        end: end_label,
        wall_ms,
        requests,
        input_tokens,
        output_tokens,
        cached_tokens,
        instances: project.instances.len(),
        placed: project.placements.len(),
        unplaced_components: scorecard.unplaced_components,
        nets: project.nets.len(),
        routed_nets: scorecard.routed_nets,
        open_nets: scorecard.open_nets,
        unrouted_nets: artifact_dump.unrouted_nets.unwrap_or(scorecard.open_nets),
        open_connections: artifact_dump
            .open_connections
            .unwrap_or(scorecard.open_nets as usize),
        erc_errors: scorecard.erc_errors,
        drc_errors: scorecard.drc_errors,
        preflight_ready: artifact_dump.preflight_ready.unwrap_or(false),
        preflight_blocking: artifact_dump.preflight_blocking.unwrap_or(0),
        preflight_errors: artifact_dump.preflight_errors.unwrap_or(0),
        preflight_warnings: artifact_dump.preflight_warnings.unwrap_or(0),
        preflight_waived: artifact_dump.preflight_waived.unwrap_or(0),
        preflight_profile: artifact_dump.preflight_profile,
        hub_parts_reused: provenance.hub_parts_reused,
        library_parts_reused: provenance.library_parts_reused,
        generated_parts: provenance.generated_parts,
        total_tool_calls,
        tool_calls_refused,
        assist_ask_calls,
        fills_total: project.fills.len(),
        fills_computed: project
            .fills
            .iter()
            .filter(|f| f.computed.is_some())
            .count(),
        blocks: project.blocks.len(),
        blueprints: project
            .blocks
            .iter()
            .filter(|b| b.blueprint.is_some())
            .count(),
        corridors: project
            .floorplan
            .layers
            .iter()
            .map(|l| l.corridors.len())
            .sum(),
        areas: project.floorplan.layers.iter().map(|l| l.areas.len()).sum(),
        subagent_count: metrics.subagent_count.unwrap_or(0),
        subagent_decision_chars: metrics.subagent_decision_chars.unwrap_or(0),
        sandbox_winner_applied: metrics.sandbox_winner_applied.unwrap_or(false),
        kv_cache,
        tier_accounting,
        stage_breakdown,
        artifacts: artifact_dump.paths,
        saved_path: saved_path.to_string_lossy().into_owned(),
    };
    let json_text = serde_json::to_string_pretty(&report)?;
    fs::write(out.join("scorecard.json"), format!("{json_text}\n"))?;
    println!("{json_text}");

    if let Err(why) = dump_timelapse_snapshots(&mut session, &out) {
        eprintln!("[workflow-live] warning: failed to dump timelapse snapshots: {why}");
    }

    match run_result {
        Ok(_) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

struct SharedTools {
    host: Arc<Mutex<(Session, Engine)>>,
    grant: Grant,
}

impl Tools for SharedTools {
    fn call(&mut self, verb: &str, input: &Value) -> Value {
        let Ok(mut guard) = self.host.lock() else {
            return sparksmith_assist::verbs::failure(
                "lock.poisoned",
                "host lock poisoned".to_owned(),
            );
        };
        let (session, engine) = &mut *guard;
        let mut host = BenchSnapshotHost;
        session.lend(engine, None, |s| {
            Agent {
                session: s,
                grant: &self.grant,
                turn: None,
                window: Some(&mut host),
                asker: &mut NoOne,
            }
            .verb(verb, input.clone())
        })
    }
}

/// Run `sparksmith-agent-bench subagent-live <BOARD_FILE> <OUT_DIR> <MODE>`.
pub fn run_subagent_live(args: &[String]) -> Result<()> {
    let [board_path, out_dir, mode_word] = args else {
        return Err("usage: sparksmith-agent-bench subagent-live BOARD_FILE OUT_DIR MODE".into());
    };
    let ai_mode = parse_ai_mode(mode_word)?;
    let (ai_url, endpoint, token) = relay_env()?;
    let out = std::path::absolute(Path::new(out_dir))?;
    fs::create_dir_all(&out)?;

    let editor_file = sparksmith_io::read_project(Path::new(board_path))?;
    let defaults = sparksmith_io::new_project::shipped()?;
    let mut engine = Engine::from_file_with(editor_file, &defaults.presets.glass_dk)?;
    engine.set_context(sparksmith_io::standards::shipped_context()?);
    let initial_rev = engine.revision();

    let session = Session::fixture(Engine::placeholder());
    let host = Arc::new(Mutex::new((session, engine)));

    let grant = full_grant(&out);
    let candidates = Arc::new(CandidateStore::new());
    let profile = ModelProfile::sparksmith_account(SPARKSMITH_AI_MODEL);
    let connect_ep = endpoint.clone();
    let connect_tok = token.clone();
    let connect_prof = profile.clone();
    let connect = Arc::new(move || {
        model::connect_with_key(&connect_prof, &connect_ep, Some(connect_tok.clone()))
    });

    let snap_host = Arc::clone(&host);
    let snap_grant = grant.clone();
    let snapshot = Arc::new(move || {
        let guard = snap_host
            .lock()
            .map_err(|_| sparksmith_assist::Error::Config("host lock poisoned".into()))?;
        let file = guard.1.to_file();
        let defaults = sparksmith_io::new_project::shipped()
            .map_err(|e| sparksmith_assist::Error::Config(e.to_string()))?;
        let mut cloned = Engine::from_file_with(file, &defaults.presets.glass_dk)
            .map_err(|e| sparksmith_assist::Error::Config(e.to_string()))?;
        if let Ok(ctx) = sparksmith_io::standards::shipped_context() {
            cloned.set_context(ctx);
        }
        Ok(SubagentSnapshot {
            engine: cloned,
            grant: snap_grant.clone(),
            online: None,
        })
    });

    let apply_host = Arc::clone(&host);
    let apply_grant = grant.clone();
    let applied_flag = Arc::new(AtomicBool::new(false));
    let applied_flag_cb = Arc::clone(&applied_flag);
    let apply_changeset = Arc::new(move |cs: &sparksmith_assist::subagent::ChangeSet| {
        let mut guard = apply_host
            .lock()
            .map_err(|_| sparksmith_assist::Error::Config("host lock poisoned".into()))?;
        let res = cs.apply_to_engine(
            &mut guard.1,
            Some(&apply_grant),
            Some("Apply winning subagent candidate"),
        )?;
        if res.applied {
            applied_flag_cb.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(res)
    });

    let runtime = Arc::new(SubagentRuntime {
        connect,
        snapshot,
        candidates: Arc::clone(&candidates),
        apply_changeset: Some(apply_changeset),
    });

    let library = ChatLibrary::locate()?;
    let run_id = new_harness_run_id();
    let mut cfg = ChatConfig::new(
        &library,
        profile.clone(),
        Budget {
            max_requests: Some(12),
            max_total_tokens: Some(1_000_000),
            max_output_tokens: Some(64_000),
            max_duration: Some(Duration::from_secs(300)),
        },
    )?
    .with_subagents(runtime);
    cfg.ai_mode = Some(ai_mode);
    cfg.harness = HarnessHeaders {
        run_id: Some(run_id.clone()),
        parent_run_id: None,
        agent_role: Some(AgentRole::Coordinator),
        turn: Some(1),
        app_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        outcome: None,
        autonomy: Some("autonomous".to_owned()),
        extended_telemetry: true,
        stop_reason: None,
        ..HarnessHeaders::default()
    };

    let mut backend = model::connect_with_key(&profile, &endpoint, Some(token.clone()))?;
    let mut tools = SharedTools {
        host: Arc::clone(&host),
        grant,
    };
    let mut history = Vec::new();
    let cancel = AtomicBool::new(false);

    let prompt = "Use `spawn_agents` in TWO steps to test parallel subagents on this board:\n\
1) First call `spawn_agents` with 3 parallel `read_only` tasks (`research`, `review`, `summarize`) to inspect the board's components, power rails, and DRC/routing status.\n\
2) Then call `spawn_agents` with 2 parallel `board_clone` tasks (role `layout_sandbox`) that each try a small legal edit (e.g. renaming the project or creating a generic block around passive parts) and return their changeset scorecards. Pick the best valid `changeset_id` and apply it via `apply_candidate`, then summarize concisely.";

    let mut groups_started: usize = 0;
    let mut groups_finished: usize = 0;
    let mut all_decisions: Vec<AgentDecision> = Vec::new();
    let mut collector = TurnMetricsCollector::new(Some(run_id.clone()), 1);
    let mut final_reply = String::new();

    let started = Instant::now();
    let outcome = chat::turn(
        &cfg,
        backend.as_mut(),
        &mut history,
        vec![Part::text(prompt)],
        &mut tools,
        &mut |ev: Event| match &ev {
            Event::SubagentGroupStarted { .. } => {
                groups_started += 1;
            }
            Event::SubagentGroupFinished { decisions, .. } => {
                groups_finished += 1;
                collector.record_subagent_group_finished(decisions);
                all_decisions.extend(decisions.iter().cloned());
            }
            Event::Text(text) => {
                final_reply = text.clone();
            }
            _ => {}
        },
        &cancel,
    );
    let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let winner_applied = applied_flag.load(std::sync::atomic::Ordering::SeqCst);
    if winner_applied {
        collector.record_sandbox_winner_applied();
    }

    let decision_chars: Vec<usize> = all_decisions
        .iter()
        .map(|d| serde_json::to_string(d).map_or(0, |s| s.len()))
        .collect();
    let decisions_total_chars: usize = decision_chars.iter().sum();

    let (scorecard, undo_restored_cleanly) = {
        let mut guard = host.lock().map_err(|_| "host lock poisoned")?;
        let sc = compute_board_scorecard(guard.1.project(), &CheckSettings::default());
        let after_rev = guard.1.revision();
        let undone = if winner_applied && after_rev != initial_rev {
            guard.1.undo().is_ok() && !guard.1.can_undo()
        } else {
            !winner_applied
        };
        (sc, undone)
    };

    let parent_messages_contain_raw_tool_trace = history.iter().any(|m| {
        serde_json::to_string(m)
            .map(|s| s.contains("raw_tool_trace"))
            .unwrap_or(false)
    });

    collector.apply_board_scorecard(scorecard);
    let metrics = collector.finish(Some("converged".to_owned()));
    let silence = Silence {
        after: Some(DEFAULT_TURN_METRICS_TIMEOUT),
        set_in: "agent-bench",
    };
    let _ = post_turn_metrics_with_project(&ai_url, &token, None, &metrics, silence);

    let report = SubagentLiveReport {
        run_id,
        mode: mode_word.to_owned(),
        wall_ms,
        requests: outcome.usage.requests,
        groups_started,
        groups_finished,
        total_subagents: all_decisions.len(),
        decision_chars,
        decisions_total_chars,
        candidates_stored: candidates.len(),
        sandbox_winner_applied: winner_applied,
        undo_restored_cleanly,
        parent_messages_contain_raw_tool_trace,
        end: format!("{:?}", outcome.end),
        reply_preview: final_reply.chars().take(400).collect(),
    };
    let json_text = serde_json::to_string_pretty(&report)?;
    fs::write(out.join("subagent_report.json"), format!("{json_text}\n"))?;
    println!("{json_text}");
    Ok(())
}

/// Walk the engine's linear undo/redo history after a completed workflow run and
/// write every atomic revision snapshot (`snapshots/step-NNN.sparksmith`) plus
/// `snapshots/manifest.json` so a full board-build timelapse MP4 can be rendered.
fn dump_timelapse_snapshots(session: &mut Session, out: &Path) -> Result<()> {
    let snap_dir = out.join("snapshots");
    fs::create_dir_all(&snap_dir)?;
    let mut steps_undone = 0usize;
    while session.engine().undo_step().is_some() {
        let rev = session.engine().revision();
        if session
            .execute(Request::Undo(RevisionParams {
                expected_revision: rev,
            }))
            .is_err()
        {
            break;
        }
        steps_undone = steps_undone.saturating_add(1);
    }

    let mut manifest: Vec<Value> = Vec::new();
    for idx in 0..=steps_undone {
        let label = session
            .engine()
            .undo_step()
            .map(|s| s.line())
            .unwrap_or_else(|| "Initial empty board".to_owned());
        let project = session.engine().project();
        let filename = format!("step-{idx:03}.sparksmith");
        let path = snap_dir.join(&filename);
        let file = session.engine().to_file();
        sparksmith_io::write_project(&path, &file)?;
        manifest.push(json!({
            "step": idx,
            "file": filename,
            "label": label,
            "instances": project.instances.len(),
            "placed": project.placements.len(),
            "nets": project.nets.len(),
            "areas": project.floorplan.layers.iter().map(|l| l.areas.len()).sum::<usize>(),
            "corridors": project.floorplan.layers.iter().map(|l| l.corridors.len()).sum::<usize>(),
            "blocks": project.blocks.len(),
            "tracks": project.tracks.len(),
            "vias": project.vias.len(),
            "fills_computed": project.fills.iter().filter(|f| f.computed.is_some()).count(),
        }));
        if idx < steps_undone {
            let rev = session.engine().revision();
            if session
                .execute(Request::Redo(RevisionParams {
                    expected_revision: rev,
                }))
                .is_err()
            {
                break;
            }
        }
    }
    fs::write(
        snap_dir.join("manifest.json"),
        format!("{}\n", serde_json::to_string_pretty(&manifest)?),
    )?;
    eprintln!(
        "[workflow-live] wrote {} timelapse snapshots to {}",
        manifest.len(),
        snap_dir.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_assist::model::record::Replay;
    use sparksmith_assist::model::{Image, Role, StopReason};
    use sparksmith_assist::usage::Usage;

    const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

    #[test]
    fn dump_end_of_run_artifacts_writes_renders_and_reports_on_empty_and_fixture_boards()
    -> Result<()> {
        let dir = tempfile::tempdir()?;

        // 1. Empty fresh project (early-stop / zero-edit board) must not panic or fail.
        let defaults = sparksmith_io::new_project::shipped()?;
        let mut empty_engine = Engine::new(&defaults.board);
        empty_engine.set_context(sparksmith_io::standards::shipped_context()?);
        let mut empty_session = Session::fixture(empty_engine);
        let empty_out = dir.path().join("empty");
        fs::create_dir_all(&empty_out)?;
        let empty_grant = full_grant(&empty_out);
        let empty_summary =
            dump_end_of_run_artifacts(&mut empty_session, &empty_grant, &empty_out, None);
        assert!(empty_summary.paths.issues_json.is_some());
        assert!(empty_summary.paths.route_report_json.is_some());
        assert!(empty_summary.paths.preflight_json.is_some());
        assert!(empty_out.join("issues.json").is_file());
        assert!(empty_out.join("route_report.json").is_file());
        assert!(empty_out.join("preflight.json").is_file());

        // 2. Populated fixture board must emit all 5 valid PNGs + all 3 JSON reports.
        let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/agent-tasks/two-header/start.sparksmith");
        let mut fixture_engine = Engine::from_file_with(
            sparksmith_io::read_project(&fixture_path)?,
            &defaults.presets.glass_dk,
        )?;
        fixture_engine.set_context(sparksmith_io::standards::shipped_context()?);
        let mut fixture_session = Session::fixture(fixture_engine);
        let fixture_out = dir.path().join("fixture");
        fs::create_dir_all(&fixture_out)?;
        let fixture_grant = full_grant(&fixture_out);
        let summary =
            dump_end_of_run_artifacts(&mut fixture_session, &fixture_grant, &fixture_out, None);

        for name in [
            "schematic.png",
            "pcb_layout_top.png",
            "pcb_copper_xray.png",
            "pcb_floorplan.png",
            "pcb_3d_iso.png",
        ] {
            let png_path = fixture_out.join("renders").join(name);
            let bytes = fs::read(&png_path)?;
            assert!(
                bytes.starts_with(PNG_MAGIC),
                "expected valid PNG header for {name}"
            );
            assert!(bytes.len() > 256, "expected non-trivial PNG for {name}");
        }
        assert!(summary.paths.schematic_png.is_some());
        assert!(summary.paths.pcb_layout_top_png.is_some());
        assert!(summary.paths.pcb_copper_xray_png.is_some());
        assert!(summary.paths.pcb_floorplan_png.is_some());
        assert!(summary.paths.pcb_3d_iso_png.is_some());
        assert!(summary.paths.issues_json.is_some());
        assert!(summary.paths.route_report_json.is_some());
        assert!(summary.paths.preflight_json.is_some());
        assert!(summary.unrouted_nets.is_some());
        assert!(summary.preflight_ready.is_some());

        let issues: Value =
            serde_json::from_str(&fs::read_to_string(fixture_out.join("issues.json"))?)?;
        assert!(
            issues["rows"].is_array(),
            "issues.json missing rows: {issues}"
        );
        let route_report: Value =
            serde_json::from_str(&fs::read_to_string(fixture_out.join("route_report.json"))?)?;
        assert!(
            route_report["nets_total"].is_number(),
            "route_report.json missing nets_total: {route_report}"
        );
        let preflight: Value =
            serde_json::from_str(&fs::read_to_string(fixture_out.join("preflight.json"))?)?;
        assert!(
            preflight["blocking"].is_number(),
            "preflight.json missing blocking: {preflight}"
        );
        Ok(())
    }

    #[test]
    fn transcript_recorder_records_requests_and_redacts_secrets() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let record_path = dir.path().join("record.jsonl");
        let fake_token = "sk-live-test-token-do-not-leak-987654";
        let sink = Arc::new(Mutex::new(RecordSink {
            path: record_path.clone(),
            redactor: SecretRedactor::from_literals([fake_token.to_owned()]),
            seq: 0,
            last_system_sha256: None,
        }));
        let reply = ModelReply {
            model: "test-model".into(),
            content: vec![Part::text(format!("echoed secret {fake_token} done"))],
            stop: StopReason::EndTurn,
            usage: Usage::default(),
            usage_estimated: false,
            relay_meta: None,
        };
        let mut recorder =
            TranscriptRecorder::new(Box::new(Replay::new(vec![reply])), sink, "coordinator");

        let huge_img = "A".repeat(1024);
        let messages = vec![Message {
            role: Role::User,
            content: vec![
                Part::text("Design a small blinky board"),
                Part::Image {
                    image: Image {
                        media_type: "image/png".into(),
                        data: huge_img,
                    },
                },
            ],
        }];
        let request = ModelRequest {
            system: "SYSTEM PROMPT",
            tools: &[],
            messages: &messages,
            max_output_tokens: 256,
            timeout: None,
            reasoning: None,
            phase: Some("qa"),
            ai_mode: Some("eu-hybrid"),
            hub_project: None,
        };
        let _ = recorder.send(&request)?;

        let recorded_text = fs::read_to_string(&record_path)?;
        assert!(
            !recorded_text.contains(fake_token),
            "record.jsonl must never contain secret tokens"
        );
        assert!(
            recorded_text.contains("[redacted]"),
            "expected secret to be redacted in record.jsonl"
        );
        assert!(
            recorded_text.contains("[image omitted: 1024 base64 bytes]"),
            "expected large base64 image payload to be omitted in record.jsonl"
        );
        let first_line = recorded_text
            .lines()
            .next()
            .ok_or("missing line in record.jsonl")?;
        let row: Value = serde_json::from_str(first_line)?;
        assert_eq!(row["seq"], 1);
        assert_eq!(row["role"], "coordinator");
        assert_eq!(row["phase"], "qa");
        assert_eq!(row["ok"], true);
        assert_eq!(row["system"], "SYSTEM PROMPT");
        Ok(())
    }

    #[test]
    fn autonomous_desk_auto_answers_assist_ask_with_recommended_defaults() -> Result<()> {
        let defaults = sparksmith_io::new_project::shipped()?;
        let mut engine = Engine::new(&defaults.board);
        engine.set_context(sparksmith_io::standards::shipped_context()?);
        let session = Arc::new(Mutex::new(Session::fixture(engine)));
        let grant = full_grant(Path::new("/tmp"));
        let mut desk = SharedSessionDesk {
            session,
            ask_mode: AskMode::Autonomous,
            asks_path: None,
            ask_seq: 0,
        };

        let ask_input = json!({
            "name": "assist.ask",
            "params": {
                "title": "A few details for your sensor board",
                "questions": [
                    {
                        "id": "power",
                        "title": "Power source",
                        "type": "single",
                        "options": [
                            {"value": "usb_c", "title": "USB-C 5V"},
                            {"value": "battery", "title": "LiPo Battery"}
                        ],
                        "recommended": "usb_c"
                    },
                    {
                        "id": "layers",
                        "title": "Layer count",
                        "type": "single",
                        "options": [
                            {"value": "2", "title": "2-layer"},
                            {"value": "4", "title": "4-layer"}
                        ]
                    }
                ]
            }
        });
        let called = desk.verb(&grant, None, "show", ask_input);
        assert_eq!(
            called.envelope["ok"], true,
            "expected auto-answered ok: {}",
            called.envelope
        );
        let result = &called.envelope["result"];
        assert_eq!(result["skipped"], true);
        assert_eq!(result["answers"]["power"], "usb_c");
        assert_eq!(result["answers"]["layers"], "2");
        let said = result["said"].as_str().unwrap_or_default();
        assert!(
            said.contains("Autonomous") && said.contains("defaults"),
            "expected clear autonomous directive in said: {said}"
        );
        Ok(())
    }

    #[test]
    fn guided_desk_logs_asks_jsonl_and_uses_answers_file_and_persona_defaults() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let answers_path = dir.path().join("answers.json");
        fs::write(
            &answers_path,
            serde_json::to_string(&json!({
                "persona": "hobbyist",
                "answers": {
                    "power": "battery"
                },
                "said": "I want LiPo battery power with a small board."
            }))?,
        )?;
        let responder = GuidedResponder::from_file(&answers_path)?;

        let defaults = sparksmith_io::new_project::shipped()?;
        let mut engine = Engine::new(&defaults.board);
        engine.set_context(sparksmith_io::standards::shipped_context()?);
        let session = Arc::new(Mutex::new(Session::fixture(engine)));
        let grant = full_grant(dir.path());
        let asks_path = dir.path().join("asks.jsonl");
        let mut desk = SharedSessionDesk {
            session,
            ask_mode: AskMode::Guided(responder),
            asks_path: Some(asks_path.clone()),
            ask_seq: 0,
        };

        let ask_input = json!({
            "name": "assist.ask",
            "params": {
                "title": "Clarify sensor board requirements",
                "questions": [
                    {
                        "id": "power",
                        "title": "Power source",
                        "type": "single",
                        "options": [
                            {"value": "usb_c", "title": "USB-C"},
                            {"value": "battery", "title": "LiPo"}
                        ],
                        "recommended": "usb_c"
                    },
                    {
                        "id": "layers",
                        "title": "Layer count",
                        "type": "single",
                        "options": [
                            {"value": "2", "title": "2-layer"},
                            {"value": "4", "title": "4-layer"}
                        ],
                        "recommended": "2"
                    },
                    {
                        "id": "notes",
                        "title": "Size preference",
                        "type": "text"
                    }
                ]
            }
        });
        let called = desk.verb(&grant, None, "show", ask_input);
        assert_eq!(called.envelope["ok"], true);
        let result = &called.envelope["result"];
        assert!(result.get("skipped").is_none());
        assert_eq!(result["card"], "guided-sim-1");
        assert_eq!(result["answers"]["power"], "battery");
        assert_eq!(result["answers"]["layers"], "2");
        assert!(
            result["answers"]["notes"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "expected simulated persona text answer: {result}"
        );
        assert_eq!(
            result["said"],
            "I want LiPo battery power with a small board."
        );

        let logged = fs::read_to_string(&asks_path)?;
        let row: Value =
            serde_json::from_str(logged.lines().next().ok_or("missing asks.jsonl row")?)?;
        assert_eq!(row["seq"], 1);
        assert_eq!(row["mode"], "guided");
        assert_eq!(row["card"]["title"], "Clarify sensor board requirements");
        assert_eq!(row["reply"]["answers"]["power"], "battery");
        Ok(())
    }

    #[test]
    fn context_dir_augments_brief_and_respects_byte_limit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let ctx = dir.path().join("hw_context");
        fs::create_dir_all(ctx.join("datasheets"))?;
        fs::write(ctx.join("README.md"), "# Board notes\n")?;
        fs::write(ctx.join("datasheets/mcu.pdf"), b"%PDF-1.4\n")?;

        let (augmented, summary) = augment_brief_with_context_dirs(
            "Design a sensor node.",
            std::slice::from_ref(&ctx),
            true,
            8_192,
        );
        assert_eq!(summary.folder_count, 1);
        assert!(augmented.contains("Design a sensor node."));
        assert!(augmented.contains("assist.folder_list"));
        assert!(augmented.contains("datasheets/mcu.pdf"));
        assert!(augmented.len() <= 8_192);

        // Tight budget truncates safely without exceeding max_brief_bytes.
        let (tight, _) = augment_brief_with_context_dirs("Short brief.", &[ctx], true, 160);
        assert!(
            tight.len() <= 160,
            "expected <= 160 bytes, got {}",
            tight.len()
        );
        assert!(tight.contains("assist.folder_list"));
        Ok(())
    }
}
