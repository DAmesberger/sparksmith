//! The assistant chat (`docs/assistant-panel.md` §7, slice C1): one
//! conversation per open project, in a docked column at the window's edge
//! (resizable from [`MIN_WIDTH`] to [`MAX_WIDTH`], on the right or the
//! left), which folds to a [`STRIP_WIDTH`] strip with a state dot.
//!
//! This module holds the conversation and draws the column; the window
//! (`app/assistant_host.rs`) runs what it asks for. Each message is one
//! turn of the built-in agent (`sparksmith_assist::chat`) off the UI thread
//! ([`worker`]): its tool calls come back to the window, run through the
//! front door on the window's engine in the message's turn, and undo as one
//! step. The transcript shows the person's message with the window's
//! context when it was sent, the reply in bounded Markdown, folded
//! reasoning, one row per tool call, Ask cards, and a summary card at the
//! end of each turn with what changed, Show and Undo turn.
//!
//! The composer completes `@` to a file the conversation knows
//! ([`mentions`]): the files attached in this session, then the project
//! folder's, fuzzily, with ↑↓ and Enter. The file goes with the message as
//! a chip, as does a path typed or pasted; the chat attaches it, and a
//! workflow's files input is filled from it.
mod conversation;
pub mod expanded_card;
pub mod labels;
mod markdown;
pub mod mentions;
pub mod plugin_worker;
pub mod questions;
pub mod threads;
pub mod worker;

pub use conversation::{
    Allow, AnchorItem, AnchorKind, AnchorLockCard, AskCard, AssistantMode, AutorouteRepairCard,
    CallRow, ConflictCoreItem, Conversation, CritiqueItem, CritiqueState, Item, MissionStepState,
    PlacementOption, PlacementPickerCard, RowState, State, TurnSummary, VisualCritiqueFabCard,
    context_line,
};
pub use expanded_card::{ExpandedCardHost, ExpandedCardId};
pub use threads::{ChatView, ProjectThreadWorkspace, QuickAskState};

use crate::kit;
use egui::{Ui, vec2};
use sparksmith_assist::chat::ChatLibrary;
use sparksmith_assist::model::{AiPrivacyMode, Message, Provider};
use sparksmith_automation::Session;
use sparksmith_core::Document;
use sparksmith_ui::chat_cards::{self, CardVariant, ChipTone, StepState};
use sparksmith_ui::mission_cards;
use sparksmith_ui::subagent_cards;
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{
    self, Button, StageSegment, stage_progress_bar_with_states, starter_list_row, type_face,
};
use std::collections::HashSet;
use worker::{ChatModel, Job, RunJob, ToolRequest};

/// The column's narrowest and widest, and its width before the person drags
/// it (points).
pub const MIN_WIDTH: f32 = 300.0;
pub const MAX_WIDTH: f32 = 560.0;
pub const DEFAULT_WIDTH: f32 = 360.0;
/// The folded column: a strip with the state dot.
pub const STRIP_WIDTH: f32 = 30.0;
/// The composer's minimum and maximum visible lines before it scrolls.
const COMPOSER_ROWS: usize = 3;
const COMPOSER_MAX_ROWS: usize = 6;
/// The longest message the composer sends, in bytes.
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;
/// The most files one message carries.
pub const MAX_MESSAGE_FILES: usize = 16;

/// The button of the chat's not-connected state.
pub const CONNECT: &str = "Connect a model…";

/// Which edge the column docks at.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Dock {
    #[default]
    Right,
    Left,
}

/// What the person asked of the column this frame; the window does it.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Send,
    Stop,
    /// Pause the running chat turn or workflow before its next step / tool round.
    Pause,
    /// Resume a paused turn or workflow.
    Resume,
    /// Inject the composer's text as a mid-run steering note without aborting.
    Steer,
    /// Switch between `Guided` (default) and `Full Auto` modes.
    SetMode(AssistantMode),
    /// Continue past an active Guided-mode checkpoint.
    ContinueCheckpoint,
    /// Switch the active AI provider to the signed-in Sparksmith account.
    SwitchToSparksmithAi,
    /// Refresh `GET /v1/account/ai` credit balance & usage off the UI thread.
    RefreshBalance,
    /// Open Settings › AI / account top-up flow.
    OpenAccountTopUp,
    /// The person's answer on the Ask card `id`.
    Answer {
        id: u64,
        allow: Allow,
    },
    /// Select what the turn of summary `id` changed.
    Show(u64),
    /// Undo the turn of summary `id`.
    UndoTurn(u64),
    /// Go on after the person's limit the turn of summary `id` stopped at:
    /// one more turn within the same limits.
    Continue(u64),
    /// Start a fresh conversation on the open project (stops any running turn).
    NewChat,
    /// Switch between main `Design` chat and zero-pollution read-only `Quick Ask`.
    SetChatView(ChatView),
    /// Switch active Design thread within the open project (preserves exact KV-cache history).
    SelectThread(String),
    /// Create and switch to a fresh Design thread while keeping existing threads parked.
    NewThread,
    /// Rename an existing Design thread.
    RenameThread {
        id: String,
        title: String,
    },
    /// Delete a Design thread from the open project.
    DeleteThread(String),
    /// Send a read-only ephemeral question in `Quick Ask / Help` mode.
    SendQuickAsk,
    /// Stop an in-flight `Quick Ask` turn without touching Design work.
    StopQuickAsk,
    /// Clear the ephemeral `Quick Ask` transcript.
    ClearQuickAsk,
    /// Hand off a Quick Ask answer into the active Design chat composer (`Continue in Design Chat →`).
    ContinueQuickAskInDesign(u64),
    /// Distill the completed Quick Ask side-quest into a concise Design Chat prompt
    /// and pre-fill the Design composer (`Summarize & Transfer →`).
    SummarizeQuickAskToDesign,
    /// Open Settings › AI focused on the canonical AI privacy mode preference.
    OpenAiModeSettings,
    /// Open the unified in-app feedback modal pre-populated from an AI turn
    /// (`Some(turn_id)`) or from the Assistant header (`None`).
    ReportIssue {
        turn_id: Option<u64>,
    },
    Fold(bool),
    Dock(Dock),
    Close,
    /// What the person chose on a workflow card (C2).
    Card(crate::workflow_cards::CardAction),
    /// The `/` menu chose a workflow; its card is in the transcript.
    Offered(String),
    /// Connect a model…: Settings › AI › Connection.
    ConnectModel,
    /// Open Sparksmith account sign-in (enables Sparksmith AI & Hub libraries).
    SignInSparksmith,
    /// Pan/focus the canvas back to an ephemeral spatial snapshot's captured spot.
    JumpToSnapshot(sparksmith_assist::chat_snapshot::SnapshotTarget),
    /// What the person did on the question card `card`.
    Question {
        card: String,
        choice: questions::Choice,
    },
    /// Accept an open floorplan proposal (commits atomically in one undo step).
    ProposalAccept(sparksmith_core::Id),
    /// Ask for or edit an alternative to an open floorplan proposal.
    ProposalAlternative(sparksmith_core::Id),
    /// Open Floorplan view and frame the elements of a proposal.
    ProposalShow(sparksmith_core::Id),
    /// Lock selected mechanical anchors (`layout.placement_lock` + `plan.edge_lock`) or skip.
    MissionAnchorLock {
        card_id: u64,
        refdes: Vec<String>,
        edge_ids: Vec<u64>,
        skip: bool,
    },
    /// Apply a scored `L5` placement option (`plan.place`) from the placement picker card.
    MissionPlacementApply {
        card_id: u64,
        option_index: usize,
    },
    /// Request fork-verified repair proposals (`plan.suggest`) from `RouteDiagnostics`.
    MissionAutorouteSuggest {
        card_id: u64,
    },
    /// Accept the staged repair proposal (`plan.decide`) from the autoroute repair card.
    MissionAutorouteApplyRepair {
        card_id: u64,
        proposal_id: Option<sparksmith_core::Id>,
    },
    /// Open the opt-in anonymized stuck-route reproducer modal.
    MissionAutorouteReportStuck,
    /// Re-render the visual critique snapshot (`view.render_snapshot`).
    MissionVisualRefresh {
        card_id: u64,
    },
    /// Generate fabrication / ODB++ / panel outputs (`fabrication.generate`).
    MissionGenerateFab {
        card_id: u64,
    },
    /// Apply a `board_clone` subagent candidate ChangeSet in 1 atomic undo step.
    ApplySubagentCandidate {
        group_id: String,
        changeset_id: String,
    },
}

/// The turn a message opened: its handle, its undo label, the revision
/// before it, and, for its summary, what its own calls changed apart from
/// what others changed meanwhile (the person's edit, an undo, a workflow
/// run's calls).
pub struct OpenTurn {
    pub id: String,
    pub label: String,
    pub revision: u64,
    /// Each stretch of the turn's own edits with no one else's revision in
    /// between, as the documents it started and ended at.
    pub own: Vec<(Document, Document)>,
    /// Each stretch of others' revisions during the turn, likewise.
    pub others: Vec<(Document, Document)>,
    /// The revision and document where the turn's last call left off.
    at: (u64, Document),
    /// The revision the last of [`Self::own`] ended at: a call from there
    /// carries it on. A read after someone else's edit moves [`Self::at`]
    /// on, never this, so the turn never claims that edit (review,
    /// turn ownership).
    own_end: Option<u64>,
    /// Lightweight per-turn client timings & diagnostics (zero PII / prompt text).
    pub metrics: sparksmith_assist::turn_metrics::TurnMetricsCollector,
    /// Provider used for this turn (gates post-turn telemetry strictly to SparksmithAccount).
    pub provider: Provider,
    /// Effective AI relay URL for this turn (`None` for BYOK/local/test models).
    pub telemetry_ai_url: Option<String>,
    /// Effective registry URL used to look up the Sparksmith account bearer token.
    pub telemetry_registry_url: Option<String>,
}

impl OpenTurn {
    pub fn new(id: String, label: String, engine: &sparksmith_core::Engine) -> Self {
        Self {
            id,
            label,
            revision: engine.revision(),
            own: Vec::new(),
            others: Vec::new(),
            at: (engine.revision(), engine.document().clone()),
            own_end: None,
            metrics: sparksmith_assist::turn_metrics::TurnMetricsCollector::default(),
            provider: Provider::OpenAiCompatible,
            telemetry_ai_url: None,
            telemetry_registry_url: None,
        }
    }

    /// Attach run/turn identity and optional Sparksmith AI telemetry target to this turn.
    pub fn with_telemetry(
        mut self,
        run_id: Option<String>,
        turn: u32,
        provider: Provider,
        telemetry_ai_url: Option<String>,
        telemetry_registry_url: Option<String>,
    ) -> Self {
        self.metrics = sparksmith_assist::turn_metrics::TurnMetricsCollector::new(run_id, turn);
        self.provider = provider;
        self.telemetry_ai_url = telemetry_ai_url;
        self.telemetry_registry_url = telemetry_registry_url;
        self
    }

    /// One of the turn's calls ran from `from` (revision and document) to
    /// where `engine` stands now.
    pub fn called(&mut self, from: (u64, Document), engine: &sparksmith_core::Engine) {
        let joined = self.own_end == Some(from.0);
        self.caught_up(from.0, &from.1);
        if engine.revision() == from.0 {
            return;
        }
        let now = engine.document().clone();
        match self.own.last_mut() {
            Some(last) if joined => last.1 = now.clone(),
            _ => self.own.push((from.1, now.clone())),
        }
        self.own_end = Some(engine.revision());
        self.at = (engine.revision(), now);
    }

    /// Fill copper computed for `before` was stored at `now`: nobody edited, so
    /// the turn goes on from there.
    pub fn fills_stored(&mut self, before: u64, now: u64, document: &Document) {
        if self.revision == before {
            self.revision = now;
        }
        if self.own_end == Some(before) {
            self.own_end = Some(now);
        }
        if self.at.0 == before {
            self.at = (now, document.clone());
        }
    }

    /// Others' revisions since the turn's last call, up to `revision`.
    pub fn caught_up(&mut self, revision: u64, document: &Document) {
        if revision != self.at.0 {
            self.others.push((self.at.1.clone(), document.clone()));
            self.at = (revision, document.clone());
        }
    }
}

/// A tool call waiting for the person's Allow or Deny on card `ask`.
pub struct Held {
    pub request: ToolRequest,
    pub ask: u64,
    pub question: sparksmith_automation::Question,
    /// Single-use Ask approvals accumulated for a held `script` call so
    /// approving one nested `api.*` call never blanket-approves the rest.
    pub approved_once: Vec<crate::engine_worker::ApprovedQuestion>,
}

/// A tool call (`assist.ask`) waiting for the person's answers on the
/// question card `card`, which the front door checked and the window
/// showed.
pub struct Asking {
    pub request: ToolRequest,
    pub card: String,
}

/// A workflow run that ended: Undo run takes it back while the document
/// still stands at `after` and its step is the one Undo would take.
pub struct RunDone {
    pub run: String,
    pub label: String,
    pub after: u64,
    /// Undo stack depth before this run began on the same document opening, so
    /// Undo run never walks past this run into an earlier one with the same label.
    pub base_undo_len: usize,
}

/// What the column shows that the window knows.
pub struct Now {
    /// The revision of the last change, fill copper stored since aside.
    pub content_revision: u64,
    /// The project's revision.
    pub revision: u64,
    /// The label of the step Undo would take back.
    pub undo_label: Option<String>,
    /// What the window shows now, in the person's words.
    pub context: String,
    /// The open project's folder, whose files `@` completes.
    pub folder: Option<std::path::PathBuf>,
}

/// A pending native file or folder picker launched from the `@` mention menu.
struct PendingMentionPick {
    rx: std::sync::mpsc::Receiver<Option<std::path::PathBuf>>,
    start: usize,
    end: usize,
}

/// The chat: its column and its one conversation.
pub struct Assistant {
    pub open: bool,
    pub folded: bool,
    pub dock: Dock,
    pub composer: String,
    /// The files and folders the message being written carries, as chips.
    pub files: Vec<std::path::PathBuf>,
    /// Ephemeral spatial spot snapshots queued for the next chat turn (session-only;
    /// cleared on send and never written into `.sparksmith`).
    pub snapshots: Vec<sparksmith_assist::chat_snapshot::ChatSnapshotAttachment>,
    /// The `@` list's highlighted row, its candidates while it shows, and its
    /// last-frame screen rect so clicks inside the menu do not lose focus and
    /// dismiss before registering.
    mention: usize,
    mention_search: mentions::search::Search,
    mention_menu_rect: Option<egui::Rect>,
    mention_picker: Option<PendingMentionPick>,
    refocus_composer: bool,
    /// Optional Team Shared Folder candidates (`@team/<path>`) injected into
    /// `@` autocompletion (Track F integration seam).
    pub team_mention_candidates: Vec<mentions::Candidate>,
    pub conversation: Conversation,
    /// What the model has been sent and answered, for the next turn.
    pub history: Vec<Message>,
    pub job: Option<Job>,
    /// The workflow run going on in the conversation.
    pub run: Option<RunJob>,
    /// The chat's plugin runs, each one block (`crate::run_blocks`).
    pub blocks: crate::run_blocks::RunBlocks,
    /// The transcript follows its end: until the person scrolls away from
    /// it, or a newly waiting item is brought into view at its top; again
    /// once the person scrolls back to the end or sends a message.
    pub(crate) follow: bool,
    /// The transcript's scroll offset at the end of the last frame.
    transcript_offset: Option<f32>,
    /// The chat's own scroll under way (a reveal, a step brought into
    /// view): the frames it animates over are ours, not the person's, until
    /// the offset reaches its target.
    steer: Option<crate::run_blocks::Steer>,
    /// Where the transcript shows, last frame (tests reach its buttons).
    pub(crate) transcript_rect: egui::Rect,
    /// The app's data folder plugin runs are kept in: this one (tests),
    /// else the user's (`UserDirs::data_from_env`).
    pub data_dir: Option<std::path::PathBuf>,
    /// Runs that ended, for their result cards' Undo run.
    pub runs: Vec<RunDone>,
    /// What the model is told with the person's next message: a workflow
    /// card declined (Just chat), a run's result.
    pub notes: Vec<String>,
    pub turn: Option<OpenTurn>,
    pub held: Option<Held>,
    /// A run's `project.new` waiting on the person's answer to the
    /// unsaved-changes question, answered once that ends.
    pub new_held: Option<crate::assistant::worker::ToolRequest>,
    /// A chat/run `project.save` on an untitled project waiting on the native
    /// Save As dialog, answered once the person picks a file or cancels.
    pub save_held: Option<crate::assistant::worker::ToolRequest>,
    /// The library browser's generation the session's sources mirror.
    pub mirrored: Option<u64>,
    /// A question card the turn waits on.
    pub asking: Option<Asking>,
    /// The session the chat's calls run in, over the window's engine; it
    /// keeps the turns open between calls.
    pub session: Session,
    /// The model the chat uses instead of the one set up (tests).
    pub model: Option<ChatModel>,
    /// With `model`: the limits its turns run within, as the person's
    /// would be (none: unbounded) (tests).
    pub model_limits: Option<sparksmith_assist::settings::Limits>,
    library: Option<Result<ChatLibrary, String>>,
    /// Transcript items shown expanded (tool rows, reasoning).
    expanded: HashSet<usize>,
    /// Floorplan proposal cards whose "Why?" rationale drawer is expanded locally.
    pub proposal_why_expanded: HashSet<sparksmith_core::Id>,
    /// Open floorplan proposal currently hovered in the transcript (drives canvas preview).
    pub proposal_hovered: Option<sparksmith_core::Id>,
    /// Placement picker option currently hovered (`(card_id, option_index)`).
    pub placement_option_hovered: Option<(u64, usize)>,
    /// Entries the person allowed for this session on an Ask card: they
    /// run without asking until the app quits, in any project.
    pub allowed_session: HashSet<String>,
    /// Settings › AI's rules per kind of action, read when a message is
    /// sent; Always allow on a card changes them there.
    pub permissions: Option<sparksmith_assist::settings::Permissions>,
    /// The active chat model's capabilities, for preparing attached PDFs.
    pub capabilities: Option<sparksmith_assist::model::Capabilities>,
    /// Attached PDF paths currently prepared on `session` for chat reads.
    pub attached_docs: Vec<std::path::PathBuf>,
    /// Whether the chat has looked, since it opened or Settings › AI
    /// saved a connection, that a model is connected.
    pub setup_checked: bool,
    /// Collapsed/expanded state of grouped consecutive tool-call pills (keyed by
    /// the index of the first `Item::Call` in the consecutive run).
    expanded_groups: HashSet<usize>,
    /// Whether the user is currently signed into a Sparksmith account.
    pub signed_in: bool,
    /// Display label of the active AI provider (e.g. `"Sparksmith AI"`, `"BYOK · Anthropic"`).
    pub active_provider_label: Option<String>,
    /// True when the active AI provider is built-in `SparksmithAccount`.
    pub active_is_sparksmith: bool,
    /// Latest `GET /v1/account/ai` balance & usage payload fetched off-thread.
    pub account_ai: Option<sparksmith_assist::model::account::AccountAi>,
    /// True while a background `GET /v1/account/ai` refresh is in flight.
    pub balance_loading: bool,
    /// Last error fetching AI balance, if any.
    pub balance_error: Option<String>,
    /// Whether the expandable per-category AI usage breakdown drawer is open.
    pub balance_popover_open: bool,
    /// Whether the numbered `01..06` Mission Stage Card stack is expanded.
    pub mission_stages_open: bool,
    /// Bounded in-memory store of `board_clone` subagent candidate ChangeSets.
    pub candidates: std::sync::Arc<sparksmith_assist::subagent::CandidateStore>,
    /// Active panel view: main `Design` build chat vs ephemeral read-only `Quick Ask / Help`.
    pub chat_view: ChatView,
    /// Per-project multi-thread workspace (preserves exact `history: Vec<Message>` across
    /// thread switches and project switches for 100% KV-cache preservation).
    pub threads: ProjectThreadWorkspace,
    /// Isolated ephemeral state for `"Quick Ask / Help"` mode (never touches Design `history`).
    pub quick_ask: QuickAskState,
    /// Active background read-only Quick Ask job (independent of Design `job`/`run`).
    pub quick_ask_job: Option<worker::QuickAskJob>,
    /// Active 1-shot Quick Ask summary distillation job (`Summarize & Transfer →`).
    pub quick_ask_summary_job: Option<worker::QuickAskJob>,
    /// Active inline thread rename editor: `(thread_id, draft_title)`.
    pub renaming_thread: Option<(String, String)>,
    /// Reusable host for whichever rich chat card (if any) is popped out into
    /// a spacious desktop [`ui_kit::Window`].
    pub expanded_card: ExpandedCardHost,
}

impl Default for Assistant {
    fn default() -> Self {
        Self {
            open: false,
            folded: false,
            dock: Dock::Right,
            composer: String::new(),
            files: Vec::new(),
            snapshots: Vec::new(),
            mention: 0,
            mention_search: mentions::search::Search::default(),
            mention_menu_rect: None,
            mention_picker: None,
            refocus_composer: false,
            team_mention_candidates: Vec::new(),
            conversation: {
                #[cfg_attr(test, allow(unused_mut))]
                let mut conv = Conversation::default();
                #[cfg(not(test))]
                if let Ok(mode) = std::env::var("SPARKSMITH_AI_MODE") {
                    match mode.trim().to_ascii_lowercase().as_str() {
                        "eu-sovereign" | "sovereign" => {
                            conv.ai_privacy_mode = AiPrivacyMode::EuSovereign;
                        }
                        "eu-hybrid" | "hybrid" => {
                            conv.ai_privacy_mode = AiPrivacyMode::EuHybrid;
                        }
                        "frontier" => {
                            conv.ai_privacy_mode = AiPrivacyMode::Frontier;
                        }
                        _ => {}
                    }
                }
                conv
            },
            history: Vec::new(),
            job: None,
            run: None,
            blocks: crate::run_blocks::RunBlocks::default(),
            follow: true,
            transcript_offset: None,
            steer: None,
            transcript_rect: egui::Rect::NOTHING,
            data_dir: None,
            runs: Vec::new(),
            notes: Vec::new(),
            turn: None,
            held: None,
            new_held: None,
            save_held: None,
            mirrored: None,
            asking: None,
            session: {
                let mut session = Session::lending();
                session.set_flow_backend(Some(std::sync::Arc::new(
                    crate::gpu_compute::adapters::GpuFlowStepAdapter::lazy(),
                )));
                session
            },
            model: None,
            model_limits: None,
            library: None,
            expanded: HashSet::new(),
            proposal_why_expanded: HashSet::new(),
            proposal_hovered: None,
            placement_option_hovered: None,
            allowed_session: HashSet::new(),
            permissions: None,
            capabilities: None,
            attached_docs: Vec::new(),
            setup_checked: false,
            expanded_groups: HashSet::new(),
            signed_in: false,
            active_provider_label: None,
            active_is_sparksmith: false,
            account_ai: None,
            balance_loading: false,
            balance_error: None,
            balance_popover_open: false,
            mission_stages_open: false,
            candidates: std::sync::Arc::new(sparksmith_assist::subagent::CandidateStore::new()),
            chat_view: ChatView::Design,
            threads: ProjectThreadWorkspace::default(),
            quick_ask: QuickAskState::default(),
            quick_ask_job: None,
            quick_ask_summary_job: None,
            renaming_thread: None,
            expanded_card: ExpandedCardHost::default(),
        }
    }
}

impl Assistant {
    /// Render the spacious expanded card window if a chat card is currently
    /// popped out, mutating its live state and returning any emitted [`Action`]s.
    pub fn show_expanded_card_window(&mut self, ctx: &egui::Context) -> Vec<Action> {
        let asking_card = self.asking.as_ref().map(|a| a.card.clone());
        expanded_card::show_window(
            &mut self.expanded_card,
            ctx,
            &mut self.conversation,
            asking_card.as_deref(),
            &mut self.placement_option_hovered,
        )
    }

    /// ⇧⌘A: open the column (unfolded), or close it when it shows.
    pub fn toggle(&mut self) {
        if self.open && !self.folded {
            self.open = false;
        } else {
            self.open = true;
            self.folded = false;
        }
    }

    /// Whether the column shows, unfolded.
    pub fn shown(&self) -> bool {
        self.open && !self.folded
    }

    /// The shipped chat data, read once.
    pub fn library(&mut self) -> Result<&ChatLibrary, String> {
        self.library
            .get_or_insert_with(|| ChatLibrary::locate().map_err(|e| e.to_string()))
            .as_ref()
            .map_err(Clone::clone)
    }

    /// The composer's id, which the busy rule leaves out: typing a message
    /// is not working in the window.
    pub fn composer_id() -> egui::Id {
        egui::Id::unique("assistant-composer")
    }

    /// The Quick Ask composer's id.
    pub fn quick_ask_composer_id() -> egui::Id {
        egui::Id::unique("assistant-quick-ask-composer")
    }

