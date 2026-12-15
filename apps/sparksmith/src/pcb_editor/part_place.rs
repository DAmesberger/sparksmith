//! Mechanical parts in Layout (docs/mechanical-parts.md): Place 3D part
//! (`pcb.place-part`, M) opens the part-file chooser in Place mode and
//! places the pick at the view centre on the side being viewed, with the
//! core `layout.place_part` built by the automation builder; the placed
//! part is then selected and moves, turns and changes side like any
//! footprint. A part placed over others moves, in the same undo step, to
//! the nearest spot where its courtyard is clear. The Placement card of a mechanical part gains a 3D part
//! section: its source, its parameters (each committed edit one
//! `layout.set_part`), the pad use and the BOM and pick-and-place flags.
//!
//! Place component (`pcb.place`) opens the Place palette over the board
//! (the schematic's palette, with its generators and favourites). A part
//! without pins it returns (a fiducial, a mounting hole, a logo) is put on
//! the board as a board-only part with one `component.place_board_only`,
//! at the view centre on the side being viewed, and selected; a part with
//! pins is refused with where to place it instead.
use super::PcbEditor;
use crate::kit;
use crate::part_chooser::{ChooserMode, ChooserPick, Evaluator, PartSource, values_form};
use crate::refusal::{self, Origin};
use egui::Ui;
use sparksmith_automation::session::mechanical_parts::{
    self as parts, PartFileSource, PlacePartFileParams, SetPartFileValuesParams,
};
use sparksmith_core::layout::LayoutCommand;
use sparksmith_core::library::generated::GeneratorScope;
use sparksmith_core::library::mechanical::PadUse;
use sparksmith_core::library::{FiducialRole, PadKind};
use sparksmith_core::model::Layer;
use sparksmith_core::model::PhysicalChoice;
use sparksmith_core::{
    BoardPlace, ComponentRef, DefinitionId, Engine, Id, InstanceCommand, Operation, Point, Project,
};
use sparksmith_solidcraft::models::part_file::PartValues;

const FIDUCIAL_REFUSAL_ID: &str = "pcb-place-fiducial";
const FIDUCIAL_GENERATOR: &str = "fiducial";
const FIDUCIAL_PRESET: &str = "fiducial-global-1mm";

/// In-flight state for `pcb.place-fiducial` when the project library does not
/// yet contain a global fiducial component and one must be generated off-thread.
#[derive(Default)]
pub(super) struct FiducialPlace {
    pending: bool,
    making: Option<crate::generators::Making>,
    sent: Option<(u64, Vec<DefinitionId>)>,
}

/// The 3D part section's state: the instance it shows, the values being
/// edited and the evaluation that lists the part's parameters.
#[derive(Default)]
pub(super) struct PartSection {
    instance: Option<(Id, u64)>,
    editing: PartValues,
    committed: PartValues,
    evaluator: Evaluator,
    refusal: Option<String>,
}

fn chooser_source(source: &PartSource) -> PartFileSource {
    match source {
        PartSource::Path(path) => PartFileSource::Path(path.to_string_lossy().into_owned()),
        PartSource::Builtin(name) => PartFileSource::Builtin(name.clone()),
        PartSource::Model(model) => PartFileSource::Model(*model),
    }
}

/// The grid a just-placed part is moved clear of other parts on (mm): the
/// placement grid of the view centre it is placed at.
const CLEAR_STEP_MM: f64 = 0.5;

/// The core `layout.place_part` of a chooser pick at `at` on `layer`.
pub(super) fn place_operation(
    engine: &Engine,
    pick: &ChooserPick,
    at: Point,
    layer: Layer,
) -> Result<Operation, String> {
    let mut params = PlacePartFileParams::new(chooser_source(&pick.source), at, engine.revision());
    params.source.values = pick.values.clone();
    params.placement.layer = Some(layer);
    params.source.licence = pick.licence.clone();
    parts::place_part_operation(engine, &params)
        .map(|(operation, _)| operation)
        .map_err(|e| crate::part_chooser::shown_message(&e.to_string()))
}

