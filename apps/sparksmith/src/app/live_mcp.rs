//! Live MCP (Help › Connect AI assistants…): an AI assistant edits the
//! project open in this window, on the window's engine and undo history.
//!
//! Off at every start. Turning it on opens `sparksmith_automation::live`'s
//! loopback endpoint with a new token; its requests run here, on the UI
//! thread at the start of a frame, through the same `Session::respond` the
//! CLI and headless MCP use, with the window as its `WindowHost`
//! (`window_host`): `view.select` and `view.open` steer this window. Changes
//! and view steering are refused while the person types,
//! drags or has a menu, dialog or review open; Ask-class requests wait for
//! Allow or Deny in the window. Each assistant edit is a toast with Undo and
//! a Messages line, and undoing one says it was the assistant's.
//!
//! The shape (a socket worker handing requests to the UI thread, refusals
//! while the editor is held, opt-in from Help) follows tangency-labs/pcbcraft
//! (MIT OR Apache-2.0); see ATTRIBUTION.md. The channel is Solidcraft's.
#[path = "live_export_review.rs"]
mod export_review;

use super::App;
use super::generator_wait::Waiting;
use crate::kit::{self, severity::Level, toast::ToastAction};
use sparksmith_automation::live::{self, Admitted, ControlRequest, Endpoint, Verdict};
use sparksmith_automation::{Mode, Question, Session};
use sparksmith_ui::{ui_kit, ui_kit::Button};
use std::collections::VecDeque;
use std::path::PathBuf;

