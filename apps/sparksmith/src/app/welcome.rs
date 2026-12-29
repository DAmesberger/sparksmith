//! Home start screen (`WorkspaceStage::Home`) with live anonymous featured
//! examples from Sparksmith Hub (`GET /v1/projects?featured=true&sort=featured`).
//!
//! Rendered directly as the full workspace surface when Sparksmith starts
//! interactively without a CLI file argument or pending `sparksmith://` deep
//! link. The composer, local projects and anonymous Hub examples all use the
//! workspace's current theme. Recovery actions precede the project grid.
use crate::app::project_thumbnails::{self, ProjectThumbnails};
use crate::assistant::AssistantMode;
use crate::file_ui::RecoverySummary;
use crate::recent_projects::{self, RecentItem};
use egui::{Color32, CornerRadius, Rect, RichText, Sense, Stroke, Ui, pos2, vec2};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button, Container, type_face};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

const LOGO_PNG: &[u8] = include_bytes!("../../assets/sparksmith-icon.png");
const LOGO_SIZE: f32 = 48.0;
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
    /// Open the bundled first-board guide on a blank schematic, optionally
    /// keeping any typed Home brief in an unsent Assistant draft (`F20`).
    FirstBoardGuide { brief: String },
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
    paint_canvas(ui, ui.available_rect_before_wrap());
    let max_w = (avail.x * 0.74).clamp(980.0, 1200.0);
    let content_w = (avail.x - 2.0 * t.space_24).min(max_w);
    let top_pad = ((avail.y - 610.0) * 0.34).clamp(t.file_content_inset_x, 560.0);
    let side_pad = (avail.x - content_w) * 0.5;
    egui::ScrollArea::vertical()
        .id_salt("home-start-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.add_space(top_pad);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.add_space(side_pad);
                ui.vertical(|ui| {
                    ui.set_width(content_w);
                    ui.spacing_mut().item_spacing = vec2(t.space_8, 0.0);
                    hero(ui, content_w);
                    ui.add_space(t.space_24);
                    render_composer(
                        ui,
                        content_w,
                        &mut prompt_text,
                        mode,
                        state.ai_ready,
                        &state.ai_mode_label,
                        &mut choice,
                    );
                    ui.add_space(t.space_14);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(t.space_8, t.space_6);
                        let try_galley = ui.painter().layout_no_wrap(
                            "Try".to_owned(),
                            egui::FontId::proportional(t.font_small),
                            t.text_dim,
                        );
                        let (try_rect, _) = ui.allocate_exact_size(
                            vec2(try_galley.size().x + t.space_4, t.control_height),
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
                        for (index, (chip_label, full_prompt)) in STARTER_PROMPTS.iter().enumerate()
                        {
                            if starter_chip(ui, chip_label, index)
                                .on_hover_text(*full_prompt)
                                .clicked()
                            {
                                prompt_text = (*full_prompt).to_owned();
                                request_composer_focus(&ctx);
                            }
                        }
                    });

                    ui.add_space(t.file_content_inset_y);
                    render_recoveries(ui, content_w, state, &mut choice);
                    project_grid(
                        ui,
                        state,
                        now_ms,
                        &mut show_all_recent,
                        thumbnails,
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

fn project_grid(
    ui: &mut Ui,
    state: &HomeState,
    now_ms: u64,
    show_all_recent: &mut bool,
    thumbnails: &mut ProjectThumbnails,
    hub_previews: &BTreeMap<String, egui::TextureHandle>,
    choice: &mut Option<Choice>,
) {
    let t = Tokens::get();
    let content_w = ui.available_width();
    let recent_count = state.recent.iter().filter(|item| item.available).count();
    let featured_count = state.featured_examples.len();
    let gap = t.space_16;
    // A single Hub board sits on the same shelf as local
    // projects. Two also fit when there is one local card.
    let inline =
        content_w >= 920.0 && (featured_count == 1 || (featured_count == 2 && recent_count <= 1));
    let side_by_side = content_w >= 660.0;
    let action_w = (content_w * 0.23).clamp(218.0, 264.0);
    let shelf_w = if side_by_side {
        content_w - action_w - gap
    } else {
        content_w
    };
    let hub_cols = if inline { featured_count } else { 0 };
    let max_cols: usize = if shelf_w >= 630.0 {
        3
    } else if shelf_w >= 404.0 {
        2
    } else {
        1
    };
    let local_cols = recent_count
        .max(1)
        .min(max_cols.saturating_sub(hub_cols).max(1));
    let card_w = (shelf_w + gap) / (local_cols + hub_cols) as f32 - gap;
    let recent_w = (card_w + gap) * local_cols as f32 - gap;
    let action_h = if side_by_side {
        let count = if recent_count > 0 { 4.0 } else { 3.0 };
        let (_, height) = card_dimensions(card_w, card_w > 460.0);
        ((height + t.space_8) / count - t.space_8).clamp(t.file_nav_height, 68.0)
    } else {
        t.file_nav_height
    };
    let mut recent = |ui: &mut Ui, choice: &mut Option<Choice>| {
        ui.set_width(recent_w);
        render_recent_column(
            ui,
            local_cols,
            state,
            now_ms,
            show_all_recent,
            thumbnails,
            choice,
        );
    };
    if side_by_side {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            ui.vertical(|ui| {
                ui.set_width(action_w);
                render_start_column(ui, recent_count > 0, action_h, choice);
            });
            ui.vertical(|ui| recent(ui, choice));
            if inline {
                ui.vertical(|ui| {
                    let width = (card_w + gap) * hub_cols as f32 - gap;
                    ui.set_width(width);
                    render_featured_examples_section(ui, width, state, hub_previews, true, choice);
                });
            }
        });
    } else {
        ui.scope(|ui| render_start_column(ui, recent_count > 0, action_h, choice));
        ui.add_space(t.space_24);
        recent(ui, choice);
    }
    if !inline {
        ui.add_space(t.file_section_gap);
        render_featured_examples_section(ui, content_w, state, hub_previews, false, choice);
    }
}

/// One gradient and one mesh for the entire drafting field. The quiet
/// center leaves the headline and section labels clear of high-contrast dots.
fn paint_canvas(ui: &Ui, rect: Rect) {
    let t = Tokens::get();
    let base = t.file_background;
    let wash = base.lerp_to_gamma(
        t.accent,
        if sparksmith_ui::theme::is_dark() {
            0.078
        } else {
            0.058
        },
    );
    ui.painter().add(egui::Shape::gradient_rect(
        rect,
        egui::Direction::TopDown,
        [wash, base],
    ));
    let pitch = t
        .space_24
        .max(rect.width() / 180.0)
        .max(rect.height() / 120.0);
    let mut dots = egui::Mesh::default();
    let columns = (rect.width() / (2.0 * pitch)).floor() as i32;
    let rows = (rect.height() / pitch).ceil() as i32;
    for x in -columns..=columns {
        let offset = x as f32 * pitch;
        let strength = (offset.abs() / (rect.width() * 0.4)).min(1.0);
        let ink = t.text_dim.gamma_multiply(0.10 + strength * 0.13);
        for y in 0..rows {
            let at = pos2(
                rect.center().x + offset,
                rect.top() + (y as f32 + 0.5) * pitch,
            );
            dots.add_colored_rect(Rect::from_center_size(at, vec2(1.3, 1.3)), ink);
        }
    }
    ui.painter().add(dots);
}

fn elevation(raised: bool) -> egui::epaint::Shadow {
    let dark = sparksmith_ui::theme::is_dark();
    egui::epaint::Shadow {
        offset: [0, if raised { 5 } else { 2 }],
        blur: if raised { 18 } else { 8 },
        spread: 0,
        color: Color32::from_black_alpha(if dark { 55 } else { 19 }),
    }
}

fn hero(ui: &mut Ui, width: f32) {
    let t = Tokens::get();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = t.space_16;
        if width >= 480.0
            && let Some(texture) = logo_texture(ui.ctx())
        {
            let frame = egui::Frame::NONE
                .fill(t.file_surface)
                .corner_radius(t.radius_xl)
                .stroke(t.container_border(t.file_border))
                .inner_margin(egui::Margin::same(4))
                .shadow(elevation(false));
            Container::show_backing(ui, frame, |ui| {
                ui.add(
                    egui::Image::new((texture.id(), vec2(LOGO_SIZE, LOGO_SIZE)))
                        .alt_text("Sparksmith logo"),
                );
            });
        }
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = t.space_3;
            let size = if width >= 620.0 {
                t.font_start_title + t.space_6
            } else {
                t.font_title
            };
            ui.add(
                egui::Label::new(
                    RichText::new("What are you building?")
                        .font(type_face::semibold(size))
                        .color(t.text),
                )
                .wrap(),
            );
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Describe a circuit, open a board, or explore reference hardware.",
                    )
                    .size(t.font_heading)
                    .color(t.form_dim),
                )
                .wrap(),
            );
        });
    });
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
    let edit_id = egui::Id::unique(PROMPT_EDIT_ID);
    let had_focus = ui.memory(|m| m.has_focus(edit_id));
    let border = if had_focus {
        t.form_primary
    } else {
        t.control_border
    };
    let frame = egui::Frame::NONE
        .fill(t.file_surface)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(t.radius_xl)
        .shadow(elevation(true))
        .inner_margin(egui::Margin::same(t.space_16 as i8));

    Container::show_backing(ui, frame, |ui| {
        let inner_w = (width - 2.0 * t.space_16 - 2.0).max(150.0);
        ui.set_width(inner_w);
        ui.set_max_width(inner_w);
        ui.spacing_mut().item_spacing.y = t.space_10;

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

        let edit = egui::TextEdit::multiline(prompt_text)
            .id(edit_id)
            .frame(egui::Frame::NONE)
            .font(egui::FontId::proportional(t.font_subtitle))
            .desired_rows(3)
            .desired_width(inner_w)
            .hint_text("Describe your board, its connectors, power requirements, and dimensions…")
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

        ui.add_space(t.space_4);
        let compact = inner_w < 530.0;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = t.space_10;
            if ui_kit::button(ui, "Attach", Button::Normal)
                .on_hover_text("Attach a schematic, PDF datasheet, or reference file")
                .clicked()
            {
                *choice = Some(Choice::AttachReference {
                    prompt: prompt_text.trim().to_owned(),
                });
            }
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
            if inner_w >= 770.0 {
                let hint = if guided {
                    "Review each stage"
                } else {
                    "Run all stages without review"
                };
                ui.label(RichText::new(hint).size(t.font_body).color(t.text_dim));
            }
            if !compact {
                composer_actions(ui, ai_ready, ai_mode_label, prompt_text, choice);
            }
        });
        if compact {
            ui.horizontal(|ui| composer_actions(ui, ai_ready, ai_mode_label, prompt_text, choice));
        }
    });
}

