//! Drawn definition content: primitives and text with stable local IDs,
//! symbol pins, the authoring grid and advisory drawing lint. Shapes and
//! their maths live in `geometry`; this module owns what a library draws and
//! the rules for it. Text is a structured reference (designator, field,
//! name), never a placeholder string, so it is never the authority for a
//! value.
use super::component::{ComponentDefinition, Terminal};
use super::drafts::{Draft, Drafts};
use super::publish::{issue, object};
use super::rich_text;
use super::{Definition, Library, MAX_LABEL};
use crate::diagnostics::FindingCode;
use crate::diagnostics::Result;
use crate::diagnostics::{Finding, ObjectRef};
use crate::functions::{Direction, Drive, EnablePolarity, Function};
use crate::geometry::{Bounds, Point, Shape, cos_sin, polygon_self_intersects};
use crate::ids::{DefinitionId, FunctionId, GraphicId, TerminalId};
use crate::units::{self, Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

mod edit;
mod shape;
pub use edit::{GraphicEdit, GraphicTarget, MAX_GRAPHIC_EDITS, apply};
pub use shape::{ShapeNm, ShapeNmParams};

/// `nm` as a constant; every caller here passes a value within bounds.
const fn const_nm(nm: i64) -> Nm {
    match Nm::try_new(nm) {
        Some(n) => n,
        None => Nm::ZERO,
    }
}

/// Graphics in one symbol unit.
pub const MAX_GRAPHICS_PER_UNIT: usize = 256;
/// Graphics in one definition.
pub const MAX_GRAPHICS: usize = 1024;
/// Points in one polyline or polygon.
pub const MAX_SHAPE_POINTS: usize = 1024;
/// Stored points in one definition's graphics; bounds its encoded size.
pub const MAX_VERTICES: usize = 8192;
/// Widest stroke, in millimetres.
pub const MAX_STROKE_MM: f64 = 5.0;
/// Text cap heights, in millimetres.
pub const TEXT_HEIGHT_MM: std::ops::RangeInclusive<f64> = 0.1..=50.0;
/// Longest pin, in millimetres.
pub const MAX_PIN_LENGTH_MM: f64 = 50.0;
/// Largest pin name or number offset, in millimetres.
pub const MAX_PIN_TEXT_OFFSET_MM: f64 = 10.0;
/// A radius below this is degenerate.
pub const MIN_RADIUS_MM: f64 = 0.01;
/// The symbol module: pin pitch of the drawn symbols and the size of pin
/// decorations (IEC TS 63064 / ISO 81714 concept of a 2.5 mm module).
pub const SYMBOL_MODULE_MM: f64 = 2.5;
/// Default symbol stroke width.
pub const SYMBOL_STROKE_MM: f64 = 0.25;
/// Default pin name and number height: smaller than the symbol text, so
/// pin numbers do not compete with the designator, name and value.
pub const PIN_TEXT_HEIGHT_MM: f64 = 1.0;
/// The length a pin number keeps clear at each end of its stub: past the
/// pin end's ring (0.4 of the pin text height in radius) and, at the body,
/// past half the outline's stroke with a visible gap.
pub const PIN_NUMBER_CLEARANCE_MM: f64 = 0.4 * PIN_TEXT_HEIGHT_MM;
/// A pin number's advance per character, in cap heights. Wider than
/// [`TextMetric`]'s default: pin numbers are capitals and digits, which the
/// drawn fonts set at up to about 0.9 of their cap height (the bundled IBM
/// Plex Sans Medium on screen, Helvetica in the schematic PDF).
pub const PIN_NUMBER_ADVANCE: f64 = 0.9;

/// The stub length a pin number `chars` characters long needs at `height`:
/// its width and the clearance at both ends.
pub fn pin_number_need(chars: usize, height: f64) -> f64 {
    chars as f64 * PIN_NUMBER_ADVANCE * height + 2.0 * PIN_NUMBER_CLEARANCE_MM
}
/// Default designator, name and value text height on symbols: half the
/// 2.5 mm module, below the height of a two-terminal body.
pub const SYMBOL_TEXT_HEIGHT_MM: f64 = 1.25;
/// Value text height on placed symbols (100 nF, 10 kΩ, the part number):
/// the pin text height, smaller than the designator, so a value reads as
/// secondary and stays clear of neighbours.
pub const VALUE_TEXT_HEIGHT_MM: f64 = 1.0;
/// [`MAX_STROKE_MM`] in nanometres.
pub const MAX_STROKE: Nm = const_nm(5_000_000);
/// [`TEXT_HEIGHT_MM`] in nanometres.
pub const TEXT_HEIGHT: std::ops::RangeInclusive<i64> = 100_000..=50_000_000;
/// [`MAX_PIN_LENGTH_MM`] in nanometres.
pub const MAX_PIN_LENGTH: Nm = const_nm(50_000_000);
/// [`MAX_PIN_TEXT_OFFSET_MM`] in nanometres.
pub const MAX_PIN_TEXT_OFFSET: Nm = const_nm(10_000_000);
/// [`SYMBOL_MODULE_MM`] in nanometres.
pub const SYMBOL_MODULE: Nm = const_nm(2_500_000);
/// [`SYMBOL_STROKE_MM`] in nanometres.
pub const SYMBOL_STROKE: Nm = const_nm(250_000);
/// [`PIN_TEXT_HEIGHT_MM`] in nanometres.
pub const PIN_TEXT_HEIGHT: Nm = const_nm(1_000_000);
/// [`SYMBOL_TEXT_HEIGHT_MM`] in nanometres.
pub const SYMBOL_TEXT_HEIGHT: Nm = const_nm(1_250_000);
/// How far a point may sit from a grid line and still be on it.
pub const GRID_TOLERANCE_MM: f64 = 1e-6;
/// The schematic sheet grid symbols are placed on.
pub const SHEET_GRID_MM: f64 = 5.0;
/// Lines one text may have.
pub const MAX_TEXT_LINES: usize = 16;
/// Default distance between text baselines, in cap heights.
pub const TEXT_LINE_SPACING: f64 = 1.6;
/// Line spacings a text may use, in cap heights.
pub const LINE_SPACING: std::ops::RangeInclusive<f64> = 1.0..=4.0;

/// A drawn primitive or text with its stable local identity.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Graphic {
    pub id: GraphicId,
    pub item: Item,
}

