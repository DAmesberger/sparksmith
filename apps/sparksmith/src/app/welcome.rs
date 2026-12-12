//! First-launch studio landing screen and bundled example lookup.
//!
//! Shown centered over the empty canvas on a plain startup (no file argument,
//! no crash recovery, no edits yet): clean brand header with truthful online /
//! offline status, hero AI prompt bar with `Guided` / `Full Auto` mode toggle,
//! 3 structured visual action cards, recent projects list, and compact footer.
use crate::assistant::AssistantMode;
use crate::shell;
use egui::{Rect, RichText, Stroke, vec2};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button, Container, type_face};
use std::path::PathBuf;
use std::sync::OnceLock;

/// Relative path from the shipped library's parent folder (`<repo>/`,
/// `<prefix>/share/sparksmith/`, `<dir>/`, or `Contents/Resources/`).
const EXAMPLE_REL: &str = "examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith";

const LOGO_PNG: &[u8] = include_bytes!("../../assets/sparksmith-icon.png");
const LOGO_SIZE: f32 = 44.0;
const LOGO_TEXTURE_ID: &str = "sparksmith-welcome-logo";
const PROMPT_DATA_ID: &str = "sparksmith-welcome-prompt-text";
const PROMPT_EDIT_ID: &str = "sparksmith-welcome-prompt-edit";
const FIT_DATA_ID: &str = "sparksmith-welcome-fit";
/// The most recent projects the card lists.
const MAX_RECENT: usize = 4;

/// The card's body as the last frame laid it out: everything but the
/// recent list, the list's heading and one row's height.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Fit {
    fixed: f32,
    head: f32,
    row: f32,
}

/// Starter prompt chips shown beneath the hero prompt bar.
const STARTER_PROMPTS: [(&str, &str); 3] = [
    (
        "ESP32-S3 USB-C sensor node",
        "Design a 4-layer ESP32-S3 USB-C sensor node with 3.3V buck regulator, ESD protection on USB_D+/D-, I2C BME280 header, and mounting holes.",
    ),
    (
        "USB-C PD 20V supply",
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

/// Locate the bundled ESP32-S31 example project alongside the shipped library.
pub(crate) fn example_board_path() -> Option<PathBuf> {
    let library = sparksmith_io::shipped::ShippedLibrary::locate().ok()?;
    let root = library.root().parent()?;
    let path = root.join(EXAMPLE_REL);
    path.is_file().then_some(path)
}

/// Account & balance state shown in the landing screen header.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct AccountState {
    /// Handle (e.g. `"@alice"`) when connected and signed in; `None` when signed out.
    pub signed_in_handle: Option<String>,
    /// Formatted Sparksmith AI credit balance (e.g. `"€18.42"`), when fetched.
    pub balance_label: Option<String>,
    /// Recent projects to show in the compact recent list (up to 4).
    pub recent: Vec<crate::recent_projects::RecentItem>,
}

/// What the user chose on the welcome landing screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Choice {
    /// Start `build-board` with an optional pre-filled board description.
    BuildBoardWithAi {
        prompt: String,
    },
    OpenExample,
    FirstBoardGuide,
    OpenProject,
    OpenRecent(PathBuf),
    SignInAccount,
    BrowseHub,
    ConnectAi,
    SetMode(AssistantMode),
    Dismiss,
}

