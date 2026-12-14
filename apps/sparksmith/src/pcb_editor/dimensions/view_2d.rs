//! Layout's adapter: what a part dimension can reference, picked in the
//! board plane, and the frame that runs the shared tool, drawing and
//! in-place editing over the Layout canvas.
//!
//! Every part dimension is a measurement in the board plane, so every
//! reference has a trace there (docs/board-sketch-references.md §20). The
//! parts' 3D bodies are drawn as their **body traces**: each face square
//! to the board as its line, each vertical hole or boss as its centre,
//! listed once per package revision by the host off the UI thread
//! (`model::body_faces`) and moved with the placement as it is drawn, so
//! selection and the view never list them again. They show while the
//! Dimension tool is on, and for the hovered or selected part.
//!
//! With the tool, the pointer finds, nearest first within Solidcraft's 6
//! points: a part's origin, a body trace, a courtyard side, a pad (inside
//! it: its centre), a board edge. Hovering names it as the 3D view and
//! the card do ("J1 · front face"). A body trace is picked as the 3D view
//! picks that face: by the host, at the face's own point, on its body
//! (`model::pick_on`), so it makes the same reference. When several
//! parallel traces lie under the click (a shell's back face and the
//! insulator's in the same plane), a small chooser lists them by name and
//! body; the value is measured from the one chosen.
use super::draw::{Surface, trace_reference};
use super::state::{Picked, capital, seg_dist, words, words_with_body};
use super::view_3d::EDGE_REACH_PT;
use crate::kit;
use crate::pcb_editor::{BoardView, PcbEditor, Tool};
use crate::refusal;
use egui::{Color32, FontId, Pos2, Rect, Stroke, Ui, vec2};
use sparksmith_core::ids::PackageRef;
use sparksmith_core::layout::dimensions::model::{self, BodyFace};
use sparksmith_core::layout::dimensions::{FeatureGeometry, features, view};
use sparksmith_core::layout::outline::BoardShapeEvaluator;
use sparksmith_core::library::footprint_source::SketchRef;
use sparksmith_core::model::board::ConstraintTarget;
use sparksmith_core::model::dimension::{BoardRef, BoxSide, FeatureRef, PadPoint};
use sparksmith_core::{Engine, Id, Operation, Project};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::menu::menu_frame;
use sparksmith_ui::ui_kit::{Container, Surface as Panel};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};

/// Two traces count as one line on screen when they run within this
/// angle (its sine) of each other.
const PARALLEL: f64 = 0.017;

impl Surface for BoardView {
    fn to_screen(&self, p: [f64; 3]) -> Option<Pos2> {
        Some(self.screen([p[0], p[1]]))
    }
}

/// A package revision's body faces, or why it has none.
type Listed = Result<Arc<Vec<BodyFace>>, String>;

/// Lists body faces off the UI thread, one placement at a time.
struct Worker {
    jobs: Sender<(Arc<Project>, Id)>,
    done: Receiver<(Option<PackageRef>, Id, Listed)>,
}

impl Worker {
    fn start(ctx: egui::Context, evaluator: &'static dyn BoardShapeEvaluator) -> Option<Self> {
        let (jobs, inbox) = mpsc::channel::<(Arc<Project>, Id)>();
        let (outbox, done) = mpsc::channel();
        std::thread::Builder::new()
            .name("sparksmith-body-traces".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                while let Ok((project, placement)) = inbox.recv() {
                    let package = model::package_of(&project, placement);
                    let listed = model::body_faces(&project, evaluator, placement)
                        .map(|b| Arc::new(b.faces))
                        .map_err(|e| refusal::shown_error(&e));
                    if outbox.send((package, placement, listed)).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            }))
            .ok()?;
        Some(Self { jobs, done })
    }
}

/// What one option of the chooser picks.
#[derive(Clone, Debug)]
enum What {
    Face(Id, BodyFace),
    /// The pad at whose centre the click is.
    Pad(FeatureRef),
}

/// One option of the chooser: a pad or a face under the click.
#[derive(Clone, Debug)]
pub(super) struct Choice {
    what: What,
    /// "J1 · back face (Insulator)".
    words: String,
}

/// Faces stacked under one click (and the pad there), offered by name.
#[derive(Clone, Debug)]
pub(super) struct Chooser {
    at: Pos2,
    choices: Vec<Choice>,
    /// Each choice's row on screen last frame.
    rows: Vec<Rect>,
}