    /// Create and activate a fresh Design thread on the current project, parking
    /// the current thread's exact `history: Vec<Message>` untouched.
    pub fn new_thread(&mut self, custom_title: Option<&str>) -> String {
        self.stop();
        crate::spot_tool::clear_overlay();
        self.renaming_thread = None;
        self.chat_view = ChatView::Design;
        self.follow = true;
        let slot = threads::ActiveThreadSlot {
            conversation: &mut self.conversation,
            history: &mut self.history,
            notes: &mut self.notes,
            runs: &mut self.runs,
            expanded: &mut self.expanded,
            expanded_groups: &mut self.expanded_groups,
        };
        let id = self.threads.create_and_switch(slot, custom_title);
        self.persist_threads_if_configured();
        id
    }

    /// Switch to an existing parked Design thread on the current project,
    /// preserving the outgoing thread's exact `history: Vec<Message>`.
    pub fn switch_thread(&mut self, target_id: &str) -> bool {
        if target_id == self.threads.active_thread_id() {
            self.chat_view = ChatView::Design;
            return true;
        }
        self.stop();
        crate::spot_tool::clear_overlay();
        self.renaming_thread = None;
        self.chat_view = ChatView::Design;
        self.follow = true;
        let slot = threads::ActiveThreadSlot {
            conversation: &mut self.conversation,
            history: &mut self.history,
            notes: &mut self.notes,
            runs: &mut self.runs,
            expanded: &mut self.expanded,
            expanded_groups: &mut self.expanded_groups,
        };
        let ok = self.threads.switch_to(target_id, slot);
        if ok {
            self.persist_threads_if_configured();
        }
        ok
    }

    /// Rename an existing Design thread.
    pub fn rename_thread(&mut self, thread_id: &str, title: &str) -> bool {
        let ok = self.threads.rename(thread_id, title);
        if ok {
            self.persist_threads_if_configured();
        }
        ok
    }

    /// Delete a Design thread from the current project.
    pub fn delete_thread(&mut self, thread_id: &str) -> bool {
        let deleting_active = thread_id == self.threads.active_thread_id();
        if deleting_active {
            self.stop();
            crate::spot_tool::clear_overlay();
        }
        let slot = threads::ActiveThreadSlot {
            conversation: &mut self.conversation,
            history: &mut self.history,
            notes: &mut self.notes,
            runs: &mut self.runs,
            expanded: &mut self.expanded,
            expanded_groups: &mut self.expanded_groups,
        };
        let ok = self.threads.delete(thread_id, slot);
        if ok {
            self.persist_threads_if_configured();
        }
        ok
    }

    /// Persist the active project's threads to disk when a data dir is available
    /// (skipped in tests unless `data_dir` is explicitly set, and skipped for
    /// unsaved untitled documents). Records any persistence error as a visible
    /// warning on `self.threads` instead of swallowing it silently (`APP-03`).
    pub fn persist_threads_if_configured(&mut self) {
        if self.threads.is_untitled() {
            return;
        }
        let dir = self.threads_persist_dir();
        if let Some(dir) = dir.as_deref() {
            let _ =
                self.threads
                    .save_current_project_or_warn(dir, &self.conversation, &self.history);
        }
    }

    /// Migrate the active project's threads using stable `project_id` (falling
    /// back to `path` only when `project_id` is absent/empty) after saving a
    /// document, keeping live history intact and never overwriting another
    /// project's saved threads (`APP-01-b`).
    pub fn document_saved_for_project(
        &mut self,
        project_id: Option<&str>,
        path: Option<&std::path::Path>,
    ) {
        let persist_dir = self.threads_persist_dir();
        let _ = self.threads.migrate_project_identity(
            project_id,
            path,
            &self.conversation,
            &self.history,
            persist_dir.as_deref(),
        );
    }

    pub fn threads_persist_dir(&self) -> Option<std::path::PathBuf> {
        if let Some(dir) = &self.data_dir {
            return Some(dir.clone());
        }
        if cfg!(test) {
            return None;
        }
        sparksmith_io::settings::UserDirs::data_from_env().ok()
    }

    /// Stop the turn or run going on: the model stops between chunks or
    /// calls, a run at its next step boundary, and a call waiting for the
    /// person is given up.
    pub fn stop(&mut self) {
        self.expanded_card.close();
        if let Some(job) = &self.job {
            job.stop();
        }
        if let Some(run) = &self.run {
            run.stop();
        }
        if let Some(held) = self.held.take()
            && let Some(card) = self.conversation.ask_mut(held.ask)
        {
            card.answer = Some(Allow::Deny);
        }
        if let Some(asking) = self.asking.take()
            && let Some(card) = self.conversation.question_mut(&asking.card)
        {
            card.answer = Some(questions::Answered::Stopped);
        }
        // Drop held `project.new` / `project.save` requests so `WindowDesk::ask`
        // unblocks immediately instead of hanging on a cancelled run.
        let _ = self.new_held.take();
        let _ = self.save_held.take();
    }

    /// Switch project thread workspace to `project_key` (canonical path or
    /// stable untitled key), archiving the outgoing project's threads untouched.
    #[cfg(test)]
    pub fn document_opened_for(&mut self, project_key: Option<&str>) {
        self.prepare_document_switch();
        let persist_dir = self.threads_persist_dir();
        let next_key = project_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(threads::fresh_untitled_project_key);

        let slot = threads::ActiveThreadSlot {
            conversation: &mut self.conversation,
            history: &mut self.history,
            notes: &mut self.notes,
            runs: &mut self.runs,
            expanded: &mut self.expanded,
            expanded_groups: &mut self.expanded_groups,
        };
        self.threads
            .switch_project(next_key, slot, persist_dir.as_deref());
        self.finish_document_switch();
    }

    /// Switch project thread workspace using stable `project_id` (falling back
    /// to `path` only when `project_id` is absent/empty), with automatic
    /// one-time migration from any legacy path-keyed thread file (`APP-01-b`).
    #[allow(dead_code)]
    pub fn document_opened_for_project(
        &mut self,
        project_id: Option<&str>,
        path: Option<&std::path::Path>,
    ) {
        self.prepare_document_switch();
        let persist_dir = self.threads_persist_dir();
        let slot = threads::ActiveThreadSlot {
            conversation: &mut self.conversation,
            history: &mut self.history,
            notes: &mut self.notes,
            runs: &mut self.runs,
            expanded: &mut self.expanded,
            expanded_groups: &mut self.expanded_groups,
        };
        self.threads
            .switch_project_for(project_id, path, slot, persist_dir.as_deref());
        self.finish_document_switch();
    }

    fn prepare_document_switch(&mut self) {
        self.stop();
        if let Some(qa) = self.quick_ask_job.take() {
            qa.stop();
        }
        if let Some(summary) = self.quick_ask_summary_job.take() {
            summary.stop();
        }
        self.quick_ask.clear();
        crate::spot_tool::clear_overlay();
    }

    fn finish_document_switch(&mut self) {
        let old = std::mem::take(self);
        *self = Self {
            open: old.open,
            folded: old.folded,
            dock: old.dock,
            composer: old.composer,
            model: old.model,
            model_limits: old.model_limits,
            library: old.library,
            data_dir: old.data_dir,
            allowed_session: old.allowed_session,
            permissions: old.permissions,
            signed_in: old.signed_in,
            active_provider_label: old.active_provider_label,
            active_is_sparksmith: old.active_is_sparksmith,
            account_ai: old.account_ai,
            chat_view: ChatView::Design,
            threads: old.threads,
            conversation: old.conversation,
            history: old.history,
            notes: old.notes,
            runs: old.runs,
            expanded: old.expanded,
            expanded_groups: old.expanded_groups,
            ..Self::default()
        };
    }

    /// Start a fresh conversation thread on the open project (preserving earlier
    /// threads parked in the switcher, plus panel chrome, provider/balance
    /// state, privacy policy, and Guided/Full auto preference).
    pub fn new_chat(&mut self) {
        self.stop();
        crate::spot_tool::clear_overlay();
        let had_content = !self.history.is_empty() || !self.conversation.items.is_empty();
        if had_content {
            let _ = self.new_thread(None);
            self.composer.clear();
            self.files.clear();
            self.snapshots.clear();
            self.attached_docs.clear();
            self.candidates.clear();
            return;
        }
        let old = std::mem::take(self);
        let mut next = Self {
            open: old.open,
            folded: old.folded,
            dock: old.dock,
            model: old.model,
            model_limits: old.model_limits,
            library: old.library,
            data_dir: old.data_dir,
            allowed_session: old.allowed_session,
            permissions: old.permissions,
            signed_in: old.signed_in,
            active_provider_label: old.active_provider_label,
            active_is_sparksmith: old.active_is_sparksmith,
            account_ai: old.account_ai,
            threads: old.threads,
            chat_view: ChatView::Design,
            ..Self::default()
        };
        next.conversation.mode = old.conversation.mode;
        next.conversation.provider = old.conversation.provider;
        next.conversation.ai_privacy_mode = old.conversation.ai_privacy_mode;
        next.conversation.locked_sovereign = old.conversation.locked_sovereign;
        next.conversation.plan_locked_sovereign = old.conversation.plan_locked_sovereign;
        next.conversation.allowed_ai_modes = old.conversation.allowed_ai_modes;
        next.conversation.hub_project = old.conversation.hub_project;
        *self = next;
    }

    /// The folded column: the state dot and the button that unfolds it.
    pub fn strip(&mut self, ui: &mut Ui) -> Vec<Action> {
        let t = Tokens::get();
        let mut actions = Vec::new();
        ui.vertical_centered(|ui| {
            ui.add_space(t.space_8);
            if icon_button(ui, "assistant", "Unfold the assistant").clicked() {
                actions.push(Action::Fold(false));
            }
            ui.add_space(t.space_8);
            state_dot(ui, &self.conversation.state);
        });
        actions
    }

