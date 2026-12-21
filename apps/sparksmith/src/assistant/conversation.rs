//! One conversation as the chat shows it (`docs/assistant-panel.md` §7):
//! the transcript's items, folded from the loop's events, and the state
//! the column's header names. No egui here.
use serde_json::Value;
use sparksmith_assist::chat::{self, CallState, Event, Hit, Use};
use sparksmith_assist::model::{AiPrivacyMode, DesignPhase, Provider, RelayTelemetry};
use sparksmith_assist::settings::Limits;
use sparksmith_assist::usage::{Usage, estimate_byo_usd, format_usd_estimate};

/// Characters of a call's input or reply shown when its row is expanded.
pub const MAX_DETAIL_CHARS: usize = 4_000;
/// Items one conversation keeps; the oldest go first.
pub const MAX_ITEMS: usize = 2_000;

/// Assistant autonomy mode: `Guided` (default — pauses at engineering
/// checkpoints to inspect, drag parts, lock anchors, or steer) vs `FullAuto`
/// (flows end-to-end unless paused or steered mid-run).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AssistantMode {
    #[default]
    Guided,
    FullAuto,
}

impl AssistantMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Guided => "Guided",
            Self::FullAuto => "Full auto",
        }
    }

    pub const fn autonomy_header(self) -> &'static str {
        match self {
            Self::Guided => "guided",
            Self::FullAuto => "autonomous",
        }
    }

    pub const fn is_guided(self) -> bool {
        matches!(self, Self::Guided)
    }
}

/// Where the conversation is.
#[derive(Clone, Debug, PartialEq)]
pub enum State {
    /// No model is set up, and why.
    NotSetUp(String),
    Idle,
    /// A turn runs.
    Running,
    /// The active turn or workflow is paused by the user.
    Paused,
    /// Stop was clicked; worker is tearing down cleanly.
    Stopping,
    /// A turn waits for the person's Allow or Deny, or a Guided checkpoint.
    Waiting,
    /// A plugin run waits for the window, which asks the person a question
    /// (or opens or saves a file); it goes on by itself once answered.
    Window,
    /// The person stopped the last turn.
    Stopped,
    /// The last turn ended early, and why (a limit, a failed request).
    Error(String),
}

impl State {
    /// The header's words for it.
    pub fn label(&self) -> &str {
        match self {
            Self::NotSetUp(_) => "Not connected",
            Self::Idle => "Ready",
            Self::Running => "Working…",
            Self::Paused => "Paused",
            Self::Stopping => "Stopping…",
            Self::Waiting => "Waiting for you",
            Self::Window => "Waiting for you to answer the window's question",
            Self::Stopped => "Stopped",
            Self::Error(_) => "Stopped early",
        }
    }

    pub fn busy(&self) -> bool {
        matches!(
            self,
            Self::Running | Self::Paused | Self::Stopping | Self::Waiting | Self::Window
        )
    }
}

/// How a tool-call row ended, or that it runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowState {
    /// The model is writing it.
    Writing,
    Running,
    Done,
    Refused,
    NotRun(String),
}

/// One tool call: the verb and the entries it names, its state, and what
/// it sent and got (shown when expanded).
#[derive(Clone, Debug, PartialEq)]
pub struct CallRow {
    pub request: u32,
    pub call: u32,
    /// "query project.issues", "apply layout.add_via".
    pub line: String,
    pub state: RowState,
    pub input: String,
    pub reply: String,
    /// When the tool call began running (used to measure elapsed seconds).
    pub started: Option<std::time::Instant>,
    /// Measured duration once settled (`Done` / `Refused`), in seconds.
    pub elapsed_secs: Option<f32>,
}

/// A question for the person: the gate's Ask.
#[derive(Clone, Debug, PartialEq)]
pub struct AskCard {
    pub id: u64,
    /// The entry's title ("Save the project").
    pub command: String,
    pub why: String,
    pub paths: Vec<String>,
    /// The person's answer; `None` while it waits.
    pub answer: Option<Allow>,
}

/// The answers an Ask card offers, as a coding harness does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Allow {
    /// This call only.
    Once,
    /// This entry, until the app quits.
    Session,
    /// This entry from now on.
    Always,
    Deny,
}

impl Allow {
    /// The card's note once answered.
    pub fn said(self) -> &'static str {
        match self {
            Self::Once => "Allowed once.",
            Self::Session => "Allowed for this session.",
            Self::Always => "Always allowed.",
            Self::Deny => "Denied.",
        }
    }
}

/// The card at the end of each turn.
#[derive(Clone, Debug, PartialEq)]
pub struct TurnSummary {
    pub id: u64,
    /// The turn's undo label.
    pub label: String,
    /// "Vias: 2 added", "Parts: U1 changed", one line per collection.
    pub changes: Vec<String>,
    /// What others changed during the turn (the person's edit, an undo),
    /// as `changes` words it: not the assistant's.
    pub others: Vec<String>,
    pub issues_new: usize,
    pub issues_resolved: usize,
    /// The new issues' messages, as core words them (first few).
    pub new_issues: Vec<String>,
    pub usage: Use,
    /// The revision before and after the turn: Undo turn is offered while
    /// the document still stands at `after` and the turn changed it.
    pub before: u64,
    pub after: u64,
    /// The undo steps the turn's own changes are: more than one when
    /// someone else's edit came between them, which Undo would take back
    /// in between, so Undo turn is not offered then.
    pub steps: usize,
    /// Project object ids Show selects.
    pub show: Vec<u64>,
    /// How the turn ended, when not with an answer.
    pub end: Option<String>,
    /// The turn's and the conversation's tokens: one line each.
    pub spend: Vec<String>,
    /// Whether each corresponding [`Self::spend`] line includes an approximate
    /// BYO USD estimate (for the hover tooltip; always `[false, false]` for
    /// Sparksmith account and unknown/local models).
    pub spend_has_usd: [bool; 2],
    /// The person's limit the turn stopped at, in words, when it stopped
    /// at one: the card offers Continue.
    pub limit: Option<LimitStop>,
}