/// Layout's own state for part dimensions.
#[derive(Default)]
pub(in crate::pcb_editor) struct Layout2d {
    /// Body faces by package revision: listed, or being listed (`None`).
    bodies: Vec<(PackageRef, Option<Listed>)>,
    worker: Option<Worker>,
    /// The chooser open over stacked traces.
    pub(super) choosing: Option<Chooser>,
    /// The canvas mapping drawn last frame (for tests to aim at the board).
    #[cfg_attr(not(test), allow(dead_code))]
    view: Option<BoardView>,
}

impl Layout2d {
    fn listed(&self, package: PackageRef) -> Option<&Option<Listed>> {
        self.bodies
            .iter()
            .find(|(p, _)| *p == package)
            .map(|(_, l)| l)
    }

    /// Take what the worker has listed.
    fn poll(&mut self) {
        let Some(worker) = &self.worker else {
            return;
        };
        while let Ok((package, _, listed)) = worker.done.try_recv() {
            let Some(package) = package else {
                continue;
            };
            match self.bodies.iter_mut().find(|(p, _)| *p == package) {
                Some(slot) => slot.1 = Some(listed),
                None => self.bodies.push((package, Some(listed))),
            }
        }
    }
}

/// A body face under the pointer: its part, the face and its trace in
/// the board, and how far it is (points).
#[derive(Clone, Debug)]
struct FaceHit {
    instance: Id,
    face: BodyFace,
    board: FeatureGeometry,
    distance: f32,
}

/// What a click with the tool would pick in Layout.
#[derive(Clone, Debug)]
enum Found {
    /// Body faces, nearest first; more than one when they lie on one line
    /// at this zoom.
    /// With the pad whose centre is under the pointer too, offered first.
    Faces(Vec<FaceHit>, Option<(FeatureRef, FeatureGeometry)>),
    /// An origin, pad centre or courtyard side.
    Feature(FeatureRef, FeatureGeometry),
    /// A board edge (a curve) or a mounting hole (its centre point).
    Board(SketchRef, FeatureGeometry),
}

/// How far `p` is from `g` on screen (points): a line or arc along it, a
/// point or circle at its centre.
fn screen_distance(view: &BoardView, g: &FeatureGeometry, p: Pos2) -> f32 {
    match *g {
        FeatureGeometry::Point { at } | FeatureGeometry::Circle { center: at, .. } => {
            view.screen(at.to_mm_f64()).distance(p)
        }
        FeatureGeometry::Line { a, b } => {
            seg_dist(p, view.screen(a.to_mm_f64()), view.screen(b.to_mm_f64()))
        }
        FeatureGeometry::Arc { start, arc } => {
            super::draw::arc_points(start.to_mm_f64(), arc.end.to_mm_f64(), arc.to_bulge(start))
                .windows(2)
                .map(|w| seg_dist(p, view.screen(w[0]), view.screen(w[1])))
                .fold(f32::INFINITY, f32::min)
        }
    }
}

/// The unit direction of a line, or `None` for anything else.
fn direction(g: &FeatureGeometry) -> Option<[f64; 2]> {
    let FeatureGeometry::Line { a, b } = *g else {
        return None;
    };
    let a = a.to_mm_f64();
    let b = b.to_mm_f64();
    let d = [b[0] - a[0], b[1] - a[1]];
    let len = d[0].hypot(d[1]);
    (len > 1e-9).then(|| [d[0] / len, d[1] / len])
}

/// Whether two traces read as one under the pointer: two lines running
/// the same way, or two points.
fn stacked(a: &FeatureGeometry, b: &FeatureGeometry) -> bool {
    match (direction(a), direction(b)) {
        (Some(u), Some(v)) => (u[0] * v[1] - u[1] * v[0]).abs() <= PARALLEL,
        (None, None) => matches!(
            (a, b),
            (FeatureGeometry::Point { .. }, FeatureGeometry::Point { .. })
        ),
        _ => false,
    }
}

/// The faint colour of body traces: apart from pads, silkscreen and the
/// courtyard.
fn body_ink() -> Color32 {
    Tokens::get().surface_accent.gamma_multiply(0.6)
}

impl PcbEditor {
    /// The body faces of `instance`'s package revision, once listed.
    fn faces_of(&self, project: &Project, instance: Id) -> Option<&[BodyFace]> {
        let package = model::package_of(project, instance)?;
        match self.dims.layout.listed(package)? {
            Some(Ok(faces)) => Some(faces.as_slice()),
            _ => None,
        }
    }

