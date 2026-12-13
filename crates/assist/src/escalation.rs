//! Generic phase-aware hybrid tier escalation & per-tier budget accounting.
//!
//! Governs escalation from a sovereign / fast base tier (`Tier::Sovereign`) to
//! a frontier tier (`Tier::Frontier`) without hardcoding any host, IP, model
//! name, or board name. Every threshold is capability- and workflow-phase-driven:
//!
//! - **`frontier_after_phase_turns`**: per-phase sovereign turn cap (e.g.
//!   `schematic_and_erc`, `schematic`, `floorplan`, `placement`, `routing`,
//!   `review`, `visual_critique`). Phase counters reset cleanly on every phase
//!   transition.
//! - **`frontier_after_tool_errors`**: consecutive sovereign turns with tool
//!   errors before escalating.
//! - **`frontier_after_output_cutoffs`**: consecutive sovereign output-limit
//!   cutoffs (`StopReason::CutOff`) before escalating (e.g. `1` to avoid
//!   repeating truncated sovereign replies).
//! - **`frontier_after_text_only_turns`**: consecutive sovereign `EndTurn`
//!   text-only stalls with zero tool progress.
//! - **`slow_turn_trigger`**: consecutive slow or verbose sovereign turns
//!   exceeding an output-token or latency ceiling.
//!
//! Privacy invariant: under [`AiPrivacyMode::EuSovereign`], escalation to
//! `Tier::Frontier` is strictly forbidden regardless of any threshold.
use crate::model::{
    AiPrivacyMode, DesignPhase, HarnessHeaders, ModelBackend, ModelReply, ModelRequest, Part,
    StopReason,
};
use crate::usage::Usage;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

/// Environment variable accepting comma-separated `phase=turns` overrides
/// (e.g. `"schematic_and_erc=25,placement=20,routing=35,review=15"`).
pub const FRONTIER_AFTER_PHASE_TURNS_ENV: &str = "SPARKSMITH_FRONTIER_AFTER_PHASE_TURNS";

/// Logical routing tier (strictly model- and host-agnostic).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    #[default]
    Sovereign,
    Frontier,
}

impl Tier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sovereign => "sovereign",
            Self::Frontier => "frontier",
        }
    }
}

/// Optional adaptive escalation trigger for slow or verbose sovereign turns
/// (e.g., uncapped reasoning runaway exceeding output tokens or wall time).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlowTurnTrigger {
    /// Output token threshold that marks a sovereign turn as runaway verbose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    /// Wall-clock latency threshold (in seconds) marking a sovereign turn slow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_latency_seconds: Option<f64>,
    /// Consecutive slow/verbose turns required to escalate (must be >= 1).
    pub consecutive_turns: u32,
}

impl SlowTurnTrigger {
    pub fn check(&self) -> std::result::Result<(), String> {
        if self.consecutive_turns == 0 {
            return Err("slow_turn_trigger.consecutive_turns must be >= 1".into());
        }
        if self.max_output_tokens.is_none() && self.max_latency_seconds.is_none() {
            return Err(
                "slow_turn_trigger must set max_output_tokens and/or max_latency_seconds".into(),
            );
        }
        if let Some(secs) = self.max_latency_seconds
            && (!secs.is_finite() || secs <= 0.0)
        {
            return Err("slow_turn_trigger.max_latency_seconds must be positive and finite".into());
        }
        if let Some(toks) = self.max_output_tokens
            && toks == 0
        {
            return Err("slow_turn_trigger.max_output_tokens must be >= 1".into());
        }
        Ok(())
    }

    fn is_triggered_by(&self, output_tokens: u64, latency_seconds: f64) -> bool {
        let over_tokens = self
            .max_output_tokens
            .is_some_and(|cap| output_tokens > cap);
        let over_latency = self
            .max_latency_seconds
            .is_some_and(|cap| latency_seconds.is_finite() && latency_seconds > cap);
        over_tokens || over_latency
    }
}

/// Generic phase-aware escalation policy for hybrid sovereign + frontier runs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EscalationPolicy {
    /// Maximum sovereign turns allowed in each named workflow phase before
    /// escalating to the frontier tier. Keys may be workflow step IDs (e.g.
    /// `"schematic_and_erc"`, `"placement_picker"`, `"autoroute_repair"`) or
    /// canonical phase names (e.g. `"schematic"`, `"placement"`, `"routing"`,
    /// `"review"`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub frontier_after_phase_turns: BTreeMap<String, u32>,
    /// Fallback per-phase sovereign turn cap for phases not explicitly listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_phase_turn_limit: Option<u32>,
    /// Escalate after this many consecutive sovereign turns with tool errors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frontier_after_tool_errors: Option<u32>,
    /// Escalate after this many consecutive sovereign output-limit cutoffs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frontier_after_output_cutoffs: Option<u32>,
    /// Escalate after this many consecutive sovereign text-only turns (no tool calls).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frontier_after_text_only_turns: Option<u32>,
    /// Optional trigger for repeated slow or runaway-verbose sovereign turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slow_turn_trigger: Option<SlowTurnTrigger>,
}

