//! Parallel subagent engine (`spawn_agents` + `apply_candidate`) with strict
//! isolation, hard safety caps, deterministic ERC/DRC scorecards, and atomic
//! 1-step undoable `ChangeSet` application.
//!
//! ## Architecture & Invariants
//! - **Hard safety caps:**
//!   - `MAX_CONCURRENCY = 4` via `std::thread::scope` + bounded work queue (zero unbounded threads).
//!   - `MAX_FAN_OUT = 6` (`1..=6` unique tasks per `spawn_agents` call).
//!   - `MAX_DEPTH = 1` (`spawn_agents` and `apply_candidate` are NEVER in any subagent's tool catalog).
//!   - Shared `cancel: &AtomicBool`: stopping the parent cancels every running subagent immediately.
//!   - Per-subagent turn cap: `8..=12` (default `10`, clamped to `<= 12`).
//! - **Phase 1 — `isolation: "read_only"`:**
//!   - Immutable `Arc<Document>` snapshot shared across workers; read-only `Grant` (`Class::Read`) +
//!     tool wrapper refusing all mutating verbs (`apply`, `act`, `show`).
//! - **Phase 2 — `isolation: "board_clone"`:**
//!   - Isolated cloned `Engine` / `Session` per worker; records applied mutations into a replayable
//!     [`ChangeSet`] stored in a bounded [`CandidateStore`], computes deterministic ERC/DRC +
//!     airwire [`Scorecard`], and applies any winning candidate atomically in **1 undoable step**.
//! - **KV-cache & trace isolation:**
//!   - Raw subagent `messages[]`, tool calls, and raw tool outputs NEVER enter the parent chat
//!     `messages[]`. Only structured, distilled [`AgentDecision`] envelopes return to the parent.
//!   - Works identically across `SparksmithAccount`, BYOK Anthropic/OpenAI, and local Ollama;
//!     `X-Sparksmith-*` headers (`X-Sparksmith-Agent-Role`, `X-Sparksmith-Parent-Run-Id`) are
//!     strictly scoped to `Provider::SparksmithAccount` by [`crate::model::openai::OpenAiBackend`].
use crate::model::{
    AgentRole, AiPrivacyMode, Budget, DesignPhase, HarnessHeaders, Message, ModelBackend,
    ModelProfile, ModelRequest, Part, Role, StopReason, ToolSpec, new_harness_run_id,
};
use crate::usage::Usage;
use crate::verbs::Agent;
use crate::{Error, Event, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sparksmith_automation::front::NoOne;
use sparksmith_automation::{Grant, Mode, Session};
use sparksmith_core::{Class, Engine, Operation, Project};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// Coordinator tool name for spawning parallel specialist subagents.
pub const SPAWN_AGENTS_TOOL: &str = "spawn_agents";
/// Companion coordinator tool name for atomically applying a `board_clone` candidate.
pub const APPLY_CANDIDATE_TOOL: &str = "apply_candidate";

/// Maximum parallel worker threads per `spawn_agents` fan-out.
pub const MAX_CONCURRENCY: usize = 4;
/// Maximum tasks permitted in a single `spawn_agents` call.
pub const MAX_FAN_OUT: usize = 6;
/// Maximum subagent nesting depth (subagents can never spawn subagents).
pub const MAX_DEPTH: u8 = 1;
/// Lower bound of per-subagent turn cap.
pub const MIN_SUBAGENT_TURNS: u32 = 8;
/// Default per-subagent turn cap.
pub const DEFAULT_SUBAGENT_TURNS: u32 = 10;
/// Upper bound of per-subagent turn cap.
pub const MAX_SUBAGENT_TURNS: u32 = 12;
/// Maximum characters for a single tool reply inside a subagent turn.
pub const SUBAGENT_REPLY_LIMIT_CHARS: usize = 12_000;
/// Maximum `board_clone` candidate `ChangeSet`s kept in memory per store.
pub const MAX_STORED_CANDIDATES: usize = 32;

/// Isolation mode for a spawned subagent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Isolation {
    /// Immutable snapshot of the document; mutating verbs are refused.
    ReadOnly,
    /// Sandboxed clone of the board `Engine`; mutations are captured in a replayable `ChangeSet`.
    BoardClone,
}

impl Isolation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::BoardClone => "board_clone",
        }
    }
}

/// Live execution status of a single subagent task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl SubagentStatus {
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// One specialist task requested by the coordinator via `spawn_agents`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubagentTaskSpec {
    pub id: String,
    pub role: AgentRole,
    pub isolation: Isolation,
    pub goal: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_refs: Vec<String>,
}

/// Wire input of the `spawn_agents` coordinator tool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnAgentsInput {
    pub tasks: Vec<SubagentTaskSpec>,
    #[serde(default)]
    pub max_turns: Option<u32>,
}

/// Wire input of the `apply_candidate` coordinator tool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplyCandidateInput {
    pub changeset_id: String,
    #[serde(default)]
    pub label: Option<String>,
}

/// Public task metadata emitted in [`Event::SubagentGroupStarted`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentTaskInfo {
    pub id: String,
    pub role: AgentRole,
    pub isolation: Isolation,
    pub goal: String,
}

/// Deterministic ERC/DRC + placement/preflight + routing scorecard computed on a `board_clone` sandbox.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Scorecard {
    pub erc_errors: u32,
    pub drc_errors: u32,
    #[serde(default)]
    pub unplaced_parts: u32,
    #[serde(default)]
    pub courtyard_overlaps: u32,
    #[serde(default)]
    pub outside_outline: u32,
    #[serde(default)]
    pub blocking_preflight: u32,
    pub unrouted_nets: u32,
    pub total_wire_length_mm: f64,
    pub via_count: u32,
    pub ops_count: u32,
    pub score: f64,
}

/// Compute a deterministic ERC/DRC + placement/preflight + unrouted-net scorecard for `project`.
pub fn compute_scorecard(
    project: &Project,
    check_settings: &sparksmith_core::layout::CheckSettings,
    ops_count: u32,
) -> Scorecard {
    let drafts = sparksmith_core::library::Drafts::default();
    let (erc_errors, drc_errors) = match sparksmith_core::issues::report(
        project,
        &drafts,
        &sparksmith_core::issues::IssueScope::All,
        check_settings,
    ) {
        Ok(rep) => {
            let erc = rep
                .rows
                .iter()
                .filter(|r| {
                    r.severity == sparksmith_core::issues::Severity::Error
                        && r.area == sparksmith_core::issues::IssueArea::Schematic
                })
                .count();
            let drc = rep
                .rows
                .iter()
                .filter(|r| {
                    r.severity == sparksmith_core::issues::Severity::Error
                        && r.area == sparksmith_core::issues::IssueArea::Board
                })
                .count();
            (
                u32::try_from(erc).unwrap_or(u32::MAX),
                u32::try_from(drc).unwrap_or(u32::MAX),
            )
        }
        Err(_) => (
            u32::try_from(sparksmith_core::erc::checks(project).len()).unwrap_or(u32::MAX),
            u32::try_from(sparksmith_core::layout::checks(project, check_settings).len())
                .unwrap_or(u32::MAX),
        ),
    };
    let layout_findings = sparksmith_core::layout::checks(project, check_settings);
    let board_unplaced_findings = layout_findings
        .iter()
        .filter(|f| f.code == "board.unplaced")
        .count();
    let placed_ids: BTreeSet<sparksmith_core::Id> =
        project.placements.iter().map(|p| p.instance).collect();
    let missing_placements = project
        .instances
        .iter()
        .filter(|inst| !placed_ids.contains(&inst.id))
        .count();
    let unplaced_parts =
        u32::try_from(board_unplaced_findings.max(missing_placements)).unwrap_or(u32::MAX);
    let courtyard_overlaps = u32::try_from(
        layout_findings
            .iter()
            .filter(|f| f.code == "board.courtyard_overlap")
            .count(),
    )
    .unwrap_or(u32::MAX);
    let outside_outline = u32::try_from(
        layout_findings
            .iter()
            .filter(|f| f.code == "board.outside_outline")
            .count(),
    )
    .unwrap_or(u32::MAX);
    let blocking_preflight =
        sparksmith_core::fabrication::preflight::report(project, &drafts, None, check_settings)
            .map(|r| u32::try_from(r.blocking).unwrap_or(u32::MAX))
            .unwrap_or(0);
    let airwires = sparksmith_core::layout::airwires(project);
    let unrouted_set: BTreeSet<sparksmith_core::Id> = airwires.iter().map(|(a, _)| a.net).collect();
    let unrouted_nets = u32::try_from(unrouted_set.len()).unwrap_or(u32::MAX);
    let raw_length_mm: f64 = project
        .tracks
        .iter()
        .map(|track| {
            let s = track.start_mm();
            let e = track.end_mm();
            let dx = e[0] - s[0];
            let dy = e[1] - s[1];
            dx.hypot(dy)
        })
        .sum();
    let total_wire_length_mm = (raw_length_mm * 1000.0).round() / 1000.0;
    let via_count = u32::try_from(project.vias.len()).unwrap_or(u32::MAX);
    let raw_score = 1000.0
        - f64::from(erc_errors) * 100.0
        - f64::from(drc_errors) * 50.0
        - f64::from(unplaced_parts) * 80.0
        - f64::from(courtyard_overlaps) * 60.0
        - f64::from(outside_outline) * 60.0
        - f64::from(blocking_preflight) * 40.0
        - f64::from(unrouted_nets) * 25.0
        - total_wire_length_mm * 0.1
        - f64::from(via_count);
    let score = (raw_score * 100.0).round() / 100.0;
    Scorecard {
        erc_errors,
        drc_errors,
        unplaced_parts,
        courtyard_overlaps,
        outside_outline,
        blocking_preflight,
        unrouted_nets,
        total_wire_length_mm,
        via_count,
        ops_count,
        score,
    }
}