/// Polarity markers one footprint may list.
pub const MAX_POLARITY_MARKERS: usize = 8;
/// Default footprint text cap height, in millimetres.
pub const FOOTPRINT_TEXT_HEIGHT_MM: f64 = 1.0;
/// Default silkscreen stroke width, in millimetres.
pub const SILK_STROKE_MM: f64 = 0.15;
/// [`FOOTPRINT_TEXT_HEIGHT_MM`] in nanometres.
pub const FOOTPRINT_TEXT_HEIGHT: Nm = const_nm(1_000_000);

/// A footprint drawing on one non-copper layer, footprint-local. With a
/// footprint source, shape graphics are derived from `GraphicRole`s and
/// keep the role's `GraphicId`; text is always authored.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FootprintGraphic {
    pub id: GraphicId,
    pub layer: DrawingLayer,
    pub side: Side,
    pub item: Item,
}

/// The non-copper layer a footprint graphic is drawn on. Mask and paste
/// openings come from pads, never from graphics.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DrawingLayer {
    /// Printed legend.
    #[default]
    Silkscreen,
    /// The keep-out area the part and its tools need (never inferred).
    Courtyard,
    /// The assembly-drawing outline and reference.
    Assembly,
}

/// Which board side a footprint graphic is on, relative to the placed
/// component: `Component` maps to the placement's layer.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    #[default]
    Component,
    Opposite,
}

/// The authored pin-1 pad. Graphics in `markers` only illustrate it; the
/// pad is the authority.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Polarity {
    pub pad: crate::ids::PadId,
    /// At most [`MAX_POLARITY_MARKERS`] footprint graphics.
    pub markers: Vec<GraphicId>,
}

/// The designator placeholder: `Text { Designator }`, centred at `at` on
/// the component-side silkscreen. Placed, it shows the instance designator;
/// in the editor, the component's designator prefix and `?`.
pub fn designator_placeholder(id: GraphicId, at: PointNm, layer: DrawingLayer) -> FootprintGraphic {
    FootprintGraphic {
        id,
        layer,
        side: Side::Component,
        item: Item::Text(Text {
            content: TextContent::Designator,
            at,
            height_nm: FOOTPRINT_TEXT_HEIGHT,
            rotation: Rotation::default(),
            justify: Justify {
                h: HAlign::Center,
                v: VAlign::Middle,
            },
            visible: true,
            line_spacing: TEXT_LINE_SPACING,
        }),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, units::Params)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Item {
    /// A shape stroked with a pen `width_nm` wide (0 draws no outline).
    Shape {
        #[params]
        shape: ShapeNm,
        width_nm: Nm,
        fill: Fill,
    },
    Text(#[params] Text),
}

/// How a closed shape's interior is drawn.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Fill {
    #[default]
    None,
    /// The theme's symbol background (symbols only).
    Body,
    /// The stroke colour.
    Solid,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, units::Params)]
#[serde(deny_unknown_fields)]
pub struct Text {
    pub content: TextContent,
    /// The justification anchor.
    pub at: PointNm,
    /// Cap height.
    pub height_nm: Nm,
    pub rotation: Rotation,
    pub justify: Justify,
    pub visible: bool,
    /// Distance from one line to the next, in cap heights (1–4). Literal
    /// text breaks lines at `\n`.
    pub line_spacing: f64,
}

/// The terminals of a symbol's owning component: its draft when there is
/// one, else its latest published revision.
pub fn owner_terminals(
    drafts: &Drafts,
    library: &Library,
    component: DefinitionId,
) -> std::collections::BTreeSet<TerminalId> {
    if let Some(draft) = drafts.get(component) {
        return match &draft.definition {
            Definition::Component(c) => c.terminals.iter().map(|t| t.id).collect(),
            _ => Default::default(),
        };
    }
    library
        .latest_components()
        .into_iter()
        .find(|c| c.id == component)
        .map(|c| c.definition.terminals.iter().map(|t| t.id).collect())
        .unwrap_or_default()
}

/// Whether literal text is acceptable: not blank, at most 256 bytes and 16
/// lines, and no control characters except line breaks.
pub fn printable_text(text: &str) -> bool {
    !text.trim().is_empty()
        && text.len() <= MAX_LABEL
        && text.split('\n').count() <= MAX_TEXT_LINES
        && !text.chars().any(|c| c.is_control() && c != '\n')
}

/// What a text shows. Everything except `Literal` resolves on the placed
/// instance. A later `ActiveFunction(TerminalId)` may show a terminal's
/// selected function name.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TextContent {
    /// Printable text of at most 256 bytes; `\n` breaks lines (at most 16).
    Literal(String),
    /// The instance designator (plus unit label on multi-unit symbols). In
    /// the editor, the component's designator prefix and `?`.
    Designator,
    /// The component's name.
    ComponentName,
    /// The unit's label.
    UnitLabel,
    /// The effective value of a field lineage the component selects; the
    /// author chooses which field is the "value".
    Field(DefinitionId),
}

/// A quarter-turn text rotation, counter-clockwise.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Rotation {
    #[default]
    R0,
    R90,
    R180,
    R270,
}

impl Rotation {
    pub fn degrees(self) -> f64 {
        match self {
            Self::R0 => 0.0,
            Self::R90 => 90.0,
            Self::R180 => 180.0,
            Self::R270 => 270.0,
        }
    }

    /// Counter-clockwise quarter turns, 0–3.
    pub fn quarter_turns(self) -> u8 {
        match self {
            Self::R0 => 0,
            Self::R90 => 1,
            Self::R180 => 2,
            Self::R270 => 3,
        }
    }

    /// `n` counter-clockwise quarter turns, reduced to one turn.
    pub fn from_quarter_turns(n: i64) -> Self {
        match n.rem_euclid(4) {
            0 => Self::R0,
            1 => Self::R90,
            2 => Self::R180,
            _ => Self::R270,
        }
    }

