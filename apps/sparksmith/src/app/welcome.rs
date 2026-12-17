//! Home start screen (`WorkspaceStage::Home`) with live anonymous featured
//! examples from Sparksmith Hub (`GET /v1/projects?featured=true&sort=featured`).
//!
//! Rendered directly as the full workspace surface when Sparksmith starts
//! interactively without a CLI file argument or pending `sparksmith://` deep
//! link. Provides a calm centered hero composer (shared `Guided | Full auto`
//! control with tooltips, active AI mode label, starter chips), a two-column
//! `START` / `RECENT` grid with inline crash-recovery rows and async cached
//! project thumbnails, and curated **FEATURED EXAMPLES** cards fetched
//! anonymously from Hub.
use crate::app::project_thumbnails::{self, ProjectThumbnails};
use crate::assistant::AssistantMode;
use crate::file_ui::RecoverySummary;
use crate::recent_projects::{self, RecentItem};
use egui::{CornerRadius, Rect, RichText, Sense, Stroke, Ui, pos2, vec2};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::file_view::RecentRow;
use sparksmith_ui::ui_kit::{self, Button, Container, type_face};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

const LOGO_PNG: &[u8] = include_bytes!("../../assets/sparksmith-icon.png");
const LOGO_SIZE: f32 = 28.0;
const LOGO_TEXTURE_ID: &str = "sparksmith-welcome-logo";
const PROMPT_DATA_ID: &str = "sparksmith-welcome-prompt-text";
const PROMPT_EDIT_ID: &str = "sparksmith-welcome-prompt-edit";
const PROMPT_FOCUS_ID: &str = "sparksmith-welcome-prompt-focus";
const CONFIRM_DISCARD_RECOVERY_ID: &str = "sparksmith-home-confirm-discard-recovery";
const CONFIRM_DISCARD_OLDER_ID: &str = "sparksmith-home-confirm-discard-older";

/// Focusable egui ID of the Home hero composer text field.
#[cfg(test)]
pub(super) fn composer_id() -> egui::Id {
    egui::Id::unique(PROMPT_EDIT_ID)
}

/// Request focus for the Home hero composer after pointer-click handling finishes.
pub(super) fn request_composer_focus(ctx: &egui::Context) {
    ctx.data_mut(|d| d.insert_temp(egui::Id::unique(PROMPT_FOCUS_ID), true));
    ctx.request_repaint();
}
const SHOW_ALL_RECENT_ID: &str = "sparksmith-home-show-all-recent";
/// Default number of recent project cards shown before "Show all".
const DEFAULT_RECENT_CARDS: usize = 2;
/// Maximum number of recent project cards shown when expanded.
const EXPANDED_RECENT_CARDS: usize = 6;

/// Starter prompt chips shown beneath the hero composer.
const STARTER_PROMPTS: [(&str, &str); 3] = [
    (
        "ESP32-S3 USB-C sensor node",
        "Design a 4-layer ESP32-S3 USB-C sensor node with 3.3V buck regulator, ESD protection on USB_D+/D-, I2C BME280 header, and mounting holes.",
    ),
    (
        "USB-C PD 20 V supply",
        "Design a compact 2-layer USB-C PD 20V/3A sink power supply with buck-boost regulation, TVS protection, current sense, and terminal block output.",
    ),
    (
        "RP2040 motor driver",
        "Design a 4-layer RP2040 dual H-bridge DC motor controller with USB-C, 5V/3.3V buck, encoder headers, and flyback protection.",
    ),
];

fn decoded_logo() -> Option<&'static egui::ColorImage> {
    static LOGO: OnceLock<Option<egui::ColorImage>> = OnceLock::new();
    LOGO.get_or_init(|| {
        let rgba = image::load_from_memory_with_format(LOGO_PNG, image::ImageFormat::Png)
            .ok()?
            .to_rgba8();
        let (width, height) = rgba.dimensions();
        Some(egui::ColorImage::from_rgba_unmultiplied(
            [width as usize, height as usize],
            rgba.as_raw(),
        ))
    })
    .as_ref()
}

fn logo_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let id = egui::Id::unique(LOGO_TEXTURE_ID);
    if let Some(handle) = ctx.data(|d| d.get_temp::<egui::TextureHandle>(id)) {
        return Some(handle);
    }
    let image = decoded_logo()?.clone();
    let handle = ctx.load_texture(LOGO_TEXTURE_ID, image, egui::TextureOptions::LINEAR);
    ctx.data_mut(|d| d.insert_temp(id, handle.clone()));
    Some(handle)
}

/// One curated public featured example card shown on Home (fetched anonymously
/// from Hub via `GET /v1/projects?featured=true&sort=featured`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FeaturedExampleCard {
    pub title: String,
    pub description: String,
    pub layers: Option<u8>,
    pub part_count: Option<u32>,
    /// Key into `ProjectSyncWindow::preview_textures` (`"{publisher}/{project}"`).
    pub thumbnail_key: String,
}

/// Data rendered on the Home surface (all read from cached app state — zero OS
/// keyring probes or synchronous disk IO during paint).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct HomeState {
    /// Whether the user is currently signed in to Sparksmith Hub.
    pub signed_in: bool,
    /// Whether an AI account or provider/model is currently configured.
    pub ai_ready: bool,
    /// Active AI mode or provider label shown quietly beside `Start building →`
    /// (e.g. `"EU Hybrid"`, `"EU Sovereign"`, `"Frontier"`, `"Anthropic"`, or
    /// `"Set up AI…"`). Never hardcoded to a model ID.
    pub ai_mode_label: String,
    /// Recent projects, newest first.
    pub recent: Vec<RecentItem>,
    /// Unsaved crash-recovery snapshots displayed as the first highlighted row(s)
    /// of `RECENT`.
    pub recoveries: Vec<RecoverySummary>,
    /// Additional older recovery snapshots past the listing cap.
    pub older_recovery_count: usize,
    /// True while a file/recovery operation is currently running.
    pub file_busy: bool,
    /// Curated featured public examples fetched anonymously from Hub.
    pub featured_examples: Vec<FeaturedExampleCard>,
    /// True while the anonymous featured examples request is in flight.
    pub featured_loading: bool,
    /// Non-blocking offline/error note if featured examples could not be loaded.
    pub featured_error: Option<String>,
}

/// What the user chose on the Home screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Choice {
    /// Start `build-board` with an optional pre-filled board description.
    BuildBoardWithAi { prompt: String },
    /// Attach a reference file / datasheet and open the assistant workflow.
    AttachReference { prompt: String },
    /// Enter `WorkspaceStage::Project` with a fresh blank board.
    BlankBoard,
    /// Open one of the curated featured public examples by index as an untitled copy.
    OpenFeaturedExample(usize),
    /// Retry fetching featured public examples from Hub.
    RetryFeaturedExamples,
    /// Open the 5-step onboarding guide in Schematic workspace.
    FirstBoardGuide,
    /// Open a local project file via the file picker.
    OpenProject,
    /// Open a recent project by path.
    OpenRecent(PathBuf),
    /// Restore a pending crash-recovery session from the inline `RECENT` row.
    RestoreRecovery(usize),
    /// Discard a pending crash-recovery session from the inline `RECENT` row.
    DiscardRecovery(usize),
    /// Discard older crash-recovery sessions beyond the listing cap.
    DiscardOlderRecoveries,
    /// Browse Sparksmith Hub projects (or open sign-in if signed out).
    BrowseHub,
    /// Open Settings › AI to configure or change the AI mode/provider.
    ConnectAi,
    /// Toggle `Guided | Full auto` on the shared composer.
    SetMode(AssistantMode),
}

