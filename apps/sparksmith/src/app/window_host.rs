//! The window as the front door reaches it (`docs/extension-surface.md`,
//! slice S5a): the `view` entries an assistant sends over live MCP
//! (`view.context`, `view.select`, `view.open`), `assist.offer`'s workflow
//! card in the chat (C2) and the busy rule.
//!
//! The person's own view commands run the same functions: Workspace, the
//! PCB's 2D/3D switch and the 3D commands that open it, and a Browser
//! sheet ([`Window::show_workspace`], [`Window::show_pcb`],
//! [`Window::show_sheet`]); `view.select` locates as an issue row does
//! ([`crate::issues::route`]). All of it is selection and view state: no
//! revision, no undo step and no rebuilt geometry.
use super::App;
use crate::issues;
use crate::kit::toast::Toasts;
use crate::part_editor::PartEditor;
use crate::pcb_editor::{PcbEditor, PcbMode};
use crate::schematic_editor::SchematicEditor;
use crate::shell::Workspace;
use sparksmith_automation::WindowHost;
use sparksmith_automation::front::Error;
use sparksmith_automation::view::{self, Context, OpenParams, PcbView};
use sparksmith_core::{Engine, ObjectRef, SheetId};

/// The window's view state, borrowed from the app for one call or command.
pub(super) struct Window<'a> {
    pub workspace: &'a mut Workspace,
    pub part: &'a mut PartEditor,
    pub schematic: &'a mut SchematicEditor,
    pub pcb: &'a mut PcbEditor,
    pub toasts: &'a mut Toasts,
    /// The chat's workflow cards, where `assist.offer` shows its card.
    pub cards: &'a mut crate::workflow_cards::WorkflowCards,
    /// Where `assist.ask` leaves its card: only the chat's calls have one.
    pub asks: Option<&'a mut AskSlot>,
    /// Why the person holds the window now, for the busy rule.
    pub busy: Option<String>,
}

impl App {
    /// The window's view state, the person not counted as busy.
    pub(super) fn window(&mut self) -> Window<'_> {
        self.window_and_engine().0
    }

    /// The window's view state and the engine it shows.
    pub(super) fn window_and_engine(&mut self) -> (Window<'_>, &Engine) {
        let window = Window {
            workspace: &mut self.workspace,
            part: &mut self.part,
            schematic: &mut self.schematic,
            pcb: &mut self.pcb,
            toasts: &mut self.toasts,
            cards: &mut self.workflow_cards,
            asks: None,
            busy: None,
        };
        (window, &self.engine)
    }

    /// The window with `busy`, the engine and live MCP, for running an
    /// assistant's call on the window's engine.
    pub(super) fn window_for_live(
        &mut self,
        busy: Option<String>,
    ) -> (Window<'_>, &mut Engine, &mut super::live_mcp::LiveMcp) {
        let window = Window {
            workspace: &mut self.workspace,
            part: &mut self.part,
            schematic: &mut self.schematic,
            pcb: &mut self.pcb,
            toasts: &mut self.toasts,
            cards: &mut self.workflow_cards,
            asks: None,
            busy,
        };
        (window, &mut self.engine, &mut self.live)
    }

    /// The window with `busy`, the engine and the assistant chat, for
    /// running the chat's call on the window's engine.
    pub(super) fn window_for_assistant(
        &mut self,
        busy: Option<String>,
    ) -> (Window<'_>, &mut Engine, &mut crate::assistant::Assistant) {
        let window = Window {
            workspace: &mut self.workspace,
            part: &mut self.part,
            schematic: &mut self.schematic,
            pcb: &mut self.pcb,
            toasts: &mut self.toasts,
            cards: &mut self.workflow_cards,
            asks: Some(&mut self.asks),
            busy,
        };
        (window, &mut self.engine, &mut self.assistant)
    }

    /// The shown workspace's selection, as issue objects.
    pub(super) fn selection(&self) -> Vec<ObjectRef> {
        selection(
            self.workspace,
            &self.part,
            &self.schematic,
            &self.pcb,
            &self.engine,
        )
    }
}