/// What a person reads for an assistant's request: its catalog title
/// ("Add a via"), never its wire name (`layout.add_via`).
fn spoken(subject: &'static str) -> &'static str {
    sparksmith_core::Operation::entries()
        .chain(sparksmith_core::Query::ENTRIES)
        .chain(sparksmith_automation::Request::ENTRIES)
        .find(|entry| entry.name == subject)
        .map_or("a change", |entry| entry.title)
}

/// Requests answered per frame, so a flood cannot starve drawing.
const PER_FRAME: usize = 16;
/// Assistant edits remembered for labelling an undo (the engine's depth).
const REMEMBERED: usize = sparksmith_core::MAX_UNDO;

/// A request held for the person's Allow or Deny.
struct Held {
    request: ControlRequest,
    admitted: Admitted,
    question: Question,
    preflight: Option<export_review::Preflight>,
    /// `(opening, board_id)` captured when the request was admitted.
    opening: u64,
    board_id: Option<String>,
}

/// Where the endpoint listens and keeps its token, and whether requests see
/// the user's library sources; tests use no files.
#[derive(Clone, Copy)]
pub(super) struct Place {
    pub app: live::App,
    pub listen: live::Listen,
    pub user_sources: bool,
}

pub(super) struct LiveMcp {
    endpoint: Option<Endpoint>,
    /// The session requests run in, over the window's engine; it keeps the
    /// compact replies' baseline between requests.
    session: Session,
    /// What runs without asking (the gate's mode).
    mode: Mode,
    held: Option<Held>,
    /// The Connect AI assistants window is open.
    open: bool,
    /// Why turning on failed, shown in the window.
    failure: Option<String>,
    /// `(opening, revision)` pairs assistant edits made, newest last.
    edits: VecDeque<(u64, u64)>,
    place: Place,
    /// The online registry, kept for a session made when listening starts.
    online: Option<std::sync::Arc<dyn sparksmith_automation::session::online::OnlineSource>>,
}

impl Default for LiveMcp {
    fn default() -> Self {
        Self {
            endpoint: None,
            session: Session::lending(),
            mode: Mode::AutoAllowEdits,
            held: None,
            open: false,
            failure: None,
            edits: VecDeque::new(),
            place: Place {
                app: live::APP,
                listen: live::Listen::Default,
                user_sources: true,
            },
            online: None,
        }
    }
}

impl LiveMcp {
    pub fn toggle_window(&mut self) {
        self.open = !self.open;
    }
    pub fn is_open(&self) -> bool {
        self.open
    }
    pub fn close(&mut self) {
        self.open = false;
    }
    pub fn is_on(&self) -> bool {
        self.endpoint.is_some()
    }
    /// The online registry `library.search` reaches with `src:online`.
    pub fn set_online(
        &mut self,
        online: Option<std::sync::Arc<dyn sparksmith_automation::session::online::OnlineSource>>,
    ) {
        self.online = online.clone();
        self.session.set_online(online);
    }
    /// Connections open now.
    pub fn connections(&self) -> usize {
        self.endpoint.as_ref().map_or(0, Endpoint::connections)
    }
    #[cfg(test)]
    pub fn endpoint(&self) -> Option<&Endpoint> {
        self.endpoint.as_ref()
    }
    #[cfg(test)]
    pub fn use_place(&mut self, place: Place) {
        self.place = place;
    }

    /// Record the current engine's document identifier as observed on the live
    /// session (e.g. after a Co-op reconciler update advances `Engine::opening()`
    /// in place on the same board).
    pub(super) fn session_observe_live(
        &mut self,
        engine: &mut sparksmith_core::Engine,
        host: &sparksmith_automation::HostFile,
    ) {
        self.session
            .lend_readonly(engine, host, |s| live::observe_document(s));
    }

    /// A request held for the person's answer, whose sender gave it up, is
    /// asked about no longer.
    fn drop_cancelled(&mut self) {
        self.held.take_if(|held| held.request.ticket.is_cancelled());
    }

    /// Another project or board was opened: invalidate live document
    /// observation and refuse any request held for the person's answer.
    pub fn document_opened(&mut self) {
        self.session.note_live_document_changed();
        if let Some(held) = self.held.take() {
            let refused = sparksmith_automation::gate::refusal(
                "live.stale_approval",
                held.admitted.subject(),
                "Another project or board was opened in the window. Nothing was done.",
                "Send the request again for the project or board open now.",
            );
            let _ = held
                .request
                .reply
                .send(sparksmith_automation::gate::failure(&refused));
        }
    }

    /// Listen, or stop: stopping refuses a held request and closes every
    /// connection.
    pub fn set_on(&mut self, ctx: &egui::Context, on: bool) {
        self.failure = None;
        if !on {
            if let Some(held) = self.held.take() {
                let _ = held
                    .request
                    .reply
                    .send(sparksmith_automation::gate::failure(
                        &held.question.denied(),
                    ));
            }
            self.endpoint = None;
            return;
        }
        if self.endpoint.is_some() {
            return;
        }
        let wake = ctx.clone();
        match Endpoint::start(self.place.app, self.place.listen, move || {
            wake.request_repaint()
        }) {
            Ok(endpoint) => {
                // Folder searches see the user's library sources, as in
                // the headless session.
                if self.place.user_sources {
                    self.session =
                        match sparksmith_automation::session::sources::Sources::from_env() {
                            Ok(sources) => Session::with_sources(
                                sparksmith_core::Engine::placeholder(),
                                sources,
                            ),
                            Err(_) => Session::lending(),
                        };
                }
                self.session.set_online(self.online.clone());
                self.endpoint = Some(endpoint);
            }
            Err(error) => self.failure = Some(format!("Could not start listening: {error}")),
        }
    }
}

/// The CLI the configuration starts: the one beside this app when it is
/// there, else whatever `sparksmith` the client's PATH finds.
fn cli_path() -> String {
    let name = if cfg!(windows) {
        concat!(sparksmith_core::product_short_name!(), ".exe")
    } else {
        sparksmith_core::product::SHORT_NAME
    };
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(name)))
        .filter(|path| path.is_file())
        .map_or_else(|| name.to_owned(), |path| path.display().to_string())
}

/// Folders an assistant may name paths in: the home folder, the temporary
/// folder and the open project's folder. Writing anywhere still asks.
fn folders(project: Option<&std::path::Path>) -> Vec<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    home.into_iter()
        .chain([std::env::temp_dir()])
        .chain(
            project
                .and_then(|p| p.parent())
                .map(std::path::Path::to_path_buf),
        )
        .filter(|folder| folder.is_absolute())
        .collect()
}