/// A turn stopped at one of the person's limits.
#[derive(Clone, Debug, PartialEq)]
pub struct LimitStop {
    /// "Your limit of 40 model requests a run".
    pub which: String,
    /// The model went silent: Try again asks it to go on.
    pub silence: bool,
    /// The person pressed Continue.
    pub continued: bool,
}

/// Status of a Mission-Control workflow step in the chat header bar.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MissionStepState {
    Pending,
    Active,
    Done,
    Warning,
}

/// One step in the Mission-Control header checklist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissionStep {
    pub id: String,
    pub title: String,
    pub state: MissionStepState,
}

/// Kind of mechanical anchor shown on an [`AnchorLockCard`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnchorKind {
    Connector,
    MountingHole,
    BoardEdge,
    Keepout,
}

/// One candidate mechanical anchor in [`AnchorLockCard`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnchorItem {
    pub id: String,
    pub label: String,
    pub kind: AnchorKind,
    pub detail: String,
    pub already_locked: bool,
    /// Optional component refdes for `layout.placement_lock`.
    pub refdes: Option<String>,
    /// Optional floorplan edge id for `plan.edge_lock`.
    pub edge_id: Option<u64>,
}

/// Interactive Mechanical Anchor & Lock checkpoint card in the transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnchorLockCard {
    pub id: u64,
    pub title: String,
    pub summary: String,
    pub anchors: Vec<AnchorItem>,
    pub selected: Vec<String>,
    pub status_note: Option<String>,
}

/// One scored `L5` placement option in [`PlacementPickerCard`].
#[derive(Clone, Debug, PartialEq)]
pub struct PlacementOption {
    pub label: String,
    pub title: String,
    pub hpwl_mm: f64,
    pub airwire_crossings: u32,
    pub routability_pct: u8,
    pub plan_notes_short: u32,
    pub plan_notes_label: String,
    pub rationale: String,
    pub recommended: bool,
    /// Parameters forwarded to `plan.place` when applied.
    pub params: Value,
}

/// 3-option scored `L5` Placement & Floorplan picker card in the transcript.
#[derive(Clone, Debug, PartialEq)]
pub struct PlacementPickerCard {
    pub id: u64,
    pub title: String,
    pub summary: String,
    pub options: Vec<PlacementOption>,
    pub status_note: Option<String>,
}

/// One exact `A9` minimal UNSAT conflict core in [`AutorouteRepairCard`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictCoreItem {
    pub id: String,
    pub nets: String,
    pub region: String,
    pub detail: String,
}

/// Live autoroute / `RouteDiagnostics` repair card in the transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutorouteRepairCard {
    pub id: u64,
    pub title: String,
    pub open_nets: u32,
    pub portal_overflows: u32,
    pub return_path_breaks: u32,
    pub drc_errors: u32,
    pub conflict_cores: Vec<ConflictCoreItem>,
    pub repair_summary: Option<String>,
    pub proposal_id: Option<sparksmith_core::Id>,
    pub status_note: Option<String>,
}

/// Status of one visual self-critique item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CritiqueState {
    Pass,
    Warn,
    Fixable,
}

/// One visual self-critique checklist entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CritiqueItem {
    pub state: CritiqueState,
    pub title: String,
    pub detail: String,
}

/// Embedded snapshot preview + visual critique + fab export CTA card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisualCritiqueFabCard {
    pub id: u64,
    pub title: String,
    /// Optional managed egui texture handle id + `(width, height)`.
    pub snapshot: Option<(u64, u32, u32)>,
    pub snapshot_caption: String,
    pub items: Vec<CritiqueItem>,
    pub fab_summary: String,
    pub blocking_count: u32,
    pub status_note: Option<String>,
}

/// One specialist row inside a [`SubagentGroupCard`].
#[derive(Clone, Debug, PartialEq)]
pub struct SubagentTaskRow {
    pub id: String,
    pub role: sparksmith_assist::model::AgentRole,
    pub isolation: sparksmith_assist::subagent::Isolation,
    pub status: sparksmith_assist::subagent::SubagentStatus,
    pub turns_used: u32,
    pub summary: String,
    pub scorecard: Option<sparksmith_assist::subagent::Scorecard>,
    pub changeset_id: Option<String>,
    pub applied: bool,
}

/// Compact collapsible parallel Subagent Group Card in the transcript.
#[derive(Clone, Debug, PartialEq)]
pub struct SubagentGroupCard {
    pub group_id: String,
    pub tasks: Vec<SubagentTaskRow>,
    pub expanded: bool,
    pub applied_note: Option<String>,
}

/// One item of the transcript.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    /// The person's message, the window's context when it was sent, and its
    /// attachments' names.
    You {
        text: String,
        context: String,
        attachments: Vec<String>,
        snapshots: Vec<sparksmith_assist::chat_snapshot::ChatSnapshotAttachment>,
    },
    /// Reply text, in bounded Markdown.
    Reply(String),
    /// What the model reasoned, folded.
    Reasoning(String),
    Call(CallRow),
    Ask(AskCard),
    /// The model's questions to the person (`assist.ask`).
    Question(super::questions::QuestionCard),
    Summary(TurnSummary),
    /// A workflow's card or a run's (C2), by its key in the window's
    /// workflow cards (`crate::workflow_cards`).
    Workflow(u64),
    /// A plugin run's block, by its key in the chat's run blocks
    /// (`crate::run_blocks`).
    Run(u64),
    /// A floorplan proposal card (`project.floorplan.proposals` by id).
    Proposal(sparksmith_core::Id),
    /// Interactive Mechanical Anchor & Lock checkpoint card.
    AnchorLock(AnchorLockCard),
    /// 3-option scored `L5` Placement & Floorplan picker card.
    PlacementPicker(PlacementPickerCard),
    /// Live autoroute diagnostics & repair loop card.
    AutorouteRepair(AutorouteRepairCard),
    /// Embedded snapshot preview, visual critique checklist, and Fab CTA card.
    VisualCritiqueFab(VisualCritiqueFabCard),
    /// Collapsible parallel subagent fan-out group card (`spawn_agents`).
    SubagentGroup(SubagentGroupCard),
    /// The divider where the chat condensed what the model is sent
    /// (`docs/assistant-panel.md` §6.5): its line, and the kept record it
    /// unfolds to. The transcript above is unchanged.
    Condensed {
        line: String,
        record: String,
    },
}

