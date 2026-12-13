//! Every drilled and routed hole of the board, and the tool table: through
//! vias, pad holes and slots, pad-owned vias, board mounting holes and
//! plated board slots. Non-plated board cutouts and slots are milled along
//! the profile layer instead (`artwork`).
use crate::ids::Id;
use crate::layout;
pub use crate::layout::physical::{HoleFeature, HoleFunction, stadium};
use crate::model::{CopperLayer, Project, ViaFill, ViaSpan};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Diameters within this many mm share one tool.
pub const TOOL_RESOLUTION_MM: f64 = 0.001;

/// One hole and what it belongs to.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct DrillHole {
    pub feature: HoleFeature,
    pub plated: bool,
    pub function: HoleFunction,
    /// What closes it.
    #[serde(default, skip_serializing_if = "ViaFill::is_none")]
    pub fill: ViaFill,
    /// The net of a plated hole, when it has one.
    #[serde(default)]
    pub net: Option<Id>,
    /// The placed instance and pad label of a pad hole.
    #[serde(default)]
    pub component: Option<Id>,
    #[serde(default)]
    pub pad: Option<String>,
}

/// One tool: holes of one diameter, plating, kind (hit or slot), function
/// and fill. `number` counts from 1 across the board, plated tools first,
/// so one number names one tool in the drill table, the drill map and both
/// Excellon files.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct DrillTool {
    pub number: u32,
    pub diameter: f64,
    pub plated: bool,
    pub slot: bool,
    pub function: HoleFunction,
    #[serde(default, skip_serializing_if = "ViaFill::is_none")]
    pub fill: ViaFill,
    pub count: usize,
}

/// The tools of a board, plated first, each group by diameter.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct DrillTable {
    pub tools: Vec<DrillTool>,
}

impl DrillTool {
    /// What its holes are for and whether they are filled, in the drill
    /// table's words: "via", "via, capped".
    pub fn use_words(&self) -> String {
        match self.fill {
            ViaFill::None => self.function.label().into(),
            fill => format!("{}, {}", self.function.label(), fill.id()),
        }
    }
}

impl DrillTable {
    /// The tools whose holes are filled and capped.
    pub fn capped(&self) -> impl Iterator<Item = &DrillTool> {
        self.tools.iter().filter(|t| t.fill == ViaFill::Capped)
    }
    /// The tool a hole is drilled with.
    pub fn tool_of(&self, hole: &DrillHole) -> Option<&DrillTool> {
        let key = tool_key(hole);
        self.tools
            .iter()
            .find(|t| (t.plated, nm(t.diameter), t.slot, t.function, t.fill) == key)
    }
    pub fn plated(&self) -> impl Iterator<Item = &DrillTool> {
        self.tools.iter().filter(|t| t.plated)
    }
    pub fn non_plated(&self) -> impl Iterator<Item = &DrillTool> {
        self.tools.iter().filter(|t| !t.plated)
    }
}

/// A diameter in whole tool-resolution steps.
fn nm(diameter: f64) -> i64 {
    // Bounded: diameters are validated to well under 1 m.
    (diameter / TOOL_RESOLUTION_MM).round() as i64
}

/// Plating, size, slot, function and fill.
type ToolKey = (bool, i64, bool, HoleFunction, ViaFill);

fn tool_key(hole: &DrillHole) -> ToolKey {
    (
        hole.plated,
        nm(hole.feature.diameter()),
        hole.feature.is_slot(),
        hole.function,
        hole.fill,
    )
}

/// Every hole of `project` in a fixed order: vias, then pad holes in
/// placement and pad order, then board mounting holes and plated slots:
/// the board's physical holes ([`layout::physical::holes`]), which the
/// checks measure.
pub fn holes(project: &Project) -> Vec<DrillHole> {
    let labels = layout::pad_labels(project);
    layout::physical::holes(project)
        .into_iter()
        .map(|hole| {
            let (component, pad) = match hole.owner {
                layout::physical::HoleOwner::Pad { instance, pad, .. } => {
                    (Some(instance), labels.get(&(instance, pad)).cloned())
                }
                _ => (None, None),
            };
            DrillHole {
                feature: hole.feature,
                plated: hole.plated,
                function: hole.function,
                fill: hole.fill,
                net: hole.net,
                component,
                pad,
            }
        })
        .collect()
}

/// The tool table of `holes`: plated tools first, then non-plated, each by
/// diameter, then hits before slots, then function and fill; numbered from 1
/// across both, so the non-plated file continues where the plated one
/// stops (T1–T3 plated, T4 non-plated).
pub fn table(holes: &[DrillHole]) -> DrillTable {
    let mut counts: std::collections::BTreeMap<ToolKey, (f64, usize)> = Default::default();
    for hole in holes {
        let entry = counts
            .entry(tool_key(hole))
            .or_insert((hole.feature.diameter(), 0));
        entry.1 += 1;
    }
    let mut keys: Vec<_> = counts.into_iter().collect();
    // Plated (true) first.
    keys.sort_by_key(|((plated, d, slot, f, fill), _)| (!*plated, *d, *slot, *f, *fill));
    let mut tools = Vec::with_capacity(keys.len());
    let mut n = 0u32;
    for ((plated, d, slot, function, fill), (_, count)) in keys {
        n = n.saturating_add(1);
        tools.push(DrillTool {
            number: n,
            diameter: d as f64 * TOOL_RESOLUTION_MM,
            plated,
            slot,
            function,
            fill,
            count,
        });
    }
    DrillTable { tools }
}