    /// The column: header, transcript and bottom-anchored composer.
    ///
    /// Uses an inner `ui_kit::Container` bottom edge panel for the composer so
    /// Pause / Stop / Steer / Send controls NEVER clip off the bottom edge even
    /// at 1280×800 with multi-line input, file chips, or open slash/mention menus.
    pub fn column(
        &mut self,
        ui: &mut Ui,
        now: &Now,
        cards: &mut crate::workflow_cards::WorkflowCards,
        engine: &sparksmith_core::Engine,
    ) -> Vec<Action> {
        let t = Tokens::get();
        let mut actions = Vec::new();
        self.proposal_hovered = None;
        self.placement_option_hovered = None;
        // `?` shortcut opens Quick Ask when the assistant column is shown and no text input has focus.
        if !ui.ctx().text_edit_focused()
            && ui.input_mut(|i| {
                i.events
                    .iter()
                    .any(|ev| matches!(ev, egui::Event::Text(s) if s == "?"))
            })
        {
            actions.push(Action::SetChatView(ChatView::QuickAsk));
        }
        self.header(ui, &mut actions);
        self.render_thread_and_mode_bar(ui, &mut actions);
        if let Some(warning) = self.threads.persistence_warning().map(str::to_owned) {
            let mut dismiss = false;
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(t.space_4 as i8, t.space_2 as i8))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        kit::warning_row(ui, &warning);
                        if ui_kit::button(ui, "×", Button::Small)
                            .on_hover_text("Dismiss chat history warning")
                            .clicked()
                        {
                            dismiss = true;
                        }
                    });
                });
            if dismiss {
                self.threads.clear_persistence_warning();
            }
        }
        kit::rule(ui);
        if self.chat_view == ChatView::QuickAsk {
            self.render_quick_ask_body(ui, &mut actions);
            return actions;
        }
        self.refresh_mentions(ui.ctx(), now, cards.attached());
        let edit_rows = self.composer_rows(ui);

        // Anchor the composer (plus any active checkpoint banner / slash / mention
        // menu) to the bottom of the assistant column FIRST so it always reserves
        // its exact measured height and never clips off the bottom edge.
        let ctx = ui.ctx().clone();
        let host = ui_kit::Container::new(&ctx, ui_kit::Surface::Panel);
        let composer_panel = host
            .edge("assistant-composer-panel", ui_kit::Edge::Bottom)
            .resizable(false);
        let composer_frame = egui::Frame::NONE.fill(t.panel).inner_margin(egui::Margin {
            left: 0,
            right: 0,
            top: t.space_4 as i8,
            bottom: t.space_2 as i8,
        });
        host.show_edge(ui, composer_panel, composer_frame, |ui| {
            kit::rule(ui);
            if self.balance_popover_open {
                self.render_balance_drawer(ui, &mut actions);
                ui.add_space(t.space_4);
            }
            self.render_checkpoint_banner(
                ui,
                !engine.project().placements.is_empty(),
                &mut actions,
            );
            self.slash_menu(ui, cards, engine, &mut actions);
            self.mention_menu(ui, now);
            self.composer(ui, now, edit_rows, &mut actions);
        });

        // The transcript fills the exact remaining height between header and composer.
        let transcript_h = ui.available_height().max(t.control_height * 2.0);
        let scrollbar_gutter =
            ui.spacing().scroll.bar_width + ui.spacing().scroll.bar_inner_margin + t.space_8;
        let content_w = (ui.available_width() - scrollbar_gutter).max(120.0);
        let shown = egui::ScrollArea::vertical()
            .id_salt("assistant-transcript")
            .max_height(transcript_h)
            .min_scrolled_height(transcript_h)
            .auto_shrink([false, false])
            .stick_to_bottom(self.follow)
            .show(ui, |ui| {
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(t.space_4 as i8, 0))
                    .show(ui, |ui| {
                        let inner_w = (content_w - t.space_8).max(112.0);
                        ui.set_width(inner_w);
                        ui.set_max_width(inner_w);
                        let has_open_proposals =
                            engine.project().floorplan.proposals.iter().any(|p| {
                                p.status == sparksmith_core::model::floorplan::ProposalStatus::Open
                            });
                        if self.conversation.items.is_empty() && !has_open_proposals {
                            render_guided_starters(ui, cards, engine, &mut actions);
                        }
                        self.transcript(ui, now, cards, engine, &mut actions);
                    });
            });
        self.transcript_rect = shown.inner_rect;
        let frame = Scrolled {
            offset: shown.state.clamped_offset().y,
            end: (shown.content_size.y - shown.inner_rect.height()).max(0.0),
            view: shown.inner_rect,
            spacing: ui.spacing().item_spacing.y,
        };
        let revealed = self.blocks.take_revealed();
        let brought = self.blocks.take_brought();
        self.scrolled(frame, revealed, brought, |at| {
            crate::run_blocks::drawn(&ctx, at)
        });
        crate::run_blocks::steer(&ctx, self.steer);
        if actions.iter().any(|a| {
            matches!(
                a,
                Action::Send
                    | Action::Steer
                    | Action::Question { .. }
                    | Action::Card(_)
                    | Action::Answer { .. }
                    | Action::Continue(_)
                    | Action::ContinueCheckpoint
                    | Action::MissionAnchorLock { .. }
                    | Action::MissionPlacementApply { .. }
                    | Action::MissionAutorouteSuggest { .. }
                    | Action::MissionAutorouteApplyRepair { .. }
                    | Action::MissionGenerateFab { .. }
                    | Action::ApplySubagentCandidate { .. }
            )
        }) {
            self.follow = true;
        }
        actions
    }

    /// Resume following the end of the transcript (e.g. when a new or updated
    /// workflow card is placed at the bottom).
    pub(crate) fn follow_end(&mut self) {
        self.follow = true;
        self.steer = None;
    }

    /// Whether the chat's own scroll (a reveal, a step brought into view)
    /// is still on its way to its target.
    #[cfg(test)]
    pub(crate) fn scrolling(&self) -> bool {
        self.steer.is_some()
    }

    /// After the transcript's frame: whether it follows its end, from how
    /// its offset moved and who moved it. `drawn` is where a thing the
    /// chat scrolls to was drawn this frame.
    fn scrolled(
        &mut self,
        frame: Scrolled,
        revealed: Option<egui::Id>,
        brought: Option<egui::Id>,
        drawn: impl Fn(egui::Id) -> Option<egui::Rect>,
    ) {
        let Scrolled {
            offset,
            end,
            view,
            spacing,
        } = frame;
        // This frame was drawn at the offset the last one ended at.
        let drawn_at = self.transcript_offset.unwrap_or(offset);
        if let Some(at) = revealed {
            self.steer = Some(crate::run_blocks::Steer {
                at,
                align: Some(egui::Align::TOP),
            });
        } else if let Some(at) = brought {
            self.steer = Some(crate::run_blocks::Steer { at, align: None });
        }
        let ours = match self.steer {
            Some(steer) => match drawn(steer.at) {
                Some(rect) => {
                    let target = scroll_target(rect, steer.align, view, drawn_at, spacing, end);
                    // egui's own arrival: within a point of the target. A
                    // scroll that needs none is done at once.
                    if (offset - target).abs() < 1.0 {
                        self.steer = None;
                    }
                    true
                }
                // Not drawn any more: nothing to scroll to.
                None => {
                    self.steer = None;
                    false
                }
            },
            None => false,
        };
        let moved = self
            .transcript_offset
            .is_some_and(|before| (offset - before).abs() > 0.5);
        if let Some(before) = self.transcript_offset
            && moved
            && !ours
        {
            if offset < end - 1.0 {
                self.follow = false;
            } else if offset > before {
                self.follow = true;
            }
        }
        self.transcript_offset = Some(offset);
        if revealed.is_some() {
            self.follow = false;
        }
    }

    fn header(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let t = Tokens::get();
        let busy = self.conversation.state.busy();
        let has_active_workflow = !self.conversation.mission_checklist.is_empty()
            && (self.run.is_some()
                || busy
                || self
                    .conversation
                    .mission_checklist
                    .iter()
                    .any(|s| s.state == MissionStepState::Active));
        let show_privacy = self.active_is_sparksmith
            || self.conversation.provider == Some(Provider::SparksmithAccount);

        ui.horizontal(|ui| {
            ui.set_min_height(t.control_height);
            ui.spacing_mut().item_spacing.x = t.space_6;

            // Consistent panel chrome on the right in both Idle and Running states:
            // `+` New chat, `…` overflow menu (Report an issue…, Dock left/right, Fold), `×` Close.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = t.space_2;
                if icon_button(ui, "close", "Close the assistant").clicked() {
                    actions.push(Action::Close);
                }

                let more_resp = overflow_menu_button(ui, "Assistant menu");
                let (other_dock, _, dock_label) = dock_button(self.dock);
                ui_kit::Container::new(ui.ctx(), ui_kit::Surface::Popup)
                    .menu(&more_resp)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
                    .show(|ui| {
                        crate::kit::form(ui, |ui| {
                            ui.set_min_width(184.0);
                            if menu_row(ui, "New chat").clicked() {
                                actions.push(Action::NewChat);
                            }
                            if menu_row(ui, dock_label).clicked() {
                                actions.push(Action::Dock(other_dock));
                            }
                            if menu_row(ui, "Fold the assistant").clicked() {
                                actions.push(Action::Fold(true));
                            }
                            kit::rule(ui);
                            if menu_row(ui, "AI privacy & settings…").clicked() {
                                actions.push(Action::OpenAiModeSettings);
                            }
                            if menu_row(ui, "Report an issue…").clicked() {
                                actions.push(Action::ReportIssue { turn_id: None });
                            }
                        });
                    });

                if icon_button(ui, "plus", "New chat").clicked() {
                    actions.push(Action::NewChat);
                }

                // Subtle active AI Privacy Mode badge during live runs so NDA / EU Sovereign
                // users always have confirmation of the active tier.
                if show_privacy && (busy || has_active_workflow) {
                    self.render_privacy_mode_indicator(ui, true, actions);
                }

                // Left side fills remaining width without ever colliding with the chrome buttons.
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = t.space_6;
                    state_dot(ui, &self.conversation.state);
                    let heading = if has_active_workflow {
                        workflow_header_title(self.conversation.active_workflow_id.as_deref())
                    } else {
                        "Assistant"
                    };
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(heading)
                                .font(type_face::semibold(t.font_heading))
                                .color(t.text),
                        )
                        .truncate()
                        .selectable(false),
                    );
                    if self.conversation.state == State::Window {
                        kit::note_line(ui, self.conversation.state.label());
                    } else if show_privacy && !busy && !has_active_workflow {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new("·")
                                    .size(t.font_small)
                                    .color(t.form_dim),
                            )
                            .selectable(false),
                        );
                        self.render_privacy_mode_indicator(ui, false, actions);
                    }
                });
            });
        });

        match &self.conversation.state {
            State::NotSetUp(why) => {
                // Direct paths: Sparksmith account sign-in or BYO API key.
                kit::note(ui, why);
                kit::form(ui, |ui| {
                    kit::actions(ui, |ui| {
                        if kit::primary(ui, "Sign in with Sparksmith", true)
                            .on_hover_text(
                                "Sign in to your Sparksmith account for AI credits and Hub part libraries",
                            )
                            .clicked()
                        {
                            actions.push(Action::SignInSparksmith);
                        }
                        if ui_kit::button(ui, CONNECT, Button::Normal)
                            .on_hover_text(
                                "Choose a model and paste your own API key in Settings › AI",
                            )
                            .clicked()
                        {
                            actions.push(Action::ConnectModel);
                        }
                    });
                });
            }
            State::Error(why) => {
                kit::refusal_wrapped(ui, why);
            }
            _ => {}
        }
        self.render_mission_stage_rail(ui);
    }

    /// Compact `[Design | Quick Ask]` mode pill + project thread switcher row
    /// directly under the Assistant header. Switching threads parks the exact
    /// untouched `history: Vec<Message>` (100% KV-cache preservation); Quick Ask
    /// runs in an isolated read-only mode even while Design is busy.
    fn render_thread_and_mode_bar(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let t = Tokens::get();
        ui.add_space(t.space_4);
        ui.horizontal(|ui| {
            ui.set_min_height(t.control_height);
            ui.spacing_mut().item_spacing.x = t.space_4;

            // Left: `[Design | Quick Ask]` compact pill toggle.
            let design_active = self.chat_view == ChatView::Design;
            let qa_active = self.chat_view == ChatView::QuickAsk;
            let pill_frame = egui::Frame::NONE
                .fill(t.pref_well)
                .stroke(egui::Stroke::new(1.0, t.control_border))
                .corner_radius(t.radius_sm)
                .inner_margin(egui::Margin::symmetric(2, 2));
            ui_kit::Container::show_backing(ui, pill_frame, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    if mode_tab_chip(ui, "Design", design_active)
                        .on_hover_text("Main board design chat (edits, placement, routing, workflows)")
                        .clicked()
                    {
                        actions.push(Action::SetChatView(ChatView::Design));
                    }
                    let qa_label = if self.quick_ask.running || self.quick_ask.summarizing {
                        "Quick Ask…"
                    } else {
                        "Quick Ask"
                    };
                    if mode_tab_chip(ui, qa_label, qa_active)
                        .on_hover_text(
                            "Zero-pollution multi-turn read-only Help, brainstorming & board Q&A (? shortcut) — never mutates the board or Design history",
                        )
                        .clicked()
                    {
                        actions.push(Action::SetChatView(ChatView::QuickAsk));
                    }
                });
            });

            // Right: thread switcher in Design mode, or Summarize & Transfer / Clear in Quick Ask.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = t.space_4;
                if self.chat_view == ChatView::QuickAsk {
                    if !self.quick_ask.entries.is_empty()
                        && ui_kit::button(ui, "Clear", Button::Small).clicked()
                    {
                        actions.push(Action::ClearQuickAsk);
                    }
                    if self.quick_ask.has_completed_entries() {
                        let can_summarize =
                            !self.quick_ask.running && !self.quick_ask.summarizing;
                        let summary_label = if self.quick_ask.summarizing {
                            "Summarizing…"
                        } else {
                            "Summarize & Transfer →"
                        };
                        let clicked = ui
                            .add_enabled_ui(can_summarize, |ui| {
                                ui_kit::button(ui, summary_label, Button::Small)
                                    .on_hover_text(
                                        "Distill this Quick Ask side-quest into a concise Design Chat prompt without dumping raw chatter",
                                    )
                                    .clicked()
                            })
                            .inner;
                        if clicked {
                            actions.push(Action::SummarizeQuickAskToDesign);
                        }
                    } else {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new("Read-only")
                                    .size(t.font_small)
                                    .color(t.form_dim),
                            )
                            .selectable(false),
                        );
                    }
                } else {
                    let count = self.threads.thread_count();
                    let active_title = self.threads.active_thread_title().to_owned();
                    let label = if count > 1 {
                        format!("{active_title} ({count}) ▾")
                    } else {
                        format!("{active_title} ▾")
                    };
                    let switcher_resp = ui_kit::button(ui, &label, Button::Small)
                        .on_hover_text("Switch, rename, delete, or create project chat threads");
                    let summaries = self.threads.summaries(&self.history);
                    let mut start_rename: Option<(String, String)> = None;
                    let mut finish_rename: Option<(String, String)> = None;
                    let mut cancel_rename = false;
                    ui_kit::Container::new(ui.ctx(), ui_kit::Surface::Popup)
                        .menu(&switcher_resp)
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                        .show(|ui| {
                            crate::kit::form(ui, |ui| {
                                ui.set_min_width(220.0);
                                ui.set_max_width(260.0);
                                if let Some((ref rename_id, ref mut draft)) = self.renaming_thread {
                                    ui.horizontal(|ui| {
                                        let edit = egui::TextEdit::singleline(draft)
                                            .desired_width(140.0)
                                            .char_limit(threads::MAX_THREAD_TITLE_CHARS);
                                        let r = ui.add(edit);
                                        if r.lost_focus()
                                            && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                        {
                                            finish_rename = Some((rename_id.clone(), draft.clone()));
                                        }
                                        if ui_kit::button(ui, "Save", Button::Primary).clicked() {
                                            finish_rename = Some((rename_id.clone(), draft.clone()));
                                        }
                                        if ui_kit::button(ui, "×", Button::Small).clicked() {
                                            cancel_rename = true;
                                        }
                                    });
                                    kit::rule(ui);
                                }
                                for row in &summaries {
                                    ui.horizontal(|ui| {
                                        let prefix = if row.is_active { "✓ " } else { "   " };
                                        let row_label = format!("{prefix}{}", row.title);
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    egui::RichText::new(row_label)
                                                        .size(t.font_small)
                                                        .color(if row.is_active {
                                                            t.text
                                                        } else {
                                                            t.form_ink
                                                        }),
                                                )
                                                .frame(false),
                                            )
                                            .clicked()
                                        {
                                            actions.push(Action::SelectThread(row.id.clone()));
                                            ui.close();
                                        }
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui_kit::button(ui, "×", Button::Small)
                                                    .on_hover_text("Delete thread")
                                                    .clicked()
                                                {
                                                    actions.push(Action::DeleteThread(row.id.clone()));
                                                    ui.close();
                                                }
                                                if ui_kit::button(ui, "Rename", Button::Small)
                                                    .clicked()
                                                {
                                                    start_rename =
                                                        Some((row.id.clone(), row.title.clone()));
                                                }
                                            },
                                        );
                                    });
                                }
                                kit::rule(ui);
                                if menu_row(ui, "+ New thread").clicked() {
                                    actions.push(Action::NewThread);
                                    ui.close();
                                }
                            });
                        });
                    if let Some(pair) = start_rename {
                        self.renaming_thread = Some(pair);
                    }
                    if let Some((id, title)) = finish_rename {
                        actions.push(Action::RenameThread { id, title });
                        self.renaming_thread = None;
                    } else if cancel_rename {
                        self.renaming_thread = None;
                    }
                }
            });
        });
    }

    /// Consume an unmodified Enter press to submit a chat composer (Shift+Enter
    /// remains available to insert a newline).
    fn consume_composer_enter(ui: &mut Ui) -> bool {
        ui.input_mut(|i| {
            !i.modifiers.any() && i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
        })
    }

    /// Ephemeral `"Quick Ask / Help"` body (transcript + bottom-anchored
    /// composer). Completely independent of Design chat state & busy lock.
    fn render_quick_ask_body(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let t = Tokens::get();
        let ctx = ui.ctx().clone();
        let host = ui_kit::Container::new(&ctx, ui_kit::Surface::Panel);
        let composer_panel = host
            .edge("assistant-quick-ask-composer-panel", ui_kit::Edge::Bottom)
            .resizable(false);
        let composer_frame = egui::Frame::NONE.fill(t.panel).inner_margin(egui::Margin {
            left: 0,
            right: 0,
            top: t.space_4 as i8,
            bottom: t.space_2 as i8,
        });
        host.show_edge(ui, composer_panel, composer_frame, |ui| {
            kit::rule(ui);
            let id = Self::quick_ask_composer_id();
            let focused = ui.memory(|m| m.has_focus(id));
            let has_text = !self.quick_ask.composer.trim().is_empty();
            let can_send = !self.quick_ask.running
                && !self.quick_ask.summarizing
                && has_text
                && !matches!(self.conversation.state, State::NotSetUp(_));
            if focused && Self::consume_composer_enter(ui) && can_send {
                actions.push(Action::SendQuickAsk);
            }
            let box_frame = egui::Frame::NONE
                .fill(t.input_fill())
                .stroke(egui::Stroke::new(
                    1.0,
                    if focused {
                        t.form_primary
                    } else {
                        t.control_border
                    },
                ))
                .corner_radius(t.radius_md)
                .inner_margin(egui::Margin::symmetric(t.space_6 as i8, t.space_4 as i8));
            ui_kit::Container::show_backing(ui, box_frame, |ui| {
                ui.set_width(ui.available_width().max(80.0));
                let composer_hint = if self.quick_ask.entries.is_empty() {
                    "Ask about Sparksmith, brainstorm, or compare parts (read-only)…"
                } else {
                    "Ask a follow-up…"
                };
                let edit = egui::TextEdit::multiline(&mut self.quick_ask.composer)
                    .id(id)
                    .frame(egui::Frame::NONE)
                    .hint_text(composer_hint)
                    .desired_rows(2)
                    .desired_width(ui.available_width())
                    .char_limit(MAX_MESSAGE_BYTES);
                let _ = ui.add(edit);
                ui.add_space(t.space_4);
                ui.horizontal(|ui| {
                    ui.set_min_height(t.control_height);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.quick_ask.running {
                            if ui_kit::button(ui, "Stop", Button::Small).clicked() {
                                actions.push(Action::StopQuickAsk);
                            }
                        } else if kit::primary(ui, "Ask", can_send).clicked() {
                            actions.push(Action::SendQuickAsk);
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            let hint = if self.conversation.state.busy() {
                                "Design build running in background · isolated Q&A"
                            } else {
                                "Ephemeral · never edits board or Design history"
                            };
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(hint)
                                        .size(t.font_small)
                                        .color(t.form_dim),
                                )
                                .truncate()
                                .selectable(false),
                            );
                        });
                    });
                });
            });
        });

        let transcript_h = ui.available_height().max(t.control_height * 2.0);
        let scrollbar_gutter =
            ui.spacing().scroll.bar_width + ui.spacing().scroll.bar_inner_margin + t.space_8;
        let content_w = (ui.available_width() - scrollbar_gutter).max(120.0);
        egui::ScrollArea::vertical()
            .id_salt("assistant-quick-ask-transcript")
            .max_height(transcript_h)
            .min_scrolled_height(transcript_h)
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(t.space_4 as i8, t.space_4 as i8))
                    .show(ui, |ui| {
                        let inner_w = (content_w - t.space_8).max(112.0);
                        ui.set_width(inner_w);
                        ui.set_max_width(inner_w);
                        if self.quick_ask.entries.is_empty() {
                            chat_cards::card(ui, "Quick Ask / Help", "Read-only", |ui| {
                                chat_cards::line(
                                    ui,
                                    "Brainstorm, compare parts, or ask how Sparksmith works across multiple turns — without polluting your Design thread or KV cache.",
                                );
                                chat_cards::note(
                                    ui,
                                    "Grounded automatically in offline help guides + a read-only board snapshot. Works even while a Design build is running — click Summarize & Transfer → anytime to bring conclusions into Design Chat.",
                                );
                            });
                        } else {
                            for entry in &self.quick_ask.entries {
                                ui.add_space(t.space_6);
                                you(ui, &entry.question, "Quick Ask · Read-only", &[], &[], actions);
                                ui.add_space(t.space_4);
                                if !entry.help_topics.is_empty() {
                                    let titles: Vec<&str> = entry
                                        .help_topics
                                        .iter()
                                        .map(|(_, title)| title.as_str())
                                        .collect();
                                    kit::note_line(ui, &format!("Help refs: {}", titles.join(" · ")));
                                }
                                if let Some(err) = &entry.error {
                                    kit::refusal_wrapped(ui, err);
                                } else if entry.answer.trim().is_empty() && entry.pending {
                                    kit::note_line(ui, "Thinking…");
                                } else {
                                    markdown(ui, &entry.answer);
                                }
                                if !entry.pending && entry.error.is_none() {
                                    ui.add_space(t.space_4);
                                    if ui_kit::button(
                                        ui,
                                        "Continue in Design Chat →",
                                        Button::Small,
                                    )
                                    .clicked()
                                    {
                                        actions.push(Action::ContinueQuickAskInDesign(entry.id));
                                    }
                                }
                            }
                        }
                    });
            });
    }

    /// Quiet privacy mode indicator in the header: links straight to `Settings › AI`
    /// (single source of truth). Shows a subtle lock glyph + tooltip when locked to
    /// `EU Sovereign` (never `"EU Sovereign (Locked)"`).
    fn render_privacy_mode_indicator(
        &self,
        ui: &mut Ui,
        as_badge: bool,
        actions: &mut Vec<Action>,
    ) {
        let t = Tokens::get();
        let locked = self.conversation.locked_sovereign || self.conversation.plan_locked_sovereign;
        let label = if locked {
            labels::privacy_mode_label(AiPrivacyMode::EuSovereign)
        } else if let Some(served) = self.conversation.served_mode() {
            labels::privacy_mode_label(served)
        } else if let Some(wire) = self
            .conversation
            .relay_telemetry
            .as_ref()
            .and_then(|meta| meta.mode.as_deref())
        {
            labels::privacy_mode_label_from_wire(wire)
        } else {
            labels::privacy_mode_label(self.conversation.requested_mode())
        };
        let tooltip = if self.conversation.locked_sovereign {
            format!("{label} (locked by Hub project policy) · Click to open Settings › AI")
        } else if self.conversation.plan_locked_sovereign {
            format!("{label} (plan policy) · Click to manage in Settings › AI")
        } else {
            format!("AI privacy mode: {label} · Click to change in Settings › AI")
        };

        let resp = if as_badge {
            let tone = if locked || label == labels::privacy_mode_label(AiPrivacyMode::EuSovereign)
            {
                ChipTone::Success
            } else {
                ChipTone::Muted
            };
            let style = tone.style(&t);
            let frame = egui::Frame::NONE
                .fill(style.fill)
                .stroke(egui::Stroke::new(1.0, style.border))
                .corner_radius(t.radius_sm)
                .inner_margin(egui::Margin::symmetric(t.space_6 as i8, t.space_2 as i8));
            let inner = ui_kit::Container::show_backing(ui, frame, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = t.space_4;
                    if locked {
                        let (icon_rect, _) = ui.allocate_exact_size(
                            vec2(t.font_small, t.font_small),
                            egui::Sense::hover(),
                        );
                        sparksmith_ui::icons::paint_on(
                            ui.painter(),
                            icon_rect,
                            "shield",
                            None,
                            1.0,
                        );
                    }
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(label)
                                .font(type_face::medium(t.font_small))
                                .color(style.ink),
                        )
                        .selectable(false),
                    );
                });
            });
            ui.interact(
                inner.response.rect,
                ui.make_persistent_id("assistant-privacy-badge"),
                egui::Sense::click(),
            )
        } else {
            let font = egui::FontId::proportional(t.font_small);
            let galley = ui
                .painter()
                .layout_no_wrap(label.to_owned(), font.clone(), t.form_dim);
            let lock_w = if locked {
                t.font_small + t.space_4
            } else {
                0.0
            };
            let size = vec2(
                lock_w + galley.size().x + t.space_4,
                galley.size().y.max(t.font_small) + t.space_4,
            );
            let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
            if resp.hovered() || resp.has_focus() {
                ui.painter().rect_filled(rect, t.radius_sm, t.hover);
            }
            let ink = if resp.hovered() {
                t.form_ink
            } else {
                t.form_dim
            };
            let mut x = rect.left() + t.space_2;
            if locked {
                let icon_rect = egui::Rect::from_center_size(
                    egui::pos2(x + t.font_small * 0.5, rect.center().y),
                    vec2(t.font_small, t.font_small),
                );
                sparksmith_ui::icons::paint_on(ui.painter(), icon_rect, "shield", None, 1.0);
                x += t.font_small + t.space_4;
            }
            let text_galley = ui.painter().layout_no_wrap(label.to_owned(), font, ink);
            ui.painter().galley(
                egui::pos2(x, rect.center().y - text_galley.size().y / 2.0),
                text_galley,
                ink,
            );
            resp
        };

        let resp = resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(tooltip);
        resp.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::Role::Button,
                true,
                format!("AI privacy mode: {label}"),
            )
        });
        if resp.clicked() {
            actions.push(Action::OpenAiModeSettings);
        }
    }

    /// Quiet clickable balance button in the composer footer (`"€17.00"` — no
    /// `"Sparksmith AI · ... · 500 NL"` jargon; full breakdown opens in the
    /// `"AI Balance & Usage"` drawer).
    fn render_balance_footer_chip(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let t = Tokens::get();
        let label_and_tip: Option<(String, &'static str)> = if self.active_is_sparksmith
            || self.conversation.provider == Some(Provider::SparksmithAccount)
        {
            let text = match &self.account_ai {
                Some(ai) => sparksmith_assist::model::account::format_eur(ai.available_neur),
                None if self.balance_loading => "…".to_owned(),
                None => "Balance".to_owned(),
            };
            Some((
                text,
                "Sparksmith AI balance & usage (click for breakdown and included searches)",
            ))
        } else if let Some(provider_label) = &self.active_provider_label {
            Some((
                provider_label.clone(),
                "Active AI provider (click for provider & usage details)",
            ))
        } else if self.signed_in
            && let Some(ai) = &self.account_ai
        {
            Some((
                sparksmith_assist::model::account::format_eur(ai.available_neur),
                "View Sparksmith AI credit balance & usage",
            ))
        } else {
            None
        };

        let Some((text, tip)) = label_and_tip else {
            return;
        };
        let font = egui::FontId::proportional(t.font_small);
        let galley = ui
            .painter()
            .layout_no_wrap(text.clone(), font.clone(), t.form_dim);
        let size = vec2(
            galley.size().x + t.space_8,
            t.control_height.min(galley.size().y + t.space_6),
        );
        let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
        if self.balance_popover_open {
            ui.painter().rect(
                rect,
                t.radius_sm,
                t.pref_well,
                egui::Stroke::new(1.0, t.control_border),
                egui::StrokeKind::Inside,
            );
        } else if resp.hovered() || resp.has_focus() {
            ui.painter().rect_filled(rect, t.radius_sm, t.hover);
        }
        let ink = if self.balance_popover_open || resp.hovered() {
            t.form_ink
        } else {
            t.form_dim
        };
        let text_galley = ui.painter().layout_no_wrap(text.clone(), font, ink);
        ui.painter().galley(
            egui::pos2(
                rect.center().x - text_galley.size().x / 2.0,
                rect.center().y - text_galley.size().y / 2.0,
            ),
            text_galley,
            ink,
        );
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &text));
        if resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(tip)
            .clicked()
        {
            self.balance_popover_open = !self.balance_popover_open;
            if self.balance_popover_open && self.account_ai.is_none() && !self.balance_loading {
                actions.push(Action::RefreshBalance);
            }
        }
    }

    fn render_balance_drawer(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let t = Tokens::get();
        ui.add_space(t.space_4);
        let aside = if self.active_is_sparksmith {
            "Sparksmith AI"
        } else {
            self.active_provider_label.as_deref().unwrap_or("Provider")
        };
        chat_cards::card(ui, "AI Balance & Usage", aside, |ui| {
            if !self.active_is_sparksmith {
                let name = self
                    .active_provider_label
                    .as_deref()
                    .unwrap_or("Custom BYOK");
                chat_cards::line(ui, &format!("Active provider: {name} (BYOK / Local)"));
                if self.signed_in {
                    chat_cards::note(
                        ui,
                        "You are signed into Sparksmith. Switch to Sparksmith AI to use prepaid account credit.",
                    );
                }
            }
            if let Some(ai) = &self.account_ai {
                let breakdown = aggregate_usage_by_category(ai);
                let avail = sparksmith_assist::model::account::format_eur(ai.available_neur);
                let month = sparksmith_assist::model::account::format_eur(ai.month_neur);
                chat_cards::line(
                    ui,
                    &format!("Available balance: {avail}  ·  This month: {month}"),
                );
                if let Some(search) = ai.search
                    && let (Some(rem), Some(inc)) =
                        (search.included_remaining, search.included_per_month)
                {
                    chat_cards::note(
                        ui,
                        &format!("NL part searches: {rem} / {inc} included remaining"),
                    );
                }
                if !breakdown.categories.is_empty() {
                    ui.add_space(t.space_4);
                    ui.add(egui::Label::new(
                        egui::RichText::new("Spend by category")
                            .font(type_face::semibold(t.font_small))
                            .color(t.form_dim),
                    ));
                    for cat in &breakdown.categories {
                        let cost = sparksmith_assist::model::account::format_eur(cat.cost_neur);
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&cat.label)
                                        .size(t.font_small)
                                        .color(t.form_ink),
                                )
                                .truncate(),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.add(egui::Label::new(
                                        egui::RichText::new(format!("{cost} ({})", cat.requests))
                                            .size(t.font_small)
                                            .color(t.form_dim),
                                    ));
                                },
                            );
                        });
                    }
                }
                if breakdown.total_input_tokens > 0 {
                    let pct = (breakdown.cached_input_tokens as f64
                        / breakdown.total_input_tokens as f64
                        * 100.0)
                        .round() as u32;
                    let cached_k = breakdown.cached_input_tokens / 1_000;
                    chat_cards::note(
                        ui,
                        &format!("Prompt cache hit: {pct}% ({cached_k}k cached input tokens)"),
                    );
                }
            } else if self.balance_loading {
                chat_cards::note(ui, "Reading Sparksmith AI credit balance…");
            } else if let Some(err) = &self.balance_error {
                chat_cards::note(ui, err);
            } else if !self.signed_in {
                chat_cards::note(
                    ui,
                    "Sign in to your Sparksmith account to view prepaid AI credits.",
                );
            }
            ui.add_space(t.space_4);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = t.space_6;
                if self.signed_in
                    && !self.active_is_sparksmith
                    && ui_kit::button(ui, "Switch to Sparksmith AI", Button::Primary).clicked()
                {
                    actions.push(Action::SwitchToSparksmithAi);
                }
                if self.signed_in && ui_kit::button(ui, "Refresh", Button::Small).clicked() {
                    actions.push(Action::RefreshBalance);
                }
                if self.signed_in
                    && ui_kit::button(ui, "Top up / Settings…", Button::Small).clicked()
                {
                    actions.push(Action::OpenAccountTopUp);
                }
                if !self.signed_in && ui_kit::button(ui, "Settings › AI…", Button::Small).clicked()
                {
                    actions.push(Action::ConnectModel);
                }
                if ui_kit::button(ui, "Close", Button::Small).clicked() {
                    self.balance_popover_open = false;
                }
            });
        });
    }

    fn render_checkpoint_banner(
        &self,
        ui: &mut Ui,
        has_placed_parts: bool,
        actions: &mut Vec<Action>,
    ) {
        let Some((step, summary)) = &self.conversation.active_checkpoint else {
            return;
        };
        let t = Tokens::get();
        let stage = checkpoint_stage_label(step);
        let guidance = checkpoint_guidance_copy(step, has_placed_parts);
        chat_cards::card_with_variant(
            ui,
            CardVariant::Decision,
            &format!("Checkpoint · {stage}"),
            "Guided",
            |ui| {
                if !summary.is_empty() {
                    egui::ScrollArea::vertical()
                        .id_salt(("checkpoint-brief", step))
                        .max_height(180.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            markdown_with_style(ui, summary, t.font_small, t.text);
                        });
                    ui.add_space(t.space_4);
                }
                chat_cards::note(ui, guidance);
                let buttons = [
                    chat_cards::FooterButton::new("Switch to Full auto"),
                    chat_cards::FooterButton::primary("Continue →"),
                ];
                match chat_cards::footer(ui, &buttons) {
                    Some(0) => actions.push(Action::SetMode(AssistantMode::FullAuto)),
                    Some(1) => actions.push(Action::ContinueCheckpoint),
                    _ => {}
                }
            },
        );
        ui.add_space(t.space_4);
    }

    /// Single 6-stage horizontal progress rail shown ONLY while a workflow run
    /// is active (never rendered when idle — eliminates duplicate `"Ready"` and
    /// competing progress indicators).
    fn render_mission_stage_rail(&mut self, ui: &mut Ui) {
        let has_workflow = !self.conversation.mission_checklist.is_empty()
            && (self.run.is_some()
                || self.conversation.state.busy()
                || self
                    .conversation
                    .mission_checklist
                    .iter()
                    .any(|s| s.state == MissionStepState::Active));
        if !has_workflow {
            return;
        }
        let t = Tokens::get();
        let stages = map_mission_steps_to_stages(
            self.conversation.active_workflow_id.as_deref(),
            &self.conversation.mission_checklist,
        );
        if stages.is_empty() {
            return;
        }
        ui.add_space(t.space_6);
        let segments: Vec<StageSegment<'_>> = stages
            .iter()
            .map(|stage| StageSegment {
                label: stage.label.as_str(),
                state: stage.state,
            })
            .collect();
        let _ = stage_progress_bar_with_states(ui, &segments);

        // Show active / warning steps inside the current stage as crisp single rows.
        let active_stage = stages
            .iter()
            .find(|s| s.state == StepState::Running || s.state == StepState::Check);
        if let Some(stage) = active_stage
            && !stage.steps.is_empty()
        {
            ui.add_space(t.space_2);
            for (title, state) in &stage.steps {
                if matches!(state, StepState::Running | StepState::Check) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = t.space_6;
                        let _ = chat_cards::render_step_mark_sized(ui, *state, t.font_small);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(title)
                                    .size(t.font_small)
                                    .color(t.form_ink),
                            )
                            .truncate()
                            .selectable(false),
                        );
                    });
                }
            }
        }

        // Optional unified disclosure (`kit::disclosure_header`) to inspect all steps.
        if self.conversation.mission_checklist.len() > 1 {
            ui.add_space(t.space_2);
            let done = self
                .conversation
                .mission_checklist
                .iter()
                .filter(|s| s.state == MissionStepState::Done)
                .count();
            let total = self.conversation.mission_checklist.len();
            let toggle_title = format!("Steps ({done}/{total})");
            let id = ui.make_persistent_id("assistant-mission-steps-disclosure");
            let _ = ui_kit::disclosure_header(ui, id, &toggle_title, &mut self.mission_stages_open);
            if self.mission_stages_open {
                egui::Frame::NONE
                    .inner_margin(egui::Margin {
                        left: t.space_12 as i8,
                        right: 0,
                        top: t.space_2 as i8,
                        bottom: t.space_2 as i8,
                    })
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = t.space_2;
                        for step in &self.conversation.mission_checklist {
                            let state = mission_step_state(step.state);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = t.space_6;
                                let _ = chat_cards::render_step_mark_sized(ui, state, t.font_small);
                                let ink = match state {
                                    StepState::Running | StepState::Check => t.form_ink,
                                    _ => t.form_dim,
                                };
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(&step.title)
                                            .size(t.font_small)
                                            .color(ink),
                                    )
                                    .truncate()
                                    .selectable(false),
                                );
                            });
                        }
                    });
            }
        }
    }

    fn transcript(
        &mut self,
        ui: &mut Ui,
        now: &Now,
        cards: &mut crate::workflow_cards::WorkflowCards,
        engine: &sparksmith_core::Engine,
        actions: &mut Vec<Action>,
    ) {
        let t = Tokens::get();
        let mut toggled = None;
        let mut toggled_group = None;
        let current_expanded = self.expanded_card.active().cloned();
        let mut open_expanded: Option<ExpandedCardId> = None;
        let mut close_expanded = false;
        let mut rendered_proposals = HashSet::new();
        let asking = self.asking.as_ref().map(|a| a.card.clone());
        let last_open_proposal = (!self.conversation.state.busy())
            .then(|| {
                engine
                    .project()
                    .floorplan
                    .proposals
                    .iter()
                    .rev()
                    .find(|p| p.status == sparksmith_core::model::floorplan::ProposalStatus::Open)
                    .map(|p| p.id)
            })
            .flatten();
        let last = (!self.conversation.state.busy())
            .then(|| self.conversation.last_summary())
            .flatten();
        let items_len = self.conversation.items.len();
        let mut index = 0usize;
        while index < items_len {
            ui.add_space(t.space_6);
            // Collapse every contiguous run of internal agent work (tool calls,
            // reasoning, and intermediate narration followed by further calls or
            // reasoning before a user-facing milestone) into one calm Work-Trace
            // disclosure row.
            if let Some(end) = work_trace_span_end(&self.conversation.items, index) {
                let start = index;
                index = end;
                let tail_running = end == items_len && self.conversation.state == State::Running;
                let turn_elapsed = tail_running
                    .then(|| self.conversation.elapsed_seconds() as f32)
                    .filter(|s| *s >= 0.05);
                let summary = summarize_work_trace(
                    &self.conversation.items[start..end],
                    tail_running,
                    turn_elapsed,
                );
                if summary.running {
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(120));
                }
                let group_open = self.expanded_groups.contains(&start);
                let step_state = if summary.running {
                    Some(StepState::Running)
                } else if summary.unresolved_error {
                    Some(StepState::Check)
                } else if summary.call_count > 0 {
                    Some(StepState::Done)
                } else {
                    None
                };
                ui.push_id(("assistant-work-trace", start), |ui| {
                    if disclosure_step(
                        ui,
                        group_open,
                        &summary.headline,
                        &summary.status,
                        step_state,
                    )
                    .clicked()
                    {
                        toggled_group = Some(start);
                    }
                    if group_open {
                        egui::Frame::NONE
                            .inner_margin(egui::Margin {
                                left: t.space_12 as i8,
                                right: 0,
                                top: t.space_2 as i8,
                                bottom: t.space_2 as i8,
                            })
                            .show(ui, |ui| {
                                for offset in start..end {
                                    match &self.conversation.items[offset] {
                                        Item::Reasoning(text) => {
                                            ui.push_id(
                                                ("assistant-trace-reasoning", offset),
                                                |ui| {
                                                    reasoning_prose(ui, text);
                                                },
                                            );
                                            ui.add_space(t.space_4);
                                        }
                                        Item::Reply(text) => {
                                            ui.push_id(
                                                ("assistant-trace-narration", offset),
                                                |ui| {
                                                    reasoning_prose(ui, text);
                                                },
                                            );
                                            ui.add_space(t.space_4);
                                        }
                                        Item::Call(row) => {
                                            let row_open = self.expanded.contains(&offset);
                                            ui.push_id(("assistant-call-row", offset), |ui| {
                                                if render_call_row(ui, row, row_open) {
                                                    toggled = Some(offset);
                                                }
                                            });
                                        }
                                        _ => {}
                                    }
                                }
                            });
                    }
                });
                continue;
            }
            let open = self.expanded.contains(&index);
            if let Item::Proposal(proposal_id) = self.conversation.items[index] {
                rendered_proposals.insert(proposal_id);
                ui.push_id(("assistant-item", index), |ui| {
                    self.render_proposal_card(
                        ui,
                        engine,
                        proposal_id,
                        last_open_proposal == Some(proposal_id),
                        actions,
                    );
                });
                index += 1;
                continue;
            }
            let item = &mut self.conversation.items[index];
            ui.push_id(("assistant-item", index), |ui| match item {
                Item::You {
                    text,
                    context,
                    attachments,
                    snapshots,
                } => you(ui, text, context, attachments, snapshots, actions),
                Item::Reply(text) => markdown(ui, text),
                Item::Reasoning(text) => {
                    let preview = markdown::preview_line(text);
                    let header = if preview.is_empty() {
                        "Reasoning"
                    } else {
                        preview.as_str()
                    };
                    if disclosure(ui, open, header, "", None).clicked() {
                        toggled = Some(index);
                    }
                    if open {
                        reasoning_prose(ui, text);
                    }
                }
                Item::Call(_) => {}
                Item::Ask(card) => ask(ui, card, actions),
                Item::Question(card) => {
                    let active = asking.as_deref() == Some(card.card.as_str());
                    let card_key = ExpandedCardId::Question(card.card.clone());
                    if card.answer.is_none() && current_expanded.as_ref() == Some(&card_key) {
                        if expanded_card::inline_placeholder(ui, &card.title) {
                            close_expanded = true;
                        }
                    } else {
                        let (choice, expand_clicked) = questions::show_inline(ui, card, active);
                        if expand_clicked {
                            open_expanded = Some(card_key);
                        }
                        if let Some(choice) = choice {
                            actions.push(Action::Question {
                                card: card.card.clone(),
                                choice,
                            });
                        }
                    }
                }
                Item::Summary(card) => summary(ui, card, now, last == Some(card.id), actions),
                Item::Workflow(key) => {
                    if let Some(action) = cards.show_key(ui, *key) {
                        actions.push(Action::Card(action));
                    }
                }
                Item::Run(key) => self.blocks.show_key(ui, *key, engine),
                Item::Proposal(_) => {}
                Item::AnchorLock(card) => {
                    let card_key = ExpandedCardId::AnchorLock(card.id);
                    if card.status_note.is_none() && current_expanded.as_ref() == Some(&card_key) {
                        if expanded_card::inline_placeholder(ui, &card.title) {
                            close_expanded = true;
                        }
                    } else {
                        let rows: Vec<mission_cards::AnchorRow<'_>> = card
                            .anchors
                            .iter()
                            .map(|a| mission_cards::AnchorRow {
                                id: &a.id,
                                label: &a.label,
                                kind: match a.kind {
                                    AnchorKind::Connector => mission_cards::AnchorKind::Connector,
                                    AnchorKind::MountingHole => {
                                        mission_cards::AnchorKind::MountingHole
                                    }
                                    AnchorKind::BoardEdge => mission_cards::AnchorKind::BoardEdge,
                                    AnchorKind::Keepout => mission_cards::AnchorKind::Keepout,
                                },
                                detail: &a.detail,
                                already_locked: a.already_locked,
                            })
                            .collect();
                        let view = mission_cards::AnchorLockView {
                            title: &card.title,
                            summary: &card.summary,
                            anchors: &rows,
                            status_note: card.status_note.as_deref(),
                        };
                        let id = egui::Id::unique(("mission-anchor-lock", card.id));
                        let (choice, expand_clicked) = mission_cards::anchor_lock_card_expandable(
                            ui,
                            id,
                            &view,
                            &mut card.selected,
                            card.status_note.is_none(),
                            true,
                        );
                        if expand_clicked {
                            open_expanded = Some(card_key);
                        }
                        match choice {
                            Some(mission_cards::AnchorLockAction::LockSelected) => {
                                let refdes = card
                                    .anchors
                                    .iter()
                                    .filter(|a| card.selected.contains(&a.id))
                                    .filter_map(|a| a.refdes.clone())
                                    .collect();
                                let edge_ids = card
                                    .anchors
                                    .iter()
                                    .filter(|a| card.selected.contains(&a.id))
                                    .filter_map(|a| a.edge_id)
                                    .collect();
                                actions.push(Action::MissionAnchorLock {
                                    card_id: card.id,
                                    refdes,
                                    edge_ids,
                                    skip: false,
                                });
                            }
                            Some(mission_cards::AnchorLockAction::Skip) => {
                                actions.push(Action::MissionAnchorLock {
                                    card_id: card.id,
                                    refdes: Vec::new(),
                                    edge_ids: Vec::new(),
                                    skip: true,
                                });
                            }
                            None => {}
                        }
                    }
                }
                Item::PlacementPicker(card) => {
                    let card_key = ExpandedCardId::PlacementPicker(card.id);
                    if card.status_note.is_none() && current_expanded.as_ref() == Some(&card_key) {
                        if expanded_card::inline_placeholder(ui, &card.title) {
                            close_expanded = true;
                        }
                    } else {
                        let options: Vec<mission_cards::PlacementOptionView<'_>> = card
                            .options
                            .iter()
                            .map(|opt| mission_cards::PlacementOptionView {
                                label: &opt.label,
                                title: &opt.title,
                                hpwl_mm: opt.hpwl_mm,
                                airwire_crossings: opt.airwire_crossings,
                                routability_pct: opt.routability_pct,
                                plan_notes_short: opt.plan_notes_short,
                                plan_notes_label: &opt.plan_notes_label,
                                rationale: &opt.rationale,
                                recommended: opt.recommended,
                            })
                            .collect();
                        let view = mission_cards::PlacementPickerView {
                            title: &card.title,
                            summary: &card.summary,
                            options: &options,
                            status_note: card.status_note.as_deref(),
                        };
                        let ((choice, hovered), expand_clicked) =
                            mission_cards::placement_picker_card_expandable(
                                ui,
                                &view,
                                card.status_note.is_none(),
                                true,
                            );
                        if expand_clicked {
                            open_expanded = Some(card_key);
                        }
                        if let Some(opt_idx) = hovered {
                            self.placement_option_hovered = Some((card.id, opt_idx));
                        }
                        if let Some(mission_cards::PlacementPickerAction::Apply(option_index)) =
                            choice
                        {
                            actions.push(Action::MissionPlacementApply {
                                card_id: card.id,
                                option_index,
                            });
                        }
                    }
                }
                Item::AutorouteRepair(card) => {
                    let card_key = ExpandedCardId::AutorouteRepair(card.id);
                    if card.status_note.is_none() && current_expanded.as_ref() == Some(&card_key) {
                        if expanded_card::inline_placeholder(ui, &card.title) {
                            close_expanded = true;
                        }
                    } else {
                        let cores: Vec<mission_cards::ConflictCoreRow<'_>> = card
                            .conflict_cores
                            .iter()
                            .map(|c| mission_cards::ConflictCoreRow {
                                id: &c.id,
                                nets: &c.nets,
                                region: &c.region,
                                detail: &c.detail,
                            })
                            .collect();
                        let stuck_blocked = if self.conversation.locked_sovereign {
                            Some("Disabled: Hub project is locked to EU Sovereign / NDA mode.")
                        } else if self.conversation.ai_privacy_mode
                            == sparksmith_assist::model::AiPrivacyMode::EuSovereign
                        {
                            Some("Disabled while EU Sovereign privacy mode is active.")
                        } else {
                            None
                        };
                        let view = mission_cards::AutorouteRepairView {
                            title: &card.title,
                            open_nets: card.open_nets,
                            portal_overflows: card.portal_overflows,
                            return_path_breaks: card.return_path_breaks,
                            drc_errors: card.drc_errors,
                            conflict_cores: &cores,
                            repair_summary: card.repair_summary.as_deref(),
                            can_apply_repair: card.proposal_id.is_some()
                                || card.repair_summary.is_some(),
                            report_stuck_route_blocked: stuck_blocked,
                            status_note: card.status_note.as_deref(),
                        };
                        let (choice, expand_clicked) =
                            mission_cards::autoroute_repair_card_expandable(
                                ui,
                                &view,
                                card.status_note.is_none(),
                                true,
                            );
                        if expand_clicked {
                            open_expanded = Some(card_key);
                        }
                        match choice {
                            Some(mission_cards::AutorouteRepairAction::SuggestFixes) => {
                                actions.push(Action::MissionAutorouteSuggest { card_id: card.id });
                            }
                            Some(mission_cards::AutorouteRepairAction::ApplyRepair) => {
                                actions.push(Action::MissionAutorouteApplyRepair {
                                    card_id: card.id,
                                    proposal_id: card.proposal_id,
                                });
                            }
                            Some(mission_cards::AutorouteRepairAction::ReportStuckRoute) => {
                                actions.push(Action::MissionAutorouteReportStuck);
                            }
                            None => {}
                        }
                    }
                }
                Item::VisualCritiqueFab(card) => {
                    let items: Vec<mission_cards::CritiqueItemRow<'_>> = card
                        .items
                        .iter()
                        .map(|it| mission_cards::CritiqueItemRow {
                            status: match it.state {
                                CritiqueState::Pass => mission_cards::CritiqueStatus::Pass,
                                CritiqueState::Warn => mission_cards::CritiqueStatus::Warn,
                                CritiqueState::Fixable => mission_cards::CritiqueStatus::Fixable,
                            },
                            title: &it.title,
                            detail: &it.detail,
                        })
                        .collect();
                    let snapshot =
                        card.snapshot
                            .map(|(tex, width, height)| mission_cards::SnapshotPreview {
                                texture: egui::TextureId::Managed(tex),
                                width,
                                height,
                            });
                    let view = mission_cards::VisualCritiqueFabView {
                        title: &card.title,
                        snapshot,
                        snapshot_caption: &card.snapshot_caption,
                        items: &items,
                        fab_summary: &card.fab_summary,
                        blocking_count: card.blocking_count,
                        status_note: card.status_note.as_deref(),
                    };
                    match mission_cards::visual_critique_fab_card(
                        ui,
                        &view,
                        card.status_note.is_none(),
                    ) {
                        Some(mission_cards::VisualCritiqueFabAction::RefreshSnapshot) => {
                            actions.push(Action::MissionVisualRefresh { card_id: card.id });
                        }
                        Some(mission_cards::VisualCritiqueFabAction::GenerateFab) => {
                            actions.push(Action::MissionGenerateFab { card_id: card.id });
                        }
                        None => {}
                    }
                }
                Item::SubagentGroup(card) => {
                    let any_active = card.tasks.iter().any(|task| {
                        matches!(
                            task.status,
                            sparksmith_assist::subagent::SubagentStatus::Queued
                                | sparksmith_assist::subagent::SubagentStatus::Running
                        )
                    });
                    if any_active {
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_millis(120));
                    }
                    let winner_idx = card
                        .tasks
                        .iter()
                        .enumerate()
                        .filter(|(_, task)| {
                            task.isolation == sparksmith_assist::subagent::Isolation::BoardClone
                                && task.status
                                    == sparksmith_assist::subagent::SubagentStatus::Completed
                                && task.changeset_id.is_some()
                        })
                        .max_by(|(_, a), (_, b)| {
                            let sa = a.scorecard.as_ref().map_or(f64::NEG_INFINITY, |s| s.score);
                            let sb = b.scorecard.as_ref().map_or(f64::NEG_INFINITY, |s| s.score);
                            sa.total_cmp(&sb)
                        })
                        .map(|(i, _)| i);
                    let rows: Vec<subagent_cards::SubagentTaskRowView<'_>> = card
                        .tasks
                        .iter()
                        .enumerate()
                        .map(|(i, task)| subagent_cards::SubagentTaskRowView {
                            id: &task.id,
                            role: match task.role {
                                sparksmith_assist::model::AgentRole::Coordinator => {
                                    subagent_cards::SubagentRoleTag::Coordinator
                                }
                                sparksmith_assist::model::AgentRole::Research => {
                                    subagent_cards::SubagentRoleTag::Research
                                }
                                sparksmith_assist::model::AgentRole::PartAuthor => {
                                    subagent_cards::SubagentRoleTag::PartAuthor
                                }
                                sparksmith_assist::model::AgentRole::Review => {
                                    subagent_cards::SubagentRoleTag::Review
                                }
                                sparksmith_assist::model::AgentRole::LayoutSandbox => {
                                    subagent_cards::SubagentRoleTag::LayoutSandbox
                                }
                                sparksmith_assist::model::AgentRole::Summarize
                                | sparksmith_assist::model::AgentRole::QuickAsk => {
                                    subagent_cards::SubagentRoleTag::Summarize
                                }
                            },
                            isolation: match task.isolation {
                                sparksmith_assist::subagent::Isolation::ReadOnly => {
                                    subagent_cards::SubagentIsolationTag::ReadOnly
                                }
                                sparksmith_assist::subagent::Isolation::BoardClone => {
                                    subagent_cards::SubagentIsolationTag::BoardClone
                                }
                            },
                            status: match task.status {
                                sparksmith_assist::subagent::SubagentStatus::Queued => {
                                    subagent_cards::SubagentTaskStatus::Queued
                                }
                                sparksmith_assist::subagent::SubagentStatus::Running => {
                                    subagent_cards::SubagentTaskStatus::Running
                                }
                                sparksmith_assist::subagent::SubagentStatus::Completed => {
                                    subagent_cards::SubagentTaskStatus::Completed
                                }
                                sparksmith_assist::subagent::SubagentStatus::Failed => {
                                    subagent_cards::SubagentTaskStatus::Failed
                                }
                                sparksmith_assist::subagent::SubagentStatus::Cancelled => {
                                    subagent_cards::SubagentTaskStatus::Cancelled
                                }
                            },
                            turns_used: task.turns_used,
                            summary: &task.summary,
                            scorecard: task.scorecard.as_ref().map(|sc| {
                                subagent_cards::SubagentScorecardView {
                                    erc_errors: sc.erc_errors,
                                    drc_errors: sc.drc_errors,
                                    unrouted_nets: sc.unrouted_nets,
                                    total_wire_length_mm: sc.total_wire_length_mm,
                                    via_count: sc.via_count,
                                    ops_count: sc.ops_count,
                                    score: sc.score,
                                }
                            }),
                            changeset_id: task.changeset_id.as_deref(),
                            is_winner: winner_idx == Some(i),
                            applied: task.applied,
                        })
                        .collect();
                    let view = subagent_cards::SubagentGroupView {
                        group_id: &card.group_id,
                        tasks: &rows,
                        expanded: card.expanded,
                        applied_note: card.applied_note.as_deref(),
                    };
                    let id = egui::Id::unique(("subagent-group-card", index));
                    match subagent_cards::subagent_group_card(ui, id, &view) {
                        Some(subagent_cards::SubagentGroupAction::ToggleExpanded) => {
                            card.expanded = !card.expanded;
                        }
                        Some(subagent_cards::SubagentGroupAction::ApplyCandidate(changeset_id)) => {
                            actions.push(Action::ApplySubagentCandidate {
                                group_id: card.group_id.clone(),
                                changeset_id,
                            });
                        }
                        None => {}
                    }
                }
                Item::Condensed { line, record } => {
                    kit::rule(ui);
                    if disclosure(ui, open, line, "", None).clicked() {
                        toggled = Some(index);
                    }
                    if open {
                        reasoning_prose(ui, record);
                    }
                }
            });
            index += 1;
        }
        // Surface any open proposals not yet placed inline in the transcript.
        let extra_open: Vec<sparksmith_core::Id> = engine
            .project()
            .floorplan
            .proposals
            .iter()
            .filter(|p| {
                p.status == sparksmith_core::model::floorplan::ProposalStatus::Open
                    && !rendered_proposals.contains(&p.id)
            })
            .map(|p| p.id)
            .collect();
        for proposal_id in extra_open {
            ui.add_space(t.space_6);
            ui.push_id(("assistant-open-proposal", proposal_id), |ui| {
                self.render_proposal_card(
                    ui,
                    engine,
                    proposal_id,
                    last_open_proposal == Some(proposal_id),
                    actions,
                );
            });
        }
        if close_expanded {
            self.expanded_card.close();
        }
        if let Some(id) = open_expanded {
            self.expanded_card.open(id);
        }
        if let Some(index) = toggled
            && !self.expanded.remove(&index)
        {
            self.expanded.insert(index);
        }
        if let Some(group_start) = toggled_group
            && !self.expanded_groups.remove(&group_start)
        {
            self.expanded_groups.insert(group_start);
        }
    }

    fn render_proposal_card(
        &mut self,
        ui: &mut Ui,
        engine: &sparksmith_core::Engine,
        proposal_id: sparksmith_core::Id,
        active: bool,
        actions: &mut Vec<Action>,
    ) {
        let project = engine.project();
        let Some(proposal) = project
            .floorplan
            .proposals
            .iter()
            .find(|p| p.id == proposal_id)
        else {
            return;
        };
        let metrics: Vec<chat_cards::ProposalMetricRow<'_>> = proposal
            .metrics
            .iter()
            .map(|m| chat_cards::ProposalMetricRow {
                label: &m.label,
                before: &m.before,
                after: &m.after,
                improved: m.improved,
            })
            .collect();
        let owned_facts: Vec<(&'static str, String)> = proposal
            .rationale
            .as_ref()
            .map(|r| {
                r.facts
                    .iter()
                    .map(|f| crate::pcb_editor::format_fact_ref(project, f))
                    .collect()
            })
            .unwrap_or_default();
        let facts: Vec<(&str, &str)> = owned_facts.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let status_note = crate::pcb_editor::proposal_status_note(project, proposal);
        let title = proposal.summary.as_str();
        let view = chat_cards::ProposalCardView {
            title,
            summary: "",
            kind_badge: crate::pcb_editor::proposal_kind_badge(proposal.kind),
            metrics: &metrics,
            rationale: proposal.rationale.as_ref().map(|r| r.summary.as_str()),
            facts: &facts,
            why_expanded: self.proposal_why_expanded.contains(&proposal_id),
            status_note: status_note.as_deref(),
        };
        let (choice, hovered) = chat_cards::proposal_card(ui, &view, active);
        if hovered && proposal.status == sparksmith_core::model::floorplan::ProposalStatus::Open {
            self.proposal_hovered = Some(proposal_id);
        }
        match choice {
            Some(chat_cards::ProposalCardAction::Accept) => {
                actions.push(Action::ProposalAccept(proposal_id));
            }
            Some(chat_cards::ProposalCardAction::Alternative) => {
                actions.push(Action::ProposalAlternative(proposal_id));
            }
            Some(chat_cards::ProposalCardAction::ToggleWhy) => {
                if !self.proposal_why_expanded.remove(&proposal_id) {
                    self.proposal_why_expanded.insert(proposal_id);
                }
            }
            Some(chat_cards::ProposalCardAction::Show) => {
                actions.push(Action::ProposalShow(proposal_id));
            }
            None => {}
        }
    }

    /// The `/` menu while the composer starts with `/`: the workflows by
    /// the words after it; choosing one shows its card and clears the
    /// composer.
    fn slash_menu(
        &mut self,
        ui: &mut Ui,
        cards: &mut crate::workflow_cards::WorkflowCards,
        engine: &sparksmith_core::Engine,
        actions: &mut Vec<Action>,
    ) {
        if !self.slash() {
            return;
        }
        let query = self
            .composer
            .strip_prefix('/')
            .unwrap_or_default()
            .trim()
            .to_owned();
        let focused = ui.memory(|m| m.has_focus(Self::composer_id()));
        let chosen = egui::ScrollArea::vertical()
            .id_salt("assistant-slash-menu")
            .max_height(Self::menu_list_height())
            .show(ui, |ui| {
                cards.slash_menu_with(ui, &query, focused, Some(engine))
            })
            .inner;
        if let Some(id) = chosen {
            self.composer.clear();
            actions.push(Action::Offered(id));
        }
        kit::rule(ui);
    }

    /// Whether the `/` menu shows: the composer starts with `/` and a word
    /// that is not a path.
    fn slash(&self) -> bool {
        self.composer.strip_prefix('/').is_some_and(|rest| {
            !rest
                .split_whitespace()
                .next()
                .is_some_and(|word| word.contains('/'))
        })
    }

    /// The scroll-area height of the `/` and `@` popup lists (four rows).
    fn menu_list_height() -> f32 {
        let t = Tokens::get();
        4.0 * (t.control_height + t.font_small + t.space_4) + 4.0 * t.space_4
    }

    /// The composer's cursor, as a character index (its end when unknown).
    fn cursor(&self, ctx: &egui::Context) -> usize {
        egui::TextEdit::load_state(ctx, Self::composer_id())
            .and_then(|state| state.cursor.char_range())
            .map_or_else(
                || self.composer.chars().count(),
                |range| range.primary.index.into(),
            )
    }

    fn set_cursor(ctx: &egui::Context, at: usize) {
        let id = Self::composer_id();
        let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(
                egui::text::CCursor::new(at),
            )));
        state.store(ctx, id);
    }

    /// Poll an in-flight native file/folder picker started from the `@` menu.
    fn poll_mention_picker(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.mention_picker.as_ref() else {
            return;
        };
        let picked = match pending.rx.try_recv() {
            Ok(picked) => picked,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => None,
        };
        let Some(pending) = self.mention_picker.take() else {
            return;
        };
        if let Some(path) = picked {
            let label = mentions::chip_name(&path);
            let insert = format!("@{label} ");
            let valid_at_range = pending.start <= pending.end
                && pending.end <= self.composer.len()
                && self.composer.is_char_boundary(pending.start)
                && self.composer.is_char_boundary(pending.end)
                && self
                    .composer
                    .get(pending.start..pending.end)
                    .is_some_and(|slice| slice.starts_with('@'));
            if valid_at_range
                && self.composer.len() - (pending.end - pending.start) + insert.len()
                    <= MAX_MESSAGE_BYTES
            {
                let at = self
                    .composer
                    .get(..pending.start)
                    .map_or(0, |b| b.chars().count());
                self.composer
                    .replace_range(pending.start..pending.end, &insert);
                Self::set_cursor(ctx, at + insert.chars().count());
                self.add_file(path);
            } else {
                let needs_space = !self.composer.is_empty()
                    && !self
                        .composer
                        .chars()
                        .next_back()
                        .is_some_and(char::is_whitespace);
                let extra = usize::from(needs_space) + insert.len();
                if self.composer.len() + extra <= MAX_MESSAGE_BYTES {
                    if needs_space {
                        self.composer.push(' ');
                    }
                    self.composer.push_str(&insert);
                    Self::set_cursor(ctx, self.composer.chars().count());
                    self.add_file(path);
                }
            }
        }
        self.refocus_composer = true;
        ctx.memory_mut(|m| m.request_focus(Self::composer_id()));
    }

    fn pointer_interacting_in_mention_menu(&self, ctx: &egui::Context) -> bool {
        let Some(rect) = self.mention_menu_rect else {
            return false;
        };
        ctx.input(|i| {
            let interacting =
                i.pointer.any_pressed() || i.pointer.primary_down() || i.pointer.any_released();
            if !interacting {
                return false;
            }
            i.pointer
                .interact_pos()
                .or_else(|| i.pointer.hover_pos())
                .is_some_and(|pos| rect.contains(pos))
                || i.pointer
                    .press_origin()
                    .is_some_and(|pos| rect.contains(pos))
        })
    }

    /// The `@` list while an `@` is typed before the cursor: the files and
    /// folders that match what follows it, best first; ↑↓ and Enter (or a
    /// click) put the one chosen in the message as a chip, while Tab on a
    /// folder navigates inside it. `known`: the files/folders attached in this
    /// session.
    fn refresh_mentions(&mut self, ctx: &egui::Context, now: &Now, known: &[std::path::PathBuf]) {
        self.poll_mention_picker(ctx);
        let focused = ctx.memory(|m| m.has_focus(Self::composer_id()));
        let pointer_in_menu = self.pointer_interacting_in_mention_menu(ctx);
        let typed = mentions::active(&self.composer, self.cursor(ctx));
        let keep_open = focused || (self.mention_search.visible() && pointer_in_menu);
        let Some((_, query)) = typed.filter(|_| keep_open) else {
            self.mention_search.clear();
            self.mention_menu_rect = None;
            self.mention = 0;
            return;
        };
        if self.mention_search.refresh(
            mentions::search::Request {
                query,
                revision: now.revision,
                folder: now.folder.clone(),
                known: known.to_vec(),
                team_candidates: self.team_mention_candidates.clone(),
            },
            ctx,
        ) {
            self.mention = 0;
        }
    }

    fn mention_menu(&mut self, ui: &mut Ui, now: &Now) {
        if !self.mention_search.visible() {
            self.mention_menu_rect = None;
            return;
        }
        let ctx = ui.ctx().clone();
        let Some((start, query)) = mentions::active(&self.composer, self.cursor(&ctx)) else {
            self.mention_menu_rect = None;
            return;
        };
        let height = Self::menu_list_height();
        let ready = self.mention_search.result();
        let (ranked, path_prefix) = match ready {
            Some(Ok(found)) => (found.ranked.clone(), found.path_prefix.clone()),
            _ => (Vec::new(), None),
        };
        let nav = Some(chat_cards::MenuNav::take(ui));
        let nav_tab = nav.is_some_and(|n| n.tab);
        let pointer_released_in_menu = self.mention_menu_rect.is_some_and(|rect| {
            ctx.input(|i| {
                i.pointer.any_released()
                    && i.pointer
                        .interact_pos()
                        .or_else(|| i.pointer.press_origin())
                        .is_some_and(|pos| rect.contains(pos))
            })
        });

        let titles: Vec<String> = ranked.iter().map(mentions::Candidate::menu_title).collect();
        let mut rows: Vec<chat_cards::BadgedMenuRow<'_>> = ranked
            .iter()
            .zip(&titles)
            .map(|(candidate, title)| chat_cards::BadgedMenuRow {
                title: title.as_str(),
                summary: candidate.detail.as_str(),
                badge: candidate.badge.as_str(),
                enabled: true,
            })
            .collect();
        let browse_file_idx = rows.len();
        rows.push(chat_cards::BadgedMenuRow {
            title: "Browse file…",
            summary: "Choose any file from this computer",
            badge: "BROWSE",
            enabled: true,
        });
        let browse_folder_idx = rows.len();
        rows.push(chat_cards::BadgedMenuRow {
            title: "Browse folder…",
            summary: "Attach a local folder so the assistant can read its files",
            badge: "BROWSE",
            enabled: true,
        });

        // Keep the composer's place while the search changes from loading
        // to results, including empty or truncated results.
        let container = ui.vertical(|ui| {
            egui::ScrollArea::vertical()
                .id_salt("assistant-mention-menu")
                .max_height(height)
                .min_scrolled_height(height)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    match ready {
                        None => {
                            kit::note(ui, "Searching files…");
                        }
                        Some(Err(error)) => {
                            kit::note(ui, error);
                        }
                        Some(Ok(found)) => {
                            if found.limited {
                                kit::note(
                                    ui,
                                    "Folder search limited; type @/ or @~/ to browse paths",
                                );
                            }
                            if found.ranked.is_empty() {
                                if now.folder.is_none() && !mentions::is_path_query(&query) {
                                    kit::note(
                                        ui,
                                        "Unsaved project — type @/ or @~/ to browse paths, or pick below",
                                    );
                                } else {
                                    kit::note(ui, "No matches — browse from this computer below");
                                }
                            }
                        }
                    }
                    chat_cards::menu_badged(ui, &rows, &mut self.mention, nav)
                })
                .inner
        });
        self.mention_menu_rect = Some(container.response.rect);
        let chosen = container.inner;
        kit::rule(ui);

        let end = start + 1 + query.len();
        if let Some(chosen_idx) = chosen {
            if let Some(candidate) = ranked.get(chosen_idx).cloned() {
                if candidate.kind.is_folder() && nav_tab {
                    let next_prefix = if let Some(prefix) = path_prefix {
                        format!("@{prefix}{}/", candidate.name)
                    } else if let Some(rel) = now
                        .folder
                        .as_deref()
                        .and_then(|root| candidate.path.strip_prefix(root).ok())
                    {
                        format!("@./{}/", rel.to_string_lossy().replace('\\', "/"))
                    } else {
                        format!("@{}/", candidate.path.display())
                    };
                    let at = self.composer.get(..start).map_or(0, |b| b.chars().count());
                    if end <= self.composer.len()
                        && self.composer.len() - (end - start) + next_prefix.len()
                            <= MAX_MESSAGE_BYTES
                    {
                        self.composer.replace_range(start..end, &next_prefix);
                        Self::set_cursor(&ctx, at + next_prefix.chars().count());
                    }
                    self.mention = 0;
                    self.refocus_composer = true;
                    ctx.memory_mut(|m| m.request_focus(Self::composer_id()));
                    return;
                }
                let name = format!("@{} ", candidate.chip_label());
                let at = self.composer.get(..start).map_or(0, |b| b.chars().count());
                if end <= self.composer.len()
                    && self.composer.len() + name.len() <= MAX_MESSAGE_BYTES
                {
                    self.composer.replace_range(start..end, &name);
                    Self::set_cursor(&ctx, at + name.chars().count());
                    self.add_file(candidate.path);
                }
                self.mention_search.clear();
                self.mention_menu_rect = None;
                self.mention = 0;
                self.refocus_composer = true;
                ctx.memory_mut(|m| m.request_focus(Self::composer_id()));
            } else if chosen_idx == browse_file_idx || chosen_idx == browse_folder_idx {
                let is_folder = chosen_idx == browse_folder_idx;
                let mut dialog = crate::file_picker::dialog(&ctx).set_title(if is_folder {
                    "Attach folder to chat"
                } else {
                    "Attach file to chat"
                });
                let start_dir = mentions::parse_path_query(&query, now.folder.as_deref())
                    .map(|pq| pq.parent_dir)
                    .filter(|p| p.is_dir())
                    .or_else(|| now.folder.clone().filter(|p| p.is_dir()));
                if let Some(dir) = start_dir {
                    dialog = dialog.set_directory(dir);
                }
                let picked = if is_folder {
                    crate::file_picker::pick_folder(&ctx, dialog, "sparksmith-mention-folder")
                } else {
                    crate::file_picker::pick_file(&ctx, dialog, "sparksmith-mention-file")
                };
                if let Ok(rx) = picked {
                    self.mention_picker = Some(PendingMentionPick { rx, start, end });
                }
                self.mention_search.clear();
                self.mention_menu_rect = None;
                self.mention = 0;
            }
        } else if pointer_released_in_menu {
            // Refocus composer after interacting with the menu scrollbar so the
            // menu remains open without requiring an extra click.
            self.refocus_composer = true;
            ctx.memory_mut(|m| m.request_focus(Self::composer_id()));
        }
    }

    fn add_file(&mut self, path: std::path::PathBuf) {
        if !self.files.contains(&path) && self.files.len() < MAX_MESSAGE_FILES {
            self.files.push(path);
        }
    }

    /// Paths typed in the composer that name a file or folder become chips
    /// (`@` and the file/folder name); with `all`, the one still being typed
    /// too. A chip whose `@` name left the text goes.
    pub fn chip_paths(&mut self, ctx: &egui::Context, all: bool) {
        let found = mentions::typed_paths(&self.composer, all);
        if !found.is_empty() {
            let mut cursor = self.cursor(ctx);
            for (range, path) in found.into_iter().rev() {
                let name = format!("@{}", mentions::chip_name(&path));
                let Some(old) = self.composer.get(range.clone()) else {
                    continue;
                };
                let removed = old.chars().count();
                let at = self
                    .composer
                    .get(..range.start)
                    .map_or(0, |b| b.chars().count());
                self.composer.replace_range(range, &name);
                if cursor > at {
                    cursor = (cursor + name.chars().count()).saturating_sub(removed);
                }
                self.add_file(path);
            }
            Self::set_cursor(ctx, cursor);
        }
        let text = &self.composer;
        self.files.retain(|p| {
            text.contains(&format!("@{}", mentions::chip_name(p)))
                || text.contains(&format!("@{}", mentions::file_name(p)))
        });
    }

    /// Visible rows for the composer input, growing smoothly with content up
    /// to [`COMPOSER_MAX_ROWS`] before scrolling internally so `Send`/`Stop`
    /// never clip off-screen.
    fn composer_rows(&self, ui: &Ui) -> usize {
        let width = (ui.available_width() - Tokens::get().space_8 * 2.0).max(40.0);
        let char_w = (ui.text_style_height(&egui::TextStyle::Body) * 0.52).max(5.0);
        let per_line = (width / char_w).floor().max(1.0) as usize;
        let visual: usize = self
            .composer
            .split('\n')
            .map(|line| (line.chars().count().max(1)).div_ceil(per_line))
            .sum();
        visual.clamp(COMPOSER_ROWS, COMPOSER_MAX_ROWS)
    }

    fn composer(&mut self, ui: &mut Ui, now: &Now, edit_rows: usize, actions: &mut Vec<Action>) {
        let t = Tokens::get();
        let id = Self::composer_id();
        // Enter sends (or Steers mid-run), Shift+Enter breaks the line.
        let focused = ui.memory(|m| m.has_focus(id));
        let busy = self.conversation.state.busy();
        let stopping = self.conversation.state == State::Stopping;
        let paused = self.conversation.state == State::Paused;
        let can_pause_resume =
            self.job.is_some() || self.run.as_ref().is_some_and(|r| r.waited.is_none());
        // While a question card waits, a message answers it.
        let answering = self.asking.is_some();
        let has_text = !self.composer.trim().is_empty();
        let has_snapshots = !self.snapshots.is_empty();
        let can_steer = busy && !answering && !stopping && has_text && can_pause_resume;
        let can_send = (!busy || answering)
            && (has_text || has_snapshots)
            && !matches!(self.conversation.state, State::NotSetUp(_));
        // While the `/` menu shows, Enter is its own (the `@` list took
        // its keys already).
        let slash = self.slash();
        if focused && !slash && Self::consume_composer_enter(ui) {
            if can_steer {
                actions.push(Action::Steer);
            } else if can_send {
                actions.push(Action::Send);
            }
        }
        if !self.snapshots.is_empty() {
            let mut removed = None;
            ui.horizontal_wrapped(|ui| {
                for (index, snap) in self.snapshots.iter().enumerate() {
                    let ev = chat_cards::snapshot_chip(
                        ui,
                        snap.id,
                        &snap.query_summary,
                        None,
                        true,
                        &snap.structured_context(),
                    );
                    if ev.clicked {
                        actions.push(Action::JumpToSnapshot(snap.target.clone()));
                    }
                    if ev.removed {
                        removed = Some(index);
                    }
                }
            });
            if let Some(index) = removed {
                self.snapshots.remove(index);
                crate::spot_tool::sync_queued_markers(&self.snapshots);
            }
        }
        if !self.files.is_empty() {
            let mut removed = None;
            ui.horizontal_wrapped(|ui| {
                for (index, path) in self.files.iter().enumerate() {
                    if chat_cards::file_chip(ui, &mentions::chip_name(path), true) {
                        removed = Some(index);
                    }
                }
            });
            if let Some(index) = removed {
                let path = self.files.remove(index);
                let chip = format!("@{}", mentions::chip_name(&path));
                let plain = format!("@{}", mentions::file_name(&path));
                let matched = self
                    .composer
                    .find(&chip)
                    .map(|at| (at, chip.len()))
                    .or_else(|| self.composer.find(&plain).map(|at| (at, plain.len())));
                if let Some((at, len)) = matched {
                    let mut end = at + len;
                    if self
                        .composer
                        .get(end..)
                        .is_some_and(|rest| rest.starts_with(' '))
                    {
                        end += 1;
                    }
                    self.composer.replace_range(at..end, "");
                }
            }
        }
        let line = ui.text_style_height(&egui::TextStyle::Body);
        let edit_height = line * edit_rows as f32 + t.space_8 * 2.0;
        let min_edit_height = line * COMPOSER_ROWS as f32 + t.space_8 * 2.0;
        let box_frame = egui::Frame::NONE
            .fill(t.input_fill())
            .stroke(egui::Stroke::new(
                1.0,
                if focused {
                    t.form_primary
                } else {
                    t.control_border
                },
            ))
            .corner_radius(t.radius_md)
            .inner_margin(egui::Margin::symmetric(t.space_6 as i8, t.space_4 as i8));
        ui_kit::Container::show_backing(ui, box_frame, |ui| {
            ui.set_width((ui.available_width()).max(80.0));
            egui::ScrollArea::vertical()
                .id_salt("assistant-composer-scroll")
                .max_height(edit_height)
                .min_scrolled_height(min_edit_height)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    let edit = egui::TextEdit::multiline(&mut self.composer)
                        .id(id)
                        .frame(egui::Frame::NONE)
                        .lock_focus(self.mention_search.visible())
                        .hint_text(if answering {
                            "Answer the card, or in your own words here"
                        } else if busy && !stopping {
                            "Steer the run…"
                        } else {
                            "Ask about this board, or describe a change. @ adds a file or folder"
                        })
                        .desired_rows(edit_rows)
                        .desired_width(ui.available_width())
                        .char_limit(MAX_MESSAGE_BYTES);
                    if ui.add(edit).changed() {
                        self.chip_paths(ui.ctx(), false);
                    }
                    if std::mem::take(&mut self.refocus_composer) {
                        ui.ctx().memory_mut(|m| m.request_focus(id));
                    }
                });
            ui.add_space(t.space_4);
            ui.horizontal(|ui| {
                ui.set_min_height(t.control_height);
                ui.spacing_mut().item_spacing.x = t.space_6;
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = t.space_4;
                    if busy {
                        if stopping {
                            let _ = ui_kit::button(ui, "Stopping…", Button::Enabled(false));
                        } else {
                            if answering {
                                if kit::primary(ui, "Send", can_send).clicked() {
                                    actions.push(Action::Send);
                                }
                            } else if can_pause_resume
                                && kit::primary(ui, "Steer ↵", can_steer).clicked()
                            {
                                actions.push(Action::Steer);
                            }
                            if can_pause_resume {
                                if paused {
                                    if kit::primary(ui, "Resume", true).clicked() {
                                        actions.push(Action::Resume);
                                    }
                                } else if ui_kit::button(ui, "Pause", Button::Small).clicked() {
                                    actions.push(Action::Pause);
                                }
                            }
                            if ui_kit::button(ui, "Stop", Button::Small).clicked() {
                                actions.push(Action::Stop);
                            }
                        }
                        // Quiet status + mode summary on the left during runs, with live usage in hover tooltip.
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            if self.conversation.state == State::Running {
                                ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
                            }
                            let mode_word = self.conversation.mode.label();
                            let state_word = match self.conversation.state {
                                State::Waiting => "waiting for your review",
                                State::Paused => "paused",
                                State::Stopping => "stopping…",
                                State::Window => "waiting for dialog",
                                _ => "working…",
                            };
                            let status = format!("{mode_word} · {state_word}");
                            let usage = &self.conversation.usage;
                            let seconds = usage.seconds.max(self.conversation.elapsed_seconds());
                            let usd = self.conversation.live_usd_estimate();
                            let mut tip = usage_line(
                                usage.requests,
                                usage.tokens,
                                seconds,
                                usage.usage_estimated,
                                usd,
                            );
                            if usd.is_some() {
                                tip.push('\n');
                                tip.push_str(sparksmith_assist::usage::BYO_USD_ESTIMATE_TOOLTIP);
                            }
                            let _ = ui
                                .add(
                                    egui::Label::new(
                                        egui::RichText::new(status)
                                            .size(t.font_small)
                                            .color(t.form_dim),
                                    )
                                    .truncate()
                                    .selectable(false),
                                )
                                .on_hover_text(tip);
                        });
                    } else {
                        if kit::primary(ui, "Send", can_send).clicked() {
                            actions.push(Action::Send);
                        }
                        self.render_balance_footer_chip(ui, actions);
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = t.space_6;
                            let mut guided = self.conversation.mode.is_guided();
                            if mode_pill(
                                ui,
                                &mut guided,
                                "Guided (default): pause at engineering checkpoints to inspect, drag parts, or steer",
                                "Full auto: flow end-to-end unless you click Pause or send a steering note",
                            ) {
                                let next = if guided {
                                    AssistantMode::Guided
                                } else {
                                    AssistantMode::FullAuto
                                };
                                actions.push(Action::SetMode(next));
                            }
                            let _ = crate::spot_tool::toolbar_button(ui);
                            if ui.available_width() >= 48.0 {
                                let _ = ui
                                    .add(
                                        egui::Label::new(
                                            egui::RichText::new(&now.context)
                                                .size(t.font_small)
                                                .color(t.form_dim),
                                        )
                                        .truncate()
                                        .selectable(false),
                                    )
                                    .on_hover_text(&now.context);
                            }
                        });
                    }
                });
            });
        });
    }
}

