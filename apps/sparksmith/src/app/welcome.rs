//! First-launch welcome card and bundled example lookup.
//!
//! Shown centered over the empty canvas on a plain startup (no file argument,
//! no crash recovery, no edits yet) so a first-time user can open the bundled
//! ESP32-S31 example board, jump into the 5-step first-board guide, open an
//! existing project, or dismiss to the empty canvas.
use crate::shell;
use egui::{Rect, RichText, vec2};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button, type_face};
use std::path::PathBuf;
use std::sync::OnceLock;

/// Relative path from the shipped library's parent folder (`<repo>/`,
/// `<prefix>/share/sparksmith/`, `<dir>/`, or `Contents/Resources/`).
const EXAMPLE_REL: &str = "examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith";

const LOGO_PNG: &[u8] = include_bytes!("../../assets/sparksmith-icon.png");
const LOGO_SIZE: f32 = 56.0;
const LOGO_TEXTURE_ID: &str = "sparksmith-welcome-logo";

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

/// Optional account state shown on the welcome card.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct AccountState {
    /// Handle (e.g. `"@alice"`) or label when connected and signed in; `None`
    /// when signed out or offline.
    pub signed_in_handle: Option<String>,
}

/// What the user chose on the welcome card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Choice {
    BuildBoardWithAi,
    OpenExample,
    FirstBoardGuide,
    OpenProject,
    SignInAccount,
    BrowseHub,
    ConnectAi,
    Dismiss,
}