fn composer_actions(
    ui: &mut Ui,
    ready: bool,
    mode: &str,
    prompt: &str,
    choice: &mut Option<Choice>,
) {
    let t = Tokens::get();
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = t.space_12;
        ui.spacing_mut().button_padding = vec2(t.space_14, t.space_8);
        let has_brief = !prompt.trim().is_empty();
        let (label, tip) = if ready {
            (
                "Start building →",
                "Open the board workflow from requirements through fabrication",
            )
        } else if has_brief {
            (
                "Open blank schematic",
                "Open a blank schematic with the first board guide; your brief is kept in an unsent Assistant draft",
            )
        } else {
            (
                "Start offline",
                "Open the first board guide in Schematic without an account or AI",
            )
        };
        if ui_kit::button(
            ui,
            RichText::new(label).font(type_face::semibold(t.font_button)),
            Button::Primary,
        )
        .on_hover_text(tip)
        .clicked()
        {
            *choice = Some(if ready {
                Choice::BuildBoardWithAi {
                    prompt: prompt.trim().to_owned(),
                }
            } else {
                Choice::FirstBoardGuide {
                    brief: prompt.trim().to_owned(),
                }
            });
        }
        let (link, tip) = if ready {
            (mode, "Change AI mode or provider in Settings › AI")
        } else {
            (
                "Set up AI…",
                "Connect your account or API key in Settings › AI. Your brief stays here.",
            )
        };
        if !link.is_empty()
            && quiet_link_button(ui, link)
                .on_hover_text(format!("{link}\n{tip}"))
                .clicked()
        {
            *choice = Some(Choice::ConnectAi);
        }
    });
}