/// The limit card's action.
pub const CONTINUE: &str = "Continue (raise this turn's limit)";
/// What Continue tells the model.
pub const CONTINUE_MESSAGE: &str =
    "Continue where you stopped: the person raised the limit for this.";
/// A silent model's card's action, and what it tells the model.
pub const TRY_AGAIN: &str = "Try again";
pub const TRY_AGAIN_MESSAGE: &str =
    "The connection went silent before you were done. Continue where you stopped.";

/// Compact single-border `Guided | Full auto` segmented pill (P2-4).
///
/// Uses a subtle filled track with a single outer stroke and a borderless
/// filled active pill so there is never a cramped double-border effect, while
/// Compact segmented chip for `[Design | Quick Ask]` in the assistant bar.
fn mode_tab_chip(ui: &mut Ui, label: &str, active: bool) -> egui::Response {
    let t = Tokens::get();
    let dark = sparksmith_ui::theme::is_dark();
    let font = if active {
        type_face::semibold(t.font_small)
    } else {
        egui::FontId::proportional(t.font_small)
    };
    let ink = if active { t.form_ink } else { t.form_dim };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), ink);
    let size = vec2(
        galley.size().x + t.space_8 * 1.5,
        (t.control_height - 4.0).max(20.0),
    );
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    if active {
        let fill = if dark {
            t.control_fill
        } else {
            egui::Color32::WHITE
        };
        ui.painter().rect_filled(rect, t.radius_sm, fill);
    } else if resp.hovered() || resp.has_focus() {
        ui.painter().rect_filled(rect, t.radius_sm, t.hover);
    }
    let ink = if active || resp.hovered() {
        t.form_ink
    } else {
        t.form_dim
    };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, ink);
    ui.painter().galley(
        egui::pos2(
            rect.center().x - galley.size().x / 2.0,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        ink,
    );
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// keeping full WCAG-AA contrast and `Role::RadioButton` accessibility across
/// both Dark and Light themes. Returns `true` when `guided` changed.
pub(crate) fn mode_pill(
    ui: &mut Ui,
    guided: &mut bool,
    guided_tip: &str,
    full_auto_tip: &str,
) -> bool {
    let t = Tokens::get();
    let dark = sparksmith_ui::theme::is_dark();
    let well_fill = if dark {
        t.field
    } else {
        egui::Color32::from_rgb(0xe8, 0xed, 0xf3)
    };
    let well_border = t.control_border;
    let active_fill = if dark {
        t.control_fill
    } else {
        egui::Color32::WHITE
    };
    let active_ink = t.form_ink;
    let inactive_ink = t.form_dim;
    let hover_fill = t.hover;
    let pad = 2.0_f32;
    let inner_h = (t.control_height - 2.0 * pad).max(20.0);
    let active_font = type_face::semibold(t.font_small);
    let inactive_font = egui::FontId::proportional(t.font_small);
    let seg_pad_x = t.space_8;
    let mut changed = false;

    let frame = egui::Frame::NONE
        .fill(well_fill)
        .stroke(egui::Stroke::new(1.0, well_border))
        .corner_radius(t.control_radius)
        .inner_margin(egui::Margin::same(pad as i8));

    ui_kit::Container::show_backing(ui, frame, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            for (is_guided, label, tip) in [
                (true, "Guided", guided_tip),
                (false, "Full auto", full_auto_tip),
            ] {
                let selected = *guided == is_guided;
                let font = if selected {
                    active_font.clone()
                } else {
                    inactive_font.clone()
                };
                let text_w = ui
                    .painter()
                    .layout_no_wrap(label.to_owned(), active_font.clone(), active_ink)
                    .size()
                    .x;
                let size = vec2((text_w + 2.0 * seg_pad_x).ceil(), inner_h);
                let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
                if resp.clicked() && !selected {
                    *guided = is_guided;
                    changed = true;
                }
                let seg_radius = t.control_radius.saturating_sub(2).max(t.radius_sm);
                if selected {
                    // Filled pill with zero inner stroke (avoids double-border noise).
                    ui.painter().rect_filled(rect, seg_radius, active_fill);
                } else if resp.hovered() && ui.is_enabled() {
                    ui.painter().rect_filled(rect, seg_radius, hover_fill);
                }
                if resp.has_focus() {
                    ui.painter().rect_stroke(
                        rect,
                        seg_radius,
                        egui::Stroke::new(1.0, t.form_primary),
                        egui::StrokeKind::Inside,
                    );
                }
                let ink = if !ui.is_enabled() {
                    t.form_dim
                } else if selected || resp.hovered() {
                    active_ink
                } else {
                    inactive_ink
                };
                let galley = ui.painter().layout_no_wrap(label.to_owned(), font, ink);
                let pos = egui::pos2(
                    rect.center().x - galley.size().x * 0.5,
                    rect.center().y - galley.size().y * 0.5,
                );
                ui.painter().galley(pos, galley, ink);
                resp.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::Role::RadioButton,
                        ui.is_enabled(),
                        selected,
                        label,
                    )
                });
                if ui.is_enabled() && resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if !tip.is_empty() {
                    let _ = resp.on_hover_text(tip);
                }
            }
        });
    });
    changed
}

