//! What the app adds to a plugin's items (decision engine E5,
//! `docs/design/decision-engine.md` §4.1): the pictures an item's views
//! show, painted by the app's own renderers. A view in the toolkit
//! (`sparksmith_ui::items`) draws its frame, keys and names and asks this
//! host for the picture by the handle the host issued (`draft:26`).
use crate::part_editor::WorkingSet;
use crate::part_preview::{FootprintDrawing, paint_footprints, paint_symbols};
use crate::pin_mux::{model::PadView, package};
use egui::{Color32, Painter, Rect, Stroke};
use sparksmith_core::Engine;
use sparksmith_core::ids::DefinitionId;
use sparksmith_core::library::Definition;
use sparksmith_core::schematic::{self, DefinitionUnit, PlacedUnit};
use sparksmith_ui::items::{Host, LedgerRow, PinLook};
use sparksmith_ui::theme::Tokens;

/// The window's items host over the open document, with the run's
/// recorded decisions for `ledger` and the pages its excerpts cite.
pub struct AppItemsHost<'a> {
    pub engine: &'a Engine,
    pub ledger: &'a [LedgerRow],
    /// The run's documents' pages (`crate::run_blocks::Pages`); `None`
    /// outside a run.
    pub pages: Option<&'a crate::run_blocks::Pages>,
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

/// What one handle draws in a 2D preview.
enum Drawn {
    Footprint(FootprintDrawing),
    Symbol(PlacedUnit),
}

impl AppItemsHost<'_> {
    /// What a handle draws, and its name: a footprint draft, a symbol
    /// draft's first unit, or a component draft's footprint.
    fn drawn(&self, handle: &str) -> Option<(Drawn, String)> {
        let id = draft(handle)?;
        let drafts = self.engine.drafts();
        let found = drafts.get(id)?;
        let name = found.meta.name.clone();
        match &found.definition {
            Definition::Footprint(footprint) => Some((
                Drawn::Footprint(crate::part_preview::drawing(footprint)),
                name,
            )),
            Definition::Component(_) => {
                let set = WorkingSet::of(drafts, id)?;
                Some((
                    Drawn::Footprint(crate::part_preview::drawing(&set.footprint)),
                    set.metas.footprint.name,
                ))
            }
            Definition::Symbol(symbol) => {
                let set = WorkingSet::of(drafts, symbol.component)?;
                let unit = symbol.units.first()?.id;
                let placed = schematic::definition_unit(
                    &self.engine.project().library,
                    DefinitionUnit {
                        symbol,
                        unit,
                        component: &set.component,
                        component_name: &set.metas.component.name,
                        physical: Some((&set.binding, &set.package)),
                    },
                )
                .ok()?;
                Some((Drawn::Symbol(placed), name))
            }
            _ => None,
        }
    }
}

impl Host for AppItemsHost<'_> {
    fn preview2d(
        &self,
        painter: &Painter,
        rect: Rect,
        handles: &[(&str, Option<Color32>)],
    ) -> Option<Vec<String>> {
        let mut footprints = Vec::new();
        let mut symbols = Vec::new();
        let mut names = Vec::new();
        for (handle, tint) in handles {
            let (drawn, name) = self.drawn(handle)?;
            match drawn {
                Drawn::Footprint(f) => footprints.push((f, *tint)),
                Drawn::Symbol(s) => symbols.push((s, *tint)),
            }
            names.push(name);
        }
        // One kind at a time: a footprint over a symbol compares nothing.
        let drawn = match (footprints.is_empty(), symbols.is_empty()) {
            (false, true) => {
                let list: Vec<_> = footprints.iter().map(|(f, c)| (f, *c)).collect();
                paint_footprints(painter, rect, &list)
            }
            (true, false) => {
                let list: Vec<_> = symbols.iter().map(|(s, c)| (s, *c)).collect();
                paint_symbols(painter, rect, &list)
            }
            _ => false,
        };
        drawn.then_some(names)
    }

    fn ledger(&self) -> Vec<LedgerRow> {
        self.ledger.to_vec()
    }

    fn page(
        &self,
        ui: &egui::Ui,
        evidence: &serde_json::Value,
    ) -> Option<(egui::TextureId, egui::Vec2)> {
        self.pages?.page(ui, evidence)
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