fn render_start_column(ui: &mut Ui, has_recent: bool, height: f32, choice: &mut Option<Choice>) {
    let t = Tokens::get();
    let header_h = (t.font_small + t.space_8).max(20.0);
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), header_h),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            section_caption(ui, "QUICK ACTIONS");
        },
    );
    ui.add_space(t.space_8);
    ui.spacing_mut().item_spacing.y = t.space_8;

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

    if start_action_row(ui, "new", "Blank board", Some(new_key), height).clicked() {
        *choice = Some(Choice::BlankBoard);
    }
    if start_action_row(ui, "open", "Open project…", Some(open_key), height).clicked() {
        *choice = Some(Choice::OpenProject);
    }
    if start_action_row(ui, "library", "Browse Hub…", None, height).clicked() {
        *choice = Some(Choice::BrowseHub);
    }
    if has_recent && start_action_row(ui, "help", "First board in 5 steps", None, height).clicked()
    {
        *choice = Some(Choice::FirstBoardGuide {
            brief: String::new(),
        });
    }
}

fn render_recent_column(
    ui: &mut Ui,
    cols: usize,
    state: &HomeState,
    now_ms: u64,
    show_all: &mut bool,
    thumbnails: &mut ProjectThumbnails,
    choice: &mut Option<Choice>,
) {
    let t = Tokens::get();
    let available: Vec<&RecentItem> = state.recent.iter().filter(|item| item.available).collect();
    let width = ui.available_width();
    let has_more = available.len() > cols;

    let header_h = (t.font_small + t.space_8).max(20.0);
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), header_h),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            section_caption(ui, "RECENT PROJECTS");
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

    if available.is_empty() {
        if first_board_guide_card(ui, width).clicked() {
            *choice = Some(Choice::FirstBoardGuide {
                brief: String::new(),
            });
        }
        return;
    }
    let gap = t.space_16;
    let card_w = (width + gap) / cols as f32 - gap;
    for (row, items) in available.chunks(cols).enumerate() {
        if row > 0 {
            if !*show_all {
                break;
            }
            ui.add_space(gap);
        }
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for item in items {
                let age = recent_projects::relative_age(item.modified_unix_ms, now_ms);
                let texture = thumbnails.texture_for(ui.ctx(), &item.path, item.mtime_ns);
                if recent_project_card(ui, card_w, item, &age, texture).clicked() {
                    *choice = Some(Choice::OpenRecent(item.path.clone()));
                }
            }
        });
    }
}