/// The transcript, its state and the use of the turn running.
#[derive(Debug)]
pub struct Conversation {
    pub items: Vec<Item>,
    pub state: State,
    /// Use of the turn running so far.
    pub usage: Use,
    /// When the running turn started, so the live timer ticks every second
    /// even before the first whole minute elapses.
    started: Option<std::time::Instant>,
    /// The tokens of every turn that ended, as the provider reported them.
    pub spent: Usage,
    pub spent_estimated: bool,
    /// The active turn's provider and model id, for optional BYO USD estimates.
    pub provider: Option<Provider>,
    pub model: Option<String>,
    /// Running estimated BYO USD across completed turns in this conversation.
    pub spent_usd: Option<f64>,
    spent_usd_complete: bool,
    /// The person's limits the turn running was given, if they set any.
    pub limits: Option<Limits>,
    /// Latest `x-sparksmith-*` telemetry returned by `ai.sparksmith.io`;
    /// `None` when offline or using a BYO/local provider.
    pub relay_telemetry: Option<RelayTelemetry>,
    /// Current inferred or relay-confirmed design phase.
    pub active_phase: Option<DesignPhase>,
    /// Live step progress checklist for Mission Control.
    pub mission_checklist: Vec<MissionStep>,
    /// User/account requested AI privacy routing mode when connected to
    /// `ai.sparksmith.io`. Never overwritten by a one-turn relay fallback.
    pub ai_privacy_mode: AiPrivacyMode,
    /// Last AI privacy routing mode actually served by `ai.sparksmith.io`
    /// (`x-sparksmith-mode` response header), kept separate from
    /// [`Self::ai_privacy_mode`] so one-turn fallbacks never mutate the
    /// requested mode.
    pub served_ai_mode: Option<AiPrivacyMode>,
    /// True when the linked Hub project hard-locks `eu-sovereign`.
    pub locked_sovereign: bool,
    /// True when the signed-in account's plan locks AI routing to `eu-sovereign`.
    pub plan_locked_sovereign: bool,
    /// Optional explicit allow-list of mode slugs permitted by the account's plan.
    pub allowed_ai_modes: Vec<String>,
    /// Optional `{publisher}/{project}` slug sent in `X-Sparksmith-Project`.
    pub hub_project: Option<String>,
    /// Active workflow id (for inferring step phases).
    pub active_workflow_id: Option<String>,
    /// Random UUIDv4 for this chat thread (`X-Sparksmith-Run-Id`).
    pub harness_run_id: String,
    /// 1-based user turn count sent in this thread (`X-Sparksmith-Turn`).
    pub harness_turn: u32,
    /// Revision after the previous AI turn, to detect undo (`X-Sparksmith-Outcome`).
    pub last_ai_revision: Option<u64>,
    /// True if the previous AI turn was explicitly undone via Undo turn or Ctrl+Z.
    pub last_turn_undone: bool,
    /// Assistant execution mode (`Guided` default vs `FullAuto`).
    pub mode: AssistantMode,
    /// Active Guided-mode checkpoint waiting for user confirmation/steering:
    /// `(step_id, step_summary)`.
    pub active_checkpoint: Option<(String, String)>,
    /// Stop reason recorded on the previous turn for opt-in extended telemetry.
    pub last_stop_reason: Option<String>,
    /// The reply and reasoning items the current request's deltas grow.
    reply_at: Option<usize>,
    reasoning_at: Option<usize>,
    next_id: u64,
}

impl Default for Conversation {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            state: State::Idle,
            usage: Use::default(),
            started: None,
            spent: Usage::default(),
            spent_estimated: false,
            provider: None,
            model: None,
            spent_usd: None,
            spent_usd_complete: true,
            limits: None,
            relay_telemetry: None,
            active_phase: None,
            mission_checklist: Vec::new(),
            ai_privacy_mode: AiPrivacyMode::default(),
            served_ai_mode: None,
            locked_sovereign: false,
            plan_locked_sovereign: false,
            allowed_ai_modes: Vec::new(),
            hub_project: None,
            active_workflow_id: None,
            harness_run_id: sparksmith_assist::model::new_harness_run_id(),
            harness_turn: 0,
            last_ai_revision: None,
            last_turn_undone: false,
            mode: AssistantMode::Guided,
            active_checkpoint: None,
            last_stop_reason: None,
            reply_at: None,
            reasoning_at: None,
            next_id: 1,
        }
    }
}

impl Conversation {
    /// The user/account requested AI privacy routing mode (never mutated by
    /// one-turn relay fallbacks).
    pub fn requested_mode(&self) -> AiPrivacyMode {
        self.ai_privacy_mode
    }

    /// The AI privacy mode actually served on the most recent relay turn, if any.
    pub fn served_mode(&self) -> Option<AiPrivacyMode> {
        self.served_ai_mode
    }

    /// A fresh id for a card.
    pub fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn push(&mut self, item: Item) {
        self.items.push(item);
        if self.items.len() > MAX_ITEMS {
            let drop = self.items.len() - MAX_ITEMS;
            self.items.drain(..drop);
            self.reply_at = self.reply_at.and_then(|i| i.checked_sub(drop));
            self.reasoning_at = self.reasoning_at.and_then(|i| i.checked_sub(drop));
        }
    }

    /// Move an existing workflow card `key` to the end of the transcript so
    /// an updated offer surfaces where the person is looking.
    pub fn move_workflow_to_end(&mut self, key: u64) {
        let Some(pos) = self
            .items
            .iter()
            .position(|item| matches!(item, Item::Workflow(k) if *k == key))
        else {
            return;
        };
        if pos + 1 == self.items.len() {
            return;
        }
        let item = self.items.remove(pos);
        for slot in [&mut self.reply_at, &mut self.reasoning_at] {
            if let Some(i) = slot {
                if *i == pos {
                    *slot = None;
                } else if *i > pos {
                    *i -= 1;
                }
            }
        }
        self.items.push(item);
    }

    /// Whether the current model request has non-empty reply prose above any
    /// tool card it shows.
    pub fn has_reply_text(&self) -> bool {
        self.reply_at
            .and_then(|i| self.items.get(i))
            .is_some_and(|item| matches!(item, Item::Reply(text) if !text.trim().is_empty()))
    }