/// The symbol and footprint `component.place_board_only` takes for
/// `component`, when it can go on the board alone: it has a footprint and
/// no pins. Honors an explicit `physical` choice when provided.
pub fn board_part(
    project: &Project,
    component: ComponentRef,
    physical: Option<PhysicalChoice>,
) -> Option<(DefinitionId, PhysicalChoice)> {
    let published = project.library.component(component)?;
    if !published.definition.terminals.is_empty() {
        return None;
    }
    let first = sparksmith_core::instances::first_choices(project, component)?;
    let chosen = match physical {
        Some(choice) => {
            let b_ref = published.definition.implementation(choice.binding)?;
            let binding = project.library.binding(b_ref)?;
            if !binding
                .definition
                .footprints
                .iter()
                .any(|f| f.id == choice.footprint)
            {
                return None;
            }
            choice
        }
        None => first.physical?,
    };
    Some((first.representation, chosen))
}

/// Find an existing global fiducial component in `project.library`: zero
/// electrical terminals, and a footprint whose pads are all global fiducials.
pub fn find_global_fiducial(project: &Project) -> Option<ComponentRef> {
    for comp in project.library.latest_components() {
        if !comp.definition.terminals.is_empty() {
            continue;
        }
        let comp_ref = ComponentRef::new(comp.id, comp.revision);
        let Some((_, physical)) = board_part(project, comp_ref, None) else {
            continue;
        };
        let Some(binding_ref) = comp.definition.implementation(physical.binding) else {
            continue;
        };
        let Some(binding) = project.library.binding(binding_ref) else {
            continue;
        };
        let Some(fp_ref) = binding.definition.footprint(physical.footprint) else {
            continue;
        };
        let Some(fp) = project.library.footprint(fp_ref) else {
            continue;
        };
        if !fp.definition.pads.is_empty()
            && fp.definition.pads.iter().all(|pad| {
                pad.kind == PadKind::Fiducial
                    && pad.fiducial_role.unwrap_or(FiducialRole::Global) == FiducialRole::Global
            })
        {
            return Some(comp_ref);
        }
    }
    None
}

/// Request that generates the standard 1 mm global SMT fiducial component.
fn fiducial_make_request() -> crate::generators::MakeRequest {
    crate::generators::MakeRequest {
        generator: FIDUCIAL_GENERATOR.to_owned(),
        preset: Some(FIDUCIAL_PRESET.to_owned()),
        params: Default::default(),
        name: Some(FIDUCIAL_PRESET.to_owned()),
        values: Vec::new(),
    }
}

impl PcbEditor {
    /// Handle `pcb.place-fiducial`: reuse an existing global fiducial
    /// component in the project library immediately, or queue off-thread
    /// generation of `fiducial-global-1mm` on the next frame.
    pub(super) fn request_place_fiducial(&mut self, engine: &Engine) -> Option<Operation> {
        self.end_route();
        if let Some(component) = find_global_fiducial(engine.project()) {
            return self.place_fiducial_component(engine, component, false);
        }
        if self.fiducial_place.making.is_none() && self.fiducial_place.sent.is_none() {
            self.fiducial_place.pending = true;
        }
        None
    }

    /// Build the `component.place_board_only` operation for a global fiducial
    /// at the current view centre on the active viewing side (`Top`/`Bottom`).
    pub(super) fn place_fiducial_component(
        &mut self,
        engine: &Engine,
        component: ComponentRef,
        created: bool,
    ) -> Option<Operation> {
        let project = engine.project();
        let Some((representation, physical)) = board_part(project, component, None) else {
            self.tool_refused =
                Some("Can't place fiducial: fiducial component has no board footprint".to_owned());
            return None;
        };
        let [bw, bh] = project.board_size_mm();
        let centre = self.view_centre.unwrap_or([bw / 2.0, bh / 2.0]);
        let layer = if self.from_bottom {
            Layer::Bottom
        } else {
            Layer::Top
        };
        self.select_placed = Some(engine.revision());
        self.place_join = created.then(|| engine.revision());
        Some(Operation::Instance(InstanceCommand::PlaceBoardOnly {
            component,
            representation,
            physical,
            designator: None,
            at: Some(BoardPlace {
                position: centre.map(|v| (v * 2.0).round() / 2.0),
                rotation_deg: 0.0,
                layer,
            }),
        }))
    }