impl Window<'_> {
    /// Show `workspace`; leaving one dismisses its error toasts.
    pub fn show_workspace(&mut self, workspace: Workspace) {
        if workspace != *self.workspace {
            self.toasts.dismiss_errors();
            *self.workspace = workspace;
        }
    }

    /// Show the PCB in its Layout, Floorplan, or 3D view.
    pub fn show_pcb_mode(&mut self, mode: PcbMode) {
        self.show_workspace(Workspace::Pcb);
        if self.pcb.mode() != mode {
            self.pcb.set_mode(mode);
        }
    }

    /// Show the PCB in its 3D view or its Layout view.
    pub fn show_pcb(&mut self, three_d: bool) {
        self.show_pcb_mode(if three_d {
            PcbMode::ThreeD
        } else {
            PcbMode::Layout
        });
    }

    /// Show the schematic at `sheet`.
    pub fn show_sheet(&mut self, engine: &Engine, sheet: SheetId) {
        self.show_workspace(Workspace::Schematic);
        self.schematic.show_sheet(sheet, engine.project());
    }
}

/// The selection `workspace` shows, as issue objects.
fn selection(
    workspace: Workspace,
    part: &PartEditor,
    schematic: &SchematicEditor,
    pcb: &PcbEditor,
    engine: &Engine,
) -> Vec<ObjectRef> {
    match workspace {
        // The open component: every one of its definitions, so a footprint
        // or symbol finding is the component's too (Beta.2 QA BUG-S5-13).
        Workspace::Part => part
            .definitions()
            .into_iter()
            .map(|id| ObjectRef::Definition { id })
            .collect(),
        Workspace::Schematic => schematic.selected_objects(engine),
        // Every selected object, a group's too, then the lit net apart.
        Workspace::Pcb => {
            let group = pcb.selected();
            let objects = (group.parts.iter().map(|&id| ObjectRef::Instance { id }))
                .chain(group.tracks.iter().map(|&id| ObjectRef::Track { id }))
                .chain(group.vias.iter().map(|&id| ObjectRef::Via { id }))
                .chain(group.fills.iter().map(|&id| ObjectRef::Fill { id }));
            objects
                .chain(
                    pcb.selected_hole()
                        .map(|id| ObjectRef::BoardFeature { feature: id.0 }),
                )
                .chain(pcb.highlighted_net().map(|id| ObjectRef::Net { id }))
                .collect()
        }
    }
}

fn wire(workspace: Workspace) -> view::Workspace {
    match workspace {
        Workspace::Part => view::Workspace::Component,
        Workspace::Schematic => view::Workspace::Schematic,
        Workspace::Pcb => view::Workspace::Pcb,
    }
}

impl WindowHost for Window<'_> {
    fn busy(&self) -> Option<String> {
        self.busy.clone()
    }

    fn context(&self, engine: &Engine) -> Context {
        let workspace = *self.workspace;
        let view = (workspace == Workspace::Pcb).then(|| match self.pcb.mode() {
            PcbMode::Layout => PcbView::Layout,
            PcbMode::Floorplan => PcbView::Floorplan,
            PcbMode::ThreeD => PcbView::ThreeD,
        });
        let sheet = (workspace == Workspace::Schematic).then(|| self.schematic.active_sheet());
        Context::new(
            engine,
            wire(workspace),
            view,
            sheet,
            selection(workspace, self.part, self.schematic, self.pcb, engine),
        )
    }

    fn select(&mut self, engine: &Engine, objects: &[ObjectRef]) -> Result<(), Box<Error>> {
        let mut editors = issues::Editors {
            part: &mut *self.part,
            schematic: &mut *self.schematic,
            pcb: &mut *self.pcb,
        };
        let shown =
            issues::route(&mut editors, engine, objects, *self.workspace).ok_or_else(|| {
                Box::new(sparksmith_automation::gate::refusal(
                    "view.not_shown",
                    "view.select",
                    "no workspace shows these objects. Nothing was selected.",
                    "Select objects a workspace draws: parts, tracks, vias, nets, wires.",
                ))
            })?;
        self.show_workspace(shown);
        Ok(())
    }

    fn open(&mut self, engine: &Engine, params: &OpenParams) -> Result<Context, Box<Error>> {
        match params.workspace {
            view::Workspace::Pcb => {
                let mode = params.view.map_or(self.pcb.mode(), |view| match view {
                    PcbView::Layout => PcbMode::Layout,
                    PcbView::Floorplan => PcbMode::Floorplan,
                    PcbView::ThreeD => PcbMode::ThreeD,
                });
                self.show_pcb_mode(mode);
            }
            view::Workspace::Schematic => match params.sheet {
                Some(sheet) => self.show_sheet(engine, sheet),
                None => self.show_workspace(Workspace::Schematic),
            },
            view::Workspace::Component => {
                // The front door checked it is a draft, so opening it
                // drafts nothing.
                if let Some(definition) = params.definition {
                    self.part.open(definition, engine);
                }
                self.show_workspace(Workspace::Part);
            }
        }
        Ok(self.context(engine))
    }

    fn offer(
        &mut self,
        engine: &Engine,
        offer: &sparksmith_automation::workflow::Offer,
    ) -> Result<String, Box<Error>> {
        Ok(self.cards.show_offer_with(offer.clone(), Some(engine)))
    }

    fn ask(
        &mut self,
        ask: &sparksmith_automation::workflow::ask::AskParams,
    ) -> Result<String, Box<Error>> {
        let Some(slot) = self.asks.as_deref_mut() else {
            return Err(Box::new(sparksmith_automation::gate::refusal(
                "host.unavailable",
                "assist.ask",
                "only the window's own chat asks the person on a card. Nothing was shown.",
                "Ask the person in your own conversation.",
            )));
        };
        Ok(slot.show(ask.clone()))
    }

    fn render_snapshot(
        &mut self,
        engine: &Engine,
        params: &view::SnapshotParams,
    ) -> Result<view::SnapshotReply, Box<Error>> {
        render_snapshot_offscreen(engine.project(), params)
    }
}

