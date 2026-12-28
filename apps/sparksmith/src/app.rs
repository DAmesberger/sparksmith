//! The desktop application: one engine, three editors and the file workflow.
//!
//! Editors and the 3D view never change the document themselves. They return
//! an [`Operation`], which [`App::apply`] sends through the engine, the same
//! path the CLI and MCP use. Long work (3D builds, file I/O, recovery) runs on
//! background threads and reports back with the input it was made from.
pub(crate) mod assembly_sync;
pub(crate) mod assistant_host;
mod assistant_run;
mod browser;
mod browser_catalog;
pub(crate) mod capture;
mod chrome;
mod command_dispatch;
mod command_palette;
pub(crate) mod e2ee_rotation;
pub(crate) mod firmware_export;
mod generator_wait;
pub(crate) mod help_sheet;
mod hub2_windows;
mod run_calls;

mod key_reveal;
mod list_prefs;
mod live_mcp;
mod open_timing;
pub(crate) mod part_publish;
pub(crate) mod part_publish_modal;
mod project_sync;
pub(crate) use project_sync::deep_link;
#[path = "project_thumbnails.rs"]
pub(crate) mod project_thumbnails;
#[path = "pcb_editor/resize_reroute.rs"]
mod resize_reroute;
mod settings_ai;
mod settings_window;
mod shortcut_sheet;
mod system_windows;
mod team_files_ui;
mod update_host;
pub(crate) mod welcome;
pub(crate) mod window_host;
pub(crate) mod window_state;
mod workflow_host;
pub(crate) mod workspace;

use crate::document_version::DocumentVersion;
use crate::file_ui::{self, Effect, FileUi};
use crate::kit::messages::Messages;
use crate::kit::severity::Level;
use crate::kit::toast::{ToastAction, ToastEvent, Toasts};
use crate::library_sources::{self, BundlePurpose, LibrarySources};
use crate::place_palette::PaletteEvent;
use crate::refusal::{self, Origin, Refused};
use crate::scene::{Display, ModelKey, SceneController};
use crate::shell::Workspace;
use crate::{part_editor, pcb_editor, schematic_editor, viewport};
use sparksmith_core::layout::fill::{FillCommand, RefillTarget, StoredFill};
use sparksmith_core::{Engine, LibraryCommand, Operation, format::EditorFile};
use sparksmith_ui::fonts;
use sparksmith_ui::theme::{self as theme};
use std::path::PathBuf;
use std::sync::Arc;

/// An import made for an update review that is still open.
struct PendingImport {
    /// The engine revision right after the import.
    revision: u64,
    name: String,
    target: sparksmith_core::Revision,
}

/// Whether the desktop window is showing the clean Home start surface or an
/// active project workspace.
///
/// The backing `Engine` remains initialized internally so Live MCP, command
/// dispatch, and `TestFrame` never need `Option<Engine>` plumbing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum WorkspaceStage {
    Home,
    #[default]
    Project,
}

/// What [`App::with_parts`] builds the app around.
struct Parts {
    engine: Engine,
    files: FileUi,
    sources: LibrarySources,
    registry: Arc<crate::commands::Registry>,
    keymap_problems: Vec<crate::keymap::Unapplied>,
    messages: Messages,
    browser_width: f32,
    #[cfg(target_os = "macos")]
    native_menu: Option<crate::native_menu::NativeMenu>,
}

struct SheetWork {
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    result: std::sync::mpsc::Receiver<sparksmith_core::Result<sparksmith_core::PreparedSheet>>,
    origin: Origin,
}

