//! The assistant chat in the window (`docs/assistant-panel.md` §7, slice
//! C1): its column at the window's edge, and what its turns ask of the
//! window.
//!
//! A message opens a turn (`project.turn_begin`) and reads what the window
//! shows (`view.context`), both through the front door as the built-in
//! agent; the turn's model runs off the UI thread
//! ([`crate::assistant::worker`]). Its tool calls are served here between
//! frames: each runs the verb on the window's engine as
//! `Principal::LocalAgent` under the chat's reach (`library/assist/reach/
//! chat.json`), in the message's turn, with this window as its
//! `WindowHost`, so its edits undo as one step and `show` steers this
//! window. A call the gate asks about waits as an Ask card for the person's
//! Allow or Deny. When the turn ends it is closed (`project.turn_end`) and
//! a summary card says what changed between the document before and after
//! it (`sparksmith_automation::session::difference`).
//!
//! A workflow run's calls come here the same way
//! (`app/assistant_run.rs`): under the run's grant and in the run's turn
//! instead of the message's.
use super::App;
use super::generator_wait::Waiting;
use crate::assistant::worker::{self, ChatModel, FromTurn, ToolRequest};
use crate::assistant::{
    self, Action, Allow, AskCard, Asking, Dock, Held, Item, Now, OpenTurn, State, TurnSummary,
};
use crate::kit::severity::Level;
use serde_json::{Value, json};
use sparksmith_assist::chat::{ChatConfig, End, Outcome, ReachProfile};
use sparksmith_assist::desk::{self, Called};
use sparksmith_assist::model::{Connection, DesignPhase, KeySource, Message, Part, Provider};
use sparksmith_assist::settings::{self as ai, AssistSettings, Limits, Permissions, Rule, Shipped};
use sparksmith_automation::front::{self, Answer, Asker, Call, CallCx, NoOne, Surface};
use sparksmith_automation::workflow::ask::AskReply;
use sparksmith_automation::{Grant, Principal, Question, WindowHost};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{Container, Edge, Surface as Host};
use std::sync::Arc;
use std::sync::mpsc::TryRecvError;

/// Messages from a turn handled per frame, so a flood cannot starve drawing.
const PER_FRAME: usize = 64;
/// New issues a summary card names.
const NAMED_ISSUES: usize = 3;
/// Names a summary line lists before it counts.
const NAMED_OBJECTS: usize = 4;
/// The longest undo label, in characters, before "…".
const LABEL_CHARS: usize = 60;
/// The entry that asks the person on a question card: it shows no view, so
/// the rule for moving the view does not hold it.
const ASK: &str = "assist.ask";
/// Temp egui data key remembering an explicit narrow-viewport unfold toggle.
const ASSISTANT_NARROW_UNFOLD_ID: &str = "assistant-narrow-unfold-override";
/// Minimum clear canvas width (logical px) reserved before the assistant column
/// auto-folds to its narrow strip (`assistant::STRIP_WIDTH`).
pub(crate) const MIN_CANVAS_FOR_ASSISTANT: f32 = 420.0;

/// Build `HarnessHeaders` for an assistant chat turn from the single
/// authoritative telemetry consent reader (`F4`), never reading legacy
/// `AssistSettings.extended_telemetry`.
pub(super) fn build_chat_harness_headers(
    config_dir: Option<&std::path::Path>,
    locked_sovereign: bool,
    run_id: String,
    turn: u32,
    outcome: Option<String>,
    autonomy: String,
    prev_stop_reason: Option<String>,
) -> sparksmith_assist::model::HarnessHeaders {
    let extended_telemetry =
        super::settings_ai::resolve_telemetry_consent(config_dir, locked_sovereign).full_trace;
    sparksmith_assist::model::HarnessHeaders {
        run_id: Some(run_id),
        parent_run_id: None,
        agent_role: Some(sparksmith_assist::model::AgentRole::Coordinator),
        turn: Some(turn),
        app_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        outcome,
        autonomy: Some(autonomy),
        extended_telemetry,
        stop_reason: extended_telemetry.then_some(prev_stop_reason).flatten(),
        ..sparksmith_assist::model::HarnessHeaders::default()
    }
}

/// Clear canvas width that would remain if the assistant were unfolded at
/// `assistant_width`, accounting for the docked inspector card when visible.
pub(crate) fn canvas_width_with_assistant(
    viewport_width: f32,
    assistant_width: f32,
    inspector_shown: bool,
) -> f32 {
    let workspace_w = (viewport_width - assistant_width).max(0.0);
    let area = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(workspace_w, 600.0));
    let mode = if inspector_shown {
        super::chrome::InspectorMode::Shown
    } else {
        super::chrome::InspectorMode::Hidden
    };
    super::chrome::layout(
        area,
        super::chrome::BrowserMode::Hidden,
        super::chrome::BROWSER_WIDTH,
        mode,
    )
    .canvas
    .width()
}

/// Whether the assistant column should auto-fold into `assistant::STRIP_WIDTH`
/// to preserve at least [`MIN_CANVAS_FOR_ASSISTANT`] px for the canvas.
pub(crate) fn should_auto_fold_assistant(viewport_width: f32, inspector_shown: bool) -> bool {
    canvas_width_with_assistant(viewport_width, assistant::MIN_WIDTH, inspector_shown)
        < MIN_CANVAS_FOR_ASSISTANT
}

/// The kind of action a question is about, as Settings › AI's permissions
/// name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Edits,
    Files,
    PublishLibrary,
    View,
}

impl Kind {
    /// The kind of the entries a question names: an edit, a library
    /// action that asks (publishing to a library), or anything else that
    /// undo cannot take back (files, fabrication output, the 3D model).
    /// Fails closed to [`Self::Files`] on empty or unrecognized entries so
    /// unknown commands are never misclassified as low-privilege view actions.
    fn of(question: &Question) -> Self {
        if question.command.is_empty() {
            return Self::Files;
        }
        let Some(entries) = question
            .command
            .split(", ")
            .map(sparksmith_automation::session::metadata::find)
            .collect::<Option<Vec<_>>>()
        else {
            return Self::Files;
        };
        if question.paths.is_empty()
            && entries
                .iter()
                .all(|e| e.class == sparksmith_core::Class::Show)
        {
            Self::View
        } else if question.paths.is_empty()
            && entries
                .iter()
                .all(|e| e.class == sparksmith_core::Class::Edit)
        {
            Self::Edits
        } else if entries.iter().any(|e| e.module == "library")
            && entries.iter().all(|e| {
                e.module == "library"
                    || matches!(
                        e.class,
                        sparksmith_core::Class::Read
                            | sparksmith_core::Class::Show
                            | sparksmith_core::Class::Edit
                    )
            })
        {
            Self::PublishLibrary
        } else {
            Self::Files
        }
    }

    fn rule(self, permissions: &Permissions) -> Rule {
        match self {
            Self::Edits => permissions.edits,
            Self::Files => permissions.files,
            Self::PublishLibrary => permissions.publish_library,
            Self::View => permissions.view,
        }
    }

    fn set(self, permissions: &mut Permissions, rule: Rule) {
        match self {
            Self::Edits => permissions.edits = rule,
            Self::Files => permissions.files = rule,
            Self::PublishLibrary => permissions.publish_library = rule,
            Self::View => permissions.view = rule,
        }
    }
}

/// Resolve Settings › AI's permission rule for `question` using the single
/// authoritative [`Kind::of`] classifier.
pub(crate) fn permission_rule_for_question(question: &Question, permissions: &Permissions) -> Rule {
    Kind::of(question).rule(permissions)
}

/// How the chat asks: a question the gate asks follows Settings › AI's
/// rule for its kind (always allowed, denied, or a card); a card is not
/// shown when the person already allowed this call, or every entry it
/// names runs without asking (the reach profile's `unasked`, or the
/// person's Allow for this session or always).
struct ChatAsker {
    allowed: bool,
    unasked: Vec<String>,
    permissions: Permissions,
    question: Option<Question>,
}

impl Asker for ChatAsker {
    fn ask(&mut self, question: &Question) -> Answer {
        let unasked = question
            .command
            .split(", ")
            .all(|entry| self.unasked.iter().any(|u| u == entry));
        if self.allowed || unasked {
            return Answer::Allow;
        }
        match Kind::of(question).rule(&self.permissions) {
            Rule::Always => Answer::Allow,
            Rule::Deny => Answer::Deny,
            Rule::Ask | Rule::Session => {
                self.question = Some(question.clone());
                Answer::Unavailable
            }
        }
    }
}

/// Settings › AI as the person keeps it in `config`, the shipped starting
/// values and its file.
fn ai_settings(
    config: Option<std::path::PathBuf>,
) -> Result<(AssistSettings, Shipped, std::path::PathBuf), String> {
    let config = config.ok_or("No config folder: set SPARKSMITH_CONFIG_DIR or a home folder")?;
    let path = ai::user_file(&config);
    let settings = ai::read(&path).map_err(|e| e.to_string())?;
    let shipped = Shipped::locate().map_err(|e| e.to_string())?;
    Ok((settings, shipped, path))
}

/// A call of `entry` with `params`, outside any turn.
fn call(entry: &str, params: Value) -> Call {
    Call {
        entry: entry.to_owned(),
        params,
        project: None,
        expected_revision: None,
        dry_run: false,
        confirm: None,
        turn: None,
        job: false,
    }
}

/// Extract an [`AutorouteBrief`] when `request` is a standalone `layout.autoroute`
/// call (via direct workflow entry, `act`, or single-item `apply`) whose expected
/// revision matches `current_rev`, so it can run on the background worker thread.
fn extract_background_autoroute_brief(
    request: &ToolRequest,
    current_rev: u64,
) -> Option<sparksmith_core::layout::autoroute::AutorouteBrief> {
    let entry = request.run.as_ref().is_some_and(|r| r.entry);
    let (top_rev, params) = if entry {
        if request.verb != "layout.autoroute" {
            return None;
        }
        (
            request
                .input
                .get("expected_revision")
                .and_then(Value::as_u64),
            &request.input,
        )
    } else if request.verb == sparksmith_assist::verbs::ACT {
        if request.input["name"].as_str() != Some("layout.autoroute") {
            return None;
        }
        (
            request
                .input
                .get("expected_revision")
                .and_then(Value::as_u64),
            request.input.get("params")?,
        )
    } else if request.verb == sparksmith_assist::verbs::APPLY {
        let ops = request.input["operations"].as_array()?;
        if ops.len() != 1 || ops[0]["op"].as_str() != Some("layout.autoroute") {
            return None;
        }
        (
            request
                .input
                .get("expected_revision")
                .and_then(Value::as_u64),
            ops[0].get("params")?,
        )
    } else {
        return None;
    };
    if let Some(exp) = top_rev.or_else(|| params.get("expected_revision").and_then(Value::as_u64))
        && exp != current_rev
    {
        return None;
    }
    let mut cleaned = params.clone();
    if let Some(obj) = cleaned.as_object_mut() {
        obj.remove("expected_revision");
        obj.remove("dry_run");
    }
    serde_json::from_value::<sparksmith_core::layout::autoroute::AutorouteBrief>(cleaned).ok()
}

/// The undo label of a message's turn: "AI assistant: " and the message's
/// start.
pub(super) fn turn_label(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    let mut label: String = line.chars().take(LABEL_CHARS).collect();
    if line.chars().count() > LABEL_CHARS {
        label.push('…');
    }
    format!("AI assistant: {label}")
}

/// What a chat turn runs on ([`App::chat_model`]).
pub(super) struct ChatChoice {
    pub model: ChatModel,
    /// The person's limits; none: the chat runs unbounded.
    pub limits: Option<Limits>,
    pub permissions: Permissions,
    /// Effective AI relay URL for opt-in post-turn telemetry (`SparksmithAccount` only).
    pub telemetry_ai_url: Option<String>,
    /// Registry URL for resolving the Sparksmith account bearer token.
    pub telemetry_registry_url: Option<String>,
}

impl App {
    /// Extract [`sparksmith_assist::feedback::ChatTurnSignals`], a secret-redacted
    /// chat log JSON string, and the hosted `ai_run_id` (if connected to hosted
    /// Sparksmith AI) for the requested assistant turn or latest turn.
    pub(super) fn extract_chat_feedback_context(
        &self,
        turn_id: Option<u64>,
    ) -> (
        Option<sparksmith_assist::feedback::ChatTurnSignals>,
        Option<String>,
        Option<String>,
    ) {
        let items = &self.assistant.conversation.items;
        if items.is_empty() {
            return (None, None, None);
        }
        let range = if let Some(target_id) = turn_id {
            if let Some(end_idx) = items
                .iter()
                .position(|item| matches!(item, Item::Summary(s) if s.id == target_id))
            {
                let start_idx = items[..end_idx]
                    .iter()
                    .rposition(|item| matches!(item, Item::Summary(_)))
                    .map_or(0, |prev| prev + 1);
                start_idx..=end_idx
            } else {
                0..=items.len() - 1
            }
        } else {
            let start_idx = items
                .iter()
                .rposition(|item| matches!(item, Item::You { .. }))
                .unwrap_or(0);
            start_idx..=items.len() - 1
        };

        let slice = &items[range];
        let mut signals = sparksmith_assist::feedback::ChatTurnSignals::default();
        let mut serialized_items = Vec::with_capacity(slice.len());

        for item in slice {
            match item {
                Item::You {
                    text,
                    context,
                    attachments,
                    snapshots,
                } => {
                    let snap_labels: Vec<String> =
                        snapshots.iter().map(|s| s.chip_label()).collect();
                    serialized_items.push(json!({
                        "kind": "you",
                        "text": text,
                        "context": context,
                        "attachments": attachments,
                        "snapshots": snap_labels,
                    }));
                }
                Item::Reply(text) => {
                    serialized_items.push(json!({
                        "kind": "reply",
                        "text": text,
                    }));
                }
                Item::Call(call) => {
                    signals.tool_names.push(call.line.clone());
                    let state_str = match &call.state {
                        crate::assistant::RowState::Writing => "writing",
                        crate::assistant::RowState::Running => "running",
                        crate::assistant::RowState::Done => "done",
                        crate::assistant::RowState::Refused => {
                            signals.tool_error_count += 1;
                            "refused"
                        }
                        crate::assistant::RowState::NotRun(_) => {
                            signals.tool_error_count += 1;
                            "not_run"
                        }
                    };
                    serialized_items.push(json!({
                        "kind": "call",
                        "line": call.line,
                        "state": state_str,
                        "input": call.input,
                        "reply": call.reply,
                    }));
                }
                Item::Summary(summary) => {
                    for issue in &summary.new_issues {
                        let lower = issue.to_ascii_lowercase();
                        if lower.contains("drc") || lower.contains("clearance") {
                            signals.drc_errors += 1;
                        }
                        if lower.contains("erc") {
                            signals.erc_errors += 1;
                        }
                    }
                    serialized_items.push(json!({
                        "kind": "summary",
                        "id": summary.id,
                        "label": summary.label,
                        "changes": summary.changes,
                        "issues_new": summary.issues_new,
                        "issues_resolved": summary.issues_resolved,
                        "new_issues": summary.new_issues,
                        "end": summary.end,
                    }));
                }
                Item::PlacementPicker(card) => {
                    signals.has_placement_card = true;
                    serialized_items.push(json!({
                        "kind": "placement_picker",
                        "title": card.title,
                        "summary": card.summary,
                        "options": card.options.len(),
                    }));
                }
                Item::AutorouteRepair(card) => {
                    signals.has_repair_card = true;
                    signals.open_nets = signals.open_nets.max(card.open_nets as usize);
                    signals.drc_errors = signals.drc_errors.max(card.drc_errors as usize);
                    serialized_items.push(json!({
                        "kind": "autoroute_repair",
                        "title": card.title,
                        "open_nets": card.open_nets,
                        "drc_errors": card.drc_errors,
                        "portal_overflows": card.portal_overflows,
                        "return_path_breaks": card.return_path_breaks,
                    }));
                }
                Item::VisualCritiqueFab(card) => {
                    signals.has_visual_card = true;
                    serialized_items.push(json!({
                        "kind": "visual_critique_fab",
                        "title": card.title,
                        "blocking_count": card.blocking_count,
                        "fab_summary": card.fab_summary,
                    }));
                }
                Item::Ask(card) => {
                    serialized_items.push(json!({
                        "kind": "ask",
                        "command": card.command,
                        "why": card.why,
                    }));
                }
                Item::Condensed { line, .. } => {
                    serialized_items.push(json!({
                        "kind": "condensed",
                        "line": line,
                    }));
                }
                Item::Reasoning(_)
                | Item::Question(_)
                | Item::Workflow(_)
                | Item::Run(_)
                | Item::Proposal(_)
                | Item::AnchorLock(_)
                | Item::SubagentGroup(_) => {}
            }
        }

        let ai_run_id = self
            .assistant
            .conversation
            .relay_telemetry
            .as_ref()
            .map(|_| self.assistant.conversation.harness_run_id.clone());

        let raw_log = json!({
            "turn_id": turn_id,
            "ai_run_id": ai_run_id,
            "items": serialized_items,
        });
        let redactor = self.build_chat_log_redactor();
        let redacted = redactor.redact_json(&raw_log);
        (Some(signals), Some(redacted), ai_run_id)
    }

    /// Seed a deterministic [`sparksmith_assist::feedback::ChatLogRedactor`]
    /// from the active project, multi-board workspace, open file path, and
    /// signed-in Hub metadata so zero local paths or design identifiers leak
    /// into exported bug reports.
    pub(super) fn build_chat_log_redactor(&self) -> sparksmith_assist::feedback::ChatLogRedactor {
        let mut redactor = sparksmith_assist::feedback::ChatLogRedactor::new();
        redactor.add_project(self.engine.project());
        for slot in self.project_workspace.boards.values() {
            redactor.add_board_name(&slot.id);
            redactor.add_board_name(&slot.name);
            if let Some(renamed) = slot.renamed_title.as_deref() {
                redactor.add_board_name(renamed);
            }
            if let Some(engine) = &slot.engine {
                redactor.add_project(engine.project());
            }
        }
        for asm in &self.project_workspace.assemblies {
            redactor.add_board_name(&asm.id);
            redactor.add_board_name(&asm.name);
            redactor.add_path_str(&asm.path);
        }
        for mech in &self.project_workspace.mechanical {
            redactor.add_part_name(&mech.id);
            redactor.add_path_str(&mech.path);
        }
        if let Some(path) = self.files.path() {
            redactor.add_path(path);
        }
        if let Some(rec) = &self.project_sync.record {
            redactor.add_redacted(rec.project.publisher.as_str());
            redactor.add_project_name(rec.project.project.as_str());
        }
        if let Some(handle) = self.signed_in_handle() {
            redactor.add_redacted(&handle);
            if let Some(stripped) = handle.strip_prefix('@') {
                redactor.add_redacted(stripped);
            }
        }
        redactor
    }

    /// The chat's grant and reach: the shipped reach profile, with the open
    /// project's folder plus any files and folders explicitly attached in this
    /// session.
    pub(super) fn chat_grant(&mut self) -> Result<(Grant, ReachProfile), String> {
        let reach = self.assistant.library()?.reach.clone();
        let mut grant = reach.grant();
        grant.folders = self.project_folder().into_iter().collect();
        sparksmith_assist::attachments::merge_grant_paths(
            &mut grant.folders,
            self.workflow_cards.attached(),
        );
        sparksmith_assist::attachments::merge_grant_paths(
            &mut grant.folders,
            &self.assistant.files,
        );
        Ok((grant, reach))
    }

    /// What a plugin run started from the chat may reach: the app's own
    /// plugin-run profile (`assist/reach/plugin-run.json`), which the run
    /// then holds to its plugin's manifest reach. The chat's model never
    /// gets it.
    pub(super) fn plugin_grant(&mut self) -> Result<(Grant, ReachProfile), String> {
        let reach = self.assistant.library()?.plugin_reach.clone();
        let mut grant = reach.grant();
        grant.folders = self.project_folder().into_iter().collect();
        Ok((grant, reach))
    }

    /// The model the chat uses, the person's limits if they set any (none
    /// by default: the chat runs until it is done or stopped) and their
    /// permissions: Settings › AI's endpoint for the assistant and its
    /// rules per kind of action. A test's model has the test's limits. A
    /// key comes from the keychain for the endpoint, else for Anthropic
    /// `ANTHROPIC_API_KEY` when it is set; a hosted model without either is
    /// not connected ([`super::settings_ai::readiness`]).
    pub(super) fn chat_model(&mut self) -> Result<ChatChoice, String> {
        if let Some(model) = &self.assistant.model {
            let shipped = Shipped::locate().map_err(|e| e.to_string())?;
            return Ok(ChatChoice {
                model: model.clone(),
                limits: self.assistant.model_limits,
                permissions: shipped.permissions,
                telemetry_ai_url: None,
                telemetry_registry_url: None,
            });
        }
        let page = &self.settings_window.ai;
        let keyring = page.keyring();
        let registry_url = self.sources.registry_setting().url;
        let (settings, shipped, _) = ai_settings(page.config_dir())?;
        super::settings_ai::readiness_for(&settings, keyring, &registry_url)?;
        let setting = super::settings_ai::effective_run_endpoint(&settings, keyring, &registry_url)
            .ok_or(super::settings_ai::NOT_CONNECTED)?;
        let profile = setting
            .waiting_profile(&shipped, &settings.network_or(&shipped))
            .map_err(|e| e.to_string())?;
        let (telemetry_ai_url, telemetry_registry_url) =
            if profile.provider == Provider::SparksmithAccount {
                (
                    Some(sparksmith_assist::model::account::relay_base_url(
                        &setting.base_url,
                    )),
                    Some(registry_url.clone()),
                )
            } else {
                (None, None)
            };
        let endpoint = if let Some(effective) = telemetry_ai_url.as_deref() {
            sparksmith_assist::model::Endpoint::parse(effective).map_err(|e| e.to_string())?
        } else {
            setting.endpoint().map_err(|e| e.to_string())?
        };
        let key = if profile.provider == Provider::SparksmithAccount {
            KeySource::SparksmithAccount { registry_url }
        } else if endpoint.check_key_allowed().is_ok() && keyring.has(&endpoint) {
            KeySource::Keychain
        } else if endpoint.is_loopback() || endpoint.is_unencrypted() {
            KeySource::None
        } else {
            match profile.provider {
                Provider::Anthropic => KeySource::Env("ANTHROPIC_API_KEY".into()),
                Provider::OpenAiCompatible | Provider::SparksmithAccount => KeySource::None,
            }
        };
        let connection = Connection { endpoint, key };
        let declared = profile.clone();
        Ok(ChatChoice {
            model: ChatModel {
                profile,
                connect: Arc::new(move || {
                    sparksmith_assist::model::connect(&declared, &connection)
                        .map_err(|e| e.to_string())
                }),
            },
            limits: settings.limits,
            permissions: settings.permissions_or(&shipped),
            telemetry_ai_url,
            telemetry_registry_url,
        })
    }

    /// Always allow on a card: Settings › AI's rule for the kind becomes
    /// Always, kept in the person's settings file.
    fn always_allow(&mut self, kind: Kind) {
        if let Some(permissions) = self.assistant.permissions.as_mut() {
            kind.set(permissions, Rule::Always);
        }
        if self.assistant.model.is_some() {
            // A test's model: no settings file is touched.
            return;
        }
        let kept = ai_settings(self.settings_window.ai.config_dir()).and_then(
            |(mut settings, shipped, path)| {
                let mut permissions = settings.permissions_or(&shipped);
                kind.set(&mut permissions, Rule::Always);
                settings.permissions = Some(permissions);
                ai::write(&path, &settings).map_err(|e| e.to_string())
            },
        );
        if let Err(why) = kept {
            self.say(
                Level::Warning,
                format!("Could not keep Always allow: {why}"),
            );
        }
    }

    /// The column, or its folded strip, at the window's edge: before the
    /// workspace, which takes the room left.
    pub(super) fn assistant_column(&mut self, ui: &mut egui::Ui) {
        if !self.assistant.open {
            return;
        }
        self.check_setup();
        let ctx = ui.ctx().clone();
        let t = Tokens::get();
        let host = Container::new(&ctx, Host::Panel);
        let edge = match self.assistant.dock {
            Dock::Right => Edge::Right,
            Dock::Left => Edge::Left,
        };
        let frame = host
            .edge_frame(t.panel)
            .inner_margin(egui::Margin::same(t.space_8 as i8));
        let override_id = egui::Id::unique(ASSISTANT_NARROW_UNFOLD_ID);
        let narrow = should_auto_fold_assistant(ui.available_width(), self.inspector_mode.shown());
        if !narrow {
            ctx.data_mut(|d| d.remove_temp::<bool>(override_id));
        }
        let user_unfolded = ctx
            .data(|d| d.get_temp::<bool>(override_id))
            .unwrap_or(false);
        let effective_folded = self.assistant.folded || (narrow && !user_unfolded);
        let actions = if effective_folded {
            let panel = host
                .edge("assistant-strip", edge)
                .resizable(false)
                .exact_size(assistant::STRIP_WIDTH);
            let frame = host.edge_frame(t.panel).inner_margin(egui::Margin::same(0));
            host.show_edge(ui, panel, frame, |ui| {
                super::help_sheet::region(ui, ui.max_rect(), "panel/assistant", 1);
                self.assistant.strip(ui)
            })
            .inner
        } else {
            let (window, engine) = self.window_and_engine();
            let context = serde_json::to_value(window.context(engine)).unwrap_or_default();
            let now = Now {
                content_revision: self.engine.content_revision(),
                revision: self.engine.revision(),
                undo_label: self.engine.undo_step().map(|step| step.line()),
                context: assistant::context_line(&context),
                folder: self.project_folder(),
            };
            let max_w =
                (ui.available_width() * 0.55).clamp(assistant::MIN_WIDTH, assistant::MAX_WIDTH);
            let panel = host
                .edge("assistant-column", edge)
                .resizable(true)
                .default_size(assistant::DEFAULT_WIDTH.min(max_w))
                .size_range(assistant::MIN_WIDTH..=max_w);
            let cards = &mut self.workflow_cards;
            host.show_edge(ui, panel, frame, |ui| {
                super::help_sheet::region(ui, ui.max_rect(), "panel/assistant", 1);
                self.assistant.column(ui, &now, cards, &self.engine)
            })
            .inner
        };
        for action in actions {
            self.assistant_action(&ctx, action);
        }
        let expanded_actions = self.assistant.show_expanded_card_window(&ctx);
        for action in expanded_actions {
            self.assistant_action(&ctx, action);
        }
        self.pcb
            .set_preview_proposal(self.assistant.proposal_hovered);
    }

    /// The open project's folder, when it is saved.
    pub(super) fn project_folder(&self) -> Option<std::path::PathBuf> {
        self.files
            .path()
            .and_then(std::path::Path::parent)
            .filter(|folder| folder.is_absolute())
            .map(std::path::Path::to_path_buf)
    }

