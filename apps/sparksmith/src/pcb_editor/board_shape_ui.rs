//! The Board shape mode on the Layout canvas and in the right column: the
//! ribbon of sketch and board tools, the board sketch drawn over the board
//! (curves coloured by the solver as in the Footprint tab, named edges,
//! cutouts, holes and dimensions with their parameters), the live point
//! drag, and the Board shape tool card with the armed tool's options, the
//! selection's actions, the parameters and the named edges.
//!
//! Every finished gesture is one `board.edit` (one undo step); nothing here
//! changes the document by itself. The board parameters section is shared
//! with the Board card, so editing a parameter there re-solves the board
//! and moves the parts constrained to its edges.
use super::board_shape::{
    self as shape, CutoutShape, Gesture, Scene, ShapeOptions, ShapeTool, Step,
};
use super::{BoardInk, BoardView, PcbEditor, ZOOM_RANGE, board_view, zoom_pan};
use crate::kit::{self, ToolCard, list};
use crate::part_editor::{footprint_dims as dims, footprint_params};
use crate::refusal::{self, Origin};
use crate::sketch_glyphs;
use egui::{Align2, Color32, PointerButton, Pos2, Rect, Sense, Shape, Stroke, Ui, vec2};
use sparksmith_core::layout::outline::{BoardCommand, BoardEdit, BoardShapeEvaluator};
use sparksmith_core::library::footprint_source::{
    FootprintParam, ParamName, SketchBlob, SketchConstraintId, SketchPointId, SketchRef,
};
use sparksmith_core::library::{Outline, Segment, bulge_arc};
use sparksmith_core::model::board::{BoardSketch, CutoutKind, ShapeFaultKind, SolvedBoard};
use sparksmith_core::{BoardShape, Engine, Operation, Point, Project};
use sparksmith_solidcraft::footprint::view::{
    self as sketch_view, LiveSketch, ParamEvaluation, SketchView, SolveReport, ViewGeometry,
};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit;
use sparksmith_ui::ui_kit::type_face;

/// Pick and snap distance, in pixels.
const PICK_PX: f32 = 7.0;
/// How near the pointer is to a constraint glyph that stays shown, in pixels.
const GLYPH_REACH_PX: f32 = 10.0;
/// Chord tolerance of drawn outlines, mm.
const CHORD_MM: f64 = 0.02;

/// The loaded board sketch of one revision.
pub(super) struct Loaded {
    /// When the sketch came to be shown: the opening and revision.
    key: (u64, u64),
    /// The last revision it was found unchanged at.
    seen: (u64, u64),
    /// The sketch and parameters shown.
    shown: (SketchBlob, Vec<FootprintParam>),
    pub(super) view: SketchView,
    live: Option<LiveSketch>,
    report: Option<SolveReport>,
    values: Vec<ParamEvaluation>,
}

impl Loaded {
    fn shows(&self, board: &BoardSketch) -> bool {
        self.shown.0 == board.sketch && self.shown.1 == board.parameters
    }
}

/// A point being dragged: each frame shows what a release there does.
struct Drag {
    point: SketchPointId,
    /// The sketch the drag started from: what the release edits.
    live: LiveSketch,
    /// The sketch as the last frame left it, and the point's place in it.
    shown: LiveSketch,
    at: Point,
    /// What a release does; none when the point cannot move.
    edits: Vec<BoardEdit>,
}

/// A dimension placed with the Dimension tool and its value being typed.
pub(super) struct Draft {
    pub(super) new: shape::NewDimension,
    pub(super) text: String,
    /// The field takes the keyboard (with its text selected) until it has it.
    focus: bool,
}

/// A board-sketch dimension edited directly over its canvas callout label.
pub(super) struct DimInlineEdit {
    pub(super) id: SketchConstraintId,
    /// When the dimension binds a named board parameter (e.g. `width`),
    /// editing a numeric value/expression updates that driving parameter directly.
    pub(super) param: Option<(
        ParamName,
        sparksmith_core::library::footprint_source::ParamUnit,
    )>,
    original: String,
    pub(super) text: String,
    /// Frames left to request focus while opening or after a refusal.
    fresh: u8,
    /// True once the user typed or edited, so select-all stops overriding the cursor.
    owned: bool,
    pub(super) error: Option<String>,
    sent: Option<u64>,
}

/// The Board shape mode's state (editor state, never the document).
pub(super) struct ShapeMode {
    pub(super) active: bool,
    pub(super) tool: ShapeTool,
    pub(super) options: ShapeOptions,
    pub(super) gesture: Gesture,
    pub(super) selection: Vec<SketchRef>,
    /// Every constraint's glyph shows, not only those of what the pointer is
    /// on, the selection and the picks.
    pub(super) all_constraints: bool,
    /// The constraint the ribbon's split button shows: the last one armed.
    last_constraint: Option<ShapeTool>,
    /// The point or curve under the pointer.
    hover: Option<SketchRef>,
    /// The selected dimension, whose value field the card shows.
    pub(super) dimension: Option<SketchConstraintId>,
    dim_text: Option<(SketchConstraintId, String)>,
    /// That text was sent and not refused.
    dim_sent: bool,
    /// In-place text box over a drawn board-sketch dimension label.
    pub(super) dim_inline: Option<DimInlineEdit>,
    /// The dimension placed whose value is being typed.
    pub(super) draft: Option<Draft>,
    drag: Option<Drag>,
    /// The opening and the revision of its last change other than fill
    /// copper stored in the background, when the sketch was last looked at.
    document: (u64, u64),
    pub(super) loaded: Option<Loaded>,
    /// The host sketch engine (`board_shape::host_evaluator`).
    pub(super) evaluator: Option<&'static dyn BoardShapeEvaluator>,
    /// `board.start_sketch` was sent at this revision: the mode opens once
    /// the board has become a sketch.
    starting: Option<u64>,
    /// The parameters rows' text, per parameter, and the add row.
    pub(super) params: ParamRows,
    /// Dimension labels drawn last frame, for picking.
    labels: Vec<(SketchConstraintId, Rect)>,
    /// Constraint glyphs drawn last frame, for picking.
    pub(super) glyphs: Vec<sketch_glyphs::Placed>,
    errors: std::collections::BTreeMap<&'static str, String>,
    /// A text field had the keyboard when the canvas last ran. egui drops
    /// focus on Esc before the frame runs, so this decides whether that
    /// Esc was the field's (it only leaves the field) or the editor's.
    typing: bool,
}

impl Default for ShapeMode {
    fn default() -> Self {
        Self {
            active: false,
            tool: ShapeTool::Select,
            options: ShapeOptions::default(),
            gesture: Gesture::default(),
            selection: Vec::new(),
            all_constraints: false,
            last_constraint: None,
            hover: None,
            dimension: None,
            dim_text: None,
            dim_sent: false,
            dim_inline: None,
            draft: None,
            drag: None,
            document: (0, 0),
            loaded: None,
            evaluator: shape::host_evaluator(),
            starting: None,
            params: ParamRows::default(),
            labels: Vec::new(),
            glyphs: Vec::new(),
            errors: Default::default(),
            typing: false,
        }
    }
}

/// A refused parameter, why, and the document it was refused on
/// ([`ShapeMode::document`]).
type Refused = (ParamName, String, (u64, u64));

/// The parameters section's text buffers.
#[derive(Default)]
pub(super) struct ParamRows {
    key: Option<(u64, u64)>,
    /// The stored expressions the rows show.
    stored: std::collections::BTreeMap<ParamName, String>,
    exprs: std::collections::BTreeMap<ParamName, String>,
    pub(super) adding: bool,
    /// The added parameter sent; its row stays, with its text, until the
    /// board has it.
    add_sent: Option<ParamName>,
    pub(super) new_name: String,
    pub(super) new_expr: String,
    /// A refused row (`None`: the add row) and why.
    error: Option<(Option<ParamName>, String)>,
    /// The text that did not read, as it was committed.
    failed: Option<String>,
    /// A parameter whose committed value the engine refused: the row went
    /// back to the stored value, and the whole reason shows under it until
    /// the row is edited or the document changes (the board's key then).
    refused: Option<Refused>,
    /// The row whose commit was sent last, to claim its refusal.
    sent: Option<Option<ParamName>>,
    /// The parameter whose value is being edited in its row, and whether
    /// its field takes the keyboard this frame.
    editing: Option<(ParamName, bool)>,
    /// The value field drawn last, and in which pass: one not drawn the
    /// pass before was left while hidden.
    drawn: Option<(egui::Id, u64)>,
}

fn field_id(name: Option<&ParamName>) -> egui::Id {
    egui::Id::unique(("board-param", name.map(|n| n.0.clone())))
}

const DIM_FIELD: &str = "board-dimension";
const DIM_INLINE_FIELD: &str = "board-shape-dim-inline";
const DIM_INLINE_W: f32 = 128.0;

fn dim_inline_id() -> egui::Id {
    egui::Id::unique(DIM_INLINE_FIELD)
}

impl ParamRows {
    /// Discard any uncommitted or invalid parameter edit state and force a clean
    /// reload from the document's stored parameters on the next frame (S3-09).
    pub(super) fn cancel_edit(&mut self) {
        self.editing = None;
        self.error = None;
        self.failed = None;
        self.refused = None;
        self.sent = None;
        self.adding = false;
        self.add_sent = None;
        self.new_name.clear();
        self.new_expr.clear();
        self.exprs.clear();
        self.key = None;
        self.drawn = None;
    }
}

impl ShapeMode {
    /// The sketch the drag in progress shows.
    #[cfg(test)]
    pub(super) fn dragged(&self) -> Option<SketchView> {
        self.drag.as_ref().map(|d| d.shown.view())
    }

    pub(super) fn reset_gesture(&mut self) {
        self.gesture.clear();
        self.draft = None;
        self.drag = None;
    }

    /// Leave Board shape mode cleanly, discarding any uncommitted/invalid edits.
    pub(super) fn close(&mut self) {
        self.active = false;
        self.reset_gesture();
        self.dim_inline = None;
        self.dim_text = None;
        self.dim_sent = false;
        self.errors.clear();
        self.params.cancel_edit();
    }

    /// Esc: inline dimension edit, then the gesture (or the dimension waiting
    /// for its value), then the selection, then the tool, then the mode.
    /// Returns whether the mode stays open.
    pub(super) fn escape(&mut self) -> bool {
        if self.dim_inline.is_some() {
            self.dim_inline = None;
        } else if !self.gesture.is_empty() || self.drag.is_some() || self.draft.is_some() {
            self.reset_gesture();
        } else if !self.selection.is_empty() || self.dimension.is_some() {
            self.selection.clear();
            self.dimension = None;
        } else if self.tool != ShapeTool::Select {
            self.tool = ShapeTool::Select;
        } else {
            self.close();
        }
        self.active
    }

    pub(super) fn arm(&mut self, tool: ShapeTool) {
        self.reset_gesture();
        self.dim_inline = None;
        self.tool = tool;
        if matches!(tool, ShapeTool::Constrain(_)) {
            self.last_constraint = Some(tool);
        }
        if tool != ShapeTool::Select {
            self.selection.clear();
        }
    }

