//! What a plugin shows (decision engine E3, `docs/decision-engine.md`,
//! "Items"): an item's layout (`sparksmith_items::ItemLayout`), a tree of
//! the app's components, drawn here over the item's data with the toolkit's
//! containers, fields, list table and tokens. A plugin composes; the app
//! draws: no plugin code runs here, and nothing of the plugin decides a
//! colour, a font or a key.
//!
//! [`show`] draws one item and returns what the person did as an
//! [`ItemEvent`], its values checked against their column's or field's
//! kind:
//! - an item that waits **once** collects its changes in its
//!   [`ItemState`] and answers once, with an action ([`ItemEvent::Answer`]);
//!   then the host shows it answered, read-only;
//! - an item that stays **open** tells each change as it happens
//!   ([`ItemEvent::Input`]); the plugin replaces its data by the item's id
//!   and the state (tabs, folds, the table's cursor) stays;
//! - a **closed** item (answered, its run ended, its plugin gone) is
//!   read-only and says why.
//!
//! The components this app draws are [`DRAWN`]; a layout naming another
//! (one the contract knows but this app does not draw yet) is refused by
//! name before anything is shown ([`supported`]).
mod canvas;
mod chart;
mod containers;
mod diff;
mod drawing;
mod fields;
mod image;
mod options;
mod pinmap;
mod preview2d;
mod preview3d;
mod run;
mod table;

use egui::{RichText, Ui};
use serde_json::Value;
pub use sparksmith_items::{Action, ItemAnswer, ItemLayout, Part, Phase, Pointer};
use std::collections::{BTreeMap, BTreeSet};

/// How an item takes its answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Waits {
    /// It takes none: it only shows.
    #[default]
    No,
    /// One answer, with one of its actions; then it is read-only.
    Once,
    /// Each change by itself, until the plugin closes it.
    Open,
}

/// One item as the host holds it.
pub struct Item<'a> {
    /// The item's identity in the window: the same across frames and
    /// across replacements of its data.
    pub id: egui::Id,
    pub layout: &'a ItemLayout,
    pub data: &'a Value,
    pub waits: Waits,
    /// Why it no longer takes an answer ("This run was stopped"); `None`
    /// while it is live.
    pub closed: Option<&'a str>,
    /// Drawn in its own window: the layout's `large` arrangement when it
    /// has one.
    pub large: bool,
    /// It holds the keyboard: Enter takes the primary action, and its
    /// first field or table takes the keyboard when it appears.
    pub active: bool,
}

/// What the host supplies that an item cannot carry itself.
pub trait Host {
    /// The rendered document page an evidence object cites, with its size
    /// in points; `None` when the host has no rendering of it.
    fn page(&self, _ui: &Ui, _evidence: &Value) -> Option<(egui::TextureId, egui::Vec2)> {
        None
    }
    /// The run's decisions, for `ledger`.
    fn ledger(&self) -> Vec<LedgerRow> {
        Vec::new()
    }
    /// Paint the package `handle` names from above in `rect`, with the
    /// app's own package view, each pin as `look` says by its number; the
    /// pins' numbers and screen rectangles in the package's order, for
    /// choosing. `None` when the host has no such package.
    fn pinmap(
        &self,
        _painter: &egui::Painter,
        _rect: egui::Rect,
        _handle: &str,
        _look: &dyn Fn(&str) -> PinLook,
    ) -> Option<Vec<(String, egui::Rect)>> {
        None
    }
    /// Paint, with the app's own renderer, what `handles` name over each
    /// other in `rect`, each in its tint (`None`: its own colours); the
    /// name of each one drawn, in order. `None` when the host cannot draw
    /// them (an unknown handle, a footprint with a symbol).
    fn preview2d(&self, _painter: &egui::Painter, _rect: egui::Rect, _handles: &[(&str, Option<egui::Color32>)]) -> Option<Vec<String>> {
        None
    }
    /// Draw the 3D model of the draft `handle` names in `size`, turning,
    /// with the app's own part preview; its response and the part's name.
    /// `None` when the host has no such draft.
    fn preview3d(&self, _ui: &mut Ui, _size: egui::Vec2, _handle: &str) -> Option<(egui::Response, String)> {
        None
    }
    /// The picture a handle names (an attached file, a rendering), as a
    /// texture with its size in points and the words that name it; `None`
    /// when the host holds no such picture. `handle` is exactly the text
    /// at the part's `at`: one the host itself issued to the plugin (a
    /// run's blob, `blob:41`). A document page never comes this way: the
    /// plugin gives an evidence object, drawn through [`Host::page`].
    fn image(&self, _ui: &Ui, _handle: &str) -> Option<(egui::TextureId, egui::Vec2, String)> {
        None
    }
    /// Paint the design object `handle` names (a draft's footprint) in
    /// `rect` as its editor draws it, at `view` (`None`: fitted); the view
    /// used, what it is called and the objects drawn with their screen
    /// boxes. `None` when the host has no such object.
    fn canvas(&self, _painter: &egui::Painter, _rect: egui::Rect, _handle: &str, _view: Option<CanvasView>) -> Option<CanvasScene> {
        None
    }
}