    /// Wall-clock seconds elapsed since the current turn started, or `0.0`
    /// when idle.
    pub fn elapsed_seconds(&self) -> f64 {
        self.started
            .map_or(0.0, |since| since.elapsed().as_secs_f64())
    }

    /// Record the provider and model id of the active turn for optional BYO
    /// USD estimates.
    pub fn set_model(&mut self, provider: Provider, model: String) {
        self.provider = Some(provider);
        self.model = Some(model);
    }

    /// Live approximate BYO USD estimate for the currently running turn, or
    /// `None` for Sparksmith account, unknown/local models, or zero tokens.
    pub fn live_usd_estimate(&self) -> Option<f64> {
        let reported = self.usage.reported;
        if reported.prompt() == 0 && reported.output_tokens == 0 {
            return None;
        }
        estimate_byo_usd(self.provider?, self.model.as_deref()?, &reported)
    }

    /// A message sent: a turn starts.
    #[cfg(test)]
    pub fn sent(&mut self, text: String, context: String, attachments: Vec<String>) {
        self.sent_with_snapshots(text, context, attachments, Vec::new());
    }

    /// A message sent with optional ephemeral spatial snapshots (session-only).
    pub fn sent_with_snapshots(
        &mut self,
        text: String,
        context: String,
        attachments: Vec<String>,
        snapshots: Vec<sparksmith_assist::chat_snapshot::ChatSnapshotAttachment>,
    ) {
        self.push(Item::You {
            text,
            context,
            attachments,
            snapshots,
        });
        self.state = State::Running;
        self.usage = Use::default();
        self.started = Some(std::time::Instant::now());
        self.reply_at = None;
        self.reasoning_at = None;
    }

    /// Fold one of the loop's events into the transcript.
    pub fn apply(&mut self, event: Event) {
        match event {
            Event::Request { .. } => {
                self.reply_at = None;
                self.reasoning_at = None;
            }
            Event::TextDelta(text) => self.grow(text, false),
            Event::ReasoningDelta(text) => self.grow(text, true),
            Event::Text(text) => match self.reply_at.and_then(|i| self.items.get_mut(i)) {
                // The whole text replaces what its deltas showed.
                Some(Item::Reply(shown)) => *shown = text,
                _ => {
                    self.push(Item::Reply(text));
                    self.reply_at = Some(self.items.len() - 1);
                }
            },
            Event::Call {
                request,
                call,
                name,
                state,
            } => self.call(request, call, &name, state),
            Event::Usage(meter) => {
                self.usage = Use {
                    requests: u32::try_from(meter.requests.used).unwrap_or(u32::MAX),
                    output_tokens: meter.output_tokens.used,
                    tokens: meter.tokens.used,
                    seconds: meter.minutes.used as f64 * 60.0,
                    reported: meter.reported,
                    usage_estimated: meter.usage_estimated,
                };
            }
            Event::Condensed(condensed) => self.push(Item::Condensed {
                line: condensed_line(&condensed),
                record: condensed.record.unwrap_or_else(|| {
                    "Older tool replies the model had read were cleared; it asks again when it needs them.".into()
                }),
            }),
            Event::RelayTelemetry(meta) => {
                if let Some(phase) = meta.phase.as_deref().and_then(DesignPhase::parse_header) {
                    self.active_phase = Some(phase);
                }
                if let Some(mode) = meta.mode.as_deref().and_then(AiPrivacyMode::parse_header) {
                    self.served_ai_mode = Some(mode);
                }
                self.relay_telemetry = Some(meta);
            }
            Event::SubagentGroupStarted { group_id, tasks } => {
                let rows = tasks
                    .into_iter()
                    .map(|t| SubagentTaskRow {
                        id: t.id,
                        role: t.role,
                        isolation: t.isolation,
                        status: sparksmith_assist::subagent::SubagentStatus::Queued,
                        turns_used: 0,
                        summary: t.goal,
                        scorecard: None,
                        changeset_id: None,
                        applied: false,
                    })
                    .collect();
                self.push(Item::SubagentGroup(SubagentGroupCard {
                    group_id,
                    tasks: rows,
                    expanded: false,
                    applied_note: None,
                }));
            }
            Event::SubagentTaskUpdated {
                group_id,
                task_id,
                status,
                turns_used,
                summary,
                scorecard,
                changeset_id,
            } => {
                if let Some(card) = self.subagent_group_mut(&group_id)
                    && let Some(row) = card.tasks.iter_mut().find(|r| r.id == task_id)
                {
                    row.status = status;
                    row.turns_used = turns_used;
                    if let Some(text) = summary
                        && !text.trim().is_empty()
                    {
                        row.summary = text;
                    }
                    if scorecard.is_some() {
                        row.scorecard = scorecard;
                    }
                    if changeset_id.is_some() {
                        row.changeset_id = changeset_id;
                    }
                }
            }
            Event::SubagentGroupFinished {
                group_id,
                decisions,
            } => {
                if let Some(card) = self.subagent_group_mut(&group_id) {
                    for decision in decisions {
                        if let Some(row) = card.tasks.iter_mut().find(|r| r.id == decision.id) {
                            row.status = decision.status;
                            row.turns_used = decision.turns_used;
                            if !decision.summary.trim().is_empty() {
                                row.summary = decision.summary;
                            }
                            if decision.scorecard.is_some() {
                                row.scorecard = decision.scorecard;
                            }
                            if decision.changeset_id.is_some() {
                                row.changeset_id = decision.changeset_id;
                            }
                        }
                    }
                }
            }
            // Internal harness nudges stay in diagnostics/traces rather than
            // cluttering the user's chat transcript.
            Event::Nudged { .. } | Event::Response { .. } | Event::Warning(_) => {}
        }
    }

    /// A delta: this reply's item of its kind grows, or starts.
    fn grow(&mut self, text: String, reasoning: bool) {
        let at = if reasoning {
            self.reasoning_at
        } else {
            self.reply_at
        };
        match at.and_then(|i| self.items.get_mut(i)) {
            Some(Item::Reasoning(shown)) if reasoning => shown.push_str(&text),
            Some(Item::Reply(shown)) if !reasoning => shown.push_str(&text),
            _ => {
                self.push(if reasoning {
                    Item::Reasoning(text)
                } else {
                    Item::Reply(text)
                });
                let at = Some(self.items.len() - 1);
                if reasoning {
                    self.reasoning_at = at;
                } else {
                    self.reply_at = at;
                }
            }
        }
    }