    fn load(&mut self, engine: &Engine, board: &BoardSketch) {
        let key = (engine.opening(), engine.revision());
        self.document = (engine.opening(), engine.content_revision());
        if let Some(l) = &mut self.loaded {
            if l.seen == key {
                return;
            }
            // Another revision of the same sketch and parameters (fill copper
            // stored, an edit elsewhere): everything shown is as it was, so
            // what is typed or dragged goes on.
            if l.seen.0 == key.0 && l.shows(board) {
                l.seen = key;
                return;
            }
        }
        let source = shape::source_of(board);
        let live = LiveSketch::load(&source, &[]).ok();
        let view = live
            .as_ref()
            .map(LiveSketch::view)
            .or_else(|| sketch_view::sketch_view(&source).ok())
            .unwrap_or_default();
        // Drop what the new revision no longer has.
        self.selection.retain(|r| match r {
            SketchRef::Point(p) => view.point(p).is_some(),
            SketchRef::Curve(c) => view.curve(c).is_some(),
            SketchRef::Constraint(k) => view.constraints.iter().any(|v| &v.id == k),
        });
        if self
            .dimension
            .as_ref()
            .is_some_and(|d| !view.constraints.iter().any(|k| &k.id == d))
        {
            self.dimension = None;
        }
        if self
            .dim_inline
            .as_ref()
            .is_some_and(|d| !view.constraints.iter().any(|k| k.id == d.id))
        {
            self.dim_inline = None;
        }
        // A dimension whose value was accepted is in this revision:
        // selected. One still typed stays while what it measures does.
        if let Some(draft) = self.draft.take() {
            let there = |r: &SketchRef| match r {
                SketchRef::Point(p) => view.point(p).is_some(),
                SketchRef::Curve(c) => view.curve(c).is_some(),
                SketchRef::Constraint(_) => false,
            };
            if view.constraints.iter().any(|k| k.id == draft.new.id) {
                self.dimension = Some(draft.new.id);
            } else if draft.new.refs.iter().all(there) {
                self.draft = Some(draft);
            }
        }
        // The Value field shows the new revision's value (an edit applied,
        // an undo), so no earlier text's error stands; a refused edit
        // leaves the revision, and its error, as they were.
        // Text still typed over a value that stays is kept.
        let text_of = |v: &SketchView, id: &SketchConstraintId| {
            let k = v.constraints.iter().find(|k| &k.id == id)?;
            Some(dims::field_text(k))
        };
        let typed = self.dim_text.take().filter(|(id, _)| {
            let before = self.loaded.as_ref().and_then(|l| text_of(&l.view, id));
            before.is_some()
                && before == text_of(&view, id)
                && !self.errors.contains_key(DIM_FIELD)
                && !self.dim_sent
        });
        self.dim_text = typed;
        self.dim_sent = false;
        self.errors.remove(DIM_FIELD);
        self.drag = None;
        self.loaded = Some(Loaded {
            key,
            seen: key,
            shown: (board.sketch.clone(), board.parameters.clone()),
            report: live.as_ref().map(LiveSketch::report),
            values: sketch_view::parameter_values(&source, &[]).unwrap_or_default(),
            view,
            live,
        });
    }
}

/// The parts that depend on what the constraints among `ids` hold, for a
/// warning before one is deleted.
fn held_note(project: &Project, view: &SketchView, ids: &[SketchRef]) -> Option<String> {
    let held = shape::held_by(view, ids);
    match sparksmith_core::layout::dimensions::dimensioned_to(project, &held) {
        0 => None,
        1 => Some("1 part is dimensioned to what this holds; it moves when that does".to_owned()),
        n => Some(format!(
            "{n} parts are dimensioned to what this holds; they move when that does"
        )),
    }
}

/// The board sketch, when the board is one.
pub(super) fn sketch_of(project: &Project) -> Option<&BoardSketch> {
    match &project.board_shape {
        BoardShape::Sketch(sketch) => Some(sketch),
        BoardShape::Rectangle => None,
    }
}

impl PcbEditor {
    /// Keep the mode with the document: it opens once a requested sketch
    /// exists and closes when the board is a rectangle again.
    pub(super) fn sync_shape(&mut self, engine: &Engine) {
        let project = engine.project();
        let is_sketch = sketch_of(project).is_some();
        if let Some(sent) = self.shape.starting
            && !engine.still_at(sent)
        {
            self.shape.starting = None;
            self.shape.active = is_sketch;
        }
        if !is_sketch {
            self.shape.active = false;
            self.shape.loaded = None;
            return;
        }
        if let Some(board) = sketch_of(project) {
            self.shape.load(engine, board);
        }
    }

    /// Whether Board Shape sketch mode is currently open.
    #[cfg(test)]
    pub fn shape_active(&self) -> bool {
        self.shape.active
    }

    /// Open the Board shape mode; a rectangular board is first turned
    /// into its sketch (`board.start_sketch`, one undo step).
    pub(super) fn enter_shape(&mut self, engine: &Engine) -> Option<Operation> {
        self.end_route();
        self.cancel_drag();
        self.shape.params.cancel_edit();
        self.shape.dim_inline = None;
        self.shape.errors.clear();
        self.shape.arm(ShapeTool::Select);
        if sketch_of(engine.project()).is_some() {
            self.shape.active = true;
            None
        } else {
            self.shape.starting = Some(engine.revision());
            Some(Operation::Board(BoardCommand::StartSketch))
        }
    }

    /// The Board card's SHAPE section: what the outline is, Edit shape…
    /// (the Board shape mode), and the board parameters, editable here so
    /// a parameter change re-solves the board and moves the parts on its
    /// edges.
    pub(super) fn board_shape_section(
        &mut self,
        ui: &mut Ui,
        engine: &Engine,
    ) -> Option<Operation> {
        let project = engine.project();
        let board = sketch_of(project);
        let summary = match board {
            None => "Rectangle".to_owned(),
            Some(b) => {
                // P2-8: Keep the Outline summary concise so "Sketch · 2 cutouts"
                // does not truncate next to the "Edit shape…" button.
                let mut parts = vec!["Sketch".to_owned()];
                if !b.solved.cutouts.is_empty() {
                    let n = b.solved.cutouts.len();
                    parts.push(if n == 1 {
                        "1 cutout".to_owned()
                    } else {
                        format!("{n} cutouts")
                    });
                } else if !b.holes.is_empty() {
                    let n = b.holes.len();
                    parts.push(if n == 1 {
                        "1 hole".to_owned()
                    } else {
                        format!("{n} holes")
                    });
                } else if !b.edges.is_empty() {
                    parts.push(format!("{} edges", b.edges.len()));
                }
                parts.join(" · ")
            }
        };
        let mut edit = false;
        kit::section(ui, "pcb-board-shape", "Shape", true, None, |ui| {
            kit::row(ui, "Outline", |ui| {
                edit = kit::summary_row(ui, &summary, Some("Edit shape…"));
            });
            let constrained = sparksmith_core::layout::dimensions::dimensioned(project, None);
            if constrained > 0 {
                kit::value_row(
                    ui,
                    "On edges",
                    &if constrained == 1 {
                        "1 part".to_owned()
                    } else {
                        format!("{constrained} parts")
                    },
                );
            }
        });
        let mut operation = if edit { self.enter_shape(engine) } else { None };
        if let Some(board) = board {
            self.claim_shape_refusals(ui.ctx());
            if let Some(op) = self.parameters_section(ui, board, false) {
                operation = Some(op);
            }
        }
        operation
    }

    /// The ribbon groups of the Board shape mode.
    pub(super) fn shape_groups(&self) -> Vec<crate::shell::Group> {
        use crate::shell::{Group, Tool as Button};
        let button = |tool: ShapeTool| {
            Button::new(tool.id(), tool.icon(), tool.label())
                .selected(self.shape.tool == tool)
                .tip(tool.hint())
        };
        let buttons =
            |tools: &[ShapeTool]| -> Vec<Button> { tools.iter().map(|t| button(*t)).collect() };
        let group = |label, tools: &[ShapeTool]| Group {
            label,
            tools: buttons(tools),
        };
        // A family is one split button, so the groups fit a small window:
        // the armed tool, else the last used, else the first.
        let family = |tools: &[ShapeTool], last: Option<ShapeTool>| {
            let shown = [Some(self.shape.tool), last, tools.first().copied()]
                .into_iter()
                .flatten()
                .find(|t| tools.contains(t))?;
            Some(Button::family(button(shown), buttons(tools)))
        };
        let mut sketch = buttons(&[
            ShapeTool::Select,
            ShapeTool::Line,
            ShapeTool::Arc,
            ShapeTool::Circle,
            ShapeTool::Rect,
        ]);
        let curves = [ShapeTool::Spline, ShapeTool::Ellipse, ShapeTool::Conic];
        sketch.extend(family(&curves, None));
        sketch.push(button(ShapeTool::Fillet));
        let constraints: Vec<ShapeTool> = ShapeTool::ALL
            .into_iter()
            .filter(|t| matches!(t, ShapeTool::Constrain(_)))
            .collect();
        let mut constrain = vec![button(ShapeTool::Dimension)];
        constrain.extend(family(&constraints, self.shape.last_constraint));
        constrain.push(
            Button::new(
                shape::CONSTRAINTS_TOOL,
                shape::CONSTRAINTS_ICON,
                shape::CONSTRAINTS_LABEL,
            )
            .selected(self.shape.all_constraints)
            .tip("Show every constraint; otherwise those of what you point at or select"),
        );
        vec![
            Group {
                label: "Sketch",
                tools: sketch,
            },
            Group {
                label: "Constrain",
                tools: constrain,
            },
            group(
                "Board",
                &[
                    ShapeTool::Cutout,
                    ShapeTool::Slot,
                    ShapeTool::Hole,
                    ShapeTool::NameEdge,
                ],
            ),
            Group {
                label: "Shape",
                tools: vec![
                    Button::new("bs-done", "finish", "Done").tip("Leave the board shape (Esc)"),
                ],
            },
        ]
    }

    /// A Board shape ribbon tool; `None` when `id` is not one.
    pub(super) fn shape_tool(&mut self, id: &str, engine: &Engine) -> Option<Option<Operation>> {
        if id == "board-shape" {
            return Some(self.enter_shape(engine));
        }
        if id == "bs-done" {
            self.shape.close();
            return Some(None);
        }
        if id == shape::CONSTRAINTS_TOOL {
            self.shape.all_constraints = !self.shape.all_constraints;
            return Some(None);
        }
        let tool = ShapeTool::from_id(id)?;
        self.shape.arm(tool);
        if tool == ShapeTool::NameEdge
            && self.shape.options.edge_name.is_empty()
            && let Some(board) = sketch_of(engine.project())
        {
            self.shape.options.edge_name = shape::next_edge_name(board);
        }
        Some(None)
    }

