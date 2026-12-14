//! Design rules: the manufacturing limits every board check, estimator,
//! router and fill reads, grouped into a [`RuleProfile`] (a named,
//! provenance-carrying set of [`DesignRules`]), per-project overrides and
//! net classes ([`netclass`]).
//!
//! A profile is a file with a stated source ([`profile`]); the project
//! embeds a snapshot of the one it uses ([`ProjectRules::profile`]), so a
//! file opens with the same rules on any machine. A user profile library
//! (JSON files in the user config folder, read by `sparksmith-io`) supplies
//! profiles to choose. A project without a profile has no rules: nothing
//! is checked, the production check blocks and tools that need a default
//! refuse ([`ProjectRules::require`]).
//!
//! Resolution order, lowest to highest precedence ([`RuleSource`]):
//! profile value, project override, then (for copper rules that name nets)
//! net class values and the class-to-class clearance matrix. Regions are a
//! reserved later step. Clearances between two objects take the larger of
//! every applicable value; widths take the net class value over the
//! effective rule.
//!
//! Every value here is pure data: no files and no fabricator data. The
//! shipped profiles are files in the shipped library that `sparksmith-io`
//! reads (`rule_profiles::shipped_profiles`).
use crate::diagnostics::{Error, Result};
use crate::model::ViaTenting;
use crate::units::{Angle, Nm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub mod current;
pub mod drills;
pub mod fabricator;
pub mod formula;
pub mod netclass;
pub mod profile;
pub mod requirement;
pub mod signal;

pub use drills::{Charge, DrillRule, ViaFill};
pub use fabricator::{FABRICATOR_FILE_FORMAT, Fabricator, FabricatorFile};
pub use profile::{
    BoardSetting, ChoiceRequires, DrillFiles, FabChoice, FabOption, PROFILE_FILE_FORMAT,
    PanelProfileLimits, ProfileBoards, ProfileFile, ProfileSource, RuleCase, RuleEntry,
    RuleProfile, Setting, UnclearData,
};

pub use netclass::{
    ClassClearance, ClassLayer, ClassSpan, ClassVias, ConfirmedElectrical, NetClass,
    NetClassAssignment, NetClassId, NetClassPattern, NetClassSpec, NetProfileOverride,
    glob_matches,
};
pub use signal::{RoutingStage, SignalClass};

/// A fab profile as a request names it: by id, or the whole profile.
/// `fabrication.preflight` checks under one, `rules.set_fab_profile` and
/// `rules.preview_fab_profile` switch to one.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(
    untagged,
    expecting = "a fab profile id from the profile library, or a whole fab profile"
)]
pub enum ProfileChoice {
    /// A profile id. The engine reads only the board's own; a host with a
    /// profile library resolves any other to its profile before it asks.
    Id(String),
    Profile(Box<RuleProfile>),
}

impl ProfileChoice {
    /// The profile chosen. An id the host did not resolve is not found.
    pub fn into_profile(self) -> Result<RuleProfile> {
        match self {
            Self::Id(id) => Err(Error::NotFound(format!(
                "rules.fab_profile_unknown: no fab profile {id} here; pass the profile file's \
                 profile, or its id where a profile library is open"
            ))),
            Self::Profile(profile) => Ok(*profile),
        }
    }

    /// The profile chosen, an id naming the board's own profile reading
    /// as its snapshot ([`Self::into_profile`] otherwise).
    pub fn resolve(self, rules: &ProjectRules) -> Result<RuleProfile> {
        match (self, &rules.profile) {
            (Self::Id(id), Some(board)) if board.id == id => Ok(board.clone()),
            (choice, _) => choice.into_profile(),
        }
    }
}

/// Largest length rule, in mm.
pub const MAX_RULE_MM: f64 = 25.0;
/// Largest length rule, in nm.
pub const MAX_RULE_NM: Nm = Nm::const_new(25_000_000);
/// Largest area rule, in µm² (10⁶ mm² = 10¹² µm²).
pub const MAX_AREA_UM2: u64 = 1_000_000_000_000;
/// Bound of the least fiducial count a profile may ask for (an input
/// bound, not an assembler's limit).
pub const MAX_FIDUCIAL_COUNT: u32 = 64;
/// The range `board.outline_fit` takes, mm: finer fits need more arcs than
/// an outline holds, coarser ones would move the board edge visibly.
pub const OUTLINE_FIT_RANGE_MM: std::ops::RangeInclusive<f64> = 0.001..=1.0;
/// The range `board.outline_fit` takes, nm (1 µm to 1 mm).
pub const OUTLINE_FIT_RANGE_NM: std::ops::RangeInclusive<i64> = 1_000..=1_000_000;
/// Most overrides one project holds (one per [`RuleKey`] at most).
pub const MAX_OVERRIDES: usize = 256;
/// Bytes of a profile's name, id or one provenance text.
pub const MAX_PROFILE_TEXT: usize = 256;
/// Bytes of a profile's notes.
pub const MAX_PROFILE_NOTES: usize = 4096;

/// The kinds of copper-related object a clearance rule pairs.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum CopperObject {
    Track,
    Pad,
    Via,
    Fill,
    /// The board outline and every cutout or milled slot edge.
    BoardEdge,
    /// A via's drilled hole wall.
    ViaHole,
    /// A plated pad or mounting hole's wall (PTH): fabricators keep more
    /// copper and drill spacing around these than around via holes.
    PthHole,
    /// An unplated pad or mounting hole's wall (NPTH).
    NpthHole,
}

impl CopperObject {
    pub const ALL: [Self; 8] = [
        Self::Track,
        Self::Pad,
        Self::Via,
        Self::Fill,
        Self::BoardEdge,
        Self::ViaHole,
        Self::PthHole,
        Self::NpthHole,
    ];

    /// The hole kind of a pad or mounting hole: plated ones are
    /// [`Self::PthHole`], unplated ones [`Self::NpthHole`]. A via's drill
    /// is always [`Self::ViaHole`].
    pub fn hole(plated: bool) -> Self {
        if plated {
            Self::PthHole
        } else {
            Self::NpthHole
        }
    }

    /// A hole wall, not copper.
    pub fn is_hole(self) -> bool {
        matches!(self, Self::ViaHole | Self::PthHole | Self::NpthHole)
    }

    /// Copper (track, pad, via or fill): not a hole wall or a board edge.
    pub fn is_copper(self) -> bool {
        !self.is_hole() && self != Self::BoardEdge
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Track => "track",
            Self::Pad => "pad",
            Self::Via => "via",
            Self::Fill => "fill",
            Self::BoardEdge => "board edge",
            Self::ViaHole => "via hole",
            Self::PthHole => "plated hole",
            Self::NpthHole => "unplated hole",
        }
    }
}

/// One clearance of the object-pair matrix, in nm; the pair is unordered
/// and stored with `a <= b`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PairClearance {
    pub a: CopperObject,
    pub b: CopperObject,
    pub nm: Nm,
}

/// Least gap between copper of different nets (and holes and edges), by
/// object pair. Every unordered pair of [`CopperObject`] has exactly one
/// entry (36 entries), in [`CopperObject::ALL`] order.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ClearanceMatrix {
    pub pairs: Vec<PairClearance>,
}

impl ClearanceMatrix {
    /// Every pair at `copper` nm, with the hole and edge pairs given (every
    /// hole kind alike).
    pub fn uniform_nm(copper: Nm, hole_to_copper: Nm, hole_to_hole: Nm, edge: Nm) -> Self {
        let mut pairs = Vec::new();
        for (i, a) in CopperObject::ALL.iter().enumerate() {
            for b in &CopperObject::ALL[i..] {
                let nm = match (a, b) {
                    (_, CopperObject::BoardEdge) | (CopperObject::BoardEdge, _) => edge,
                    (a, b) if a.is_hole() && b.is_hole() => hole_to_hole,
                    (a, b) if a.is_hole() || b.is_hole() => hole_to_copper,
                    _ => copper,
                };
                pairs.push(PairClearance { a: *a, b: *b, nm });
            }
        }
        Self { pairs }
    }

    /// Every pair at `copper` mm, with the hole and edge pairs given.
    pub fn uniform(copper: f64, hole_to_copper: f64, hole_to_hole: f64, edge: f64) -> Self {
        let to_nm = |v: f64| Nm::from_mm_f64_rounded(v).unwrap_or(Nm::ZERO);
        Self::uniform_nm(
            to_nm(copper),
            to_nm(hole_to_copper),
            to_nm(hole_to_hole),
            to_nm(edge),
        )
    }

    fn ordered(a: CopperObject, b: CopperObject) -> (CopperObject, CopperObject) {
        if a <= b { (a, b) } else { (b, a) }
    }

    /// The clearance of an unordered pair, in nm.
    pub fn get_nm(&self, a: CopperObject, b: CopperObject) -> Nm {
        let (a, b) = Self::ordered(a, b);
        self.pairs
            .iter()
            .find(|p| p.a == a && p.b == b)
            .map_or(Nm::ZERO, |p| p.nm)
    }

    /// The clearance of an unordered pair, in mm.
    pub fn get(&self, a: CopperObject, b: CopperObject) -> f64 {
        self.get_nm(a, b).to_mm_f64()
    }

    pub fn set_nm(&mut self, a: CopperObject, b: CopperObject, nm: Nm) {
        let (a, b) = Self::ordered(a, b);
        match self.pairs.iter_mut().find(|p| p.a == a && p.b == b) {
            Some(p) => p.nm = nm,
            None => self.pairs.push(PairClearance { a, b, nm }),
        }
    }

    pub fn set(&mut self, a: CopperObject, b: CopperObject, mm: f64) {
        self.set_nm(a, b, Nm::from_mm_f64_rounded(mm).unwrap_or(Nm::ZERO));
    }

    fn complete(&self) -> bool {
        self.pairs.len() == 36
            && CopperObject::ALL.iter().enumerate().all(|(i, a)| {
                CopperObject::ALL[i..]
                    .iter()
                    .all(|b| self.pairs.iter().filter(|p| p.a == *a && p.b == *b).count() == 1)
            })
    }
}

/// How a fill joins a pad or via of its own net.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum PadConnection {
    /// Fully flooded.
    Solid,
    /// Spokes across a relief gap ([`ThermalRelief`]).
    #[default]
    Thermal,
    /// Not connected: cleared like another net.
    None,
}

/// Thermal relief geometry.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ThermalRelief {
    /// Spoke width, nm.
    pub spoke_width_nm: Nm,
    /// Spokes per pad, 1–8.
    pub spoke_count: u32,
    /// Relief gap between pad and fill, nm.
    pub gap_nm: Nm,
    /// First spoke's angle in the pad frame, millidegrees.
    pub angle_mdeg: Angle,
}

impl ThermalRelief {
    pub fn spoke_width_mm(&self) -> f64 {
        self.spoke_width_nm.to_mm_f64()
    }

    pub fn gap_mm(&self) -> f64 {
        self.gap_nm.to_mm_f64()
    }

    pub fn angle_deg(&self) -> f64 {
        self.angle_mdeg.to_degrees_f64()
    }
}

/// Copper routing limits.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CopperRules {
    pub track_width_min_nm: Nm,
    /// What the Route tool starts with when no net class says otherwise.
    pub track_width_default_nm: Nm,
    pub clearance: ClearanceMatrix,
}