/// Render the full-area Home start screen inside `ui`.
pub(super) fn show(
    ui: &mut Ui,
    state: &HomeState,
    mode: AssistantMode,
    thumbnails: &mut ProjectThumbnails,
    hub_previews: &BTreeMap<String, egui::TextureHandle>,
) -> Option<Choice> {
    let ctx = ui.ctx().clone();
    let t = Tokens::get();
    let avail = ui.available_size();
    if avail.x < 240.0 || avail.y < 180.0 {
        return None;
    }

    let prompt_data_id = egui::Id::unique(PROMPT_DATA_ID);
    let mut prompt_text: String = ctx
        .data(|d| d.get_temp::<String>(prompt_data_id))
        .unwrap_or_default();
    let show_all_id = egui::Id::unique(SHOW_ALL_RECENT_ID);
    let mut show_all_recent = ctx
        .data(|d| d.get_temp::<bool>(show_all_id))
        .unwrap_or(false);

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));

    let mut choice = None;
    let content_w = (avail.x - 2.0 * t.space_24).clamp(240.0, 860.0);
    let top_pad = ((avail.y - 560.0) * 0.28).clamp(t.space_16, 72.0);
    let side_pad = ((avail.x - content_w) * 0.5).max(t.space_12);

    egui::ScrollArea::vertical()
        .id_salt("home-start-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.add_space(top_pad);
            ui.horizontal(|ui| {
                ui.add_space(side_pad);
                ui.vertical(|ui| {
                    ui.set_width(content_w);
                    ui.set_max_width(content_w);

                    // 1. Hero heading: subtle Sparksmith emblem + "What are you building?"
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = t.space_10;
                        if let Some(texture) = logo_texture(&ctx) {
                            ui.add(
                                egui::Image::new((texture.id(), vec2(LOGO_SIZE, LOGO_SIZE)))
                                    .alt_text("Sparksmith logo"),
                            );
                        }
                        ui.add(
                            egui::Label::new(
                                RichText::new("What are you building?")
                                    .font(type_face::semibold((t.font_title * 1.45).round()))
                                    .color(t.text),
                            )
                            .truncate(),
                        );
                    });

                    ui.add_space(t.space_16);

                    // 2. Shared multi-line composer card
                    render_composer(
                        ui,
                        content_w,
                        &mut prompt_text,
                        mode,
                        state.ai_ready,
                        &state.ai_mode_label,
                        &mut choice,
                    );

                    ui.add_space(t.space_12);

                    // 3. Quick starter prompt chips ("Try  [ESP32-S3...] [USB-C PD...] [RP2040...]")
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(t.space_8, t.space_6);
                        let try_font = egui::FontId::proportional(t.font_small);
                        let try_galley =
                            ui.painter()
                                .layout_no_wrap("Try".to_owned(), try_font, t.text_dim);
                        let (try_rect, _) = ui.allocate_exact_size(
                            vec2(try_galley.size().x, t.control_height),
                            Sense::hover(),
                        );
                        ui.painter().galley(
                            pos2(
                                try_rect.left(),
                                try_rect.center().y - try_galley.size().y * 0.5,
                            ),
                            try_galley,
                            t.text_dim,
                        );
                        for (chip_label, full_prompt) in STARTER_PROMPTS {
                            if starter_chip(ui, chip_label).clicked() {
                                prompt_text = full_prompt.to_owned();
                                request_composer_focus(&ctx);
                            }
                        }
                    });

                    ui.add_space(t.space_24 + t.space_4);

                    // 4. Two-column lower section: START (left) + RECENT (right)
                    let has_recent = state.recent.iter().any(|item| item.available);
                    let gap = t.space_24;
                    let two_col = content_w >= 640.0;
                    if two_col {
                        let start_w = 248.0_f32.min(content_w * 0.34);
                        let recent_w = (content_w - start_w - gap).max(260.0);
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            ui.vertical(|ui| {
                                ui.set_width(start_w);
                                ui.set_max_width(start_w);
                                render_start_column(ui, has_recent, &mut choice);
                            });
                            ui.vertical(|ui| {
                                ui.set_width(recent_w);
                                ui.set_max_width(recent_w);
                                render_recent_column(
                                    ui,
                                    recent_w,
                                    state,
                                    now_ms,
                                    &mut show_all_recent,
                                    thumbnails,
                                    &mut choice,
                                );
                            });
                        });
                    } else {
                        render_start_column(ui, has_recent, &mut choice);
                        ui.add_space(t.space_16);
                        render_recent_column(
                            ui,
                            content_w,
                            state,
                            now_ms,
                            &mut show_all_recent,
                            thumbnails,
                            &mut choice,
                        );
                    }

                    ui.add_space(t.space_24);

                    // 5. Live anonymous Featured Examples fetched from Sparksmith Hub.
                    render_featured_examples_section(
                        ui,
                        content_w,
                        state,
                        hub_previews,
                        &mut choice,
                    );

                    ui.add_space(t.space_24);
                });
            });
        });

    ctx.data_mut(|d| d.insert_temp(show_all_id, show_all_recent));
    if matches!(
        choice,
        Some(Choice::BuildBoardWithAi { .. } | Choice::AttachReference { .. })
    ) {
        ctx.data_mut(|d| d.remove_temp::<String>(prompt_data_id));
    } else {
        ctx.data_mut(|d| d.insert_temp(prompt_data_id, prompt_text));
    }

    choice
}

fn render_composer(
    ui: &mut Ui,
    width: f32,
    prompt_text: &mut String,
    mode: AssistantMode,
    ai_ready: bool,
    ai_mode_label: &str,
    choice: &mut Option<Choice>,
) {
    let t = Tokens::get();
    let frame = egui::Frame::NONE
        .fill(t.panel)
        .stroke(Stroke::new(1.0, t.border))
        .corner_radius(t.radius_lg)
        .inner_margin(egui::Margin::symmetric(t.space_14 as i8, t.space_12 as i8));

    Container::show_backing(ui, frame, |ui| {
        let inner_w = (width - 2.0 * t.space_14 - 2.0).max(180.0);
        ui.set_width(inner_w);
        ui.set_max_width(inner_w);
        ui.spacing_mut().item_spacing.y = t.space_10;

        let edit_id = egui::Id::unique(PROMPT_EDIT_ID);
        let submit_hotkey = ui.input(|i| {
            i.events.iter().any(|ev| {
                matches!(
                    ev,
                    egui::Event::Key {
                        key: egui::Key::Enter,
                        pressed: true,
                        modifiers,
                        ..
                    } if !modifiers.shift && (!modifiers.any() || modifiers.command || modifiers.ctrl)
                )
            })
        });
        let had_focus = ui.memory(|m| m.has_focus(edit_id));

        let edit = egui::TextEdit::multiline(prompt_text)
            .id(edit_id)
            .frame(egui::Frame::NONE)
            .desired_rows(3)
            .desired_width(inner_w)
            .hint_text("Describe the board: function, connectors, power, layers, size…")
            .char_limit(4000);
        let resp = ui.add(edit);
        if ui
            .ctx()
            .data_mut(|d| d.remove_temp::<bool>(egui::Id::unique(PROMPT_FOCUS_ID)))
            .unwrap_or(false)
        {
            resp.request_focus();
        }

        if had_focus && submit_hotkey && !prompt_text.trim().is_empty() {
            *choice = Some(if ai_ready {
                Choice::BuildBoardWithAi {
                    prompt: prompt_text.trim().to_owned(),
                }
            } else {
                Choice::ConnectAi
            });
        }

        // Bottom control bar inside the composer card.
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = t.space_8;

            // Attach reference file button.
            if attach_icon_button(ui).clicked() {
                *choice = Some(Choice::AttachReference {
                    prompt: prompt_text.trim().to_owned(),
                });
            }

            // Shared single-border Guided | Full auto segmented pill (P2-4).
            let mut guided = mode == AssistantMode::Guided;
            if crate::assistant::mode_pill(
                ui,
                &mut guided,
                "Guided (default): stops for your review after each engineering stage",
                "Full auto: runs all stages end-to-end without pausing for review",
            ) {
                *choice = Some(Choice::SetMode(if guided {
                    AssistantMode::Guided
                } else {
                    AssistantMode::FullAuto
                }));
            }

            let mode_hint = if guided {
                "Stops for your review after each stage"
            } else {
                "Runs all stages without pausing for review"
            };
            if inner_w >= 580.0 {
                ui.add(
                    egui::Label::new(
                        RichText::new(mode_hint)
                            .size(t.font_small)
                            .color(t.text_dim),
                    )
                    .selectable(false)
                    .truncate(),
                );
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = t.space_8;
                if ai_ready {
                    if ui_kit::button(ui, "Start building →", Button::Primary)
                        .on_hover_text(
                            "Open the 6-stage AI board workflow: requirements, schematic, floorplan, placement, SparkRoute, and fab",
                        )
                        .clicked()
                    {
                        *choice = Some(Choice::BuildBoardWithAi {
                            prompt: prompt_text.trim().to_owned(),
                        });
                    }

                    if !ai_mode_label.is_empty() {
                        let mode_link = quiet_link_button(ui, ai_mode_label)
                            .on_hover_text("Change AI mode or provider in Settings › AI");
                        if mode_link.clicked() {
                            *choice = Some(Choice::ConnectAi);
                        }
                    }
                } else {
                    if ui_kit::button(ui, "Start offline", Button::Primary)
                        .on_hover_text(
                            "Start locally in Schematic with the First board in 5 steps guide — no account or AI needed",
                        )
                        .clicked()
                    {
                        *choice = Some(Choice::FirstBoardGuide);
                    }
                    if ui_kit::button(ui, "Set up AI…", Button::Normal)
                        .on_hover_text(
                            "Connect a Sparksmith account or your own API key in Settings › AI (keeps your typed brief)",
                        )
                        .clicked()
                    {
                        *choice = Some(Choice::ConnectAi);
                    }
                }
            });
        });
    });
}