    /// The Board shape canvas: the board as Layout draws it, the sketch
    /// over it, and the armed tool's input.
    pub(super) fn shape_canvas(&mut self, ui: &mut Ui, engine: &Engine) -> Option<Operation> {
        let project = engine.project();
        let board = sketch_of(project)?;
        let t = Tokens::get();
        let (rect, response) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        if rect.width() <= 0.0 || rect.height() <= 0.0 {
            return None;
        }
        // As Layout's canvas: drawn under the docked cards, viewed in the
        // part they leave clear.
        let surface = rect;
        let rect = crate::shell::canvas_clear(ui.ctx(), surface);
        if response.dragged_by(PointerButton::Middle) {
            self.pan += response.drag_delta();
        }
        let wheel = self.trackpad.read(ui, false);
        if response.contains_pointer() && wheel.moves() {
            self.pan += wheel.pan;
            let zoom =
                (self.zoom * wheel.scale_factor()).clamp(*ZOOM_RANGE.start(), *ZOOM_RANGE.end());
            if zoom != self.zoom
                && let Some(p) = response.hover_pos()
            {
                self.pan = zoom_pan(rect, project.board_size_mm(), self.zoom, zoom, self.pan, p);
            }
            self.zoom = zoom;
        }
        let view = board_view(
            rect,
            project.board_size_mm(),
            self.zoom,
            self.pan,
            self.from_bottom,
        );
        let tolerance = f64::from(PICK_PX / view.view.scale);
        let pointer = response
            .interact_pointer_pos()
            .or_else(|| ui.input(|i| i.pointer.hover_pos()));
        let cursor = pointer.map(|p| view.world(p));
        let text_focused = ui.ctx().text_edit_focused();
        // A key that took the keyboard from a field this frame (Esc, Enter)
        // stays the field's (QA BUG-S3-08): the next one is the editor's.
        let typed = std::mem::replace(&mut self.shape.typing, text_focused);
        let popup = ui.ctx().any_popup_open();
        let mut operation = None;
        let mut refused = None;
        self.shape_dim_inline_answered(ui.ctx(), engine);
        // Enter, a double-click on the last point or a right-click ends a
        // spline (Solidcraft's spline tools).
        let mut finish = false;
        let mut open_inline_dim: Option<SketchConstraintId> = None;
        // Dispatch Board Shape hotkeys whenever no text field or popup is open,
        // even when the pointer rests over the ribbon (matching GUI-5). Esc,
        // Enter and Backspace stay with a focused widget (a parameter row
        // opens its value on Enter, a ribbon button presses), so they act
        // on the sketch only while nothing holds the keyboard; the tools'
        // single-letter keys work beside a focused button.
        if ui.is_enabled() && !text_focused && !typed && !popup && self.shape.dim_inline.is_none() {
            let ctx = ui.ctx().clone();
            if crate::keys::pressed(&ctx, "shape.cancel") {
                self.shape.escape();
            }
            if let Some(dim_id) = self.shape.dimension.clone()
                && matches!(self.shape.tool, ShapeTool::Select | ShapeTool::Dimension)
                && self.shape.gesture.is_empty()
                && self.shape.draft.is_none()
                && crate::keys::pressed(&ctx, "list.activate")
            {
                open_inline_dim = Some(dim_id);
            } else {
                finish = crate::keys::pressed(&ctx, "shape.finish");
            }
            let delete = crate::keys::pressed(&ctx, "shape.delete");
            // Backspace (or Delete) takes back the spline's last point.
            if delete && self.shape.tool == ShapeTool::Spline {
                self.shape.gesture.pending.pop();
            }
            for tool in ShapeTool::ALL {
                if crate::keys::pressed_tool_focused(&ctx, "shape", tool.id()) {
                    let _ = self.shape_tool(tool.id(), engine);
                }
            }
            if crate::keys::pressed_tool_focused(&ctx, "shape", shape::CONSTRAINTS_TOOL) {
                let _ = self.shape_tool(shape::CONSTRAINTS_TOOL, engine);
            }
            if crate::keys::pressed_focused(&ctx, "shape.construction") {
                self.shape.options.construction = !self.shape.options.construction;
            }
            if delete && self.shape.tool == ShapeTool::Select {
                operation = self.delete_shape_selection(&ctx, project, board);
            }
        }
        // Taken for the frame, so the gesture can update the mode's state.
        let Some(loaded) = self.shape.loaded.take() else {
            return operation;
        };
        // Drag a free point: the live sketch follows; release commits.
        if self.shape.tool == ShapeTool::Select && response.drag_started_by(PointerButton::Primary)
        {
            let start = ui
                .input(|i| i.pointer.press_origin())
                .map(|p| view.world(p));
            if let (Some(start), Some(live)) = (start, loaded.live.clone())
                && let Some(point) =
                    dims::pick_free_point(&loaded.view, loaded.report.as_ref(), start, tolerance)
            {
                self.shape.drag = Some(Drag {
                    point,
                    shown: live.clone(),
                    live,
                    at: start,
                    edits: Vec::new(),
                });
            }
        }
        if let (Some(drag), Some(at)) = (&mut self.shape.drag, cursor)
            && response.dragged_by(PointerButton::Primary)
            && let Ok(frame) = drag.live.drag(&drag.point, at)
        {
            let edits = shape::drop_edits(
                &loaded.view,
                &frame.sketch.view(),
                &drag.point,
                at,
                frame.at,
                tolerance,
            );
            drag.at = frame.at;
            drag.shown = frame.sketch;
            drag.edits = Vec::new();
            if edits.len() > 1
                && let Ok(joined) = drag.live.after(&edits)
            {
                drag.at = joined.point(&drag.point).unwrap_or(drag.at);
                drag.shown = joined;
            }
            if frame.moved || edits.len() > 1 {
                drag.edits = edits
                    .into_iter()
                    .map(|edit| BoardEdit::Sketch { edit })
                    .collect();
            }
        }
        if response.drag_stopped_by(PointerButton::Primary)
            && let Some(drag) = self.shape.drag.take()
        {
            operation = (!drag.edits.is_empty()).then(|| shape::operation(drag.edits));
        }
        if response.clicked_by(PointerButton::Secondary) {
            if self.shape.tool == ShapeTool::Spline && self.shape.gesture.pending.len() >= 2 {
                finish = true;
            } else {
                self.shape.reset_gesture();
            }
        }
        if (response.clicked_by(PointerButton::Primary)
            || response.double_clicked_by(PointerButton::Primary))
            && let Some(at) = cursor
        {
            let double = response.double_clicked_by(PointerButton::Primary);
            let additive = ui.input(|i| i.modifiers.shift || i.modifiers.command);
            let at_pointer = |drawn: &[sketch_glyphs::Placed]| {
                let at = pointer?;
                let (id, _) = drawn.iter().find(|(_, r)| r.contains(at))?;
                Some(id.clone())
            };
            let label = at_pointer(&self.shape.labels);
            let glyph = at_pointer(&self.shape.glyphs);
            if let Some(id) = label.filter(|_| {
                matches!(self.shape.tool, ShapeTool::Select | ShapeTool::Dimension)
                    && self.shape.gesture.is_empty()
            }) {
                if !additive {
                    self.shape.selection.clear();
                }
                self.shape.dimension = Some(id.clone());
                self.shape.dim_text = None;
                if double {
                    open_inline_dim = Some(id);
                }
            } else if self.shape.tool == ShapeTool::Select {
                let pick = glyph
                    .map(SketchRef::Constraint)
                    .or_else(|| dims::pick(&loaded.view, at, tolerance));
                if !additive {
                    self.shape.selection.clear();
                    self.shape.dimension = None;
                }
                if let Some(pick) = pick {
                    if let Some(k) = self.shape.selection.iter().position(|r| *r == pick) {
                        self.shape.selection.remove(k);
                    } else {
                        self.shape.selection.push(pick);
                    }
                }
            } else if let Some(evaluator) = self.shape.evaluator {
                let scene = Scene {
                    board,
                    view: &loaded.view,
                    evaluator,
                    tolerance,
                };
                let before = self.shape.gesture.pending.len();
                let step = shape::press(
                    self.shape.tool,
                    &self.shape.options,
                    &mut self.shape.gesture,
                    at,
                    &scene,
                );
                // A double-click finishes a spline only on its last point:
                // egui counts quick clicks anywhere as double (and a third
                // quick one, after the point before, as triple).
                finish |= self.shape.tool == ShapeTool::Spline
                    && (response.double_clicked() || response.triple_clicked())
                    && matches!(step, Ok(Step::More))
                    && self.shape.gesture.pending.len() == before;
                match step {
                    Ok(Step::Commit(commit)) => {
                        if self.shape.tool == ShapeTool::NameEdge {
                            self.shape.options.edge_name = bump_name(&self.shape.options.edge_name);
                        }
                        self.shape.dimension = None;
                        operation = Some(shape::operation(commit.edits));
                    }
                    Ok(Step::Dimension(new)) => {
                        self.shape.dimension = None;
                        self.shape.errors.remove(DIM_FIELD);
                        self.shape.draft = Some(Draft {
                            text: kit::number_text(new.value),
                            new,
                            focus: true,
                        });
                    }
                    Ok(Step::More) => {}
                    Err(error) => refused = Some(error),
                }
            } else {
                refused = Some(sparksmith_core::Error::Unsupported(
                    "board.evaluator: board sketches need the host's sketch engine".into(),
                ));
            }
        }
        if finish && let Some(evaluator) = self.shape.evaluator {
            let scene = Scene {
                board,
                view: &loaded.view,
                evaluator,
                tolerance,
            };
            match shape::finish(
                self.shape.tool,
                &self.shape.options,
                &mut self.shape.gesture,
                &scene,
            ) {
                Ok(Step::Commit(commit)) => operation = Some(shape::operation(commit.edits)),
                Ok(Step::More | Step::Dimension(_)) => {}
                Err(error) => refused = Some(error),
            }
        }
        let points = matches!(self.shape.tool, ShapeTool::Select | ShapeTool::Constrain(_))
            && self.shape.drag.is_none()
            && response.contains_pointer();
        self.shape.hover = cursor
            .filter(|_| points)
            .and_then(|at| dims::pick(&loaded.view, at, tolerance));
        self.shape.loaded = Some(loaded);
        if let Some(dim_id) = open_inline_dim {
            self.open_shape_dim_inline(board, dim_id);
        }
        if let Some(error) = refused {
            kit::toast::post(
                ui.ctx(),
                refusal::level(&error),
                refusal::shown_error(&error),
                vec![],
            );
        }
        let painter = ui.painter().with_clip_rect(surface);
        self.paint_board(&painter, view, project);
        self.paint_sketch(&painter, view, board, cursor, pointer);
        if let Some(inline_op) = self.shape_dim_inline_field(ui, engine, board) {
            operation = Some(inline_op);
        }
        let tool = self.shape.tool;
        let status = self
            .shape
            .loaded
            .as_ref()
            .and_then(|l| l.report.as_ref())
            .map_or_else(|| "Not solved".to_owned(), dims::status_text);
        kit::canvas_hint_clearing(
            &painter,
            rect,
            t.space_16,
            4,
            &format!(
                "Board shape · {} · {status}{}",
                tool.label(),
                if self.shape.options.construction {
                    " · construction"
                } else {
                    ""
                }
            ),
        );
        operation
    }

