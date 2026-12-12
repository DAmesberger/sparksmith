//! Drawing on an explicit footprint (one without a sketch source, such as
//! an imported or generated footprint): Line and Rectangle on the
//! silkscreen, courtyard or assembly layer, picking a drawing, moving it to
//! the chosen layer and removing it (Beta.2 QA BUG-S5-05). Every edit
//! changes the working copy; the editor commits the finished change once
//! as `library.edit`, as it does a pad drag. A sourced footprint draws with
//! its sketch tools instead (`footprint_tools`).
use super::PartEditor;
use crate::kit::severity::Level;
use crate::symbol_view::{self, View};
use egui::{Color32, Response, Stroke, Ui};
use sparksmith_core::Point;
use sparksmith_core::geometry::{Bounds, Shape};
use sparksmith_core::ids::GraphicId;
use sparksmith_core::library::graphics::{DrawingLayer, Fill, FootprintGraphic, Item, Side};
use sparksmith_core::library::{FootprintDefinition, ShapeNm};
use sparksmith_core::units::Nm;

/// Pick distance around a drawing, in pixels.
const PICK_PX: f32 = 4.0;
/// Most graphics a footprint holds through these tools (the persistence
/// bound refuses more anyway; this keeps the message plain).
const MAX_GRAPHICS: usize = 4096;
/// A drawn line or rectangle shorter than this is a stray click, mm.
const MIN_SIZE_MM: f64 = 1e-3;

/// What a click on the canvas draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawTool {
    Line,
    Rect,
}

impl DrawTool {
    pub const ALL: [Self; 2] = [Self::Line, Self::Rect];

    pub fn id(self) -> &'static str {
        match self {
            Self::Line => "fp-draw-line",
            Self::Rect => "fp-draw-rect",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.id() == id)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Line => "Line",
            Self::Rect => "Rectangle",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Line => "line",
            Self::Rect => "rect",
        }
    }

    pub fn tip(self) -> &'static str {
        match self {
            Self::Line => "Line on the drawing layer: click its start, then its end (Esc stops)",
            Self::Rect => "Rectangle on the drawing layer from two corners (Esc stops)",
        }
    }
}

/// The drawing layers, in ribbon order.
pub const LAYERS: [DrawingLayer; 3] = [
    DrawingLayer::Silkscreen,
    DrawingLayer::Courtyard,
    DrawingLayer::Assembly,
];

/// The ribbon id of a drawing-layer choice.
pub fn layer_id(layer: DrawingLayer) -> &'static str {
    match layer {
        DrawingLayer::Silkscreen => "fp-draw-on-silk",
        DrawingLayer::Courtyard => "fp-draw-on-courtyard",
        DrawingLayer::Assembly => "fp-draw-on-assembly",
    }
}

fn layer_from_id(id: &str) -> Option<DrawingLayer> {
    LAYERS.into_iter().find(|l| layer_id(*l) == id)
}

pub fn layer_label(layer: DrawingLayer) -> &'static str {
    match layer {
        DrawingLayer::Silkscreen => "Silk",
        DrawingLayer::Courtyard => "Courtyard",
        DrawingLayer::Assembly => "Assembly",
    }
}

fn layer_icon(layer: DrawingLayer) -> &'static str {
    match layer {
        DrawingLayer::Silkscreen => "sketch",
        DrawingLayer::Courtyard => "bounding_solid",
        DrawingLayer::Assembly => "component",
    }
}

/// The default stroke of a new drawing on `layer`, mm: the default
/// profile's silkscreen width and common courtyard and assembly strokes
/// (estimates; the footprint lint checks the project's rules).
pub fn layer_width_mm(layer: DrawingLayer) -> f64 {
    match layer {
        DrawingLayer::Silkscreen => 0.15,
        DrawingLayer::Courtyard => 0.05,
        DrawingLayer::Assembly => 0.1,
    }
}

/// The ribbon id of Remove drawing.
pub const REMOVE: &str = "fp-draw-remove";