impl App {
    /// Why the person holds the window now, so an assistant's change waits.
    /// Typing in the assistant's composer is not working in the window
    /// (`docs/assistant-panel.md` §4.2).
    pub(super) fn live_busy(&mut self, ctx: &egui::Context) -> Option<String> {
        let composing = ctx.memory(|m| m.has_focus(crate::assistant::Assistant::composer_id()));
        let reviewing = self.part.review_mut().is_open()
            || self.schematic.review_mut().is_open()
            || self.pcb.review_mut().is_open();
        let reason = if self.live.held.is_some() {
            "The window is waiting for the person to answer another assistant request"
        } else if self.files.busy() || self.files.prompting() {
            "A file operation or file question is open in the window"
        } else if self.open_system_windows().contains(&true) {
            "A system window is open over the editor"
        } else if ctx.egui_wants_keyboard_input() && !composing {
            "The person is editing text in a field"
        } else if ctx.dragged_id().is_some() || ctx.input(|i| i.pointer.any_down()) {
            "The person is dragging in the window"
        } else if ctx.any_popup_open()
            || crate::context_menu::is_open(ctx)
            || self.palette.is_open()
            || self.settings_window.is_recording()
        {
            "A menu or the command palette is open in the window"
        } else if reviewing {
            "A review is open in the window"
        } else {
            return None;
        };
        Some(reason.to_owned())
    }

    /// Enforce Co-op Room read-only / paused authorization on live MCP calls
    /// before holding or running any document-mutating request.
    fn live_coop_refusal(&self, admitted: &Admitted) -> Option<serde_json::Value> {
        if !self.is_coop_room_active()
            || matches!(admitted.coop_action(), live::CoopAction::ReadOnly)
        {
            return None;
        }
        if self.project_sync.coop.is_read_only_viewer() {
            let refused = sparksmith_automation::gate::refusal(
                "collab.read_only",
                admitted.subject(),
                "Viewers have read-only access in this Co-op Room. Nothing was changed.",
                "Ask the room owner for editor access or leave the Co-op Room.",
            );
            return Some(sparksmith_automation::gate::failure(&refused));
        }
        if !self.project_sync.coop.is_editing_live() {
            let refused = sparksmith_automation::gate::refusal(
                "coop.read_only_or_paused",
                admitted.subject(),
                "Live MCP edits are refused while the Co-op Room is connecting or paused for resync. Nothing was changed.",
                "Wait for the Co-op Room to connect or resync from Sparksmith Hub.",
            );
            return Some(sparksmith_automation::gate::failure(&refused));
        }
        None
    }

    /// Answer the requests that arrived since the last frame, before the
    /// editors draw, so this frame shows what they did. Bounded by a 4 ms
    /// wall-clock budget so UI interaction never freezes.
    pub(super) fn serve_live(&mut self, ctx: &egui::Context) {
        self.live.drop_cancelled();
        let started = std::time::Instant::now();
        for _ in 0..PER_FRAME {
            let Some(request) = self.live.endpoint.as_ref().and_then(Endpoint::next) else {
                return;
            };
            // Its sender gave it up while it waited its turn.
            if request.ticket.is_cancelled() {
                continue;
            }
            request
                .started
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let busy = self.live_busy(ctx);
            let policy = live::grant(self.live.mode, folders(self.files.path()));
            let host = self.host_file();
            let (window, engine, live_mcp) = self.window_for_live(busy.clone());
            let verdict = live_mcp.session.lend_readonly(engine, &host, |s| {
                live::admit(s, &policy, &window, &request.method, &request.params)
            });
            match verdict {
                Verdict::Reply(mut reply) => {
                    if request.method == live::REVISION
                        && self.project_sync.coop.has_handle()
                        && let Some(result) = reply
                            .get_mut("result")
                            .and_then(serde_json::Value::as_object_mut)
                    {
                        result.insert("can_undo".into(), serde_json::json!(self.can_undo()));
                        result.insert("can_redo".into(), serde_json::json!(self.can_redo()));
                    }
                    let _ = request.reply.send(reply);
                }
                Verdict::Run(admitted) => {
                    if let Some(refused) = self.live_coop_refusal(&admitted) {
                        let _ = request.reply.send(refused);
                    } else {
                        self.run_live(ctx, request, admitted, busy, false);
                    }
                }
                Verdict::Ask(admitted, question) => {
                    if let Some(refused) = self.live_coop_refusal(&admitted) {
                        let _ = request.reply.send(refused);
                    } else {
                        let preflight = admitted.native_export().map(|review| {
                            export_review::Preflight::start(std::sync::Arc::clone(review), ctx)
                        });
                        let opening = admitted.opening();
                        let board_id = admitted.board_id().map(str::to_owned);
                        self.live.held = Some(Held {
                            preflight,
                            request,
                            admitted,
                            question,
                            opening,
                            board_id,
                        });
                    }
                }
            }
            if started.elapsed() >= crate::engine_worker::FRAME_DRAIN_BUDGET {
                ctx.request_repaint();
                return;
            }
        }
        // More are waiting: answer them next frame.
        ctx.request_repaint();
    }