fn render_start_column(ui: &mut Ui, has_recent: bool, choice: &mut Option<Choice>) {
    let t = Tokens::get();
    let header_h = (t.font_small + t.space_8).max(20.0);
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), header_h),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            section_caption(ui, "START");
        },
    );
    ui.add_space(t.space_8);
    ui.spacing_mut().item_spacing.y = t.space_4;

    let new_key = if cfg!(target_os = "macos") {
        "⌘N"
    } else {
        "Ctrl+N"
    };
    let open_key = if cfg!(target_os = "macos") {
        "⌘O"
    } else {
        "Ctrl+O"
    };

    if start_action_row(ui, "add", "Blank board", Some(new_key), true).clicked() {
        *choice = Some(Choice::BlankBoard);
    }
    if start_action_row(ui, "open", "Open project…", Some(open_key), true).clicked() {
        *choice = Some(Choice::OpenProject);
    }
    if start_action_row(ui, "library", "Browse Hub…", None, true).clicked() {
        *choice = Some(Choice::BrowseHub);
    }
    if has_recent && start_action_row(ui, "help", "First board in 5 steps", None, true).clicked() {
        *choice = Some(Choice::FirstBoardGuide);
    }
}

fn render_recent_column(
    ui: &mut Ui,
    width: f32,
    state: &HomeState,
    now_ms: u64,
    show_all: &mut bool,
    thumbnails: &mut ProjectThumbnails,
    choice: &mut Option<Choice>,
) {
    let t = Tokens::get();
    let available: Vec<&RecentItem> = state.recent.iter().filter(|item| item.available).collect();
    let has_more = available.len() > DEFAULT_RECENT_CARDS;

    let header_h = (t.font_small + t.space_8).max(20.0);
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), header_h),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            section_caption(ui, "RECENT");
            if has_more {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = if *show_all { "Show fewer" } else { "Show all" };
                    if quiet_accent_link(ui, label).clicked() {
                        *show_all = !*show_all;
                    }
                });
            }
        },
    );
    ui.add_space(t.space_8);

    // 1. Highlighted Crash Recovery row(s) FIRST when unsaved recovery snapshots exist.
    // Show ALL recovery sessions (never silently capping at 3) with two-step discard confirmation.
    if !state.recoveries.is_empty() {
        let confirm_id = egui::Id::unique(CONFIRM_DISCARD_RECOVERY_ID);
        let mut confirming_idx: Option<usize> = ui
            .ctx()
            .data(|d| d.get_temp::<Option<usize>>(confirm_id))
            .flatten();
        if confirming_idx.is_some_and(|idx| !state.recoveries.iter().any(|r| r.index == idx)) {
            confirming_idx = None;
        }
        for recovery in &state.recoveries {
            render_recovery_row(
                ui,
                width,
                recovery,
                state.file_busy,
                &mut confirming_idx,
                choice,
            );
            ui.add_space(t.space_8);
        }
        ui.ctx()
            .data_mut(|d| d.insert_temp(confirm_id, confirming_idx));

        if state.older_recovery_count > 0 {
            let older_confirm_id = egui::Id::unique(CONFIRM_DISCARD_OLDER_ID);
            let mut confirming_older = ui
                .ctx()
                .data(|d| d.get_temp::<bool>(older_confirm_id))
                .unwrap_or(false);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = t.space_6;
                if !state.file_busy {
                    if confirming_older {
                        if ui_kit::button(ui, "Cancel", Button::Small).clicked() {
                            confirming_older = false;
                        }
                        if ui_kit::button(ui, "Confirm discard older", Button::DangerOutlined)
                            .clicked()
                        {
                            confirming_older = false;
                            *choice = Some(Choice::DiscardOlderRecoveries);
                        }
                    } else if quiet_link_button(ui, "Discard older").clicked() {
                        confirming_older = true;
                    }
                }
                let left_w = ui.available_width().max(0.0);
                ui.allocate_ui_with_layout(
                    vec2(left_w, t.control_height),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        let n = state.older_recovery_count;
                        let noun = if n == 1 { "session" } else { "sessions" };
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("{n} older unsaved {noun} not listed"))
                                    .size(t.font_small)
                                    .color(t.text_dim),
                            )
                            .truncate(),
                        );
                    },
                );
            });
            ui.ctx()
                .data_mut(|d| d.insert_temp(older_confirm_id, confirming_older));
            ui.add_space(t.space_8);
        }
    }

    // 2. When no recent projects exist, reuse the empty Recent space for the
    //    guided "First board in 5 steps" card (avoiding a duplicate "Open project…").
    //    Otherwise show recent project cards + "Open another project…".
    let limit = if *show_all {
        EXPANDED_RECENT_CARDS
    } else {
        DEFAULT_RECENT_CARDS
    };
    let visible: Vec<&RecentItem> = available.into_iter().take(limit).collect();
    if visible.is_empty() {
        if first_board_guide_card(ui, width).clicked() {
            *choice = Some(Choice::FirstBoardGuide);
        }
        return;
    }

    let gap = t.space_12;
    let cols = if width >= 460.0 {
        3usize.min(visible.len() + 1).max(2)
    } else if width >= 300.0 {
        2usize
    } else {
        1usize
    };
    let card_w = ((width - gap * (cols.saturating_sub(1) as f32)) / cols as f32)
        .floor()
        .max(140.0);

    let total_cards = visible.len() + 1; // +1 for "Open another project…"
    let mut index = 0usize;
    while index < total_cards {
        let row_end = (index + cols).min(total_cards);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for slot in index..row_end {
                if let Some(item) = visible.get(slot) {
                    let age = recent_projects::relative_age(item.modified_unix_ms, now_ms);
                    let thumb = thumbnails.texture_for(ui.ctx(), &item.path, item.mtime_ns);
                    if recent_project_card(ui, card_w, item, &age, thumb, slot).clicked() {
                        *choice = Some(Choice::OpenRecent(item.path.clone()));
                    }
                } else if open_another_project_card(ui, card_w, true).clicked() {
                    *choice = Some(Choice::OpenProject);
                }
            }
        });
        index = row_end;
        if index < total_cards {
            ui.add_space(gap);
        }
    }
}

fn render_recovery_row(
    ui: &mut Ui,
    width: f32,
    recovery: &RecoverySummary,
    busy: bool,
    confirming_idx: &mut Option<usize>,
    choice: &mut Option<Choice>,
) {
    let t = Tokens::get();
    let frame = egui::Frame::NONE
        .fill(t.panel_header)
        .stroke(Stroke::new(1.0, t.warning))
        .corner_radius(t.radius_md)
        .inner_margin(egui::Margin::symmetric(t.space_12 as i8, t.space_10 as i8));

    let label_tag = if recovery.project_name.is_empty()
        || recovery.project_name.eq_ignore_ascii_case("Untitled")
    {
        format!("session {}", recovery.index + 1)
    } else {
        recovery.project_name.clone()
    };

    ui.push_id(("home-recovery-row", recovery.index), |ui| {
        Container::show_backing(ui, frame, |ui| {
            let inner_w = (width - 2.0 * t.space_12 - 2.0).max(160.0);
            ui.set_width(inner_w);
            ui.set_max_width(inner_w);

            let is_confirming = *confirming_idx == Some(recovery.index);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = t.space_6;
                ui.add_enabled_ui(!busy, |ui| {
                    if is_confirming {
                        let cancel_btn = ui_kit::button(ui, "Cancel", Button::Small);
                        if cancel_btn.clicked() {
                            *confirming_idx = None;
                        }
                        let confirm_btn =
                            ui_kit::button(ui, "Confirm discard", Button::DangerOutlined);
                        confirm_btn.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::Role::Button,
                                true,
                                format!("Confirm discard {label_tag}"),
                            )
                        });
                        if confirm_btn.clicked() {
                            *confirming_idx = None;
                            *choice = Some(Choice::DiscardRecovery(recovery.index));
                        }
                    } else {
                        let discard_btn = ui_kit::button(ui, "Discard", Button::Small);
                        discard_btn.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::Role::Button,
                                true,
                                format!("Discard {label_tag}"),
                            )
                        });
                        if discard_btn.clicked() {
                            *confirming_idx = Some(recovery.index);
                        }
                        let can_restore = recovery.error.is_none();
                        ui.add_enabled_ui(can_restore, |ui| {
                            let restore_btn = ui_kit::button(ui, "Restore", Button::Primary);
                            restore_btn.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::Role::Button,
                                    can_restore,
                                    format!("Restore {label_tag}"),
                                )
                            });
                            if restore_btn.clicked() {
                                *confirming_idx = None;
                                *choice = Some(Choice::RestoreRecovery(recovery.index));
                            }
                        });
                    }
                });

                let left_w = ui.available_width().max(0.0);
                ui.allocate_ui_with_layout(
                    vec2(left_w, 0.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_max_width(left_w);
                        ui.spacing_mut().item_spacing.x = t.space_8;
                        let (icon_rect, _) =
                            ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                        crate::kit::severity_glyph(
                            ui.painter(),
                            icon_rect.center(),
                            15.0,
                            crate::kit::severity::Level::Warning,
                        );

                        let title = if recovery.project_name.is_empty()
                            || recovery.project_name.eq_ignore_ascii_case("Untitled")
                        {
                            "Unsaved session".to_owned()
                        } else {
                            format!("Unsaved session · {}", recovery.project_name)
                        };
                        let mut detail_parts = vec![recovery.age.clone()];
                        if !recovery.saved_timestamp.is_empty() {
                            detail_parts.push(recovery.saved_timestamp.clone());
                        }
                        if recovery.error.is_some() {
                            detail_parts.push("Unreadable snapshot".to_owned());
                        } else {
                            detail_parts.push(if recovery.instances == 1 {
                                "1 instance".to_owned()
                            } else {
                                format!("{} instances", recovery.instances)
                            });
                        }
                        if let Some(orig) = &recovery.original_path {
                            detail_parts.push(orig.display().to_string());
                        }
                        let detail = detail_parts.join(" · ");

                        let text_w = (left_w - 16.0 - t.space_8).max(0.0);
                        ui.vertical(|ui| {
                            ui.set_max_width(text_w);
                            ui.spacing_mut().item_spacing.y = t.space_2;
                            ui.add(
                                egui::Label::new(
                                    RichText::new(title)
                                        .font(type_face::semibold(t.font_label))
                                        .color(t.text),
                                )
                                .truncate(),
                            );
                            let detail_lbl = ui.add(
                                egui::Label::new(
                                    RichText::new(&detail).size(t.font_small).color(t.text_dim),
                                )
                                .truncate(),
                            );
                            if let Some(err) = &recovery.error {
                                detail_lbl.on_hover_text(err);
                            } else {
                                detail_lbl.on_hover_text(&detail);
                            }
                        });
                    },
                );
            });
        });
    });
}

