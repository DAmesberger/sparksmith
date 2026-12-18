//! The app's one command path: keys, the command palette and the app bar
//! run registry commands here (`crate::commands`). A ribbon command sends
//! the same event as its button, so its editor returns the typed
//! operation the engine applies, exactly as for a click.
use super::App;
use super::command_palette::{PaletteEvent, PaletteRow};
use crate::commands::{Action, AppCommand, Chord, Command, Context, Handler, Registry};
use crate::file_ui;
use crate::kit::severity::Level;
use crate::shell::{Ribbon, RibbonEvent, Workspace};

/// What a ribbon offers now: its tab ids and its tools (id, enabled, tip).
pub(super) struct RibbonState {
    workspace: Workspace,
    tabs: Vec<&'static str>,
    tools: Vec<(&'static str, &'static str, bool, &'static str)>,
}

impl RibbonState {
    pub(super) fn of(workspace: Workspace, ribbon: &Ribbon) -> Self {
        let mut tools = Vec::new();
        for group in &ribbon.groups {
            for tool in &group.tools {
                tools.push((tool.id, tool.label, tool.enabled, tool.tip));
                for variant in &tool.menu {
                    tools.push((variant.id, variant.label, variant.enabled, variant.tip));
                }
            }
        }
        Self {
            workspace,
            tabs: ribbon.tabs.iter().map(|t| t.id).collect(),
            tools,
        }
    }

    /// Whether the ribbon can run `event` now; `Err` says why not.
    pub(super) fn allows(&self, event: RibbonEvent, context: Context) -> Result<(), String> {
        let elsewhere = || match context {
            // It applies everywhere, so this workspace just lacks it now.
            Context::Global => "Not available here".to_owned(),
            context => format!("Not available here; it applies in {}", context.label()),
        };
        match event {
            RibbonEvent::Tab(id) => self.tabs.contains(&id).then_some(()).ok_or_else(elsewhere),
            RibbonEvent::Tool(id) => match self.tools.iter().find(|t| t.0 == id) {
                Some((_, _, true, _)) => Ok(()),
                Some((_, label, false, "")) => Err(format!("{label} is unavailable now")),
                Some((_, _, false, tip)) => Err((*tip).to_owned()),
                None => Err(elsewhere()),
            },
            RibbonEvent::Workspace(_) | RibbonEvent::Issues => Ok(()),
        }
    }
}

/// Whether a pressed chord may run `command` now: a focused text field
/// keeps plain keys and its own undo, redo, clipboard and ⌘B; an open menu keeps plain
/// keys; canvas keys run where they are handled.
pub(super) fn dispatchable(command: &Command, chord: Chord, typing: bool, popup: bool) -> bool {
    if command.handler != Handler::Registry || !command.runnable() {
        return false;
    }
    let is_help = matches!(command.action, Action::App(AppCommand::Help));
    if !chord.command && !is_help && (typing || popup) {
        return false;
    }
    !(typing
        && matches!(
            command.action,
            Action::App(
                AppCommand::Undo
                    | AppCommand::Redo
                    | AppCommand::Cut
                    | AppCommand::Copy
                    | AppCommand::Paste
                    | AppCommand::SelectAll
                    | AppCommand::ToggleBrowser
                    | AppCommand::ToggleInspector
            )
        ))
}

/// Whether Cut, Copy or Paste can run in `workspace`: on the schematic
/// sheet only. Parts come from the schematic, so the board has none to paste.
pub(super) fn clipboard_availability(
    workspace: Workspace,
    schematic: &crate::schematic_editor::SchematicEditor,
    project: &sparksmith_core::Project,
    app: AppCommand,
) -> Result<(), String> {
    if workspace != Workspace::Schematic {
        return Err("Copy and paste work on the schematic sheet".into());
    }
    match app {
        AppCommand::Cut => schematic.can_cut(project),
        AppCommand::Copy => schematic.can_copy(project),
        _ => schematic.can_paste(),
    }
}

/// The key presses of this frame no one consumed, as chords. egui-winit
/// delivers ⌘X, ⌘C and ⌘V as clipboard events rather than keys.
pub(super) fn presses(ctx: &egui::Context) -> Vec<Chord> {
    ctx.input(|i| {
        i.events
            .iter()
            .filter_map(|event| match event {
                egui::Event::Key {
                    key,
                    physical_key,
                    pressed: true,
                    repeat,
                    modifiers,
                } if !*repeat
                    || crate::commands::is_function_key(*key)
                    || physical_key.is_some_and(crate::commands::is_function_key) =>
                {
                    let resolved = physical_key
                        .filter(|k| crate::commands::is_function_key(*k))
                        .unwrap_or(*key);
                    Some(Chord {
                        key: resolved,
                        command: modifiers.command,
                        shift: modifiers.shift,
                        alt: modifiers.alt,
                    })
                }
                other => crate::menu_bar::clipboard_chord(other),
            })
            .collect()
    })
}

/// Commands pressed while a text field had the keyboard, held for one
/// frame so the field commits its edit first (`App::dispatch_keys`).
#[derive(Default)]
pub(super) struct AfterCommit(Vec<String>);

impl AfterCommit {
    /// The most commands held at once (a frame's own presses).
    const MAX: usize = 8;