    /// The sketch over the board: curves by solve state, named edges,
    /// points, dimensions, holes and the gesture's preview.
    fn paint_sketch(
        &mut self,
        painter: &egui::Painter,
        view: BoardView,
        board: &BoardSketch,
        cursor: Option<Point>,
        pointer: Option<Pos2>,
    ) {
        let t = Tokens::get();
        let Some(loaded) = &self.shape.loaded else {
            return;
        };
        let drawn = self
            .shape
            .drag
            .as_ref()
            .map(|d| d.shown.view())
            .unwrap_or_else(|| loaded.view.clone());
        let report = loaded.report.as_ref();
        let conflicting: Vec<_> = report.map(|r| r.conflicting.clone()).unwrap_or_default();
        let conflict_curves: Vec<_> = drawn
            .constraints
            .iter()
            .filter(|k| conflicting.contains(&k.id))
            .flat_map(|k| k.curves.iter().cloned())
            .collect();
        let selected = |r: &SketchRef| self.shape.selection.contains(r);
        let picks = &self.shape.gesture.picks;
        let placed = self.shape.draft.as_ref().map(|d| d.new.refs.as_slice());
        let placed = placed.unwrap_or_default();
        // What a constraint pointed at or selected holds is lit with it.
        let pointed = |id: &SketchConstraintId| {
            let on =
                |(k, r): &sketch_glyphs::Placed| k == id && pointer.is_some_and(|p| r.contains(p));
            self.shape.glyphs.iter().any(on)
        };
        let held: Vec<_> = drawn
            .constraints
            .iter()
            .filter(|k| selected(&SketchRef::Constraint(k.id.clone())) || pointed(&k.id))
            .collect();
        let cut: Vec<_> = board
            .solved
            .cutouts
            .iter()
            .flat_map(|c| c.curves.iter())
            .collect();
        for curve in &drawn.curves {
            let r = SketchRef::Curve(curve.id.clone());
            let line: Vec<Pos2> = polyline(&curve.geometry)
                .into_iter()
                .map(|p| view.screen(p))
                .collect();
            let color = if selected(&r)
                || picks.contains(&r)
                || placed.contains(&r)
                || held.iter().any(|k| k.curves.contains(&curve.id))
            {
                t.accent
            } else if conflict_curves.contains(&curve.id) {
                t.sketch_conflict
            } else if cut.contains(&&curve.id) {
                t.preview_cut
            } else if report.is_none_or(|r| r.free_curves.contains(&curve.id)) {
                t.sketch
            } else {
                t.sketch_fixed
            };
            let width = if color == t.accent { 2.5 } else { 1.5 };
            if curve.construction {
                dashed(painter, &line, Stroke::new(width, color));
            } else {
                painter.add(Shape::line(line, Stroke::new(width, color)));
            }
        }
        for point in drawn.points.iter().filter(|p| p.id.0 != "origin") {
            let r = SketchRef::Point(point.id.clone());
            let free = report.is_some_and(|rep| rep.free_points.contains(&point.id));
            let color = if selected(&r)
                || picks.contains(&r)
                || placed.contains(&r)
                || held.iter().any(|k| k.points.contains(&point.id))
            {
                t.accent
            } else if free {
                t.sketch_point_free
            } else {
                t.sketch_point
            };
            painter.circle_filled(view.screen(point.at), if free { 2.5 } else { 2.0 }, color);
        }
        for hole in &board.holes {
            if let Some(p) = drawn.point(&hole.center) {
                let radius = (hole_size(&hole.drill.0) as f32 * view.view.scale / 2.0).max(3.0);
                painter.circle_stroke(view.screen(p.at), radius, Stroke::new(1.5, t.sketch_accent));
            }
        }
        // Where the curves fail to make a board: the open ends, or where
        // they cross or touch.
        for at in board.fault.iter().flat_map(|f| &f.at) {
            painter.circle_stroke(
                view.screen(at.to_mm_f64()),
                6.0,
                Stroke::new(2.0, t.sketch_conflict),
            );
        }
        // Dimensions.
        let px = f64::from(1.0 / view.view.scale);
        let font = type_face::medium(t.font_small);
        let labels: Vec<(SketchConstraintId, String)> = drawn
            .constraints
            .iter()
            .filter(|k| k.value.is_some())
            .map(|k| (k.id.clone(), dims::label(k)))
            .collect();
        let char_px = t.font_small * 0.56;
        let half_of = |id: &SketchConstraintId| -> Point {
            let chars = labels
                .iter()
                .find(|(k, _)| k == id)
                .map_or(4, |(_, s)| s.chars().count());
            [
                f64::from(chars as f32 * char_px / 2.0 + 3.0) * px,
                f64::from(t.font_small / 2.0 + 2.0) * px,
            ]
        };
        let live = self
            .shape
            .drag
            .as_ref()
            .map(|d| &d.shown)
            .or(loaded.live.as_ref());
        let layouts = live.map(|l| l.dimensions(px, &half_of)).unwrap_or_default();
        let mut rects = Vec::new();
        for layout in &layouts {
            let lit = self.shape.dimension.as_ref() == Some(&layout.id)
                || pointer.is_some_and(|p| {
                    self.shape
                        .labels
                        .iter()
                        .any(|(id, r)| *id == layout.id && r.contains(p))
                });
            let color = if lit { t.accent } else { t.text_dim };
            for line in &layout.lines {
                let line: Vec<Pos2> = line.iter().map(|p| view.screen(*p)).collect();
                painter.add(Shape::line(line, Stroke::new(1.0, color)));
            }
            for (tip, dir) in &layout.arrows {
                // The direction through the view (the bottom view mirrors).
                let ahead = view.screen([tip[0] + dir[0], tip[1] + dir[1]]);
                let tip = view.screen(*tip);
                let d = ahead - tip;
                let d = if d.length() > 1e-6 {
                    d.normalized()
                } else {
                    vec2(1.0, 0.0)
                };
                let n = vec2(-d.y, d.x);
                let back = tip - d * 8.0;
                painter.add(Shape::convex_polygon(
                    vec![tip, back + n * 2.6, back - n * 2.6],
                    color,
                    Stroke::NONE,
                ));
            }
            let text = labels
                .iter()
                .find(|(k, _)| *k == layout.id)
                .map_or_else(String::new, |(_, s)| s.clone());
            let galley = painter.layout_no_wrap(text.clone(), font.clone(), color);
            let r =
                Rect::from_center_size(view.screen(layout.text), galley.size() + vec2(6.0, 2.0));
            // Two dimensions meeting at a corner (insets to one hole) would
            // stack their labels: slide this one along its own line clear.
            let along = layout
                .arrows
                .first()
                .map(|(tip, dir)| {
                    view.screen([tip[0] + dir[0], tip[1] + dir[1]]) - view.screen(*tip)
                })
                .filter(|d| d.length() > 1e-6)
                .map_or(vec2(1.0, 0.0), |d| d.normalized());
            let placed: Vec<Rect> = rects.iter().map(|(_, r)| *r).collect();
            let r = clear_of(r, along, &placed);
            let centre = r.center();
            painter.rect_filled(r, 2.0, t.panel);
            painter.text(centre, Align2::CENTER_CENTER, text, font.clone(), color);
            rects.push((layout.id.clone(), r));
        }
        // Constraint glyphs: of what the pointer is on, the selection, the
        // picks and a conflict, or of everything. One drawn last frame stays
        // while the pointer is at it, so it can be clicked.
        let near: Vec<&SketchConstraintId> = self
            .shape
            .glyphs
            .iter()
            .filter(|(_, r)| pointer.is_some_and(|p| r.expand(GLYPH_REACH_PX).contains(p)))
            .map(|(id, _)| id)
            .collect();
        let focus: Vec<&SketchRef> = self
            .shape
            .selection
            .iter()
            .chain(picks)
            .chain(&self.shape.hover)
            .collect();
        let shown = drawn.constraints.iter().filter(|k| {
            k.value.is_none()
                && (self.shape.all_constraints
                    || conflicting.contains(&k.id)
                    || near.contains(&&k.id)
                    || focus.iter().any(|r| shape::touches(&drawn, k, r)))
        });
        let redundant = report.map(|r| r.redundant.as_slice()).unwrap_or_default();
        let chosen: Vec<SketchConstraintId> = held.iter().map(|k| k.id.clone()).collect();
        let glyphs = sketch_glyphs::paint(
            &sketch_glyphs::Canvas {
                painter,
                rect: painter.clip_rect(),
                screen: &|p| view.screen(p),
                polyline: &polyline,
                sketch: &drawn,
            },
            shown,
            &rects,
            sketch_glyphs::State {
                conflicting: &conflicting,
                redundant,
                selected: &chosen,
                hover: pointer,
            },
        );
        // Dropped here, the dragged point joins the one ringed.
        if let Some(drag) = &self.shape.drag {
            let tolerance = f64::from(PICK_PX / view.view.scale);
            let target = shape::join_target(&loaded.view, &drawn, &drag.point, drag.at, tolerance);
            if let Some(target) = target {
                painter.circle_stroke(view.screen(target.at), 6.0, Stroke::new(1.5, t.accent));
            }
        }
        // Named edges: each name centred on its edge just outside the
        // outline, slid along or away from the edge to stay clear of the
        // dimension labels, the other names and the parts' pads.
        let mut taken: Vec<Rect> = rects.iter().map(|(_, r)| *r).collect();
        taken.extend(self.board_pads.iter().map(|p| {
            let b = p.outline.bounds(0.0);
            Rect::from_two_pos(view.screen(b.min), view.screen(b.max))
        }));
        let edge_lines: Vec<(&str, Vec<Pos2>)> = board
            .edges
            .iter()
            .filter_map(|edge| {
                let curve = drawn.curve(&edge.curve)?;
                let line: Vec<Pos2> = polyline(&curve.geometry)
                    .into_iter()
                    .map(|p| view.screen(p))
                    .collect();
                (line.len() >= 2).then_some((edge.name.0.as_str(), line))
            })
            .collect();
        let all: Vec<Pos2> = edge_lines
            .iter()
            .flat_map(|(_, l)| l.iter().copied())
            .collect();
        let centre = all.iter().fold(Pos2::ZERO, |c, p| c + p.to_vec2()) / all.len().max(1) as f32;
        for (name, line) in &edge_lines {
            let galley = painter.layout_no_wrap((*name).to_owned(), font.clone(), t.sketch_accent);
            if let Some(r) = edge_name_rect(line, centre, galley.size(), t.space_4, &taken) {
                painter.galley(r.min, galley, t.sketch_accent);
                taken.push(r);
            }
        }
        self.shape.labels = rects;
        self.shape.glyphs = glyphs;
        // The gesture's preview: clicked points and a rubber band.
        if let Some(at) = cursor {
            let pending: Vec<Point> = self.shape.gesture.pending.iter().map(|c| c.at).collect();
            let stroke = Stroke::new(1.0, t.preview_sketch);
            // A free-form tool's curve as it would be drawn now, from a
            // scratch sketch (the document is untouched), over the faint
            // guides it is built from.
            let tolerance = f64::from(PICK_PX / view.view.scale);
            let faint = Stroke::new(1.0, t.preview_sketch.gamma_multiply(0.6));
            let tool = self.shape.tool;
            let clicks = &self.shape.gesture.pending;
            let options = &self.shape.options;
            if let Some(line) = shape::preview_curve(tool, options, clicks, at, tolerance)
                .and_then(|c| sparksmith_solidcraft::board::free_form_preview(&c))
            {
                painter.add(Shape::line(
                    line.iter().map(|p| view.screen(*p)).collect(),
                    stroke,
                ));
            }
            if tool == ShapeTool::Spline
                && shape::closes(options, clicks, at, tolerance)
                && let Some(first) = pending.first()
            {
                painter.circle_stroke(view.screen(*first), 6.0, Stroke::new(1.5, t.accent));
            }
            match (tool, pending.as_slice()) {
                (ShapeTool::Spline, [.., last]) => {
                    for w in pending.windows(2) {
                        painter.line_segment([view.screen(w[0]), view.screen(w[1])], faint);
                    }
                    painter.line_segment([view.screen(*last), view.screen(at)], faint);
                }
                (ShapeTool::Ellipse, [c]) | (ShapeTool::Conic, [c]) => {
                    painter.line_segment([view.screen(*c), view.screen(at)], stroke);
                }
                (ShapeTool::Ellipse, [c, m]) => {
                    painter.line_segment([view.screen(*c), view.screen(*m)], faint);
                }
                (ShapeTool::Conic, [a, b]) => {
                    painter.line_segment([view.screen(*a), view.screen(at)], faint);
                    painter.line_segment([view.screen(*b), view.screen(at)], faint);
                }
                (ShapeTool::Line | ShapeTool::Slot, [a]) => {
                    painter.line_segment([view.screen(*a), view.screen(at)], stroke);
                }
                (ShapeTool::Rect, [a]) | (ShapeTool::Cutout, [a])
                    if self.shape.tool == ShapeTool::Rect
                        || self.shape.options.cutout == CutoutShape::Rect =>
                {
                    let corners = [*a, [at[0], a[1]], at, [a[0], at[1]], *a];
                    painter.add(Shape::line(
                        corners.iter().map(|p| view.screen(*p)).collect(),
                        stroke,
                    ));
                }
                (ShapeTool::Circle | ShapeTool::Cutout, [c]) => {
                    let r = ((at[0] - c[0]).hypot(at[1] - c[1]) as f32) * view.view.scale;
                    painter.circle_stroke(view.screen(*c), r, stroke);
                }
                (ShapeTool::Arc, [c]) | (ShapeTool::Arc, [c, _]) => {
                    painter.line_segment([view.screen(*c), view.screen(at)], stroke);
                }
                _ => {}
            }
            for p in &pending {
                painter.circle_stroke(view.screen(*p), 4.0, Stroke::new(1.5, t.accent));
            }
            if tool != ShapeTool::Select {
                let click = shape::snap(&drawn, at, tolerance);
                if click.snapped.is_some() {
                    painter.circle_stroke(view.screen(click.at), 6.0, Stroke::new(1.5, t.accent));
                }
            }
        }
    }