    /// This rotation followed by `n` further counter-clockwise quarter turns.
    pub fn turned(self, n: i64) -> Self {
        Self::from_quarter_turns(i64::from(self.quarter_turns()) + n.rem_euclid(4))
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HAlign {
    Left,
    #[default]
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VAlign {
    Top,
    #[default]
    Middle,
    Bottom,
}

/// Where the anchor sits on the text box, before rotation.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Justify {
    pub h: HAlign,
    pub v: VAlign,
}

impl Justify {
    /// The same anchor seen from the opposite side: left and right, top
    /// and bottom swapped.
    pub fn turned(self) -> Self {
        Self {
            h: match self.h {
                HAlign::Left => HAlign::Right,
                HAlign::Center => HAlign::Center,
                HAlign::Right => HAlign::Left,
            },
            v: match self.v {
                VAlign::Top => VAlign::Bottom,
                VAlign::Middle => VAlign::Middle,
                VAlign::Bottom => VAlign::Top,
            },
        }
    }
}

/// The upright rule every view applies: text that would read downward or
/// leftward (a rotation in (90°, 270°]) is turned 180° and its
/// justification swapped, so it reads left to right or bottom to top and
/// covers the same box. Returns the rotation in `[0, 360)`.
pub fn upright(rotation_deg: f64, justify: Justify) -> (f64, Justify) {
    let r = rotation_deg.rem_euclid(360.0);
    const EPS: f64 = 1e-9;
    if r > 90.0 + EPS && r <= 270.0 + EPS {
        ((r - 180.0).rem_euclid(360.0), justify.turned())
    } else {
        (r, justify)
    }
}

/// A symbol pin: where a terminal connects and how its stub is drawn. A pin
/// is identified by its terminal; it stores no electrical type (direction
/// lives on the terminal's functions) and no number (that comes from the
/// instance's binding).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, units::Params)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    pub terminal: TerminalId,
    /// The connection end, relative to the unit origin; wires attach here.
    pub position: PointNm,
    /// From the connection end into the body.
    pub direction: PinDirection,
    /// 0–50 mm.
    pub length_nm: Nm,
    pub decorations: Decorations,
    /// Shows the terminal's name.
    #[params]
    pub name: PinText,
    /// Shows the designations the instance's binding maps to the terminal.
    #[params]
    pub number: PinText,
    /// Added by an import for a pad no pin of the source symbol named: an
    /// unmapped pad the person keeps, moves or deletes (a finding until
    /// then). Clearing it keeps the pin.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub added_by_import: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PinDirection {
    Right,
    Up,
    Left,
    Down,
}

impl PinDirection {
    /// The unit vector from the connection end into the body.
    pub fn vector(self) -> Point {
        match self {
            Self::Right => [1.0, 0.0],
            Self::Up => [0.0, 1.0],
            Self::Left => [-1.0, 0.0],
            Self::Down => [0.0, -1.0],
        }
    }
    pub fn is_horizontal(self) -> bool {
        matches!(self, Self::Right | Self::Left)
    }
}

/// Reading aids only; they never imply an electrical function (IEEE 91 /
/// IEC 60617-12 negation and dynamic-input qualifiers, as concepts).
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Decorations {
    pub inverted: bool,
    pub clock: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, units::Params)]
#[serde(deny_unknown_fields)]
#[params(default)]
pub struct PinText {
    pub visible: bool,
    /// Distance from the pin (|offset| ≤ 10 mm).
    pub offset_nm: Nm,
}

impl Default for PinText {
    fn default() -> Self {
        Self {
            visible: true,
            offset_nm: const_nm(500_000),
        }
    }
}

/// The authoring grid: an editor setting saved with the drafts, never part
/// of revision data and never a blocking rule.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, units::Params)]
#[serde(deny_unknown_fields)]
#[params(default)]
pub struct Grid {
    /// 0.01–10 mm; 2.5 mm by default.
    pub symbol_nm: Nm,
    /// 0.01–10 mm; 0.05 mm by default.
    pub footprint_nm: Nm,
}

impl Default for Grid {
    fn default() -> Self {
        Self {
            symbol_nm: SYMBOL_MODULE,
            footprint_nm: const_nm(50_000),
        }
    }
}

impl Grid {
    pub const RANGE_MM: std::ops::RangeInclusive<f64> = 0.01..=10.0;
    /// [`Self::RANGE_MM`] in nanometres.
    pub const RANGE: std::ops::RangeInclusive<i64> = 10_000..=10_000_000;
    pub fn valid(&self) -> bool {
        [self.symbol_nm, self.footprint_nm]
            .iter()
            .all(|v| Self::RANGE.contains(&v.get()))
    }
    /// The symbol grid pitch in millimetres, for computing.
    pub fn symbol_mm(&self) -> f64 {
        self.symbol_nm.to_mm_f64()
    }
    /// The footprint grid pitch in millimetres, for computing.
    pub fn footprint_mm(&self) -> f64 {
        self.footprint_nm.to_mm_f64()
    }
}

/// Whether `p` lies on a grid of pitch `step` through the origin.
pub fn on_grid(p: Point, step: f64) -> bool {
    p.iter()
        .all(|v| (v - (v / step).round() * step).abs() <= GRID_TOLERANCE_MM)
}

/// The core's text extent rule: an **approximate** box per line of `chars ×
/// advance × height` by `height`, lines `line_spacing × height` apart. Core
/// has no fonts; exact glyphs exist only in views.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextMetric {
    pub advance: f64,
}

impl Default for TextMetric {
    fn default() -> Self {
        Self { advance: 0.6 }
    }
}

/// Characters assumed for text whose content resolves on an instance.
pub const PLACEHOLDER_CHARS: usize = 4;

/// The extent of a text block in characters and lines.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextSize {
    /// Characters on the longest line.
    pub columns: usize,
    pub lines: usize,
    /// Distance between lines, in cap heights.
    pub line_spacing: f64,
}

