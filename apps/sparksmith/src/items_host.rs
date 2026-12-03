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
use sparksmith_core::ids::{DefinitionId, DefinitionKind, DefinitionRef, Revision};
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

/// What a handle names: a draft of the open document (`draft:26`), or a
/// published footprint revision of its library (`footprint:31@1`), which
/// is what a generator makes before anything is drafted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handle {
    Draft(DefinitionId),
    Footprint(DefinitionRef),
}

impl Handle {
    pub fn parse(handle: &str) -> Option<Self> {
        if let Some(id) = handle.strip_prefix("draft:") {
            return id.parse().ok().map(|id| Self::Draft(DefinitionId(id)));
        }
        let (id, revision) = handle.strip_prefix("footprint:")?.split_once('@')?;
        Some(Self::Footprint(DefinitionRef {
            kind: DefinitionKind::Footprint,
            id: DefinitionId(id.parse().ok()?),
            revision: Revision(revision.parse().ok()?),
        }))
    }
}

/// The draft a handle names: `draft:26`.
fn draft(handle: &str) -> Option<DefinitionId> {
    match Handle::parse(handle)? {
        Handle::Draft(id) => Some(id),
        Handle::Footprint(_) => None,
    }
}

impl AppItemsHost<'_> {
    /// The published footprint revision a `footprint:` handle names, and
    /// its name.
    fn published(
        &self,
        handle: &str,
    ) -> Option<(sparksmith_core::library::FootprintDefinition, String)> {
        let Handle::Footprint(r) = Handle::parse(handle)? else {
            return None;
        };
        match self.engine.project().library.definition(r)? {
            (meta, Definition::Footprint(footprint)) => Some((footprint, meta.name)),
            _ => None,
        }
    }
}

impl AppItemsHost<'_> {
    /// The pads of the footprint a handle names: a footprint draft, or a
    /// component draft's own footprint, joined to its terminals.
    fn pads(&self, handle: &str) -> Option<Vec<PadView>> {
        if let Some((footprint, _)) = self.published(handle) {
            return Some(
                footprint
                    .pads
                    .iter()
                    .map(|p| PadView::of(p, None))
                    .collect(),
            );
        }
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
        if let Some((footprint, name)) = self.published(handle) {
            let drawing = crate::part_preview::drawing(&footprint);
            return Some((Drawn::Footprint(drawing), name));
        }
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

impl AppItemsHost<'_> {
    /// The footprint a handle names and its name: a footprint draft, or a
    /// component draft's own footprint.
    fn footprint(
        &self,
        handle: &str,
    ) -> Option<(sparksmith_core::library::FootprintDefinition, String)> {
        if let Some(published) = self.published(handle) {
            return Some(published);
        }
        let id = draft(handle)?;
        let drafts = self.engine.drafts();
        let found = drafts.get(id)?;
        match &found.definition {
            Definition::Footprint(footprint) => Some((footprint.clone(), found.meta.name.clone())),
            Definition::Component(_) => {
                let set = WorkingSet::of(drafts, id)?;
                Some((set.footprint, set.metas.footprint.name))
            }
            _ => None,
        }
    }
}

impl Host for AppItemsHost<'_> {
    /// A link cell the person clicked: their own browser, through the
    /// app's one open-in-browser path (`http(s)` only, never waited on).
    fn open_link(&self, url: &str) -> bool {
        crate::online_library::open_in_browser(url)
    }

    fn canvas(
        &self,
        painter: &Painter,
        rect: Rect,
        handle: &str,
        view: Option<sparksmith_ui::items::CanvasView>,
    ) -> Option<sparksmith_ui::items::CanvasScene> {
        use sparksmith_ui::items::{CanvasObject, CanvasScene, CanvasView};
        const NM: f64 = 1e6;
        let (footprint, name) = self.footprint(handle)?;
        let drawing = crate::part_preview::drawing(&footprint);
        // The editor's view in millimetres: the screen point of the origin
        // and points per millimetre.
        let mm = match view {
            Some(v) => {
                let scale = v.scale * NM as f32;
                crate::symbol_view::View {
                    origin: rect.center()
                        + egui::vec2(
                            -(v.centre[0] / NM) as f32 * scale,
                            (v.centre[1] / NM) as f32 * scale,
                        ),
                    scale,
                }
            }
            None => crate::part_preview::fitted(drawing.bounds?, rect),
        };
        crate::part_preview::paint_footprints_at(painter, rect, mm, &[(&drawing, None)]);
        let screen = |x: f64, y: f64| {
            egui::pos2(
                mm.origin.x + x as f32 * mm.scale,
                mm.origin.y - y as f32 * mm.scale,
            )
        };
        let objects = footprint
            .pads
            .iter()
            .map(|pad| {
                let b = pad.bounds();
                CanvasObject {
                    id: format!("pad:{}", pad.id.0),
                    name: format!("Pad {}", pad.number),
                    rect: Rect::from_two_pos(
                        screen(b.min[0], b.min[1]),
                        screen(b.max[0], b.max[1]),
                    ),
                }
            })
            .collect();
        let centre = rect.center();
        let used = CanvasView {
            centre: [
                f64::from((centre.x - mm.origin.x) / mm.scale) * NM,
                f64::from((mm.origin.y - centre.y) / mm.scale) * NM,
            ],
            scale: mm.scale / NM as f32,
        };
        Some(CanvasScene {
            view: used,
            name,
            objects,
        })
    }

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