/// Render the centered studio landing screen over `canvas`.
pub(super) fn show(
    ctx: &egui::Context,
    canvas: Rect,
    has_example: bool,
    account: &AccountState,
    mode: AssistantMode,
) -> Option<Choice> {
    if canvas.width() < 320.0 || canvas.height() < 260.0 {
        return None;
    }
    let width = (canvas.width() - 40.0).clamp(320.0, 720.0);
    let t = Tokens::get();
    // The card fits its content as the last frame measured it; the recent
    // list gives up rows before the footer is cut (beta.2 QA S1-02).
    let fit_id = egui::Id::unique(FIT_DATA_ID);
    let fit = ctx.data(|d| d.get_temp::<Fit>(fit_id));
    let room = (canvas.height() - 32.0).max(260.0);
    let available = account.recent.iter().filter(|item| item.available).count();
    let (recent_rows, height) = fit_card(fit, room, available.min(MAX_RECENT), card_overhead());
    let rect = Rect::from_center_size(canvas.center(), vec2(width, height));
    let mut choice = None;
    let mut measured = Fit::default();

    let prompt_data_id = egui::Id::unique(PROMPT_DATA_ID);
    let mut prompt_text: String = ctx
        .data(|d| d.get_temp::<String>(prompt_data_id))
        .unwrap_or_default();

    shell::card(
        ctx,
        "welcome-start",
        rect,
        None,
        |_| {},
        |ui| {
            let top = ui.min_rect().top();
            let inner_w = ui.available_width().max(240.0);
            ui.set_width(inner_w);
            ui.set_max_width(inner_w);

            // 1. Clean Studio Header: logo + brand on left, truthful status on right.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = vec2(t.space_12, t.space_4);
                if let Some(texture) = logo_texture(ctx) {
                    ui.add(
                        egui::Image::new((texture.id(), vec2(LOGO_SIZE, LOGO_SIZE)))
                            .alt_text("Sparksmith logo"),
                    );
                }
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = t.space_2;
                    ui.add(
                        egui::Label::new(
                            RichText::new("Sparksmith")
                                .font(type_face::semibold(t.font_title))
                                .color(t.text),
                        )
                        .truncate(),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new("Parametric 3D-native PCB design")
                                .size(t.font_small)
                                .color(t.text_dim),
                        )
                        .truncate(),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(handle) = &account.signed_in_handle {
                        let status = match &account.balance_label {
                            Some(bal) => format!("{handle} · Sparksmith AI {bal}"),
                            None => format!("{handle} · Connected"),
                        };
                        ui.add(
                            egui::Label::new(
                                RichText::new(status)
                                    .font(type_face::medium(t.font_small))
                                    .color(t.accent),
                            )
                            .truncate(),
                        );
                    } else {
                        if ui_kit::button(ui, "Sign in", Button::Small).clicked() {
                            choice = Some(Choice::SignInAccount);
                        }
                        ui.add(
                            egui::Label::new(
                                RichText::new("Works 100% offline")
                                    .size(t.font_small)
                                    .color(t.text_dim),
                            )
                            .truncate(),
                        );
                    }
                });
            });

            ui.add_space(t.space_12);

            // 2. Hero Direct Prompt Bar + Guided / Full Auto mode selector + Starter Chips.
            let hero_frame = egui::Frame::NONE
                .fill(t.input_fill())
                .stroke(Stroke::new(1.0, t.border))
                .corner_radius(t.radius_md)
                .inner_margin(egui::Margin::same(t.space_10 as i8));
            Container::show_backing(ui, hero_frame, |ui| {
                let hero_w = (ui.available_width()).max(200.0);
                ui.set_width(hero_w);
                ui.set_max_width(hero_w);
                ui.spacing_mut().item_spacing.y = t.space_8;

                let edit_id = egui::Id::unique(PROMPT_EDIT_ID);
                let edit = egui::TextEdit::singleline(&mut prompt_text)
                    .id(edit_id)
                    .hint_text("Describe the board you want to design…")
                    .desired_width(ui.available_width())
                    .char_limit(1024);
                let resp = ui.add(edit);
                let enter_pressed = resp.lost_focus()
                    && ui.input(|i| {
                        i.events.iter().any(|ev| {
                            matches!(
                                ev,
                                egui::Event::Key {
                                    key: egui::Key::Enter,
                                    pressed: true,
                                    modifiers,
                                    ..
                                } if !modifiers.any()
                            )
                        })
                    });

                if enter_pressed {
                    choice = Some(Choice::BuildBoardWithAi {
                        prompt: prompt_text.trim().to_owned(),
                    });
                }

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = t.space_6;
                    for option in AssistantMode::ALL {
                        let active = mode == option;
                        let style = if active {
                            Button::SmallSelected
                        } else {
                            Button::Small
                        };
                        if ui_kit::button(ui, option.label(), style).clicked() && !active {
                            choice = Some(Choice::SetMode(option));
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui_kit::button(ui, "Start building →", Button::Primary)
                            .on_hover_text(
                                "Open the 6-stage AI board workflow: requirements, schematic, floorplan, placement, SparkRoute, and fab",
                            )
                            .clicked()
                        {
                            choice = Some(Choice::BuildBoardWithAi {
                                prompt: prompt_text.trim().to_owned(),
                            });
                        }
                    });
                });

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(t.space_6, t.space_4);
                    for (chip_label, full_prompt) in STARTER_PROMPTS {
                        if ui_kit::button(ui, chip_label, Button::Small).clicked() {
                            prompt_text = full_prompt.to_owned();
                            choice = Some(Choice::BuildBoardWithAi {
                                prompt: full_prompt.to_owned(),
                            });
                        }
                    }
                });
            });

            ui.add_space(t.space_12);

            // 3. Clean 3-Column Visual Action Cards (Blank Board, ESP32-S31 Example, Open & Hub).
            let gap = t.space_8;
            let cols = if inner_w >= 520.0 { 3usize } else { 1usize };
            let card_w = if cols == 3 {
                ((inner_w - gap * 2.0) / 3.0).floor().max(120.0)
            } else {
                inner_w
            };
            let card_h = 92.0;

            let draw_cards = |ui: &mut egui::Ui, choice: &mut Option<Choice>| {
                if action_surface_card(
                    ui,
                    card_w,
                    card_h,
                    "Blank Board",
                    "Start an empty schematic & PCB",
                    true,
                )
                .clicked()
                {
                    *choice = Some(Choice::Dismiss);
                }

                if action_surface_card(
                    ui,
                    card_w,
                    card_h,
                    "ESP32-S31 Example",
                    "4-layer USB-C board · Floorplan & 3D ready",
                    has_example,
                )
                .clicked()
                    && has_example
                {
                    *choice = Some(Choice::OpenExample);
                }

                // Card 3: Open & Hub (with crisp compact actions inside a matching surface card).
                let frame = egui::Frame::NONE
                    .fill(t.panel_header)
                    .stroke(Stroke::new(1.0, t.border))
                    .corner_radius(t.radius_md)
                    .inner_margin(egui::Margin::same(t.space_8 as i8));
                Container::show_backing(ui, frame, |ui| {
                    let inner = (card_w - 2.0 * t.space_8 - 2.0).max(80.0);
                    ui.vertical(|ui| {
                        ui.set_width(inner);
                        ui.set_max_width(inner);
                        ui.set_min_height((card_h - 2.0 * t.space_8 - 2.0).max(40.0));
                        ui.spacing_mut().item_spacing.y = t.space_4;
                        ui.add(
                            egui::Label::new(
                                RichText::new("Open & Hub")
                                    .font(type_face::semibold(t.font_label))
                                    .color(t.text),
                            )
                            .truncate(),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new("Local project, Hub, or 5-step guide")
                                    .size(t.font_small)
                                    .color(t.text_dim),
                            )
                            .wrap(),
                        );
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(t.space_4, t.space_4);
                            if ui_kit::button(ui, "Open…", Button::Small).clicked() {
                                *choice = Some(Choice::OpenProject);
                            }
                            if account.signed_in_handle.is_some()
                                && ui_kit::button(ui, "Browse Hub…", Button::Small).clicked()
                            {
                                *choice = Some(Choice::BrowseHub);
                            }
                            if ui_kit::button(ui, "5-step guide", Button::Small).clicked() {
                                *choice = Some(Choice::FirstBoardGuide);
                            }
                        });
                    });
                });
            };

            if cols == 3 {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    draw_cards(ui, &mut choice);
                });
            } else {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = gap;
                    draw_cards(ui, &mut choice);
                });
            }

            // 4. Compact Recent Projects list (when any recent projects exist).
            let recent_visible: Vec<&crate::recent_projects::RecentItem> = account
                .recent
                .iter()
                .filter(|item| item.available)
                .take(recent_rows)
                .collect();
            let before_recent = ui.cursor().top();
            if !recent_visible.is_empty() {
                ui.add_space(t.space_10);
                ui.add(egui::Label::new(
                    RichText::new("Recent projects")
                        .font(type_face::semibold(t.font_small))
                        .color(t.text_dim),
                ));
                ui.add_space(t.space_4);
                let head_end = ui.cursor().top();
                measured.head = head_end - before_recent;
                for item in &recent_visible {
                    let row = recent_row(ui, &item.label, &item.path);
                    if row.clicked() {
                        choice = Some(Choice::OpenRecent(item.path.clone()));
                    }
                }
                measured.row = (ui.cursor().top() - head_end) / recent_visible.len() as f32;
            }
            let recent_h = ui.cursor().top() - before_recent;

            // 5. Subtle footer shortcuts + AI provider link.
            ui.add_space(t.space_10);
            let palette_key = if cfg!(target_os = "macos") {
                "⌘P"
            } else {
                "Ctrl+P"
            };
            ui.horizontal(|ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{palette_key} Commands  ·  F1 Help"))
                            .size(t.font_small)
                            .color(t.text_dim),
                    )
                    .truncate(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui_kit::button(ui, "AI Provider…", Button::Ghost).clicked() {
                        choice = Some(Choice::ConnectAi);
                    }
                });
            });
            measured.fixed = ui.min_rect().bottom() - top - recent_h;
        },
    );
    if measured.fixed > 0.0 {
        if measured.row <= 0.0 {
            measured.head = fit.map_or(0.0, |f| f.head);
            measured.row = fit.map_or(0.0, |f| f.row);
        }
        if fit != Some(measured) {
            ctx.request_repaint();
        }
        ctx.data_mut(|d| d.insert_temp(fit_id, measured));
    }

    if matches!(choice, Some(Choice::BuildBoardWithAi { .. })) {
        ctx.data_mut(|d| d.remove_temp::<String>(prompt_data_id));
    } else {
        ctx.data_mut(|d| d.insert_temp(prompt_data_id, prompt_text));
    }

    choice
}