/// Human-friendly stage title for Guided checkpoint banners.
fn checkpoint_stage_label(step: &str) -> &'static str {
    match step {
        "requirements_and_parts" => "Requirements & Blocks",
        "schematic_and_erc" => "Schematic & ERC",
        "floorplan_anchor_lock" | "anchor_lock" => "Mechanical Anchors & Floorplan",
        "placement_picker" => "Placement Picker",
        "autoroute_repair" | "route_report" => "Routing Review",
        _ => "Engineering Checkpoint",
    }
}

/// Stage-accurate guidance note for Guided checkpoint banners. Never tells the
/// engineer to drag parts on canvas during Stage 1 (`requirements_and_parts`)
/// or whenever no parts are placed on the board yet.
pub(crate) fn checkpoint_guidance_copy(step: &str, has_placed_parts: bool) -> &'static str {
    match step {
        "requirements_and_parts" => {
            "Review requirements and selected parts, answer any open questions below, or continue to Schematic."
        }
        "schematic_and_erc" => {
            "Review the schematic and ERC results, send a steering note below, or continue to Floorplan."
        }
        "floorplan_anchor_lock" | "anchor_lock" => {
            if has_placed_parts {
                "Inspect or drag parts on canvas, lock connectors or edges, send a steering note below, or continue."
            } else {
                "Review the proposed floorplan areas and anchors, send a steering note below, or continue to Placement."
            }
        }
        "placement_picker" => {
            if has_placed_parts {
                "Inspect or drag placed parts on canvas, send a steering note below, or continue to Routing."
            } else {
                "Review placement options, send a steering note below, or continue."
            }
        }
        "autoroute_repair" | "route_report" => {
            if has_placed_parts {
                "Inspect routed tracks on canvas, send a steering note below, or continue to Review & Fab."
            } else {
                "Review routing summary, send a steering note below, or continue."
            }
        }
        _ => {
            if has_placed_parts {
                "Inspect the board on canvas, send a steering note below, or continue."
            } else {
                "Review this stage summary, send a steering note below, or continue."
            }
        }
    }
}

/// True when a transcript item is a user-facing milestone boundary that ends an
/// internal Work-Trace span.
fn is_work_trace_milestone(item: &Item) -> bool {
    !matches!(item, Item::Call(_) | Item::Reasoning(_) | Item::Reply(_))
}