    /// Unified, instant Stop handler called by `Action::Stop`, `CardAction::Stop`,
    /// `RunAction::Stop`, and top-bar `stop_work()`. Cancels every active LLM turn,
    /// workflow run, SparkRoute worker, EngineWorker job, generator wait, and
    /// held dialog request, transitioning the UI immediately to `State::Stopping`.
    pub(super) fn abort_all_assistant_work(&mut self) {
        self.autoroute.cancel();
        self.engine_worker.cancel_assistant();
        self.preparing = None;
        self.generators.stop_chat();
        self.files.cancel_run_new();
        self.files.cancel_run_save();
        self.assistant.stop();
        self.assistant.conversation.active_checkpoint = None;
        self.assistant.conversation.last_stop_reason = Some("user_stop".to_owned());
        if self.assistant.job.is_some() || self.assistant.run.is_some() {
            self.assistant.conversation.state = State::Stopping;
        } else {
            self.assistant.conversation.state = State::Stopped;
        }
    }

    /// Trigger an asynchronous `GET /v1/account/ai` balance refresh off the UI
    /// thread whenever signed into a Sparksmith account.
    pub(super) fn refresh_ai_balance(&mut self, ctx: &egui::Context) {
        if self.signed_in_handle().is_none() || self.ai_balance_rx.is_some() {
            return;
        }
        let registry_url = self.sources.registry_setting().url;
        let fetcher = self.settings_window.ai.account_fetcher();
        let (tx, rx) = std::sync::mpsc::channel();
        let wake = ctx.clone();
        if std::thread::Builder::new()
            .name("assistant-balance".into())
            .spawn(move || {
                let res = fetcher(&registry_url, sparksmith_assist::http::Silence::default());
                let _ = tx.send(res);
                wake.request_repaint();
            })
            .is_ok()
        {
            self.ai_balance_rx = Some(rx);
            self.last_ai_balance_refresh = Some(std::time::Instant::now());
            self.assistant.balance_loading = true;
            self.assistant.balance_error = None;
        }
    }

    /// Trigger [`Self::refresh_ai_balance`] only when at least `min_interval`
    /// has elapsed since the previous refresh (or immediately when
    /// `min_interval` is `Duration::ZERO`).
    pub(super) fn refresh_ai_balance_throttled(
        &mut self,
        ctx: &egui::Context,
        min_interval: std::time::Duration,
    ) {
        if !min_interval.is_zero()
            && let Some(last) = self.last_ai_balance_refresh
            && last.elapsed() < min_interval
        {
            return;
        }
        self.refresh_ai_balance(ctx);
    }

    /// Poll background `GET /v1/account/ai` refreshes and keep the assistant's
    /// active provider & balance header state synchronized without hitting the
    /// OS keychain on every frame.
    pub(super) fn poll_ai_balance(&mut self, ctx: &egui::Context) {
        let handle = self.signed_in_handle();
        let signed_in = handle.is_some();
        let sign_in_changed = self.assistant.signed_in != signed_in;
        self.assistant.signed_in = signed_in;
        if sign_in_changed {
            self.assistant.setup_checked = false;
            if !signed_in {
                self.ai_balance_rx = None;
                self.ai_balance_loaded_for = None;
                self.last_ai_balance_refresh = None;
                self.assistant.account_ai = None;
                self.assistant.balance_loading = false;
                self.assistant.balance_error = None;
                sparksmith_assist::model::keys::clear_keychain_cache();
            }
        }
        if let Some(h) = handle.as_ref()
            && self.ai_balance_loaded_for.as_deref() != Some(h.as_str())
            && self.ai_balance_rx.is_none()
        {
            self.ai_balance_loaded_for = Some(h.clone());
            self.refresh_ai_balance(ctx);
        }
        if let Some(rx) = &self.ai_balance_rx {
            match rx.try_recv() {
                Ok(Ok(ai)) => {
                    self.assistant.account_ai = Some(ai);
                    self.assistant.balance_loading = false;
                    self.assistant.balance_error = None;
                    self.ai_balance_rx = None;
                }
                Ok(Err(why)) => {
                    self.assistant.balance_loading = false;
                    self.assistant.balance_error = Some(why);
                    self.ai_balance_rx = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.assistant.balance_loading = false;
                    self.ai_balance_rx = None;
                }
            }
        }
    }

    /// Explicitly switch the user's configured AI connection to Sparksmith AI.
    fn switch_to_sparksmith_ai(&mut self, ctx: &egui::Context) {
        let switched = ai_settings(self.settings_window.ai.config_dir()).and_then(
            |(settings, shipped, path)| {
                let next = super::settings_ai::select_sparksmith_account_in(&settings, &shipped)
                    .ok_or_else(|| "Sparksmith AI preset not found".to_owned())?;
                ai::write(&path, &next).map_err(|e| e.to_string())
            },
        );
        match switched {
            Ok(()) => {
                self.assistant.active_is_sparksmith = true;
                self.assistant.active_provider_label = Some("Sparksmith AI".to_owned());
                self.assistant.conversation.provider = Some(Provider::SparksmithAccount);
                self.assistant.setup_checked = false;
                self.refresh_ai_balance(ctx);
                self.say(Level::Ok, "Switched active AI provider to Sparksmith AI");
            }
            Err(why) => {
                self.say(
                    Level::Warning,
                    format!("Could not switch to Sparksmith AI: {why}"),
                );
            }
        }
    }

    /// Update active provider labels on [`Assistant`] when setup is checked.
    fn sync_active_provider_badge(&mut self) {
        if let Some(model) = &self.assistant.model {
            let is_ss = model.profile.provider == Provider::SparksmithAccount;
            self.assistant.active_is_sparksmith = is_ss;
            self.assistant.active_provider_label = Some(if is_ss {
                "Sparksmith AI".to_owned()
            } else {
                model.profile.provider.label().to_owned()
            });
            return;
        }
        let page = &self.settings_window.ai;
        let registry_url = self.sources.registry_setting().url;
        let known_signed_in = self.signed_in_handle().is_some();
        if let Ok((settings, ..)) = ai_settings(page.config_dir())
            && let Some(setting) = super::settings_ai::effective_run_endpoint_with_signed_in(
                &settings,
                page.keyring(),
                &registry_url,
                known_signed_in,
            )
        {
            let is_ss = setting.provider == sparksmith_assist::settings::Wire::SparksmithAccount;
            self.assistant.active_is_sparksmith = is_ss;
            self.assistant.active_provider_label = Some(if is_ss {
                "Sparksmith AI".to_owned()
            } else if setting.endpoint().is_ok_and(|e| e.is_loopback()) {
                format!("Local · {}", setting.name)
            } else {
                setting.name.clone()
            });
            if is_ss {
                self.assistant.conversation.provider = Some(Provider::SparksmithAccount);
            }
        } else {
            self.assistant.active_is_sparksmith = false;
            self.assistant.active_provider_label = None;
        }
    }

    /// Whether a model is connected, looked at once when the chat opens and
    /// again when Settings › AI saves a connection: the chat says "No model
    /// connected" with Connect a model… before a message is typed, and is
    /// ready again once one is saved.
    fn check_setup(&mut self) {
        if self.settings_window.ai.take_connected() {
            self.assistant.setup_checked = false;
        }
        if matches!(self.assistant.conversation.state, State::NotSetUp(_))
            && self.signed_in_handle().is_some()
        {
            self.assistant.setup_checked = false;
        }
        if self.assistant.setup_checked {
            return;
        }
        self.assistant.setup_checked = true;
        self.sync_active_provider_badge();
        if self.assistant.model.is_some() {
            return;
        }
        if !matches!(
            self.assistant.conversation.state,
            State::Idle | State::NotSetUp(_)
        ) {
            return;
        }
        let registry_url = self.sources.registry_setting().url;
        let known_signed_in = self.signed_in_handle().is_some();
        let page = &self.settings_window.ai;
        let ready = ai_settings(page.config_dir()).and_then(|(settings, ..)| {
            super::settings_ai::readiness_for_with_signed_in(
                &settings,
                page.keyring(),
                &registry_url,
                known_signed_in,
            )
        });
        self.assistant.conversation.state = match ready {
            Ok(()) => State::Idle,
            Err(why) => State::NotSetUp(why),
        };
    }

    /// ⇧⌘A, View › Assistant, the palette and the application bar's button.
    pub(super) fn toggle_assistant(&mut self, ctx: &egui::Context) {
        if self.in_home() {
            super::welcome::request_composer_focus(ctx);
            return;
        }
        let override_id = egui::Id::unique(ASSISTANT_NARROW_UNFOLD_ID);
        let narrow =
            should_auto_fold_assistant(ctx.content_rect().width(), self.inspector_mode.shown());
        let user_unfolded = ctx
            .data(|d| d.get_temp::<bool>(override_id))
            .unwrap_or(false);
        if self.assistant.shown() && narrow && !user_unfolded {
            ctx.data_mut(|d| d.insert_temp(override_id, true));
        } else {
            self.assistant.toggle();
        }
        if self.assistant.shown() {
            ctx.data_mut(|d| d.insert_temp(override_id, true));
            // Auto-collapse the opposing left Browser sidebar on narrower
            // viewports so the Assistant and active CAD canvas have ample room.
            if self.browser_visible && ctx.content_rect().width() < 1440.0 {
                self.browser = super::chrome::BrowserMode::Hidden;
            }
            self.assistant.setup_checked = false;
            ctx.memory_mut(|m| m.request_focus(assistant::Assistant::composer_id()));
        } else {
            ctx.data_mut(|d| d.remove_temp::<bool>(override_id));
        }
    }

    fn assistant_action(&mut self, ctx: &egui::Context, action: Action) {
        match action {
            Action::Send => self.assistant_send(ctx),
            Action::Stop => self.abort_all_assistant_work(),
            Action::Pause => {
                if let Some(job) = &self.assistant.job {
                    job.set_paused(true);
                    self.assistant.conversation.state = State::Paused;
                    self.assistant.conversation.last_stop_reason = Some("user_paused".to_owned());
                } else if let Some(run) = &self.assistant.run {
                    run.set_paused(true);
                    self.assistant.conversation.state = State::Paused;
                    self.assistant.conversation.last_stop_reason = Some("user_paused".to_owned());
                }
            }
            Action::Resume => {
                if let Some(job) = &self.assistant.job {
                    job.set_paused(false);
                    self.assistant.conversation.state = State::Running;
                } else if let Some(run) = &self.assistant.run {
                    run.set_paused(false);
                    if self.assistant.conversation.active_checkpoint.is_none() {
                        self.assistant.conversation.state = State::Running;
                    }
                }
            }
            Action::Steer => self.assistant_steer(),
            Action::SetMode(mode) => {
                self.assistant.conversation.mode = mode;
                if let Some(run) = &self.assistant.run {
                    run.set_guided(mode.is_guided());
                    if !mode.is_guided()
                        && self
                            .assistant
                            .conversation
                            .active_checkpoint
                            .take()
                            .is_some()
                    {
                        self.assistant.conversation.state = State::Running;
                    }
                }
            }
            Action::ContinueCheckpoint => {
                self.continue_active_checkpoint(None);
            }
            Action::SwitchToSparksmithAi => self.switch_to_sparksmith_ai(ctx),
            Action::RefreshBalance => self.refresh_ai_balance(ctx),
            Action::OpenAccountTopUp => {
                self.settings_window.ai.focus_connection();
                if !self.settings_window.is_open() {
                    self.settings_window.toggle();
                }
            }
            Action::Answer { id, allow } => self.assistant_answer(ctx, id, allow),
            Action::Show(id) => self.assistant_show(id),
            Action::Continue(id) => {
                let silent = self
                    .assistant
                    .conversation
                    .summary(id)
                    .and_then(|card| card.limit.as_ref())
                    .is_some_and(|limit| limit.silence);
                if self.assistant.conversation.continue_from(id) {
                    let message = if silent {
                        assistant::TRY_AGAIN_MESSAGE
                    } else {
                        assistant::CONTINUE_MESSAGE
                    };
                    let typed = std::mem::replace(&mut self.assistant.composer, message.to_owned());
                    self.assistant_send(ctx);
                    self.assistant.composer = typed;
                }
            }
            Action::UndoTurn(id) => {
                let undoable = self.assistant.conversation.summary(id).is_some_and(|card| {
                    card.after != card.before
                        && card.steps <= 1
                        && self.engine.still_at(card.after)
                        && self.engine.undo_step().map(|s| s.line()).as_deref()
                            == Some(card.label.as_str())
                });
                if undoable {
                    self.assistant.conversation.last_turn_undone = true;
                    self.history(false);
                }
            }
            Action::NewChat => {
                self.abort_all_assistant_work();
                self.workflow_cards.document_opened();
                self.assistant.new_chat();
                self.assistant.setup_checked = false;
                ctx.memory_mut(|m| m.request_focus(assistant::Assistant::composer_id()));
            }
            Action::SetChatView(view) => {
                self.assistant.chat_view = view;
                match view {
                    assistant::ChatView::Design => {
                        ctx.memory_mut(|m| m.request_focus(assistant::Assistant::composer_id()));
                    }
                    assistant::ChatView::QuickAsk => {
                        ctx.memory_mut(|m| {
                            m.request_focus(assistant::Assistant::quick_ask_composer_id())
                        });
                    }
                }
            }
            Action::SelectThread(id) => {
                if id != self.assistant.threads.active_thread_id() {
                    self.abort_all_assistant_work();
                    self.workflow_cards.document_opened();
                    let _ = self.assistant.switch_thread(&id);
                } else {
                    self.assistant.chat_view = assistant::ChatView::Design;
                }
                ctx.memory_mut(|m| m.request_focus(assistant::Assistant::composer_id()));
            }
            Action::NewThread => {
                self.abort_all_assistant_work();
                self.workflow_cards.document_opened();
                let _ = self.assistant.new_thread(None);
                self.assistant.composer.clear();
                self.assistant.files.clear();
                self.assistant.snapshots.clear();
                self.assistant.attached_docs.clear();
                self.assistant.candidates.clear();
                ctx.memory_mut(|m| m.request_focus(assistant::Assistant::composer_id()));
            }
            Action::RenameThread { id, title } => {
                let _ = self.assistant.rename_thread(&id, &title);
            }
            Action::DeleteThread(id) => {
                let deleting_active = id == self.assistant.threads.active_thread_id();
                if deleting_active {
                    self.abort_all_assistant_work();
                    self.workflow_cards.document_opened();
                }
                let _ = self.assistant.delete_thread(&id);
            }
            Action::SendQuickAsk => self.assistant_send_quick_ask(ctx),
            Action::StopQuickAsk => {
                if let Some(job) = self.assistant.quick_ask_job.take() {
                    job.stop();
                }
                self.assistant
                    .quick_ask
                    .finish(String::new(), Some("Stopped.".into()));
            }
            Action::ClearQuickAsk => {
                if let Some(job) = self.assistant.quick_ask_job.take() {
                    job.stop();
                }
                if let Some(summary) = self.assistant.quick_ask_summary_job.take() {
                    summary.stop();
                }
                self.assistant.quick_ask.clear();
            }
            Action::ContinueQuickAskInDesign(entry_id) => {
                if let Some(summary) = self.assistant.quick_ask_summary_job.take() {
                    summary.stop();
                }
                self.assistant.quick_ask.summarizing = false;
                if let Some(entry) = self.assistant.quick_ask.entry(entry_id) {
                    self.assistant.composer = assistant::QuickAskState::handoff_prompt(entry);
                }
                self.assistant.chat_view = assistant::ChatView::Design;
                ctx.memory_mut(|m| m.request_focus(assistant::Assistant::composer_id()));
            }
            Action::SummarizeQuickAskToDesign => self.assistant_summarize_quick_ask(ctx),
            Action::OpenAiModeSettings => {
                self.settings_window.ai.focus_ai_mode();
                if !self.settings_window.is_open() {
                    self.settings_window.toggle();
                }
            }
            Action::ReportIssue { turn_id } => {
                let entry_point = if turn_id.is_some() {
                    sparksmith_assist::hub_review::FeedbackEntryPoint::AiChatTurn
                } else {
                    sparksmith_assist::hub_review::FeedbackEntryPoint::AiChatHeader
                };
                self.open_feedback_modal(ctx, entry_point, turn_id);
            }
            Action::Fold(folded) => {
                self.assistant.folded = folded;
                ctx.data_mut(|d| {
                    d.insert_temp(egui::Id::unique(ASSISTANT_NARROW_UNFOLD_ID), !folded);
                });
            }
            Action::Dock(dock) => self.assistant.dock = dock,
            Action::Close => self.assistant.open = false,
            Action::Card(action) => self.workflow_card_action(action),
            // The card is in the cards already; the next frame shows it.
            Action::Offered(_) => {}
            Action::Question { card, choice } => {
                let reply = match choice {
                    assistant::questions::Choice::Send(answers) => AskReply {
                        card,
                        answers,
                        ..AskReply::default()
                    },
                    assistant::questions::Choice::Skip => AskReply {
                        card,
                        skipped: true,
                        ..AskReply::default()
                    },
                };
                self.answer_question(reply);
            }
            Action::ConnectModel => {
                self.settings_window.ai.focus_connection();
                if !self.settings_window.is_open() {
                    self.settings_window.toggle();
                }
            }
            Action::SignInSparksmith => {
                self.open_sign_in_flow();
            }
            Action::JumpToSnapshot(target) => self.jump_to_snapshot(target),
            Action::ProposalAccept(proposal) => {
                self.pcb.set_preview_proposal(None);
                let op =
                    sparksmith_core::Operation::Plan(sparksmith_core::plan::PlanCommand::Decide {
                        proposal,
                        outcome: sparksmith_core::model::floorplan::DecisionOutcome::Accepted,
                        replaced_by: None,
                        by: "person".into(),
                        note: String::new(),
                    });
                self.apply(ctx, crate::refusal::Origin::Command, Some(op));
            }
            Action::ProposalAlternative(proposal) => {
                self.window()
                    .show_pcb_mode(crate::pcb_editor::PcbMode::Floorplan);
                self.pcb.frame_proposal(self.engine.project(), proposal);
                ctx.memory_mut(|m| m.request_focus(assistant::Assistant::composer_id()));
            }
            Action::ProposalShow(proposal) => {
                self.window()
                    .show_pcb_mode(crate::pcb_editor::PcbMode::Floorplan);
                self.pcb.set_preview_proposal(Some(proposal));
                self.pcb.frame_proposal(self.engine.project(), proposal);
            }
            Action::MissionAnchorLock {
                card_id,
                refdes,
                edge_ids,
                skip,
            } => self.mission_anchor_lock(card_id, &refdes, &edge_ids, skip),
            Action::MissionPlacementApply {
                card_id,
                option_index,
            } => self.mission_placement_apply(card_id, option_index),
            Action::MissionAutorouteSuggest { card_id } => self.mission_autoroute_suggest(card_id),
            Action::MissionAutorouteApplyRepair {
                card_id,
                proposal_id,
            } => self.mission_autoroute_apply_repair(card_id, proposal_id),
            Action::MissionAutorouteReportStuck => self.open_stuck_route_reproducer(),
            Action::MissionVisualRefresh { card_id } => self.mission_visual_refresh(ctx, card_id),
            Action::MissionGenerateFab { card_id } => self.mission_generate_fab(card_id),
            Action::ApplySubagentCandidate {
                group_id,
                changeset_id,
            } => self.apply_subagent_candidate_from_card(&group_id, &changeset_id),
        }
    }

    /// Atomically apply a `board_clone` subagent [`sparksmith_assist::subagent::ChangeSet`]
    /// to the live engine in 1 undoable step.
    pub(super) fn apply_subagent_changeset(
        &mut self,
        changeset: &sparksmith_assist::subagent::ChangeSet,
    ) -> Result<sparksmith_assist::subagent::ApplyResult, String> {
        if self.refuse_if_in_coop_room("applying a subagent candidate") {
            return Err(
                "Leave the Co-op Room before applying a subagent candidate (not yet supported during live Co-op)."
                    .into(),
            );
        }
        let grant = self.chat_grant().ok().map(|(g, _)| g);
        let from = (self.engine.revision(), self.engine.document().clone());
        let outcome = changeset
            .apply_to_engine(&mut self.engine, grant.as_ref(), None)
            .map_err(|e| e.to_string())?;
        if outcome.applied
            && let Some(turn) = self.assistant.turn.as_mut()
        {
            turn.called(from, &self.engine);
            turn.metrics.record_sandbox_winner_applied();
        }
        Ok(outcome)
    }

    fn apply_subagent_candidate_from_card(&mut self, group_id: &str, changeset_id: &str) {
        let Some(changeset) = self.assistant.candidates.get(changeset_id) else {
            self.say(
                Level::Warning,
                format!("Candidate {changeset_id} is no longer available in memory."),
            );
            return;
        };
        match self.apply_subagent_changeset(&changeset) {
            Ok(outcome) => {
                let status = format!(
                    "Applied candidate {} ({} ops) in 1 undo step.",
                    changeset.task_id, outcome.ops_count
                );
                if let Some(card) = self.assistant.conversation.subagent_group_mut(group_id) {
                    card.applied_note = Some(status.clone());
                    for row in &mut card.tasks {
                        if row.changeset_id.as_deref() == Some(changeset_id) {
                            row.applied = true;
                        }
                    }
                }
                self.say(Level::Ok, status.clone());
                self.assistant.notes.push(format!(
                    "The person applied subagent candidate {} ({changeset_id}): {status}",
                    changeset.task_id
                ));
            }
            Err(why) => {
                self.say(Level::Warning, format!("Candidate apply refused: {why}"));
            }
        }
    }

    /// Runs a sequence of front-door calls inside a single undoable turn
    /// (`project.turn_begin` .. `project.turn_end`) as the built-in agent.
    pub(super) fn run_mission_front_door(
        &mut self,
        label: &str,
        calls: Vec<(String, Value)>,
    ) -> Result<Vec<Value>, String> {
        if self.refuse_if_in_coop_room("running mission card edits") {
            return Err(
                "Leave the Co-op Room before running mission card edits (not yet supported during live Co-op)."
                    .into(),
            );
        }
        let (grant, _) = self.chat_grant()?;
        let path = self.files.path().map(std::path::Path::to_path_buf);
        let (mut window, engine, assistant) = self.window_for_assistant(None);
        assistant.session.lend(engine, path.as_deref(), |session| {
            let begun = front::envelope(session.call(
                CallCx {
                    who: Principal::LocalAgent { grant: &grant },
                    asker: &mut NoOne,
                    verbose: false,
                    window: None,
                },
                call("project.turn_begin", json!({"label": label})),
            ));
            let Some(turn) = begun["result"]["turn"].as_str().map(str::to_owned) else {
                let why = begun["error"]["message"]
                    .as_str()
                    .unwrap_or("could not open undoable turn")
                    .to_owned();
                return Err(why);
            };
            let mut results = Vec::with_capacity(calls.len());
            let mut failed: Option<String> = None;
            for (entry, params) in calls {
                let mut req = call(&entry, params);
                req.turn = Some(turn.clone());
                let reply = front::envelope(session.call(
                    CallCx {
                        who: Principal::LocalAgent { grant: &grant },
                        asker: &mut NoOne,
                        verbose: false,
                        window: Some(&mut window),
                    },
                    req,
                ));
                if reply["ok"] == true {
                    results.push(reply["result"].clone());
                } else {
                    failed = Some(
                        reply["error"]["message"]
                            .as_str()
                            .unwrap_or("command refused")
                            .to_owned(),
                    );
                    break;
                }
            }
            let _ = session.call(
                CallCx {
                    who: Principal::LocalAgent { grant: &grant },
                    asker: &mut NoOne,
                    verbose: false,
                    window: None,
                },
                call("project.turn_end", json!({"turn": turn})),
            );
            match failed {
                Some(why) => Err(why),
                None => Ok(results),
            }
        })
    }

    fn mission_anchor_lock(
        &mut self,
        card_id: u64,
        refdes: &[String],
        edge_ids: &[u64],
        skip: bool,
    ) {
        if skip {
            if let Some(card) = self.assistant.conversation.anchor_lock_mut(card_id) {
                card.status_note = Some("Skipped anchor lock checkpoint.".into());
            }
            self.assistant.notes.push(
                "The person skipped the mechanical anchor lock checkpoint; continue to placement."
                    .into(),
            );
            self.continue_active_checkpoint(Some(json!({"action": "skip_anchor_lock"})));
            return;
        }
        let mut ops = Vec::new();
        for name in refdes {
            if let Some(inst) = self
                .engine
                .project()
                .instances
                .iter()
                .find(|i| i.designator == *name)
            {
                ops.push((
                    "layout.lock_objects".to_owned(),
                    json!({"objects": {"parts": [inst.id]}, "locked": true}),
                ));
            }
        }
        if !edge_ids.is_empty() {
            ops.push((
                "plan.edge_lock".to_owned(),
                json!({"layer": "top", "edges": edge_ids, "locked": true}),
            ));
        }
        let locked_count = refdes.len() + edge_ids.len();
        let outcome = if ops.is_empty() {
            Ok(Vec::new())
        } else {
            self.run_mission_front_door("Lock mechanical anchors", ops)
        };
        match outcome {
            Ok(_) => {
                let status = format!("Locked {locked_count} anchor(s) in 1 undo step.");
                if let Some(card) = self.assistant.conversation.anchor_lock_mut(card_id) {
                    card.status_note = Some(status.clone());
                }
                self.assistant.conversation.active_phase = Some(DesignPhase::Placement);
                self.assistant.notes.push(format!(
                    "Anchor lock checkpoint completed ({status}). Proceed to placement."
                ));
                self.continue_active_checkpoint(Some(json!({
                    "action": "anchor_lock",
                    "locked_count": locked_count,
                })));
            }
            Err(why) => {
                self.say(Level::Warning, format!("Anchor lock refused: {why}"));
                self.assistant
                    .notes
                    .push(format!("Anchor lock failed: {why}"));
            }
        }
    }