/// Normalized drill-pair identity for multi-span HDI Excellon and ODB++ output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DrillSpanPair {
    /// 0-based upper copper layer index in stackup order.
    pub lo: usize,
    /// 0-based lower copper layer index in stackup order.
    pub hi: usize,
    /// Whether this drill pair is laser-drilled (`ViaSpan::Microvia`).
    pub microvia: bool,
}

impl DrillSpanPair {
    /// Normalize `span` against `layers` (top to bottom).
    pub fn of(span: ViaSpan, layers: &[CopperLayer]) -> Option<Self> {
        let (lo, hi) = span.layer_indices(layers)?;
        Some(Self {
            lo,
            hi,
            microvia: span.is_microvia(),
        })
    }

    /// Whether this pair spans the entire board (`0..layers.len() - 1`).
    pub fn is_through(self, layer_count: usize) -> bool {
        !self.microvia && self.lo == 0 && self.hi + 1 == layer_count
    }

    /// Whether this non-through pair touches an outer copper layer.
    pub fn is_blind(self, layer_count: usize) -> bool {
        (self.lo == 0 || self.hi + 1 == layer_count)
            && !(self.lo == 0 && self.hi + 1 == layer_count)
    }

    /// 1-based copper layer span `(start, end)`.
    pub const fn one_based(self) -> (usize, usize) {
        (self.lo + 1, self.hi + 1)
    }

    /// Short human label (`"L1-L2"`).
    pub fn label(self) -> String {
        let (s, e) = self.one_based();
        format!("L{s}-L{e}")
    }

    /// File name suffix for non-through Excellon files (`"L1-L2-microvia"`,
    /// `"L1-L3-blind"`, `"L2-L3-buried"`).
    pub fn excellon_suffix(self, layer_count: usize) -> String {
        let (s, e) = self.one_based();
        let kind = if self.microvia {
            "microvia"
        } else if self.is_blind(layer_count) {
            "blind"
        } else {
            "buried"
        };
        format!("L{s}-L{e}-{kind}")
    }

    /// Gerber X2 `TF.FileFunction` value for this drill pair.
    pub fn x2_function(self, plated: bool, layer_count: usize) -> String {
        let (s, e) = self.one_based();
        if !plated {
            return format!("NonPlated,1,{layer_count},NPTH");
        }
        if self.is_through(layer_count) {
            format!("Plated,1,{layer_count},PTH")
        } else if self.is_blind(layer_count) {
            format!("Plated,{s},{e},Blind")
        } else {
            format!("Plated,{s},{e},Buried")
        }
    }

    /// ODB++ matrix drill layer name for non-through drill pairs
    /// (`"drill_l1_l2_microvia"`, `"drill_l1_l3_blind"`, `"drill_l2_l3_buried"`).
    pub fn odb_layer_name(self, layer_count: usize) -> String {
        let (s, e) = self.one_based();
        let kind = if self.microvia {
            "microvia"
        } else if self.is_blind(layer_count) {
            "blind"
        } else {
            "buried"
        };
        format!("drill_l{s}_l{e}_{kind}")
    }

    /// ODB++ `attrlist` description for this drill pair.
    pub fn odb_attr(self, layer_count: usize) -> &'static str {
        if self.is_through(layer_count) {
            "Plated,PTH"
        } else if self.microvia && self.is_blind(layer_count) {
            "Plated,Blind,Microvia"
        } else if self.microvia {
            "Plated,Buried,Microvia"
        } else if self.is_blind(layer_count) {
            "Plated,Blind"
        } else {
            "Plated,Buried"
        }
    }
}

/// One hole paired with its [`ViaSpan`] (`ViaSpan::Through` for non-via holes).
#[derive(Clone, Debug, PartialEq)]
pub struct SpanDrillHole {
    pub hole: DrillHole,
    pub span: ViaSpan,
}

/// Whether `project` contains any blind, buried, or microvia span.
pub fn has_non_through_vias(project: &Project) -> bool {
    project.vias.iter().any(|v| !v.span.is_through())
}

/// Every hole of `project` paired with its physical copper layer span, in the
/// same order as [`holes`].
pub fn span_holes(project: &Project) -> Vec<SpanDrillHole> {
    let labels = layout::pad_labels(project);
    let mut via_spans = project.vias.iter().map(|v| (v.id, v.span));
    let span_map: std::collections::BTreeMap<Id, ViaSpan> = via_spans.by_ref().collect();
    layout::physical::holes(project)
        .into_iter()
        .map(|hole| {
            let (component, pad, span) = match hole.owner {
                layout::physical::HoleOwner::Via(id) => (
                    None,
                    None,
                    span_map.get(&id).copied().unwrap_or(ViaSpan::Through),
                ),
                layout::physical::HoleOwner::Pad { instance, pad, .. } => (
                    Some(instance),
                    labels.get(&(instance, pad)).cloned(),
                    ViaSpan::Through,
                ),
                _ => (None, None, ViaSpan::Through),
            };
            SpanDrillHole {
                hole: DrillHole {
                    feature: hole.feature,
                    plated: hole.plated,
                    function: hole.function,
                    fill: hole.fill,
                    net: hole.net,
                    component,
                    pad,
                },
                span,
            }
        })
        .collect()
}