/// True when `items[idx]` is an intermediate narration `Item::Reply` followed
/// inside the same turn by another internal `Item::Call` or `Item::Reasoning`
/// before any user-facing milestone (or end of transcript).
///
/// A reply immediately explaining an `assist.ask` question (`show assist.ask`
/// followed by `Item::Question`) stays visible directly above the question card
/// rather than being collapsed into a Work-Trace block.
fn is_intermediate_narration(items: &[Item], idx: usize) -> bool {
    if !matches!(items.get(idx), Some(Item::Reply(_))) {
        return false;
    }
    for next in &items[idx + 1..] {
        if is_work_trace_milestone(next) {
            return false;
        }
        match next {
            Item::Call(row) if row.line == "show assist.ask" => continue,
            Item::Call(_) | Item::Reasoning(_) => return true,
            _ => {}
        }
    }
    false
}

/// If `items[start]` starts an internal Work-Trace span (`Item::Call`,
/// `Item::Reasoning`, or intermediate narration `Item::Reply`), returns the
/// exclusive end index of the contiguous span.
pub(crate) fn work_trace_span_end(items: &[Item], start: usize) -> Option<usize> {
    let starts_trace = match items.get(start)? {
        Item::Call(_) | Item::Reasoning(_) => true,
        Item::Reply(_) => is_intermediate_narration(items, start),
        _ => false,
    };
    if !starts_trace {
        return None;
    }
    let mut end = start;
    while end < items.len() {
        match &items[end] {
            Item::Call(_) | Item::Reasoning(_) => end += 1,
            Item::Reply(_) if is_intermediate_narration(items, end) => end += 1,
            _ => break,
        }
    }
    Some(end)
}

/// Collapsed headline, right-hand status, and state for a unified Work-Trace
/// span absorbing calls, reasoning, and intermediate narration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkTraceSummary {
    pub headline: String,
    pub status: String,
    pub running: bool,
    pub unresolved_error: bool,
    pub call_count: usize,
}

fn clip_headline(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_owned()
    } else {
        let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn ensure_ellipsis(text: &str) -> String {
    let trimmed = text.trim_end();
    if trimmed.ends_with('…') || trimmed.ends_with("...") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}…")
    }
}

/// Summarize one contiguous Work-Trace span into a single calm, signal-rich
/// disclosure row. Recovered internal refusals never trigger a warning state.
pub fn summarize_work_trace(
    span: &[Item],
    tail_running: bool,
    turn_elapsed_secs: Option<f32>,
) -> WorkTraceSummary {
    let mut calls: Vec<&CallRow> = Vec::new();
    let mut reasonings: Vec<&str> = Vec::new();
    for item in span {
        match item {
            Item::Call(row) => calls.push(row),
            Item::Reasoning(text) => reasonings.push(text.as_str()),
            _ => {}
        }
    }
    let any_call_running = calls
        .iter()
        .any(|c| matches!(c.state, RowState::Writing | RowState::Running));
    let running = any_call_running || (tail_running && !span.is_empty());
    let has_refused = calls.iter().any(|c| matches!(c.state, RowState::Refused));
    let has_succeeded = calls.iter().any(|c| matches!(c.state, RowState::Done));
    let last_call_failed = calls
        .last()
        .is_some_and(|c| matches!(c.state, RowState::Refused));
    let unresolved_error = !running && has_refused && (last_call_failed || !has_succeeded);

    let mut total_secs = 0.0_f32;
    let mut has_duration = false;
    for c in &calls {
        if let Some(secs) = c.elapsed_secs {
            total_secs += secs.max(0.0);
            has_duration = true;
        } else if let Some(started) = c.started {
            total_secs += started.elapsed().as_secs_f32().max(0.0);
            has_duration = true;
        }
    }
    if total_secs < 0.05
        && running
        && let Some(turn_secs) = turn_elapsed_secs
    {
        total_secs = turn_secs.max(0.0);
        has_duration = total_secs >= 0.05;
    }

    let latest_reasoning_preview = || {
        reasonings
            .iter()
            .rev()
            .map(|text| markdown::preview_line(text))
            .find(|line| !line.is_empty())
    };

    let headline = if running {
        let active_substantive = calls.iter().rev().find(|c| {
            matches!(c.state, RowState::Writing | RowState::Running)
                && !labels::is_plumbing_only_call(&c.line)
        });
        if let Some(active) = active_substantive {
            let label = labels::call_row_label(&active.line, &active.input, true).plain();
            ensure_ellipsis(&clip_headline(&label, 60))
        } else if let Some(preview) = latest_reasoning_preview() {
            ensure_ellipsis(&clip_headline(&preview, 60))
        } else if let Some(active) = calls
            .iter()
            .rev()
            .find(|c| matches!(c.state, RowState::Writing | RowState::Running))
        {
            let label = labels::call_row_label(&active.line, &active.input, true).plain();
            ensure_ellipsis(&clip_headline(&label, 60))
        } else {
            "Working…".to_owned()
        }
    } else {
        let succeeded_lines: Vec<&str> = calls
            .iter()
            .filter(|c| c.state == RowState::Done)
            .map(|c| c.line.as_str())
            .collect();
        if let Some(outcome) = labels::summarize_succeeded_outcomes(&succeeded_lines) {
            outcome
        } else if unresolved_error {
            calls
                .iter()
                .rev()
                .find(|c| matches!(c.state, RowState::Refused))
                .map(|c| labels::call_row_label(&c.line, &c.input, false).plain())
                .unwrap_or_else(|| "Action refused".to_owned())
        } else if calls.is_empty() {
            latest_reasoning_preview()
                .map(|p| clip_headline(&p, 60))
                .unwrap_or_else(|| "Reasoning".to_owned())
        } else {
            "Stopped".to_owned()
        }
    };

    let status = if running {
        if total_secs >= 0.05 {
            labels::format_duration(total_secs)
        } else {
            "working…".to_owned()
        }
    } else if unresolved_error {
        if has_duration && total_secs >= 0.05 {
            format!("refused · {}", labels::format_duration(total_secs))
        } else {
            "refused".to_owned()
        }
    } else if calls.is_empty() {
        String::new()
    } else if has_duration {
        labels::format_duration(total_secs)
    } else {
        "done".to_owned()
    };

    WorkTraceSummary {
        headline,
        status,
        running,
        unresolved_error,
        call_count: calls.len(),
    }
}

/// One aggregated spend category row for the expandable AI Usage Breakdown card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageCategoryRow {
    pub key: String,
    pub label: String,
    pub cost_neur: i64,
    pub requests: u32,
}

/// Aggregated per-category spend and cache efficiency derived from [`AccountAi`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsageBreakdown {
    pub categories: Vec<UsageCategoryRow>,
    pub total_input_tokens: u64,
    pub cached_input_tokens: u64,
}

/// Friendly display name for a Hub AI ledger `purpose` / category tag.
pub fn friendly_category_label(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "assistant" | "chat" => "Assistant / Board Design".to_owned(),
        "assistant:schematic" | "schematic" => "Schematic".to_owned(),
        "assistant:floorplan" | "floorplan" => "Floorplan".to_owned(),
        "assistant:placement" | "placement" => "Placement".to_owned(),
        "assistant:routing" | "assistant:repair" | "routing" | "sparkroute" => {
            "SparkRoute".to_owned()
        }
        "assistant:visual_critique" | "visual_critique" | "review" => "Review / Vision".to_owned(),
        "assistant:part_design" | "part_design" | "gen_draft" | "datasheet_part" => {
            "Datasheet → Part".to_owned()
        }
        "search" | "nl_search" => "NL Part Search".to_owned(),
        other => other.replace('_', " "),
    }
}

/// Aggregate `AccountAi` usage into sorted per-category spend rows plus prompt
/// cache hit totals (falling back cleanly across `AccountAi.recent` by `purpose`
/// when the server omits an explicit `by_category` array).
pub fn aggregate_usage_by_category(
    ai: &sparksmith_assist::model::account::AccountAi,
) -> UsageBreakdown {
    let mut by_key: std::collections::BTreeMap<String, (String, i64, u32)> =
        std::collections::BTreeMap::new();
    let mut total_input_tokens = 0u64;
    let mut cached_input_tokens = 0u64;

    // Always aggregate token cache stats from `recent`.
    for req in &ai.recent {
        total_input_tokens = total_input_tokens.saturating_add(req.input_tokens.unwrap_or(0));
        cached_input_tokens =
            cached_input_tokens.saturating_add(req.cached_input_tokens.unwrap_or(0));
    }

    if !ai.by_category.is_empty() {
        for row in &ai.by_category {
            let key = row.category.trim().to_ascii_lowercase();
            let key = if key.is_empty() {
                "assistant".to_owned()
            } else {
                key
            };
            let label = friendly_category_label(&key);
            let entry = by_key.entry(key).or_insert_with(|| (label, 0, 0));
            entry.1 = entry.1.saturating_add(row.month_neur);
            entry.2 = entry.2.saturating_add(row.requests);
        }
    } else {
        for req in &ai.recent {
            let key = req
                .purpose
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("assistant")
                .to_ascii_lowercase();
            let label = friendly_category_label(&key);
            let entry = by_key.entry(key).or_insert_with(|| (label, 0, 0));
            entry.1 = entry.1.saturating_add(req.cost_neur);
            entry.2 = entry.2.saturating_add(1);
        }
    }

    let mut categories: Vec<UsageCategoryRow> = by_key
        .into_iter()
        .map(|(key, (label, cost_neur, requests))| UsageCategoryRow {
            key,
            label,
            cost_neur,
            requests,
        })
        .collect();
    categories.sort_by(|a, b| {
        b.cost_neur
            .cmp(&a.cost_neur)
            .then_with(|| a.label.cmp(&b.label))
    });
    UsageBreakdown {
        categories,
        total_input_tokens,
        cached_input_tokens,
    }
}

/// "3 requests · 12 k tokens · 14 s" (with optional " · ~$0.14 est." for BYO keys).
pub fn usage_line(
    requests: u32,
    tokens: u64,
    seconds: f64,
    estimated: bool,
    usd: Option<f64>,
) -> String {
    let tokens = if tokens >= 10_000 {
        format!("{} k tokens", tokens / 1_000)
    } else {
        format!("{tokens} tokens")
    };
    let estimate = if estimated { " (estimated)" } else { "" };
    let time = if seconds >= 90.0 {
        format!("{:.0} min", seconds / 60.0)
    } else {
        format!("{seconds:.0} s")
    };
    let cost = usd.map_or_else(String::new, |usd| {
        format!(" · {}", sparksmith_assist::usage::format_usd_estimate(usd))
    });
    format!(
        "{} · {tokens}{estimate} · {time}{cost}",
        kit::counted(requests as usize, "request", "requests")
    )
}

/// The state dot's ink.
fn state_level(state: &State) -> kit::severity::Level {
    use kit::severity::Level;
    match state {
        State::NotSetUp(_) | State::Stopped => Level::ToDo,
        State::Idle => Level::Ok,
        State::Running | State::Stopping => Level::Info,
        State::Paused | State::Waiting | State::Window => Level::Warning,
        State::Error(_) => Level::Error,
    }
}

fn state_dot(ui: &mut Ui, state: &State) {
    let t = Tokens::get();
    let size = t.space_8;
    let (rect, response) = ui.allocate_exact_size(vec2(size, size), egui::Sense::hover());
    ui.painter().circle_filled(
        rect.center(),
        size / 2.0,
        kit::severity::ink(state_level(state)),
    );
    response.on_hover_text(state.label());
}

/// A square icon button with its accessible name and tooltip.
/// The header's dock button for a column docked at `dock`: the side it
/// moves to, its icon (a window with that side's panel filled, so it reads
/// as "dock there", not as settings) and its name.
pub(crate) fn dock_button(dock: Dock) -> (Dock, &'static str, &'static str) {
    match dock {
        Dock::Right => (Dock::Left, "dock_left", "Dock the assistant left"),
        Dock::Left => (Dock::Right, "dock_right", "Dock the assistant right"),
    }
}

fn icon_button(ui: &mut Ui, icon: &str, label: &str) -> egui::Response {
    let t = Tokens::get();
    let (rect, response) = ui.allocate_exact_size(
        vec2(t.control_height, t.control_height),
        egui::Sense::click(),
    );
    if response.hovered() || response.has_focus() {
        ui.painter().rect_filled(rect, t.radius_sm, t.hover);
    }
    sparksmith_ui::icons::paint_on(ui.painter(), rect.shrink(t.space_4), icon, None, 1.0);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    response.on_hover_text(label)
}

/// Overflow `…` icon button in the Assistant header.
fn overflow_menu_button(ui: &mut Ui, label: &str) -> egui::Response {
    let t = Tokens::get();
    let (rect, response) = ui.allocate_exact_size(
        vec2(t.control_height, t.control_height),
        egui::Sense::click(),
    );
    if response.hovered() || response.has_focus() {
        ui.painter().rect_filled(rect, t.radius_sm, t.hover);
    }
    let ink = if response.hovered() || response.has_focus() {
        t.form_ink
    } else {
        t.form_dim
    };
    let c = rect.center();
    let r = 1.4_f32;
    for dx in [-4.5_f32, 0.0, 4.5] {
        ui.painter()
            .circle_filled(egui::pos2(c.x + dx, c.y), r, ink);
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(label)
}

/// One full-width menu item inside the Assistant `…` overflow popup.
fn menu_row(ui: &mut Ui, label: &str) -> egui::Response {
    let t = Tokens::get();
    let width = ui.available_width().max(140.0);
    let (rect, response) =
        ui.allocate_exact_size(vec2(width, t.control_height), egui::Sense::click());
    if response.hovered() || response.has_focus() {
        ui.painter().rect_filled(rect, t.radius_sm, t.hover);
    }
    let text_galley = kit::text::one_line(
        ui,
        label,
        egui::FontId::proportional(t.font_label),
        t.form_ink,
        (width - 2.0 * t.space_8).max(0.0),
    );
    ui.painter().galley(
        egui::pos2(
            rect.left() + t.space_8,
            rect.center().y - text_galley.size().y / 2.0,
        ),
        text_galley,
        t.form_ink,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn workflow_header_title(workflow_id: Option<&str>) -> &'static str {
    match workflow_id {
        Some("build-board") => "Build board",
        Some("plan-and-route") => "Floorplan & autoroute",
        Some("part-design") => "Part design",
        Some("kicad-import") => "KiCad import",
        _ => "Assistant",
    }
}

fn mission_step_state(state: MissionStepState) -> StepState {
    match state {
        MissionStepState::Pending => StepState::Pending,
        MissionStepState::Active => StepState::Running,
        MissionStepState::Done => StepState::Done,
        MissionStepState::Warning => StepState::Check,
    }
}

struct MappedStage {
    label: String,
    state: StepState,
    steps: Vec<(String, StepState)>,
}

/// Map workflow steps (including the 11-step `build-board` workflow) into a
/// single canonical 6-stage rail (`Requirements`, `Schematic`, `Floorplan`,
/// `Placement`, `Routing`, `Review & Fab`).
fn map_mission_steps_to_stages(
    workflow_id: Option<&str>,
    steps: &[conversation::MissionStep],
) -> Vec<MappedStage> {
    const SIX_STAGES: [&str; 6] = [
        "Requirements",
        "Schematic",
        "Floorplan",
        "Placement",
        "Routing",
        "Review & Fab",
    ];
    let is_build_board = workflow_id == Some("build-board")
        || steps.iter().any(|s| {
            matches!(
                s.id.as_str(),
                "requirements_and_parts"
                    | "schematic_and_erc"
                    | "floorplan_anchor_lock"
                    | "placement_picker"
                    | "autoroute_repair"
                    | "visual_critique_fab"
            )
        });
    if !is_build_board {
        return steps
            .iter()
            .map(|s| {
                let st = mission_step_state(s.state);
                MappedStage {
                    label: s.title.clone(),
                    state: st,
                    steps: vec![(s.title.clone(), st)],
                }
            })
            .collect();
    }

    let mut buckets: [Vec<(String, StepState)>; 6] = Default::default();
    for step in steps {
        let idx = match step.id.as_str() {
            "ask" | "inspect_project" | "requirements_and_parts" | "01" => 0,
            "schematic_and_erc" | "02" => 1,
            "floorplan_anchor_lock" | "anchor_lock" | "03" => 2,
            "placement_picker" | "04" => 3,
            "autoroute_repair" | "route_report" | "issues" | "05" => 4,
            "visual_critique_fab" | "summary" | "06" => 5,
            _ => {
                let lower = step.title.to_ascii_lowercase();
                if lower.contains("schematic") || lower.contains("erc") {
                    1
                } else if lower.contains("floorplan") || lower.contains("anchor") {
                    2
                } else if lower.contains("place") {
                    3
                } else if lower.contains("route")
                    || lower.contains("drc")
                    || lower.contains("issue")
                {
                    4
                } else if lower.contains("fab")
                    || lower.contains("critique")
                    || lower.contains("review")
                {
                    5
                } else {
                    0
                }
            }
        };
        buckets[idx].push((step.title.clone(), mission_step_state(step.state)));
    }

    SIX_STAGES
        .iter()
        .enumerate()
        .map(|(i, &label)| {
            let group = std::mem::take(&mut buckets[i]);
            let state = if group.iter().any(|(_, s)| *s == StepState::Check) {
                StepState::Check
            } else if group.iter().any(|(_, s)| *s == StepState::Running) {
                StepState::Running
            } else if !group.is_empty() && group.iter().all(|(_, s)| *s == StepState::Done) {
                StepState::Done
            } else if group.iter().any(|(_, s)| *s == StepState::Done) {
                StepState::Running
            } else {
                StepState::Pending
            };
            MappedStage {
                label: label.to_owned(),
                state,
                steps: group,
            }
        })
        .collect()
}

/// Render a single human-readable tool call row (`✓ Placed J1, U1 · 0.4 s`)
/// using [`chat_cards::render_step_mark`], with raw tool ID (`layout.place_part`)
/// and raw JSON `Input` / `Reply` tucked cleanly inside a `Details` disclosure.
/// Returns `true` when the row's expanded state was toggled.
fn render_call_row(ui: &mut Ui, row: &CallRow, open: bool) -> bool {
    let t = Tokens::get();
    let running = matches!(row.state, RowState::Writing | RowState::Running);
    let step_state = match &row.state {
        RowState::Writing | RowState::Running => StepState::Running,
        RowState::Done => StepState::Done,
        RowState::Refused => StepState::Check,
        RowState::NotRun(_) => StepState::Skipped,
    };
    let label = labels::call_row_label(&row.line, &row.input, running);
    let right_text = match &row.state {
        RowState::Writing => "writing…".to_owned(),
        RowState::Running => "running".to_owned(),
        RowState::Done => row
            .elapsed_secs
            .map(labels::format_duration)
            .unwrap_or_else(|| "done".to_owned()),
        RowState::Refused => "refused".to_owned(),
        RowState::NotRun(why) => format!("not run: {why}"),
    };

    let width = ui.available_width().max(0.0);
    let (rect, response) =
        ui.allocate_exact_size(vec2(width, t.control_height), egui::Sense::click());
    if response.hovered() || response.has_focus() {
        ui.painter()
            .rect_filled(rect.shrink2(vec2(0.0, 1.0)), t.radius_sm, t.hover);
    }
    let mark_size = t.font_label;
    let mark_center = egui::pos2(rect.left() + t.space_6 + mark_size * 0.5, rect.center().y);
    chat_cards::paint_step_mark(ui.painter(), mark_center, mark_size, step_state);
    let left = mark_center.x + mark_size * 0.5 + t.space_6;

    let state_galley = kit::text::one_line(
        ui,
        &right_text,
        egui::FontId::proportional(t.font_small),
        t.form_dim,
        (width * 0.35).max(0.0),
    );
    let state_left = rect.right() - t.space_4 - state_galley.size().x;
    let text_room = (state_left - t.space_8 - left).max(0.0);

    let mut job = egui::text::LayoutJob::default();
    job.append(
        &label.verb,
        0.0,
        egui::TextFormat::simple(egui::FontId::proportional(t.font_label), t.form_ink),
    );
    if let Some(sub) = &label.detail
        && !sub.is_empty()
    {
        job.append(
            &format!("  {sub}"),
            0.0,
            egui::TextFormat::simple(egui::FontId::proportional(t.font_label), t.form_dim),
        );
    }
    job.wrap.max_width = text_room;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = ui.painter().layout_job(job);
    ui.painter().galley(
        egui::pos2(left, rect.center().y - galley.size().y / 2.0),
        galley,
        t.form_ink,
    );
    ui.painter().galley(
        egui::pos2(state_left, rect.center().y - state_galley.size().y / 2.0),
        state_galley,
        t.form_dim,
    );

    let plain = label.plain();
    let accessible = format!("{plain}: {right_text}");
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::DisclosureTriangle, true, open, &accessible)
    });
    let clicked = response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(format!("{plain} · Click for Details ({})", row.line))
        .clicked();

    if open {
        egui::Frame::NONE
            .inner_margin(egui::Margin {
                left: t.space_16 as i8,
                right: 0,
                top: t.space_2 as i8,
                bottom: t.space_4 as i8,
            })
            .show(ui, |ui| {
                kit::note(ui, &format!("Command: {}", row.line));
                let details_id = ui.make_persistent_id(("call-details", row.request, row.call));
                let mut details_open = ui
                    .ctx()
                    .data(|d| d.get_temp::<bool>(details_id))
                    .unwrap_or(false);
                if ui_kit::disclosure_header(ui, details_id, "Details", &mut details_open).changed()
                {
                    ui.ctx()
                        .data_mut(|d| d.insert_temp(details_id, details_open));
                }
                if details_open && (!row.input.is_empty() || !row.reply.is_empty()) {
                    ui.add_space(t.space_2);
                    egui::Frame::NONE
                        .fill(t.input_fill())
                        .stroke(egui::Stroke::new(1.0, t.border))
                        .corner_radius(t.radius_sm)
                        .inner_margin(egui::Margin::same(t.space_8 as i8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            egui::ScrollArea::vertical()
                                .id_salt(("call-details-scroll", row.request, row.call))
                                .max_height(240.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    if !row.input.is_empty() {
                                        kit::note(ui, "Input");
                                        let pretty = format_call_detail_payload(&row.input);
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(pretty)
                                                    .monospace()
                                                    .size(t.font_small)
                                                    .color(t.form_ink),
                                            )
                                            .wrap()
                                            .selectable(true),
                                        );
                                    }
                                    if !row.reply.is_empty() {
                                        if !row.input.is_empty() {
                                            ui.add_space(t.space_6);
                                        }
                                        kit::note(ui, "Reply");
                                        let pretty = format_call_detail_payload(&row.reply);
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(pretty)
                                                    .monospace()
                                                    .size(t.font_small)
                                                    .color(t.form_ink),
                                            )
                                            .wrap()
                                            .selectable(true),
                                        );
                                    }
                                });
                        });
                }
            });
    }
    clicked
}

/// Bounded pretty-printer for tool-call `Input` / `Reply` JSON inside an
/// expanded `Details` box so single-line replies read cleanly without stalling
/// layout on oversized payloads.
fn format_call_detail_payload(raw: &str) -> String {
    const MAX_PRETTY_BYTES: usize = 16_384;
    let trimmed = raw.trim();
    if trimmed.len() <= MAX_PRETTY_BYTES
        && (trimmed.starts_with('{') || trimmed.starts_with('['))
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
        && let Ok(mut pretty) = serde_json::to_string_pretty(&val)
    {
        if pretty.len() > MAX_PRETTY_BYTES {
            let mut end = MAX_PRETTY_BYTES;
            while !pretty.is_char_boundary(end) {
                end -= 1;
            }
            pretty.truncate(end);
            pretty.push('…');
        }
        return pretty;
    }
    raw.to_owned()
}

/// A one-line disclosure row backed by [`kit::disclosure`] and [`chat_cards::paint_step_mark`].
pub(crate) fn disclosure_step(
    ui: &mut Ui,
    open: bool,
    text: &str,
    state: &str,
    step_state: Option<StepState>,
) -> egui::Response {
    let t = Tokens::get();
    let width = ui.available_width().max(0.0);
    let (rect, response) =
        ui.allocate_exact_size(vec2(width, t.control_height), egui::Sense::click());
    if response.hovered() || response.has_focus() {
        ui.painter()
            .rect_filled(rect.shrink2(vec2(0.0, 1.0)), t.radius_sm, t.hover);
    }
    let icon = egui::pos2(rect.left() + t.space_8, rect.center().y);
    kit::disclosure(ui.painter(), icon, open, t.form_dim);
    let mut left = icon.x + t.space_8;
    if let Some(step) = step_state {
        let glyph = egui::pos2(left + t.space_6, rect.center().y);
        chat_cards::paint_step_mark(ui.painter(), glyph, t.font_label, step);
        left = glyph.x + t.space_8;
    }
    let state_galley = kit::text::one_line(
        ui,
        state,
        egui::FontId::proportional(t.font_small),
        t.form_dim,
        (width * 0.4).max(0.0),
    );
    let state_left = rect.right() - t.space_4 - state_galley.size().x;
    let galley = kit::text::one_line(
        ui,
        text,
        egui::FontId::proportional(t.font_label),
        t.text,
        (state_left - t.space_8 - left).max(0.0),
    );
    let cut = galley.elided;
    ui.painter().galley(
        egui::pos2(left, rect.center().y - galley.size().y / 2.0),
        galley,
        t.text,
    );
    ui.painter().galley(
        egui::pos2(state_left, rect.center().y - state_galley.size().y / 2.0),
        state_galley,
        t.form_dim,
    );
    let name = format!("{text}: {state}");
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::DisclosureTriangle, true, open, &name)
    });
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    if cut {
        response.on_hover_text(text)
    } else {
        response
    }
}