impl TextSize {
    /// One line of `chars` characters.
    pub fn line(chars: usize) -> Self {
        Self {
            columns: chars,
            lines: 1,
            line_spacing: TEXT_LINE_SPACING,
        }
    }
    /// The block `text` lays out, broken at `\n`, measuring visible columns
    /// with KiCad rich-text delimiters (`~{...}`, `_{...}`, `^{...}`) stripped
    /// and sub/superscript runs scaled to [`rich_text::SCRIPT_SCALE`].
    pub fn of(text: &str, line_spacing: f64) -> Self {
        Self {
            columns: text
                .split('\n')
                .map(rich_text::visual_columns_ceil)
                .max()
                .unwrap_or(0),
            lines: text.split('\n').count().clamp(1, MAX_TEXT_LINES),
            line_spacing,
        }
    }
    /// Block height for a cap height of `height`.
    fn block_height(&self, height: f64) -> f64 {
        let spacing = if self.line_spacing.is_finite() {
            self.line_spacing
                .clamp(*LINE_SPACING.start(), *LINE_SPACING.end())
        } else {
            TEXT_LINE_SPACING
        };
        height * (1.0 + (self.lines.clamp(1, MAX_TEXT_LINES) - 1) as f64 * spacing)
    }
}

/// One line of a text block: what it shows and where its centre-left,
/// centre or centre-right anchor (by the block's horizontal justification)
/// sits, already rotated into place.
#[derive(Clone, Debug, PartialEq)]
pub struct TextLine<'a> {
    pub text: &'a str,
    pub at: Point,
}

/// Lay a block of `text` out line by line. The block's justification places
/// the whole block against `at`; every line keeps the block's horizontal
/// justification and is centred vertically on its own cap box, so a
/// one-line block puts its single line exactly where a one-line text goes.
pub fn text_lines(
    text: &str,
    at: Point,
    height: f64,
    rotation_deg: f64,
    justify: Justify,
    line_spacing: f64,
) -> Vec<TextLine<'_>> {
    let size = TextSize::of(text, line_spacing);
    let block = size.block_height(height);
    let pitch = if size.lines > 1 {
        (block - height) / (size.lines - 1) as f64
    } else {
        0.0
    };
    let top = match justify.v {
        VAlign::Top => 0.0,
        VAlign::Middle => block / 2.0,
        VAlign::Bottom => block,
    };
    let (c, s) = cos_sin(rotation_deg);
    text.split('\n')
        .take(MAX_TEXT_LINES)
        .enumerate()
        .map(|(i, line)| {
            let y = top - height / 2.0 - i as f64 * pitch;
            TextLine {
                text: line,
                at: [at[0] - s * y, at[1] + c * y],
            }
        })
        .collect()
}

impl TextMetric {
    /// The approximate box of a text block anchored at `at`.
    pub fn bounds(
        &self,
        at: Point,
        height: f64,
        rotation_deg: f64,
        justify: Justify,
        size: TextSize,
    ) -> Bounds {
        let width = height * self.advance * size.columns.min(4096) as f64;
        let block = size.block_height(height);
        let x0 = match justify.h {
            HAlign::Left => 0.0,
            HAlign::Center => -width / 2.0,
            HAlign::Right => -width,
        };
        let y0 = match justify.v {
            VAlign::Bottom => 0.0,
            VAlign::Middle => -block / 2.0,
            VAlign::Top => -block,
        };
        let (c, s) = cos_sin(rotation_deg);
        let corners = [
            [x0, y0],
            [x0 + width, y0],
            [x0 + width, y0 + block],
            [x0, y0 + block],
        ];
        Bounds::of(
            corners
                .iter()
                .map(|[x, y]| [at[0] + c * x - s * y, at[1] + s * x + c * y]),
        )
        .unwrap_or(Bounds::point(at))
    }
}

impl Text {
    /// The block the text shows in a definition, before resolution;
    /// placeholders are one line of [`PLACEHOLDER_CHARS`].
    pub fn size(&self) -> TextSize {
        match &self.content {
            TextContent::Literal(text) => TextSize::of(text, self.line_spacing),
            _ => TextSize::line(PLACEHOLDER_CHARS),
        }
    }
    pub fn bounds(&self, m: TextMetric) -> Bounds {
        m.bounds(
            self.at.to_mm_f64(),
            self.height_nm.to_mm_f64(),
            self.rotation.degrees(),
            self.justify,
            self.size(),
        )
    }
}

impl Item {
    /// The item moved by `delta`, exactly; an error when it would leave
    /// the coordinate bound.
    pub fn translated(&self, delta: PointNm) -> Result<Item> {
        Ok(match self {
            Self::Shape {
                shape,
                width_nm,
                fill,
            } => Self::Shape {
                shape: shape.translated(delta)?,
                width_nm: *width_nm,
                fill: *fill,
            },
            Self::Text(text) => Self::Text(Text {
                at: PointNm::new(
                    text.at.x_nm.checked_add(delta.x_nm)?,
                    text.at.y_nm.checked_add(delta.y_nm)?,
                ),
                ..text.clone()
            }),
        })
    }

    /// Points the item stores.
    pub fn vertices(&self) -> usize {
        match self {
            Self::Shape { shape, .. } => shape.stored_points(),
            Self::Text(_) => 1,
        }
    }
    pub(super) fn within_bounds(&self) -> bool {
        match self {
            Self::Shape { shape, .. } => shape.stored_points() <= MAX_SHAPE_POINTS,
            Self::Text(text) => match &text.content {
                TextContent::Literal(s) => s.len() <= MAX_LABEL,
                _ => true,
            },
        }
    }
    /// Geometry within the supported ranges.
    pub(super) fn finite(&self) -> bool {
        match self {
            Self::Shape {
                shape, width_nm, ..
            } => shape.valid() && (Nm::ZERO..=MAX_STROKE).contains(width_nm),
            Self::Text(text) => {
                TEXT_HEIGHT.contains(&text.height_nm.get())
                    && text.line_spacing.is_finite()
                    && LINE_SPACING.contains(&text.line_spacing)
            }
        }
    }
    /// Approximate extent; text uses `m`.
    pub fn bounds(&self, m: TextMetric) -> Bounds {
        match self {
            Self::Shape {
                shape, width_nm, ..
            } => shape.to_mm().bounds(width_nm.to_mm_f64()),
            Self::Text(text) => text.bounds(m),
        }
    }
}

/// Blocking findings of one graphic shared by every kind that draws.
pub(super) fn graphic_findings(
    definition: DefinitionId,
    graphic: &Graphic,
    out: &mut Vec<Finding>,
) {
    item_findings(definition, graphic.id, &graphic.item, out);
}