/// Structured, distilled decision returned by a subagent to the coordinator.
///
/// Raw subagent `messages[]`, tool calls, and raw tool outputs NEVER enter the
/// parent chat transcript; only this structured `AgentDecision` envelope is
/// returned to keep the parent KV-cache clean.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentDecision {
    pub id: String,
    pub role: AgentRole,
    pub isolation: Isolation,
    pub status: SubagentStatus,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recommendations: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scorecard: Option<Scorecard>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changeset_id: Option<String>,
    pub turns_used: u32,
    /// Model token usage accumulated across all requests made by this subagent.
    #[serde(default)]
    pub usage: Usage,
    /// Total model requests attempted by this subagent (including any grace turn).
    #[serde(default)]
    pub requests_used: u32,
    /// Whether any token counts reported by this subagent were estimated.
    #[serde(default)]
    pub usage_estimated: bool,
}

/// One recorded mutating verb call inside a `board_clone` sandbox.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordedMutation {
    pub verb: String,
    pub input: Value,
}

/// Cloneable wrapper around [`Engine`] using cheap copy-on-write [`Engine::fork`].
pub struct SandboxedEngine(Engine);

impl std::fmt::Debug for SandboxedEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxedEngine")
            .field("revision", &self.0.revision())
            .finish()
    }
}

impl Clone for SandboxedEngine {
    fn clone(&self) -> Self {
        Self(self.0.fork())
    }
}

impl SandboxedEngine {
    pub fn new(engine: Engine) -> Self {
        Self(engine)
    }

    pub fn fork(&self) -> Engine {
        self.0.fork()
    }
}

/// Replayable, 1-step atomic undoable candidate patch produced by a `board_clone` subagent.
#[derive(Clone, Debug)]
pub struct ChangeSet {
    pub changeset_id: String,
    pub task_id: String,
    pub role: AgentRole,
    pub label: String,
    pub base_revision: u64,
    pub mutations: Vec<RecordedMutation>,
    pub operations: Vec<Operation>,
    pub result_engine: Option<SandboxedEngine>,
    pub scorecard: Scorecard,
}

/// Result of atomically applying a [`ChangeSet`] to a live [`Engine`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApplyResult {
    pub changeset_id: String,
    pub applied: bool,
    pub before_revision: u64,
    pub after_revision: u64,
    pub ops_count: u32,
    pub label: String,
}

impl ChangeSet {
    /// Construct a replayable [`ChangeSet`] directly from core [`Operation`]s
    /// and a computed [`Scorecard`].
    pub fn from_operations(
        task_id: impl Into<String>,
        role: AgentRole,
        base_revision: u64,
        operations: Vec<Operation>,
        scorecard: Scorecard,
    ) -> Self {
        let task_id = task_id.into();
        let changeset_id = new_changeset_id();
        let label = format!("Apply candidate: {task_id}");
        Self {
            changeset_id,
            task_id,
            role,
            label,
            base_revision,
            mutations: Vec::new(),
            operations,
            result_engine: None,
            scorecard,
        }
    }

    /// Apply this candidate atomically to `engine` in **1 undoable step**.
    ///
    /// - When direct `operations` are present (no prebuilt sandbox engine), uses
    ///   [`Engine::apply_all_hosted`].
    /// - When `result_engine` is present and `engine.revision() == base_revision`,
    ///   adopts the validated sandbox document atomically via [`Engine::adopt_built`].
    /// - When `engine` moved past `base_revision`, replays `mutations` against a
    ///   forked `Session` and adopts the validated result atomically; any refusal
    ///   leaves `engine` completely unchanged.
    pub fn apply_to_engine(
        &self,
        engine: &mut Engine,
        grant: Option<&Grant>,
        custom_label: Option<&str>,
    ) -> Result<ApplyResult> {
        let before = engine.revision();
        let effective_label = custom_label
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.label.as_str())
            .to_owned();

        if self.operations.is_empty() && self.mutations.is_empty() && self.result_engine.is_none() {
            return Ok(ApplyResult {
                changeset_id: self.changeset_id.clone(),
                applied: false,
                before_revision: before,
                after_revision: before,
                ops_count: 0,
                label: effective_label,
            });
        }

        let grouped = engine.begin_group(&effective_label).is_ok();
        let apply_res: Result<()> = (|| {
            if !self.operations.is_empty() && self.result_engine.is_none() {
                engine
                    .apply_all_hosted(
                        before,
                        self.operations.clone(),
                        sparksmith_core::Evaluators::default(),
                    )
                    .map(|_| ())
                    .map_err(|e| Error::Config(format!("candidate apply failed: {e}")))
            } else if let Some(built) = &self.result_engine
                && before == self.base_revision
            {
                engine
                    .adopt_built(before, built.fork(), "Apply subagent candidate")
                    .map_err(|e| Error::Config(format!("candidate apply failed: {e}")))
            } else if !self.mutations.is_empty() {
                let mut replayed = Session::new(engine.fork());
                let default_grant = default_sandbox_grant();
                let active_grant = grant.unwrap_or(&default_grant);
                for step in &self.mutations {
                    let mut input = step.input.clone();
                    if let Some(obj) = input.as_object_mut()
                        && obj.contains_key("expected_revision")
                    {
                        obj.insert(
                            "expected_revision".into(),
                            json!(replayed.engine().revision()),
                        );
                    }
                    let envelope = Agent {
                        session: &mut replayed,
                        grant: active_grant,
                        turn: None,
                        window: None,
                        asker: &mut NoOne,
                    }
                    .verb(&step.verb, input);
                    if envelope["ok"] != true {
                        let msg = envelope["error"]["message"]
                            .as_str()
                            .unwrap_or("replay step refused");
                        return Err(Error::Config(format!(
                            "candidate rebase failed on {}: {msg}",
                            step.verb
                        )));
                    }
                }
                let built = replayed.engine().fork();
                engine
                    .adopt_built(before, built, "Apply subagent candidate")
                    .map_err(|e| Error::Config(format!("candidate apply failed: {e}")))
            } else {
                Err(Error::Config(format!(
                    "candidate {} cannot apply at revision {before} (prepared for revision {})",
                    self.changeset_id, self.base_revision
                )))
            }
        })();
        if grouped {
            let _ = engine.end_group();
        }
        apply_res?;
        let after = engine.revision();
        Ok(ApplyResult {
            changeset_id: self.changeset_id.clone(),
            applied: after != before,
            before_revision: before,
            after_revision: after,
            ops_count: self.scorecard.ops_count,
            label: effective_label,
        })
    }
}

/// Bounded thread-safe in-memory store for `board_clone` candidate [`ChangeSet`]s.
#[derive(Debug, Default)]
pub struct CandidateStore {
    entries: Mutex<VecDeque<ChangeSet>>,
}

