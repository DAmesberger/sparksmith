//! A workflow run in the chat (`docs/assistant-panel.md` §3–§5, slice W2).
//!
//! Accept and continue on a workflow card starts the run off the UI thread
//! ([`crate::assistant::worker::start_run`]) on the one runner
//! (`sparksmith_assist::workflow::runner`), on the model Settings › AI sets
//! up, under the chat's grant held to the workflow's reach. The run's calls
//! and its work on the chat's session come back here and run between frames
//! on the window's engine, through the chat's gate and Ask cards
//! ([`App::run_chat_call`]), in the one turn the run opens, so the whole run
//! undoes as one step. Its events become the cards in the transcript
//! ([`crate::workflow_cards`]); the person's answers, Stop and Undo run come
//! back from the cards' outbox. When the run ends, the model is told how it
//! ended and its result with the person's next message; Just chat tells the
//! model the card was declined.
use super::App;
use super::run_calls;
use crate::assistant::plugin_worker::{self, FromPlugin, PluginStart};
use crate::assistant::worker::{self, FromRun, RunStart};
use crate::assistant::{RunDone, State};
use crate::kit::severity::Level;
use crate::run_blocks::{RunAction, RunBlock};
use crate::workflow_cards::CardAction;
use sparksmith_assist::engine::{End, PluginOutcome};
use sparksmith_assist::model::{Budget, ModelProfile};
use sparksmith_assist::workflow::control::{ControlAnswer, ControlCard};
use sparksmith_assist::workflow::event::{OfferedBy, RunEnd, WorkflowEvent};
use sparksmith_assist::workflow::runner::WorkflowOutcome;
use sparksmith_assist::{AssistLibrary, RunConfig};
use sparksmith_generator_abi::step::Outcome;
use std::sync::Arc;
use std::sync::mpsc::TryRecvError;

/// Messages from a run handled per frame, so a flood cannot starve drawing.
const PER_FRAME: usize = 64;
/// Characters of a run's result the model is told; it reads more with the
/// verbs.
const RESULT_CHARS: usize = 4_000;
/// How a plugin run's id starts: its block's key follows.
const PLUGIN_RUN: &str = "plugin:";
/// Where plugin runs are kept, in the app's data folder.
const RUNS_FOLDER: &str = "runs";

fn plugin_run_id(key: u64) -> String {
    format!("{PLUGIN_RUN}{key}")
}

/// The run's model configuration: the run profile Settings › AI's model
/// selects (shipped or the person's own), the person's limits as `budget`
/// (the runner holds a budget the workflow declares within them), and the
/// plugin run limits the person set in Settings › Plugins, read now.
fn run_config(
    profile: ModelProfile,
    budget: Budget,
    config_dir: Option<&std::path::Path>,
) -> Result<RunConfig, String> {
    let shipped = AssistLibrary::locate().map_err(|e| e.to_string())?;
    let folder = config_dir.map(sparksmith_assist::profile::user_folder);
    let mut config =
        RunConfig::new(&shipped, profile, None, folder.as_deref()).map_err(|e| e.to_string())?;
    config.budget = budget;
    if let Some(dir) = config_dir {
        let file = sparksmith_assist::settings::user_file(dir);
        config.plugins = sparksmith_assist::settings::read(&file)
            .map_err(|e| e.to_string())?
            .plugins;
    }
    Ok(config)
}

/// How a run ended, for the model.
fn end_words(end: &RunEnd) -> String {
    match end {
        RunEnd::Done => "done".into(),
        RunEnd::Stopped => "stopped by the person; what completed stays".into(),
        RunEnd::Declined { step } => format!("declined by the person at {step}"),
        RunEnd::Limit { why } => format!("its limit was reached ({why})"),
        RunEnd::Failed { step, why } => format!("{step} failed: {why}"),
    }
}

/// `text` cut to [`RESULT_CHARS`], saying so.
fn cut(mut text: String) -> String {
    if text.len() > RESULT_CHARS {
        let mut end = RESULT_CHARS;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("… [cut: read the drafts with the tools]");
    }
    text
}