impl Drop for SheetWork {
    fn drop(&mut self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

impl SheetWork {
    fn message(ctx: &egui::Context, message: &str) -> String {
        crate::keys::shown(ctx, "schematic.cancel").map_or_else(
            || message.to_owned(),
            |key| format!("{message} Press {key} to cancel."),
        )
    }
}

struct PendingFeedbackCapture {
    /// Initial modal context, or `None` when recapturing a screenshot for an
    /// already-initialized modal (preserving title/description).
    context: Option<crate::feedback_ui::FeedbackContext>,
    rx: std::sync::mpsc::Receiver<Arc<egui::ColorImage>>,
    frames_waited: u8,
}

pub struct App {
    ctx: egui::Context,
    engine: Engine,
    /// Multi-board project workspace hosting parked sibling board engines,
    /// manifest metadata, assemblies, and board switcher dialogs.
    project_workspace: workspace::ProjectWorkspace,
    /// The opening ([`Engine::opening`]) the editors' state belongs to:
    /// nothing they hold is applied to another document (`apply`).
    opening: u64,
    workspace: Workspace,
    part: part_editor::PartEditor,
    schematic: schematic_editor::SchematicEditor,
    pcb: pcb_editor::PcbEditor,
    /// Opt-in "Re-route affected nets" banner observer after major board resizes.
    resize_reroute: resize_reroute::ResizeReroute,
    scene: SceneController,
    /// Stale copper fills refill off the UI thread.
    fills: crate::fill_worker::FillWorker,
    /// SparkRoute autorouting runs off the UI thread so the viewport stays responsive.
    autoroute: crate::autoroute_worker::AutorouteWorker,
    /// Interactive routing power-tools (`layout.fanout`, `layout.tune_pairs`) run off-thread.
    routing_tools: crate::autoroute_worker::RoutingToolsWorker,
    /// Non-blocking 3D PDN / IR-drop GPU heatmap controller & overlay state.
    pdn_heatmap: crate::pdn_heatmap::PdnHeatmapState,
    /// Last completed autoroute report (used by the opt-in stuck-route reproducer modal).
    last_autoroute_report: Option<sparksmith_core::layout::autoroute::AutorouteReport>,
    /// Heavy assistant/workflow/Live MCP ops run off the UI thread with cancel tokens.
    engine_worker: crate::engine_worker::EngineWorker,
    /// A plugin run's call whose request is being made ready off the UI
    /// thread ([`run_calls`]).
    preparing: Option<run_calls::Preparing>,
    /// A test's hold on that work.
    #[cfg(test)]
    pub(crate) hold_prepare: Option<std::sync::Arc<run_calls::Hold>>,
    sheet_work: Option<SheetWork>,
    /// What waits for a generator, which runs off the UI thread.
    generators: generator_wait::GeneratorWait,
    files: FileUi,
    /// Library folders, favourites and recents (S3).
    sources: LibrarySources,
    /// Command results and refusals in the canvas (slice K3).
    toasts: Toasts,
    /// Every message of this run, with the full engine text.
    messages: Messages,
    messages_open: bool,
    /// Messages, Keyboard shortcuts, Settings, Connect AI assistants,
    /// library sources, project sync, part publish preview, Updates,
    /// Hardware Diff, Stuck-Route Reproducer, Firmware Export, and Publish Part to Hub
    /// open last frame (`system_windows`).
    system_windows: [bool; 14],
    /// Live MCP: assistants editing this window's project (off at start).
    live: live_mcp::LiveMcp,
    /// The update check, the Update window and Update now.
    updater: crate::updater::Updater,
    /// The assistant chat: its column and its one conversation.
    assistant: crate::assistant::Assistant,
    /// In-flight background `GET /v1/account/ai` balance fetch for the assistant header.
    ai_balance_rx: Option<
        std::sync::mpsc::Receiver<Result<sparksmith_assist::model::account::AccountAi, String>>,
    >,
    /// Signed-in account handle for which `ai_balance` has already been auto-fetched.
    ai_balance_loaded_for: Option<String>,
    /// Timestamp of the last spawned `GET /v1/account/ai` balance refresh (for throttling).
    last_ai_balance_refresh: Option<std::time::Instant>,
    /// The system's fallback fonts (CJK and others) are installed.
    system_fonts: bool,
    /// The Issues card, canvas badge and pill, and their cached answers.
    issues: crate::issues::Surface,
    /// Whether a docked dialog/review was open in the right column last frame.
    dialog_was_open: bool,
    /// The engine revision a toast's Undo would undo; Undo is withdrawn
    /// once another step follows.
    undo_revision: Option<u64>,
    /// The last undo or redo toast's text: the next one replaces it, so a
    /// held ⌘Z shows one toast.
    history_toast: Option<String>,
    /// Browser shown by width, or as the user toggled it (⌘B).
    browser: chrome::BrowserMode,
    /// Whether the last layout showed the Browser.
    browser_visible: bool,
    /// Right-side Inspector column shown or hidden by the user (`view.inspector`).
    inspector_mode: chrome::InspectorMode,
    /// The component row selected in the Browser (a click selects it; a
    /// double-click opens it for editing).
    browser_component: Option<sparksmith_core::DefinitionId>,
    /// A Browser row's right-click menu.
    browser_menu: crate::context_menu::State<browser::MenuTarget>,
    /// The Browser's width as last dragged (kept per user in the
    /// settings); the layout clamps it to what the window fits.
    browser_width: f32,
    /// The Parts and Vias band under the PCB canvas (⇧⌘L) and its height.
    parts_band: bool,
    parts_height: f32,
    /// "Update project copy" imported a revision at this engine revision;
    /// cancelling its review undoes that import (see `review_closed`).
    pending_import: Option<PendingImport>,
    closing: bool,
    /// A system quit (macOS Dock › Quit, a logout) waiting for the
    /// person's answer to the unsaved-work question.
    system_quit: crate::system_quit::Pending,
    /// Input time of the current frame, for status messages.
    now: f64,
    /// Wall-clock start of the current UI frame, for turn frame-stall telemetry.
    frame_started: Option<std::time::Instant>,
    /// Time from opening the PCB 3D view to its first frame.
    open_timing: open_timing::OpenTiming,
    /// The window's state as last seen, and since when (kept once settled).
    window_seen: Option<(sparksmith_io::settings::WindowState, f64)>,
    /// Every command, its context and its key (`crate::commands`).
    /// Shared with every key reader through `crate::keys::publish`.
    registry: Arc<crate::commands::Registry>,
    /// Saved key changes that could not be applied (kept in the settings).
    keymap_problems: Vec<crate::keymap::Unapplied>,
    palette: command_palette::CommandPalette,
    /// The chat's workflow cards: offers from `assist.offer`, a dropped
    /// PDF, the palette and the `/` menu, and a run's cards (C2).
    workflow_cards: crate::workflow_cards::WorkflowCards,
    /// The question card `assist.ask` showed, for the chat to hold its call.
    asks: window_host::AskSlot,
    /// A datasheet field's Choose…: its card and the picker's answer.
    workflow_pick: Option<(
        String,
        String,
        std::sync::mpsc::Receiver<Vec<std::path::PathBuf>>,
    )>,
    /// A project field's File… or Folder…: its card and the picker's answer.
    project_pick: Option<(
        String,
        std::sync::mpsc::Receiver<Option<std::path::PathBuf>>,
    )>,
    /// File › Import KiCad Project… picker answer.
    kicad_pick: Option<std::sync::mpsc::Receiver<Option<std::path::PathBuf>>>,
    /// The read of a chosen KiCad project before it is offered for import.
    kicad_check: Option<workflow_host::KicadCheck>,
    /// ⌘ commands pressed over a focused field, run once it committed.
    after_commit: command_dispatch::AfterCommit,
    help: help_sheet::HelpSheet,
    settings_window: settings_window::SettingsWindow,
    project_sync: project_sync::ProjectSyncWindow,
    part_publish: part_publish_modal::PartPublishModal,
    hardware_diff: hub2_windows::HardwareDiffHost,
    team_files: team_files_ui::TeamFilesHost,
    assembly: crate::assembly_ui::AssemblyInspectorState,
    assembly_sync: assembly_sync::AssemblySyncHost,
    reproducer: hub2_windows::ReproducerHost,
    firmware_export: firmware_export::FirmwareExportWindow,
    hub_part_publish: part_publish::HubPartPublishWindow,
    part_issue_modal: crate::part_issue_modal::PartIssueModal,
    /// Unified in-app feedback & bug reporting modal (`POST /v1/feedback/issues`).
    feedback_modal: crate::feedback_ui::FeedbackModal,
    /// 12-item safe UI navigation/command breadcrumb ring buffer (zero PII/paths).
    ui_action_trail: crate::feedback_ui::UiActionTrail,
    /// Pre-modal framebuffer screenshot handshake waiting for egui's screenshot callback.
    pending_feedback_capture: Option<PendingFeedbackCapture>,
    /// Optional GPU backend/adapter label captured once at startup.
    gpu_backend_label: Option<String>,
    /// Hold ⌘ for key badges, tap ⌥ for key tips.
    reveal: key_reveal::KeyReveal,
    /// The macOS menu bar, built from the registry (`crate::menu_bar`).
    #[cfg(target_os = "macos")]
    native_menu: Option<crate::native_menu::NativeMenu>,
    /// Commands chosen in the menu bar, run in the next update.
    #[cfg(target_os = "macos")]
    menu_runs: Vec<String>,
    /// Recent projects chosen in the menu bar, opened in the next update.
    #[cfg(target_os = "macos")]
    menu_recent: Vec<std::path::PathBuf>,
    /// Input that came while a frame ran long, a step per frame.
    steps: crate::input_steps::Steps,
    /// Which File › Open Recent files are gone.
    recent: crate::recent_projects::Availability,
    /// The project file last kept in Open Recent.
    recent_seen: Option<std::path::PathBuf>,
    /// Async non-blocking cached project thumbnails for the Home screen.
    thumbnails: project_thumbnails::ProjectThumbnails,
    /// This frame's "Updating" chip over a 3D view: the view's area and
    /// the error when the newer model failed. It is drawn after the issues
    /// badge, beside it.
    updating: Option<(egui::Rect, Option<String>)>,
    /// Current top-level workspace stage (`Home` start screen vs `Project`).
    stage: WorkspaceStage,
    /// Compatibility mirror of `stage == WorkspaceStage::Home` keyed on the
    /// engine revision when Home was entered, so external dismissals (deep
    /// links, capture driver, workspace switches, edits) transition cleanly.
    welcome: Option<u64>,
    /// Deterministic website media capture driver (`SPARKSMITH_CAPTURE_SPEC`).
    capture: Option<capture::CaptureDriver>,
    /// Monotonic epoch bumped on every document open/replacement to bind
    /// assembly/sync caches strictly to the current project opening.
    document_epoch: u64,
    /// Reference files attached from the Home composer (preserved across cancel).
    home_attachments: Vec<std::path::PathBuf>,
    /// Active off-thread picker for Home composer reference attachments.
    home_attach_picker: Option<std::sync::mpsc::Receiver<Vec<std::path::PathBuf>>>,
    /// Last PCB block selection seen, for bidirectional cross-probe sync with Schematic.
    last_pcb_block: Option<sparksmith_core::Id>,
    /// In-app UI theme preference (`System | Light | Dark`), persisted in `settings.json`.
    pub(crate) theme_preference: sparksmith_io::settings::ThemePreference,
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        // The standards every engine draws on (symbol drawings, marking codes,
        // standard fields, the generic-part grammar) and the material
        // library every 3D build reads, from the shipped library, before
        // the first engine is made. They are current on the window's thread
        // for the program's life; every engine is handed them and every
        // worker carries them (`standards::carried`).
        let context = sparksmith_io::standards::shipped_context()?;
        std::mem::forget(context.enter());
        // What a new project starts with (fab profile, stackup, board
        // size), from the shipped library, once.
        sparksmith_io::new_project::shipped()?;
        // Solidcraft's icons and glyphs, which its UI kit draws only once
        // a host installs them (once per process).
        sparksmith_ui::icon_svg::install();
        crate::kit::list::install();
        fonts::setup_bundled_fonts(&cc.egui_ctx);
        fonts::load_system_fonts_in_background(&cc.egui_ctx);
        let render_state = cc.wgpu_render_state.as_ref().ok_or("wgpu is required")?;
        crate::file_picker::set_parent(&cc.egui_ctx, cc);
        let (mut engine, said) = file_ui::new_project()?;
        let mut files = FileUi::new(cc, &engine);
        // `sparksmith FILE.sparksmith` opens that project through the file
        // workflow.
        let opened_arg = std::env::args_os()
            .skip(1)
            .map(PathBuf::from)
            .find(|p| crate::open_documents::is_openable(p));
        let start_in_home = opened_arg.is_none() && !project_sync::deep_link::has_pending();
        if let Some(path) = opened_arg {
            files.request(crate::open_documents::action(path));
        }
        // Files opened from Finder wake the UI (src/open_documents.rs).
        crate::open_documents::set_ui(&cc.egui_ctx);
        // `sparksmith://` deep links wake the UI too.
        project_sync::deep_link::set_ui(&cc.egui_ctx);
        // A system quit wakes the UI too (src/system_quit.rs).
        crate::system_quit::set_ui(&cc.egui_ctx);
        let mut sources = LibrarySources::from_env(&cc.egui_ctx);
        follow_system_theme(&cc.egui_ctx, sources.interface_settings().theme, true);
        if sources.online().is_none()
            && sources.registry_setting().enabled
            && sparksmith_assist::model::keys::account_token_has(
                &sparksmith_io::settings::effective_registry_url(""),
            )
        {
            let _ = sources.ensure_online_enabled();
        }
        // The user's keymap over the defaults; what cannot apply is
        // reported and kept.
        let mut registry = crate::commands::Registry::standard();
        let keymap_problems = crate::keymap::apply(&mut registry, &sources.keyboard().bindings);
        // A keymap conflict is a defect (the registry tests forbid one);
        // report it instead of failing silently.
        let mut messages = Messages::default();
        // The person's default fab profile is gone or damaged: the board
        // started on the shipped one.
        if let Some(said) = said {
            messages.push(Level::Warning, &said, 0.0);
        }
        for problem in &keymap_problems {
            messages.push(
                Level::Warning,
                &format!(
                    "Saved key for {} not applied: {}",
                    problem.binding.command, problem.reason
                ),
                0.0,
            );
        }
        for conflict in registry.conflicts() {
            let title = |id: &str| {
                registry
                    .get(id)
                    .map_or_else(String::new, |c| c.title.clone())
            };
            messages.push(
                Level::Warning,
                &format!(
                    "Shortcut {} is taken by both {} and {}",
                    conflict.chord.shown(),
                    title(&conflict.first),
                    title(&conflict.second)
                ),
                0.0,
            );
        }
        let registry = Arc::new(registry);
        crate::keys::publish(&cc.egui_ctx, &registry);
        quit_through_registry(&cc.egui_ctx);
        #[cfg(target_os = "macos")]
        let native_menu = match crate::native_menu::NativeMenu::new(
            &cc.egui_ctx,
            &crate::menu_bar::Now {
                registry: &registry,
                active: &crate::commands::active_contexts(crate::commands::Context::PcbLayout),
                typing: false,
                recording: false,
                browser_shown: true,
                inspector_shown: true,
                issues_shown: false,
                assistant_shown: false,
                available: &|_| true,
            },
        ) {
            Ok(menu) => Some(menu),
            Err(error) => {
                messages.push(
                    Level::Warning,
                    &format!("App menu unavailable: {error}"),
                    0.0,
                );
                None
            }
        };
        let browser_width = sources.browser_width().unwrap_or(chrome::BROWSER_WIDTH);
        // The engine takes Settings as the CLI's and MCP's do. Without
        // them the checks report each impedance target they cannot check,
        // and the message says why.
        if let Err(error) = sources.configure(&mut engine) {
            messages.push(
                Level::Warning,
                &format!("Check settings unavailable: {error}"),
                0.0,
            );
        }
        let adapter_info = render_state.adapter.get_info();
        let gpu_backend_label = Some(format!(
            "{:?} / {}",
            adapter_info.backend, adapter_info.name
        ));
        let routing_prior = sources.routing_prior().clone();
        let viewport_3d = sources.viewport_3d_settings().clone();
        let mut app = Self::with_parts(
            &cc.egui_ctx,
            viewport::Viewport::new(render_state, &cc.egui_ctx, &viewport_3d),
            Parts {
                engine,
                files,
                sources,
                registry,
                keymap_problems,
                messages,
                browser_width,
                #[cfg(target_os = "macos")]
                native_menu,
            },
        );
        app.gpu_backend_label = gpu_backend_label;
        if start_in_home {
            app.enter_home();
        } else {
            app.enter_project();
        }
        // The learned routing prior runs on the renderer's device (Settings › Routing).
        app.autoroute.set_gpu(
            std::sync::Arc::new(render_state.device.clone()),
            std::sync::Arc::new(render_state.queue.clone()),
        );
        app.autoroute
            .set_prior(crate::autoroute_worker::PriorConfig {
                enabled: routing_prior.enabled,
                folder: routing_prior.folder,
                strength: routing_prior.strength,
            });
        Ok(app)
    }

    /// The app around what [`Self::new`] set up (a window's; a test's has
    /// none).
    fn with_parts(ctx: &egui::Context, viewport: viewport::Viewport, parts: Parts) -> Self {
        let Parts {
            engine,
            files,
            sources,
            registry,
            keymap_problems,
            messages,
            browser_width,
            #[cfg(target_os = "macos")]
            native_menu,
        } = parts;
        // `library.generate` runs the shipped generators' modules through
        // the host's runtime (slice D1), never on this thread; it stays
        // across documents.
        let generators = generator_wait::GeneratorWait::new(ctx);
        let mut engine = engine;
        if !engine.has_generators() {
            engine.set_generators(generators.runtime.clone());
        }
        let mut pcb = pcb_editor::PcbEditor::default();
        // One report of every issue, made off the UI thread, for the
        // Issues surface, the PCB canvas and the PCB, Schematic and part
        // editor inspectors.
        let reports = crate::issue_reports::SharedReports::start(ctx.clone());
        pcb.share_reports(reports.clone());
        *pcb.filter_mut() = sources.selection_filter();
        // The starting document's first page, framed like an opened one.
        let mut schematic = schematic_editor::SchematicEditor::default();
        schematic.share_reports(reports.clone());
        schematic.document_opened(engine.project());
        // What the shipped generators offer, read once off the UI thread.
        let shelf = crate::generators::Shelf::load(ctx);
        schematic.palette_mut().set_shelf(&shelf);
        let mut part = part_editor::PartEditor::default();
        part.share_reports(reports.clone());
        part.set_shelf(&shelf);
        let resize_reroute = resize_reroute::ResizeReroute::new(&engine);
        let interface_settings = sources.interface_settings();
        let mut settings_window = settings_window::SettingsWindow::default();
        settings_window.theme_preference = interface_settings.theme;
        settings_window.auto_reload_linked_design = interface_settings.auto_reload_linked_design;
        Self {
            ctx: ctx.clone(),
            opening: engine.opening(),
            scene: SceneController::new(ctx.clone(), viewport),
            fills: crate::fill_worker::FillWorker::start(ctx.clone()),
            autoroute: crate::autoroute_worker::AutorouteWorker::default(),
            routing_tools: crate::autoroute_worker::RoutingToolsWorker::default(),
            pdn_heatmap: crate::pdn_heatmap::PdnHeatmapState::default(),
            last_autoroute_report: None,
            engine_worker: crate::engine_worker::EngineWorker::default(),
            preparing: None,
            #[cfg(test)]
            hold_prepare: None,
            sheet_work: None,
            generators,
            files,
            sources,
            project_workspace: workspace::ProjectWorkspace::single_from_engine(&engine),
            engine,
            workspace: Workspace::Pcb,
            part,
            schematic,
            pcb,
            resize_reroute,
            toasts: Toasts::default(),
            messages,
            messages_open: false,
            system_windows: [false; 14],
            live: Default::default(),
            updater: Default::default(),
            assistant: Default::default(),
            ai_balance_rx: None,
            ai_balance_loaded_for: None,
            last_ai_balance_refresh: None,
            system_fonts: false,
            issues: crate::issues::Surface::with_reports(reports),
            dialog_was_open: false,
            undo_revision: None,
            history_toast: None,
            browser: chrome::BrowserMode::Auto,
            browser_visible: false,
            inspector_mode: chrome::InspectorMode::Shown,
            browser_component: None,
            browser_menu: Default::default(),
            browser_width,
            parts_band: false,
            parts_height: chrome::PARTS_HEIGHT,
            pending_import: None,
            closing: false,
            system_quit: Default::default(),
            now: 0.0,
            frame_started: None,
            open_timing: open_timing::OpenTiming::default(),
            window_seen: None,
            registry,
            keymap_problems,
            palette: Default::default(),
            workflow_cards: Default::default(),
            asks: Default::default(),
            workflow_pick: None,
            project_pick: None,
            kicad_pick: None,
            kicad_check: None,
            after_commit: Default::default(),
            help: Default::default(),
            settings_window,
            project_sync: Default::default(),
            part_publish: Default::default(),
            hardware_diff: Default::default(),
            team_files: Default::default(),
            assembly: Default::default(),
            assembly_sync: Default::default(),
            reproducer: Default::default(),
            firmware_export: Default::default(),
            hub_part_publish: Default::default(),
            part_issue_modal: Default::default(),
            feedback_modal: Default::default(),
            ui_action_trail: Default::default(),
            pending_feedback_capture: None,
            gpu_backend_label: None,
            reveal: Default::default(),
            #[cfg(target_os = "macos")]
            native_menu,
            #[cfg(target_os = "macos")]
            menu_runs: Vec::new(),
            #[cfg(target_os = "macos")]
            menu_recent: Vec::new(),
            steps: Default::default(),
            recent: Default::default(),
            recent_seen: None,
            thumbnails: project_thumbnails::ProjectThumbnails::default(),
            updating: None,
            stage: WorkspaceStage::Project,
            welcome: None,
            capture: capture::CaptureDriver::from_env(),
            document_epoch: 1,
            home_attachments: Vec::new(),
            home_attach_picker: None,
            last_pcb_block: None,
            theme_preference: interface_settings.theme,
        }
    }

    /// The one path from UI gestures to document changes. It carries the
    /// footprint evaluator CLI and MCP use, so sourced footprints edit and
    /// publish the same way here. A refusal goes back to `default` unless
    /// the editor marked another origin this frame (`refusal::mark`).
    fn apply(&mut self, ctx: &egui::Context, default: Origin, operation: Option<Operation>) {
        let Some(operation) = operation else {
            return;
        };
        // A dimension whose value defines a board parameter or follows a new
        // enclosure face brings its prerequisite ops; a selection's Delete or
        // Lock brings its blocks'. All apply together in one atomic undo step.
        let first: Vec<Operation> = std::mem::take(&mut self.pcb.first)
            .into_iter()
            .filter(|first| {
                use sparksmith_core::layout::LayoutCommand as L;
                match &operation {
                    Operation::Dimension(_) => !matches!(first, Operation::Block(_)),
                    Operation::Layout(L::DeleteObjects { .. } | L::LockObjects { .. }) => {
                        matches!(first, Operation::Block(_))
                    }
                    _ => false,
                }
            })
            .collect();
        if self.opening != self.engine.opening() {
            // Made for a document that is no longer the open one.
            self.document_replaced();
            self.say(
                Level::Warning,
                "Another project was opened; nothing was changed in it",
            );
            return;
        }
        let origin = refusal::take_mark(ctx).unwrap_or(default);
        let action = refusal::take_action(ctx).or_else(|| refusal::titled_action(&operation));
        if self.files.busy() {
            self.say(Level::Info, "Wait for the file operation to finish");
            return;
        }
        if matches!(operation, Operation::Library(LibraryCommand::Compact {}))
            && self.project_workspace.is_multi_board()
        {
            self.refuse(
                ctx,
                origin,
                sparksmith_core::Error::Invalid(
                    "library.compact is not supported on multi-board projects yet because sibling boards share the library."
                        .into(),
                ),
                action.as_deref(),
            );
            return;
        }
        if let Operation::Schematic(
            command @ (sparksmith_core::schematic::SchematicCommand::PlaceSheetSymbol {
                child: Some(_),
                ..
            }
            | sparksmith_core::schematic::SchematicCommand::SetSheetChild { .. }),
        ) = &operation
        {
            if self.refuse_if_in_coop_room("placing a hierarchical sheet") {
                return;
            }
            if self.sheet_work.is_some() {
                self.say(
                    Level::Info,
                    SheetWork::message(ctx, "A sheet is being expanded."),
                );
                return;
            }
            let fork = self.engine.fork();
            let command = command.clone();
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let token = cancel.clone();
            let (send, result) = std::sync::mpsc::channel();
            let wake = ctx.clone();
            match std::thread::Builder::new()
                .name("sheet-expansion".into())
                .spawn(move || {
                    let prepared = fork.prepare_sheet(
                        command,
                        token,
                        sparksmith_core::Evaluators {
                            footprint: Some(&sparksmith_solidcraft::footprint::SketchEvaluator),
                            board: crate::pcb_editor::board_shape::host_evaluator(),
                        },
                    );
                    let _ = send.send(prepared);
                    wake.request_repaint();
                }) {
                Ok(_) => {
                    self.sheet_work = Some(SheetWork {
                        cancel,
                        result,
                        origin,
                    });
                    self.say(Level::Info, SheetWork::message(ctx, "Expanding sheet."));
                }
                Err(error) => self.say(
                    Level::Error,
                    format!("Could not start sheet expansion: {error}"),
                ),
            }
            return;
        }
        // An explicit refill computes on the fill worker; its copper comes
        // back as one undoable `fill.store_all` (`refill_fills`). Without a
        // fab profile the engine refuses it before anything is computed.
        if let Operation::Fill(FillCommand::Refill { target }) = &operation
            && self.engine.project().rules.profile.is_some()
            && self.fills.available()
            && !matches!(target, RefillTarget::One(id) if self.engine.project().fill(*id).is_none())
        {
            if self.fills.refilling() {
                self.say(Level::Info, "A refill is already running");
                return;
            }
            if self.fills.refill(&self.engine, *target) {
                self.say(Level::Info, "Refilling in the background");
                return;
            }
        }
        // Core refuses a direct schematic edit that merges named nets; the
        // review then opens for it, whatever tool sent it.
        let schematic = match &operation {
            Operation::Schematic(command) => Some(command.clone()),
            _ => None,
        };
        // A delete in Layout says what went, with Undo (run 4, N3).
        let deleted = deleted_line(&operation);
        // A part move says at once which pads it made touch another net's.
        let moving =
            moved_parts(&operation).map(|parts| (self.engine.project_arc().clone(), parts));
        // A placement says what it joined and the issues it added.
        let placing = matches!(
            &operation,
            Operation::Instance(sparksmith_core::InstanceCommand::Place(_))
        )
        .then(|| {
            (
                self.engine.project_arc().clone(),
                self.issues
                    .counted_now(&self.engine, self.workspace)
                    .counts(),
            )
        });
        // With `first`, both or neither. Tried on a fork, so a refusal reads as
        // the refused operation's own.
        let evaluators = sparksmith_core::Evaluators {
            footprint: Some(&sparksmith_solidcraft::footprint::SketchEvaluator),
            board: crate::pcb_editor::board_shape::host_evaluator(),
        };
        let revision = self.engine.revision();
        let _ = self.generators.runtime.take_met();
        // The commands that run a generator.
        let again = matches!(
            operation,
            Operation::Library(
                LibraryCommand::Generate(_)
                    | LibraryCommand::PackageFromGenerator(_)
                    | LibraryCommand::ReplaceBody(_)
            )
        )
        .then(|| Box::new(operation.clone()));
        let propagates_shared = operation.area() == sparksmith_core::Area::Component
            || matches!(
                operation,
                Operation::Schematic(
                    sparksmith_core::schematic::SchematicCommand::RenameProject { .. }
                )
            );
        // When connected to a live Co-op Room, route edits ONLY through
        // `coop_apply_local_op` so we never double-apply onto `self.engine`
        // first (which breaks `Operation::Update` revision checks and wipes
        // normal undo history on every edit).
        let applied = if self.project_sync.coop.has_handle() {
            let coop_result = if first.is_empty() || !self.project_sync.coop.is_editing_live() {
                self.coop_apply_local_op(operation)
            } else {
                let mut fork = self.engine.fork();
                let mut check = Ok(());
                for pre in &first {
                    if let Err(err) = fork.apply_hosted(fork.revision(), pre.clone(), evaluators) {
                        check = Err(err);
                        break;
                    }
                }
                let check = check
                    .and_then(|()| fork.apply_hosted(fork.revision(), operation.clone(), evaluators));
                match check {
                    Err(err) => Err(sparksmith_assist::collab_client::CollabError::Core(err)),
                    Ok(_) => {
                        let mut pre_result = Ok(());
                        for pre in first {
                            if let Err(err) = self.coop_apply_local_op(pre) {
                                pre_result = Err(err);
                                break;
                            }
                        }
                        pre_result.and_then(|()| self.coop_apply_local_op(operation))
                    }
                }
            };
            match coop_result {
                Ok(outcome) => Ok(outcome),
                Err(sparksmith_assist::collab_client::CollabError::Core(err)) => Err(err),
                Err(err) => {
                    let _ = self.schematic.take_pending_block_region();
                    let _ = self.schematic.take_pending_follow_op();
                    if !matches!(
                        err,
                        sparksmith_assist::collab_client::CollabError::ReadOnly { .. }
                            | sparksmith_assist::collab_client::CollabError::Conflict { .. }
                            | sparksmith_assist::collab_client::CollabError::ResyncRequired { .. }
                    ) {
                        self.say(Level::Warning, format!("Co-op edit refused: {err}"));
                    }
                    return;
                }
            }
        } else if first.is_empty() {
            self.engine.apply_hosted(revision, operation, evaluators)
        } else {
            let mut fork = self.engine.fork();
            let mut batch = first.clone();
            batch.push(operation.clone());
            let mut check = Ok(());
            for pre in first {
                if let Err(err) = fork.apply_hosted(fork.revision(), pre, evaluators) {
                    check = Err(err);
                    break;
                }
            }
            check
                .and_then(|()| fork.apply_hosted(fork.revision(), operation, evaluators))
                .and_then(|outcome| {
                    self.engine
                        .apply_all_hosted(revision, batch, evaluators)
                        .map(|_| outcome)
                })
        };
        match applied {
            Err(_) if self.generators.runtime.take_met() && again.is_some() => {
                if let Some(operation) = again {
                    self.generators.hold(generator_wait::Waiting::Command {
                        origin,
                        operation,
                        version: DocumentVersion::of(&self.engine),
                    });
                }
            }
            Ok(outcome) => {
                self.project_workspace.observe_active(&self.engine);
                if propagates_shared {
                    self.project_workspace
                        .propagate_shared_library(&self.engine);
                }
                if let sparksmith_core::Outcome::Published { revisions } = &outcome {
                    self.sources.auto_promote_published(&self.engine, revisions);
                }
                if let sparksmith_core::Outcome::Pasted { report } = &outcome {
                    self.schematic.select_pasted(self.engine.project(), report);
                }
                // Add sheet opens the sheet it made (Beta.2 QA BUG-S2-03).
                if let sparksmith_core::Outcome::SheetAdded { sheet } = &outcome {
                    self.schematic.show_sheet(*sheet, self.engine.project());
                }
                // A block just made is selected, its name on its card.
                if let sparksmith_core::Outcome::BlockAdded { block } = &outcome {
                    if let Some(region) = self.schematic.take_pending_block_region() {
                        let set_region = Operation::Block(
                            sparksmith_core::instances::blocks::BlockCommand::SetSheetRegion {
                                id: *block,
                                region: Some(region),
                            },
                        );
                        let rev = self.engine.revision();
                        if self.commit_engine_op(set_region).is_ok()
                            && !self.is_coop_room_active()
                        {
                            let _ = self.engine.join_last_step(rev);
                        }
                    }
                    self.pcb.select_block(*block);
                    self.schematic
                        .select_block_from_pcb(Some(*block), self.engine.project());
                    self.last_pcb_block = Some(*block);
                }
                if let sparksmith_core::Outcome::BlockMatched { report } = &outcome {
                    let level = if report.unmatched_required.is_empty() {
                        crate::kit::severity::Level::Ok
                    } else {
                        crate::kit::severity::Level::Warning
                    };
                    let msg = if report.unmatched_required.is_empty() {
                        format!(
                            "Matched {} blueprint slots ({:.0}% confidence)",
                            report.bindings.len(),
                            report.confidence * 100.0
                        )
                    } else {
                        format!(
                            "Matched {} slots; unmatched required: {}",
                            report.bindings.len(),
                            report.unmatched_required.join(", ")
                        )
                    };
                    self.say(level, msg);
                }
                if let sparksmith_core::Outcome::BlockValuesApplied { updated } = &outcome {
                    let msg = match updated.len() {
                        0 => "All bound components already match suggested values".to_owned(),
                        1 => "Applied suggested value to 1 component".to_owned(),
                        n => format!("Applied suggested values to {n} components"),
                    };
                    self.say(crate::kit::severity::Level::Ok, msg);
                }
                if let Some(follow) = self.schematic.take_pending_follow_op() {
                    let rev = self.engine.revision();
                    if self.commit_engine_op(follow).is_ok() && !self.is_coop_room_active() {
                        let _ = self.engine.join_last_step(rev);
                    }
                }
                if let sparksmith_core::Outcome::PartsKept { parts } = &outcome {
                    self.say(
                        Level::Info,
                        sparksmith_core::layout::several::kept_line(parts),
                    );
                }
                self.clear_error();
                if let (
                    sparksmith_core::Outcome::InstancePlaced {
                        instance,
                        designator,
                        ..
                    },
                    Some((before, counts)),
                ) = (&outcome, placing)
                {
                    self.placed(&before, counts, *instance, designator);
                }
                if let Some(text) = deleted
                    && !matches!(outcome, sparksmith_core::Outcome::PartsKept { .. })
                {
                    self.say_with(Level::Ok, text, vec![ToastAction::Undo]);
                }
                // Pads a part move made touch another net's: a short, said
                // at once with both nets, as a refusal is (run 5, A14: only
                // Issues showed it). Moved parts' dragged copper the engine
                // re-routed, or left unrouted, in the same undo step, and
                // the parts their dimensions put over the board's edge: one
                // toast, since only the newest shows.
                let shorts = moving.map_or_else(Vec::new, |(before, parts)| {
                    sparksmith_core::layout::pad_shorts_made(&before, self.engine.project(), &parts)
                });
                let rerouted = self.engine.rerouted();
                let lines: Vec<String> = shorts
                    .iter()
                    .map(|s| format!("Short: {s}"))
                    .chain(rerouted.over_edge.iter().cloned())
                    .chain(rerouted.line())
                    .collect();
                if !lines.is_empty() {
                    let line = lines.join(". ");
                    let level = if shorts.is_empty()
                        && rerouted.unrouted.is_empty()
                        && rerouted.over_edge.is_empty()
                    {
                        Level::Info
                    } else {
                        Level::Warning
                    };
                    self.say_with(level, line, vec![ToastAction::Undo]);
                }
            }
            Err(error)
                if schematic.as_ref().is_some_and(|command| {
                    self.schematic.review_refused(&self.engine, command, &error)
                }) =>
            {
                let _ = self.schematic.take_pending_block_region();
                let _ = self.schematic.take_pending_follow_op();
            }
            Err(error) => {
                let _ = self.schematic.take_pending_block_region();
                let _ = self.schematic.take_pending_follow_op();
                self.refuse(ctx, origin, error, action.as_deref());
            }
        }
    }

    fn poll_sheet(&mut self, ctx: &egui::Context) {
        let Some(work) = &self.sheet_work else {
            return;
        };
        if crate::keys::pressed_once(ctx, "schematic.cancel") {
            self.sheet_work = None;
            self.say(Level::Info, "Sheet placement cancelled");
            return;
        }
        let received = match work.result.try_recv() {
            Ok(result) => Ok(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(
                sparksmith_core::Error::Invalid("The sheet worker stopped.".into()),
            ),
        };
        let origin = work.origin;
        self.sheet_work = None;
        if self.refuse_if_in_coop_room("placing a hierarchical sheet") {
            return;
        }
        let result = received.and_then(|r| r.and_then(|p| self.engine.commit_sheet(p)));
        match result {
            Ok(()) => self.clear_error(),
            Err(error) => self.refuse(ctx, origin, error, Some("place sheet")),
        }
    }

    /// What placing `instance` changed, as a toast with Undo: the pins it
    /// joined to nets (a pin on a wire joins it), or that it joined none,
    /// and how many issues the Issues bar gained, with Show to open them.
    fn placed(
        &mut self,
        before: &sparksmith_core::Project,
        counts: Option<sparksmith_core::issues::IssueCounts>,
        instance: sparksmith_core::Id,
        designator: &str,
    ) {
        let joins =
            sparksmith_core::schematic::placement_joins(before, self.engine.project(), instance);
        let joined = if joins.is_empty() {
            ", joining no net".to_owned()
        } else {
            format!("; {}", joins.join(", "))
        };
        let total =
            |c: sparksmith_core::issues::IssueCounts| c.error + c.warning + c.to_do + c.info;
        let added = counts
            .zip(
                self.issues
                    .counted_now(&self.engine, self.workspace)
                    .counts(),
            )
            .map_or(0, |(a, b)| total(b).saturating_sub(total(a)));
        let mut actions = vec![ToastAction::Undo];
        let issues = match added {
            0 => String::new(),
            1 => "; 1 new issue".to_owned(),
            n => format!("; {n} new issues"),
        };
        if added > 0 {
            actions.push(ToastAction::Show);
        }
        self.say_with(
            Level::Ok,
            format!("Placed {designator}{joined}{issues}"),
            actions,
        );
    }

    /// A refused operation: Messages keeps the full engine text; a field or
    /// dialog gets it back on the next frame and shows it itself; a canvas
    /// gesture or a command shows a toast (the gesture's editor may still
    /// claim it, to keep its gesture going).
    /// A toast names the refused `action` ("Can't rotate J1: …").
    fn refuse(
        &mut self,
        ctx: &egui::Context,
        origin: Origin,
        error: sparksmith_core::Error,
        action: Option<&str>,
    ) {
        let level = refusal::level(&error);
        self.messages.push(level, &error.to_string(), self.now);
        match origin {
            Origin::Field(_) | Origin::Dialog(_) => {
                refusal::hand_back(ctx, Refused { origin, error }, false);
            }
            Origin::Canvas => {
                self.toast(
                    level,
                    refusal::refused(action, &error),
                    vec![ToastAction::Details],
                );
                refusal::hand_back(ctx, Refused { origin, error }, true);
            }
            Origin::Command => self.command_refused(error, false, action),
        }
    }

    /// A ribbon, menu or keyboard command was refused: a toast, and the
    /// full engine text in Messages unless `refuse` already put it there.
    fn command_refused(
        &mut self,
        error: sparksmith_core::Error,
        record: bool,
        action: Option<&str>,
    ) {
        let level = refusal::level(&error);
        if record {
            self.messages.push(level, &error.to_string(), self.now);
        }
        self.toast(
            level,
            refusal::refused(action, &error),
            vec![ToastAction::Details],
        );
    }

    /// Refusals handed back last frame that no editor claimed: they show
    /// as toasts after all (Messages already has them).
    fn unclaimed_refusals(&mut self, ctx: &egui::Context) {
        for refused in refusal::unclaimed(ctx) {
            let level = refusal::level(&refused.error);
            self.toast(
                level,
                refusal::shown_error(&refused.error),
                vec![ToastAction::Details],
            );
        }
    }

    /// Store fill copper the worker computed for this revision (no undo
    /// step), and queue the revision. Undo and a pending import review
    /// still name the step before the refill.
    ///
    /// A finished explicit refill is committed here as one undoable
    /// `fill.store_all`.
    fn refill_fills(&mut self, ctx: &egui::Context) {
        if self.files.busy() {
            return;
        }
        let before = self.engine.revision();
        let polled = self.fills.poll(&mut self.engine);
        if polled.stored > 0 {
            let now = self.engine.revision();
            self.pcb.fills_stored(before, now);
            self.files.fills_stored(&self.engine, before);
            if let Some(turn) = self.assistant.turn.as_mut() {
                turn.fills_stored(before, now, self.engine.document());
            }
        }
        match polled.refilled {
            Some(copper) if copper.is_empty() => {
                self.say(Level::Info, "No fill to refill");
            }
            Some(copper) => {
                let count = copper.len();
                let revision = self.engine.revision();
                self.apply(
                    ctx,
                    Origin::Command,
                    Some(Operation::Fill(FillCommand::StoreAll {
                        fills: copper
                            .into_iter()
                            .map(|(fill, copper)| StoredFill { fill, copper })
                            .collect(),
                    })),
                );
                if self.engine.revision() != revision {
                    let text = if count == 1 {
                        "Refilled 1 fill".to_owned()
                    } else {
                        format!("Refilled {count} fills")
                    };
                    self.say_with(Level::Info, text, vec![ToastAction::Undo]);
                }
            }
            None => {}
        }
        for text in polled.errors {
            self.say(Level::Warning, text);
        }
    }

    /// Single Co-op-aware commit facade for applying one [`Operation`] to the
    /// active document (`SHELL-01` / `APP-P0-1-a` / `SYNC-06`).
    ///
    /// Routes through [`Self::coop_apply_local_op`] whenever a Co-op Room handle
    /// is attached (refusing read-only/paused rooms cleanly) and otherwise
    /// applies directly to `self.engine` with the host evaluators, observing
    /// workspace changes and propagating shared library updates when needed.
    pub(super) fn commit_engine_op(
        &mut self,
        operation: Operation,
    ) -> Result<sparksmith_core::Outcome, String> {
        let propagates_shared = operation.area() == sparksmith_core::Area::Component
            || matches!(
                operation,
                Operation::Schematic(
                    sparksmith_core::schematic::SchematicCommand::RenameProject { .. }
                )
            );
        let outcome = if self.is_coop_room_active() {
            if !self.project_sync.coop.is_editing_live() {
                return Err("Co-op Room is read-only or paused; edit was not applied.".into());
            }
            self.coop_apply_local_op(operation)
                .map_err(|err| format!("Co-op edit refused: {err}"))?
        } else {
            let evaluators = sparksmith_core::Evaluators {
                footprint: Some(&sparksmith_solidcraft::footprint::SketchEvaluator),
                board: crate::pcb_editor::board_shape::host_evaluator(),
            };
            let rev = self.engine.revision();
            self.engine
                .apply_hosted(rev, operation, evaluators)
                .map_err(|err| crate::refusal::shown_error(&err))?
        };
        self.project_workspace.observe_active(&self.engine);
        if propagates_shared {
            self.project_workspace
                .propagate_shared_library(&self.engine);
        }
        Ok(outcome)
    }

    /// Single Co-op-aware atomic commit facade for applying a batch of
    /// [`Operation`]s (`SHELL-01` / `APP-P0-1-a` / `AUI-7`).
    ///
    /// In a Co-op Room, routes through [`Self::coop_apply_automated_ops`] (which
    /// atomically validates the entire batch on a forked engine before
    /// broadcasting any operation). Outside a Co-op Room, applies the batch in
    /// one atomic undo step via `Engine::apply_all_hosted`.
    pub(super) fn commit_engine_ops(
        &mut self,
        operations: Vec<Operation>,
    ) -> Result<Vec<sparksmith_core::Outcome>, String> {
        if operations.is_empty() {
            return Ok(Vec::new());
        }
        let propagates_shared = operations.iter().any(|op| {
            op.area() == sparksmith_core::Area::Component
                || matches!(
                    op,
                    Operation::Schematic(
                        sparksmith_core::schematic::SchematicCommand::RenameProject { .. }
                    )
                )
        });
        let outcomes = if self.is_coop_room_active() {
            if !self.project_sync.coop.is_editing_live() {
                return Err("Co-op Room is read-only or paused; edit was not applied.".into());
            }
            self.coop_apply_automated_ops(operations)
                .map_err(|err| format!("Co-op edit refused: {err}"))?
        } else {
            let evaluators = sparksmith_core::Evaluators {
                footprint: Some(&sparksmith_solidcraft::footprint::SketchEvaluator),
                board: crate::pcb_editor::board_shape::host_evaluator(),
            };
            let rev = self.engine.revision();
            self.engine
                .apply_all_hosted(rev, operations, evaluators)
                .map_err(|err| crate::refusal::shown_error(&err))?
        };
        self.project_workspace.observe_active(&self.engine);
        if propagates_shared {
            self.project_workspace
                .propagate_shared_library(&self.engine);
        }
        Ok(outcomes)
    }

    /// Launch any manual Toolbar/Floorplan SparkRoute request off the UI thread
    /// and poll the background autoroute worker for completion.
    fn poll_autoroute(&mut self, ctx: &egui::Context) {
        if let Some(brief) = self.pcb.take_pending_autoroute() {
            self.start_manual_autoroute(ctx, brief);
        }
        let Some(done) = self.autoroute.poll() else {
            return;
        };
        self.handle_finished_autoroute(ctx, done);
    }

    fn handle_finished_autoroute(
        &mut self,
        ctx: &egui::Context,
        done: crate::autoroute_worker::FinishedAutoroute,
    ) {
        match done.origin {
            crate::autoroute_worker::AutorouteOrigin::Manual => {
                if self.engine.opening() != done.opening
                    || !self.engine.still_at(done.base_revision)
                {
                    self.say(
                        Level::Info,
                        "Board changed while SparkRoute ran; result discarded",
                    );
                    return;
                }
                match done.outcome {
                    Ok(plan) => {
                        let mut ops: Vec<Operation> = Vec::new();
                        for request in plan.pin_swaps {
                            ops.push(Operation::pin_swap(request));
                        }
                        if !plan.removed_vias.vias.is_empty()
                            || !plan.removed_vias.tracks.is_empty()
                        {
                            ops.push(Operation::Layout(
                                sparksmith_core::layout::LayoutCommand::DeleteObjects {
                                    objects: plan.removed_vias,
                                },
                            ));
                        }
                        let has_edits = !plan.edits.add.is_empty()
                            || !plan.edits.replace.is_empty()
                            || !plan.edits.remove.is_empty()
                            || !plan.edits.vias.is_empty()
                            || !plan.edits.move_vias.is_empty();
                        if has_edits {
                            ops.push(Operation::Layout(
                                sparksmith_core::layout::LayoutCommand::ApplyRoute {
                                    edits: plan.edits,
                                },
                            ));
                        }
                        if plan.refill_pours && !self.engine.project().fills.is_empty() {
                            ops.push(Operation::Fill(FillCommand::Refill {
                                target: sparksmith_core::layout::fill::RefillTarget::Stale,
                            }));
                        }
                        if ops.is_empty() {
                            self.say(Level::Info, "No open connections needed routing");
                        } else {
                            match self.commit_engine_ops(ops) {
                                Ok(_) => {
                                    let r = &plan.report;
                                    let swap_note = if r.pin_swaps_applied.is_empty() {
                                        String::new()
                                    } else {
                                        let n = r.pin_swaps_applied.len();
                                        let noun = if n == 1 { "pin swap" } else { "pin swaps" };
                                        format!(" · {n} {noun} backpropagated")
                                    };
                                    let msg = if r.nets_open > 0 || r.open_connections > 0 {
                                        format!(
                                            "Autoroute finished: {}/{} nets routed ({} open) · {} vias{swap_note} ({:.1}s)",
                                            r.nets_routed,
                                            r.nets_total,
                                            r.nets_open,
                                            r.total_vias,
                                            done.elapsed_secs
                                        )
                                    } else {
                                        format!(
                                            "Autoroute finished: {}/{} nets routed · {} vias{swap_note} ({:.1}s)",
                                            r.nets_routed,
                                            r.nets_total,
                                            r.total_vias,
                                            done.elapsed_secs
                                        )
                                    };
                                    self.last_autoroute_report = Some(plan.report);
                                    self.say_with(Level::Ok, msg, vec![ToastAction::Undo]);
                                    ctx.request_repaint();
                                }
                                Err(err) => {
                                    self.say(Level::Warning, err);
                                }
                            }
                        }
                    }
                    Err(err) => self.say(Level::Warning, err),
                }
            }
            crate::autoroute_worker::AutorouteOrigin::Assistant { request, allowed } => {
                let cancelled = self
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
                    return;
                }
                if request.run.is_none()
                    && let Some(turn) = self.assistant.turn.as_mut()
                {
                    turn.metrics.record_autoroute_ms(done.elapsed_ms);
                }
                match done.outcome {
                    Ok(plan) if self.engine.still_at(done.base_revision) => {
                        let current_rev = self.engine.revision();
                        let mut request = *request;
                        if current_rev != done.base_revision {
                            update_staged_autoroute_revision(
                                &mut request.input,
                                done.base_revision,
                                current_rev,
                            );
                        }
                        self.assistant
                            .session
                            .stage_autoroute_plan(current_rev, plan);
                        self.run_chat_call(ctx, request, allowed);
                    }
                    Ok(_) => {
                        // Document changed while routing: replay normally so stale error reports cleanly.
                        self.run_chat_call(ctx, *request, allowed);
                    }
                    Err(err) => {
                        let rev = self.engine.revision();
                        let _ = request.reply.send(sparksmith_assist::desk::Called {
                            envelope: serde_json::json!({
                                "ok": false,
                                "error": {
                                    "code": "autoroute.failed",
                                    "message": err,
                                }
                            }),
                            before: rev,
                            after: rev,
                        });
                    }
                }
            }
        }
    }

    fn start_manual_autoroute(
        &mut self,
        ctx: &egui::Context,
        brief: sparksmith_core::layout::autoroute::AutorouteBrief,
    ) {
        if let Err(err) = self.engine.project().rules.require() {
            self.say(Level::Warning, crate::refusal::shown_error(&err));
            return;
        }
        let opening = self.engine.opening();
        let rev = self.engine.revision();
        let project = self.engine.project().clone();
        match self.autoroute.start(
            ctx.clone(),
            opening,
            rev,
            project,
            brief,
            crate::autoroute_worker::AutorouteOrigin::Manual,
        ) {
            Ok(()) => self.say(Level::Info, "SparkRoute running in background\u{2026}"),
            Err((why, _)) => self.say(Level::Warning, why),
        }
    }

    /// Launch any pending off-thread `Fanout` or `Tune pairs` request and apply
    /// completed results in 1 atomic undo step.
    fn poll_routing_tools(&mut self, ctx: &egui::Context) {
        use crate::autoroute_worker::RoutingToolKind;
        if let Some(req) = self.pcb.take_pending_fanout() {
            if let Err(err) = self.engine.project().rules.require() {
                self.say(Level::Warning, crate::refusal::shown_error(&err));
            } else {
                let opening = self.engine.opening();
                let rev = self.engine.revision();
                let project = self.engine.project().clone();
                match self.routing_tools.start(
                    ctx.clone(),
                    opening,
                    rev,
                    project,
                    RoutingToolKind::Fanout(req),
                ) {
                    Ok(()) => self.say(Level::Info, "Fanout running in background\u{2026}"),
                    Err(why) => self.say(Level::Warning, why),
                }
            }
        }
        if let Some(req) = self.pcb.take_pending_tune_pairs() {
            if let Err(err) = self.engine.project().rules.require() {
                self.say(Level::Warning, crate::refusal::shown_error(&err));
            } else {
                let opening = self.engine.opening();
                let rev = self.engine.revision();
                let project = self.engine.project().clone();
                match self.routing_tools.start(
                    ctx.clone(),
                    opening,
                    rev,
                    project,
                    RoutingToolKind::TunePairs(req),
                ) {
                    Ok(()) => self.say(
                        Level::Info,
                        "Tuning differential pairs in background\u{2026}",
                    ),
                    Err(why) => self.say(Level::Warning, why),
                }
            }
        }
        let Some(done) = self.routing_tools.poll() else {
            return;
        };
        self.handle_finished_routing_tool(done);
    }

    fn handle_finished_routing_tool(
        &mut self,
        done: crate::autoroute_worker::FinishedRoutingTool,
    ) {
        use crate::autoroute_worker::RoutingToolOutcome;
        if self.engine.opening() != done.opening || !self.engine.still_at(done.base_revision) {
            self.say(
                Level::Info,
                "Board changed while routing tool ran; result discarded",
            );
            return;
        }
        match done.outcome {
            RoutingToolOutcome::Fanout(Ok(plan)) => {
                let has_edits = !plan.edits.add.is_empty()
                    || !plan.edits.replace.is_empty()
                    || !plan.edits.remove.is_empty()
                    || !plan.edits.vias.is_empty()
                    || !plan.edits.move_vias.is_empty();
                if !has_edits {
                    self.say(Level::Info, "No pads needed fanout");
                    return;
                }
                let op = Operation::Layout(sparksmith_core::layout::LayoutCommand::ApplyRoute {
                    edits: plan.edits,
                });
                match self.commit_engine_ops(vec![op]) {
                    Ok(_) => {
                        let r = &plan.report;
                        self.say_with(
                            Level::Ok,
                            format!(
                                "Fanout escaped {}/{} pads (+{} tracks, +{} vias) in {:.1}s",
                                r.pads_escaped,
                                r.pads_total,
                                r.tracks_added,
                                r.vias_added,
                                done.elapsed_secs
                            ),
                            vec![ToastAction::Undo],
                        );
                    }
                    Err(err) => self.say(Level::Warning, err),
                }
            }
            RoutingToolOutcome::Fanout(Err(err)) => self.say(Level::Warning, err),
            RoutingToolOutcome::TunePairs(Ok(plan)) => {
                let has_edits = !plan.edits.add.is_empty()
                    || !plan.edits.replace.is_empty()
                    || !plan.edits.remove.is_empty()
                    || !plan.edits.vias.is_empty()
                    || !plan.edits.move_vias.is_empty();
                if !has_edits {
                    self.say(
                        Level::Info,
                        "Differential pairs already within skew tolerance",
                    );
                    return;
                }
                let op = Operation::Layout(sparksmith_core::layout::LayoutCommand::ApplyRoute {
                    edits: plan.edits,
                });
                match self.commit_engine_ops(vec![op]) {
                    Ok(_) => {
                        let r = &plan.report;
                        self.say_with(
                            Level::Ok,
                            format!(
                                "Tuned {} pair(s) (+{:.2} mm) in {:.1}s",
                                r.pairs.len(),
                                r.total_added_mm,
                                done.elapsed_secs
                            ),
                            vec![ToastAction::Undo],
                        );
                    }
                    Err(err) => self.say(Level::Warning, err),
                }
            }
            RoutingToolOutcome::TunePairs(Err(err)) => self.say(Level::Warning, err),
        }
    }

    /// Keep the 3D PDN heatmap overlay synced off-thread and cleared whenever
    /// turned Off or outside PCB 3D view.
    fn sync_pdn_heatmap(&mut self, ctx: &egui::Context) {
        if self.pcb.take_pending_pdn_cycle() {
            let next = self.pdn_heatmap.cycle_mode();
            self.say(Level::Info, format!("3D PDN Heatmap: {}", next.label()));
        }
        self.pcb.set_pdn_mode_mirror(self.pdn_heatmap.mode());
        let pcb_3d = self.workspace == Workspace::Pcb && self.pcb.is_3d();
        self.pdn_heatmap.sync_viewport(
            ctx,
            pcb_3d,
            self.engine.opening(),
            self.engine.revision(),
            self.engine.project(),
            &mut self.scene.viewport,
        );
    }

    /// Tell the person something: a toast now, and the same text in
    /// Messages. The severity is explicit, never guessed from the text.
    fn say(&mut self, level: Level, text: impl Into<String>) {
        self.say_with(level, text, Vec::new());
    }

    /// Refuse a local direct-engine action that is not yet wired into the
    /// Co-op reconciler while a Co-op Room is active, leaving `self.engine`
    /// untouched rather than silently losing work or diverging from peers.
    pub(super) fn refuse_if_in_coop_room(&mut self, action: &str) -> bool {
        if self.is_coop_room_active() {
            self.say(
                Level::Warning,
                format!(
                    "Leave the Co-op Room before {action} (not yet supported during live Co-op)."
                ),
            );
            return true;
        }
        false
    }

    /// [`Self::say`] with toast actions. Undo applies to the step just made.
    fn say_with(&mut self, level: Level, text: impl Into<String>, actions: Vec<ToastAction>) {
        let text = text.into();
        self.messages.push(level, &text, self.now);
        // The toast wraps it and shows all of it on hover (`kit::toast`).
        let shown = refusal::clip(text.lines().next().unwrap_or_default(), refusal::MAX_SHOWN);
        let wants_undo = actions.contains(&ToastAction::Undo);
        if self.toast(level, shown, actions) && wants_undo {
            self.undo_revision = Some(self.engine.revision());
        }
    }

    /// What an undo or redo did (`done`, "Undid"), by the step's title and
    /// workspace, as a Messages line and a toast that replaces the last
    /// one of its kind.
    fn say_step(&mut self, done: &str, step: sparksmith_core::Step) {
        let text = format!(
            "{done}: {} · {}",
            step.line(),
            crate::shell::area_label(step.area)
        );
        self.messages.push(Level::Info, &text, self.now);
        let shown = refusal::clip(&text, refusal::MAX_SHOWN);
        if let Some(last) = self.history_toast.take() {
            self.toasts.remove_newest(&last);
        }
        self.toast(Level::Info, shown.clone(), Vec::new());
        self.history_toast = Some(shown);
    }

    /// A toast only: its full text is in Messages already.
    fn toast(&mut self, level: Level, text: String, actions: Vec<ToastAction>) -> bool {
        self.toasts.push(level, text, actions, self.now)
    }

    /// A successful action or a workspace change makes error toasts stale.
    fn clear_error(&mut self) {
        self.toasts.dismiss_errors();
    }

    /// Toasts editors posted this frame, and Undo withdrawn once the step it
    /// names is no longer the last.
    fn feedback(&mut self, ctx: &egui::Context) {
        for posted in crate::kit::toast::take_posted(ctx) {
            self.say_with(posted.level, posted.text, posted.actions);
        }
        if self
            .undo_revision
            .is_some_and(|revision| !self.engine.still_at(revision))
        {
            self.toasts.withdraw(ToastAction::Undo);
            self.undo_revision = None;
        }
    }

    /// What a toast's click asked for.
    pub(super) fn toast_event(&mut self, event: ToastEvent) {
        match event {
            ToastEvent::Action {
                action: ToastAction::Undo,
                ..
            } => {
                if self
                    .undo_revision
                    .is_some_and(|revision| self.engine.still_at(revision))
                {
                    self.toasts.withdraw(ToastAction::Undo);
                    self.undo_revision = None;
                    self.history(false);
                }
            }
            ToastEvent::Action {
                action: ToastAction::Details,
                ..
            }
            | ToastEvent::OpenMessages => self.messages_open = true,
            // Show opens Issues, where every finding locates.
            ToastEvent::Action {
                action: ToastAction::Show,
                ..
            } => self.issues.open(),
        }
    }

    /// The system's fallback fonts once a background search found them, as
    /// Solidcraft installs them: CJK, Hangul, Thai, Hebrew and Arabic text
    /// then draws instead of empty boxes. Nothing is bundled for them.
    fn system_fonts(&mut self, ctx: &egui::Context) {
        if !self.system_fonts && fonts::system_fonts_ready() {
            self.system_fonts = true;
            fonts::setup_fonts_without_waiting(ctx, "en");
        }
    }

    /// The Messages window, while open.
    fn messages_window(&mut self, ctx: &egui::Context) {
        if self.messages_open && self.messages.window(ctx).closed {
            self.messages_open = false;
        }
    }

    /// Component workspace requests the app runs on the engine (drafting a
    /// published component: one `library.draft_closure`; a blank component,
    /// which then opens).
    fn part_requests(&mut self) {
        let Some(request) = self.part.take_request() else {
            return;
        };
        if self.files.busy() {
            self.say(Level::Info, "Wait for the file operation to finish");
            return;
        }
        if self.refuse_if_in_coop_room("editing library parts or drafts") {
            return;
        }
        let result = match request {
            part_editor::Request::Blank => {
                part_editor::create_blank(&mut self.engine).map(|component| {
                    self.part.open(component, &self.engine);
                    Some("Started a blank component: Terminal adds its first terminal".to_owned())
                })
            }
            request @ part_editor::Request::Discard(_) => {
                match part_editor::run(&mut self.engine, request) {
                    Ok(Some(text)) => {
                        self.part.show_start_after_discard();
                        self.say_with(Level::Ok, text, vec![ToastAction::Undo]);
                        return;
                    }
                    other => other,
                }
            }
            request @ part_editor::Request::Draft(_) => {
                // Opening a published component creates its working draft quietly
                // in Messages without popping an intrusive "Draft created" toast
                // when zero edits were made (Beta.2 QA S1-06).
                match part_editor::run(&mut self.engine, request) {
                    Ok(Some(created)) => {
                        self.messages.push(Level::Info, &created, self.now);
                        self.clear_error();
                        return;
                    }
                    other => other,
                }
            }
            #[cfg(test)]
            request @ part_editor::Request::Create(_) => {
                part_editor::run(&mut self.engine, request)
            }
        };
        match result {
            Ok(None) => self.clear_error(),
            Ok(Some(created)) => self.say(Level::Ok, created),
            Err(error) => self.command_refused(error, true, None),
        }
    }

    /// Library sources before the editors draw: finished background work,
    /// and the palette's context when it changed.
    fn library_sources(&mut self, ctx: &egui::Context) {
        let busy = self.files.busy() || self.is_coop_room_active();
        self.sources.tick(ctx, &mut self.engine, busy);
        for notice in self.sources.take_notices() {
            let level = if notice.error {
                Level::Error
            } else {
                Level::Ok
            };
            self.say(level, notice.text);
        }
        let updates = self.sources.updates(&self.engine);
        self.schematic.set_updates(Arc::clone(&updates));
        self.pcb.set_updates(Arc::clone(&updates));
        self.issues.set_updates(updates);
        // The online registry: its name, the palette's newest reply, and
        // the chat's and live MCP's sessions reaching it with src:online.
        if let Some(online) = self.sources.take_online_change() {
            let online = online.map(|o| self.generators.online.source(o));
            self.assistant.session.set_online(online.clone());
            self.live.set_online(online);
        }
        let online_name = self.sources.online().map(|o| o.name());
        self.schematic.palette_mut().set_online(online_name);
        for search in self.sources.take_online_searches() {
            self.schematic.palette_mut().set_online_reply(search);
        }
        let sources = &self.sources;
        self.schematic
            .palette_mut()
            .set_context(sources.generation(), || sources.context());
        self.schematic.palette_mut().set_bundle_loader(
            sources.generation() ^ (sources.online_generation() << 32),
            || sources.bundle_loader(),
        );
        let loading = sources.loading();
        self.schematic.palette_mut().set_loading(loading);
        // The part-file chooser's recent files are kept per user.
        let chooser = self.part.part_chooser_mut();
        if let Some(recent) = chooser.take_recent_changed() {
            self.sources.set_recent_part_files(&recent);
        }
        chooser.set_recent(self.sources.recent_part_files());
    }

    /// What the palette, the Schematic instance properties and the
    /// Component workspace asked of the library sources this frame. Folder
    /// bundles are read on a worker; the engine work happens when they
    /// arrive (see `library_bundles`).
    fn library_requests(&mut self, ctx: &egui::Context) {
        let palette = self.schematic.palette_mut();
        if let Some((generation, text)) = palette.take_online_nl_request() {
            self.sources.online_search_nl_async(generation, &text);
        } else if let Some((generation, text)) = palette.take_online_request() {
            self.sources.online_search(generation, &text);
        } else if !palette.is_open() {
            self.sources.online_cancel(palette.online_generation());
        }
        let events = self.schematic.palette_mut().take_events();
        let action = library_sources::take_component_action(ctx);
        let instance_update = self
            .schematic
            .take_library_update()
            .or_else(|| self.pcb.take_library_update());
        let issues_library_update = self.issues.take_library_update();
        let mutating = events.iter().any(|e| {
            matches!(
                e,
                PaletteEvent::PlaceFrom { .. }
                    | PaletteEvent::UpdateProjectCopy(_)
                    | PaletteEvent::AssignFrom { .. }
            )
        }) || instance_update.is_some()
            || issues_library_update.is_some()
            || matches!(
                action,
                Some(library_sources::ComponentAction::Duplicate { .. })
            );
        if mutating && self.files.busy() {
            self.say(Level::Info, "Wait for the file operation to finish");
            return;
        }
        for event in events {
            match event {
                PaletteEvent::Used(key) => self.sources.used(key),
                PaletteEvent::ToggleFavourite(key) => self.sources.toggle_favourite(key),
                PaletteEvent::PlaceFrom {
                    pick,
                    other_revision,
                } => self.sources.read_bundle(
                    &self.engine,
                    pick,
                    BundlePurpose::Place(other_revision),
                ),
                PaletteEvent::UpdateProjectCopy(pick) => {
                    self.sources
                        .read_bundle(&self.engine, pick, BundlePurpose::Update(None));
                }
                PaletteEvent::AssignFrom { pick, instances } => {
                    self.sources
                        .read_bundle(&self.engine, pick, BundlePurpose::Assign(instances));
                }
                PaletteEvent::ManageSources => self.sources.open_card(),
                PaletteEvent::PlacePartFile(name) => {
                    self.workspace = Workspace::Pcb;
                    self.pcb.place_builtin_part(name);
                }
            }
        }
        if let Some((instance, pick)) = instance_update {
            self.sources.read_bundle(
                &self.engine,
                pick,
                BundlePurpose::Update(Some(vec![instance])),
            );
        }
        if let Some(pick) = issues_library_update {
            self.sources
                .read_bundle(&self.engine, pick, BundlePurpose::Update(None));
        }
        match action {
            Some(library_sources::ComponentAction::Promote { component, name })
                if !self.refuse_if_in_coop_room("promoting a component to a library") =>
            {
                self.sources.begin_promote(component, name);
            }
            Some(library_sources::ComponentAction::Duplicate { component, name })
                if !self.refuse_if_in_coop_room("duplicating a component") =>
            {
                match library_sources::duplicate(&mut self.engine, component, &name) {
                    Ok(lineage) => {
                        self.part.open(lineage, &self.engine);
                        self.say_with(
                            Level::Ok,
                            format!("Duplicated as {name}"),
                            vec![ToastAction::Undo],
                        );
                    }
                    Err(error) => self.say(Level::Error, error),
                }
            }
            _ => {}
        }
        self.library_bundles();
        self.review_closed();
    }

    /// Folder bundles that finished reading: place or import them now.
    fn library_bundles(&mut self) {
        if self.files.busy() {
            // The file operation owns the document; they wait for it.
            return;
        }
        for read in self.sources.take_bundles() {
            if !read.version.is_current(&self.engine) {
                self.say(
                    Level::Info,
                    format!(
                        "The project changed while reading {}. Choose it again.",
                        read.pick.name
                    ),
                );
                continue;
            }
            let bundle = match read.result {
                Ok(bundle) => bundle,
                Err(error) => {
                    match read.purpose {
                        BundlePurpose::Place(_) => self.schematic.palette_mut().refuse(error),
                        BundlePurpose::Update(_) | BundlePurpose::Assign(_) => {
                            self.say(Level::Error, error)
                        }
                    }
                    continue;
                }
            };
            match read.purpose {
                BundlePurpose::Place(other_revision) => {
                    self.place_from(read.pick, bundle, other_revision);
                }
                BundlePurpose::Update(only) => {
                    self.update_project_copy(read.pick, bundle, only.as_deref());
                }
                BundlePurpose::Assign(instances) => {
                    if self.refuse_if_in_coop_room("assigning a library part") {
                        continue;
                    }
                    let designators: Vec<String> = instances
                        .iter()
                        .filter_map(|id| self.engine.project().instance(*id))
                        .map(|i| i.designator.clone())
                        .collect();
                    let who = crate::resolve_parts::designator_summary(&designators);
                    match library_sources::assign_from(&mut self.engine, bundle, instances) {
                        Ok(mpn) => self.say_with(
                            Level::Ok,
                            format!("Assigned {mpn} to {who}"),
                            vec![ToastAction::Undo],
                        ),
                        Err(error) => self.say(Level::Error, error),
                    }
                }
            }
        }
    }

    /// `library.place_from` of a folder bundle; another project revision
    /// reopens the palette on the Update project copy… / Keep both / Cancel
    /// choice. A placed instance is selected and brought into view.
    fn place_from(
        &mut self,
        pick: library_sources::FolderPick,
        bundle: sparksmith_core::library::Bundle,
        other_revision: sparksmith_core::library::import::OtherRevision,
    ) {
        if self.refuse_if_in_coop_room("placing a part from a library") {
            return;
        }
        let position = self.schematic.place_point();
        match library_sources::place(&mut self.engine, bundle, position, other_revision) {
            Ok(library_sources::Placed::Placed {
                designator,
                instance,
                position,
            }) => {
                self.workspace = Workspace::Schematic;
                self.schematic
                    .reveal_placed(instance, position, self.engine.project());
                self.say_with(
                    Level::Ok,
                    format!("Placed {designator} from the library"),
                    vec![ToastAction::Undo],
                );
            }
            Ok(library_sources::Placed::OtherRevision { message }) => {
                self.schematic.palette_mut().offer_choice(pick, message);
            }
            Err(error) => self.schematic.palette_mut().refuse(error),
        }
    }

    /// "Update project copy": `library.import`, then the update review with
    /// a checkbox per instance. Cancelling the review undoes the import.
    fn update_project_copy(
        &mut self,
        pick: library_sources::FolderPick,
        bundle: sparksmith_core::library::Bundle,
        only: Option<&[sparksmith_core::Id]>,
    ) {
        if self.refuse_if_in_coop_room("updating a project library copy") {
            return;
        }
        match library_sources::import_for_update(&mut self.engine, bundle, only) {
            Ok(import) => {
                let copied = import.imported.is_some();
                self.pending_import = import.imported.map(|revision| PendingImport {
                    revision,
                    name: pick.name.clone(),
                    target: import.target.revision,
                });
                match import.change {
                    Some(change) => {
                        let note = copied.then(|| {
                            format!(
                                "{} {} was copied into the project as {}. Cancel removes it again.",
                                pick.name, pick.revision, import.target.revision
                            )
                        });
                        self.workspace = Workspace::Schematic;
                        self.schematic.review_update(&self.engine, change, note);
                    }
                    None => {
                        self.pending_import = None;
                        self.say(
                            Level::Info,
                            format!(
                                "{} {} is in the project as {}; nothing placed uses an older revision",
                                pick.name, pick.revision, import.target.revision
                            ),
                        );
                    }
                }
            }
            Err(error) => self.say(Level::Error, error),
        }
    }

    /// The update review closed: an import made for it stays when it was
    /// applied, and is undone when it was cancelled (while it is still the
    /// last step).
    fn review_closed(&mut self) {
        let Some(closed) = self.schematic.take_review_closed() else {
            return;
        };
        let Some(pending) = self.pending_import.take() else {
            return;
        };
        if closed != crate::update_preview::Closed::Cancelled {
            return;
        }
        if self.refuse_if_in_coop_room("cancelling a library import") {
            return;
        }
        if self.engine.still_at(pending.revision) && self.engine.undo().is_ok() {
            self.say(
                Level::Info,
                format!(
                    "Cancelled: {} {} was removed from the project again",
                    pending.name, pending.target
                ),
            );
        } else {
            self.say(
                Level::Info,
                format!(
                    "{} {} stays in the project; no instance changed. Undo removes it.",
                    pending.name, pending.target
                ),
            );
        }
    }

    /// Show or hide the Browser (⌘B, the app bar's Browser button and the
    /// File menu). In a narrow window it shows over the canvas.
    fn toggle_browser(&mut self) {
        self.browser = self.browser.toggled(self.browser_visible);
    }

    /// Show or hide the right-side Inspector (`view.inspector`, ⌘I, View menu,
    /// header collapse button, and top-right expand pill).
    fn toggle_inspector(&mut self) {
        self.inspector_mode = self.inspector_mode.toggled();
    }

    /// Whether Undo is currently available in the active workspace / Co-op Room.
    pub(super) fn can_undo(&self) -> bool {
        if self.assembly.workspace_active {
            self.assembly.can_undo()
        } else if self.project_sync.coop.has_handle() {
            self.project_sync.coop.can_undo()
        } else {
            self.engine.can_undo()
        }
    }

    /// Whether Redo is currently available in the active workspace / Co-op Room.
    pub(super) fn can_redo(&self) -> bool {
        if self.assembly.workspace_active {
            self.assembly.can_redo()
        } else if self.project_sync.coop.has_handle() {
            self.project_sync.coop.can_redo()
        } else {
            self.engine.can_redo()
        }
    }

    /// Undo or redo one step (assembly undo/redo when in 3D Assembly mode,
    /// per-user compensating undo/redo when in a live Co-op Room, otherwise
    /// engine undo/redo with its history title).
    fn history(&mut self, redo: bool) {
        if self.assembly.workspace_active {
            let res = if redo {
                self.assembly.redo()
            } else {
                self.assembly.undo()
            };
            match res {
                Ok(Some(label)) => {
                    self.commit_assembly_to_workspace();
                    let verb = if redo { "Redid" } else { "Undid" };
                    self.say(Level::Info, format!("{verb} assembly {label}"));
                }
                Ok(None) => {}
                Err(err) => self.say(Level::Error, err),
            }
            return;
        }
        if self.project_sync.coop.has_handle() {
            let title = if redo {
                self.project_sync.coop.redo_title()
            } else {
                self.project_sync.coop.undo_title()
            };
            let result = if redo {
                self.coop_redo_local()
            } else {
                self.coop_undo_local()
            };
            match result {
                Ok(0) => {
                    let what = if redo {
                        "Nothing to redo"
                    } else {
                        "Nothing to undo"
                    };
                    self.say(Level::Info, what);
                }
                Ok(_) => {
                    self.clear_error();
                    self.project_workspace.observe_active(&self.engine);
                    self.project_workspace
                        .propagate_shared_library(&self.engine);
                    let verb = if redo { "Redid" } else { "Undid" };
                    if let Some(title) = title {
                        self.say(Level::Info, format!("{verb}: {title}"));
                    } else {
                        self.say(Level::Info, format!("{verb} Co-op edit"));
                    }
                }
                Err(err) => {
                    if !err.is_read_only() {
                        let kind = if redo { "redo" } else { "undo" };
                        self.say(Level::Warning, format!("Co-op {kind} refused: {err}"));
                    }
                }
            }
            return;
        }
        let assistant = !redo && self.live_edit();
        let (step, result) = if redo {
            (self.engine.redo_step(), self.engine.redo())
        } else {
            (self.engine.undo_step(), self.engine.undo())
        };
        match result {
            Ok(()) => {
                self.clear_error();
                self.project_workspace.observe_active(&self.engine);
                if step
                    .as_ref()
                    .is_some_and(|s| s.area == sparksmith_core::Area::Component)
                {
                    self.project_workspace
                        .propagate_shared_library(&self.engine);
                }
                let done = match (redo, assistant) {
                    (true, _) => "Redid",
                    (false, true) => "Undid AI assistant edit",
                    (false, false) => "Undid",
                };
                if let Some(step) = step {
                    self.say_step(done, step);
                }
            }
            Err(error) => self.command_refused(error, true, None),
        }
    }

    /// The Component workspace's subject requests: open requests from
    /// other surfaces, and folder previews, Edit a copy and Place.
    fn component_subject(&mut self, ctx: &egui::Context) {
        let names = self
            .sources
            .sources()
            .iter()
            .filter_map(|s| {
                s.library()
                    .map(|library| (library, s.name.clone(), s.setting.writable))
            })
            .collect();
        let sources = &self.sources;
        self.part
            .set_sources(names, sources.generation(), || sources.context());
        for action in self.part.take_folder_actions() {
            match action {
                part_editor::FolderAction::Preview(pick) => {
                    let folder = self.sources.sources().iter().find_map(|s| match &s.status {
                        library_sources::Status::Ready { folder, .. }
                            if folder.manifest.library == pick.library =>
                        {
                            Some(folder.clone())
                        }
                        _ => None,
                    });
                    match folder {
                        Some(folder) => {
                            self.sources
                                .used(sparksmith_core::catalog::EntryKey::Library {
                                    library: pick.library,
                                    lineage: pick.lineage,
                                });
                            let receiver =
                                part_editor::spawn_preview(folder, pick.clone(), ctx.clone());
                            self.part.preview_loading(&pick, receiver);
                        }
                        None => self.part.preview_failed(
                            &pick,
                            format!("{} is not in a ready library source", pick.name),
                        ),
                    }
                }
                part_editor::FolderAction::EditCopy => self.edit_copy(),
                part_editor::FolderAction::Place(pick) => self.sources.read_bundle(
                    &self.engine,
                    pick,
                    BundlePurpose::Place(Default::default()),
                ),
            }
        }
        self.part.tick();
    }

    /// "Edit a copy in this project": import the previewed folder item and
    /// draft it, as one undo step, then author the copy.
    fn edit_copy(&mut self) {
        if self.files.busy() {
            self.say(Level::Info, "Wait for the file operation to finish");
            return;
        }
        if self.refuse_if_in_coop_room("copying a library part into the project") {
            return;
        }
        let (Some(bundle), Some(pick)) =
            (self.part.preview_bundle(), self.part.previewing().cloned())
        else {
            return;
        };
        match part_editor::edit_copy(&mut self.engine, bundle) {
            Ok(copied) => {
                self.part.open(copied.lineage, &self.engine);
                let source = self.part.library_name(pick.library);
                let text = format!(
                    "Copied {} {} from {source} into the project",
                    pick.name, pick.revision
                );
                if copied.changed {
                    self.say_with(Level::Ok, text, vec![ToastAction::Undo]);
                } else {
                    self.say(
                        Level::Info,
                        format!("{} {} is already in the project", pick.name, pick.revision),
                    );
                }
            }
            Err(error) => self.say(Level::Error, error),
        }
    }

    #[cfg(test)]
    fn replace(
        &mut self,
        document: EditorFile,
        path: Option<PathBuf>,
        identity: Option<sparksmith_io::DiskIdentity>,
        recovered: bool,
        saved: Option<EditorFile>,
    ) {
        self.replace_for(document, path, identity, recovered, saved, false);
    }

    /// [`Self::replace`]; `for_run`: the new project a run asked for
    /// ([`crate::file_ui::FileUi::ask_new_for_run`]), which the run goes on in.
    fn replace_for(
        &mut self,
        document: EditorFile,
        path: Option<PathBuf>,
        identity: Option<sparksmith_io::DiskIdentity>,
        recovered: bool,
        saved: Option<EditorFile>,
        for_run: bool,
    ) {
        let name = path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| document.project.name.clone());
        let replaced = match saved {
            Some(saved) => self.engine.recover_over(saved, document),
            None => self.engine.replace_document(document),
        };
        if let Err(error) = replaced {
            self.say(Level::Error, format!("Open failed: {error}"));
            return;
        }
        self.project_workspace = workspace::ProjectWorkspace::single_from_engine(&self.engine);
        if for_run {
            // A run's new project, made after the person's answer: the run
            // carries on in it, so the conversation is kept.
            self.editors_replaced();
        } else {
            self.document_replaced_for(path.as_deref());
        }
        match self.files.adopt(&self.engine, path, identity, recovered) {
            Ok(()) if for_run => {
                let project_id = self.engine.project().production.project_id.clone();
                self.assistant
                    .document_assistant_opened_for(project_id.as_deref(), self.files.path());
                self.say(Level::Info, "AI assistant opened a new project");
            }
            Ok(()) if recovered => {
                self.say(Level::Info, format!("Recovered {name}; save it to keep it"));
            }
            Ok(()) => self.say(Level::Ok, format!("Opened {name}")),
            Err(error) => self.say(Level::Error, error),
        }
        self.files
            .observe_workspace(&self.engine, &self.project_workspace, self.now);
    }