fn render_recoveries(ui: &mut Ui, width: f32, state: &HomeState, choice: &mut Option<Choice>) {
    let t = Tokens::get();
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
            ui.allocate_ui_with_layout(
                vec2(width, t.control_height),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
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
                },
            );
            ui.ctx()
                .data_mut(|d| d.insert_temp(older_confirm_id, confirming_older));
            ui.add_space(t.space_8);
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
        .fill(t.file_recovery)
        .stroke(Stroke::new(1.0, t.file_recovery_border))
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
            let row_h = (t.font_body + t.font_small + t.space_8).max(t.control_height + t.space_8);
            ui.allocate_ui_with_layout(
                vec2(inner_w, row_h),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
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
                                            .color(t.file_recovery_ink),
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
                },
            );
        });
    });
}

fn render_featured_examples_section(
    ui: &mut Ui,
    width: f32,
    state: &HomeState,
    hub_previews: &BTreeMap<String, egui::TextureHandle>,
    inline: bool,
    choice: &mut Option<Choice>,
) {
    let t = Tokens::get();
    let header_h = (t.font_small + t.space_8).max(20.0);
    ui.allocate_ui_with_layout(
        vec2(width, header_h),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            section_caption(ui, "FEATURED EXAMPLES");
            if state.featured_loading && width > 380.0 {
                ui.add_space(t.space_8);
                ui.add(
                    egui::Label::new(
                        RichText::new("Loading from Sparksmith Hub…")
                            .size(t.font_small)
                            .color(t.text_dim),
                    )
                    .selectable(false),
                );
            } else if !state.featured_loading
                && (state.featured_error.is_some() || state.featured_examples.is_empty())
            {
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

    let gap = t.space_16;
    let count = state.featured_examples.len();
    let cols = if inline {
        count
    } else if width >= 930.0 {
        count.min(3)
    } else if width >= 610.0 {
        count.min(2)
    } else {
        1
    };
    let card_w = (width + gap) / cols as f32 - gap;
    for (row, cards) in state.featured_examples.chunks(cols).enumerate() {
        if row > 0 {
            ui.add_space(gap);
        }
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for (column, card) in cards.iter().enumerate() {
                let thumb = hub_previews
                    .get(&card.thumbnail_key)
                    .map(|tex| (tex.id(), tex.size_vec2()));
                if featured_example_card(ui, card_w, card, thumb, !inline && card_w >= 290.0)
                    .clicked()
                {
                    *choice = Some(Choice::OpenFeaturedExample(row * cols + column));
                }
            }
        });
    }
}

