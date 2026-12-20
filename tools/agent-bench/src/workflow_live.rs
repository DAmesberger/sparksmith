//! Live `SparksmithAccount` runners for Beta 2 QA & 4-model harness tuning:
//! - `workflow-live <BRIEF_FILE> <OUT_DIR> <MODE> [MAX_REQUESTS]` — runs the real
//!   shipped 6-stage `build-board` workflow through `SPARKSMITH_AI_URL` with
//!   `ModelProfile::sparksmith_account("auto")`, `X-Sparksmith-*` headers,
//!   `extended_telemetry = true`, and live post-turn `TurnMetrics` pings.
//! - `subagent-live <BOARD_FILE> <OUT_DIR> <MODE>` — runs a real coordinator
//!   turn with `SubagentRuntime` (`spawn_agents` + `apply_candidate`), measuring
//!   empirical un-truncated `AgentDecision` char sizes, verifying 1-step atomic
//!   apply + undo, and emitting PG 18.7 `run_trees` + `TurnMetrics`.
use crate::Result;
use crate::snapshot_host::BenchSnapshotHost;
use serde::Serialize;
use serde_json::{Map, Value, json};
use sparksmith_assist::chat::{self, ChatConfig, ChatLibrary, Tools};
use sparksmith_assist::desk::{Called, Desk, Work, call_on, rehearse_on, verb_on};
use sparksmith_assist::escalation::{EscalationPolicy, TierUsageAccounting};
use sparksmith_assist::http::Silence;
use sparksmith_assist::kv_cache::{KvCacheSummary, preflight_kv_cache};
use sparksmith_assist::model::account::SPARKSMITH_AI_MODEL;
use sparksmith_assist::model::{
    self, AgentRole, AiPrivacyMode, Budget, Endpoint, HarnessHeaders, KeySource, ModelProfile,
    Part, ThinkingBudget, new_harness_run_id,
};
use sparksmith_assist::profile::AssistLibrary;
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
use sparksmith_automation::workflow::Source;
use sparksmith_automation::workflow::load::load_folder;
use sparksmith_automation::{Grant, Mode, Request, Session};
use sparksmith_core::Engine;
use sparksmith_core::layout::CheckSettings;
use sparksmith_io::shipped::ShippedLibrary;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
    erc_errors: u32,
    drc_errors: u32,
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