/// A one-line row that expands: its text, and a state at its end.
pub(crate) fn disclosure(
    ui: &mut Ui,
    open: bool,
    text: &str,
    state: &str,
    level: Option<kit::severity::Level>,
) -> egui::Response {
    let step = level.map(|lvl| match lvl {
        kit::severity::Level::Ok => StepState::Done,
        kit::severity::Level::Info => StepState::Running,
        kit::severity::Level::Warning => StepState::Check,
        kit::severity::Level::Error => StepState::Failed,
        kit::severity::Level::ToDo => StepState::Pending,
    });
    disclosure_step(ui, open, text, state, step)
}

/// An expanded row's text: monospace, small, selectable.
pub(crate) fn detail(ui: &mut Ui, text: &str) {
    let t = Tokens::get();
    egui::Frame::NONE
        .fill(t.input_fill())
        .corner_radius(t.radius_sm)
        .inner_margin(egui::Margin::same(t.space_4 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(
                egui::Label::new(
                    egui::RichText::new(text)
                        .monospace()
                        .size(t.font_small)
                        .color(t.form_ink),
                )
                .wrap()
                .selectable(true),
            );
        });
}

/// The person's message: the context line, attachment chips and the text.
fn you(
    ui: &mut Ui,
    text: &str,
    context: &str,
    attachments: &[String],
    snapshots: &[sparksmith_assist::chat_snapshot::ChatSnapshotAttachment],
    actions: &mut Vec<Action>,
) {
    let t = Tokens::get();
    let _ = chat_cards::card_frame(ui, CardVariant::Decision, |ui| {
        if !context.is_empty() {
            kit::note(ui, context);
        }
        if !snapshots.is_empty() {
            ui.horizontal_wrapped(|ui| {
                for snap in snapshots {
                    let ev = chat_cards::snapshot_chip(
                        ui,
                        snap.id,
                        &snap.query_summary,
                        None,
                        false,
                        "Click to jump back to this spot",
                    );
                    if ev.clicked {
                        actions.push(Action::JumpToSnapshot(snap.target.clone()));
                    }
                }
            });
        }
        if !attachments.is_empty() {
            ui.horizontal_wrapped(|ui| {
                for name in attachments {
                    chat_cards::file_chip(ui, name, false);
                }
            });
        }
        ui.add(
            egui::Label::new(egui::RichText::new(text).size(t.font_body).color(t.text))
                .wrap()
                .selectable(true),
        );
    });
}

/// A reply in bounded Markdown.
pub(crate) fn markdown(ui: &mut Ui, text: &str) {
    let t = Tokens::get();
    markdown_with_style(ui, text, t.font_body, t.text);
}

/// Subtle proportional Markdown for expanded `Item::Reasoning`, intermediate
/// narration, and `Item::Condensed` records: quiet 2 px `t.border` left
/// hairline, `t.font_small` body, zero dark monospace box.
pub(crate) fn reasoning_prose(ui: &mut Ui, text: &str) {
    let t = Tokens::get();
    let inner = egui::Frame::NONE
        .inner_margin(egui::Margin {
            left: t.space_10 as i8,
            right: 0,
            top: t.space_2 as i8,
            bottom: t.space_2 as i8,
        })
        .show(ui, |ui| {
            markdown_with_style(ui, text, t.font_small, t.form_dim);
        });
    let rect = inner.response.rect;
    if rect.height() > 2.0 {
        ui.painter().vline(
            rect.left() + 1.0,
            egui::Rangef::new(rect.top() + 2.0, rect.bottom() - 2.0),
            egui::Stroke::new(2.0, t.border),
        );
    }
}

/// Bounded Markdown laid out with caller-selected body size and text ink.
pub(crate) fn markdown_with_style(ui: &mut Ui, text: &str, body_size: f32, ink: egui::Color32) {
    use markdown::Block;
    let t = Tokens::get();
    let (blocks, cut) = markdown::parse(text);
    for block in blocks {
        match block {
            Block::Heading(level, spans) => {
                let size = if level <= 2 && body_size >= t.font_body {
                    t.font_heading
                } else {
                    body_size
                };
                rich(ui, &spans, size, true, 0.0, None, ink);
            }
            Block::Paragraph(spans) => rich(ui, &spans, body_size, false, 0.0, None, ink),
            Block::Item {
                depth,
                marker,
                spans,
            } => rich(
                ui,
                &spans,
                body_size,
                false,
                t.space_12 * f32::from(depth),
                Some(&marker),
                ink,
            ),
            Block::Quote(spans) => {
                let inner = egui::Frame::NONE
                    .inner_margin(egui::Margin {
                        left: t.space_10 as i8,
                        right: 0,
                        top: t.space_2 as i8,
                        bottom: t.space_2 as i8,
                    })
                    .show(ui, |ui| {
                        rich(ui, &spans, body_size, false, 0.0, None, t.form_dim);
                    });
                let rect = inner.response.rect;
                if rect.height() > 2.0 {
                    ui.painter().vline(
                        rect.left() + 1.0,
                        egui::Rangef::new(rect.top() + 2.0, rect.bottom() - 2.0),
                        egui::Stroke::new(2.0, t.border),
                    );
                }
            }
            Block::Code(code) => detail(ui, &code),
            Block::Table { headers, rows } => table(ui, &headers, &rows, ink),
            Block::Rule => kit::rule(ui),
        }
    }
    if cut {
        kit::note(ui, "The rest of this reply is not shown: it is too long.");
    }
}

/// A Markdown pipe table laid out in a compact grid inside the transcript.
fn table(
    ui: &mut Ui,
    headers: &[Vec<markdown::Span>],
    rows: &[Vec<Vec<markdown::Span>>],
    ink: egui::Color32,
) {
    let t = Tokens::get();
    let cols = headers.len().max(1);
    let max_col = ((ui.available_width() - t.space_12 * (cols.saturating_sub(1) as f32))
        / cols as f32)
        .max(t.control_height * 2.0);
    egui::Frame::NONE
        .stroke(egui::Stroke::new(1.0, t.border))
        .corner_radius(t.radius_sm)
        .inner_margin(egui::Margin::same(t.space_8 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::Grid::new(ui.next_auto_id())
                .num_columns(cols)
                .spacing(vec2(t.space_12, t.space_4))
                .striped(true)
                .show(ui, |ui| {
                    for cell in headers {
                        ui.scope(|ui| {
                            ui.set_max_width(max_col);
                            rich(ui, cell, t.font_small, true, 0.0, None, ink);
                        });
                    }
                    ui.end_row();
                    for row in rows {
                        for cell in row {
                            ui.scope(|ui| {
                                ui.set_max_width(max_col);
                                rich(ui, cell, t.font_small, false, 0.0, None, ink);
                            });
                        }
                        ui.end_row();
                    }
                });
        });
}

/// One block of inline spans, wrapped, with an optional list marker.
fn rich(
    ui: &mut Ui,
    spans: &[markdown::Span],
    size: f32,
    heading: bool,
    indent: f32,
    marker: Option<&str>,
    ink: egui::Color32,
) {
    let t = Tokens::get();
    let mut job = egui::text::LayoutJob::default();
    if let Some(marker) = marker {
        job.append(
            &format!("{marker} "),
            indent,
            egui::TextFormat::simple(egui::FontId::proportional(size), t.text_dim),
        );
    }
    for (i, span) in spans.iter().enumerate() {
        let font = if span.code {
            egui::FontId::monospace(size * 0.92)
        } else if span.bold || heading {
            type_face::semibold(size)
        } else {
            egui::FontId::proportional(size)
        };
        let mut format = egui::TextFormat::simple(font, ink);
        format.italics = span.italic;
        if span.code {
            format.background = t.input_fill();
        }
        let leading = if marker.is_none() && i == 0 {
            indent
        } else {
            0.0
        };
        job.append(&span.text, leading, format);
    }
    job.wrap.max_width = ui.available_width();
    ui.add(egui::Label::new(job).wrap().selectable(true));
}

/// An Ask card: what the assistant wants to do, drawn with the impact
/// card's ask mode (one look for every question); Allow once, for this
/// session or always, or Deny. Enter allows once and Esc denies while it
/// waits.
fn ask(ui: &mut Ui, card: &AskCard, actions: &mut Vec<Action>) {
    use sparksmith_ui::chat_cards as cards;
    let title = format!("Allow: {}?", card.command);
    if let Some(answer) = card.answer {
        cards::card(ui, &title, "", |ui| cards::note(ui, answer.said()));
        return;
    }
    let lines: Vec<String> = card
        .paths
        .iter()
        .map(|path| format!("Path: {path}"))
        .chain(std::iter::once(card.why.clone()))
        .collect();
    let findings: Vec<cards::FindingRow<'_>> = lines
        .iter()
        .map(|message| cards::FindingRow {
            blocking: false,
            message,
        })
        .collect();
    let view = cards::Impact {
        title: &title,
        gate: cards::Gate::Ask,
        counts: &[],
        findings: &findings,
        rows: &[],
    };
    let id = egui::Id::unique(("assistant-ask", card.id));
    let allow = match cards::impact(ui, id, &view, &mut Vec::new(), true) {
        Some(cards::GateChoice::AllowOnce) => Allow::Once,
        Some(cards::GateChoice::AllowForSession) => Allow::Session,
        Some(cards::GateChoice::AlwaysAllow) => Allow::Always,
        Some(cards::GateChoice::Deny) => Allow::Deny,
        _ => return,
    };
    actions.push(Action::Answer { id: card.id, allow });
}

/// The card's title: how the turn ended and how many undo steps its own
/// changes are (more than one when someone else's edit came between them).
pub fn summary_title(card: &TurnSummary) -> String {
    let changed = card.after != card.before;
    let steps = match (changed, card.steps > 1) {
        (false, _) => "nothing changed".to_owned(),
        (true, false) => "1 undo step".to_owned(),
        (true, true) => format!("{} undo steps", card.steps),
    };
    let ending = match (&card.limit, &card.end) {
        (Some(_), _) => "Stopped at a limit",
        (None, None) => "Done",
        (None, Some(_)) => "Ended early",
    };
    format!("{ending} · {steps}")
}

/// The card at the end of a turn. A turn stopped at a limit says which,
/// what it did so far and, on the last card, offers Continue.
fn summary(ui: &mut Ui, card: &TurnSummary, now: &Now, last: bool, actions: &mut Vec<Action>) {
    let t = Tokens::get();
    let changed = card.after != card.before;
    // The turn's own changes split around someone else's edit are that
    // many undo steps, with the other edit between them (review, Undo
    // turn): the card says so instead of offering to undo them as one.
    let split = card.steps > 1;
    let _ = chat_cards::card_frame(ui, CardVariant::Plain, |ui| {
        ui.label(
            egui::RichText::new(summary_title(card))
                .font(type_face::semibold(t.font_body))
                .color(t.text),
        );
        if let Some(limit) = card.limit.as_ref().filter(|l| !l.silence) {
            kit::note(ui, &format!("{} was reached.", limit.which));
        }
        if let Some(end) = &card.end {
            kit::note(ui, end);
        }
        if card.limit.is_some() {
            kit::note(
                ui,
                if card.changes.is_empty() {
                    "Done so far: nothing in the design."
                } else {
                    "Done so far:"
                },
            );
        }
        for line in &card.changes {
            kit::note(ui, line);
        }
        if !card.others.is_empty() {
            kit::note(ui, "Changed outside this turn:");
            for line in &card.others {
                kit::note(ui, line);
            }
        }
        if card.issues_new > 0 || card.issues_resolved > 0 {
            kit::note(
                ui,
                &format!(
                    "Issues: {} new, {} resolved",
                    card.issues_new, card.issues_resolved
                ),
            );
            for message in &card.new_issues {
                kit::note(ui, message);
            }
        }
        kit::note(
            ui,
            &usage_line(
                card.usage.requests,
                card.usage.tokens,
                card.usage.seconds,
                card.usage.usage_estimated,
                None,
            ),
        );
        for (index, line) in card.spend.iter().enumerate() {
            let response = kit::note(ui, line);
            if card.spend_has_usd.get(index).copied().unwrap_or(false) {
                response.on_hover_text(sparksmith_assist::usage::BYO_USD_ESTIMATE_TOOLTIP);
            }
        }
        if split && changed {
            kit::note(
                ui,
                "You edited between the assistant's changes, so Undo turn is off. Undo steps back one change at a time, yours included.",
            );
        }
        let undoable = changed
            && !split
            && (now.content_revision..=now.revision).contains(&card.after)
            && now.undo_label.as_deref() == Some(card.label.as_str());
        let has_show = !card.show.is_empty();
        kit::actions(ui, |ui| {
            if changed && ui_kit::button(ui, "Undo turn", Button::Enabled(undoable)).clicked() {
                actions.push(Action::UndoTurn(card.id));
            }
            if has_show && ui_kit::button(ui, "Show", Button::Enabled(true)).clicked() {
                actions.push(Action::Show(card.id));
            }
            if let Some(limit) = &card.limit
                && ui_kit::button(
                    ui,
                    if limit.silence { TRY_AGAIN } else { CONTINUE },
                    Button::Enabled(last && !limit.continued),
                )
                .clicked()
            {
                actions.push(Action::Continue(card.id));
            }
            if ui_kit::button(ui, "Report issue", Button::Small)
                .on_hover_text("Report an issue with this assistant turn")
                .clicked()
            {
                actions.push(Action::ReportIssue {
                    turn_id: Some(card.id),
                });
            }
        });
    });
}

/// The transcript after a frame: its offset, the offset of its end, the
/// view and the content's item spacing.
#[derive(Clone, Copy, Debug)]
struct Scrolled {
    offset: f32,
    end: f32,
    view: egui::Rect,
    spacing: f32,
}

/// The offset egui's scroll towards `rect` comes to rest at, as egui
/// works it out (`ScrollArea`'s scroll target): `rect` drawn this frame
/// with the transcript at `drawn_at`, aligned by `align` (`TOP`: its top
/// at the view's top; `None`: the least scroll that shows it), with the
/// content's item spacing, within `0..=end`.
fn scroll_target(
    rect: egui::Rect,
    align: Option<egui::Align>,
    view: egui::Rect,
    drawn_at: f32,
    spacing: f32,
    end: f32,
) -> f32 {
    let (start, stop) = (rect.top(), rect.bottom());
    let delta = match align {
        Some(align) => {
            let f = align.to_factor();
            let at = egui::lerp(start..=stop, f);
            let seen = view.top() + f * view.height();
            at - seen + spacing * (2.0 * f - 1.0)
        }
        None if start < view.top() && stop < view.bottom() => {
            -(view.top() - start + spacing).min(view.bottom() - stop - spacing)
        }
        None if stop > view.bottom() && start > view.top() => {
            (stop - view.bottom() + spacing).min(start - view.top() - spacing)
        }
        None => 0.0,
    };
    (drawn_at + delta).clamp(0.0, end)
}