    fn call(&mut self, request: u32, call: u32, name: &str, state: CallState) {
        // Rows are named within their turn: since the person's last message.
        let turn = self
            .items
            .iter()
            .rposition(|item| matches!(item, Item::You { .. }))
            .map_or(0, |i| i + 1);
        let index = self.items[turn..]
            .iter()
            .rposition(
                |item| matches!(item, Item::Call(row) if row.request == request && row.call == call),
            )
            .map(|i| i + turn);
        let index = match index {
            Some(index) => index,
            None => {
                self.push(Item::Call(CallRow {
                    request,
                    call,
                    line: name.to_owned(),
                    state: RowState::Running,
                    input: String::new(),
                    reply: String::new(),
                    started: Some(std::time::Instant::now()),
                    elapsed_secs: None,
                }));
                self.items.len() - 1
            }
        };
        let Some(Item::Call(row)) = self.items.get_mut(index) else {
            return;
        };
        match state {
            CallState::Writing => row.state = RowState::Writing,
            CallState::Running { input } => {
                let entry = input["name"].as_str().or_else(|| {
                    input["operations"]
                        .as_array()
                        .and_then(|ops| ops.last())
                        .and_then(|op| op["op"].as_str())
                });
                let inferred = DesignPhase::infer_from_tool_call(name, entry);
                row.line = call_line(name, &input);
                row.input = detail(&serde_json::to_string_pretty(&input).unwrap_or_default());
                row.state = RowState::Running;
                row.started.get_or_insert_with(std::time::Instant::now);
                if let Some(phase) = inferred {
                    self.active_phase = Some(phase);
                }
            }
            CallState::Done { reply, .. } => {
                row.reply = detail(&reply);
                row.state = RowState::Done;
                if row.elapsed_secs.is_none() {
                    row.elapsed_secs = row.started.map(|s| s.elapsed().as_secs_f32());
                }
            }
            CallState::Refused { reply } => {
                row.reply = detail(&reply);
                row.state = RowState::Refused;
                if row.elapsed_secs.is_none() {
                    row.elapsed_secs = row.started.map(|s| s.elapsed().as_secs_f32());
                }
            }
            CallState::NotRun { why } => row.state = RowState::NotRun(why),
        }
    }

    /// The Ask card `id`, if it is in the transcript.
    pub fn ask_mut(&mut self, id: u64) -> Option<&mut AskCard> {
        self.items.iter_mut().find_map(|item| match item {
            Item::Ask(card) if card.id == id => Some(card),
            _ => None,
        })
    }

    /// The question card `card`, if it is in the transcript.
    pub fn question_mut(&mut self, card: &str) -> Option<&mut super::questions::QuestionCard> {
        self.items.iter_mut().rev().find_map(|item| match item {
            Item::Question(question) if question.card == card => Some(question),
            _ => None,
        })
    }

    /// The summary card `id`.
    pub fn summary(&self, id: u64) -> Option<&TurnSummary> {
        self.items.iter().find_map(|item| match item {
            Item::Summary(card) if card.id == id => Some(card),
            _ => None,
        })
    }

    pub fn anchor_lock_mut(&mut self, id: u64) -> Option<&mut AnchorLockCard> {
        self.items.iter_mut().find_map(|item| match item {
            Item::AnchorLock(card) if card.id == id => Some(card),
            _ => None,
        })
    }

    pub fn placement_picker_mut(&mut self, id: u64) -> Option<&mut PlacementPickerCard> {
        self.items.iter_mut().find_map(|item| match item {
            Item::PlacementPicker(card) if card.id == id => Some(card),
            _ => None,
        })
    }

    pub fn autoroute_repair_mut(&mut self, id: u64) -> Option<&mut AutorouteRepairCard> {
        self.items.iter_mut().find_map(|item| match item {
            Item::AutorouteRepair(card) if card.id == id => Some(card),
            _ => None,
        })
    }

    pub fn visual_critique_fab_mut(&mut self, id: u64) -> Option<&mut VisualCritiqueFabCard> {
        self.items.iter_mut().find_map(|item| match item {
            Item::VisualCritiqueFab(card) if card.id == id => Some(card),
            _ => None,
        })
    }

    pub fn subagent_group_mut(&mut self, group_id: &str) -> Option<&mut SubagentGroupCard> {
        self.items.iter_mut().rev().find_map(|item| match item {
            Item::SubagentGroup(card) if card.group_id == group_id => Some(card),
            _ => None,
        })
    }

    /// True when an unresolved Anchor Lock card is already present in the transcript.
    pub fn has_active_anchor_lock(&self) -> bool {
        self.items
            .iter()
            .any(|item| matches!(item, Item::AnchorLock(c) if c.status_note.is_none()))
    }

    /// Update the latest unresolved autoroute repair card in place, or append a new one.
    pub fn upsert_autoroute_repair(&mut self, card: AutorouteRepairCard) {
        if let Some(existing) = self.items.iter_mut().rev().find_map(|item| match item {
            Item::AutorouteRepair(c) if c.status_note.is_none() => Some(c),
            _ => None,
        }) {
            existing.title = card.title;
            existing.open_nets = card.open_nets;
            existing.portal_overflows = card.portal_overflows;
            existing.return_path_breaks = card.return_path_breaks;
            existing.drc_errors = card.drc_errors;
            existing.conflict_cores = card.conflict_cores;
            if card.proposal_id.is_some() {
                existing.proposal_id = card.proposal_id;
            }
            if card.repair_summary.is_some() {
                existing.repair_summary = card.repair_summary;
            }
        } else {
            self.items.push(Item::AutorouteRepair(card));
        }
    }