    /// Replace the active project with a decoded multi-board (or non-default)
    /// [`sparksmith_core::format::MultiBoardFile`], keeping every board live in
    /// [`Self::project_workspace`].
    fn replace_multi_board(
        &mut self,
        multi: sparksmith_core::format::MultiBoardFile,
        active_board_id: Option<String>,
        path: Option<PathBuf>,
        identity: Option<sparksmith_io::DiskIdentity>,
        recovered: bool,
        for_run: bool,
    ) {
        let name = path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| multi.name.clone());
        let board_count = multi.board_entries.len();
        let context = self.engine.context().cloned();
        let dk_estimates = self.engine.project().stackup.dk_estimates.0.clone();
        let (ws, mut active_engine) = match workspace::ProjectWorkspace::from_multi_board(
            multi,
            active_board_id.as_deref(),
            recovered,
            context,
            &dk_estimates,
        ) {
            Ok(pair) => pair,
            Err(error) => {
                self.say(Level::Error, format!("Open failed: {error}"));
                return;
            }
        };
        if !active_engine.has_generators() {
            active_engine.set_generators(self.generators.runtime.clone());
        }
        self.engine = active_engine;
        self.project_workspace = ws;
        if for_run {
            self.editors_replaced();
        } else {
            self.document_replaced_for(path.as_deref());
        }
        match self.files.adopt(&self.engine, path, identity, recovered) {
            Ok(()) if for_run => {
                let project_id = self.engine.project().production.project_id.clone();
                self.assistant
                    .document_assistant_opened_for(project_id.as_deref(), self.files.path());
                self.say(Level::Info, "AI assistant opened a new project");
            }
            Ok(()) if recovered => {
                self.say(Level::Info, format!("Recovered {name}; save it to keep it"));
            }
            Ok(()) if board_count > 1 => {
                self.say(Level::Ok, format!("Opened {name} ({board_count} boards)"));
            }
            Ok(()) => self.say(Level::Ok, format!("Opened {name}")),
            Err(error) => self.say(Level::Error, error),
        }
        self.files
            .observe_workspace(&self.engine, &self.project_workspace, self.now);
    }

    pub(super) fn open_board_switcher(&mut self) {
        if self.in_home() {
            self.enter_project();
        }
        self.project_workspace.open_quick_switcher();
    }

    fn capture_board_view(&self) -> workspace::BoardViewState {
        let lit = self.lit();
        workspace::BoardViewState {
            workspace: self.workspace,
            schematic_instance: self.schematic.selected_instance(),
            schematic_net: self.schematic.selected_net(&self.engine),
            schematic_sheet: lit.sheet,
            pcb_instance: self.pcb.selected_instance(),
            pcb_track: self.pcb.selected_track(),
            pcb_net: self.pcb.highlighted_net(),
            pcb_mode: self.pcb.mode(),
            pcb_3d: self.pcb.is_3d(),
            browser_component: self.browser_component,
        }
    }

    fn restore_board_view(&mut self, view: workspace::BoardViewState) {
        self.opening = self.engine.opening();
        self.autoroute.cancel();
        self.routing_tools.cancel();
        self.pdn_heatmap.cancel_in_flight();
        self.pdn_heatmap = crate::pdn_heatmap::PdnHeatmapState::default();
        self.scene.viewport.set_pdn_heatmap(None);
        self.last_autoroute_report = None;
        self.engine_worker.cancel_all();
        self.part.document_opened();
        self.pcb.document_opened();
        self.resize_reroute.reset(&self.engine);
        self.scene.document_opened();
        self.schematic.document_opened(self.engine.project());
        self.issues.document_opened();
        self.dialog_was_open = false;
        self.browser_menu.close();
        self.last_pcb_block = None;

        self.workspace = view.workspace;
        self.browser_component = view.browser_component;
        if let Some(sheet) = view.schematic_sheet {
            self.schematic.show_sheet(sheet, self.engine.project());
        }
        if let Some(inst) = view.schematic_instance {
            self.schematic
                .select_instance(Some(inst), self.engine.project());
        } else if let Some(net) = view.schematic_net {
            self.schematic.select_net(net, self.engine.project());
        }
        self.pcb.set_mode(view.pcb_mode);
        self.pcb.set_3d(view.pcb_3d);
        self.pcb
            .set_selection(view.pcb_instance, view.pcb_track, view.pcb_net);
        self.files
            .observe_workspace(&self.engine, &self.project_workspace, self.now);
    }

    /// Cancel/leave any active or pending Co-op room and clear board-specific
    /// transient state BEFORE swapping `self.engine` to another board.
    fn prepare_board_switch(&mut self) {
        self.leave_coop_room();
        self.live.document_opened();
        self.autoroute.cancel();
        self.routing_tools.cancel();
        self.pdn_heatmap.cancel_in_flight();
        self.pdn_heatmap = crate::pdn_heatmap::PdnHeatmapState::default();
        self.scene.viewport.set_pdn_heatmap(None);
        self.last_autoroute_report = None;
        self.engine_worker.cancel_all();
        self.sheet_work = None;
        self.preparing = None;
        self.last_pcb_block = None;
    }

    /// Reset board-scoped caches after swapping `self.engine` and restore the
    /// incoming board's preserved view state.
    fn finish_board_switch(&mut self, incoming_view: workspace::BoardViewState) {
        if !self.engine.has_generators() {
            self.engine.set_generators(self.generators.runtime.clone());
        }
        self.resize_reroute.reset(&self.engine);
        self.scene.document_opened();
        self.issues.document_opened();
        self.restore_board_view(incoming_view);
    }

    pub(super) fn switch_board(&mut self, target_id: &str) {
        if target_id == self.project_workspace.active_board_id() {
            return;
        }
        if !self.project_workspace.boards.contains_key(target_id) {
            self.say(
                Level::Error,
                format!("Board '{target_id}' does not exist in this project."),
            );
            return;
        }
        self.prepare_board_switch();
        let outgoing_view = self.capture_board_view();
        match self
            .project_workspace
            .switch_to(target_id, &mut self.engine, outgoing_view)
        {
            Ok(incoming_view) => {
                self.finish_board_switch(incoming_view);
                self.say(
                    Level::Info,
                    format!(
                        "Switched to board “{}”",
                        self.project_workspace.active_board_name()
                    ),
                );
            }
            Err(err) => self.say(Level::Error, err),
        }
    }

    fn show_workspace_dialog(&mut self, ctx: &egui::Context) {
        let Some(action) = self.project_workspace.show_dialog(ctx, &self.engine) else {
            return;
        };
        match action {
            workspace::DialogAction::Switch(id) => self.switch_board(&id),
            workspace::DialogAction::OpenAdd => self.project_workspace.open_add_dialog(),
            workspace::DialogAction::Add { name, slug } => {
                self.prepare_board_switch();
                let outgoing_view = self.capture_board_view();
                let slug_opt = (!slug.trim().is_empty()).then_some(slug.as_str());
                match self.project_workspace.add_board(
                    &name,
                    slug_opt,
                    &mut self.engine,
                    outgoing_view,
                ) {
                    Ok((new_slug, view)) => {
                        self.project_workspace.close_dialog();
                        self.finish_board_switch(view);
                        self.say(Level::Ok, format!("Added board “{name}” ({new_slug})"));
                    }
                    Err(err) => self.project_workspace.set_dialog_error(err),
                }
            }
            workspace::DialogAction::Rename {
                board_id,
                name,
                slug,
            } => {
                let slug_opt = (!slug.trim().is_empty()).then_some(slug.as_str());
                match self
                    .project_workspace
                    .rename_board(&board_id, &name, slug_opt)
                {
                    Ok(final_slug) => {
                        self.project_workspace.close_dialog();
                        self.files.observe_workspace(
                            &self.engine,
                            &self.project_workspace,
                            self.now,
                        );
                        self.say(
                            Level::Ok,
                            format!("Renamed board to “{name}” ({final_slug})"),
                        );
                    }
                    Err(err) => self.project_workspace.set_dialog_error(err),
                }
            }
            workspace::DialogAction::Duplicate {
                source_id,
                name,
                slug,
            } => {
                self.prepare_board_switch();
                let outgoing_view = self.capture_board_view();
                let slug_opt = (!slug.trim().is_empty()).then_some(slug.as_str());
                match self.project_workspace.duplicate_board(
                    &source_id,
                    &name,
                    slug_opt,
                    &mut self.engine,
                    outgoing_view,
                ) {
                    Ok((new_slug, view)) => {
                        self.project_workspace.close_dialog();
                        self.finish_board_switch(view);
                        self.say(Level::Ok, format!("Duplicated board “{name}” ({new_slug})"));
                    }
                    Err(err) => self.project_workspace.set_dialog_error(err),
                }
            }
            workspace::DialogAction::ConfirmRemove(board_id) => {
                let switching = board_id == self.project_workspace.active_board_id();
                if switching {
                    self.prepare_board_switch();
                }
                let outgoing_view = self.capture_board_view();
                match self.project_workspace.remove_board(
                    &board_id,
                    &mut self.engine,
                    outgoing_view,
                ) {
                    Ok(switched_view) => {
                        if let Some(view) = switched_view {
                            self.finish_board_switch(view);
                        } else {
                            self.files.observe_workspace(
                                &self.engine,
                                &self.project_workspace,
                                self.now,
                            );
                        }
                        self.say(Level::Ok, format!("Removed board '{board_id}'"));
                    }
                    Err(err) => self.say(Level::Error, err),
                }
            }
        }
    }

    /// What every new document resets: the editors' state of the old one,
    /// the last import's report and the conversation.
    fn document_replaced(&mut self) {
        let path = self.files.path().map(std::path::Path::to_path_buf);
        self.document_replaced_for(path.as_deref());
    }

    fn document_replaced_for(&mut self, path: Option<&std::path::Path>) {
        // Project-scoped multi-thread chat (`APP-01-b`): archives the outgoing
        // project's threads untouched and restores any archived/persisted
        // threads keyed by stable `project_id` (falling back to `path`, with
        // one-time legacy path migration, or a fresh unique UUIDv4 untitled key
        // when both are absent).
        let project_id = self.engine.project().production.project_id.clone();
        self.assistant
            .document_opened_for_project(project_id.as_deref(), path);
        self.assistant.session.set_online(
            self.sources
                .online()
                .map(|o| self.generators.online.source(o.client())),
        );
        self.workflow_cards.document_opened();
        self.workflow_pick = None;
        self.project_pick = None;
        self.asks.shown = None;
        self.editors_replaced();
    }

    /// Migrate the assistant's thread workspace key when the active document
    /// acquires or changes its saved path (`FirstSave`, `Save As`, or assistant save).
    fn sync_assistant_project_path(&mut self) {
        let project_id = self.engine.project().production.project_id.clone();
        let path = self.files.path().map(std::path::Path::to_path_buf);
        self.assistant
            .document_saved_for_project(project_id.as_deref(), path.as_deref());
    }

    /// [`Self::document_replaced`] but the conversation: the assistant
    /// itself opened or started the project, so its turn carries on. Every
    /// field is named, so a new one does not compile until it is said here
    /// whether another document resets it.
    fn editors_replaced(&mut self) {
        let Self {
            // The old document's: reset.
            engine,
            project_workspace: _,
            opening,
            autoroute,
            routing_tools,
            pdn_heatmap,
            last_autoroute_report,
            engine_worker,
            part,
            schematic,
            pcb,
            resize_reroute,
            scene,
            sheet_work,
            preparing,
            generators,
            sources,
            live,
            issues,
            dialog_was_open,
            browser_component,
            browser_menu,
            pending_import,
            after_commit,
            updating,
            stage,
            welcome,
            #[cfg(target_os = "macos")]
            menu_runs,
            ctx,
            // Tied to the opening, epoch or revision themselves.
            fills: _,
            #[cfg(test)]
                hold_prepare: _,
            files: _,
            help: _,
            undo_revision: _,
            history_toast: _,
            // The conversation: `document_replaced`.
            assistant: _,
            ai_balance_rx: _,
            ai_balance_loaded_for: _,
            last_ai_balance_refresh: _,
            workflow_cards: _,
            workflow_pick: _,
            project_pick: _,
            kicad_pick: _,
            kicad_check: _,
            asks: _,
            // The window's and the person's.
            workspace: _,
            toasts: _,
            messages: _,
            messages_open: _,
            system_windows: _,
            system_fonts: _,
            browser: _,
            browser_visible: _,
            inspector_mode: _,
            browser_width: _,
            parts_band: _,
            parts_height: _,
            closing: _,
            system_quit: _,
            updater: _,
            now: _,
            frame_started: _,
            open_timing: _,
            window_seen: _,
            registry: _,
            keymap_problems: _,
            palette: _,
            settings_window: _,
            project_sync: _,
            part_publish,
            hardware_diff: _,
            team_files: _,
            assembly,
            assembly_sync,
            reproducer: _,
            firmware_export,
            hub_part_publish,
            part_issue_modal: _,
            feedback_modal: _,
            ui_action_trail: _,
            pending_feedback_capture: _,
            gpu_backend_label: _,
            reveal: _,
            #[cfg(target_os = "macos")]
                native_menu: _,
            #[cfg(target_os = "macos")]
                menu_recent: _,
            steps: _,
            recent: _,
            recent_seen: _,
            thumbnails: _,
            capture: _,
            document_epoch,
            home_attachments,
            home_attach_picker,
            last_pcb_block,
            theme_preference: _,
        } = self;
        *document_epoch = document_epoch.saturating_add(1);
        *opening = engine.opening();
        autoroute.cancel();
        routing_tools.cancel();
        pdn_heatmap.cancel_in_flight();
        *pdn_heatmap = crate::pdn_heatmap::PdnHeatmapState::default();
        scene.viewport.set_pdn_heatmap(None);
        *last_autoroute_report = None;
        engine_worker.cancel_all();
        *stage = WorkspaceStage::Project;
        *welcome = None;
        sources.forget_project();
        part.document_opened();
        pcb.document_opened();
        resize_reroute.reset(engine);
        scene.document_opened();
        schematic.document_opened(engine.project());
        issues.document_opened();
        *dialog_was_open = false;
        live.document_opened();
        part_publish.reset();
        assembly.reset_for_document();
        assembly_sync.reset_for_document(*document_epoch);
        home_attachments.clear();
        *home_attach_picker = None;
        firmware_export.reset();
        hub_part_publish.reset();
        // A sheet being expanded for the old document is cancelled.
        *sheet_work = None;
        // A call made ready for the old document is not this one's.
        *preparing = None;
        generators.stop();
        *pending_import = None;
        *browser_component = None;
        *browser_menu = Default::default();
        *after_commit = Default::default();
        *updating = None;
        *last_pcb_block = None;
        #[cfg(target_os = "macos")]
        menu_runs.clear();
        forget_in_memory(ctx);
        // Leave/cancel any active or pending Co-op room for the replaced document.
        self.leave_coop_room();
    }

    /// Snapshot the current window context and begin pre-modal framebuffer
    /// capture before opening the unified feedback modal. Under NDA lock
    /// (`locked_sovereign`), opens immediately without capturing a screenshot.
    pub(super) fn open_feedback_modal(
        &mut self,
        ctx: &egui::Context,
        entry_point: sparksmith_assist::hub_review::FeedbackEntryPoint,
        chat_turn_id: Option<u64>,
    ) {
        self.ui_action_trail.record("modal:open(feedback)");
        let (privacy_mode, locked_sovereign) = self.effective_sovereign_policy();
        let is_chat = matches!(
            entry_point,
            sparksmith_assist::hub_review::FeedbackEntryPoint::AiChatTurn
                | sparksmith_assist::hub_review::FeedbackEntryPoint::AiChatHeader
        );
        let default_category = if is_chat {
            sparksmith_assist::hub_review::FeedbackCategory::AiAssistant
        } else {
            sparksmith_assist::hub_review::FeedbackCategory::UiUx
        };
        let workspace = if self.in_home() {
            "home"
        } else {
            match self.workspace {
                Workspace::Part => "part",
                Workspace::Schematic => "schematic",
                Workspace::Pcb => "pcb",
            }
        }
        .to_owned();
        let mut open_panels = Vec::new();
        if self.browser_visible {
            open_panels.push("browser".to_owned());
        }
        if self.assistant.shown() {
            open_panels.push("assistant".to_owned());
        }
        if self.issues.expanded() {
            open_panels.push("issues".to_owned());
        }
        if self.parts_band {
            open_panels.push("parts_band".to_owned());
        }
        if self.settings_window.is_open() {
            open_panels.push("settings".to_owned());
        }
        if self.help.open {
            open_panels.push("help".to_owned());
        }
        if self.messages_open {
            open_panels.push("messages".to_owned());
        }

        let (chat_signals, chat_log_json, ai_run_id) = if locked_sovereign {
            (None, None, None)
        } else {
            self.extract_chat_feedback_context(chat_turn_id)
        };

        let repro_bundle_json = if !self.in_home()
            && !locked_sovereign
            && sparksmith_assist::reproducer::check_reproducer_upload_allowed(
                privacy_mode,
                locked_sovereign,
            )
            .is_ok()
        {
            let report = self.last_autoroute_report.as_ref();
            let diagnostics = report.and_then(|r| r.diagnostics.as_ref());
            sparksmith_assist::reproducer::build_anonymized_reproducer(
                self.engine.project(),
                report,
                diagnostics,
            )
            .ok()
            .map(|b| b.json_preview)
            .filter(|j| j.len() <= sparksmith_hub_contract::limits::MAX_FEEDBACK_REPRO_BYTES)
        } else {
            None
        };

        let context = crate::feedback_ui::FeedbackContext {
            entry_point,
            default_category,
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            git_sha: option_env!("SPARKSMITH_SOURCE_COMMIT")
                .unwrap_or("dev")
                .to_owned(),
            os: std::env::consts::OS.to_owned(),
            gpu_backend: self.gpu_backend_label.clone(),
            workspace,
            open_panels,
            recent_actions: self.ui_action_trail.snapshot(),
            ai_run_id,
            ai_privacy_mode: privacy_mode,
            locked_sovereign,
            chat_signals,
            chat_log_json,
            repro_bundle_json,
            screenshot: None,
        };

        if locked_sovereign {
            self.pending_feedback_capture = None;
            self.feedback_modal.open(context);
            return;
        }

        let (tx, rx) = std::sync::mpsc::channel();
        let wake = ctx.clone();
        ctx.request_screenshot(move |image| {
            let _ = tx.send(image);
            wake.request_repaint();
        });
        self.pending_feedback_capture = Some(PendingFeedbackCapture {
            context: Some(context),
            rx,
            frames_waited: 0,
        });
        ctx.request_repaint();
    }

    fn poll_feedback_capture(&mut self, ctx: &egui::Context) {
        let Some(mut pending) = self.pending_feedback_capture.take() else {
            return;
        };
        if let Ok(image) = pending.rx.try_recv() {
            let shot = (*image).clone();
            match pending.context {
                Some(mut context) => {
                    context.screenshot = Some(shot);
                    self.feedback_modal.open(context);
                }
                None => {
                    self.feedback_modal.set_screenshot(shot);
                    self.feedback_modal.open = true;
                }
            }
            ctx.request_repaint();
            return;
        }
        // Allow up to 15 frames for slower software Vulkan / Lavapipe readback
        // before opening the modal, and keep `rx` attached so a late screenshot
        // still populates the modal live once readback completes.
        if pending.frames_waited >= 15 {
            match pending.context {
                Some(context) => self.feedback_modal.open(context),
                None => self.feedback_modal.open = true,
            }
            self.feedback_modal.attach_pending_screenshot(pending.rx);
            ctx.request_repaint();
            return;
        }
        pending.frames_waited = pending.frames_waited.saturating_add(1);
        self.pending_feedback_capture = Some(pending);
        ctx.request_repaint();
    }

    fn feedback_modal_window(&mut self, ctx: &egui::Context) {
        if !self.feedback_modal.open {
            if let Some(toast) = self.feedback_modal.poll_pending(ctx) {
                self.say(Level::Ok, toast);
            }
            return;
        }
        let registry_url = sparksmith_io::settings::effective_registry_url(
            self.sources
                .online()
                .map(|_| "")
                .unwrap_or(sparksmith_io::settings::DEFAULT_REGISTRY_URL),
        );
        let signed_in = self.project_sync.is_signed_in()
            || sparksmith_assist::model::keys::account_token_has(&registry_url);
        if let Some(toast) = self.feedback_modal.show(ctx, signed_in, &registry_url) {
            self.say(Level::Ok, toast);
        }
        if self.feedback_modal.take_recapture_request() {
            // Briefly hide the modal so the framebuffer captures the editor behind it.
            self.feedback_modal.open = false;
            let (tx, rx) = std::sync::mpsc::channel();
            let wake = ctx.clone();
            ctx.request_screenshot(move |image| {
                let _ = tx.send(image);
                wake.request_repaint();
            });
            self.pending_feedback_capture = Some(PendingFeedbackCapture {
                context: None,
                rx,
                frames_waited: 0,
            });
            ctx.request_repaint();
        }
    }

    /// The host file metadata lent with `self.engine`, including whether a
    /// single-engine save preserves the complete container and the active
    /// board's identity.
    pub(super) fn host_file(&self) -> sparksmith_automation::HostFile {
        let mut host = self.files.host_file();
        host.container_complete = !self.project_workspace.needs_multi_board_io(&self.engine);
        host.board_id = Some(self.project_workspace.active_board_id().to_owned());
        if self.project_workspace.is_any_dirty(&self.engine)
            && host.kept.is_some_and(|kept| self.engine.still_at(kept))
        {
            host.kept = None;
        }
        host
    }

    /// Take on what a session lent the window's engine did to its file
    /// ([`sparksmith_automation::Session::lend_file`]): the file workflow
    /// owns path, saved state and recovery, and an opened or new project
    /// resets the editors as File › Open does (review finding 8). `own`:
    /// the chat's conversation made the change (its call or its workflow
    /// run), which carries on in the project it opened; another client's
    /// open or new project ends the conversation as File › Open does, so
    /// it never answers about the project it replaced.
    pub(crate) fn file_changes(
        &mut self,
        changes: Vec<sparksmith_automation::FileChange>,
        own: bool,
    ) {
        use sparksmith_automation::FileChange;
        if changes.is_empty() {
            return;
        }
        let mut opened: Option<(
            Option<PathBuf>,
            u64,
            Option<Box<sparksmith_core::format::MultiBoardFile>>,
        )> = None;
        let mut saved = false;
        let mut hosted_changes = Vec::with_capacity(changes.len());
        for change in changes {
            match change {
                FileChange::Opened {
                    path,
                    identity,
                    revision,
                    multi_board,
                } => {
                    opened = Some((Some(path.clone()), revision, multi_board));
                    hosted_changes.push(FileChange::Opened {
                        path,
                        identity,
                        revision,
                        multi_board: None,
                    });
                }
                FileChange::New { revision } => {
                    opened = Some((None, revision, None));
                    hosted_changes.push(FileChange::New { revision });
                }
                FileChange::Saved {
                    path,
                    identity,
                    revision,
                } => {
                    saved = true;
                    if let Some((_, clean_rev, _)) = opened.as_mut() {
                        *clean_rev = revision;
                    }
                    hosted_changes.push(FileChange::Saved {
                        path,
                        identity,
                        revision,
                    });
                }
                other @ FileChange::Refused { .. } => {
                    hosted_changes.push(other);
                }
            }
        }
        let opened = match opened {
            Some((opened_path, clean_revision, multi_board)) => {
                if let Some(multi) = multi_board {
                    let context = self.engine.context().cloned();
                    let dk_estimates = self.engine.project().stackup.dk_estimates.0.clone();
                    match workspace::ProjectWorkspace::from_multi_board_for_active_engine(
                        *multi,
                        &self.engine,
                        clean_revision,
                        context,
                        &dk_estimates,
                    ) {
                        Ok(ws) => self.project_workspace = ws,
                        Err(error) => {
                            self.say(Level::Error, format!("Open failed: {error}"));
                            self.project_workspace =
                                workspace::ProjectWorkspace::single_from_engine(&self.engine);
                        }
                    }
                } else {
                    self.project_workspace =
                        workspace::ProjectWorkspace::single_from_engine(&self.engine);
                }
                if own {
                    self.editors_replaced();
                } else {
                    self.document_replaced_for(opened_path.as_deref());
                }
                Some(opened_path)
            }
            None if saved => {
                self.project_workspace.mark_all_saved(&self.engine);
                None
            }
            None => None,
        };
        if let Err(error) = self.files.hosted(&self.engine, hosted_changes) {
            self.say(Level::Error, error);
            return;
        }
        if let Some(opened_path) = &opened {
            if own {
                let project_id = self.engine.project().production.project_id.clone();
                self.assistant
                    .document_assistant_opened_for(project_id.as_deref(), opened_path.as_deref());
            }
        } else if saved {
            self.sync_assistant_project_path();
        }
        self.files
            .observe_workspace(&self.engine, &self.project_workspace, self.now);
        if let Some(opened) = opened {
            let name =
                opened.map_or_else(|| "a new project".to_owned(), |p| p.display().to_string());
            self.say(Level::Info, format!("AI assistant opened {name}"));
        }
    }

    fn file_effects(&mut self, ctx: &egui::Context) {
        for effect in self.files.tick(ctx) {
            match effect {
                Effect::Replace {
                    document,
                    path,
                    identity,
                    recovered,
                    saved,
                    for_run,
                } => self.replace_for(
                    *document,
                    path,
                    identity,
                    recovered,
                    saved.map(|s| *s),
                    for_run,
                ),

                Effect::FirstSave { given, saved } => {
                    self.engine.adopt_first_save(&given);
                    self.project_workspace
                        .adopt_first_save(&given, &self.engine);
                    self.files.first_saved(&self.engine, saved);
                    self.sync_assistant_project_path();
                }
                Effect::ReplaceMultiBoard {
                    multi,
                    active_board_id,
                    path,
                    identity,
                    recovered,
                    for_run,
                } => self.replace_multi_board(
                    *multi,
                    active_board_id,
                    path,
                    identity,
                    recovered,
                    for_run,
                ),
                Effect::Saved => {
                    self.project_workspace.mark_all_saved(&self.engine);
                    self.assembly.mark_workspace_saved();
                    self.sync_assistant_project_path();
                }
                Effect::Close => {
                    self.closing = true;
                    crate::system_quit::closing();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        if let Some((level, status)) = self.files.take_status() {
            self.say(level, status);
        }
        self.opened_documents();
        self.dispatch_deep_links(ctx);
        self.system_quit();
    }

    /// A quit the system asks for (macOS Dock › Quit, a logout or a
    /// shutdown) takes the app's own quit, as ⌘Q does: the unsaved-work
    /// question, then the system is told whether the app ends
    /// ([`crate::system_quit`]).
    fn system_quit(&mut self) {
        if crate::system_quit::take_request() && self.system_quit.asked() {
            self.files.request(file_ui::Action::Close);
        }
        if let Some(terminate) = self.system_quit.follow(self.files.quitting()) {
            crate::system_quit::reply(terminate);
        }
    }

    /// Files opened from Finder or the Dock go through File › Open's path,
    /// which asks about unsaved work first. They wait while a file operation
    /// or a file question is open, so none is dropped.
    fn opened_documents(&mut self) {
        let blocked = if self.in_home() {
            self.files.has_blocking_prompt()
        } else {
            self.files.prompting()
        };
        if self.closing || self.files.busy() || blocked {
            return;
        }
        let arrivals = crate::open_documents::sort(crate::open_documents::take());
        for path in arrivals.skipped {
            let why = if crate::open_documents::is_openable(&path) {
                "another project opened at the same time"
            } else {
                concat!(
                    sparksmith_core::product_name!(),
                    " opens .sparksmith projects"
                )
            };
            self.say(
                Level::Warning,
                format!("Not opened: {} ({why})", path.display()),
            );
        }
        if let Some(path) = arrivals.open {
            if self.in_home() {
                self.files.keep_recoveries_for_later();
                self.enter_project();
            }
            self.files.request(crate::open_documents::action(path));
        }
    }

    /// The model the active view displays, if it is a 3D view.
    fn model_key(&self) -> Option<ModelKey> {
        match self.workspace {
            Workspace::Part if self.part.is_model_view() => self
                .part
                .preview_package()
                .as_ref()
                .and_then(ModelKey::package),
            Workspace::Pcb if self.pcb.is_3d() => {
                let enclosure_fp = self
                    .pcb
                    .enclosure_config(self.engine.project())
                    .fingerprint();
                Some(ModelKey::project_with_enclosure(
                    Arc::clone(self.engine.project_arc()),
                    enclosure_fp,
                ))
            }
            _ => None,
        }
    }

    /// Ask for the model the active 3D view shows; while the board is
    /// edited in 2D, prepare its model in the background (debounced), so
    /// switching to 3D shows it at once.
    fn request_model(&mut self, ctx: &egui::Context) {
        if self.assembly.workspace_active {
            if let Some(input) = self.assembly.build_scene_input() {
                self.scene.request_assembly(input);
            }
            return;
        }
        if self.workspace == Workspace::Pcb && self.pcb.is_3d() {
            let enclosure = self.pcb.enclosure_config(self.engine.project());
            self.scene
                .request_project(Arc::clone(self.engine.project_arc()), enclosure);
            return;
        }
        if let Some(key) = self.model_key() {
            if self.workspace == Workspace::Part {
                self.scene.package_subject(self.part.shown_component());
            }
            let package = self.part.preview_package();
            let engine = self.part.active_engine(&self.engine);
            self.scene
                .request(key, package.as_ref(), || match &package {
                    Some(package) => crate::scene::library_asset(engine, package),
                    None => Ok(None),
                });
        } else if self.workspace == Workspace::Pcb {
            let key = ModelKey::project(Arc::clone(self.engine.project_arc()));
            if let Some(wait) = self.scene.prefetch(key, self.now) {
                ctx.request_repaint_after(wait);
            }
        }
    }

    /// Top ribbon when `Workspace::Assembly` is active.
    fn assembly_ribbon(&mut self, ui: &mut egui::Ui) {
        let ribbon = self.assembly.ribbon();
        let issues = self.issues.ribbon_toggle(&self.engine, self.workspace);
        if let Some(event) = crate::shell::assembly_ribbon(ui, &ribbon, &issues) {
            ui.ctx().request_repaint();
            match event {
                crate::shell::RibbonEvent::Workspace(ws) => {
                    self.assembly.workspace_active = false;
                    self.scene.viewport.set_assembly_overlay(None);
                    self.workspace = ws;
                }
                crate::shell::RibbonEvent::Tab(tab) => {
                    self.assembly.on_ribbon_tab(tab);
                }
                crate::shell::RibbonEvent::Tool(tool) => {
                    self.assembly.on_ribbon_tool(tool);
                }
                crate::shell::RibbonEvent::Issues => {
                    self.assembly.tab = crate::assembly_ui::AssemblyTab::Erc3d;
                }
            }
        }
    }

    /// Full-window central area hosting the live 3D Assembly Viewport and Inspector dock.
    fn assembly_workspace_area(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let t = theme::Tokens::get();
        sparksmith_ui::ui_kit::Container::new(&ctx, sparksmith_ui::ui_kit::Surface::Viewport)
            .central()
            .frame(egui::Frame::NONE.fill(t.viewport_bottom))
            .show(ui, |ui| {
                self.browser_visible = false;
                crate::assembly_ui::assembly_workspace_canvas_ui(
                    ui,
                    &mut self.assembly,
                    &mut self.scene,
                );
            });
    }

    /// Poll off-thread Home composer reference attachment picker.
    pub(super) fn poll_home_attachments(&mut self) {
        let Some(rx) = self.home_attach_picker.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(paths) => {
                for path in paths {
                    if !self.home_attachments.contains(&path) {
                        self.home_attachments.push(path);
                    }
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                self.home_attach_picker = Some(rx);
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
        }
    }

    /// Persist any pending workspace-backed assembly edits into
    /// `self.project_workspace` so switching views, saving, and reopening keep
    /// every edit intact across multiple assemblies.
    fn commit_assembly_to_workspace(&mut self) {
        match self.assembly.commit_to_workspace(
            &mut self.project_workspace,
            &self.engine,
            self.document_epoch,
        ) {
            Ok(true) => {
                self.files
                    .observe_workspace(&self.engine, &self.project_workspace, self.now);
            }
            Ok(false) => {}
            Err(err) => {
                self.assembly.error = Some(err.clone());
                self.say(Level::Error, err);
            }
        }
    }

    /// Dispatch actions emitted by the Assembly Inspector / live 3D Assembly Workspace.
    fn handle_assembly_actions(&mut self, ctx: &egui::Context) {
        let actions = self.assembly.take_actions();
        if actions.is_empty() {
            return;
        }
        let registry_url = sparksmith_io::settings::effective_registry_url(
            sparksmith_io::settings::DEFAULT_REGISTRY_URL,
        );
        let local_file = self.files.path().map(std::path::Path::to_path_buf);

        for action in actions {
            match action {
                crate::assembly_ui::AssemblyUiAction::EnterWorkspace => {
                    self.assembly.workspace_active = true;
                    self.assembly.sync_from_workspace(
                        &self.project_workspace,
                        &self.engine,
                        self.document_epoch,
                    );
                    ctx.request_repaint();
                }
                crate::assembly_ui::AssemblyUiAction::JumpToBoard {
                    board_id,
                    net_name,
                    connector,
                } => {
                    if !self.project_workspace.boards.contains_key(&board_id) {
                        let msg = format!(
                            "Cannot jump to board '{board_id}': board is not present in the open workspace."
                        );
                        self.assembly.error = Some(msg.clone());
                        self.say(Level::Error, msg);
                        continue;
                    }
                    self.commit_assembly_to_workspace();
                    self.assembly.workspace_active = false;
                    self.scene.viewport.set_assembly_overlay(None);
                    self.switch_board(&board_id);
                    self.workspace = Workspace::Pcb;
                    let proj = self.engine.project();
                    if let Some(conn) = connector
                        && let Some(inst) = proj.instances.iter().find(|i| i.designator == conn)
                    {
                        self.pcb.set_selection(Some(inst.id), None, None);
                    } else if let Some(net) = net_name
                        && let Some(n) = proj.nets.iter().find(|n| n.name == net)
                    {
                        self.pcb.set_selection(None, None, Some(n.id));
                    }
                    ctx.request_repaint();
                }
                crate::assembly_ui::AssemblyUiAction::ReturnToBoard(board_id) => {
                    if !self.project_workspace.boards.contains_key(&board_id) {
                        let msg = format!(
                            "Cannot return to board '{board_id}': board is not present in the open workspace."
                        );
                        self.assembly.error = Some(msg.clone());
                        self.say(Level::Error, msg);
                        continue;
                    }
                    self.commit_assembly_to_workspace();
                    self.assembly.workspace_active = false;
                    self.scene.viewport.set_assembly_overlay(None);
                    self.switch_board(&board_id);
                    self.workspace = Workspace::Pcb;
                    ctx.request_repaint();
                }
                crate::assembly_ui::AssemblyUiAction::FocusAssembly3d { at_mm, member } => {
                    self.assembly.workspace_active = true;
                    if let Some(m) = member {
                        self.assembly.selected_member = Some(m);
                    }
                    self.scene.focus_assembly_point(at_mm);
                    ctx.request_repaint();
                }
                crate::assembly_ui::AssemblyUiAction::TriggerHolisticHubSync => {
                    self.assembly_sync.start_sync(
                        ctx,
                        &mut self.assembly,
                        &registry_url,
                        local_file.clone(),
                    );
                }
                crate::assembly_ui::AssemblyUiAction::CreateNotePin {
                    node_key,
                    local_pos_mm,
                    normal_dir,
                    body,
                } => {
                    self.assembly_sync.create_3d_note(
                        ctx,
                        &mut self.assembly,
                        &registry_url,
                        local_file.clone(),
                        assembly_sync::NotePinAnchor {
                            node_key,
                            local_pos_mm,
                            normal_dir,
                            body,
                        },
                    );
                }
                crate::assembly_ui::AssemblyUiAction::FitCamera => {
                    self.scene.viewport.fit();
                    ctx.request_repaint();
                }
            }
        }
    }

    /// Bidirectional block selection sync across Schematic and PCB workspaces.
    fn sync_block_selection(&mut self) {
        if let Some(id) = self.schematic.take_block_sync() {
            self.pcb.select_block(id);
            self.last_pcb_block = Some(id);
            return;
        }
        let pcb_block = self.pcb.selected_block();
        if pcb_block != self.last_pcb_block {
            self.last_pcb_block = pcb_block;
            if let Some(id) = pcb_block {
                self.schematic
                    .select_block_from_pcb(Some(id), self.engine.project());
            }
        }
    }

    /// New Part… from the schematic opens the Part dialog; its return link
    /// comes back to the instance.
    fn open_new_part(&mut self) {
        if let Some((component, values)) = self.schematic.take_new_part() {
            self.clear_error();
            // The Part dialog returns to the instance the request came from.
            let back = self.schematic.selected_instance().map_or_else(
                crate::part_editor::PartReturn::default,
                |id| crate::part_editor::PartReturn {
                    instance: Some(id),
                    designator: self
                        .engine
                        .project()
                        .instance(id)
                        .map(|i| i.designator.clone())
                        .unwrap_or_default(),
                },
            );
            self.workspace = Workspace::Part;
            self.part.new_part_for(component, values, &self.engine);
            self.part.part_return_to(Some(back));
        }
        if let Some(back) = self.part.take_part_return() {
            self.workspace = Workspace::Schematic;
            if back.instance.is_some() {
                self.schematic
                    .select_instance(back.instance, self.engine.project());
            }
        }
    }

    /// The PCB canvas, with the Place palette over it while Place component
    /// (`pcb.place`) chooses a part for the board: the schematic's palette,
    /// its generator parts made the same way.
    fn pcb_canvas(&mut self, ui: &mut egui::Ui) -> Option<Operation> {
        if self.pcb.take_place_request() {
            self.schematic.open_board_place();
        }
        let area = ui.max_rect();
        let canvas = self.pcb.canvas(ui, &self.engine);
        if !self.schematic.board_place_active() {
            return canvas;
        }
        let made = self.schematic.board_palette(ui, area, &self.engine);
        let ctx = ui.ctx().clone();
        let placed = self
            .schematic
            .take_board_pick()
            .and_then(|(component, physical, created)| {
                self.pcb
                    .place_board_part(&ctx, &self.engine, component, physical, created)
            });
        placed.or(made).or(canvas)
    }

    fn canvas(&mut self, ui: &mut egui::Ui) {
        if self.workspace == Workspace::Part {
            // Which component is open, above every view of it.
            self.part.identity_strip(ui, &self.engine);
        }
        let Some(key) = self.model_key() else {
            let operation = match self.workspace {
                Workspace::Part => self.part.canvas(ui, &self.engine),
                Workspace::Schematic => {
                    // The Place palette's template rows: the same form,
                    // drawn over the sheet.
                    let ctx = ui.ctx().clone();
                    if let Some((hit, query)) = self.schematic.take_template_form() {
                        self.part.open_template_to_place(&hit, query);
                    }
                    let sheet = self.part.template_sheet(&ctx, &self.engine);
                    if let Some(component) = self.part.take_template_to_place() {
                        self.schematic.arm_created(&ctx, &self.engine, component);
                    }
                    let canvas = self.schematic.canvas(ui, &self.engine);
                    if sheet.is_some() {
                        // The sheet's operation goes instead of a placement.
                        self.schematic.take_template_join();
                    }
                    sheet.or(canvas)
                }
                Workspace::Pcb => self.pcb_canvas(ui),
            };
            let ctx = ui.ctx().clone();
            self.apply(&ctx, Origin::Canvas, operation);
            // A just-created part placed on the board joins its create.
            if let Some(revision) = self.pcb.take_place_join()
                && !self.is_coop_room_active()
            {
                let _ = self.engine.join_last_step(revision);
            }
            // The first placement of a just-created part joins its create:
            // one undo takes back both (refused, harmlessly, if it failed).
            if let Some(revision) = self.schematic.take_template_join()
                && !self.is_coop_room_active()
            {
                let _ = self.engine.join_last_step(revision);
            }
            if let Some(revision) = self.schematic.take_template_undo() {
                if self.is_coop_room_active() {
                    if self.engine.still_at(revision) {
                        if self.project_sync.coop.is_editing_live()
                            && self.coop_undo_local().is_ok_and(|n| n > 0)
                        {
                            self.say(Level::Info, "Cancelled: the component was not kept");
                        } else {
                            self.refuse_if_in_coop_room("cancelling a newly created component");
                        }
                    }
                } else if self.engine.still_at(revision) && self.engine.undo().is_ok() {
                    self.say(Level::Info, "Cancelled: the component was not kept");
                }
            }
            self.canvas_menu_requests(&ctx);
            return;
        };
        if self.workspace == Workspace::Part {
            // The generator gallery over the 3D view (Change package…):
            // the canvas that draws it in the other tabs is not drawn here
            // (E2E run 9: the click opened it unseen).
            let ctx = ui.ctx().clone();
            let sheet = self.part.template_sheet(&ctx, &self.engine);
            self.apply(&ctx, Origin::Canvas, sheet);
        }
        let display = self.scene.display(&key);
        if self.workspace == Workspace::Pcb {
            self.open_timing.drew(display);
        }
        let failed = match self.scene.status() {
            crate::scene::Status::Failed(error) => Some(error.clone()),
            _ => None,
        };
        if display == Display::Blank {
            let note = failed.unwrap_or_else(|| "Preparing 3D model…".into());
            ui.centered_and_justified(|ui| ui.label(note));
            return;
        }
        let area = ui.available_rect_before_wrap();
        // Component previews never change PCB selection.
        let pick = if self.workspace == Workspace::Part {
            // Component 3D shows every layer of its package.
            self.scene.viewport.set_layers(Default::default());
            self.scene.highlight(
                &Default::default(),
                None,
                None,
                &Default::default(),
                &Default::default(),
            );
            // A read-only library item builds from its scratch engine and
            // never sends an operation to the project.
            let preview = self.part.lend_preview();
            let engine = preview.as_ref().map_or(&self.engine, |p| &p.engine);
            self.part
                .model_view_prepare(&mut self.scene.viewport, engine);
            self.scene.viewport.show(ui, viewport::NavCaps::PLACEMENT);
            let operation = self.part.model_view(ui, &self.scene.viewport, engine);
            let read_only = preview.is_some();
            self.part.restore_preview(preview);
            self.apply(
                &ui.ctx().clone(),
                Origin::Canvas,
                operation.filter(|_| !read_only),
            );
            None
        } else {
            crate::part_editor::reset_model_view(&mut self.scene.viewport);
            self.scene.viewport.set_layers(self.pcb.layer_view());
            self.scene.highlight(
                &self.pcb.selected(),
                self.pcb.selected_hole(),
                self.pcb.highlighted_net(),
                &self.pcb.lit(),
                &self.pcb.tie_focus(),
            );
            let pcb_overlay = self.pcb.build_pcb_3d_overlay(self.engine.project());
            self.scene
                .viewport
                .set_assembly_overlay(pcb_overlay.as_ref());
            let pick = self.scene.viewport.show(ui, viewport::NavCaps::BOARD);
            // How to move the view; the Fit view button's hover help lists
            // every binding.
            if let Some(rect) = self.scene.viewport.rect() {
                crate::kit::canvas_hint_clearing(
                    &ui.painter_at(rect),
                    rect,
                    sparksmith_ui::theme::Tokens::get().space_16,
                    4,
                    crate::navigation::hint_3d(crate::navigation::Device::last(ui.ctx())),
                );
                self.follow_pill(ui, rect);
                let row = usize::from(self.scene.viewport.following());
                let ctx = ui.ctx().clone();
                let operation = self.pcb.variant_pill(ui, rect, self.engine.project(), row);
                self.apply(&ctx, crate::refusal::Origin::Command, operation);
                let warn_row = row + usize::from(self.engine.project().variants.list.len() > 1);
                self.missing_enclosure_banner(ui, rect, warn_row);
                if crate::pdn_heatmap::show_legend_pill(ui, rect, &self.pdn_heatmap) {
                    self.pdn_heatmap
                        .set_mode(crate::pdn_heatmap::PdnOverlayMode::Off);
                    self.pcb
                        .set_pdn_mode_mirror(crate::pdn_heatmap::PdnOverlayMode::Off);
                    self.scene.viewport.set_pdn_heatmap(None);
                }
            }
            pick
        };
        if display == Display::Stale {
            // The last model stays up while a newer one builds, under a
            // small chip at the top right; picks on it could name objects
            // that no longer exist, so they are ignored.
            self.scene.viewport.set_hover(None);
            if self.workspace == Workspace::Pcb {
                // The dimensions follow the document at once: an edited
                // value shows at its new place while the model updates.
                self.pcb.board_3d_updating(ui, &self.scene, &self.engine);
            }
            self.updating = Some((area, failed));
            return;
        }
        if self.workspace == Workspace::Pcb {
            // A pick selects as a Layout click on the same object does, or
            // picks for the Dimension tool; the selection's dimensions
            // are drawn over the model.
            let ctx = ui.ctx().clone();
            let operation = self.pcb.board_3d(ui, &mut self.scene, &self.engine, pick);
            self.apply(&ctx, Origin::Canvas, operation);
        }
    }

    /// What a canvas's right-click menu asked the app to run: a registry
    /// command, as from the palette, or Edit component, as the Browser's
    /// double-click.
    fn canvas_menu_requests(&mut self, ctx: &egui::Context) {
        use schematic_editor::MenuRequest;
        match self.schematic.take_menu_request() {
            Some(MenuRequest::Command(id)) => self.run_command(ctx, id),
            Some(MenuRequest::EditComponent(id)) => self.pick(browser::Pick::EditComponent(id)),
            None => {}
        }
        if let Some(id) = self.pcb.take_menu_command() {
            self.run_command(ctx, id);
        }
    }

    /// The menu bar's commands chosen since the last frame, run as the
    /// registry's (after a focused field commits, as for a key), and the
    /// menu's states brought up to date.
    fn native_menu(&mut self, ctx: &egui::Context) {
        #[cfg(target_os = "macos")]
        {
            let runs = std::mem::take(&mut self.menu_runs);
            // A menu-bar key (⌘Z) with a right-click menu open only closes
            // the menu; nothing acts underneath it.
            if !runs.is_empty() && crate::context_menu::is_open(ctx) {
                crate::context_menu::close_all(ctx);
            } else {
                for id in runs {
                    if let Some(id) = command_dispatch::route(ctx, &mut self.after_commit, id) {
                        self.run_command(ctx, &id);
                    }
                }
            }
            for path in std::mem::take(&mut self.menu_recent) {
                self.open_recent(path);
            }
            if let Some(mut menu) = self.native_menu.take() {
                self.menu_now(ctx, |now| menu.update(now));
                if let Err(error) = menu.update_recent(&self.recent_items()) {
                    self.say(Level::Warning, format!("Open Recent not updated: {error}"));
                }
                self.native_menu = Some(menu);
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = ctx;
    }

    /// Esc closes the shown workspace's review card, before a canvas sees
    /// it. A window, popup or field over the review keeps its own Esc.
    fn escape_review(&mut self, ctx: &egui::Context) {
        if self.palette.is_open()
            || self.settings_window.is_open()
            || self.project_sync.is_open()
            || self.part_publish.is_open()
            || self.firmware_export.is_open()
            || self.hub_part_publish.is_open()
            || self.help.open
            || ctx.any_popup_open()
            || ctx.egui_wants_keyboard_input()
        {
            return;
        }
        let review = match self.workspace {
            Workspace::Part => self.part.review_mut(),
            Workspace::Schematic => self.schematic.review_mut(),
            Workspace::Pcb => self.pcb.review_mut(),
        };
        review.escape(ctx);
    }

    /// What the menus depend on now.
    /// Whether the shown canvas has a selection its delete key removes.
    fn can_delete(&self) -> bool {
        match self.workspace {
            Workspace::Part => self.part.can_delete(),
            Workspace::Schematic => self.schematic.can_delete(self.engine.project()),
            Workspace::Pcb => self.pcb.can_delete(self.engine.project()),
        }
    }

    fn menu_now<R>(&self, ctx: &egui::Context, f: impl FnOnce(&crate::menu_bar::Now) -> R) -> R {
        let active = self.active_contexts();
        let available = |command: &crate::commands::Command| {
            if command.id.ends_with(".delete") {
                self.can_delete()
            } else {
                self.availability(command, &[]).is_ok()
            }
        };
        f(&crate::menu_bar::Now {
            registry: &self.registry,
            active: &active,
            typing: ctx.text_edit_focused(),
            recording: self.settings_window.is_recording(),
            browser_shown: self.browser_visible,
            inspector_shown: self.inspector_mode.shown(),
            issues_shown: self.issues.expanded(),
            assistant_shown: self.assistant.shown(),
            available: &available,
        })
    }

    /// Keep the project file just opened or saved first in File › Open
    /// Recent, and check which recent files are gone.
    fn recent_projects(&mut self, ctx: &egui::Context) {
        let path = self.files.path();
        if path != self.recent_seen.as_deref() {
            if let Some(path) = path {
                self.sources.remember_project(path);
            }
            self.recent_seen = path.map(std::path::Path::to_path_buf);
        }
        self.recent
            .poll(ctx, self.sources.recent_projects(), self.now);
    }

    /// File › Open Recent's rows now, newest first.
    fn recent_items(&self) -> Vec<crate::recent_projects::RecentItem> {
        self.recent.items(self.sources.recent_projects())
    }

    /// Enter the clean Home start screen without tearing down the lazy engine.
    pub(crate) fn enter_home(&mut self) {
        self.assistant.open = false;
        self.help.close();
        self.stage = WorkspaceStage::Home;
        self.welcome = Some(self.engine.revision());
    }

    /// Transition from Home into the active Project workspace.
    pub(crate) fn enter_project(&mut self) {
        self.stage = WorkspaceStage::Project;
        self.welcome = None;
    }

    /// Whether the window is currently showing the Home start screen.
    pub(crate) fn in_home(&self) -> bool {
        self.stage == WorkspaceStage::Home
    }

    /// Keep `WorkspaceStage::Home` synchronized with external triggers
    /// (deep links, capture driver, opened files, engine edits, assistant).
    fn sync_workspace_stage(&mut self) {
        if self.stage == WorkspaceStage::Project
            && self.welcome == Some(self.engine.revision())
            && !self.assistant.open
        {
            self.stage = WorkspaceStage::Home;
        } else if self.stage == WorkspaceStage::Home {
            let edited = self.welcome != Some(self.engine.revision());
            if self.welcome.is_none() || edited || self.assistant.open {
                self.enter_project();
            }
        }
    }

    /// Active AI mode or provider label for the Home composer footer.
    /// Reads only cached in-memory state — never probes the OS keyring.
    pub(super) fn home_ai_mode_label(&self) -> String {
        let privacy_label = |mode: sparksmith_assist::model::AiPrivacyMode| match mode {
            sparksmith_assist::model::AiPrivacyMode::EuSovereign => "EU Sovereign",
            sparksmith_assist::model::AiPrivacyMode::EuHybrid => "EU Hybrid",
            sparksmith_assist::model::AiPrivacyMode::Frontier => "Frontier",
        };
        if let Some(provider) = &self.assistant.active_provider_label {
            if provider == "Sparksmith AI" {
                return privacy_label(self.assistant.conversation.ai_privacy_mode).to_owned();
            }
            return provider.clone();
        }
        if self.signed_in_handle().is_some() {
            return privacy_label(self.assistant.conversation.ai_privacy_mode).to_owned();
        }
        "Set up AI…".to_owned()
    }

    /// Open a recent project as File › Open does (asking about unsaved
    /// work first). One that is gone is removed from the list, with a toast.
    fn open_recent(&mut self, path: std::path::PathBuf) {
        if path.try_exists().unwrap_or(false) {
            self.files.request(file_ui::Action::OpenPath(path));
            return;
        }
        self.sources.forget_projects(Some(&path));
        let name = path.file_name().map_or_else(
            || path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        self.say(
            Level::Warning,
            format!("{name} is no longer there; removed from Open Recent"),
        );
    }

    /// Keep the production folder chosen for this project file per user,
    /// and hand the kept one to the next Production files dialog. A
    /// project never saved has no file to keep it by.
    fn production_folder(&mut self) {
        // The board interface publishes beside the project file.
        if self.pcb.project_path.as_deref() != self.files.path() {
            self.pcb.project_path = self.files.path().map(std::path::Path::to_path_buf);
        }
        if self.pcb.project_origin.as_deref() != self.files.unsaved_origin() {
            self.pcb.project_origin = self
                .files
                .unsaved_origin()
                .map(std::path::Path::to_path_buf);
        }
        let Some(project) = self.files.path() else {
            self.pcb.production_folder = None;
            return;
        };
        if let Some(folder) = self.pcb.take_chosen_production_folder() {
            self.sources.set_production_folder(project, folder);
        }
        let kept = self.sources.production_folder(project);
        if self.pcb.production_folder.as_deref() != kept {
            self.pcb.production_folder = kept.map(std::path::Path::to_path_buf);
        }
    }
}

/// What the widgets keep in egui's memory for the document that was open:
/// text being typed, selected rows and a command chosen this frame. The
/// chat's composer belongs to the person and keeps its text and focus.
fn forget_in_memory(ctx: &egui::Context) {
    let composer = crate::assistant::Assistant::composer_id();
    if let Some(id) = ctx.memory(|m| m.focused())
        && id != composer
    {
        ctx.memory_mut(|m| m.surrender_focus(id));
    }
    // Typed text and its undo, so none commits to or returns in a field of
    // the same id.
    let typing = egui::text_edit::TextEditState::load(ctx, composer);
    ctx.data_mut(|d| {
        d.remove_by_type::<String>();
        d.remove_by_type::<egui::text_edit::TextEditState>();
    });
    if let Some(typing) = typing {
        typing.store(ctx, composer);
    }
    crate::kit::list::ListState::forget_rows(ctx);
    crate::pin_mux::forget(ctx);
    schematic_editor::forget_marking_text(ctx);
    refusal::forget(ctx);
    crate::context_menu::close_all(ctx);
    let _ = library_sources::take_component_action(ctx);
    let _ = browser_catalog::take_action(ctx);
}

/// ⌘Q (Ctrl+Q) is the registry's `app.quit`, rebindable and asking about
/// unsaved work like every other quit; egui's own quit key, which closes
/// the window directly, is turned off.
fn quit_through_registry(ctx: &egui::Context) {
    ctx.options_mut(|o| o.quit_shortcuts.clear());
}

/// Closing the window (its close button, or the system closing it) with
/// unsaved work asks first: the close is cancelled and the file workflow
/// closes the window once answered. `closing`: the answer was given.
fn guard_close(ctx: &egui::Context, files: &mut FileUi, closing: bool) {
    if ctx.input(|i| i.viewport().close_requested()) && !closing {
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        files.request(file_ui::Action::Close);
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let frame_started = std::time::Instant::now();
        self.frame_started = Some(frame_started);
        let ctx = ui.ctx().clone();
        self.now = ctx.input(|i| i.time);
        if self.steps.more() {
            ctx.request_repaint();
        }
        follow_system_theme(&ctx, self.theme_preference, false);
        self.system_fonts(&ctx);
        crate::kit::text::fit_tooltips(&ctx);
        // An open right-click menu owns the keys; before anyone reads them.
        crate::context_menu::hold_keys(&ctx);
        // The open pin-mux panel owns the keys, as a modal does.
        crate::pin_mux::hold_keys(&ctx);
        let pcb_3d = self.workspace == Workspace::Pcb && self.pcb.is_3d();
        open_timing::report(self.open_timing.frame(pcb_3d, std::time::Instant::now()));
        self.scene.receive();
        self.poll_sheet(&ctx);
        self.file_effects(&ctx);
        if let Some(saved_path) = self.files.take_saved_path() {
            self.thumbnails.schedule_capture(
                &ctx,
                saved_path,
                Arc::clone(self.engine.project_arc()),
                self.now,
            );
        }
        self.thumbnails.poll(&ctx);
        self.refill_fills(&ctx);
        self.poll_autoroute(&ctx);
        self.poll_routing_tools(&ctx);
        self.sync_pdn_heatmap(&ctx);
        self.poll_engine_worker(&ctx);
        self.poll_ai_balance(&ctx);
        self.serve_run_new();
        self.serve_run_save();
        self.recent_projects(&ctx);
        // What a generator's answer lets run.
        self.serve_generator_wait(&ctx);
        // Assistants' requests, between the last frame and this one's
        // editors.
        self.serve_live(&ctx);
        // The assistant chat's tool calls, likewise, and a workflow run's.
        self.serve_assistant(&ctx);
        self.serve_run(&ctx);
        // A dropped PDF offers the datasheet workflow (`offer_when`); new
        // workflow cards join the chat's transcript; what the person chose
        // on them reaches the run.
        self.workflow_frame(&ctx);
        self.serve_cards(&ctx);
        self.serve_blocks();
        self.larger_keys(&ctx);
        self.library_sources(&ctx);
        self.component_subject(&ctx);
        // A2: the Component workspace catalog's action and feed.
        self.catalog(&ctx);
        // The key reveal watches ⌘ and ⌥ before anyone takes a key; key
        // tips, while shown, take the keys themselves.
        self.reveal_input(&ctx);
        self.list_prefs(&ctx);
        self.window_state(&ctx);
        // A key being recorded in Settings reaches nothing else.
        self.record_key(&ctx);
        // The palette's keys come before any canvas sees them.
        self.early_keys(&ctx);
        self.help.poll(&self.engine, &ctx);
        self.help.keys(&ctx);
        self.command_palette(&ctx);
        self.system_windows(&ctx);
        self.escape_review(&ctx);
        self.sync_workspace_stage();
        self.app_bar(ui);
        if !self.in_home() {
            if self.assembly.workspace_active {
                self.assembly.sync_from_workspace(
                    &self.project_workspace,
                    &self.engine,
                    self.document_epoch,
                );
                self.assembly_ribbon(ui);
                self.commit_assembly_to_workspace();
                self.assistant_column(ui);
            } else {
                self.ribbon(ui);
                if crate::shell::take_assembly_workspace_request(&ctx) {
                    self.assembly.workspace_active = true;
                    self.assembly.sync_from_workspace(
                        &self.project_workspace,
                        &self.engine,
                        self.document_epoch,
                    );
                    ctx.request_repaint();
                }
                self.assistant_column(ui);
            }
        }
        if !self.in_home() && self.assembly.workspace_active {
            self.assembly_workspace_area(ui);
            self.commit_assembly_to_workspace();
        } else {
            self.scene.viewport.set_assembly_overlay(None);
            self.workspace_area(ui);
        }
        self.sync_block_selection();
        if self.resize_reroute.observe(&self.engine) {
            ctx.request_repaint();
        }
        self.production_folder();
        if self.pcb.take_firmware_export_requested() {
            self.open_firmware_export();
        }
        if std::mem::take(&mut self.part.publish_hub_requested) {
            self.open_hub_part_publish();
        }
        // Draft edits commit once their gesture ends, as one undo step.
        self.part_requests();
        self.library_requests(&ctx);
        let draft = self.part.commit(&ctx, &self.engine);
        self.apply(&ctx, Origin::Command, draft);
        // A command held for a field's commit runs next: the file workflow
        // must already hold the document the field committed to.
        self.project_workspace.observe_active(&self.engine);
        self.files
            .observe_workspace(&self.engine, &self.project_workspace, ctx.input(|i| i.time));
        self.dispatch_keys(&ctx);
        self.list_changes(&ctx);
        self.native_menu(&ctx);
        guard_close(&ctx, &mut self.files, self.closing);
        self.project_workspace.observe_active(&self.engine);
        self.files
            .observe_workspace(&self.engine, &self.project_workspace, ctx.input(|i| i.time));
        self.files.dialogs_with_recovery(&ctx, !self.in_home());
        self.show_workspace_dialog(&ctx);
        self.sources.dialogs(&ctx);
        self.messages_window(&ctx);
        self.settings(&ctx);
        self.project_sync_window(&ctx);
        self.part_publish_window(&ctx);
        self.hardware_diff_window(&ctx);
        self.team_files_window(&ctx);
        crate::assembly_ui::assembly_window_ui(&ctx, &mut self.assembly);
        self.commit_assembly_to_workspace();
        self.assembly_sync.poll(&ctx, &mut self.assembly);
        self.handle_assembly_actions(&ctx);
        self.commit_assembly_to_workspace();
        self.reproducer_window(&ctx);
        self.firmware_export_window(&ctx);
        self.hub_part_publish_window(&ctx);
        if self.part_issue_modal.open {
            let registry_url = sparksmith_io::settings::effective_registry_url(
                self.sources
                    .online()
                    .map(|_| "")
                    .unwrap_or(sparksmith_io::settings::DEFAULT_REGISTRY_URL),
            );
            let signed_in = self.project_sync.is_signed_in()
                || sparksmith_assist::model::keys::account_token_has(&registry_url);
            self.part_issue_modal.show(&ctx, signed_in, &registry_url);
        } else {
            self.part_issue_modal.poll_pending();
        }
        self.poll_feedback_capture(&ctx);
        self.feedback_modal_window(&ctx);
        self.live_windows(&ctx);
        self.update_windows(&ctx);
        self.resolve_context_help(&ctx);
        ctx.data_mut(|d| d.remove::<bool>(egui::Id::unique("issue-context-help")));
        self.reveal_overlay(&ctx);
        self.feedback(&ctx);
        self.unclaimed_refusals(&ctx);
        if !self.in_home() {
            self.request_model(&ctx);
        }
        self.step_capture(&ctx);
        if self.open_timing.pending() {
            ctx.request_repaint();
        }
        if let Some(turn) = self.assistant.turn.as_mut() {
            let delta_ms = u64::try_from(frame_started.elapsed().as_millis()).unwrap_or(u64::MAX);
            turn.metrics.record_ui_frame_stall_ms(delta_ms);
        }
    }

    /// Items chosen in the macOS menu bar, before egui reads this frame's
    /// input: a field's own keys join the input; commands wait for `ui`,
    /// and a press of the same key is dropped, so it runs once. Then this
    /// frame's step of what the person did.
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        #[cfg(target_os = "macos")]
        if let Some(mut menu) = self.native_menu.take() {
            let choices = self.menu_now(ctx, |now| menu.take(now));
            self.native_menu = Some(menu);
            for choice in choices {
                if let crate::menu_bar::Choice::OpenRecent(path) = choice {
                    self.menu_recent.push(path);
                    continue;
                }
                crate::menu_bar::deliver(choice, &self.registry, raw, &mut self.menu_runs, || {
                    arboard::Clipboard::new()
                        .and_then(|mut clipboard| clipboard.get_text())
                        .ok()
                });
            }
        }
        self.steps.next(raw, ctx.text_edit_focused());
        if self.capture.is_some() {
            raw.events
                .retain(|event| !matches!(event, egui::Event::PointerMoved(_)));
            raw.events.push(egui::Event::PointerGone);
        }
    }

    /// The app ends without asking only when something other than a quit
    /// ends it (a signal, a system quit on a platform that does not ask, a
    /// quit macOS forces): unsaved work then goes to this session's recovery
    /// snapshot, which the next launch offers to restore.
    /// It is waited for until it is written; a signal ends the app at once,
    /// this wait included.
    fn on_exit(&mut self) {
        let product = sparksmith_core::product::NAME;
        let mut say = |text: &str| eprintln!("{product}: {text}");
        if let Err(error) = self.files.keep_for_recovery(&mut say) {
            say(&format!(
                "Unsaved work could not be kept for recovery: {error}"
            ));
        }
        self.launch_after_update();
    }
}

/// The chip over a 3D view showing its last model while a newer one is
/// prepared (or failed: the error, the last model still shown), at the
/// top right of `area`, left of the issues badge (`badge`) when one shows.
fn updating_chip(
    ui: &mut egui::Ui,
    area: egui::Rect,
    badge: Option<egui::Rect>,
    failed: Option<&str>,
) {
    let t = sparksmith_ui::theme::Tokens::get();
    let text = failed.unwrap_or("Updating");
    let right = badge.map_or(area.right(), |b| b.left());
    let width = if failed.is_some() {
        (right - area.left() - 2.0 * t.space_8).clamp(0.0, 480.0)
    } else {
        ui.painter()
            .layout_no_wrap(
                text.to_owned(),
                egui::FontId::proportional(t.font_small),
                t.text_dim,
            )
            .size()
            .x
            + t.font_small
            + 3.0 * t.space_8
    };
    let rect = egui::Rect::from_min_size(
        egui::pos2(right - width - t.space_8, area.top() + t.space_8),
        egui::vec2(width, t.control_height),
    );
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect));
    let level = failed.map(|_| crate::kit::severity::Level::Error);
    crate::kit::status_chip(&mut child, level, text);
}

/// Follow the operating system's light or dark appearance, like Solidcraft's
/// default "system" theme. `theme::apply` sets egui's theme to light or
/// dark, and egui would pass that on to the native window; a macOS window
/// given an appearance no longer reports the system's changes, so the app
/// would keep its launch theme. The window is left to follow the system,
/// as Solidcraft's `prefs::sync_window_theme` does (MIT option; see
/// ATTRIBUTION.md).
fn follow_system_theme(
    ctx: &egui::Context,
    preference: sparksmith_io::settings::ThemePreference,
    force: bool,
) {
    use sparksmith_io::settings::ThemePreference;
    if force {
        ctx.options_mut(|o| o.sync_window_theme = false);
    }
    let dark = match preference {
        ThemePreference::Light => false,
        ThemePreference::Dark => true,
        ThemePreference::System => ctx.system_theme().is_none_or(|t| t == egui::Theme::Dark),
    };
    if force || dark != theme::is_dark() {
        theme::set_dark(dark);
        theme::apply(ctx);
    }
}

/// The shortcuts sheet's rows for `filter`, every group flattened (tests
/// outside the app module check the sheet follows the keymap).
#[cfg(test)]
pub(crate) fn sheet_rows(
    registry: &crate::commands::Registry,
    filter: &str,
    active: &[crate::commands::Context],
) -> Result<Vec<(String, String)>, String> {
    let entries = registry.help_entries()?;
    let index = entries.into_iter().map(|e| (e.id.clone(), e)).collect();
    Ok(shortcut_sheet::groups(&index, registry, filter, active)
        .into_iter()
        .flat_map(|g| g.rows)
        .collect())
}

#[cfg(test)]
#[path = "app/annotate_tests.rs"]
mod annotate_tests;
#[cfg(test)]
#[path = "app/block_tests.rs"]
mod block_tests;
#[cfg(test)]
#[path = "app/board_param_tests.rs"]
mod board_param_tests;
#[cfg(test)]
#[path = "app/board_text_tests.rs"]
mod board_text_tests;
#[cfg(test)]
#[path = "app/browser_pcb_tests.rs"]
mod browser_pcb_tests;
#[cfg(test)]
#[path = "app/browser_tree_tests.rs"]
mod browser_tree_tests;
#[cfg(test)]
#[path = "app/coop_guard_tests.rs"]
mod coop_guard_tests;
#[cfg(test)]
#[path = "app/dimension_2d_tests.rs"]
mod dimension_2d_tests;
#[cfg(test)]
#[path = "app/dimension_3d_tests.rs"]
mod dimension_3d_tests;
#[cfg(test)]
#[path = "app/dimension_list_tests.rs"]
mod dimension_list_tests;
#[cfg(test)]
#[path = "app/fill_store_tests.rs"]
mod fill_store_tests;
#[cfg(test)]
#[path = "app/flow_tests.rs"]
mod flow_tests;
#[cfg(test)]
#[path = "app/generator_wait_tests.rs"]
mod generator_wait_tests;
#[cfg(test)]
#[path = "app/items_tests.rs"]
mod items_tests;
#[cfg(test)]
#[path = "app/items_views_tests.rs"]
mod items_views_tests;
#[cfg(test)]
#[path = "app/keepout_tests.rs"]
mod keepout_tests;
#[cfg(test)]
#[path = "app/mapping_scroll_tests.rs"]
mod mapping_scroll_tests;
#[cfg(test)]
#[path = "app/open_project_tests.rs"]
mod open_project_tests;
#[cfg(test)]
#[path = "app/part_discard_tests.rs"]
mod part_discard_tests;
#[cfg(test)]
#[path = "app/parts_band_tests.rs"]
mod parts_band_tests;
#[cfg(test)]
#[path = "app/paste_table_tests.rs"]
mod paste_table_tests;
#[cfg(test)]
#[path = "app/power_port_tests.rs"]
mod power_port_tests;
#[cfg(test)]
#[path = "app/schematic_review_tests.rs"]
mod schematic_review_tests;
#[cfg(test)]
#[path = "app/search_tests.rs"]
mod search_tests;
#[cfg(test)]
#[path = "app/via_tests.rs"]
mod via_tests;

#[cfg(test)]
#[path = "app/ax_harness.rs"]
pub(crate) mod ax_harness;
#[cfg(test)]
#[path = "app/variants_tests.rs"]
mod variants_tests;
#[cfg(test)]
#[path = "app/view3d_qa_tests.rs"]
mod view3d_qa_tests;

#[cfg(test)]
#[path = "app/hover_card_tests.rs"]
mod hover_card_tests;

#[cfg(test)]
#[path = "app/ax_tests.rs"]
mod ax_tests;

#[cfg(test)]
#[path = "app/pin_mux_keys_tests.rs"]
mod pin_mux_keys_tests;

#[cfg(test)]
#[path = "app/update_tests.rs"]
mod update_tests;

#[cfg(test)]
#[path = "app/qa_shard1_tests.rs"]
mod qa_shard1_tests;

// The font tests rely on macOS system fonts, so the module only exists there.
#[cfg(all(test, target_os = "macos"))]
mod font_tests {
    use sparksmith_ui::fonts;
    use sparksmith_ui::ui_kit::type_face;

    /// The bundled faces have no CJK glyphs; the system fallbacks the app
    /// installs once found do (macOS ships Hiragino), in every family a
    /// name may use, the monospace of fields too.
    #[test]
    #[cfg(target_os = "macos")]
    fn japanese_names_draw_with_the_system_fonts() {
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let frame = |ctx: &egui::Context| {
            crate::test_frame::run(ctx, Default::default(), |_| {});
        };
        frame(&ctx);
        let draws = |ctx: &egui::Context, font: &egui::FontId| {
            ctx.fonts_mut(|f| f.has_glyphs(font, "日本語"))
        };
        let sans = egui::FontId::proportional(13.0);
        let mono = egui::FontId::monospace(13.0);
        assert!(!draws(&ctx, &sans), "the bundled faces lack CJK");
        install_system_fonts(&ctx);
        frame(&ctx);
        assert!(draws(&ctx, &sans) && draws(&ctx, &mono));
    }

    /// Hiragino's ⇧ stands half as tall again as a capital; the status line
    /// and menus show it beside letters, so it must keep to their size, with
    /// one point for rounding. Measured on the glyphs as rasterized, for each
    /// family that shows shortcuts.
    #[test]
    #[cfg(target_os = "macos")]
    fn the_shift_glyph_stays_the_size_of_a_capital_with_the_system_fonts() {
        let ctx = egui::Context::default();
        install_system_fonts(&ctx);
        crate::test_frame::run(&ctx, Default::default(), |_| {});
        for font in [
            egui::FontId::proportional(13.0),
            egui::FontId::proportional(11.0),
            type_face::semibold(13.0),
            egui::FontId::monospace(13.0),
        ] {
            let galley = ctx.fonts_mut(|f| {
                f.layout_no_wrap("L⇧".to_owned(), font.clone(), egui::Color32::WHITE)
            });
            let heights: Vec<f32> = galley.rows[0]
                .row
                .glyphs
                .iter()
                .map(|glyph| glyph.uv_rect.size.y)
                .collect();
            assert_eq!(heights.len(), 2, "{font:?}");
            let (capital, shift) = (heights[0], heights[1]);
            assert!(
                capital > 0.0 && shift <= capital + 1.0,
                "{font:?}: ⇧ is {shift} tall beside L at {capital}"
            );
        }
    }

    /// The system's fallback fonts in `ctx`, once the search found them.
    #[cfg(target_os = "macos")]
    fn install_system_fonts(ctx: &egui::Context) {
        fonts::load_system_fonts_in_background(ctx);
        for _ in 0..600 {
            if fonts::system_fonts_ready() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(fonts::system_fonts_ready(), "the search finished");
        fonts::setup_fonts_without_waiting(ctx, "en");
    }
}

#[cfg(test)]
mod edit_copy_tests {
    use sparksmith_core::Engine;

    /// Edit a copy is one `library.edit_copy`: one engine Undo takes the
    /// import and the drafts back, one Redo brings them back, and a
    /// repeat changes nothing.
    #[test]
    fn edit_a_copy_is_one_undo_step() -> Result<(), Box<dyn std::error::Error>> {
        let (_, bundle) = crate::part_editor::sample_item()?;
        let mut engine = Engine::default();
        let kept = (engine.project().clone(), engine.drafts().clone());
        let before = engine.revision();
        let copied = crate::part_editor::edit_copy(&mut engine, bundle.clone())?;
        assert!(copied.changed);
        assert_eq!(engine.revision(), before + 1, "one engine step");
        let copy = (engine.project().clone(), engine.drafts().clone());
        engine.undo()?;
        assert_eq!((engine.project().clone(), engine.drafts().clone()), kept);
        engine.redo()?;
        assert_eq!((engine.project().clone(), engine.drafts().clone()), copy);
        let again = crate::part_editor::edit_copy(&mut engine, bundle)?;
        assert!(!again.changed);
        assert_eq!(again.lineage, copied.lineage);
        Ok(())
    }
}

#[cfg(test)]
mod quit_tests {
    use super::{file_ui, guard_close, quit_through_registry};
    use crate::commands::{Chord, Context, Registry, active_contexts};
    use sparksmith_core::{Engine, Operation, schematic::SchematicCommand};

    type Fallible<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn input(events: Vec<egui::Event>, close: bool) -> egui::RawInput {
        let mut input = egui::RawInput {
            events,
            ..Default::default()
        };
        if close {
            input
                .viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .events
                .push(egui::ViewportEvent::Close);
        }
        input
    }

    fn commands(output: &egui::FullOutput) -> Vec<egui::ViewportCommand> {
        output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|v| v.commands.clone())
            .unwrap_or_default()
    }

    /// The window's close button with unsaved work: the close is cancelled
    /// and the unsaved-changes question is asked instead. Once answered
    /// (`closing`), a close request goes through.
    #[test]
    fn the_close_button_asks_about_unsaved_work() -> Fallible {
        let dir = tempfile::tempdir()?;
        let ctx = egui::Context::default();
        let mut engine = Engine::demo()?;
        let mut files = file_ui::FileUi::with_directory(
            &ctx,
            rfd::AsyncFileDialog::new(),
            &engine,
            dir.path().to_path_buf(),
        );
        engine.apply(
            engine.revision(),
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Unsaved".into(),
            }),
        )?;
        files.observe(&engine, 0.0);
        let output = crate::test_frame::run(&ctx, input(vec![], true), |ui| {
            guard_close(ui.ctx(), &mut files, false);
        });
        assert!(commands(&output).contains(&egui::ViewportCommand::CancelClose));
        assert!(files.prompting(), "no unsaved-changes question");
        let output = crate::test_frame::run(&ctx, input(vec![], true), |ui| {
            guard_close(ui.ctx(), &mut files, true);
        });
        assert!(!commands(&output).contains(&egui::ViewportCommand::CancelClose));
        Ok(())
    }

    /// ⌘Q is the registry's `app.quit`, in every context and while typing.
    /// egui's own ⌘Q, which would close the window without asking, is off.
    #[test]
    fn quit_key_is_the_registry_command() -> Fallible {
        let registry = Registry::standard();
        let quit = Chord::cmd(egui::Key::Q);
        for context in Context::ALL {
            let command = registry
                .resolve(quit, &active_contexts(context))
                .ok_or_else(|| format!("⌘Q does nothing in {context:?}"))?;
            assert_eq!(command.id, "app.quit", "{context:?}");
            assert!(super::command_dispatch::dispatchable(
                command, quit, true, true
            ));
        }
        let press = egui::Event::Key {
            key: egui::Key::Q,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        };
        let plain = egui::Context::default();
        let output = crate::test_frame::run(&plain, input(vec![press.clone()], false), |_| {});
        assert!(
            commands(&output).contains(&egui::ViewportCommand::Close),
            "egui's default quit key closes directly"
        );
        let ctx = egui::Context::default();
        quit_through_registry(&ctx);
        let output = crate::test_frame::run(&ctx, input(vec![press], false), |_| {});
        assert!(!commands(&output).contains(&egui::ViewportCommand::Close));
        Ok(())
    }
}

#[cfg(test)]
mod theme_tests {
    /// The app follows the system's appearance, so it never tells the
    /// native window to be light or dark: a macOS window given an
    /// appearance stops reporting the system's changes, and the app would
    /// keep its launch theme.
    #[test]
    fn following_the_system_theme_leaves_the_window_appearance_alone() {
        use sparksmith_io::settings::ThemePreference;
        let ctx = egui::Context::default();
        super::follow_system_theme(&ctx, ThemePreference::System, true);
        for _ in 0..3 {
            let output = crate::test_frame::run(
                &ctx,
                egui::RawInput {
                    system_theme: Some(egui::Theme::Dark),
                    ..Default::default()
                },
                |ui| {
                    super::follow_system_theme(ui.ctx(), ThemePreference::System, false);
                },
            );
            let told: Vec<_> = output
                .viewport_output
                .values()
                .flat_map(|v| v.commands.iter())
                .filter(|c| matches!(c, egui::ViewportCommand::SetTheme(_)))
                .collect();
            assert!(told.is_empty(), "{told:?}");
        }
    }

    #[test]
    fn theme_preference_light_applies_immediately_and_persists()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::settings_window::search_settings;
        use crate::library_sources::LibrarySources;
        use sparksmith_io::settings::{
            InterfaceSettings, ThemePreference, UserDirs, read_settings,
        };
        let dir = tempfile::tempdir()?;
        let dirs = UserDirs {
            config: dir.path().join("config"),
            cache: dir.path().join("cache"),
        };
        let want = InterfaceSettings {
            auto_reload_linked_design: true,
            theme: ThemePreference::Light,
        };
        let mut sources = LibrarySources::new(Some(dirs.clone()));
        sources.set_interface_settings(want);
        sources.wait()?;
        assert_eq!(sources.problem(), None);

        let reloaded = LibrarySources::new(Some(dirs.clone()));
        assert_eq!(reloaded.interface_settings(), want);
        assert_eq!(read_settings(&dirs.settings_path())?.interface, want);
        assert!(!dirs.config.join("interface-prefs.json").exists());
        assert!(!dirs.config.join("viewport-3d.json").exists());

        let ctx = egui::Context::default();
        // Start in Dark with no system theme (Linux X11/Xvfb case).
        super::follow_system_theme(&ctx, ThemePreference::System, true);
        assert!(sparksmith_ui::theme::is_dark());

        // Switching to Light applies Light visuals on the very next frame even
        // when `system_theme` is `None`.
        let _ = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                system_theme: None,
                ..Default::default()
            },
            |ui| super::follow_system_theme(ui.ctx(), ThemePreference::Light, false),
        );
        assert!(
            !sparksmith_ui::theme::is_dark(),
            "ThemePreference::Light must switch Tokens to Light immediately"
        );
        assert_eq!(
            ctx.theme(),
            egui::Theme::Light,
            "ThemePreference::Light must apply light egui visuals immediately"
        );

        // Live search for "theme" finds Interface › Theme.
        let hits = search_settings("theme");
        assert!(
            hits.iter().any(|e| e.label == "Theme"),
            "searching 'theme' should find Interface › Theme"
        );

        // Restore Dark so parallel tests in the same process aren't perturbed.
        super::follow_system_theme(&ctx, ThemePreference::Dark, true);
        Ok(())
    }
}