type Preview = (egui::TextureId, egui::Vec2);

/// One clickable, keyboard-focusable surface. The hit box stays put during
/// hover and the preview reserves its full space before any texture arrives.
struct ProjectCard {
    response: egui::Response,
    stage: Rect,
    text: Rect,
}

fn card_dimensions(width: f32, horizontal: bool) -> (egui::Vec2, f32) {
    let t = Tokens::get();
    let inset = t.space_8;
    let preview_w = if horizontal {
        (width * 0.41).min(288.0)
    } else {
        width - 2.0 * inset
    };
    let preview_h = preview_w * 10.0 / 16.0;
    let height = preview_h
        + if horizontal {
            2.0 * inset
        } else {
            inset + 68.0
        };
    (vec2(preview_w, preview_h), height)
}

fn project_card(ui: &mut Ui, width: f32, title: &str, horizontal: bool) -> ProjectCard {
    let t = Tokens::get();
    let inset = t.space_8;
    let (preview_size, height) = card_dimensions(width, horizontal);
    let (slot, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, title));
    let active = response.hovered() || response.has_focus();
    let lift = ui
        .ctx()
        .animate_bool_with_time(response.id.with("lift"), active, 0.12);
    let rect = slot.translate(vec2(0.0, -t.space_2 * lift));
    ui.painter()
        .add(elevation(active).as_shape(rect, t.radius_xl));
    ui.painter().rect(
        rect,
        t.radius_xl,
        t.file_surface,
        Stroke::new(1.0, t.file_border.lerp_to_gamma(t.form_primary, lift)),
        egui::StrokeKind::Inside,
    );
    let stage = Rect::from_min_size(rect.min + vec2(inset, inset), preview_size);
    let text = if horizontal {
        Rect::from_min_max(
            pos2(stage.right() + t.space_14, stage.top()),
            pos2(rect.right() - t.space_14, stage.bottom()),
        )
    } else {
        Rect::from_min_max(
            pos2(rect.left() + t.space_14, stage.bottom() + t.space_10),
            rect.right_bottom() - vec2(t.space_14, t.space_10),
        )
    };
    ProjectCard {
        response: response.on_hover_cursor(egui::CursorIcon::PointingHand),
        stage,
        text,
    }
}

fn fit_preview(stage: Rect, size: egui::Vec2) -> Rect {
    if size.x <= 0.0 || size.y <= 0.0 || !size.is_finite() {
        return stage;
    }
    let scale = (stage.width() / size.x).min(stage.height() / size.y);
    Rect::from_center_size(stage.center(), size * scale)
}

fn preview(ui: &Ui, stage: Rect, texture: Option<Preview>, seed: usize, hub: bool) {
    if !ui.is_rect_visible(stage) {
        return;
    }
    let t = Tokens::get();
    let rounding = CornerRadius::same(t.radius_md);
    let painter = ui.painter();
    if let Some((id, size)) = texture {
        // Hub's ortho PNG already has an opaque slate surround. Continue it
        // through the inset and light the whole surface, including the margins.
        let studio = Color32::from_rgb(24, 28, 35);
        painter.rect_filled(stage, rounding, studio);
        let image = fit_preview(stage, size);
        painter.add(
            egui::epaint::RectShape::filled(image, rounding, Color32::WHITE)
                .with_texture(id, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0))),
        );
        if hub {
            // Grazing light over the entire stage avoids a hard transition
            // between the image background and the extra space at the sides.
            painter.add(egui::Shape::gradient_rect(
                stage.shrink(1.0),
                egui::Direction::TopDown,
                [
                    t.file_primary_ink.gamma_multiply(0.10),
                    Color32::TRANSPARENT,
                ],
            ));
        }
    } else {
        project_thumbnails::paint_pcb_placeholder(painter, stage, rounding, seed);
    }
    // Small registration marks are part of the frame, never the source image.
    let marks = if texture.is_some() {
        Color32::from_white_alpha(74)
    } else {
        t.text_dim.gamma_multiply(0.46)
    };
    for x in [-1.0, 1.0] {
        for y in [-1.0, 1.0] {
            let at = stage.center()
                + vec2(
                    x * (stage.width() * 0.5 - 8.0),
                    y * (stage.height() * 0.5 - 8.0),
                );
            let stroke = Stroke::new(1.0, marks);
            painter.line_segment([at, at - vec2(x * 5.0, 0.0)], stroke);
            painter.line_segment([at, at - vec2(0.0, y * 5.0)], stroke);
        }
    }
    painter.rect_stroke(
        stage,
        rounding,
        Stroke::new(1.0, t.file_border.gamma_multiply(0.62)),
        egui::StrokeKind::Inside,
    );
}