    /// Update the latest unresolved visual critique card in place, or append a new one.
    pub fn upsert_visual_critique(&mut self, card: VisualCritiqueFabCard) {
        if let Some(existing) = self.items.iter_mut().rev().find_map(|item| match item {
            Item::VisualCritiqueFab(c) if c.status_note.is_none() => Some(c),
            _ => None,
        }) {
            existing.title = card.title;
            if card.snapshot.is_some() {
                existing.snapshot = card.snapshot;
            }
            existing.snapshot_caption = card.snapshot_caption;
            existing.items = card.items;
            existing.fab_summary = card.fab_summary;
            existing.blocking_count = card.blocking_count;
        } else {
            self.items.push(Item::VisualCritiqueFab(card));
        }
    }

    /// Populates the Mission-Control checklist when a workflow run starts.
    pub fn start_mission_workflow(
        &mut self,
        workflow_id: &str,
        steps: &[sparksmith_assist::workflow::event::StepRow],
    ) {
        self.active_workflow_id = Some(workflow_id.to_owned());
        self.mission_checklist = steps
            .iter()
            .map(|s| MissionStep {
                id: s.id.clone(),
                title: s.title.clone(),
                state: MissionStepState::Pending,
            })
            .collect();
    }

    /// Marks the active step in the Mission-Control checklist and updates the
    /// active design phase from the workflow step id.
    pub fn set_mission_step_active(&mut self, step_id: &str) {
        let wf = self.active_workflow_id.as_deref().unwrap_or_default();
        self.active_phase = Some(DesignPhase::infer_from_workflow_step(wf, step_id));
        for step in &mut self.mission_checklist {
            if step.id == step_id {
                step.state = MissionStepState::Active;
            } else if step.state == MissionStepState::Active {
                step.state = MissionStepState::Done;
            }
        }
    }

    /// Marks a workflow step completed in the Mission-Control checklist.
    pub fn set_mission_step_done(&mut self, step_id: &str) {
        for step in &mut self.mission_checklist {
            if step.id == step_id {
                step.state = MissionStepState::Done;
            }
        }
    }

    /// A turn ended: its card, with what the turn and the conversation
    /// used and the person's limit it stopped at, and the state its end
    /// leaves.
    pub fn ended(&mut self, mut summary: TurnSummary, end: &chat::End) {
        let turn = summary.usage.reported;
        self.spent.add(&turn);
        self.spent_estimated |= summary.usage.usage_estimated;
        let turn_estimate = self
            .provider
            .zip(self.model.as_deref())
            .and_then(|(provider, model)| estimate_byo_usd(provider, model, &turn));
        match turn_estimate {
            Some(usd) => {
                *self.spent_usd.get_or_insert(0.0) += usd;
            }
            None => {
                self.spent_usd_complete = false;
            }
        }
        let turn_usd = turn_estimate.filter(|_| turn.prompt() > 0 || turn.output_tokens > 0);
        let conversation_usd = self.spent_usd.filter(|_| {
            self.spent_usd_complete && (self.spent.prompt() > 0 || self.spent.output_tokens > 0)
        });
        summary.spend_has_usd = [turn_usd.is_some(), conversation_usd.is_some()];
        summary.spend = spend_lines(
            &turn,
            &self.spent,
            summary.usage.usage_estimated,
            self.spent_estimated,
            turn_usd,
            conversation_usd,
        );
        if let chat::End::Limit { hit, .. } = end {
            summary.limit = Some(LimitStop {
                which: limit_words(*hit, self.limits.as_ref()),
                silence: *hit == Hit::Silence,
                continued: false,
            });
        }
        self.started = None;
        self.state = match end {
            chat::End::Answered => State::Idle,
            chat::End::Stopped => State::Stopped,
            other => State::Error(other.to_string()),
        };
        self.push(Item::Summary(summary));
    }

    /// The id of the last turn's card, which alone offers Continue.
    pub fn last_summary(&self) -> Option<u64> {
        self.items.iter().rev().find_map(|item| match item {
            Item::Summary(card) => Some(card.id),
            _ => None,
        })
    }

    /// The person pressed Continue on card `id`: it is marked. False when
    /// the card offers no Continue.
    pub fn continue_from(&mut self, id: u64) -> bool {
        if self.state.busy() || self.last_summary() != Some(id) {
            return false;
        }
        self.items.iter_mut().rev().any(|item| match item {
            Item::Summary(card) if card.id == id => card
                .limit
                .as_mut()
                .filter(|l| !l.continued)
                .is_some_and(|l| {
                    l.continued = true;
                    true
                }),
            _ => false,
        })
    }
}

/// Tokens in the card's words: "950", "61 k", "1.9 M".
pub fn tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1} M", n as f64 / 1_000_000.0)
    } else if n >= 10_000 {
        format!("{} k", n / 1_000)
    } else {
        n.to_string()
    }
}

/// One line of use: "61 k in (40 k from the cache, 2 k written to it),
/// 2100 out". The cache is named only when the provider reported it.
fn use_words(usage: &Usage) -> String {
    let mut cache = Vec::new();
    if usage.cache_read_tokens > 0 {
        cache.push(format!(
            "{} from the cache",
            tokens(usage.cache_read_tokens)
        ));
    }
    if usage.cache_write_tokens > 0 {
        cache.push(format!(
            "{} written to it",
            tokens(usage.cache_write_tokens)
        ));
    }
    let cache = if cache.is_empty() {
        String::new()
    } else {
        format!(" ({})", cache.join(", "))
    };
    format!(
        "{} in{cache}, {} out",
        tokens(usage.prompt()),
        tokens(usage.output_tokens)
    )
}

/// The card's lines for a turn's and the conversation's tokens, with optional
/// approximate BYO USD estimates when known.
pub fn spend_lines(
    turn: &Usage,
    conversation: &Usage,
    turn_estimated: bool,
    conversation_estimated: bool,
    turn_usd: Option<f64>,
    conversation_usd: Option<f64>,
) -> Vec<String> {
    let label = |estimated| if estimated { " (estimated)" } else { "" };
    let cost = |usd: Option<f64>| {
        usd.map_or_else(String::new, |usd| {
            format!(" · {}", format_usd_estimate(usd))
        })
    };
    vec![
        format!(
            "This turn: {}{}{}",
            use_words(turn),
            label(turn_estimated),
            cost(turn_usd)
        ),
        format!(
            "This conversation: {}{}{}",
            use_words(conversation),
            label(conversation_estimated),
            cost(conversation_usd)
        ),
    ]
}