    /// Advance an in-flight `pcb.place-fiducial` generation & placement step.
    pub(super) fn poll_fiducial_place(
        &mut self,
        ctx: &egui::Context,
        engine: &Engine,
    ) -> Option<Operation> {
        let refusal_origin = Origin::Dialog(egui::Id::unique(FIDUCIAL_REFUSAL_ID));
        if self.fiducial_place.pending {
            self.fiducial_place.pending = false;
            if let Some(component) = find_global_fiducial(engine.project()) {
                return self.place_fiducial_component(engine, component, false);
            }
            match crate::generators::make(
                ctx,
                engine,
                fiducial_make_request(),
                crate::generators::Into::Part(GeneratorScope::Component),
            ) {
                Some(making) => {
                    self.fiducial_place.making = Some(making);
                }
                None => {
                    kit::toast::post(
                        ctx,
                        crate::kit::severity::Level::Warning,
                        "Couldn't start fiducial generator",
                        Vec::new(),
                    );
                }
            }
        }
        if let Some(done) = self
            .fiducial_place
            .making
            .as_mut()
            .and_then(|making| making.poll(engine))
        {
            self.fiducial_place.making = None;
            match done {
                Ok(operation) => {
                    refusal::mark(ctx, refusal_origin);
                    self.fiducial_place.sent = Some((
                        engine.revision(),
                        crate::generators::published_components(engine),
                    ));
                    return Some(operation);
                }
                Err(why) => {
                    kit::toast::post(
                        ctx,
                        crate::kit::severity::Level::Warning,
                        format!("Couldn't generate fiducial: {why}"),
                        Vec::new(),
                    );
                    return None;
                }
            }
        }
        if let Some((revision, before)) = self.fiducial_place.sent.clone() {
            if let Some(why) = refusal::claim(ctx, refusal_origin) {
                self.fiducial_place.sent = None;
                kit::toast::post(
                    ctx,
                    crate::kit::severity::Level::Warning,
                    format!("Couldn't generate fiducial: {why}"),
                    Vec::new(),
                );
            } else if !engine.still_at(revision) {
                self.fiducial_place.sent = None;
                let created = crate::generators::new_component(engine, &before)
                    .or_else(|| find_global_fiducial(engine.project()));
                if let Some(component) = created {
                    return self.place_fiducial_component(engine, component, true);
                }
            }
        }
        None
    }

    /// Select the just-placed board part once the engine has applied its
    /// placement, and schedule courtyard clearance nudging on the next frame.
    pub(super) fn settle_select_placed(&mut self, engine: &Engine) {
        if let Some(before) = self.select_placed
            && !engine.still_at(before)
        {
            self.select_placed = None;
            if let Some(last) = engine.project().instances.last() {
                self.set_selection(Some(last.id), None, None);
                self.clear_placed = Some((last.id, engine.revision()));
            }
        }
    }

    /// Place component was chosen since the last call: open the Place
    /// palette over the board.
    pub fn take_place_request(&mut self) -> bool {
        std::mem::take(&mut self.place_request)
    }

    /// The revision a just-created component's placement was sent at,
    /// once: the app joins it to the create, so one undo takes back both.
    pub fn take_place_join(&mut self) -> Option<u64> {
        self.place_join.take()
    }