    /// Take the keyboard from the focused field and hold `id` until the
    /// next frame, which the field commits in.
    pub(super) fn hold(&mut self, ctx: &egui::Context, id: String) {
        ctx.memory_mut(egui::Memory::stop_text_input);
        if self.0.len() < Self::MAX {
            self.0.push(id);
        }
        ctx.request_repaint();
    }

    /// The held commands, in the order pressed.
    pub(super) fn take(&mut self) -> Vec<String> {
        std::mem::take(&mut self.0)
    }
}

/// A command chosen in a menu: over a focused field it is held until the
/// field committed (as for its key, see `App::dispatch_keys`); otherwise
/// it is returned to run now.
#[cfg(any(target_os = "macos", test))]
pub(super) fn route(ctx: &egui::Context, held: &mut AfterCommit, id: String) -> Option<String> {
    if ctx.text_edit_focused() {
        held.hold(ctx, id);
        None
    } else {
        Some(id)
    }
}

impl App {
    /// The keyboard contexts in force, most specific first.
    pub(super) fn active_contexts(&self) -> Vec<Context> {
        if self.help.focused {
            return crate::commands::active_contexts(Context::Help);
        }
        self.workspace_contexts()
    }

    pub(super) fn workspace_contexts(&self) -> Vec<Context> {
        if self.assembly.workspace_active {
            return crate::commands::active_contexts(Context::Assembly);
        }
        let inner = match self.workspace {
            Workspace::Part => self.part.shortcut_context(),
            Workspace::Schematic => self.schematic.shortcut_context(),
            Workspace::Pcb => self.pcb.shortcut_context(),
        };
        crate::commands::active_contexts(inner)
    }

    fn ribbon_state(&mut self, workspace: Workspace) -> RibbonState {
        let ribbon = match workspace {
            Workspace::Part => self.part.ribbon(&self.engine),
            Workspace::Schematic => self.schematic.ribbon(&self.engine),
            Workspace::Pcb => self.pcb.ribbon(&self.engine),
        };
        RibbonState::of(workspace, &ribbon)
    }