#[cfg(test)]
mod r3_assembly_wiring_tests {
    use super::ax_harness::{Ax, Fallible};
    use super::*;
    use crate::collab_ui::LiveSessionStatus;
    use sparksmith_assembly::{AssemblySpec, BoardEntry, BoardSubstrate, TransformSpec};
    use sparksmith_core::format::{AssemblyManifestEntry, PreservedEntry};
    use sparksmith_core::units::{Angle, Nm};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    #[test]
    fn pick_open_assembly_selects_clicked_id_and_return_to_board_refuses_unknown() -> Fallible {
        let mut ax = Ax::new(Workspace::Pcb)?;
        let (sensor_slug, _) = ax.app.project_workspace.add_board(
            "Sensor",
            Some("sensor"),
            &mut ax.app.engine,
            Default::default(),
        )?;
        assert_eq!(sensor_slug, "sensor");

        let asm1 = AssemblySpec::new(
            "First Assembly",
            vec![BoardEntry {
                id: "main".into(),
                title: Some("Main".into()),
                prefix: Some("B1".into()),
                board_id: Some("main".into()),
                project_path: None,
                grounded: true,
                initial_pose: TransformSpec::IDENTITY,
                thickness_override_nm: None,
                substrate: BoardSubstrate::Rigid,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            }],
        );
        let asm2 = AssemblySpec::new(
            "Second Assembly",
            vec![BoardEntry {
                id: "sensor-occ".into(),
                title: Some("Sensor Occurrence".into()),
                prefix: Some("S1".into()),
                board_id: Some("sensor".into()),
                project_path: None,
                grounded: true,
                initial_pose: TransformSpec::new(
                    [Nm::new(50_000_000)?, Nm::ZERO, Nm::ZERO],
                    [Angle::ZERO; 3],
                ),
                thickness_override_nm: None,
                substrate: BoardSubstrate::Rigid,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            }],
        );
        ax.app.project_workspace.assemblies = vec![
            AssemblyManifestEntry {
                id: "asm-1".into(),
                name: "First Assembly".into(),
                path: "assemblies/asm-1.sparksmith-asm.json".into(),
            },
            AssemblyManifestEntry {
                id: "asm-2".into(),
                name: "Second Assembly".into(),
                path: "assemblies/asm-2.sparksmith-asm.json".into(),
            },
        ];
        ax.app.project_workspace.extra_entries.insert(
            "assemblies/asm-1.sparksmith-asm.json".into(),
            PreservedEntry::Text(Arc::from(serde_json::to_vec_pretty(&asm1)?)),
        );
        ax.app.project_workspace.extra_entries.insert(
            "assemblies/asm-2.sparksmith-asm.json".into(),
            PreservedEntry::Text(Arc::from(serde_json::to_vec_pretty(&asm2)?)),
        );

        // Clicking Assembly #2 in Browser opens Assembly #2 (NEVER Assembly #1).
        ax.app.pick(browser::Pick::OpenAssembly("asm-2".into()));
        assert!(ax.app.assembly.open);
        assert_eq!(ax.app.assembly.active_assembly_id.as_deref(), Some("asm-2"));
        assert_eq!(
            ax.app
                .assembly
                .loaded
                .as_ref()
                .map(|l| l.spec.name.as_str()),
            Some("Second Assembly")
        );

        // ReturnToBoard with an unknown board ID MUST refuse and stay in Assembly workspace!
        ax.app.assembly.workspace_active = true;
        ax.app
            .assembly
            .pending_actions
            .push(crate::assembly_ui::AssemblyUiAction::ReturnToBoard(
                "missing-board".into(),
            ));
        ax.app.handle_assembly_actions(&ax.ctx);
        assert!(
            ax.app.assembly.workspace_active,
            "unknown board must not leave assembly workspace"
        );
        assert!(ax.app.assembly.error.is_some());

        // ReturnToBoard with resolved valid board_id switches cleanly to that board!
        ax.app.switch_board("main");
        assert_eq!(ax.app.project_workspace.active_board_id(), "main");
        ax.app.assembly.workspace_active = true;
        ax.app
            .assembly
            .pending_actions
            .push(crate::assembly_ui::AssemblyUiAction::ReturnToBoard(
                "sensor".into(),
            ));
        ax.app.handle_assembly_actions(&ax.ctx);
        assert!(!ax.app.assembly.workspace_active);
        assert_eq!(ax.app.project_workspace.active_board_id(), "sensor");
        Ok(())
    }