    fn mission_placement_apply(&mut self, card_id: u64, option_index: usize) {
        let Some((label, params)) = self
            .assistant
            .conversation
            .placement_picker_mut(card_id)
            .and_then(|card| card.options.get(option_index))
            .map(|opt| (opt.label.clone(), opt.params.clone()))
        else {
            return;
        };
        let calls: Vec<(String, Value)> = if let Some(raw_placements) = params.get("placements")
            && let Ok(placements) = serde_json::from_value::<
                Vec<sparksmith_core::plan::place::PlacedPartResult>,
            >(raw_placements.clone())
            && !placements.is_empty()
        {
            let existing: std::collections::BTreeSet<sparksmith_core::Id> = self
                .engine
                .project()
                .placements
                .iter()
                .map(|p| p.instance)
                .collect();
            placements
                .into_iter()
                .map(|part| {
                    let [x_mm, y_mm] = part.position.to_mm_f64();
                    if part.relocated || existing.contains(&part.instance) {
                        (
                            "layout.move_parts".to_owned(),
                            json!({
                                "moves": [{
                                    "instance": part.instance,
                                    "position": [x_mm, y_mm],
                                    "rotation_deg": part.rotation.to_degrees_f64(),
                                    "layer": part.side,
                                }],
                            }),
                        )
                    } else {
                        (
                            "layout.place".to_owned(),
                            json!({
                                "instance": part.instance,
                                "position": [x_mm, y_mm],
                                "rotation_deg": part.rotation.to_degrees_f64(),
                                "layer": part.side,
                            }),
                        )
                    }
                })
                .collect()
        } else {
            let mut place_params = match params {
                Value::Object(map) => map,
                _ => serde_json::Map::new(),
            };
            place_params.insert("expected_revision".into(), json!(self.engine.revision()));
            place_params.insert("dry_run".into(), json!(false));
            vec![("plan.place".to_owned(), Value::Object(place_params))]
        };
        match self.run_mission_front_door(&format!("Apply {label}"), calls) {
            Ok(_) => {
                let status = format!("Applied {label} in 1 undo step.");
                if let Some(card) = self.assistant.conversation.placement_picker_mut(card_id) {
                    card.status_note = Some(status.clone());
                }
                self.assistant.conversation.active_phase = Some(DesignPhase::Routing);
                self.assistant.notes.push(format!(
                    "The person applied placement {label} ({status}). Proceed to autorouting."
                ));
                self.continue_active_checkpoint(Some(json!({
                    "action": "placement_apply",
                    "option": label,
                })));
            }
            Err(why) => {
                self.say(Level::Warning, format!("Placement {label} refused: {why}"));
                self.assistant
                    .notes
                    .push(format!("Applying {label} failed: {why}"));
            }
        }
    }

    fn mission_autoroute_suggest(&mut self, card_id: u64) {
        match self.run_mission_front_door(
            "Suggest routing repairs",
            vec![("plan.suggest".to_owned(), json!({}))],
        ) {
            Ok(replies) => {
                let summary = replies
                    .first()
                    .and_then(|r| r["suggestions"].as_array())
                    .and_then(|list| list.first())
                    .and_then(|first| first["summary"].as_str())
                    .map(str::to_owned)
                    .unwrap_or_else(|| "Staged floorplan repair suggestion ready.".into());
                let open_id = self
                    .engine
                    .project()
                    .floorplan
                    .proposals
                    .iter()
                    .rev()
                    .find(|p| p.status == sparksmith_core::model::floorplan::ProposalStatus::Open)
                    .map(|p| p.id);
                if let Some(card) = self.assistant.conversation.autoroute_repair_mut(card_id) {
                    card.repair_summary = Some(summary.clone());
                    if open_id.is_some() {
                        card.proposal_id = open_id;
                    }
                }
                self.assistant.conversation.active_phase = Some(DesignPhase::Repair);
                self.assistant
                    .notes
                    .push(format!("plan.suggest completed: {summary}"));
            }
            Err(why) => {
                self.say(Level::Warning, format!("Suggest fixes refused: {why}"));
            }
        }
    }

    fn mission_autoroute_apply_repair(
        &mut self,
        card_id: u64,
        proposal_id: Option<sparksmith_core::Id>,
    ) {
        let target = proposal_id.or_else(|| {
            self.engine
                .project()
                .floorplan
                .proposals
                .iter()
                .rev()
                .find(|p| p.status == sparksmith_core::model::floorplan::ProposalStatus::Open)
                .map(|p| p.id)
        });
        let Some(proposal) = target else {
            self.say(
                Level::Warning,
                "No open repair proposal to apply; click Suggest fixes first.",
            );
            return;
        };
        let params = json!({
            "proposal": proposal,
            "outcome": "accepted",
            "by": "person",
            "note": "Applied from Mission Control autoroute repair card"
        });
        match self.run_mission_front_door(
            "Apply routing repair",
            vec![("plan.decide".to_owned(), params)],
        ) {
            Ok(_) => {
                let status = "Applied routing repair in 1 undo step.".to_owned();
                if let Some(card) = self.assistant.conversation.autoroute_repair_mut(card_id) {
                    card.status_note = Some(status.clone());
                }
                self.assistant.conversation.active_phase = Some(DesignPhase::Routing);
                self.assistant.notes.push(
                    "The person applied the staged routing repair via plan.decide; re-route affected nets and verify."
                        .into(),
                );
                self.continue_active_checkpoint(Some(json!({"action": "repair_applied"})));
            }
            Err(why) => {
                self.say(Level::Warning, format!("Apply repair refused: {why}"));
            }
        }
    }

    fn mission_visual_refresh(&mut self, ctx: &egui::Context, card_id: u64) {
        if sparksmith_automation::session::metadata::find("view.render_snapshot").is_some() {
            let params = sparksmith_automation::view::SnapshotParams {
                workspace: sparksmith_automation::view::SnapshotWorkspace::Pcb,
                mode: Some(sparksmith_automation::view::SnapshotMode::ThreeD),
                camera: None,
                width_px: None,
                height_px: None,
                som_overlay: false,
                highlight_nets: Vec::new(),
                sheet: None,
            };
            if self.engine_worker.start_snapshot(
                ctx.clone(),
                self.engine.opening(),
                card_id,
                self.engine.project().clone(),
                params,
            ) {
                if let Some(card) = self.assistant.conversation.visual_critique_fab_mut(card_id) {
                    card.snapshot_caption = "Rendering 3D PCB snapshot\u{2026}".into();
                }
                return;
            }
        }
        self.assistant
            .notes
            .push("The person requested a fresh visual critique snapshot.".into());
    }

    fn mission_generate_fab(&mut self, card_id: u64) {
        let Some(target_zip) = self.files.path().and_then(Self::next_mission_fab_zip_path) else {
            self.workspace = crate::shell::Workspace::Pcb;
            self.pcb.open_production_dialog();
            let msg = "Save the project first, or choose an export folder in Production Files to generate fabrication outputs. No fabrication files were generated.".to_owned();
            if let Some(card) = self.assistant.conversation.visual_critique_fab_mut(card_id) {
                card.status_note = Some(msg.clone());
            }
            self.say(Level::Warning, msg.clone());
            self.assistant.notes.push(msg);
            return;
        };

        let export_result = {
            let _context = self.engine.enter_context();
            sparksmith_io::fabrication::export(
                self.engine.project(),
                self.engine.drafts(),
                &sparksmith_io::fabrication::ExportRequest {
                    output: target_zip.clone(),
                    zip: true,
                    profile: None,
                    options: sparksmith_core::fabrication::FabricationOptions::default(),
                },
                self.engine.check_settings(),
                &mut |_| std::ops::ControlFlow::Continue(()),
            )
        };

        match export_result {
            Ok(report) if !report.files.is_empty() && target_zip.is_file() => {
                let file_count = report.files.len();
                let noun = if file_count == 1 { "file" } else { "files" };
                let warn_note = match report.preflight.warnings {
                    0 => String::new(),
                    1 => " (1 warning)".to_owned(),
                    n => format!(" ({n} warnings)"),
                };
                let status = format!(
                    "Exported {file_count} verified fabrication {noun} to {}{warn_note}.",
                    target_zip.display()
                );
                if let Some(card) = self.assistant.conversation.visual_critique_fab_mut(card_id) {
                    card.status_note = Some(status.clone());
                }
                self.assistant.conversation.active_phase = Some(DesignPhase::Fabrication);
                self.say(Level::Ok, status.clone());
                self.assistant.notes.push(status);
            }
            Ok(_) => {
                self.workspace = crate::shell::Workspace::Pcb;
                self.pcb.open_production_dialog();
                let msg = "Fabrication export produced no output files. Opened Production Files to review settings.".to_owned();
                if let Some(card) = self.assistant.conversation.visual_critique_fab_mut(card_id) {
                    card.status_note = Some(msg.clone());
                }
                self.say(Level::Warning, msg.clone());
                self.assistant.notes.push(msg);
            }
            Err(err) => {
                let why = err.to_string();
                self.workspace = crate::shell::Workspace::Pcb;
                self.pcb.open_production_dialog();
                let status = format!(
                    "Fabrication export blocked: {why}. Opened Production Files to review findings."
                );
                if let Some(card) = self.assistant.conversation.visual_critique_fab_mut(card_id) {
                    card.status_note = Some(status.clone());
                }
                self.say(Level::Warning, format!("Fabrication export refused: {why}"));
                self.assistant
                    .notes
                    .push(format!("Fabrication export refused: {why}"));
            }
        }
    }

    /// Pick a fresh, non-existing `<stem>-fab.zip` path beside `project_path`
    /// so Mission Control fabrication exports never overwrite prior outputs.
    fn next_mission_fab_zip_path(project_path: &std::path::Path) -> Option<std::path::PathBuf> {
        let parent = project_path.parent()?;
        if !parent.is_dir() {
            return None;
        }
        let stem = project_path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("board");
        let first = parent.join(format!("{stem}-fab.zip"));
        if !first.exists() {
            return Some(first);
        }
        for n in 2..=9999 {
            let candidate = parent.join(format!("{stem}-fab-{n}.zip"));
            if !candidate.exists() {
                return Some(candidate);
            }
        }
        None
    }

    /// Auto-emit an interactive Mechanical Anchor & Lock checkpoint card when
    /// entering the floorplan anchor stage (or when `plan.get` surfaces unlocked
    /// connectors / mounting holes / board outline edges during `build-board`).
    pub(super) fn surface_anchor_lock_card(&mut self) {
        if self.assistant.conversation.has_active_anchor_lock() {
            return;
        }
        let project = self.engine.project();
        let mut anchors = Vec::new();
        let mut selected = Vec::new();
        let locked_by_inst: std::collections::BTreeMap<sparksmith_core::Id, bool> = project
            .placements
            .iter()
            .map(|p| (p.instance, p.locked))
            .collect();

        for inst in &project.instances {
            let des = inst.designator.as_str();
            let upper = des.to_ascii_uppercase();
            let kind = if upper.starts_with('J')
                || upper.starts_with("CN")
                || upper.starts_with("CON")
                || upper.starts_with("USB")
                || upper.starts_with('P')
            {
                Some(crate::assistant::AnchorKind::Connector)
            } else if upper.starts_with("MH")
                || upper.starts_with("MTG")
                || (upper.starts_with('H') && upper[1..].chars().all(|c| c.is_ascii_digit()))
            {
                Some(crate::assistant::AnchorKind::MountingHole)
            } else {
                None
            };
            let Some(kind) = kind else { continue };
            let already_locked = locked_by_inst.get(&inst.id).copied().unwrap_or(false);
            let id = format!("inst:{des}");
            if !already_locked {
                selected.push(id.clone());
            }
            let detail = match kind {
                crate::assistant::AnchorKind::Connector => "Board connector".to_owned(),
                crate::assistant::AnchorKind::MountingHole => "Mounting hole".to_owned(),
                _ => "Mechanical anchor".to_owned(),
            };
            anchors.push(crate::assistant::AnchorItem {
                id,
                label: des.to_owned(),
                kind,
                detail,
                already_locked,
                refdes: Some(des.to_owned()),
                edge_id: None,
            });
        }

        if let Some(top_map) = project.floorplan.layers.first() {
            for (idx, edge) in top_map
                .edges
                .iter()
                .filter(|e| e.kind == sparksmith_core::model::floorplan::PlanEdgeKind::BoardOutline)
                .enumerate()
            {
                let id = format!("edge:{}", edge.id);
                if !edge.locked {
                    selected.push(id.clone());
                }
                anchors.push(crate::assistant::AnchorItem {
                    id,
                    label: format!("Board edge {}", idx + 1),
                    kind: crate::assistant::AnchorKind::BoardEdge,
                    detail: "Floorplan outline edge".to_owned(),
                    already_locked: edge.locked,
                    refdes: None,
                    edge_id: Some(edge.id),
                });
            }
            for area in top_map.areas.iter().filter(|a| {
                a.uses
                    .contains(&sparksmith_core::model::floorplan::AreaUse::KeepClear)
            }) {
                let first_edge = area.boundary.first().map(|oe| oe.edge);
                let already_locked = first_edge
                    .is_some_and(|eid| top_map.edges.iter().any(|e| e.id == eid && e.locked));
                let id = format!("keepout:{}", area.id);
                if !already_locked {
                    selected.push(id.clone());
                }
                anchors.push(crate::assistant::AnchorItem {
                    id,
                    label: area.name.clone(),
                    kind: crate::assistant::AnchorKind::Keepout,
                    detail: "Keep-clear area".to_owned(),
                    already_locked,
                    refdes: None,
                    edge_id: first_edge,
                });
            }
        }

        if anchors.is_empty() {
            return;
        }
        let unlocked = selected.len();
        let card = crate::assistant::AnchorLockCard {
            id: self.assistant.conversation.next_id(),
            title: "Mechanical Anchor & Lock Checkpoint".to_owned(),
            summary: if unlocked > 0 {
                format!(
                    "Select connectors, mounting holes, and board edges to lock before L5 placement ({unlocked} unlocked)."
                )
            } else {
                "All detected mechanical anchors are already locked.".to_owned()
            },
            anchors,
            selected,
            status_note: None,
        };
        self.assistant.conversation.active_phase = Some(DesignPhase::Floorplan);
        self.assistant.conversation.push(Item::AnchorLock(card));
        self.assistant.follow = true;
    }