/// Blocking findings of one drawn item with ID `id`, for symbols and
/// footprints alike.
pub(super) fn item_findings(
    definition: DefinitionId,
    id: GraphicId,
    item: &Item,
    out: &mut Vec<Finding>,
) {
    let this = vec![object(definition, id.0)];
    match item {
        Item::Shape {
            shape,
            width_nm,
            fill,
        } => {
            let shape = &shape.to_mm();
            if degenerate(shape) {
                out.push(issue(
                    FindingCode::GraphicDegenerate,
                    "A graphic has no length or area, too few points or a radius below 0.01 mm."
                        .into(),
                    this.clone(),
                ));
            }
            if !shape.corners_fit() {
                out.push(issue(
                    FindingCode::GraphicRadiusTooLarge,
                    "A graphic rounds a corner more than its edges allow, or rounds an open end."
                        .into(),
                    this.clone(),
                ));
            }
            if let Shape::Polygon { points, .. } = shape
                && polygon_self_intersects(points)
            {
                out.push(issue(
                    FindingCode::GraphicPolygonSelfIntersecting,
                    "A polygon crosses itself.".into(),
                    this.clone(),
                ));
            }
            if *width_nm <= Nm::ZERO && *fill == Fill::None {
                out.push(issue(
                    FindingCode::GraphicInvisible,
                    "A graphic has no stroke and no fill.".into(),
                    this.clone(),
                ));
            }
            if *fill != Fill::None && !shape.is_closed() {
                out.push(issue(
                    FindingCode::GraphicFillOpen,
                    "An open graphic cannot be filled.".into(),
                    this,
                ));
            }
        }
        Item::Text(text) => {
            if let TextContent::Literal(s) = &text.content
                && !printable_text(s)
            {
                let too_long = s.len() > MAX_LABEL || s.split('\n').count() > MAX_TEXT_LINES;
                out.push(if too_long {
                    issue(
                        FindingCode::TextTooLong,
                        format!(
                            "A text is longer than {MAX_LABEL} bytes or {MAX_TEXT_LINES} lines."
                        ),
                        this,
                    )
                } else {
                    issue(
                        FindingCode::TextEmpty,
                        "A text needs printable content.".into(),
                        this,
                    )
                });
            }
        }
    }
}

fn degenerate(shape: &Shape) -> bool {
    const EPS: f64 = 1e-9;
    match shape {
        Shape::Line { a, b } => crate::geometry::distance(*a, *b) <= EPS,
        Shape::Polyline { points, .. } => {
            points.len() < 2
                || points
                    .windows(2)
                    .all(|w| crate::geometry::distance(w[0], w[1]) <= EPS)
        }
        Shape::Rect { a, b, .. } => (a[0] - b[0]).abs() <= EPS || (a[1] - b[1]).abs() <= EPS,
        Shape::Circle { radius, .. } => *radius < MIN_RADIUS_MM,
        Shape::Arc {
            radius, sweep_deg, ..
        } => *radius < MIN_RADIUS_MM || sweep_deg.abs() <= EPS,
        Shape::Polygon { points, .. } => {
            points.len() < 3 || crate::geometry::signed_area2(points).abs() <= EPS
        }
    }
}

impl Pin {
    /// A pin with visible name and number and no decorations.
    pub fn new(
        terminal: TerminalId,
        position: PointNm,
        direction: PinDirection,
        length_nm: Nm,
    ) -> Self {
        Self {
            terminal,
            position,
            direction,
            length_nm,
            decorations: Decorations::default(),
            name: PinText::default(),
            number: PinText::default(),
            added_by_import: false,
        }
    }

    /// The connection end in millimetres, for computing.
    pub fn position_mm(&self) -> Point {
        self.position.to_mm_f64()
    }

    /// The length in millimetres, for computing.
    pub fn length_mm(&self) -> f64 {
        self.length_nm.to_mm_f64()
    }

    /// Where the pin meets the body.
    pub fn body_end(&self) -> Point {
        let d = self.direction.vector();
        let p = self.position_mm();
        let length = self.length_mm();
        [p[0] + d[0] * length, p[1] + d[1] * length]
    }

    /// Change the length keeping the end that meets the body: the
    /// connection end moves out (or in) along the pin, so a longer pin
    /// grows away from the body, never across it.
    pub fn set_length_keeping_body(&mut self, length: Nm) -> Result<()> {
        let delta = length.checked_sub(self.length_nm)?;
        let zero = Nm::new(0)?;
        let (x, y) = match self.direction {
            PinDirection::Right => (zero.checked_sub(delta)?, zero),
            PinDirection::Left => (delta, zero),
            PinDirection::Up => (zero, zero.checked_sub(delta)?),
            PinDirection::Down => (zero, delta),
        };
        self.position = PointNm {
            x_nm: self.position.x_nm.checked_add(x)?,
            y_nm: self.position.y_nm.checked_add(y)?,
        };
        self.length_nm = length;
        Ok(())
    }

    /// Diameter of the inversion bubble and size of the clock wedge.
    pub fn decoration_size() -> f64 {
        0.4 * SYMBOL_MODULE_MM
    }

    /// The drawn stub: from the connection end to the body, stopping short
    /// of an inversion bubble.
    pub fn line(&self) -> [Point; 2] {
        self.line_with(false)
    }

    /// Like [`Self::line`], also shortening the stub when an auto-derived
    /// inversion bubble (`extra_inverted`) sits at the body edge.
    pub fn line_with(&self, extra_inverted: bool) -> [Point; 2] {
        let d = self.direction.vector();
        let cut = if self.decorations.inverted || extra_inverted {
            Self::decoration_size().min(self.length_mm())
        } else {
            0.0
        };
        let body = self.body_end();
        [
            self.position_mm(),
            [body[0] - d[0] * cut, body[1] - d[1] * cut],
        ]
    }

    /// The decorations every view draws the same way: the bubble replaces
    /// the body end of the stub; the clock wedge sits inside the body edge.
    pub fn decoration_shapes(&self) -> Vec<Shape> {
        self.decoration_shapes_with(&PinFunctionDecor::default())
    }