/// Where a `canvas` looks: the design point at its centre, in nanometres,
/// and its zoom in screen points per nanometre.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CanvasView {
    pub centre: [f64; 2],
    pub scale: f32,
}

/// One object a canvas drew: its id in the design (what a pick answers),
/// the words that name it, and its box on the screen.
#[derive(Clone, Debug, PartialEq)]
pub struct CanvasObject {
    pub id: String,
    pub name: String,
    pub rect: egui::Rect,
}

/// What a host drew on a canvas.
#[derive(Clone, Debug, PartialEq)]
pub struct CanvasScene {
    pub view: CanvasView,
    pub name: String,
    pub objects: Vec<CanvasObject>,
}

/// How one pin of a `pinmap` is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PinLook {
    /// Its row's state in the theme's colour.
    pub fill: egui::Color32,
    /// The chosen pin, drawn with a ring.
    pub chosen: bool,
}

/// The most room a picture of a view takes: `cap` in the chat, and in the
/// item's own larger window the height left in it (less a footer row), so
/// a preview or a canvas grows with the window instead of staying the
/// chat's size.
pub(crate) fn room(ui: &Ui, large: bool, cap: f32) -> f32 {
    let t = crate::theme::Tokens::get();
    let left = ui.available_height() - 2.0 * t.control_height;
    if large && left.is_finite() { left.max(cap) } else { cap }
}

/// Keep the arrow keys for a view that moves its choice with them (a pin
/// map, a drawing, a chart, a canvas) while it has the keyboard: otherwise
/// egui's own arrow navigation also moves the keyboard to the next widget.
pub(crate) fn hold_arrows(ui: &Ui, response: &egui::Response) {
    if response.has_focus() {
        let filter = egui::EventFilter { horizontal_arrows: true, vertical_arrows: true, ..Default::default() };
        ui.memory_mut(|m| m.set_focus_lock_filter(response.id, filter));
    }
}

/// The theme's colour of `role`: the one place an item's roles become
/// colours.
pub fn role_ink(role: sparksmith_items::Role) -> egui::Color32 {
    use sparksmith_items::Role;
    let t = crate::theme::Tokens::get();
    match role {
        Role::Ink => t.form_ink,
        Role::Muted => t.form_dim,
        Role::Accent => t.form_primary,
        Role::Ok => crate::severity::ink(crate::severity::Level::Ok),
        Role::Warn => crate::severity::ink(crate::severity::Level::Warning),
        Role::Error => crate::severity::ink(crate::severity::Level::Error),
        Role::First => t.sketch_accent,
        Role::Second => t.render_accent,
    }
}

/// A host with nothing to add.
pub struct NoHost;
impl Host for NoHost {}

/// One decision of the run's ledger, as the host shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LedgerRow {
    pub id: String,
    pub group: String,
    pub title: String,
    /// `settled`, `to_check`, `open` or what the host calls it.
    pub status: String,
}

/// What the person did in an item.
#[derive(Clone, Debug, PartialEq)]
pub enum ItemEvent {
    /// An item that waits once was answered with `action`.
    Answer { action: String, values: ItemAnswer },
    /// One change in an item that stays open: `action` is an action's id or
    /// the id of the part that changed; `values` holds that change alone.
    Input { action: String, values: ItemAnswer },
    /// `progress`'s Stop.
    Stop,
    /// `ledger`: reopen this decision.
    Reopen(String),
}

/// What an item keeps between frames: the changes not answered yet (an
/// item that waits once) and how it is shown (tabs, folds, a table's
/// cursor and the cell being edited). The host keeps one per item and
/// keeps it when the item's data is replaced.
#[derive(Clone, Debug, Default)]
pub struct ItemState {
    /// The changes since the item appeared (once) or since the last input
    /// (open).
    pub answer: ItemAnswer,
    tabs: BTreeMap<String, usize>,
    folded: BTreeSet<String>,
    /// Field text being typed, by field id, and why it is refused.
    typed: BTreeMap<String, String>,
    refused: BTreeMap<String, String>,
    tables: BTreeMap<String, table::TableState>,
    /// Each canvas's view, by its id, once the person moved it.
    views: BTreeMap<String, CanvasView>,
    /// Where the item's keyboard stands ([`keep_keyboard`]).
    keyboard: Keyboard,
}