    /// Run one admitted request on the window's engine and answer it, with
    /// `busy` why the person holds the window (none once they answered its
    /// question: `asked`). A change is the assistant's: a toast with Undo,
    /// and a Messages line. One that meets a running generator waits for it.
    pub(super) fn run_live(
        &mut self,
        ctx: &egui::Context,
        mut request: ControlRequest,
        mut admitted: Admitted,
        busy: Option<String>,
        asked: bool,
    ) {
        if let Some(refused) = self.live_coop_refusal(&admitted) {
            let _ = request.reply.send(refused);
            return;
        }
        if self.is_coop_room_active() {
            match admitted.coop_action() {
                live::CoopAction::ReadOnly => {}
                live::CoopAction::UnsupportedMutation => {
                    let refused = sparksmith_automation::gate::refusal(
                        "coop.unsupported_live_op",
                        admitted.subject(),
                        "This live MCP command cannot be replicated over a live Co-op Room; leave the Co-op Room first. Nothing was changed.",
                        "Use replicated operations or leave the Co-op Room first.",
                    );
                    let _ = request
                        .reply
                        .send(sparksmith_automation::gate::failure(&refused));
                    return;
                }
                live::CoopAction::Operations {
                    expected_revision,
                    operations,
                    batch,
                } => {
                    if admitted.opening() != self.engine.opening()
                        || admitted.board_id() != Some(self.project_workspace.active_board_id())
                    {
                        let code = if asked {
                            "live.stale_approval"
                        } else {
                            "stale_revision"
                        };
                        let refused = sparksmith_automation::gate::refusal(
                            code,
                            admitted.subject(),
                            "Another project or board became active after this request was admitted. Nothing was changed.",
                            "Read the active board's revision or subscribe again, then send the request for the board open now.",
                        );
                        let _ = request
                            .reply
                            .send(sparksmith_automation::gate::failure(&refused));
                        return;
                    }
                    if let Some(expected) = expected_revision
                        && let Err(stale) = self.engine.check_revision(expected)
                    {
                        let err = sparksmith_automation::front::from_diagnostic(stale.diagnostic());
                        let _ = request
                            .reply
                            .send(sparksmith_automation::gate::failure(&err));
                        return;
                    }
                    let evaluators = sparksmith_core::Evaluators {
                        footprint: Some(&sparksmith_solidcraft::footprint::SketchEvaluator),
                        board: crate::pcb_editor::board_shape::host_evaluator(),
                    };
                    if operations.len() > 1 {
                        let mut fork = self.engine.fork();
                        for op in &operations {
                            if let Err(err) =
                                fork.apply_hosted(fork.revision(), op.clone(), evaluators)
                            {
                                let diag =
                                    sparksmith_automation::front::from_diagnostic(err.diagnostic());
                                let _ = request
                                    .reply
                                    .send(sparksmith_automation::gate::failure(&diag));
                                return;
                            }
                        }
                    }
                    let propagates_shared = operations.iter().any(|op| {
                        op.area() == sparksmith_core::Area::Component
                            || matches!(
                                op,
                                sparksmith_core::Operation::Schematic(
                                    sparksmith_core::schematic::SchematicCommand::RenameProject { .. }
                                )
                            )
                    });
                    let mut outcomes = Vec::with_capacity(operations.len());
                    for op in operations {
                        match self.coop_apply_local_op(op) {
                            Ok(outcome) => outcomes.push(outcome),
                            Err(sparksmith_assist::collab_client::CollabError::Core(err)) => {
                                let diag =
                                    sparksmith_automation::front::from_diagnostic(err.diagnostic());
                                let _ = request
                                    .reply
                                    .send(sparksmith_automation::gate::failure(&diag));
                                return;
                            }
                            Err(sparksmith_assist::collab_client::CollabError::ReadOnly {
                                message,
                            }) => {
                                let refused = sparksmith_automation::gate::refusal(
                                    "collab.read_only",
                                    admitted.subject(),
                                    &message,
                                    "Ask the room owner for editor access or leave the Co-op Room.",
                                );
                                let _ = request
                                    .reply
                                    .send(sparksmith_automation::gate::failure(&refused));
                                return;
                            }
                            Err(err) => {
                                let refused = sparksmith_automation::gate::refusal(
                                    "coop.refused",
                                    admitted.subject(),
                                    &err.to_string(),
                                    "Check the Co-op Room status and retry.",
                                );
                                let _ = request
                                    .reply
                                    .send(sparksmith_automation::gate::failure(&refused));
                                return;
                            }
                        }
                    }
                    self.project_workspace.observe_active(&self.engine);
                    if propagates_shared {
                        self.project_workspace
                            .propagate_shared_library(&self.engine);
                    }
                    let after = self.engine.revision();
                    let reply = if batch {
                        let outcomes_json: Vec<serde_json::Value> = outcomes
                            .into_iter()
                            .filter_map(|o| serde_json::to_value(o).ok())
                            .collect();
                        serde_json::json!({
                            "ok": true,
                            "result": {
                                "revision": after,
                                "can_undo": self.can_undo(),
                                "can_redo": self.can_redo(),
                                "outcomes": outcomes_json,
                            }
                        })
                    } else {
                        let outcome_json = outcomes
                            .into_iter()
                            .next()
                            .and_then(|o| serde_json::to_value(o).ok())
                            .unwrap_or(serde_json::Value::Null);
                        serde_json::json!({
                            "ok": true,
                            "result": {
                                "revision": after,
                                "can_undo": self.can_undo(),
                                "can_redo": self.can_redo(),
                                "outcome": outcome_json,
                            }
                        })
                    };
                    let _ = request.reply.send(reply);
                    self.finish_live_edit_toast(admitted.subject());
                    return;
                }
                live::CoopAction::Undo { expected_revision }
                | live::CoopAction::Redo { expected_revision } => {
                    let redo = matches!(admitted.coop_action(), live::CoopAction::Redo { .. });
                    if admitted.opening() != self.engine.opening()
                        || admitted.board_id() != Some(self.project_workspace.active_board_id())
                    {
                        let code = if asked {
                            "live.stale_approval"
                        } else {
                            "stale_revision"
                        };
                        let refused = sparksmith_automation::gate::refusal(
                            code,
                            admitted.subject(),
                            "Another project or board became active after this request was admitted. Nothing was changed.",
                            "Read the active board's revision or subscribe again, then send the request for the board open now.",
                        );
                        let _ = request
                            .reply
                            .send(sparksmith_automation::gate::failure(&refused));
                        return;
                    }
                    if let Err(stale) = self.engine.check_revision(expected_revision) {
                        let err = sparksmith_automation::front::from_diagnostic(stale.diagnostic());
                        let _ = request
                            .reply
                            .send(sparksmith_automation::gate::failure(&err));
                        return;
                    }
                    let title = if redo {
                        self.project_sync.coop.redo_title()
                    } else {
                        self.project_sync.coop.undo_title()
                    };
                    let res = if redo {
                        self.coop_redo_local()
                    } else {
                        self.coop_undo_local()
                    };
                    match res {
                        Ok(0) => {
                            let refused = sparksmith_automation::gate::refusal(
                                if redo {
                                    "nothing_to_redo"
                                } else {
                                    "nothing_to_undo"
                                },
                                admitted.subject(),
                                if redo {
                                    "Nothing to redo in this Co-op Room."
                                } else {
                                    "Nothing to undo in this Co-op Room."
                                },
                                "Make a local Co-op edit first.",
                            );
                            let _ = request
                                .reply
                                .send(sparksmith_automation::gate::failure(&refused));
                        }
                        Ok(steps) => {
                            self.project_workspace.observe_active(&self.engine);
                            self.project_workspace
                                .propagate_shared_library(&self.engine);
                            let after = self.engine.revision();
                            let _ = request.reply.send(serde_json::json!({
                                "ok": true,
                                "result": {
                                    "revision": after,
                                    "can_undo": self.can_undo(),
                                    "can_redo": self.can_redo(),
                                    "steps": steps,
                                    "step": title.map(|t| serde_json::json!({"title": t})),
                                }
                            }));
                            let verb = if redo {
                                "AI assistant redid"
                            } else {
                                "AI assistant undid"
                            };
                            if let Some(title) = title {
                                self.say(Level::Info, format!("{verb}: {title}"));
                            }
                        }
                        Err(sparksmith_assist::collab_client::CollabError::ReadOnly {
                            message,
                        }) => {
                            let refused = sparksmith_automation::gate::refusal(
                                "collab.read_only",
                                admitted.subject(),
                                &message,
                                "Ask the room owner for editor access or leave the Co-op Room.",
                            );
                            let _ = request
                                .reply
                                .send(sparksmith_automation::gate::failure(&refused));
                        }
                        Err(err) => {
                            let refused = sparksmith_automation::gate::refusal(
                                "coop.refused",
                                admitted.subject(),
                                &err.to_string(),
                                "Check the Co-op Room status and retry.",
                            );
                            let _ = request
                                .reply
                                .send(sparksmith_automation::gate::failure(&refused));
                        }
                    }
                    return;
                }
            }
        }
        let before = self.engine.revision();
        let host = self.host_file();
        if busy.is_none()
            && !self.is_coop_room_active()
            && crate::engine_worker::is_heavy_live_call(&admitted, &request.params)
        {
            match self.engine_worker.start_live(
                ctx.clone(),
                self.engine.opening(),
                before,
                self.engine.fork(),
                host.clone(),
                request,
                admitted,
            ) {
                Ok(()) => return,
                Err(back) => {
                    let (req, adm) = *back;
                    request = req;
                    admitted = adm;
                }
            }
        }
        // An undo or redo says the step it took, as the person's own does.
        let history = match admitted.subject() {
            "project.undo" => Some(("AI assistant undid", self.engine.undo_step())),
            "project.redo" => Some(("AI assistant redid", self.engine.redo_step())),
            _ => None,
        };
        let _ = self.generators.take_met();
        let (mut window, engine, live_mcp) = self.window_for_live(busy);
        let (reply, changes) = live_mcp
            .session
            .lend_file(engine, &host, |s| live::run(s, &admitted, &mut window));
        // The file workflow takes on a file change with the engine.
        self.file_changes(changes, false);
        let now = self.engine.revision();
        if self.generators.take_met() && now == before {
            self.generators.hold(Waiting::Live {
                request,
                admitted: Box::new(admitted),
                asked,
            });
            return;
        }
        if now != before {
            self.project_workspace.observe_active(&self.engine);
            self.project_workspace
                .propagate_shared_library(&self.engine);
        }
        let _ = request.reply.send(reply);
        if now != before
            && let Some((done, step)) = history
        {
            if let Some(step) = step {
                self.say_step(done, step);
            }
        } else if now != before {
            self.finish_live_edit_toast(admitted.subject());
        }
    }