    #[test]
    fn board_switch_and_document_replaced_disconnect_coop_and_reset_assembly_state() -> Fallible {
        let mut ax = Ax::new(Workspace::Pcb)?;
        let _ = ax.app.project_workspace.add_board(
            "Sensor",
            Some("sensor"),
            &mut ax.app.engine,
            Default::default(),
        )?;
        assert_eq!(ax.app.project_workspace.active_board_id(), "sensor");

        // Simulate active Co-op room on board `sensor`, then switch to `main`.
        ax.app.project_sync.set_test_coop_session(
            LiveSessionStatus::Connected {
                room_id: "room-1".into(),
                peer_count: 2,
                role: sparksmith_hub_contract::collab::CollabRole::Editor,
                pending_ops: 0,
                server_seq: 1,
            },
            "sess-1".into(),
            Vec::new(),
            Some("https://hub.sparksmith.io/invite/test".into()),
        );
        ax.app.switch_board("main");
        assert_eq!(ax.app.project_workspace.active_board_id(), "main");
        assert!(
            matches!(ax.app.project_sync.coop.status, LiveSessionStatus::Offline),
            "switching boards must cleanly leave active Co-op room"
        );

        // Populate Project A assembly & Co-op state, then replace document -> Project B sees zero A state!
        let prev_epoch = ax.app.document_epoch;
        ax.app.assembly.hub_project_input = "acme/project-a".into();
        ax.app.assembly.active_assembly_id = Some("asm-a".into());
        ax.app.assembly.last_hub_assembly_rev = Some(5);
        ax.app.project_sync.set_test_coop_session(
            LiveSessionStatus::Connected {
                room_id: "room-2".into(),
                peer_count: 2,
                role: sparksmith_hub_contract::collab::CollabRole::Editor,
                pending_ops: 0,
                server_seq: 3,
            },
            "sess-2".into(),
            Vec::new(),
            None,
        );

        ax.app.document_replaced();
        assert!(ax.app.document_epoch > prev_epoch);
        assert!(ax.app.assembly.hub_project_input.is_empty());
        assert!(ax.app.assembly.active_assembly_id.is_none());
        assert!(ax.app.assembly.last_hub_assembly_rev.is_none());
        assert!(ax.app.assembly.loaded.is_none());
        assert!(
            matches!(ax.app.project_sync.coop.status, LiveSessionStatus::Offline),
            "document replacement must leave any active Co-op room"
        );
        Ok(())
    }