/// Drill, via and annular-ring limits. Hole-to-copper and hole-to-hole
/// gaps live in [`CopperRules::clearance`] (`via_hole`, `pth_hole` and
/// `npth_hole` pairs).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HoleRules {
    pub drill_min_nm: Nm,
    pub via_annular_ring_min_nm: Nm,
    pub pth_annular_ring_min_nm: Nm,
    /// Copper kept round an unplated hole in a pad with copper (0: not checked).
    pub npth_annular_ring_min_nm: Nm,
    /// Board thickness over drill diameter; `None` is not checked.
    pub aspect_ratio_max: Option<f64>,
    pub via_drill_default_nm: Nm,
    pub via_diameter_default_nm: Nm,
    /// Smallest finished hole of a via that is filled and capped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capped_drill_min_nm: Option<Nm>,
    /// Largest one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capped_drill_max_nm: Option<Nm>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MaskRules {
    /// Pad mask opening growth on every side, nm.
    pub expansion_nm: Nm,
    pub web_min_nm: Nm,
    /// Default soldermask tenting for new vias.
    #[serde(default)]
    pub via_tenting: ViaTenting,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SilkscreenRules {
    pub line_width_min_nm: Nm,
    pub text_height_min_nm: Nm,
    /// Least gap from silkscreen to an exposed (mask-open) pad, nm.
    pub pad_clearance_nm: Nm,
    /// Least gap from silkscreen to the board edge and cutouts, nm (0: not checked).
    pub edge_clearance_nm: Nm,
    /// Legend text stroke width as a share of its height; the stroke is
    /// never thinner than `line_width_min_nm`.
    pub text_stroke_share: f64,
}

impl SilkscreenRules {
    /// The pen width legend text of `height` mm prints with (mm).
    pub fn text_stroke(&self, height: f64) -> f64 {
        (self.text_stroke_share * height).max(self.line_width_min_nm.to_mm_f64())
    }
}

/// Differential-pair defaults a pair's class may override.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PairRules {
    /// How far a coupled stretch's edge gap may stray from the pair gap
    /// and still count as coupled, as a share of the gap…
    pub gap_tolerance_share: f64,
    /// …and at least this, nm.
    pub gap_tolerance_nm: Nm,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PasteRules {
    /// Paste opening shrink on every side, nm.
    pub reduction_nm: Nm,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CourtyardRules {
    /// Least gap between two placed courtyards, nm (0: may abut).
    pub clearance_nm: Nm,
}

/// Defaults every copper fill starts from (a fill may override each).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FillRules {
    /// Extra gap from fill copper to other-net copper, taken as the larger
    /// with the `fill` pairs of the clearance matrix.
    pub clearance_nm: Nm,
    /// Narrowest fill neck kept, nm (thinner copper is eroded away).
    pub width_min_nm: Nm,
    pub thermal: ThermalRelief,
    pub connection: PadConnection,
    /// Islands smaller than this many µm² are removed (0: keep all).
    pub island_area_min_um2: u64,
    /// First spoke's angle, millidegrees, for round pads and vias.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thermal_angle_round_mdeg: Option<Angle>,
}

/// Etch-hazard checks (`board.acute_copper`, `board.copper_sliver`).
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EtchRules {
    /// Least angle, millidegrees, of a wedge between joined copper edges on
    /// one layer; 0: not checked.
    #[serde(default)]
    pub copper_angle_min_mdeg: Angle,
    /// Least width, nm, of a bare gap between copper of other nets inside a
    /// fill that did not flow into it; 0: not checked.
    #[serde(default)]
    pub sliver_width_min_nm: Nm,
}

impl EtchRules {
    /// Neither check is set (the default, left out of saved rules).
    pub fn is_unset(&self) -> bool {
        *self == Self::default()
    }
}

/// The assembler's fiducial rules (`board.fiducials_too_few`,
/// `board.fiducials_symmetric`): what its pick-and-place machines need to
/// find the board. Optional in a profile, since a fabricator that does not
/// assemble publishes none; unset means not checked.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AssemblyRules {
    /// Least number of fiducials on each board side that carries surface
    /// parts; `None` (or 0): not checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fiducial_count_min: Option<u32>,
    /// Whether a side's fiducials must not be symmetric about the board's
    /// centre, so a board turned half round cannot be read as the right
    /// way up; `None`: not checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fiducials_asymmetric: Option<bool>,
}

impl AssemblyRules {
    /// Neither rule is set (the default, left out of saved rules).
    pub fn is_unset(&self) -> bool {
        *self == Self::default()
    }
}

/// High-density interconnect (HDI) via rules: blind, buried, and laser-drilled
/// microvias. Optional in a profile and unset by default.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HdiRules {
    /// Permit blind and buried via spans (`ViaSpan::Blind`, `ViaSpan::Buried`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_blind_buried_vias: bool,
    /// Permit laser-drilled microvias (`ViaSpan::Microvia`, single adjacent
    /// dielectric gap).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_microvias: bool,
    /// Smallest finished laser-drilled microvia hole, nm (`None`: falls back to
    /// `holes.drill_min_nm`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microvia_drill_min_nm: Option<Nm>,
    /// Smallest microvia capture/target pad diameter, nm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microvia_diameter_min_nm: Option<Nm>,
    /// Maximum consecutive stacked coaxial microvia levels (default 2 when unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microvia_max_stacked_levels: Option<u32>,
    /// Maximum drill aspect ratio (depth / drill diameter) for blind, buried,
    /// and microvias (`None`: falls back to `holes.aspect_ratio_max`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_max_aspect_ratio: Option<f64>,
}

impl HdiRules {
    /// Default maximum stacked coaxial microvia levels when unset.
    pub const DEFAULT_MAX_STACKED_LEVELS: u32 = 2;

    /// Neither HDI capability nor any HDI limit is configured (the default,
    /// omitted from saved rules).
    pub fn is_unset(&self) -> bool {
        *self == Self::default()
    }

    /// Effective stacked coaxial microvia depth limit (defaults to 2).
    pub fn max_stacked_levels(&self) -> u32 {
        self.microvia_max_stacked_levels
            .unwrap_or(Self::DEFAULT_MAX_STACKED_LEVELS)
    }
}

/// Land-pattern estimator margins (original rules of thumb, not a
/// land-pattern standard), which the generators read as project settings
/// (`project.land.*`).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LandRules {
    /// Gull-wing land width over lead width, nm.
    pub gull_wing_width_extra_nm: Nm,
    /// Least gap between the two lands of a chip, nm.
    pub chip_gap_min_nm: Nm,
    /// Exposed pad to signal land gap, nm.
    pub exposed_pad_clearance_nm: Nm,
    /// Outward shift of a gull-wing or molded land's centre from its
    /// foot's centre (toe-heavy lands), nm.
    pub gull_wing_toe_shift_nm: Nm,
    /// Through-hole drill over the lead's largest cross-section, nm.
    pub tht_drill_clearance_nm: Nm,
    /// Through-hole land diameter over its drill (both sides), nm.
    pub tht_land_extra_nm: Nm,
    /// Copper kept between neighbouring through-hole lands, nm.
    pub tht_land_gap_nm: Nm,
}

/// One complete set of design rules.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DesignRules {
    pub copper: CopperRules,
    pub holes: HoleRules,
    pub mask: MaskRules,
    pub silkscreen: SilkscreenRules,
    pub paste: PasteRules,
    pub courtyard: CourtyardRules,
    pub fill: FillRules,
    pub land: LandRules,
    pub pair: PairRules,
    #[serde(default, skip_serializing_if = "EtchRules::is_unset")]
    pub etch: EtchRules,
    pub board: BoardRules,
    #[serde(default, skip_serializing_if = "AssemblyRules::is_unset")]
    pub assembly: AssemblyRules,
    #[serde(default, skip_serializing_if = "HdiRules::is_unset")]
    pub hdi: HdiRules,
}

/// The board shape's rules.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BoardRules {
    /// How far, nm, the lines and arcs that stand for a free-form board
    /// curve (spline, ellipse, conic) may stray from it.
    pub outline_fit_nm: Nm,
}

impl DesignRules {
    /// No rules: every limit 0 (not checked), every default 0 and no via
    /// tenting. A project without a profile has these; nothing that needs
    /// a default may use them ([`ProjectRules::require`]).
    pub fn unset() -> Self {
        Self {
            copper: CopperRules {
                track_width_min_nm: Nm::ZERO,
                track_width_default_nm: Nm::ZERO,
                clearance: ClearanceMatrix::uniform_nm(Nm::ZERO, Nm::ZERO, Nm::ZERO, Nm::ZERO),
            },
            holes: HoleRules {
                drill_min_nm: Nm::ZERO,
                via_annular_ring_min_nm: Nm::ZERO,
                pth_annular_ring_min_nm: Nm::ZERO,
                npth_annular_ring_min_nm: Nm::ZERO,
                aspect_ratio_max: None,
                via_drill_default_nm: Nm::ZERO,
                via_diameter_default_nm: Nm::ZERO,
                capped_drill_min_nm: None,
                capped_drill_max_nm: None,
            },
            mask: MaskRules {
                expansion_nm: Nm::ZERO,
                web_min_nm: Nm::ZERO,
                via_tenting: ViaTenting::None,
            },
            silkscreen: SilkscreenRules {
                line_width_min_nm: Nm::ZERO,
                text_height_min_nm: Nm::ZERO,
                pad_clearance_nm: Nm::ZERO,
                edge_clearance_nm: Nm::ZERO,
                text_stroke_share: 0.0,
            },
            paste: PasteRules {
                reduction_nm: Nm::ZERO,
            },
            courtyard: CourtyardRules {
                clearance_nm: Nm::ZERO,
            },
            fill: FillRules {
                clearance_nm: Nm::ZERO,
                width_min_nm: Nm::ZERO,
                thermal: ThermalRelief {
                    spoke_width_nm: Nm::ZERO,
                    spoke_count: 0,
                    gap_nm: Nm::ZERO,
                    angle_mdeg: Angle::ZERO,
                },
                connection: PadConnection::Thermal,
                island_area_min_um2: 0,
                thermal_angle_round_mdeg: None,
            },
            land: LandRules {
                gull_wing_width_extra_nm: Nm::ZERO,
                chip_gap_min_nm: Nm::ZERO,
                exposed_pad_clearance_nm: Nm::ZERO,
                gull_wing_toe_shift_nm: Nm::ZERO,
                tht_drill_clearance_nm: Nm::ZERO,
                tht_land_extra_nm: Nm::ZERO,
                tht_land_gap_nm: Nm::ZERO,
            },
            pair: PairRules {
                gap_tolerance_share: 0.0,
                gap_tolerance_nm: Nm::ZERO,
            },
            etch: EtchRules::default(),
            board: BoardRules {
                outline_fit_nm: Nm::ZERO,
            },
            assembly: AssemblyRules::default(),
            hdi: HdiRules::default(),
        }
    }
}

/// A test fixture, never in the product.
#[cfg(any(test, feature = "test-fixtures"))]
impl Default for DesignRules {
    fn default() -> Self {
        let nm = |um: i64| Nm::const_new(um * 1_000);
        Self {
            copper: CopperRules {
                track_width_min_nm: nm(50),
                track_width_default_nm: nm(300),
                clearance: ClearanceMatrix::uniform_nm(nm(200), nm(250), nm(250), nm(300)),
            },
            holes: HoleRules {
                drill_min_nm: nm(100),
                via_annular_ring_min_nm: nm(100),
                pth_annular_ring_min_nm: nm(100),
                npth_annular_ring_min_nm: Nm::ZERO,
                aspect_ratio_max: None,
                via_drill_default_nm: nm(300),
                via_diameter_default_nm: nm(600),
                capped_drill_min_nm: None,
                capped_drill_max_nm: None,
            },
            mask: MaskRules {
                expansion_nm: nm(50),
                web_min_nm: nm(100),
                via_tenting: ViaTenting::Both,
            },
            silkscreen: SilkscreenRules {
                line_width_min_nm: nm(100),
                text_height_min_nm: nm(600),
                pad_clearance_nm: Nm::ZERO,
                edge_clearance_nm: Nm::ZERO,
                text_stroke_share: 1.0 / 7.0,
            },
            paste: PasteRules {
                reduction_nm: Nm::ZERO,
            },
            courtyard: CourtyardRules {
                clearance_nm: Nm::ZERO,
            },
            fill: FillRules {
                clearance_nm: nm(200),
                width_min_nm: nm(200),
                thermal: ThermalRelief {
                    spoke_width_nm: nm(300),
                    spoke_count: 4,
                    gap_nm: nm(250),
                    angle_mdeg: Angle::normalized(45_000),
                },
                connection: PadConnection::Thermal,
                island_area_min_um2: 0,
                thermal_angle_round_mdeg: None,
            },
            land: LandRules {
                gull_wing_width_extra_nm: nm(200),
                chip_gap_min_nm: nm(200),
                exposed_pad_clearance_nm: nm(200),
                gull_wing_toe_shift_nm: nm(100),
                tht_drill_clearance_nm: nm(300),
                tht_land_extra_nm: nm(600),
                tht_land_gap_nm: nm(250),
            },
            pair: PairRules {
                gap_tolerance_share: 0.1,
                gap_tolerance_nm: nm(20),
            },
            etch: EtchRules::default(),
            board: BoardRules {
                outline_fit_nm: nm(10),
            },
            assembly: AssemblyRules::default(),
            hdi: HdiRules::default(),
        }
    }
}

