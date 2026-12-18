//! Where the window offers workflows without a model (assistant slice C2,
//! `docs/assistant-panel.md` §3.2, §3.3): a palette entry per workflow,
//! generated from its data, a dropped file whose type a workflow's
//! `offer_when` names, and the Component start page's Create from
//! datasheet…, which offers the workflows that take a datasheet. Each puts
//! the workflow card in the chat ([`crate::workflow_cards`]); nothing starts
//! until the person chooses Accept and continue there (`app/assistant_run.rs`).
use super::App;
use super::command_palette::PaletteRow;
use crate::kit::severity::Level;
use crate::workflow_cards::{self, CardAction, PALETTE_PREFIX};
use sparksmith_assist::workflow::{Listed, Signal, offer};
use sparksmith_automation::WindowHost as _;
use sparksmith_automation::view::OpenParams;

/// The palette's workflow rows for `query`, each with its match score as
/// a command's: by the row's title, the workflow's id, and its summary and
/// intents as keywords.
pub(super) fn workflow_rows(listed: &[Listed], query: &str) -> Vec<(u32, PaletteRow)> {
    let q = query.trim().to_lowercase();
    workflow_cards::palette_rows(listed, query)
        .into_iter()
        .map(|row| {
            let id = row.id.strip_prefix(PALETTE_PREFIX).unwrap_or(&row.id);
            let keywords = listed
                .iter()
                .filter_map(|l| l.loaded.as_ref())
                .find(|loaded| loaded.workflow.id == id)
                .map(|loaded| {
                    let w = &loaded.workflow;
                    format!("{} {}", w.summary, w.intents.join(" "))
                })
                .unwrap_or_default();
            let score = sparksmith_core::help::match_score(&q, &row.title, id, &keywords, false);
            (
                score,
                PaletteRow {
                    id: row.id,
                    title: row.title,
                    icon: "assistant",
                    detail: row.detail,
                    shortcut: None,
                    enabled: row.enabled,
                    recent: false,
                },
            )
        })
        .collect()
}

impl App {
    /// A palette row chosen: when it is a workflow's, its card is shown
    /// and the answer is true.
    pub(super) fn run_workflow_row(&mut self, id: &str) -> bool {
        let Some(workflow) = id.strip_prefix(PALETTE_PREFIX) else {
            return false;
        };
        if let Err(why) =
            self.workflow_cards
                .offer_with(workflow, serde_json::Map::new(), "", Some(&self.engine))
        {
            self.messages.push(Level::Error, &why, self.now);
            self.toast(
                Level::Error,
                crate::refusal::clip(&why, crate::refusal::MAX_SHOWN),
                Vec::new(),
            );
        }
        true
    }

