//! Board vias: plated holes that join a net's copper across layers. Data
//! only; placement rules and checks live in `layout::via`.
use super::{CopperLayer, Layer};
use crate::geometry::Point;
use crate::ids::Id;
pub use crate::rules::ViaFill;
use crate::units::{Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The copper layers a via's barrel joins.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ViaSpan {
    /// Drilled through the whole board; joins every copper layer.
    #[default]
    Through,
    /// Blind via joining an outer surface layer (`Top` or `Bottom`) to an
    /// inner copper layer.
    Blind {
        start_layer: CopperLayer,
        end_layer: CopperLayer,
    },
    /// Buried via joining two strictly inner copper layers.
    Buried {
        start_layer: CopperLayer,
        end_layer: CopperLayer,
    },
    /// Laser-drilled microvia spanning a single adjacent dielectric gap
    /// between consecutive copper layers (optionally stacked).
    Microvia {
        start_layer: CopperLayer,
        end_layer: CopperLayer,
    },
}

impl ViaSpan {
    /// Whether this span drills through the full stackup.
    pub const fn is_through(self) -> bool {
        matches!(self, Self::Through)
    }

    /// Whether this span is a laser-drilled microvia.
    pub const fn is_microvia(self) -> bool {
        matches!(self, Self::Microvia { .. })
    }

    /// The explicit endpoint layers of a non-through span; `None` for
    /// [`Self::Through`].
    pub const fn endpoints(self) -> Option<(CopperLayer, CopperLayer)> {
        match self {
            Self::Through => None,
            Self::Blind {
                start_layer,
                end_layer,
            }
            | Self::Buried {
                start_layer,
                end_layer,
            }
            | Self::Microvia {
                start_layer,
                end_layer,
            } => Some((start_layer, end_layer)),
        }
    }

    /// Mutable access to a non-through span's endpoint layers (for stackup
    /// restacking).
    pub fn endpoints_mut(&mut self) -> Option<[&mut CopperLayer; 2]> {
        match self {
            Self::Through => None,
            Self::Blind {
                start_layer,
                end_layer,
            }
            | Self::Buried {
                start_layer,
                end_layer,
            }
            | Self::Microvia {
                start_layer,
                end_layer,
            } => Some([start_layer, end_layer]),
        }
    }

    /// Ordered `(lo, hi)` copper layer indices in `layers` (top to bottom)
    /// that this span covers; `None` when an endpoint is missing or invalid.
    pub fn layer_indices(self, layers: &[CopperLayer]) -> Option<(usize, usize)> {
        if layers.len() < 2 {
            return None;
        }
        match self {
            Self::Through => Some((0, layers.len() - 1)),
            other => {
                let (a, b) = other.endpoints()?;
                let ia = layers.iter().position(|l| *l == a)?;
                let ib = layers.iter().position(|l| *l == b)?;
                (ia != ib).then_some((ia.min(ib), ia.max(ib)))
            }
        }
    }

    /// Whether this span includes copper on `layer` of `layers`.
    pub fn includes(self, layer: CopperLayer, layers: &[CopperLayer]) -> bool {
        match self {
            Self::Through => layers.contains(&layer),
            other => {
                let (Some((lo, hi)), Some(at)) = (
                    other.layer_indices(layers),
                    layers.iter().position(|l| *l == layer),
                ) else {
                    return false;
                };
                (lo..=hi).contains(&at)
            }
        }
    }

    /// Bitmask of copper layers (index `0..layers.len().min(64)`) spanned by
    /// this via.
    pub fn copper_mask(self, layers: &[CopperLayer]) -> u64 {
        let Some((lo, hi)) = self.layer_indices(layers) else {
            return 0;
        };
        let mut mask = 0u64;
        for idx in lo..=hi.min(63) {
            mask |= 1u64 << idx;
        }
        mask
    }

    /// Bitmask of dielectric gaps (`lo..hi`, where gap `k` separates copper
    /// `k` and `k + 1`) drilled through by this via. Two coaxially stacked
    /// microvias (`L1-L2` and `L2-L3`) have disjoint dielectric masks while
    /// sharing copper layer `L2`.
    pub fn dielectric_mask(self, layers: &[CopperLayer]) -> u64 {
        let Some((lo, hi)) = self.layer_indices(layers) else {
            return 0;
        };
        let mut mask = 0u64;
        for gap in lo..hi.min(64) {
            mask |= 1u64 << gap;
        }
        mask
    }

    /// Whether this span physically touches at least one outer layer without
    /// spanning the full board.
    pub fn is_blind(self, layers: &[CopperLayer]) -> bool {
        let Some((lo, hi)) = self.layer_indices(layers) else {
            return matches!(self, Self::Blind { .. });
        };
        let last = layers.len() - 1;
        match self {
            Self::Through => false,
            Self::Blind { .. } => true,
            Self::Buried { .. } => false,
            Self::Microvia { .. } => (lo == 0 || hi == last) && !(lo == 0 && hi == last),
        }
    }