/// Shared offscreen snapshot renderer called by both [`Window::render_snapshot`]
/// and the background [`crate::engine_worker::EngineWorker`].
pub(crate) fn render_snapshot_offscreen(
    project: &sparksmith_core::Project,
    params: &view::SnapshotParams,
) -> Result<view::SnapshotReply, Box<Error>> {
    use base64::Engine as _;
    let (width_px, height_px) = params.clamped_dimensions();
    let view_mode = match (params.workspace, params.mode) {
        (view::SnapshotWorkspace::Pcb, Some(view::SnapshotMode::Layout)) => {
            crate::viewport::SnapshotViewMode::TopCopper3d
        }
        (view::SnapshotWorkspace::Pcb, Some(view::SnapshotMode::Floorplan)) => {
            crate::viewport::SnapshotViewMode::XRay3d
        }
        _ => crate::viewport::SnapshotViewMode::Realistic3d,
    };
    let camera = match params.camera {
        Some(view::SnapshotCamera::Top) => crate::viewport::SnapshotCameraPreset::Top,
        Some(view::SnapshotCamera::Bottom) => crate::viewport::SnapshotCameraPreset::Bottom,
        Some(view::SnapshotCamera::Iso) => crate::viewport::SnapshotCameraPreset::Iso,
        Some(view::SnapshotCamera::Current) | None => match params.mode {
            Some(
                view::SnapshotMode::Layout
                | view::SnapshotMode::Floorplan
                | view::SnapshotMode::CopperXray,
            ) => crate::viewport::SnapshotCameraPreset::Top,
            _ => crate::viewport::SnapshotCameraPreset::Iso,
        },
    };
    let (png, som_legend) = if matches!(
        (params.workspace, params.mode),
        (
            view::SnapshotWorkspace::Pcb,
            Some(view::SnapshotMode::CopperXray)
        )
    ) {
        let overlay = sparksmith_solidcraft::snapshot::SnapshotOverlayOptions {
            som_overlay: params.som_overlay,
            highlight_nets: params.highlight_nets.clone(),
        };
        let render_cam = match params.camera {
            Some(view::SnapshotCamera::Bottom) => {
                sparksmith_solidcraft::snapshot::SnapshotCamera::Bottom
            }
            _ => sparksmith_solidcraft::snapshot::SnapshotCamera::Top,
        };
        let out = sparksmith_solidcraft::snapshot::render_project_snapshot(
            project,
            sparksmith_solidcraft::snapshot::SnapshotMode::CopperXray,
            render_cam,
            width_px,
            height_px,
            &overlay,
        )
        .map_err(|why| {
            Box::new(sparksmith_automation::gate::refusal(
                "host.unavailable",
                "view.render_snapshot",
                &format!("offscreen copper_xray snapshot render failed: {why}"),
                "Check that the project board outline is valid and retry.",
            ))
        })?;
        (out.png, out.som_legend)
    } else if matches!(
        (params.workspace, params.mode),
        (
            view::SnapshotWorkspace::Pcb,
            Some(view::SnapshotMode::Layout)
        )
    ) && (params.som_overlay || !params.highlight_nets.is_empty())
    {
        let overlay = sparksmith_solidcraft::snapshot::SnapshotOverlayOptions {
            som_overlay: params.som_overlay,
            highlight_nets: params.highlight_nets.clone(),
        };
        let out = sparksmith_solidcraft::snapshot::render_project_snapshot(
            project,
            sparksmith_solidcraft::snapshot::SnapshotMode::Layout,
            sparksmith_solidcraft::snapshot::SnapshotCamera::Top,
            width_px,
            height_px,
            &overlay,
        )
        .map_err(|why| {
            Box::new(sparksmith_automation::gate::refusal(
                "host.unavailable",
                "view.render_snapshot",
                &format!("offscreen SoM snapshot render failed: {why}"),
                "Check that the project board outline is valid and retry.",
            ))
        })?;
        (out.png, out.som_legend)
    } else {
        let png =
            crate::viewport::capture_snapshot_png(project, view_mode, camera, width_px, height_px)
                .map_err(|why| {
                    Box::new(sparksmith_automation::gate::refusal(
                        "host.unavailable",
                        "view.render_snapshot",
                        &format!("offscreen snapshot render unavailable: {why}"),
                        "Ensure a GPU or software Vulkan adapter is available and retry.",
                    ))
                })?;
        (png, None)
    };
    let view_label = match (params.workspace, params.mode) {
        (view::SnapshotWorkspace::Schematic, _) => "schematic".to_owned(),
        (view::SnapshotWorkspace::Pcb, Some(view::SnapshotMode::Floorplan)) => {
            "pcb:floorplan".to_owned()
        }
        (view::SnapshotWorkspace::Pcb, Some(view::SnapshotMode::ThreeD)) => "pcb:3d".to_owned(),
        (view::SnapshotWorkspace::Pcb, Some(view::SnapshotMode::CopperXray)) => {
            "pcb:copper_xray".to_owned()
        }
        (view::SnapshotWorkspace::Pcb, _) => "pcb:layout".to_owned(),
    };
    Ok(view::SnapshotReply {
        png_base64: base64::engine::general_purpose::STANDARD.encode(png),
        width_px,
        height_px,
        view: view_label,
        som_legend,
    })
}