/// The drawing tools' state.
#[derive(Clone, Debug, PartialEq)]
pub struct Draw {
    pub tool: Option<DrawTool>,
    pub layer: DrawingLayer,
    /// The first click of the line or rectangle being drawn, mm.
    pub anchor: Option<Point>,
    /// The picked drawing.
    pub selected: Option<GraphicId>,
}

impl Default for Draw {
    fn default() -> Self {
        Self {
            tool: None,
            layer: DrawingLayer::Silkscreen,
            anchor: None,
            selected: None,
        }
    }
}

/// The shape a gesture from `a` to `b` draws, `None` for a stray click.
pub fn gesture_shape(tool: DrawTool, a: Point, b: Point) -> Option<Shape> {
    let (w, h) = ((b[0] - a[0]).abs(), (b[1] - a[1]).abs());
    match tool {
        DrawTool::Line if w.hypot(h) >= MIN_SIZE_MM => Some(Shape::Line { a, b }),
        DrawTool::Rect if w >= MIN_SIZE_MM && h >= MIN_SIZE_MM => {
            Some(Shape::polygon(vec![a, [b[0], a[1]], b, [a[0], b[1]]]))
        }
        _ => None,
    }
}

/// Add `shape` to `footprint` on `layer` (component side) with the
/// layer's default stroke; the new graphic's id.
pub fn add_graphic(
    footprint: &mut FootprintDefinition,
    layer: DrawingLayer,
    shape: &Shape,
) -> Result<GraphicId, String> {
    if footprint.graphics.len() >= MAX_GRAPHICS {
        return Err(format!(
            "Nothing drawn: a footprint holds at most {MAX_GRAPHICS} drawings"
        ));
    }
    let shape = ShapeNm::from_mm_rounded(shape)
        .map_err(|_| "Nothing drawn: the drawing lies outside the footprint's range".to_owned())?;
    let width_nm = Nm::from_mm_f64_rounded(layer_width_mm(layer))
        .map_err(|_| "Nothing drawn: the stroke width is out of range".to_owned())?;
    let id = footprint.next_local;
    footprint.next_local = id
        .checked_add(1)
        .ok_or_else(|| "No more drawings can be added to this footprint".to_owned())?;
    let id = GraphicId(id);
    footprint.graphics.push(FootprintGraphic {
        id,
        layer,
        side: Side::Component,
        item: Item::Shape {
            shape,
            width_nm,
            fill: Fill::None,
        },
    });
    Ok(id)
}

/// Remove graphic `id` and its place among the pin-1 markers; whether it
/// was there.
pub fn remove_graphic(footprint: &mut FootprintDefinition, id: GraphicId) -> bool {
    let before = footprint.graphics.len();
    footprint.graphics.retain(|g| g.id != id);
    if let Some(polarity) = &mut footprint.polarity {
        polarity.markers.retain(|m| *m != id);
    }
    footprint.graphics.len() != before
}

/// The topmost drawing within `tolerance` mm of `p`, on a shown layer.
fn pick(
    footprint: &FootprintDefinition,
    p: Point,
    tolerance: f64,
    shown: impl Fn(DrawingLayer) -> bool,
) -> Option<GraphicId> {
    footprint
        .graphics
        .iter()
        .rev()
        .filter(|g| shown(g.layer))
        .find(|g| match &g.item {
            Item::Shape {
                shape,
                width_nm,
                fill,
            } => {
                let shape = shape.to_mm();
                let reach = tolerance + width_nm.to_mm_f64() / 2.0;
                shape.distance(p, *fill != Fill::None) <= reach
            }
            Item::Text(text) => {
                let h = text.height_nm.to_mm_f64().max(tolerance);
                Bounds::point(text.at.to_mm_f64()).inflated(h).contains(p)
            }
        })
        .map(|g| g.id)
}

impl PartEditor {
    /// Whether the Footprint tab draws with these tools: an explicit
    /// footprint (a sourced one, or one still empty, draws with its sketch).
    pub(super) fn footprint_drawing(&self) -> bool {
        self.draft.is_some() && !self.footprint_sketching()
    }

