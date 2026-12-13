//! Board vias: plated holes that join a net's copper across layers. Data
//! only; placement rules and checks live in `layout::via`.
use super::CopperLayer;
use crate::geometry::Point;
use crate::ids::Id;
pub use crate::rules::ViaFill;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The copper layers a via's barrel joins.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ViaSpan {
    /// Drilled through the whole board; joins every copper layer.
    #[default]
    Through,
    /// Legacy/general layer-pair span joining `from` to `to` (blind when one
    /// is outer, buried when both are inner).
    Between { from: CopperLayer, to: CopperLayer },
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
            Self::Between { from, to } => Some((from, to)),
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
            Self::Between { from, to } => Some([from, to]),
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
            Self::Between { .. } | Self::Microvia { .. } => {
                (lo == 0 || hi == last) && !(lo == 0 && hi == last)
            }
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
            Self::Between { .. } | Self::Microvia { .. } => lo > 0 && hi < last,
        }
    }

    /// Human-readable label ("Through", "Top to Inner 1 (blind)", etc.).
    pub fn label(self) -> String {
        match self {
            Self::Through => "Through".to_owned(),
            Self::Between { from, to } => format!("{} to {}", from.name(), to.name()),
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

/// A plated via on the board, a document object with its own identity.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Via {
    pub id: Id,
    pub net: Id,
    pub position: Point,
    /// Finished drill diameter in mm.
    pub drill: f64,
    /// Annular pad diameter in mm on every layer the via joins.
    pub diameter: f64,
    #[serde(default)]
    pub span: ViaSpan,
    /// Soldermask covers the via on both sides; an open via shows its ring.
    pub tented: bool,
    /// What closes its hole, whatever covers it.
    #[serde(default, skip_serializing_if = "ViaFill::is_none")]
    pub fill: ViaFill,
    pub locked: bool,
}

impl Via {
    /// Whether the via has copper on `layer` of a board with `layers`
    /// (top to bottom).
    pub fn on(&self, layer: CopperLayer, layers: &[CopperLayer]) -> bool {
        self.span.includes(layer, layers)
    }

    /// Annular ring width in mm.
    pub fn annular_ring(&self) -> f64 {
        (self.diameter - self.drill) / 2.0
    }

    /// The soldermask opening's diameter in mm over an open (untented)
    /// via: its ring grown on every side by `expansion`, the effective
    /// rules' `mask.expansion`. The Gerber mask and the 3D mask both read
    /// it.
    pub fn mask_opening(&self, expansion: f64) -> f64 {
        self.diameter + 2.0 * expansion
    }
}
