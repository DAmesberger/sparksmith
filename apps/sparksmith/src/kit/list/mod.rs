//! The list system (`sparksmith_ui::list`): one component family for every
//! list and table, built once in the toolkit and shared with the items a
//! plugin shows. The app keeps its keys: [`keys`] declares them as
//! registry commands and reads them for the focused list, and [`install`]
//! hands that reading (and the board's side colours) to the toolkit.
pub use sparksmith_ui::list::*;

pub mod keys;

pub use keys::LIST_KEYS;

/// Give the toolkit's lists this app's keys and board colours. Called at
/// start-up and by every test context that draws a list; calling it again
/// changes nothing.
pub fn install() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        sparksmith_ui::list::input::install(keys::inputs);
        sparksmith_ui::list::tokens::install_layer_colours(|| {
            let board = crate::palette::board();
            [board.copper_top, board.copper_bottom]
        });
    });
}

/// A list of this app: the toolkit's [`ListView`] once its keys and colours
/// are installed ([`install`]). Every list the app draws starts here.
pub fn new_view(id: egui::Id, label: &str, layout: Layout) -> ListView<'_> {
    install();
    ListView::new(id, label, layout)
}

#[cfg(test)]
mod tests;