impl CandidateStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a candidate `ChangeSet`, evicting the oldest if at [`MAX_STORED_CANDIDATES`].
    pub fn insert(&self, changeset: ChangeSet) -> String {
        let id = changeset.changeset_id.clone();
        if let Ok(mut guard) = self.entries.lock() {
            while guard.len() >= MAX_STORED_CANDIDATES {
                let _ = guard.pop_front();
            }
            guard.push_back(changeset);
        }
        id
    }

    /// Look up a stored candidate by `changeset_id`.
    pub fn get(&self, changeset_id: &str) -> Option<ChangeSet> {
        self.entries.lock().ok().and_then(|guard| {
            guard
                .iter()
                .find(|c| c.changeset_id == changeset_id)
                .cloned()
        })
    }

    /// Remove all stored candidates (for example when opening a new document).
    pub fn clear(&self) {
        if let Ok(mut guard) = self.entries.lock() {
            guard.clear();
        }
    }

    pub fn len(&self) -> usize {
        self.entries.lock().map_or(0, |g| g.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Immutable/cloned project snapshot handed to a `spawn_agents` fan-out.
pub struct SubagentSnapshot {
    pub engine: Engine,
    pub grant: Grant,
    /// Optional online registry (`hub.sparksmith.io`) inherited from the parent
    /// session so read-only `research` and `board_clone` subagents can query
    /// Sparksmith Hub before recommending custom part generation.
    pub online: Option<Arc<dyn sparksmith_automation::session::online::OnlineSource>>,
}

/// Factory closure for creating a fresh [`ModelBackend`] per subagent worker.
pub type BackendFactory = Arc<dyn Fn() -> Result<Box<dyn ModelBackend>> + Send + Sync>;

/// Factory closure for snapshotting the live document/engine for a fan-out.
pub type SnapshotFactory = Arc<dyn Fn() -> Result<SubagentSnapshot> + Send + Sync>;

/// Optional callback to apply a [`ChangeSet`] atomically to the live document.
pub type ApplyChangesetFn = Arc<dyn Fn(&ChangeSet) -> Result<ApplyResult> + Send + Sync>;

/// Host runtime enabling parallel `spawn_agents` execution and `apply_candidate`.
#[derive(Clone)]
pub struct SubagentRuntime {
    pub connect: BackendFactory,
    pub snapshot: SnapshotFactory,
    pub candidates: Arc<CandidateStore>,
    pub apply_changeset: Option<ApplyChangesetFn>,
}

impl std::fmt::Debug for SubagentRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubagentRuntime")
            .field("candidates_stored", &self.candidates.len())
            .field("can_apply", &self.apply_changeset.is_some())
            .finish()
    }
}

/// Context inherited from the parent coordinator turn.
#[derive(Clone, Debug)]
pub struct ParentContext {
    pub profile: ModelProfile,
    pub harness: HarnessHeaders,
    pub phase: Option<DesignPhase>,
    pub ai_mode: Option<AiPrivacyMode>,
    pub hub_project: Option<String>,
    pub max_turns_override: Option<u32>,
    /// Parent run/turn budget enforced across all concurrent subagent requests.
    pub budget: Budget,
    /// Requests already consumed by the parent before this `spawn_agents` call.
    pub spent_requests: u32,
    /// Token usage already consumed by the parent before this `spawn_agents` call.
    pub spent_usage: Usage,
    /// Start instant of the parent turn/run for enforcing `budget.max_duration`.
    pub started: Option<Instant>,
}

/// Accounted result of executing `spawn_agents`, including aggregated token and
/// request usage to fold back into the parent's `Tally` and `Meter`.
#[derive(Clone, Debug)]
pub struct SpawnAgentsOutcome {
    pub envelope: Value,
    pub usage: Usage,
    pub requests: u32,
    pub usage_estimated: bool,
    pub decisions: Vec<AgentDecision>,
}

struct BudgetState {
    requests: u32,
    usage: Usage,
}

/// Thread-safe shared budget enforcer coordinating concurrent subagent workers
/// against the parent's remaining [`Budget`].
struct BudgetTracker {
    budget: Budget,
    started: Option<Instant>,
    state: Mutex<BudgetState>,
}

impl BudgetTracker {
    fn new(parent: &ParentContext) -> Self {
        Self {
            budget: parent.budget,
            started: parent.started,
            state: Mutex::new(BudgetState {
                requests: parent.spent_requests,
                usage: parent.spent_usage,
            }),
        }
    }

    fn check_exhausted_locked(&self, state: &BudgetState) -> std::result::Result<(), String> {
        if let Some(max) = self.budget.max_requests
            && state.requests >= max
        {
            return Err(format!("parent request budget exhausted ({max} requests)"));
        }
        if let Some(max) = self.budget.max_duration
            && self.started.is_some_and(|s| s.elapsed() >= max)
        {
            return Err(format!(
                "parent duration budget exhausted ({}s)",
                max.as_secs()
            ));
        }
        if let Some(max) = self.budget.max_output_tokens
            && state.usage.output_tokens >= max
        {
            return Err(format!(
                "parent output token budget exhausted ({max} output tokens)"
            ));
        }
        if let Some(max) = self.budget.max_total_tokens {
            let used = state
                .usage
                .prompt()
                .saturating_add(state.usage.output_tokens);
            if used >= max {
                return Err(format!(
                    "parent total token budget exhausted ({max} tokens)"
                ));
            }
        }
        Ok(())
    }

    fn check_exhausted(&self) -> std::result::Result<(), String> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.check_exhausted_locked(&guard)
    }

    /// Atomically checks remaining parent budget and reserves one request slot
    /// before a subagent dispatches a model request. Returns the clamped
    /// `max_output_tokens` and optional remaining duration cap.
    fn try_reserve_request(
        &self,
        desired_max_output: u32,
    ) -> std::result::Result<(u32, Option<Duration>), String> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.check_exhausted_locked(&guard)?;

        let mut max_output = desired_max_output;
        if let Some(max) = self.budget.max_output_tokens {
            let left = max.saturating_sub(guard.usage.output_tokens);
            if left == 0 {
                return Err(format!(
                    "parent output token budget exhausted ({max} output tokens)"
                ));
            }
            if let Ok(left_u32) = u32::try_from(left) {
                max_output = max_output.min(left_u32);
            }
        }
        if let Some(max) = self.budget.max_total_tokens {
            let used = guard
                .usage
                .prompt()
                .saturating_add(guard.usage.output_tokens);
            let left = max.saturating_sub(used);
            if left == 0 {
                return Err(format!(
                    "parent total token budget exhausted ({max} tokens)"
                ));
            }
            if let Ok(left_u32) = u32::try_from(left) {
                max_output = max_output.min(left_u32);
            }
        }
        if max_output == 0 {
            return Err("parent token budget leaves no room for output tokens".into());
        }

        let remaining_duration = match (self.budget.max_duration, self.started) {
            (Some(max), Some(s)) => {
                let left = max.saturating_sub(s.elapsed());
                if left.is_zero() {
                    return Err(format!(
                        "parent duration budget exhausted ({}s)",
                        max.as_secs()
                    ));
                }
                Some(left)
            }
            _ => None,
        };

        guard.requests = guard.requests.saturating_add(1);
        Ok((max_output, remaining_duration))
    }

    fn record_usage(&self, usage: &Usage) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.usage.add(usage);
    }
}

/// Resolve and clamp per-subagent turn cap into `8..=12` (default `10`).
pub fn resolve_turn_cap(requested: Option<u32>) -> u32 {
    requested
        .unwrap_or(DEFAULT_SUBAGENT_TURNS)
        .clamp(MIN_SUBAGENT_TURNS, MAX_SUBAGENT_TURNS)
}

/// JSON tool specification for the coordinator's `spawn_agents` tool.
pub fn spawn_agents_tool_spec() -> ToolSpec {
    ToolSpec {
        name: SPAWN_AGENTS_TOOL.into(),
        description: "Spawn 1 to 6 parallel specialist subagents (up to 4 concurrent) in \
                      `read_only` or `board_clone` isolation. Each specialist runs its own \
                      bounded tool loop and returns a structured AgentDecision (with deterministic \
                      ERC/DRC scorecard and replayable changeset_id for board_clone candidates)."
            .into(),
        input_schema: json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["tasks"],
            "properties": {
                "tasks": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_FAN_OUT,
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["id", "role", "isolation", "goal"],
                        "properties": {
                            "id": {
                                "type": "string",
                                "description": "Unique task identifier within this fan-out."
                            },
                            "role": {
                                "type": "string",
                                "enum": ["research", "part_author", "review", "layout_sandbox", "summarize"]
                            },
                            "isolation": {
                                "type": "string",
                                "enum": ["read_only", "board_clone"]
                            },
                            "goal": {
                                "type": "string",
                                "description": "Focused engineering objective for this specialist."
                            },
                            "context_refs": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Optional context references (refdes, nets, issue codes, datasheet pages)."
                            }
                        }
                    }
                },
                "max_turns": {
                    "type": "integer",
                    "minimum": MIN_SUBAGENT_TURNS,
                    "maximum": MAX_SUBAGENT_TURNS,
                    "description": "Optional per-subagent turn cap (default 10, clamped to 8..=12)."
                }
            }
        }),
    }
}

/// JSON tool specification for the coordinator's `apply_candidate` companion tool.
pub fn apply_candidate_tool_spec() -> ToolSpec {
    ToolSpec {
        name: APPLY_CANDIDATE_TOOL.into(),
        description: "Atomically apply a winning `board_clone` subagent candidate ChangeSet \
                      to the live project in 1 undoable step."
            .into(),
        input_schema: json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["changeset_id"],
            "properties": {
                "changeset_id": {
                    "type": "string",
                    "description": "The changeset_id returned by a board_clone subagent in spawn_agents."
                },
                "label": {
                    "type": "string",
                    "description": "Optional undo step label."
                }
            }
        }),
    }
}