impl EscalationPolicy {
    /// Sensible default hybrid escalation policy covering core board-design phases.
    pub fn hybrid_default() -> Self {
        let mut phase_turns = BTreeMap::new();
        phase_turns.insert("schematic_and_erc".into(), 25);
        phase_turns.insert("schematic".into(), 25);
        phase_turns.insert("floorplan".into(), 25);
        phase_turns.insert("placement".into(), 25);
        phase_turns.insert("routing".into(), 35);
        phase_turns.insert("repair".into(), 25);
        phase_turns.insert("review".into(), 15);
        phase_turns.insert("visual_critique".into(), 15);
        Self {
            frontier_after_phase_turns: phase_turns,
            default_phase_turn_limit: None,
            frontier_after_tool_errors: Some(3),
            frontier_after_output_cutoffs: Some(1),
            frontier_after_text_only_turns: Some(3),
            slow_turn_trigger: Some(SlowTurnTrigger {
                max_output_tokens: Some(4_096),
                max_latency_seconds: Some(30.0),
                consecutive_turns: 3,
            }),
        }
    }

    /// Parse comma-separated `phase=turns` entries into `frontier_after_phase_turns`
    /// (e.g. `"schematic_and_erc=25,placement=20,routing=35,review=15"`).
    pub fn parse_phase_turns_spec(spec: &str) -> Result<BTreeMap<String, u32>> {
        let mut map = BTreeMap::new();
        for raw_entry in spec.split(',') {
            let entry = raw_entry.trim();
            if entry.is_empty() {
                continue;
            }
            let Some((phase_raw, turns_raw)) = entry.split_once('=') else {
                return Err(Error::Config(format!(
                    "frontier_after_phase_turns entry {entry:?}: expected PHASE=TURNS"
                )));
            };
            let phase = normalize_phase_key(phase_raw);
            if phase.is_empty()
                || !phase
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            {
                return Err(Error::Config(format!(
                    "frontier_after_phase_turns phase {phase_raw:?}: invalid phase name"
                )));
            }
            let turns = turns_raw.trim().parse::<u32>().map_err(|_| {
                Error::Config(format!(
                    "frontier_after_phase_turns for {phase:?}: expected a positive integer, got {turns_raw:?}"
                ))
            })?;
            if turns == 0 {
                return Err(Error::Config(format!(
                    "frontier_after_phase_turns for {phase:?}: must be >= 1"
                )));
            }
            map.insert(phase, turns);
        }
        Ok(map)
    }

    /// Build a policy from `SPARKSMITH_FRONTIER_AFTER_PHASE_TURNS` if set.
    pub fn from_env() -> Result<Option<Self>> {
        match std::env::var(FRONTIER_AFTER_PHASE_TURNS_ENV) {
            Ok(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Ok(None);
                }
                let phase_turns = Self::parse_phase_turns_spec(trimmed)?;
                let mut policy = Self::hybrid_default();
                for (k, v) in phase_turns {
                    policy.frontier_after_phase_turns.insert(k, v);
                }
                policy.check().map_err(Error::Config)?;
                Ok(Some(policy))
            }
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => Err(Error::Config(format!(
                "{FRONTIER_AFTER_PHASE_TURNS_ENV}: must be valid UTF-8"
            ))),
        }
    }

    /// Validate all configured escalation thresholds.
    pub fn check(&self) -> std::result::Result<(), String> {
        for (phase, &limit) in &self.frontier_after_phase_turns {
            let trimmed = phase.trim();
            if trimmed.is_empty()
                || !trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            {
                return Err(format!(
                    "escalation.frontier_after_phase_turns: invalid phase name {phase:?}"
                ));
            }
            if limit == 0 {
                return Err(format!(
                    "escalation.frontier_after_phase_turns.{phase}: must be >= 1"
                ));
            }
        }
        if self.default_phase_turn_limit == Some(0) {
            return Err("escalation.default_phase_turn_limit must be >= 1".into());
        }
        if self.frontier_after_tool_errors == Some(0) {
            return Err("escalation.frontier_after_tool_errors must be >= 1".into());
        }
        if self.frontier_after_output_cutoffs == Some(0) {
            return Err("escalation.frontier_after_output_cutoffs must be >= 1".into());
        }
        if self.frontier_after_text_only_turns == Some(0) {
            return Err("escalation.frontier_after_text_only_turns must be >= 1".into());
        }
        if let Some(ref slow) = self.slow_turn_trigger {
            slow.check()?;
        }
        Ok(())
    }

    /// Resolve the turn threshold for `phase`, checking exact normalized phase
    /// name first, then canonical [`DesignPhase`] header alias (e.g.
    /// `"schematic_and_erc"` → `"schematic"`, `"visual_critique_fab"` →
    /// `"visual_critique"` or `"review"`), then `default_phase_turn_limit`.
    pub fn threshold_for_phase(&self, phase: &str) -> Option<u32> {
        let key = normalize_phase_key(phase);
        if let Some(&limit) = self.frontier_after_phase_turns.get(&key) {
            return Some(limit);
        }
        // Check canonical DesignPhase alias if `phase` is a workflow step ID or alias.
        let canonical = DesignPhase::parse_header(&key)
            .unwrap_or_else(|| DesignPhase::infer_from_workflow_step("", &key));
        let canonical_key = canonical.as_header();
        if let Some(&limit) = self.frontier_after_phase_turns.get(canonical_key) {
            return Some(limit);
        }
        // Map visual_critique / qa / critique steps to "review" if configured.
        if (canonical == DesignPhase::VisualCritique || key.contains("review"))
            && let Some(&limit) = self.frontier_after_phase_turns.get("review")
        {
            return Some(limit);
        }
        self.default_phase_turn_limit
    }
}