    /// Files dropped on the window this frame: a waiting datasheet field
    /// takes them, else a workflow that names their type is offered. A file
    /// nothing takes is said in a toast.
    /// Once a frame, before the chat draws: the cards added since the last
    /// frame join its transcript, and the chat opens for a new one.
    pub(super) fn workflow_frame(&mut self, ctx: &egui::Context) {
        let folder = self.project_folder();
        self.workflow_cards.set_project(folder);
        self.workflow_cards.refresh_board_progress(&self.engine);
        self.dropped_files(ctx);
        if std::mem::take(&mut self.part.datasheet_requested) {
            self.offer_datasheet_workflows();
        }
        self.workflow_cards.frame();
        if let Some((card, input, receiver)) = &self.workflow_pick
            && let Ok(paths) = receiver.try_recv()
        {
            let (card, input) = (card.clone(), input.clone());
            self.workflow_pick = None;
            self.workflow_cards.picked(&card, &input, paths);
        }
        if let Some((card, receiver)) = &self.project_pick
            && let Ok(path) = receiver.try_recv()
        {
            let card = card.clone();
            self.project_pick = None;
            if let Some(path) = path
                && let Some(why) = self.workflow_cards.project_picked(&card, path)
            {
                self.messages.push(Level::Info, &why, self.now);
                self.toast(
                    Level::Info,
                    crate::refusal::clip(&why, crate::refusal::MAX_SHOWN),
                    Vec::new(),
                );
            }
        }
        if let Some(receiver) = &self.kicad_pick {
            match receiver.try_recv() {
                Ok(Some(path)) => {
                    self.kicad_pick = None;
                    self.import_kicad_path(path);
                }
                Ok(None) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.kicad_pick = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(50));
                }
            }
        }
        self.poll_kicad_check(ctx);
        let mut surfaced = false;
        for key in self.workflow_cards.take_new() {
            self.assistant
                .conversation
                .push(crate::assistant::Item::Workflow(key));
            surfaced = true;
        }
        for key in self.workflow_cards.take_updated() {
            self.assistant.conversation.move_workflow_to_end(key);
            surfaced = true;
        }
        if surfaced {
            self.assistant.follow_end();
        }
        if std::mem::take(&mut self.workflow_cards.open_requested) {
            self.assistant.open = true;
            self.assistant.folded = false;
        }
    }

    /// Open the native file picker for `File › Import KiCad Project…`
    /// (`.kicad_pro`, `.kicad_pcb`, `.kicad_sch`).
    pub(super) fn start_import_kicad(&mut self) {
        if self.kicad_pick.is_none() {
            self.kicad_pick = Some(self.files.pick_kicad());
        }
    }

    /// A chosen KiCad project, board, or schematic file: its project is read
    /// off the UI thread first ([`check_kicad_project`]), saying so, and a
    /// project that cannot be read is refused at once with the reader's
    /// reason (Beta.2 QA BUG-S2-09); a readable one is offered to the
    /// KiCad import plugin ([`App::offer_kicad_import`]).
    pub(crate) fn import_kicad_path(&mut self, path: std::path::PathBuf) {
        let resolved = resolve_kicad_import_path(path);
        let name = file_name(&resolved);
        let (tx, rx) = std::sync::mpsc::channel();
        let wake = self.ctx.clone();
        let checked = resolved.clone();
        std::thread::spawn(sparksmith_core::library::standards::carried(move || {
            let result = check_kicad_project(&checked);
            let _ = tx.send((checked, result));
            wake.request_repaint();
        }));
        self.kicad_check = Some(rx);
        let line = format!("Reading the KiCad project {name}…");
        self.messages.push(Level::Info, &line, self.now);
        self.toast(Level::Info, line, Vec::new());
    }

    /// The answer of [`App::import_kicad_path`]'s read.
    fn poll_kicad_check(&mut self, ctx: &egui::Context) {
        let Some(receiver) = &self.kicad_check else {
            return;
        };
        let refused = match receiver.try_recv() {
            Ok((path, Ok(()))) => {
                self.kicad_check = None;
                self.offer_kicad_import(path);
                return;
            }
            Ok((path, Err(why))) => format!("Can't import {}: {why}", file_name(&path)),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                "Can't import the KiCad project: reading it stopped unexpectedly".to_owned()
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
                return;
            }
        };
        self.kicad_check = None;
        self.messages.push(Level::Error, &refused, self.now);
        self.toast(
            Level::Error,
            crate::refusal::clip(&refused, crate::refusal::MAX_SHOWN),
            Vec::new(),
        );
    }

    /// Hand a KiCad project that reads to the KiCad import pipeline
    /// (`kicad-import` workflow card in the assistant).
    pub(crate) fn offer_kicad_import(&mut self, resolved: std::path::PathBuf) {
        let refused = self.workflow_cards.drop_files(vec![resolved.clone()]);
        if !refused.is_empty() {
            let has_kicad_workflow = self
                .workflow_cards
                .listed()
                .iter()
                .any(|l| l.id == "kicad-import" && l.loaded.is_some());
            if has_kicad_workflow {
                let mut inputs = serde_json::Map::new();
                inputs.insert(
                    "project".into(),
                    serde_json::Value::Array(vec![serde_json::Value::String(
                        resolved.display().to_string(),
                    )]),
                );
                let name = resolved
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| resolved.display().to_string());
                if let Err(why) = self.workflow_cards.offer_with(
                    "kicad-import",
                    inputs,
                    &format!("You chose {name}."),
                    Some(&self.engine),
                ) {
                    self.messages.push(Level::Error, &why, self.now);
                    self.toast(
                        Level::Error,
                        crate::refusal::clip(&why, crate::refusal::MAX_SHOWN),
                        Vec::new(),
                    );
                }
            } else {
                for line in refused {
                    self.messages.push(Level::Info, &line, self.now);
                    self.toast(
                        Level::Info,
                        crate::refusal::clip(&line, crate::refusal::MAX_SHOWN),
                        Vec::new(),
                    );
                }
            }
        }
        for key in self.workflow_cards.take_new() {
            self.assistant
                .conversation
                .push(crate::assistant::Item::Workflow(key));
            self.assistant.follow_end();
        }
        for key in self.workflow_cards.take_updated() {
            self.assistant.conversation.move_workflow_to_end(key);
            self.assistant.follow_end();
        }
        if std::mem::take(&mut self.workflow_cards.open_requested) {
            self.assistant.open = true;
            self.assistant.folded = false;
        }
    }

    /// Offer `build-board` pre-selected to `start_step` in response to a
    /// natural-language continuation request in chat. Records the user's
    /// message before surfacing the workflow card so the card appears right
    /// below the message. Returns `true` if the card was offered.
    pub(super) fn offer_build_board_resume(
        &mut self,
        user_message: &str,
        start_step: sparksmith_assist::workflow::resume::StartStep,
    ) -> bool {
        let has_build_board = self.workflow_cards.listed().iter().any(|listed| {
            listed.id == sparksmith_assist::workflow::resume::BUILD_BOARD_WORKFLOW_ID
                && listed.available()
        });
        if !has_build_board {
            return false;
        }
        let why = match &start_step {
            sparksmith_assist::workflow::resume::StartStep::AutoDetect => {
                "Board analyzed — ready to continue from the detected stage.".to_owned()
            }
            sparksmith_assist::workflow::resume::StartStep::Stage(id) => {
                let title = sparksmith_assist::workflow::resume::stage_meta(id)
                    .map_or(id.as_str(), |stage| stage.title);
                format!("Pre-selected to continue from {title}.")
            }
        };
        let mut inputs = serde_json::Map::new();
        // Keep the user's message as steering notes when they gave extra
        // context beyond a short continuation command.
        if user_message.split_whitespace().count() > 6 {
            inputs.insert(
                "brief".to_owned(),
                serde_json::Value::String(user_message.to_owned()),
            );
        }
        if self
            .workflow_cards
            .offer_build_board_with_start(inputs, &why, Some(&self.engine), start_step)
            .is_err()
        {
            return false;
        }
        self.assistant.threads.maybe_auto_title_active(user_message);
        self.assistant
            .conversation
            .push(crate::assistant::Item::You {
                text: user_message.to_owned(),
                context: String::new(),
                attachments: Vec::new(),
                snapshots: Vec::new(),
            });
        self.assistant.composer.clear();
        let mut surfaced = false;
        for key in self.workflow_cards.take_new() {
            self.assistant
                .conversation
                .push(crate::assistant::Item::Workflow(key));
            surfaced = true;
        }
        for key in self.workflow_cards.take_updated() {
            self.assistant.conversation.move_workflow_to_end(key);
            surfaced = true;
        }
        if surfaced {
            self.assistant.follow_end();
        }
        if std::mem::take(&mut self.workflow_cards.open_requested) {
            self.assistant.open = true;
            self.assistant.folded = false;
        }
        self.assistant.conversation.state = crate::assistant::State::Idle;
        true
    }

    /// Create from datasheet…: the chat opens with the card of each
    /// workflow a datasheet (a PDF) offers; one already waiting stays.
    fn offer_datasheet_workflows(&mut self) {
        self.workflow_cards
            .signal(&Signal::Attachment(offer::PDF.to_owned()), "");
        self.assistant.open = true;
        self.assistant.folded = false;
    }

    /// What the person chose on a workflow card: Open in editor runs in the
    /// window, Choose… opens the picker; the rest goes to the run host
    /// (`app/assistant_run.rs`) through the cards' outbox.
    pub(super) fn workflow_card_action(&mut self, action: CardAction) {
        match action {
            CardAction::Show { call, params } if call == "view.open" => {
                let opened = serde_json::from_value::<OpenParams>(params)
                    .map_err(|e| e.to_string())
                    .and_then(|params| {
                        let (mut window, engine) = self.window_and_engine();
                        window.open(engine, &params).map_err(|e| e.message)
                    });
                if let Err(why) = opened {
                    self.messages.push(Level::Error, &why, self.now);
                    self.toast(
                        Level::Error,
                        crate::refusal::clip(&why, crate::refusal::MAX_SHOWN),
                        Vec::new(),
                    );
                }
            }
            CardAction::PickFiles {
                card,
                input,
                accept,
            } => {
                self.workflow_pick = Some((card, input, self.files.pick_files(&accept)));
            }
            CardAction::PickProject { card, picker } => {
                self.project_pick = Some((card, self.files.pick_project(&picker)));
            }
            CardAction::ConnectModel => {
                self.settings_window.ai.focus_connection();
                if !self.settings_window.is_open() {
                    self.settings_window.toggle();
                }
            }
            other => self.workflow_cards.outbox.push(other),
        }
    }

    fn dropped_files(&mut self, ctx: &egui::Context) {
        // A workflow may name the workspace shown (`offer_when`).
        let workspace = match self.workspace {
            crate::shell::Workspace::Part => "component",
            crate::shell::Workspace::Schematic => "schematic",
            crate::shell::Workspace::Pcb => "pcb",
        };
        self.workflow_cards.workspace(workspace);
        let paths: Vec<std::path::PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        });
        if paths.is_empty() {
            return;
        }
        for line in self.workflow_cards.drop_files(paths) {
            self.messages.push(Level::Info, &line, self.now);
            self.toast(
                Level::Info,
                crate::refusal::clip(&line, crate::refusal::MAX_SHOWN),
                Vec::new(),
            );
        }
    }
}