/// The table groups of the Design rules panel.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord,
)]
#[serde(rename_all = "snake_case")]
pub enum RuleGroup {
    Copper,
    HolesAndVias,
    Mask,
    Silkscreen,
    Paste,
    Fills,
    BoardEdge,
    Placement,
    Lands,
}

/// One scalar rule, the unit of overrides and of issue texts. In JSON a
/// key is `{"rule":"drill_min"}`, or for a clearance pair
/// `{"rule":"clearance","a":"track","b":"via"}` (either order). Keys are
/// serialized by name: new keys are appended, none is renamed.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case", tag = "rule")]
pub enum RuleKey {
    TrackWidthMin,
    TrackWidthDefault,
    Clearance { a: CopperObject, b: CopperObject },
    DrillMin,
    ViaAnnularRingMin,
    PthAnnularRingMin,
    AspectRatioMax,
    ViaDrillDefault,
    ViaDiameterDefault,
    MaskExpansion,
    MaskWebMin,
    ViaTenting,
    SilkLineWidthMin,
    SilkTextHeightMin,
    SilkPadClearance,
    PasteReduction,
    CourtyardClearance,
    FillClearance,
    FillWidthMin,
    ThermalSpokeWidth,
    ThermalSpokeCount,
    ThermalGap,
    ThermalAngle,
    FillConnection,
    IslandAreaMin,
    GullWingWidthExtra,
    ChipGapMin,
    ExposedPadClearance,
    // Appended keys (serialized by name; never rename or reuse one).
    SilkEdgeClearance,
    GullWingToeShift,
    ThtDrillClearance,
    ThtLandExtra,
    ThtLandGap,
    CopperAngleMin,
    SliverWidthMin,
    BoardOutlineFit,
    SilkTextStrokeShare,
    PairGapTolerance,
    PairGapToleranceShare,
    NpthAnnularRingMin,
    ThermalAngleRound,
    FiducialCountMin,
    FiducialsAsymmetric,
    CappedDrillMin,
    CappedDrillMax,
    AllowBlindBuriedVias,
    AllowMicrovias,
    MicroviaDrillMin,
    MicroviaDiameterMin,
    MicroviaMaxStackedLevels,
    ViaMaxAspectRatio,
}

/// A rule's value.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum RuleValue {
    /// Nanometres.
    Length(Nm),
    /// Square micrometres (1 mm² = 1_000_000 µm²).
    Area(u64),
    /// Millidegrees (0–359,999).
    Angle(Angle),
    /// A share, 0–1.
    Fraction(f64),
    /// A dimensionless ratio; `None` is not checked.
    Ratio(Option<f64>),
    Count(u32),
    Flag(bool),
    Connection(PadConnection),
    ViaTenting(ViaTenting),
}

impl RuleKey {
    /// Every key, in panel order.
    pub fn all() -> Vec<Self> {
        let mut keys = vec![Self::TrackWidthMin, Self::TrackWidthDefault];
        for (i, a) in CopperObject::ALL.iter().enumerate() {
            for b in &CopperObject::ALL[i..] {
                keys.push(Self::Clearance { a: *a, b: *b });
            }
        }
        keys.extend([
            Self::DrillMin,
            Self::ViaAnnularRingMin,
            Self::PthAnnularRingMin,
            Self::NpthAnnularRingMin,
            Self::AspectRatioMax,
            Self::ViaDrillDefault,
            Self::ViaDiameterDefault,
            Self::MaskExpansion,
            Self::MaskWebMin,
            Self::ViaTenting,
            Self::SilkLineWidthMin,
            Self::SilkTextHeightMin,
            Self::SilkPadClearance,
            Self::SilkEdgeClearance,
            Self::PasteReduction,
            Self::CourtyardClearance,
            Self::FillClearance,
            Self::FillWidthMin,
            Self::ThermalSpokeWidth,
            Self::ThermalSpokeCount,
            Self::ThermalGap,
            Self::ThermalAngle,
            Self::ThermalAngleRound,
            Self::FillConnection,
            Self::IslandAreaMin,
            Self::GullWingWidthExtra,
            Self::ChipGapMin,
            Self::ExposedPadClearance,
            Self::GullWingToeShift,
            Self::ThtDrillClearance,
            Self::ThtLandExtra,
            Self::ThtLandGap,
            Self::CopperAngleMin,
            Self::SliverWidthMin,
            Self::BoardOutlineFit,
            Self::SilkTextStrokeShare,
            Self::PairGapTolerance,
            Self::PairGapToleranceShare,
            Self::FiducialCountMin,
            Self::FiducialsAsymmetric,
            Self::CappedDrillMin,
            Self::CappedDrillMax,
            Self::AllowBlindBuriedVias,
            Self::AllowMicrovias,
            Self::MicroviaDrillMin,
            Self::MicroviaDiameterMin,
            Self::MicroviaMaxStackedLevels,
            Self::ViaMaxAspectRatio,
        ]);
        keys
    }

    /// The key's name in profile files and formulas: snake case, a
    /// clearance pair `clearance_<a>_<b>` (`clearance_track_board_edge`).
    pub fn name(self) -> String {
        match self.normalized() {
            Self::Clearance { a, b } => {
                format!("clearance_{}_{}", object_name(a), object_name(b))
            }
            other => serde_json::to_value(other)
                .ok()
                .and_then(|v| v.get("rule").and_then(|r| r.as_str()).map(str::to_owned))
                .unwrap_or_default(),
        }
    }