impl App {
    /// What the person chose on workflow cards: Accept and continue starts a run once
    /// the chat is free (until then it waits in the outbox), Just chat is
    /// told to the model, a run's answers and Stop reach the run, and Undo
    /// run takes the run back.
    pub(super) fn serve_cards(&mut self, ctx: &egui::Context) {
        let mut waiting = Vec::new();
        for action in std::mem::take(&mut self.workflow_cards.outbox) {
            match action {
                CardAction::Start {
                    card,
                    workflow,
                    inputs,
                    start_step,
                } => {
                    if self.assistant.job.is_some() || self.assistant.run.is_some() {
                        waiting.push(CardAction::Start {
                            card,
                            workflow,
                            inputs,
                            start_step,
                        });
                    } else {
                        self.workflow_cards.attach_from_inputs(&inputs);
                        self.assistant.attached_docs.clear();
                        self.assistant.follow = true;
                        self.start_run_from(ctx, &workflow, inputs, start_step);
                        if self.assistant.run.is_none() {
                            self.run_not_started(&card);
                        }
                    }
                }
                CardAction::JustChat { card } => {
                    // The card is gone: the keyboard goes back to the composer,
                    // never on to the canvas.
                    ctx.memory_mut(|m| m.request_focus(crate::assistant::Assistant::composer_id()));
                    if let Some(WorkflowEvent::Offered { title, .. }) =
                        self.workflow_cards.offered_event(&card, OfferedBy::Person)
                    {
                        self.assistant.notes.push(format!(
                            "The person chose Just chat on the workflow card \"{title}\": go on without the workflow."
                        ));
                    }
                }
                CardAction::Answer {
                    run,
                    answer: ControlAnswer::UndoRun,
                    ..
                } => self.undo_run(&run),
                CardAction::Answer { run, step, answer } => {
                    if let Some(job) = &self.assistant.run
                        && job.run.as_deref() == Some(run.as_str())
                    {
                        let _ = job.answers.send((step, answer));
                        self.assistant.conversation.state = State::Running;
                    }
                }
                CardAction::Stop { run } => {
                    if self
                        .assistant
                        .run
                        .as_ref()
                        .is_some_and(|job| job.run.as_deref() == Some(run.as_str()))
                    {
                        self.abort_all_assistant_work();
                    }
                }
                // The window carries these out when they are chosen.
                CardAction::Show { .. }
                | CardAction::PickFiles { .. }
                | CardAction::PickProject { .. }
                | CardAction::ConnectModel => {}
            }
        }
        self.workflow_cards.outbox.extend(waiting);
    }

    /// Accept and continue could not start the run (no model connected,
    /// say): the card asks again, so Accept and continue works once the
    /// cause is fixed, and the person is told why in Messages and a toast,
    /// never left at "Accepted" with nothing happening (Beta.2 QA
    /// BUG-S2-09).
    fn run_not_started(&mut self, card: &str) {
        let (why, inline_error) = match &self.assistant.conversation.state {
            State::NotSetUp(why) => (
                format!(
                    "it needs an AI model ({}). Connect one (Connect a model… in the Assistant, or Settings › AI), then choose Accept and continue again",
                    why.trim_end_matches('.')
                ),
                Some(format!(
                    "Cannot start without an AI model ({}). Connect a model in Settings › AI or sign in with Sparksmith, then try again.",
                    why.trim_end_matches('.')
                )),
            ),
            State::Error(why) => (why.clone(), Some(why.clone())),
            _ => return,
        };
        let title = self
            .workflow_cards
            .reopen_with_error(card, inline_error)
            .unwrap_or_else(|| "The workflow".to_owned());
        let line = format!("{title} did not start: {why}");
        self.messages.push(Level::Warning, &line, self.now);
        self.toast(
            Level::Warning,
            crate::refusal::clip(&line, crate::refusal::MAX_SHOWN),
            Vec::new(),
        );
    }

    /// Start workflow `workflow` from its beginning with the inputs its card gave.
    #[cfg_attr(not(test), allow(dead_code))]
    fn start_run(
        &mut self,
        ctx: &egui::Context,
        workflow: &str,
        inputs: serde_json::Map<String, serde_json::Value>,
    ) {
        self.start_run_from(ctx, workflow, inputs, None);
    }