    pub(super) fn finish_live_edit_toast(&mut self, subject_name: &'static str) {
        let opening = self.engine.opening();
        let now = self.engine.revision();
        let subject = spoken(subject_name);
        self.live.edits.push_back((opening, now));
        while self.live.edits.len() > REMEMBERED {
            self.live.edits.pop_front();
        }
        self.say_with(
            Level::Info,
            format!("AI assistant edit: {subject}"),
            vec![ToastAction::Undo],
        );
    }

    /// Whether an undo now takes back an assistant edit.
    pub(super) fn live_edit(&self) -> bool {
        let opening = self.engine.opening();
        self.live
            .edits
            .iter()
            .any(|(o, r)| *o == opening && self.engine.still_at(*r))
    }

    /// The Connect AI assistants window and a held request's question.
    pub(super) fn live_windows(&mut self, ctx: &egui::Context) {
        self.live_question(ctx);
        if !self.live.open {
            return;
        }
        let mut on = self.live.is_on();
        let mut mode = self.live.mode;
        let (port, connections) = self
            .live
            .endpoint
            .as_ref()
            .map_or((0, 0), |e| (e.port(), e.connections()));
        let failure = self.live.failure.clone();
        let cli = cli_path();
        let config = live::client_config(&cli);
        let claude = format!(
            "claude mcp add {} -- \"{cli}\" mcp --live",
            sparksmith_core::product::SHORT_NAME
        );
        let mut copy = None;
        let closed = ui_kit::Window::new(
            egui::Id::unique("app-live-mcp"),
            "assistant",
            "Connect AI assistants",
        )
        .show_body(ctx, |ui| {
            kit::section(ui, "live-access", "Access", true, None, |ui| {
                kit::check(ui, "Let AI assistants edit this project", &mut on);
                if let Some(failure) = &failure {
                    kit::refusal(ui, failure);
                }
                let state = match (port, connections) {
                    (0, _) => "Off. Nothing listens.".to_owned(),
                    (port, 0) => format!("On, on this computer only (port {port}). No assistant connected."),
                    (port, 1) => format!("On, on this computer only (port {port}). 1 assistant connected."),
                    (port, n) => format!("On, on this computer only (port {port}). {n} assistants connected."),
                };
                kit::note(ui, &state);
                kit::choice_row(
                    ui,
                    "Runs without asking",
                    &mut mode,
                    &[
                        (Mode::AskEveryTime, "Reading only".to_owned()),
                        (Mode::AutoAllowEdits, "Reading and edits".to_owned()),
                        (Mode::AllowAll, "Everything except settings".to_owned()),
                    ],
                );
                kit::hint(
                    ui,
                    "Edits join your undo history. Exports and publishing ask you here; saving stays yours.",
                    "Opening, saving and starting projects stay yours: an assistant cannot do them. An assistant's change is refused while you type, drag or have a menu, dialog or review open. A new token is made each time you turn this on; it stays in a file only you can read.",
                );
            });
            kit::section(ui, "live-config", "Configuration", true, None, |ui| {
                kit::note(ui, "Add this server to your assistant's MCP settings:");
                ui.add(
                    egui::Label::new(egui::RichText::new(&config).monospace())
                        .wrap()
                        .selectable(true),
                );
                kit::actions(ui, |ui| {
                    if ui_kit::button(ui, "Copy", Button::Enabled(true)).clicked() {
                        copy = Some(config.clone());
                    }
                });
                kit::note(ui, "Claude Code:");
                ui.add(
                    egui::Label::new(egui::RichText::new(&claude).monospace())
                        .wrap()
                        .selectable(true),
                );
                kit::actions(ui, |ui| {
                    if ui_kit::button(ui, "Copy command", Button::Enabled(true)).clicked() {
                        copy = Some(claude.clone());
                    }
                });
                kit::hint(
                    ui,
                    "The server speaks MCP 2026-07-28 only.",
                    "Claude Code connects as it is. Codex needs its mcp_2026_07_28 feature and CODEX_MCP_PROTOCOL_VERSION=2026-07-28; OpenCode needs \"protocol\": \"2026-07-28\" on this server in its own settings. Clients that only speak older versions are told which version to use.",
                );
            });
        });
        if let Some(text) = copy {
            ctx.copy_text(text);
        }
        self.live.mode = mode;
        if on != self.live.is_on() {
            self.live.set_on(ctx, on);
        }
        if closed {
            self.live.open = false;
        }
    }