    /// Whether a reference is no face inside its body (the wall of a pin's
    /// hole), as its part's listed faces say (`BodyFace::outer`).
    pub(in crate::pcb_editor) fn outer_face(&self, project: &Project, r: &BoardRef) -> bool {
        let BoardRef::Part(FeatureRef::Face { placement, face }) = r else {
            return true;
        };
        let listed = self.faces_of(project, *placement).unwrap_or_default();
        listed
            .iter()
            .find(|f| f.face.body == face.body && f.face.face == face.face)
            .is_none_or(|f| f.outer)
    }

    /// Ask the worker for the body faces of `parts` not yet listed.
    fn request_bodies(&mut self, ctx: &egui::Context, engine: &Engine, parts: &[Id]) {
        let Some(evaluator) = self.shape.evaluator else {
            return;
        };
        let project = engine.project();
        for &part in parts {
            let Some(package) = model::package_of(project, part) else {
                continue;
            };
            if self.dims.layout.listed(package).is_some() {
                continue;
            }
            if self.dims.layout.worker.is_none() {
                self.dims.layout.worker = Worker::start(ctx.clone(), evaluator);
            }
            let Some(worker) = &self.dims.layout.worker else {
                return;
            };
            if worker
                .jobs
                .send((Arc::clone(engine.project_arc()), part))
                .is_ok()
            {
                self.dims.layout.bodies.push((package, None));
            }
        }
    }

    /// Body faces still being listed (for tests: frames run until none).
    #[cfg(test)]
    pub fn body_traces_pending(&self) -> usize {
        self.dims
            .layout
            .bodies
            .iter()
            .filter(|(_, l)| l.is_none())
            .count()
    }

    /// Where a board point was on the Layout canvas last frame.
    #[cfg(test)]
    pub fn layout_to_screen(&self, p: [f64; 2]) -> Option<Pos2> {
        self.dims.layout.view.map(|v| v.screen(p))
    }

    /// The chooser's rows: each face's words and its row on screen.
    #[cfg(test)]
    pub fn dimension_chooser(&self) -> Option<Vec<(String, Rect)>> {
        self.dims.layout.choosing.as_ref().map(|c| {
            c.choices
                .iter()
                .map(|o| o.words.clone())
                .zip(c.rows.iter().copied())
                .collect()
        })
    }

    /// Install the result of a synthetic host listing for pointer-event tests.
    #[cfg(test)]
    pub(crate) fn set_listed_body_faces(&mut self, package: PackageRef, faces: Vec<BodyFace>) {
        self.dims.layout.bodies.retain(|(p, _)| *p != package);
        self.dims
            .layout
            .bodies
            .push((package, Some(Ok(Arc::new(faces)))));
    }

    /// Visit the cached faces in placement order; only their board-plane
    /// coordinates change while drawing or looking for a pointer hit.
    fn visit_board_faces(
        &self,
        project: &Project,
        instance: Id,
        mut visit: impl FnMut(&BodyFace, FeatureGeometry),
    ) {
        let (Some(faces), Some(placement)) = (
            self.faces_of(project, instance),
            project.placement_of(instance),
        ) else {
            return;
        };
        let mut to_board = view::part_transform(placement);
        let delta = self.drag_delta(instance);
        to_board.translate = [
            to_board.translate[0] + delta[0],
            to_board.translate[1] + delta[1],
        ];
        for face in faces {
            visit(face, view::transformed(face.trace, &to_board));
        }
    }