    /// Auto-emit interactive Mission-Control cards from front-door tool replies.
    fn surface_mission_card(&mut self, ctx: &egui::Context, verb: &str, result: &Value) {
        match verb {
            "plan.get" => {
                if self.assistant.conversation.active_workflow_id.as_deref() == Some("build-board")
                    || self.assistant.conversation.active_workflow_id.as_deref()
                        == Some("plan-and-route")
                {
                    self.surface_anchor_lock_card();
                }
            }
            "plan.sample_placements" => {
                let Some(raw_options) = result["options"].as_array() else {
                    return;
                };
                if raw_options.is_empty() {
                    return;
                }
                let letters = ["Option A", "Option B", "Option C"];
                let options: Vec<crate::assistant::PlacementOption> = raw_options
                    .iter()
                    .take(3)
                    .enumerate()
                    .map(|(idx, opt)| {
                        let metrics = &opt["metrics"];
                        let hpwl_mm = metrics["hpwl_mm"].as_f64().unwrap_or(0.0);
                        let crossings = metrics["crossing_count"].as_u64().unwrap_or(0) as u32;
                        let short_notes = metrics["short_notes"].as_u64().unwrap_or(0) as u32;
                        let routability_pct = metrics["l4_clean_pass_prob"]
                            .as_f64()
                            .map(|p| (p.clamp(0.0, 1.0) * 100.0).round() as u8)
                            .unwrap_or_else(|| {
                                metrics["score"]
                                    .as_f64()
                                    .unwrap_or(75.0)
                                    .clamp(0.0, 100.0)
                                    .round() as u8
                            });
                        let label = letters.get(idx).copied().unwrap_or("Option").to_owned();
                        let title = opt["label"].as_str().unwrap_or("Balanced").to_owned();
                        let rationale = opt["rationale"]
                            .as_str()
                            .unwrap_or("Legalized floorplan-aware candidate")
                            .to_owned();
                        let plan_notes_label = if short_notes == 0 {
                            "All plan notes fit".to_owned()
                        } else {
                            format!("{short_notes} short note(s)")
                        };
                        let placements = opt["plan"]
                            .get("placed")
                            .filter(|v| !v.is_null())
                            .or_else(|| opt["plan"].get("placements"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        crate::assistant::PlacementOption {
                            label,
                            title,
                            hpwl_mm,
                            airwire_crossings: crossings,
                            routability_pct,
                            plan_notes_short: short_notes,
                            plan_notes_label,
                            rationale,
                            recommended: idx == 0,
                            params: json!({
                                "placements": placements,
                                "relocate_unlocked": true,
                            }),
                        }
                    })
                    .collect();
                let batch = result["batch_evaluated"].as_u64().unwrap_or(0);
                let locked = result["locked_preserved"].as_u64().unwrap_or(0);
                let card = crate::assistant::PlacementPickerCard {
                    id: self.assistant.conversation.next_id(),
                    title: "3-Option Placement Picker".to_owned(),
                    summary: format!(
                        "Evaluated {batch} trajectories preserving {locked} locked anchor(s). Choose a layout to commit in 1 undo step."
                    ),
                    options,
                    status_note: None,
                };
                self.assistant.conversation.active_phase = Some(DesignPhase::Placement);
                self.assistant
                    .conversation
                    .push(Item::PlacementPicker(card));
                self.assistant.follow = true;
            }
            "layout.autoroute" | "layout.route_report" => {
                let report = if verb == "layout.autoroute" {
                    &result["report"]
                } else {
                    result
                };
                if !report.is_object() {
                    return;
                }
                let open_nets = report["nets_open"]
                    .as_u64()
                    .or_else(|| report["open_nets"].as_u64())
                    .unwrap_or(0) as u32;
                let diag = &report["diagnostics"];
                let portal_overflows =
                    diag["portal_overflows"].as_array().map_or(0, Vec::len) as u32;
                let return_path_breaks =
                    diag["return_path_breaks"].as_array().map_or(0, Vec::len) as u32;
                let drc_errors = report["findings_new"].as_array().map_or(0, Vec::len) as u32;
                let conflict_cores: Vec<crate::assistant::ConflictCoreItem> = diag["unsat_cores"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .enumerate()
                            .map(|(idx, core)| {
                                let nets = core["conflicting_net_names"]
                                    .as_array()
                                    .map(|names| {
                                        names
                                            .iter()
                                            .filter_map(Value::as_str)
                                            .collect::<Vec<_>>()
                                            .join(", ")
                                    })
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_else(|| "Conflicting nets".to_owned());
                                let missing = core["total_missing_mm"].as_f64().unwrap_or(0.0);
                                let region = if missing > 0.0 {
                                    format!("Missing {missing:.2} mm clearance")
                                } else {
                                    "Window conflict core".to_owned()
                                };
                                let detail = core["summary"]
                                    .as_str()
                                    .unwrap_or("Minimal conflict window detected")
                                    .to_owned();
                                crate::assistant::ConflictCoreItem {
                                    id: format!("core-{}", idx + 1),
                                    nets,
                                    region,
                                    detail,
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let open_proposal = self
                    .engine
                    .project()
                    .floorplan
                    .proposals
                    .iter()
                    .rev()
                    .find(|p| p.status == sparksmith_core::model::floorplan::ProposalStatus::Open)
                    .map(|p| (p.id, p.summary.clone()));
                let nets_routed = report["nets_routed"].as_u64().unwrap_or(0);
                let nets_total = report["nets_total"].as_u64().unwrap_or(nets_routed);
                let title = if open_nets == 0 && drc_errors == 0 {
                    format!("SparkRoute — {nets_routed}/{nets_total} nets clean")
                } else {
                    format!("SparkRoute — {nets_routed}/{nets_total} routed")
                };
                let card = crate::assistant::AutorouteRepairCard {
                    id: self.assistant.conversation.next_id(),
                    title,
                    open_nets,
                    portal_overflows,
                    return_path_breaks,
                    drc_errors,
                    conflict_cores,
                    repair_summary: open_proposal.as_ref().map(|(_, s)| s.clone()),
                    proposal_id: open_proposal.map(|(id, _)| id),
                    status_note: None,
                };
                self.assistant.conversation.active_phase =
                    Some(if open_nets == 0 && drc_errors == 0 {
                        DesignPhase::Routing
                    } else {
                        DesignPhase::Repair
                    });
                self.assistant.conversation.upsert_autoroute_repair(card);
                self.assistant.follow = true;
            }
            "view.render_snapshot" => {
                let card_id = self.assistant.conversation.next_id();
                let snapshot = decode_snapshot_texture(ctx, card_id, result);
                let view_label = result["view"].as_str().unwrap_or("PCB view");
                let findings = self
                    .issues
                    .summary(&self.engine, self.workspace)
                    .counts()
                    .unwrap_or_default();
                let project = self.engine.project();
                let blocking_count = findings.error as u32;
                let mut items = Vec::new();
                items.push(crate::assistant::CritiqueItem {
                    state: if blocking_count == 0 {
                        crate::assistant::CritiqueState::Pass
                    } else {
                        crate::assistant::CritiqueState::Fixable
                    },
                    title: "DRC / ERC check".to_owned(),
                    detail: if blocking_count == 0 {
                        "0 blocking errors".to_owned()
                    } else {
                        format!("{blocking_count} blocking error(s) remaining")
                    },
                });
                if findings.warning > 0 {
                    items.push(crate::assistant::CritiqueItem {
                        state: crate::assistant::CritiqueState::Warn,
                        title: "Design warnings".to_owned(),
                        detail: format!("{} warning(s) to review", findings.warning),
                    });
                }
                items.push(crate::assistant::CritiqueItem {
                    state: crate::assistant::CritiqueState::Pass,
                    title: "Placement & copper".to_owned(),
                    detail: format!(
                        "{} components · {} copper layers",
                        project.placements.len(),
                        project.stackup.layers().len()
                    ),
                });
                let fab_summary = if blocking_count == 0 {
                    "Ready for ODB++ v8.1 & Gerber X2 fabrication export.".to_owned()
                } else {
                    format!(
                        "Resolve {blocking_count} blocking error(s) before exporting fab files."
                    )
                };
                let card = crate::assistant::VisualCritiqueFabCard {
                    id: card_id,
                    title: "Visual Self-Critique & Fabrication".to_owned(),
                    snapshot,
                    snapshot_caption: format!("Captured {view_label}"),
                    items,
                    fab_summary,
                    blocking_count,
                    status_note: None,
                };
                self.assistant.conversation.active_phase = Some(DesignPhase::VisualCritique);
                self.assistant.conversation.upsert_visual_critique(card);
                self.assistant.follow = true;
            }
            _ => {}
        }
    }

    /// The person's answers to the question card the turn waits on: they
    /// are the reply of its `assist.ask` call, and the turn goes on.
    fn answer_question(&mut self, reply: AskReply) {
        let Some(asking) = self
            .assistant
            .asking
            .take_if(|asking| asking.card == reply.card)
        else {
            return;
        };
        let revision = self.engine.revision();
        let value = serde_json::to_value(&reply).unwrap_or_default();
        let _ = asking.request.reply.send(Called {
            envelope: front::envelope(Ok(value)),
            before: revision,
            after: revision,
        });
        self.assistant.conversation.state = State::Running;
    }

    /// Deliver a mid-run steering message from the composer into the active
    /// chat turn or workflow run without aborting it.
    fn assistant_steer(&mut self) {
        let text = self.assistant.composer.trim().to_owned();
        if text.is_empty() {
            return;
        }
        let delivered = if let Some(job) = &self.assistant.job {
            job.steer(text.clone())
        } else if let Some(run) = &self.assistant.run {
            self.assistant.conversation.active_checkpoint = None;
            run.steer(text.clone())
        } else {
            false
        };
        if delivered {
            if let Some(turn) = self.assistant.turn.as_mut() {
                turn.metrics.record_user_steered();
            }
            self.assistant.composer.clear();
            self.assistant.conversation.push(Item::You {
                text,
                context: "Steered mid-run".to_owned(),
                attachments: Vec::new(),
                snapshots: Vec::new(),
            });
            self.assistant.conversation.state = State::Running;
            self.assistant.follow = true;
        }
    }

    /// Unblock an active Guided-mode checkpoint gate with an optional structured decision.
    fn continue_active_checkpoint(&mut self, decision: Option<Value>) {
        let Some((step, _)) = self.assistant.conversation.active_checkpoint.take() else {
            return;
        };
        if let Some(run) = &self.assistant.run {
            let answer = match decision {
                Some(val) => {
                    sparksmith_assist::workflow::control::ControlAnswer::CheckpointDecision {
                        decision: val,
                    }
                }
                None => sparksmith_assist::workflow::control::ControlAnswer::Resume,
            };
            let _ = run.answers.send((step, answer));
            self.assistant.conversation.state = State::Running;
        }
    }

    /// Send the composer's message: read what the window shows, open the
    /// message's turn and start the model on it. While a question card
    /// waits, the message answers it in the person's own words instead.
    fn assistant_send(&mut self, ctx: &egui::Context) {
        if let Some(card) = self.assistant.asking.as_ref().map(|a| a.card.clone()) {
            let said = self.assistant.composer.trim().to_owned();
            if said.is_empty() {
                return;
            }
            if let Some(question) = self.assistant.conversation.question_mut(&card) {
                question.answer = Some(assistant::questions::Answered::Said(said.clone()));
            }
            self.assistant.composer.clear();
            self.answer_question(AskReply {
                card,
                said: Some(said),
                ..AskReply::default()
            });
            return;
        }
        if self.assistant.job.is_some()
            || self.assistant.run.is_some()
            || self.assistant.conversation.state.busy()
        {
            return;
        }
        // A path still being typed becomes a chip too.
        self.assistant.chip_paths(ctx, true);
        let raw_text = self.assistant.composer.trim().to_owned();
        if raw_text.is_empty() && self.assistant.snapshots.is_empty() {
            return;
        }
        let text = if raw_text.is_empty() {
            let labels: Vec<String> = self
                .assistant
                .snapshots
                .iter()
                .map(|s| s.chip_label())
                .collect();
            format!("Inspect {}", labels.join(", "))
        } else {
            raw_text
        };
        if self.assistant.snapshots.is_empty()
            && self.assistant.files.is_empty()
            && let Some(start_step) =
                sparksmith_assist::workflow::resume::detect_continue_intent(&text)
            && self.offer_build_board_resume(&text, start_step)
        {
            return;
        }
        let ChatChoice {
            model,
            limits,
            permissions,
            telemetry_ai_url,
            telemetry_registry_url,
        } = match self.chat_model() {
            Ok(chosen) => chosen,
            Err(why) => {
                self.assistant.conversation.state = State::NotSetUp(why);
                return;
            }
        };
        self.assistant.permissions = Some(permissions);
        self.assistant.capabilities = Some(model.profile.capabilities.clone());
        // The person's limits when they set any; else none.
        self.assistant.conversation.limits = limits;
        self.assistant
            .conversation
            .set_model(model.profile.provider, model.profile.model.clone());
        let budget = ai::run_budget(limits.as_ref());
        let (grant, _) = match self.chat_grant() {
            Ok(both) => both,
            Err(why) => {
                self.assistant.conversation.state = State::Error(why);
                return;
            }
        };
        let library = match self.assistant.library() {
            Ok(library) => library.clone(),
            Err(why) => {
                self.assistant.conversation.state = State::Error(why);
                return;
            }
        };
        let folder = self
            .settings_window
            .ai
            .config_dir()
            .as_deref()
            .map(sparksmith_assist::profile::user_folder);
        let mut config = match ChatConfig::with_profiles(
            &library,
            model.profile.clone(),
            budget,
            folder.as_deref(),
        ) {
            Ok(config) => config,
            Err(why) => {
                self.assistant.conversation.state = State::Error(why.to_string());
                return;
            }
        };
        // The chat may offer a workflow (`assist.offer`) among these.
        let workflows = self.workflow_cards.listed().to_vec();
        self.assistant.session.lend_workflows(Some(workflows));
        let label = turn_label(&text);
        let path = self.files.path().map(std::path::Path::to_path_buf);
        let (mut window, engine, assistant) = self.window_for_assistant(None);
        let (context, begun) = assistant.session.lend(engine, path.as_deref(), |session| {
            let context = front::envelope(session.call(
                CallCx {
                    who: Principal::LocalAgent { grant: &grant },
                    asker: &mut NoOne,
                    verbose: false,
                    window: Some(&mut window),
                },
                call("view.context", json!({})),
            ));
            let begun = front::envelope(session.call(
                CallCx {
                    who: Principal::LocalAgent { grant: &grant },
                    asker: &mut NoOne,
                    verbose: false,
                    window: None,
                },
                call("project.turn_begin", json!({"label": label})),
            ));
            (context, begun)
        });
        let Some(turn) = begun["result"]["turn"].as_str().map(str::to_owned) else {
            let why = begun["error"]["message"]
                .as_str()
                .unwrap_or("the turn could not be opened")
                .to_owned();
            self.assistant.conversation.state = State::Error(why);
            return;
        };
        let context = context["result"].clone();
        let context_summary = assistant::context_line(&context);
        let inferred_phase = self
            .assistant
            .conversation
            .active_phase
            .unwrap_or_else(|| DesignPhase::infer_from_context(&context_summary));
        self.assistant.conversation.active_phase = Some(inferred_phase);
        config.initial_phase = Some(inferred_phase);
        let (effective_ai_mode, effective_hub_project) = self.effective_ai_request_policy();
        config.ai_mode = Some(effective_ai_mode);
        config.hub_project = effective_hub_project;
        let prev_undone = self.assistant.conversation.harness_turn > 0
            && (self.assistant.conversation.last_turn_undone
                || self
                    .assistant
                    .conversation
                    .last_ai_revision
                    .is_some_and(|rev| !self.engine.still_at(rev)));
        let prev_outcome = if self.assistant.conversation.harness_turn > 0 {
            Some(if prev_undone { "undone" } else { "kept" }.to_owned())
        } else {
            None
        };
        self.assistant.conversation.harness_turn =
            self.assistant.conversation.harness_turn.saturating_add(1);
        self.assistant.conversation.last_turn_undone = false;
        let locked_sovereign = self.effective_sovereign_policy().1;
        let config_dir = self.settings_window.ai.config_dir();
        let prev_stop_reason = self.assistant.conversation.last_stop_reason.take();
        config.harness = build_chat_harness_headers(
            config_dir.as_deref(),
            locked_sovereign,
            self.assistant.conversation.harness_run_id.clone(),
            self.assistant.conversation.harness_turn,
            prev_outcome,
            self.assistant
                .conversation
                .mode
                .autonomy_header()
                .to_owned(),
            prev_stop_reason,
        );
        let mut open_turn = OpenTurn::new(turn, label, &self.engine).with_telemetry(
            Some(self.assistant.conversation.harness_run_id.clone()),
            self.assistant.conversation.harness_turn,
            model.profile.provider,
            telemetry_ai_url,
            telemetry_registry_url,
        );
        open_turn.metrics.record_user_undid(prev_undone);
        self.assistant.turn = Some(open_turn);
        // The message's files and ephemeral spatial snapshots: attached to the
        // turn, sent to the model, and immediately cleared from the composer
        // and canvas overlay (zero lingering pins and zero `.sparksmith` writes).
        let files = std::mem::take(&mut self.assistant.files);
        let snapshots = std::mem::take(&mut self.assistant.snapshots);
        crate::spot_tool::clear_overlay();
        self.workflow_cards.attach(&files);
        let names: Vec<String> = files
            .iter()
            .map(|p| assistant::mentions::chip_name(p))
            .collect();
        self.assistant.threads.maybe_auto_title_active(&text);
        self.assistant.conversation.sent_with_snapshots(
            text.clone(),
            context_summary,
            names,
            snapshots.clone(),
        );
        self.assistant.composer.clear();
        // What happened in the chat since the last message: a workflow card
        // declined, a run's result.
        let mut said = std::mem::take(&mut self.assistant.notes);
        said.push(format!("The window shows: {context}\n\n{text}"));
        let mut message = vec![Part::text(said.join("\n\n"))];
        sparksmith_assist::attachments::append_attachments_to_parts(
            &mut message,
            &files,
            model.profile.capabilities.vision,
        );
        sparksmith_assist::chat_snapshot::append_snapshots_to_parts(&mut message, &snapshots);
        let history = std::mem::take(&mut self.assistant.history);
        let wake = ctx.clone();
        match worker::start(
            config,
            model.connect,
            Arc::clone(&self.assistant.candidates),
            history,
            message,
            Arc::new(move || wake.request_repaint()),
        ) {
            Ok(job) => self.assistant.job = Some(job),
            Err(why) => self.finish_turn(
                ctx,
                Outcome {
                    end: End::Failed(why),
                    usage: Default::default(),
                },
                Vec::new(),
            ),
        }
    }

    /// Pan/focus the matching workspace canvas onto an ephemeral snapshot's
    /// captured coordinates when the user clicks a snapshot chip.
    fn jump_to_snapshot(&mut self, target: sparksmith_assist::chat_snapshot::SnapshotTarget) {
        use sparksmith_assist::chat_snapshot::SnapshotTarget;
        match target {
            SnapshotTarget::Schematic {
                sheet_id,
                center_nm,
                ..
            } => {
                self.window()
                    .show_workspace(crate::shell::Workspace::Schematic);
                self.schematic.show_sheet(sheet_id, self.engine.project());
                self.schematic.focus_spot_mm(center_nm.to_mm_f64());
            }
            SnapshotTarget::Layout {
                center_nm,
                bounds_nm,
                layer,
            } => {
                self.window().show_pcb(false);
                let bounds_mm = match bounds_nm {
                    Some((min, max)) => [min.to_mm_f64(), max.to_mm_f64()],
                    None => {
                        let [cx, cy] = center_nm.to_mm_f64();
                        [[cx - 4.0, cy - 4.0], [cx + 4.0, cy + 4.0]]
                    }
                };
                self.pcb.focus_spot_mm(bounds_mm, layer);
            }
            SnapshotTarget::ThreeD { .. } => {
                self.window().show_pcb(true);
            }
        }
    }

    /// Drain actions emitted by the unified Spot Tool (`Shift+C`) popover.
    fn drain_spot_tool_actions(&mut self, ctx: &egui::Context) {
        for action in crate::spot_tool::drain_actions() {
            match action {
                crate::spot_tool::SpotAction::AttachToChat {
                    snapshot,
                    prompt,
                    send_now,
                } => {
                    self.assistant.open = true;
                    self.assistant.folded = false;
                    ctx.data_mut(|d| {
                        d.insert_temp(egui::Id::unique(ASSISTANT_NARROW_UNFOLD_ID), true);
                    });
                    self.assistant.snapshots.push(*snapshot);
                    crate::spot_tool::sync_queued_markers(&self.assistant.snapshots);
                    if !prompt.is_empty() {
                        if self.assistant.composer.trim().is_empty() {
                            self.assistant.composer = prompt;
                        } else {
                            self.assistant.composer.push(' ');
                            self.assistant.composer.push_str(&prompt);
                        }
                    }
                    if send_now {
                        self.assistant_send(ctx);
                    }
                }
                crate::spot_tool::SpotAction::Toast(msg) => {
                    self.say(Level::Ok, msg);
                }
            }
        }
    }

    /// Send a zero-pollution read-only `"Quick Ask / Help"` question on an
    /// isolated forked `Engine` snapshot (`AgentRole::QuickAsk`). Works even
    /// while a Design build turn or workflow run is actively running, never
    /// modifies `self.assistant.history`, never opens `project.turn_begin`, and
    /// never mutates `self.engine`.
    pub(super) fn assistant_send_quick_ask(&mut self, ctx: &egui::Context) {
        if self.assistant.quick_ask.running
            || self.assistant.quick_ask_job.is_some()
            || self.assistant.quick_ask.summarizing
            || self.assistant.quick_ask_summary_job.is_some()
        {
            return;
        }
        let question = self.assistant.quick_ask.composer.trim().to_owned();
        if question.is_empty() {
            return;
        }
        let choice = match self.chat_model() {
            Ok(chosen) => chosen,
            Err(why) => {
                self.assistant.conversation.state = State::NotSetUp(why);
                return;
            }
        };
        let (grant, _) = match self.chat_grant() {
            Ok(both) => both,
            Err(why) => {
                self.assistant.quick_ask.push_question(question, Vec::new());
                self.assistant.quick_ask.composer.clear();
                self.assistant.quick_ask.finish(String::new(), Some(why));
                return;
            }
        };
        let (window, engine) = self.window_and_engine();
        let ctx_val = serde_json::to_value(window.context(engine)).unwrap_or_default();
        let window_context = assistant::context_line(&ctx_val);
        let digest = assistant::threads::build_project_digest(&self.engine, &window_context);
        let help_hits = assistant::threads::search_offline_help(
            &self.engine,
            &question,
            assistant::threads::QUICK_ASK_HELP_HITS,
        );
        let topic_badges: Vec<(String, String)> = help_hits
            .iter()
            .map(|h| (h.id.clone(), h.title.clone()))
            .collect();
        let prompt = assistant::threads::build_quick_ask_prompt(&question, &digest, &help_hits);
        // Capture clean multi-turn prior Q/A messages BEFORE pushing the new pending question.
        let prior_messages = self.assistant.quick_ask.prior_messages();

        self.assistant
            .quick_ask
            .push_question(question, topic_badges);
        self.assistant.quick_ask.composer.clear();

        let wake_ctx = ctx.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || wake_ctx.request_repaint());
        let (mirror_dirs, mirror_settings) = self.sources.mirrored();
        let quick_ask_sources =
            sparksmith_automation::session::sources::Sources::mirror(mirror_dirs, mirror_settings);
        let quick_ask_online = self.assistant.session.online_source().or_else(|| {
            self.sources
                .online()
                .map(|o| self.generators.online.source(o.client()))
        });
        let (effective_ai_mode, effective_hub_project) = self.effective_ai_request_policy();
        let start = worker::QuickAskStart {
            profile: choice.model.profile,
            ai_mode: Some(effective_ai_mode),
            hub_project: effective_hub_project,
            engine_snapshot: self.engine.fork(),
            sources: Some(quick_ask_sources),
            online: quick_ask_online,
            grant,
            prior_messages,
            prompt,
            system_prompt: assistant::threads::QUICK_ASK_SYSTEM_PROMPT,
            allow_tools: true,
        };
        match worker::start_quick_ask(start, choice.model.connect, wake) {
            Ok(job) => self.assistant.quick_ask_job = Some(job),
            Err(why) => self.assistant.quick_ask.finish(String::new(), Some(why)),
        }
    }

    /// Distill the completed Quick Ask transcript into a concise Design Chat
    /// composer prompt (`Summarize & Transfer →`) without auto-sending or
    /// mutating the active Design thread's `history`.
    pub(super) fn assistant_summarize_quick_ask(&mut self, ctx: &egui::Context) {
        if self.assistant.quick_ask.running
            || self.assistant.quick_ask_job.is_some()
            || self.assistant.quick_ask.summarizing
            || self.assistant.quick_ask_summary_job.is_some()
        {
            return;
        }
        if !self.assistant.quick_ask.has_completed_entries() {
            return;
        }
        if let Some(direct) = self.assistant.quick_ask.single_short_handoff() {
            self.finish_quick_ask_handoff(ctx, direct);
            return;
        }
        let Some(prompt) = self.assistant.quick_ask.build_summarize_prompt() else {
            return;
        };
        let choice = match self.chat_model() {
            Ok(chosen) => chosen,
            Err(_) => {
                let fallback = self.assistant.quick_ask.deterministic_handoff_summary();
                self.finish_quick_ask_handoff(ctx, fallback);
                return;
            }
        };
        let (grant, _) = match self.chat_grant() {
            Ok(both) => both,
            Err(_) => {
                let fallback = self.assistant.quick_ask.deterministic_handoff_summary();
                self.finish_quick_ask_handoff(ctx, fallback);
                return;
            }
        };

        let wake_ctx = ctx.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || wake_ctx.request_repaint());
        let (effective_ai_mode, effective_hub_project) = self.effective_ai_request_policy();
        let start = worker::QuickAskStart {
            profile: choice.model.profile,
            ai_mode: Some(effective_ai_mode),
            hub_project: effective_hub_project,
            engine_snapshot: self.engine.fork(),
            sources: None,
            online: None,
            grant,
            prior_messages: Vec::new(),
            prompt,
            system_prompt: assistant::threads::QUICK_ASK_SUMMARIZE_SYSTEM_PROMPT,
            allow_tools: false,
        };
        match worker::start_quick_ask(start, choice.model.connect, wake) {
            Ok(job) => {
                self.assistant.quick_ask.summarizing = true;
                self.assistant.quick_ask_summary_job = Some(job);
            }
            Err(_) => {
                let fallback = self.assistant.quick_ask.deterministic_handoff_summary();
                self.finish_quick_ask_handoff(ctx, fallback);
            }
        }
    }

    fn finish_quick_ask_handoff(&mut self, ctx: &egui::Context, text: String) {
        self.assistant.quick_ask.summarizing = false;
        self.assistant.quick_ask_summary_job = None;
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            self.assistant.composer = trimmed.to_owned();
        }
        self.assistant.chat_view = assistant::ChatView::Design;
        ctx.memory_mut(|m| m.request_focus(assistant::Assistant::composer_id()));
        ctx.request_repaint();
    }

    fn serve_quick_ask(&mut self, ctx: &egui::Context) {
        let mut finished = None;
        if let Some(job) = &self.assistant.quick_ask_job {
            for _ in 0..PER_FRAME {
                match job.rx.try_recv() {
                    Ok(worker::FromQuickAsk::TextDelta(chunk)) => {
                        self.assistant.quick_ask.append_delta(&chunk);
                    }
                    Ok(worker::FromQuickAsk::Done { answer, error }) => {
                        finished = Some((answer, error));
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        finished = Some((
                            String::new(),
                            Some("Quick Ask stopped without an answer.".into()),
                        ));
                        break;
                    }
                }
            }
        }
        if let Some((answer, error)) = finished {
            self.assistant.quick_ask_job = None;
            self.assistant.quick_ask.finish(answer, error);
            self.refresh_ai_balance_throttled(ctx, std::time::Duration::ZERO);
            ctx.request_repaint();
        }

        let mut summary_finished = None;
        if let Some(job) = &self.assistant.quick_ask_summary_job {
            for _ in 0..PER_FRAME {
                match job.rx.try_recv() {
                    Ok(worker::FromQuickAsk::TextDelta(_)) => {}
                    Ok(worker::FromQuickAsk::Done { answer, error }) => {
                        summary_finished = Some((answer, error));
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        summary_finished = Some((
                            String::new(),
                            Some("Quick Ask summary stopped without an answer.".into()),
                        ));
                        break;
                    }
                }
            }
        }
        if let Some((answer, error)) = summary_finished {
            let handoff = if error.is_none() && !answer.trim().is_empty() {
                answer
            } else {
                self.assistant.quick_ask.deterministic_handoff_summary()
            };
            self.finish_quick_ask_handoff(ctx, handoff);
            self.refresh_ai_balance_throttled(ctx, std::time::Duration::ZERO);
        }
    }

    /// What the turn running sent since the last frame: its events, its
    /// tool calls and its end. Bounded by a 4 ms wall-clock frame budget so
    /// panning, panel dragging, and Stop clicks stay responsive at 60 FPS.
    pub(super) fn serve_assistant(&mut self, ctx: &egui::Context) {
        self.serve_quick_ask(ctx);
        crate::spot_tool::enrich_captured_from_project(self.engine.project());
        crate::spot_tool::show_popover(ctx);
        self.drain_spot_tool_actions(ctx);
        let started = std::time::Instant::now();
        for _ in 0..PER_FRAME {
            if self.assistant.held.is_some()
                || self.autoroute.is_assistant_running()
                || self.engine_worker.is_assistant_running()
            {
                return;
            }
            let Some(job) = &self.assistant.job else {
                return;
            };
            let cancelled = job.cancel.load(std::sync::atomic::Ordering::Relaxed);
            let message = match job.rx.try_recv() {
                Ok(message) => message,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => FromTurn::Done {
                    outcome: Outcome {
                        end: End::Failed("the turn ended without an answer".into()),
                        usage: Default::default(),
                    },
                    history: Vec::new(),
                },
            };
            match message {
                FromTurn::Event(event) => {
                    if !cancelled {
                        let is_usage = matches!(event, sparksmith_assist::Event::Usage(_));
                        if let sparksmith_assist::Event::SubagentGroupFinished {
                            ref decisions, ..
                        } = event
                            && let Some(turn) = self.assistant.turn.as_mut()
                        {
                            turn.metrics.record_subagent_group_finished(decisions);
                        }
                        self.assistant.conversation.apply(event);
                        if is_usage {
                            self.refresh_ai_balance_throttled(
                                ctx,
                                std::time::Duration::from_secs(8),
                            );
                        }
                    }
                }
                FromTurn::Tool(request) => {
                    if cancelled {
                        let _ = request.reply.send(Called::refused(json!({
                            "ok": false,
                            "error": {
                                "code": "chat.stopped",
                                "message": "Not run: the person stopped the turn. Nothing was changed."
                            }
                        })));
                    } else {
                        self.run_chat_call(ctx, request, false);
                    }
                }
                FromTurn::Snapshot(reply) => {
                    if cancelled {
                        let _ = reply.send(Err("turn stopped".into()));
                    } else {
                        let snap = self.chat_grant().map(|(grant, _)| {
                            sparksmith_assist::subagent::SubagentSnapshot {
                                engine: self.engine.fork(),
                                grant,
                                online: self.assistant.session.online_source(),
                            }
                        });
                        let _ = reply.send(snap);
                    }
                }
                FromTurn::ApplyCandidate { changeset, reply } => {
                    if cancelled {
                        let _ = reply.send(Err("turn stopped".into()));
                    } else {
                        let res = self.apply_subagent_changeset(changeset.as_ref());
                        let _ = reply.send(res);
                    }
                }
                FromTurn::Done { outcome, history } => self.finish_turn(ctx, outcome, history),
            }
            if started.elapsed() >= crate::engine_worker::FRAME_DRAIN_BUDGET {
                ctx.request_repaint();
                return;
            }
        }
        // More are waiting: answer them next frame.
        ctx.request_repaint();
    }

    /// Run one of the turn's (or a workflow run's) tool calls on the
    /// window's engine, in its turn, and answer it, or hold it as an Ask
    /// card when the gate asks. `allowed`: the person allowed it on its
    /// card.
    pub(super) fn run_chat_call(
        &mut self,
        ctx: &egui::Context,
        request: ToolRequest,
        allowed: bool,
    ) {
        self.run_chat_call_with_approvals(ctx, request, allowed, Vec::new());
    }

    fn run_chat_call_with_approvals(
        &mut self,
        ctx: &egui::Context,
        mut request: ToolRequest,
        allowed: bool,
        approved_once: Vec<crate::engine_worker::ApprovedQuestion>,
    ) {
        let (chat_grant, reach) = match self.chat_grant() {
            Ok(both) => both,
            Err(why) => {
                let _ = request.reply.send(Called::refused(
                    json!({"ok": false, "error": {"code": "chat.unavailable", "message": why}}),
                ));
                return;
            }
        };
        // A run's call runs under the run's grant, in the run's turn; the
        // chat's in the message's turn.
        let (turn, mut grant) = match &request.run {
            Some(run) => (run.turn.clone(), run.grant.clone()),
            None => match self.assistant.turn.as_ref() {
                Some(turn) => (Some(turn.id.clone()), chat_grant),
                None => return,
            },
        };
        let permissions = self.assistant.permissions.unwrap_or(Permissions {
            edits: Rule::Always,
            files: Rule::Ask,
            publish_library: Rule::Ask,
            view: Rule::Ask,
        });
        // Enforce whole-file Co-op / multi-board refusal BEFORE opening any Save As
        // dialog, lending `self.engine`, or spawning a background worker.
        let req_entries = crate::engine_worker::request_entries(&request);
        let coop_active = self.is_coop_room_active();
        if coop_active
            && req_entries.iter().any(|e| {
                matches!(
                    *e,
                    "project.open" | "project.save" | "project.save_as" | "project.new"
                )
            })
        {
            let rev = self.engine.revision();
            let _ = request.reply.send(Called {
                envelope: json!({
                    "ok": false,
                    "error": {
                        "code": "coop.file_op_refused",
                        "message": "Whole-file open/save/new operations are refused while a Co-op Room is active. Leave the Co-op Room first. Nothing was changed."
                    }
                }),
                before: rev,
                after: rev,
            });
            return;
        }
        let needs_container_io = self.project_workspace.needs_multi_board_io(&self.engine);
        let refuses_open =
            self.project_workspace.is_multi_board() && req_entries.contains(&"project.open");
        let refuses_save = needs_container_io
            && req_entries
                .iter()
                .any(|e| matches!(*e, "project.save" | "project.save_as"));
        if refuses_open || refuses_save {
            let rev = self.engine.revision();
            let message = if self.project_workspace.is_multi_board() {
                "Whole-file assistant open/save is refused while a multi-board project is active; use the desktop File menu instead. Nothing was changed."
            } else {
                "Whole-file assistant save is refused because this project holds container metadata (such as a custom board name, assemblies, mechanicals, or extensions) that single-board save cannot preserve; use the desktop File menu instead. Nothing was changed."
            };
            let _ = request.reply.send(Called {
                envelope: json!({
                    "ok": false,
                    "error": {
                        "code": "workspace.multiboard_file_op_refused",
                        "message": message
                    }
                }),
                before: rev,
                after: rev,
            });
            return;
        }
        // Moving the person's view follows its own rule: the gate never
        // asks about it.
        let shown = request.input["name"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        // `act project.save` without a path on an untitled project cannot
        // succeed through the bare gate: open the native Save As dialog
        // directly (the dialog is both folder picker and permission).
        if request.verb == sparksmith_assist::verbs::ACT
            && shown == "project.save"
            && self.files.path().is_none()
            && request.input["params"]["path"]
                .as_str()
                .is_none_or(|p| p.trim().is_empty())
            && self.files.ask_save_for_run()
        {
            self.assistant.save_held = Some(request);
            self.assistant.conversation.state = State::Waiting;
            return;
        }
        if request.verb == sparksmith_assist::verbs::SHOW
            && shown != ASK
            && !allowed
            && !self.assistant.allowed_session.contains(&shown)
        {
            match permissions.view {
                Rule::Always => {}
                Rule::Deny => {
                    let _ = request.reply.send(Called::refused(json!({"ok": false, "error": {
                        "code": "gate.denied",
                        "message": "The person does not let the assistant move their view (Settings › AI). Nothing was changed."}})));
                    return;
                }
                Rule::Ask | Rule::Session => {
                    let question = Question {
                        command: shown,
                        class: sparksmith_core::Class::Show,
                        paths: Vec::new(),
                        why: "It moves your view.".to_owned(),
                    };
                    self.hold(request, question);
                    return;
                }
            }
        }
        let busy = if allowed { None } else { self.live_busy(ctx) };
        let host = self.host_file();
        let mut unasked: Vec<String> = reach.unasked.clone();
        unasked.extend(self.assistant.allowed_session.iter().cloned());
        let mut asker = ChatAsker {
            allowed,
            unasked: unasked.clone(),
            permissions,
            question: None,
        };
        if permissions.edits != Rule::Always {
            // Edits follow the person's rule too: the gate asks about each.
            grant.mode = sparksmith_automation::Mode::AskEveryTime;
        }
        // While a Co-op Room is active, route mutating assistant edits strictly
        // through `coop_apply_automated_ops` (refusing Viewer/paused/non-replicable
        // mutations before touching `self.engine`).
        let is_dry_run = request.run.as_ref().is_some_and(|run| run.dry_run)
            || request
                .input
                .get("dry_run")
                .and_then(serde_json::Value::as_bool)
                == Some(true);
        let is_mutating_call = !is_dry_run
            && (request.verb == sparksmith_assist::verbs::APPLY
                || req_entries.iter().any(|e| {
                    sparksmith_automation::session::metadata::find(e)
                        .is_some_and(|m| m.class == sparksmith_core::Class::Edit)
                }));
        if coop_active && is_mutating_call {
            if !self.project_sync.coop.is_editing_live() {
                let rev = self.engine.revision();
                let _ = request.reply.send(Called {
                    envelope: json!({
                        "ok": false,
                        "error": {
                            "code": "coop.read_only_or_paused",
                            "message": "Assistant edits are refused while the Co-op Room is read-only or paused for resync. Nothing was changed."
                        }
                    }),
                    before: rev,
                    after: rev,
                });
                return;
            }
            if !allowed && permissions.edits != Rule::Always {
                let question = Question {
                    command: shown.clone(),
                    class: sparksmith_core::Class::Edit,
                    paths: Vec::new(),
                    why: "Applies live Co-op Room edits.".to_owned(),
                };
                self.hold(request, question);
                return;
            }
            let before = self.engine.revision();
            let from = (before, self.engine.document().clone());
            match self.apply_assistant_request_via_coop(&request) {
                Ok(outcomes) => {
                    let after = self.engine.revision();
                    if request.run.is_none()
                        && let Some(turn) = self.assistant.turn.as_mut()
                    {
                        turn.called(from, &self.engine);
                    }
                    let _ = request.reply.send(Called {
                        envelope: json!({
                            "ok": true,
                            "result": {
                                "revision": after,
                                "outcomes": outcomes,
                            }
                        }),
                        before,
                        after,
                    });
                }
                Err((code, message)) => {
                    let after = self.engine.revision();
                    let _ = request.reply.send(Called {
                        envelope: json!({
                            "ok": false,
                            "error": {
                                "code": code,
                                "message": message,
                            }
                        }),
                        before,
                        after,
                    });
                }
            }
            return;
        }
        // Offload single `layout.autoroute` calls onto the background worker thread
        // so the desktop UI stays 60 fps responsive and `Stop` cancels cleanly.
        let rev_now = self.engine.revision();
        if !coop_active
            && !self.assistant.session.has_staged_autoroute(rev_now)
            && (allowed || permissions.edits == Rule::Always)
            && !self.autoroute.is_running()
            && self.engine.project().rules.require().is_ok()
            && let Some(brief) = extract_background_autoroute_brief(&request, rev_now)
            && grant
                .modules
                .get("layout")
                .is_some_and(|c| *c >= sparksmith_core::Class::Edit)
        {
            let opening = self.engine.opening();
            let project = self.engine.project().clone();
            match self.autoroute.start(
                ctx.clone(),
                opening,
                rev_now,
                project,
                brief,
                crate::autoroute_worker::AutorouteOrigin::Assistant {
                    request: Box::new(request),
                    allowed,
                },
            ) {
                Ok(()) => return,
                Err((
                    _,
                    crate::autoroute_worker::AutorouteOrigin::Assistant { request: req, .. },
                )) => {
                    // Fall back to synchronous execution if thread spawn failed.
                    let _ = req.reply.send(Called::refused(json!({
                        "ok": false,
                        "error": {"code": "autoroute.busy", "message": "SparkRoute is already running."}
                    })));
                    return;
                }
                Err((_, crate::autoroute_worker::AutorouteOrigin::Manual)) => return,
            }
        }
        self.mirror_sources();
        if request.run.is_none()
            && let Some((pdfs, caps)) = self.unprepared_chat_documents(&shown)
        {
            match self
                .engine_worker
                .start_prepare_docs(ctx.clone(), pdfs, caps, request, allowed)
            {
                Ok(()) => return,
                Err(req) => request = *req,
            }
        }
        // Offload `script` verb execution off the main egui UI thread onto
        // `EngineWorker` with per-call `DesktopCallGuard` enforcement (Co-op
        // whole-file & reconciler, multi-board / container-metadata,
        // `permissions.view`, and scoped Ask approvals — NEVER blanket `allowed`).
        let is_script_verb = !request.run.as_ref().is_some_and(|r| r.entry)
            && request.verb == sparksmith_assist::verbs::SCRIPT;
        if is_script_verb {
            let guard = crate::engine_worker::DesktopCallGuard {
                coop_active,
                coop_editing_live: self.project_sync.coop.is_editing_live(),
                is_multi_board: self.project_workspace.is_multi_board(),
                needs_container_io,
                permissions,
                allowed_session: self.assistant.allowed_session.clone(),
                unasked: unasked.clone(),
                approved_once: approved_once.clone(),
            };
            let turn_label = if request.run.is_none() {
                self.assistant.turn.as_ref().map(|t| t.label.clone())
            } else {
                None
            };
            let spec = crate::engine_worker::ToolJobSpec {
                opening: self.engine.opening(),
                base_revision: rev_now,
                base_document: self.engine.document().clone(),
                fork: self.engine.fork(),
                host: host.clone(),
                grant: grant.clone(),
                turn_label,
                unasked: unasked.clone(),
                always_edits: permissions.edits == Rule::Always,
                always_files: permissions.files == Rule::Always,
                always_view: permissions.view == Rule::Always,
                request,
                allowed: false,
                script_guard: Some(guard.clone()),
                online: self.assistant.session.online_source(),
            };
            match self.engine_worker.start_tool(ctx.clone(), spec) {
                Ok(()) => return,
                Err(spec) => {
                    // Fallback if worker slot is already occupied: still enforce
                    // the exact same per-call `DesktopCallGuard` on a forked engine
                    // so no guard or Co-op invariant can ever be bypassed.
                    let mut fork = spec.fork;
                    let mut fallback_session = sparksmith_automation::Session::lending();
                    if let Some(online) = spec.online {
                        fallback_session.set_online(Some(online));
                    }
                    let (mut window, _, _) = self.window_for_assistant(busy);
                    let (outcome, changes) =
                        fallback_session.lend_file(&mut fork, &spec.host, |s| {
                            crate::engine_worker::run_guarded_script(
                                s,
                                &spec.grant,
                                None,
                                Some(&mut window),
                                &guard,
                                spec.request.input.clone(),
                            )
                        });
                    if let Some(question) = outcome.pending_question {
                        self.hold_with_approvals(spec.request, question, approved_once);
                        return;
                    }
                    if coop_active {
                        if !outcome.coop_ops.is_empty() {
                            if !self.project_sync.coop.is_editing_live() {
                                let rev = self.engine.revision();
                                let _ = spec.request.reply.send(Called {
                                    envelope: json!({
                                        "ok": false,
                                        "error": {
                                            "code": "coop.read_only_or_paused",
                                            "message": "Assistant edits are refused while the Co-op Room is read-only or paused for resync. Nothing was changed."
                                        }
                                    }),
                                    before: rev,
                                    after: rev,
                                });
                                return;
                            }
                            let from = (rev_now, self.engine.document().clone());
                            match self.coop_apply_automated_ops(outcome.coop_ops) {
                                Ok(_) => {
                                    let after = self.engine.revision();
                                    if spec.request.run.is_none()
                                        && let Some(turn) = self.assistant.turn.as_mut()
                                    {
                                        turn.called(from, &self.engine);
                                    }
                                    let mut env = outcome.called.envelope;
                                    if env["ok"] == true
                                        && let Some(obj) = env
                                            .get_mut("result")
                                            .and_then(serde_json::Value::as_object_mut)
                                    {
                                        obj.insert("revision".into(), json!(after));
                                    }
                                    let _ = spec.request.reply.send(Called {
                                        envelope: env,
                                        before: rev_now,
                                        after,
                                    });
                                }
                                Err(err) => {
                                    let rev = self.engine.revision();
                                    let _ = spec.request.reply.send(Called {
                                        envelope: json!({
                                            "ok": false,
                                            "error": {
                                                "code": "coop.refused",
                                                "message": err.to_string(),
                                            }
                                        }),
                                        before: rev,
                                        after: rev,
                                    });
                                }
                            }
                            return;
                        }
                        let _ = spec.request.reply.send(outcome.called);
                        return;
                    }
                    if fork.revision() != rev_now {
                        let _ = self.adopt_assistant_worker_edit(
                            rev_now,
                            fork,
                            "Script edit",
                            turn.as_deref(),
                            spec.turn_label.as_deref(),
                        );
                    }
                    self.file_changes(changes, true);
                    let _ = spec.request.reply.send(Called {
                        envelope: outcome.called.envelope,
                        before: rev_now,
                        after: self.engine.revision(),
                    });
                    return;
                }
            }
        }

        // Offload heavy assistant/workflow operations onto the background
        // `EngineWorker` thread whenever no interactive permission Ask is
        // pending, keeping the UI frame budget strictly under 4 ms.
        let heavy = crate::engine_worker::is_heavy_tool_request(&request);
        let heavy_allowed_without_ask = if heavy {
            let entries = crate::engine_worker::request_entries(&request);
            let all_unasked =
                !entries.is_empty() && entries.iter().all(|e| unasked.iter().any(|u| u == e));
            let has_ask_class = entries.iter().any(|e| {
                sparksmith_automation::session::metadata::find(e)
                    .is_some_and(|m| m.class == sparksmith_core::Class::Ask)
            });
            let has_edit_class = entries.iter().any(|e| {
                sparksmith_automation::session::metadata::find(e)
                    .is_some_and(|m| m.class == sparksmith_core::Class::Edit)
            });
            let has_show_class = entries.iter().any(|e| {
                sparksmith_automation::session::metadata::find(e)
                    .is_some_and(|m| m.class == sparksmith_core::Class::Show)
            });
            allowed
                || all_unasked
                || ((!has_ask_class || permissions.files == Rule::Always)
                    && (!has_edit_class || permissions.edits == Rule::Always)
                    && (!has_show_class || permissions.view == Rule::Always))
        } else {
            false
        };
        if !coop_active
            && heavy
            && heavy_allowed_without_ask
            && !self.engine_worker.is_assistant_running()
            && !self.assistant.session.has_staged_autoroute(rev_now)
        {
            let turn_label = if request.run.is_none() {
                self.assistant.turn.as_ref().map(|t| t.label.clone())
            } else {
                None
            };
            let spec = crate::engine_worker::ToolJobSpec {
                opening: self.engine.opening(),
                base_revision: rev_now,
                base_document: self.engine.document().clone(),
                fork: self.engine.fork(),
                host: host.clone(),
                grant: grant.clone(),
                turn_label,
                unasked: unasked.clone(),
                always_edits: permissions.edits == Rule::Always,
                always_files: permissions.files == Rule::Always,
                always_view: permissions.view == Rule::Always,
                request,
                allowed,
                script_guard: None,
                online: self.assistant.session.online_source(),
            };
            let _ = self.engine_worker.start_tool(ctx.clone(), spec);
            return;
        }
        let from = (self.engine.revision(), self.engine.document().clone());
        let _ = self.generators.take_met();
        let (mut window, engine, assistant) = self.window_for_assistant(busy);
        let entry = request.run.as_ref().is_some_and(|run| run.entry);
        let rehearsed = request.run.as_ref().is_some_and(|run| run.dry_run);
        let call_started = std::time::Instant::now();
        let (reply, changes) = assistant.session.lend_file(engine, &host, |session| {
            let input = request.input.clone();
            if entry && rehearsed {
                let before = session.engine().revision();
                let envelope = desk::rehearse_on(
                    session,
                    &grant,
                    turn.as_deref(),
                    Some(&mut window),
                    &mut asker,
                    &request.verb,
                    input,
                );
                Called {
                    envelope,
                    before,
                    after: session.engine().revision(),
                }
            } else if entry {
                let before = session.engine().revision();
                let envelope = desk::call_on(
                    session,
                    &grant,
                    turn.as_deref(),
                    Some(&mut window),
                    &mut asker,
                    &request.verb,
                    input,
                );
                Called {
                    envelope,
                    before,
                    after: session.engine().revision(),
                }
            } else {
                desk::verb_on(
                    session,
                    &grant,
                    turn.as_deref(),
                    Some(&mut window),
                    &mut asker,
                    &request.verb,
                    input,
                )
            }
        });
        let call_elapsed_ms = u64::try_from(call_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        // A folder the call created or added: the library browser keeps it.
        self.adopt_sources();
        // It met a running generator or online request: it waits for it and
        // runs again.
        if self.generators.take_met() && self.engine.revision() == from.0 {
            self.generators.hold(Waiting::Chat { request, allowed });
            return;
        }
        // A run's new project, refused over the person's unsaved work: the
        // person's own question (save, don't save or cancel) is asked, as
        // File › New asks it, and the call is answered once that ends
        // ([`Self::serve_run_new`]), never run a second time.
        if entry
            && request.verb == "project.new"
            && reply.envelope["ok"] != true
            && asker.question.is_none()
            && self.files.ask_new_for_run()
        {
            self.assistant.new_held = Some(request);
            return;
        }
        // Surface newly recorded floorplan proposals inline in the chat transcript.
        if self.engine.revision() != from.0 {
            let before_ids: std::collections::BTreeSet<sparksmith_core::Id> = from
                .1
                .project
                .floorplan
                .proposals
                .iter()
                .map(|p| p.id)
                .collect();
            let new_ids: Vec<sparksmith_core::Id> = self
                .engine
                .project()
                .floorplan
                .proposals
                .iter()
                .filter(|p| !before_ids.contains(&p.id))
                .map(|p| p.id)
                .collect();
            for id in new_ids {
                self.assistant.conversation.push(Item::Proposal(id));
                self.assistant.follow = true;
            }
        }
        // Surface interactive Mission-Control cards automatically from key
        // build-board / plan-and-route tool replies.
        if reply.envelope["ok"] == true {
            let entry_name = crate::engine_worker::primary_entry(&request);
            self.surface_mission_card(ctx, entry_name, &reply.envelope["result"]);
        }
        // Auto-follow the workspace the assistant is actively editing when
        // moving the person's view is allowed without asking (default), so
        // they watch schematic/PCB changes live instead of staring at an empty
        // canvas.
        if self.engine.revision() != from.0 && permissions.view == Rule::Always {
            self.follow_assistant_edit(&from.1.project);
        }
        // The chat's own call: what it changed is the turn's.
        if request.run.is_none()
            && let Some(turn) = self.assistant.turn.as_mut()
        {
            turn.called(from, &self.engine);
            if asker.question.is_none() {
                if request.verb == sparksmith_assist::verbs::DESCRIBE
                    && let Some(name) = request.input["name"].as_str()
                {
                    turn.metrics.record_describe(name);
                }
                let entries = crate::engine_worker::request_entries(&request);
                turn.metrics
                    .record_entries_timing(&entries, call_elapsed_ms);
            }
        }
        // An open, new project or save the call made: the file workflow
        // takes it on with the engine (review finding 8).
        self.file_changes(changes, true);
        let asked = self.asks.shown.take();
        match (asker.question, asked) {
            (Some(question), _) if !allowed => self.hold(request, question),
            // A question card shown: the call waits for the person's answers.
            (_, Some((card, params))) if reply.envelope["ok"] == true => {
                if is_blank_plan_confirmation(&params, self.assistant.conversation.has_reply_text())
                {
                    let revision = self.engine.revision();
                    let err = sparksmith_automation::gate::refusal(
                        "ask.missing_plan_summary",
                        ASK,
                        "Plan confirmation card has no plan summary in 'why' and no prose above it.",
                        "Include a concise bulleted summary of the parts, power, layers, and board size in 'why' before asking to build.",
                    );
                    let _ = request.reply.send(Called {
                        envelope: front::envelope(Err(Box::new(err))),
                        before: revision,
                        after: revision,
                    });
                } else {
                    let question = assistant::questions::QuestionCard::new(card.clone(), &params);
                    self.assistant.conversation.push(Item::Question(question));
                    self.assistant.follow = true;
                    self.assistant.conversation.state = State::Waiting;
                    self.assistant.asking = Some(Asking { request, card });
                }
            }
            _ => {
                let _ = request.reply.send(reply);
            }
        }
    }

    /// Decode and execute a mutating assistant `apply` request strictly through
    /// the single authoritative [`Self::coop_apply_automated_ops`] reconciler
    /// gate so every edit is CAS-uploaded, broadcast, and atomically rolled
    /// back on refusal.
    fn apply_assistant_request_via_coop(
        &mut self,
        request: &ToolRequest,
    ) -> Result<Vec<serde_json::Value>, (&'static str, String)> {
        if request.verb != sparksmith_assist::verbs::APPLY
            || request.run.as_ref().is_some_and(|r| r.entry)
        {
            return Err((
                "coop.unsupported_assistant_op",
                "This assistant action cannot be replicated over a live Co-op Room; leave the Co-op Room first. Nothing was changed."
                    .into(),
            ));
        }
        if let Some(expected) = request
            .input
            .get("expected_revision")
            .and_then(serde_json::Value::as_u64)
            && !self.engine.still_at(expected)
        {
            return Err((
                "document.stale_revision",
                format!(
                    "Revision mismatch: expected {expected}, document is at {}. Nothing was changed.",
                    self.engine.revision()
                ),
            ));
        }
        let Some(items) = request
            .input
            .get("operations")
            .and_then(serde_json::Value::as_array)
        else {
            return Err((
                "request.invalid",
                "Expected an 'operations' array for apply during live Co-op editing.".into(),
            ));
        };
        let mut ops = Vec::with_capacity(items.len());
        for item in items {
            let Some(op_name) = item.get("op").and_then(serde_json::Value::as_str) else {
                return Err((
                    "request.invalid",
                    "Each operation in 'operations' must specify an 'op' name.".into(),
                ));
            };
            let params = item.get("params").cloned().unwrap_or_else(|| json!({}));
            let Some(sparksmith_automation::session::discovery::Call::Operation(value)) =
                sparksmith_automation::session::discovery::call(op_name, params)
            else {
                return Err((
                    "coop.unsupported_assistant_op",
                    format!(
                        "Operation '{op_name}' cannot be replicated over a live Co-op Room; leave the room first. Nothing was changed."
                    ),
                ));
            };
            let operation: sparksmith_core::Operation =
                serde_json::from_value(value).map_err(|e| {
                    (
                        "request.invalid",
                        format!("Invalid parameters for '{op_name}': {e}"),
                    )
                })?;
            ops.push(operation);
        }
        let outcomes = self
            .coop_apply_automated_ops(ops)
            .map_err(|e| ("coop.refused", e.to_string()))?;
        outcomes
            .into_iter()
            .map(|o| serde_json::to_value(o).map_err(|e| ("internal", e.to_string())))
            .collect()
    }

    /// Returns attached PDFs and capabilities when chat is about to read a
    /// datasheet that has not yet been prepared on the session (so `EngineWorker`
    /// can prepare them off the UI thread).
    fn unprepared_chat_documents(
        &self,
        entry: &str,
    ) -> Option<(
        Vec<std::path::PathBuf>,
        sparksmith_assist::model::Capabilities,
    )> {
        if entry != "assist.document_text" && entry != "assist.document_page" {
            return None;
        }
        let pdfs: Vec<std::path::PathBuf> = self
            .workflow_cards
            .attached()
            .iter()
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
            })
            .cloned()
            .collect();
        if pdfs.is_empty() || self.assistant.attached_docs == pdfs {
            return None;
        }
        let caps =
            self.assistant
                .capabilities
                .clone()
                .unwrap_or(sparksmith_assist::model::Capabilities {
                    tool_calling: true,
                    vision: true,
                    caching: false,
                    adaptive_thinking: false,
                    server_fallback: false,
                    context_tokens: 128_000,
                });
        Some((pdfs, caps))
    }

    /// Adopt a background worker's built [`sparksmith_core::Engine`] onto the
    /// host engine while preserving turn undo-group continuation marks in
    /// `self.assistant.session`.
    ///
    /// One uninterrupted assistant turn (mixing synchronous and background
    /// worker tool calls) folds into a single undo step; an intervening user
    /// edit advances the engine's history token so the continuation mark no
    /// longer matches and subsequent assistant edits start a separate undo step.
    pub(super) fn adopt_assistant_worker_edit(
        &mut self,
        base_revision: u64,
        built: sparksmith_core::Engine,
        title: &'static str,
        turn_id: Option<&str>,
        turn_label: Option<&str>,
    ) -> sparksmith_core::Result<()> {
        if self.is_coop_room_active() {
            return Err(sparksmith_core::Error::Conflict(
                "Co-op Room is active; direct background document adoption is refused.".into(),
            ));
        }
        let (group_turn_id, grouped) = if let Some(turn_id) = turn_id
            && let Some((label, mark)) = self.assistant.session.turn_group_state(turn_id)
        {
            let opened = match mark {
                Some(mark) => self.engine.continue_group(&label, mark),
                None => self.engine.begin_group(&label),
            };
            (Some(turn_id), opened.is_ok())
        } else if let Some(label) = turn_label {
            (None, self.engine.begin_group(label).is_ok())
        } else {
            (None, false)
        };
        let adopted = self.engine.adopt_built(base_revision, built, title);
        if grouped {
            let mark = self.engine.end_group();
            if adopted.is_ok()
                && let Some(turn_id) = group_turn_id
            {
                self.assistant.session.record_turn_group_mark(turn_id, mark);
            }
        }
        adopted
    }

    /// Poll all completed background [`crate::engine_worker::EngineWorker`]
    /// jobs and commit / deliver replies on the UI thread without stalling.
    pub(super) fn poll_engine_worker(&mut self, ctx: &egui::Context) {
        if let Some(docs) = self.engine_worker.poll_docs() {
            if docs.cancelled {
                let _ = docs.request.reply.send(Called::refused(json!({
                    "ok": false,
                    "error": {
                        "code": "chat.stopped",
                        "message": "Not run: the person stopped the turn. Nothing was changed."
                    }
                })));
            } else {
                if let Ok(prepared) = docs.prepared {
                    self.assistant
                        .session
                        .attach_documents(Some(Box::new(prepared.pages)));
                    self.assistant.attached_docs = docs.pdfs;
                }
                self.run_chat_call(ctx, docs.request, docs.allowed);
            }
        }

        if let Some(done) = self.engine_worker.poll_tool() {
            let cancelled = done.cancelled
                || self
                    .assistant
                    .job
                    .as_ref()
                    .is_some_and(|j| j.cancel.load(std::sync::atomic::Ordering::Relaxed))
                || self
                    .assistant
                    .run
                    .as_ref()
                    .is_some_and(|r| r.cancel.load(std::sync::atomic::Ordering::Relaxed));
            if cancelled || self.engine.opening() != done.opening {
                let _ = done.request.reply.send(Called::refused(json!({
                    "ok": false,
                    "error": {
                        "code": "chat.stopped",
                        "message": "Not run: the person stopped the turn. Nothing was changed."
                    }
                })));
            } else if let Some(question) = done.pending_question {
                self.hold_with_approvals(done.request, question, done.approved_once);
            } else {
                if done.request.run.is_none()
                    && let Some(turn) = self.assistant.turn.as_mut()
                {
                    let entries = crate::engine_worker::request_entries(&done.request);
                    turn.metrics
                        .record_entries_timing(&entries, done.elapsed_ms);
                }
                if done.coop_active {
                    if !done.coop_ops.is_empty() {
                        let rev_now = self.engine.revision();
                        if !self.is_coop_room_active() || !self.project_sync.coop.is_editing_live()
                        {
                            let _ = done.request.reply.send(Called {
                                envelope: json!({
                                    "ok": false,
                                    "error": {
                                        "code": "coop.read_only_or_paused",
                                        "message": "Assistant edits are refused while the Co-op Room is read-only or paused for resync. Nothing was changed."
                                    }
                                }),
                                before: rev_now,
                                after: rev_now,
                            });
                        } else if rev_now != done.base_revision {
                            let _ = done.request.reply.send(Called {
                                envelope: crate::engine_worker::stale_envelope(
                                    &done.entry,
                                    done.base_revision,
                                    rev_now,
                                ),
                                before: rev_now,
                                after: rev_now,
                            });
                        } else {
                            let from = (done.base_revision, done.base_document);
                            match self.coop_apply_automated_ops(done.coop_ops) {
                                Ok(_) => {
                                    let after = self.engine.revision();
                                    if let Some(params) = done.view_open {
                                        let (mut win, engine) = self.window_and_engine();
                                        let _ = sparksmith_automation::WindowHost::open(
                                            &mut win, engine, &params,
                                        );
                                    }
                                    if let Some(objects) = done.view_select {
                                        let (mut win, engine) = self.window_and_engine();
                                        let _ = sparksmith_automation::WindowHost::select(
                                            &mut win, engine, &objects,
                                        );
                                    }
                                    if done.request.run.is_none()
                                        && let Some(turn) = self.assistant.turn.as_mut()
                                    {
                                        turn.called(from, &self.engine);
                                    }
                                    let mut env = done.called.envelope;
                                    if env["ok"] == true
                                        && let Some(obj) = env
                                            .get_mut("result")
                                            .and_then(serde_json::Value::as_object_mut)
                                    {
                                        obj.insert("revision".into(), json!(after));
                                    }
                                    let _ = done.request.reply.send(Called {
                                        envelope: env,
                                        before: done.base_revision,
                                        after,
                                    });
                                }
                                Err(err) => {
                                    let rev = self.engine.revision();
                                    let _ = done.request.reply.send(Called {
                                        envelope: json!({
                                            "ok": false,
                                            "error": {
                                                "code": "coop.refused",
                                                "message": err.to_string(),
                                            }
                                        }),
                                        before: rev,
                                        after: rev,
                                    });
                                }
                            }
                        }
                    } else if done.built.is_some() {
                        // Defense-in-depth: never adopt a raw forked engine while Co-op is active.
                        let rev_now = self.engine.revision();
                        let _ = done.request.reply.send(Called {
                            envelope: json!({
                                "ok": false,
                                "error": {
                                    "code": "coop.unsupported_assistant_op",
                                    "message": "This assistant action cannot be replicated over a live Co-op Room; leave the Co-op Room first. Nothing was changed."
                                }
                            }),
                            before: rev_now,
                            after: rev_now,
                        });
                    } else {
                        if let Some(params) = done.view_open {
                            let (mut win, engine) = self.window_and_engine();
                            let _ =
                                sparksmith_automation::WindowHost::open(&mut win, engine, &params);
                        }
                        if let Some(objects) = done.view_select {
                            let (mut win, engine) = self.window_and_engine();
                            let _ = sparksmith_automation::WindowHost::select(
                                &mut win, engine, &objects,
                            );
                        }
                        let _ = done.request.reply.send(done.called);
                    }
                } else if let Some(built) = done.built {
                    let rev_now = self.engine.revision();
                    if self.is_coop_room_active() {
                        let _ = done.request.reply.send(Called {
                            envelope: json!({
                                "ok": false,
                                "error": {
                                    "code": "coop.unsupported_assistant_op",
                                    "message": "This assistant action cannot be replicated over a live Co-op Room; leave the Co-op Room first. Nothing was changed."
                                }
                            }),
                            before: rev_now,
                            after: rev_now,
                        });
                    } else if rev_now != done.base_revision {
                        let _ = done.request.reply.send(Called {
                            envelope: crate::engine_worker::stale_envelope(
                                &done.entry,
                                done.base_revision,
                                rev_now,
                            ),
                            before: rev_now,
                            after: rev_now,
                        });
                    } else {
                        let from = (done.base_revision, done.base_document);
                        let turn_id = if done.request.run.is_none() {
                            self.assistant
                                .turn
                                .as_ref()
                                .filter(|t| done.turn_label.as_deref() == Some(t.label.as_str()))
                                .map(|t| t.id.clone())
                        } else {
                            None
                        };
                        let adopted = self.adopt_assistant_worker_edit(
                            done.base_revision,
                            built,
                            done.title,
                            turn_id.as_deref(),
                            done.turn_label.as_deref(),
                        );
                        match adopted {
                            Ok(()) => {
                                let after = self.engine.revision();
                                // Surface newly recorded floorplan proposals inline.
                                let before_ids: std::collections::BTreeSet<sparksmith_core::Id> =
                                    from.1
                                        .project
                                        .floorplan
                                        .proposals
                                        .iter()
                                        .map(|p| p.id)
                                        .collect();
                                let new_ids: Vec<sparksmith_core::Id> = self
                                    .engine
                                    .project()
                                    .floorplan
                                    .proposals
                                    .iter()
                                    .filter(|p| !before_ids.contains(&p.id))
                                    .map(|p| p.id)
                                    .collect();
                                for id in new_ids {
                                    self.assistant.conversation.push(Item::Proposal(id));
                                    self.assistant.follow = true;
                                }
                                if done.called.envelope["ok"] == true {
                                    self.surface_mission_card(
                                        ctx,
                                        &done.entry,
                                        &done.called.envelope["result"],
                                    );
                                }
                                let auto_follow = self
                                    .assistant
                                    .permissions
                                    .is_none_or(|p| p.view == Rule::Always);
                                if auto_follow {
                                    self.follow_assistant_edit(&from.1.project);
                                }
                                if done.request.run.is_none()
                                    && let Some(turn) = self.assistant.turn.as_mut()
                                {
                                    turn.called(from, &self.engine);
                                }
                                if let Some(params) = done.view_open {
                                    let (mut win, engine) = self.window_and_engine();
                                    let _ = sparksmith_automation::WindowHost::open(
                                        &mut win, engine, &params,
                                    );
                                }
                                if let Some(objects) = done.view_select {
                                    let (mut win, engine) = self.window_and_engine();
                                    let _ = sparksmith_automation::WindowHost::select(
                                        &mut win, engine, &objects,
                                    );
                                }
                                self.file_changes(done.file_changes, true);
                                let _ = done.request.reply.send(Called {
                                    envelope: done.called.envelope,
                                    before: done.base_revision,
                                    after,
                                });
                            }
                            Err(err) => {
                                let rev = self.engine.revision();
                                let _ = done.request.reply.send(Called::refused(json!({
                                    "ok": false,
                                    "error": {
                                        "code": "engine.commit_failed",
                                        "message": err.to_string(),
                                    }
                                })));
                                let _ = rev;
                            }
                        }
                    }
                } else {
                    if let Some(params) = done.view_open {
                        let (mut win, engine) = self.window_and_engine();
                        let _ = sparksmith_automation::WindowHost::open(&mut win, engine, &params);
                    }
                    if let Some(objects) = done.view_select {
                        let (mut win, engine) = self.window_and_engine();
                        let _ =
                            sparksmith_automation::WindowHost::select(&mut win, engine, &objects);
                    }
                    if done.called.envelope["ok"] == true {
                        self.surface_mission_card(
                            ctx,
                            &done.entry,
                            &done.called.envelope["result"],
                        );
                    }
                    self.file_changes(done.file_changes, true);
                    let _ = done.request.reply.send(done.called);
                }
            }
        }

        if let Some(live_done) = self.engine_worker.poll_live()
            && !live_done.cancelled
            && self.engine.opening() == live_done.opening
        {
            if let Some(built) = live_done.built {
                let rev_now = self.engine.revision();
                if self.is_coop_room_active() {
                    let (code, message) = if self.project_sync.coop.is_read_only_viewer() {
                        (
                            "collab.read_only",
                            "Viewers have read-only access in this Co-op Room. Nothing was changed.",
                        )
                    } else {
                        (
                            "coop.read_only_or_paused",
                            "Live MCP background edit cannot commit while a Co-op Room is active. Nothing was changed.",
                        )
                    };
                    let refused = sparksmith_automation::gate::refusal(
                        code,
                        live_done.subject,
                        message,
                        "Re-send the edit against the active Co-op Room.",
                    );
                    let _ = live_done
                        .request
                        .reply
                        .send(sparksmith_automation::gate::failure(&refused));
                } else if rev_now != live_done.base_revision {
                    let _ = live_done
                        .request
                        .reply
                        .send(crate::engine_worker::stale_envelope(
                            live_done.subject,
                            live_done.base_revision,
                            rev_now,
                        ));
                } else if self
                    .engine
                    .adopt_built(live_done.base_revision, built, "AI assistant edit")
                    .is_ok()
                {
                    self.project_workspace.observe_active(&self.engine);
                    self.project_workspace
                        .propagate_shared_library(&self.engine);
                    self.file_changes(live_done.file_changes, false);
                    let _ = live_done.request.reply.send(live_done.reply);
                    self.finish_live_edit_toast(live_done.subject);
                } else {
                    let _ = live_done.request.reply.send(live_done.reply);
                }
            } else {
                self.file_changes(live_done.file_changes, false);
                let _ = live_done.request.reply.send(live_done.reply);
            }
        }

        for diff in self.engine_worker.poll_turn_diffs() {
            if diff.opening != self.engine.opening() {
                continue;
            }
            let mut card = summary_card_from_parts(
                diff.summary_id,
                diff.turn_label,
                diff.before,
                diff.after,
                diff.steps,
                &diff.own_diff,
                &diff.outcome,
                &self.engine,
            );
            card.others = change_lines(&diff.others_diff, &self.engine).0;
            self.assistant.conversation.last_ai_revision =
                (card.after != card.before).then_some(card.after);
            self.assistant.conversation.ended(card, &diff.outcome.end);
        }

        if let Some(snap) = self.engine_worker.poll_snapshot()
            && snap.opening == self.engine.opening()
        {
            match snap.outcome {
                Ok(reply) => {
                    let value = serde_json::to_value(&reply).unwrap_or_default();
                    let texture = decode_snapshot_texture(ctx, snap.card_id, &value);
                    if let Some(card) = self
                        .assistant
                        .conversation
                        .visual_critique_fab_mut(snap.card_id)
                    {
                        if texture.is_some() {
                            card.snapshot = texture;
                        }
                        card.snapshot_caption = "Snapshot refreshed (3D PCB view).".into();
                    }
                    self.assistant.conversation.active_phase = Some(DesignPhase::VisualCritique);
                    self.assistant.notes.push(
                        "Visual critique snapshot refreshed via view.render_snapshot.".into(),
                    );
                }
                Err(why) => {
                    if let Some(card) = self
                        .assistant
                        .conversation
                        .visual_critique_fab_mut(snap.card_id)
                    {
                        card.snapshot_caption = format!("Snapshot failed: {why}");
                    }
                    self.say(Level::Warning, format!("Snapshot render refused: {why}"));
                }
            }
        }
    }

    /// The assistant session's library sources: a mirror of the library
    /// browser's, made again when the browser's change. The browser is the
    /// one writer of the person's settings.
    pub(super) fn mirror_sources(&mut self) {
        let generation = self.sources.generation();
        if self.assistant.mirrored == Some(generation) {
            return;
        }
        let (dirs, settings) = self.sources.mirrored();
        let personal = self
            .assistant
            .data_dir
            .clone()
            .or_else(|| sparksmith_io::settings::UserDirs::data_from_env().ok())
            .map(|data| data.join(sparksmith_automation::session::sources::PERSONAL_LIBRARY));
        self.assistant.session.set_sources(
            sparksmith_automation::session::sources::Sources::mirror(dirs, settings)
                .with_personal(personal),
        );
        self.assistant.mirrored = Some(generation);
    }

    /// What a call changed in the mirrored sources (a folder it created or
    /// added), kept and saved by the library browser.
    pub(super) fn adopt_sources(&mut self) {
        if let Some(sources) = self.assistant.session.sources_mut().take_changed() {
            self.sources.adopt_sources(sources);
            // The mirror holds these already.
            self.assistant.mirrored = Some(self.sources.generation());
        }
        // A call published into a folder: the browser reads its folders
        // again, so its entries show what the folder now holds.
        if self.assistant.session.sources_mut().take_written() {
            self.sources.rescan();
        }
    }

    /// The run's held `project.new`, answered once the person's question
    /// ends: the new project the File › New path made, which the session
    /// then counts as the one it started, or the person kept theirs open.
    pub(super) fn serve_run_new(&mut self) {
        let Some(ended) = self.files.take_run_new() else {
            return;
        };
        let Some(request) = self.assistant.new_held.take() else {
            return;
        };
        let called = match ended {
            Ok(()) => {
                self.assistant
                    .session
                    .started_new(self.engine.document().clone());
                let revision = self.engine.revision();
                Called {
                    envelope: json!({"ok": true, "result": {"revision": revision}}),
                    before: revision,
                    after: revision,
                }
            }
            Err(why) => Called::refused(json!({"ok": false, "error": {
                "code": "file.kept", "message": why}})),
        };
        let _ = request.reply.send(called);
    }

    /// Answer a held `project.save` on an untitled project once the person
    /// finishes or cancels the native Save As dialog.
    pub(super) fn serve_run_save(&mut self) {
        let Some(ended) = self.files.take_run_save() else {
            return;
        };
        let Some(request) = self.assistant.save_held.take() else {
            return;
        };
        self.assistant.conversation.state = State::Running;
        let revision = self.engine.revision();
        let called = match ended {
            Ok(path) => Called {
                envelope: json!({
                    "ok": true,
                    "result": {
                        "path": path.display().to_string(),
                        "revision": revision,
                    }
                }),
                before: revision,
                after: revision,
            },
            Err(why) => Called::refused(json!({
                "ok": false,
                "error": {
                    "code": "gate.denied",
                    "message": why,
                }
            })),
        };
        let _ = request.reply.send(called);
    }

    /// Switch the visible workspace when an assistant edit modified Schematic,
    /// PCB layout, or PCB floorplan objects, so the person sees the work live.
    fn follow_assistant_edit(&mut self, before: &sparksmith_core::Project) {
        let after = self.engine.project();
        match workspace_target_for_edit(before, after) {
            Some(super::Workspace::Pcb) => {
                if pcb_mode_for_edit(before, after) == Some(crate::pcb_editor::PcbMode::Floorplan) {
                    self.workspace = super::Workspace::Pcb;
                    self.pcb.set_mode(crate::pcb_editor::PcbMode::Floorplan);
                } else if self.workspace != super::Workspace::Pcb {
                    self.workspace = super::Workspace::Pcb;
                    self.pcb.set_3d(false);
                }
            }
            Some(super::Workspace::Schematic) => {
                if self.workspace != super::Workspace::Schematic {
                    self.workspace = super::Workspace::Schematic;
                }
            }
            Some(super::Workspace::Part) | None => {}
        }
    }

    /// Hold `request` as an Ask card about `question`.
    fn hold(&mut self, request: ToolRequest, question: Question) {
        self.hold_with_approvals(request, question, Vec::new());
    }

    /// Hold `request` as an Ask card about `question`, preserving any prior
    /// scoped single-use approvals for a `script` call.
    fn hold_with_approvals(
        &mut self,
        request: ToolRequest,
        question: Question,
        approved_once: Vec<crate::engine_worker::ApprovedQuestion>,
    ) {
        let conversation = &mut self.assistant.conversation;
        let id = conversation.next_id();
        let command = sparksmith_automation::session::metadata::find(&question.command)
            .map_or_else(|| question.command.clone(), |entry| entry.title.to_owned());
        conversation.push(Item::Ask(AskCard {
            id,
            command,
            why: question.why.clone(),
            paths: question.paths.clone(),
            answer: None,
        }));
        conversation.state = State::Waiting;
        self.assistant.held = Some(Held {
            request,
            ask: id,
            question,
            approved_once,
        });
    }

    /// The person's answer on Ask card `id`: Allow once, for this session
    /// or always (the entries asked about then run without asking), or Deny.
    fn assistant_answer(&mut self, ctx: &egui::Context, id: u64, allow: Allow) {
        let Some(held) = self.assistant.held.take_if(|held| held.ask == id) else {
            return;
        };
        if let Some(card) = self.assistant.conversation.ask_mut(id) {
            card.answer = Some(allow);
        }
        self.assistant.conversation.state = State::Running;
        let entries = held.question.command.split(", ").map(str::to_owned);
        let kind = Kind::of(&held.question);
        // Settings › AI's "once a session": the first Allow covers the rest.
        let session_rule = self
            .assistant
            .permissions
            .is_some_and(|p| kind.rule(&p) == Rule::Session);
        match allow {
            Allow::Session => self.assistant.allowed_session.extend(entries),
            Allow::Once if session_rule => self.assistant.allowed_session.extend(entries),
            Allow::Always => self.always_allow(kind),
            Allow::Once | Allow::Deny => {}
        }
        if allow != Allow::Deny {
            let is_script_verb = !held.request.run.as_ref().is_some_and(|r| r.entry)
                && held.request.verb == sparksmith_assist::verbs::SCRIPT;
            if is_script_verb {
                // NEVER re-run a script with blanket `allowed = true`: attach only
                // the single approved question token (on Allow::Once) so every
                // other nested `api.*` call still enforces its own permission rule.
                let mut approved_once = held.approved_once;
                if allow == Allow::Once && !session_rule {
                    approved_once.push(crate::engine_worker::ApprovedQuestion::from_question(
                        &held.question,
                    ));
                }
                self.run_chat_call_with_approvals(ctx, held.request, false, approved_once);
            } else {
                self.run_chat_call(ctx, held.request, true);
            }
        } else {
            let _ = held
                .request
                .reply
                .send(Called::refused(sparksmith_automation::gate::failure(
                    &held.question.denied(),
                )));
        }
    }

    /// The turn ended: close it, and add its summary card (computing heavy
    /// document diffs off the UI thread so ending or stopping never stalls).
    fn finish_turn(&mut self, ctx: &egui::Context, outcome: Outcome, history: Vec<Message>) {
        self.assistant.job = None;
        self.assistant.held = None;
        if let Some(asking) = self.assistant.asking.take()
            && let Some(card) = self.assistant.conversation.question_mut(&asking.card)
        {
            card.answer = Some(assistant::questions::Answered::Stopped);
        }
        self.assistant.history = history;
        self.assistant.persist_threads_if_configured();
        let Some(mut turn) = self.assistant.turn.take() else {
            return;
        };
        if let Ok((grant, _)) = self.chat_grant() {
            let path = self.files.path().map(std::path::Path::to_path_buf);
            let (_, engine, assistant) = self.window_for_assistant(None);
            assistant.session.lend(engine, path.as_deref(), |session| {
                let _ = session.call(
                    CallCx {
                        who: Principal::LocalAgent { grant: &grant },
                        asker: &mut NoOne,
                        verbose: false,
                        window: None,
                    },
                    call("project.turn_end", json!({"turn": turn.id})),
                );
            });
        }
        // The turn's own calls' changes, and others' made meanwhile apart
        // from them, each stretch compared on its own.
        turn.caught_up(self.engine.revision(), self.engine.document());
        if let Some(started) = self.frame_started {
            let delta_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            turn.metrics.record_ui_frame_stall_ms(delta_ms);
        }
        turn.metrics
            .record_user_undid(self.assistant.conversation.last_turn_undone);
        let stop_reason = match &outcome.end {
            End::Answered => "converged".to_owned(),
            End::Stopped => "user_stop".to_owned(),
            End::Limit { hit, .. } => match hit {
                sparksmith_assist::chat::Hit::Time | sparksmith_assist::chat::Hit::Silence => {
                    "timeout".to_owned()
                }
                _ => "max_steps".to_owned(),
            },
            End::CutOff(_) | End::Declined(_) | End::Failed(_) => "error".to_owned(),
        };
        self.assistant.conversation.last_stop_reason = Some(stop_reason.clone());
        let metrics = turn.metrics.finish(Some(stop_reason));
        let (ai_mode_hub, locked_sovereign) = self.effective_sovereign_policy();
        let ai_mode = match ai_mode_hub {
            sparksmith_assist::hub_review::AiPrivacyMode::EuSovereign => {
                sparksmith_assist::model::AiPrivacyMode::EuSovereign
            }
            sparksmith_assist::hub_review::AiPrivacyMode::EuHybrid => {
                sparksmith_assist::model::AiPrivacyMode::EuHybrid
            }
            sparksmith_assist::hub_review::AiPrivacyMode::Frontier => {
                sparksmith_assist::model::AiPrivacyMode::Frontier
            }
        };
        let config_dir = self.settings_window.ai.config_dir();
        let consent =
            super::settings_ai::resolve_telemetry_consent(config_dir.as_deref(), locked_sovereign);
        if sparksmith_assist::turn_metrics::can_send_turn_metrics(
            turn.provider,
            consent.metrics_only,
            locked_sovereign,
            ai_mode,
        ) && let (Some(ai_url), Some(registry_url)) = (
            turn.telemetry_ai_url.take(),
            turn.telemetry_registry_url.take(),
        ) {
            let hub_project = self.assistant.conversation.hub_project.clone();
            let project_snapshot = self.engine.project().clone();
            let check_settings = *self.engine.check_settings();
            spawn_turn_metrics_ping(
                ai_url,
                registry_url,
                hub_project,
                project_snapshot,
                check_settings,
                metrics,
            );
        }
        let id = self.assistant.conversation.next_id();
        if turn.own.is_empty() && turn.others.is_empty() {
            let card = summary_card_from_parts(
                id,
                turn.label,
                turn.revision,
                self.engine.revision(),
                0,
                &Value::Null,
                &outcome,
                &self.engine,
            );
            self.assistant.conversation.last_ai_revision = None;
            self.assistant.conversation.ended(card, &outcome.end);
        } else {
            // Immediately settle visible conversation state while diff runs off-thread.
            self.assistant.conversation.state = match &outcome.end {
                End::Answered => State::Idle,
                End::Stopped => State::Stopped,
                End::Limit { .. } => State::Idle,
                other => State::Error(other.to_string()),
            };
            let settings = *self.engine.check_settings();
            let after = self.engine.revision();
            if !self.engine_worker.start_turn_diff(
                ctx.clone(),
                self.engine.opening(),
                id,
                turn.own,
                turn.others,
                settings,
                turn.label,
                turn.revision,
                after,
                outcome,
            ) {
                self.assistant.conversation.state = State::Idle;
            }
        }
        // Refresh Sparksmith AI balance after every completed turn when signed in.
        self.refresh_ai_balance(ctx);
    }

    /// Select what the turn of summary `id` changed, as the person.
    fn assistant_show(&mut self, id: u64) {
        let Some(ids) = self
            .assistant
            .conversation
            .summary(id)
            .map(|card| card.show.clone())
        else {
            return;
        };
        let path = self.files.path().map(std::path::Path::to_path_buf);
        let (mut window, engine, assistant) = self.window_for_assistant(None);
        let shown = assistant.session.lend(engine, path.as_deref(), |session| {
            session.call(
                CallCx {
                    who: Principal::Person,
                    asker: &mut NoOne,
                    verbose: false,
                    window: Some(&mut window),
                },
                call("view.select", json!({"ids": ids})),
            )
        });
        if let Err(error) = shown {
            self.say(Level::Warning, error.message);
        }
    }
}

/// The summary card of a completed turn, from what `difference` found its own
/// calls changed.
#[allow(clippy::too_many_arguments)]
fn summary_card_from_parts(
    id: u64,
    label: String,
    before: u64,
    after: u64,
    steps: usize,
    difference: &Value,
    outcome: &Outcome,
    engine: &sparksmith_core::Engine,
) -> TurnSummary {
    let (lines, mut show) = change_lines(difference, engine);
    show.truncate(sparksmith_automation::view::MAX_SELECT);
    let findings = &difference["findings"];
    let new: Vec<&Value> = findings["new"].as_array().into_iter().flatten().collect();
    let issues_new = new.len() + findings["omitted"].as_u64().unwrap_or(0) as usize;
    let issues_resolved = findings["resolved"].as_object().map_or(0, |r| {
        r.values().filter_map(Value::as_u64).sum::<u64>() as usize
    });
    let end = match &outcome.end {
        End::Answered => None,
        End::Stopped => Some("Stopped by you.".to_owned()),
        other => Some(format!("{}.", capital(&other.to_string()))),
    };
    TurnSummary {
        id,
        label,
        changes: lines,
        others: Vec::new(),
        issues_new,
        issues_resolved,
        new_issues: dedup_issue_messages(
            new.iter().filter_map(|f| f["message"].as_str()),
            NAMED_ISSUES,
        ),
        usage: outcome.usage,
        before,
        after,
        steps,
        show,
        end,
        spend: Vec::new(),
        spend_has_usd: [false, false],
        limit: None,
    }
}

/// One line per collection `difference` changed ("Vias: 2 added"), and
/// the ids of the objects it added or changed that `engine` still has.
fn change_lines(difference: &Value, engine: &sparksmith_core::Engine) -> (Vec<String>, Vec<u64>) {
    let changes = &difference["changes"];
    let names = &difference["names"];
    let mut lines = Vec::new();
    let mut show = Vec::new();
    for (kind, word) in [
        ("added", "added"),
        ("changed", "changed"),
        ("removed", "removed"),
    ] {
        let Some(lists) = changes[kind].as_object() else {
            continue;
        };
        for (path, ids) in lists {
            let ids = ids.as_array().map(Vec::as_slice).unwrap_or_default();
            let named: Vec<&str> = ids
                .iter()
                .filter_map(|id| names[id.to_string()].as_str())
                .collect();
            let what =
                if !named.is_empty() && named.len() == ids.len() && ids.len() <= NAMED_OBJECTS {
                    named.join(", ")
                } else {
                    ids.len().to_string()
                };
            lines.push(format!("{}: {what} {word}", collection(path)));
            if kind != "removed" {
                show.extend(ids.iter().filter_map(Value::as_u64).filter(|id| {
                    sparksmith_automation::view::object_of(engine.project(), *id).is_some()
                }));
            }
        }
    }
    if changes["fields"].as_array().is_some_and(|f| !f.is_empty()) {
        lines.push("Project settings changed".to_owned());
    }
    (lines, show)
}

/// One difference from several in order (stretches of a turn): an object
/// added then changed is added, added then removed is gone, removed then
/// added is changed; names, fields and findings add up.
pub(crate) fn aggregate_differences(differences: impl Iterator<Item = Value>) -> Value {
    #[derive(Clone, Copy, PartialEq)]
    enum Was {
        Added,
        Changed,
        Removed,
    }
    let mut all: Vec<Value> = differences.collect();
    if all.len() < 2 {
        return all.pop().unwrap_or_default();
    }
    let mut seen: std::collections::BTreeMap<(String, String), (Value, Was)> = Default::default();
    let (mut fields, mut names, mut omitted) = (Vec::new(), serde_json::Map::new(), 0);
    let (mut new, mut new_omitted, mut resolved) = (Vec::new(), 0, serde_json::Map::new());
    for difference in &all {
        let changes = &difference["changes"];
        for (kind, was) in [
            ("added", Was::Added),
            ("changed", Was::Changed),
            ("removed", Was::Removed),
        ] {
            for (path, ids) in changes[kind].as_object().into_iter().flatten() {
                for id in ids.as_array().into_iter().flatten() {
                    let key = (path.clone(), id.to_string());
                    let then = seen.get(&key).map(|(_, then)| *then);
                    let now = match (then, was) {
                        (Some(Was::Added), Was::Removed) => {
                            seen.remove(&key);
                            continue;
                        }
                        (Some(Was::Added), _) => Was::Added,
                        (Some(Was::Removed), Was::Added) => Was::Changed,
                        _ => was,
                    };
                    seen.insert(key, (id.clone(), now));
                }
            }
        }
        for field in changes["fields"].as_array().into_iter().flatten() {
            if !fields.contains(field) {
                fields.push(field.clone());
            }
        }
        omitted += changes["omitted"].as_u64().unwrap_or(0);
        if let Some(more) = difference["names"].as_object() {
            names.extend(more.clone());
        }
        let findings = &difference["findings"];
        new.extend(findings["new"].as_array().into_iter().flatten().cloned());
        new_omitted += findings["omitted"].as_u64().unwrap_or(0);
        for (code, count) in findings["resolved"].as_object().into_iter().flatten() {
            let sum = resolved.get(code).and_then(Value::as_u64).unwrap_or(0);
            resolved.insert(code.clone(), json!(sum + count.as_u64().unwrap_or(0)));
        }
    }
    let mut changes = json!({});
    for ((path, _), (id, was)) in seen {
        let kind = match was {
            Was::Added => "added",
            Was::Changed => "changed",
            Was::Removed => "removed",
        };
        if let Some(list) = changes[kind][path.as_str()].as_array_mut() {
            list.push(id);
        } else {
            changes[kind][path.as_str()] = json!([id]);
        }
    }
    if !fields.is_empty() {
        changes["fields"] = json!(fields);
    }
    if omitted > 0 {
        changes["omitted"] = json!(omitted);
    }
    json!({
        "changes": changes,
        "names": names,
        "findings": {"new": new, "omitted": new_omitted, "resolved": resolved},
    })
}

/// A collection's path as a person reads it: "layout.tracks" is "Tracks".
fn collection(path: &str) -> String {
    let last = path.rsplit('.').next().unwrap_or(path);
    let words = match last {
        "instances" => "Parts".to_owned(),
        "items" if path.starts_with("drafts") => "Drafts".to_owned(),
        other => other.replace('_', " "),
    };
    capital(&words)
}

/// Deduplicate issue messages in first-seen order, appending `(×N)` when the
/// same message repeats, and cap at `limit` unique lines.
fn dedup_issue_messages<'a>(
    messages: impl IntoIterator<Item = &'a str>,
    limit: usize,
) -> Vec<String> {
    let mut counts: Vec<(&'a str, usize)> = Vec::new();
    for msg in messages {
        if let Some((_, count)) = counts.iter_mut().find(|(m, _)| *m == msg) {
            *count += 1;
        } else {
            counts.push((msg, 1));
        }
    }
    counts
        .into_iter()
        .take(limit)
        .map(|(msg, count)| {
            if count > 1 {
                format!("{msg} (×{count})")
            } else {
                msg.to_owned()
            }
        })
        .collect()
}

fn capital(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// True when `params` is a `"build"` plan confirmation card that carries no
/// plan summary in `why` and has no preceding prose text in the current turn.
fn is_blank_plan_confirmation(
    params: &sparksmith_automation::workflow::ask::AskParams,
    has_reply_prose: bool,
) -> bool {
    if has_reply_prose {
        return false;
    }
    if params.why.as_deref().is_some_and(|w| !w.trim().is_empty()) {
        return false;
    }
    params.questions.iter().any(|q| match &q.kind {
        sparksmith_automation::workflow::ask::Kind::Single { options, .. } => options
            .iter()
            .any(|o| o.value.eq_ignore_ascii_case("build")),
        _ => false,
    })
}

/// Whether non-floorplan PCB layout fields changed between `before` and `after`.
fn pcb_layout_changed(before: &sparksmith_core::Project, after: &sparksmith_core::Project) -> bool {
    let instance_pcb_changed = instances_differ_in_pcb_fields(&before.instances, &after.instances);
    after.placements != before.placements
        || after.tracks != before.tracks
        || after.vias != before.vias
        || after.fills != before.fills
        || after.keepouts != before.keepouts
        || after.board_texts != before.board_texts
        || after.board_size != before.board_size
        || after.board_shape != before.board_shape
        || after.part_dimensions != before.part_dimensions
        || instance_pcb_changed
}

/// Which PCB mode an assistant edit targeted: `Floorplan` when only
/// `project.floorplan` changed (without changing tracks/vias/placements).
fn pcb_mode_for_edit(
    before: &sparksmith_core::Project,
    after: &sparksmith_core::Project,
) -> Option<crate::pcb_editor::PcbMode> {
    if pcb_layout_changed(before, after) {
        Some(crate::pcb_editor::PcbMode::Layout)
    } else if after.floorplan != before.floorplan {
        Some(crate::pcb_editor::PcbMode::Floorplan)
    } else {
        None
    }
}

/// Which workspace an assistant edit targeted: PCB layout and floorplan
/// (including per-part silkscreen `text_placements` and package `marking`
/// overrides) take precedence over schematic edits.
fn workspace_target_for_edit(
    before: &sparksmith_core::Project,
    after: &sparksmith_core::Project,
) -> Option<super::Workspace> {
    if pcb_layout_changed(before, after) || after.floorplan != before.floorplan {
        return Some(super::Workspace::Pcb);
    }
    let schematic_changed = after.sheets != before.sheets
        || after.occurrences != before.occurrences
        || after.wires != before.wires
        || after.labels != before.labels
        || after.junctions != before.junctions
        || instances_differ_outside_pcb_fields(&before.instances, &after.instances);
    schematic_changed.then_some(super::Workspace::Schematic)
}

fn instances_differ_in_pcb_fields(
    before: &[sparksmith_core::model::ComponentInstance],
    after: &[sparksmith_core::model::ComponentInstance],
) -> bool {
    after
        .iter()
        .any(|a| match before.iter().find(|b| b.id == a.id) {
            Some(b) => a.text_placements != b.text_placements || a.marking != b.marking,
            None => a.board_only,
        })
        || before
            .iter()
            .any(|b| b.board_only && !after.iter().any(|a| a.id == b.id))
}

fn instances_differ_outside_pcb_fields(
    before: &[sparksmith_core::model::ComponentInstance],
    after: &[sparksmith_core::model::ComponentInstance],
) -> bool {
    let eq_non_pcb = |a: &sparksmith_core::model::ComponentInstance,
                      b: &sparksmith_core::model::ComponentInstance| {
        a.id == b.id
            && a.ties == b.ties
            && a.component == b.component
            && a.designator == b.designator
            && a.properties == b.properties
            && a.representation == b.representation
            && a.physical == b.physical
            && a.unused_units == b.unused_units
            && a.no_connect == b.no_connect
            && a.functions == b.functions
            && a.part == b.part
            && a.pin_config == b.pin_config
            && a.board_only == b.board_only
            && a.population == b.population
            && a.bom_excluded == b.bom_excluded
            && a.placement_excluded == b.placement_excluded
    };
    before.len() != after.len()
        || before
            .iter()
            .zip(after.iter())
            .any(|(b, a)| !eq_non_pcb(a, b))
}

/// Decode a `view.render_snapshot` base64 PNG reply into an egui texture
/// retained in `ctx`'s temp data, returning `(managed_texture_id, width, height)`.
fn decode_snapshot_texture(
    ctx: &egui::Context,
    card_id: u64,
    result: &Value,
) -> Option<(u64, u32, u32)> {
    use base64::Engine as _;
    let b64 = result["png_base64"].as_str()?;
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let rgba = image::load_from_memory(&bytes).ok()?.to_rgba8();
    let (width, height) = rgba.dimensions();
    let color =
        egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], rgba.as_raw());
    let name = format!("mission-snapshot-{card_id}");
    let handle = ctx.load_texture(name, color, egui::TextureOptions::LINEAR);
    let managed_id = match handle.id() {
        egui::TextureId::Managed(id) => id,
        egui::TextureId::User(id) => id,
    };
    let key = egui::Id::unique(("mission-snapshot-tex", card_id));
    ctx.data_mut(|d| d.insert_temp(key, handle));
    Some((managed_id, width, height))
}

/// Spawn a detached, best-effort background thread (`"turn-metrics"`) to
/// compute the post-turn board scorecard and `POST /v1/telemetry/turn-metrics`
/// to `ai.sparksmith.io` (or `SPARKSMITH_AI_URL`).
///
/// Never blocks the UI thread and never surfaces network or keychain errors as
/// user-visible failures.
fn spawn_turn_metrics_ping(
    ai_url: String,
    registry_url: String,
    hub_project: Option<String>,
    project: sparksmith_core::Project,
    check_settings: sparksmith_core::layout::CheckSettings,
    mut metrics: sparksmith_assist::turn_metrics::TurnMetrics,
) {
    let _ = std::thread::Builder::new()
        .name("turn-metrics".into())
        .spawn(move || {
            let scorecard =
                sparksmith_assist::turn_metrics::compute_board_scorecard(&project, &check_settings);
            sparksmith_assist::turn_metrics::attach_board_scorecard(&mut metrics, scorecard);
            let Ok(Some(token)) = sparksmith_assist::model::keys::account_token_get(&registry_url)
            else {
                return;
            };
            let silence = sparksmith_assist::http::Silence {
                after: Some(sparksmith_assist::turn_metrics::DEFAULT_TURN_METRICS_TIMEOUT),
                set_in: "Settings › AI",
            };
            let _ = sparksmith_assist::turn_metrics::post_turn_metrics_with_project(
                &ai_url,
                &token,
                hub_project.as_deref(),
                &metrics,
                silence,
            );
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turn_is_labelled_by_its_message() {
        assert_eq!(
            turn_label("Add two vias\nnear U1"),
            "AI assistant: Add two vias"
        );
        let long = "x".repeat(LABEL_CHARS + 5);
        assert_eq!(
            turn_label(&long),
            format!("AI assistant: {}…", "x".repeat(LABEL_CHARS))
        );
    }

    #[test]
    fn collections_read_as_words() {
        assert_eq!(collection("vias"), "Vias");
        assert_eq!(collection("instances"), "Parts");
        assert_eq!(collection("drafts.items"), "Drafts");
        assert_eq!(collection("part_dimensions"), "Part dimensions");
    }

    #[test]
    fn kind_of_fails_closed_on_empty_unrecognized_or_mixed_commands() {
        let q = |command: &str, paths: Vec<String>| Question {
            command: command.to_owned(),
            class: sparksmith_core::Class::Ask,
            paths,
            why: String::new(),
        };
        // Empty or unknown entries must never vacuously classify as View/Edits.
        assert_eq!(Kind::of(&q("", Vec::new())), Kind::Files);
        assert_eq!(Kind::of(&q("unknown.command", Vec::new())), Kind::Files);
        assert_eq!(
            Kind::of(&q("view.open, unknown.command", Vec::new())),
            Kind::Files
        );
        // Mixing a library command with a file-writing Ask command must not downgrade to PublishLibrary.
        assert_eq!(
            Kind::of(&q("library.publish_to_folder, project.save", Vec::new())),
            Kind::Files
        );
        // Known pure commands still classify accurately.
        assert_eq!(Kind::of(&q("view.open", Vec::new())), Kind::View);
        assert_eq!(
            Kind::of(&q("view.open", vec!["/tmp/out.png".into()])),
            Kind::Files
        );
        assert_eq!(
            Kind::of(&q("library.publish_to_folder", Vec::new())),
            Kind::PublishLibrary
        );
    }

    #[test]
    fn duplicate_new_issues_collapse_with_counts() {
        let msgs = [
            "Unrouted connection on net GND",
            "Silkscreen overlaps pad",
            "Unrouted connection on net GND",
            "Unrouted connection on net GND",
            "Board outline missing",
        ];
        assert_eq!(
            dedup_issue_messages(msgs, 5),
            vec![
                "Unrouted connection on net GND (×3)",
                "Silkscreen overlaps pad",
                "Board outline missing",
            ]
        );
        assert_eq!(
            dedup_issue_messages(msgs, 2),
            vec![
                "Unrouted connection on net GND (×3)",
                "Silkscreen overlaps pad",
            ]
        );
    }

    #[test]
    fn blank_plan_confirmation_requires_why_or_prose() -> Result<(), Box<dyn std::error::Error>> {
        let blank: sparksmith_automation::workflow::ask::AskParams =
            serde_json::from_value(serde_json::json!({
                "title": "Ready to build?",
                "questions": [{
                    "id": "decision",
                    "title": "Proceed?",
                    "type": "single",
                    "recommended": "build",
                    "options": [
                        {"value": "build", "title": "Build it"},
                        {"value": "change", "title": "Change something"}
                    ]
                }]
            }))?;
        assert!(is_blank_plan_confirmation(&blank, false));
        assert!(!is_blank_plan_confirmation(&blank, true));

        let with_why: sparksmith_automation::workflow::ask::AskParams =
            serde_json::from_value(serde_json::json!({
                "title": "Ready to build?",
                "why": "- MCU: ESP32-S3\n- Power: USB-C + 3.3V LDO\n- 2-layer 50x40 mm",
                "questions": [{
                    "id": "decision",
                    "title": "Proceed?",
                    "type": "single",
                    "recommended": "build",
                    "options": [
                        {"value": "build", "title": "Build it"},
                        {"value": "change", "title": "Change something"}
                    ]
                }]
            }))?;
        assert!(!is_blank_plan_confirmation(&with_why, false));
        Ok(())
    }

    #[test]
    fn workspace_auto_follow_keeps_pcb_for_text_placement_and_marking_edits()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let engine = sparksmith_core::Engine::demo()?;
        let before = engine.project().clone();
        let mut after_text = before.clone();
        let inst = after_text.instances.first_mut().ok_or("no instance")?;
        inst.text_placements.insert(
            sparksmith_core::ids::GraphicId(1),
            sparksmith_core::model::TextPlacement {
                offset: sparksmith_core::units::PointNm::from_mm_f64_rounded([2.0, 1.0])?,
                turn: Default::default(),
                hidden: false,
            },
        );
        assert_eq!(
            workspace_target_for_edit(&before, &after_text),
            Some(super::super::Workspace::Pcb)
        );

        let mut after_prop = before.clone();
        let inst = after_prop.instances.first_mut().ok_or("no instance")?;
        inst.designator = "U99".into();
        assert_eq!(
            workspace_target_for_edit(&before, &after_prop),
            Some(super::super::Workspace::Schematic)
        );
        Ok(())
    }

    #[test]
    fn workspace_auto_follow_switches_to_floorplan_for_floorplan_only_edits()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let mut engine = sparksmith_core::Engine::demo()?;
        let before = engine.project().clone();
        let pt = |x: f64,
                  y: f64|
         -> Result<sparksmith_core::units::PointMm, Box<dyn std::error::Error>> {
            Ok(sparksmith_core::units::PointMm(
                sparksmith_core::units::PointNm::from_mm_f64_rounded([x, y])?,
            ))
        };
        engine.apply(
            engine.revision(),
            sparksmith_core::Operation::Plan(sparksmith_core::plan::PlanCommand::AreaAdd {
                layer: sparksmith_core::CopperLayer::Top,
                name: "Power".into(),
                points: vec![
                    pt(2.0, 2.0)?,
                    pt(18.0, 2.0)?,
                    pt(18.0, 18.0)?,
                    pt(2.0, 18.0)?,
                ],
                uses: vec![sparksmith_core::model::floorplan::AreaUse::Parts],
                function: Some("power".into()),
                members: Default::default(),
                pour_net: None,
                purpose: "Input power stage".into(),
                rationale: None,
            }),
        )?;
        let after = engine.project().clone();
        assert_eq!(
            workspace_target_for_edit(&before, &after),
            Some(super::super::Workspace::Pcb)
        );
        assert_eq!(
            pcb_mode_for_edit(&before, &after),
            Some(crate::pcb_editor::PcbMode::Floorplan)
        );
        Ok(())
    }

    #[test]
    fn mission_cards_auto_emit_from_tool_replies() -> crate::app::ax_harness::Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut ax = crate::app::ax_harness::Ax::with_engine(
            crate::file_ui::new_project()?.0,
            super::super::Workspace::Pcb,
        )?;
        let ctx = egui::Context::default();

        // 1. plan.sample_placements -> PlacementPickerCard
        ax.app.surface_mission_card(
            &ctx,
            "plan.sample_placements",
            &json!({
                "batch_evaluated": 48,
                "locked_preserved": 2,
                "options": [
                    {
                        "id": "option_a",
                        "label": "Compact Routing",
                        "rationale": "Shortest wirelength",
                        "metrics": {
                            "hpwl_mm": 124.5,
                            "crossing_count": 3,
                            "short_notes": 0,
                            "l4_clean_pass_prob": 0.94,
                            "score": 91.0
                        },
                        "plan": {"placements": []}
                    },
                    {
                        "id": "option_b",
                        "label": "Thermal Spread",
                        "rationale": "Wider spacing",
                        "metrics": {
                            "hpwl_mm": 141.0,
                            "crossing_count": 4,
                            "short_notes": 1,
                            "l4_clean_pass_prob": 0.87,
                            "score": 84.0
                        },
                        "plan": {"placements": []}
                    }
                ]
            }),
        );
        assert!(ax.app.assistant.conversation.items.iter().any(|it| matches!(
            it,
            Item::PlacementPicker(c) if c.options.len() == 2 && c.options[0].routability_pct == 94
        )));

        // 2. layout.autoroute -> AutorouteRepairCard
        ax.app.surface_mission_card(
            &ctx,
            "layout.autoroute",
            &json!({
                "report": {
                    "nets_total": 12,
                    "nets_routed": 11,
                    "nets_open": 1,
                    "findings_new": [],
                    "diagnostics": {
                        "portal_overflows": [{"portal": 1}],
                        "return_path_breaks": [],
                        "unsat_cores": [{
                            "conflicting_net_names": ["USB_DP", "USB_DN"],
                            "total_missing_mm": 0.35,
                            "summary": "Corridor bottleneck near U1"
                        }]
                    }
                }
            }),
        );
        assert!(ax.app.assistant.conversation.items.iter().any(|it| matches!(
            it,
            Item::AutorouteRepair(c) if c.open_nets == 1 && c.portal_overflows == 1 && c.conflict_cores.len() == 1
        )));

        // 3. view.render_snapshot -> VisualCritiqueFabCard
        ax.app.surface_mission_card(
            &ctx,
            "view.render_snapshot",
            &json!({
                "view": "pcb:3d",
                "png_base64": ""
            }),
        );
        assert!(
            ax.app
                .assistant
                .conversation
                .items
                .iter()
                .any(|it| matches!(it, Item::VisualCritiqueFab(c) if c.blocking_count == 0))
        );

        Ok(())
    }

    #[test]
    fn open_turn_records_describe_timings_and_scorecard_with_run_id()
    -> Result<(), Box<dyn std::error::Error>> {
        let ax = super::super::ax_harness::Ax::new(super::super::Workspace::Pcb)?;
        let run_id = ax.app.assistant.conversation.harness_run_id.clone();
        let mut turn = OpenTurn::new("t1".into(), "Route board".into(), &ax.app.engine)
            .with_telemetry(
                Some(run_id.clone()),
                1,
                Provider::SparksmithAccount,
                Some("http://127.0.0.1:4321/v1".into()),
                Some("https://hub.sparksmith.io".into()),
            );
        turn.metrics.record_describe("plan.propose");
        turn.metrics.record_describe("plan.propose");
        turn.metrics
            .record_entries_timing(&["layout.autoroute"], 850);
        turn.metrics.record_entries_timing(&["block.arrange"], 140);
        turn.metrics.record_entries_timing(&["project.issues"], 35);
        turn.metrics.record_ui_frame_stall_ms(11);
        turn.metrics.record_user_steered();
        turn.metrics.record_sandbox_winner_applied();
        let sc = sparksmith_assist::turn_metrics::compute_board_scorecard(
            ax.app.engine.project(),
            ax.app.engine.check_settings(),
        );
        turn.metrics.apply_board_scorecard(sc);
        let built = turn.metrics.finish(Some("converged".into()));
        built.check()?;
        assert_eq!(built.run_id.as_deref(), Some(run_id.as_str()));
        assert_eq!(built.turn, 1);
        assert_eq!(built.autoroute_ms, Some(850));
        assert_eq!(built.placement_ms, Some(140));
        assert_eq!(built.drc_ms, Some(35));
        assert_eq!(built.ui_frame_stall_ms, Some(11));
        assert_eq!(built.describe_counts.get("plan.propose"), Some(&2));
        assert_eq!(built.sandbox_winner_applied, Some(true));
        assert_eq!(built.user_steered, Some(true));
        assert_eq!(built.user_undid, Some(false));
        assert_eq!(built.stop_reason.as_deref(), Some("converged"));
        assert_eq!(built.unplaced_components, Some(sc.unplaced_components));
        Ok(())
    }

    #[test]
    fn spot_tool_shift_c_popover_composer_chips_and_removal_dark_and_light()
    -> Result<(), Box<dyn std::error::Error>> {
        use egui::accesskit::Role;
        use sparksmith_core::spatial::{
            SpatialHits, SpatialInstanceHit, SpatialQuery, SpatialView,
        };
        use sparksmith_core::units::PointNm;

        let viewport = egui::vec2(1280.0, 800.0);
        for dark in [false, true] {
            sparksmith_ui::theme::set_dark(dark);
            crate::spot_tool::reset_for_tests();

            let mut ax = super::super::ax_harness::Ax::new(super::super::Workspace::Pcb)?;
            ax.window = viewport;
            ax.settle();

            let before_project = serde_json::to_vec(ax.app.engine.project())?;

            // Shift+C arms the unified Spot Tool with AI Chat as the default mode.
            ax.key_with(egui::Key::C, egui::Modifiers::SHIFT);
            ax.settle();
            assert!(
                crate::spot_tool::is_armed(),
                "Shift+C must arm Spot Tool (dark={dark})"
            );
            assert_eq!(crate::spot_tool::mode(), crate::spot_tool::SpotMode::AiChat);

            // Simulate a captured PCB 2D spot over U1 and verify the inline popover.
            let mut hits = SpatialHits::empty(
                SpatialView::Layout,
                SpatialQuery::Point(PointNm::from_mm_f64_rounded([10.0, 10.0])?),
            );
            hits.active_layer = Some(sparksmith_core::CopperLayer::Top);
            hits.instances.push(SpatialInstanceHit {
                id: 7,
                designator: "U1".into(),
                distance_mm: 0.0,
            });
            crate::spot_tool::open_with_2d_hits(hits, egui::pos2(360.0, 260.0), None, None);
            ax.settle();

            assert!(ax.has(Role::RadioButton, "AI Chat"));
            assert!(ax.has(Role::RadioButton, "Team Note"));
            assert!(ax.has(Role::Button, "Add to chat"));
            assert!(ax.has(Role::Button, "Send"));

            // Toggle to Team Note and verify Team Note button appears, then toggle back.
            ax.click(Role::RadioButton, "Team Note")?;
            ax.settle();
            assert_eq!(
                crate::spot_tool::mode(),
                crate::spot_tool::SpotMode::TeamNote
            );
            assert!(ax.has(Role::Button, "Save team note"));

            ax.click(Role::RadioButton, "AI Chat")?;
            ax.settle();
            assert_eq!(crate::spot_tool::mode(), crate::spot_tool::SpotMode::AiChat);

            // Click "Add to chat" -> opens Assistant and attaches removable #1 chip!
            ax.click(Role::Button, "Add to chat")?;
            ax.settle();
            assert!(ax.app.assistant.open);
            assert_eq!(ax.app.assistant.snapshots.len(), 1);
            assert!(ax.has(Role::Button, "Snapshot #1 U1"));
            assert!(ax.has(Role::Button, "Remove snapshot #1"));

            // Verify zero clipping of the chip and Send button at 1280x800.
            let chip = ax.find(Role::Button, "Snapshot #1 U1")?;
            assert!(
                chip.rect.right() <= viewport.x && chip.rect.bottom() <= viewport.y,
                "snapshot chip clipped at 1280x800 (dark={dark}): {:?}",
                chip.rect
            );
            let send = ax.find(Role::Button, "Send")?;
            assert!(
                send.rect.bottom() <= viewport.y,
                "Send button clipped at 1280x800 (dark={dark}): {:?}",
                send.rect
            );

            // Click remove button -> chip clears cleanly.
            ax.click(Role::Button, "Remove snapshot #1")?;
            ax.settle();
            assert!(ax.app.assistant.snapshots.is_empty());
            assert!(!ax.has(Role::Button, "Snapshot #1 U1"));

            // Project must remain byte-for-byte unchanged (zero persistence!).
            let after_project = serde_json::to_vec(ax.app.engine.project())?;
            assert_eq!(
                before_project, after_project,
                "AI Chat snapshot flow must never mutate Project (dark={dark})"
            );
            crate::spot_tool::reset_for_tests();
        }
        sparksmith_ui::theme::set_dark(false);
        Ok(())
    }

    #[test]
    fn assistant_turn_undo_grouping_preserves_continuation_marks_and_splits_on_user_edit()
    -> Result<(), Box<dyn std::error::Error>> {
        use sparksmith_core::Operation;
        use sparksmith_core::schematic::SchematicCommand;

        let rename = |name: &str| {
            Operation::Schematic(SchematicCommand::RenameProject {
                name: name.to_owned(),
            })
        };

        let mut ax = super::super::ax_harness::Ax::new(super::super::Workspace::Pcb)?;
        let original_name = ax.app.engine.project().name.clone();
        let grant = sparksmith_automation::Grant::default();

        // Open an assistant turn via `project.turn_begin` on `assistant.session`.
        let begin_turn =
            |app: &mut App, label: &str| -> Result<String, Box<dyn std::error::Error>> {
                let mut grant_all = grant.clone();
                grant_all
                    .modules
                    .insert("project".into(), sparksmith_core::Class::Edit);
                let reply = app
                    .assistant
                    .session
                    .lend(&mut app.engine, None, |session| {
                        front::envelope(session.call(
                            CallCx {
                                who: Principal::LocalAgent { grant: &grant_all },
                                asker: &mut NoOne,
                                verbose: false,
                                window: None,
                            },
                            call("project.turn_begin", json!({"label": label})),
                        ))
                    });
                reply["result"]["turn"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("turn_begin failed: {reply}").into())
            };

        // Case 1: Uninterrupted turn mixing synchronous session call + two
        // background worker commits -> ALL fold into ONE undo step.
        let turn1 = begin_turn(&mut ax.app, "AI turn 1")?;
        {
            let mut grant_edit = grant.clone();
            grant_edit
                .modules
                .insert("project".into(), sparksmith_core::Class::Edit);
            let rev = ax.app.engine.revision();
            let mut sync_call = call(
                "project.apply",
                json!({
                    "expected_revision": rev,
                    "operation": rename("Step 1 (sync)")
                }),
            );
            sync_call.turn = Some(turn1.clone());
            let reply = ax
                .app
                .assistant
                .session
                .lend(&mut ax.app.engine, None, |session| {
                    front::envelope(session.call(
                        CallCx {
                            who: Principal::LocalAgent { grant: &grant_edit },
                            asker: &mut NoOne,
                            verbose: false,
                            window: None,
                        },
                        sync_call,
                    ))
                });
            assert_eq!(reply["ok"], true, "sync step failed: {reply}");
        }
        // Worker commit #1 within the same uninterrupted turn.
        let base_rev = ax.app.engine.revision();
        let mut fork1 = ax.app.engine.fork();
        fork1.apply(base_rev, rename("Step 2 (worker)"))?;
        ax.app.adopt_assistant_worker_edit(
            base_rev,
            fork1,
            "Rename project",
            Some(&turn1),
            Some("AI turn 1"),
        )?;

        // Worker commit #2 within the same uninterrupted turn.
        let base_rev = ax.app.engine.revision();
        let mut fork2 = ax.app.engine.fork();
        fork2.apply(base_rev, rename("Step 3 (worker)"))?;
        ax.app.adopt_assistant_worker_edit(
            base_rev,
            fork2,
            "Rename project",
            Some(&turn1),
            Some("AI turn 1"),
        )?;

        assert_eq!(ax.app.engine.project().name, "Step 3 (worker)");
        assert_eq!(ax.app.engine.undo_len(), 1);
        assert_eq!(
            ax.app.engine.undo_step().and_then(|s| s.label),
            Some("AI turn 1".to_owned()),
            "grouped turn must carry turn label"
        );
        // Single undo reverts ALL three tool calls in the uninterrupted turn.
        ax.app.engine.undo()?;
        assert_eq!(
            ax.app.engine.project().name,
            original_name,
            "one undo must revert the entire uninterrupted assistant turn"
        );
        assert!(
            !ax.app.engine.can_undo(),
            "no leftover undo steps from the uninterrupted assistant turn"
        );

        // Case 2: Intervening user edit between two worker tool calls of the
        // same turn breaks the continuation mark and stays a separate undo step.
        let turn2 = begin_turn(&mut ax.app, "AI turn 2")?;
        let base_rev = ax.app.engine.revision();
        let mut fork_a = ax.app.engine.fork();
        fork_a.apply(base_rev, rename("Turn 2 Part A"))?;
        ax.app.adopt_assistant_worker_edit(
            base_rev,
            fork_a,
            "Rename project",
            Some(&turn2),
            Some("AI turn 2"),
        )?;
        assert_eq!(ax.app.engine.project().name, "Turn 2 Part A");

        // Intervening user edit directly on the engine.
        let user_rev = ax.app.engine.revision();
        ax.app.engine.apply(user_rev, rename("Manual User Edit"))?;
        assert_eq!(ax.app.engine.project().name, "Manual User Edit");

        // Second worker commit in turn 2 must NOT fold across the user edit.
        let base_rev = ax.app.engine.revision();
        let mut fork_b = ax.app.engine.fork();
        fork_b.apply(base_rev, rename("Turn 2 Part B"))?;
        ax.app.adopt_assistant_worker_edit(
            base_rev,
            fork_b,
            "Rename project",
            Some(&turn2),
            Some("AI turn 2"),
        )?;
        assert_eq!(ax.app.engine.project().name, "Turn 2 Part B");

        // Undo 1: reverts only Turn 2 Part B -> lands on Manual User Edit.
        ax.app.engine.undo()?;
        assert_eq!(
            ax.app.engine.project().name,
            "Manual User Edit",
            "first undo must revert only the post-user-edit assistant call"
        );
        // Undo 2: reverts only Manual User Edit -> lands on Turn 2 Part A.
        ax.app.engine.undo()?;
        assert_eq!(
            ax.app.engine.project().name,
            "Turn 2 Part A",
            "second undo must revert the intervening user edit as its own step"
        );
        // Undo 3: reverts Turn 2 Part A -> lands on original state.
        ax.app.engine.undo()?;
        assert_eq!(ax.app.engine.project().name, original_name);
        assert!(!ax.app.engine.can_undo());
        Ok(())
    }

    #[test]
    fn assistant_refuses_whole_file_ops_in_coop_and_multiboard_and_routes_edits_through_reconciler()
    -> Result<(), Box<dyn std::error::Error>> {
        use sparksmith_assist::collab_client::{CollabSessionHandle, CollabWsFrame};
        use sparksmith_assist::project_sync::{
            LocalSyncRecord, SyncBoardSlug, SyncEntryName, SyncHash, SyncProjectRef,
            SyncPublisherSlug, SyncVisibility,
        };
        use sparksmith_core::collab::CollabRole;
        use std::sync::mpsc;

        let mut ax = super::super::ax_harness::Ax::new(super::super::Workspace::Pcb)?;
        let sha =
            SyncHash::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                .ok_or("sha")?;
        let pref = SyncProjectRef {
            publisher: SyncPublisherSlug::parse("alice").ok_or("pub")?,
            project: SyncEntryName::parse("coop-assist").ok_or("proj")?,
        };
        ax.app.project_sync.record = Some(LocalSyncRecord::new_for_board(
            pref.clone(),
            SyncBoardSlug::main(),
            sha,
            SyncVisibility::Private,
            None,
            false,
            100,
            false,
        ));

        let mut edit_grant = sparksmith_automation::Grant::default();
        edit_grant
            .modules
            .insert("project".into(), sparksmith_core::Class::Edit);
        edit_grant
            .modules
            .insert("schematic".into(), sparksmith_core::Class::Edit);
        let run_ctx = Some(crate::assistant::worker::RunCall {
            grant: edit_grant,
            turn: None,
            entry: false,
            dry_run: false,
        });

        // 1. Multi-board project refuses whole-file assistant `project.save`.
        let outgoing = ax.app.capture_board_view();
        let (_, view) = ax.app.project_workspace.add_board(
            "Sensor",
            Some("sensor"),
            &mut ax.app.engine,
            outgoing,
        )?;
        ax.app.restore_board_view(view);
        let (tx, rx) = mpsc::channel();
        ax.app.run_or_prepare(
            &ax.ctx,
            crate::assistant::worker::ToolRequest {
                verb: "act".into(),
                input: json!({"name": "project.save", "params": {}}),
                reply: tx,
                run: run_ctx.clone(),
            },
            true,
            1,
        );
        let save_reply = rx.try_recv()?;
        assert_eq!(save_reply.envelope["ok"], false);
        assert_eq!(
            save_reply.envelope["error"]["code"],
            "workspace.multiboard_file_op_refused"
        );

        // Switch back to a single-board workspace and attach a live Owner Co-op room.
        let mut ax2 = super::super::ax_harness::Ax::new(super::super::Workspace::Pcb)?;
        ax2.app.project_sync.record = Some(LocalSyncRecord::new_for_board(
            pref.clone(),
            SyncBoardSlug::main(),
            sha,
            SyncVisibility::Private,
            None,
            false,
            100,
            false,
        ));
        let (owner_handle, _ops_tx, _ev_tx, owner_out_rx) =
            CollabSessionHandle::for_test("room-assist", "sess-owner", CollabRole::Owner, sha, 0);
        ax2.app
            .attach_test_coop_room(owner_handle, pref.clone(), SyncBoardSlug::main(), sha);
        ax2.settle();

        // 2. Whole-file `project.open` is refused while Co-op Room is active.
        let (open_tx, open_rx) = mpsc::channel();
        ax2.app.run_or_prepare(
            &ax2.ctx,
            crate::assistant::worker::ToolRequest {
                verb: "act".into(),
                input: json!({"name": "project.open", "params": {"path": "/tmp/other.sparksmith"}}),
                reply: open_tx,
                run: run_ctx.clone(),
            },
            true,
            1,
        );
        let open_reply = open_rx.try_recv()?;
        assert_eq!(open_reply.envelope["ok"], false);
        assert_eq!(open_reply.envelope["error"]["code"], "coop.file_op_refused");

        // 3. Assistant `apply` edit routes through the single Co-op reconciler and broadcasts an Op frame!
        let rev = ax2.app.engine.revision();
        let (edit_tx, edit_rx) = mpsc::channel();
        ax2.app.run_or_prepare(
            &ax2.ctx,
            crate::assistant::worker::ToolRequest {
                verb: "apply".into(),
                input: json!({
                    "expected_revision": rev,
                    "operations": [{"op": "project.rename", "params": {"name": "Co-op AI Name"}}]
                }),
                reply: edit_tx,
                run: run_ctx.clone(),
            },
            true,
            1,
        );
        let edit_reply = edit_rx.try_recv()?;
        assert_eq!(edit_reply.envelope["ok"], true, "{}", edit_reply.envelope);
        assert_eq!(ax2.app.engine.project().name, "Co-op AI Name");
        let frame = owner_out_rx.try_recv()?;
        assert!(matches!(frame, CollabWsFrame::Op(_)));

        // 4. Read-only Viewer Co-op room refuses assistant `apply` BEFORE mutating `self.engine`!
        let (viewer_handle, _v_ops, _v_ev, v_out_rx) =
            CollabSessionHandle::for_test("room-assist", "sess-viewer", CollabRole::Viewer, sha, 0);
        ax2.app
            .attach_test_coop_room(viewer_handle, pref, SyncBoardSlug::main(), sha);
        ax2.settle();
        let before_name = ax2.app.engine.project().name.clone();
        let rev_v = ax2.app.engine.revision();
        let (v_edit_tx, v_edit_rx) = mpsc::channel();
        ax2.app.run_or_prepare(
            &ax2.ctx,
            crate::assistant::worker::ToolRequest {
                verb: "apply".into(),
                input: json!({
                    "expected_revision": rev_v,
                    "operations": [{"op": "project.rename", "params": {"name": "Viewer Hijack"}}]
                }),
                reply: v_edit_tx,
                run: run_ctx,
            },
            true,
            1,
        );
        let v_reply = v_edit_rx.try_recv()?;
        assert_eq!(v_reply.envelope["ok"], false);
        assert_eq!(
            v_reply.envelope["error"]["code"],
            "coop.read_only_or_paused"
        );
        assert_eq!(ax2.app.engine.project().name, before_name);
        assert!(v_out_rx.try_recv().is_err());
        Ok(())
    }

    /// D1: Both direct assistant chat AND `FromRun::Work` `project.save` /
    /// `project.save_as` must refuse BEFORE any disk I/O on single-board
    /// containers that require the full container writer:
    /// (a) custom board display name ("Controller Rev A"), and
    /// (b) single-board project with an embedded assembly.
    #[test]
    fn d1_refuses_incomplete_hosted_saves_before_disk_io_for_chat_and_workflow()
    -> Result<(), Box<dyn std::error::Error>> {
        use sparksmith_core::format::{AssemblyManifestEntry, PreservedEntry};
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, mpsc};

        let dir = tempfile::tempdir()?;
        let cases: &[(&str, bool)] = &[
            ("custom-board-name.sparksmith", false),
            ("embedded-assembly.sparksmith", true),
        ];

        for &(filename, with_assembly) in cases {
            let path = dir.path().join(filename);
            let mut ax = super::super::ax_harness::Ax::new(super::super::Workspace::Pcb)?;
            let engine = sparksmith_core::Engine::demo()?;
            let mut ws = super::super::workspace::ProjectWorkspace::single_from_engine(&engine);
            if with_assembly {
                ws.assemblies.push(AssemblyManifestEntry {
                    id: "sys".into(),
                    name: "Main System".into(),
                    path: "assemblies/system.json".into(),
                });
                ws.extra_entries.insert(
                    "assemblies/system.json".into(),
                    PreservedEntry::Text(Arc::from(
                        b"{\"format\":\"sparksmith-assembly\"}".as_slice(),
                    )),
                );
            } else {
                ws.rename_board("main", "Controller Rev A", None)?;
            }
            assert!(!ws.is_multi_board(), "{filename} should stay single-board");
            assert!(
                ws.needs_multi_board_io(&engine),
                "{filename} must require full container IO"
            );

            let multi = ws.to_multi_board_file(&engine);
            sparksmith_io::write_multi_board_project(&path, &multi)?;
            let original_bytes = std::fs::read(&path)?;

            let (reopened, identity) = sparksmith_io::open_multi_board_project(&path)?;
            let dk = ax.app.engine.project().stackup.dk_estimates.0.clone();
            let (loaded_ws, loaded_engine) =
                super::super::workspace::ProjectWorkspace::from_multi_board(
                    reopened, None, false, None, &dk,
                )?;
            ax.app.engine = loaded_engine;
            ax.app.project_workspace = loaded_ws;
            ax.app
                .files
                .adopt(&ax.app.engine, Some(path.clone()), Some(identity), false)?;
            assert!(
                !ax.app.project_workspace.is_multi_board(),
                "{filename}: reopened workspace is single-board"
            );
            assert!(
                ax.app
                    .project_workspace
                    .needs_multi_board_io(&ax.app.engine),
                "{filename}: reopened workspace needs full container IO"
            );
            assert!(!ax.app.host_file().container_complete);

            // 1. Direct assistant chat `project.save` and `project.save_as` refuse before disk I/O.
            let mut file_grant = sparksmith_automation::Grant::default();
            file_grant
                .modules
                .insert("files".into(), sparksmith_core::Class::Ask);
            let run_ctx = Some(crate::assistant::worker::RunCall {
                grant: file_grant,
                turn: None,
                entry: false,
                dry_run: false,
            });
            for entry_name in ["project.save", "project.save_as"] {
                let (tx, rx) = mpsc::channel();
                ax.app.run_or_prepare(
                    &ax.ctx,
                    crate::assistant::worker::ToolRequest {
                        verb: "act".into(),
                        input: json!({"name": entry_name, "params": {}}),
                        reply: tx,
                        run: run_ctx.clone(),
                    },
                    true,
                    1,
                );
                let reply = rx.try_recv()?;
                assert_eq!(
                    reply.envelope["ok"], false,
                    "{filename}/{entry_name}: {reply:?}"
                );
                assert_eq!(
                    reply.envelope["error"]["code"], "workspace.multiboard_file_op_refused",
                    "{filename}/{entry_name}: {reply:?}"
                );
                assert_eq!(
                    std::fs::read(&path)?,
                    original_bytes,
                    "{filename}/{entry_name}: file on disk must remain byte-identical"
                );
            }

            // 2. `FromRun::Work` calling `project.save` directly on the lent session
            //    must be refused inside `Session::host_allows` BEFORE any disk I/O!
            let (run_tx, run_rx) = mpsc::channel();
            let (ans_tx, _ans_rx) = mpsc::channel();
            let (control, _worker_ctl) = sparksmith_assist::chat::loop_control();
            ax.app.assistant.run = Some(crate::assistant::worker::RunJob {
                rx: run_rx,
                answers: ans_tx,
                cancel: Arc::new(AtomicBool::new(false)),
                control,
                guided: Arc::new(AtomicBool::new(false)),
                run: None,
                result_step: String::new(),
                waited: None,
                started_opening: ax.app.engine.opening(),
                started_undo_len: ax.app.engine.undo_len(),
            });
            let (work_reply_tx, work_reply_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();
            let alt_path = dir.path().join(format!("save-as-{filename}"));
            let alt_path_str = alt_path.display().to_string();
            run_tx.send(crate::assistant::worker::FromRun::Work(
                Box::new(move |session| {
                    let r1 = session.dispatch(json!({"command": "project.save", "params": {}}));
                    let r2 = session.dispatch(json!({
                        "command": "project.save",
                        "params": {"path": alt_path_str}
                    }));
                    let _ = work_reply_tx.send((r1, r2));
                }),
                done_tx,
            ))?;
            ax.app.serve_run(&ax.ctx);
            done_rx.try_recv()?;
            let (r1, r2) = work_reply_rx.try_recv()?;
            assert_eq!(
                r1["ok"], false,
                "{filename}: FromRun::Work save must refuse: {r1}"
            );
            assert_eq!(
                r2["ok"], false,
                "{filename}: FromRun::Work save_as must refuse: {r2}"
            );
            assert_eq!(
                std::fs::read(&path)?,
                original_bytes,
                "{filename}: file on disk must remain byte-identical after FromRun::Work"
            );
            assert!(
                !alt_path.exists(),
                "{filename}: save_as destination must not be created on refusal"
            );
            ax.app.assistant.run = None;
        }
        Ok(())
    }

    struct CapturedQuickAskCall {
        system: String,
        messages: Vec<(sparksmith_assist::model::Role, String)>,
        tool_count: usize,
        max_output_tokens: u32,
        reasoning: Option<sparksmith_assist::model::reasoning::Reasoning>,
    }

    struct QuickAskMockBackend {
        replies: Arc<std::sync::Mutex<std::collections::VecDeque<Result<String, String>>>>,
        captured: Arc<std::sync::Mutex<Vec<CapturedQuickAskCall>>>,
    }

    impl sparksmith_assist::model::ModelBackend for QuickAskMockBackend {
        fn label(&self) -> String {
            "quick-ask-mock".into()
        }

        fn send(
            &mut self,
            req: &sparksmith_assist::model::ModelRequest<'_>,
        ) -> sparksmith_assist::Result<sparksmith_assist::model::ModelReply> {
            let messages = req
                .messages
                .iter()
                .map(|m| {
                    let text = m
                        .content
                        .iter()
                        .filter_map(|p| match p {
                            Part::Text { text, .. } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("");
                    (m.role, text)
                })
                .collect();
            if let Ok(mut guard) = self.captured.lock() {
                guard.push(CapturedQuickAskCall {
                    system: req.system.to_owned(),
                    messages,
                    tool_count: req.tools.len(),
                    max_output_tokens: req.max_output_tokens,
                    reasoning: req.reasoning,
                });
            }
            let next = self
                .replies
                .lock()
                .ok()
                .and_then(|mut q| q.pop_front())
                .unwrap_or_else(|| Err("no scripted quick ask reply".into()));
            match next {
                Ok(text) => Ok(sparksmith_assist::model::ModelReply {
                    model: "mock-qa".into(),
                    content: vec![Part::text(text)],
                    stop: sparksmith_assist::model::StopReason::EndTurn,
                    usage: sparksmith_assist::usage::Usage::default(),
                    usage_estimated: false,
                    relay_meta: None,
                }),
                Err(why) => Err(sparksmith_assist::Error::Protocol(why)),
            }
        }

        fn count_prompt_tokens(
            &mut self,
            _: &sparksmith_assist::model::ModelRequest<'_>,
        ) -> sparksmith_assist::Result<Option<u64>> {
            Ok(None)
        }
    }

    fn install_quick_ask_mock(
        ax: &mut super::super::ax_harness::Ax,
        replies: Vec<Result<String, String>>,
    ) -> Arc<std::sync::Mutex<Vec<CapturedQuickAskCall>>> {
        let queue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from(
            replies,
        )));
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let q_c = Arc::clone(&queue);
        let c_c = Arc::clone(&captured);
        ax.app.assistant.model = Some(ChatModel {
            profile: sparksmith_assist::model::ModelProfile::openai_compatible("mock-qa", 32_768),
            connect: Arc::new(move || {
                Ok(Box::new(QuickAskMockBackend {
                    replies: Arc::clone(&q_c),
                    captured: Arc::clone(&c_c),
                })
                    as Box<dyn sparksmith_assist::model::ModelBackend>)
            }),
        });
        captured
    }

    #[test]
    fn quick_ask_multiturn_passes_clean_prior_messages_and_clear_resets_history()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut ax = super::super::ax_harness::Ax::new(super::super::Workspace::Pcb)?;
        let captured = install_quick_ask_mock(
            &mut ax,
            vec![
                Ok("LMR33620 and TPS562201 both fit 24V->3.3V.".into()),
                Ok("LMR33620 has lower quiescent current (24 uA vs 150 uA).".into()),
                Ok("Fresh side-quest answer.".into()),
            ],
        );

        // Seed Design thread history and record engine revision to assert strict isolation.
        ax.app.assistant.history.push(Message {
            role: sparksmith_assist::model::Role::User,
            content: vec![Part::text("Keep Design history untouched.")],
        });
        let design_history_before = ax.app.assistant.history.clone();
        let rev_before = ax.app.engine.revision();

        // Turn 1
        ax.app.assistant.chat_view = assistant::ChatView::QuickAsk;
        ax.app.assistant.quick_ask.composer = "Which 24V->3.3V buck is smallest?".into();
        ax.app.assistant_action(&ax.ctx, Action::SendQuickAsk);
        ax.until("quick ask turn 1 finishes", |a| {
            !a.app.assistant.quick_ask.running && a.app.assistant.quick_ask_job.is_none()
        })?;

        // Turn 2 follow-up: must pass clean Turn 1 (User, Assistant) + fresh Turn 2 digest/help.
        ax.app.assistant.quick_ask.composer = "Compare their quiescent current".into();
        ax.app.assistant_action(&ax.ctx, Action::SendQuickAsk);
        ax.until("quick ask turn 2 finishes", |a| {
            !a.app.assistant.quick_ask.running && a.app.assistant.quick_ask_job.is_none()
        })?;

        // ClearQuickAsk resets multi-turn history so Turn 3 starts fresh.
        ax.app.assistant_action(&ax.ctx, Action::ClearQuickAsk);
        assert!(ax.app.assistant.quick_ask.entries.is_empty());
        assert!(!ax.app.assistant.quick_ask.summarizing);

        ax.app.assistant.quick_ask.composer = "How do I lock a footprint?".into();
        ax.app.assistant_action(&ax.ctx, Action::SendQuickAsk);
        ax.until("quick ask turn 3 finishes", |a| {
            !a.app.assistant.quick_ask.running && a.app.assistant.quick_ask_job.is_none()
        })?;

        assert_eq!(ax.app.assistant.history, design_history_before);
        assert_eq!(ax.app.engine.revision(), rev_before);

        let calls = captured.lock().map_err(|_| "captured lock poisoned")?;
        assert_eq!(calls.len(), 3);

        // Turn 1: 1 message with fresh digest.
        assert_eq!(calls[0].system, assistant::threads::QUICK_ASK_SYSTEM_PROMPT);
        assert!(calls[0].tool_count > 0);
        assert_eq!(calls[0].messages.len(), 1);
        assert!(
            calls[0].messages[0]
                .1
                .contains("<project_digest read_only=\"true\">")
        );

        // Turn 2: [User(clean q1), Assistant(clean a1), User(fresh digest + q2)].
        assert_eq!(calls[1].system, assistant::threads::QUICK_ASK_SYSTEM_PROMPT);
        assert_eq!(calls[1].messages.len(), 3);
        assert_eq!(calls[1].messages[0].0, sparksmith_assist::model::Role::User);
        assert_eq!(calls[1].messages[0].1, "Which 24V->3.3V buck is smallest?");
        assert!(!calls[1].messages[0].1.contains("<project_digest"));
        assert!(!calls[1].messages[0].1.contains("<offline_help_hits>"));
        assert_eq!(
            calls[1].messages[1].0,
            sparksmith_assist::model::Role::Assistant
        );
        assert_eq!(
            calls[1].messages[1].1,
            "LMR33620 and TPS562201 both fit 24V->3.3V."
        );
        assert_eq!(calls[1].messages[2].0, sparksmith_assist::model::Role::User);
        assert!(
            calls[1].messages[2]
                .1
                .contains("<project_digest read_only=\"true\">")
        );
        assert!(
            calls[1].messages[2]
                .1
                .contains("Compare their quiescent current")
        );

        // Turn 3 after ClearQuickAsk: fresh 1-message request (no prior turns).
        assert_eq!(calls[2].messages.len(), 1);
        assert!(
            calls[2].messages[0]
                .1
                .contains("How do I lock a footprint?")
        );
        Ok(())
    }