fn render_featured_examples_section(
    ui: &mut Ui,
    width: f32,
    state: &HomeState,
    hub_previews: &BTreeMap<String, egui::TextureHandle>,
    choice: &mut Option<Choice>,
) {
    let t = Tokens::get();
    let header_h = (t.font_small + t.space_8).max(20.0);
    ui.allocate_ui_with_layout(
        vec2(width, header_h),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            section_caption(ui, "FEATURED EXAMPLES");
            if state.featured_loading {
                ui.add_space(t.space_8);
                ui.add(
                    egui::Label::new(
                        RichText::new("Loading from Sparksmith Hub…")
                            .size(t.font_small)
                            .color(t.text_dim),
                    )
                    .selectable(false),
                );
            } else if state.featured_error.is_some() || state.featured_examples.is_empty() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if quiet_accent_link(ui, "Retry").clicked() {
                        *choice = Some(Choice::RetryFeaturedExamples);
                    }
                });
            }
        },
    );
    ui.add_space(t.space_8);

    if state.featured_examples.is_empty() {
        let hint = if state.featured_loading {
            "Fetching curated starter boards from Sparksmith Hub…"
        } else if state.featured_error.is_some() {
            "Sparksmith Hub is currently unreachable — you can still create blank boards or open local projects offline."
        } else {
            "No featured examples are published on this Hub yet. Local projects and blank boards remain available offline."
        };
        ui.add(egui::Label::new(RichText::new(hint).size(t.font_small).color(t.text_dim)).wrap());
        return;
    }

    let gap = t.space_12;
    let cols = if width >= 660.0 {
        3usize.min(state.featured_examples.len()).max(1)
    } else if width >= 400.0 {
        2usize.min(state.featured_examples.len()).max(1)
    } else {
        1usize
    };
    let card_w = ((width - gap * (cols.saturating_sub(1) as f32)) / cols as f32)
        .floor()
        .max(160.0);

    let mut index = 0usize;
    while index < state.featured_examples.len() {
        let row_end = (index + cols).min(state.featured_examples.len());
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for slot in index..row_end {
                let card = &state.featured_examples[slot];
                let thumb = hub_previews
                    .get(&card.thumbnail_key)
                    .map(|tex| (tex.id(), tex.size_vec2()));
                if featured_example_card(ui, card_w, card, thumb, slot).clicked() {
                    *choice = Some(Choice::OpenFeaturedExample(slot));
                }
            }
        });
        index = row_end;
        if index < state.featured_examples.len() {
            ui.add_space(gap);
        }
    }
}

/// Compute cover-crop UV coordinates so a texture of `tex_size` fills
/// `target_size` cleanly without stretching or black letterbox pillars.
fn cover_uv(tex_size: egui::Vec2, target_size: egui::Vec2) -> Rect {
    if tex_size.x <= 0.0 || tex_size.y <= 0.0 || target_size.x <= 0.0 || target_size.y <= 0.0 {
        return Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    }
    let tex_aspect = tex_size.x / tex_size.y;
    let target_aspect = target_size.x / target_size.y;
    if tex_aspect > target_aspect {
        let keep_w = (target_aspect / tex_aspect).clamp(0.0, 1.0);
        let pad = (1.0 - keep_w) * 0.5;
        Rect::from_min_max(pos2(pad, 0.0), pos2(1.0 - pad, 1.0))
    } else {
        let keep_h = (tex_aspect / target_aspect).clamp(0.0, 1.0);
        let pad = (1.0 - keep_h) * 0.5;
        Rect::from_min_max(pos2(0.0, pad), pos2(1.0, 1.0 - pad))
    }
}