    /// Put `component`, chosen in the Place palette, on the board at the
    /// view centre on the side being viewed (`created`: the palette has
    /// just made it); a part with pins is refused with a toast.
    pub fn place_board_part(
        &mut self,
        ctx: &egui::Context,
        engine: &Engine,
        component: ComponentRef,
        physical: Option<PhysicalChoice>,
        created: bool,
    ) -> Option<Operation> {
        let project = engine.project();
        let Some((representation, physical)) = board_part(project, component, physical) else {
            let name = project
                .library
                .component(component)
                .map_or_else(|| "The part".to_owned(), |c| c.meta.name.clone());
            let actions = if created {
                vec![kit::toast::ToastAction::Undo]
            } else {
                Vec::new()
            };
            kit::toast::post(
                ctx,
                crate::kit::severity::Level::Warning,
                crate::place_palette::board_refusal(&name),
                actions,
            );
            return None;
        };
        self.end_route();
        let [bw, bh] = project.board_size_mm();
        let centre = self.view_centre.unwrap_or([bw / 2.0, bh / 2.0]);
        let layer = if self.from_bottom {
            Layer::Bottom
        } else {
            Layer::Top
        };
        self.select_placed = Some(engine.revision());
        self.place_join = created.then(|| engine.revision());
        Some(Operation::Instance(InstanceCommand::PlaceBoardOnly {
            component,
            representation,
            physical,
            designator: None,
            at: Some(BoardPlace {
                position: centre.map(|v| (v * 2.0).round() / 2.0),
                rotation_deg: 0.0,
                layer,
            }),
        }))
    }

    /// The part just placed at the view centre, moved to the nearest spot
    /// where its courtyard is clear of the parts already there, the frame
    /// after it was placed: a `layout.move` the app joins to the placement,
    /// so one undo takes back both (QA BUG-S3-11). `None` when it is clear
    /// already, no clear spot is near, or the document changed since.
    pub(super) fn clear_placed_move(&mut self, engine: &Engine) -> Option<Operation> {
        let (instance, at) = self.clear_placed.take()?;
        if !engine.still_at(at) {
            return None;
        }
        let project = engine.project();
        let placement = project.placement_of(instance)?;
        let spot = sparksmith_core::layout::courtyard::clear_spot(
            project,
            instance,
            CLEAR_STEP_MM,
            sparksmith_core::layout::courtyard::CLEAR_SPOT_MAX_RINGS,
        )?;
        self.place_join = Some(engine.revision());
        Some(Operation::Layout(LayoutCommand::MoveParts {
            moves: vec![sparksmith_core::layout::arrange::PartMove {
                instance,
                position: spot,
                rotation_deg: placement.rotation_deg(),
                layer: placement.layer,
            }],
            copper: None,
        }))
    }

    /// The board point at the centre of the Layout view, where a part is
    /// placed (app tests).
    #[cfg(test)]
    pub fn view_centre(&self) -> Option<Point> {
        self.view_centre
    }

    /// Place 3D part…: open the chooser in Place mode.
    pub(super) fn open_part_chooser(&mut self) {
        self.end_route();
        self.part_chooser
            .open(ChooserMode::Place, None, PartValues::new());
    }

    /// Place 3D part… at the shipped part file `name`, as the Schematic
    /// part search hands one over.
    pub fn place_builtin_part(&mut self, name: String) {
        self.end_route();
        self.part_chooser.open(
            ChooserMode::Place,
            Some(crate::part_chooser::PartSource::Builtin(name)),
            PartValues::new(),
        );
    }

    /// Show the chooser while it is open and place its pick. The part the
    /// last placement made is selected once the engine has applied it.
    pub(super) fn part_chooser_frame(
        &mut self,
        ctx: &egui::Context,
        engine: &Engine,
    ) -> Option<Operation> {
        self.settle_select_placed(engine);
        let pick = self.part_chooser.show(ctx, engine)?;
        let project = engine.project();
        let [bw, bh] = project.board_size_mm();
        let centre = self.view_centre.unwrap_or([bw / 2.0, bh / 2.0]);
        let at = centre.map(|v| (v * 2.0).round() / 2.0);
        let layer = if self.from_bottom {
            Layer::Bottom
        } else {
            Layer::Top
        };
        match place_operation(engine, &pick, at, layer) {
            Ok(operation) => {
                if let PartSource::Path(path) = &pick.source {
                    self.part_chooser.remember(path.clone());
                }
                self.part_chooser.close();
                self.select_placed = Some(engine.revision());
                Some(operation)
            }
            Err(message) => {
                self.part_chooser.refused(message);
                None
            }
        }
    }