    /// The explicit footprint's Draw group: Line, Rectangle, the drawing
    /// layer and Remove drawing.
    pub(super) fn footprint_draw_group(&self) -> crate::shell::Group {
        use crate::shell::{Group, Tool};
        let enabled = self.footprint_drawing();
        let state = &self.footprint_draw;
        let mut tools: Vec<Tool> = DrawTool::ALL
            .into_iter()
            .map(|t| {
                Tool::new(t.id(), t.icon(), t.label())
                    .enabled(enabled)
                    .selected(state.tool == Some(t))
                    .tip(t.tip())
            })
            .collect();
        tools.extend(LAYERS.into_iter().map(|layer| {
            Tool::new(layer_id(layer), layer_icon(layer), layer_label(layer))
                .enabled(enabled)
                .selected(state.layer == layer)
                .tip(match layer {
                    DrawingLayer::Silkscreen => {
                        "Draw on the silkscreen; moves the selected drawing there"
                    }
                    DrawingLayer::Courtyard => {
                        "Draw the courtyard; moves the selected drawing there"
                    }
                    DrawingLayer::Assembly => {
                        "Draw on the assembly drawing; moves the selected drawing there"
                    }
                })
        }));
        tools.push(
            Tool::new(REMOVE, "delete", "Remove drawing")
                .enabled(enabled && state.selected.is_some())
                .tip("Remove the selected drawing (Delete)"),
        );
        Group {
            label: "Draw",
            tools,
        }
    }

    /// A Draw group button; false when `id` is not one.
    pub(super) fn footprint_draw_tool(&mut self, id: &str) -> bool {
        if let Some(tool) = DrawTool::from_id(id) {
            let state = &mut self.footprint_draw;
            state.anchor = None;
            state.tool = (state.tool != Some(tool)).then_some(tool);
            if state.tool.is_some() {
                state.selected = None;
                self.selected_pad = None;
            }
            return true;
        }
        if let Some(layer) = layer_from_id(id) {
            self.footprint_draw.layer = layer;
            self.move_drawing(layer);
            return true;
        }
        if id == REMOVE {
            self.remove_drawing();
            return true;
        }
        false
    }

    /// Move the selected drawing to `layer`. Text cannot be a courtyard.
    fn move_drawing(&mut self, layer: DrawingLayer) {
        let Some(id) = self.footprint_draw.selected else {
            return;
        };
        if !self.footprint_drawing() {
            return;
        }
        let Some(set) = &mut self.draft else {
            return;
        };
        let Some(graphic) = set.footprint.graphics.iter_mut().find(|g| g.id == id) else {
            return;
        };
        if layer == DrawingLayer::Courtyard && matches!(graphic.item, Item::Text(_)) {
            self.tell(Level::Info, "A courtyard is a closed shape, not text");
            return;
        }
        graphic.layer = layer;
        if layer == DrawingLayer::Courtyard
            && let Some(polarity) = &mut set.footprint.polarity
        {
            // Pin-1 markers are silkscreen or assembly drawings.
            polarity.markers.retain(|m| *m != id);
        }
    }

    fn remove_drawing(&mut self) {
        let Some(id) = self.footprint_draw.selected.take() else {
            return;
        };
        if !self.footprint_drawing() {
            return;
        }
        if let Some(set) = &mut self.draft {
            remove_graphic(&mut set.footprint, id);
        }
    }