    /// Whether this span lies strictly between inner copper layers.
    pub fn is_buried(self, layers: &[CopperLayer]) -> bool {
        let Some((lo, hi)) = self.layer_indices(layers) else {
            return matches!(self, Self::Buried { .. });
        };
        let last = layers.len() - 1;
        match self {
            Self::Through => false,
            Self::Buried { .. } => true,
            Self::Blind { .. } => false,
            Self::Microvia { .. } => lo > 0 && hi < last,
        }
    }

    /// Human-readable label ("Through", "Top to Inner 1 (blind)", etc.).
    pub fn label(self) -> String {
        match self {
            Self::Through => "Through".to_owned(),
            Self::Blind {
                start_layer,
                end_layer,
            } => format!("{} to {} (blind)", start_layer.name(), end_layer.name()),
            Self::Buried {
                start_layer,
                end_layer,
            } => format!("{} to {} (buried)", start_layer.name(), end_layer.name()),
            Self::Microvia {
                start_layer,
                end_layer,
            } => format!("{} to {} (microvia)", start_layer.name(), end_layer.name()),
        }
    }
}

/// Which outer board sides cover a via with soldermask.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum ViaTenting {
    #[default]
    None,
    Top,
    Bottom,
    Both,
}

impl ViaTenting {
    pub const ALL: [Self; 4] = [Self::None, Self::Top, Self::Bottom, Self::Both];

    pub const fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    /// Whether soldermask covers the via on `side`.
    pub const fn covers(self, side: Layer) -> bool {
        matches!(
            (self, side),
            (Self::Both, _) | (Self::Top, Layer::Top) | (Self::Bottom, Layer::Bottom)
        )
    }

    /// Stored identifier (`"none"`, `"top"`, `"bottom"`, `"both"`).
    pub const fn id(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Top => "top",
            Self::Bottom => "bottom",
            Self::Both => "both",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "none" => Some(Self::None),
            "top" => Some(Self::Top),
            "bottom" => Some(Self::Bottom),
            "both" => Some(Self::Both),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "Untented",
            Self::Top => "Tented top",
            Self::Bottom => "Tented bottom",
            Self::Both => "Tented both sides",
        }
    }
}

/// Controlled-depth backdrill removing an unused stub from a through via.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct ViaBackdrill {
    pub from_side: Layer,
    pub stop_layer: CopperLayer,
    pub drill_nm: Nm,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_stub_nm: Option<Nm>,
}

/// A plated via on the board, a document object with its own identity.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Via {
    pub id: Id,
    pub net: Id,
    pub position: PointNm,
    /// Finished drill diameter in nanometres.
    pub drill_nm: Nm,
    /// Annular pad diameter in nanometres on every layer the via joins.
    pub diameter_nm: Nm,
    #[serde(default)]
    pub span: ViaSpan,
    /// Which board sides cover the via with soldermask.
    #[serde(default, skip_serializing_if = "ViaTenting::is_none")]
    pub tenting: ViaTenting,
    /// What closes its hole, whatever covers it.
    #[serde(default, skip_serializing_if = "ViaFill::is_none")]
    pub fill: ViaFill,
    /// Optional controlled-depth backdrill to remove an unused via stub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backdrill: Option<ViaBackdrill>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub locked: bool,
}

impl Via {
    /// Position in millimetres for computation.
    pub fn position_mm(&self) -> Point {
        self.position.to_mm_f64()
    }

    /// Finished drill diameter in millimetres.
    pub fn drill_mm(&self) -> f64 {
        self.drill_nm.to_mm_f64()
    }

    /// Annular pad diameter in millimetres.
    pub fn diameter_mm(&self) -> f64 {
        self.diameter_nm.to_mm_f64()
    }

    /// Whether soldermask covers this via on `side`.
    pub fn is_tented_on(&self, side: Layer) -> bool {
        self.tenting.covers(side)
    }

    /// Whether the via has copper on `layer` of a board with `layers`
    /// (top to bottom).
    pub fn on(&self, layer: CopperLayer, layers: &[CopperLayer]) -> bool {
        self.span.includes(layer, layers)
    }

    /// Annular ring width in mm.
    pub fn annular_ring(&self) -> f64 {
        (self.diameter_mm() - self.drill_mm()) / 2.0
    }

    /// The soldermask opening's diameter in mm over an open (untented)
    /// via: its ring grown on every side by `expansion`, the effective
    /// rules' `mask.expansion`. The Gerber mask and the 3D mask both read
    /// it.
    pub fn mask_opening(&self, expansion: f64) -> f64 {
        self.diameter_mm() + 2.0 * expansion
    }
}