/// Normalize a phase or step identifier for lookup (lowercase, trimmed).
pub fn normalize_phase_key(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

/// Why a sovereign phase escalated to the frontier tier.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EscalationReason {
    PhaseTurnLimit {
        phase: String,
        turns: u32,
        limit: u32,
    },
    ConsecutiveToolErrors {
        count: u32,
        limit: u32,
    },
    OutputCutOff {
        count: u32,
        limit: u32,
    },
    ConsecutiveTextOnlyTurns {
        count: u32,
        limit: u32,
    },
    SlowOrVerboseRunaway {
        count: u32,
        limit: u32,
    },
}

impl EscalationReason {
    /// Short machine-readable header value for `X-Sparksmith-Escalate-Reason`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::PhaseTurnLimit { .. } => "phase_turn_limit",
            Self::ConsecutiveToolErrors { .. } => "consecutive_tool_errors",
            Self::OutputCutOff { .. } => "output_cutoff",
            Self::ConsecutiveTextOnlyTurns { .. } => "consecutive_text_only",
            Self::SlowOrVerboseRunaway { .. } => "slow_or_verbose_runaway",
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Self::PhaseTurnLimit {
                phase,
                turns,
                limit,
            } => format!("phase '{phase}' reached {turns}/{limit} sovereign turns"),
            Self::ConsecutiveToolErrors { count, limit } => {
                format!("{count}/{limit} consecutive sovereign turns with tool errors")
            }
            Self::OutputCutOff { count, limit } => {
                format!("{count}/{limit} consecutive sovereign output-limit cutoffs")
            }
            Self::ConsecutiveTextOnlyTurns { count, limit } => {
                format!("{count}/{limit} consecutive sovereign text-only turns without tool calls")
            }
            Self::SlowOrVerboseRunaway { count, limit } => {
                format!("{count}/{limit} consecutive slow or verbose sovereign turns")
            }
        }
    }
}

/// Structured record of one sovereign → frontier escalation transition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EscalationEvent {
    pub phase: String,
    pub global_turn: u32,
    pub phase_turn: u32,
    pub reason: EscalationReason,
}

/// Cumulative usage & request metrics for one tier.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TierStats {
    pub requests: u32,
    pub usage: Usage,
    pub seconds: f64,
}

impl TierStats {
    pub fn record(&mut self, usage: &Usage, seconds: f64) {
        self.requests = self.requests.saturating_add(1);
        self.usage.add(usage);
        if seconds.is_finite() && seconds >= 0.0 {
            self.seconds += seconds;
        }
    }
}

/// Full per-tier & per-phase budget accounting across a hybrid run.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TierUsageAccounting {
    pub sovereign: TierStats,
    pub frontier: TierStats,
    /// Total requests executed per normalized phase name.
    pub turns_by_phase: BTreeMap<String, u32>,
    /// Sovereign requests executed per normalized phase name.
    pub sovereign_turns_by_phase: BTreeMap<String, u32>,
    /// Frontier requests executed per normalized phase name.
    pub frontier_turns_by_phase: BTreeMap<String, u32>,
    /// Every escalation event that occurred during the run.
    pub escalations: Vec<EscalationEvent>,
}