    /// `PE-1`: A background fill store bumps `Engine::revision()` while keeping
    /// `Engine::still_at(base_revision) == true`. Finished SparkRoute and
    /// routing tool (`Fanout`/`TunePairs`) results must be applied rather than
    /// discarded after a fill store, while a real document edit must still
    /// discard stale results.
    #[test]
    fn background_fill_store_does_not_discard_finished_autoroute_or_routing_tools() -> Fallible {
        use sparksmith_core::layout::autoroute::escape::{FanoutRequest, plan_fanout};
        use sparksmith_core::layout::autoroute::{AutorouteBrief, RoutingProfile, plan_autoroute};
        use sparksmith_core::schematic::SchematicCommand;

        let showcase = Engine::showcase()?;
        let tree = sparksmith_core::format::encode_tree(&showcase.to_file())?;
        let opened = sparksmith_core::format::decode_tree(
            &tree,
            sparksmith_core::format::LoadMode::Full,
        )?;
        let mut ax = Ax::new(Workspace::Pcb)?;
        ax.app.replace(opened, None, None, false, None);

        let opening = ax.app.engine.opening();
        let base_rev = ax.app.engine.revision();
        let mut plan = plan_autoroute(
            ax.app.engine.project(),
            &AutorouteBrief::default(),
            &RoutingProfile::default(),
        )?;
        plan.refill_pours = true;
        let fanout_plan = plan_fanout(ax.app.engine.project(), &FanoutRequest::default())?;

        // Simulate background fill worker storing fills between start and poll.
        assert!(ax.app.engine.refill_stale()? > 0);
        assert!(ax.app.engine.revision() > base_rev);
        assert!(ax.app.engine.still_at(base_rev));

        // 1. Finished SparkRoute result at `base_rev` must NOT be discarded!
        ax.app.last_autoroute_report = None;
        ax.app.handle_finished_autoroute(
            &ax.ctx.clone(),
            crate::autoroute_worker::FinishedAutoroute {
                opening,
                base_revision: base_rev,
                elapsed_secs: 0.1,
                elapsed_ms: 100,
                origin: crate::autoroute_worker::AutorouteOrigin::Manual,
                outcome: Ok(plan.clone()),
            },
        );
        assert!(
            ax.app.last_autoroute_report.is_some(),
            "SparkRoute result must not be discarded after a background fill store (PE-1)"
        );

        // 2. Finished routing tool (Fanout) at a pre-fill base revision must NOT be discarded!
        // Reset stale fills via a fresh showcase reopen so we can trigger a fill store again.
        let opened2 = sparksmith_core::format::decode_tree(
            &tree,
            sparksmith_core::format::LoadMode::Full,
        )?;
        ax.app.replace(opened2, None, None, false, None);
        let opening2 = ax.app.engine.opening();
        let base_rev2 = ax.app.engine.revision();
        assert!(ax.app.engine.refill_stale()? > 0);
        assert!(ax.app.engine.revision() > base_rev2);
        assert!(ax.app.engine.still_at(base_rev2));
        ax.app.messages.clear();
        ax.app.handle_finished_routing_tool(
            crate::autoroute_worker::FinishedRoutingTool {
                opening: opening2,
                base_revision: base_rev2,
                elapsed_secs: 0.05,
                outcome: crate::autoroute_worker::RoutingToolOutcome::Fanout(Ok(fanout_plan)),
            },
        );
        assert!(
            !ax.app
                .messages
                .entries()
                .any(|m| m.text.contains("result discarded")),
            "routing tool result must not be discarded after a background fill store (PE-1)"
        );

        // 3. A real document edit invalidates `still_at(base_rev2)` and MUST discard stale results.
        ax.app.engine.apply(
            ax.app.engine.revision(),
            Operation::Schematic(SchematicCommand::RenameProject {
                name: "Edited While Routing".into(),
            }),
        )?;
        assert!(!ax.app.engine.still_at(base_rev2));
        ax.app.last_autoroute_report = None;
        ax.app.handle_finished_autoroute(
            &ax.ctx.clone(),
            crate::autoroute_worker::FinishedAutoroute {
                opening: opening2,
                base_revision: base_rev2,
                elapsed_secs: 0.1,
                elapsed_ms: 100,
                origin: crate::autoroute_worker::AutorouteOrigin::Manual,
                outcome: Ok(plan),
            },
        );
        assert!(
            ax.app.last_autoroute_report.is_none(),
            "real document edit must discard stale SparkRoute result"
        );
        Ok(())
    }
}