/// Append `spawn_agents` and `apply_candidate` to a coordinator tool catalog
/// if they are not already present.
pub fn append_subagent_tools(tools: &mut Vec<ToolSpec>) {
    if !tools.iter().any(|t| t.name == SPAWN_AGENTS_TOOL) {
        tools.push(spawn_agents_tool_spec());
    }
    if !tools.iter().any(|t| t.name == APPLY_CANDIDATE_TOOL) {
        tools.push(apply_candidate_tool_spec());
    }
}

/// Tool catalog exposed to a subagent: NEVER contains `spawn_agents` or
/// `apply_candidate` (`MAX_DEPTH = 1`), and restricts `read_only` workers to
/// strictly read-only verbs (`find`, `describe`, `query`, and `read_only` `script`).
pub fn subagent_tools_for(isolation: Isolation) -> Vec<ToolSpec> {
    let allowed: &[&str] = match isolation {
        Isolation::ReadOnly => &[
            crate::verbs::FIND,
            crate::verbs::DESCRIBE,
            crate::verbs::QUERY,
            crate::verbs::SCRIPT,
        ],
        Isolation::BoardClone => &[
            crate::verbs::FIND,
            crate::verbs::DESCRIBE,
            crate::verbs::QUERY,
            crate::verbs::APPLY,
            crate::verbs::ACT,
            crate::verbs::SCRIPT,
        ],
    };
    crate::verbs::tools()
        .into_iter()
        .filter(|spec| {
            allowed.contains(&spec.name.as_str())
                && spec.name != SPAWN_AGENTS_TOOL
                && spec.name != APPLY_CANDIDATE_TOOL
        })
        .collect()
}

/// Restrict `grant` to strictly read-only (`Class::Read`) across every module.
pub fn read_only_grant(base: &Grant) -> Grant {
    let mut modules = BTreeMap::new();
    for (module, class) in &base.modules {
        modules.insert(module.clone(), (*class).min(Class::Read));
    }
    Grant {
        mode: Mode::AutoAllowEdits,
        folders: Vec::new(),
        modules,
        reach: Some(Vec::new()),
        entries: Vec::new(),
    }
}

/// Restrict `grant` for a `board_clone` sandbox: allows document edits/reads
/// inside the isolated clone, with zero filesystem/network/window side effects.
pub fn sandbox_grant(base: &Grant) -> Grant {
    let mut modules = BTreeMap::new();
    for (module, class) in &base.modules {
        if module == "view" {
            continue;
        }
        modules.insert(module.clone(), (*class).min(Class::Edit));
    }
    Grant {
        mode: Mode::AutoAllowEdits,
        folders: Vec::new(),
        modules,
        reach: Some(Vec::new()),
        entries: Vec::new(),
    }
}

fn default_sandbox_grant() -> Grant {
    let mut modules = BTreeMap::new();
    for module in sparksmith_core::permission::MODULES {
        if module.id != "view" {
            modules.insert(module.id.to_owned(), Class::Edit);
        }
    }
    Grant {
        mode: Mode::AutoAllowEdits,
        folders: Vec::new(),
        modules,
        reach: Some(Vec::new()),
        entries: Vec::new(),
    }
}

/// Validate a parsed [`SpawnAgentsInput`] against all hard safety caps.
pub fn validate_spawn_input(input: &SpawnAgentsInput) -> std::result::Result<(), (String, String)> {
    if input.tasks.is_empty() {
        return Err((
            "subagent.empty_tasks".into(),
            "spawn_agents requires at least 1 task.".into(),
        ));
    }
    if input.tasks.len() > MAX_FAN_OUT {
        return Err((
            "subagent.max_fan_out".into(),
            format!(
                "spawn_agents accepts at most {MAX_FAN_OUT} tasks per call (got {}).",
                input.tasks.len()
            ),
        ));
    }
    let mut seen_ids = HashSet::with_capacity(input.tasks.len());
    for task in &input.tasks {
        let id = task.id.trim();
        if id.is_empty() {
            return Err((
                "subagent.invalid_id".into(),
                "every subagent task must have a non-empty id.".into(),
            ));
        }
        if !seen_ids.insert(id.to_owned()) {
            return Err((
                "subagent.duplicate_id".into(),
                format!("duplicate subagent task id {id:?} in spawn_agents."),
            ));
        }
        if !task.role.is_specialist() {
            return Err((
                "subagent.invalid_role".into(),
                format!(
                    "task {id:?} cannot use role \"coordinator\"; choose research, part_author, review, layout_sandbox, or summarize."
                ),
            ));
        }
        if task.goal.trim().is_empty() {
            return Err((
                "subagent.empty_goal".into(),
                format!("task {id:?} must specify a non-empty goal."),
            ));
        }
    }
    Ok(())
}

/// Parse & execute a `spawn_agents` coordinator tool call, streaming live
/// `Event::Subagent*` notifications on `events` and returning the transport
/// envelope (`{"ok": true, "result": {"group_id", "decisions"}}` or structured refusal).
pub fn execute_spawn_agents(
    raw_input: &Value,
    parent: &ParentContext,
    runtime: &SubagentRuntime,
    events: &mut dyn FnMut(Event),
    cancel: &AtomicBool,
) -> Value {
    execute_spawn_agents_accounted(raw_input, parent, runtime, events, cancel).envelope
}

/// Parse & execute a `spawn_agents` coordinator tool call, returning both the
/// transport envelope and the aggregated token/request usage across all spawned
/// subagents so the parent can fold them into its [`crate::usage::Tally`] and
/// [`crate::Meter`].
pub fn execute_spawn_agents_accounted(
    raw_input: &Value,
    parent: &ParentContext,
    runtime: &SubagentRuntime,
    events: &mut dyn FnMut(Event),
    cancel: &AtomicBool,
) -> SpawnAgentsOutcome {
    let refuse = |code: &str, message: String| SpawnAgentsOutcome {
        envelope: crate::verbs::failure(code, message),
        usage: Usage::default(),
        requests: 0,
        usage_estimated: false,
        decisions: Vec::new(),
    };
    let parsed: SpawnAgentsInput = match serde_json::from_value(raw_input.clone()) {
        Ok(parsed) => parsed,
        Err(err) => {
            return refuse(
                "subagent.invalid_input",
                format!("invalid spawn_agents arguments: {err}"),
            );
        }
    };
    if let Err((code, message)) = validate_spawn_input(&parsed) {
        return refuse(&code, message);
    }
    if cancel.load(Ordering::Relaxed) {
        return refuse(
            "subagent.cancelled",
            "Not run: the parent turn was stopped.".into(),
        );
    }
    let tracker = BudgetTracker::new(parent);
    if let Err(why) = tracker.check_exhausted() {
        return refuse("subagent.budget_exceeded", format!("Not run: {why}."));
    }
    let snapshot = match (runtime.snapshot)() {
        Ok(snap) => snap,
        Err(err) => {
            return refuse(
                "subagent.snapshot_failed",
                format!("could not snapshot project for subagents: {err}"),
            );
        }
    };
    if cancel.load(Ordering::Relaxed) {
        return refuse(
            "subagent.cancelled",
            "Not run: the parent turn was stopped.".into(),
        );
    }

    let group_id = new_group_id();
    let max_turns = parent
        .max_turns_override
        .map(|n| n.clamp(1, MAX_SUBAGENT_TURNS))
        .unwrap_or_else(|| resolve_turn_cap(parsed.max_turns));
    let task_infos: Vec<SubagentTaskInfo> = parsed
        .tasks
        .iter()
        .map(|t| SubagentTaskInfo {
            id: t.id.clone(),
            role: t.role,
            isolation: t.isolation,
            goal: t.goal.clone(),
        })
        .collect();
    events(Event::SubagentGroupStarted {
        group_id: group_id.clone(),
        tasks: task_infos,
    });

    let decisions = run_fan_out_inner(
        &group_id,
        &parsed.tasks,
        max_turns,
        parent,
        snapshot,
        runtime,
        &tracker,
        events,
        cancel,
    );

    let mut total_usage = Usage::default();
    let mut total_requests: u32 = 0;
    let mut usage_estimated = false;
    for decision in &decisions {
        total_usage.add(&decision.usage);
        total_requests = total_requests.saturating_add(decision.requests_used);
        usage_estimated |= decision.usage_estimated;
    }

    events(Event::SubagentGroupFinished {
        group_id: group_id.clone(),
        decisions: decisions.clone(),
    });

    let envelope = json!({
        "ok": true,
        "result": {
            "group_id": group_id,
            "decisions": decisions,
        }
    });
    SpawnAgentsOutcome {
        envelope,
        usage: total_usage,
        requests: total_requests,
        usage_estimated,
        decisions,
    }
}

