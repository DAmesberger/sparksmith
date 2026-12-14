//! Copper fill (zone) and keepout data. Computation, caching and checks
//! live in `layout::fill`; this is the saved definition and the saved
//! (derivable) computed copper.
use super::CopperLayer;
use crate::diagnostics::ObjectRef;
use crate::ids::Id;
use crate::library::Outline;
use crate::rules::{PadConnection, ThermalRelief};
use crate::units::{Angle, Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Hatched instead of solid copper.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Hatch {
    /// Copper line width, nm.
    pub width_nm: Nm,
    /// Opening between lines, nm.
    pub gap_nm: Nm,
    /// Hatch direction, millidegrees counter-clockwise.
    pub angle_mdeg: Angle,
}

impl Hatch {
    pub fn width_mm(&self) -> f64 {
        self.width_nm.to_mm_f64()
    }

    pub fn gap_mm(&self) -> f64 {
        self.gap_nm.to_mm_f64()
    }

    pub fn angle_deg(&self) -> f64 {
        self.angle_mdeg.to_degrees_f64()
    }
}

/// Which copper islands a fill removes.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "remove", content = "area_um2")]
pub enum IslandRemoval {
    /// Keep every island.
    Never,
    /// Remove islands that join no pad, via or track of the fill's net,
    /// themselves or through its other fills on the layer.
    #[default]
    Unconnected,
    /// Remove unconnected islands and connected ones below this area (in µm²;
    /// 1 mm² = 1_000_000 µm²).
    BelowArea(u64),
}

/// Pad connection style per pad class; `None` uses the net class, then
/// the effective fill rule.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PadConnections {
    #[serde(default)]
    pub smd: Option<PadConnection>,
    #[serde(default)]
    pub through_hole: Option<PadConnection>,
    #[serde(default)]
    pub via: Option<PadConnection>,
}

/// How copper fills join one placed part's pads, over each fill's own
/// settings: a part's (footprint-wide) override applies to its pads, and a
/// pad's own override wins over the part's, field by field. Every field is
/// optional; unset follows the next level (pad, part, fill, net class,
/// rule). Set with `fill.set_pad_override`.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PadFillOverride {
    /// Solid, thermal spokes or not joined.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<PadConnection>,
    /// Thermal spoke width, nm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spoke_width_nm: Option<Nm>,
    /// First spoke's angle in the pad frame, millidegrees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spoke_angle_mdeg: Option<Angle>,
    /// Thermal relief gap between the pad and the fill, nm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thermal_gap_nm: Option<Nm>,
    /// Gap from fill copper to the pad where the fill does not join it, in
    /// place of the fill's own clearance; the clearance rules still set
    /// the floor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clearance_nm: Option<Nm>,
}

impl PadFillOverride {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// `self`'s fields over `under`'s.
    pub fn over(self, under: Self) -> Self {
        Self {
            connection: self.connection.or(under.connection),
            spoke_width_nm: self.spoke_width_nm.or(under.spoke_width_nm),
            spoke_angle_mdeg: self.spoke_angle_mdeg.or(under.spoke_angle_mdeg),
            thermal_gap_nm: self.thermal_gap_nm.or(under.thermal_gap_nm),
            clearance_nm: self.clearance_nm.or(under.clearance_nm),
        }
    }

    /// Lengths within 0–[`crate::rules::MAX_RULE_NM`] (a spoke wider than 0).
    pub fn valid(&self) -> bool {
        let ok = |v: Option<Nm>| v.is_none_or(|v| v >= Nm::ZERO && v <= crate::rules::MAX_RULE_NM);
        ok(self.spoke_width_nm)
            && self.spoke_width_nm.is_none_or(|w| w > Nm::ZERO)
            && ok(self.thermal_gap_nm)
            && ok(self.clearance_nm)
    }

    /// The clearance, mm.
    pub fn clearance_mm(&self) -> Option<f64> {
        self.clearance_nm.map(Nm::to_mm_f64)
    }

    /// The thermal relief `base` with this override's spoke and gap.
    pub fn thermal(&self, base: ThermalRelief) -> ThermalRelief {
        ThermalRelief {
            spoke_width_nm: self.spoke_width_nm.unwrap_or(base.spoke_width_nm),
            spoke_count: base.spoke_count,
            gap_nm: self.thermal_gap_nm.unwrap_or(base.gap_nm),
            angle_mdeg: self.spoke_angle_mdeg.unwrap_or(base.angle_mdeg),
        }
    }

    /// How far it reaches from a pad: its clearance, or its relief gap and
    /// spoke, mm.
    pub fn reach_mm(&self) -> f64 {
        let mm = |v: Option<Nm>| v.map_or(0.0, Nm::to_mm_f64);
        mm(self.clearance_nm).max(mm(self.thermal_gap_nm) + mm(self.spoke_width_nm))
    }
}

/// One pad's [`PadFillOverride`] on a placed part.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PadFillOverrideEntry {
    pub pad: crate::ids::PadId,
    pub settings: PadFillOverride,
}

/// A fill's departures from the effective fill rules.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FillSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clearance_nm: Option<Nm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_min_nm: Option<Nm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thermal: Option<ThermalRelief>,
    #[serde(default)]
    pub connections: PadConnections,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hatch: Option<Hatch>,
    #[serde(default)]
    pub islands: IslandRemoval,
}

/// Where a fill's region comes from. Stored, so whether a fill follows
/// the board is the designer's explicit choice, never inferred from its
/// outline's coordinates.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FillRegion {
    /// Its own drawn outline, at fixed board coordinates.
    #[default]
    Drawn,
    /// The board outline: its `outline` is the solved board outline,
    /// derived again after every operation (`layout::fill::follow_board`),
    /// so the fill follows board parameter and shape edits. The fill
    /// computation still keeps it the fill-to-edge clearance inside the
    /// edge and clears cutouts, slots, holes and keepouts.
    Board,
}