    /// Whether `command` can run now; `Err` says why not. `ribbons` are
    /// the workspaces' ribbon states, built once per frame by the caller.
    pub(super) fn availability(
        &self,
        command: &Command,
        ribbons: &[RibbonState],
    ) -> Result<(), String> {
        match command.action {
            Action::Key => Err("Press the key in its tool".to_owned()),
            Action::App(app) => match app {
                AppCommand::Undo if !self.engine.can_undo() => Err("Nothing to undo".into()),
                AppCommand::Redo if !self.engine.can_redo() => Err("Nothing to redo".into()),
                AppCommand::Cut | AppCommand::Copy | AppCommand::Paste => clipboard_availability(
                    self.workspace,
                    &self.schematic,
                    self.engine.project(),
                    app,
                ),
                AppCommand::SelectAll if self.workspace == Workspace::Pcb => {
                    self.pcb.can_select_all()
                }
                AppCommand::SelectAll if self.workspace != Workspace::Schematic => {
                    Err("Select All works on the schematic sheet and the PCB".into())
                }
                AppCommand::SelectAll => self.schematic.can_select_all(),
                AppCommand::AutoLayoutSchematic if self.workspace != Workspace::Schematic => {
                    Err("Auto-layout works on the schematic sheet".into())
                }
                AppCommand::ClearRecent if self.sources.recent_projects().is_empty() => {
                    Err("No recent projects".into())
                }

                AppCommand::CycleEnclosureMode
                    if self.engine.project().assembly_links.is_empty() =>
                {
                    Err("Link a SolidCraft enclosure design first".into())
                }
                AppCommand::AssemblyMeasure | AppCommand::AssemblyEnclosureMode
                    if !self.assembly.workspace_active =>
                {
                    Err("Switch to the Assembly 3D workspace to use it".into())
                }
                AppCommand::Home if self.in_home() => Err("Already on the Home screen".into()),
                AppCommand::Save
                | AppCommand::SaveAs
                | AppCommand::SaveAsFolder
                | AppCommand::ShareZip
                | AppCommand::ProjectSync
                | AppCommand::CompareProjects
                | AppCommand::MultiBoardAssembly
                | AppCommand::Export
                | AppCommand::ExportStudioRender
                | AppCommand::ExportSchematicPdf
                | AppCommand::ExportFirmware
                    if self.in_home() =>
                {
                    Err("Open or create a project first".into())
                }
                AppCommand::Home
                | AppCommand::New
                | AppCommand::Open
                | AppCommand::OpenExample
                | AppCommand::ImportKicad
                | AppCommand::Save
                | AppCommand::SaveAs
                | AppCommand::SaveAsFolder
                | AppCommand::ShareZip
                | AppCommand::ProjectSync
                | AppCommand::Export
                | AppCommand::ExportStudioRender
                | AppCommand::ExportSchematicPdf
                    if self.files.busy() =>
                {
                    Err("Wait for the file operation to finish".into())
                }
                _ => Ok(()),
            },
            Action::PcbLayer(index) => {
                if self.pcb.is_3d() {
                    return Err("Switch to the Layout view to use it".into());
                }
                self.pcb.layer_at(index).map(|_| ())
            }
            Action::Pcb(toggle) => {
                let three_d = self.pcb.is_3d();
                match command.context {
                    Context::PcbLayout if three_d => {
                        return Err("Switch to the Layout view to use it".into());
                    }
                    Context::Pcb3d if !three_d => {
                        return Err("Switch to the 3D view to use it".into());
                    }
                    _ => {}
                }
                self.pcb
                    .view_toggle_state(toggle)
                    .map(|_| ())
                    .map_err(str::to_owned)
            }
            Action::PcbDialog(_) => Ok(()),
            Action::PcbArrange(how) => {
                if self.workspace != Workspace::Pcb {
                    return Err("Select parts on the PCB layout".into());
                }
                self.pcb.arrange(how).map(|_| ())
            }
            Action::MakeBlock => {
                if self.workspace != Workspace::Pcb {
                    return Err("Select parts on the PCB layout".into());
                }
                self.pcb.make_block().map(|_| ())
            }
            Action::PcbPinSwap => {
                if self.in_home() {
                    return Err("Open or create a project first".into());
                }
                if self.workspace != Workspace::Pcb {
                    return Err("Not available here; it applies in PCB › Layout".into());
                }
                self.pcb.can_pin_swap()
            }
            Action::Ribbon(workspace, event) => ribbons
                .iter()
                .find(|r| r.workspace == workspace)
                .map_or(Ok(()), |r| r.allows(event, command.context)),
        }
    }