/// Where `assist.ask` leaves the question card it shows: the chat's host
/// takes it after the call, puts it in the conversation and holds the call
/// until the person answers.
#[derive(Default)]
pub(super) struct AskSlot {
    next: u64,
    pub shown: Option<(String, sparksmith_automation::workflow::ask::AskParams)>,
}

impl AskSlot {
    /// Keep `ask` as shown; answer its card's id.
    fn show(&mut self, ask: sparksmith_automation::workflow::ask::AskParams) -> String {
        self.next += 1;
        let card = format!("question-{}", self.next);
        self.shown = Some((card.clone(), ask));
        card
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::issues::Locate;
    use sparksmith_core::layout::{LayoutCommand, RouteRequest};
    use sparksmith_core::{Layer, Operation};

    type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    /// Two tracks selected together (a group) are both the selection the
    /// Issues view and the assistant read.
    #[test]
    fn a_group_of_two_tracks_is_the_window_selection() -> Fallible {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut engine = Engine::demo()?;
        let net = engine.project().nets.first().ok_or("no net")?.id;
        let [w, h] = engine.project().board_size.to_mm_f64();
        for y in [h - 2.0, h - 4.0] {
            engine.apply(
                engine.revision(),
                Operation::Layout(LayoutCommand::Route {
                    request: RouteRequest {
                        net,
                        start: [w - 6.0, y],
                        end: [w - 2.0, y],
                        width: 0.2,
                        layer: Layer::Top.into(),
                    },
                }),
            )?;
        }
        let tracks: Vec<_> = engine.project().tracks.iter().map(|t| t.id).collect();
        let [a, b] = tracks[..] else {
            return Err(format!("expected two tracks, got {tracks:?}").into());
        };
        let mut pcb = PcbEditor::default();
        let refs = [ObjectRef::Track { id: a }, ObjectRef::Track { id: b }];
        assert!(pcb.locate(&engine, &refs));
        assert_eq!(pcb.selected().tracks, [a, b].into());
        let shown = selection(
            Workspace::Pcb,
            &PartEditor::default(),
            &SchematicEditor::default(),
            &pcb,
            &engine,
        );
        assert_eq!(
            shown,
            vec![ObjectRef::Track { id: a }, ObjectRef::Track { id: b }]
        );
        Ok(())
    }
}