    /// The key [`Self::name`] gives `name`.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::all().into_iter().find(|k| k.name() == name)
    }

    /// Whether the rule is a most; every other limit is a least.
    pub fn is_maximum(self) -> bool {
        matches!(
            self,
            Self::AspectRatioMax
                | Self::CappedDrillMax
                | Self::MicroviaMaxStackedLevels
                | Self::ViaMaxAspectRatio
        )
    }

    /// Whether this key belongs to the optional HDI via rule set.
    pub fn is_hdi(self) -> bool {
        matches!(
            self,
            Self::AllowBlindBuriedVias
                | Self::AllowMicrovias
                | Self::MicroviaDrillMin
                | Self::MicroviaDiameterMin
                | Self::MicroviaMaxStackedLevels
                | Self::ViaMaxAspectRatio
        )
    }

    /// Whether a profile may leave this key out. [`Self::ThermalAngleRound`]
    /// may: without it, round pads and vias take [`Self::ThermalAngle`] as
    /// every other pad does, as profiles written before it was added say.
    /// So may the assembly rules ([`AssemblyRules`]): a fabricator that
    /// does not assemble boards publishes none, and they are not checked.
    /// So may the hole sizes of filled and capped vias and the HDI rules
    /// ([`HdiRules`]).
    pub fn optional(self) -> bool {
        matches!(
            self,
            Self::ThermalAngleRound
                | Self::FiducialCountMin
                | Self::FiducialsAsymmetric
                | Self::CappedDrillMin
                | Self::CappedDrillMax
        ) || self.is_hdi()
    }

    /// Whether `rules` sets this key: every key but an optional one left
    /// unset.
    pub fn is_set(self, rules: &DesignRules) -> bool {
        match self {
            Self::ThermalAngleRound => rules.fill.thermal_angle_round_mdeg.is_some(),
            Self::FiducialCountMin => rules.assembly.fiducial_count_min.is_some(),
            Self::FiducialsAsymmetric => rules.assembly.fiducials_asymmetric.is_some(),
            Self::CappedDrillMin => rules.holes.capped_drill_min_nm.is_some(),
            Self::CappedDrillMax => rules.holes.capped_drill_max_nm.is_some(),
            Self::AllowBlindBuriedVias => rules.hdi.allow_blind_buried_vias,
            Self::AllowMicrovias => rules.hdi.allow_microvias,
            Self::MicroviaDrillMin => rules.hdi.microvia_drill_min_nm.is_some(),
            Self::MicroviaDiameterMin => rules.hdi.microvia_diameter_min_nm.is_some(),
            Self::MicroviaMaxStackedLevels => rules.hdi.microvia_max_stacked_levels.is_some(),
            Self::ViaMaxAspectRatio => rules.hdi.via_max_aspect_ratio.is_some(),
            _ => true,
        }
    }

    /// The kind of value this key takes (its value in [`DesignRules::unset`]).
    pub fn kind(self) -> RuleValue {
        self.get(&DesignRules::unset())
    }

    /// The key with an unordered clearance pair stored `a <= b`.
    pub fn normalized(self) -> Self {
        match self {
            Self::Clearance { a, b } if b < a => Self::Clearance { a: b, b: a },
            other => other,
        }
    }

    pub fn group(self) -> RuleGroup {
        match self {
            Self::Clearance { a, b }
                if a == CopperObject::BoardEdge || b == CopperObject::BoardEdge =>
            {
                RuleGroup::BoardEdge
            }
            Self::Clearance { a, b } if a.is_hole() || b.is_hole() => RuleGroup::HolesAndVias,
            Self::BoardOutlineFit => RuleGroup::BoardEdge,
            Self::TrackWidthMin
            | Self::TrackWidthDefault
            | Self::Clearance { .. }
            | Self::CopperAngleMin => RuleGroup::Copper,
            Self::DrillMin
            | Self::ViaAnnularRingMin
            | Self::PthAnnularRingMin
            | Self::NpthAnnularRingMin
            | Self::AspectRatioMax
            | Self::ViaDrillDefault
            | Self::ViaDiameterDefault
            | Self::CappedDrillMin
            | Self::CappedDrillMax
            | Self::AllowBlindBuriedVias
            | Self::AllowMicrovias
            | Self::MicroviaDrillMin
            | Self::MicroviaDiameterMin
            | Self::MicroviaMaxStackedLevels
            | Self::ViaMaxAspectRatio => RuleGroup::HolesAndVias,
            Self::MaskExpansion | Self::MaskWebMin | Self::ViaTenting => RuleGroup::Mask,
            Self::SilkLineWidthMin
            | Self::SilkTextHeightMin
            | Self::SilkPadClearance
            | Self::SilkEdgeClearance
            | Self::SilkTextStrokeShare => RuleGroup::Silkscreen,
            Self::PairGapTolerance | Self::PairGapToleranceShare => RuleGroup::Copper,
            Self::PasteReduction => RuleGroup::Paste,
            Self::CourtyardClearance | Self::FiducialCountMin | Self::FiducialsAsymmetric => {
                RuleGroup::Placement
            }
            Self::FillClearance
            | Self::FillWidthMin
            | Self::ThermalSpokeWidth
            | Self::ThermalSpokeCount
            | Self::ThermalGap
            | Self::ThermalAngle
            | Self::ThermalAngleRound
            | Self::FillConnection
            | Self::IslandAreaMin
            | Self::SliverWidthMin => RuleGroup::Fills,
            Self::GullWingWidthExtra
            | Self::ChipGapMin
            | Self::ExposedPadClearance
            | Self::GullWingToeShift
            | Self::ThtDrillClearance
            | Self::ThtLandExtra
            | Self::ThtLandGap => RuleGroup::Lands,
        }
    }

    /// The rule's name in issue texts and the panel ("min mask web").
    pub fn label(self) -> String {
        match self {
            Self::Clearance { a, b } => format!("{} to {} clearance", a.label(), b.label()),
            other => match other {
                Self::TrackWidthMin => "min track width",
                Self::TrackWidthDefault => "default track width",
                Self::DrillMin => "min drill",
                Self::ViaAnnularRingMin => "min via annular ring",
                Self::PthAnnularRingMin => "min PTH annular ring",
                Self::NpthAnnularRingMin => "min NPTH pad annular ring",
                Self::AspectRatioMax => "max aspect ratio",
                Self::ViaDrillDefault => "default via drill",
                Self::ViaDiameterDefault => "default via diameter",
                Self::CappedDrillMin => "min filled via hole",
                Self::CappedDrillMax => "max filled via hole",
                Self::AllowBlindBuriedVias => "allow blind and buried vias",
                Self::AllowMicrovias => "allow microvias",
                Self::MicroviaDrillMin => "min microvia drill",
                Self::MicroviaDiameterMin => "min microvia diameter",
                Self::MicroviaMaxStackedLevels => "max stacked microvia levels",
                Self::ViaMaxAspectRatio => "max HDI via aspect ratio",
                Self::MaskExpansion => "mask expansion",
                Self::MaskWebMin => "min mask web",
                Self::ViaTenting => "via tenting",
                Self::SilkLineWidthMin => "min silkscreen width",
                Self::SilkTextHeightMin => "min silkscreen text height",
                Self::SilkPadClearance => "silkscreen to pad clearance",
                Self::PasteReduction => "paste reduction",
                Self::CourtyardClearance => "courtyard clearance",
                Self::FillClearance => "fill clearance",
                Self::FillWidthMin => "min fill width",
                Self::ThermalSpokeWidth => "thermal spoke width",
                Self::ThermalSpokeCount => "thermal spoke count",
                Self::ThermalGap => "thermal gap",
                Self::ThermalAngle => "thermal spoke angle",
                Self::ThermalAngleRound => "round pad thermal spoke angle",
                Self::FillConnection => "fill pad connection",
                Self::IslandAreaMin => "min island area",
                Self::GullWingWidthExtra => "gull-wing land extra width",
                Self::ChipGapMin => "min chip land gap",
                Self::ExposedPadClearance => "exposed pad clearance",
                Self::SilkEdgeClearance => "silkscreen to board edge clearance",
                Self::GullWingToeShift => "gull-wing land toe shift",
                Self::ThtDrillClearance => "THT drill over lead",
                Self::ThtLandExtra => "THT land over drill",
                Self::ThtLandGap => "min THT land gap",
                Self::CopperAngleMin => "min copper angle",
                Self::SliverWidthMin => "min sliver width",
                Self::BoardOutlineFit => "board outline fit",
                Self::SilkTextStrokeShare => "silkscreen text stroke share",
                Self::PairGapTolerance => "min pair gap tolerance",
                Self::PairGapToleranceShare => "pair gap tolerance share",
                Self::FiducialCountMin => "min fiducials per assembled side",
                Self::FiducialsAsymmetric => "fiducials not symmetric",
                Self::Clearance { .. } => "clearance",
            }
            .to_string(),
        }
    }

    /// This key's value in `rules`.
    pub fn get(self, rules: &DesignRules) -> RuleValue {
        use RuleValue::*;
        match self {
            Self::TrackWidthMin => Length(rules.copper.track_width_min_nm),
            Self::TrackWidthDefault => Length(rules.copper.track_width_default_nm),
            Self::Clearance { a, b } => Length(rules.copper.clearance.get_nm(a, b)),
            Self::DrillMin => Length(rules.holes.drill_min_nm),
            Self::ViaAnnularRingMin => Length(rules.holes.via_annular_ring_min_nm),
            Self::PthAnnularRingMin => Length(rules.holes.pth_annular_ring_min_nm),
            Self::NpthAnnularRingMin => Length(rules.holes.npth_annular_ring_min_nm),
            Self::AspectRatioMax => Ratio(rules.holes.aspect_ratio_max),
            Self::ViaDrillDefault => Length(rules.holes.via_drill_default_nm),
            Self::ViaDiameterDefault => Length(rules.holes.via_diameter_default_nm),
            Self::MaskExpansion => Length(rules.mask.expansion_nm),
            Self::MaskWebMin => Length(rules.mask.web_min_nm),
            Self::ViaTenting => RuleValue::ViaTenting(rules.mask.via_tenting),
            Self::SilkLineWidthMin => Length(rules.silkscreen.line_width_min_nm),
            Self::SilkTextHeightMin => Length(rules.silkscreen.text_height_min_nm),
            Self::SilkPadClearance => Length(rules.silkscreen.pad_clearance_nm),
            Self::PasteReduction => Length(rules.paste.reduction_nm),
            Self::CourtyardClearance => Length(rules.courtyard.clearance_nm),
            Self::FillClearance => Length(rules.fill.clearance_nm),
            Self::FillWidthMin => Length(rules.fill.width_min_nm),
            Self::ThermalSpokeWidth => Length(rules.fill.thermal.spoke_width_nm),
            Self::ThermalSpokeCount => Count(rules.fill.thermal.spoke_count),
            Self::ThermalGap => Length(rules.fill.thermal.gap_nm),
            Self::ThermalAngle => Angle(rules.fill.thermal.angle_mdeg),
            Self::ThermalAngleRound => Angle(
                rules
                    .fill
                    .thermal_angle_round_mdeg
                    .unwrap_or(rules.fill.thermal.angle_mdeg),
            ),
            Self::FillConnection => Connection(rules.fill.connection),
            Self::IslandAreaMin => Area(rules.fill.island_area_min_um2),
            Self::GullWingWidthExtra => Length(rules.land.gull_wing_width_extra_nm),
            Self::ChipGapMin => Length(rules.land.chip_gap_min_nm),
            Self::ExposedPadClearance => Length(rules.land.exposed_pad_clearance_nm),
            Self::SilkEdgeClearance => Length(rules.silkscreen.edge_clearance_nm),
            Self::GullWingToeShift => Length(rules.land.gull_wing_toe_shift_nm),
            Self::ThtDrillClearance => Length(rules.land.tht_drill_clearance_nm),
            Self::ThtLandExtra => Length(rules.land.tht_land_extra_nm),
            Self::ThtLandGap => Length(rules.land.tht_land_gap_nm),
            Self::CopperAngleMin => Angle(rules.etch.copper_angle_min_mdeg),
            Self::SliverWidthMin => Length(rules.etch.sliver_width_min_nm),
            Self::BoardOutlineFit => Length(rules.board.outline_fit_nm),
            Self::SilkTextStrokeShare => Fraction(rules.silkscreen.text_stroke_share),
            Self::PairGapTolerance => Length(rules.pair.gap_tolerance_nm),
            Self::PairGapToleranceShare => Fraction(rules.pair.gap_tolerance_share),
            Self::FiducialCountMin => Count(rules.assembly.fiducial_count_min.unwrap_or(0)),
            Self::FiducialsAsymmetric => Flag(rules.assembly.fiducials_asymmetric.unwrap_or(false)),
            Self::CappedDrillMin => Length(rules.holes.capped_drill_min_nm.unwrap_or(Nm::ZERO)),
            Self::CappedDrillMax => Length(rules.holes.capped_drill_max_nm.unwrap_or(Nm::ZERO)),
            Self::AllowBlindBuriedVias => Flag(rules.hdi.allow_blind_buried_vias),
            Self::AllowMicrovias => Flag(rules.hdi.allow_microvias),
            Self::MicroviaDrillMin => Length(rules.hdi.microvia_drill_min_nm.unwrap_or(Nm::ZERO)),
            Self::MicroviaDiameterMin => {
                Length(rules.hdi.microvia_diameter_min_nm.unwrap_or(Nm::ZERO))
            }
            Self::MicroviaMaxStackedLevels => Count(rules.hdi.max_stacked_levels()),
            Self::ViaMaxAspectRatio => Ratio(rules.hdi.via_max_aspect_ratio),
        }
    }

    /// Set this key in `rules`; a value of the wrong kind is refused.
    pub fn set(self, rules: &mut DesignRules, value: RuleValue) -> Result<()> {
        use RuleValue::*;
        let wrong = || {
            Err(Error::Invalid(format!(
                "rules.value_kind: {} takes a different kind of value",
                self.label()
            )))
        };
        let length = |v: RuleValue| match v {
            Length(nm) => Some(nm),
            _ => None,
        };
        let slot: &mut Nm = match self {
            Self::TrackWidthMin => &mut rules.copper.track_width_min_nm,
            Self::TrackWidthDefault => &mut rules.copper.track_width_default_nm,
            Self::Clearance { a, b } => {
                let Some(nm) = length(value) else {
                    return wrong();
                };
                rules.copper.clearance.set_nm(a, b, nm);
                return Ok(());
            }
            Self::DrillMin => &mut rules.holes.drill_min_nm,
            Self::ViaAnnularRingMin => &mut rules.holes.via_annular_ring_min_nm,
            Self::PthAnnularRingMin => &mut rules.holes.pth_annular_ring_min_nm,
            Self::NpthAnnularRingMin => &mut rules.holes.npth_annular_ring_min_nm,
            Self::AspectRatioMax => {
                let Ratio(r) = value else { return wrong() };
                rules.holes.aspect_ratio_max = r;
                return Ok(());
            }
            Self::ViaDrillDefault => &mut rules.holes.via_drill_default_nm,
            Self::ViaDiameterDefault => &mut rules.holes.via_diameter_default_nm,
            Self::MaskExpansion => &mut rules.mask.expansion_nm,
            Self::MaskWebMin => &mut rules.mask.web_min_nm,
            Self::ViaTenting => {
                let RuleValue::ViaTenting(t) = value else {
                    return wrong();
                };
                rules.mask.via_tenting = t;
                return Ok(());
            }
            Self::SilkLineWidthMin => &mut rules.silkscreen.line_width_min_nm,
            Self::SilkTextHeightMin => &mut rules.silkscreen.text_height_min_nm,
            Self::SilkPadClearance => &mut rules.silkscreen.pad_clearance_nm,
            Self::PasteReduction => &mut rules.paste.reduction_nm,
            Self::CourtyardClearance => &mut rules.courtyard.clearance_nm,
            Self::FillClearance => &mut rules.fill.clearance_nm,
            Self::FillWidthMin => &mut rules.fill.width_min_nm,
            Self::ThermalSpokeWidth => &mut rules.fill.thermal.spoke_width_nm,
            Self::ThermalSpokeCount => {
                let Count(n) = value else { return wrong() };
                rules.fill.thermal.spoke_count = n;
                return Ok(());
            }
            Self::ThermalGap => &mut rules.fill.thermal.gap_nm,
            Self::ThermalAngle => {
                let Angle(a) = value else { return wrong() };
                rules.fill.thermal.angle_mdeg = a;
                return Ok(());
            }
            Self::ThermalAngleRound => {
                let Angle(a) = value else { return wrong() };
                rules.fill.thermal_angle_round_mdeg = Some(a);
                return Ok(());
            }
            Self::FillConnection => {
                let Connection(c) = value else { return wrong() };
                rules.fill.connection = c;
                return Ok(());
            }
            Self::IslandAreaMin => {
                let Area(a) = value else { return wrong() };
                rules.fill.island_area_min_um2 = a;
                return Ok(());
            }
            Self::GullWingWidthExtra => &mut rules.land.gull_wing_width_extra_nm,
            Self::ChipGapMin => &mut rules.land.chip_gap_min_nm,
            Self::ExposedPadClearance => &mut rules.land.exposed_pad_clearance_nm,
            Self::SilkEdgeClearance => &mut rules.silkscreen.edge_clearance_nm,
            Self::GullWingToeShift => &mut rules.land.gull_wing_toe_shift_nm,
            Self::ThtDrillClearance => &mut rules.land.tht_drill_clearance_nm,
            Self::ThtLandExtra => &mut rules.land.tht_land_extra_nm,
            Self::ThtLandGap => &mut rules.land.tht_land_gap_nm,
            Self::CopperAngleMin => {
                let Angle(a) = value else { return wrong() };
                rules.etch.copper_angle_min_mdeg = a;
                return Ok(());
            }
            Self::SliverWidthMin => &mut rules.etch.sliver_width_min_nm,
            Self::BoardOutlineFit => &mut rules.board.outline_fit_nm,
            Self::SilkTextStrokeShare => {
                let Fraction(f) = value else { return wrong() };
                rules.silkscreen.text_stroke_share = f;
                return Ok(());
            }
            Self::PairGapTolerance => &mut rules.pair.gap_tolerance_nm,
            Self::PairGapToleranceShare => {
                let Fraction(f) = value else { return wrong() };
                rules.pair.gap_tolerance_share = f;
                return Ok(());
            }
            Self::FiducialCountMin => {
                let Count(n) = value else { return wrong() };
                rules.assembly.fiducial_count_min = Some(n);
                return Ok(());
            }
            Self::FiducialsAsymmetric => {
                let Flag(f) = value else { return wrong() };
                rules.assembly.fiducials_asymmetric = Some(f);
                return Ok(());
            }
            Self::CappedDrillMin => rules.holes.capped_drill_min_nm.insert(Nm::ZERO),
            Self::CappedDrillMax => rules.holes.capped_drill_max_nm.insert(Nm::ZERO),
            Self::AllowBlindBuriedVias => {
                let Flag(f) = value else { return wrong() };
                rules.hdi.allow_blind_buried_vias = f;
                return Ok(());
            }
            Self::AllowMicrovias => {
                let Flag(f) = value else { return wrong() };
                rules.hdi.allow_microvias = f;
                return Ok(());
            }
            Self::MicroviaDrillMin => rules.hdi.microvia_drill_min_nm.insert(Nm::ZERO),
            Self::MicroviaDiameterMin => rules.hdi.microvia_diameter_min_nm.insert(Nm::ZERO),
            Self::MicroviaMaxStackedLevels => {
                let Count(n) = value else { return wrong() };
                rules.hdi.microvia_max_stacked_levels = Some(n);
                return Ok(());
            }
            Self::ViaMaxAspectRatio => {
                let Ratio(r) = value else { return wrong() };
                rules.hdi.via_max_aspect_ratio = r;
                return Ok(());
            }
        };
        let Some(nm) = length(value) else {
            return wrong();
        };
        *slot = nm;
        Ok(())
    }
}

