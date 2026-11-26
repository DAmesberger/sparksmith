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
                Some((Drawn::Symbol(self.unit(&set, symbol)?), name))
            }
            _ => None,
        }
    }
}

impl AppItemsHost<'_> {
    /// The first unit of `symbol`, a symbol of the working set `set`, as
    /// the schematic draws it.
    fn unit(
        &self,
        set: &WorkingSet,
        symbol: &sparksmith_core::library::SymbolDefinition,
    ) -> Option<PlacedUnit> {
        let unit = symbol.units.first()?.id;
        schematic::definition_unit(
            &self.engine.project().library,
            DefinitionUnit {
                symbol,
                unit,
                component: &set.component,
                component_name: &set.metas.component.name,
                physical: Some((&set.binding, &set.package)),
            },
        )
        .ok()
    }
}

/// The window's 3D previews of plugin items: one worker and its textures,
/// kept with the window's egui memory, as the Place palette keeps its own.
type Previews3d = std::sync::Arc<std::sync::Mutex<crate::part_preview::PartPreviews>>;

impl Host for AppItemsHost<'_> {
    fn preview3d(
        &self,
        ui: &mut egui::Ui,
        size: egui::Vec2,
        handle: &str,
    ) -> Option<(egui::Response, String)> {
        use crate::part_preview::{PartPreviews, PreviewKey, PreviewSource, PreviewState};
        let id = draft(handle)?;
        let set = WorkingSet::of(self.engine.drafts(), id)?;
        let key = PreviewKey::Draft {
            component: id,
            revision: self.engine.revision(),
        };
        let shared: Previews3d = ui.data_mut(|d| {
            d.get_temp_mut_or_insert_with(egui::Id::unique("items-preview3d"), || {
                std::sync::Arc::new(std::sync::Mutex::new(PartPreviews::new()))
            })
            .clone()
        });
        let mut previews = shared.lock().ok()?;
        previews.set_motion(!crate::kit::list::tokens::prefs(ui.ctx()).reduced_motion);
        if previews.state(&key) == PreviewState::Unknown {
            let source = PreviewSource::from_draft(
                &self.engine.project().library,
                &set.package,
                Some(&set.footprint),
                self.unit(&set, &set.symbol),
            );
            previews.request(key, move || Ok(source));
        }
        let response = previews.pane(ui, &key, size);
        Some((response, set.metas.component.name.clone()))
    }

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

    /// A picture the run holds under a blob handle (a rendered page the
    /// plugin read, an attached image): read from the kept run. A draft's
    /// picture is drawn by the preview views, not here.
    fn image(&self, ui: &egui::Ui, handle: &str) -> Option<(egui::TextureId, egui::Vec2, String)> {
        self.pages?.image(ui, handle)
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
