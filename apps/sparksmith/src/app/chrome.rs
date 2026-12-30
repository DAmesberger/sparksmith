//! Application chrome: app bar, ribbon, the floating Browser and properties
//! cards, the canvas navigation bar and the toast stack. Geometry comes from
//! Solidcraft tokens and constants; content comes from the editors.
use super::{App, browser};
use crate::commands::AppCommand;
use crate::file_ui::Action;
use crate::issues;
use crate::kit;
use crate::reveal::{self, Target};
use crate::shell::{self, Workspace};
use egui::{Rect, pos2, vec2};
#[cfg(test)]
use sparksmith_ui::fonts;
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::type_face;
use sparksmith_ui::{
    toolbar::APP_BAR_HEIGHT,
    ui_kit::{self, Button, Container, Edge, Surface},
    window_chrome::TRAFFIC_LIGHTS,
};

/// Gap between the viewport edge and floating cards (Solidcraft's
/// crate-private `shell::SHELL_GAP`).
const SHELL_GAP: f32 = 7.0;
/// Application-bar room the document tab leaves to drag the window by.
const TAB_DRAG_ROOM: f32 = 96.0;
/// The document tab's narrowest width.
const TAB_MIN_WIDTH: f32 = 96.0;
/// The browser shows when the viewport fits it beside the canvas and the
/// properties card.
const BROWSER_MIN_VIEWPORT_CARDS: f32 = 3.5;
/// Upstream Browser card width: the width before the user drags one.
pub(super) const BROWSER_WIDTH: f32 = 260.0;
/// How narrow the Browser may be dragged, and how wide (upstream
/// `browser::MIN_BROWSER_WIDTH` / `MAX_BROWSER_WIDTH`). A docked Browser
/// also leaves the canvas at least half the room beside Properties.
pub(super) const MIN_BROWSER_WIDTH: f32 = 170.0;
pub(super) const MAX_BROWSER_WIDTH: f32 = 620.0;

/// The Parts and Vias band's height before the user drags its edge.
pub(super) const PARTS_HEIGHT: f32 = 240.0;
/// The band's lowest height: the tabs, captions, a few rows and the footer.
const PARTS_MIN_HEIGHT: f32 = 150.0;
/// The most of the canvas column the band may take.
const PARTS_MAX_SHARE: f32 = 0.7;

/// The PCB canvas split by the Parts and Vias band under it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Band {
    pub canvas: Rect,
    pub band: Rect,
    /// The gap between them: dragging it resizes the band.
    pub rail: Rect,
}

/// Split `canvas` for a band `height` high (kept inside what the canvas
/// fits).
pub(super) fn parts_band(canvas: Rect, height: f32) -> Band {
    let max = (canvas.height() * PARTS_MAX_SHARE).max(0.0);
    let height = if height.is_finite() {
        height
    } else {
        PARTS_HEIGHT
    }
    .clamp(PARTS_MIN_HEIGHT.min(max), max);
    let band = Rect::from_min_max(pos2(canvas.left(), canvas.bottom() - height), canvas.max);
    let top = Rect::from_min_max(
        canvas.min,
        pos2(canvas.right(), (band.top() - SHELL_GAP).max(canvas.top())),
    );
    let rail = Rect::from_x_y_ranges(canvas.x_range(), top.bottom()..=band.top());
    Band {
        canvas: top,
        band,
        rail,
    }
}

/// Where the floating cards and canvas go inside the viewport.
pub(super) struct Layout {
    pub canvas: Rect,
    pub inspector: Option<Rect>,
    pub browser: Option<Rect>,
    /// The widths the Browser may be dragged to in this window.
    pub browser_range: std::ops::RangeInclusive<f32>,
    /// The Browser floats over the canvas (shown on request in a window too
    /// narrow to dock it beside the canvas).
    pub overlay: bool,
}

/// Whether the Browser shows: by width (`Auto`), or as the user toggled it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum BrowserMode {
    #[default]
    Auto,
    Shown,
    Hidden,
}

impl BrowserMode {
    /// The mode after the Browser toggle, from what is on screen now.
    pub fn toggled(self, visible: bool) -> Self {
        if visible { Self::Hidden } else { Self::Shown }
    }
}

/// Whether the right-side Inspector column shows, strictly user-controlled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum InspectorMode {
    #[default]
    Shown,
    Hidden,
}

impl InspectorMode {
    pub fn shown(self) -> bool {
        matches!(self, Self::Shown)
    }

    pub fn toggled(self) -> Self {
        match self {
            Self::Shown => Self::Hidden,
            Self::Hidden => Self::Shown,
        }
    }
}

/// Whether a viewport of `width` docks the Browser beside the canvas.
fn docks(width: f32, card: f32) -> bool {
    width > card * BROWSER_MIN_VIEWPORT_CARDS
}

/// The widths a Browser may take in `room` (the width left of
/// Properties): docked it leaves the canvas at least half of it, as an
/// overlay it may cover it.
pub(super) fn browser_range(room: f32, overlay: bool) -> std::ops::RangeInclusive<f32> {
    let room = if room.is_finite() { room.max(0.0) } else { 0.0 };
    let max = if overlay { room } else { room / 2.0 }.min(MAX_BROWSER_WIDTH);
    MIN_BROWSER_WIDTH.min(max)..=max
}

/// The cards and canvas for a Browser of the remembered `width` (clamped to
/// what the window fits; a non-finite width is the default) and the right-side
/// [`InspectorMode`].
pub(super) fn layout(
    area: Rect,
    mode: BrowserMode,
    width: f32,
    inspector_mode: InspectorMode,
) -> Layout {
    let t = Tokens::get();
    let area = area.shrink(SHELL_GAP);
    let extra = ((area.width() - 1000.0) * 0.12).clamp(0.0, 56.0);
    let card = (t.form_card_width + extra).min(area.width() * 0.4).max(0.0);
    let inspector = inspector_mode
        .shown()
        .then(|| Rect::from_min_max(pos2(area.right() - card, area.top()), area.max));
    let right_edge = match inspector {
        Some(rect) => rect.left() - SHELL_GAP,
        None => area.right(),
    };
    let docked = docks(area.width(), card);
    let shown = match mode {
        BrowserMode::Auto => docked,
        BrowserMode::Shown => true,
        BrowserMode::Hidden => false,
    };
    let overlay = shown && !docked;
    // Docked, it takes the canvas's left edge; as an overlay it floats over
    // the canvas at the same place, as wide as fits beside Properties.
    let browser_range = browser_range(right_edge - area.left(), overlay);
    let width = if width.is_finite() {
        width
    } else {
        BROWSER_WIDTH
    }
    .clamp(*browser_range.start(), *browser_range.end());
    let browser = shown.then(|| Rect::from_min_size(area.min, vec2(width, area.height())));
    let left = match browser {
        Some(b) if !overlay => b.right() + SHELL_GAP,
        _ => area.left(),
    };
    let canvas = Rect::from_min_max(
        pos2(left, area.top()),
        pos2(right_edge.max(left), area.bottom()),
    );
    Layout {
        canvas,
        inspector,
        browser,
        browser_range,
        overlay,
    }
}