/// Render the centered welcome card over `canvas`.
pub(super) fn show(
    ctx: &egui::Context,
    canvas: Rect,
    has_example: bool,
    account: &AccountState,
) -> Option<Choice> {
    if canvas.width() < 260.0 || canvas.height() < 220.0 {
        return None;
    }
    let width = (canvas.width() - 32.0).clamp(260.0, 480.0);
    let height = (canvas.height() - 32.0).clamp(220.0, 430.0);
    let rect = Rect::from_center_size(canvas.center(), vec2(width, height));
    let t = Tokens::get();
    let mut choice = None;
    shell::card(
        ctx,
        "welcome-start",
        rect,
        None,
        |_| {},
        |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = vec2(t.space_12, t.space_4);
                if let Some(texture) = logo_texture(ctx) {
                    ui.add(
                        egui::Image::new((texture.id(), vec2(LOGO_SIZE, LOGO_SIZE)))
                            .alt_text("Sparksmith logo"),
                    );
                }
                ui.vertical(|ui| {
                    ui.add_space(t.space_6);
                    ui.add(
                        egui::Label::new(
                            RichText::new("Welcome to Sparksmith")
                                .font(type_face::semibold(t.font_title))
                                .color(t.text),
                        )
                        .wrap(),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new("Offline · no account required")
                                .size(t.font_small)
                                .color(t.text_dim),
                        )
                        .wrap(),
                    );
                    if let Some(handle) = &account.signed_in_handle {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("{handle} · Connected"))
                                    .size(t.font_small)
                                    .color(t.accent),
                            )
                            .wrap(),
                        );
                    }
                });
            });
            ui.add_space(t.space_8);
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Start a guided 6-stage AI PCB build from scratch, open the bundled \
                         4-layer ESP32-S31 example, or follow the offline 5-step guide.",
                    )
                    .color(t.text_dim),
                )
                .wrap(),
            );
            ui.add_space(t.space_12);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(t.space_8, t.space_8);
                if ui_kit::button(ui, "Build a PCB with AI", Button::Primary)
                    .on_hover_text(
                        "Open the guided 6-stage AI workflow: requirements, schematic, floorplan, \
                         3-option placement, SparkRoute autorouting, and fab export",
                    )
                    .clicked()
                {
                    choice = Some(Choice::BuildBoardWithAi);
                }
                if has_example
                    && ui_kit::button(ui, "Open ESP32-S31 example", Button::Normal).clicked()
                {
                    choice = Some(Choice::OpenExample);
                }
                if ui_kit::button(ui, "Make your first board", Button::Normal).clicked() {
                    choice = Some(Choice::FirstBoardGuide);
                }
                if ui_kit::button(ui, "Open project…", Button::Normal).clicked() {
                    choice = Some(Choice::OpenProject);
                }
                if account.signed_in_handle.is_some() {
                    if ui_kit::button(ui, "Open / Remix from Hub…", Button::Normal).clicked() {
                        choice = Some(Choice::BrowseHub);
                    }
                } else if ui_kit::button(ui, "Sign in to Sparksmith (optional)", Button::Normal)
                    .clicked()
                {
                    choice = Some(Choice::SignInAccount);
                }
                if ui_kit::button(ui, "Connect AI (optional)", Button::Normal).clicked() {
                    choice = Some(Choice::ConnectAi);
                }
            });
            ui.add_space(t.space_12);
            let palette_key = if cfg!(target_os = "macos") {
                "⌘P"
            } else {
                "Ctrl+P"
            };
            ui.add(
                egui::Label::new(
                    RichText::new(format!(
                        "Layout / Floorplan / 3D   ·   {palette_key}  Commands   ·   F1  Offline help"
                    ))
                    .size(t.font_small)
                    .color(t.text_dim),
                )
                .wrap(),
            );
            ui.add_space(t.space_8);
            if ui_kit::button(ui, "Start with empty board", Button::Ghost).clicked() {
                choice = Some(Choice::Dismiss);
            }
        },
    );
    choice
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
        assert!(ax.find(Role::Button, "Open ESP32-S31 example").is_ok());
        ax.click(Role::Button, "Open ESP32-S31 example")?;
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
        assert!(ax.find(Role::Button, "Build a PCB with AI").is_ok());
        ax.click(Role::Button, "Build a PCB with AI")?;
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
        ax.click(Role::Button, "Make your first board")?;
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
        ax.click(Role::Button, "Start with empty board")?;
        assert!(ax.app.welcome.is_none());
        assert!(ax.find(Role::Button, "Start with empty board").is_err());
        Ok(())
    }

    #[test]
    fn welcome_logo_decodes_with_transparent_corners_and_renders() -> Fallible {
        let Some(image) = decoded_logo() else {
            return Err("welcome logo PNG failed to decode".into());
        };
        assert_eq!(image.size, [256, 256]);
        let [w, h] = image.size;
        assert_eq!(
            image.pixels[0].a(),
            0,
            "top-left corner outside squircle should be transparent"
        );
        assert_eq!(
            image.pixels[w - 1].a(),
            0,
            "top-right corner outside squircle should be transparent"
        );
        assert_eq!(
            image.pixels[(h - 1) * w].a(),
            0,
            "bottom-left corner outside squircle should be transparent"
        );
        assert_eq!(
            image.pixels[h * w - 1].a(),
            0,
            "bottom-right corner outside squircle should be transparent"
        );
        assert!(
            image.pixels[(h / 2) * w + (w / 2)].a() > 200,
            "center of squircle should be opaque"
        );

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
            ax.find(Role::Label, "Welcome to Sparksmith").is_ok(),
            "welcome card should render the welcome heading"
        );
        assert!(
            ax.find_prefix(Role::Label, "Layout / Floorplan / 3D")
                .is_ok(),
            "welcome card should show the updated Layout / Floorplan / 3D hint"
        );
        Ok(())
    }

    #[test]
    fn welcome_card_signed_out_shows_optional_sign_in_and_offline_banner() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Pcb)?;
        ax.app.project_sync.set_test_signed_in_handle(None);
        ax.app.welcome = Some(ax.app.engine.revision());
        ax.settle();

        assert!(
            ax.find(Role::Label, "Offline · no account required")
                .is_ok(),
            "offline banner must stay prominently visible when signed out"
        );
        assert!(
            ax.find(Role::Button, "Sign in to Sparksmith (optional)")
                .is_ok(),
            "signed-out welcome card should offer optional sign-in"
        );
        assert!(
            ax.find(Role::Button, "Open / Remix from Hub…").is_err(),
            "Browse Hub button should only replace Sign in when signed in"
        );

        ax.click(Role::Button, "Sign in to Sparksmith (optional)")?;
        assert!(ax.app.welcome.is_none());
        assert!(
            ax.app.project_sync.is_open(),
            "clicking optional sign-in should open the direct sign-in flow"
        );
        Ok(())
    }

    #[test]
    fn welcome_card_signed_in_shows_handle_badge_and_browse_hub() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut ax = Ax::with_engine(file_ui::new_project()?.0, Workspace::Pcb)?;
        ax.app
            .project_sync
            .set_test_signed_in_handle(Some("@alice".into()));
        ax.app.welcome = Some(ax.app.engine.revision());
        ax.settle();

        assert!(
            ax.find(Role::Label, "Offline · no account required")
                .is_ok(),
            "offline banner must remain visible even when signed in"
        );
        assert!(
            ax.find(Role::Label, "@alice · Connected").is_ok(),
            "signed-in welcome card should show @handle · Connected badge"
        );
        assert!(
            ax.find(Role::Button, "Open / Remix from Hub…").is_ok(),
            "signed-in welcome card should offer Open / Remix from Hub…"
        );
        assert!(
            ax.find(Role::Button, "Sign in to Sparksmith (optional)")
                .is_err(),
            "signed-in welcome card should not show Sign in button"
        );

        ax.click(Role::Button, "Open / Remix from Hub…")?;
        assert!(ax.app.welcome.is_none());
        assert!(ax.app.project_sync.is_open());
        assert!(
            ax.app.project_sync.is_browsing_hub(),
            "clicking Open / Remix from Hub… should open Browse Hub tab"
        );
        Ok(())
    }
}