/// The keyboard of a waiting item: its first field or table takes it when
/// the item becomes active and holds it until the person moves it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Keyboard {
    /// Not asked for yet.
    #[default]
    Unasked,
    /// Held by the widget `owner`; `acted` when the person clicked or
    /// pressed Tab since the item last saw it hold the keyboard.
    Held { owner: egui::Id, acted: bool },
    /// The person moved it: the item does not ask again.
    Released,
}

/// The waiting item's keyboard for the widget `owner` (its first field or
/// table): taken (`take`) when the item becomes active, and taken back
/// while the person has not moved it. Another widget that asks for the
/// keyboard in between, such as the Component workspace's search that
/// shows once the run drafts a part, took it for good before: the table's
/// Down and Enter then did nothing, and Enter answered the item. A click or
/// Tab that moves it releases it. `inside` says whether the keyboard is on
/// this widget or on its own editor.
pub(crate) fn keep_keyboard(ui: &Ui, draw: &mut Draw<'_, '_>, owner: egui::Id, inside: bool, take: impl FnOnce()) {
    if !draw.item.active {
        return;
    }
    let person = ui.input(|i| i.pointer.any_pressed() || i.pointer.any_released() || i.key_pressed(egui::Key::Tab));
    match draw.state.keyboard {
        Keyboard::Unasked => {
            draw.state.keyboard = Keyboard::Held { owner, acted: false };
            take();
        }
        Keyboard::Held { owner: held, acted } if held == owner => {
            if inside {
                draw.state.keyboard = Keyboard::Held { owner, acted: person };
            } else if acted || person {
                draw.state.keyboard = Keyboard::Released;
            } else {
                take();
            }
        }
        Keyboard::Held { .. } | Keyboard::Released => {}
    }
}

/// The components this app draws: every one of the contract's.
pub const DRAWN: &[&str] = &[
    "stack",
    "row",
    "grid",
    "tabs",
    "section",
    "each",
    "text",
    "fields",
    "table",
    "options",
    "excerpt",
    "progress",
    "ledger",
    "button",
    "separator",
    "pinmap",
    "preview2d",
    "diff",
    "preview3d",
    "image",
    "drawing",
    "chart",
    "canvas",
];

pub use sparksmith_items::name_of;

/// The parts directly inside a container.
pub(crate) fn children(part: &Part) -> Vec<&Part> {
    match part {
        Part::Stack { parts } | Part::Row { parts } | Part::Grid { parts, .. } => parts.iter().collect(),
        Part::Section { parts, .. } | Part::Each { parts, .. } => parts.iter().collect(),
        Part::Tabs { tabs, .. } => tabs.iter().flat_map(|t| t.parts.iter()).collect(),
        _ => Vec::new(),
    }
}

/// Whether this app draws every component of `layout` (both
/// arrangements): `Err` names the first it does not ("component `canvas`
/// is not in this app"), so its plugin can be listed as unavailable.
pub fn supported(layout: &ItemLayout) -> Result<(), String> {
    fn walk(part: &Part) -> Result<(), String> {
        let name = name_of(part);
        if !DRAWN.contains(&name) {
            return Err(format!("component `{name}` is not in this app"));
        }
        children(part).into_iter().try_for_each(walk)
    }
    layout.parts.iter().chain(&layout.large).try_for_each(walk)
}

/// Read a layout's text: the contract's check, then this app's
/// components. Every refusal names what it refuses.
pub fn load(text: &str, origin: &str) -> Result<ItemLayout, String> {
    let layout = ItemLayout::parse(text, origin)?;
    supported(&layout).map_err(|why| format!("item layout {origin}: {why}"))?;
    Ok(layout)
}

/// What a part reads: the value at `at` under `data` (the item's data, or
/// the element of an `each`).
pub(crate) fn read<'v>(data: &'v Value, at: &str) -> &'v Value {
    data.pointer(at).unwrap_or(&Value::Null)
}

pub(crate) use sparksmith_items::{evidence_line, shown};

/// Drawing one arrangement: the item, its state and what happened.
pub(crate) struct Draw<'a, 'h> {
    pub item: &'a Item<'a>,
    pub host: &'h dyn Host,
    pub state: &'a mut ItemState,
    pub event: Option<ItemEvent>,
    /// Something of the window held the keyboard as the frame began.
    pub held: bool,
}

impl Draw<'_, '_> {
    /// Whether the person may still answer.
    pub fn live(&self) -> bool {
        self.item.closed.is_none() && self.item.waits != Waits::No
    }