impl App {
    pub(super) fn app_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let t = Tokens::get();
        let host = Container::new(&ctx, Surface::ApplicationBar);
        host.edge("application", Edge::Top)
            .exact_size(APP_BAR_HEIGHT)
            .frame(host.edge_frame(t.app_bar))
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    if cfg!(target_os = "macos") {
                        ui.add_space(TRAFFIC_LIGHTS);
                    } else {
                        ui.add_space(t.space_10);
                    }
                    ui.label(
                        egui::RichText::new(sparksmith_core::product::NAME)
                            .font(type_face::bold(t.font_heading))
                            .color(t.app_bar_text),
                    );
                    ui.add_space(t.space_8);
                    self.file_menu(ui);
                    let in_home = self.in_home();
                    if !in_home {
                        let save = self.with_shortcut("Save project", AppCommand::Save);
                        let button = bar_icon(ui, "save", &save, !self.files.busy());
                        reveal::register(&ctx, Target::App(AppCommand::Save), button.rect);
                        if button.clicked() {
                            self.files.request(Action::Save);
                        }
                        let undo = self.with_shortcut("Undo", AppCommand::Undo);
                        let button = bar_icon(ui, "undo", &undo, self.can_undo());
                        reveal::register(&ctx, Target::App(AppCommand::Undo), button.rect);
                        if button.clicked() {
                            self.history(false);
                        }
                        let redo = self.with_shortcut("Redo", AppCommand::Redo);
                        let button = bar_icon(ui, "redo", &redo, self.can_redo());
                        reveal::register(&ctx, Target::App(AppCommand::Redo), button.rect);
                        if button.clicked() {
                            self.history(true);
                        }
                        let browser = self.with_shortcut(
                            if self.browser_visible {
                                "Hide Browser"
                            } else {
                                "Show Browser"
                            },
                            AppCommand::ToggleBrowser,
                        );
                        let button = bar_icon(ui, "list", &browser, true);
                        reveal::register(&ctx, Target::App(AppCommand::ToggleBrowser), button.rect);
                        if button.clicked() {
                            self.toggle_browser();
                        }
                    }
                    let palette = self.with_shortcut("Command palette", AppCommand::Palette);
                    let button = bar_icon(ui, "zoom", &palette, true);
                    reveal::register(&ctx, Target::App(AppCommand::Palette), button.rect);
                    if button.clicked() {
                        self.palette.toggle();
                    }
                    let assistant = self.with_shortcut(
                        if self.assistant.shown() {
                            "Hide Assistant"
                        } else {
                            "Show Assistant"
                        },
                        AppCommand::ToggleAssistant,
                    );
                    let button = bar_icon(ui, "assistant", &assistant, true);
                    reveal::register(&ctx, Target::App(AppCommand::ToggleAssistant), button.rect);
                    if button.clicked() {
                        self.toggle_assistant(&ctx);
                    }
                    ui.add_space(t.space_8);
                    // Allocate right-aligned controls FIRST so Stop, status chips,
                    // and Hub chip NEVER clip off the right edge on 1280×800 screens,
                    // then let `document_tab` fill and truncate the remaining middle.
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(t.space_4);
                        let help_tip = self.with_shortcut("Help", AppCommand::Help);
                        let help_btn = bar_icon(ui, "help", &help_tip, true);
                        reveal::register(&ctx, Target::App(AppCommand::Help), help_btn.rect);
                        if help_btn.clicked() {
                            self.run_command(&ctx, "app.help");
                        }
                        self.account_status_chip(ui);
                        self.collab_presence_bar(ui);
                        self.update_pill(ui);
                        self.live_indicator(ui);
                        if let Some(work) = self.stoppable() {
                            if ui_kit::button(ui, "Stop", Button::Enabled(true)).clicked() {
                                self.stop_work(&ctx);
                            }
                            kit::status_chip(ui, None, work);
                        }
                        // A save the system holds (a permission prompt, a slow
                        // disk) shows that it runs, as the 3D view's update does,
                        // and after a few seconds what it may be waiting for.
                        if let Some((text, wake)) = self.files.activity() {
                            kit::status_chip(ui, None, &text);
                            if let Some(wake) = wake {
                                ctx.request_repaint_after(wake);
                            }
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            if !in_home {
                                self.document_tab(ui);
                            }
                            let drag_w = ui.available_width().max(0.0);
                            if drag_w > 4.0 {
                                let (_, drag) = ui.allocate_exact_size(
                                    vec2(drag_w, APP_BAR_HEIGHT - t.space_8),
                                    egui::Sense::drag(),
                                );
                                if drag.drag_started() {
                                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                                }
                            }
                        });
                    });
                });
            });
    }

    /// Quiet, consistent Account/Credit chip in the top app bar right cluster
    /// (`@handle · €17.00` when balance is cached, `@handle` when signed in
    /// without cached balance, or `Sign in`).
    ///
    /// Reads ONLY cached in-memory state on `App` — never invokes OS keyring
    /// probes during paint.
    fn account_status_chip(&mut self, ui: &mut egui::Ui) {
        let Some(handle) = self.signed_in_handle() else {
            self.hub_status_chip(ui);
            return;
        };
        let Some(balance) = self
            .assistant
            .account_ai
            .as_ref()
            .map(|ai| sparksmith_assist::model::account::format_eur(ai.available_neur))
        else {
            self.hub_status_chip(ui);
            return;
        };
        let label = self.hub_status_chip_label(&handle, Some(&balance));
        let t = Tokens::get();
        let galley = ui.painter().layout_no_wrap(
            label.clone(),
            egui::FontId::proportional(t.font_small),
            t.app_bar_text,
        );
        let size = vec2(galley.size().x + t.space_16, t.control_height);
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
        let bg = if response.hovered() || response.has_focus() {
            t.app_bar_hover
        } else {
            t.app_bar_tab_active
        };
        ui.painter().rect(
            rect.shrink2(vec2(0.0, 2.0)),
            t.radius_sm,
            bg,
            egui::Stroke::new(1.0, t.border),
            egui::StrokeKind::Inside,
        );
        ui.painter()
            .galley(rect.center() - galley.size() / 2.0, galley, t.app_bar_text);
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &label));
        if response
            .on_hover_text("Sparksmith Hub, Account & AI credit balance")
            .clicked()
        {
            let ctx = ui.ctx().clone();
            self.open_project_sync(&ctx);
        }
    }

    /// The open document as an application-bar tab, with the unsaved dot.
    fn document_tab(&self, ui: &mut egui::Ui) {
        let name = self
            .files
            .path()
            .and_then(|p| p.file_stem())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.engine.project().name.clone());
        let label = if self.files.dirty() {
            format!("{name} •")
        } else {
            name
        };
        let tip = match self.files.path() {
            Some(path) => path.display().to_string(),
            None if self.files.dirty() => "Unsaved project".to_owned(),
            None => String::new(),
        };
        tab(ui, &label, &tip);
    }

    /// The in-window File menu, as Solidcraft's: plain rows with their
    /// keys, groups apart. Each row runs its registry command, as the menu
    /// bar and the key do.
    fn file_menu(&mut self, ui: &mut egui::Ui) {
        use crate::menu_bar::{self, CLEAR_RECENT, Entry, IN_WINDOW_FILE, RECENT_TITLE};
        let ctx = ui.ctx().clone();
        let file = bar_text_button(ui, "File");
        // The rows before and after Open Recent, which lists the recent
        // projects, then Clear Menu.
        let split = IN_WINDOW_FILE
            .iter()
            .position(|e| *e == Entry::Recent)
            .unwrap_or(IN_WINDOW_FILE.len());
        let (head, tail) = IN_WINDOW_FILE.split_at(split);
        let (head, clear, tail) = self.menu_now(&ctx, |now| {
            (
                menu_bar::rows(now, head),
                menu_bar::rows(now, &[CLEAR_RECENT]),
                menu_bar::rows(now, tail),
            )
        });
        let projects = self.recent_items();
        let mut chosen = None;
        let mut open = None;
        Container::new(&ctx, Surface::Popup)
            .menu(&file)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
            .show(|ui| {
                menu_bar::show_dropdown(ui, "file-menu-scroll", |ui| {
                    chosen = menu_bar::show_rows(ui, &head);
                    if split < IN_WINDOW_FILE.len() {
                        // A kit row like its siblings (icon column, arrow),
                        // with egui's flyout behaviour (beta.2 QA S1-03).
                        sparksmith_ui::ui_kit::menu::submenu(
                            ui,
                            "file.open-recent",
                            RECENT_TITLE,
                            "open",
                            |ui| {
                                open = recent_menu(ui, &projects);
                                if open.is_some() {
                                    ui.close();
                                }
                                chosen = chosen.or(menu_bar::show_rows(ui, &clear));
                            },
                        );
                    }
                    chosen = chosen.or(menu_bar::show_rows(ui, &tail));
                });
            });
        if open.is_some() || chosen.is_some() {
            Container::close_all_popups(&ctx);
        }
        if let Some(path) = open {
            if self.in_home() {
                self.files.keep_recoveries_for_later();
                self.enter_project();
            }
            self.open_recent(path);
        }
        if let Some(id) = chosen {
            if self.in_home() && id.starts_with("file.") {
                self.files.keep_recoveries_for_later();
            }
            self.run_command(&ctx, id);
        }
    }

    pub(super) fn ribbon(&mut self, ui: &mut egui::Ui) {
        let mut ribbon = match self.workspace {
            Workspace::Part => self.part.ribbon(&self.engine),
            Workspace::Schematic => self.schematic.ribbon(&self.engine),
            Workspace::Pcb => self.pcb.ribbon(&self.engine),
        };
        self.annotate_ribbon(&mut ribbon);
        self.refresh_tips(&ribbon);
        let issues = self.issues.ribbon_toggle(&self.engine, self.workspace);
        if let Some(event) = shell::ribbon(ui, self.workspace, &ribbon, &issues) {
            Container::close_all_popups(ui.ctx());
            // The ribbon was drawn before its event: draw it again in its
            // new state (the 3D tab chosen) rather than when input next
            // arrives.
            ui.ctx().request_repaint();
            self.ribbon_event(&ui.ctx().clone(), event);
        }
    }

    pub(super) fn workspace_area(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let t = Tokens::get();
        Container::new(&ctx, Surface::Viewport)
            .central()
            .frame(egui::Frame::NONE.fill(t.viewport_bottom))
            .show(ui, |ui| {
                if self.in_home() {
                    self.browser_visible = false;
                    if self.help.open {
                        let layout = layout(
                            ui.max_rect(),
                            BrowserMode::Hidden,
                            self.browser_width,
                            InspectorMode::Shown,
                        );
                        ui.scope_builder(egui::UiBuilder::new().max_rect(layout.canvas), |ui| {
                            ui.set_clip_rect(layout.canvas);
                            self.home_surface(ui);
                        });
                        if let Some(inspector_rect) = layout.inspector {
                            let active = self.workspace_contexts();
                            let fix = shell::column_card(
                                &ctx,
                                "help",
                                inspector_rect,
                                shell::COLUMN_CARD_INSET,
                                |ui| {
                                    super::help_sheet::region(ui, ui.max_rect(), "panel/help", 1);
                                    self.help.show(ui, &self.engine, &self.registry, &active)
                                },
                            )
                            .flatten();
                            if let Some(fix) = fix {
                                self.help.close();
                                self.enter_project();
                                self.fix(&ctx, fix);
                            }
                        }
                    } else {
                        self.home_surface(ui);
                    }
                    return;
                }
                let mut layout = layout(
                    ui.max_rect(),
                    self.browser,
                    self.browser_width,
                    self.inspector_mode,
                );
                self.browser_visible = layout.browser.is_some();
                // The cross-highlight slot starts empty each frame.
                if self.pcb.begin_hover() {
                    ctx.request_repaint();
                }
                let band = (self.workspace == Workspace::Pcb && self.parts_band)
                    .then(|| parts_band(layout.canvas, self.parts_height));
                if let Some(band) = band {
                    layout.canvas = band.canvas;
                }
                // The 2D canvases run under the docked cards, which float
                // over them; Fit keeps the content in the part left clear.
                let under = match self.workspace {
                    Workspace::Schematic => true,
                    Workspace::Pcb => !self.pcb.is_3d(),
                    Workspace::Part => false,
                };
                let surface = if under { ui.max_rect() } else { layout.canvas };
                shell::set_canvas_clear(&ctx, layout.canvas);
                ui.scope_builder(egui::UiBuilder::new().max_rect(surface), |ui| {
                    ui.set_clip_rect(surface);
                    self.canvas(ui);
                    if self.schematic.take_handoff_to_schematic() {
                        self.window().show_workspace(Workspace::Schematic);
                        ctx.request_repaint();
                    }
                    // The canvas's overlays stay in the clear part.
                    ui.set_clip_rect(layout.canvas);
                    let badge = if layout.inspector.is_some() {
                        self.issues
                            .badge(ui, layout.canvas, &self.engine, self.workspace)
                    } else {
                        Some(self.inspector_expand_pill(ui, layout.canvas))
                    };
                    if let Some((area, failed)) = self.updating.take() {
                        super::updating_chip(ui, area, badge, failed.as_deref());
                    }
                    let selection = self.selection();
                    let shown = self.issues.pill(
                        ui,
                        layout.canvas,
                        &self.engine,
                        self.workspace,
                        &selection,
                    );
                    self.issue_request(&ctx, shown);
                    self.poll_resize_reroute(&ctx);
                    if self.workspace == Workspace::Pcb {
                        self.resize_reroute_banner(ui, layout.canvas, badge);
                    }
                    self.navigation_bar(ui, layout.canvas);
                    self.toasts_above_navigation(ui, layout.canvas);
                });
                // A plugin item open larger covers the canvas (`crate::run_blocks`).
                if let Some(title) = self.assistant.blocks.larger_title() {
                    let blocks = &mut self.assistant.blocks;
                    let engine = &self.engine;
                    shell::card(
                        &ctx,
                        "run-item-larger",
                        layout.canvas,
                        None,
                        |ui| kit::card_title(ui, &title, ""),
                        |ui| {
                            blocks.show_larger(ui, engine);
                        },
                    );
                }
                if let Some(rect) = layout.browser {
                    let summary = if self.workspace == Workspace::Part {
                        browser::component_summary(&self.engine)
                    } else {
                        browser::summary(&self.engine)
                    };
                    let lit = self.lit();
                    let mut pick = None;
                    let mut source_pick = None;
                    let updates = self.sources.updates(&self.engine);
                    let badges = self.issues.badges(&self.engine);
                    // The remembered width is what the user dragged; this
                    // window may show it narrower.
                    let mut width = rect.width();
                    let resized = shell::card(
                        &ctx,
                        "project-browser",
                        rect,
                        Some(shell::Resize {
                            width: &mut width,
                            range: layout.browser_range.clone(),
                        }),
                        |ui| kit::card_title(ui, "Browser", &summary),
                        |ui| {
                            super::help_sheet::region(ui, ui.max_rect(), "panel/browser", 1);
                            let board_rows = self.project_workspace.board_rows(&self.engine);
                            let ws_summary = self.project_workspace.browser_summary(&board_rows);
                            let default_library_open = self.workspace == Workspace::Part;
                            pick = browser::show_with_workspace_and_assembly(
                                ui,
                                &self.engine,
                                lit,
                                &updates,
                                &badges,
                                &mut self.browser_menu,
                                Some(&ws_summary),
                                self.assembly.active_assembly_id.as_deref(),
                                default_library_open,
                            );
                            source_pick = browser::show_sources_with_default(
                                ui,
                                self.sources.sources(),
                                default_library_open,
                            );
                        },
                    );
                    if resized.changed {
                        self.browser_width = width;
                    }
                    if resized.stopped {
                        self.sources.set_browser_width(self.browser_width);
                    }
                    if let Some(browser::Pick::Locate(id)) = pick {
                        // As an issue's locate: select and frame it.
                        self.issue_request(
                            &ctx,
                            Some(issues::Request::Locate {
                                refs: vec![sparksmith_core::ObjectRef::Instance { id }],
                                area: issues::area(Workspace::Schematic),
                                pin_mux: None,
                            }),
                        );
                    } else if let Some(browser::Pick::Command(id)) = pick {
                        // A folder's menu: as from the palette.
                        self.run_command(&ctx, id);
                    } else if let Some(pick) = pick {
                        self.pick(pick);
                        // An overlay Browser gives the canvas back once used.
                        if layout.overlay {
                            self.browser = BrowserMode::Auto;
                        }
                    }
                    if source_pick.is_some() {
                        self.sources.open_card();
                    }
                }
                if let Some(band) = band {
                    self.parts_band_ui(ui, band);
                }
                if let Some(inspector_rect) = layout.inspector {
                    self.column(&ctx, inspector_rect);
                }
            });
    }

    /// Slim floating top-right expand pill shown when the Inspector is hidden,
    /// carrying a live Error/Warning dot & count so issues remain glanceable.
    fn inspector_expand_pill(&mut self, ui: &mut egui::Ui, canvas: Rect) -> Rect {
        let t = Tokens::get();
        let counts = self.issues.pill_counts(&self.engine, self.workspace);
        let (errors, warnings) = counts.map_or((0, 0), |c| (c.error, c.warning));
        let issue_text = match (errors, warnings) {
            (e, w) if e > 0 && w > 0 => Some((t.error, format!("{e} · {w}"))),
            (e, 0) if e > 0 => Some((t.error, e.to_string())),
            (0, w) if w > 0 => Some((t.warning, w.to_string())),
            _ => None,
        };
        let label_galley = ui.painter().layout_no_wrap(
            "Inspector".to_owned(),
            type_face::medium(t.font_small),
            t.form_ink,
        );
        let issue_galley = issue_text.as_ref().map(|(color, text)| {
            (
                *color,
                ui.painter().layout_no_wrap(
                    text.clone(),
                    type_face::semibold(t.font_small),
                    *color,
                ),
            )
        });
        let icon_w = t.space_14;
        let issue_w = issue_galley
            .as_ref()
            .map_or(0.0, |(_, g)| t.space_8 + 6.0 + t.space_4 + g.size().x);
        let width =
            (t.space_10 + icon_w + t.space_6 + label_galley.size().x + issue_w + t.space_10)
                .min((canvas.width() - 2.0 * t.space_8).max(40.0));
        let height = t.control_height;
        let rect = Rect::from_min_size(
            pos2(canvas.right() - t.space_8 - width, canvas.top() + t.space_8),
            vec2(width, height),
        );
        let tip = self.with_shortcut("Show Inspector", AppCommand::ToggleInspector);
        let response = ui
            .interact(
                rect,
                egui::Id::unique("inspector-expand-pill"),
                egui::Sense::click(),
            )
            .on_hover_text(&tip)
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        response
            .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Show Inspector"));
        let bg = if response.hovered() || response.has_focus() {
            t.hover
        } else {
            t.toolbar
        };
        ui.painter().rect(
            rect,
            t.radius_lg,
            bg,
            t.container_border(t.border),
            egui::StrokeKind::Inside,
        );
        let mut x = rect.left() + t.space_10;
        let cy = rect.center().y;
        kit::icon(
            ui.painter(),
            pos2(x + icon_w * 0.5, cy),
            icon_w,
            "dock_right",
            0.9,
        );
        x += icon_w + t.space_6;
        ui.painter().galley(
            pos2(x, cy - label_galley.size().y * 0.5),
            label_galley.clone(),
            t.form_ink,
        );
        x += label_galley.size().x;
        if let Some((color, galley)) = issue_galley {
            x += t.space_8;
            ui.painter().circle_filled(pos2(x + 3.0, cy), 3.0, color);
            x += 6.0 + t.space_4;
            ui.painter()
                .galley(pos2(x, cy - galley.size().y * 0.5), galley, color);
        }
        if response.clicked() {
            self.inspector_mode = InspectorMode::Shown;
        }
        rect
    }

    /// Full-area Home start screen (`WorkspaceStage::Home`): renders only the
    /// centered Home surface with inline crash recovery and cached project
    /// thumbnails — no Browser, empty 60×40 canvas, Properties card, or Issues.
    fn home_surface(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let area = ui.max_rect();
        if self.window_over_canvas()
            || self.palette.is_open()
            || self.settings_window.is_open()
            || self.project_sync.is_open()
            || self.firmware_export.is_open()
            || self.hub_part_publish.is_open()
            || self.files.has_blocking_prompt()
        {
            self.toasts_above_navigation(ui, area);
            return;
        }
        self.poll_home_attachments();
        self.ensure_featured_examples(&ctx);
        let featured_examples: Vec<super::welcome::FeaturedExampleCard> = self
            .project_sync
            .featured_examples
            .iter()
            .map(|row| super::welcome::FeaturedExampleCard {
                title: row.title.as_str().to_owned(),
                description: row.description.clone(),
                layers: row.layers,
                part_count: row.part_count,
                thumbnail_key: format!(
                    "{}/{}",
                    row.project.publisher.as_str(),
                    row.project.project.as_str()
                ),
            })
            .collect();
        let signed_in = self.signed_in_handle().is_some();
        let ai_ready = signed_in
            || self.assistant.active_provider_label.is_some()
            || self.assistant.model.is_some();
        let home_state = super::welcome::HomeState {
            signed_in,
            ai_ready,
            ai_mode_label: self.home_ai_mode_label(),
            recent: self.recent_items(),
            recoveries: self.files.recovery_summaries(),
            older_recovery_count: self.files.older_recovery_count(),
            file_busy: self.files.busy(),
            featured_examples,
            featured_loading: self.project_sync.featured_loading,
            featured_error: self.project_sync.featured_error.clone(),
        };
        let mode = self.assistant.conversation.mode;
        if let Some(choice) = super::welcome::show(
            ui,
            &home_state,
            mode,
            &mut self.thumbnails,
            &self.project_sync.preview_textures,
        ) {
            match choice {
                super::welcome::Choice::SetMode(next_mode) => {
                    self.assistant.conversation.mode = next_mode;
                }
                super::welcome::Choice::RestoreRecovery(index) => {
                    self.files.restore_recovery(index);
                }
                super::welcome::Choice::DiscardRecovery(index) => {
                    self.files.discard_recovery(index);
                }
                super::welcome::Choice::DiscardOlderRecoveries => {
                    self.files.discard_older_recoveries();
                }
                super::welcome::Choice::ConnectAi => {
                    self.settings_window.ai.focus_setup_choice();
                    if !self.settings_window.is_open() {
                        self.settings_window.toggle();
                    }
                }
                super::welcome::Choice::BrowseHub => {
                    if self.signed_in_handle().is_some() {
                        self.open_hub_browser(&ctx);
                    } else {
                        self.open_sign_in_flow();
                    }
                }
                super::welcome::Choice::BlankBoard => {
                    self.files.keep_recoveries_for_later();
                    let has_existing_project = self.files.path().is_some()
                        || self.files.dirty()
                        || !self.engine.project().instances.is_empty();
                    if has_existing_project {
                        self.files.request(crate::file_ui::Action::New);
                    } else {
                        self.enter_project();
                    }
                }
                super::welcome::Choice::AttachReference { prompt } => {
                    // Restore the user's brief immediately (welcome::show clears its
                    // temp slot on choice) so cancelling or picking files preserves it.
                    ctx.data_mut(|d| {
                        d.insert_temp(egui::Id::unique("sparksmith-welcome-prompt-text"), prompt);
                    });
                    if self.home_attach_picker.is_none() {
                        self.home_attach_picker = Some(self.files.pick_files(&[]));
                    }
                    ctx.request_repaint();
                }
                super::welcome::Choice::BuildBoardWithAi { prompt } => {
                    self.start_home_build_board(prompt);
                }
                super::welcome::Choice::OpenFeaturedExample(index) => {
                    if let Some(row) = self.project_sync.featured_examples.get(index).cloned() {
                        self.start_open_featured_example(&ctx, row);
                    }
                }
                super::welcome::Choice::RetryFeaturedExamples => {
                    self.start_featured_examples_refresh(&ctx);
                }
                super::welcome::Choice::FirstBoardGuide { brief } => {
                    self.files.keep_recoveries_for_later();
                    self.enter_project();
                    self.window().show_workspace(Workspace::Schematic);
                    if !brief.is_empty() && self.assistant.composer.trim().is_empty() {
                        self.assistant.composer = brief;
                    }
                    // Automatic guide open must NOT steal keyboard focus into Help search (`F21`).
                    self.help.open_topic_passive("guide/first-board");
                    ctx.memory_mut(|m| {
                        if let Some(id) = m.focused() {
                            m.surrender_focus(id);
                        }
                    });
                }
                super::welcome::Choice::OpenProject => {
                    self.files.keep_recoveries_for_later();
                    self.files.request(crate::file_ui::Action::Open);
                }
                super::welcome::Choice::OpenRecent(path) => {
                    self.files.keep_recoveries_for_later();
                    self.open_recent(path);
                }
            }
        }
        if !self.home_attachments.is_empty() {
            let t = Tokens::get();
            let bar_rect = Rect::from_min_size(
                pos2(area.left() + t.space_16, area.top() + t.space_10),
                vec2((area.width() - 2.0 * t.space_16).max(120.0), 30.0),
            );
            let mut remove_idx: Option<usize> = None;
            ui.scope_builder(egui::UiBuilder::new().max_rect(bar_rect), |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (idx, path) in self.home_attachments.iter().enumerate() {
                        let label = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| path.display().to_string());
                        if crate::kit::toast::pill(
                            ui,
                            Some(crate::kit::severity::Level::Info),
                            &label,
                        )
                        .closed
                        {
                            remove_idx = Some(idx);
                        }
                    }
                });
            });
            if let Some(idx) = remove_idx {
                self.home_attachments.remove(idx);
            }
        }
        self.toasts_above_navigation(ui, area);
    }

    /// The Parts and Vias band under the PCB canvas; its top edge drags
    /// its height.
    fn parts_band_ui(&mut self, ui: &mut egui::Ui, band: Band) {
        let ctx = ui.ctx().clone();
        let rail = ui
            .interact(
                band.rail,
                egui::Id::unique("parts-band-resize"),
                egui::Sense::drag(),
            )
            .on_hover_cursor(egui::CursorIcon::ResizeVertical);
        rail.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Splitter, true, "Resize Parts and vias")
        });
        if rail.dragged() {
            let delta = ui.input(|i| i.pointer.delta().y);
            if delta.is_finite() {
                self.parts_height = (band.band.height() - delta).max(0.0);
            }
        }
        shell::column_card(
            &ctx,
            "parts-band",
            band.band,
            shell::COLUMN_CARD_INSET,
            |ui| self.pcb.parts_panel(ui, &self.engine),
        );
    }

    /// The right column: the subject slot above the always-visible Issues
    /// card (docs/sidebar-ia.md, "Layout"). The active editor lays out the
    /// whole slot: its Properties card, a tool card, a docked dialog or a
    /// docked review.
    fn column(&mut self, ctx: &egui::Context, rect: Rect) {
        let dialog_open = self.workspace == Workspace::Pcb
            && matches!(
                self.pcb.subject(),
                kit::card::Subject::Dialog | kit::card::Subject::Review
            );
        if dialog_open && !self.dialog_was_open && self.issues.expanded() {
            self.issues.collapse();
        }
        self.dialog_was_open = dialog_open;
        let wants = kit::card::wants(ctx, 2.0 * f32::from(shell::COLUMN_CARD_INSET));
        let column = kit::card::column(rect, self.issues.expanded(), wants);
        if self.help.open {
            kit::set_inspector_collapsible(ctx, false);
            let active = self.workspace_contexts();
            let fix = shell::column_card(
                ctx,
                "help",
                column.subject,
                shell::COLUMN_CARD_INSET,
                |ui| {
                    super::help_sheet::region(ui, ui.max_rect(), "panel/help", 1);
                    self.help.show(ui, &self.engine, &self.registry, &active)
                },
            )
            .flatten();
            if let Some(fix) = fix {
                self.help.close();
                self.fix(ctx, fix);
            }
            self.issues_column(ctx, column);
            return;
        }
        kit::set_inspector_collapsible(ctx, true);
        let slot = shell::column_card(
            ctx,
            "properties",
            column.subject,
            shell::COLUMN_CARD_INSET,
            |ui| {
                super::help_sheet::region(ui, ui.max_rect(), "panel/properties", 1);
                match self.workspace {
                    Workspace::Part => self.part.subject_slot(ui, &self.engine),
                    Workspace::Schematic => self.schematic.subject_slot(ui, &self.engine),
                    Workspace::Pcb => self.pcb.subject_slot(ui, &self.engine),
                }
            },
        );
        kit::set_inspector_collapsible(ctx, false);
        if kit::take_inspector_collapse(ctx) {
            self.inspector_mode = InspectorMode::Hidden;
        }
        if let Some(slot) = slot {
            if slot.show_issues {
                self.issues.show_slot(slot.whole);
            }
            // Editors mark a field or dialog origin themselves; the rest
            // are commands.
            self.apply(ctx, crate::refusal::Origin::Command, slot.output);
        }
        if let Some((done_msg, ops)) = self.pcb.take_floorplan_batch()
            && !ops.is_empty()
        {
            self.apply_floorplan_batch(done_msg, ops);
        }
        if let Some(batch) = self.pcb.take_reroute_batch() {
            self.apply_reroute_batch(batch);
        }
        self.open_new_part();
        if let Some(id) = self.pcb.take_show_in_schematic() {
            self.workspace = Workspace::Schematic;
            self.schematic
                .select_instance(Some(id), self.engine.project());
        }
        self.issues_column(ctx, column);
    }

    /// Launch the guided `build-board` workflow from Home, attaching any Home
    /// reference files/folders through [`crate::workflow_cards::WorkflowCards::attach`]
    /// (never stuffing undeclared `"attachments"` into workflow `inputs`) so
    /// both the workflow card and the chat grant receive them cleanly (`AUI-3`).
    pub(super) fn start_home_build_board(&mut self, prompt: String) {
        self.files.keep_recoveries_for_later();
        self.enter_project();
        self.assistant.open = true;
        self.assistant.folded = false;
        let attachments = std::mem::take(&mut self.home_attachments);
        let mut inputs = serde_json::Map::new();
        let full_brief = if attachments.is_empty() {
            prompt.clone()
        } else {
            self.workflow_cards.attach(&attachments);
            for path in &attachments {
                if !self.assistant.files.contains(path) {
                    self.assistant.files.push(path.clone());
                }
            }
            let names: Vec<String> = attachments
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            if prompt.trim().is_empty() {
                format!("Attached references: {}", names.join(", "))
            } else {
                format!("{prompt}\n\nAttached references: {}", names.join(", "))
            }
        };
        if !full_brief.is_empty() {
            inputs.insert("brief".to_owned(), serde_json::Value::String(full_brief));
        }
        if let Err(why) =
            self.workflow_cards
                .offer_with("build-board", inputs, "", Some(&self.engine))
        {
            if self.assistant.composer.trim().is_empty() && !prompt.trim().is_empty() {
                self.assistant.composer = prompt;
            }
            self.say(crate::kit::severity::Level::Error, why);
        }
        if self.signed_in_handle().is_none()
            && self.assistant.model.is_none()
            && !matches!(
                self.assistant.conversation.state,
                crate::assistant::State::NotSetUp(_)
            )
        {
            self.assistant.conversation.state = crate::assistant::State::NotSetUp(
                "Sign in with Sparksmith (free trial & AI credits) or connect your own API key to run the guided PCB build."
                    .to_owned(),
            );
        }
    }

    pub(super) fn apply_floorplan_batch(
        &mut self,
        done_msg: String,
        ops: Vec<sparksmith_core::Operation>,
    ) {
        match self.commit_engine_ops(ops) {
            Ok(_) => {
                self.say_with(
                    crate::kit::severity::Level::Ok,
                    done_msg,
                    vec![crate::kit::toast::ToastAction::Undo],
                );
            }
            Err(error) => self.say(crate::kit::severity::Level::Warning, error),
        }
    }

    /// Commit an atomic linked-design reroute batch in one single undo step,
    /// strictly verifying `batch.expected_revision` and reporting actual routed
    /// and remaining open nets from the engine report (`F5`).
    pub(super) fn apply_reroute_batch(&mut self, batch: crate::pcb_editor::PendingRerouteBatch) {
        if self.engine.revision() != batch.expected_revision {
            self.say(
                crate::kit::severity::Level::Warning,
                "Updated from linked design, but skipped automatic re-route because the board changed before re-routing could run",
            );
            return;
        }
        match self.commit_engine_ops(batch.ops) {
            Ok(_) => {
                let (level, msg) = crate::pcb_editor::reroute_outcome_toast(
                    "Updated from linked design",
                    "Updated from linked design and refilled stale copper",
                    batch.report.as_ref(),
                    batch.refill_only,
                );
                self.say_with(level, msg, vec![crate::kit::toast::ToastAction::Undo]);
            }
            Err(error) => self.say(
                crate::kit::severity::Level::Warning,
                format!("Updated from linked design, but re-routing failed: {error}"),
            ),
        }
    }

    /// The Issues card under the subject slot, always shown.
    fn issues_column(&mut self, ctx: &egui::Context, column: kit::card::Column) {
        let selection = self.selection();
        let request = shell::column_card(ctx, "issues", column.issues, 0, |ui| {
            super::help_sheet::region(ui, ui.max_rect(), "panel/issues", 1);
            self.issues
                .card(ui, &self.engine, self.workspace, &selection)
        })
        .flatten();
        self.issue_request(ctx, request);
    }

    /// What the Issues surface asked for: locate an issue's objects in the
    /// workspace that shows them, or run its Fix.
    fn issue_request(&mut self, ctx: &egui::Context, request: Option<issues::Request>) {
        match request {
            Some(issues::Request::Locate {
                refs,
                area,
                pin_mux,
            }) => {
                let mut editors = issues::Editors {
                    part: &mut self.part,
                    schematic: &mut self.schematic,
                    pcb: &mut self.pcb,
                };
                match issues::route(&mut editors, &self.engine, &refs, issues::workspace(area)) {
                    Some(workspace) => {
                        if workspace != self.workspace {
                            self.clear_error();
                        }
                        self.workspace = workspace;
                        // The schematic selected the instance; its card
                        // draws the panel from the next frame.
                        if let Some(target) = pin_mux.filter(|_| workspace == Workspace::Schematic)
                        {
                            crate::pin_mux::reveal(ctx, target.instance, target.terminal);
                        }
                    }
                    None => self.say(
                        crate::kit::severity::Level::Info,
                        "That issue has nothing to select",
                    ),
                }
            }
            Some(issues::Request::Help { code, fix }) => {
                self.help.pending_context = false;
                let fix = fix.filter(|_| self.issues.has_current_report(&self.engine));
                self.help.finding(code, self.engine.report_key(), fix);
            }
            Some(issues::Request::Fix(fix)) => self.fix(ctx, fix),
            None => {}
        }
    }

    /// Run an issue's Fix: open its dialog in its workspace, or apply its
    /// typed operation.
    fn fix(&mut self, ctx: &egui::Context, fix: issues::Fix) {
        use issues::{Fix, FixDialog};
        match fix {
            Fix::Apply {
                operation, done, ..
            } => {
                let before = self.engine.revision();
                self.apply(ctx, crate::refusal::Origin::Command, Some(*operation));
                if self.engine.revision() != before {
                    self.say_with(
                        crate::kit::severity::Level::Ok,
                        done,
                        vec![crate::kit::toast::ToastAction::Undo],
                    );
                }
            }
            Fix::Switch { operation, .. } => {
                let before = self.engine.revision();
                self.apply(ctx, crate::refusal::Origin::Command, Some(*operation));
                if self.engine.revision() != before {
                    self.say_with(
                        crate::kit::severity::Level::Ok,
                        "Switched the fab profile",
                        vec![crate::kit::toast::ToastAction::Undo],
                    );
                }
            }
            Fix::Open { dialog, .. } => match dialog {
                FixDialog::UpdatePcb => {
                    self.workspace = Workspace::Pcb;
                    let operation = self.pcb.on_tool("update", &self.engine);
                    self.apply(ctx, crate::refusal::Origin::Command, operation);
                }
                FixDialog::ResolveParts => {
                    self.workspace = Workspace::Schematic;
                    // The ribbon's Resolve toggles; open it only when shut.
                    let open = self
                        .schematic
                        .ribbon(&self.engine)
                        .groups
                        .iter()
                        .flat_map(|g| &g.tools)
                        .any(|t| t.id == "resolve" && t.selected);
                    if !open {
                        let operation = self.schematic.on_tool("resolve", &self.engine);
                        self.apply(ctx, crate::refusal::Origin::Command, operation);
                    }
                }
                FixDialog::DesignRules(topic) => {
                    self.workspace = Workspace::Pcb;
                    self.pcb.show_rule(topic);
                }
                FixDialog::AssignPads
                | FixDialog::ChoosePart
                | FixDialog::UpdateInstances
                | FixDialog::Mapping => {}
            },
        }
    }

    /// The selection the Browser marks, from the active workspace.
    pub(super) fn lit(&self) -> browser::Lit {
        match self.workspace {
            Workspace::Part => browser::Lit {
                component: self.part.lineage(),
                ..Default::default()
            },
            Workspace::Schematic => browser::Lit {
                component: self.browser_component,
                instance: self.schematic.selected_instance(),
                block: self.schematic.selected_block(),
                net: self.schematic.selected_net(&self.engine),
                sheet: Some(self.schematic.active_sheet()),
                sheet_use: self.schematic.active_path().and_then(|p| {
                    self.engine
                        .project()
                        .sheets
                        .uses
                        .binary_search_by(|u| u.path.cmp(p))
                        .ok()
                }),
                ..Default::default()
            },
            Workspace::Pcb => browser::Lit {
                component: self.browser_component,
                instance: self.pcb.selected_instance(),
                placement: self.pcb.selected_instance(),
                mounting_hole: self.pcb.selected_hole(),
                block: self.pcb.selected_block(),
                fill: self.pcb.selected_fill(),
                net: self.pcb.highlighted_net(),
                board: self.pcb.selected_instance().is_none()
                    && self.pcb.selected_track().is_none()
                    && self.pcb.selected_hole().is_none()
                    && self.pcb.selected_block().is_none()
                    && self.pcb.selected_fill().is_none(),
                ..Default::default()
            },
        }
    }

    /// A system window shown over the canvas (Updates, Messages, …): the
    /// welcome card stays away while one is, or, drawn again after it, it
    /// would cover it (beta.2 QA S1-17: Settings › Check now opened Updates
    /// under the welcome card). Help is not one: it is in the column.
    fn window_over_canvas(&self) -> bool {
        self.messages_open
            || self.live.is_open()
            || self.sources.card_open()
            || self.part_publish.is_open()
            || self.updater.is_open()
            || self.hardware_diff.is_open()
            || self.team_files.is_open()
            || self.assembly.is_open()
            || self.reproducer.is_open()
            || self.project_workspace.dialog.is_some()
    }

    /// Open a Browser row in its workspace and select it there.
    pub(super) fn pick(&mut self, pick: browser::Pick) {
        use browser::Pick;
        self.browser_component = None;
        match pick {
            // Selecting a component changes no workspace and drafts nothing.
            Pick::Component(id) => self.browser_component = Some(id),
            Pick::EditComponent(id) => {
                self.workspace = Workspace::Part;
                self.part.open(id, &self.engine);
            }
            // In PCB a part's row selects it there and brings it into view;
            // one not on the board yet shows as not placed.
            Pick::Instance(id) if self.workspace == Workspace::Pcb => {
                use crate::issues::Locate;
                let placed = self.engine.project().placement_of(id).is_some();
                if !placed
                    || !self
                        .pcb
                        .locate(&self.engine, &[sparksmith_core::ObjectRef::Instance { id }])
                {
                    self.pcb.set_selection(Some(id), None, None);
                }
            }
            Pick::Instance(id) | Pick::Locate(id) => {
                self.workspace = Workspace::Schematic;
                self.schematic
                    .select_instance(Some(id), self.engine.project());
            }
            Pick::Net(id) => {
                if self.workspace == Workspace::Pcb {
                    self.pcb.set_selection(None, None, Some(id));
                } else {
                    self.workspace = Workspace::Schematic;
                    self.schematic.select_net(id, self.engine.project());
                }
            }
            Pick::Placement(id) => {
                self.workspace = Workspace::Pcb;
                self.pcb.set_selection(Some(id), None, None);
            }
            Pick::MountingHole(id) => {
                use crate::issues::Locate;
                self.workspace = Workspace::Pcb;
                self.pcb.locate(
                    &self.engine,
                    &[sparksmith_core::diagnostics::ObjectRef::BoardFeature { feature: id.0 }],
                );
            }
            Pick::Fill(id) => {
                self.workspace = Workspace::Pcb;
                let net = self.engine.project().fill(id).and_then(|f| f.net);
                self.pcb.select_fill(id, net);
            }
            Pick::Block(id) => {
                if self.workspace == Workspace::Schematic {
                    self.schematic.show_block(id, self.engine.project());
                    self.pcb.select_block(id);
                } else {
                    self.workspace = Workspace::Pcb;
                    self.pcb.show_block(id, self.engine.project());
                    self.schematic
                        .select_block_from_pcb(Some(id), self.engine.project());
                }
                self.last_pcb_block = Some(id);
            }
            Pick::BoardSettings => {
                self.workspace = Workspace::Pcb;
                self.inspector_mode = InspectorMode::Shown;
                self.pcb.open_board_settings();
            }
            Pick::OpenBoardSettings(id) => {
                if id != self.project_workspace.active_board_id() {
                    self.switch_board(&id);
                }
                self.workspace = Workspace::Pcb;
                self.inspector_mode = InspectorMode::Shown;
                self.pcb.open_board_settings();
            }
            Pick::SheetOccurrence(sheet, path) => {
                self.workspace = Workspace::Schematic;
                self.schematic.show_sheet(sheet, self.engine.project());
                self.schematic.set_path(Some(path));
            }
            Pick::Sheet(sheet) => {
                let (mut window, engine) = self.window_and_engine();
                window.show_sheet(engine, sheet);
            }
            Pick::Remove(id) => {
                self.workspace = Workspace::Schematic;
                self.schematic.review_removal(&self.engine, id);
            }
            Pick::SelectBoard(id) => self.switch_board(&id),
            Pick::AddBoard => self.project_workspace.open_add_dialog(),
            Pick::RenameBoard(id) => self.project_workspace.open_rename_dialog(&id),
            Pick::DuplicateBoard(id) => self.project_workspace.open_duplicate_dialog(&id),
            Pick::RemoveBoard(id) => {
                if let Err(err) = self.project_workspace.open_remove_dialog(&id, &self.engine) {
                    self.say(sparksmith_ui::severity::Level::Warning, err);
                }
            }
            Pick::OpenAssembly(id) => {
                self.assembly.select_workspace_assembly(&id);
                self.assembly.open = true;
                self.assembly.sync_from_workspace(
                    &self.project_workspace,
                    &self.engine,
                    self.document_epoch,
                );
            }
            // Run where the context is at hand (the Browser's call site).
            Pick::Command(_) => {}
        }
    }

    /// Floating view controls at the bottom of the canvas (Solidcraft's
    /// navigation bar): fit, and in PCB 3D the Realistic look toggle and
    /// the layer popover.
    fn navigation_bar(&mut self, ui: &mut egui::Ui, canvas: Rect) {
        let t = Tokens::get();
        let three_d = self.model_key().is_some();
        let pcb_3d = self.workspace == Workspace::Pcb && self.pcb.is_3d();
        let pcb_view = self.workspace == Workspace::Pcb && self.pcb.has_view_menu();
        let pcb = self.workspace == Workspace::Pcb;
        let buttons = 1.0
            + 2.0 * f32::from(u8::from(pcb_view))
            + 2.0 * f32::from(u8::from(pcb_3d))
            + f32::from(u8::from(pcb));
        let size = vec2(
            buttons * t.control_height + (buttons + 1.0) * t.space_4,
            crate::kit::navigation_bar_height(),
        );
        let rect = Rect::from_center_size(
            pos2(
                canvas.center().x,
                canvas.bottom() - crate::kit::navigation_band() + size.y / 2.0,
            ),
            size,
        );
        if rect.width() > canvas.width() {
            return;
        }
        ui.painter().rect(
            rect,
            t.radius_lg,
            t.toolbar,
            t.container_border(t.border),
            egui::StrokeKind::Inside,
        );
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .scope_id(ui.scope_id().with("navigation-bar"))
                .max_rect(rect.shrink(t.space_4))
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        child.spacing_mut().item_spacing.x = t.space_4;
        // The navigation help is the Fit button's hover help (where
        // Solidcraft's navigation bar explains its buttons).
        let help = match (three_d, self.workspace) {
            (true, Workspace::Pcb) => crate::navigation::help_3d(),
            (true, _) => crate::navigation::help_3d_placement(),
            (false, workspace) => crate::navigation::help_2d(workspace == Workspace::Part),
        };
        let fit = self.with_shortcut("Fit view", AppCommand::FitView);
        let button = shell::icon_button_help(&mut child, "fit", &fit, &help, true);
        reveal::register(ui.ctx(), Target::App(AppCommand::FitView), button.rect);
        if button.clicked() {
            self.fit_view();
        }
        if pcb_view {
            // Layers and view toggles (W3): a popover above the bar.
            let response = shell::icon_button(&mut child, "display", "Layers and view", true);
            Container::new(ui.ctx(), Surface::Popup)
                .menu(&response)
                .align(egui::RectAlign::TOP_START)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show(|ui| self.pcb.view_menu(ui));
            // The selection filter beside it, outlined while it leaves a
            // kind out, as a set layer filter is.
            let filter = shell::icon_button(&mut child, "select", "Selection filter", true);
            if self.pcb.filter_narrows() {
                ui.painter().rect_stroke(
                    filter.rect,
                    t.radius_sm,
                    egui::Stroke::new(1.0, t.accent),
                    egui::StrokeKind::Inside,
                );
            }
            Container::new(ui.ctx(), Surface::Popup)
                .menu(&filter)
                .align(egui::RectAlign::TOP_START)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show(|ui| self.pcb.filter_menu(ui, self.engine.project()));
            self.sources.set_selection_filter(self.pcb.filter());
        }
        if pcb {
            // The Parts and Vias band, outlined while shown.
            let label = self.with_shortcut("Parts and vias", AppCommand::ToggleParts);
            let parts = shell::icon_button(&mut child, "list", &label, true);
            if self.parts_band {
                ui.painter().rect_stroke(
                    parts.rect,
                    t.radius_sm,
                    egui::Stroke::new(1.0, t.accent),
                    egui::StrokeKind::Inside,
                );
            }
            reveal::register(ui.ctx(), Target::App(AppCommand::ToggleParts), parts.rect);
            if parts.clicked() {
                self.parts_band = !self.parts_band;
            }
        }
        if pcb_3d {
            // Solidcraft's Realistic look toggle (its navigation bar's
            // `render_scene` row), outlined while on like a set layer filter.
            let label = self.with_shortcut("Realistic look", AppCommand::ToggleRealistic);
            let look = shell::icon_button(&mut child, "render_scene", &label, true);
            if self.scene.viewport.realistic() {
                ui.painter().rect_stroke(
                    look.rect,
                    t.radius_sm,
                    egui::Stroke::new(1.0, t.accent),
                    egui::StrokeKind::Inside,
                );
            }
            reveal::register(
                ui.ctx(),
                Target::App(AppCommand::ToggleRealistic),
                look.rect,
            );
            if look.clicked() {
                self.toggle_realistic();
            }
            let mut view = self.pcb.layer_view();
            let project = self.engine.project();
            // Without the material data there is no 3D model to peel; the
            // view shows why.
            let Ok(stack) = sparksmith_solidcraft::stack::Stack::of(
                &project.stackup,
                project.fabrication.pad_finish,
            ) else {
                return;
            };
            let follow_label =
                self.with_shortcut("Follow net (see-through)", AppCommand::ToggleFollowNet);
            let mut follow = self.scene.viewport.follow_net();
            let prev_follow_glow = self.scene.viewport.follow_net_glow_preset();
            let mut follow_glow = prev_follow_glow;
            let mut interface = self.pcb.shows_interface();
            let stack_layers = project.stackup.layers();
            let mut plan_overlays = self.pcb.floorplan_overlays_for(&stack_layers);
            let mut pdn_show_all = self.pdn_heatmap.show_all_nets();
            let (pdn_rails, pdn_hidden_signals) =
                crate::pdn_heatmap::filtered_power_rails(project, pdn_show_all);
            let mut pdn_mode = self.pdn_heatmap.mode();
            let mut pdn_copper_model = self.pdn_heatmap.copper_model();
            let mut pdn_rail = self.pdn_heatmap.selected_rail();
            let mut explode = self.scene.viewport.explode();
            let has_enclosure = !project.assembly_links.is_empty();
            let first_enclosure_link_id = project.assembly_links.first().map(|l| l.id);
            let missing_enclosure_files: Vec<String> = self
                .pcb
                .missing_enclosure_links(project)
                .into_iter()
                .map(|(_, hint)| hint)
                .collect();
            let mut enclosure_mode = self.pcb.enclosure_mode();
            let mut unlink_enclosure = false;
            let prev_backdrop = self.scene.viewport.backdrop();
            let prev_studio = self.scene.viewport.studio_preset();
            let mut backdrop = prev_backdrop;
            let mut studio_preset = prev_studio;
            let mut export_studio_render = false;
            let prev_vis = view.scene_visibility();
            if crate::layer_view::button(
                &mut child,
                &mut view,
                &stack,
                &mut interface,
                Some(&mut plan_overlays),
                &mut follow,
                &follow_label,
                Some(crate::layer_view::FollowGlowPopoverControls {
                    preset: &mut follow_glow,
                }),
                &mut explode,
                has_enclosure.then_some(crate::layer_view::EnclosurePopoverControls {
                    mode: &mut enclosure_mode,
                    missing_files: &missing_enclosure_files,
                    unlink_clicked: &mut unlink_enclosure,
                }),
                Some(crate::layer_view::PdnPopoverControls {
                    mode: &mut pdn_mode,
                    copper_model: &mut pdn_copper_model,
                    show_all_nets: &mut pdn_show_all,
                    hidden_signal_count: pdn_hidden_signals,
                    selected_rail: &mut pdn_rail,
                    rails: &pdn_rails,
                }),
                Some(crate::layer_view::StudioPopoverControls {
                    realistic: self.scene.viewport.realistic(),
                    backdrop: &mut backdrop,
                    studio_preset: &mut studio_preset,
                    export_studio_render: &mut export_studio_render,
                }),
                canvas,
            ) || view.scene_visibility() != prev_vis
            {
                self.scene.viewport.set_layers(view.clone());
                self.pcb.set_layer_view(view);
            }
            if follow_glow != prev_follow_glow {
                self.scene.viewport.set_follow_net_glow_preset(follow_glow);
            }
            if unlink_enclosure && let Some(link_id) = first_enclosure_link_id {
                let ctx = ui.ctx().clone();
                self.apply(
                    &ctx,
                    crate::refusal::Origin::Command,
                    Some(sparksmith_core::Operation::Assembly(
                        sparksmith_core::interface::assembly_link::AssemblyCommand::Unlink {
                            link: link_id,
                        },
                    )),
                );
            }
            if has_enclosure && enclosure_mode != self.pcb.enclosure_mode() {
                self.pcb.set_enclosure_mode(enclosure_mode);
            }
            if backdrop != prev_backdrop || studio_preset != prev_studio {
                self.scene.viewport.set_backdrop(backdrop);
                self.scene.viewport.set_studio_preset(studio_preset);
                self.sources
                    .set_viewport_3d_settings(self.scene.viewport.viewport_3d_settings());
            }
            if export_studio_render {
                let cam = self
                    .scene
                    .viewport
                    .has_model()
                    .then(|| self.scene.viewport.camera());
                self.files.open_studio_render(backdrop, studio_preset, cam);
            }
            self.scene.viewport.set_explode(explode);
            self.pdn_heatmap.set_mode(pdn_mode);
            self.pdn_heatmap.set_copper_model(pdn_copper_model);
            self.pdn_heatmap.set_show_all_nets(pdn_show_all);
            self.pdn_heatmap.set_rail(pdn_rail);
            self.pcb.set_pdn_mode_mirror(self.pdn_heatmap.mode());
            self.pcb.set_shows_interface(interface);
            self.pcb.apply_floorplan_overlays(&plan_overlays);
            if follow != self.scene.viewport.follow_net() {
                self.toggle_follow_net();
            }
        }
    }

    /// The pill of following the net, top-centre of the PCB 3D view at
    /// `rect` while the look draws: what is followed, its key; × stops.
    pub(super) fn follow_pill(&mut self, ui: &mut egui::Ui, rect: Rect) {
        if !self.scene.viewport.following() {
            return;
        }
        let t = Tokens::get();
        let project = self.engine.project();
        let what = match self.pcb.highlighted_net() {
            Some(net) if project.net(net).is_some() => project.net_name(net).to_owned(),
            _ => "the selection".to_owned(),
        };
        let text = crate::keys::labelled(ui.ctx(), &format!("Following {what}"), "view.follow-net");
        let text_width = ui
            .painter()
            .layout_no_wrap(
                text.clone(),
                egui::FontId::proportional(t.font_label),
                t.text,
            )
            .size()
            .x;
        let width = (text_width + 3.0 * t.control_height).min(rect.width());
        let area = Rect::from_min_size(
            rect.center_top() + vec2(-width / 2.0, t.space_8),
            vec2(width, t.control_height + t.space_8),
        );
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(area));
        if kit::pill(&mut child, None, &text).closed {
            self.toggle_follow_net();
        }
    }

    /// Warning banner top-centre of the PCB 3D view when one or more linked
    /// SolidCraft `.sc` enclosure files cannot be found at their resolved path,
    /// offering an immediate `Unlink` action instead of failing silently.
    pub(super) fn missing_enclosure_banner(&mut self, ui: &mut egui::Ui, rect: Rect, row: usize) {
        let missing = self.pcb.missing_enclosure_links(self.engine.project());
        let Some((first_id, first_hint)) = missing.first().cloned() else {
            return;
        };
        let t = Tokens::get();
        let label = if missing.len() == 1 {
            format!("Linked enclosure not found: {first_hint}")
        } else {
            format!(
                "{} linked enclosures not found (including {first_hint})",
                missing.len()
            )
        };
        let text_width = ui
            .painter()
            .layout_no_wrap(
                label.clone(),
                egui::FontId::proportional(t.font_small),
                t.text,
            )
            .size()
            .x;
        let width = (text_width + 120.0).min((rect.width() - 24.0).max(160.0));
        let top = rect.top() + t.space_8 + (row as f32) * (t.control_height + t.space_8);
        let area = Rect::from_min_size(
            pos2(rect.center().x - width * 0.5, top),
            vec2(width, t.control_height + t.space_8),
        );
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(area));
        let mut unlink_now = false;
        egui::Frame::NONE
            .fill(t.panel_header)
            .stroke(egui::Stroke::new(1.0, t.accent))
            .corner_radius(t.radius_sm)
            .inner_margin(egui::Margin::symmetric(t.space_8 as i8, t.space_4 as i8))
            .show(&mut child, |ui| {
                ui.horizontal(|ui| {
                    crate::kit::warning_row(ui, &label);
                    if sparksmith_ui::ui_kit::button(
                        ui,
                        "Unlink",
                        sparksmith_ui::ui_kit::Button::Small,
                    )
                    .clicked()
                    {
                        unlink_now = true;
                    }
                });
            });
        if unlink_now {
            let ctx = ui.ctx().clone();
            self.apply(
                &ctx,
                crate::refusal::Origin::Command,
                Some(sparksmith_core::Operation::Assembly(
                    sparksmith_core::interface::assembly_link::AssemblyCommand::Unlink {
                        link: first_id,
                    },
                )),
            );
        }
    }

    /// The toast stack, bottom-centre of the canvas above the navigation
    /// bar and clear of the bottom-left hint line.
    fn toasts_above_navigation(&mut self, ui: &mut egui::Ui, canvas: Rect) {
        let free = toast_area(canvas, self.reveal.panel);
        if let Some(event) = self.toasts.show(ui.ctx(), free, self.now) {
            self.toast_event(event);
            ui.ctx().request_repaint();
        }
    }
}