    /// Run the command `id` from a key or the palette. One that cannot run
    /// says why in a toast and changes nothing.
    pub(super) fn run_command(&mut self, ctx: &egui::Context, id: &str) {
        let Some(command) = self.registry.get(id).cloned() else {
            return;
        };
        let ribbons = match command.action {
            Action::Ribbon(workspace, _) => vec![self.ribbon_state(workspace)],
            _ => Vec::new(),
        };
        if let Err(reason) = self.availability(&command, &ribbons) {
            self.say(Level::Info, reason);
            return;
        }
        self.ui_action_trail.record(format!("cmd:{}", command.id));
        match command.action {
            Action::App(app) => self.app_command(ctx, app),
            Action::Ribbon(workspace, event) => {
                self.enter(workspace);
                self.ribbon_event(ctx, event);
            }
            Action::Pcb(toggle) => {
                self.enter(Workspace::Pcb);
                self.pcb.view_toggle(toggle);
            }
            Action::PcbLayer(index) => {
                self.enter(Workspace::Pcb);
                self.pcb.select_layer(index);
            }
            Action::PcbDialog(dialog) => {
                self.enter(Workspace::Pcb);
                self.inspector_mode = super::chrome::InspectorMode::Shown;
                self.pcb.open_dialog(dialog, self.engine.project());
            }
            Action::PcbArrange(how) => {
                let operation = self.pcb.arrange(how).ok();
                self.apply(ctx, crate::refusal::Origin::Command, operation);
            }
            Action::MakeBlock => {
                let operation = self.pcb.make_block().ok();
                self.apply(ctx, crate::refusal::Origin::Command, operation);
            }
            Action::PcbPinSwap => {
                self.enter(Workspace::Pcb);
                self.pcb.trigger_pin_swap(&self.engine);
                if let Some(reason) = self.pcb.take_tool_refusal() {
                    self.say(Level::Info, reason);
                }
            }
            Action::Key => {}
        }
    }

    fn enter(&mut self, workspace: Workspace) {
        self.welcome = None;
        let ws_token = match workspace {
            Workspace::Part => "workspace:part",
            Workspace::Schematic => "workspace:schematic",
            Workspace::Pcb => "workspace:pcb",
        };
        self.ui_action_trail.record(ws_token);
        self.window().show_workspace(workspace);
    }

    pub(super) fn open_featured_example(&mut self, ctx: &egui::Context) {
        self.welcome = None;
        self.enter_home();
        if self.project_sync.featured_examples.is_empty() {
            self.start_featured_examples_refresh(ctx);
            self.say(
                Level::Info,
                "Choose a featured example on Home (fetching curated boards from Hub…)",
            );
        } else {
            self.say(
                Level::Info,
                "Choose a featured example from the Home screen",
            );
        }
    }