fn card_title(ui: &Ui, area: Rect, title: &str) {
    let t = Tokens::get();
    crate::kit::text::paint_line(
        ui,
        Rect::from_min_size(area.min, vec2(area.width(), 20.0)),
        title,
        type_face::semibold(t.font_heading),
        t.form_ink,
    );
}

fn featured_example_card(
    ui: &mut Ui,
    width: f32,
    card: &FeaturedExampleCard,
    thumbnail: Option<Preview>,
    horizontal: bool,
) -> egui::Response {
    let t = Tokens::get();
    let ProjectCard {
        response,
        stage,
        text,
    } = project_card(ui, width, &card.title, horizontal);
    preview(
        ui,
        stage,
        thumbnail,
        egui::Id::unique(&card.thumbnail_key).value() as usize,
        true,
    );
    let description = card.description.trim();
    let specs = [
        card.layers.map(|n| format!("{n}L")),
        card.part_count.map(|n| {
            if n == 1 {
                "1 part".to_owned()
            } else {
                format!("{n} parts")
            }
        }),
    ];
    let mut x = text.left();
    let mut tip = card.title.clone();
    let has_specs = specs.iter().any(Option::is_some);
    let rows = if horizontal {
        ((text.height() - 48.0) / 16.0).floor().clamp(0.0, 3.0) as usize
    } else {
        0
    };
    let detail = (!description.is_empty() && (rows > 0 || !has_specs)).then(|| {
        crate::kit::text::wrapped(
            ui,
            description,
            egui::FontId::proportional(t.font_body),
            t.form_dim,
            text.width(),
            rows.max(1),
        )
    });
    let content_h = 20.0
        + if has_specs { 26.0 } else { 0.0 }
        + detail.as_ref().map_or(0.0, |g| g.size().y + t.space_6);
    let top = text.top() + ((text.height() - content_h) * 0.5).max(0.0);
    card_title(ui, Rect::from_min_max(pos2(x, top), text.max), &card.title);
    for spec in specs.iter().flatten() {
        let galley = ui.painter().layout_no_wrap(
            spec.clone(),
            type_face::medium(t.font_caption),
            t.file_primary_ink,
        );
        let badge = Rect::from_min_size(
            pos2(x, top + 26.0),
            vec2(galley.size().x + t.space_14, 20.0),
        );
        if badge.right() <= text.right() {
            ui.painter().rect_filled(badge, t.radius_sm, t.file_primary);
            ui.painter().galley(
                badge.center() - galley.size() * 0.5,
                galley,
                t.file_primary_ink,
            );
            x = badge.right() + t.space_6;
        }
        tip.push_str(" · ");
        tip.push_str(spec);
    }
    if let Some(detail) = detail {
        let y = top + content_h - detail.size().y;
        ui.painter()
            .galley(pos2(text.left(), y), detail, t.form_dim);
    }
    if !description.is_empty() {
        tip.push('\n');
        tip.push_str(description);
    }
    response.on_hover_text(tip)
}

fn recent_project_card(
    ui: &mut Ui,
    width: f32,
    item: &RecentItem,
    age: &str,
    thumbnail: Option<Preview>,
) -> egui::Response {
    let t = Tokens::get();
    let ProjectCard {
        response,
        stage,
        mut text,
    } = project_card(ui, width, &item.title, width > 460.0);
    // Hash only the supplied bytes here. Canonicalization belongs to the worker.
    preview(
        ui,
        stage,
        thumbnail,
        egui::Id::unique(&item.path).value() as usize,
        false,
    );
    text.min.y = text.center().y - 23.0;
    card_title(ui, text, &item.title);
    let font = egui::FontId::proportional(t.font_body);
    let time = ui
        .painter()
        .layout_no_wrap(age.to_owned(), font.clone(), t.form_dim);
    let y = text.top() + 35.0;
    let time_x = text.right() - time.size().x;
    let room = (time_x - text.left() - t.space_10).max(1.0);
    ui.painter()
        .galley(pos2(time_x, y - time.size().y * 0.5), time, t.form_dim);
    let mut folder = crate::kit::text::one_line(ui, &item.folder, font.clone(), t.form_dim, room);
    if folder.elided
        && let Some((_, tail)) = item.folder.rsplit_once(['/', '\\'])
    {
        folder = crate::kit::text::one_line(ui, &format!("…/{tail}"), font, t.form_dim, room);
    }
    ui.painter().galley(
        pos2(text.left(), y - folder.size().y * 0.5),
        folder,
        t.form_dim,
    );
    response.on_hover_text(item.path.display().to_string())
}