    #[test]
    fn quick_ask_summarize_to_design_prefills_composer_distills_and_falls_back_cleanly()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut ax = super::super::ax_harness::Ax::new(super::super::Workspace::Pcb)?;
        let captured = install_quick_ask_mock(
            &mut ax,
            vec![
                Ok(
                    "- **Decision**: Use LMR33620ADDAR for 24V->3.3V (24 uA Iq).\n- **Action**: Replace U2 with LMR33620ADDAR and add 4.7 uH inductor."
                        .into(),
                ),
                Err("network unavailable".into()),
            ],
        );

        ax.app.assistant.history.push(Message {
            role: sparksmith_assist::model::Role::User,
            content: vec![Part::text("Existing Design turn.")],
        });
        let design_history_before = ax.app.assistant.history.clone();

        // 1. Single short completed entry (<= 360 chars) -> instant handoff with ZERO model calls.
        ax.app.assistant.chat_view = assistant::ChatView::QuickAsk;
        ax.app
            .assistant
            .quick_ask
            .push_question("Best 3.3V LDO?".into(), Vec::new());
        ax.app
            .assistant
            .quick_ask
            .finish("Use AP2112K-3.3 in SOT-23-5.".into(), None);

        ax.app
            .assistant_action(&ax.ctx, Action::SummarizeQuickAskToDesign);
        assert_eq!(ax.app.assistant.chat_view, assistant::ChatView::Design);
        assert!(!ax.app.assistant.quick_ask.summarizing);
        assert!(ax.app.assistant.quick_ask_summary_job.is_none());
        assert!(
            ax.app.assistant.job.is_none(),
            "must NOT auto-send into Design"
        );
        assert!(ax.app.assistant.composer.contains("AP2112K-3.3"));
        assert_eq!(
            captured.lock().map_err(|_| "lock poisoned")?.len(),
            0,
            "single short turn must transfer directly with zero network wait"
        );