    /// Start workflow `workflow` with the inputs its card gave and an optional
    /// [`sparksmith_assist::workflow::resume::StartStep`].
    fn start_run_from(
        &mut self,
        ctx: &egui::Context,
        workflow: &str,
        inputs: serde_json::Map<String, serde_json::Value>,
        start_step: Option<sparksmith_assist::workflow::resume::StartStep>,
    ) {
        let loaded = self
            .workflow_cards
            .listed()
            .iter()
            .find(|l| l.id == workflow && l.available())
            .and_then(|l| l.loaded.clone());
        let Some(loaded) = loaded else {
            self.assistant.conversation.state =
                State::Error(format!("The workflow {workflow} cannot run here"));
            return;
        };
        let (model, budget, permissions) = match self.chat_model() {
            Ok(chosen) => (
                chosen.model,
                // The runner holds a budget the workflow declares within the
                // person's limits, when they set any.
                sparksmith_assist::settings::run_budget(chosen.limits.as_ref()),
                chosen.permissions,
            ),
            Err(why) => {
                self.assistant.conversation.state = State::NotSetUp(why);
                return;
            }
        };
        self.assistant.permissions = Some(permissions);
        // A plugin run reaches what the app's plugin-run profile allows (held
        // to the plugin's own reach); a prompt workflow, what the chat does.
        let grant = if loaded.workflow.module.is_some() {
            self.plugin_grant()
        } else {
            self.chat_grant()
        };
        let ai_mode = self.assistant.conversation.ai_privacy_mode;
        let hub_project = self.assistant.conversation.hub_project.clone();
        let run_id = self.assistant.conversation.harness_run_id.clone();
        let started = grant
            .and_then(|(grant, _)| {
                let mut config = run_config(
                    model.profile.clone(),
                    budget,
                    self.settings_window.ai.config_dir().as_deref(),
                )?;
                config.ai_mode = Some(ai_mode);
                config.hub_project = hub_project.clone();
                let guided = self.assistant.conversation.mode.is_guided();
                let locked_sovereign = self.effective_sovereign_policy().1;
                let extended_telemetry = !locked_sovereign
                    && self
                        .settings_window
                        .ai
                        .config_dir()
                        .and_then(|dir| {
                            sparksmith_assist::settings::read(
                                &sparksmith_assist::settings::user_file(&dir),
                            )
                            .ok()
                        })
                        .is_some_and(|s| s.extended_telemetry);
                config.harness = sparksmith_assist::model::HarnessHeaders {
                    run_id: Some(run_id.clone()),
                    parent_run_id: None,
                    agent_role: Some(sparksmith_assist::model::AgentRole::Coordinator),
                    turn: Some(0),
                    app_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
                    outcome: None,
                    autonomy: Some(
                        self.assistant
                            .conversation
                            .mode
                            .autonomy_header()
                            .to_owned(),
                    ),
                    extended_telemetry,
                    stop_reason: None,
                    ..sparksmith_assist::model::HarnessHeaders::default()
                };
                Ok((grant, config, guided))
            })
            .and_then(|(grant, config, guided)| {
                let wake = ctx.clone();
                let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || wake.request_repaint());
                if loaded.workflow.module.is_some() {
                    return self.start_plugin(loaded, inputs, grant, config, model.connect, wake);
                }
                worker::start_run(
                    RunStart {
                        loaded,
                        inputs,
                        grant,
                        config,
                        guided,
                        start_step,
                    },
                    model.connect,
                    wake,
                )
            });
        match started {
            Ok(mut job) => {
                job.started_opening = self.engine.opening();
                job.started_undo_len = self.engine.undo_len();
                self.assistant.run = Some(job);
                self.assistant.conversation.state = State::Running;
            }
            Err(why) => self.assistant.conversation.state = State::Error(why),
        }
    }

    /// Start the plugin of `loaded` (a workflow with a module of its own) on
    /// the engine's host loop: one block in the chat, kept in a folder of
    /// the app's data folder ([`RUNS_FOLDER`]).
    fn start_plugin(
        &mut self,
        loaded: sparksmith_assist::workflow::Loaded,
        inputs: serde_json::Map<String, serde_json::Value>,
        grant: sparksmith_automation::Grant,
        config: RunConfig,
        connect: worker::Connect,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<worker::RunJob, String> {
        let title = loaded.workflow.title.clone();
        let mut block = RunBlock::new(&title);
        block.started = Some(std::time::Instant::now());
        let key = self.assistant.blocks.add(block);
        // The chat's meter counts this run's model use from here.
        self.assistant.conversation.usage = sparksmith_assist::chat::Use::default();
        // In the app's own folder, never the project's: a record holds
        // the model's replies.
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let data = self
            .assistant
            .data_dir
            .clone()
            .or_else(|| sparksmith_io::settings::UserDirs::data_from_env().ok());
        let folder = data
            .as_ref()
            .map(|data| data.join(RUNS_FOLDER).join(format!("run-{started}-{key}")));
        // Every run is a measurement: its log line goes beside `runs/`.
        let log = data
            .as_ref()
            .map(|data| data.join(sparksmith_assist::engine::measure::LOG_FILE));
        // The other plugins it may start as children.
        let children = self.child_plugins(&loaded.workflow.id);
        let mut job = plugin_worker::start_plugin_run(
            PluginStart {
                loaded,
                inputs,
                grant,
                config,
                folder,
                log,
                children,
            },
            connect,
            wake,
        )?;
        job.run = Some(plugin_run_id(key));
        self.assistant
            .conversation
            .items
            .push(crate::assistant::Item::Run(key));
        Ok(job)
    }

    /// The plugins (workflows with a module of their own) available here
    /// besides `id`: what a run of `id` may start as children. Its grant
    /// holds each to the parent's reach.
    fn child_plugins(&mut self, id: &str) -> Vec<sparksmith_assist::workflow::Loaded> {
        self.workflow_cards
            .listed()
            .iter()
            .filter(|l| l.id != id && l.available())
            .filter_map(|l| l.loaded.clone())
            .filter(|l| l.workflow.module.is_some())
            .collect()
    }

    /// What a plugin run sent.
    fn plugin_news(&mut self, ctx: &egui::Context, news: FromPlugin) {
        let Some(key) = self.plugin_key() else {
            return;
        };
        match news {
            FromPlugin::Started {
                title,
                layouts,
                documents,
                warning,
                folder,
            } => {
                if let Some(block) = self.assistant.blocks.get_mut(key) {
                    block.title = title;
                    block.set_layouts(&layouts);
                    block.pages.set_documents(documents);
                    block.warning = warning;
                    block.pages.set_folder(folder.clone());
                    block.folder = folder;
                }
                let title = self
                    .assistant
                    .blocks
                    .get(key)
                    .map(|b| b.title.clone())
                    .unwrap_or_default();
                self.assistant.notes.push(format!(
                    "The plugin run \"{title}\" started; the person follows it in its block."
                ));
            }
            FromPlugin::Rows(rows) => {
                self.assistant.blocks.apply(key, &rows);
                self.plugin_usage(key);
                self.refresh_ai_balance_throttled(ctx, std::time::Duration::from_secs(8));
                self.assistant.conversation.state = State::Running;
            }
            FromPlugin::ItemData { id, data } => {
                if let Some(block) = self.assistant.blocks.get_mut(key) {
                    block.set_item_data(id, data);
                }
            }
            FromPlugin::ChildStarted { n, layouts } => {
                if let Some(block) = self.assistant.blocks.get_mut(key) {
                    block.child_layouts(n, &layouts);
                }
            }
            FromPlugin::ChildRows { n, rows } => {
                if let Some(block) = self.assistant.blocks.get_mut(key) {
                    block.apply_child(n, &rows);
                }
                self.plugin_usage(key);
                self.refresh_ai_balance_throttled(ctx, std::time::Duration::from_secs(8));
            }
            FromPlugin::Waiting(ids) => {
                let publish_gate = if let Some(block) = self.assistant.blocks.get_mut(key) {
                    block.set_waiting(&ids);
                    block.waiting_publish()
                } else {
                    None
                };
                if let Some(gate) = publish_gate {
                    self.part_publish
                        .maybe_auto_open(super::part_publish_modal::PublishTarget {
                            block_key: key,
                            item_id: gate.item_id,
                            question: gate.question,
                            publish_summary: gate.publish_summary,
                            recommended: gate.recommended,
                            warnings: gate.warnings,
                        });
                } else {
                    self.part_publish.close_if_block(key);
                }
                self.assistant.conversation.state = State::Waiting;
            }
            // A call waits for the window: the block and the chat say so,
            // from the run's state; the run goes on by itself once free.
            FromPlugin::Window(why) => {
                let waits = why.is_some();
                if let Some(block) = self.assistant.blocks.get_mut(key) {
                    block.window = why;
                }
                self.assistant.conversation.state =
                    if waits { State::Window } else { State::Running };
            }
            FromPlugin::Note(text) => {
                if let Some(block) = self.assistant.blocks.get_mut(key) {
                    block.note(&text);
                }
            }
            FromPlugin::Done(result) => self.finish_plugin(ctx, key, *result),
        }
    }

    /// The chat's meter: what the run of block `key` used so far, its
    /// model requests and tokens from the record and the time since it
    /// started.
    fn plugin_usage(&mut self, key: u64) {
        let Some(block) = self.assistant.blocks.get(key) else {
            return;
        };
        let used = block.used;
        self.assistant.conversation.usage = sparksmith_assist::chat::Use {
            requests: used.requests,
            output_tokens: used.output_tokens,
            tokens: used.input_tokens.saturating_add(used.output_tokens),
            seconds: block.started.map_or(0.0, |s| s.elapsed().as_secs_f64()),
            usage_estimated: false,
            reported: sparksmith_assist::usage::Usage {
                input_tokens: used.input_tokens,
                output_tokens: used.output_tokens,
                ..Default::default()
            },
        };
    }

    /// The block key of the plugin run going on.
    fn plugin_key(&self) -> Option<u64> {
        self.assistant
            .run
            .as_ref()
            .and_then(|job| job.run.as_deref())
            .and_then(|run| run.strip_prefix(PLUGIN_RUN))
            .and_then(|key| key.parse().ok())
    }

    /// The plugin run of block `key` ended: the block folds to its summary
    /// with Undo run, and the model is told the summary and the result.
    fn finish_plugin(
        &mut self,
        ctx: &egui::Context,
        key: u64,
        result: Result<PluginOutcome, String>,
    ) {
        let job = self.assistant.run.take();
        self.assistant.held = None;
        self.assistant.new_held = None;
        self.files.cancel_run_new();
        if self.assistant.blocks.larger.is_some_and(|(k, _)| k == key) {
            self.assistant.blocks.larger = None;
        }
        self.part_publish.close_if_block(key);
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(why) => {
                if let Some(block) = self.assistant.blocks.get_mut(key) {
                    block.finish(Some(why.clone()), false);
                }
                self.assistant
                    .notes
                    .push(format!("The plugin run could not start: {why}"));
                self.assistant.conversation.state = State::Error(why);
                return;
            }
        };
        let (failed, stopped, result) = match &outcome.end {
            End::Ended(ended) => (
                None,
                ended.outcome == Outcome::Cancelled,
                cut(ended.result.clone()),
            ),
            End::Waiting => (
                Some("nobody was left to answer it".to_owned()),
                false,
                String::new(),
            ),
            End::Failed(why) => (Some(why.clone()), false, String::new()),
        };
        // The run's undo steps: its first turn's and one per checkpoint.
        let mut labels = vec![outcome.label.clone()];
        if let Some(block) = self.assistant.blocks.get(key) {
            labels.extend(block.labels.iter().cloned());
        }
        let base_undo_len = job.map_or(0, |j| {
            if j.started_opening == self.engine.opening() {
                j.started_undo_len
            } else {
                0
            }
        });
        let top = self.engine.undo_step().map(|s| s.line());
        let changed =
            self.engine.undo_len() > base_undo_len && top.is_some_and(|top| labels.contains(&top));
        if changed {
            let after = self.engine.revision();
            for label in labels {
                self.assistant.runs.push(RunDone {
                    run: plugin_run_id(key),
                    label,
                    after,
                    base_undo_len,
                });
            }
        }
        let summary = match self.assistant.blocks.get_mut(key) {
            Some(block) => {
                block.finish(failed.clone(), changed);
                block.summary().unwrap_or_default().to_owned()
            }
            None => String::new(),
        };
        // The run's model use counts in the conversation's.
        self.plugin_usage(key);
        let spent = self.assistant.conversation.usage.reported;
        self.assistant.conversation.spent.add(&spent);
        // From now on the block is what its record says.
        if let Err(why) = self.assistant.blocks.reread(key)
            && let Some(block) = self.assistant.blocks.get_mut(key)
        {
            block.note(&format!("The run's record could not be read back: {why}"));
        }
        self.assistant.conversation.state = if stopped { State::Stopped } else { State::Idle };
        let mut note = format!("The plugin run \"{}\" ended", outcome.label);
        match failed {
            Some(why) => note.push_str(&format!(": {why}.")),
            None => note.push_str(&format!(": {summary}.")),
        }
        if let Some(warning) = self
            .assistant
            .blocks
            .get(key)
            .and_then(|b| b.warning.clone())
        {
            note.push_str(&format!(" {warning}."));
        }
        if !result.is_empty() {
            note.push_str(&format!(" Its result: {result}"));
        }
        self.assistant.conversation.last_stop_reason = Some(match &outcome.end {
            End::Ended(ended) if ended.outcome == Outcome::Cancelled => "user_stop".to_owned(),
            End::Ended(_) => "converged".to_owned(),
            End::Waiting => "user_paused".to_owned(),
            End::Failed(_) => "error".to_owned(),
        });
        self.assistant.notes.push(note);
        self.refresh_ai_balance(ctx);
    }

    /// Esc puts an item open larger back in the chat, as it closes a
    /// dialog (`kit::dialog::keyboard`); a field being typed in keeps its
    /// own Esc. Taken before any canvas sees it.
    pub(super) fn larger_keys(&mut self, ctx: &egui::Context) {
        if self.assistant.blocks.larger.is_some()
            && !ctx.text_edit_focused()
            && crate::kit::dialog::keyboard(ctx, false)
                == Some(crate::kit::dialog::DialogAction::Cancel)
        {
            self.assistant.blocks.larger = None;
        }
    }

    /// What the person did in the run blocks: answers and Stop reach the
    /// run, Undo run takes it back.
    pub(super) fn serve_blocks(&mut self) {
        for action in std::mem::take(&mut self.assistant.blocks.outbox) {
            match action {
                RunAction::Waited { key, waited } => {
                    if let sparksmith_assist::engine::Waited::Did { id, .. } = &waited {
                        self.part_publish.close_if_answered(key, *id);
                    }
                    if self.plugin_key() == Some(key)
                        && let Some(sender) =
                            self.assistant.run.as_ref().and_then(|j| j.waited.as_ref())
                    {
                        let _ = sender.send(waited);
                        self.assistant.conversation.state = State::Running;
                    }
                }
                RunAction::Stop { key } => {
                    if self.plugin_key() == Some(key) {
                        self.part_publish.close_if_block(key);
                        self.abort_all_assistant_work();
                    }
                }
                RunAction::UndoRun { key } => self.undo_plugin_run(key),
                RunAction::ReviewPublish { key, id } => {
                    if let Some(gate) = self
                        .assistant
                        .blocks
                        .get(key)
                        .and_then(|block| block.publish_target(id))
                    {
                        self.part_publish
                            .open_for(super::part_publish_modal::PublishTarget {
                                block_key: key,
                                item_id: gate.item_id,
                                question: gate.question,
                                publish_summary: gate.publish_summary,
                                recommended: gate.recommended,
                                warnings: gate.warnings,
                            });
                    }
                }
            }
        }
    }

    /// What the run sent since the last frame: its events, its calls, its
    /// work on the chat's session and its end. Bounded by a 4 ms wall-clock
    /// frame budget so UI interaction never freezes.
    pub(super) fn serve_run(&mut self, ctx: &egui::Context) {
        self.serve_preparing(ctx);
        let started = std::time::Instant::now();
        for _ in 0..PER_FRAME {
            // The run waits for the call being made ready: nothing else
            // comes until it is answered.
            if self.preparing.is_some()
                || self.autoroute.is_assistant_running()
                || self.engine_worker.is_assistant_running()
            {
                return;
            }
            if self.assistant.held.is_some()
                || self.assistant.new_held.is_some()
                || self.assistant.save_held.is_some()
            {
                return;
            }
            let Some(job) = &self.assistant.run else {
                return;
            };
            let cancelled = job.cancel.load(std::sync::atomic::Ordering::Relaxed);
            let message = match job.rx.try_recv() {
                Ok(message) => message,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    FromRun::Done(Box::new(Err("the run ended without an answer".into())))
                }
            };
            match message {
                FromRun::Workflow(event) => self.run_event(ctx, &event),
                FromRun::ModelEvent(event) => {
                    if !cancelled {
                        let is_usage = matches!(event, sparksmith_assist::Event::Usage(_));
                        self.assistant.conversation.apply(event);
                        if is_usage {
                            self.refresh_ai_balance_throttled(
                                ctx,
                                std::time::Duration::from_secs(8),
                            );
                        }
                    }
                }
                FromRun::Tool(request) => {
                    if cancelled {
                        let _ = request.reply.send(sparksmith_assist::desk::Called::refused(
                            serde_json::json!({
                                "ok": false,
                                "error": {
                                    "code": "chat.stopped",
                                    "message": "Not run: the person stopped the run. Nothing was changed."
                                }
                            }),
                        ));
                    } else {
                        self.run_or_prepare(ctx, request, false, 1);
                    }
                }
                FromRun::Work(work, done) => {
                    if cancelled {
                        let _ = done.send(());
                    } else {
                        let coop_active = self.is_coop_room_active();
                        let multi_board = self.project_workspace.is_multi_board();
                        let needs_container_io =
                            self.project_workspace.needs_multi_board_io(&self.engine);
                        let pre_rev = self.engine.revision();
                        let pre_snapshot =
                            (coop_active || multi_board).then(|| self.engine.to_file());
                        let host = self.host_file();
                        let (_, engine, assistant) = self.window_for_assistant(None);
                        let ((), changes) = assistant.session.lend_file(engine, &host, work);
                        let has_file_open_or_new = changes.iter().any(|c| {
                            matches!(
                                c,
                                sparksmith_automation::FileChange::Opened { .. }
                                    | sparksmith_automation::FileChange::New { .. }
                            )
                        });
                        let has_file_save = changes
                            .iter()
                            .any(|c| matches!(c, sparksmith_automation::FileChange::Saved { .. }));
                        if coop_active
                            && (has_file_open_or_new
                                || has_file_save
                                || self.engine.revision() != pre_rev)
                        {
                            if let Some(snapshot) = pre_snapshot {
                                let _ = self.engine.replace_document(snapshot);
                                self.note_coop_engine_sync();
                            }
                            self.say(
                                crate::kit::severity::Level::Warning,
                                "Refused unguarded workflow mutation/file operation while a Co-op Room is active.",
                            );
                        } else if (multi_board && has_file_open_or_new)
                            || (needs_container_io && has_file_save)
                        {
                            if has_file_open_or_new && let Some(snapshot) = pre_snapshot {
                                let _ = self.engine.replace_document(snapshot);
                            }
                            self.say(
                                crate::kit::severity::Level::Warning,
                                "Refused whole-file workflow open/save while a multi-board or container-metadata project is active.",
                            );
                        } else {
                            self.file_changes(changes, true);
                        }
                        let _ = done.send(());
                    }
                }
                FromRun::CheckpointWaiting { step, summary } => {
                    self.assistant.conversation.active_checkpoint = Some((step, summary));
                    self.assistant.conversation.state = State::Waiting;
                    self.assistant.follow = true;
                    self.refresh_ai_balance_throttled(ctx, std::time::Duration::ZERO);
                }
                FromRun::Done(result) => self.finish_run(ctx, *result),
                FromRun::Plugin(news) => self.plugin_news(ctx, news),
            }
            if started.elapsed() >= crate::engine_worker::FRAME_DRAIN_BUDGET {
                ctx.request_repaint();
                return;
            }
        }
        // More are waiting: take them next frame.
        ctx.request_repaint();
    }

    fn run_event(&mut self, ctx: &egui::Context, event: &WorkflowEvent) {
        match event {
            WorkflowEvent::Started {
                run,
                workflow,
                steps,
                ..
            } => {
                if let Some(job) = &mut self.assistant.run {
                    job.run = Some(run.clone());
                }
                self.assistant
                    .conversation
                    .start_mission_workflow(workflow, steps);
            }
            WorkflowEvent::Step { step, .. } => {
                self.assistant.conversation.state = State::Running;
                self.assistant.conversation.set_mission_step_active(step);
                if matches!(step.as_str(), "floorplan_anchor_lock" | "anchor_lock") {
                    self.surface_anchor_lock_card();
                }
            }
            WorkflowEvent::StepDone { step, .. } => {
                self.assistant.conversation.set_mission_step_done(step);
                self.refresh_ai_balance_throttled(ctx, std::time::Duration::ZERO);
            }
            WorkflowEvent::Card { card, .. }
                if !matches!(
                    card,
                    ControlCard::Progress { .. }
                        | ControlCard::Meter { .. }
                        | ControlCard::Result { .. }
                ) =>
            {
                self.assistant.conversation.state = State::Waiting;
            }
            _ => {}
        }
        self.workflow_cards.event(event);
    }

    /// Run a call of the run, or, for the one entry made ready off the
    /// UI thread ([`run_calls::ROUTED`]), start making it ready on a fork;
    /// the call then runs on this thread with it ([`Self::serve_preparing`]).
    pub(super) fn run_or_prepare(
        &mut self,
        ctx: &egui::Context,
        request: crate::assistant::worker::ToolRequest,
        allowed: bool,
        attempts: u32,
    ) {
        if !run_calls::routed(&request) {
            return self.run_chat_call(ctx, request, allowed);
        }
        #[cfg(test)]
        let hold = self.hold_prepare.clone();
        match run_calls::start(
            ctx,
            &self.engine,
            request,
            allowed,
            attempts,
            #[cfg(test)]
            hold,
        ) {
            Ok(preparing) => self.preparing = Some(preparing),
            Err(request) => self.run_chat_call(ctx, *request, allowed),
        }
    }

    /// The call being made ready, once it is: run on this thread with its
    /// request ready, at the revision it was made at. A document that moved
    /// meanwhile has it made again on a new fork, [`run_calls::MAX_ATTEMPTS`]
    /// times at most; then, or when it could not be made, the call runs as
    /// before and says what it finds itself.
    fn serve_preparing(&mut self, ctx: &egui::Context) {
        let Some(done) = self.preparing.as_mut().and_then(run_calls::Preparing::poll) else {
            return;
        };
        let Some(preparing) = self.preparing.take() else {
            return;
        };
        match done {
            Ok(prepared) if prepared.revision == self.engine.revision() => {
                self.assistant.session.take_prepared(prepared);
                self.run_chat_call(ctx, preparing.request, preparing.allowed);
            }
            Ok(_) if preparing.attempts < run_calls::MAX_ATTEMPTS => {
                self.run_or_prepare(
                    ctx,
                    preparing.request,
                    preparing.allowed,
                    preparing.attempts + 1,
                );
            }
            _ => self.run_chat_call(ctx, preparing.request, preparing.allowed),
        }
    }

    /// The run ended: its result card's Undo run is kept, and the model is
    /// told how it ended, with its result.
    fn finish_run(&mut self, ctx: &egui::Context, result: Result<WorkflowOutcome, String>) {
        let Some(job) = self.assistant.run.take() else {
            return;
        };
        self.preparing = None;
        self.assistant.held = None;
        self.assistant.new_held = None;
        self.assistant.conversation.active_checkpoint = None;
        self.files.cancel_run_new();
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(why) => {
                self.assistant
                    .notes
                    .push(format!("The workflow you offered could not start: {why}"));
                self.assistant.conversation.state = State::Error(why);
                return;
            }
        };
        if let Some(run) = job.run {
            let base_undo_len = if job.started_opening == self.engine.opening() {
                job.started_undo_len
            } else {
                0
            };
            self.assistant.runs.push(RunDone {
                run,
                label: outcome.label.clone(),
                after: self.engine.revision(),
                base_undo_len,
            });
        }
        self.assistant.conversation.state = match outcome.end {
            RunEnd::Stopped => State::Stopped,
            _ => State::Idle,
        };
        let completed_ok = matches!(outcome.end, RunEnd::Done);
        for step in &mut self.assistant.conversation.mission_checklist {
            if step.state == crate::assistant::MissionStepState::Active {
                step.state = if completed_ok {
                    crate::assistant::MissionStepState::Done
                } else {
                    crate::assistant::MissionStepState::Pending
                };
            }
        }
        let mut note = format!(
            "The workflow run \"{}\" ended: {}.",
            outcome.label,
            end_words(&outcome.end)
        );
        if let Some(result) = outcome.results.get(&job.result_step) {
            note.push_str(&format!(" Its result: {}", cut(result.to_string())));
        }
        self.assistant.conversation.last_stop_reason = Some(match outcome.end {
            RunEnd::Done => "converged".to_owned(),
            RunEnd::Stopped => "user_stop".to_owned(),
            RunEnd::Limit { .. } => "max_steps".to_owned(),
            RunEnd::Declined { .. } => "user_stop".to_owned(),
            RunEnd::Failed { .. } => "error".to_owned(),
        });
        self.assistant.notes.push(note);
        self.refresh_ai_balance(ctx);
    }

    /// Undo run on a plugin run's block: each of the run's undo steps,
    /// newest first, while the design still stands where the run left it.
    fn undo_plugin_run(&mut self, key: u64) {
        let id = plugin_run_id(key);
        let done: Vec<&RunDone> = self.assistant.runs.iter().filter(|d| d.run == id).collect();
        let labels: Vec<String> = done.iter().map(|d| d.label.clone()).collect();
        let standing = done.first().is_some_and(|d| self.engine.still_at(d.after));
        let base_undo_len = done.first().map_or(0, |d| d.base_undo_len);
        if !standing {
            self.say(
                Level::Warning,
                "The run can't be undone from its block: the design changed since it ran",
            );
            return;
        }
        for _ in 0..labels.len() {
            if self.engine.undo_len() <= base_undo_len {
                break;
            }
            match self.engine.undo_step().map(|s| s.line()) {
                Some(top) if labels.contains(&top) => self.history(false),
                _ => break,
            }
        }
        self.assistant.runs.retain(|d| d.run != id);
        if let Some(block) = self.assistant.blocks.get_mut(key) {
            block.undo = false;
            block.note("Undone");
        }
    }

    /// Undo run on a result card: the run's one undo step, while the
    /// document still stands where the run left it.
    fn undo_run(&mut self, run: &str) {
        let undoable = self.assistant.runs.iter().any(|done| {
            done.run == run
                && self.engine.still_at(done.after)
                && self.engine.undo_step().map(|s| s.line()).as_deref() == Some(done.label.as_str())
        });
        if undoable {
            self.history(false);
        } else {
            self.say(
                Level::Warning,
                "The run can't be undone from its card: the design changed since it ran",
            );
        }
    }
}

#[cfg(test)]
#[path = "assistant_run_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "plugin_run_tests.rs"]
mod plugin_tests;

#[cfg(test)]
#[path = "part_design_tests.rs"]
mod part_design_tests;

#[cfg(test)]
#[path = "kicad_import_tests.rs"]
mod kicad_import_tests;

#[cfg(test)]
#[path = "library_mirror_tests.rs"]
mod library_mirror_tests;

#[cfg(test)]
#[path = "items_run_tests.rs"]
mod items_run_tests;