/// The document tab showing `label`: a long name ends in "…", keeping room
/// to drag the window by, and shows in full on hover above `tip`.
/// An icon button on the always dark application bar, as Solidcraft's
/// (`toolbar.rs`): the dark theme's artwork, its bar hover, and 35 % opacity
/// when disabled.
fn bar_icon(ui: &mut egui::Ui, icon: &str, label: &str, enabled: bool) -> egui::Response {
    let t = Tokens::get();
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(t.control_height, t.control_height), sense);
    if enabled && (response.hovered() || response.has_focus()) {
        ui.painter()
            .rect_filled(rect, t.radius_sm, t.app_bar_hover_button);
    }
    sparksmith_ui::icons::paint_on(
        ui.painter(),
        rect.shrink(t.space_4),
        icon,
        Some(sparksmith_ui::theme::is_dark()),
        if enabled { 1.0 } else { 0.35 },
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    response.on_hover_text(label)
}

/// A text button on the application bar (File), in the bar's text token.
/// Open Recent's project rows, as the File menu's rows; an unavailable
/// project says so (choosing it removes it). Returns the project clicked.
pub(super) fn recent_menu(
    ui: &mut egui::Ui,
    projects: &[crate::recent_projects::RecentItem],
) -> Option<std::path::PathBuf> {
    use sparksmith_ui::ui_kit::Item;
    use sparksmith_ui::ui_kit::menu::list_row;
    ui.set_width(RECENT_MENU_WIDTH);
    ui.spacing_mut().item_spacing.y = 0.0;
    let t = Tokens::get();
    // The label's room in a kit row: the icon column before it, the
    // row's inset after it.
    let room = (ui.available_width() - t.control_height - t.space_2 - t.space_8 - 2.0).max(40.0);
    let font = egui::FontId::proportional(t.font_label);
    let ctx = ui.ctx().clone();
    let fits = |text: &str| {
        ctx.fonts_mut(|f| f.layout_no_wrap(text.to_owned(), font.clone(), t.form_ink))
            .size()
            .x
            <= room
    };
    let mut chosen = None;
    for (index, project) in projects.iter().enumerate() {
        let label = recent_label(&project.label, &fits);
        let item = Item::action(&format!("file.open-recent.{index}"), &label, "open");
        if list_row(ui, &item).is_some() {
            chosen = Some(project.path.clone());
        }
    }
    if !projects.is_empty() {
        list_row(ui, &Item::sep());
    }
    chosen
}