fn length_ok_nm(nm: Nm) -> bool {
    nm >= Nm::ZERO && nm <= MAX_RULE_NM
}

impl DesignRules {
    /// Bounds of every value and the cross-field relations a fabricator
    /// could not build otherwise.
    pub fn validate(&self) -> Result<()> {
        let bad = |what: &str| Err(Error::Invalid(format!("rules.bounds: {what}")));
        for key in RuleKey::all() {
            let ok = match key.get(self) {
                RuleValue::Length(nm) if key == RuleKey::MaskExpansion => {
                    (-1_000_000..=MAX_RULE_NM.get()).contains(&nm.get())
                }
                RuleValue::Length(nm) if key == RuleKey::BoardOutlineFit => {
                    OUTLINE_FIT_RANGE_NM.contains(&nm.get())
                }
                RuleValue::Length(nm) => length_ok_nm(nm),
                RuleValue::Area(um2) => um2 <= MAX_AREA_UM2,
                RuleValue::Fraction(f) => f.is_finite() && (0.0..=1.0).contains(&f),
                RuleValue::Angle(a) if key == RuleKey::CopperAngleMin => {
                    (0..=180_000).contains(&a.millidegrees())
                }
                RuleValue::Angle(_) => true,
                RuleValue::Ratio(r) if key == RuleKey::ViaMaxAspectRatio => {
                    r.is_none_or(|r| r.is_finite() && (0.25..=50.0).contains(&r))
                }
                RuleValue::Ratio(r) => r.is_none_or(|r| r.is_finite() && (1.0..=50.0).contains(&r)),
                RuleValue::Count(n) if key == RuleKey::FiducialCountMin => n <= MAX_FIDUCIAL_COUNT,
                RuleValue::Count(n) if key == RuleKey::MicroviaMaxStackedLevels => {
                    (1..=8).contains(&n)
                }
                RuleValue::Count(n) => key != RuleKey::ThermalSpokeCount || (1..=8).contains(&n),
                RuleValue::Flag(_) | RuleValue::Connection(_) | RuleValue::ViaTenting(_) => true,
            };
            if !ok {
                return bad(&format!("{} is out of range", key.label()));
            }
        }
        if !self.copper.clearance.complete() {
            return bad("the clearance matrix must list every object pair once");
        }
        let c = &self.copper;
        let h = &self.holes;
        let positive = [
            (RuleKey::TrackWidthMin, c.track_width_min_nm),
            (RuleKey::DrillMin, h.drill_min_nm),
            (RuleKey::ViaDrillDefault, h.via_drill_default_nm),
            (RuleKey::FillWidthMin, self.fill.width_min_nm),
            (RuleKey::ThermalSpokeWidth, self.fill.thermal.spoke_width_nm),
            (RuleKey::SilkLineWidthMin, self.silkscreen.line_width_min_nm),
            (
                RuleKey::SilkTextHeightMin,
                self.silkscreen.text_height_min_nm,
            ),
        ];
        if let Some((key, _)) = positive.iter().find(|(_, v)| *v <= Nm::ZERO) {
            return bad(&format!("{} must be positive", key.label()));
        }
        if c.track_width_default_nm < c.track_width_min_nm {
            return bad("the default track width is below the minimum");
        }
        if h.via_drill_default_nm < h.drill_min_nm {
            return bad("the default via drill is below the minimum drill");
        }
        if h.via_diameter_default_nm.get()
            < h.via_drill_default_nm.get() + 2 * h.via_annular_ring_min_nm.get()
        {
            return bad("the default via diameter leaves less than the minimum annular ring");
        }
        Ok(())
    }
}

/// A project's departure from its profile for one rule.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RuleOverride {
    pub key: RuleKey,
    pub value: RuleValue,
}

/// Which step of the resolution order a value came from.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "source")]
pub enum RuleSource {
    /// The project's profile snapshot (none: the project has no profile).
    Profile { name: String },
    /// A project override.
    Override,
    /// A net class's own value.
    NetClass { class: String },
    /// The class-to-class clearance matrix.
    ClassPair { a: String, b: String },
    /// Reserved for rule regions (a board area with its own values); no
    /// resolution step produces it yet.
    Region { name: String },
}

impl RuleSource {
    /// The parenthesised source in issue texts: `Fine 4/4`, `override`,
    /// `net class Power`.
    pub fn describe(&self) -> String {
        match self {
            Self::Profile { name } => name.clone(),
            Self::Override => "project override".into(),
            Self::NetClass { class } => format!("net class {class}"),
            Self::ClassPair { a, b } => format!("net classes {a} / {b}"),
            Self::Region { name } => format!("region {name}"),
        }
    }

    /// The step of the resolution order, lowest first: profile 0,
    /// override 1, net class 2, class pair 3, region 4. A later step's
    /// value replaces an earlier one for widths and sizes; clearances take
    /// the largest value and report the step it came from.
    pub fn precedence(&self) -> u8 {
        match self {
            Self::Profile { .. } => 0,
            Self::Override => 1,
            Self::NetClass { .. } => 2,
            Self::ClassPair { .. } => 3,
            Self::Region { .. } => 4,
        }
    }
}

/// A resolved value with where it came from.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Resolved<T> {
    pub value: T,
    pub source: RuleSource,
}

/// One side of a resolved clearance: the object kind and its net's class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClearanceSide {
    pub object: CopperObject,
    pub class: Option<NetClassId>,
}