#[cfg(test)]
#[path = "workflow_host_tests.rs"]
mod tests;

/// Normalize a user-picked KiCad file (`.kicad_pro`, `.kicad_pcb`, or `.kicad_sch`)
/// to its sibling `.kicad_pro` when present so the `kicad-import` workflow picks
/// up the full project (board, schematic, rules).
/// The answer of a KiCad project's read: its path and whether it imports.
pub(super) type KicadCheck = std::sync::mpsc::Receiver<(std::path::PathBuf, Result<(), String>)>;

/// `path`'s file name as shown.
fn file_name(path: &std::path::Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Whether the KiCad project at `path` can be imported: it is a project
/// file (`.kicad_pro`, as the import takes), and its board, project file
/// and schematics read and parse ([`sparksmith_automation::kicad_import`],
/// bounded by the reader's own limits). The reason when not, as the
/// reader words it.
pub(crate) fn check_kicad_project(path: &std::path::Path) -> Result<(), String> {
    let project = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("kicad_pro"));
    if !project {
        return Err(
            "the import starts from a KiCad project file (.kicad_pro); none is beside this file"
                .into(),
        );
    }
    let source = sparksmith_automation::kicad_import::read(path)?;
    source.inventory().map(|_| ())
}

pub(crate) fn resolve_kicad_import_path(path: std::path::PathBuf) -> std::path::PathBuf {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if matches!(ext.as_deref(), Some("kicad_pcb" | "kicad_sch")) {
        let sibling = path.with_extension("kicad_pro");
        if sibling.is_file() {
            return sibling;
        }
        if let Some(parent) = path.parent()
            && let Ok(entries) = std::fs::read_dir(parent)
        {
            let mut pros = Vec::new();
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("kicad_pro"))
                {
                    pros.push(p);
                }
            }
            if pros.len() == 1
                && let Some(only) = pros.into_iter().next()
            {
                return only;
            }
        }
    }
    path
}