impl TierUsageAccounting {
    pub fn total_requests(&self) -> u32 {
        self.sovereign
            .requests
            .saturating_add(self.frontier.requests)
    }

    pub fn frontier_share_pct(&self) -> f64 {
        let total = self.total_requests();
        if total == 0 {
            0.0
        } else {
            100.0 * f64::from(self.frontier.requests) / f64::from(total)
        }
    }

    pub fn total_usage(&self) -> Usage {
        let mut total = self.sovereign.usage;
        total.add(&self.frontier.usage);
        total
    }
}

/// Signals observed from one completed model turn.
#[derive(Clone, Debug)]
pub struct TurnObservation {
    pub usage: Usage,
    pub seconds: f64,
    pub was_cut_off: bool,
    pub had_tool_calls: bool,
    pub had_tool_error: bool,
}

impl TurnObservation {
    /// Build an observation directly from a [`ModelReply`], wall latency, and
    /// whether any tool call in this turn failed/refused.
    pub fn from_reply(reply: &ModelReply, seconds: f64, had_tool_error: bool) -> Self {
        let had_tool_calls = reply
            .content
            .iter()
            .any(|p| matches!(p, Part::ToolCall { .. }));
        Self {
            usage: reply.usage,
            seconds,
            was_cut_off: reply.stop == StopReason::CutOff,
            had_tool_calls,
            had_tool_error,
        }
    }
}

/// Stateful per-phase escalation tracker and budget accountant.
#[derive(Clone, Debug)]
pub struct PhaseEscalationTracker {
    mode: AiPrivacyMode,
    policy: EscalationPolicy,
    current_phase: String,
    active_tier: Tier,
    global_turn: u32,
    phase_turns: u32,
    phase_sovereign_turns: u32,
    consecutive_tool_errors: u32,
    consecutive_cutoffs: u32,
    consecutive_text_only: u32,
    consecutive_slow: u32,
    accounting: TierUsageAccounting,
}

impl PhaseEscalationTracker {
    pub fn new(mode: AiPrivacyMode, policy: EscalationPolicy) -> Self {
        let active_tier = match mode {
            AiPrivacyMode::Frontier => Tier::Frontier,
            AiPrivacyMode::EuSovereign | AiPrivacyMode::EuHybrid => Tier::Sovereign,
        };
        Self {
            mode,
            policy,
            current_phase: String::new(),
            active_tier,
            global_turn: 0,
            phase_turns: 0,
            phase_sovereign_turns: 0,
            consecutive_tool_errors: 0,
            consecutive_cutoffs: 0,
            consecutive_text_only: 0,
            consecutive_slow: 0,
            accounting: TierUsageAccounting::default(),
        }
    }

    pub fn mode(&self) -> AiPrivacyMode {
        self.mode
    }

    pub fn policy(&self) -> &EscalationPolicy {
        &self.policy
    }

    pub fn active_tier(&self) -> Tier {
        self.active_tier
    }

    pub fn current_phase(&self) -> &str {
        &self.current_phase
    }

    pub fn phase_turns(&self) -> u32 {
        self.phase_turns
    }

    pub fn phase_sovereign_turns(&self) -> u32 {
        self.phase_sovereign_turns
    }

    pub fn accounting(&self) -> &TierUsageAccounting {
        &self.accounting
    }

    /// Transition to `phase`. When `phase` differs from the current phase,
    /// resets all per-phase turn and consecutive-failure counters, and returns
    /// `EuHybrid` runs to `Tier::Sovereign` for the fresh phase.
    pub fn enter_phase(&mut self, phase: &str) {
        let normalized = normalize_phase_key(phase);
        if normalized == self.current_phase {
            return;
        }
        self.current_phase = normalized;
        self.phase_turns = 0;
        self.phase_sovereign_turns = 0;
        self.consecutive_tool_errors = 0;
        self.consecutive_cutoffs = 0;
        self.consecutive_text_only = 0;
        self.consecutive_slow = 0;
        self.active_tier = match self.mode {
            AiPrivacyMode::Frontier => Tier::Frontier,
            AiPrivacyMode::EuSovereign | AiPrivacyMode::EuHybrid => Tier::Sovereign,
        };
    }