/// Execute an `apply_candidate` coordinator tool call.
pub fn execute_apply_candidate(raw_input: &Value, runtime: &SubagentRuntime) -> Value {
    let parsed: ApplyCandidateInput = match serde_json::from_value(raw_input.clone()) {
        Ok(parsed) => parsed,
        Err(err) => {
            return crate::verbs::failure(
                "subagent.invalid_input",
                format!("invalid apply_candidate arguments: {err}"),
            );
        }
    };
    let Some(mut changeset) = runtime.candidates.get(parsed.changeset_id.trim()) else {
        return crate::verbs::failure(
            "subagent.candidate_not_found",
            format!(
                "no stored candidate with changeset_id {:?}",
                parsed.changeset_id
            ),
        );
    };
    if let Some(label) = parsed
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        changeset.label = label.to_owned();
    }
    let Some(apply_fn) = &runtime.apply_changeset else {
        return crate::verbs::failure(
            "subagent.apply_unavailable",
            "this host does not support live candidate application via apply_candidate".into(),
        );
    };
    match apply_fn(&changeset) {
        Ok(outcome) => json!({ "ok": true, "result": outcome }),
        Err(err) => crate::verbs::failure("subagent.apply_failed", err.to_string()),
    }
}

/// Execute an `apply_candidate` coordinator tool call during a workflow run.
///
/// Uses `runtime.apply_changeset` when the host provided one; otherwise dry-runs
/// the candidate's recorded mutations on a forked session and replays them
/// through `desk` inside the workflow's open `turn` so the entire workflow
/// remains one undoable step.
pub(crate) fn execute_apply_candidate_on_desk(
    raw_input: &Value,
    runtime: &SubagentRuntime,
    desk: &mut dyn crate::desk::Desk,
    grant: &Grant,
    turn: Option<&str>,
) -> Value {
    if runtime.apply_changeset.is_some() {
        return execute_apply_candidate(raw_input, runtime);
    }
    let parsed: ApplyCandidateInput = match serde_json::from_value(raw_input.clone()) {
        Ok(parsed) => parsed,
        Err(err) => {
            return crate::verbs::failure(
                "subagent.invalid_input",
                format!("invalid apply_candidate arguments: {err}"),
            );
        }
    };
    let Some(changeset) = runtime.candidates.get(parsed.changeset_id.trim()) else {
        return crate::verbs::failure(
            "subagent.candidate_not_found",
            format!(
                "no stored candidate with changeset_id {:?}",
                parsed.changeset_id
            ),
        );
    };
    let effective_label = parsed
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(changeset.label.as_str())
        .to_owned();
    let Some((before_rev, forked)) =
        crate::desk::with(desk, |s| (s.engine().revision(), s.engine().fork()))
    else {
        return crate::verbs::failure(
            "subagent.apply_failed",
            "the workflow session ended before candidate could be applied".into(),
        );
    };
    if changeset.mutations.is_empty() {
        if !changeset.operations.is_empty() {
            return crate::verbs::failure(
                "subagent.apply_unavailable",
                "this host requires recorded verb mutations or an apply_changeset callback".into(),
            );
        }
        return json!({
            "ok": true,
            "result": ApplyResult {
                changeset_id: changeset.changeset_id,
                applied: false,
                before_revision: before_rev,
                after_revision: before_rev,
                ops_count: 0,
                label: effective_label,
            }
        });
    }
    // Verify atomicity on an isolated fork before touching the live session.
    let dry_online = crate::desk::with(desk, |s| s.online_source()).flatten();
    let mut dry = Session::new(forked);
    if let Some(online) = dry_online {
        dry.set_online(Some(online));
    }
    for step in &changeset.mutations {
        let mut input = step.input.clone();
        if let Some(obj) = input.as_object_mut()
            && obj.contains_key("expected_revision")
        {
            obj.insert("expected_revision".into(), json!(dry.engine().revision()));
        }
        let envelope = Agent {
            session: &mut dry,
            grant,
            turn: None,
            window: None,
            asker: &mut NoOne,
        }
        .verb(&step.verb, input);
        if envelope["ok"] != true {
            let msg = envelope["error"]["message"]
                .as_str()
                .unwrap_or("candidate replay step refused");
            return crate::verbs::failure(
                "subagent.apply_failed",
                format!("candidate rebase failed on {}: {msg}", step.verb),
            );
        }
    }
    // Replay onto the live desk inside the workflow's open turn.
    let mut after_rev = before_rev;
    for step in &changeset.mutations {
        let mut input = step.input.clone();
        if let Some(obj) = input.as_object_mut()
            && obj.contains_key("expected_revision")
        {
            let cur_rev = crate::desk::with(desk, |s| s.engine().revision()).unwrap_or(after_rev);
            obj.insert("expected_revision".into(), json!(cur_rev));
        }
        let called = desk.verb(grant, turn, &step.verb, input);
        if called.envelope["ok"] != true {
            let msg = called.envelope["error"]["message"]
                .as_str()
                .unwrap_or("candidate apply step refused");
            return crate::verbs::failure(
                "subagent.apply_failed",
                format!("candidate apply failed on {}: {msg}", step.verb),
            );
        }
        after_rev = called.after;
    }
    json!({
        "ok": true,
        "result": ApplyResult {
            changeset_id: changeset.changeset_id,
            applied: after_rev != before_rev,
            before_revision: before_rev,
            after_revision: after_rev,
            ops_count: changeset.scorecard.ops_count,
            label: effective_label,
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn run_fan_out_inner(
    group_id: &str,
    tasks: &[SubagentTaskSpec],
    max_turns: u32,
    parent: &ParentContext,
    snapshot: SubagentSnapshot,
    runtime: &SubagentRuntime,
    budget_tracker: &BudgetTracker,
    events: &mut dyn FnMut(Event),
    cancel: &AtomicBool,
) -> Vec<AgentDecision> {
    let worker_count = tasks.len().min(MAX_CONCURRENCY);
    let base_revision = snapshot.engine.revision();
    let check_settings = *snapshot.engine.check_settings();
    let base_grant = Arc::new(snapshot.grant);
    let online = snapshot.online;

    // Prepare one cheap copy-on-write forked Engine per task (at most MAX_FAN_OUT = 6)
    // so each worker owns its isolated Engine without requiring Sync on Engine.
    let queue: Mutex<VecDeque<(usize, &SubagentTaskSpec, Engine)>> = Mutex::new(
        tasks
            .iter()
            .enumerate()
            .map(|(idx, task)| (idx, task, snapshot.engine.fork()))
            .collect(),
    );
    let results: Mutex<Vec<Option<AgentDecision>>> = Mutex::new(vec![None; tasks.len()]);

    let (ev_tx, ev_rx) = mpsc::channel::<Event>();

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let queue = &queue;
            let results = &results;
            let ev_tx = ev_tx.clone();
            let base_grant = Arc::clone(&base_grant);
            let online = online.clone();
            scope.spawn(move || {
                loop {
                    let next = match queue.lock() {
                        Ok(mut q) => q.pop_front(),
                        Err(_) => None,
                    };
                    let Some((idx, task, task_engine)) = next else {
                        break;
                    };
                    if cancel.load(Ordering::Relaxed) {
                        let decision = cancelled_decision(task, 0, Usage::default(), 0, false);
                        let _ = ev_tx.send(Event::SubagentTaskUpdated {
                            group_id: group_id.to_owned(),
                            task_id: task.id.clone(),
                            status: SubagentStatus::Cancelled,
                            turns_used: 0,
                            summary: Some(decision.summary.clone()),
                            scorecard: None,
                            changeset_id: None,
                        });
                        if let Ok(mut out) = results.lock()
                            && let Some(slot) = out.get_mut(idx)
                        {
                            *slot = Some(decision);
                        }
                        continue;
                    }
                    if let Err(why) = budget_tracker.check_exhausted() {
                        let decision = AgentDecision {
                            id: task.id.clone(),
                            role: task.role,
                            isolation: task.isolation,
                            status: SubagentStatus::Failed,
                            summary: format!("Not run: {why}."),
                            findings: Vec::new(),
                            recommendations: Vec::new(),
                            scorecard: None,
                            changeset_id: None,
                            turns_used: 0,
                            usage: Usage::default(),
                            requests_used: 0,
                            usage_estimated: false,
                        };
                        let _ = ev_tx.send(Event::SubagentTaskUpdated {
                            group_id: group_id.to_owned(),
                            task_id: task.id.clone(),
                            status: SubagentStatus::Failed,
                            turns_used: 0,
                            summary: Some(decision.summary.clone()),
                            scorecard: None,
                            changeset_id: None,
                        });
                        if let Ok(mut out) = results.lock()
                            && let Some(slot) = out.get_mut(idx)
                        {
                            *slot = Some(decision);
                        }
                        continue;
                    }
                    let _ = ev_tx.send(Event::SubagentTaskUpdated {
                        group_id: group_id.to_owned(),
                        task_id: task.id.clone(),
                        status: SubagentStatus::Running,
                        turns_used: 0,
                        summary: None,
                        scorecard: None,
                        changeset_id: None,
                    });
                    let decision = run_single_subagent(
                        group_id,
                        task,
                        max_turns,
                        parent,
                        task_engine,
                        base_revision,
                        &check_settings,
                        &base_grant,
                        online.clone(),
                        runtime,
                        budget_tracker,
                        &ev_tx,
                        cancel,
                    );
                    let _ = ev_tx.send(Event::SubagentTaskUpdated {
                        group_id: group_id.to_owned(),
                        task_id: task.id.clone(),
                        status: decision.status,
                        turns_used: decision.turns_used,
                        summary: Some(decision.summary.clone()),
                        scorecard: decision.scorecard.clone(),
                        changeset_id: decision.changeset_id.clone(),
                    });
                    if let Ok(mut out) = results.lock()
                        && let Some(slot) = out.get_mut(idx)
                    {
                        *slot = Some(decision);
                    }
                }
            });
        }
        // Drop the parent's sender so `ev_rx` closes as soon as every worker exits.
        drop(ev_tx);
        while let Ok(event) = ev_rx.recv() {
            events(event);
        }
    });

    let collected = results
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    collected
        .into_iter()
        .enumerate()
        .map(|(idx, opt)| {
            opt.unwrap_or_else(|| {
                let task = &tasks[idx];
                AgentDecision {
                    id: task.id.clone(),
                    role: task.role,
                    isolation: task.isolation,
                    status: SubagentStatus::Failed,
                    summary: "subagent terminated without producing a decision".into(),
                    findings: Vec::new(),
                    recommendations: Vec::new(),
                    scorecard: None,
                    changeset_id: None,
                    turns_used: 0,
                    usage: Usage::default(),
                    requests_used: 0,
                    usage_estimated: false,
                }
            })
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn run_single_subagent(
    group_id: &str,
    task: &SubagentTaskSpec,
    max_turns: u32,
    parent: &ParentContext,
    sandbox_engine: Engine,
    base_revision: u64,
    check_settings: &sparksmith_core::layout::CheckSettings,
    base_grant: &Grant,
    online: Option<Arc<dyn sparksmith_automation::session::online::OnlineSource>>,
    runtime: &SubagentRuntime,
    budget_tracker: &BudgetTracker,
    ev_tx: &mpsc::Sender<Event>,
    cancel: &AtomicBool,
) -> AgentDecision {
    let mut backend = match (runtime.connect)() {
        Ok(b) => b,
        Err(err) => {
            return AgentDecision {
                id: task.id.clone(),
                role: task.role,
                isolation: task.isolation,
                status: SubagentStatus::Failed,
                summary: format!("could not connect model backend: {err}"),
                findings: Vec::new(),
                recommendations: Vec::new(),
                scorecard: None,
                changeset_id: None,
                turns_used: 0,
                usage: Usage::default(),
                requests_used: 0,
                usage_estimated: false,
            };
        }
    };

    let child_run_id = new_harness_run_id();
    let parent_run_id = parent
        .harness
        .run_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| Some(group_id.to_owned()));

    let mut session = Session::new(sandbox_engine);
    if let Some(online) = online {
        session.set_online(Some(online));
    }
    let sandbox_start_rev = session.engine().revision();
    let grant = match task.isolation {
        Isolation::ReadOnly => read_only_grant(base_grant),
        Isolation::BoardClone => sandbox_grant(base_grant),
    };
    let tools = subagent_tools_for(task.isolation);
    let system = subagent_system_prompt();
    let mut messages = vec![Message {
        role: Role::User,
        content: vec![Part::text(subagent_user_prompt(task))],
    }];

    let mut recorded_mutations: Vec<RecordedMutation> = Vec::new();
    let mut ops_count: u32 = 0;
    let mut turns_used: u32 = 0;
    let mut requests_used: u32 = 0;
    let mut usage = Usage::default();
    let mut usage_estimated = false;
    let mut final_text = String::new();
    let mut status = SubagentStatus::Completed;
    let mut inspect_dedupe = crate::chat::InspectDedupe::default();
    let mut ended_with_tool_calls = false;
    let started = Instant::now();
    let max_duration = Duration::from_secs(300);

    let apply_sovereign_cap = parent.profile.provider == crate::model::Provider::OpenAiCompatible
        || parent.ai_mode == Some(AiPrivacyMode::EuSovereign);
    let effective_thinking = if parent.profile.thinking_budget.is_empty() && apply_sovereign_cap {
        crate::model::ThinkingBudget::sovereign_default()
    } else {
        parent.profile.thinking_budget
    };
    let subagent_max_output = effective_thinking
        .effective_max_output(parent.profile.output.per_request, apply_sovereign_cap);
    let subagent_reasoning = if apply_sovereign_cap || task.isolation == Isolation::ReadOnly {
        Some(crate::model::reasoning::Reasoning::Low)
    } else {
        None
    };

    loop {
        if cancel.load(Ordering::Relaxed) {
            return cancelled_decision(task, turns_used, usage, requests_used, usage_estimated);
        }
        if turns_used >= max_turns {
            // Grant 1 final tool-free JSON grace turn so a subagent that hit
            // its turn cap while gathering data still emits a clean structured
            // decision rather than throwing away all collected findings — only
            // when the parent's remaining budget permits an extra request.
            if ended_with_tool_calls
                && started.elapsed() < max_duration
                && let Ok((grace_max_output, budget_timeout)) =
                    budget_tracker.try_reserve_request(subagent_max_output.min(1_536))
            {
                requests_used = requests_used.saturating_add(1);
                let local_timeout = max_duration.saturating_sub(started.elapsed());
                let timeout = Some(budget_timeout.map_or(local_timeout, |t| local_timeout.min(t)));
                messages.push(Message {
                    role: Role::User,
                    content: vec![Part::text(
                        "Turn cap reached. Do not call any tools. Respond now with a single JSON object summarizing everything gathered so far: {\"summary\": \"...\", \"findings\": [...], \"recommendations\": [...]}",
                    )],
                });
                let mut grace_harness = parent.harness.clone();
                grace_harness.run_id = Some(child_run_id.clone());
                grace_harness.parent_run_id = parent_run_id.clone();
                grace_harness.agent_role = Some(task.role);
                grace_harness.turn = Some(turns_used.saturating_add(1));
                backend.set_harness_headers(grace_harness);
                let grace_req = ModelRequest {
                    system,
                    tools: &[],
                    messages: &messages,
                    max_output_tokens: grace_max_output,
                    timeout,
                    reasoning: Some(crate::model::reasoning::Reasoning::Low),
                    phase: parent.phase.map(DesignPhase::as_header),
                    ai_mode: parent.ai_mode.map(AiPrivacyMode::as_header),
                    hub_project: parent.hub_project.as_deref(),
                };
                if let Ok(grace_reply) = backend.stream(&grace_req, &mut |_| {}, cancel) {
                    usage.add(&grace_reply.usage);
                    usage_estimated |= grace_reply.usage_estimated;
                    budget_tracker.record_usage(&grace_reply.usage);
                    if grace_reply.stop == StopReason::Stopped || cancel.load(Ordering::Relaxed) {
                        return cancelled_decision(
                            task,
                            turns_used,
                            usage,
                            requests_used,
                            usage_estimated,
                        );
                    }
                    let grace_parts: Vec<&str> = grace_reply
                        .content
                        .iter()
                        .filter_map(|p| match p {
                            Part::Text { text, .. } if !text.trim().is_empty() => {
                                Some(text.as_str())
                            }
                            _ => None,
                        })
                        .collect();
                    if !grace_parts.is_empty() {
                        final_text = grace_parts.join("\n\n");
                    }
                }
            }
            if final_text.trim().is_empty() {
                final_text =
                    format!("Reached subagent turn cap ({max_turns} turns) before final answer.");
            }
            break;
        }
        if started.elapsed() >= max_duration {
            status = SubagentStatus::Failed;
            final_text = "Subagent timed out before completing its goal.".into();
            break;
        }

        let (req_max_output, budget_timeout) =
            match budget_tracker.try_reserve_request(subagent_max_output) {
                Ok(allowance) => allowance,
                Err(why) => {
                    status = SubagentStatus::Failed;
                    if final_text.trim().is_empty() {
                        final_text = format!("Subagent stopped: {why}.");
                    }
                    break;
                }
            };
        requests_used = requests_used.saturating_add(1);
        turns_used = turns_used.saturating_add(1);
        let mut child_harness = parent.harness.clone();
        child_harness.run_id = Some(child_run_id.clone());
        child_harness.parent_run_id = parent_run_id.clone();
        child_harness.agent_role = Some(task.role);
        child_harness.turn = Some(turns_used);
        backend.set_harness_headers(child_harness);

        let local_timeout = max_duration.saturating_sub(started.elapsed());
        let timeout = Some(budget_timeout.map_or(local_timeout, |t| local_timeout.min(t)));
        let request = ModelRequest {
            system,
            tools: &tools,
            messages: &messages,
            max_output_tokens: req_max_output,
            timeout,
            reasoning: subagent_reasoning,
            phase: parent.phase.map(DesignPhase::as_header),
            ai_mode: parent.ai_mode.map(AiPrivacyMode::as_header),
            hub_project: parent.hub_project.as_deref(),
        };

        let reply = match backend.stream(&request, &mut |_| {}, cancel) {
            Ok(reply) => reply,
            Err(err) => {
                if cancel.load(Ordering::Relaxed) {
                    return cancelled_decision(
                        task,
                        turns_used,
                        usage,
                        requests_used,
                        usage_estimated,
                    );
                }
                status = SubagentStatus::Failed;
                final_text = format!("subagent model error: {err}");
                break;
            }
        };

        usage.add(&reply.usage);
        usage_estimated |= reply.usage_estimated;
        budget_tracker.record_usage(&reply.usage);

        if reply.stop == StopReason::Stopped || cancel.load(Ordering::Relaxed) {
            return cancelled_decision(task, turns_used, usage, requests_used, usage_estimated);
        }

        let text_parts: Vec<&str> = reply
            .content
            .iter()
            .filter_map(|p| match p {
                Part::Text { text, .. } if !text.trim().is_empty() => Some(text.as_str()),
                _ => None,
            })
            .collect();
        if !text_parts.is_empty() {
            final_text = text_parts.join("\n\n");
        }

        if let StopReason::Refusal { category } = &reply.stop {
            status = SubagentStatus::Failed;
            final_text = format!("subagent declined: {category}");
            break;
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
            role: Role::Assistant,
            content: reply.content,
        });

        let _ = ev_tx.send(Event::SubagentTaskUpdated {
            group_id: group_id.to_owned(),
            task_id: task.id.clone(),
            status: SubagentStatus::Running,
            turns_used,
            summary: None,
            scorecard: None,
            changeset_id: None,
        });

        if calls.is_empty() {
            break;
        }
        ended_with_tool_calls = true;

        let mut results: Vec<Part> = Vec::with_capacity(calls.len());
        for (call_id, name, mut input, malformed) in calls {
            if cancel.load(Ordering::Relaxed) {
                return cancelled_decision(task, turns_used, usage, requests_used, usage_estimated);
            }
            if let Some(why) = malformed {
                results.push(Part::ToolResult {
                    call_id,
                    text: format!("Invalid arguments: {why}"),
                    error: true,
                    images: Vec::new(),
                });
                continue;
            }
            enforce_compact_surface(&name, &mut input);
            let live_rev = session.engine().revision();
            let (envelope, deduped) =
                if let Some(cached) = inspect_dedupe.check_cached(&name, &input, Some(live_rev)) {
                    (cached, true)
                } else {
                    (
                        dispatch_subagent_tool(
                            task.isolation,
                            &mut session,
                            &grant,
                            &name,
                            &input,
                            parent.phase,
                            &mut recorded_mutations,
                            &mut ops_count,
                        ),
                        false,
                    )
                };
            let after_rev = session.engine().revision();
            let ok = envelope["ok"] == true;
            if !deduped {
                inspect_dedupe.observe(
                    &name,
                    &input,
                    ok,
                    &envelope["result"],
                    Some(live_rev),
                    Some(after_rev),
                );
            }
            let mut body = if ok {
                envelope["result"].clone()
            } else {
                let mut err = envelope["error"].clone();
                crate::chat::context::enrich_tool_error(&name, &input, &mut err);
                err
            };
            crate::run::integers_as_text(&mut body);
            let text =
                crate::chat::context::reply_text(&name, &input, body, SUBAGENT_REPLY_LIMIT_CHARS);
            results.push(Part::ToolResult {
                call_id,
                text,
                error: !ok,
                images: Vec::new(),
            });
        }
        messages.push(Message {
            role: Role::User,
            content: results,
        });
    }

    let (summary, findings, recommendations) = distill_decision_text(&final_text);

    let (scorecard, changeset_id) =
        if task.isolation == Isolation::BoardClone && status == SubagentStatus::Completed {
            let sc = compute_scorecard(session.engine().project(), check_settings, ops_count);
            let mutated =
                session.engine().revision() != sandbox_start_rev || !recorded_mutations.is_empty();
            let cid = if mutated {
                let cs = ChangeSet {
                    changeset_id: new_changeset_id(),
                    task_id: task.id.clone(),
                    role: task.role,
                    label: format!("Apply candidate: {}", task.id),
                    base_revision,
                    mutations: recorded_mutations,
                    operations: Vec::new(),
                    result_engine: Some(SandboxedEngine::new(session.engine().fork())),
                    scorecard: sc.clone(),
                };
                Some(runtime.candidates.insert(cs))
            } else {
                None
            };
            (Some(sc), cid)
        } else {
            (None, None)
        };

    AgentDecision {
        id: task.id.clone(),
        role: task.role,
        isolation: task.isolation,
        status,
        summary,
        findings,
        recommendations,
        scorecard,
        changeset_id,
        turns_used,
        usage,
        requests_used,
        usage_estimated,
    }
}

/// Enforce compact surface view (`detail: "input"`) inside subagents so
/// subagents never trigger 40–200 KB `describe(detail: "full")` schema bombs.
fn enforce_compact_surface(verb: &str, input: &mut Value) {
    let Some(fields) = input.as_object_mut() else {
        return;
    };
    sparksmith_automation::mcp::tools::set_default_detail(
        verb,
        fields,
        sparksmith_automation::session::SchemaDetail::Input,
    );
    if verb == crate::verbs::DESCRIBE
        && fields.get("detail").and_then(Value::as_str) == Some("full")
    {
        fields.insert("detail".into(), Value::String("input".into()));
    } else if verb == crate::verbs::QUERY
        && fields.get("name").and_then(Value::as_str) == Some("project.schema")
        && let Some(params) = fields.get_mut("params").and_then(Value::as_object_mut)
        && params.get("detail").and_then(Value::as_str) == Some("full")
    {
        params.insert("detail".into(), Value::String("input".into()));
    }
}

/// Dispatch one tool call inside a subagent sandbox, strictly enforcing
/// `MAX_DEPTH = 1`, `ReadOnly` vs `BoardClone` isolation, and the routing-phase
/// destructive-unplace guard.
#[allow(clippy::too_many_arguments)]
fn dispatch_subagent_tool(
    isolation: Isolation,
    session: &mut Session,
    grant: &Grant,
    verb: &str,
    input: &Value,
    phase: Option<DesignPhase>,
    recorded_mutations: &mut Vec<RecordedMutation>,
    ops_count: &mut u32,
) -> Value {
    if verb == SPAWN_AGENTS_TOOL || verb == APPLY_CANDIDATE_TOOL {
        return crate::verbs::failure(
            "subagent.max_depth",
            format!("Refused: {verb} is unavailable inside subagents (MAX_DEPTH = {MAX_DEPTH})."),
        );
    }
    if verb == crate::verbs::SHOW {
        return crate::verbs::failure(
            "subagent.no_window",
            "Refused: subagents run headless and cannot steer the UI window.".into(),
        );
    }
    match isolation {
        Isolation::ReadOnly => {
            if !matches!(
                verb,
                crate::verbs::FIND
                    | crate::verbs::DESCRIBE
                    | crate::verbs::QUERY
                    | crate::verbs::SCRIPT
            ) {
                return crate::verbs::failure(
                    "subagent.read_only",
                    format!(
                        "Refused: verb {verb:?} is forbidden in read_only isolation; only find, describe, query, and read_only script are permitted."
                    ),
                );
            }
            let mut safe_input = input.clone();
            if verb == crate::verbs::SCRIPT {
                if safe_input.get("read_only").and_then(Value::as_bool) == Some(false) {
                    return crate::verbs::failure(
                        "subagent.read_only",
                        "Refused: script with read_only: false is forbidden in read_only isolation."
                            .into(),
                    );
                }
                if let Some(obj) = safe_input.as_object_mut() {
                    obj.insert("read_only".into(), Value::Bool(true));
                }
            }
            Agent {
                session,
                grant,
                turn: None,
                window: None,
                asker: &mut NoOne,
            }
            .verb(verb, safe_input)
        }
        Isolation::BoardClone => {
            let before = session.engine().revision();
            let pre_guard = if crate::run::is_routing_phase(phase, None)
                && crate::run::verb_may_remove_placements(verb, input)
            {
                let before_placed = session.engine().project().placements.len();
                (before_placed >= crate::run::MIN_PLACED_FOR_ROUTING_GUARD)
                    .then_some((before_placed, session.engine().undo_len()))
            } else {
                None
            };
            let envelope = Agent {
                session,
                grant,
                turn: None,
                window: None,
                asker: &mut NoOne,
            }
            .verb(verb, input.clone());
            if let Some((before_placed, before_undo_len)) = pre_guard {
                let after_placed = session.engine().project().placements.len();
                let after_undo_len = session.engine().undo_len();
                if let Some(msg) =
                    crate::run::destructive_unplace_refusal_message(before_placed, after_placed)
                {
                    let fallback_grant = Grant::default();
                    if after_undo_len > before_undo_len {
                        let steps = after_undo_len.saturating_sub(before_undo_len);
                        for _ in 0..steps {
                            if session.engine().undo_len() <= before_undo_len {
                                break;
                            }
                            let res = crate::desk::call_on(
                                session,
                                grant,
                                None,
                                None,
                                &mut NoOne,
                                "project.undo",
                                json!({}),
                            );
                            if res["ok"] != true {
                                let retry = crate::desk::call_on(
                                    session,
                                    &fallback_grant,
                                    None,
                                    None,
                                    &mut NoOne,
                                    "project.undo",
                                    json!({}),
                                );
                                if retry["ok"] != true {
                                    break;
                                }
                            }
                        }
                    } else if after_undo_len < before_undo_len {
                        let steps = before_undo_len.saturating_sub(after_undo_len);
                        for _ in 0..steps {
                            if session.engine().undo_len() >= before_undo_len {
                                break;
                            }
                            let res = crate::desk::call_on(
                                session,
                                grant,
                                None,
                                None,
                                &mut NoOne,
                                "project.redo",
                                json!({}),
                            );
                            if res["ok"] != true {
                                let retry = crate::desk::call_on(
                                    session,
                                    &fallback_grant,
                                    None,
                                    None,
                                    &mut NoOne,
                                    "project.redo",
                                    json!({}),
                                );
                                if retry["ok"] != true {
                                    break;
                                }
                            }
                        }
                    }
                    return crate::verbs::failure("routing.destructive_unplace", msg);
                }
            }
            let after = session.engine().revision();
            if envelope["ok"] == true && after != before {
                recorded_mutations.push(RecordedMutation {
                    verb: verb.to_owned(),
                    input: input.clone(),
                });
                let delta = if verb == crate::verbs::APPLY {
                    input["operations"]
                        .as_array()
                        .map_or(1, |ops| u32::try_from(ops.len()).unwrap_or(1).max(1))
                } else {
                    1
                };
                *ops_count = ops_count.saturating_add(delta);
            }
            envelope
        }
    }
}

fn cancelled_decision(
    task: &SubagentTaskSpec,
    turns_used: u32,
    usage: Usage,
    requests_used: u32,
    usage_estimated: bool,
) -> AgentDecision {
    AgentDecision {
        id: task.id.clone(),
        role: task.role,
        isolation: task.isolation,
        status: SubagentStatus::Cancelled,
        summary: "Cancelled when parent run stopped.".into(),
        findings: Vec::new(),
        recommendations: Vec::new(),
        scorecard: None,
        changeset_id: None,
        turns_used,
        usage,
        requests_used,
        usage_estimated,
    }
}

/// Static shared system prompt across all subagent roles & isolation modes so
/// parallel workers and multi-turn subagent loops share one stable KV-cache prefix.
/// Per-task role, isolation, goal, and context refs are placed in the first User turn.
const SUBAGENT_SHARED_SYSTEM_PROMPT: &str = "\
You are a focused Sparksmith EDA specialist subagent assisting a coordinator.\n\
Follow the Role, Isolation, and Goal specified in the user message.\n\
Use concise, scoped tool calls (`find`, `describe` with `detail: \"input\"`, `query`, and `script` with `read_only: true`; plus `apply`/`act`/mutating `script` only when Isolation is `board_clone`).\n\
Never request `describe` with `detail: \"full\"` and never guess parameter keys: use `query library.search {\"query\":\"...\"}`, `query library.generators {\"text\":\"...\"}` (pick presets first), `query project.issues {\"scope\":{\"kind\":\"all\"}}`, and `query help.topic {\"id\":\"...\"}`.\n\
When finished, respond with a concise JSON object (no raw tool dumps):\n\
{\"summary\": \"...\", \"findings\": [\"...\"], \"recommendations\": [\"...\"]}";

fn subagent_system_prompt() -> &'static str {
    SUBAGENT_SHARED_SYSTEM_PROMPT
}

fn subagent_user_prompt(task: &SubagentTaskSpec) -> String {
    let role_guidance = match task.role {
        AgentRole::Research => {
            "Role: research — inspect the project, local libraries, and Sparksmith Hub (`query library.search` automatically searches Hub when local hits < 5, or pass `src:online` explicitly) plus generators/datasheets to answer the goal accurately. Always prefer existing verified Hub or local parts (`apply library.place_from_folder {expected_revision, library, lineage, position}`) over generating new parts from scratch."
        }
        AgentRole::PartAuthor => {
            "Role: part_author — verify pinouts, packages, footprints, and component specifications with precision."
        }
        AgentRole::Review => {
            "Role: review — audit schematic connectivity, ERC/DRC issues, decoupling, and layout integrity."
        }
        AgentRole::LayoutSandbox => {
            "Role: layout_sandbox — explore placement/routing improvements cleanly on this isolated board clone."
        }
        AgentRole::Summarize => {
            "Role: summarize — distill project facts, findings, and open risks clearly."
        }
        AgentRole::Coordinator | AgentRole::QuickAsk => "Role: specialist.",
    };
    let iso_guidance = match task.isolation {
        Isolation::ReadOnly => {
            "Isolation: read_only — inspect using find, describe (input), query, and read_only script only; do not attempt mutations."
        }
        Isolation::BoardClone => {
            "Isolation: board_clone — edits run on a sandboxed board clone and are scored deterministically for ERC/DRC/unplaced/overlaps/preflight/routing before the coordinator decides whether to apply them."
        }
    };
    if task.context_refs.is_empty() {
        format!(
            "{role_guidance}\n{iso_guidance}\nTask ID: {}\nGoal: {}",
            task.id, task.goal
        )
    } else {
        format!(
            "{role_guidance}\n{iso_guidance}\nTask ID: {}\nGoal: {}\nContext refs: {}",
            task.id,
            task.goal,
            task.context_refs.join(", ")
        )
    }
}

#[derive(Deserialize)]
struct DistilledEnvelope {
    #[serde(default)]
    summary: String,
    #[serde(default)]
    findings: Vec<String>,
    #[serde(default)]
    recommendations: Vec<String>,
}

/// Distill a subagent's final reply text into structured `(summary, findings, recommendations)`
/// without imposing any arbitrary char/token truncation cap.
pub fn distill_decision_text(raw: &str) -> (String, Vec<String>, Vec<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), Vec::new(), Vec::new());
    }
    if let Some(parsed) = try_parse_distilled_json(trimmed) {
        return (parsed.summary, parsed.findings, parsed.recommendations);
    }
    // Check for a fenced ```json ... ``` block inside prose.
    if let Some(start) = trimmed.find("```json") {
        let rest = &trimmed[start + "```json".len()..];
        if let Some(end) = rest.find("```")
            && let Some(parsed) = try_parse_distilled_json(rest[..end].trim())
        {
            return (parsed.summary, parsed.findings, parsed.recommendations);
        }
    }
    (trimmed.to_owned(), Vec::new(), Vec::new())
}

fn try_parse_distilled_json(text: &str) -> Option<DistilledEnvelope> {
    let parsed: DistilledEnvelope = serde_json::from_str(text).ok()?;
    if parsed.summary.trim().is_empty()
        && parsed.findings.is_empty()
        && parsed.recommendations.is_empty()
    {
        return None;
    }
    Some(parsed)
}

fn new_group_id() -> String {
    let full = new_harness_run_id();
    let short: String = full.chars().take(8).collect();
    format!("sg-{short}")
}

fn new_changeset_id() -> String {
    let full = new_harness_run_id();
    let short: String = full.chars().take(12).collect();
    format!("cs-{short}")
}

#[cfg(test)]
#[path = "subagent/tests.rs"]
mod tests;