    /// A held request: Allow runs it (if the project has not moved), Deny
    /// tells the assistant so.
    fn live_question(&mut self, ctx: &egui::Context) {
        let Some(held) = &mut self.live.held else {
            return;
        };
        let question = &held.question;
        let mut answer = None;
        let closed = ui_kit::Window::new(
            egui::Id::unique("app-live-question"),
            "assistant",
            "AI assistant asks",
        )
        .show_body(ctx, |ui| {
            kit::value_row(ui, "Command", &question.command);
            for path in &question.paths {
                kit::value_row(ui, "Path", path);
            }
            if let (Some(preflight), Some(review)) =
                (&mut held.preflight, held.admitted.native_export())
            {
                preflight.show(ui, review);
            }
            let checked = held
                .preflight
                .as_ref()
                .is_none_or(export_review::Preflight::finished);
            kit::note(ui, &question.why);
            kit::actions(ui, |ui| {
                if ui_kit::button(ui, "Deny", Button::Enabled(true)).clicked() {
                    answer = Some(false);
                }
                if kit::primary(ui, "Allow", checked)
                    .on_disabled_hover_text("Waiting for the board check")
                    .clicked()
                {
                    answer = Some(true);
                }
            });
        });
        if let Some(allow) = if closed { Some(false) } else { answer } {
            self.live_answer(allow);
        }
    }