    fn app_command(&mut self, ctx: &egui::Context, app: AppCommand) {
        match app {
            AppCommand::Palette => {
                self.help.close();
                self.palette.toggle();
            }
            AppCommand::Help => {
                self.inspector_mode = super::chrome::InspectorMode::Shown;
                self.help.pending_context = true;
                ctx.data_mut(|d| d.insert_temp(egui::Id::unique("issue-context-help"), true));
            }
            AppCommand::Shortcuts => {
                self.inspector_mode = super::chrome::InspectorMode::Shown;
                self.palette.close();
                self.help.shortcuts();
            }
            AppCommand::Home => self.enter_home(),
            AppCommand::New => self.files.request(file_ui::Action::New),
            AppCommand::Open => self.files.request(file_ui::Action::Open),
            AppCommand::OpenExample => self.open_featured_example(ctx),
            AppCommand::ImportKicad => self.start_import_kicad(),

            AppCommand::Save => self.files.request(file_ui::Action::Save),
            AppCommand::SaveAs => self.files.request(file_ui::Action::SaveAs),
            AppCommand::SaveAsFolder => self.files.request(file_ui::Action::SaveAsFolder),
            AppCommand::ShareZip => self.files.request(file_ui::Action::ShareZip),
            AppCommand::ProjectSync => self.open_project_sync(ctx),
            AppCommand::CompareProjects => self.open_hardware_diff(),
            AppCommand::MultiBoardAssembly => self.assembly.open = true,
            AppCommand::ReportStuckRoute => self.open_stuck_route_reproducer(),
            AppCommand::Export => self.files.request(file_ui::Action::Export),
            AppCommand::ExportStudioRender => {
                let backdrop = self.scene.viewport.backdrop();
                let preset = self.scene.viewport.studio_preset();
                let cam = self
                    .scene
                    .viewport
                    .has_model()
                    .then(|| self.scene.viewport.camera());
                self.files.open_studio_render(backdrop, preset, cam);
            }
            AppCommand::ExportSchematicPdf => {
                self.files.request(file_ui::Action::ExportSchematicPdf)
            }
            AppCommand::AutoLayoutSchematic => {
                let sheet = self.schematic.active_sheet();
                let operation = Some(sparksmith_core::Operation::Schematic(
                    sparksmith_core::schematic::SchematicCommand::AutoLayout {
                        sheet: Some(sheet),
                        preserve_wired_blocks: None,
                        wire_max_crossings: None,
                        wire_max_distance_mm: None,
                    },
                ));
                self.apply(ctx, crate::refusal::Origin::Command, operation);
                self.schematic.fit();
            }
            AppCommand::ExportFirmware => self.open_firmware_export(),
            AppCommand::PublishPartHub => self.open_hub_part_publish(),
            AppCommand::Undo => self.history(false),
            AppCommand::Redo => self.history(true),
            AppCommand::Copy => {
                if let Err(error) = self.schematic.copy_selection(ctx, &self.engine) {
                    self.command_refused(error, true, None);
                }
            }
            AppCommand::Cut => match self.schematic.cut_selection(ctx, &self.engine) {
                Ok(operation) => self.apply(ctx, crate::refusal::Origin::Command, operation),
                Err(error) => self.command_refused(error, true, None),
            },
            AppCommand::Paste => {
                let operation = self.schematic.paste_at_pointer(&self.engine);
                self.apply(ctx, crate::refusal::Origin::Command, operation);
            }
            AppCommand::SelectAll if self.workspace == Workspace::Pcb => {
                self.pcb.select_all(self.engine.project());
            }
            AppCommand::SelectAll => self.schematic.select_all(&self.engine),
            AppCommand::ToggleBrowser => self.toggle_browser(),
            AppCommand::ToggleInspector => self.toggle_inspector(),
            AppCommand::SwitchBoard => self.open_board_switcher(),
            AppCommand::ToggleIssues => {
                if !self.inspector_mode.shown() {
                    self.inspector_mode = super::chrome::InspectorMode::Shown;
                    self.issues.open();
                } else {
                    self.issues.toggle();
                }
            }
            AppCommand::CheckBodies => self.check_bodies(),
            AppCommand::ToggleParts => self.parts_band = !self.parts_band,
            AppCommand::Messages => self.messages_open = true,
            AppCommand::Settings => self.settings_window.toggle(),
            AppCommand::ConnectAssistants => self.live.toggle_window(),
            AppCommand::CheckUpdates => self.check_updates(),
            AppCommand::AiMode => {
                self.settings_window.ai.focus_ai_mode();
                if !self.settings_window.is_open() {
                    self.settings_window.toggle();
                }
            }
            AppCommand::ReportIssue => {
                let entry_point = if self.palette.is_open() {
                    sparksmith_assist::hub_review::FeedbackEntryPoint::CommandPalette
                } else {
                    sparksmith_assist::hub_review::FeedbackEntryPoint::HelpMenu
                };
                self.open_feedback_modal(ctx, entry_point, None);
            }
            AppCommand::ToggleAssistant => self.toggle_assistant(ctx),
            AppCommand::LibrarySources => self.sources.open_card(),
            AppCommand::ClearRecent => self.sources.forget_projects(None),
            AppCommand::Workspace(workspace) => self.enter(workspace),
            AppCommand::FitView => self.fit_view(),
            AppCommand::TogglePcb3d => {
                let three_d = !self.pcb.is_3d();
                self.window().show_pcb(three_d);
            }
            AppCommand::ToggleFloorplanColorMode => {
                self.enter(Workspace::Pcb);
                self.pcb.toggle_floorplan_color_mode();
            }
            AppCommand::View3d(view) => self.view_3d(view),
            AppCommand::ToggleRealistic => self.toggle_realistic(),
            AppCommand::ToggleFollowNet => self.toggle_follow_net(),
            AppCommand::CycleEnclosureMode => {
                self.window().show_pcb(true);
                let mode = self.pcb.cycle_enclosure_mode();
                self.say(Level::Info, format!("Enclosure overlay: {}", mode.label()));
            }
            AppCommand::AssemblyMeasure => {
                self.assembly.toggle_measure_mode();
            }
            AppCommand::AssemblyEnclosureMode => {
                let mode = self.assembly.cycle_mechanical_mode();
                self.say(Level::Info, format!("Assembly enclosure: {}", mode.label()));
            }
            AppCommand::ToggleSpotTool => {
                crate::spot_tool::toggle();
            }
            // The same request as the window's close button.
            AppCommand::Quit | AppCommand::CloseWindow => {
                self.files.request(file_ui::Action::Close)
            }
        }
    }

