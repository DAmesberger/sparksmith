//! What the app adds to a plugin's items (decision engine E5,
//! `docs/design/decision-engine.md` §4.1): the pictures an item's views
//! show, painted by the app's own renderers. A view in the toolkit
//! (`sparksmith_ui::items`) draws its frame, keys and names and asks this
//! host for the picture by the handle the host issued (`draft:26`).
use crate::part_editor::WorkingSet;
use crate::pin_mux::{model::PadView, package};
use egui::{Painter, Rect, Stroke};
use sparksmith_core::Engine;
use sparksmith_core::ids::DefinitionId;
use sparksmith_core::library::Definition;
use sparksmith_ui::items::{Host, LedgerRow, PinLook};
use sparksmith_ui::theme::Tokens;

/// The window's items host over the open document, with the run's
/// recorded decisions for `ledger`.
pub struct AppItemsHost<'a> {
    pub engine: &'a Engine,
    pub ledger: &'a [LedgerRow],
}

/// The draft a handle names: `draft:26`.
fn draft(handle: &str) -> Option<DefinitionId> {
    handle
        .strip_prefix("draft:")?
        .parse()
        .ok()
        .map(DefinitionId)
}

impl AppItemsHost<'_> {
    /// The pads of the footprint a handle names: a footprint draft, or a
    /// component draft's own footprint, joined to its terminals.
    fn pads(&self, handle: &str) -> Option<Vec<PadView>> {
        let id = draft(handle)?;
        let drafts = self.engine.drafts();
        match &drafts.get(id)?.definition {
            Definition::Footprint(footprint) => Some(
                footprint
                    .pads
                    .iter()
                    .map(|p| PadView::of(p, None))
                    .collect(),
            ),
            Definition::Component(_) => {
                let set = WorkingSet::of(drafts, id)?;
                Some(
                    set.footprint
                        .pads
                        .iter()
                        .map(|p| {
                            PadView::of(p, p.terminal.and_then(|t| set.binding.terminal_of(t)))
                        })
                        .collect(),
                )
            }
            _ => None,
        }
    }
}

impl Host for AppItemsHost<'_> {
    fn ledger(&self) -> Vec<LedgerRow> {
        self.ledger.to_vec()
    }

    fn pinmap(
        &self,
        painter: &Painter,
        rect: Rect,
        handle: &str,
        look: &dyn Fn(&str) -> PinLook,
    ) -> Option<Vec<(String, Rect)>> {
        let t = Tokens::get();
        let pads = self.pads(handle)?;
        let rects = package::paint(painter, rect, &pads, |pad| {
            let shown = look(&pad.number);
            (
                shown.fill,
                shown.chosen.then(|| Stroke::new(2.0, t.form_ink)),
            )
        })?;
        Some(pads.into_iter().map(|p| p.number).zip(rects).collect())
    }
}