    /// Record one completed turn on the currently active tier, updating
    /// per-tier accounting and checking whether to escalate to `Tier::Frontier`
    /// for subsequent turns in this phase.
    ///
    /// Returns `Some(EscalationEvent)` on the exact turn that triggers a
    /// sovereign → frontier escalation.
    pub fn record_turn(&mut self, obs: &TurnObservation) -> Option<EscalationEvent> {
        let tier_used = self.active_tier;
        self.global_turn = self.global_turn.saturating_add(1);
        self.phase_turns = self.phase_turns.saturating_add(1);
        let phase_key = if self.current_phase.is_empty() {
            "default".to_owned()
        } else {
            self.current_phase.clone()
        };
        *self
            .accounting
            .turns_by_phase
            .entry(phase_key.clone())
            .or_insert(0) += 1;
        match tier_used {
            Tier::Sovereign => {
                self.accounting.sovereign.record(&obs.usage, obs.seconds);
                *self
                    .accounting
                    .sovereign_turns_by_phase
                    .entry(phase_key.clone())
                    .or_insert(0) += 1;
            }
            Tier::Frontier => {
                self.accounting.frontier.record(&obs.usage, obs.seconds);
                *self
                    .accounting
                    .frontier_turns_by_phase
                    .entry(phase_key.clone())
                    .or_insert(0) += 1;
            }
        }

        // Strict privacy lock: EU Sovereign NEVER escalates to Frontier.
        if self.mode != AiPrivacyMode::EuHybrid || tier_used != Tier::Sovereign {
            return None;
        }

        self.phase_sovereign_turns = self.phase_sovereign_turns.saturating_add(1);
        self.consecutive_tool_errors = if obs.had_tool_error {
            self.consecutive_tool_errors.saturating_add(1)
        } else {
            0
        };
        self.consecutive_cutoffs = if obs.was_cut_off {
            self.consecutive_cutoffs.saturating_add(1)
        } else {
            0
        };
        self.consecutive_text_only = if !obs.had_tool_calls && !obs.was_cut_off {
            self.consecutive_text_only.saturating_add(1)
        } else {
            0
        };
        self.consecutive_slow = if self
            .policy
            .slow_turn_trigger
            .is_some_and(|t| t.is_triggered_by(obs.usage.output_tokens, obs.seconds))
        {
            self.consecutive_slow.saturating_add(1)
        } else {
            0
        };

        let reason = self.evaluate_escalation(&phase_key)?;
        self.active_tier = Tier::Frontier;
        let event = EscalationEvent {
            phase: phase_key,
            global_turn: self.global_turn,
            phase_turn: self.phase_turns,
            reason,
        };
        self.accounting.escalations.push(event.clone());
        Some(event)
    }

    fn evaluate_escalation(&self, phase_key: &str) -> Option<EscalationReason> {
        if let Some(limit) = self.policy.frontier_after_output_cutoffs
            && self.consecutive_cutoffs >= limit
        {
            return Some(EscalationReason::OutputCutOff {
                count: self.consecutive_cutoffs,
                limit,
            });
        }
        if let Some(limit) = self.policy.frontier_after_tool_errors
            && self.consecutive_tool_errors >= limit
        {
            return Some(EscalationReason::ConsecutiveToolErrors {
                count: self.consecutive_tool_errors,
                limit,
            });
        }
        if let Some(limit) = self.policy.frontier_after_text_only_turns
            && self.consecutive_text_only >= limit
        {
            return Some(EscalationReason::ConsecutiveTextOnlyTurns {
                count: self.consecutive_text_only,
                limit,
            });
        }
        if let Some(trigger) = self.policy.slow_turn_trigger
            && self.consecutive_slow >= trigger.consecutive_turns
        {
            return Some(EscalationReason::SlowOrVerboseRunaway {
                count: self.consecutive_slow,
                limit: trigger.consecutive_turns,
            });
        }
        if let Some(limit) = self.policy.threshold_for_phase(phase_key)
            && self.phase_sovereign_turns >= limit
        {
            return Some(EscalationReason::PhaseTurnLimit {
                phase: phase_key.to_owned(),
                turns: self.phase_sovereign_turns,
                limit,
            });
        }
        None
    }
}

/// Generic dual-tier [`ModelBackend`] that dispatches each request to either
/// a sovereign/fast backend or a frontier backend according to
/// [`PhaseEscalationTracker`]. Works with any pair of OpenAI-compatible or
/// Anthropic backends with zero hardcoded host/model names.
pub struct HybridBackend {
    sovereign: Box<dyn ModelBackend>,
    frontier: Box<dyn ModelBackend>,
    tracker: PhaseEscalationTracker,
}

impl HybridBackend {
    pub fn new(
        sovereign: Box<dyn ModelBackend>,
        frontier: Box<dyn ModelBackend>,
        mode: AiPrivacyMode,
        policy: EscalationPolicy,
    ) -> Self {
        Self {
            sovereign,
            frontier,
            tracker: PhaseEscalationTracker::new(mode, policy),
        }
    }