fn featured_example_card(
    ui: &mut Ui,
    width: f32,
    card: &FeaturedExampleCard,
    thumbnail: Option<(egui::TextureId, egui::Vec2)>,
    seed: usize,
) -> egui::Response {
    let t = Tokens::get();
    let pad_x = t.space_12;
    let pad_y = t.space_10;
    let title_font = type_face::semibold(t.font_label);
    let sub_font = egui::FontId::proportional(t.font_small);
    let badge = match (card.layers, card.part_count) {
        (Some(l), Some(p)) => Some(format!("{l}L · {p} parts")),
        (Some(l), None) => Some(format!("{l}L")),
        (None, Some(p)) => Some(format!("{p} parts")),
        (None, None) => None,
    };
    let subtitle = if !card.description.trim().is_empty() {
        card.description.trim().to_owned()
    } else {
        badge.clone().unwrap_or_default()
    };

    // P2-2: Landscape hero card when wide (e.g. single featured example),
    // placing a crisp aspect-preserving thumbnail beside title/metadata
    // instead of stretching into a letterboxed black strip.
    if width >= 440.0 {
        let hero_h = 108.0_f32;
        let thumb_w = (width * 0.34).clamp(176.0, 240.0);
        let (rect, response) = ui.allocate_exact_size(vec2(width, hero_h), Sense::click());
        let hovered = response.hovered();
        let border = if hovered || response.has_focus() {
            t.form_primary
        } else {
            t.file_border
        };
        let fill = if hovered {
            t.panel_header
        } else {
            t.file_surface
        };
        ui.painter().rect(
            rect,
            t.radius_md,
            fill,
            Stroke::new(1.0, border),
            egui::StrokeKind::Inside,
        );

        let thumb_rect = Rect::from_min_size(rect.min, vec2(thumb_w, hero_h));
        let left_corners = CornerRadius {
            nw: t.radius_md,
            ne: 0,
            sw: t.radius_md,
            se: 0,
        };
        if let Some((tex_id, tex_size)) = thumbnail {
            let inner = thumb_rect.shrink(1.0);
            let uv = cover_uv(tex_size, inner.size());
            ui.painter().image(tex_id, inner, uv, egui::Color32::WHITE);
        } else {
            project_thumbnails::paint_pcb_placeholder(
                ui.painter(),
                thumb_rect,
                left_corners,
                seed.wrapping_add(17),
            );
        }
        ui.painter().line_segment(
            [
                pos2(thumb_rect.right(), rect.top() + 1.0),
                pos2(thumb_rect.right(), rect.bottom() - 1.0),
            ],
            Stroke::new(1.0, t.border),
        );

        let text_left = thumb_rect.right() + pad_x;
        let text_w = (rect.right() - text_left - pad_x).max(1.0);
        let mut y = rect.top() + pad_y;
        let title_galley =
            crate::kit::text::one_line(ui, &card.title, title_font, t.form_ink, text_w);
        let title_h = title_galley.size().y;
        ui.painter()
            .galley(pos2(text_left, y), title_galley, t.form_ink);
        y += title_h;

        if let Some(badge_text) = &badge
            && !card.description.trim().is_empty()
        {
            y += t.space_4;
            let badge_galley =
                crate::kit::text::one_line(ui, badge_text, sub_font.clone(), t.accent, text_w);
            let h = badge_galley.size().y;
            ui.painter()
                .galley(pos2(text_left, y), badge_galley, t.accent);
            y += h;
        }
        if !subtitle.is_empty() {
            y += t.space_4;
            let sub_galley = ui
                .painter()
                .layout(subtitle.clone(), sub_font, t.form_dim, text_w);
            let clip = Rect::from_min_max(
                pos2(text_left, y),
                pos2(rect.right() - pad_x, rect.bottom() - pad_y),
            );
            ui.painter()
                .with_clip_rect(clip)
                .galley(pos2(text_left, y), sub_galley, t.form_dim);
        }

        let accessible = card.title.clone();
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &accessible));
        if hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let tip = match &badge {
            Some(b) if !card.description.trim().is_empty() => {
                format!("{} ({b})\n{}", card.title, card.description.trim())
            }
            Some(b) => format!("{} ({b})", card.title),
            None => card.title.clone(),
        };
        return response.on_hover_text(tip);
    }

    let thumb_h = t.file_sample_image_height;
    let pad_x = t.space_10;
    let pad_y = t.space_8;
    let title_h = ui
        .painter()
        .layout_no_wrap(card.title.clone(), title_font.clone(), t.form_ink)
        .size()
        .y;
    let badge_h = if badge.is_some() && !card.description.trim().is_empty() {
        ui.painter()
            .layout_no_wrap("4L · 42 parts".to_owned(), sub_font.clone(), t.text_dim)
            .size()
            .y
            + t.space_2
    } else {
        0.0
    };
    let sub_h = if subtitle.is_empty() {
        0.0
    } else {
        ui.painter()
            .layout_no_wrap(subtitle.clone(), sub_font.clone(), t.form_dim)
            .size()
            .y
            + t.space_2
    };
    let total_h = thumb_h + 2.0 * pad_y + title_h + badge_h + sub_h;
    let (rect, response) = ui.allocate_exact_size(vec2(width, total_h), Sense::click());
    let hovered = response.hovered();
    let border = if hovered || response.has_focus() {
        t.form_primary
    } else {
        t.file_border
    };
    let fill = if hovered {
        t.panel_header
    } else {
        t.file_surface
    };
    ui.painter().rect(
        rect,
        t.radius_md,
        fill,
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );

    let thumb_rect = Rect::from_min_size(rect.min, vec2(width, thumb_h));
    let top_corners = CornerRadius {
        nw: t.radius_md,
        ne: t.radius_md,
        sw: 0,
        se: 0,
    };
    if let Some((tex_id, tex_size)) = thumbnail {
        let inner = thumb_rect.shrink(1.0);
        let uv = cover_uv(tex_size, inner.size());
        ui.painter().image(tex_id, inner, uv, egui::Color32::WHITE);
    } else {
        project_thumbnails::paint_pcb_placeholder(
            ui.painter(),
            thumb_rect,
            top_corners,
            seed.wrapping_add(17),
        );
    }
    ui.painter().line_segment(
        [
            pos2(rect.left() + 1.0, thumb_rect.bottom()),
            pos2(rect.right() - 1.0, thumb_rect.bottom()),
        ],
        Stroke::new(1.0, t.border),
    );

    let text_left = rect.left() + pad_x;
    let text_w = (width - 2.0 * pad_x).max(1.0);
    let mut y = thumb_rect.bottom() + pad_y;
    let title_galley = crate::kit::text::one_line(ui, &card.title, title_font, t.form_ink, text_w);
    ui.painter()
        .galley(pos2(text_left, y), title_galley, t.form_ink);
    y += title_h;

    if let Some(badge_text) = &badge
        && !card.description.trim().is_empty()
    {
        y += t.space_2;
        let badge_galley =
            crate::kit::text::one_line(ui, badge_text, sub_font.clone(), t.accent, text_w);
        let h = badge_galley.size().y;
        ui.painter()
            .galley(pos2(text_left, y), badge_galley, t.accent);
        y += h;
    }
    if !subtitle.is_empty() {
        y += t.space_2;
        let sub_galley = crate::kit::text::one_line(ui, &subtitle, sub_font, t.form_dim, text_w);
        ui.painter()
            .galley(pos2(text_left, y), sub_galley, t.form_dim);
    }

    let accessible = card.title.clone();
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &accessible));
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let tip = match &badge {
        Some(b) if !card.description.trim().is_empty() => {
            format!("{} ({b})\n{}", card.title, card.description.trim())
        }
        Some(b) => format!("{} ({b})", card.title),
        None => card.title.clone(),
    };
    response.on_hover_text(tip)
}

fn recent_project_card(
    ui: &mut Ui,
    width: f32,
    item: &RecentItem,
    age: &str,
    thumbnail: Option<(egui::TextureId, egui::Vec2)>,
    seed: usize,
) -> egui::Response {
    let t = Tokens::get();
    if thumbnail.is_some() {
        let mut resp = None;
        ui.vertical(|ui| {
            ui.set_width(width);
            ui.set_max_width(width);
            let row = RecentRow {
                title: &item.title,
                path: &item.folder,
                when: age,
                workspace: "",
                thumbnail,
                thumbnail_failed: false,
            };
            resp = Some(row.show(ui));
        });
        if let Some(response) = resp {
            return response;
        }
    }

    // Matching card layout with stylized dark-green PCB vector graphic when no
    // cached PNG thumbnail exists on disk yet.
    let thumb_h = t.file_sample_image_height;
    let pad_x = t.space_10;
    let pad_y = t.space_8;
    let title_font = type_face::semibold(t.font_label);
    let sub_font = egui::FontId::proportional(t.font_small);
    let title_h = ui
        .painter()
        .layout_no_wrap(item.title.clone(), title_font.clone(), t.form_ink)
        .size()
        .y;
    let meta = if age.is_empty() {
        item.folder.clone()
    } else {
        format!("{} · {age}", item.folder)
    };
    let meta_h = if meta.is_empty() {
        0.0
    } else {
        ui.painter()
            .layout_no_wrap(meta.clone(), sub_font.clone(), t.form_dim)
            .size()
            .y
            + t.space_2
    };
    let total_h = thumb_h + 2.0 * pad_y + title_h + meta_h;
    let (rect, response) = ui.allocate_exact_size(vec2(width, total_h), Sense::click());
    let hovered = response.hovered();
    let border = if hovered || response.has_focus() {
        t.form_primary
    } else {
        t.file_border
    };
    let fill = if hovered {
        t.panel_header
    } else {
        t.file_surface
    };
    ui.painter().rect(
        rect,
        t.radius_md,
        fill,
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );

    let thumb_rect = Rect::from_min_size(rect.min, vec2(width, thumb_h));
    let top_corners = CornerRadius {
        nw: t.radius_md,
        ne: t.radius_md,
        sw: 0,
        se: 0,
    };
    project_thumbnails::paint_pcb_placeholder(ui.painter(), thumb_rect, top_corners, seed);
    ui.painter().line_segment(
        [
            pos2(rect.left() + 1.0, thumb_rect.bottom()),
            pos2(rect.right() - 1.0, thumb_rect.bottom()),
        ],
        Stroke::new(1.0, t.border),
    );

    let text_left = rect.left() + pad_x;
    let text_w = (width - 2.0 * pad_x).max(1.0);
    let title_rect = Rect::from_min_size(
        pos2(text_left, thumb_rect.bottom() + pad_y),
        vec2(text_w, title_h),
    );
    let title_galley = crate::kit::text::one_line(ui, &item.title, title_font, t.form_ink, text_w);
    ui.painter()
        .galley(title_rect.min, title_galley, t.form_ink);
    if !meta.is_empty() {
        let meta_top = title_rect.bottom() + t.space_2;
        let meta_galley = crate::kit::text::one_line(ui, &meta, sub_font, t.form_dim, text_w);
        ui.painter()
            .galley(pos2(text_left, meta_top), meta_galley, t.form_dim);
    }

    let accessible = item.title.clone();
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &accessible));
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.on_hover_text(item.path.display().to_string())
}

fn first_board_guide_card(ui: &mut Ui, width: f32) -> egui::Response {
    let t = Tokens::get();
    let title_font = type_face::semibold(t.font_label);
    let sub_font = egui::FontId::proportional(t.font_small);
    let pad_x = t.space_14;
    let pad_y = t.space_12;
    let text_w = (width - 2.0 * pad_x - 32.0).max(100.0);
    let mut sub_job = egui::text::LayoutJob::simple(
        "Start offline in Schematic: place parts, wire nets, update PCB, and inspect in 3D."
            .to_owned(),
        sub_font,
        t.form_dim,
        text_w,
    );
    sub_job.wrap.max_rows = 3;
    let sub_galley = ui.painter().layout_job(sub_job);
    let title_galley =
        ui.painter()
            .layout_no_wrap("First board in 5 steps".to_owned(), title_font, t.form_ink);
    let content_h = title_galley.size().y + t.space_4 + sub_galley.size().y;
    let total_h = (content_h + 2.0 * pad_y).max(96.0);
    let (rect, response) = ui.allocate_exact_size(vec2(width, total_h), Sense::click());
    let hovered = response.hovered();
    let border = if hovered || response.has_focus() {
        t.form_primary
    } else {
        t.control_border
    };
    let fill = if hovered { t.panel_header } else { t.panel };
    ui.painter().rect(
        rect,
        t.radius_md,
        fill,
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );
    let icon_rect = Rect::from_center_size(
        pos2(rect.left() + pad_x + 10.0, rect.center().y),
        vec2(20.0, 20.0),
    );
    sparksmith_ui::icons::paint_icon(
        ui.painter(),
        icon_rect,
        "help",
        if hovered { 1.0 } else { 0.85 },
    );
    let text_x = rect.left() + pad_x + 30.0;
    let text_top = rect.center().y - content_h * 0.5;
    let title_h = title_galley.size().y;
    ui.painter()
        .galley(pos2(text_x, text_top), title_galley, t.form_ink);
    ui.painter().galley(
        pos2(text_x, text_top + title_h + t.space_4),
        sub_galley,
        t.form_dim,
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::Button, true, "First board in 5 steps")
    });
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