/// Everything a project says about its rules. Saved with the project.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProjectRules {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<current::CurrentRule>,
    /// The profile snapshot the project uses (switching replaces it);
    /// none until one is chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<RuleProfile>,
    /// Where the project's own rule set (its overrides, net classes and
    /// pairs) comes from, in the user's words ("From the KiCad project");
    /// none: set in this project. The fab profile still holds the fab
    /// limits (`rules.set_project_source`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// At most one per key, in [`RuleKey::all`] order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overrides: Vec<RuleOverride>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub net_classes: Vec<NetClass>,
    /// Explicit net-to-class assignments; they win over patterns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assignments: Vec<NetClassAssignment>,
    /// Name-pattern rules, evaluated in order; the first match assigns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patterns: Vec<NetClassPattern>,
    /// Class-to-class clearances (unordered pairs, `a <= b`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub class_clearances: Vec<ClassClearance>,
    /// Next [`NetClassId`]; ids are never reused.
    #[serde(default = "netclass::first_id")]
    pub next_class: u32,
    /// Differential pairs (`diff_pair.*`; [`signal`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diff_pairs: Vec<signal::DiffPair>,
    /// Length-matching groups (`length_group.*`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub length_groups: Vec<signal::LengthGroup>,
    /// Next [`signal::DiffPairId`]; ids are never reused.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub next_pair: u32,
    /// Next [`signal::LengthGroupId`]; ids are never reused.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub next_group: u32,
    /// Per-net confirmed electrical profiles (`rules.set_net_profile`, Slice P1).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub net_profiles: Vec<netclass::NetProfileOverride>,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl ProjectRules {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The project's profile, or `rules.no_fab_profile` for a tool or output
    /// that needs a default or a limit the profile sets.
    pub fn require(&self) -> Result<&RuleProfile> {
        self.profile.as_ref().ok_or_else(|| {
            Error::Invalid(
                "rules.no_fab_profile: this board has no fab profile; choose one (Board › Rules) \
                 before routing, filling or making production files"
                    .into(),
            )
        })
    }

    /// The effective rules: the profile with every override in place of
    /// its entry and its formulas evaluated after, the one resolution every
    /// check, tool default and output reads. With no profile,
    /// [`DesignRules::unset`].
    pub fn effective(&self) -> DesignRules {
        let Some(profile) = &self.profile else {
            return DesignRules::unset();
        };
        if self.overrides.is_empty() {
            return profile.rules().clone();
        }
        // Overrides are validated on entry, so the resolution succeeds; a
        // failure leaves the profile's own values.
        profile
            .resolve_with(&self.overrides)
            .unwrap_or_else(|_| profile.rules().clone())
    }

    /// The rules the land estimators read: [`Self::effective`]. Without a
    /// profile there are no margins to estimate lands with, so it refuses
    /// ([`Self::require`]).
    pub fn land_estimators(&self) -> Result<DesignRules> {
        self.require()?;
        Ok(self.effective())
    }

    /// These rules less the etch-hazard checks ([`EtchRules`]), which only
    /// checks read: what fill copper depends on, so a check threshold
    /// leaves fills fresh. Borrowed when no etch rule is set.
    pub fn without_checks(&self) -> std::borrow::Cow<'_, ProjectRules> {
        let etch = |k: RuleKey| matches!(k, RuleKey::CopperAngleMin | RuleKey::SliverWidthMin);
        let Some(profile) = &self.profile else {
            return std::borrow::Cow::Borrowed(self);
        };
        if profile.rules().etch.is_unset() && !self.overrides.iter().any(|o| etch(o.key)) {
            return std::borrow::Cow::Borrowed(self);
        }
        let mut rules = self.clone();
        rules.overrides.retain(|o| !etch(o.key));
        if let Some(p) = &mut rules.profile {
            // Zero (not checked) is in bounds for both, so neither fails;
            // each keeps its source, so the result is the same whatever the
            // checks were set to.
            for (key, zero) in [
                (RuleKey::CopperAngleMin, RuleValue::Angle(Angle::ZERO)),
                (RuleKey::SliverWidthMin, RuleValue::Length(Nm::ZERO)),
            ] {
                let source = p.active(key).map(|(_, s)| s.to_owned()).unwrap_or_default();
                let _ = p.set(key, RuleEntry::value(zero, &source));
            }
        }
        std::borrow::Cow::Owned(rules)
    }

    pub fn override_of(&self, key: RuleKey) -> Option<&RuleOverride> {
        let key = key.normalized();
        self.overrides.iter().find(|o| o.key.normalized() == key)
    }

    /// Where `key`'s effective value comes from (profile or override).
    pub fn source_of(&self, key: RuleKey) -> RuleSource {
        if self.override_of(key).is_some() {
            RuleSource::Override
        } else {
            RuleSource::Profile {
                name: self.profile_name(),
            }
        }
    }

    /// The profile's name, or "no fab profile".
    pub fn profile_name(&self) -> String {
        self.profile
            .as_ref()
            .map_or_else(|| "no fab profile".into(), |p| p.name.clone())
    }

    /// One effective rule with its source.
    pub fn resolve(&self, key: RuleKey) -> Resolved<RuleValue> {
        Resolved {
            value: key.get(&self.effective()),
            source: self.source_of(key),
        }
    }

    pub fn class(&self, id: NetClassId) -> Option<&NetClass> {
        self.net_classes.iter().find(|c| c.id == id)
    }

    /// Confirmed per-net electrical profile for `net`, if any (`rules.set_net_profile`).
    pub fn net_profile(&self, net: crate::ids::Id) -> Option<&ConfirmedElectrical> {
        self.net_profiles
            .iter()
            .find(|p| p.net == net)
            .map(|p| &p.profile)
    }

    /// The class of a net: its explicit assignment, else the first
    /// matching name pattern, else none. Never inferred from anything but
    /// these explicit entries.
    pub fn class_of(&self, net: crate::ids::Id, net_name: &str) -> Option<NetClassId> {
        self.assignments
            .iter()
            .find(|a| a.net == net)
            .map(|a| a.class)
            .or_else(|| self.pattern_class(net_name))
    }

    /// The class of the first name pattern matching `net_name`.
    pub fn pattern_class(&self, net_name: &str) -> Option<NetClassId> {
        self.patterns
            .iter()
            .find(|p| glob_matches(&p.pattern, net_name))
            .map(|p| p.class)
    }

    /// Numeric value of [`Self::clearance`] using an already-resolved
    /// `effective` rule set, avoiding repeated profile formula evaluation.
    pub fn clearance_value(
        &self,
        effective: &DesignRules,
        a: ClearanceSide,
        b: ClearanceSide,
    ) -> f64 {
        let mut best = effective.copper.clearance.get(a.object, b.object);
        let copper = CopperObject::is_copper;
        let fill = a.object == CopperObject::Fill || b.object == CopperObject::Fill;
        for side in [a, b] {
            if !copper(side.object) {
                continue;
            }
            if let Some(class) = side.class.and_then(|c| self.class(c))
                && let Some(mm) = class.clearance_for(fill)
                && mm > best
            {
                best = mm;
            }
        }
        if copper(a.object)
            && copper(b.object)
            && let (Some(ca), Some(cb)) = (a.class, b.class)
            && let Some(pair) = self.class_clearances.iter().find(|p| p.is(ca, cb))
            && pair.mm() > best
        {
            best = pair.mm();
        }
        best
    }

    /// The clearance between two objects of different nets: the largest
    /// of the effective object-pair value, each side's class clearance
    /// (copper objects only; its fill clearance, when set, if either
    /// object is a fill) and the class-pair matrix entry.
    pub fn clearance(&self, a: ClearanceSide, b: ClearanceSide) -> Resolved<f64> {
        let key = RuleKey::Clearance {
            a: a.object,
            b: b.object,
        };
        let mut best = Resolved {
            value: self.effective().copper.clearance.get(a.object, b.object),
            source: self.source_of(key),
        };
        let copper = CopperObject::is_copper;
        let fill = a.object == CopperObject::Fill || b.object == CopperObject::Fill;
        for side in [a, b] {
            if !copper(side.object) {
                continue;
            }
            if let Some(class) = side.class.and_then(|c| self.class(c))
                && let Some(mm) = class.clearance_for(fill)
                && mm > best.value
            {
                best = Resolved {
                    value: mm,
                    source: RuleSource::NetClass {
                        class: class.name.clone(),
                    },
                };
            }
        }
        if copper(a.object)
            && copper(b.object)
            && let (Some(ca), Some(cb)) = (a.class, b.class)
            && let Some(pair) = self.class_clearances.iter().find(|p| p.is(ca, cb))
            && pair.mm() > best.value
        {
            let name = |c| self.class(c).map_or_else(String::new, |c| c.name.clone());
            best = Resolved {
                value: pair.mm(),
                source: RuleSource::ClassPair {
                    a: name(ca),
                    b: name(cb),
                },
            };
        }
        best
    }

    /// The Route tool's width for a net of `class`, in mm.
    pub fn track_width(&self, class: Option<NetClassId>) -> Resolved<f64> {
        match class.and_then(|c| self.class(c)) {
            Some(c) if c.track_width_nm.is_some() => Resolved {
                value: c.track_width_nm.unwrap_or(Nm::ZERO).to_mm_f64(),
                source: RuleSource::NetClass {
                    class: c.name.clone(),
                },
            },
            _ => Resolved {
                value: self.effective().copper.track_width_default_nm.to_mm_f64(),
                source: self.source_of(RuleKey::TrackWidthDefault),
            },
        }
    }

    /// The default via (drill, diameter) in mm for a net of `class`.
    pub fn via_size(&self, class: Option<NetClassId>) -> Resolved<(f64, f64)> {
        let rules = self.effective();
        let base = (
            rules.holes.via_drill_default_nm.to_mm_f64(),
            rules.holes.via_diameter_default_nm.to_mm_f64(),
        );
        match class.and_then(|c| self.class(c)) {
            Some(c) if c.via_drill_nm.is_some() || c.via_diameter_nm.is_some() => Resolved {
                value: (
                    c.via_drill_nm.map_or(base.0, Nm::to_mm_f64),
                    c.via_diameter_nm.map_or(base.1, Nm::to_mm_f64),
                ),
                source: RuleSource::NetClass {
                    class: c.name.clone(),
                },
            },
            _ => Resolved {
                value: base,
                source: self.source_of(RuleKey::ViaDrillDefault),
            },
        }
    }

    /// Profile, overrides, effective rules, classes and pairs are within
    /// bounds and consistent (unique keys, existing class references).
    pub fn validate(&self) -> Result<()> {
        if let Some(rule) = &self.current {
            rule.validate()?;
        }
        let Some(profile) = &self.profile else {
            if !self.overrides.is_empty() {
                return Err(Error::Invalid(
                    "rules.no_fab_profile: overrides need a fab profile to depart from".into(),
                ));
            }
            netclass::validate(self)?;
            return signal::validate(self);
        };
        profile.validate()?;
        if self.overrides.len() > MAX_OVERRIDES {
            return Err(Error::Limit(format!(
                "rules.overrides: at most {MAX_OVERRIDES} overrides"
            )));
        }
        let mut seen = std::collections::BTreeSet::new();
        for o in &self.overrides {
            if !seen.insert(o.key.normalized()) {
                return Err(Error::Invalid(
                    "rules.duplicate_override: one override per rule".into(),
                ));
            }
            let mut probe = profile.rules().clone();
            o.key.set(&mut probe, o.value)?;
        }
        profile.resolve_with(&self.overrides)?.validate()?;
        netclass::validate(self)?;
        signal::validate(self)
    }

    /// Every net identity referenced by class assignments, differential pairs
    /// and length groups must name a live net in `live`.
    pub fn validate_nets(&self, live: &std::collections::BTreeSet<crate::ids::Id>) -> Result<()> {
        if self.assignments.is_empty()
            && self.diff_pairs.is_empty()
            && self.length_groups.is_empty()
            && self.net_profiles.is_empty()
        {
            return Ok(());
        }
        if let Some(a) = self.assignments.iter().find(|a| !live.contains(&a.net)) {
            return Err(Error::Invalid(format!(
                "net_class.assignment: net {} does not exist",
                a.net
            )));
        }
        if let Some(p) = self.net_profiles.iter().find(|p| !live.contains(&p.net)) {
            return Err(Error::Invalid(format!(
                "net_profile.net: net {} does not exist",
                p.net
            )));
        }
        for pair in &self.diff_pairs {
            if !live.contains(&pair.positive) || !live.contains(&pair.negative) {
                return Err(Error::Invalid(format!(
                    "diff_pair.net: differential pair '{}' references a missing net",
                    pair.name
                )));
            }
        }
        for group in &self.length_groups {
            if let Some(net) = group.nets.iter().find(|n| !live.contains(n)) {
                return Err(Error::Invalid(format!(
                    "length_group.net: length group '{}' references missing net {net}",
                    group.name
                )));
            }
        }
        Ok(())
    }
}