    /// Check bodies (Beta.2 QA BUG-S5-12): every placed body against its
    /// pads and every footprint against its package's leads, by the one
    /// lead-on-land rule (`layout::bodies::check`). Reads only; the result
    /// goes to a toast and Messages, and Issues opens on its findings.
    pub(super) fn check_bodies(&mut self) {
        let check = sparksmith_core::layout::bodies::check(self.engine.project());
        let level = if check.clean() {
            Level::Ok
        } else {
            Level::Warning
        };
        self.say(level, check.summary());
        self.issues.open();
    }

    /// Switch the PCB 3D view's look, opening the 3D view if needed: a view
    /// preference, never part of the document or its undo history.
    pub(super) fn toggle_realistic(&mut self) {
        self.window().show_pcb(true);
        let on = !self.scene.viewport.realistic();
        self.scene.viewport.set_realistic(on);
    }

    /// Follow the net in the PCB 3D view, or stop, opening the view if
    /// needed: a view preference, never part of the document or its undo
    /// history. Turned on with nothing to follow, it says what to select.
    pub(super) fn toggle_follow_net(&mut self) {
        self.window().show_pcb(true);
        let on = !self.scene.viewport.follow_net();
        // The focus as the 3D view sets it each frame, for the hint below.
        self.scene.highlight(
            &self.pcb.selected(),
            self.pcb.selected_hole(),
            self.pcb.highlighted_net(),
            &self.pcb.lit(),
            &self.pcb.tie_focus(),
        );
        self.scene.viewport.set_follow_net(on);
        if on && !self.scene.viewport.following() {
            self.say(Level::Info, "Select a track, via or net to follow");
        }
    }

    /// Turn the PCB 3D view to a standard view, opening it if needed.
    pub(super) fn view_3d(&mut self, view: crate::commands::View3d) {
        use crate::commands::View3d as V;
        use sparksmith_solidcraft::viewport::StandardView as S;
        self.window().show_pcb(true);
        let standard = match view {
            V::Top => S::Top,
            V::Bottom => S::Bottom,
            V::Front => S::Front,
            V::Back => S::Back,
            V::Left => S::Left,
            V::Right => S::Right,
            V::Iso => S::Iso,
            V::Selection => {
                let mut items = self.scene.selected_items(&self.pcb.selected());
                items.extend(
                    self.pcb
                        .selected_hole()
                        .and_then(|id| self.scene.hole_pick(id)),
                );
                if !self.scene.viewport.fit_items(&items) {
                    self.say(Level::Info, "Select something to frame");
                }
                return;
            }
        };
        self.scene.viewport.standard_view(standard);
    }

    /// Keys that work everywhere, even over a focused field or an open
    /// palette: the palette's and the sheet's own. Runs before the
    /// workspace, so nothing below sees them.
    pub(super) fn early_keys(&mut self, ctx: &egui::Context) {
        for id in [
            "app.palette",
            "app.palette-alt",
            "app.shortcuts",
            "app.help",
        ] {
            let chords = self
                .registry
                .get(id)
                .map(|c| self.registry.chords(c))
                .unwrap_or_default();
            if chords.into_iter().any(|chord| chord.consume(ctx)) {
                self.run_command(ctx, id);
            }
        }
    }