fn open_another_project_card(ui: &mut Ui, width: f32, has_recent: bool) -> egui::Response {
    let t = Tokens::get();
    let title_font = type_face::semibold(t.font_label);
    let sub_font = egui::FontId::proportional(t.font_small);
    let title_h = ui
        .painter()
        .layout_no_wrap("Sample".to_owned(), title_font, t.form_ink)
        .size()
        .y;
    let meta_h = ui
        .painter()
        .layout_no_wrap("Sample".to_owned(), sub_font.clone(), t.form_dim)
        .size()
        .y
        + t.space_2;
    let total_h = t.file_sample_image_height + 2.0 * t.space_8 + title_h + meta_h;
    let (rect, response) = ui.allocate_exact_size(vec2(width, total_h), Sense::click());
    let hovered = response.hovered();
    let border = if hovered || response.has_focus() {
        t.form_primary
    } else {
        t.control_border
    };
    let fill = if hovered { t.panel_header } else { t.panel };
    ui.painter().rect(
        rect,
        t.radius_md,
        fill,
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );

    let center = rect.center();
    let icon_rect = Rect::from_center_size(pos2(center.x, center.y - 12.0), vec2(18.0, 18.0));
    let ink = if hovered { t.text } else { t.form_dim };
    sparksmith_ui::icons::paint_icon(
        ui.painter(),
        icon_rect,
        "open",
        if hovered { 1.0 } else { 0.7 },
    );

    let label = if has_recent {
        "Open another project…"
    } else {
        "Open project…"
    };
    let galley = crate::kit::text::one_line(
        ui,
        label,
        sub_font,
        ink,
        (width - 2.0 * t.space_10).max(40.0),
    );
    ui.painter().galley(
        pos2(center.x - galley.size().x * 0.5, center.y + 6.0),
        galley,
        ink,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

fn section_caption(ui: &mut Ui, label: &str) {
    let t = Tokens::get();
    ui.add(
        egui::Label::new(
            RichText::new(label)
                .font(type_face::semibold(t.font_small))
                .color(t.text_dim),
        )
        .selectable(false),
    );
}

fn start_action_row(
    ui: &mut Ui,
    icon: &str,
    title: &str,
    shortcut: Option<&str>,
    enabled: bool,
) -> egui::Response {
    let t = Tokens::get();
    let width = ui.available_width().max(120.0);
    let height = (t.control_height + t.space_6).max(32.0);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), sense);
    let hovered = enabled && (response.hovered() || response.has_focus());
    if hovered {
        ui.painter().rect(
            rect,
            t.radius_md,
            t.panel_header,
            Stroke::new(1.0, t.border),
            egui::StrokeKind::Inside,
        );
    }
    let icon_rect = Rect::from_center_size(
        pos2(rect.left() + t.space_10 + 7.5, rect.center().y),
        vec2(15.0, 15.0),
    );
    let icon_opacity = if !enabled {
        0.35
    } else if hovered {
        1.0
    } else {
        0.75
    };
    sparksmith_ui::icons::paint_icon(ui.painter(), icon_rect, icon, icon_opacity);

    let mut text_right = rect.right() - t.space_10;
    if let Some(key) = shortcut {
        let key_galley = ui.painter().layout_no_wrap(
            key.to_owned(),
            egui::FontId::proportional(t.font_small),
            t.text_dim,
        );
        let key_pos = pos2(
            text_right - key_galley.size().x,
            rect.center().y - key_galley.size().y * 0.5,
        );
        text_right = key_pos.x - t.space_8;
        ui.painter().galley(key_pos, key_galley, t.text_dim);
    }

    let text_left = icon_rect.right() + t.space_10;
    let text_ink = if enabled { t.text } else { t.text_dim };
    let title_galley = crate::kit::text::one_line(
        ui,
        title,
        type_face::medium(t.font_label),
        text_ink,
        (text_right - text_left).max(20.0),
    );
    ui.painter().galley(
        pos2(text_left, rect.center().y - title_galley.size().y * 0.5),
        title_galley,
        text_ink,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, title));
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

fn starter_chip(ui: &mut Ui, label: &str) -> egui::Response {
    let t = Tokens::get();
    let font = egui::FontId::proportional(t.font_small);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, t.text);
    let size = vec2(galley.size().x + t.space_16 + t.space_4, t.control_height);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let hovered = response.hovered() || response.has_focus();
    let fill = if hovered { t.panel_header } else { t.panel };
    let border = if hovered { t.form_primary } else { t.border };
    ui.painter().rect(
        rect,
        t.radius_xl,
        fill,
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );
    let ink = if hovered { t.text } else { t.text_dim };
    ui.painter()
        .galley(rect.center() - galley.size() * 0.5, galley, ink);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