    /// The Board shape tool card: the armed tool's options, the selection
    /// and its actions, the selected dimension's value, the parameters and
    /// the named edges. Done leaves the mode.
    pub(super) fn shape_card(&mut self, ui: &mut Ui, engine: &Engine) -> Option<Operation> {
        let project = engine.project();
        let board = sketch_of(project)?;
        self.claim_shape_refusals(ui.ctx());
        let tool = self.shape.tool;
        let key = crate::keys::shown(ui.ctx(), &format!("shape.{}", tool.id()));
        let card = ToolCard {
            icon: tool.icon(),
            name: if tool == ShapeTool::Select {
                "Board shape"
            } else {
                tool.label()
            },
            key: key.as_deref().unwrap_or_default(),
            hint: tool.hint(),
            tip: "The board outline is a parametric sketch: dimensions bind to the board \
                  parameters, and parts constrained to a named edge follow it when the \
                  board re-solves. Each change is one undo step.",
            // A spline takes clicks until it is finished.
            finish: (tool == ShapeTool::Spline).then_some("Finish"),
        };
        let t = Tokens::get();
        let margin = egui::Margin::symmetric(t.space_8 as i8, 0);
        let mut operation = None;
        let response = egui::Frame::NONE
            .inner_margin(margin)
            .show(ui, |ui| {
                kit::tool_card(ui, &card, |ui| {
                    operation = self.shape_card_rows(ui, project, board);
                })
            })
            .inner;
        if response.done {
            self.shape.close();
        }
        if response.cancel {
            self.shape.reset_gesture();
        }
        if response.finish
            && let (Some(evaluator), Some(loaded)) = (self.shape.evaluator, &self.shape.loaded)
        {
            let scene = Scene {
                board,
                view: &loaded.view,
                evaluator,
                tolerance: 0.0,
            };
            match shape::finish(tool, &self.shape.options, &mut self.shape.gesture, &scene) {
                Ok(Step::Commit(commit)) => operation = Some(shape::operation(commit.edits)),
                Ok(Step::More | Step::Dimension(_)) => {}
                Err(error) => kit::toast::post(
                    ui.ctx(),
                    refusal::level(&error),
                    refusal::shown_error(&error),
                    vec![],
                ),
            }
        }
        operation
    }

    fn shape_card_rows(
        &mut self,
        ui: &mut Ui,
        project: &Project,
        board: &BoardSketch,
    ) -> Option<Operation> {
        let mut operation = None;
        let o = &mut self.shape.options;
        match self.shape.tool {
            ShapeTool::Line | ShapeTool::Arc | ShapeTool::Circle | ShapeTool::Ellipse => {
                kit::check_row(ui, "Construction", &mut o.construction);
            }
            ShapeTool::Spline => {
                kit::choice_row(
                    ui,
                    "Points",
                    &mut o.spline_control,
                    &[
                        (false, "Fit points".to_owned()),
                        (true, "Control points".to_owned()),
                    ],
                );
                kit::check_row(ui, "Construction", &mut o.construction);
            }
            ShapeTool::Conic => {
                kit::number_row(ui, "Rho", &mut o.conic_rho, "", shape::RHO_RANGE);
                kit::check_row(ui, "Construction", &mut o.construction);
            }
            ShapeTool::Rect => {
                kit::number_row(ui, "Corner radius", &mut o.corner_radius, "mm", 0.0..=500.0);
                kit::check_row(ui, "Construction", &mut o.construction);
            }
            ShapeTool::Fillet => {
                kit::number_row(ui, "Radius", &mut o.fillet_radius, "mm", 0.01..=500.0);
            }
            ShapeTool::Cutout => {
                kit::choice_row(
                    ui,
                    "Shape",
                    &mut o.cutout,
                    &[
                        (CutoutShape::Rect, "Rectangle".to_owned()),
                        (CutoutShape::Circle, "Circle".to_owned()),
                    ],
                );
            }
            ShapeTool::Slot => {
                kit::number_row(ui, "Width", &mut o.slot_width, "mm", 0.1..=50.0);
                kit::check_row(ui, "Plated", &mut o.slot_plated);
            }
            ShapeTool::Hole => {
                kit::number_row(ui, "Drill", &mut o.hole_drill, "mm", 0.1..=50.0);
                kit::check_row(ui, "Plated", &mut o.hole_plated);
                if o.hole_plated {
                    kit::number_row(ui, "Pad", &mut o.hole_pad, "mm", 0.1..=80.0);
                }
            }
            ShapeTool::NameEdge => {
                let r = kit::text_row(ui, "Name", &mut o.edge_name);
                if !shape::edge_name_valid(&sparksmith_core::model::board::EdgeName(
                    o.edge_name.trim().to_owned(),
                )) {
                    kit::field_error(ui, &r, "Use letters, digits and _", true);
                }
            }
            ShapeTool::Select | ShapeTool::Dimension | ShapeTool::Constrain(_) => {}
        }
        let dimension = if self.shape.draft.is_some() {
            self.new_dimension_rows(ui, board)
        } else {
            self.dimension_rows(ui, project, board)
        };
        if let Some(op) = dimension {
            operation = Some(op);
        }
        if let Some(op) = self.selection_rows(ui, project, board) {
            operation = Some(op);
        }
        let status = self
            .shape
            .loaded
            .as_ref()
            .and_then(|l| l.report.as_ref())
            .map_or_else(|| "Not solved".to_owned(), dims::status_text);
        kit::value_row(ui, "Sketch", &status);
        // Always one row, with the reason under the lists: an outline that
        // opens while a value below is typed moves no row. Advisory while
        // the shape is being drawn; an error elsewhere.
        let state = match board.fault.as_ref().map(|f| f.kind) {
            None => "Closed",
            Some(ShapeFaultKind::Open) => "Open",
            Some(ShapeFaultKind::Invalid) => "Not one board",
        };
        kit::value_row(ui, "Outline", state);
        if let Some(op) = self.parameters_section(ui, board, true) {
            operation = Some(op);
        }
        if let Some(op) = self.edges_section(ui, project, board) {
            operation = Some(op);
        }
        if let Some(fault) = &board.fault {
            kit::note(
                ui,
                &format!("{} The board keeps its last shape.", fault.message),
            );
        }
        operation
    }

    /// The dimension just placed: its value, which Enter or leaving the
    /// field commits with the dimension in one edit and Esc drops. A value
    /// refused on Enter stays in the field with the reason; the sketch has
    /// no dimension until a value is accepted.
    fn new_dimension_rows(&mut self, ui: &mut Ui, board: &BoardSketch) -> Option<Operation> {
        let mut draft = self.shape.draft.take()?;
        let mut keep = true;
        let mut operation = None;
        let errors = &mut self.shape.errors;
        kit::section(ui, "board-dimension", "Dimension", true, None, |ui| {
            let field = kit::text_row(ui, "Value", &mut draft.text);
            if field.changed() {
                errors.remove(DIM_FIELD);
            }
            if draft.focus {
                draft.focus = !field.has_focus();
                field.request_focus();
                let all = egui::text::CCursorRange::two(
                    egui::text::CCursor::new(0),
                    egui::text::CCursor::new(draft.text.chars().count()),
                );
                let mut state = egui::TextEdit::load_state(ui.ctx(), field.id).unwrap_or_default();
                state.cursor.set_char_range(Some(all));
                state.store(ui.ctx(), field.id);
            } else if field.lost_focus() {
                let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                let escape =
                    ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
                // Leaving a refused value drops it: its reason was shown.
                let left = !enter && errors.contains_key(DIM_FIELD);
                keep = enter;
                if !escape && !left {
                    match shape::new_dimension_edits(board, &draft.new, &draft.text) {
                        Ok(edits) => {
                            if enter {
                                let origin = Origin::Field(egui::Id::unique(DIM_FIELD));
                                refusal::mark(ui.ctx(), origin);
                            }
                            operation = Some(shape::operation(edits));
                        }
                        Err(why) if enter => {
                            errors.insert(DIM_FIELD, why);
                            draft.focus = true;
                        }
                        Err(why) => {
                            kit::toast::post(ui.ctx(), kit::severity::Level::Error, why, vec![])
                        }
                    }
                }
            }
            if let Some(why) = errors.get(DIM_FIELD) {
                kit::field_error(ui, &field, why, true);
            }
            kit::hint(
                ui,
                "A number, a parameter, or name = expression",
                "Type width, or width = 80 mm, to bind the dimension to a board parameter",
            );
        });
        if keep {
            self.shape.draft = Some(draft);
        } else {
            self.shape.errors.remove(DIM_FIELD);
        }
        operation
    }