fn first_board_guide_card(ui: &mut Ui, width: f32) -> egui::Response {
    let t = Tokens::get();
    let title = "First board in 5 steps";
    let ProjectCard {
        response,
        stage,
        text,
    } = project_card(ui, width, title, width > 460.0);
    preview(ui, stage, None, 0, false);
    let hint = "Place parts, wire nets, and inspect your PCB in 3D.";
    let lines = if width > 460.0 { 3 } else { 1 };
    let detail = crate::kit::text::wrapped(
        ui,
        hint,
        egui::FontId::proportional(t.font_body),
        t.form_dim,
        text.width(),
        lines,
    );
    let y = text.center().y - (26.0 + detail.size().y) * 0.5;
    card_title(
        ui,
        Rect::from_min_max(pos2(text.left(), y), text.max),
        title,
    );
    ui.painter()
        .galley(pos2(text.left(), y + 26.0), detail, t.form_dim);
    response.on_hover_text(format!("{title}\n{hint}"))
}

fn section_caption(ui: &mut Ui, label: &str) {
    let t = Tokens::get();
    ui.add(
        egui::Label::new(
            RichText::new(label)
                .font(type_face::semibold(t.font_caption))
                .extra_letter_spacing(0.7)
                .color(t.form_dim),
        )
        .selectable(false),
    );
}

fn start_action_row(
    ui: &mut Ui,
    icon: &str,
    title: &str,
    shortcut: Option<&str>,
    height: f32,
) -> egui::Response {
    let t = Tokens::get();
    let width = ui.available_width().max(120.0);
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    let hovered = response.hovered() || response.has_focus();
    let fill = if hovered {
        t.file_primary
    } else {
        t.file_surface
    };
    let border = if hovered {
        t.form_primary
    } else {
        t.file_border
    };
    ui.painter().rect(
        rect,
        t.radius_lg,
        fill,
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );
    let icon_rect = Rect::from_center_size(
        pos2(rect.left() + t.space_16 + 9.0, rect.center().y),
        vec2(18.0, 18.0),
    );
    let icon_opacity = if hovered { 1.0 } else { 0.9 };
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
        ui.painter().rect_filled(
            Rect::from_min_size(key_pos, key_galley.size()).expand2(vec2(t.space_4, t.space_2)),
            t.radius_sm,
            t.panel_header,
        );
        ui.painter().galley(key_pos, key_galley, t.text_dim);
    }

    let text_left = icon_rect.right() + t.space_10;
    let text_ink = t.text;
    let title_galley = crate::kit::text::one_line(
        ui,
        title,
        type_face::medium(t.font_button),
        text_ink,
        (text_right - text_left).max(20.0),
    );
    ui.painter().galley(
        pos2(text_left, rect.center().y - title_galley.size().y * 0.5),
        title_galley,
        text_ink,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, title));
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