/// When a background fill store advances `Engine::revision()` while an
/// assistant `layout.autoroute` job is running (`Engine::still_at(base_rev)`
/// still holds), update any matching `expected_revision` fields in the held
/// request so replay matches the staged plan cleanly (`PE-1`).
fn update_staged_autoroute_revision(
    input: &mut serde_json::Value,
    base_revision: u64,
    current_revision: u64,
) {
    let update_field = |obj: &mut serde_json::Map<String, serde_json::Value>| {
        if obj
            .get("expected_revision")
            .and_then(serde_json::Value::as_u64)
            == Some(base_revision)
        {
            obj.insert(
                "expected_revision".to_owned(),
                serde_json::json!(current_revision),
            );
        }
    };
    if let Some(obj) = input.as_object_mut() {
        update_field(obj);
        if let Some(params) = obj.get_mut("params").and_then(serde_json::Value::as_object_mut) {
            update_field(params);
        }
        if let Some(ops) = obj
            .get_mut("operations")
            .and_then(serde_json::Value::as_array_mut)
            && let Some(first) = ops.first_mut().and_then(serde_json::Value::as_object_mut)
            && let Some(params) = first
                .get_mut("params")
                .and_then(serde_json::Value::as_object_mut)
        {
            update_field(params);
        }
    }
}