    /// The 3D part section of a placed mechanical part; `None` for any
    /// other part.
    pub(super) fn part_section(
        &mut self,
        ui: &mut Ui,
        engine: &Engine,
        id: Id,
    ) -> Option<Operation> {
        let Ok(placed) = parts::placed_part(engine, id) else {
            return None;
        };
        let state = &mut self.part_section;
        let key = (id, engine.revision());
        if state.instance != Some(key) {
            if state.instance.map(|(i, _)| i) != Some(id) {
                state.refusal = None;
            }
            state.instance = Some(key);
            state.editing = placed.values.clone();
            state.committed = placed.values.clone();
        }
        let source = PartSource::Model(placed.model);
        state
            .evaluator
            .request(ui.ctx(), engine, &source, &state.committed);
        state.evaluator.poll();
        let mut values = None;
        let mut flags = None;
        let mut remove = false;
        kit::section(ui, "pcb-part", "3D part", true, None, |ui| {
            kit::summary_row(ui, &placed.record.source, None);
            match state.evaluator.last().map(|e| &e.result) {
                Some(Ok(checked)) => {
                    values = values_form(
                        ui,
                        "pcb-part",
                        &checked.report.parameters,
                        &mut state.editing,
                        &state.committed,
                    );
                }
                Some(Err(message)) => {
                    kit::note(ui, message);
                }
                None => {
                    kit::note(ui, "Reading the part file…");
                }
            }
            let mut terminals = placed.record.pads == PadUse::Terminals;
            let mut bom = placed.record.bom;
            let mut pnp = placed.record.pick_and_place;
            let has_copper = placed.lands.iter().any(|l| l.shape.copper());
            // Each copper land can get a terminal that joins a net through
            // the part's symbol on a sheet; a part without copper has none.
            let a = ui
                .add_enabled_ui(has_copper, |ui| {
                    kit::check_row(ui, "Pads land terminals", &mut terminals)
                })
                .inner;
            let b = kit::check_row(ui, "In BOM", &mut bom);
            let c = kit::check_row(ui, "In pick-and-place", &mut pnp);
            if a || b || c {
                flags = Some((
                    if terminals {
                        PadUse::Terminals
                    } else {
                        PadUse::Mechanical
                    },
                    bom,
                    pnp,
                ));
            }
            if let Some(message) = &state.refusal {
                kit::note(ui, message);
            }
            remove = ui
                .button("Remove from board")
                .on_hover_text("Remove this part and its placement (one undo step)")
                .clicked();
        });
        if remove {
            return Some(Operation::Layout(LayoutCommand::RemovePart {
                instance: id,
            }));
        }
        if values.is_none() && flags.is_none() {
            return None;
        }
        let mut params = SetPartFileValuesParams {
            instance: id,
            values: values.unwrap_or_else(|| state.committed.clone()),
            pads: None,
            bom: None,
            pick_and_place: None,
            expected_revision: engine.revision(),
        };
        if let Some((pads, bom, pnp)) = flags {
            params.pads = Some(pads);
            params.bom = Some(bom);
            params.pick_and_place = Some(pnp);
        }
        match parts::set_part_operation(engine, &params) {
            Ok((operation, _)) => {
                state.refusal = None;
                state.committed = params.values;
                Some(operation)
            }
            Err(error) => {
                state.refusal = Some(crate::part_chooser::shown_message(&error.to_string()));
                state.editing = state.committed.clone();
                None
            }
        }
    }
}