    /// The selected dimension's value: a number, a parameter, an
    /// expression or `name = expr`; Enter commits it.
    fn dimension_rows(
        &mut self,
        ui: &mut Ui,
        project: &Project,
        board: &BoardSketch,
    ) -> Option<Operation> {
        let id = self.shape.dimension.clone()?;
        let loaded = self.shape.loaded.as_ref()?;
        let shown = loaded.view.constraints.iter().find(|k| k.id == id)?;
        if self.shape.dim_text.as_ref().is_none_or(|(k, _)| *k != id) {
            self.shape.dim_text = Some((id.clone(), dims::field_text(shown)));
        }
        let view = loaded.view.clone();
        let label = dims::label(shown);
        let original = dims::field_text(shown);
        let ids = [SketchRef::Constraint(id.clone())];
        let held = held_note(project, &view, &ids);
        let mut delete = false;
        let (_, text) = self.shape.dim_text.as_mut()?;
        let mut operation = None;
        kit::section(ui, "board-dimension", "Dimension", true, None, |ui| {
            kit::value_row(ui, "Shows", &label);
            let field = kit::text_row(ui, "Value", text);
            if field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                *text = original.clone();
            }
            if field.lost_focus() && text.trim() != original {
                match shape::dimension_value_edits(board, &view, &id, text) {
                    Ok(edits) => {
                        self.shape.dim_sent = true;
                        self.shape.errors.remove(DIM_FIELD);
                        refusal::mark(ui.ctx(), Origin::Field(egui::Id::unique(DIM_FIELD)));
                        operation = Some(shape::operation(edits));
                    }
                    Err(why) => {
                        self.shape.errors.insert(DIM_FIELD, why);
                    }
                }
            }
            if let Some(why) = self.shape.errors.get(DIM_FIELD) {
                kit::field_error(ui, &field, why, true);
            }
            kit::hint(
                ui,
                "A number, a parameter, or name = expression",
                "Type width, or width = 80 mm, to bind the dimension to a board parameter",
            );
            delete = kit::summary_row(ui, "", Some("Delete dimension"));
            if let Some(held) = &held {
                kit::note(ui, held);
            }
        });
        if delete {
            let ctx = ui.ctx().clone();
            return self.delete_shape_selection(&ctx, project, board);
        }
        operation
    }

    /// Delete the selection and the selected dimension, one `board.edit`.
    /// Parts dimensioned to what a deleted constraint held keep their places
    /// now and are named: they move when that geometry does.
    fn delete_shape_selection(
        &mut self,
        ctx: &egui::Context,
        project: &Project,
        board: &BoardSketch,
    ) -> Option<Operation> {
        let mut ids = std::mem::take(&mut self.shape.selection);
        ids.extend(self.shape.dimension.take().map(SketchRef::Constraint));
        let edits = shape::delete_edits(board, &ids);
        if edits.is_empty() {
            return None;
        }
        let loaded = self.shape.loaded.as_ref();
        if let Some(held) = loaded.and_then(|l| held_note(project, &l.view, &ids)) {
            kit::toast::post(ctx, kit::severity::Level::Warning, held, vec![]);
        }
        Some(shape::operation(edits))
    }

    /// What the selection can become: the outline, a cutout or a slot; and
    /// the selected constraints, with the parts that depend on them.
    fn selection_rows(
        &mut self,
        ui: &mut Ui,
        project: &Project,
        board: &BoardSketch,
    ) -> Option<Operation> {
        if self.shape.tool != ShapeTool::Select || self.shape.selection.is_empty() {
            return None;
        }
        let curves = self
            .shape
            .selection
            .iter()
            .filter(|r| matches!(r, SketchRef::Curve(_)))
            .count();
        let view = self.shape.loaded.as_ref().map(|l| &l.view);
        let constraints: Vec<&'static str> = self
            .shape
            .selection
            .iter()
            .filter_map(|r| match r {
                SketchRef::Constraint(id) => view?.constraints.iter().find(|k| k.id == *id),
                _ => None,
            })
            .map(dims::constraint_label)
            .collect();
        let points = self.shape.selection.len() - curves - constraints.len();
        let held = view.and_then(|v| held_note(project, v, &self.shape.selection));
        let mut edits = None;
        let mut delete = false;
        kit::section(ui, "board-selection", "Selection", true, None, |ui| {
            if curves + points > 0 {
                kit::value_row(
                    ui,
                    "Selected",
                    &format!(
                        "{curves} {} · {points} {}",
                        if curves == 1 { "curve" } else { "curves" },
                        if points == 1 { "point" } else { "points" }
                    ),
                );
            }
            if !constraints.is_empty() {
                let label = if constraints.len() == 1 {
                    "Constraint"
                } else {
                    "Constraints"
                };
                kit::value_row(ui, label, &constraints.join(", "));
            }
            // A hole of the board is a cutout until it is made a slot.
            if let Some((hole, kind)) = shape::selected_hole(board, &self.shape.selection) {
                let (now, action, next) = match kind {
                    CutoutKind::Cutout => {
                        ("Cutout", "Make slot", CutoutKind::Slot { plated: false })
                    }
                    CutoutKind::Slot { .. } => ("Slot", "Make cutout", CutoutKind::Cutout),
                };
                if kit::summary_row(ui, now, Some(action)) {
                    edits = Some(vec![BoardEdit::SetCutoutKind {
                        curves: hole,
                        kind: next,
                    }]);
                }
            }
            delete = kit::summary_row(ui, "", Some("Delete"));
            if let Some(held) = &held {
                kit::note(ui, held);
            }
        });
        if delete {
            let ctx = ui.ctx().clone();
            return self.delete_shape_selection(&ctx, project, board);
        }
        let edits = edits.filter(|e| !e.is_empty())?;
        self.shape.selection.clear();
        Some(shape::operation(edits))
    }

    /// BOARD PARAMETERS: each parameter's expression, committed on Enter
    /// or focus loss as one `board.edit`, with its value under it. Shared
    /// by the Board card and the Board shape card (`editable` adds the
    /// remove and add controls).
    pub(super) fn parameters_section(
        &mut self,
        ui: &mut Ui,
        board: &BoardSketch,
        editable: bool,
    ) -> Option<Operation> {
        let values = self
            .shape
            .loaded
            .as_ref()
            .map(|l| l.values.clone())
            .unwrap_or_default();
        let document = self.shape.document;
        let rows = &mut self.shape.params;
        let key = self.shape.loaded.as_ref().map(|l| l.key);
        if rows.key != key || rows.exprs.is_empty() {
            rows.key = key;
            let stored: std::collections::BTreeMap<ParamName, String> = board
                .parameters
                .iter()
                .map(|p| (p.name.clone(), p.expr.0.clone()))
                .collect();
            // What is typed stays until it is committed or dropped,
            // whatever came in meanwhile (another row's result, an undo). A
            // text committed and not read goes when its own value changes.
            let failed = rows.failed.take().filter(|_| rows.error.is_some());
            let gone = |n: &ParamName| {
                let changed = rows.stored.get(n) != stored.get(n);
                !stored.contains_key(n)
                    || changed && failed.is_some() && rows.exprs.get(n) == failed.as_ref()
            };
            if rows.editing.as_ref().is_some_and(|(n, _)| gone(n)) {
                rows.editing = None;
                rows.error = None;
            } else {
                rows.failed = failed;
            }
            let typed = rows.editing.as_ref().map(|(n, _)| n.clone());
            let typed = typed.and_then(|n| {
                let text = rows.exprs.remove(&n)?;
                (rows.stored.get(&n) != Some(&text)).then_some((n, text))
            });
            if rows
                .add_sent
                .take_if(|n| stored.contains_key(&*n))
                .is_some()
            {
                rows.adding = false;
                rows.new_name.clear();
                rows.new_expr.clear();
            }
            rows.exprs = stored.clone();
            rows.exprs.extend(typed);
            rows.stored = stored;
        }
        // A refusal is about the value that was refused: it goes when the
        // document changes or its row is edited again.
        if let Some((name, _, at)) = &rows.refused
            && (*at != document
                || board.parameters.iter().any(|p| {
                    p.name == *name && rows.exprs.get(name).is_some_and(|t| t.trim() != p.expr.0)
                }))
        {
            rows.refused = None;
        }
        let mut operation = None;
        let mut sent = None;
        kit::section(
            ui,
            "board-parameters",
            "Board parameters",
            true,
            Some(board.parameters.len()),
            |ui| {
                // Each parameter is one row of the list: its name, its
                // expression (`fx expr = value` when it is driven) and its
                // remove action. A click on the value, a double-click,
                // Enter or F2 edits it in its row; Enter or leaving the
                // field commits it.
                let results: Vec<Option<String>> = board
                    .parameters
                    .iter()
                    .map(|p| match values.iter().find(|v| v.name == p.name) {
                        Some(ParamEvaluation { value: Ok(v), .. }) => {
                            let shown = footprint_params::value_text(*v);
                            (kit::parse_number(&p.expr.0, "mm").is_none()
                                && p.expr.0.trim() != shown)
                                .then_some(shown)
                        }
                        _ => None,
                    })
                    .collect();
                // A bare number is shown with the unit it is taken in.
                let texts: Vec<String> = board
                    .parameters
                    .iter()
                    .map(|p| shape::with_unit(p.expr.0.trim(), p.unit))
                    .collect();
                let l = list::ListTokens::get(ui.ctx());
                let shown: Vec<list::Value<'_>> = board
                    .parameters
                    .iter()
                    .zip(&results)
                    .zip(&texts)
                    .map(|((p, r), text)| match r {
                        Some(r) => list::Value::Expr {
                            expr: &p.expr.0,
                            value: r,
                        },
                        None => list::Value::Number(text),
                    })
                    .collect();
                let cols = list::Columns::measure(ui, &l, shown.iter().copied());
                let keys: Vec<list::RowKey> = board
                    .parameters
                    .iter()
                    .map(|p| list::RowKey::of(("board-param", &p.name.0)))
                    .collect();
                let lines: Vec<list::Line<'_>> = board
                    .parameters
                    .iter()
                    .zip(&keys)
                    .map(|(p, k)| list::Line::item(*k, &p.name.0))
                    .collect();
                let removes: Vec<String> = board
                    .parameters
                    .iter()
                    .map(|p| format!("Remove parameter {}", p.name.0))
                    .collect();
                let list_id = egui::Id::unique(("board-parameters-list", editable));
                let editing = rows.editing.as_ref().map(|(n, _)| n.clone());
                // Why a value is wrong or was refused, or does not evaluate:
                // shown under its row.
                let refused = rows
                    .refused
                    .as_ref()
                    .map(|(n, why, _)| (n.clone(), why.clone()));
                let why = match &rows.error {
                    Some((Some(n), why)) => Some((n.clone(), why.clone())),
                    _ => refused.or_else(|| {
                        values.iter().find_map(|v| match &v.value {
                            Err(why) => Some((v.name.clone(), why.clone())),
                            Ok(_) => None,
                        })
                    }),
                };
                let why = why.map(|(name, why)| {
                    let text = format!("{}: {why}", name.0);
                    (list::RowKey::of(("board-param", &name.0)), text)
                });
                let view = list::ListView {
                    multiple: false,
                    delete: editable,
                    editing: editing.is_some(),
                    click_edits: true,
                    error: why.as_ref().map(|(key, text)| (*key, text.as_str())),
                    error_last: editing.as_ref().is_some_and(|n| {
                        let key = list::RowKey::of(("board-param", &n.0));
                        why.as_ref().is_some_and(|(k, _)| *k != key)
                    }),
                    ..list::new_view(
                        list_id,
                        "Board parameters",
                        list::Layout::Bounded {
                            rows: kit::LIST_MAX_ROWS,
                        },
                    )
                };
                let out = view.show(ui, &lines, |ui, rect, line, cx| {
                    let i = keys.iter().position(|k| *k == line.key).unwrap_or(0);
                    let name = [line.name];
                    let remove = [list::Action {
                        tip: "Refused while it is read",
                        ..list::Action::delete(removes.get(i).map_or("", String::as_str))
                    }];
                    let mut row = list::Row::new(line.key, &name);
                    row.selected = cx.selected;
                    row.cursor = cx.cursor;
                    row.role = egui::Role::ListBoxOption;
                    row.value = if board.parameters.get(i).map(|p| &p.name) == editing.as_ref() {
                        list::Value::None
                    } else {
                        shown.get(i).copied().unwrap_or_default()
                    };
                    if editable {
                        row.actions = &remove;
                    }
                    row.flash = list::motion::flash(ui.ctx(), list_id, line.key);
                    list::row::paint(ui, cx.id, rect, &row, &cols)
                });
                let at = |k: &list::RowKey| {
                    keys.iter()
                        .position(|x| x == k)
                        .and_then(|i| board.parameters.get(i))
                };
                let removed = out
                    .actions
                    .iter()
                    .filter_map(|(k, _)| at(k))
                    .chain(out.effects.iter().filter_map(|e| match e {
                        list::Effect::Delete(gone) => gone.first().and_then(at),
                        _ => None,
                    }))
                    .next();
                if let Some(param) = removed.filter(|_| editable) {
                    operation = Some(shape::operation(vec![BoardEdit::RemoveParameter {
                        name: param.name.clone(),
                    }]));
                    sent = Some(Some(param.name.clone()));
                }
                // The value being edited, in its row: first, so one left for
                // another row commits before that row's editor opens.
                let mut drawn = None;
                let none: &[list::Effect] = &[];
                for effects in [none, out.effects.as_slice()] {
                    for effect in effects {
                        match effect {
                            list::Effect::Activate(k) => {
                                if let Some(p) = at(k) {
                                    // A row left with a text that does not read is
                                    // back at its stored value, and says why.
                                    if let Some((Some(left), why)) = rows.error.take()
                                        && left != p.name
                                    {
                                        if let Some(stored) = rows.stored.get(&left) {
                                            rows.exprs.insert(left.clone(), stored.clone());
                                        }
                                        rows.refused = Some((left, why, document));
                                    }
                                    rows.exprs.insert(p.name.clone(), p.expr.0.clone());
                                    rows.editing = Some((p.name.clone(), true));
                                }
                            }
                            list::Effect::CancelEdit => {
                                rows.editing = None;
                                rows.error = None;
                            }
                            _ => {}
                        }
                    }
                    if let Some((name, start)) = rows.editing.clone()
                        && drawn.as_ref() != Some(&name)
                        && let Some(param) = board.parameters.iter().find(|p| p.name == name)
                        && let Some((_, rect)) = out
                            .value_rects
                            .iter()
                            .find(|(k, _)| *k == list::RowKey::of(("board-param", &name.0)))
                        && let Some(text) = rows.exprs.get_mut(&name)
                    {
                        drawn = Some(name.clone());
                        let failed = rows
                            .error
                            .as_ref()
                            .is_some_and(|(n, _)| n.as_ref() == Some(&name));
                        let mut start = start;
                        let field_id = list_id.with(&name.0);
                        // Not drawn last frame (Esc closed the Board shape
                        // editor around it, another card took its place):
                        // the edit ended as Esc would. Never a field with a
                        // focus ring and no keyboard (QA BUG-S3-09).
                        let pass = ui.ctx().cumulative_pass_nr();
                        let last = rows.drawn.replace((field_id, pass));
                        let stale =
                            !start && last.is_none_or(|(id, at)| id != field_id || at + 1 < pass);
                        let edit = if stale {
                            list::edit::Edit::Cancel
                        } else {
                            list::edit::field(
                                ui, field_id, *rect, text, failed, &mut start, &name.0,
                            )
                        };
                        if let Some(e) = &mut rows.editing {
                            e.1 = start;
                        }
                        if edit != list::edit::Edit::Open && !stale {
                            // The rows take the keyboard back.
                            view.request_focus(ui.ctx());
                        }
                        match edit {
                            list::edit::Edit::Open => {}
                            list::edit::Edit::Cancel => {
                                rows.editing = None;
                                rows.error = None;
                            }
                            list::edit::Edit::Commit | list::edit::Edit::CommitNext => {
                                if text.trim() == param.expr.0 {
                                    rows.editing = None;
                                    rows.error = None;
                                } else {
                                    match shape::parameter_edit(
                                        board,
                                        &param.name,
                                        text,
                                        param.unit,
                                    ) {
                                        Ok(edit) => {
                                            operation = Some(shape::operation(vec![edit]));
                                            sent = Some(Some(param.name.clone()));
                                            list::motion::start_flash(
                                                ui.ctx(),
                                                list_id,
                                                list::RowKey::of(("board-param", &name.0)),
                                            );
                                            rows.error = None;
                                            rows.editing = None;
                                        }
                                        Err(why) => {
                                            rows.error = Some((Some(param.name.clone()), why));
                                            rows.failed = Some(text.clone());
                                            rows.editing = Some((name.clone(), true));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if board.parameters.is_empty() {
                    kit::hint(
                        ui,
                        "Name a dimension's value to add a parameter",
                        "Type width = 80 mm into a dimension; parts placed on the board's edges follow it",
                    );
                }
                if !editable {
                    return;
                }
                if rows.adding {
                    let name = kit::text_row(ui, "New name", &mut rows.new_name);
                    let expr = kit::text_row(ui, "Expression", &mut rows.new_expr);
                    if let Some((None, why)) = &rows.error {
                        let field = if ParamName(rows.new_name.trim().into()).valid() {
                            &expr
                        } else {
                            &name
                        };
                        kit::field_error(ui, field, why, true);
                    }
                    let mut cancel = false;
                    kit::actions(ui, |ui| {
                        let ready =
                            !rows.new_name.trim().is_empty() && !rows.new_expr.trim().is_empty();
                        if kit::primary(ui, "Add", ready).clicked() && ready {
                            let name = ParamName(rows.new_name.trim().into());
                            let unit = footprint_params::unit_of(&rows.new_expr);
                            if board.parameters.iter().any(|p| p.name == name) {
                                rows.error = Some((None, format!("{} already exists", name.0)));
                            } else {
                                match shape::parameter_edit(board, &name, &rows.new_expr, unit) {
                                    Ok(edit) => {
                                        operation = Some(shape::operation(vec![edit]));
                                        sent = Some(None);
                                        rows.error = None;
                                        rows.add_sent = Some(name);
                                    }
                                    Err(why) => rows.error = Some((None, why)),
                                }
                            }
                        }
                        if ui_kit::button(ui, "Cancel", ui_kit::Button::Normal).clicked() {
                            cancel = true;
                        }
                    });
                    if cancel {
                        rows.adding = false;
                        rows.add_sent = None;
                        rows.new_name.clear();
                        rows.new_expr.clear();
                        rows.error = None;
                    }
                } else if list::row::add_row(ui, "Add a board parameter") {
                    rows.adding = true;
                }
            },
        );
        if let Some(row) = sent {
            refusal::mark(ui.ctx(), Origin::Field(field_id(row.as_ref())));
            rows.sent = Some(row);
        }
        operation
    }

    /// NAMED EDGES: each name with the parts dimensioned to it; its row's
    /// icon unnames it.
    fn edges_section(
        &mut self,
        ui: &mut Ui,
        project: &Project,
        board: &BoardSketch,
    ) -> Option<Operation> {
        let mut operation = None;
        kit::section(
            ui,
            "board-edges",
            "Named edges",
            true,
            Some(board.edges.len()),
            |ui| {
                // Each edge is one row: its name, the parts dimensioned to
                // it, and its unname icon.
                let used: Vec<String> = board
                    .edges
                    .iter()
                    .map(|edge| {
                        match sparksmith_core::layout::dimensions::dimensioned(
                            project,
                            Some(&edge.curve),
                        ) {
                            0 => "No parts".to_owned(),
                            1 => "1 part".to_owned(),
                            n => format!("{n} parts"),
                        }
                    })
                    .collect();
                let column = kit::value_column(ui, &used);
                let all = ui.make_persistent_id("board-edges-all");
                let max = if ui.data(|d| d.get_temp::<bool>(all)).unwrap_or(false) {
                    board.edges.len()
                } else {
                    kit::LIST_MAX_ROWS
                };
                let list = kit::list_frame(ui, board.edges.len(), max, |ui, index| {
                    let (Some(edge), Some(used)) = (board.edges.get(index), used.get(index)) else {
                        return;
                    };
                    let name = [edge.name.0.as_str()];
                    let unname = format!("Unname edge {}", edge.name.0);
                    let mut row = kit::ItemRow::new(&name, column);
                    row.action = Some(kit::RowAction {
                        icon: "close",
                        label: &unname,
                        tip: "",
                    });
                    let (response, _) = kit::item_row(ui, &row, |ui| kit::value_text(ui, used));
                    if response.action {
                        operation = Some(shape::operation(vec![BoardEdit::UnnameEdge {
                            name: edge.name.clone(),
                        }]));
                    }
                });
                if list.show_all {
                    ui.data_mut(|d| d.insert_temp(all, true));
                }
                if board.edges.is_empty() {
                    kit::hint(ui, "Name an edge (E) to place parts relative to it", "");
                }
                let cutouts = board.solved.cutouts.len();
                let holes = board.holes.len();
                if cutouts + holes > 0 {
                    kit::value_row(
                        ui,
                        "Features",
                        &format!("{cutouts} cutouts and slots · {holes} holes"),
                    );
                }
            },
        );
        operation
    }

    /// Open an inline text editor directly over a drawn board-sketch dimension
    /// label. When the dimension binds a named board parameter (e.g. `width`),
    /// pre-populates with that parameter's current expression so typing `50` or
    /// `50 mm` resizes the board directly.
    pub(super) fn open_shape_dim_inline(&mut self, board: &BoardSketch, id: SketchConstraintId) {
        let Some(loaded) = &self.shape.loaded else {
            return;
        };
        let Some(shown) = loaded.view.constraints.iter().find(|k| k.id == id) else {
            return;
        };
        let (param, original) = if let Some(param_name) = shown.param.as_deref()
            && let Some(p) = board.parameters.iter().find(|p| p.name.0 == param_name)
        {
            (Some((p.name.clone(), p.unit)), p.expr.0.clone())
        } else {
            (None, dims::field_text(shown))
        };
        self.shape.dimension = Some(id.clone());
        self.shape.selection.clear();
        self.shape.dim_text = None;
        self.shape.dim_inline = Some(DimInlineEdit {
            id,
            param,
            text: original.clone(),
            original,
            fresh: 3,
            owned: false,
            error: None,
            sent: None,
        });
    }

    /// Reconcile a committed inline board-sketch dimension edit with the engine.
    fn shape_dim_inline_answered(&mut self, ctx: &egui::Context, engine: &Engine) {
        let Some(edit) = self.shape.dim_inline.as_mut() else {
            return;
        };
        let Some(revision) = edit.sent else {
            return;
        };
        if let Some(text) = refusal::claim(ctx, Origin::Field(dim_inline_id())) {
            edit.error = Some(text);
            edit.sent = None;
            edit.fresh = 2;
            edit.owned = false;
        } else if !engine.still_at(revision) {
            self.shape.dim_inline = None;
        }
    }

    /// Render the inline text box over the active board-sketch dimension label:
    /// Enter commits, Esc or click-outside cancels, refusals stay inline.
    fn shape_dim_inline_field(
        &mut self,
        ui: &mut Ui,
        engine: &Engine,
        board: &BoardSketch,
    ) -> Option<Operation> {
        let edit = self.shape.dim_inline.as_mut()?;
        if edit.sent.is_some() {
            return None;
        }
        let Some(label) = self
            .shape
            .labels
            .iter()
            .find(|(id, _)| *id == edit.id)
            .map(|(_, r)| *r)
        else {
            self.shape.dim_inline = None;
            return None;
        };
        let t = Tokens::get();
        let r = Rect::from_center_size(
            label.center(),
            vec2(
                DIM_INLINE_W.max(label.width() + t.space_8),
                t.control_height,
            ),
        );
        let mut text = edit.text.clone();
        let invalid = edit.error.is_some();
        let hint = if let Some((name, _)) = &edit.param {
            format!("{} value, e.g. 50 mm", name.0)
        } else {
            "number, parameter, or name = expr".to_owned()
        };
        let response = ui
            .scope_builder(
                egui::UiBuilder::new().max_rect(r).id_salt(dim_inline_id()),
                |ui| kit::text_field(ui, DIM_INLINE_FIELD, &mut text, &hint, invalid),
            )
            .inner;
        if text != edit.text {
            edit.error = None;
        }
        edit.text = text;
        let lost = response.lost_focus();
        if edit.fresh > 0 {
            edit.fresh -= 1;
            if !lost {
                response.request_focus();
            }
        }
        let typed = ui.input(|i| {
            i.events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::Text(_)
                        | egui::Event::Paste(_)
                        | egui::Event::Key { pressed: true, .. }
                )
            })
        });
        edit.owned |= response.changed() || (response.has_focus() && typed);
        if !edit.owned {
            let n = edit.text.chars().count();
            let mut state = egui::TextEdit::load_state(ui.ctx(), response.id).unwrap_or_default();
            state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::two(
                    egui::text::CCursor::new(0),
                    egui::text::CCursor::new(n),
                )));
            state.store(ui.ctx(), response.id);
        }
        if let Some(why) = &edit.error {
            let painter = ui.painter();
            let galley = painter.layout(
                why.clone(),
                egui::FontId::proportional(t.font_small),
                t.error,
                DIM_INLINE_W * 2.5,
            );
            let at = Pos2::new(r.left(), r.bottom() + t.space_2);
            let back = Rect::from_min_size(at, galley.size() + vec2(t.space_8, t.space_4));
            painter.rect_filled(back, t.radius_sm, t.panel);
            painter.rect_stroke(
                back,
                t.radius_sm,
                Stroke::new(1.0, t.error),
                egui::StrokeKind::Inside,
            );
            painter.galley(at + vec2(t.space_4, t.space_2), galley, t.error);
        }
        let (enter, escape) = super::dimensions::field_keys(ui);
        if escape || (lost && !enter && edit.fresh == 0) {
            self.shape.dim_inline = None;
            return None;
        }
        if !(lost && enter) {
            return None;
        }
        let trimmed = edit.text.trim();
        if trimmed == edit.original.trim() {
            self.shape.dim_inline = None;
            return None;
        }
        // When the dimension binds a named board parameter (e.g. `width`),
        // typing a value or expression (like `50` or `50 mm`) updates that
        // driving parameter directly; typing `name = expr` or another existing
        // parameter name rebinds the dimension instead.
        let view = self.shape.loaded.as_ref().map(|l| l.view.clone())?;
        let rebind_other_param = edit.param.as_ref().is_some_and(|(name, _)| {
            trimmed.contains('=')
                || (trimmed != name.0 && board.parameters.iter().any(|p| p.name.0 == trimmed))
        });
        let result = if let Some((param_name, unit)) = &edit.param
            && !rebind_other_param
        {
            shape::parameter_edit(board, param_name, trimmed, *unit).map(|e| vec![e])
        } else {
            shape::dimension_value_edits(board, &view, &edit.id, trimmed)
        };
        match result {
            Ok(edits) => {
                edit.sent = Some(engine.revision());
                edit.error = None;
                refusal::mark(ui.ctx(), Origin::Field(dim_inline_id()));
                Some(shape::operation(edits))
            }
            Err(why) => {
                edit.error = Some(why);
                edit.fresh = 2;
                edit.owned = false;
                None
            }
        }
    }

    fn claim_shape_refusals(&mut self, ctx: &egui::Context) {
        if let Some(text) = refusal::claim(ctx, Origin::Field(egui::Id::unique(DIM_FIELD))) {
            self.shape.dim_sent = false;
            self.shape.errors.insert(DIM_FIELD, text);
            if let Some(draft) = &mut self.shape.draft {
                draft.focus = true;
            }
        }
        if let Some(edit) = self.shape.dim_inline.as_mut()
            && let Some(text) = refusal::claim(ctx, Origin::Field(dim_inline_id()))
        {
            edit.error = Some(text);
            edit.sent = None;
            edit.fresh = 2;
            edit.owned = false;
        }
        if let Some(row) = self.shape.params.sent.clone()
            && let Some(text) = refusal::claim(ctx, Origin::Field(field_id(row.as_ref())))
        {
            let rows = &mut self.shape.params;
            match row {
                // A refused parameter keeps its stored, valid value: the
                // row reloads it, and the reason shows in full.
                Some(name) => {
                    rows.refused = Some((name.clone(), text, self.shape.document));
                    // It is about the value sent, not about one typed since.
                    let typing = rows.editing.as_ref().is_some_and(|(n, _)| *n == name);
                    if !typing
                        && rows
                            .error
                            .as_ref()
                            .is_some_and(|(n, _)| n.as_ref() == Some(&name))
                    {
                        rows.error = None;
                    }
                    rows.key = None;
                }
                None => {
                    rows.add_sent = None;
                    rows.error = Some((None, text));
                }
            }
            rows.sent = None;
        }
    }
}

fn bump_name(name: &str) -> String {
    let digits = name.trim_end_matches(|c: char| c.is_ascii_digit());
    let n: u32 = name[digits.len()..].parse().unwrap_or(1);
    format!("{digits}{}", n.saturating_add(1))
}

/// A dimension label box `r` moved along its dimension's screen direction
/// `along` (a unit vector), by whole steps alternating forward and back,
/// to the nearest place clear of the `placed` labels; `r` itself when it is
/// clear or no step within reach is.
pub(super) fn clear_of(r: Rect, along: egui::Vec2, placed: &[Rect]) -> Rect {
    let free = |r: &Rect| placed.iter().all(|p| !p.intersects(*r));
    if free(&r) {
        return r;
    }
    // One step clears a box of the same size beside it along `along`.
    let step = along.x.abs() * r.width() + along.y.abs() * r.height() + 2.0;
    (1..=6u8)
        .flat_map(|k| [f32::from(k), -f32::from(k)])
        .map(|k| r.translate(along * step * k))
        .find(free)
        .unwrap_or(r)
}

/// Where an edge's name goes on screen: centred on the edge `line` just
/// outside it (away from the outline's `centre`), `gap` points off; when
/// that box meets one of `taken`, the first free box slid along the edge
/// or farther out. `None` for a degenerate edge.
pub(super) fn edge_name_rect(
    line: &[Pos2],
    centre: Pos2,
    size: egui::Vec2,
    gap: f32,
    taken: &[Rect],
) -> Option<Rect> {
    let length: f32 = line.windows(2).map(|w| w[0].distance(w[1])).sum();
    if length <= 1e-3 {
        return None;
    }
    // The point and direction a fraction `f` along the line.
    let at = |f: f32| -> (Pos2, egui::Vec2) {
        let mut left = f.clamp(0.0, 1.0) * length;
        for w in line.windows(2) {
            let d = w[0].distance(w[1]);
            if left <= d && d > 0.0 {
                return (w[0] + (w[1] - w[0]) * (left / d), (w[1] - w[0]) / d);
            }
            left -= d;
        }
        let n = line.len();
        (line[n - 1], (line[n - 1] - line[n - 2]).normalized())
    };
    let boxed = |f: f32, out: f32| {
        let (p, dir) = at(f);
        let mut n = egui::vec2(-dir.y, dir.x);
        if (p - centre).dot(n) < 0.0 {
            n = -n;
        }
        let reach = n.x.abs() * size.x / 2.0 + n.y.abs() * size.y / 2.0 + gap + out;
        Rect::from_center_size(p + n * reach, size)
    };
    let free = |r: &Rect| !taken.iter().any(|o| o.intersects(*r));
    let along = [0.5, 0.35, 0.65, 0.2, 0.8];
    [0.0, size.y + gap, 2.0 * (size.y + gap)]
        .iter()
        .flat_map(|out| along.iter().map(move |f| (*f, *out)))
        .map(|(f, out)| boxed(f, out))
        .find(free)
        .or_else(|| Some(boxed(0.5, 0.0)))
}

/// The drill of a hole expression in mm (`"3.2 mm"`), for drawing.
fn hole_size(expr: &str) -> f64 {
    kit::parse_number(expr, "mm").unwrap_or(3.0)
}

/// A curve's drawn polyline in board mm.
pub(super) fn polyline(geometry: &ViewGeometry) -> Vec<Point> {
    let steps = 48;
    match *geometry {
        ViewGeometry::Line { a, b } => vec![a, b],
        ViewGeometry::Circle { center, radius } => (0..=steps)
            .map(|k| {
                let a = std::f64::consts::TAU * f64::from(k) / f64::from(steps);
                [center[0] + radius * a.cos(), center[1] + radius * a.sin()]
            })
            .collect(),
        ViewGeometry::Arc { center, start, end } => {
            let r = (start[0] - center[0]).hypot(start[1] - center[1]);
            let a0 = (start[1] - center[1]).atan2(start[0] - center[0]);
            let a1 = (end[1] - center[1]).atan2(end[0] - center[0]);
            let mut sweep = (a1 - a0).rem_euclid(std::f64::consts::TAU);
            if sweep <= 1e-12 {
                sweep = std::f64::consts::TAU;
            }
            (0..=steps)
                .map(|k| {
                    let a = a0 + sweep * f64::from(k) / f64::from(steps);
                    [center[0] + r * a.cos(), center[1] + r * a.sin()]
                })
                .collect()
        }
        ViewGeometry::FreeForm { ref points } => points.clone(),
    }
}

fn dashed(painter: &egui::Painter, points: &[Pos2], stroke: Stroke) {
    for pair in points.windows(2) {
        if let [a, b] = pair {
            painter.add(Shape::dashed_line(&[*a, *b], stroke, 5.0, 3.0));
        }
    }
}

/// An outline flattened to a ring (no repeated first point).
pub(super) fn ring(outline: &Outline) -> Vec<Point> {
    let mut out = vec![outline.start.to_mm_f64()];
    let mut at = outline.start;
    for segment in &outline.segments {
        match *segment {
            Segment::Line { to } => {
                out.push(to.to_mm_f64());
                at = to;
            }
            Segment::Arc(arc) => {
                let bulge = arc.to_bulge(at);
                match bulge_arc(at.to_mm_f64(), arc.end.to_mm_f64(), bulge) {
                    Some(a) => out.extend(a.flatten(CHORD_MM).into_iter().skip(1)),
                    None => out.push(arc.end.to_mm_f64()),
                }
                at = arc.end;
            }
        }
    }
    if out.len() > 1 && out.first() == out.last() {
        out.pop();
    }
    out
}

/// Triangles of a simple polygon (ear clipping), as index triples.
pub(super) fn triangulate(ring: &[Pos2]) -> Vec<[u32; 3]> {
    let n = ring.len();
    if !(3..=20_000).contains(&n) {
        return Vec::new();
    }
    let area: f32 = (0..n)
        .map(|i| {
            let (a, b) = (ring[i], ring[(i + 1) % n]);
            a.x * b.y - b.x * a.y
        })
        .sum();
    // Screen y points down: a board counter-clockwise ring is clockwise
    // here. Work on a counter-clockwise (in screen terms) index order.
    let mut idx: Vec<usize> = if area > 0.0 {
        (0..n).collect()
    } else {
        (0..n).rev().collect()
    };
    let cross = |o: Pos2, a: Pos2, b: Pos2| (a.x - o.x) * (b.y - o.y) - (a.y - o.y) * (b.x - o.x);
    let mut out = Vec::with_capacity(n - 2);
    let mut guard = 0usize;
    while idx.len() > 3 && guard < n * n {
        guard += 1;
        let m = idx.len();
        let mut clipped = false;
        for k in 0..m {
            let (i0, i1, i2) = (idx[(k + m - 1) % m], idx[k], idx[(k + 1) % m]);
            let (a, b, c) = (ring[i0], ring[i1], ring[i2]);
            if cross(a, b, c) <= 0.0 {
                continue;
            }
            let inside = idx.iter().any(|&j| {
                j != i0
                    && j != i1
                    && j != i2
                    // On an edge counts as inside: a reflex corner on
                    // the diagonal must not be cut off.
                    && cross(a, b, ring[j]) >= 0.0
                    && cross(b, c, ring[j]) >= 0.0
                    && cross(c, a, ring[j]) >= 0.0
            });
            if inside {
                continue;
            }
            out.push([i0 as u32, i1 as u32, i2 as u32]);
            idx.remove(k);
            clipped = true;
            break;
        }
        if !clipped {
            break;
        }
    }
    if let [a, b, c] = idx.as_slice() {
        out.push([*a as u32, *b as u32, *c as u32]);
    }
    out
}

/// Fill a simple ring with `color`.
fn fill_ring(painter: &egui::Painter, points: &[Pos2], color: Color32) {
    let mut mesh = egui::Mesh::default();
    for p in points {
        mesh.colored_vertex(*p, color);
    }
    for [a, b, c] in triangulate(points) {
        mesh.add_triangle(a, b, c);
    }
    painter.add(Shape::mesh(mesh));
}

/// The solved board: the outer outline filled with the board colour and
/// edged, its cutouts and slots open (the canvas shows through) and its
/// mounting holes drilled.
pub(super) fn paint_solved(
    painter: &egui::Painter,
    view: &BoardView,
    solved: &SolvedBoard,
    selected: Option<super::BoardFeatureId>,
    ink: &BoardInk,
    edge: Stroke,
) {
    let outer: Vec<Pos2> = ring(&solved.outer)
        .iter()
        .map(|p| view.screen(*p))
        .collect();
    fill_ring(painter, &outer, ink.board);
    let mut closed = outer.clone();
    if let Some(first) = outer.first() {
        closed.push(*first);
    }
    painter.add(Shape::line(closed, edge));
    for cutout in &solved.cutouts {
        let inner: Vec<Pos2> = ring(&cutout.outline)
            .iter()
            .map(|p| view.screen(*p))
            .collect();
        fill_ring(painter, &inner, ink.drill);
        let mut closed = inner.clone();
        if let Some(first) = inner.first() {
            closed.push(*first);
        }
        let stroke = match cutout.kind {
            CutoutKind::Slot { plated: true } => Stroke::new(edge.width, ink.plated),
            _ => edge,
        };
        painter.add(Shape::line(closed, stroke));
    }
    for hole in &solved.holes {
        let at = view.screen(hole.at_mm());
        if let Some(pad) = hole.pad_diameter_mm() {
            painter.circle_filled(at, pad as f32 * view.view.scale / 2.0, ink.plated);
        }
        // Outlined like a pad's hole: the drill's fill is close to the
        // bare board's colour, so the edge is what shows it at every zoom.
        let edge = if hole.plated {
            ink.plated
        } else {
            ink.unplated
        };
        let radius = (hole.drill_mm() as f32 * view.view.scale / 2.0).max(1.5);
        painter.circle(at, radius, ink.drill, Stroke::new(1.0, edge));
        if selected == Some(hole.id) {
            let radius =
                (hole.pad_diameter_mm().unwrap_or(hole.drill_mm()) as f32 * view.view.scale / 2.0)
                    .max(radius);
            painter.circle_stroke(
                at,
                radius,
                Stroke::new(2.0, crate::palette::board().selected),
            );
        }
    }
}