    pub fn tracker(&self) -> &PhaseEscalationTracker {
        &self.tracker
    }

    pub fn tracker_mut(&mut self) -> &mut PhaseEscalationTracker {
        &mut self.tracker
    }

    pub fn accounting(&self) -> &TierUsageAccounting {
        self.tracker.accounting()
    }

    fn active_backend_mut(&mut self) -> &mut dyn ModelBackend {
        match self.tracker.active_tier() {
            Tier::Sovereign => self.sovereign.as_mut(),
            Tier::Frontier => self.frontier.as_mut(),
        }
    }

    fn sync_phase(&mut self, request: &ModelRequest<'_>) {
        if let Some(phase) = request.phase {
            self.tracker.enter_phase(phase);
        }
    }

    fn observe_reply(&mut self, reply: &ModelReply, seconds: f64) {
        let had_malformed = reply.content.iter().any(|p| {
            matches!(
                p,
                Part::ToolCall {
                    malformed: Some(_),
                    ..
                }
            )
        });
        let obs = TurnObservation::from_reply(reply, seconds, had_malformed);
        self.tracker.record_turn(&obs);
    }
}

impl ModelBackend for HybridBackend {
    fn label(&self) -> String {
        format!(
            "hybrid(mode={}, sovereign={}, frontier={})",
            self.tracker.mode().as_header(),
            self.sovereign.label(),
            self.frontier.label()
        )
    }

    fn send(&mut self, request: &ModelRequest<'_>) -> Result<ModelReply> {
        self.sync_phase(request);
        let started = Instant::now();
        let reply = self.active_backend_mut().send(request)?;
        self.observe_reply(&reply, started.elapsed().as_secs_f64());
        Ok(reply)
    }

    fn stream(
        &mut self,
        request: &ModelRequest<'_>,
        deltas: &mut dyn FnMut(crate::model::Delta),
        cancel: &AtomicBool,
    ) -> Result<ModelReply> {
        self.sync_phase(request);
        let started = Instant::now();
        let reply = self.active_backend_mut().stream(request, deltas, cancel)?;
        self.observe_reply(&reply, started.elapsed().as_secs_f64());
        Ok(reply)
    }

    fn count_prompt_tokens(&mut self, request: &ModelRequest<'_>) -> Result<Option<u64>> {
        self.sync_phase(request);
        self.active_backend_mut().count_prompt_tokens(request)
    }

    fn set_harness_headers(&mut self, headers: HarnessHeaders) {
        self.sovereign.set_harness_headers(headers.clone());
        self.frontier.set_harness_headers(headers);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Message, Role};
    use serde_json::json;

    fn obs(output_tokens: u64, seconds: f64, had_tool_calls: bool) -> TurnObservation {
        TurnObservation {
            usage: Usage {
                input_tokens: 1_000,
                output_tokens,
                cache_write_tokens: 0,
                cache_read_tokens: 800,
                reasoning_tokens: 0,
            },
            seconds,
            was_cut_off: false,
            had_tool_calls,
            had_tool_error: false,
        }
    }