impl FillRegion {
    pub fn is_drawn(&self) -> bool {
        *self == Self::Drawn
    }
}

/// The outline of a fill spec that gives none: empty, which only a
/// board-following fill may have (its outline is derived).
fn no_outline() -> Outline {
    Outline {
        start: PointNm::ORIGIN,
        segments: Vec::new(),
    }
}

/// A fill to add: everything but its identity and computed copper.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FillSpec {
    #[serde(default)]
    pub name: String,
    /// `None`: unconnected copper (no net).
    pub net: Option<Id>,
    pub layer: CopperLayer,
    /// Drawn (the default) or the board outline.
    #[serde(default, skip_serializing_if = "FillRegion::is_drawn")]
    pub region: FillRegion,
    /// The region the fill may occupy, with arcs. A board-following fill
    /// may omit it: the board outline replaces it.
    #[serde(default = "no_outline")]
    pub outline: Outline,
    /// Higher fills claim overlapping area first.
    #[serde(default)]
    pub priority: u32,
    #[serde(default)]
    pub settings: FillSettings,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Fill {
    pub id: Id,
    #[serde(default)]
    pub name: String,
    pub net: Option<Id>,
    pub layer: CopperLayer,
    #[serde(default, skip_serializing_if = "FillRegion::is_drawn")]
    pub region: FillRegion,
    /// The drawn outline, or for [`FillRegion::Board`] the board outline
    /// it was last derived from.
    pub outline: Outline,
    #[serde(default)]
    pub priority: u32,
    #[serde(default)]
    pub settings: FillSettings,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub locked: bool,
    /// The last computed copper. Derivable: refilled when its key no
    /// longer matches the inputs (`layout::fill::inputs_key`). Never
    /// saved: a host refills it after opening, off the UI thread, and
    /// fabrication output waits for it.
    #[serde(skip)]
    #[schemars(skip)]
    pub computed: Option<FilledCopper>,
}

impl Fill {
    pub fn from_spec(id: Id, s: FillSpec) -> Self {
        Self {
            id,
            name: s.name,
            net: s.net,
            layer: s.layer,
            region: s.region,
            outline: s.outline,
            priority: s.priority,
            settings: s.settings,
            locked: false,
            computed: None,
        }
    }
}

/// One connected piece of computed fill copper, flattened at
/// `layout::fill::FILL_CHORD_MM`: an outer boundary (counter-clockwise)
/// and its holes (clockwise), in whole nanometres.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FilledRegion {
    pub outer: Vec<PointNm>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub holes: Vec<Vec<PointNm>>,
}

impl FilledRegion {
    /// Outer boundary in millimetres for computing and rendering.
    pub fn outer_mm(&self) -> Vec<crate::geometry::Point> {
        self.outer.iter().map(|p| p.to_mm_f64()).collect()
    }

    /// Holes in millimetres for computing and rendering.
    pub fn holes_mm(&self) -> Vec<Vec<crate::geometry::Point>> {
        self.holes
            .iter()
            .map(|ring| ring.iter().map(|p| p.to_mm_f64()).collect())
            .collect()
    }
}

/// A fill's computed copper and what it was computed from.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FilledCopper {
    /// Hex hash of every input (`layout::fill::inputs_key`).
    pub key: String,
    /// The copper islands. Which copper they join is not stored: the
    /// copper graph (`layout::connectivity`) joins fresh islands by its one
    /// rule.
    pub regions: Vec<FilledRegion>,
    /// Islands removed by the island rule.
    #[serde(default)]
    pub removed_islands: u32,
    /// Thermal spokes removed because they would end without reaching
    /// copper of the fill's net, per joined pad or via. Derived with the
    /// copper; Issues reports each as a `fill.spokes_removed` finding.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_spokes: Vec<RemovedSpokes>,
}

/// Thermal spokes a fill removed at one pad or via
/// ([`FilledCopper::removed_spokes`]).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RemovedSpokes {
    /// The pad (`ObjectRef::Pad`) or via (`ObjectRef::Via`) the spokes
    /// belonged to.
    pub object: ObjectRef,
    /// How many of its spokes were removed (at least 1).
    pub spokes: u32,
}

/// Which copper layers a keepout applies to.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case", tag = "layers", content = "only")]
pub enum KeepoutLayers {
    #[default]
    All,
    Only(Vec<CopperLayer>),
}

/// What a keepout forbids inside its outline.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct KeepoutRules {
    /// No fill copper.
    pub fills: bool,
    pub tracks: bool,
    pub vias: bool,
    /// No pads (placement keepout).
    pub pads: bool,
}

impl Default for KeepoutRules {
    fn default() -> Self {
        Self {
            fills: true,
            tracks: true,
            vias: true,
            pads: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct KeepoutSpec {
    #[serde(default)]
    pub name: String,
    pub outline: Outline,
    #[serde(default)]
    pub layers: KeepoutLayers,
    #[serde(default)]
    pub forbid: KeepoutRules,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Keepout {
    pub id: Id,
    #[serde(default)]
    pub name: String,
    pub outline: Outline,
    #[serde(default)]
    pub layers: KeepoutLayers,
    #[serde(default)]
    pub forbid: KeepoutRules,
}

impl Keepout {
    pub fn from_spec(id: Id, s: KeepoutSpec) -> Self {
        Self {
            id,
            name: s.name,
            outline: s.outline,
            layers: s.layers,
            forbid: s.forbid,
        }
    }

    pub fn on(&self, layer: CopperLayer) -> bool {
        match &self.layers {
            KeepoutLayers::All => true,
            KeepoutLayers::Only(layers) => layers.contains(&layer),
        }
    }
}
