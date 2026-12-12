//! The neutral board model the rasteriser reads. Sparksmith builds it from a
//! `Project` (`crate::adapter`); no file reader exists in this crate.
//!
//! Units: integer nanometres ([`Nm`]) in a y-down frame (the model frame the
//! routing prior was trained in; the adapter flips Sparksmith's y-up frame). Copper layers are addressed by **slot**:
//! `0 = top`, `1 = inner 1`, `2 = inner 2`, `3 = bottom`, so a 2-layer board
//! uses slots 0 and 3. Every geometric item is resolved to absolute board
//! coordinates and to one of three primitive [`Shape`]s; arcs are chorded.

/// Integer nanometres.
pub type Nm = i32;

/// Number of copper slots in the model (boards with more copper are rejected).
pub const MAX_LAYERS: usize = 4;

/// Bit `i` set = copper slot `i`.
pub type LayerMask = u8;

/// All four slots.
pub const ALL_LAYERS: LayerMask = 0b1111;

/// A point in nanometres, y down.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Pt {
    pub x: Nm,
    pub y: Nm,
}

impl Pt {
    pub const fn new(x: Nm, y: Nm) -> Self {
        Pt { x, y }
    }
}

/// A closed ring of vertices (the closing edge is implicit).
pub type Ring = Vec<Pt>;

/// One filled primitive.
#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    /// Disc.
    Circle { c: Pt, r: Nm },
    /// Segment with round caps (a track, an oval pad, a slot); `r` is half the width.
    Capsule { a: Pt, b: Pt, r: Nm },
    /// Even-odd filled set of rings (holes are rings inside rings).
    Polygon { rings: Vec<Ring> },
}

impl Shape {
    /// Axis-aligned bounds `(min, max)`, or `None` for an empty polygon.
    pub fn bbox(&self) -> Option<(Pt, Pt)> {
        match self {
            Shape::Circle { c, r } => Some((
                Pt::new(c.x.saturating_sub(*r), c.y.saturating_sub(*r)),
                Pt::new(c.x.saturating_add(*r), c.y.saturating_add(*r)),
            )),
            Shape::Capsule { a, b, r } => Some((
                Pt::new(
                    a.x.min(b.x).saturating_sub(*r),
                    a.y.min(b.y).saturating_sub(*r),
                ),
                Pt::new(
                    a.x.max(b.x).saturating_add(*r),
                    a.y.max(b.y).saturating_add(*r),
                ),
            )),
            Shape::Polygon { rings } => bbox_of(rings.iter().flatten().copied()),
        }
    }

    /// Number of vertices this shape stores (for size limits).
    pub fn vertex_count(&self) -> usize {
        match self {
            Shape::Circle { .. } => 1,
            Shape::Capsule { .. } => 2,
            Shape::Polygon { rings } => rings.iter().map(Vec::len).sum(),
        }
    }
}

/// Bounds of a point set.
pub fn bbox_of(points: impl Iterator<Item = Pt>) -> Option<(Pt, Pt)> {
    let mut out: Option<(Pt, Pt)> = None;
    for p in points {
        out = Some(match out {
            None => (p, p),
            Some((lo, hi)) => (
                Pt::new(lo.x.min(p.x), lo.y.min(p.y)),
                Pt::new(hi.x.max(p.x), hi.y.max(p.y)),
            ),
        });
    }
    out
}

/// A net. Index 0 of [`Board::nets`] is always the "no net" entry.
#[derive(Clone, Debug, PartialEq)]
pub struct Net {
    pub name: String,
    /// Index into [`Board::classes`].
    pub class: Option<u16>,
}

/// A net class with the rules this project uses.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct NetClass {
    pub name: String,
    pub clearance: Option<Nm>,
    pub track_width: Option<Nm>,
    /// Differential-pair track width.
    pub diff_pair_width: Option<Nm>,
    /// Differential-pair gap (edge to edge).
    pub diff_pair_gap: Option<Nm>,
}

/// Electrical type of the schematic pin behind a pad, as the project states it
/// (the library terminal's direction). `Unknown` = the project says nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PinType {
    #[default]
    Unknown = 0,
    PowerIn = 1,
    PowerOut = 2,
    Output = 3,
    Input = 4,
    Bidirectional = 5,
    Passive = 6,
    TriState = 7,
    OpenCollector = 8,
    OpenEmitter = 9,
    NoConnect = 10,
    Unspecified = 11,
    Free = 12,
}

impl PinType {
    pub const ALL: [PinType; 13] = [
        PinType::Unknown,
        PinType::PowerIn,
        PinType::PowerOut,
        PinType::Output,
        PinType::Input,
        PinType::Bidirectional,
        PinType::Passive,
        PinType::TriState,
        PinType::OpenCollector,
        PinType::OpenEmitter,
        PinType::NoConnect,
        PinType::Unspecified,
        PinType::Free,
    ];
}