    /// The registry's keys, after the canvas had its turn: each unconsumed
    /// press runs the command it names in the active contexts, unless the
    /// canvas owns it ([`Handler::InPlace`]).
    pub(super) fn dispatch_keys(&mut self, ctx: &egui::Context) {
        // Commands held while a field committed (see below): the field
        // sent its edit this frame, so they act on the committed document.
        for id in self.after_commit.take() {
            self.run_command(ctx, &id);
        }
        if self.palette.is_open() {
            return;
        }
        // A text field keeps its own ⌘ keys; another focused widget (a list
        // row, after its value committed) keeps plain keys only, so ⌘Z there
        // undoes the project.
        let text = ctx.text_edit_focused();
        let focused =
            ctx.egui_wants_keyboard_input() || crate::kit::text_field_recently_interacted(ctx);
        let popup = ctx.any_popup_open();
        let active = self.active_contexts();
        for chord in presses(ctx) {
            let typing = if chord.command { text } else { focused };
            let Some(id) = self
                .registry
                .resolve(chord, &active)
                .filter(|c| dispatchable(c, chord, typing, popup))
                .map(|c| c.id.clone())
            else {
                continue;
            };
            ctx.input_mut(|i| i.consume_key(chord.modifiers(), chord.key));
            if typing {
                // A ⌘ chord over a focused field: the field gives up the
                // keyboard and commits on that focus loss, as Enter would,
                // next frame; the command runs right after it.
                self.after_commit.hold(ctx, id);
            } else {
                self.run_command(ctx, &id);
            }
        }
    }

    /// The command palette, while open. Besides the registry's commands it
    /// lists the recent projects a query names (File › Open Recent). Runs before the workspace so its
    /// keys (arrows, Enter, Esc) never reach a canvas.
    pub(super) fn command_palette(&mut self, ctx: &egui::Context) {
        if !self.palette.is_open() {
            return;
        }
        let mut palette = std::mem::take(&mut self.palette);
        let active = self.active_contexts();
        let ribbons: Vec<RibbonState> = Workspace::ALL
            .into_iter()
            .map(|w| self.ribbon_state(w))
            .collect();
        let recent = palette.recent().to_vec();
        // Commands about a copper layer list only the board's own layers.
        let stack = self.engine.project().stackup.layers();
        let projects = self.recent_items();
        // One entry per workflow, from its data (assistant §3.2).
        let workflows = self.workflow_cards.listed().to_vec();
        let event = palette.show(ctx, |query| {
            let found = self.help.commands(&self.engine, query);
            let commands = match found {
                // The search is being made, or its library is missing.
                None => self.registry.search(query, &recent, &active),
                Some(found) => self.registry.ranked(query, found, &recent, &active),
            };
            let q = query.trim().to_lowercase();
            let commands: Vec<(u32, PaletteRow)> = commands
                .into_iter()
                .filter(|command| command.stackup_layer().is_none_or(|l| l.on(&stack)))
                .map(|command| {
                    let state = self.availability(command, &ribbons);
                    let row = PaletteRow {
                        id: command.id.clone(),
                        title: command.title.clone(),
                        icon: command.icon,
                        detail: match &state {
                            Ok(()) => command.context.label().to_owned(),
                            Err(reason) => reason.clone(),
                        },
                        shortcut: self.registry.shortcut(command),
                        enabled: state.is_ok(),
                        recent: recent.contains(&command.id),
                    };
                    (crate::commands::match_score(&q, command), row)
                })
                .collect();
            // Workflows take their place among the commands by how well
            // the query names them.
            let mut rows = super::command_palette::interleave(
                commands,
                super::workflow_host::workflow_rows(&workflows, query),
            );
            rows.extend(recent_rows(&projects, query));
            rows.extend(self.help.palette_rows(&self.engine, query));
            rows
        });
        if let Some(PaletteEvent::Run(id)) = &event
            && let Some(index) = id.strip_prefix(OPEN_RECENT)
        {
            self.palette = palette;
            let path = index
                .parse::<usize>()
                .ok()
                .and_then(|i| projects.get(i))
                .map(|p| p.path.clone());
            if let Some(path) = path {
                self.open_recent(path);
            }
        } else if let Some(PaletteEvent::Run(id)) = &event
            && id.starts_with(crate::workflow_cards::PALETTE_PREFIX)
        {
            self.palette = palette;
            self.run_workflow_row(id);
        } else if let Some(PaletteEvent::Run(id)) = &event
            && let Some(topic) = id.strip_prefix(super::help_sheet::PALETTE_PREFIX)
        {
            self.palette = palette;
            self.help.open_topic(topic);
        } else if let Some(PaletteEvent::Run(id)) = event {
            palette.used(&id);
            self.palette = palette;
            self.run_command(ctx, &id);
        } else {
            self.palette = palette;
        }
    }