        // 2. Multi-turn Quick Ask -> runs 1-shot allow_tools=false distillation job into composer.
        ax.app.assistant.chat_view = assistant::ChatView::QuickAsk;
        ax.app.assistant.composer.clear();
        ax.app
            .assistant
            .quick_ask
            .push_question("Need 24V input buck instead".into(), Vec::new());
        ax.app.assistant.quick_ask.finish(
            "Use LMR33620ADDAR (24V->3.3V, 24 uA Iq) with 4.7 uH inductor.".into(),
            None,
        );

        ax.app
            .assistant_action(&ax.ctx, Action::SummarizeQuickAskToDesign);
        assert!(ax.app.assistant.quick_ask.summarizing);
        assert!(ax.app.assistant.quick_ask_summary_job.is_some());
        ax.until("quick ask distillation finishes", |a| {
            !a.app.assistant.quick_ask.summarizing
                && a.app.assistant.quick_ask_summary_job.is_none()
        })?;

        assert_eq!(ax.app.assistant.chat_view, assistant::ChatView::Design);
        assert!(
            ax.app.assistant.job.is_none(),
            "must NOT auto-send into Design"
        );
        assert!(ax.app.assistant.composer.contains("LMR33620ADDAR"));
        assert_eq!(ax.app.assistant.history, design_history_before);