fn full_session() -> Result<Session> {
    let defaults = sparksmith_io::new_project::shipped()?;
    let mut engine = Engine::new(&defaults.board);
    engine.set_context(sparksmith_io::standards::shipped_context()?);
    let mut session = Session::fixture(engine);
    if let Ok(url) = std::env::var("SPARKSMITH_HUB_URL")
        && !url.trim().is_empty()
        && let Ok(client) = sparksmith_assist::registry::RegistryClient::new(url.trim(), None)
    {
        session.set_online(Some(Arc::new(client)));
    }
    Ok(session)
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

struct LivePerson {
    events_path: std::path::PathBuf,
    collector: TurnMetricsCollector,
    step_count: u32,
    /// The run's session and output folder, for the per-stage checkpoints.
    session: Arc<Mutex<Session>>,
    out: std::path::PathBuf,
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
        events_path: std::path::PathBuf,
        run_id: String,
        session: Arc<Mutex<Session>>,
        out: std::path::PathBuf,
    ) -> Self {
        Self {
            events_path,
            collector: TurnMetricsCollector::new(Some(run_id), 1),
            step_count: 0,
            session,
            out,
        }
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
                self.step_count = self.step_count.saturating_add(1);
                append_jsonl(
                    &self.events_path,
                    &json!({"kind": "step_started", "step": step, "done": done, "total": total}),
                );
                eprintln!("[workflow-live] step started: {step} ({done}/{total})");
            }
            WorkflowEvent::StepDone { step, summary, .. } => {
                append_jsonl(
                    &self.events_path,
                    &json!({"kind": "step_finished", "step": step, "summary": summary}),
                );
                eprintln!("[workflow-live] step finished: {step} — {summary}");
                self.save_checkpoint(step);
            }
            WorkflowEvent::Ended { end, .. } => {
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
            Event::Call {
                name,
                state: CallState::Running { input },
                ..
            } => {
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
}

struct SharedSessionDesk(Arc<Mutex<Session>>);

#[cfg(test)]
pub(crate) fn shared_desk_for_test(session: Arc<Mutex<Session>>) -> impl Desk {
    SharedSessionDesk(session)
}

impl Desk for SharedSessionDesk {
    fn verb(&mut self, grant: &Grant, turn: Option<&str>, verb: &str, input: Value) -> Called {
        match self.0.lock() {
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
        match self.0.lock() {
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
        match self.0.lock() {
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
        if let Ok(mut session) = self.0.lock() {
            work(&mut session);
        }
    }
}

/// Run `sparksmith-agent-bench workflow-live <BRIEF_FILE> <OUT_DIR> <MODE> [MAX_REQUESTS] [FLAGS...]`.
/// Optional flags:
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
    let mut idx = 0usize;
    while idx < rest.len() {
        match rest[idx].as_str() {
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
    let ai_mode = parse_ai_mode(mode_word)?;
    let (ai_url, endpoint, token) = relay_env()?;
    let brief = fs::read_to_string(brief_path)?;
    let out = std::path::absolute(Path::new(out_dir))?;
    fs::create_dir_all(&out)?;
    let events_path = out.join("events.jsonl");
    let _ = fs::remove_file(&events_path);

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
        autonomy: Some("autonomous".to_owned()),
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

    let mut backend = model::connect_with_key(&profile, &endpoint, Some(token.clone()))?;
    if run_kv_preflight {
        let preflight = preflight_kv_cache(backend.as_mut())?;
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
    let shared_session = Arc::new(Mutex::new(full_session()?));
    let grant = full_grant(&out);

    let connect_ep = endpoint.clone();
    let connect_tok = token.clone();
    let connect_prof = profile.clone();
    let snap_session = Arc::clone(&shared_session);
    let snap_grant = grant.clone().narrowed(&loaded.workflow.reach);
    let subagent_runtime = Arc::new(SubagentRuntime {
        connect: Arc::new(move || {
            model::connect_with_key(&connect_prof, &connect_ep, Some(connect_tok.clone()))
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

    let mut desk = SharedSessionDesk(Arc::clone(&shared_session));
    let mut person = LivePerson::new(
        events_path,
        run_id.clone(),
        Arc::clone(&shared_session),
        out.clone(),
    );
    let cancel = AtomicBool::new(false);
    let started = Instant::now();
    let outcome = run_workflow(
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
    )?;
    let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let mut session = shared_session
        .lock()
        .map_err(|_| "workflow session lock poisoned")?;
    let saved_path = out.join("final.sparksmith");
    let file = session.engine().to_file();
    sparksmith_io::write_project(&saved_path, &file)?;
    let checkpoints = out.join("checkpoints");
    fs::create_dir_all(&checkpoints)?;
    sparksmith_io::write_project(&checkpoints.join("07-final.sparksmith"), &file)?;
    dump_timelapse_snapshots(&mut session, &out)?;

    let project = session.engine().project();
    let scorecard = compute_board_scorecard(project, &CheckSettings::default());
    let stop_reason = match &outcome.end {
        RunEnd::Done => "converged",
        RunEnd::Stopped => "user_stop",
        RunEnd::Limit { .. } => "max_steps",
        _ => "error",
    };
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
        end: format!("{:?}", outcome.end),
        wall_ms,
        requests: outcome.facts.requests,
        input_tokens: outcome.facts.input_tokens,
        output_tokens: outcome.facts.output_tokens,
        cached_tokens: outcome.facts.cache_read_tokens,
        instances: project.instances.len(),
        placed: project.placements.len(),
        unplaced_components: scorecard.unplaced_components,
        nets: project.nets.len(),
        routed_nets: scorecard.routed_nets,
        open_nets: scorecard.open_nets,
        erc_errors: scorecard.erc_errors,
        drc_errors: scorecard.drc_errors,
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
        kv_cache: outcome.facts.kv_cache.clone(),
        tier_accounting: outcome.facts.tier_accounting.clone(),
        saved_path: saved_path.to_string_lossy().into_owned(),
    };
    let json_text = serde_json::to_string_pretty(&report)?;
    fs::write(out.join("scorecard.json"), format!("{json_text}\n"))?;
    println!("{json_text}");
    Ok(())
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
