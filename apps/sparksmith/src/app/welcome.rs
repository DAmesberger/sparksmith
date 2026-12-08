//! First-launch welcome card and bundled example lookup.
//!
//! Shown centered over the empty canvas on a plain startup (no file argument,
//! no crash recovery, no edits yet) so a first-time user can open the bundled
//! ESP32-S31 example board, jump into the 5-step first-board guide, open an
//! existing project, or dismiss to the empty canvas.
use crate::{kit, shell};
use egui::{Rect, RichText, vec2};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button};
use std::path::PathBuf;

/// Relative path from the shipped library's parent folder (`<repo>/`,
/// `<prefix>/share/sparksmith/`, `<dir>/`, or `Contents/Resources/`).
const EXAMPLE_REL: &str = "examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith";

/// Locate the bundled ESP32-S31 example project alongside the shipped library.
pub(crate) fn example_board_path() -> Option<PathBuf> {
    let library = sparksmith_io::shipped::ShippedLibrary::locate().ok()?;
    let root = library.root().parent()?;
    let path = root.join(EXAMPLE_REL);
    path.is_file().then_some(path)
}

/// What the user chose on the welcome card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Choice {
    OpenExample,
    FirstBoardGuide,
    OpenProject,
    ConnectAi,
    Dismiss,
}

/// Render the centered welcome card over `canvas`.
pub(super) fn show(ctx: &egui::Context, canvas: Rect, has_example: bool) -> Option<Choice> {
    if canvas.width() < 260.0 || canvas.height() < 220.0 {
        return None;
    }
    let width = (canvas.width() - 32.0).clamp(260.0, 440.0);
    let height = (canvas.height() - 32.0).clamp(220.0, 320.0);
    let rect = Rect::from_center_size(canvas.center(), vec2(width, height));
    let t = Tokens::get();
    let mut choice = None;
    shell::card(
        ctx,
        "welcome-start",
        rect,
        None,
        |ui| kit::card_title(ui, "Welcome to Sparksmith", "Offline · no account required"),
        |ui| {
            ui.add_space(t.space_4);
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Open the bundled 4-layer ESP32-S31 example to explore layout and 3D right \
                         away, or follow the 5-step guide to build your first board.",
                    )
                    .color(t.text_dim),
                )
                .wrap(),
            );
            ui.add_space(t.space_12);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(t.space_8, t.space_8);
                if has_example
                    && ui_kit::button(ui, "Open ESP32-S31 example", Button::Primary).clicked()
                {
                    choice = Some(Choice::OpenExample);
                }
                if ui_kit::button(
                    ui,
                    "Make your first board",
                    if has_example {
                        Button::Normal
                    } else {
                        Button::Primary
                    },
                )
                .clicked()
                {
                    choice = Some(Choice::FirstBoardGuide);
                }
                if ui_kit::button(ui, "Open project…", Button::Normal).clicked() {
                    choice = Some(Choice::OpenProject);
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
                        "D  Layout / 3D   ·   {palette_key}  Commands   ·   F1  Offline help"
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
}