/// Every design-rule and net-class mutation. Each is one undo step and
/// leaves the project unchanged on failure; a command that changes
/// nothing (the same profile again, an override to its current value) is
/// no undo step.
///
/// Each command's documentation gives an example of its `params`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "command", content = "params", deny_unknown_fields)]
pub enum RulesCommand {
    /// Snapshot a sourced IPC-2152 table supplied by the person or a library and the allowed rise.
    /// Sparksmith ships no current curves. Null clears the rule.
    #[serde(rename = "rules.set_tie_current")]
    SetTieCurrent { rule: Option<current::CurrentRule> },
    /// Replace the project's profile snapshot (or choose the first).
    /// `profile` is a profile id from `rules.fab_profiles` (the user's
    /// library, a shipped one or the board's own), or a whole profile
    /// file's `profile` object with its source. `options` chooses its
    /// manufacturing options (option id → choice id, as `rules.fab_profiles`
    /// lists them) in the same step. `keep_overrides` keeps the project
    /// overrides, which must still give valid rules on the new profile
    /// (`rules.override_conflict` otherwise); without it they are dropped.
    /// The board's manufacturing choices carry over where the new profile
    /// offers the same option and choice ids and `options` does not name
    /// it; its other options take its own choice (a file's defaults). When
    /// a choice orders outer copper, the stackup's outer foils follow it
    /// in the same step. Preview with `rules.preview_fab_profile`. Example:
    /// `{"profile":"pcbway-4-layer","options":{"limits":"minimum"}}`.
    #[serde(rename = "rules.set_fab_profile")]
    SetProfile {
        profile: ProfileChoice,
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        options: std::collections::BTreeMap<String, String>,
        #[serde(default)]
        keep_overrides: bool,
    },
    /// Choose manufacturing options of the board's profile. `options` maps
    /// option id → choice id, as `rules.effective` lists them; options not
    /// named keep their choice. The limits become those the profile gives for the
    /// choices; overrides are kept and must stay valid
    /// (`rules.override_conflict`). A copper weight choice also sets the
    /// stackup's outer foils, in the same undo step. An option that follows
    /// a board setting (`follows`, the solder mask colour) is refused
    /// (`rules.fab_option_follows_board`): `layout.set_fabrication` sets
    /// the colour and the option follows. Preview with
    /// `rules.preview_fab_options`. Example: `{"options":{"limits":"minimum"}}`.
    #[serde(rename = "rules.set_fab_options")]
    SetOptions {
        options: std::collections::BTreeMap<String, String>,
    },
    /// Set (or replace) the project override of one rule. The value's kind
    /// must match the rule (`rules.value_kind`) and the effective rules
    /// must stay valid (`rules.bounds`). An override equal to the profile
    /// value is kept: it pins the value across profile switches. An
    /// override of a formula's rule replaces the formula; formulas that
    /// name the rule follow the override. Example:
    /// `{"key":{"rule":"clearance","a":"track","b":"via"},"value":{"kind":"length","value":0.15}}`.
    #[serde(rename = "rules.set_override")]
    SetOverride { key: RuleKey, value: RuleValue },
    /// Drop the project override of one rule (back to the profile value).
    /// Example: `{"key":{"rule":"mask_web_min"}}`.
    #[serde(rename = "rules.clear_override")]
    ClearOverride { key: RuleKey },
    /// Say where the project's own rule set comes from.
    ///
    /// `None` means set in this project; at most 256 bytes:
    /// `{"source":"From the KiCad project"}`.
    #[serde(rename = "rules.set_project_source")]
    SetProjectSource {
        #[serde(default)]
        source: Option<String>,
    },
    /// Add a net class; the outcome names it (`Outcome::NetClassAdded`).
    #[serde(rename = "net_class.add")]
    AddNetClass { class: NetClassSpec },
    /// Replace one class's values (its id stays).
    #[serde(rename = "net_class.edit")]
    EditNetClass { class: NetClass },
    /// Delete a class with its assignments, patterns and pairs.
    #[serde(rename = "net_class.delete")]
    DeleteNetClass { class: NetClassId },
    /// Assign nets to a class explicitly (`None`: remove the explicit
    /// assignment, so patterns apply again).
    #[serde(rename = "net_class.assign")]
    AssignNets {
        nets: Vec<crate::ids::Id>,
        class: Option<NetClassId>,
    },
    /// Replace the ordered name-pattern rules.
    #[serde(rename = "net_class.set_patterns")]
    SetPatterns { patterns: Vec<NetClassPattern> },
    /// Set (`Some`) or remove (`None`) a class-to-class clearance. With
    /// `isolation`, it is an electrical separation the design requires,
    /// which also holds between the pads of one footprint; otherwise it is
    /// fab spacing, which a footprint's own pad spacing is exempt from
    /// ([`netclass::ClassClearance`]).
    #[serde(rename = "net_class.set_clearance")]
    SetClassClearance {
        a: NetClassId,
        b: NetClassId,
        nm: Option<Nm>,
        #[serde(default)]
        isolation: bool,
    },
    /// Make two nets a differential pair with an explicit polarity; the
    /// outcome names it (`Outcome::DiffPairAdded`). A net is in at most
    /// one pair. `diff_pair.suggest` proposes pairs from net names.
    #[serde(rename = "diff_pair.add")]
    AddDiffPair { pair: signal::DiffPairSpec },
    /// Replace one pair's name or nets (its id stays).
    #[serde(rename = "diff_pair.edit")]
    EditDiffPair { pair: signal::DiffPair },
    /// Delete a pair; length groups drop it (and a group left empty goes).
    #[serde(rename = "diff_pair.delete")]
    DeleteDiffPair { pair: signal::DiffPairId },
    /// Add a length-matching group; the outcome names it
    /// (`Outcome::LengthGroupAdded`).
    #[serde(rename = "length_group.add")]
    AddLengthGroup { group: signal::LengthGroupSpec },
    /// Replace one group's values (its id stays).
    #[serde(rename = "length_group.edit")]
    EditLengthGroup { group: signal::LengthGroup },
    /// Delete a length group.
    #[serde(rename = "length_group.delete")]
    DeleteLengthGroup { group: signal::LengthGroupId },
    /// Set (`Some`) or clear (`None`) a net's confirmed electrical profile.
    #[serde(rename = "rules.set_net_profile")]
    SetNetProfile {
        net: crate::ids::Id,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<ConfirmedElectrical>,
    },
}

impl RulesCommand {
    /// `rules.set_fab_profile` to the whole `profile`, choosing no options.
    pub fn set_profile(profile: RuleProfile, keep_overrides: bool) -> Self {
        Self::SetProfile {
            profile: ProfileChoice::Profile(Box::new(profile)),
            options: std::collections::BTreeMap::new(),
            keep_overrides,
        }
    }
}

// A new command chooses its permission class here.
declare_entries!(RulesCommand in rules {
    SetTieCurrent "rules.set_tie_current" Edit "Set the tie current rating",
    SetProfile "rules.set_fab_profile" Edit "Set the fab profile",
    SetOptions "rules.set_fab_options" Edit "Choose fab profile options",
    SetOverride "rules.set_override" Edit "Override a rule",
    ClearOverride "rules.clear_override" Edit "Clear a rule override",
    SetProjectSource "rules.set_project_source" Edit "Name the project rules' source",
    AddNetClass "net_class.add" Edit "Add a net class" [returns(net_class_added)],
    EditNetClass "net_class.edit" Edit "Edit a net class",
    DeleteNetClass "net_class.delete" Edit "Delete a net class",
    AssignNets "net_class.assign" Edit "Assign nets to a class",
    SetPatterns "net_class.set_patterns" Edit "Set net class patterns",
    SetClassClearance "net_class.set_clearance" Edit "Set a class-to-class clearance",
    AddDiffPair "diff_pair.add" Edit "Add a differential pair" [in layout, returns(diff_pair_added)],
    EditDiffPair "diff_pair.edit" Edit "Edit a differential pair" [in layout],
    DeleteDiffPair "diff_pair.delete" Edit "Delete a differential pair" [in layout],
    AddLengthGroup "length_group.add" Edit "Add a length group" [in layout, returns(length_group_added)],
    EditLengthGroup "length_group.edit" Edit "Edit a length group" [in layout],
    DeleteLengthGroup "length_group.delete" Edit "Delete a length group" [in layout],
    SetNetProfile "rules.set_net_profile" Edit "Set a net's confirmed electrical profile",
});

/// Apply one rules command. On failure `rules` is unchanged. Net
/// existence of `AssignNets` is the caller's check (the engine's, which
/// sees nets). Returns the class `AddNetClass` created; see
/// [`apply_added`] for what the pair and group commands create.
pub fn apply(rules: &mut ProjectRules, command: RulesCommand) -> Result<Option<NetClassId>> {
    Ok(match apply_added(rules, command)? {
        Some(signal::Added::Class(class)) => Some(class),
        _ => None,
    })
}

/// [`apply`], returning whatever the command created: a class, a pair or
/// a length group. Whether a pair's or group's nets exist is the layout
/// validation's check.
pub fn apply_added(
    rules: &mut ProjectRules,
    command: RulesCommand,
) -> Result<Option<signal::Added>> {
    let mut next = rules.clone();
    let added = apply_to(&mut next, command)?;
    *rules = next;
    Ok(added)
}

fn apply_to(rules: &mut ProjectRules, command: RulesCommand) -> Result<Option<signal::Added>> {
    let mut added = None;
    match command {
        command @ (RulesCommand::AddDiffPair { .. }
        | RulesCommand::EditDiffPair { .. }
        | RulesCommand::DeleteDiffPair { .. }
        | RulesCommand::AddLengthGroup { .. }
        | RulesCommand::EditLengthGroup { .. }
        | RulesCommand::DeleteLengthGroup { .. }) => added = signal::apply(rules, command)?,
        RulesCommand::SetProfile {
            profile,
            options,
            keep_overrides,
        } => {
            let profile = profile.resolve(rules)?;
            let (profile, _) = carry_choices(rules, profile, &options)?;
            set_profile(rules, profile, keep_overrides)?;
            return Ok(None);
        }
        RulesCommand::SetOptions { options } => {
            let profile = with_options(rules, &options)?;
            set_profile(rules, profile, true)?;
            return Ok(None);
        }
        RulesCommand::SetOverride { key, value } => {
            let key = key.normalized();
            rules.overrides.retain(|o| o.key.normalized() != key);
            rules.overrides.push(RuleOverride { key, value });
            let order = RuleKey::all();
            rules
                .overrides
                .sort_by_key(|o| order.iter().position(|k| *k == o.key));
        }
        RulesCommand::SetTieCurrent { rule } => {
            if let Some(r) = &rule {
                r.validate()?;
            }
            rules.current = rule;
        }
        RulesCommand::SetProjectSource { source } => {
            let source = source
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            if source.as_ref().is_some_and(|s| s.len() > MAX_PROFILE_TEXT) {
                return Err(Error::Limit(format!(
                    "rules.project_source: at most {MAX_PROFILE_TEXT} bytes"
                )));
            }
            rules.source = source;
        }
        RulesCommand::ClearOverride { key } => {
            let key = key.normalized();
            let before = rules.overrides.len();
            rules.overrides.retain(|o| o.key.normalized() != key);
            if rules.overrides.len() == before {
                return Err(Error::NotFound(format!(
                    "rules.no_override: {} has no project override",
                    key.label()
                )));
            }
        }
        other => added = netclass::apply(rules, other)?.map(signal::Added::Class),
    }
    rules.validate()?;
    Ok(added)
}

/// The board's profile with `options` chosen (`rules.set_fab_options`):
/// `rules.no_fab_profile` without one, `rules.fab_option` for an option or
/// choice it does not offer.
pub fn with_options(
    rules: &ProjectRules,
    options: &std::collections::BTreeMap<String, String>,
) -> Result<RuleProfile> {
    rules.require()?.with_choices(options)
}

/// One manufacturing choice as a profile switch's review lists it.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct ChoiceNote {
    pub option: String,
    pub choice: String,
    /// "Solder mask colour: Black or white".
    pub label: String,
}

/// What a profile switch does with the board's manufacturing choices.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct ChoiceCarry {
    /// Choices the board keeps: the new profile offers the same option
    /// id with the same choice id.
    pub kept: Vec<ChoiceNote>,
    /// The new profile's other options, at its own choice (a file's
    /// default).
    pub reset: Vec<ChoiceNote>,
    /// The choices the switch names (`options`).
    pub chosen: Vec<ChoiceNote>,
}

/// `profile` (switched to by `rules.set_fab_profile`) with `options`
/// chosen and the board's current choices carried over where it offers
/// the same option and choice ids and `options` does not name it; its
/// other options keep the profile's own choice (from a file, its
/// defaults). An option or choice `options` names that the profile does
/// not offer is refused (`rules.fab_option`). Without a profile on the
/// board nothing is carried, and only the named choices are listed.
pub fn carry_choices(
    rules: &ProjectRules,
    profile: RuleProfile,
    options: &std::collections::BTreeMap<String, String>,
) -> Result<(RuleProfile, ChoiceCarry)> {
    let carried: std::collections::BTreeMap<String, String> = match &rules.profile {
        Some(current) => profile
            .options()
            .iter()
            .filter(|o| !options.contains_key(&o.id) && o.follows.is_none())
            .filter_map(|o| {
                let choice = current.chosen().get(&o.id)?;
                o.choice(choice).map(|_| (o.id.clone(), choice.clone()))
            })
            .collect(),
        None => std::collections::BTreeMap::new(),
    };
    let mut chosen = carried.clone();
    chosen.extend(options.iter().map(|(o, c)| (o.clone(), c.clone())));
    let profile = profile.with_choices(&chosen)?;
    let mut carry = ChoiceCarry::default();
    // An option that follows a board setting is not carried or reset: the
    // board's setting chooses it.
    for o in profile.options().iter().filter(|o| o.follows.is_none()) {
        let note = ChoiceNote {
            option: o.id.clone(),
            choice: profile.chosen().get(&o.id).cloned().unwrap_or_default(),
            label: format!("{}: {}", o.name, profile.choice_name(&o.id)),
        };
        if options.contains_key(&o.id) {
            carry.chosen.push(note);
        } else if carried.contains_key(&o.id) {
            carry.kept.push(note);
        } else if rules.profile.is_some() {
            carry.reset.push(note);
        }
    }
    Ok((profile, carry))
}