    /// Authored pin decorations combined with auto-derived IEEE/IEC pin glyphs
    /// from the terminal's active function (`decor`). Never duplicates an
    /// authored inversion bubble or clock chevron.
    pub fn decoration_shapes_with(&self, decor: &PinFunctionDecor) -> Vec<Shape> {
        let size = Self::decoration_size();
        let d = self.direction.vector();
        let n = [-d[1], d[0]];
        let body = self.body_end();
        let mut out = Vec::new();
        let inverted = self.decorations.inverted || decor.inverted;
        let clock = self.decorations.clock || decor.clock;
        let bubble_r = if inverted {
            let r = size.min(self.length_mm()) / 2.0;
            if r >= MIN_RADIUS_MM {
                out.push(Shape::Circle {
                    center: [body[0] - d[0] * r, body[1] - d[1] * r],
                    radius: r,
                });
                r
            } else {
                0.0
            }
        } else {
            0.0
        };
        if clock {
            let h = size / 2.0;
            out.push(Shape::polyline(vec![
                [body[0] + n[0] * h, body[1] + n[1] * h],
                [body[0] + d[0] * size, body[1] + d[1] * size],
                [body[0] - n[0] * h, body[1] - n[1] * h],
            ]));
        }
        if let Some(drive) = decor.drive {
            // Position the IEEE/IEC drive glyph cleanly beside the pin stub on
            // the side opposite the pin number (`-up`), clear of the body edge
            // and any inversion bubble.
            let up = if d[0].abs() >= d[1].abs() {
                [0.0, 1.0]
            } else {
                [-1.0, 0.0]
            };
            let r = 0.28 * size;
            let bar_gap = 0.12 * size;
            let bubble_d = 2.0 * bubble_r;
            let len = self.length_mm();
            let base_perp = match drive {
                PinDriveGlyph::OpenSource => r + bar_gap + 0.16 * size,
                PinDriveGlyph::OpenDrain | PinDriveGlyph::TriState => r + 0.16 * size,
            };
            let (along, perp) = if bubble_r > 0.0 {
                if len >= bubble_d + 2.0 * r + 0.3 {
                    (bubble_d + r + 0.18 * size, base_perp)
                } else {
                    (r + 0.24 * size, bubble_r + base_perp)
                }
            } else {
                (r + 0.24 * size, base_perp)
            };
            let c = [
                body[0] - d[0] * along - up[0] * perp,
                body[1] - d[1] * along - up[1] * perp,
            ];
            let pt =
                |da: f64, du: f64| [c[0] + d[0] * da + up[0] * du, c[1] + d[1] * da + up[1] * du];
            match drive {
                PinDriveGlyph::OpenDrain => {
                    // IEEE Std 91 diamond ◇ with lower bar _.
                    out.push(Shape::polygon(vec![
                        pt(0.0, r),
                        pt(r, 0.0),
                        pt(0.0, -r),
                        pt(-r, 0.0),
                    ]));
                    out.push(Shape::Line {
                        a: pt(-r, -(r + bar_gap)),
                        b: pt(r, -(r + bar_gap)),
                    });
                }
                PinDriveGlyph::OpenSource => {
                    // IEEE Std 91 diamond ◇ with upper bar ¯.
                    out.push(Shape::polygon(vec![
                        pt(0.0, r),
                        pt(r, 0.0),
                        pt(0.0, -r),
                        pt(-r, 0.0),
                    ]));
                    out.push(Shape::Line {
                        a: pt(-r, r + bar_gap),
                        b: pt(r, r + bar_gap),
                    });
                }
                PinDriveGlyph::TriState => {
                    // IEEE Std 91 inverted triangle ▽.
                    out.push(Shape::polygon(vec![pt(-r, r), pt(r, r), pt(0.0, -r)]));
                }
            }
        }
        out
    }

    pub(super) fn finite(&self) -> bool {
        (Nm::ZERO..=MAX_PIN_LENGTH).contains(&self.length_nm)
            && [self.name.offset_nm, self.number.offset_nm]
                .iter()
                .all(|o| o.abs() <= MAX_PIN_TEXT_OFFSET)
    }

    /// Where a pin name sits: just inside the body, reading along the pin.
    pub fn name_anchor(&self) -> (Point, f64, Justify) {
        let d = self.direction.vector();
        let body = self.body_end();
        let offset = self.name.offset_nm.to_mm_f64();
        let at = [body[0] + d[0] * offset, body[1] + d[1] * offset];
        let (rotation, h) = match self.direction {
            PinDirection::Right => (0.0, HAlign::Left),
            PinDirection::Left => (0.0, HAlign::Right),
            PinDirection::Up => (90.0, HAlign::Left),
            PinDirection::Down => (90.0, HAlign::Right),
        };
        (
            at,
            rotation,
            Justify {
                h,
                v: VAlign::Middle,
            },
        )
    }

    /// Where a pin number `width` long sits: centred along the stub, on its
    /// upper (or, for vertical pins, left) side. One longer than the stub
    /// (stacked pads, "A4B9,B4A9") starts at the body and runs on past the
    /// pin's end, clear of the name inside the body.
    pub fn number_anchor(&self, width: f64) -> (Point, f64, Justify) {
        let body = self.body_end();
        let o = self.number.offset_nm.to_mm_f64();
        if width > self.length_mm() {
            let (at, rotation) = if self.direction.is_horizontal() {
                ([body[0], body[1] + o], 0.0)
            } else {
                ([body[0] - o, body[1]], 90.0)
            };
            let h = match self.direction {
                PinDirection::Right | PinDirection::Up => HAlign::Right,
                PinDirection::Left | PinDirection::Down => HAlign::Left,
            };
            return (
                at,
                rotation,
                Justify {
                    h,
                    v: VAlign::Bottom,
                },
            );
        }
        let position = self.position_mm();
        let mid = [(position[0] + body[0]) / 2.0, (position[1] + body[1]) / 2.0];
        let (at, rotation) = if self.direction.is_horizontal() {
            ([mid[0], mid[1] + o], 0.0)
        } else {
            ([mid[0] - o, mid[1]], 90.0)
        };
        (
            at,
            rotation,
            Justify {
                h: HAlign::Center,
                v: VAlign::Bottom,
            },
        )
    }
}