        // 3. Model error during summarization -> graceful deterministic fallback into composer.
        ax.app.assistant.chat_view = assistant::ChatView::QuickAsk;
        ax.app.assistant.composer.clear();
        ax.app
            .assistant_action(&ax.ctx, Action::SummarizeQuickAskToDesign);
        ax.until("quick ask fallback finishes", |a| {
            !a.app.assistant.quick_ask.summarizing
                && a.app.assistant.quick_ask_summary_job.is_none()
        })?;

        assert_eq!(ax.app.assistant.chat_view, assistant::ChatView::Design);
        assert!(
            ax.app.assistant.job.is_none(),
            "must NOT auto-send into Design"
        );
        assert!(
            ax.app
                .assistant
                .composer
                .contains("Summary from Quick Ask:")
        );
        assert!(ax.app.assistant.composer.contains("LMR33620ADDAR"));
        assert_eq!(ax.app.assistant.history, design_history_before);

        // Verify the distillation worker request invariants (no tools, <= 512 tokens, Reasoning::Low).
        let calls = captured.lock().map_err(|_| "lock poisoned")?;
        assert_eq!(calls.len(), 2);
        for call in calls.iter() {
            assert_eq!(
                call.system,
                assistant::threads::QUICK_ASK_SUMMARIZE_SYSTEM_PROMPT
            );
            assert_eq!(call.tool_count, 0, "summarization must run with tools: &[]");
            assert!(
                call.max_output_tokens <= 512,
                "summarization max_output_tokens {} must be <= 512",
                call.max_output_tokens
            );
            assert_eq!(
                call.reasoning,
                Some(sparksmith_assist::model::reasoning::Reasoning::Low)
            );
            assert_eq!(call.messages.len(), 1);
            assert!(call.messages[0].1.contains("Turn 1:"));
            assert!(call.messages[0].1.contains("Turn 2:"));
        }