    #[test]
    fn phase_turn_tracking_escalates_and_resets_on_phase_transition() -> Result<()> {
        let mut policy = EscalationPolicy::default();
        policy
            .frontier_after_phase_turns
            .insert("schematic_and_erc".into(), 3);
        policy
            .frontier_after_phase_turns
            .insert("placement".into(), 2);
        policy
            .frontier_after_phase_turns
            .insert("routing".into(), 4);
        policy.check().map_err(Error::Config)?;

        let mut tracker = PhaseEscalationTracker::new(AiPrivacyMode::EuHybrid, policy);
        tracker.enter_phase("schematic_and_erc");
        assert_eq!(tracker.active_tier(), Tier::Sovereign);
        assert_eq!(tracker.phase_turns(), 0);

        // Turns 1 & 2 stay sovereign.
        assert!(tracker.record_turn(&obs(200, 1.5, true)).is_none());
        assert_eq!(tracker.active_tier(), Tier::Sovereign);
        assert!(tracker.record_turn(&obs(250, 1.8, true)).is_none());
        assert_eq!(tracker.active_tier(), Tier::Sovereign);

        // Turn 3 hits threshold 3 -> escalates to Frontier for subsequent turns!
        let ev = tracker
            .record_turn(&obs(300, 2.0, true))
            .ok_or_else(|| Error::Config("expected phase escalation".into()))?;
        assert_eq!(ev.phase, "schematic_and_erc");
        assert_eq!(ev.phase_turn, 3);
        assert_eq!(ev.global_turn, 3);
        assert_eq!(
            ev.reason,
            EscalationReason::PhaseTurnLimit {
                phase: "schematic_and_erc".into(),
                turns: 3,
                limit: 3,
            }
        );
        assert_eq!(tracker.active_tier(), Tier::Frontier);

        // Turn 4 in same phase executes on Frontier and does not re-emit escalation.
        assert!(tracker.record_turn(&obs(400, 3.0, true)).is_none());
        assert_eq!(tracker.active_tier(), Tier::Frontier);

        // Entering a new phase resets counters and reverts to Sovereign!
        tracker.enter_phase("placement");
        assert_eq!(tracker.active_tier(), Tier::Sovereign);
        assert_eq!(tracker.phase_turns(), 0);
        assert_eq!(tracker.phase_sovereign_turns(), 0);

        // Turn 1 in placement is sovereign, Turn 2 triggers placement limit (2).
        assert!(tracker.record_turn(&obs(150, 1.0, true)).is_none());
        let ev2 = tracker
            .record_turn(&obs(180, 1.2, true))
            .ok_or_else(|| Error::Config("expected placement escalation".into()))?;
        assert_eq!(ev2.phase, "placement");
        assert_eq!(ev2.phase_turn, 2);
        assert_eq!(ev2.global_turn, 6);
        assert_eq!(tracker.active_tier(), Tier::Frontier);

        // Verify exact budget accounting across tiers and phases.
        let acc = tracker.accounting();
        assert_eq!(acc.sovereign.requests, 5);
        assert_eq!(acc.frontier.requests, 1);
        assert_eq!(acc.total_requests(), 6);
        assert_eq!(
            acc.sovereign.usage.output_tokens,
            200 + 250 + 300 + 150 + 180
        );
        assert_eq!(acc.frontier.usage.output_tokens, 400);
        assert_eq!(acc.turns_by_phase.get("schematic_and_erc"), Some(&4));
        assert_eq!(
            acc.sovereign_turns_by_phase.get("schematic_and_erc"),
            Some(&3)
        );
        assert_eq!(
            acc.frontier_turns_by_phase.get("schematic_and_erc"),
            Some(&1)
        );
        assert_eq!(acc.turns_by_phase.get("placement"), Some(&2));
        assert_eq!(acc.escalations.len(), 2);
        assert!((acc.frontier_share_pct() - (100.0 / 6.0)).abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn eu_sovereign_mode_never_escalates_even_past_every_threshold() {
        let mut policy = EscalationPolicy::hybrid_default();
        policy
            .frontier_after_phase_turns
            .insert("schematic_and_erc".into(), 1);
        let mut tracker = PhaseEscalationTracker::new(AiPrivacyMode::EuSovereign, policy);
        tracker.enter_phase("schematic_and_erc");
        for _ in 0..5 {
            let cut = TurnObservation {
                usage: Usage {
                    input_tokens: 500,
                    output_tokens: 10_000,
                    ..Usage::default()
                },
                seconds: 60.0,
                was_cut_off: true,
                had_tool_calls: false,
                had_tool_error: true,
            };
            assert!(tracker.record_turn(&cut).is_none());
            assert_eq!(tracker.active_tier(), Tier::Sovereign);
        }
        assert_eq!(tracker.accounting().sovereign.requests, 5);
        assert_eq!(tracker.accounting().frontier.requests, 0);
        assert!(tracker.accounting().escalations.is_empty());
    }

    #[test]
    fn cutoff_tool_error_text_only_and_verbose_runaway_triggers_work() -> Result<()> {
        // 1. Single output-limit cutoff escalates immediately when limit=1.
        let mut t1 = PhaseEscalationTracker::new(
            AiPrivacyMode::EuHybrid,
            EscalationPolicy::hybrid_default(),
        );
        t1.enter_phase("routing");
        let cut = TurnObservation {
            was_cut_off: true,
            ..obs(4096, 5.0, false)
        };
        let ev = t1
            .record_turn(&cut)
            .ok_or_else(|| Error::Config("cutoff escalation".into()))?;
        assert_eq!(ev.reason.code(), "output_cutoff");

        // 2. Consecutive text-only turns without tool calls escalate at limit=3.
        let mut t2 = PhaseEscalationTracker::new(
            AiPrivacyMode::EuHybrid,
            EscalationPolicy::hybrid_default(),
        );
        t2.enter_phase("schematic");
        assert!(t2.record_turn(&obs(200, 1.0, false)).is_none());
        assert!(t2.record_turn(&obs(200, 1.0, false)).is_none());
        let ev = t2
            .record_turn(&obs(200, 1.0, false))
            .ok_or_else(|| Error::Config("text-only escalation".into()))?;
        assert_eq!(ev.reason.code(), "consecutive_text_only");

        // 3. Slow / verbose runaway escalates at consecutive_turns=3.
        let mut t3 = PhaseEscalationTracker::new(
            AiPrivacyMode::EuHybrid,
            EscalationPolicy::hybrid_default(),
        );
        t3.enter_phase("routing");
        assert!(t3.record_turn(&obs(6_000, 2.0, true)).is_none());
        assert!(t3.record_turn(&obs(5_000, 2.0, true)).is_none());
        let ev = t3
            .record_turn(&obs(5_500, 2.0, true))
            .ok_or_else(|| Error::Config("verbose runaway escalation".into()))?;
        assert_eq!(ev.reason.code(), "slow_or_verbose_runaway");
        Ok(())
    }

    #[test]
    fn phase_spec_parser_and_canonical_alias_resolution() -> Result<()> {
        let parsed = EscalationPolicy::parse_phase_turns_spec(
            "schematic_and_erc=25, placement=18, routing=30, review=12",
        )?;
        let policy = EscalationPolicy {
            frontier_after_phase_turns: parsed,
            ..EscalationPolicy::default()
        };
        assert_eq!(policy.threshold_for_phase("schematic_and_erc"), Some(25));
        assert_eq!(policy.threshold_for_phase("placement_picker"), Some(18));
        assert_eq!(policy.threshold_for_phase("autoroute_repair"), Some(30));
        assert_eq!(policy.threshold_for_phase("visual_critique_fab"), Some(12));
        assert!(EscalationPolicy::parse_phase_turns_spec("schematic=0").is_err());
        assert!(EscalationPolicy::parse_phase_turns_spec("bad_entry_no_eq").is_err());
        Ok(())
    }

    #[test]
    fn hybrid_backend_routes_to_frontier_after_phase_threshold() -> Result<()> {
        struct CountingBackend {
            tag: &'static str,
            calls: usize,
        }
        impl ModelBackend for CountingBackend {
            fn label(&self) -> String {
                self.tag.into()
            }
            fn send(&mut self, _req: &ModelRequest<'_>) -> Result<ModelReply> {
                self.calls += 1;
                Ok(ModelReply {
                    model: self.tag.into(),
                    content: vec![Part::ToolCall {
                        id: format!("c{}", self.calls),
                        name: "query".into(),
                        input: json!({"name": "project.issues"}),
                        malformed: None,
                        replay: None,
                    }],
                    stop: StopReason::ToolCalls,
                    usage: Usage {
                        input_tokens: 100,
                        output_tokens: 50,
                        ..Usage::default()
                    },
                    usage_estimated: false,
                    relay_meta: None,
                })
            }
            fn count_prompt_tokens(&mut self, _: &ModelRequest<'_>) -> Result<Option<u64>> {
                Ok(None)
            }
        }

        let mut policy = EscalationPolicy::default();
        policy
            .frontier_after_phase_turns
            .insert("schematic_and_erc".into(), 2);
        let mut hybrid = HybridBackend::new(
            Box::new(CountingBackend {
                tag: "tier-sovereign",
                calls: 0,
            }),
            Box::new(CountingBackend {
                tag: "tier-frontier",
                calls: 0,
            }),
            AiPrivacyMode::EuHybrid,
            policy,
        );

        let msgs = [Message {
            role: Role::User,
            content: vec![Part::text("wire schematic")],
        }];
        let req = |phase: &'static str| ModelRequest {
            system: "sys",
            tools: &[],
            messages: &msgs,
            max_output_tokens: 512,
            timeout: None,
            reasoning: None,
            phase: Some(phase),
            ai_mode: Some("eu-hybrid"),
            hub_project: None,
        };

        // Turn 1 & 2 -> sovereign; Turn 3 -> frontier; Phase switch -> sovereign again!
        assert_eq!(
            hybrid.send(&req("schematic_and_erc"))?.model,
            "tier-sovereign"
        );
        assert_eq!(
            hybrid.send(&req("schematic_and_erc"))?.model,
            "tier-sovereign"
        );
        assert_eq!(
            hybrid.send(&req("schematic_and_erc"))?.model,
            "tier-frontier"
        );
        assert_eq!(hybrid.send(&req("placement"))?.model, "tier-sovereign");
        assert_eq!(hybrid.accounting().sovereign.requests, 3);
        assert_eq!(hybrid.accounting().frontier.requests, 1);
        assert_eq!(hybrid.accounting().escalations.len(), 1);
        Ok(())
    }
}