    /// What a click at `p` (screen) would pick with the tool.
    fn found_at(&self, project: &Project, view: &BoardView, p: Pos2) -> Option<Found> {
        let reach = EDGE_REACH_PT;
        fn nearest(items: impl Iterator<Item = (f32, Found)>, reach: f32) -> Option<Found> {
            items
                .filter(|(d, _)| *d <= reach)
                .min_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(_, f)| f)
        }
        // An origin: a point, the smallest target, first.
        let origins = project.placements.iter().map(|pl| {
            let at = pl.position;
            let feature = FeatureRef::Origin {
                target: ConstraintTarget::Placement(pl.instance),
            };
            (
                view.screen(at.to_mm_f64()).distance(p),
                Found::Feature(feature, FeatureGeometry::Point { at }),
            )
        });
        if let Some(found) = nearest(origins, reach) {
            return Some(found);
        }
        // A mounting hole, from its centre to its rim: its centre point
        // (QA BUG-S3-10).
        let at = view.world(p);
        let mm = f64::from(reach / view.view.scale.max(1e-6));
        if let Some((point, centre)) = view::board_hole_at(project, at, mm)
            && let Ok(centre_nm) = sparksmith_core::units::PointNm::from_mm_f64_rounded(centre)
        {
            return Some(Found::Board(
                SketchRef::Point(point),
                FeatureGeometry::Point { at: centre_nm },
            ));
        }
        // The pad the pointer is in, and at its centre: a point, offered
        // before the faces there.
        let layers = self.seen();
        let pad = self.pick_pad(at, |pad| layers.pad(pad)).and_then(|pad| {
            let feature = FeatureRef::Pad {
                placement: pad.instance,
                pad: pad.pad.id,
                at: PadPoint::Centre,
            };
            let center_nm =
                sparksmith_core::units::PointNm::from_mm_f64_rounded(pad.center()).ok()?;
            Some((feature, FeatureGeometry::Point { at: center_nm }))
        });
        let centred = pad
            .clone()
            .filter(|(_, g)| screen_distance(view, g, p) <= reach);
        // Body traces, and those stacked with the nearest.
        let mut hits = Vec::new();
        for pl in &project.placements {
            self.visit_board_faces(project, pl.instance, |face, board| {
                let distance = screen_distance(view, &board, p);
                if distance <= reach {
                    hits.push(FaceHit {
                        instance: pl.instance,
                        face: face.clone(),
                        board,
                        distance,
                    });
                }
            });
        }
        hits.sort_by(|a, b| a.distance.total_cmp(&b.distance));
        if let Some(first) = hits.first().map(|h| h.board) {
            hits.retain(|h| stacked(&first, &h.board));
            return Some(Found::Faces(hits, centred));
        }
        if let Some((feature, centre)) = centred {
            return Some(Found::Feature(feature, centre));
        }
        // Courtyard sides.
        let sides = project.placements.iter().flat_map(|pl| {
            [BoxSide::Left, BoxSide::Right, BoxSide::Bottom, BoxSide::Top]
                .into_iter()
                .filter_map(move |side| {
                    let feature = FeatureRef::Courtyard {
                        placement: pl.instance,
                        side: Some(side),
                    };
                    let local = features::geometry(project, &feature).ok()?;
                    let board = view::transformed(local, &view::part_transform(pl));
                    Some((
                        screen_distance(view, &board, p),
                        Found::Feature(feature, board),
                    ))
                })
        });
        if let Some(found) = nearest(sides, reach) {
            return Some(found);
        }
        // A pad, from inside it: its centre.
        if let Some((feature, centre)) = pad {
            return Some(Found::Feature(feature, centre));
        }
        // A board edge.
        view::board_curve_at(project, self.shape.evaluator, at, mm)
            .map(|(curve, geometry)| Found::Board(SketchRef::Curve(curve), geometry))
    }

    /// A body face picked as the 3D view picks it: by the host, at the
    /// face's own point, on its body.
    fn pick_face(
        &self,
        project: &Project,
        instance: Id,
        face: &BodyFace,
        named_by_body: bool,
    ) -> Result<Picked, String> {
        let placement = project
            .placement_of(instance)
            .ok_or("The part is not on the board")?;
        let at = model::board_point(project, placement, face.at);
        let mut picked = self.pick_model_at(project, instance, at, 0.0, Some(&face.face.body.0))?;
        if named_by_body {
            picked.words = words_with_body(
                project,
                self.shape.evaluator,
                &picked.reference,
                Some(&face.trace),
                face.outer,
            );
        }
        Ok(picked)
    }

    /// The words a found thing reads in, for its hover tag.
    fn found_words(&self, project: &Project, found: &Found) -> String {
        let evaluator = self.shape.evaluator;
        match found {
            Found::Faces(hits, pad) => {
                let Some(first) = hits.first() else {
                    return String::new();
                };
                let r = BoardRef::Part(FeatureRef::Face {
                    placement: first.instance,
                    face: first.face.face.clone(),
                });
                let local = Some(&first.face.trace);
                let one = match pad {
                    Some((f, _)) => {
                        words(project, evaluator, &BoardRef::Part(f.clone()), None, true)
                    }
                    None => words(project, evaluator, &r, local, first.face.outer),
                };
                match hits.len() + usize::from(pad.is_some()) {
                    1 => one,
                    n => format!("{one} and {} more: click to choose", n - 1),
                }
            }
            Found::Feature(f, _) => {
                words(project, evaluator, &BoardRef::Part(f.clone()), None, true)
            }
            Found::Board(board, _) => words(
                project,
                evaluator,
                &BoardRef::Board(board.clone()),
                None,
                true,
            ),
        }
    }

    /// The start of a Layout frame: refusals of the values sent last frame.
    pub(in crate::pcb_editor) fn layout_dimension_start(&mut self, ui: &Ui, engine: &Engine) {
        self.dimension_frame_start(ui, engine);
    }

    /// Esc in Layout with the Dimension tool on (`pcb.cancel`): the chooser
    /// closes, else the picks drop, else the tool ends.
    pub(in crate::pcb_editor) fn layout_dimension_cancel(&mut self) {
        self.cancel_dimension();
    }

    /// Delete in Layout (`pcb.delete`) with a dimension selected: its
    /// `layout.dimension_delete`, one undo step.
    pub(in crate::pcb_editor) fn layout_dimension_delete(&mut self) -> Option<Operation> {
        self.delete_dimension()
    }

    /// A primary click on the Layout canvas at `at` (screen), with the
    /// Dimension tool on or on a drawn dimension. `true` when it was taken.
    pub(in crate::pcb_editor) fn layout_dimension_click(
        &mut self,
        ui: &Ui,
        project: &Project,
        view: &BoardView,
        at: Pos2,
    ) -> bool {
        let armed = self.tool == Tool::Dimension;
        if self.dims.layout.choosing.take().is_some() {
            // A click away from the chooser closes it.
            return true;
        }
        let double = ui.input(|i| {
            let primary = egui::PointerButton::Primary;
            i.pointer.button_double_clicked(primary) || i.pointer.button_triple_clicked(primary)
        });
        if self.click_drawn_dimension(project, at, double) {
            return true;
        }
        if !armed {
            return false;
        }
        self.begin_pick();
        let found = self.found_at(project, view, at);
        let picked = match found {
            None => None,
            Some(Found::Faces(hits, pad)) if hits.len() > 1 || pad.is_some() => {
                let evaluator = self.shape.evaluator;
                let pad = pad.map(|(f, _)| Choice {
                    words: words(project, evaluator, &BoardRef::Part(f.clone()), None, true),
                    what: What::Pad(f),
                });
                let faces = hits.into_iter().map(|h| {
                    let r = BoardRef::Part(FeatureRef::Face {
                        placement: h.instance,
                        face: h.face.face.clone(),
                    });
                    let local = Some(&h.face.trace);
                    Choice {
                        words: words_with_body(project, evaluator, &r, local, h.face.outer),
                        what: What::Face(h.instance, h.face),
                    }
                });
                let choices = pad.into_iter().chain(faces).collect();
                self.dims.error = None;
                self.dims.layout.choosing = Some(Chooser {
                    at,
                    choices,
                    rows: Vec::new(),
                });
                return true;
            }
            Some(Found::Faces(hits, _)) => hits
                .first()
                .map(|h| self.pick_face(project, h.instance, &h.face, false)),
            Some(Found::Feature(f, _)) => Some(self.pick_feature(project, f)),
            Some(Found::Board(board, geometry)) => {
                Some(Ok(self.pick_board(project, board, geometry)))
            }
        };
        self.take_pick(picked);
        true
    }

    /// Part dimensions on the Layout canvas, after the board is drawn: the
    /// body traces, the tool's hover and its name, the dimensions, the
    /// chooser and the value fields. `hovered_part` is the part under the
    /// pointer; `pointer` is where it is, when it is over the canvas.
    pub(in crate::pcb_editor) fn layout_dimensions(
        &mut self,
        ui: &mut Ui,
        painter: &egui::Painter,
        view: &BoardView,
        engine: &Engine,
        pointer: Option<Pos2>,
        hovered_part: Option<Id>,
    ) -> Option<Operation> {
        let project = engine.project();
        let t = Tokens::get();
        let armed = self.tool == Tool::Dimension;
        self.dims.layout.poll();
        self.dims.layout.view = Some(*view);
        // The parts whose body traces show.
        let parts: Vec<Id> = if armed {
            project.placements.iter().map(|p| p.instance).collect()
        } else {
            hovered_part
                .into_iter()
                .chain(self.instance)
                .chain(self.also.iter().copied())
                .collect()
        };
        self.request_bodies(ui.ctx(), engine, &parts);
        let ink = Stroke::new(1.0, body_ink());
        for &part in &parts {
            self.visit_board_faces(project, part, |_, board| match board {
                FeatureGeometry::Point { at } => {
                    painter.circle_stroke(view.screen(at.to_mm_f64()), 2.5, ink);
                }
                ref g => trace_reference(painter, view, g, 0.0, ink),
            });
        }
        // The tool's hover: the trace or feature a click picks, named.
        let choosing = self.dims.layout.choosing.is_some();
        let free = pointer.filter(|p| armed && !choosing && !self.over_dimension_label(*p));
        if let Some(p) = free
            && let Some(found) = self.found_at(project, view, p)
        {
            let hover = Stroke::new(2.0, t.hover_edge);
            match &found {
                Found::Faces(hits, pad) => {
                    for h in hits {
                        trace_reference(painter, view, &h.board, 0.0, hover);
                    }
                    if let Some((_, g)) = pad {
                        trace_reference(painter, view, g, 0.0, hover);
                    }
                }
                Found::Feature(_, g) | Found::Board(_, g) => {
                    trace_reference(painter, view, g, 0.0, hover);
                }
            }
            let text = capital(&self.found_words(project, &found));
            let galley =
                painter.layout_no_wrap(text, FontId::proportional(t.font_small), t.hover_edge);
            let at = p + vec2(14.0, 14.0);
            let back = Rect::from_min_size(at, galley.size() + vec2(t.space_8, t.space_4));
            painter.rect_filled(back, t.radius_sm, t.panel);
            painter.galley(at + vec2(t.space_4, t.space_2), galley, t.hover_edge);
        }
        self.paint_datums(ui, painter, view, engine, self.interface_shown);
        self.paint_dimensions(ui, painter, view, project, true);
        self.chooser(ui, project);
        self.dimension_fields(ui, engine)
    }

    /// The chooser over stacked traces: one row per face, by name and
    /// body, with how high it reaches; a row picks it.
    fn chooser(&mut self, ui: &mut Ui, project: &Project) {
        let Some(chooser) = self.dims.layout.choosing.as_mut() else {
            return;
        };
        let t = Tokens::get();
        let mut chosen = None;
        let mut rows = Vec::new();
        let ctx = ui.ctx().clone();
        Container::new(&ctx, Panel::Popup)
            .area(egui::Id::unique("pcb-dimension-chooser"))
            .fixed_pos(chooser.at + vec2(8.0, 8.0))
            .constrain(true)
            .order(egui::Order::Foreground)
            .show(&ctx, |ui| {
                menu_frame(ui, |ui| {
                    kit::note(ui, "Here: pick one");
                    for (i, choice) in chooser.choices.iter().enumerate() {
                        let detail = match &choice.what {
                            What::Face(_, face) => format!(
                                "\n{}–{} mm high",
                                kit::number_text(super::state::round_um(face.z[0])),
                                kit::number_text(super::state::round_um(face.z[1]))
                            ),
                            What::Pad(_) => String::new(),
                        };
                        // The face on its line and how high it reaches
                        // under it, dim: in the menu's width a row on
                        // one line wraps mid-phrase.
                        let mut job = egui::text::LayoutJob::default();
                        job.append(
                            &capital(&choice.words),
                            0.0,
                            egui::TextFormat::simple(
                                FontId::proportional(t.font_label),
                                t.form_ink,
                            ),
                        );
                        job.append(
                            &detail,
                            0.0,
                            egui::TextFormat::simple(
                                FontId::proportional(t.font_small),
                                t.form_dim,
                            ),
                        );
                        let response = ui.add(
                            egui::Button::new(job)
                                .frame(false)
                                .min_size(vec2(0.0, t.control_height)),
                        );
                        rows.push(response.rect);
                        if response.clicked() {
                            chosen = Some(i);
                        }
                    }
                });
            });
        chooser.rows = rows;
        if let Some(i) = chosen
            && let Some(chooser) = self.dims.layout.choosing.take()
            && let Some(choice) = chooser.choices.get(i)
        {
            let picked = match &choice.what {
                What::Face(instance, face) => self.pick_face(project, *instance, face, true),
                What::Pad(f) => self.pick_feature(project, f.clone()),
            };
            self.take_pick(Some(picked));
        }
    }
}