/// Open Recent's flyout: wider than the File menu, for the folders.
const RECENT_MENU_WIDTH: f32 = 380.0;

/// A recent project's menu label ("name · folder") as it fits: the name
/// whole and the folder cut from the left ("name · …/work/board"), so the
/// part that tells projects apart stays readable (beta.2 QA S1-03).
pub(super) fn recent_label(label: &str, fits: &dyn Fn(&str) -> bool) -> String {
    if fits(label) {
        return label.to_owned();
    }
    let Some((name, folder)) = label.split_once(" · ") else {
        return label.to_owned();
    };
    let ellipsis = sparksmith_ui::text::ELLIPSIS;
    // Cut at a folder separator where one fits, else at any character.
    let starts: Vec<usize> = folder
        .char_indices()
        .map(|(i, _)| i)
        .filter(|i| *i > 0)
        .collect();
    let separators = starts
        .iter()
        .copied()
        .filter(|i| folder[*i..].starts_with(['/', '\\']));
    for start in separators.chain(starts.iter().copied()) {
        let cut = format!("{name} · {ellipsis}{}", &folder[start..]);
        if fits(&cut) {
            return cut;
        }
    }
    format!("{name} · {ellipsis}")
}

fn bar_text_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let t = Tokens::get();
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        egui::FontId::proportional(t.font_button),
        t.app_bar_text,
    );
    let size = vec2(galley.size().x + t.space_16, t.control_height);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    if response.hovered() || response.has_focus() {
        ui.painter().rect_filled(rect, t.radius_sm, t.app_bar_hover);
    }
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, t.app_bar_text);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    response
}