fn starter_chip(ui: &mut Ui, label: &str, index: usize) -> egui::Response {
    let t = Tokens::get();
    let font = type_face::medium(t.font_body);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, t.form_ink);
    let size = vec2(
        galley.size().x + t.space_24 + t.space_16,
        t.control_height + t.space_2,
    );
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let hovered = response.hovered() || response.has_focus();
    let fill = if hovered {
        t.file_primary
    } else {
        t.file_surface
    };
    let border = if hovered {
        t.form_primary
    } else {
        t.file_border
    };
    ui.painter().rect(
        rect,
        t.radius_xl,
        fill,
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );
    let center = pos2(rect.left() + t.space_14, rect.center().y);
    let pen = Stroke::new(1.4, t.form_primary);
    // A waveform, a power bolt and a motor winding, all in the same footprint.
    match index {
        0 => {
            let path = [
                (-6.0, 1.0),
                (-3.0, 1.0),
                (-1.0, -5.0),
                (1.0, 5.0),
                (3.0, -1.0),
                (6.0, -1.0),
            ];
            ui.painter().add(egui::Shape::line(
                path.map(|(x, y)| center + vec2(x, y)).to_vec(),
                pen,
            ));
        }
        1 => {
            let path = [
                (2.0, -6.0),
                (-4.0, 1.0),
                (1.0, 1.0),
                (-2.0, 6.0),
                (4.0, -1.0),
                (-1.0, -1.0),
                (2.0, -6.0),
            ];
            ui.painter().add(egui::Shape::line(
                path.map(|(x, y)| center + vec2(x, y)).to_vec(),
                pen,
            ));
        }
        _ => {
            ui.painter().circle_stroke(center, 5.0, pen);
            ui.painter().circle_filled(center, 1.7, t.form_primary);
        }
    }
    ui.painter().galley(
        pos2(
            rect.left() + t.space_24 + t.space_4,
            center.y - galley.size().y * 0.5,
        ),
        galley,
        t.form_ink,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn quiet_link_button(ui: &mut Ui, label: &str) -> egui::Response {
    let t = Tokens::get();
    let font = type_face::medium(t.font_body);
    let galley = crate::kit::text::one_line(
        ui,
        label,
        font,
        t.form_dim,
        (ui.available_width() - t.space_10).max(1.0),
    );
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
    fn hub_previews_fit_the_complete_image_without_stretching() {
        let stage = Rect::from_min_size(pos2(40.0, 12.0), vec2(240.0, 150.0));
        for (size, expected) in [
            (vec2(960.0, 720.0), vec2(200.0, 150.0)),
            (vec2(240.0, 480.0), vec2(75.0, 150.0)),
            (vec2(800.0, 200.0), vec2(240.0, 60.0)),
            (vec2(640.0, 400.0), stage.size()),
        ] {
            let fitted = fit_preview(stage, size);
            assert_eq!(fitted.center(), stage.center());
            assert_eq!(fitted.size(), expected);
        }
    }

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
            ax.texts.iter().any(|t| t == "4L") && ax.texts.iter().any(|t| t == "24 parts"),
            "featured card should show layer and part count badge: {:?}",
            ax.texts
        );
        let sample = ax.app.project_sync.featured_examples[0].clone();
        for (theme, size) in [
            (egui::Theme::Light, vec2(1280.0, 800.0)),
            (egui::Theme::Dark, vec2(3840.0, 2160.0)),
        ] {
            ax.theme = Some(theme);
            ax.window = size;
            for count in 1..=3 {
                ax.app.project_sync.featured_examples = vec![sample.clone(); count];
                ax.settle();
                let cards = ax.all(Role::Button, "USB-C Sensor Node");
                assert_eq!(cards.len(), count);
                for card in &cards {
                    assert!(card.rect.left() >= 0.0 && card.rect.right() <= size.x);
                    assert!(card.rect.height() > 80.0);
                }
                for pair in cards.windows(2) {
                    assert!(!pair[0].rect.intersects(pair[1].rect));
                }
            }
        }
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

        // Close Settings: with a brief typed and AI still unconfigured, the CTA
        // clearly labels itself "Open blank schematic" and preserves the brief
        // in an unsent Assistant draft (`F20`).
        ax.app.settings_window.toggle();
        ax.settle();
        ax.click(Role::Button, "Open blank schematic")?;
        ax.settle();
        assert_eq!(ax.app.stage, WorkspaceStage::Project);
        assert_eq!(ax.app.workspace, Workspace::Schematic);
        assert!(ax.app.help.open);
        assert!(
            ax.app
                .assistant
                .composer
                .contains("ESP32-S3 USB-C sensor node"),
            "Home brief should be preserved as an unsent Assistant draft: {:?}",
            ax.app.assistant.composer
        );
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
            assert!(ax.find(Role::Button, "Open another project…").is_err());
            assert_eq!(ax.all(Role::Button, "Open project…").len(), 1);
            assert!(ax.find(Role::Button, "Attach").is_ok());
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
        let start_y = ax.find(Role::Label, "QUICK ACTIONS")?.rect.center().y;
        let recent_y = ax.find(Role::Label, "RECENT PROJECTS")?.rect.center().y;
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