fn attach_icon_button(ui: &mut Ui) -> egui::Response {
    let t = Tokens::get();
    let size = vec2(t.control_height, t.control_height);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let hovered = response.hovered() || response.has_focus();
    let fill = if hovered {
        t.panel_header
    } else {
        t.input_fill()
    };
    let border = if hovered { t.form_primary } else { t.border };
    ui.painter().rect(
        rect,
        t.control_radius,
        fill,
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );
    sparksmith_ui::icons::paint_icon(
        ui.painter(),
        rect.shrink(6.0),
        "open",
        if hovered { 1.0 } else { 0.75 },
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Attach file"));
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.on_hover_text("Attach a schematic, PDF datasheet, or reference file")
}

fn quiet_link_button(ui: &mut Ui, label: &str) -> egui::Response {
    let t = Tokens::get();
    let font = egui::FontId::proportional(t.font_small);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, t.text_dim);
    let size = vec2(galley.size().x + t.space_10, t.control_height);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let hovered = response.hovered() || response.has_focus();
    if hovered {
        ui.painter().rect_filled(rect, t.radius_sm, t.hover);
    }
    let ink = if hovered { t.text } else { t.text_dim };
    ui.painter()
        .galley(rect.center() - galley.size() * 0.5, galley, ink);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

fn quiet_accent_link(ui: &mut Ui, label: &str) -> egui::Response {
    let t = Tokens::get();
    let font = type_face::medium(t.font_small);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, t.form_primary);
    let size = vec2(galley.size().x + t.space_6, t.font_small + t.space_6);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let hovered = response.hovered() || response.has_focus();
    if hovered {
        ui.painter().rect_filled(rect, t.radius_sm, t.hover);
    }
    ui.painter()
        .galley(rect.center() - galley.size() * 0.5, galley, t.form_primary);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::WorkspaceStage;
    use crate::app::ax_harness::{Ax, Fallible};
    use crate::file_ui;
    use crate::shell::Workspace;
    use egui::accesskit::Role;

    #[test]
    fn home_hides_browser_properties_issues_and_blank_board_enters_project() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Pcb)?;
        ax.app.enter_home();
        ax.settle();

        assert_eq!(ax.app.stage, WorkspaceStage::Home);
        assert!(ax.find(Role::Label, "What are you building?").is_ok());
        assert!(ax.find(Role::Button, "Blank board").is_ok());
        assert!(ax.find(Role::Button, "Set up AI…").is_ok());
        assert!(ax.find(Role::Button, "Start offline").is_ok());
        assert!(
            ax.find(Role::Button, "Start building →").is_err(),
            "unconfigured Home must offer Set up AI… rather than Start building →"
        );
        // No empty Browser, Board card, Issues bar, or PCB ribbon clutter while in Home.
        assert!(
            !ax.texts.iter().any(|t| t == "Browser"),
            "Home must not render Browser: {:?}",
            ax.texts
        );
        assert!(
            !ax.texts.iter().any(|t| t == "60 × 40 mm"),
            "Home must not render empty Board card: {:?}",
            ax.texts
        );
        assert!(
            !ax.texts.iter().any(|t| t == "Issues"),
            "Home must not render Issues bar: {:?}",
            ax.texts
        );
        assert!(
            !ax.texts.iter().any(|t| t == "claude-opus-5-5"),
            "Home must never show hardcoded model label"
        );

        ax.click(Role::Button, "Blank board")?;
        ax.settle();
        assert_eq!(ax.app.stage, WorkspaceStage::Project);
        assert!(ax.find(Role::Button, "Blank board").is_err());
        assert!(
            ax.texts.iter().any(|t| t == "Browser"),
            "Project stage restores Browser"
        );
        Ok(())
    }

    #[test]
    fn home_renders_featured_examples_and_offline_hint() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Pcb)?;
        ax.app.project_sync.set_test_signed_in_handle(None);
        ax.app.enter_home();
        ax.settle();

        // Offline / empty state shows clean helpful hint and never hardcodes bundled example.
        assert!(ax.find(Role::Button, "Open the ESP32-S31 example").is_err());
        assert!(ax.find(Role::Label, "FEATURED EXAMPLES").is_ok());
        assert!(
            ax.texts
                .iter()
                .any(|t| t.contains("offline") || t.contains("Hub")),
            "offline hint should be visible when no featured examples loaded: {:?}",
            ax.texts
        );

        // Populated featured examples from Hub render cards with title, description, and layer/part badge.
        let sample_sha = sparksmith_assist::project_sync::SyncHash::parse(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .ok_or("valid sample sha")?;
        let publisher = sparksmith_assist::project_sync::SyncPublisherSlug::parse("sparksmith")
            .ok_or("valid publisher")?;
        let slug = sparksmith_assist::project_sync::SyncEntryName::parse("sensor-node")
            .ok_or("valid slug")?;
        let title = sparksmith_hub_contract::publish::Text::new("USB-C Sensor Node")
            .ok_or("valid title")?;
        ax.app.project_sync.featured_examples =
            vec![sparksmith_assist::project_sync::SyncPublicProjectRow {
                project: sparksmith_assist::project_sync::SyncProjectRef {
                    publisher,
                    project: slug,
                },
                title,
                revision: sparksmith_hub_contract::project::RevisionInfo {
                    sha256: sample_sha,
                    parent: None,
                    uploaded_at: 1_700_000_000,
                    bytes: 1024,
                    e2ee_assets: None,
                    eco: None,
                    public_fab_zip_sha256: None,
                    fab_compatibility: Vec::new(),
                },
                licence: None,
                download: true,
                remix_count: 0,
                updated_at: 1_700_000_000,
                remix_of: None,
                featured: true,
                featured_order: Some(1),
                description: "Compact 4-layer I2C environmental sensor board".into(),
                layers: Some(4),
                part_count: Some(24),
            }];
        ax.settle();
        assert!(ax.find(Role::Button, "USB-C Sensor Node").is_ok());
        assert!(
            ax.texts.iter().any(|t| t.contains("4L · 24 parts")),
            "featured card should show layer and part count badge: {:?}",
            ax.texts
        );
        Ok(())
    }

    #[test]
    fn home_build_board_enters_project_and_opens_assistant() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Pcb)?;
        ax.app
            .project_sync
            .set_test_signed_in_handle(Some("@alice".into()));
        ax.app.enter_home();
        ax.settle();
        assert!(ax.find(Role::Button, "Start building →").is_ok());
        ax.click(Role::Button, "Start building →")?;
        ax.settle();
        assert_eq!(ax.app.stage, WorkspaceStage::Project);
        assert!(ax.app.assistant.open);
        assert!(!ax.app.assistant.folded);
        Ok(())
    }

    #[test]
    fn dd5_unconfigured_home_matches_ai_readiness_preserves_brief_and_dedups_open() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Pcb)?;
        ax.app.project_sync.set_test_signed_in_handle(None);
        ax.app.enter_home();
        ax.settle();

        // Unconfigured Home labels CTA "Set up AI…", gives "Start offline" equal
        // prominence, and shows only ONE "Open project…" when Recent is empty.
        assert!(ax.find(Role::Button, "Set up AI…").is_ok());
        assert!(ax.find(Role::Button, "Start offline").is_ok());
        assert!(ax.find(Role::Button, "First board in 5 steps").is_ok());
        assert!(ax.find(Role::Button, "Start building →").is_err());
        assert_eq!(
            ax.all(Role::Button, "Open project…").len(),
            1,
            "empty Recent must not duplicate Open project…"
        );

        // Selecting a starter prompt and clicking "Set up AI…" opens Settings › AI
        // while keeping the typed brief intact for when setup finishes.
        ax.click(Role::Button, "ESP32-S3 USB-C sensor node")?;
        ax.settle();
        ax.click(Role::Button, "Set up AI…")?;
        ax.settle();
        assert!(
            ax.app.settings_window.is_open(),
            "Set up AI… must open Settings › AI"
        );
        assert_eq!(
            ax.app.stage,
            WorkspaceStage::Home,
            "Set up AI… must not drop the user into a blank PCB"
        );
        let kept_brief = ax
            .ctx
            .data(|d| d.get_temp::<String>(egui::Id::unique(PROMPT_DATA_ID)))
            .unwrap_or_default();
        assert!(
            kept_brief.contains("ESP32-S3 USB-C sensor node"),
            "typed brief must be preserved across AI setup: {kept_brief:?}"
        );

        // Close Settings, click "Start offline" -> enters Schematic with First board guide.
        ax.app.settings_window.toggle();
        ax.settle();
        ax.click(Role::Button, "Start offline")?;
        ax.settle();
        assert_eq!(ax.app.stage, WorkspaceStage::Project);
        assert_eq!(ax.app.workspace, Workspace::Schematic);
        assert!(ax.app.help.open);
        Ok(())
    }

    #[test]
    fn home_first_board_guide_switches_to_schematic_and_opens_help() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Pcb)?;
        ax.app.enter_home();
        ax.settle();
        ax.click(Role::Button, "First board in 5 steps")?;
        assert_eq!(ax.app.stage, WorkspaceStage::Project);
        assert_eq!(ax.app.workspace, Workspace::Schematic);
        assert!(ax.app.help.open);
        Ok(())
    }

    #[test]
    fn home_logo_decodes_with_transparent_corners_and_renders() -> Fallible {
        let Some(image) = decoded_logo() else {
            return Err("welcome logo PNG failed to decode".into());
        };
        assert_eq!(image.size, [256, 256]);
        let [w, h] = image.size;
        assert_eq!(image.pixels[0].a(), 0);
        assert_eq!(image.pixels[w - 1].a(), 0);
        assert_eq!(image.pixels[(h - 1) * w].a(), 0);
        assert_eq!(image.pixels[h * w - 1].a(), 0);
        assert!(image.pixels[(h / 2) * w + (w / 2)].a() > 200);

        let Some(icon) = crate::window_icon() else {
            return Err("window icon PNG failed to decode".into());
        };
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);

        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Pcb)?;
        ax.app.enter_home();
        ax.settle();
        assert!(
            ax.find(Role::Image, "Sparksmith logo").is_ok(),
            "Home should render the Sparksmith logo image"
        );
        assert!(
            ax.find(Role::Label, "What are you building?").is_ok(),
            "Home should render the hero heading"
        );
        Ok(())
    }

    #[test]
    fn home_app_bar_shows_account_chip_when_signed_in_or_sign_in_when_signed_out() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Pcb)?;
        ax.app.project_sync.set_test_signed_in_handle(None);
        ax.app.enter_home();
        ax.settle();

        // Top app bar shows Sign in; Home card itself does not duplicate Sign in.
        let sign_in_buttons = ax.all(Role::Button, "Sign in");
        assert_eq!(
            sign_in_buttons.len(),
            1,
            "Sign in should appear once in the top app bar"
        );
        assert!(
            sign_in_buttons[0].rect.top() < 50.0,
            "Sign in chip must live in the top app bar"
        );

        ax.app
            .project_sync
            .set_test_signed_in_handle(Some("@alice".into()));
        ax.app.assistant.account_ai = Some(sparksmith_assist::model::account::AccountAi {
            balance_neur: 17_000_000_000,
            available_neur: 17_000_000_000,
            allowed: true,
            ..Default::default()
        });
        ax.settle();
        assert!(
            ax.find_prefix(Role::Button, "@alice · €17.00").is_ok(),
            "Signed-in top-bar chip should show @handle · balance: {}",
            ax.dump()
        );
        assert!(ax.find(Role::Button, "Sign in").is_err());

        ax.click(Role::Button, "Browse Hub…")?;
        assert!(ax.app.project_sync.is_open());
        assert!(ax.app.project_sync.is_browsing_hub());
        Ok(())
    }

    #[test]
    fn home_recent_cards_never_duplicate_folder_and_render_dark_and_light() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let dir = tempfile::tempdir()?;
        let board_path = dir.path().join("V4px-MAIN.sparksmith");
        std::fs::write(&board_path, "{}")?;

        for theme in [egui::Theme::Dark, egui::Theme::Light] {
            let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Pcb)?;
            ax.theme = Some(theme);
            ax.app.sources.remember_project(&board_path);
            ax.app.enter_home();
            ax.settle();

            assert!(ax.find(Role::Button, "V4px-MAIN").is_ok());
            let dir_str = dir.path().display().to_string();
            for text in &ax.texts {
                let occurrences = text.matches(&dir_str).count();
                assert!(
                    occurrences <= 1,
                    "folder path must not be printed twice in {text:?}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn cli_file_launch_bypasses_home_and_records_recent_projects() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let dir = tempfile::tempdir()?;
        let example = dir.path().join("cli-launch-board.sparksmith");
        let demo = sparksmith_core::Engine::demo()?;
        sparksmith_io::write_project(&example, &demo.to_file())?;
        let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Pcb)?;
        // Simulate CLI file argument launch: starts directly in Project, requests OpenPath.
        ax.app.enter_project();
        ax.app
            .files
            .request(crate::open_documents::action(example.clone()));
        ax.until("example opened and recorded in recent projects", |ax| {
            ax.app.files.path() == Some(example.as_path())
                && ax.app.sources.recent_projects().contains(&example)
        })?;
        assert_eq!(ax.app.stage, WorkspaceStage::Project);
        assert!(ax.find(Role::Label, "What are you building?").is_err());
        Ok(())
    }

    #[test]
    fn home_shows_crash_recovery_inline_and_supports_restore_and_discard() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let dir = tempfile::tempdir()?;
        let mut unsaved_engine = sparksmith_core::Engine::demo()?;
        let rev = unsaved_engine.revision();
        unsaved_engine.apply(
            rev,
            sparksmith_core::Operation::Schematic(
                sparksmith_core::schematic::SchematicCommand::RenameProject {
                    name: "Recovered Sensor".to_owned(),
                },
            ),
        )?;
        let file = sparksmith_core::format::EditorFile::from_document(unsaved_engine.document());
        sparksmith_io::recovery::RecoveryStore::new(dir.path())?.write(&file, None)?;

        // 1. Discard path: two-step inline confirmation before deleting recovery snapshot.
        let mut ax = Ax::in_dir(
            dir,
            file_ui::new_project()?.0,
            Workspace::Pcb,
            crate::library_sources::LibrarySources::new(None),
        )?;
        ax.app.enter_home();
        ax.until("inline recovery row appears on Home", |ax| {
            !ax.app.files.recovery_summaries().is_empty()
        })?;
        ax.settle();
        assert!(
            ax.find(Role::Label, "What are you building?").is_ok(),
            "Home stays visible behind inline recovery row"
        );
        assert!(
            ax.texts.iter().any(|t| t.contains("Recovered Sensor")),
            "inline recovery row shows project name: {:?}",
            ax.texts
        );
        assert!(
            ax.find(Role::Button, "Restore Recovered Sensor").is_ok()
                && ax.find(Role::Button, "Discard Recovered Sensor").is_ok()
        );
        // Step 1: clicking Discard reveals Confirm discard + Cancel without deleting yet.
        ax.click(Role::Button, "Discard Recovered Sensor")?;
        ax.settle();
        assert!(
            !ax.app.files.recovery_summaries().is_empty(),
            "first Discard click must ask for confirmation before deleting"
        );
        assert!(
            ax.find(Role::Button, "Confirm discard Recovered Sensor")
                .is_ok()
        );
        // Step 2: clicking Confirm discard deletes the recovery snapshot.
        ax.click(Role::Button, "Confirm discard Recovered Sensor")?;
        ax.until("recovery discarded", |ax| {
            ax.app.files.recovery_summaries().is_empty()
        })?;
        assert_eq!(ax.app.stage, WorkspaceStage::Home);

        // 2. Restore path: clicking Restore opens the recovered document in Project stage.
        let dir2 = tempfile::tempdir()?;
        sparksmith_io::recovery::RecoveryStore::new(dir2.path())?.write(&file, None)?;
        let mut ax2 = Ax::in_dir(
            dir2,
            file_ui::new_project()?.0,
            Workspace::Pcb,
            crate::library_sources::LibrarySources::new(None),
        )?;
        ax2.app.enter_home();
        ax2.until("inline recovery row appears", |ax| {
            !ax.app.files.recovery_summaries().is_empty()
        })?;
        ax2.settle();
        ax2.click(Role::Button, "Restore Recovered Sensor")?;
        ax2.until("recovered project adopted", |ax| {
            ax.app.engine.project().name == "Recovered Sensor"
        })?;
        assert_eq!(ax2.app.stage, WorkspaceStage::Project);
        Ok(())
    }

    #[test]
    fn home_ux_fixes_top_bar_help_assistant_starter_chips_and_file_home() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Pcb)?;
        ax.app
            .engine
            .set_context(sparksmith_io::standards::shipped_context()?);
        ax.app.enter_home();
        ax.settle();

        // P2-3: Dead Save / Undo / Redo / Browser icons are hidden on Home.
        for label in [
            "Save project",
            "Undo",
            "Redo",
            "Show Browser",
            "Hide Browser",
        ] {
            assert!(
                ax.find_prefix(Role::Button, label).is_err(),
                "{label} should be hidden on Home: {}",
                ax.dump()
            );
        }

        // P2-2: START and RECENT section captions align on the same Y baseline.
        let start_y = ax.find(Role::Label, "START")?.rect.center().y;
        let recent_y = ax.find(Role::Label, "RECENT")?.rect.center().y;
        assert!(
            (start_y - recent_y).abs() <= 1.0,
            "START ({start_y}) and RECENT ({recent_y}) headers must align"
        );

        // P1-6: Clicking top-bar Assistant button on Home focuses the Home composer
        // and does NOT spawn an Untitled project.
        ax.click(Role::Button, "Show Assistant (⇧⌘A)")
            .or_else(|_| ax.click(Role::Button, "Show Assistant (Ctrl+Shift+A)"))?;
        ax.settle();
        assert_eq!(
            ax.app.stage,
            WorkspaceStage::Home,
            "Assistant button on Home must not dismiss Home"
        );
        assert_eq!(
            ax.ctx.memory(|m| m.focused()),
            Some(composer_id()),
            "Assistant button on Home should focus the Home composer"
        );

        // P1-5 & P2-10: Top-bar "?" icon opens Offline Help directly on Home's
        // first-board guide (NOT Report Issue and NOT the generic "Help" command card).
        ax.app
            .engine
            .set_context(sparksmith_io::standards::shipped_context()?);
        ax.click(Role::Button, "Help (F1)")?;
        ax.settle();
        assert!(ax.app.help.open, "top-bar ? must open Offline Help");
        assert!(
            !ax.app.feedback_modal.open,
            "top-bar ? must not open Report Issue"
        );
        assert!(
            ax.has(Role::Heading, "Make your first board"),
            "top-bar ? on Home should open Make your first board guide: {}",
            ax.dump()
        );
        assert!(ax.has(Role::Button, "Close help"));
        ax.click(Role::Button, "Close help")?;
        ax.settle();

        // P1-5 & P2-7: Report Issue opened from Home records workspace='home' and closes on Esc.
        ax.app.open_feedback_modal(
            &ax.ctx.clone(),
            sparksmith_assist::hub_review::FeedbackEntryPoint::HelpMenu,
            None,
        );
        ax.until("feedback modal opened", |ax| ax.app.feedback_modal.open)?;
        assert_eq!(ax.app.feedback_modal.workspace, "home");
        assert!(ax.app.feedback_modal.repro_bundle_json.is_none());
        ax.key(egui::Key::Escape);
        ax.settle();
        assert!(
            !ax.app.feedback_modal.open,
            "Escape must close the Report Issue modal"
        );

        // P1-7: Clicking a starter chip fills the Home composer and keeps Home open.
        ax.click(Role::Button, "ESP32-S3 USB-C sensor node")?;
        ax.settle();
        assert_eq!(
            ax.app.stage,
            WorkspaceStage::Home,
            "Starter chip must populate composer rather than bypassing it"
        );
        let stored_prompt = ax
            .ctx
            .data(|d| d.get_temp::<String>(egui::Id::unique(PROMPT_DATA_ID)))
            .unwrap_or_default();
        assert!(
            stored_prompt.contains("ESP32-S3 USB-C sensor node"),
            "Starter chip must populate Home composer text: {stored_prompt:?}"
        );

        // P1-7: Submitting to build-board (when a provider is configured) and
        // clicking Accept and continue with no live AI model shows inline refusal
        // + "Connect a model…" instead of silently doing nothing.
        ax.app.assistant.active_provider_label = Some("Sparksmith AI".into());
        ax.settle();
        ax.click(Role::Button, "Start building →")?;
        ax.settle();
        assert_eq!(ax.app.stage, WorkspaceStage::Project);
        ax.until("workflow card offered", |ax| {
            ax.has(Role::Button, "Accept and continue")
        })?;
        ax.click(Role::Button, "Accept and continue")?;
        ax.settle();
        assert!(
            ax.texts
                .iter()
                .any(|t| t.contains("Cannot start without an AI model")),
            "Accept without a model must show inline refusal: {:?}",
            ax.texts
        );
        assert!(
            ax.has(Role::Button, "Connect a model…"),
            "Inline Connect a model… button should be shown"
        );

        // P1-6: File › Home returns cleanly from Project to Home.
        ax.app.run_command(&ax.ctx.clone(), "file.home");
        ax.settle();
        assert_eq!(ax.app.stage, WorkspaceStage::Home);
        Ok(())
    }
}