/// A pin for `terminal` at `position` pointing into `body`: its direction
/// comes from the side of the body it sits on, its length is the distance
/// to the body edge, or one module when that distance is 0. Computed in
/// millimetres and stored rounded to nanometres.
pub fn pin_toward(terminal: TerminalId, position: Point, body: Bounds) -> Result<Pin> {
    let outside = [
        (body.min[0] - position[0], PinDirection::Right),
        (position[0] - body.max[0], PinDirection::Left),
        (body.min[1] - position[1], PinDirection::Up),
        (position[1] - body.max[1], PinDirection::Down),
    ];
    let (gap, direction) =
        outside
            .iter()
            .copied()
            .fold((f64::NEG_INFINITY, PinDirection::Right), |best, side| {
                if side.0 > best.0 { side } else { best }
            });
    let length = if gap > GRID_TOLERANCE_MM {
        gap.min(MAX_PIN_LENGTH_MM)
    } else {
        SYMBOL_MODULE_MM
    };
    Ok(Pin::new(
        terminal,
        PointNm::from_mm_f64_rounded(position)?,
        direction,
        Nm::from_mm_f64_rounded(length)?,
    ))
}

/// A rectangle body graphic with the default symbol stroke and body fill,
/// its corners rounded to nanometres.
pub fn body_rect(id: GraphicId, body: Bounds) -> Result<Graphic> {
    Ok(Graphic {
        id,
        item: Item::Shape {
            shape: ShapeNm::rect(
                PointNm::from_mm_f64_rounded(body.min)?,
                PointNm::from_mm_f64_rounded(body.max)?,
            ),
            width_nm: SYMBOL_STROKE,
            fill: Fill::Body,
        },
    })
}

/// A visible text graphic at the default symbol text height, its anchor
/// rounded to nanometres.
pub fn text(id: GraphicId, content: TextContent, at: Point, justify: Justify) -> Result<Graphic> {
    Ok(Graphic {
        id,
        item: Item::Text(Text {
            content,
            at: PointNm::from_mm_f64_rounded(at)?,
            height_nm: SYMBOL_TEXT_HEIGHT,
            rotation: Rotation::R0,
            justify,
            visible: true,
            line_spacing: TEXT_LINE_SPACING,
        }),
    })
}

/// What a point on a symbol unit hits. Pin name and number text belong to
/// their pin and are not separately selectable.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum SymbolHit {
    Pin(TerminalId),
    Graphic(GraphicId),
    /// A shown field value a placed unit stacks below its drawing; it has
    /// no graphic of its own and stands for the unit as a whole.
    Field,
}

/// [`lint_with`] under the default design-rule profile.
pub fn lint(draft: &Draft, library: &Library, grid: &Grid) -> Vec<Finding> {
    lint_with(draft, library, grid, &crate::rules::ProjectRules::default())
}

/// Advisory findings for one draft: symbols against the authoring grid,
/// footprints for courtyard, pin-1 polarity, mask webs and silkscreen
/// against `rules` (the project's design rules). They never block
/// publishing and never touch stored files.
pub fn lint_with(
    draft: &Draft,
    library: &Library,
    grid: &Grid,
    rules: &crate::rules::ProjectRules,
) -> Vec<Finding> {
    let mut out = Vec::new();
    let this = ObjectRef::Definition { id: draft.id };
    if let Definition::Footprint(footprint) = &draft.definition {
        out.extend(footprint.lint_with(draft.id, rules));
    }
    if let Definition::Symbol(symbol) = &draft.definition {
        let ratio = SHEET_GRID_MM / grid.symbol_mm();
        if (ratio - ratio.round()).abs() > 1e-6 {
            out.push(Finding::new(
                FindingCode::SymbolGridSheet,
                format!(
                    "The {} mm symbol grid does not divide the {SHEET_GRID_MM} mm sheet grid, so pins land off the sheet grid.",
                    grid.symbol_mm()
                ),
                vec![this],
            ));
        }
        for unit in &symbol.units {
            for pin in &unit.pins {
                if !on_grid(pin.position_mm(), grid.symbol_mm()) {
                    let name = library
                        .latest_components()
                        .into_iter()
                        .find(|c| c.id == symbol.component)
                        .and_then(|c| c.definition.terminal(pin.terminal))
                        .map_or_else(|| pin.terminal.to_string(), |t| format!("‘{}’", t.name));
                    out.push(Finding::new(
                        FindingCode::SymbolPinOffGrid,
                        format!(
                            "The pin of terminal {name} in unit ‘{}’ is off the {} mm grid.",
                            unit.label,
                            grid.symbol_mm()
                        ),
                        vec![
                            object(draft.id, unit.id.0),
                            ObjectRef::LibraryObject {
                                definition: symbol.component,
                                local: pin.terminal.0,
                            },
                        ],
                    ));
                }
            }
            let has_designator = unit
                .graphics
                .iter()
                .any(|g| matches!(&g.item, Item::Text(t) if t.content == TextContent::Designator));
            if !has_designator {
                out.push(Finding::new(
                    FindingCode::SymbolFieldMissing,
                    format!("Unit ‘{}’ shows no designator text.", unit.label),
                    vec![object(draft.id, unit.id.0)],
                ));
            }
        }
    }
    out
}

/// Resolved text placed on the sheet or the board.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct PlacedText {
    /// The text graphic drawn; `None` for pin names and numbers and for
    /// stacked field values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graphic: Option<GraphicId>,
    pub text: String,
    pub at: Point,
    pub height: f64,
    pub rotation_deg: f64,
    pub justify: Justify,
    /// Drawn reflected (a board side mirror). Schematic text is always
    /// readable: under a mirrored occurrence its box is reflected through
    /// its vertical justification instead, so this stays `false`.
    pub mirrored: bool,
    /// Distance between lines in cap heights; `text` breaks at `\n`.
    pub line_spacing: f64,
}

impl PlacedText {
    /// The approximate box of the resolved text under the core metric.
    pub fn bounds(&self, m: TextMetric) -> Bounds {
        m.bounds(
            self.at,
            self.height,
            self.rotation_deg,
            self.justify,
            TextSize::of(&self.text, self.line_spacing),
        )
    }