fn tab(ui: &mut egui::Ui, label: &str, tip: &str) -> egui::Response {
    let t = Tokens::get();
    let avail = ui.available_width();
    let room = (avail - TAB_DRAG_ROOM)
        .min(avail)
        .max(TAB_MIN_WIDTH.min(avail.max(24.0)));
    let galley = kit::text::one_line(
        ui,
        label,
        type_face::semibold(t.font_label),
        t.app_bar_text,
        (room - 2.0 * t.space_12).max(16.0),
    );
    let cut = galley.elided;
    let size = vec2(
        galley.size().x + 2.0 * t.space_12,
        APP_BAR_HEIGHT - t.space_8,
    );
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter()
        .rect_filled(rect, t.radius_md, t.app_bar_tab_active);
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, t.app_bar_text);
    kit::text::hover(response, label, tip, cut)
}

/// Where toasts may go in `canvas`: above the navigation bar (its height
/// and gap, see `navigation_bar`) and, while the key reveal shows its
/// bottom-left panel of keys (`keys`), above that panel too, which is
/// painted over everything (E2E run 6, finding 4).
fn toast_area(canvas: Rect, keys: Option<Rect>) -> Rect {
    let navigation = crate::navigation::bar_band();
    let mut bottom = (canvas.bottom() - navigation).max(canvas.top());
    if let Some(keys) = keys.filter(|k| k.intersects(canvas) && k.top() < bottom) {
        bottom = (keys.top() - Tokens::get().space_8).max(canvas.top());
    }
    Rect::from_min_max(canvas.min, pos2(canvas.right(), bottom))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// N2: the application bar's text and enabled icons stand out from the
    /// always dark bar in both themes, and a disabled icon is fainter but
    /// still there. Measured on the raster, against the bar's own token.
    #[test]
    fn the_application_bar_is_legible() -> Result<(), Box<dyn std::error::Error>> {
        use crate::kit::text::tests::Screen;
        for dark in [false, true] {
            sparksmith_ui::theme::set_dark(dark);
            let t = Tokens::get();
            assert!(kit::contrast(t.app_bar_text, t.app_bar) >= 4.5);
            let screen = Screen::new(vec2(200.0, 40.0));
            let mut rects = Vec::new();
            let mut draw = |ui: &mut egui::Ui| {
                ui.painter()
                    .rect_filled(ui.ctx().content_rect(), 0.0, t.app_bar);
                ui.horizontal(|ui| {
                    rects = vec![
                        bar_text_button(ui, "File").rect,
                        bar_icon(ui, "undo", "Undo", true).rect,
                        bar_icon(ui, "undo", "Undo", false).rect,
                        bar_icon(ui, "save", "Save", true).rect,
                        bar_icon(ui, "zoom", "Find", false).rect,
                    ];
                });
            };
            screen.run(vec![], &mut draw);
            let output = screen.run(vec![], &mut draw);
            let rgba = screen.rgba(&output);
            let strongest = |rect: Rect| {
                // Inside the control: the fill's feathered edge is not ink.
                let rect = rect.shrink(2.0);
                let mut best = 1.0_f32;
                for y in rect.top() as usize..rect.bottom() as usize {
                    for x in rect.left() as usize..rect.right() as usize {
                        let at = (y * screen.size.x as usize + x) * 4;
                        if let Some(px) = rgba.get(at..at + 3) {
                            let ink = egui::Color32::from_rgb(px[0], px[1], px[2]);
                            best = best.max(kit::contrast(ink, t.app_bar));
                        }
                    }
                }
                best
            };
            let [file, undo, off, save, find] = rects[..] else {
                return Err("five controls".into());
            };
            assert!(strongest(file) >= 4.5, "File {}", strongest(file));
            assert!(strongest(undo) >= 3.0, "Undo {}", strongest(undo));
            assert!(strongest(save) >= 3.0, "Save {}", strongest(save));
            // WCAG exempts disabled controls, but they must still show.
            for (name, rect) in [("Undo", off), ("Find", find)] {
                assert!(strongest(rect) >= 1.5, "off {name} {}", strongest(rect));
            }
            screen.picture(if dark { "app-bar" } else { "app-bar-light" }, &output, 3.0)?;
            assert!(strongest(off) < strongest(undo), "disabled reads fainter");
        }
        Ok(())
    }

    /// A 170-character file name in a narrow application bar: the tab
    /// stays inside the bar with room left to drag the window by, ends in
    /// "…" and shows the whole name and the path on hover.
    #[test]
    fn a_long_tab_title_is_cut_with_its_full_name_on_hover() {
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let name = "ESP32-S31 sensor board ".repeat(8);
        let path = format!("/Users/agent/prec/{name}.sparksmith");
        let bar = Rect::from_min_size(pos2(0.0, 0.0), vec2(700.0, APP_BAR_HEIGHT));
        let mut tab_rect = Rect::NOTHING;
        let (cuts, missing) = kit::text::tests::cuts_without_hover(&ctx, |events| {
            let input = egui::RawInput {
                screen_rect: Some(bar),
                events,
                ..Default::default()
            };
            crate::test_frame::run(&ctx, input, |ui| {
                ui.horizontal(|ui| tab_rect = tab(ui, &name, &path).rect);
            })
        });
        assert_eq!(cuts, 1, "the name is cut");
        assert!(missing.is_empty(), "{missing:?}");
        assert!(
            tab_rect.right() <= bar.right() - TAB_DRAG_ROOM + 1.0,
            "{tab_rect:?}"
        );
    }

    #[test]
    fn toasts_stay_above_the_navigation_bar() {
        let canvas = Rect::from_min_size(pos2(10.0, 20.0), vec2(600.0, 400.0));
        let free = toast_area(canvas, None);
        assert!(canvas.contains_rect(free));
        assert!(free.bottom() < canvas.bottom() - Tokens::get().control_height);
        let flat = toast_area(Rect::from_min_size(pos2(0.0, 0.0), vec2(600.0, 4.0)), None);
        assert!(flat.height() >= 0.0);
    }

    /// E2E run 6, finding 4: while ⌘ is held, the key reveal paints its
    /// panel of keys at the bottom-left over everything; a toast then
    /// shows above it, never under it. Without the panel nothing moves.
    #[test]
    fn toasts_stay_clear_of_the_key_reveal_panel() {
        let canvas = Rect::from_min_size(pos2(10.0, 20.0), vec2(600.0, 400.0));
        let keys = Rect::from_min_max(pos2(16.0, 250.0), pos2(400.0, 420.0));
        let free = toast_area(canvas, Some(keys));
        assert!(canvas.contains_rect(free));
        assert!(free.bottom() < keys.top(), "{free:?} above {keys:?}");
        // A panel elsewhere (another window part) leaves the area alone.
        let away = Rect::from_min_size(pos2(700.0, 250.0), vec2(100.0, 100.0));
        assert_eq!(toast_area(canvas, Some(away)), toast_area(canvas, None));
        // A panel as tall as the canvas leaves an empty area, not a negative one.
        let tall = canvas.expand(5.0);
        assert!(toast_area(canvas, Some(tall)).height() >= 0.0);
    }

    #[test]
    fn layout_keeps_cards_and_canvas_apart_and_hides_the_browser_when_narrow() {
        let wide = layout(
            Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 900.0)),
            BrowserMode::Auto,
            BROWSER_WIDTH,
            InspectorMode::Shown,
        );
        assert!(wide.browser.is_some());
        let inspector = wide.inspector.unwrap_or(Rect::NOTHING);
        assert!(wide.canvas.left() >= wide.browser.map_or(0.0, |b| b.right()));
        assert!(wide.canvas.right() <= inspector.left());
        let narrow = layout(
            Rect::from_min_size(pos2(0.0, 0.0), vec2(600.0, 500.0)),
            BrowserMode::Auto,
            BROWSER_WIDTH,
            InspectorMode::Shown,
        );
        assert!(narrow.browser.is_none());
        assert!(narrow.canvas.width() > 0.0);
        let tiny = layout(
            Rect::from_min_size(pos2(0.0, 0.0), vec2(10.0, 10.0)),
            BrowserMode::Auto,
            BROWSER_WIDTH,
            InspectorMode::Shown,
        );
        assert!(tiny.canvas.width() >= 0.0);
    }

    #[test]
    fn hidden_inspector_expands_canvas_to_the_right_edge() {
        let area = Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 900.0));
        let shown = layout(area, BrowserMode::Auto, BROWSER_WIDTH, InspectorMode::Shown);
        let hidden = layout(
            area,
            BrowserMode::Auto,
            BROWSER_WIDTH,
            InspectorMode::Hidden,
        );
        let inspector = shown.inspector.unwrap_or(Rect::NOTHING);
        assert!(hidden.inspector.is_none());
        assert_eq!(hidden.canvas.right(), area.right() - SHELL_GAP);
        assert!(
            hidden.canvas.width() > shown.canvas.width() + inspector.width() - 1.0,
            "hidden canvas reclaims the inspector width"
        );
        assert_eq!(InspectorMode::Shown.toggled(), InspectorMode::Hidden);
        assert_eq!(InspectorMode::Hidden.toggled(), InspectorMode::Shown);
    }

    /// At half a laptop screen the Browser is hidden by width, but the
    /// toggle shows it over the canvas, beside Properties; hidden on
    /// request it stays hidden however wide the window.
    #[test]
    fn the_browser_toggle_overlays_it_when_narrow() {
        let half = Rect::from_min_size(pos2(0.0, 0.0), vec2(860.0, 900.0));
        assert!(
            layout(half, BrowserMode::Auto, BROWSER_WIDTH, InspectorMode::Shown)
                .browser
                .is_none()
        );
        let shown = layout(
            half,
            BrowserMode::Shown,
            BROWSER_WIDTH,
            InspectorMode::Shown,
        );
        let browser = shown.browser.unwrap_or(Rect::NOTHING);
        let inspector = shown.inspector.unwrap_or(Rect::NOTHING);
        assert!(shown.overlay);
        assert!(browser.width() > 100.0);
        assert!(browser.right() <= inspector.left());
        assert!(shown.canvas.width() > 0.0, "the canvas keeps its width");
        let wide = Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 900.0));
        assert!(
            layout(
                wide,
                BrowserMode::Hidden,
                BROWSER_WIDTH,
                InspectorMode::Shown
            )
            .browser
            .is_none()
        );
        assert!(
            !layout(
                wide,
                BrowserMode::Shown,
                BROWSER_WIDTH,
                InspectorMode::Shown
            )
            .overlay
        );
        assert_eq!(BrowserMode::Auto.toggled(false), BrowserMode::Shown);
        assert_eq!(BrowserMode::Shown.toggled(true), BrowserMode::Hidden);
    }

    /// The remembered Browser width is shown inside its range: at least
    /// the upstream minimum, at most the upstream maximum and, docked, half
    /// the room beside Properties so the canvas keeps the rest.
    #[test]
    fn the_browser_width_stays_inside_its_range() {
        let huge = Rect::from_min_size(pos2(0.0, 0.0), vec2(2600.0, 900.0));
        let width = |area, w| {
            layout(area, BrowserMode::Auto, w, InspectorMode::Shown)
                .browser
                .map_or(0.0, |b| b.width())
        };
        assert_eq!(width(huge, 50.0), MIN_BROWSER_WIDTH);
        assert_eq!(width(huge, 333.0), 333.0);
        assert_eq!(width(huge, 5000.0), MAX_BROWSER_WIDTH);
        assert_eq!(width(huge, f32::NAN), BROWSER_WIDTH);
        let laptop = Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0));
        let l = layout(laptop, BrowserMode::Auto, 5000.0, InspectorMode::Shown);
        let browser = l.browser.unwrap_or(Rect::NOTHING);
        assert!(browser.width() < MAX_BROWSER_WIDTH);
        assert_eq!(browser.width(), *l.browser_range.end());
        assert!(l.canvas.width() >= browser.width() - SHELL_GAP);
        // As an overlay it may cover the canvas, never Properties.
        let half = Rect::from_min_size(pos2(0.0, 0.0), vec2(860.0, 900.0));
        let shown = layout(half, BrowserMode::Shown, 5000.0, InspectorMode::Shown);
        let browser = shown.browser.unwrap_or(Rect::NOTHING);
        let inspector = shown.inspector.unwrap_or(Rect::NOTHING);
        assert!(browser.right() <= inspector.left());
        let range = browser_range(0.0, false);
        assert!(range.start() <= range.end());
        assert_eq!(shell::resized_width(300.0, 1e9, &(170.0..=620.0)), 620.0);
    }

    /// Dragging the Browser's right edge changes its width, clamped to the
    /// range, and reports the end of the drag (when the width is saved).
    #[test]
    fn dragging_the_browser_edge_resizes_it_within_its_range() {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let range = MIN_BROWSER_WIDTH..=400.0;
        let mut width = BROWSER_WIDTH;
        let mut time = 0.0;
        let mut frame = |width: &mut f32, events: Vec<egui::Event>| {
            time += 0.05;
            let mut resized = shell::Resized::default();
            crate::test_frame::run(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 800.0))),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let rect = Rect::from_min_size(pos2(7.0, 7.0), vec2(*width, 600.0));
                    resized = shell::card(
                        ui.ctx(),
                        "drag-test",
                        rect,
                        Some(shell::Resize {
                            width,
                            range: range.clone(),
                        }),
                        |ui| kit::card_title(ui, "Browser", ""),
                        |ui| {
                            ui.label("Body");
                        },
                    );
                },
            );
            resized
        };
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        // Drag the edge right by 60, then far past the maximum.
        let mut x = 7.0 + width - 2.0;
        let y = 20.0;
        // The card's area is sized on its first frames.
        frame(&mut width, Vec::new());
        frame(&mut width, Vec::new());
        frame(&mut width, vec![egui::Event::PointerMoved(pos2(x, y))]);
        frame(&mut width, vec![button(pos2(x, y), true)]);
        let start = width;
        for _ in 0..6 {
            x += 10.0;
            frame(&mut width, vec![egui::Event::PointerMoved(pos2(x, y))]);
        }
        assert!(width > start + 40.0 && width <= start + 60.0, "{width}");
        for _ in 0..10 {
            x += 100.0;
            frame(&mut width, vec![egui::Event::PointerMoved(pos2(x, y))]);
        }
        assert_eq!(width, 400.0, "the maximum holds");
        let end = frame(&mut width, vec![button(pos2(x, y), false)]);
        assert!(end.stopped, "the end of the drag is reported");
        // And far to the left: the minimum holds.
        let mut x = 7.0 + width - 2.0;
        frame(&mut width, vec![egui::Event::PointerMoved(pos2(x, y))]);
        frame(&mut width, vec![button(pos2(x, y), true)]);
        for _ in 0..10 {
            x -= 100.0;
            frame(&mut width, vec![egui::Event::PointerMoved(pos2(x, y))]);
        }
        frame(&mut width, vec![button(pos2(x, y), false)]);
        assert_eq!(width, MIN_BROWSER_WIDTH, "the minimum holds");
    }

    /// The Issues bar sits under Properties, inside the column, at every
    /// window size the layout supports, so blockers stay counted on screen.
    #[test]
    fn the_issues_bar_stays_in_the_column_at_every_window_size() {
        for (w, h) in [
            (1600.0, 900.0),
            (860.0, 1081.0),
            (600.0, 500.0),
            (320.0, 120.0),
        ] {
            let l = layout(
                Rect::from_min_size(pos2(0.0, 0.0), vec2(w, h)),
                BrowserMode::Auto,
                BROWSER_WIDTH,
                InspectorMode::Shown,
            );
            let inspector = l.inspector.unwrap_or(Rect::NOTHING);
            for expanded in [false, true] {
                let c = kit::card::column(inspector, expanded, Default::default());
                assert!(
                    c.issues.height() >= kit::issues::ISSUES_BAR_HEIGHT,
                    "{w}x{h}"
                );
                assert_eq!(c.issues.bottom(), inspector.bottom());
                assert!(c.subject.bottom() < c.issues.top());
                assert_eq!(c.issues.x_range(), inspector.x_range());
            }
        }
    }

    /// `AUI-3`: Home Attach + Start Building must attach files via
    /// `workflow_cards.attach`, offer the `build-board` card cleanly without
    /// undeclared `"attachments"` inputs, preserve composer chips, and grant
    /// chat access to the attached file's directory.
    #[test]
    fn home_attach_and_start_building_offers_build_board_and_grants_attachment()
    -> super::super::ax_harness::Fallible {
        let dir = tempfile::tempdir()?;
        let ref_path = dir.path().join("esp32-spec.txt");
        std::fs::write(&ref_path, "3.3V USB-C sensor node")?;

        let mut ax = super::super::ax_harness::Ax::new(super::super::Workspace::Schematic)?;
        let offers_before = ax.app.workflow_cards.offers();
        ax.app.home_attachments.push(ref_path.clone());
        ax.app
            .start_home_build_board("Build a compact USB-C sensor board".into());

        assert!(
            ax.app.home_attachments.is_empty(),
            "home_attachments should be drained into the workflow session"
        );
        assert!(
            ax.app.workflow_cards.attached().contains(&ref_path),
            "workflow_cards.attach must record the attached file"
        );
        assert!(
            ax.app.assistant.files.contains(&ref_path),
            "composer attachment chips must retain the attached file"
        );
        assert_eq!(
            ax.app.workflow_cards.offers(),
            offers_before + 1,
            "build-board card must be offered cleanly when references are attached"
        );
        let (grant, _) = ax
            .app
            .chat_grant()
            .map_err(|e| format!("chat_grant: {e}"))?;
        let expected_file = std::fs::canonicalize(&ref_path).unwrap_or_else(|_| ref_path.clone());
        assert!(
            grant.folders.iter().any(|f| {
                std::fs::canonicalize(f).unwrap_or_else(|_| f.clone()) == expected_file
            }),
            "chat_grant must include the attached reference file: {:?}",
            grant.folders
        );
        Ok(())
    }
}