    /// Fill each ribbon tool's shortcut from the registry, for its tooltip.
    pub(super) fn annotate_ribbon(&self, ribbon: &mut Ribbon) {
        annotate(&self.registry, self.workspace, ribbon);
    }

    /// `label (key)` for an app command's button, as Solidcraft names keys.
    pub(super) fn with_shortcut(&self, label: &str, app: AppCommand) -> String {
        match self
            .registry
            .for_app(app)
            .and_then(|c| self.registry.shortcut(c))
        {
            Some(key) => format!("{label} ({key})"),
            None => label.to_owned(),
        }
    }

    /// The ribbon's events: from a click, a key or the palette.
    pub(super) fn ribbon_event(&mut self, ctx: &egui::Context, event: RibbonEvent) {
        match event {
            RibbonEvent::Workspace(workspace) => self.enter(workspace),
            RibbonEvent::Tab(tab) => match self.workspace {
                Workspace::Part => self.part.on_tab(tab),
                Workspace::Schematic => {}
                Workspace::Pcb => self.pcb.on_tab(tab),
            },
            RibbonEvent::Tool(tool) => {
                let operation = match self.workspace {
                    // The file service owns the native picker.
                    Workspace::Part if tool == crate::part_editor::IMPORT_SVG => {
                        self.part.import_svg(self.files.pick_svg());
                        None
                    }
                    Workspace::Part => self.part.on_tool(tool, &self.engine),
                    Workspace::Schematic => self.schematic.on_tool(tool, &self.engine),
                    Workspace::Pcb => self.pcb.on_tool(tool, &self.engine),
                };
                self.apply(ctx, crate::refusal::Origin::Command, operation);
            }
            RibbonEvent::Issues => self.issues.toggle(),
        }
    }

    /// Fit the shown view: the 3D view, or the workspace's 2D canvas.
    pub(super) fn fit_view(&mut self) {
        if self.model_key().is_some() {
            self.scene.viewport.fit();
        } else {
            match self.workspace {
                Workspace::Part => self.part.fit(),
                Workspace::Schematic => self.schematic.fit(),
                Workspace::Pcb => self.pcb.fit(&self.engine),
            }
        }
    }
}

/// Set each tool's shown shortcut in `workspace`'s ribbon from `registry`.
pub(super) fn annotate(registry: &Registry, workspace: Workspace, ribbon: &mut Ribbon) {
    let shortcut = |id: &str| {
        registry
            .for_tool(workspace, id)
            .and_then(|c| registry.shortcut(c))
    };
    for group in &mut ribbon.groups {
        for tool in &mut group.tools {
            tool.shortcut = shortcut(tool.id);
            for variant in &mut tool.menu {
                variant.shortcut = shortcut(variant.id);
            }
        }
    }
}

#[cfg(test)]
#[path = "command_dispatch_tests.rs"]
mod tests;

/// The id prefix of a palette row that opens the recent project at the
/// index after it.
const OPEN_RECENT: &str = "file.open-recent:";

/// The palette rows of the recent projects whose row matches every word of
/// `query` (an empty query lists none: they are not commands).
pub(super) fn recent_rows(
    projects: &[crate::recent_projects::RecentItem],
    query: &str,
) -> Vec<PaletteRow> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if words.is_empty() {
        return Vec::new();
    }
    projects
        .iter()
        .enumerate()
        .filter(|(_, p)| {
            let text = format!("open recent project {}", p.label).to_lowercase();
            words.iter().all(|w| text.contains(w.as_str()))
        })
        .map(|(index, p)| PaletteRow {
            id: format!("{OPEN_RECENT}{index}"),
            title: format!("Open recent: {}", p.label),
            icon: "open",
            detail: if p.available {
                "File".to_owned()
            } else {
                "Removed when chosen".to_owned()
            },
            shortcut: None,
            enabled: true,
            recent: false,
        })
        .collect()
}