        // 4. ClearQuickAsk cancels an in-flight summary job and resets `summarizing = false`.
        let (_tx, rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        ax.app.assistant.quick_ask_summary_job = Some(worker::QuickAskJob {
            rx,
            cancel: Arc::clone(&cancel),
        });
        ax.app.assistant.quick_ask.summarizing = true;
        ax.app.assistant_action(&ax.ctx, Action::ClearQuickAsk);
        assert!(cancel.load(std::sync::atomic::Ordering::Relaxed));
        assert!(ax.app.assistant.quick_ask_summary_job.is_none());
        assert!(!ax.app.assistant.quick_ask.summarizing);
        assert!(ax.app.assistant.quick_ask.entries.is_empty());
        Ok(())
    }

    /// `AUI-5`: Mission card "Generate Fab" must NEVER fall back to
    /// `fabrication.preflight` and falsely claim fabrication files were
    /// generated; every catalog entry referenced by mission cards must exist,
    /// unsaved projects must open Production Files with an explicit message,
    /// and blocked boards must refuse cleanly without writing a ZIP.
    #[test]
    fn mission_generate_fab_never_falsely_succeeds_without_real_export()
    -> super::super::ax_harness::Fallible {
        // Real catalog entry exists; fake `fabrication.generate` does not.
        assert!(
            sparksmith_automation::session::metadata::find("project.export_fabrication").is_some(),
            "project.export_fabrication must exist in automation catalog"
        );
        assert!(
            sparksmith_automation::session::metadata::find("fabrication.generate").is_none(),
            "fabrication.generate is not a real automation entry"
        );

        let mut ax = super::super::ax_harness::Ax::new(super::super::Workspace::Pcb)?;

        // 1. Unsaved project: must refuse cleanly, open Production Files, and
        //    never claim success or advance phase to Fabrication.
        let doc = ax.app.engine.to_file();
        ax.app.replace(doc, None, None, false, None);
        ax.app.assistant.conversation.upsert_visual_critique(
            crate::assistant::VisualCritiqueFabCard {
                id: 42,
                title: "Visual Self-Critique & Fabrication".to_owned(),
                snapshot: None,
                snapshot_caption: String::new(),
                items: Vec::new(),
                fab_summary: String::new(),
                blocking_count: 0,
                status_note: None,
            },
        );
        ax.app.assistant.conversation.active_phase = Some(DesignPhase::VisualCritique);

        ax.app.mission_generate_fab(42);
        assert!(
            ax.app.pcb.production_open(),
            "unsaved mission_generate_fab should open Production Files"
        );
        assert_ne!(
            ax.app.assistant.conversation.active_phase,
            Some(DesignPhase::Fabrication),
            "unsaved project must not advance phase to Fabrication"
        );
        let note = ax
            .app
            .assistant
            .conversation
            .visual_critique_fab_mut(42)
            .and_then(|c| c.status_note.clone())
            .unwrap_or_default();
        assert!(
            note.contains("No fabrication files were generated"),
            "expected explicit non-generation message, got: {note}"
        );
        assert!(
            !note.contains("fabrication.preflight"),
            "must never fall back to fabrication.preflight: {note}"
        );

        // 2. Saved project with blocking fabrication issues: export must fail
        //    honestly, write no ZIP, and keep active_phase != Fabrication.
        let dir = tempfile::tempdir()?;
        let saved_path = dir.path().join("blocked-board.sparksmith");
        let empty = sparksmith_core::Engine::default().to_file();
        sparksmith_io::write_project(&saved_path, &empty)?;
        ax.app
            .replace(empty, Some(saved_path.clone()), None, false, None);
        ax.app.assistant.conversation.upsert_visual_critique(
            crate::assistant::VisualCritiqueFabCard {
                id: 43,
                title: "Visual Self-Critique & Fabrication".to_owned(),
                snapshot: None,
                snapshot_caption: String::new(),
                items: Vec::new(),
                fab_summary: String::new(),
                blocking_count: 0,
                status_note: None,
            },
        );
        ax.app.assistant.conversation.active_phase = Some(DesignPhase::VisualCritique);

        ax.app.mission_generate_fab(43);
        assert!(
            !dir.path().join("blocked-board-fab.zip").exists(),
            "blocked board must not produce a fab ZIP"
        );
        assert_ne!(
            ax.app.assistant.conversation.active_phase,
            Some(DesignPhase::Fabrication),
            "blocked board must not advance phase to Fabrication"
        );
        let blocked_note = ax
            .app
            .assistant
            .conversation
            .visual_critique_fab_mut(43)
            .and_then(|c| c.status_note.clone())
            .unwrap_or_default();
        assert!(
            blocked_note.contains("blocked") || blocked_note.contains("Production Files"),
            "expected explicit refusal note, got: {blocked_note}"
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "assistant_tests.rs"]
mod assistant_tests;

#[cfg(test)]
#[path = "assistant_ask_tests.rs"]
mod assistant_ask_tests;

#[cfg(test)]
#[path = "beta2_ui_gates_tests.rs"]
mod beta2_ui_gates_tests;