/// `rules.set_fab_profile`: the profile itself must be valid and kept
/// overrides must leave valid effective rules (the error names the
/// overrides to clear first).
fn set_profile(rules: &mut ProjectRules, profile: RuleProfile, keep_overrides: bool) -> Result<()> {
    profile.validate()?;
    let mut next = rules.clone();
    let name = profile.name.clone();
    let checked = profile.resolve_with(if keep_overrides { &next.overrides } else { &[] });
    next.profile = Some(profile);
    if !keep_overrides {
        next.overrides.clear();
    }
    if let Err(error) = checked.and_then(|r| r.validate()) {
        let keys: Vec<String> = next.overrides.iter().map(|o| o.key.label()).collect();
        return Err(Error::Invalid(format!(
            "rules.override_conflict: keeping the overrides ({}) on {name} gives invalid rules: {error}",
            keys.join(", "),
        )));
    }
    next.validate()?;
    *rules = next;
    Ok(())
}

/// One row of the Design rules panel and `rules.effective`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct RuleRow {
    pub key: RuleKey,
    pub group: RuleGroup,
    pub label: String,
    /// The profile snapshot's value.
    pub profile: RuleValue,
    /// The profile's formula for this rule, if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formula: Option<String>,
    /// Where the profile's value comes from ("" for the profile's source).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub value_source: String,
    /// The effective value (override or profile).
    pub value: RuleValue,
    pub source: RuleSource,
}

/// `rules.effective`: the profile, every rule row and the net classes.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct RulesReport {
    /// The profile's id, name, source and drill-file reading; none when
    /// the project has no profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<ProfileSummary>,
    pub effective: DesignRules,
    pub rows: Vec<RuleRow>,
    pub net_classes: Vec<NetClass>,
    pub assignments: Vec<NetClassAssignment>,
    pub patterns: Vec<NetClassPattern>,
    pub class_clearances: Vec<ClassClearance>,
}

/// One fab profile as `rules.fab_profiles` lists it: what choosing it with
/// `rules.set_fab_profile` takes, without its rules or sources.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct ProfileBrief {
    pub id: String,
    pub name: String,
    /// Its fabricator's record id, when it names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fabricator: Option<String>,
    /// The board's own profile (its snapshot), listed first.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub board: bool,
    /// Its manufacturing options with their choices and defaults.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<OptionBrief>,
    /// The board's choice of each option; listed for the board's profile.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub chosen: std::collections::BTreeMap<String, String>,
}

/// A manufacturing option without its source.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct OptionBrief {
    pub id: String,
    pub name: String,
    pub default: String,
    pub choices: Vec<FabChoice>,
    /// The board setting that chooses it; `rules.set_fab_options` does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follows: Option<BoardSetting>,
}

impl ProfileBrief {
    /// `profile` listed; `board` when it is the board's own.
    pub fn of(profile: &RuleProfile, board: bool) -> Self {
        Self {
            id: profile.id.clone(),
            name: profile.name.clone(),
            fabricator: profile.fabricator.clone(),
            board,
            options: profile
                .options()
                .iter()
                .map(|o| OptionBrief {
                    id: o.id.clone(),
                    name: o.name.clone(),
                    default: o.default.clone(),
                    choices: o.choices.clone(),
                    follows: o.follows,
                })
                .collect(),
            chosen: if board {
                profile.chosen().clone()
            } else {
                std::collections::BTreeMap::new()
            },
        }
    }
}

/// A profile's identity, source and manufacturing options, without its
/// rules.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct ProfileSummary {
    pub id: String,
    pub name: String,
    pub source: ProfileSource,
    pub drill_files: DrillFiles,
    /// The manufacturing options it offers (`rules.set_fab_options`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<FabOption>,
    /// The board's choice of each option (option id → choice id).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub chosen: std::collections::BTreeMap<String, String>,
}

impl ProfileSummary {
    pub fn of(profile: &RuleProfile) -> Self {
        Self {
            id: profile.id.clone(),
            name: profile.name.clone(),
            source: profile.source.clone(),
            drill_files: profile.drill_files.clone(),
            options: profile.options().to_vec(),
            chosen: profile.chosen().clone(),
        }
    }
}

pub fn report(rules: &ProjectRules) -> RulesReport {
    let effective = rules.effective();
    let unset = DesignRules::unset();
    let rows = RuleKey::all()
        .into_iter()
        .map(|key| {
            let entry = rules.profile.as_ref().and_then(|p| p.active(key));
            RuleRow {
                key,
                group: key.group(),
                label: key.label(),
                profile: key.get(rules.profile.as_ref().map_or(&unset, |p| p.rules())),
                formula: entry.as_ref().and_then(|(setting, _)| match setting {
                    Setting::Formula(f) => Some(f.clone()),
                    Setting::Value(_) => None,
                }),
                value_source: entry.map(|(_, s)| s.to_owned()).unwrap_or_default(),
                value: key.get(&effective),
                source: rules.source_of(key),
            }
        })
        .collect();
    RulesReport {
        profile: rules.profile.as_ref().map(ProfileSummary::of),
        effective,
        rows,
        net_classes: rules.net_classes.clone(),
        assignments: rules.assignments.clone(),
        patterns: rules.patterns.clone(),
        class_clearances: rules.class_clearances.clone(),
    }
}

/// One rule whose effective value a profile switch changes.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct RuleChange {
    pub key: RuleKey,
    pub label: String,
    pub from: RuleValue,
    pub to: RuleValue,
}

/// `rules.preview_fab_profile`: what switching would change, without changing
/// the document. Issue rows are the board issues that would appear or go.
/// A switch `rules.set_fab_profile` would refuse is still previewed: the rule
/// changes are listed, `refusal` holds the reason and the issue lists stay
/// empty.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct ProfileImpact {
    /// Every rule whose effective value changes, in [`RuleKey::all`] order.
    pub changes: Vec<RuleChange>,
    /// Project overrides the switch drops (`keep_overrides: false`).
    pub dropped_overrides: Vec<RuleKey>,
    /// Titles of issues the switch would add (one per added issue).
    pub new_issues: Vec<String>,
    /// Titles of issues the switch would resolve (one per resolved issue).
    pub resolved_issues: Vec<String>,
    /// Issues the switch keeps but makes measurably worse: the title it
    /// would have, then each number before and after ("… (positive
    /// 1.556 mm → 30.456 mm)").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worse_issues: Vec<String>,
    /// The board's manufacturing choices the switch keeps, and the new
    /// profile's options it sets to their defaults (empty when only
    /// choices change, `rules.preview_fab_options`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept_choices: Vec<ChoiceNote>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reset_choices: Vec<ChoiceNote>,
    /// The choices the switch names (`options`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chosen_choices: Vec<ChoiceNote>,
    /// The outer copper foil change the choices order (nm, top foil
    /// before → after): the stackup follows the copper weight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outer_copper_nm: Option<(Nm, Nm)>,
    /// Why `rules.set_fab_profile` would refuse this switch; `None` when it
    /// would succeed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
}

/// The rules a switch would give and why `rules.set_fab_profile` would refuse
/// it (then the candidate is the unvalidated result, for listing changes).
pub fn preview_candidate(
    rules: &ProjectRules,
    profile: &RuleProfile,
    keep_overrides: bool,
) -> (ProjectRules, Option<String>) {
    let mut candidate = rules.clone();
    match set_profile(&mut candidate, profile.clone(), keep_overrides) {
        Ok(()) => (candidate, None),
        Err(error) => {
            candidate.profile = Some(profile.clone());
            if !keep_overrides {
                candidate.overrides.clear();
            }
            (candidate, Some(error.to_string()))
        }
    }
}

/// One issue as a switch review compares it: its identity (finding code
/// and objects), its title and what its check measured.
pub type IssueRow = (String, String, Vec<crate::diagnostics::Measured>);

/// Fill `impact`'s issue lists from the issues before and after a switch.
/// An issue is matched by identity, not its title, so a text that only
/// names a new value is neither added nor resolved; repeated identities
/// count. A matched issue whose measured numbers the old ones would not
/// accept (as a waiver of the old numbers would not) is worse: each such
/// number is told as `change` words it, before and after.
pub fn diff_issues(
    impact: &mut ProfileImpact,
    before: impl IntoIterator<Item = IssueRow>,
    after: impl IntoIterator<Item = IssueRow>,
    change: impl Fn(&crate::diagnostics::Measured, &crate::diagnostics::Measured) -> String,
) {
    use std::collections::BTreeMap;
    let mut left: BTreeMap<String, Vec<(String, Vec<crate::diagnostics::Measured>)>> =
        BTreeMap::new();
    for (id, title, measured) in before {
        left.entry(id).or_default().push((title, measured));
    }
    for (id, title, measured) in after {
        match left.get_mut(&id).and_then(|rows| rows.pop()) {
            Some((_, was)) => {
                let worse: Vec<String> = measured
                    .iter()
                    .filter_map(|now| {
                        let old = was.iter().find(|old| old.alike(now))?;
                        (!old.accepts(now)).then(|| change(old, now))
                    })
                    .collect();
                if !worse.is_empty() {
                    impact
                        .worse_issues
                        .push(format!("{title} ({})", worse.join(", ")));
                }
            }
            None => impact.new_issues.push(title),
        }
    }
    impact
        .resolved_issues
        .extend(left.into_values().flatten().map(|(title, _)| title));
}

/// The rule changes of switching `rules` to `candidate` (issue lists are
/// filled by the engine, which can run the checks).
pub fn rule_changes(rules: &ProjectRules, candidate: &ProjectRules) -> ProfileImpact {
    let (before, after) = (rules.effective(), candidate.effective());
    let changes = RuleKey::all()
        .into_iter()
        .filter_map(|key| {
            let (from, to) = (key.get(&before), key.get(&after));
            (from != to).then(|| RuleChange {
                key,
                label: key.label(),
                from,
                to,
            })
        })
        .collect();
    let dropped_overrides = rules
        .overrides
        .iter()
        .filter(|o| candidate.override_of(o.key).is_none())
        .map(|o| o.key)
        .collect();
    ProfileImpact {
        changes,
        dropped_overrides,
        new_issues: Vec::new(),
        resolved_issues: Vec::new(),
        worse_issues: Vec::new(),
        kept_choices: Vec::new(),
        reset_choices: Vec::new(),
        chosen_choices: Vec::new(),
        outer_copper_nm: None,
        refusal: None,
    }
}

/// A pad connection's name in profile files and formulas.
pub fn connection_name(c: PadConnection) -> &'static str {
    match c {
        PadConnection::Solid => "solid",
        PadConnection::Thermal => "thermal",
        PadConnection::None => "none",
    }
}

/// The pad connection [`connection_name`] gives `name`.
pub fn connection_from_name(name: &str) -> Option<PadConnection> {
    [
        PadConnection::Solid,
        PadConnection::Thermal,
        PadConnection::None,
    ]
    .into_iter()
    .find(|c| connection_name(*c) == name)
}

/// A clearance object's name in rule names.
fn object_name(o: CopperObject) -> &'static str {
    match o {
        CopperObject::Track => "track",
        CopperObject::Pad => "pad",
        CopperObject::Via => "via",
        CopperObject::Fill => "fill",
        CopperObject::BoardEdge => "board_edge",
        CopperObject::ViaHole => "via_hole",
        CopperObject::PthHole => "pth_hole",
        CopperObject::NpthHole => "npth_hole",
    }
}

/// `mm` without trailing zeros (`0.1`, `0.15`).
fn trim(mm: f64) -> String {
    let text = format!("{mm:.4}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

#[cfg(any(test, feature = "test-fixtures"))]
pub mod fixtures;
#[cfg(test)]
mod tests;