/// The parts a Layout command moves (a drag, a typed position, a turn or
/// flip, a group move, align or distribute), whose pads the app checks for
/// a new short once it is applied.
fn moved_parts(operation: &Operation) -> Option<Vec<sparksmith_core::Id>> {
    use sparksmith_core::layout::LayoutCommand;
    match operation {
        Operation::Layout(LayoutCommand::MoveParts { moves, .. }) => {
            Some(moves.iter().map(|m| m.instance).collect())
        }
        Operation::Layout(
            LayoutCommand::Align { instances, .. } | LayoutCommand::Distribute { instances, .. },
        ) => Some(instances.clone()),
        _ => None,
    }
}

/// What a Layout delete says once it is applied: the object it removed.
fn deleted_line(operation: &Operation) -> Option<&'static str> {
    use sparksmith_core::instances::blocks::BlockCommand;
    use sparksmith_core::layout::LayoutCommand;
    Some(match operation {
        Operation::Layout(LayoutCommand::DeleteObjects { objects })
            if objects.parts.is_empty() && objects.tracks.len() == 1 && objects.vias.is_empty() =>
        {
            "Deleted the track"
        }
        Operation::Layout(LayoutCommand::DeleteObjects { objects })
            if objects.parts.is_empty() && objects.vias.len() == 1 && objects.tracks.is_empty() =>
        {
            "Deleted the via"
        }
        Operation::Layout(LayoutCommand::DeleteObjects { objects }) if objects.parts.is_empty() => {
            "Deleted the copper"
        }
        Operation::Layout(LayoutCommand::DeleteText { .. }) => "Deleted the text",
        Operation::Fill(FillCommand::Delete { .. }) => "Deleted the fill",
        Operation::Fill(FillCommand::DeleteKeepout { .. }) => "Deleted the keep-out",
        Operation::Block(BlockCommand::Delete { ids }) if ids.len() == 1 => "Deleted the block",
        Operation::Block(BlockCommand::Delete { .. }) => "Deleted the blocks",
        _ => return None,
    })
}