/// The card's own height around its body: the frame's margins and the
/// scroll area's reserve in [`shell::card`] (it keeps room for a header).
fn card_overhead() -> f32 {
    let t = Tokens::get();
    8.0 + t.form_header_height + t.space_8 + t.space_16 + t.space_4 + t.space_8 + t.space_4
}

/// How many recent rows show and how tall the card is: every row while the
/// card fits in `room`, else as many as fit with the footer still shown. A
/// card not measured yet takes the most rows and the most room.
fn fit_card(fit: Option<Fit>, room: f32, recent: usize, overhead: f32) -> (usize, f32) {
    let Some(fit) = fit else {
        return (recent, room);
    };
    let total = |rows: usize| {
        let list = if rows == 0 {
            0.0
        } else {
            fit.head + fit.row * rows as f32
        };
        fit.fixed + list + overhead
    };
    let rows = (0..=recent)
        .rev()
        .find(|rows| total(*rows) <= room)
        .unwrap_or(0);
    (rows, total(rows).clamp(260.0_f32.min(room), room))
}

/// Bordered clickable visual action card with title + concise 1-line subtitle.
fn action_surface_card(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    title: &str,
    subtitle: &str,
    enabled: bool,
) -> egui::Response {
    let t = Tokens::get();
    let (rect, response) = ui.allocate_exact_size(
        vec2(width, height),
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    let fill = if !enabled {
        t.panel
    } else if response.hovered() || response.has_focus() {
        t.hover
    } else {
        t.panel_header
    };
    let border = if enabled && (response.hovered() || response.has_focus()) {
        t.form_primary
    } else {
        t.border
    };
    ui.painter().rect(
        rect,
        t.radius_md,
        fill,
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );

    let inner = rect.shrink(t.space_10);
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    child.spacing_mut().item_spacing.y = t.space_4;
    let title_ink = if enabled { t.text } else { t.text_dim };
    child.add(
        egui::Label::new(
            RichText::new(title)
                .font(type_face::semibold(t.font_label))
                .color(title_ink),
        )
        .selectable(false)
        .truncate(),
    );
    child.add(
        egui::Label::new(RichText::new(subtitle).size(t.font_small).color(t.text_dim))
            .selectable(false)
            .wrap(),
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, title));
    response
}