    /// The person's answer to the held request.
    fn live_answer(&mut self, allow: bool) {
        let Some(held) = self.live.held.take() else {
            return;
        };
        if allow {
            let active_opening = self.engine.opening();
            let active_board = self.project_workspace.active_board_id();
            if held.opening != active_opening || held.board_id.as_deref() != Some(active_board) {
                let refused = sparksmith_automation::gate::refusal(
                    "live.stale_approval",
                    held.admitted.subject(),
                    "Another project or board was opened in the window. Nothing was done.",
                    "Send the request again for the project or board open now.",
                );
                let _ = held
                    .request
                    .reply
                    .send(sparksmith_automation::gate::failure(&refused));
                return;
            }
            let ctx = self.ctx.clone();
            self.run_live(&ctx, held.request, held.admitted, None, true);
        } else {
            let _ = held
                .request
                .reply
                .send(sparksmith_automation::gate::failure(
                    &held.question.denied(),
                ));
            self.say(
                Level::Info,
                format!("Denied the AI assistant's {}", held.question.command),
            );
        }
    }

    /// The command a held request waits on.
    #[cfg(test)]
    fn live_held(&self) -> Option<&str> {
        self.live
            .held
            .as_ref()
            .filter(|held| {
                held.preflight
                    .as_ref()
                    .is_none_or(export_review::Preflight::finished)
            })
            .map(|held| held.question.command.as_str())
    }

    /// The application bar's pill while live MCP is on: it names whether an
    /// assistant is connected, opens the window, and its × turns access off.
    pub(super) fn live_indicator(&mut self, ui: &mut egui::Ui) {
        if !self.live.is_on() {
            return;
        }
        let text = match self.live.connections() {
            0 => "AI access on",
            _ => "AI assistant connected",
        };
        let pill = kit::pill(ui, Some(Level::Info), text);
        if pill.closed {
            self.live.set_on(ui.ctx(), false);
            self.say(Level::Info, "AI assistant access turned off");
        } else if pill.clicked {
            self.live.open = true;
        }
    }
}

#[cfg(test)]
#[path = "live_mcp_tests.rs"]
mod tests;