    /// One canvas frame of the drawing tools: Esc, Delete, a click that
    /// starts or finishes a line or rectangle, or a click that picks a
    /// drawing where no pad is. Returns whether the click was taken (so
    /// the pad pick leaves it).
    pub(super) fn footprint_draw_input(
        &mut self,
        ui: &Ui,
        response: &Response,
        view: View,
        grid: f64,
        panning: bool,
    ) -> bool {
        if !self.footprint_drawing() {
            self.footprint_draw.anchor = None;
            return false;
        }
        let typing = ui.ctx().egui_wants_keyboard_input();
        if !typing && crate::keys::pressed(ui.ctx(), "footprint.cancel") {
            let state = &mut self.footprint_draw;
            if state.anchor.take().is_none() {
                state.tool = None;
                state.selected = None;
            }
        }
        if !typing
            && self.footprint_draw.selected.is_some()
            && crate::keys::pressed(ui.ctx(), "footprint.delete")
        {
            self.remove_drawing();
        }
        if panning || !response.clicked() {
            return false;
        }
        let Some(pointer) = response.interact_pointer_pos() else {
            return false;
        };
        let at = view.world(pointer);
        let free = ui.input(|i| i.modifiers.alt);
        let snap = |v: f64| {
            if free || !grid.is_finite() || grid <= 0.0 {
                v
            } else {
                (v / grid).round() * grid
            }
        };
        if let Some(tool) = self.footprint_draw.tool {
            let p = [snap(at[0]), snap(at[1])];
            let Some(a) = self.footprint_draw.anchor else {
                self.footprint_draw.anchor = Some(p);
                return true;
            };
            let layer = self.footprint_draw.layer;
            if let Some(shape) = gesture_shape(tool, a, p)
                && let Some(set) = &mut self.draft
            {
                match add_graphic(&mut set.footprint, layer, &shape) {
                    Ok(id) => {
                        self.footprint_draw.anchor = None;
                        self.footprint_draw.selected = Some(id);
                    }
                    Err(why) => self.tell(Level::Error, why),
                }
            }
            return true;
        }
        // Select: a pad under the pointer wins; else the topmost drawing.
        let Some(set) = &self.draft else {
            return false;
        };
        let tolerance = f64::from(PICK_PX / view.scale);
        let chord = tolerance / 4.0;
        if super::footprint_geometry::pick(&set.footprint.pads, at, tolerance, chord).is_some() {
            self.footprint_draw.selected = None;
            return false;
        }
        let layers = self.footprint_layers;
        let picked = pick(&set.footprint, at, tolerance, |l| match l {
            DrawingLayer::Silkscreen => layers.silkscreen,
            DrawingLayer::Courtyard => layers.courtyard,
            DrawingLayer::Assembly => layers.assembly,
        });
        self.footprint_draw.selected = picked;
        if let Some(id) = picked {
            self.selected_pad = None;
            if let Some(layer) = set
                .footprint
                .graphics
                .iter()
                .find(|g| g.id == id)
                .map(|g| g.layer)
            {
                self.footprint_draw.layer = layer;
            }
        }
        picked.is_some()
    }

    /// The selected drawing's outline and the rubber band of the line or
    /// rectangle being drawn.
    pub(super) fn paint_footprint_draw(
        &self,
        painter: &egui::Painter,
        view: View,
        hover: Option<egui::Pos2>,
        selected: Color32,
        grid: f64,
    ) {
        if !self.footprint_drawing() {
            return;
        }
        let Some(set) = &self.draft else {
            return;
        };
        let ring = Stroke::new(2.0, selected);
        if let Some(graphic) = self
            .footprint_draw
            .selected
            .and_then(|id| set.footprint.graphics.iter().find(|g| g.id == id))
        {
            match &graphic.item {
                Item::Shape { shape, .. } => {
                    symbol_view::paint_shape(painter, view, &shape.to_mm(), None, Some(ring));
                }
                Item::Text(text) => {
                    let at = view.screen(text.at.to_mm_f64());
                    painter.circle_stroke(at, 6.0, ring);
                }
            }
        }
        let (Some(tool), Some(a), Some(hover)) =
            (self.footprint_draw.tool, self.footprint_draw.anchor, hover)
        else {
            return;
        };
        let at = view.world(hover);
        let snap = |v: f64| {
            if !grid.is_finite() || grid <= 0.0 {
                v
            } else {
                (v / grid).round() * grid
            }
        };
        if let Some(shape) = gesture_shape(tool, a, [snap(at[0]), snap(at[1])]) {
            symbol_view::paint_shape(
                painter,
                view,
                &shape,
                None,
                Some(Stroke::new(1.0, selected)),
            );
        }
    }
}