fn recent_row(ui: &mut egui::Ui, label: &str, path: &std::path::Path) -> egui::Response {
    let t = Tokens::get();
    let width = ui.available_width().max(120.0);
    let (rect, response) =
        ui.allocate_exact_size(vec2(width, t.control_height), egui::Sense::click());
    if response.hovered() || response.has_focus() {
        ui.painter().rect_filled(rect, t.radius_sm, t.hover);
    }
    let inner = rect.shrink2(vec2(t.space_8, 0.0));
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    child.add(
        egui::Label::new(
            RichText::new(label)
                .font(type_face::medium(t.font_small))
                .color(t.text),
        )
        .selectable(false)
        .truncate(),
    );
    if let Some(parent) = path.parent() {
        let dir = parent.display().to_string();
        child.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add(
                egui::Label::new(RichText::new(dir).size(t.font_small).color(t.text_dim))
                    .selectable(false)
                    .truncate(),
            );
        });
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::ax_harness::{Ax, Fallible};
    use crate::file_ui;
    use crate::shell::Workspace;
    use egui::accesskit::Role;

    #[test]
    fn welcome_card_opens_bundled_example_as_untitled_copy() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        assert!(
            example_board_path().is_some(),
            "bundled ESP32-S31 example should be found alongside the shipped library"
        );
        let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Pcb)?;
        ax.app.welcome = Some(ax.app.engine.revision());
        ax.settle();
        assert!(ax.find(Role::Button, "ESP32-S31 Example").is_ok());
        ax.click(Role::Button, "ESP32-S31 Example")?;
        ax.until("the example board loaded", |ax| {
            ax.app.engine.project().instances.len() >= 10
        })?;
        assert!(
            ax.app.welcome.is_none(),
            "welcome card dismisses after opening example"
        );
        assert!(
            ax.app.files.path().is_none(),
            "example opens as an untitled copy so saving prompts Save As"
        );
        Ok(())
    }

    #[test]
    fn welcome_card_build_board_opens_assistant_with_workflow_card() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Pcb)?;
        ax.app.welcome = Some(ax.app.engine.revision());
        ax.settle();
        assert!(ax.find(Role::Button, "Start building →").is_ok());
        ax.click(Role::Button, "Start building →")?;
        ax.settle();
        assert!(ax.app.welcome.is_none());
        assert!(ax.app.assistant.open);
        assert!(!ax.app.assistant.folded);
        Ok(())
    }

    #[test]
    fn welcome_card_first_board_guide_switches_to_schematic_and_opens_help() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Pcb)?;
        ax.app.welcome = Some(ax.app.engine.revision());
        ax.settle();
        ax.click(Role::Button, "5-step guide")?;
        assert!(ax.app.welcome.is_none());
        assert_eq!(ax.app.workspace, Workspace::Schematic);
        assert!(ax.app.help.open);
        Ok(())
    }

    #[test]
    fn welcome_card_dismisses_to_empty_board() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Pcb)?;
        ax.app.welcome = Some(ax.app.engine.revision());
        ax.settle();
        ax.click(Role::Button, "Blank Board")?;
        assert!(ax.app.welcome.is_none());
        assert!(ax.find(Role::Button, "Blank Board").is_err());
        Ok(())
    }

    #[test]
    fn welcome_logo_decodes_with_transparent_corners_and_renders() -> Fallible {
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
        ax.app.welcome = Some(ax.app.engine.revision());
        ax.settle();
        assert!(
            ax.find(Role::Image, "Sparksmith logo").is_ok(),
            "welcome card should render the Sparksmith logo image"
        );
        assert!(
            ax.all(Role::Label, "Sparksmith").len() >= 2,
            "welcome card should render the Sparksmith heading alongside the app bar"
        );
        assert!(
            ax.find(Role::Label, "Parametric 3D-native PCB design")
                .is_ok(),
            "welcome card should show the Parametric 3D-native PCB design subtitle"
        );
        Ok(())
    }

    #[test]
    fn welcome_card_signed_out_shows_offline_status_and_sign_in() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Pcb)?;
        ax.app.project_sync.set_test_signed_in_handle(None);
        ax.app.welcome = Some(ax.app.engine.revision());
        ax.settle();

        assert!(
            ax.find(Role::Label, "Works 100% offline").is_ok(),
            "signed-out landing screen should show Works 100% offline"
        );
        let welcome_sign_in = ax
            .all(Role::Button, "Sign in")
            .into_iter()
            .find(|node| node.rect.top() > 50.0)
            .map(|node| node.center());
        let Some(pos) = welcome_sign_in else {
            return Err("signed-out landing screen should offer Sign in".into());
        };
        assert!(
            ax.find(Role::Button, "Browse Hub…").is_err(),
            "Browse Hub should only show when signed in"
        );

        ax.click_at(pos);
        assert!(ax.app.welcome.is_none());
        assert!(
            ax.app.project_sync.is_open(),
            "clicking Sign in should open the sign-in flow"
        );
        Ok(())
    }

    #[test]
    fn welcome_card_signed_in_shows_handle_without_offline_contradiction() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Pcb)?;
        ax.app
            .project_sync
            .set_test_signed_in_handle(Some("@alice".into()));
        ax.app.welcome = Some(ax.app.engine.revision());
        ax.settle();

        assert!(
            ax.find(Role::Label, "Works 100% offline").is_err(),
            "signed-in landing screen must not contradict handle status with offline badge"
        );
        assert!(
            ax.find_prefix(Role::Label, "@alice ·").is_ok(),
            "signed-in landing screen should show @alice status badge"
        );
        assert!(
            ax.find(Role::Button, "Browse Hub…").is_ok(),
            "signed-in landing screen should offer Browse Hub…"
        );
        assert!(
            ax.find(Role::Button, "Sign in").is_err(),
            "signed-in landing screen should not show Sign in button"
        );

        ax.click(Role::Button, "Browse Hub…")?;
        assert!(ax.app.welcome.is_none());
        assert!(ax.app.project_sync.is_open());
        assert!(ax.app.project_sync.is_browsing_hub());
        Ok(())
    }
    /// Beta.2 QA S1-02: with Recent populated, the footer and its "AI
    /// Provider…" button stay inside the card; on a short canvas the recent
    /// list shows fewer rows instead of pushing the footer out of view.
    #[test]
    fn welcome_footer_stays_inside_the_card_with_recent_projects() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let recent: Vec<crate::recent_projects::RecentItem> = (0..6)
            .map(|i| crate::recent_projects::RecentItem {
                path: PathBuf::from(format!("/tmp/qa-recent/board-{i}.sparksmith")),
                label: format!("board-{i} · /tmp/qa-recent"),
                available: true,
            })
            .collect();
        let account = AccountState {
            recent,
            ..AccountState::default()
        };
        for canvas_h in [596.0_f32, 520.0, 900.0] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let canvas = Rect::from_min_size(egui::pos2(300.0, 160.0), vec2(900.0, canvas_h));
            let mut last = None;
            for _ in 0..4 {
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1600.0, 1100.0))),
                    ..Default::default()
                };
                last = Some(crate::test_frame::run(&ctx, input, |ui| {
                    show(ui.ctx(), canvas, true, &account, AssistantMode::Guided);
                }));
            }
            let update = last
                .and_then(|out| out.platform_output.accesskit_update)
                .ok_or("no accessibility tree")?;
            let nodes = crate::app::ax_harness::nodes(&update);
            let button = nodes
                .iter()
                .find(|n| n.role == Role::Button && n.name == "AI Provider…")
                .ok_or("no AI Provider… button")?;
            let card = ctx
                .memory(|m| m.area_rect(egui::Id::unique("welcome-start")))
                .ok_or("no welcome card")?;
            assert!(
                button.rect.bottom() <= card.bottom() - 4.0,
                "canvas {canvas_h}: AI Provider… {:?} is cut by the card {card:?}",
                button.rect
            );
            assert!(
                card.bottom() <= canvas.bottom(),
                "canvas {canvas_h}: card {card:?}"
            );
            let rows = nodes
                .iter()
                .filter(|n| n.role == Role::Button && n.name.starts_with("board-"))
                .count();
            if canvas_h >= 900.0 {
                assert_eq!(rows, MAX_RECENT, "a tall canvas lists every recent row");
            } else {
                assert!(rows >= 1, "canvas {canvas_h}: some recent rows still show");
            }
        }
        Ok(())
    }
}