    /// The lines to draw, laid out after the upright rule: each reads left
    /// to right or bottom to top and sits where the core metric puts it.
    pub fn lines(&self) -> (f64, Vec<TextLine<'_>>) {
        let (rotation_deg, justify) = upright(self.rotation_deg, self.justify);
        (
            rotation_deg,
            text_lines(
                &self.text,
                self.at,
                self.height,
                rotation_deg,
                justify,
                self.line_spacing,
            ),
        )
    }

    /// The upright horizontal justification every line uses.
    pub fn line_justify(&self) -> Justify {
        let (_, justify) = upright(self.rotation_deg, self.justify);
        Justify {
            h: justify.h,
            v: VAlign::Middle,
        }
    }
}

/// IEEE/IEC pin-edge drive glyph derived from a terminal's active function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinDriveGlyph {
    OpenDrain,
    OpenSource,
    TriState,
}

/// Auto-derived pin presentation metadata (dynamic active-function label and
/// IEEE/IEC pin-edge glyphs) computed from a component's terminal declaration
/// and an optional placed instance's resolved active function.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PinFunctionDecor {
    /// Dynamic active-function label appended as `"{terminal} · {label}"` on
    /// placed multi-function instances when distinct and non-redundant.
    pub active_label: Option<String>,
    /// Auto-derived active-low inversion bubble (`○`) at the body edge.
    pub inverted: bool,
    /// Auto-derived clock input chevron (`▷`) inside the body edge.
    pub clock: bool,
    /// Auto-derived IEEE/IEC drive glyph on the pin stub.
    pub drive: Option<PinDriveGlyph>,
}

fn is_redundant_default_gpio(terminal_name: &str, func_label: &str) -> bool {
    let f = func_label.trim().to_ascii_lowercase();
    let t = terminal_name.trim().to_ascii_lowercase();
    if f == t {
        return true;
    }
    if f == "gpio" {
        return t.starts_with("io")
            || t.starts_with("gpio")
            || (t.starts_with('p')
                && t.chars()
                    .nth(1)
                    .is_some_and(|c| c.is_ascii_alphabetic() || c.is_ascii_digit()));
    }
    if let Some(f_num) = f.strip_prefix("gpio").map(|s| s.trim_start_matches('_'))
        && !f_num.is_empty()
        && f_num.chars().all(|c| c.is_ascii_digit())
    {
        let t_num = t
            .strip_prefix("gpio")
            .or_else(|| t.strip_prefix("io"))
            .map(|s| s.trim_start_matches('_'));
        if t_num == Some(f_num) {
            return true;
        }
    }
    false
}

fn is_clock_role(component: &ComponentDefinition, func: &Function) -> bool {
    if func.direction != Direction::Input {
        return false;
    }
    let Some(rr) = func.resource_role else {
        return false;
    };
    let Some(resource) = component.resources.iter().find(|r| r.id == rr.resource) else {
        return false;
    };
    let Some(role) = resource.role(rr.role) else {
        return false;
    };
    let matches_clock = |s: &str| {
        let lower = s.trim().to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "clk"
                | "sck"
                | "sclk"
                | "clock"
                | "bclk"
                | "mclk"
                | "lrclk"
                | "swclk"
                | "tck"
                | "xclk"
                | "pclk"
                | "clkin"
        ) || lower.ends_with("_clk")
            || lower.ends_with("_sck")
            || lower.ends_with("_sclk")
            || lower.ends_with("_clock")
    };
    matches_clock(&role.label) || role.interface_role.as_deref().is_some_and(matches_clock)
}

/// Derive dynamic active-function pin label and IEEE/IEC pin decorations for
/// `terminal` on `component`.
///
/// Pass `active_function: Some(id)` for a placed schematic instance (with
/// `explicit_selection` indicating whether the instance explicitly selected
/// that function); pass `None` for definition/library previews so library
/// previews show static glyphs without appending instance mux suffixes.
pub fn pin_function_decor(
    component: &ComponentDefinition,
    terminal: &Terminal,
    active_function: Option<FunctionId>,
    explicit_selection: bool,
) -> PinFunctionDecor {
    let tf = terminal.functions();
    let func: Option<&Function> = tf.and_then(|tf| {
        if let Some(fid) = active_function {
            tf.function(fid)
        } else if tf.functions.len() == 1 {
            tf.functions.first()
        } else {
            tf.design_default.and_then(|fid| tf.function(fid))
        }
    });
    let active_label = tf
        .filter(|tf| active_function.is_some() && tf.functions.len() > 1)
        .and_then(|tf| {
            let f = func?;
            let label = f.label.trim();
            if label.is_empty() {
                return None;
            }
            let term_trimmed = terminal.name.trim();
            if label.eq_ignore_ascii_case(term_trimmed)
                || rich_text::plain_rich_text(label)
                    .eq_ignore_ascii_case(&rich_text::plain_rich_text(term_trimmed))
            {
                return None;
            }
            if !explicit_selection
                && tf.design_default == Some(f.id)
                && is_redundant_default_gpio(term_trimmed, label)
            {
                return None;
            }
            Some(label.to_owned())
        });
    let effective_name = active_label.as_deref().unwrap_or(&terminal.name);
    let is_active_low_oe = component.terminals.iter().any(|other| {
        other.functions().is_some_and(|otf| {
            otf.functions.iter().any(|f| {
                f.output_enable.is_some_and(|oe| {
                    oe.control == terminal.id && oe.polarity == EnablePolarity::ActiveLow
                })
            })
        })
    });
    let inverted = rich_text::is_full_overline(effective_name) || is_active_low_oe;
    let clock = func.is_some_and(|f| is_clock_role(component, f));
    let drive = func.and_then(|f| match f.drive {
        Drive::OpenDrain => Some(PinDriveGlyph::OpenDrain),
        Drive::OpenSource => Some(PinDriveGlyph::OpenSource),
        Drive::TriState => Some(PinDriveGlyph::TriState),
        Drive::None | Drive::PushPull | Drive::Unspecified => None,
    });
    PinFunctionDecor {
        active_label,
        inverted,
        clock,
        drive,
    }
}