/// Calm empty-state workflow starters rendered with [`starter_list_row`]
/// (icon, bold title, muted 1-line why — clean hover frame in both Dark & Light themes).
fn render_guided_starters(
    ui: &mut Ui,
    cards: &mut crate::workflow_cards::WorkflowCards,
    engine: &sparksmith_core::Engine,
    actions: &mut Vec<Action>,
) {
    let t = Tokens::get();
    ui.add_space(t.space_8);
    ui.add(
        egui::Label::new(
            egui::RichText::new("What should we do with this board?")
                .font(type_face::semibold(t.font_heading))
                .color(t.text),
        )
        .wrap()
        .selectable(false),
    );
    ui.add_space(t.space_2);
    kit::note(ui, "Every edit the assistant makes is one undo step.");
    ui.add_space(t.space_10);

    const STARTERS: &[(&str, &str, &str, &str)] = &[
        (
            "build-board",
            "assistant",
            "Build a complete PCB",
            "Requirements → schematic → layout → fab, 6 stages",
        ),
        (
            "plan-and-route",
            "grid",
            "Floorplan and autoroute this board",
            "Needs parts placed from the schematic",
        ),
        (
            "part-design",
            "component",
            "Create a part from a datasheet",
            "Drop a PDF; symbol, footprint and 3D",
        ),
        (
            "kicad-import",
            "folder",
            "Import a KiCad project",
            "Schematic and board, kept as one undo step",
        ),
    ];

    for (id, icon, title, subtitle) in STARTERS {
        if starter_list_row(ui, icon, title, subtitle).clicked()
            && cards
                .offer_with(id, serde_json::Map::new(), "", Some(engine))
                .is_ok()
        {
            actions.push(Action::Offered((*id).to_owned()));
        }
        ui.add_space(t.space_2);
    }

    ui.add_space(t.space_8);
    kit::note(ui, "Or start from an example brief:");
    ui.add_space(t.space_4);
    kit::form(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(t.space_4, t.space_4);
            const EXAMPLES: &[(&str, &str)] = &[
                (
                    "ESP32-S3 USB-C sensor",
                    "4-layer 50x35mm ESP32-S3 USB-C environmental sensor board with 3.3V LDO, I2C temperature/humidity sensor, Qwiic connector, and 4x M3 mounting holes.",
                ),
                (
                    "STM32 24V motor driver",
                    "4-layer 65x50mm STM32G4 24V brushed/BLDC motor controller with 24V-to-5V buck, 3.3V LDO, CAN transceiver, screw terminals, and status LEDs.",
                ),
                (
                    "RP2040 CAN logger",
                    "2-layer 55x30mm RP2040 USB-C CAN-bus data logger with isolated CAN transceiver, microSD slot, 3.3V regulator, and ESD protection.",
                ),
            ];
            for (label, brief) in EXAMPLES {
                if ui_kit::button(ui, *label, Button::Small)
                    .on_hover_text(*brief)
                    .clicked()
                {
                    let mut inputs = serde_json::Map::new();
                    inputs.insert(
                        "brief".to_owned(),
                        serde_json::Value::String((*brief).to_owned()),
                    );
                    if cards
                        .offer_with("build-board", inputs, "", Some(engine))
                        .is_ok()
                    {
                        actions.push(Action::Offered("build-board".to_owned()));
                    }
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The transcript's view in these tests: 400 points tall from y 100.
    fn view() -> egui::Rect {
        egui::Rect::from_min_size(egui::pos2(0.0, 100.0), egui::vec2(300.0, 400.0))
    }

    /// A frame ending at `offset`, the content's end at `end`.
    fn frame(offset: f32, end: f32) -> Scrolled {
        Scrolled {
            offset,
            end,
            view: view(),
            spacing: 8.0,
        }
    }

    /// Where something `height` tall at content y `y` is drawn when the
    /// transcript is at `drawn_at`.
    fn at(y: f32, height: f32, drawn_at: f32) -> egui::Rect {
        egui::Rect::from_min_size(
            egui::pos2(0.0, view().top() + y - drawn_at),
            egui::vec2(300.0, height),
        )
    }

    fn item() -> egui::Id {
        egui::Id::unique("item")
    }

    /// A reveal that needs no scroll (the item already sits where the
    /// scroll would take it) is done at once: the person's scroll on the
    /// very next frames counts, away from the end and back onto it.
    #[test]
    fn a_reveal_that_needs_no_scroll_lets_the_persons_next_scroll_count() {
        let mut a = Assistant::default();
        a.scrolled(frame(600.0, 600.0), None, None, |_| None);
        // A short item at the end: its top would go to the view's top past
        // the end, so the scroll stays at the end.
        a.scrolled(frame(600.0, 600.0), Some(item()), None, |_| {
            Some(at(950.0, 40.0, 600.0))
        });
        assert_eq!(a.steer, None, "no scroll to wait for");
        assert!(!a.follow, "a reveal stops following");
        a.scrolled(frame(540.0, 600.0), None, None, |_| None);
        assert!(!a.follow);
        a.scrolled(frame(600.0, 600.0), None, None, |_| None);
        assert!(a.follow, "the person scrolled back onto the end at once");
    }

    /// The m1 failure: a reveal whose animated scroll lands on the end is
    /// the chat's own scroll, not the person coming back to the end.
    #[test]
    fn a_reveal_scrolling_onto_the_end_is_not_the_persons_scroll() {
        let mut a = Assistant::default();
        a.scrolled(frame(0.0, 1089.0), None, None, |_| None);
        a.scrolled(frame(0.0, 1089.0), Some(item()), None, |_| {
            Some(at(1100.0, 600.0, 0.0))
        });
        assert!(a.steer.is_some());
        a.scrolled(frame(1059.0, 1089.0), None, None, |_| {
            Some(at(1100.0, 600.0, 0.0))
        });
        assert!(a.steer.is_some(), "still on its way");
        a.scrolled(frame(1089.0, 1089.0), None, None, |_| {
            Some(at(1100.0, 600.0, 1059.0))
        });
        assert_eq!(a.steer, None, "arrived");
        assert!(!a.follow, "the chat does not follow its end again");
    }

    /// Content above the item grows while the reveal scrolls: the target is
    /// worked out again from where the item is drawn, so the scroll stays
    /// the chat's until it reaches the new one.
    #[test]
    fn a_reveal_follows_its_item_when_content_above_it_grows() {
        let mut a = Assistant::default();
        a.scrolled(frame(0.0, 1089.0), None, None, |_| None);
        a.scrolled(frame(0.0, 1089.0), Some(item()), None, |_| {
            Some(at(1100.0, 600.0, 0.0))
        });
        // 200 points more above the item: it is at 1300 now.
        a.scrolled(frame(1089.0, 1289.0), None, None, |_| {
            Some(at(1300.0, 600.0, 0.0))
        });
        assert!(
            a.steer.is_some(),
            "the old target is not the item's place any more"
        );
        a.scrolled(frame(1289.0, 1289.0), None, None, |_| {
            Some(at(1300.0, 600.0, 1089.0))
        });
        assert_eq!(a.steer, None);
        assert!(!a.follow);
    }

    /// The target is egui's: the top line at the view's top less the item
    /// spacing, or the least scroll that shows the whole rect, within the
    /// content.
    #[test]
    fn the_scroll_target_is_where_egui_brings_the_rect() {
        let top = Some(egui::Align::TOP);
        assert_eq!(
            scroll_target(at(500.0, 40.0, 0.0), top, view(), 0.0, 8.0, 1000.0),
            492.0
        );
        assert_eq!(
            scroll_target(at(500.0, 40.0, 0.0), top, view(), 0.0, 8.0, 300.0),
            300.0
        );
        // Below the view: just enough to show its bottom.
        assert_eq!(
            scroll_target(at(480.0, 40.0, 100.0), None, view(), 100.0, 8.0, 1000.0),
            128.0
        );
        // Already in view: no scroll.
        assert_eq!(
            scroll_target(at(150.0, 40.0, 100.0), None, view(), 100.0, 8.0, 1000.0),
            100.0
        );
    }

    #[test]
    fn the_usage_line_counts_requests_tokens_and_time() {
        assert_eq!(
            usage_line(1, 950, 4.2, true, None),
            "1 request · 950 tokens (estimated) · 4 s"
        );
        assert_eq!(
            usage_line(1, 950, 4.2, false, None),
            "1 request · 950 tokens · 4 s"
        );
        assert_eq!(
            usage_line(3, 61_400, 360.0, false, None),
            "3 requests · 61 k tokens · 6 min"
        );
        assert_eq!(
            usage_line(3, 61_400, 360.0, false, Some(0.142)),
            "3 requests · 61 k tokens · 6 min · ~$0.14 est."
        );
        assert_eq!(
            usage_line(1, 950, 4.2, false, Some(0.002)),
            "1 request · 950 tokens · 4 s · ~<$0.01 est."
        );
    }

    #[test]
    fn the_toggle_opens_unfolded_and_closes_what_shows() {
        let mut a = Assistant::default();
        a.toggle();
        assert!(a.shown());
        a.folded = true;
        a.toggle();
        assert!(a.shown(), "a folded column unfolds");
        a.toggle();
        assert!(!a.open);
    }

    #[test]
    fn assistant_mode_defaults_to_guided() {
        let conv = Conversation::default();
        assert_eq!(conv.mode, AssistantMode::Guided);
        assert_eq!(AssistantMode::Guided.autonomy_header(), "guided");
        assert_eq!(AssistantMode::FullAuto.autonomy_header(), "autonomous");
    }

    #[test]
    fn usage_breakdown_aggregates_by_category_and_computes_cache_hits() {
        use sparksmith_assist::model::account::AccountAi;

        let Ok(ai) = serde_json::from_value::<AccountAi>(serde_json::json!({
            "balance_neur": 18_420_000_000_i64,
            "available_neur": 18_420_000_000_i64,
            "month_neur": 1_580_000_000_i64,
            "allowed": true,
            "recent": [
                {
                    "at": 1,
                    "input_tokens": 100_000,
                    "cached_input_tokens": 80_000,
                    "output_tokens": 1_000,
                    "cost_neur": 900_000_000_i64,
                    "purpose": "assistant:floorplan"
                },
                {
                    "at": 2,
                    "input_tokens": 50_000,
                    "cached_input_tokens": 40_000,
                    "output_tokens": 500,
                    "cost_neur": 400_000_000_i64,
                    "purpose": "assistant:routing"
                },
                {
                    "at": 3,
                    "input_tokens": 10_000,
                    "cached_input_tokens": 0,
                    "output_tokens": 200,
                    "cost_neur": 280_000_000_i64,
                    "purpose": "search"
                }
            ]
        })) else {
            assert_eq!("valid AccountAi json", "parse error");
            return;
        };
        let breakdown = aggregate_usage_by_category(&ai);
        assert_eq!(breakdown.categories.len(), 3);
        assert_eq!(breakdown.categories[0].label, "Floorplan");
        assert_eq!(breakdown.categories[0].cost_neur, 900_000_000);
        assert_eq!(breakdown.categories[1].label, "SparkRoute");
        assert_eq!(breakdown.categories[2].label, "NL Part Search");
        assert_eq!(breakdown.total_input_tokens, 160_000);
        assert_eq!(breakdown.cached_input_tokens, 120_000);
    }

    #[test]
    fn build_board_eleven_steps_map_into_six_canonical_stages() {
        let step_ids = [
            ("ask", "Board requirements", MissionStepState::Done),
            ("inspect_project", "Inspect project", MissionStepState::Done),
            (
                "requirements_and_parts",
                "Requirements & parts",
                MissionStepState::Done,
            ),
            (
                "schematic_and_erc",
                "Schematic & ERC",
                MissionStepState::Done,
            ),
            (
                "floorplan_anchor_lock",
                "Floorplan & anchor lock",
                MissionStepState::Active,
            ),
            (
                "placement_picker",
                "3-option placement",
                MissionStepState::Pending,
            ),
            (
                "autoroute_repair",
                "Autoroute & repair",
                MissionStepState::Pending,
            ),
            ("route_report", "Route report", MissionStepState::Pending),
            ("issues", "Check issues", MissionStepState::Pending),
            (
                "visual_critique_fab",
                "Visual critique & fab",
                MissionStepState::Pending,
            ),
            ("summary", "Build board", MissionStepState::Pending),
        ];
        let steps: Vec<conversation::MissionStep> = step_ids
            .into_iter()
            .map(|(id, title, state)| conversation::MissionStep {
                id: id.into(),
                title: title.into(),
                state,
            })
            .collect();
        let mapped = map_mission_steps_to_stages(Some("build-board"), &steps);
        assert_eq!(mapped.len(), 6);
        let names: Vec<&str> = mapped.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(
            names,
            [
                "Requirements",
                "Schematic",
                "Floorplan",
                "Placement",
                "Routing",
                "Review & Fab",
            ]
        );
        assert_eq!(mapped[0].state, StepState::Done);
        assert_eq!(mapped[1].state, StepState::Done);
        assert_eq!(mapped[2].state, StepState::Running);
        assert_eq!(mapped[3].state, StepState::Pending);
        assert_eq!(mapped[4].state, StepState::Pending);
        assert_eq!(mapped[5].state, StepState::Pending);
    }

    #[test]
    fn quick_ask_document_opened_cancels_summary_job_and_resets_state() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;

        let mut a = Assistant::default();
        let (_tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        a.quick_ask_summary_job = Some(worker::QuickAskJob {
            rx,
            cancel: Arc::clone(&cancel),
        });
        a.quick_ask.summarizing = true;
        a.quick_ask
            .push_question("Compare buck regulators".into(), Vec::new());
        a.quick_ask.finish("Use LMR33620.".into(), None);
        a.chat_view = ChatView::QuickAsk;

        a.document_opened_for(Some("/projects/next.sparksmith"));

        assert!(
            cancel.load(Ordering::Relaxed),
            "opening another document must cancel an in-flight Quick Ask summary job"
        );
        assert!(a.quick_ask_summary_job.is_none());
        assert!(!a.quick_ask.summarizing);
        assert!(a.quick_ask.entries.is_empty());
        assert_eq!(a.chat_view, ChatView::Design);
    }

    fn extract_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                egui::Shape::Vec(list) => {
                    for s in list {
                        walk(s, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    fn make_call(request: u32, call: u32, line: &str, state: RowState, secs: Option<f32>) -> Item {
        Item::Call(CallRow {
            request,
            call,
            line: line.to_owned(),
            state,
            input: String::new(),
            reply: String::new(),
            started: None,
            elapsed_secs: secs,
        })
    }

    #[test]
    fn work_trace_collapses_interleaved_calls_reasoning_and_narration_without_recovered_retry_warning()
     {
        let items = vec![
            Item::You {
                text: "Build sensor board".into(),
                context: String::new(),
                attachments: Vec::new(),
                snapshots: Vec::new(),
            },
            Item::Reasoning("**Gathering Initial Requirements**\nInspecting specs.".into()),
            make_call(
                1,
                0,
                "describe component.place",
                RowState::Refused,
                Some(0.2),
            ),
            make_call(
                1,
                1,
                "apply component.place, component.place",
                RowState::Done,
                Some(1.8),
            ),
            Item::Reply("Now wiring the schematic nets:".into()),
            make_call(
                2,
                0,
                "apply schematic.connect_net_label, schematic.connect_net_label, schematic.connect_net_label",
                RowState::Done,
                Some(2.0),
            ),
            Item::Reply("Placed 2 parts and wired 3 nets.".into()),
        ];

        assert_eq!(work_trace_span_end(&items, 0), None);
        // Absorbs Reasoning + Refused Call + Done Call + intermediate Reply + Done Call,
        // stopping right before the final user-facing Item::Reply at index 6.
        assert_eq!(work_trace_span_end(&items, 1), Some(6));
        assert_eq!(work_trace_span_end(&items, 6), None);

        let settled = summarize_work_trace(&items[1..6], false, None);
        assert!(!settled.running);
        assert!(
            !settled.unresolved_error,
            "recovered internal refusal must not raise a warning state"
        );
        assert_eq!(settled.headline, "Placed 2 parts · Wired 3 nets");
        assert_eq!(settled.status, "4.0 s");

        // Unresolved refusal (final call failed) DOES flag unresolved_error.
        let failed_span = vec![
            make_call(1, 0, "query project.inspect", RowState::Done, Some(0.2)),
            make_call(1, 1, "act project.save", RowState::Refused, Some(0.3)),
        ];
        let failed = summarize_work_trace(&failed_span, false, None);
        assert!(failed.unresolved_error);
        assert!(failed.status.starts_with("refused"));

        // Live running span prefers reasoning preview when only plumbing is running.
        let live_plumbing = vec![
            Item::Reasoning("**Gathering Initial Requirements**\nChecking fab rules.".into()),
            make_call(1, 0, "describe component.place", RowState::Running, None),
        ];
        let live = summarize_work_trace(&live_plumbing, true, Some(1.5));
        assert!(live.running);
        assert_eq!(live.headline, "Gathering Initial Requirements…");
        assert_eq!(live.status, "1.5 s");
    }

    #[test]
    fn reasoning_renders_clean_markdown_without_literal_stars_in_collapsed_and_expanded_states() {
        let ctx = egui::Context::default();
        let text = "**Gathering Initial Requirements**\n- Check `USB_DP` impedance\n> Keep **GND** unbroken.";

        let run_frame = |expanded: bool| -> Vec<String> {
            let out = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
                egui::Frame::NONE.show(ui, |ui| {
                    let preview = markdown::preview_line(text);
                    let _ = disclosure(ui, expanded, &preview, "", None);
                    if expanded {
                        reasoning_prose(ui, text);
                    }
                });
            });
            extract_texts(&out.shapes)
        };

        let collapsed_texts = run_frame(false);
        assert!(
            collapsed_texts
                .iter()
                .any(|t| t.contains("Gathering Initial Requirements")),
            "collapsed header must show clean preview line: {collapsed_texts:?}"
        );
        assert!(
            !collapsed_texts.iter().any(|t| t.contains("**")),
            "collapsed header must never contain literal **: {collapsed_texts:?}"
        );

        let expanded_texts = run_frame(true);
        assert!(
            expanded_texts
                .iter()
                .any(|t| t.contains("USB_DP") || t.contains("impedance")),
            "expanded reasoning prose must render Markdown items: {expanded_texts:?}"
        );
        assert!(
            expanded_texts.iter().any(|t| t.contains("GND")),
            "expanded reasoning prose must render blockquotes: {expanded_texts:?}"
        );
        assert!(
            !expanded_texts.iter().any(|t| t.contains("**")),
            "expanded reasoning prose must never contain literal **: {expanded_texts:?}"
        );
    }

    #[test]
    fn render_call_row_details_starts_collapsed_and_persists_toggle_across_frames() {
        let ctx = egui::Context::default();
        let row = CallRow {
            request: 7,
            call: 2,
            line: "apply component.place".into(),
            state: RowState::Done,
            input: r#"{"designator":"U1"}"#.into(),
            reply: r#"{"ok":true,"result":{"id":42}}"#.into(),
            started: None,
            elapsed_secs: Some(0.4),
        };

        let mut details_rect = egui::Rect::NOTHING;
        let run_frame = |click: Option<egui::Pos2>, rect_out: &mut egui::Rect| -> Vec<String> {
            let mut input = egui::RawInput::default();
            if let Some(pos) = click {
                input.events.push(egui::Event::PointerMoved(pos));
                input.events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                });
                input.events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let out = crate::test_frame::run(&ctx, input, |ui| {
                egui::Frame::NONE.show(ui, |ui| {
                    ui.set_width(360.0);
                    let _ = render_call_row(ui, &row, true);
                });
            });
            for clipped in &out.shapes {
                if let egui::Shape::Text(t) = &clipped.shape
                    && t.galley.text() == "Details"
                {
                    *rect_out = egui::Rect::from_min_size(t.pos, t.galley.size());
                }
            }
            extract_texts(&out.shapes)
        };

        // Frame 1: Details starts collapsed by default.
        let frame1 = run_frame(None, &mut details_rect);
        assert!(
            frame1
                .iter()
                .any(|t| t.contains("Command: apply component.place"))
        );
        assert!(frame1.iter().any(|t| t == "Details"));
        assert!(
            !frame1.iter().any(|t| t == "Input" || t == "Reply"),
            "Details must start collapsed by default: {frame1:?}"
        );
        assert!(
            details_rect.width() > 0.0,
            "Details header must have geometry"
        );

        // Frame 2: Click Details -> opens and shows pretty JSON Input & Reply.
        let frame2 = run_frame(Some(details_rect.center()), &mut details_rect);
        assert!(
            frame2.iter().any(|t| t == "Input") && frame2.iter().any(|t| t == "Reply"),
            "clicking Details must open Input/Reply: {frame2:?}"
        );
        assert!(
            frame2.iter().any(|t| t.contains("\"designator\": \"U1\"")),
            "expanded Details must pretty-print valid JSON: {frame2:?}"
        );

        // Frame 3 (no click): stays open across frames.
        let frame3 = run_frame(None, &mut details_rect);
        assert!(
            frame3.iter().any(|t| t == "Input") && frame3.iter().any(|t| t == "Reply"),
            "expanded Details must persist across frames: {frame3:?}"
        );

        // Frame 4: Click Details again -> collapses cleanly.
        let frame4 = run_frame(Some(details_rect.center()), &mut details_rect);
        assert!(
            !frame4.iter().any(|t| t == "Input" || t == "Reply"),
            "clicking Details again must collapse Input/Reply: {frame4:?}"
        );

        // Frame 5 (no click): stays collapsed across frames.
        let frame5 = run_frame(None, &mut details_rect);
        assert!(
            !frame5.iter().any(|t| t == "Input" || t == "Reply"),
            "collapsed Details must persist across frames: {frame5:?}"
        );
    }

    #[test]
    fn stage1_checkpoint_on_blank_canvas_shows_summary_and_open_questions_without_drag_parts_copy()
    {
        assert!(!checkpoint_guidance_copy("requirements_and_parts", false).contains("drag parts"));
        assert!(!checkpoint_guidance_copy("requirements_and_parts", true).contains("drag parts"));
        assert!(!checkpoint_guidance_copy("floorplan_anchor_lock", false).contains("drag parts"));
        assert!(checkpoint_guidance_copy("floorplan_anchor_lock", true).contains("drag parts"));

        let brief =
            sparksmith_automation::workflow::control::checkpoint_brief(&serde_json::json!({
                "summary": "4-layer 50x35mm ESP32-S3 board with 3.3V LDO and SHT40 sensor.",
                "open_questions": [
                    "Should USB-C sit on the left edge?",
                    "Confirm 4x M3 hole inset."
                ]
            }));

        let mut assistant = Assistant::default();
        assistant.conversation.active_checkpoint = Some(("requirements_and_parts".into(), brief));
        let ctx = egui::Context::default();
        let out = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            egui::Frame::NONE.show(ui, |ui| {
                ui.set_width(360.0);
                let mut actions = Vec::new();
                assistant.render_checkpoint_banner(ui, false, &mut actions);
            });
        });
        let texts = extract_texts(&out.shapes);
        assert!(
            texts
                .iter()
                .any(|t| t.contains("4-layer 50x35mm ESP32-S3 board")),
            "checkpoint must display real stage summary: {texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|t| t.contains("Should USB-C sit on the left edge?")),
            "checkpoint must display bulleted open questions: {texts:?}"
        );
        assert!(
            !texts
                .iter()
                .any(|t| t.to_ascii_lowercase().contains("drag parts on canvas")),
            "Stage 1 checkpoint on blank canvas must NEVER say 'drag parts on canvas': {texts:?}"
        );
    }

    #[test]
    fn unsaved_project_at_menu_shows_browse_file_and_browse_folder_actions() {
        let mut assistant = Assistant {
            composer: "@".into(),
            ..Assistant::default()
        };
        let ctx = egui::Context::default();
        let now = Now {
            content_revision: 1,
            revision: 1,
            undo_label: None,
            context: "Untitled".into(),
            folder: None,
        };
        // Focus composer and run frames until background mention search settles.
        ctx.memory_mut(|m| m.request_focus(Assistant::composer_id()));
        let mut texts = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let out = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
                egui::Frame::NONE.show(ui, |ui| {
                    ui.set_width(360.0);
                    assistant.refresh_mentions(ui.ctx(), &now, &[]);
                    assistant.mention_menu(ui, &now);
                    let mut actions = Vec::new();
                    assistant.composer(ui, &now, 3, &mut actions);
                });
            });
            texts = extract_texts(&out.shapes);
            if assistant.mention_search.result().is_some() {
                break;
            }
            std::thread::yield_now();
        }
        assert!(
            texts.iter().any(|t| t == "Browse file…"),
            "unsaved project @ menu must show Browse file…: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "Browse folder…"),
            "unsaved project @ menu must show Browse folder…: {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t == "No file matches"),
            "unsaved project @ menu must not strand the user with 'No file matches': {texts:?}"
        );
    }

    #[test]
    fn clicking_mention_menu_row_survives_focus_loss_on_pointer_down_and_refocuses_composer()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let pdf = dir.path().join("tlv757p.pdf");
        std::fs::write(&pdf, b"%PDF-1.7")?;

        let mut assistant = Assistant {
            composer: "check @tlv".into(),
            ..Assistant::default()
        };
        let ctx = egui::Context::default();
        let now = Now {
            content_revision: 1,
            revision: 1,
            undo_label: None,
            context: "Board".into(),
            folder: Some(dir.path().to_path_buf()),
        };
        ctx.memory_mut(|m| m.request_focus(Assistant::composer_id()));
        Assistant::set_cursor(&ctx, assistant.composer.chars().count());

        let mut row_rect = egui::Rect::NOTHING;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let out = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
                egui::Frame::NONE.show(ui, |ui| {
                    ui.set_width(360.0);
                    assistant.refresh_mentions(ui.ctx(), &now, &[]);
                    assistant.mention_menu(ui, &now);
                    let mut actions = Vec::new();
                    assistant.composer(ui, &now, 3, &mut actions);
                });
            });
            for clipped in &out.shapes {
                if let egui::Shape::Text(t) = &clipped.shape
                    && t.galley.text() == "tlv757p.pdf"
                {
                    row_rect = egui::Rect::from_min_size(t.pos, t.galley.size());
                }
            }
            if row_rect.width() > 0.0 {
                break;
            }
            std::thread::yield_now();
        }
        assert!(
            row_rect.width() > 0.0,
            "tlv757p.pdf row must appear in mention_menu"
        );
        let click_pos = row_rect.center();

        // Frame A: pointer-down on the mention row (surrenders focus from composer).
        let mut press_input = egui::RawInput::default();
        press_input
            .events
            .push(egui::Event::PointerMoved(click_pos));
        press_input.events.push(egui::Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = crate::test_frame::run(&ctx, press_input, |ui| {
            egui::Frame::NONE.show(ui, |ui| {
                ui.set_width(360.0);
                assistant.refresh_mentions(ui.ctx(), &now, &[]);
                assistant.mention_menu(ui, &now);
                let mut actions = Vec::new();
                assistant.composer(ui, &now, 3, &mut actions);
            });
        });
        assert!(
            assistant.mention_search.visible(),
            "mention menu must stay visible across pointer-down frame"
        );

        // Frame B: pointer-up on the mention row (even after composer lost focus on Frame A).
        let mut release_input = egui::RawInput::default();
        release_input
            .events
            .push(egui::Event::PointerMoved(click_pos));
        release_input.events.push(egui::Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = crate::test_frame::run(&ctx, release_input, |ui| {
            egui::Frame::NONE.show(ui, |ui| {
                ui.set_width(360.0);
                assistant.refresh_mentions(ui.ctx(), &now, &[]);
                assistant.mention_menu(ui, &now);
                let mut actions = Vec::new();
                assistant.composer(ui, &now, 3, &mut actions);
            });
        });

        assert_eq!(assistant.composer, "check @tlv757p.pdf ");
        assert_eq!(assistant.files, vec![pdf]);
        assert!(!assistant.mention_search.visible());
        assert!(
            ctx.memory(|m| m.has_focus(Assistant::composer_id())),
            "composer must be refocused after selecting a mention row"
        );
        Ok(())
    }

    #[test]
    fn tab_on_folder_navigates_into_it_and_enter_attaches_folder_chip()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let sub = dir.path().join("datasheets");
        std::fs::create_dir_all(&sub)?;
        std::fs::write(sub.join("esp32.pdf"), b"%PDF-1.7")?;

        let mut assistant = Assistant {
            composer: "@data".into(),
            ..Assistant::default()
        };
        let ctx = egui::Context::default();
        let now = Now {
            content_revision: 1,
            revision: 1,
            undo_label: None,
            context: "Board".into(),
            folder: Some(dir.path().to_path_buf()),
        };
        ctx.memory_mut(|m| m.request_focus(Assistant::composer_id()));
        Assistant::set_cursor(&ctx, assistant.composer.chars().count());

        // Wait for `datasheets` folder candidate to load.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
                egui::Frame::NONE.show(ui, |ui| {
                    ui.set_width(360.0);
                    assistant.refresh_mentions(ui.ctx(), &now, &[]);
                    assistant.mention_menu(ui, &now);
                    let mut actions = Vec::new();
                    assistant.composer(ui, &now, 3, &mut actions);
                });
            });
            if assistant
                .mention_search
                .result()
                .and_then(|r| r.as_ref().ok())
                .is_some_and(|m| !m.ranked.is_empty())
            {
                break;
            }
            std::thread::yield_now();
        }

        // Press Tab -> navigates into `@./datasheets/` instead of attaching & closing.
        let mut tab_input = egui::RawInput::default();
        tab_input.events.push(egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = crate::test_frame::run(&ctx, tab_input, |ui| {
            egui::Frame::NONE.show(ui, |ui| {
                ui.set_width(360.0);
                assistant.refresh_mentions(ui.ctx(), &now, &[]);
                assistant.mention_menu(ui, &now);
                let mut actions = Vec::new();
                assistant.composer(ui, &now, 3, &mut actions);
            });
        });
        assert_eq!(assistant.composer, "@./datasheets/");
        assert!(assistant.files.is_empty());

        // Now reset to `@data` and press Enter -> attaches the folder as `@datasheets/ ` chip!
        assistant.composer = "@data".into();
        Assistant::set_cursor(&ctx, assistant.composer.chars().count());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
                egui::Frame::NONE.show(ui, |ui| {
                    ui.set_width(360.0);
                    assistant.refresh_mentions(ui.ctx(), &now, &[]);
                    assistant.mention_menu(ui, &now);
                    let mut actions = Vec::new();
                    assistant.composer(ui, &now, 3, &mut actions);
                });
            });
            if assistant
                .mention_search
                .result()
                .and_then(|r| r.as_ref().ok())
                .is_some_and(|m| m.ranked.iter().any(|c| c.name == "datasheets"))
            {
                break;
            }
            std::thread::yield_now();
        }
        let mut enter_input = egui::RawInput::default();
        enter_input.events.push(egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = crate::test_frame::run(&ctx, enter_input, |ui| {
            egui::Frame::NONE.show(ui, |ui| {
                ui.set_width(360.0);
                assistant.refresh_mentions(ui.ctx(), &now, &[]);
                assistant.mention_menu(ui, &now);
                let mut actions = Vec::new();
                assistant.composer(ui, &now, 3, &mut actions);
            });
        });
        assert_eq!(assistant.composer, "@datasheets/ ");
        assert_eq!(assistant.files, vec![sub]);
        Ok(())
    }

    #[test]
    fn pending_mention_picker_inserts_picked_folder_chip_and_refocuses()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().join("external_specs");
        std::fs::create_dir_all(&folder)?;

        let (tx, rx) = std::sync::mpsc::channel();
        let mut assistant = Assistant {
            composer: "review @".into(),
            mention_picker: Some(PendingMentionPick {
                rx,
                start: 7,
                end: 8,
            }),
            ..Assistant::default()
        };
        tx.send(Some(folder.clone()))?;

        let ctx = egui::Context::default();
        let now = Now {
            content_revision: 1,
            revision: 1,
            undo_label: None,
            context: "Untitled".into(),
            folder: None,
        };
        let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            assistant.refresh_mentions(ui.ctx(), &now, &[]);
        });
        assert_eq!(assistant.composer, "review @external_specs/ ");
        assert_eq!(assistant.files, vec![folder]);
        assert!(assistant.mention_picker.is_none());
        assert!(ctx.memory(|m| m.has_focus(Assistant::composer_id())));
        Ok(())
    }

    #[test]
    fn assistant_project_id_lifecycle_and_for_run_open_preserve_saved_threads()
    -> Result<(), Box<dyn std::error::Error>> {
        use sparksmith_assist::model::{Message, Part, Role as ModelRole};

        let dir = tempfile::tempdir()?;
        let path_a = dir.path().join("alpha.sparksmith");
        let path_b = dir.path().join("beta.sparksmith");
        let id_a = "aaaa1111-1111-4111-8111-111111111111";
        let id_b = "bbbb2222-2222-4222-8222-222222222222";

        let mut assistant = Assistant {
            data_dir: Some(dir.path().to_path_buf()),
            ..Assistant::default()
        };

        // Start untitled, chat, then first-save with `id_a` + `path_a`.
        assistant.history.push(Message {
            role: ModelRole::User,
            content: vec![Part::text("Alpha design notes")],
        });
        assistant.document_saved_for_project(Some(id_a), Some(&path_a));
        assert_eq!(assistant.threads.project_key(), format!("id:{id_a}"));

        // Open Project B by `id_b`, add a saved thread, persist.
        assistant.document_opened_for_project(Some(id_b), Some(&path_b));
        assert_eq!(assistant.threads.project_key(), format!("id:{id_b}"));
        assert!(assistant.history.is_empty());
        assistant.history.push(Message {
            role: ModelRole::User,
            content: vec![Part::text("Beta saved thread")],
        });
        let b_tid = assistant.threads.active_thread_id().to_owned();
        assistant.persist_threads_if_configured();

        // Switch back to A -> exact Alpha chat restored.
        assistant.document_opened_for_project(Some(id_a), Some(&path_a));
        assert_eq!(assistant.history.len(), 1);

        // Assistant opens B during its own turn (`for_run`): keeps active turn
        // AND preserves B's saved thread in parked_threads.
        assistant.document_assistant_opened_for(Some(id_b), Some(&path_b));
        assert_eq!(assistant.threads.project_key(), format!("id:{id_b}"));
        assert!(assistant.switch_thread(&b_tid));
        assert!(assistant.history.iter().any(|m| {
            m.content
                .iter()
                .any(|p| matches!(p, Part::Text { text, .. } if text == "Beta saved thread"))
        }));

        // Assistant starts a new unsaved project (`for_run` with None/None):
        // switches to a fresh untitled key without corrupting B's saved threads.
        assistant.document_assistant_opened_for(None, None);
        assert!(assistant.threads.is_untitled());
        Ok(())
    }
}