/// Which of the person's limits a turn stopped at, in words.
pub fn limit_words(hit: Hit, limits: Option<&Limits>) -> String {
    if hit == Hit::Silence {
        return "The model's silence limit".into();
    }
    let Some(limits) = limits else {
        return "A limit of this turn".into();
    };
    match hit {
        Hit::Requests => format!(
            "Your limit of {} model requests",
            group(limits.requests.into())
        ),
        Hit::OutputTokens => format!(
            "Your limit of {} output tokens",
            group(limits.output_tokens)
        ),
        Hit::Tokens => format!("Your limit of {} tokens", group(limits.total_tokens)),
        Hit::Time | Hit::Silence => format!("Your limit of {} minutes", limits.minutes),
    }
}

/// 400000 as "400 000".
fn group(v: u64) -> String {
    let digits = v.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

/// How a row names a call: the verb and the entries it names.
pub fn call_line(verb: &str, input: &Value) -> String {
    let names: Vec<&str> = match input["operations"].as_array() {
        Some(operations) => operations
            .iter()
            .filter_map(|op| op["op"].as_str())
            .collect(),
        None => input["name"]
            .as_str()
            .or_else(|| input["text"].as_str())
            .into_iter()
            .collect(),
    };
    if names.is_empty() {
        verb.to_owned()
    } else {
        format!("{verb} {}", names.join(", "))
    }
}

/// `text` within [`MAX_DETAIL_CHARS`], saying when it was cut.
fn detail(text: &str) -> String {
    if text.len() <= MAX_DETAIL_CHARS {
        return text.to_owned();
    }
    let mut end = MAX_DETAIL_CHARS;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// The divider's line: "Condensed 14 earlier tool replies · 182 k → 61 k
/// tokens".
fn condensed_line(condensed: &sparksmith_assist::chat::Condensed) -> String {
    let k = |tokens: u64| {
        if tokens >= 10_000 {
            format!("{} k", tokens / 1_000)
        } else {
            tokens.to_string()
        }
    };
    let replies = match condensed.cleared {
        1 => "1 earlier tool reply".to_owned(),
        n => format!("{n} earlier tool replies"),
    };
    let what = match (condensed.turns, condensed.cleared) {
        (0, _) => replies,
        (1, 0) => "1 earlier turn".to_owned(),
        (t, 0) => format!("{t} earlier turns"),
        (1, _) => format!("1 earlier turn and {replies}"),
        (t, _) => format!("{t} earlier turns and {replies}"),
    };
    format!(
        "Condensed {what} · {} → {} tokens",
        k(condensed.before_tokens),
        k(condensed.after_tokens)
    )
}

/// The context line of a message: what `view.context` answered, in the
/// person's words ("PCB · Layout · U1, R3").
pub fn context_line(context: &Value) -> String {
    let mut parts = Vec::new();
    match context["workspace"].as_str() {
        Some("pcb") => {
            parts.push("PCB".to_owned());
            match context["view"].as_str() {
                Some("3d") => parts.push("3D".to_owned()),
                Some("floorplan") => parts.push("Floorplan".to_owned()),
                Some(_) => parts.push("Layout".to_owned()),
                None => {}
            }
        }
        Some("schematic") => {
            parts.push("Schematic".to_owned());
            if let Some(sheet) = context["sheet"]["name"].as_str() {
                parts.push(sheet.to_owned());
            }
        }
        Some("component") => parts.push("Component".to_owned()),
        _ => {}
    }
    const SHOWN: usize = 4;
    let selection: Vec<String> = context["selection"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| match s["name"].as_str() {
            Some(name) => name.to_owned(),
            None => format!(
                "{} {}",
                s["kind"].as_str().unwrap_or("object"),
                s["id"]
                    .as_u64()
                    .map(|id| id.to_string())
                    .unwrap_or_default()
            )
            .trim()
            .to_owned(),
        })
        .collect();
    parts.push(match selection.len() {
        0 => "nothing selected".to_owned(),
        n if n <= SHOWN => selection.join(", "),
        n => format!("{}, +{} more", selection[..SHOWN].join(", "), n - SHOWN),
    });
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn deltas_grow_one_item_and_the_whole_text_replaces_them() {
        let mut c = Conversation::default();
        c.sent("Hi".into(), "PCB".into(), vec![]);
        c.apply(Event::Request {
            n: 1,
            prompt_tokens: 0,
        });
        c.apply(Event::ReasoningDelta("Let me ".into()));
        c.apply(Event::ReasoningDelta("think".into()));
        c.apply(Event::TextDelta("Two ".into()));
        c.apply(Event::TextDelta("vias".into()));
        // A call the model starts writing does not split the reply.
        c.apply(Event::Call {
            request: 1,
            call: 0,
            name: "query".into(),
            state: CallState::Writing,
        });
        c.apply(Event::Text("Two vias.".into()));
        assert_eq!(c.items.len(), 4, "{:?}", c.items);
        assert_eq!(
            c.items[1..3],
            [
                Item::Reasoning("Let me think".into()),
                Item::Reply("Two vias.".into())
            ]
        );
        assert_eq!(c.state, State::Running);
    }

    #[test]
    fn a_call_row_moves_through_its_states_in_place() -> Result<(), String> {
        let mut c = Conversation::default();
        let input = json!({"expected_revision": 3, "operations": [{"op": "layout.add_via"}, {"op": "layout.add_via"}]});
        c.apply(Event::Call {
            request: 1,
            call: 0,
            name: "apply".into(),
            state: CallState::Running { input },
        });
        c.apply(Event::Call {
            request: 1,
            call: 0,
            name: "apply".into(),
            state: CallState::Refused {
                reply: "stale".into(),
            },
        });
        assert_eq!(c.items.len(), 1);
        let Item::Call(row) = &c.items[0] else {
            return Err(format!("not a call row: {:?}", c.items[0]));
        };
        assert_eq!(row.line, "apply layout.add_via, layout.add_via");
        assert_eq!(row.state, RowState::Refused);
        assert_eq!(row.reply, "stale");
        assert!(row.input.contains("expected_revision"));
        Ok(())
    }

    fn card(id: u64, reported: Usage) -> TurnSummary {
        TurnSummary {
            id,
            label: "AI assistant: x".into(),
            changes: vec![],
            others: vec![],
            issues_new: 0,
            issues_resolved: 0,
            new_issues: vec![],
            usage: Use {
                reported,
                ..Use::default()
            },
            before: 1,
            after: 1,
            steps: 0,
            show: vec![],
            end: None,
            spend: vec![],
            spend_has_usd: [false, false],
            limit: None,
        }
    }

    /// Each card counts the turn's and the conversation's tokens in, from
    /// and to the cache when reported, and out; no price.
    #[test]
    fn a_card_shows_the_turns_and_the_conversations_tokens() -> Result<(), String> {
        let mut c = Conversation::default();
        let first = Usage {
            input_tokens: 5_000,
            output_tokens: 100,
            ..Usage::default()
        };
        c.ended(card(1, first), &chat::End::Answered);
        let Some(Item::Summary(only)) = c.items.last() else {
            return Err(format!("{:?}", c.items));
        };
        assert_eq!(
            only.spend,
            [
                "This turn: 5000 in, 100 out",
                "This conversation: 5000 in, 100 out"
            ]
        );
        let second = Usage {
            input_tokens: 2_000,
            cache_write_tokens: 40_000,
            cache_read_tokens: 60_000,
            output_tokens: 2_000,
            reasoning_tokens: 0,
        };
        c.ended(card(2, second), &chat::End::Answered);
        let Some(Item::Summary(last)) = c.items.last() else {
            return Err(format!("{:?}", c.items));
        };
        assert_eq!(
            last.spend,
            [
                "This turn: 102 k in (60 k from the cache, 40 k written to it), 2000 out",
                "This conversation: 107 k in (60 k from the cache, 40 k written to it), 2100 out",
            ]
        );
        assert!(last.spend.iter().all(|l| !l.contains("USD")));
        assert!(last.spend.iter().all(|l| !l.contains('$')));
        Ok(())
    }

    #[test]
    fn a_card_shows_byo_usd_estimates_for_known_models_and_never_for_sparksmith_account()
    -> Result<(), String> {
        let mut byo = Conversation::default();
        byo.set_model(Provider::Anthropic, "claude-sonnet-4-5".into());
        let first = Usage {
            input_tokens: 100_000,
            cache_write_tokens: 40_000,
            cache_read_tokens: 200_000,
            output_tokens: 10_000,
            reasoning_tokens: 0,
        };
        byo.ended(card(1, first), &chat::End::Answered);
        let Some(Item::Summary(summary)) = byo.items.last() else {
            return Err(format!("{:?}", byo.items));
        };
        assert_eq!(
            summary.spend,
            [
                "This turn: 340 k in (200 k from the cache, 40 k written to it), 10 k out · ~$0.66 est.",
                "This conversation: 340 k in (200 k from the cache, 40 k written to it), 10 k out · ~$0.66 est.",
            ]
        );
        assert_eq!(summary.spend_has_usd, [true, true]);

        let mut account = Conversation::default();
        account.set_model(Provider::SparksmithAccount, "claude-sonnet-4-5".into());
        account.ended(card(1, first), &chat::End::Answered);
        let Some(Item::Summary(acct_summary)) = account.items.last() else {
            return Err(format!("{:?}", account.items));
        };
        assert_eq!(acct_summary.spend_has_usd, [false, false]);
        assert!(acct_summary.spend.iter().all(|l| !l.contains('$')));
        assert!(acct_summary.spend.iter().all(|l| !l.contains("est.")));
        Ok(())
    }

    /// A stop at the person's limit names it; Continue is offered once, on
    /// the last card.
    #[test]
    fn a_limit_stop_names_the_persons_limit_and_continues_once() {
        let mut c = Conversation {
            limits: Some(Limits {
                requests: 40,
                output_tokens: 200_000,
                total_tokens: 4_000_000,
                minutes: 45,
            }),
            ..Conversation::default()
        };
        let stop = |hit| chat::End::Limit {
            hit,
            why: "numbers".into(),
        };
        c.ended(card(1, Usage::default()), &stop(Hit::Requests));
        let which = |c: &Conversation, id| {
            c.summary(id)
                .and_then(|card| card.limit.as_ref())
                .map(|l| l.which.clone())
        };
        assert_eq!(
            which(&c, 1).as_deref(),
            Some("Your limit of 40 model requests")
        );
        assert!(!c.continue_from(7), "no such card");
        assert!(c.continue_from(1));
        assert!(!c.continue_from(1), "Continue is offered once");
        c.ended(card(2, Usage::default()), &stop(Hit::Tokens));
        assert_eq!(
            which(&c, 2).as_deref(),
            Some("Your limit of 4 000 000 tokens")
        );
        c.ended(card(3, Usage::default()), &chat::End::Answered);
        assert!(!c.continue_from(2), "only the last card continues");
        c.ended(card(4, Usage::default()), &stop(Hit::Silence));
        assert!(
            c.summary(4)
                .and_then(|card| card.limit.as_ref())
                .is_some_and(|l| l.silence)
        );
        assert!(c.continue_from(4), "a silent model is asked again");
        assert_eq!(c.summary(3).and_then(|card| card.limit.clone()), None);
    }

    #[test]
    fn the_context_line_names_what_the_window_shows() {
        let pcb = json!({"revision": 4, "workspace": "pcb", "view": "layout",
            "selection": [{"kind": "instance", "id": 7, "name": "U1"}, {"kind": "track", "id": 9}]});
        assert_eq!(context_line(&pcb), "PCB · Layout · U1, track 9");
        let sheet =
            json!({"workspace": "schematic", "sheet": {"id": 1, "name": "Power"}, "selection": []});
        assert_eq!(context_line(&sheet), "Schematic · Power · nothing selected");
        let many: Vec<Value> = (0..6)
            .map(|i| json!({"kind": "instance", "id": i, "name": format!("R{i}")}))
            .collect();
        let crowded = json!({"workspace": "component", "selection": many});
        assert_eq!(
            context_line(&crowded),
            "Component · R0, R1, R2, R3, +2 more"
        );
    }
}