/// Where the board's design rules (net classes, widths, clearances) came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RulesSource {
    /// None known: consumers use fixed defaults.
    #[default]
    None,
    /// The Sparksmith project's design rules (net classes).
    Project,
}

/// A placed component.
#[derive(Clone, Debug, PartialEq)]
pub struct Footprint {
    pub reference: String,
    pub at: Pt,
    /// Degrees, counter-clockwise as displayed.
    pub rotation: f32,
    pub bottom: bool,
    /// Courtyard area (absolute coordinates); empty when the source has none.
    pub courtyard: Vec<Shape>,
}

/// Index value meaning "no footprint".
pub const NO_FOOTPRINT: u32 = u32::MAX;

/// A pad (or a bare hole: `layers == 0`).
#[derive(Clone, Debug, PartialEq)]
pub struct Pad {
    pub footprint: u32,
    pub name: String,
    pub net: u32,
    pub at: Pt,
    pub layers: LayerMask,
    /// Copper area, the same on every layer in `layers`.
    pub shapes: Vec<Shape>,
    /// Hole: a circle or a capsule (slot).
    pub drill: Option<Shape>,
    /// Electrical type of the pin behind the pad.
    pub pin_type: PinType,
    /// Schematic pin name; empty if unknown.
    pub pin_function: String,
}

/// A straight track piece (arcs arrive chorded, flagged by `arc`).
#[derive(Clone, Debug, PartialEq)]
pub struct Track {
    pub net: u32,
    pub layer: u8,
    pub a: Pt,
    pub b: Pt,
    pub width: Nm,
    pub arc: bool,
}

impl Track {
    /// Length in millimetres.
    pub fn length_mm(&self) -> f64 {
        let dx = f64::from(self.b.x) - f64::from(self.a.x);
        let dy = f64::from(self.b.y) - f64::from(self.a.y);
        dx.hypot(dy) * 1e-6
    }
}

/// A via.
#[derive(Clone, Debug, PartialEq)]
pub struct Via {
    pub net: u32,
    pub at: Pt,
    pub diameter: Nm,
    pub drill: Nm,
    pub layers: LayerMask,
}

/// A copper zone (pour) on one layer.
#[derive(Clone, Debug, PartialEq)]
pub struct Zone {
    pub net: u32,
    pub layer: u8,
    /// The zone boundary as drawn.
    pub outline: Shape,
    /// The computed fill, when known (the adapter never sets it: planes use the drawn outline).
    pub fill: Option<Shape>,
}

/// A rule area / restrict region.
#[derive(Clone, Debug, PartialEq)]
pub struct Keepout {
    pub layers: LayerMask,
    pub no_tracks: bool,
    pub no_vias: bool,
    pub no_pour: bool,
    pub area: Vec<Shape>,
}

/// One board.
#[derive(Clone, Debug, PartialEq)]
pub struct Board {
    /// Which copper slots exist.
    pub layer_present: LayerMask,
    /// Source layer name per slot (empty if absent).
    pub layer_names: [String; MAX_LAYERS],
    pub outline: Vec<Ring>,
    pub nets: Vec<Net>,
    pub classes: Vec<NetClass>,
    /// Board-wide default clearance.
    pub default_clearance: Option<Nm>,
    /// Class of nets without an explicit one.
    pub default_class: Option<u16>,
    /// Board-wide default track width, when the class has none.
    pub default_track_width: Option<Nm>,
    /// Where the rules came from.
    pub rules_source: RulesSource,
    /// Copper slots the stackup marks as planes.
    pub layer_power: LayerMask,
    pub footprints: Vec<Footprint>,
    pub pads: Vec<Pad>,
    pub tracks: Vec<Track>,
    pub vias: Vec<Via>,
    pub zones: Vec<Zone>,
    pub keepouts: Vec<Keepout>,
    /// Explicit differential pairs `(positive, negative)` net indices; when
    /// non-empty they replace the name heuristic in [`crate::board::semantics`].
    pub diff_pairs: Vec<(u32, u32)>,
}

impl Board {
    /// An empty board.
    pub fn empty() -> Self {
        Board {
            layer_present: 0,
            layer_names: Default::default(),
            outline: Vec::new(),
            nets: vec![Net {
                name: String::new(),
                class: None,
            }],
            classes: Vec::new(),
            default_clearance: None,
            default_class: None,
            default_track_width: None,
            rules_source: RulesSource::None,
            layer_power: 0,
            footprints: Vec::new(),
            pads: Vec::new(),
            tracks: Vec::new(),
            vias: Vec::new(),
            zones: Vec::new(),
            keepouts: Vec::new(),
            diff_pairs: Vec::new(),
        }
    }

    /// Number of copper layers present.
    pub fn copper_layers(&self) -> u32 {
        self.layer_present.count_ones()
    }

    /// Bounds of the outline rings.
    pub fn outline_bbox(&self) -> Option<(Pt, Pt)> {
        bbox_of(self.outline.iter().flatten().copied())
    }
}
