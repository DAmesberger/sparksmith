//! The window's side of updates ([`crate::updater`]): the check each frame,
//! the Update window, the pill in the application bar, Help › Check for
//! updates…, and Restart now through the same close as Quit.

use super::App;
use crate::file_ui;
use crate::system_quit::Quitting;
use crate::updater::WindowAction;

impl App {
    /// Help › Check for updates… (and Settings › Updates' Check now).
    pub(super) fn check_updates(&mut self) {
        let settings = self.sources.update_settings().clone();
        let ctx = self.ctx.clone();
        self.updater.check_now(&ctx, &settings);
    }

    /// Per frame: the check, the Update window and Restart now. Restart
    /// asks for the close as Quit does, so unsaved work gets the same
    /// question; Cancel there keeps Sparksmith open (the update stays
    /// installed for the next start).
    pub(super) fn update_windows(&mut self, ctx: &egui::Context) {
        let mut settings = self.sources.update_settings().clone();
        self.updater.tick(ctx, &mut settings);
        let action = self.updater.window(ctx, &mut settings);
        self.sources.set_update_settings(settings);
        if action == Some(WindowAction::Restart) && self.updater.restart() {
            self.files.request(file_ui::Action::Close);
        }
        if self.updater.restarting() && !self.closing && self.files.quitting() == Quitting::No {
            self.updater.cancel_restart();
        }
    }

    /// The Update pill, in the application bar.
    pub(super) fn update_pill(&mut self, ui: &mut egui::Ui) {
        let settings = self.sources.update_settings().clone();
        self.updater.pill(ui, &settings);
    }

    /// As the app exits after Restart now: start the new version, with the
    /// project that was open when it is saved to a file.
    pub(super) fn launch_after_update(&mut self) {
        let Some(program) = self.updater.take_launch() else {
            return;
        };
        let mut command = std::process::Command::new(&program);
        if let Some(path) = self.files.path()
            && !self.files.dirty()
        {
            command.arg(path);
        }
        if let Err(error) = command.spawn() {
            eprintln!(
                "{}: the new version could not be started ({}): {error}",
                sparksmith_core::product::NAME,
                program.display()
            );
        }
    }
}