    /// Record a change: kept for the answer (once) or told now (open).
    pub fn change(&mut self, part: &str, change: ItemAnswer) {
        match self.item.waits {
            Waits::Open => {
                self.event = Some(ItemEvent::Input { action: part.to_owned(), values: change });
            }
            Waits::Once | Waits::No => merge(&mut self.state.answer, change),
        }
    }

    /// An action pressed: the whole answer (once), or the action alone
    /// (open).
    pub fn act(&mut self, action: &str) {
        self.event = Some(match self.item.waits {
            Waits::Open => ItemEvent::Input { action: action.to_owned(), values: ItemAnswer::default() },
            Waits::Once | Waits::No => ItemEvent::Answer { action: action.to_owned(), values: self.state.answer.clone() },
        });
    }
}

/// `change` over `into`: a field or cell changed again keeps its last
/// value; a choice is replaced.
fn merge(into: &mut ItemAnswer, change: ItemAnswer) {
    into.fields.extend(change.fields);
    for cell in change.cells {
        match into.cells.iter_mut().find(|c| c.part == cell.part && c.row == cell.row && c.column == cell.column) {
            Some(held) => held.value = cell.value,
            None => into.cells.push(cell),
        }
    }
    into.chosen.extend(change.chosen);
    if change.pointer.is_some() {
        into.pointer = change.pointer;
    }
}

/// Draw `item` with what `host` adds; what the person did this frame.
/// A layout this app cannot draw shows why instead ([`supported`]).
pub fn show(ui: &mut Ui, item: &Item<'_>, host: &dyn Host, state: &mut ItemState) -> Option<ItemEvent> {
    let title = match &item.layout.title_at {
        Some(at) => shown(read(item.data, at)),
        None => item.layout.title.clone(),
    };
    let held = ui.memory(|m| m.focused().is_some());
    let mut draw = Draw { item, host, state, event: None, held };
    crate::chat_cards::card(ui, &title, "", |ui| {
        ui.push_id(item.id, |ui| {
            if let Err(why) = supported(item.layout) {
                crate::chat_cards::note(ui, &why);
                return;
            }
            if let Some(why) = item.closed {
                crate::chat_cards::note(ui, why);
            }
            let parts = if item.large && !item.layout.large.is_empty() { &item.layout.large } else { &item.layout.parts };
            ui.add_enabled_ui(item.closed.is_none(), |ui| {
                containers::parts(ui, &mut draw, parts, item.data, "");
                footer(ui, &mut draw);
            });
        });
    });
    draw.event
}

/// The actions no `button` placed, right-aligned with the primary last;
/// Enter takes the primary one while the item is active.
fn footer(ui: &mut Ui, draw: &mut Draw<'_, '_>) {
    let placed = placed_actions(&draw.item.layout.parts);
    let left: Vec<&Action> = draw.item.layout.actions.iter().filter(|a| !placed.contains(a.id.as_str())).collect();
    if left.is_empty() || !draw.live() {
        return;
    }
    let mut ordered: Vec<&Action> = left.iter().filter(|a| !a.primary).copied().collect();
    ordered.extend(left.iter().filter(|a| a.primary));
    let buttons: Vec<crate::chat_cards::FooterButton<'_>> = ordered
        .iter()
        .map(|a| if a.primary { crate::chat_cards::FooterButton::primary(&a.title) } else { crate::chat_cards::FooterButton::new(&a.title) })
        .collect();
    let clicked = crate::chat_cards::footer(ui, &buttons).and_then(|i| ordered.get(i));
    // Enter answers only when no field or table held the keyboard as the
    // frame began: their own Enter edits or commits.
    let entered = !draw.held && matches!(crate::chat_cards::card_key(ui, draw.item.active), Some(crate::chat_cards::CardKey::Accept));
    let primary = ordered.iter().find(|a| a.primary);
    if let Some(action) = clicked.or(if entered { primary } else { None }) {
        draw.act(&action.id);
    }
}

/// The ids of the actions a `button` places in `parts`.
fn placed_actions(parts: &[Part]) -> BTreeSet<&str> {
    let mut out = BTreeSet::new();
    let mut stack: Vec<&Part> = parts.iter().collect();
    while let Some(part) = stack.pop() {
        if let Part::Button { action } = part {
            out.insert(action.as_str());
        }
        stack.extend(children(part));
    }
    out
}

/// A heading line of the item.
pub(crate) fn heading(ui: &mut Ui, text: &str) {
    let t = crate::theme::Tokens::get();
    ui.add(egui::Label::new(RichText::new(text).font(crate::ui_kit::type_face::semibold(t.font_button)).color(t.form_ink)).wrap());
}

#[cfg(test)]
mod tests;