#[cfg(test)]
mod fiducial_tests {
    use super::*;
    use sparksmith_core::layout::fiducial::placed_fiducials;
    use std::time::{Duration, Instant};

    fn apply_hosted(engine: &mut Engine, op: Operation) -> Result<(), Box<dyn std::error::Error>> {
        let rev = engine.revision();
        let evaluators = sparksmith_core::Evaluators {
            footprint: Some(&sparksmith_solidcraft::footprint::SketchEvaluator),
            board: crate::pcb_editor::board_shape::host_evaluator(),
        };
        engine.apply_hosted(rev, op, evaluators)?;
        Ok(())
    }

    #[test]
    fn place_fiducial_generates_once_reuses_nudges_clear_and_undoes()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut engine = Engine::demo()?;
        engine.set_generators(sparksmith_automation::session::generators::fixture_runtime());
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);

        let before_components = engine.project().library.latest_components().len();
        let before_instances = engine.project().instances.len();
        assert!(find_global_fiducial(engine.project()).is_none());

        let mut editor = PcbEditor::default();
        // Aim view centre directly onto an existing placement so clearance nudge triggers.
        let occupied = engine
            .project()
            .placements
            .first()
            .ok_or("demo has a placement")?
            .position_mm();
        editor.view_centre = Some(occupied);

        // First call: no fiducial in library -> queues generation.
        let first_op = editor.on_tool("place-fiducial", &engine);
        assert!(first_op.is_none(), "queues off-thread generation");

        // Poll until generator produces `library.generate`, apply, then poll placement.
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut generated = false;
        let mut placed = false;
        while Instant::now() < deadline && !placed {
            if let Some(op) = editor.poll_fiducial_place(&ctx, &engine) {
                let is_gen = matches!(
                    op,
                    Operation::Library(sparksmith_core::LibraryCommand::Generate(_))
                );
                apply_hosted(&mut engine, op)?;
                if let Some(join_rev) = editor.take_place_join() {
                    let _ = engine.join_last_step(join_rev);
                }
                if is_gen {
                    generated = true;
                } else {
                    placed = true;
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(generated, "fiducial-global-1mm should be generated");
        assert!(placed, "fiducial should be placed on the board");
        assert_eq!(
            engine.project().library.latest_components().len(),
            before_components + 1
        );
        assert_eq!(engine.project().instances.len(), before_instances + 1);

        // Settle selection + clear_placed nudge.
        editor.settle_select_placed(&engine);
        let fid1 = engine
            .project()
            .instances
            .last()
            .ok_or("placed fiducial")?
            .id;
        assert_eq!(editor.selected_instance(), Some(fid1));
        if let Some(move_op) = editor.clear_placed_move(&engine) {
            apply_hosted(&mut engine, move_op)?;
            if let Some(join_rev) = editor.take_place_join() {
                let _ = engine.join_last_step(join_rev);
            }
        }
        let placed_marks = placed_fiducials(engine.project());
        assert_eq!(placed_marks.len(), 1);
        assert_eq!(placed_marks[0].role, FiducialRole::Global);
        assert_eq!(placed_marks[0].layer, Layer::Top);

        // Second call: reuses the existing global fiducial immediately without
        // creating another library component.
        let second_op = editor
            .on_tool("place-fiducial", &engine)
            .ok_or("reuses existing fiducial synchronously")?;
        apply_hosted(&mut engine, second_op)?;
        assert_eq!(
            engine.project().library.latest_components().len(),
            before_components + 1,
            "must not duplicate fiducial component"
        );
        assert_eq!(engine.project().instances.len(), before_instances + 2);

        // Undo second placement, then undo first (generate + place + move) in one step.
        engine.undo()?;
        assert_eq!(engine.project().instances.len(), before_instances + 1);
        engine.undo()?;
        assert_eq!(
            engine.project().instances.len(),
            before_instances,
            "single undo removes generated component, placement, and clearance move"
        );
        assert_eq!(
            engine.project().library.latest_components().len(),
            before_components
        );
        Ok(())
    }
}
