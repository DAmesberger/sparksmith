//! Panelization specification persisted with a project's production data.
//!
//! Every stored length and coordinate is an integer nanometre ([`Nm`] /
//! [`PointNm`]), never a floating-point number. `fabrication::panel` resolves
//! a [`PanelSpec`] against a project's board outline into concrete slot
//! transforms, V-score lines, mouse-bite drills, rail fiducials and panel
//! outlines; `fabrication::panel_suggest` proposes a [`PanelSpec`] from board
//! geometry, overhanging component bodies, keepouts and fabricator limits.
use crate::diagnostics::{Error, Result};
use crate::model::Layer;
use crate::units::{Angle, Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Maximum grid columns or rows in one panel.
pub const MAX_PANEL_DIM: u32 = 64;
/// Maximum distinct board definitions in one heterogeneous panel.
pub const MAX_PANEL_BOARDS: usize = 32;
/// Maximum unit slots in one panel.
pub const MAX_PANEL_SLOTS: usize = 256;
/// Maximum tooling holes or fiducials on one panel.
pub const MAX_PANEL_FEATURES: usize = 64;
/// Maximum mouse-bite holes per breakaway tab.
pub const MAX_MOUSE_BITE_HOLES: u32 = 32;
/// Maximum bytes of one rationale line or label.
pub const MAX_PANEL_TEXT: usize = 1024;
/// Maximum rationale reasons stored on one panel.
pub const MAX_PANEL_REASONS: usize = 64;

/// Cardinal side of a rectangular board or panel, in board coordinates
/// (`+Y` north, `-Y` south, `+X` east, `-X` west).
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PanelEdge {
    North,
    South,
    East,
    West,
}

impl PanelEdge {
    /// Human-readable name of the edge.
    pub const fn label(self) -> &'static str {
        match self {
            Self::North => "north (+Y)",
            Self::South => "south (-Y)",
            Self::East => "east (+X)",
            Self::West => "west (-X)",
        }
    }

    /// The opposite edge (e.g. after a 180° rotation).
    pub const fn opposite(self) -> Self {
        match self {
            Self::North => Self::South,
            Self::South => Self::North,
            Self::East => Self::West,
            Self::West => Self::East,
        }
    }

    /// Edge rotated counter-clockwise by a quarter-turn multiple (`0`, `90`, `180`, `270`).
    pub const fn rotated_ccw(self, rotation_deg: u16) -> Self {
        match rotation_deg % 360 {
            90 => match self {
                Self::North => Self::West,
                Self::West => Self::South,
                Self::South => Self::East,
                Self::East => Self::North,
            },
            180 => self.opposite(),
            270 => match self {
                Self::North => Self::East,
                Self::East => Self::South,
                Self::South => Self::West,
                Self::West => Self::North,
            },
            _ => self,
        }
    }
}

/// How unit boards are arranged inside the panel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PanelLayout {
    /// Regular `cols × rows` array with integer nanometre pitches.
    Grid {
        cols: u32,
        rows: u32,
        pitch_x_nm: Nm,
        pitch_y_nm: Nm,
        /// Rotate odd rows (`row % 2 == 1`) by 180° to keep single-sided
        /// overhanging connectors facing clear channels or outer edges.
        #[serde(default)]
        alternate_rows_180: bool,
        /// Rotate odd columns (`col % 2 == 1`) by 180°.
        #[serde(default)]
        alternate_cols_180: bool,
    },
    /// Explicit slot list supporting mixed orientations (0°, 90°, 180°, 270°).
    Mixed { slots: Vec<PanelSlot> },
}

/// One distinct board definition participating in a heterogeneous / mixed-board
/// panel (`PanelSpec::boards`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PanelBoardRef {
    /// Stable identifier referenced by [`PanelSlot::board_id`] (e.g. `"mainboard"`, `"B1"`).
    pub id: String,
    /// Optional project file path (relative to the panel/assembly manifest or absolute).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_path: Option<String>,
    /// Optional human-readable board title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Short designator prefix used in unified panel CPL/BOM (defaults to `id`, e.g. `"B1"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    /// Unit board bounding-box width in integer nanometres.
    pub width_nm: Nm,
    /// Unit board bounding-box height in integer nanometres.
    pub height_nm: Nm,
    /// Target copy count of this board on the panel (defaults to 1).
    #[serde(default = "default_board_count")]
    pub count: u32,
}

fn default_board_count() -> u32 {
    1
}

/// Optional sub-array repetition attached to a [`PanelSlot`], allowing a mixed
/// panel to place a compact `cols × rows` grid of one board definition at a
/// given origin and rotation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SlotArray {
    pub cols: u32,
    pub rows: u32,
    pub pitch_x_nm: Nm,
    pub pitch_y_nm: Nm,
}

/// One placed unit-board slot in a [`PanelLayout::Mixed`] panel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PanelSlot {
    /// Optional board identifier referencing [`PanelSpec::boards`]. When
    /// `None`, the slot places the primary/single project board (backwards
    /// compatible with single-board mixed-rotation panels).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_id: Option<String>,
    /// Lower-left corner of the slot's unit bounding box in panel coordinates.
    pub origin: PointNm,
    /// Counter-clockwise rotation in millidegrees: `0`, `90_000`, `180_000`, or `270_000`.
    #[serde(default)]
    pub rotation_mdeg: Angle,
    /// Optional sub-array repetition (`cols × rows`) starting at `origin`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub array: Option<SlotArray>,
    /// Optional human-readable slot label (e.g. `"A1"`, `"B1_1"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl PanelSlot {
    /// Counter-clockwise rotation in whole degrees (`0`, `90`, `180`, `270`).
    pub const fn rotation_deg(&self) -> u16 {
        (self.rotation_mdeg.millidegrees() / 1_000) as u16
    }
}

/// Mouse-bite perforation parameters used by [`DepanelMethod::MouseBite`] and
/// [`DepanelMethod::Hybrid`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MouseBiteSpec {
    pub hole_dia_nm: Nm,
    pub pitch_nm: Nm,
    pub hole_count: u32,
    pub tab_width_nm: Nm,
}

impl Default for MouseBiteSpec {
    fn default() -> Self {
        Self {
            hole_dia_nm: Nm::try_new(500_000).unwrap_or(Nm::ZERO),
            pitch_nm: Nm::try_new(800_000).unwrap_or(Nm::ZERO),
            hole_count: 5,
            tab_width_nm: Nm::try_new(5_000_000).unwrap_or(Nm::ZERO),
        }
    }
}

/// How individual boards are separated from the panel after assembly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DepanelMethod {
    /// Full-length V-groove scoring along unit boundaries and rail seams.
    VScore,
    /// Routed separation slots with perforated breakaway tabs.
    MouseBite {
        hole_dia_nm: Nm,
        pitch_nm: Nm,
        hole_count: u32,
        tab_width_nm: Nm,
    },
    /// V-score along safe axes and mouse-bite tabs along edges where V-score
    /// is forbidden (for example due to overhanging connectors or shrouds).
    Hybrid,
}

/// Breakaway conveyor rails around the four edges of the panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PerimeterRails {
    #[serde(default)]
    pub top_nm: Nm,
    #[serde(default)]
    pub bottom_nm: Nm,
    #[serde(default)]
    pub left_nm: Nm,
    #[serde(default)]
    pub right_nm: Nm,
}

impl PerimeterRails {
    /// Same rail width on all four sides.
    pub const fn uniform(width_nm: Nm) -> Self {
        Self {
            top_nm: width_nm,
            bottom_nm: width_nm,
            left_nm: width_nm,
            right_nm: width_nm,
        }
    }

    /// Top and bottom conveyor rails only (`left_nm = right_nm = 0`).
    pub const fn top_bottom(width_nm: Nm) -> Self {
        Self {
            top_nm: width_nm,
            bottom_nm: width_nm,
            left_nm: Nm::ZERO,
            right_nm: Nm::ZERO,
        }
    }

    /// Left and right conveyor rails only (`top_nm = bottom_nm = 0`).
    pub const fn left_right(width_nm: Nm) -> Self {
        Self {
            top_nm: Nm::ZERO,
            bottom_nm: Nm::ZERO,
            left_nm: width_nm,
            right_nm: width_nm,
        }
    }
}

/// One non-plated tooling / registration hole on a panel rail.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PanelToolingHole {
    pub at: PointNm,
    pub diameter_nm: Nm,
}

/// One global SMT fiducial marker on a panel rail.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PanelFiducial {
    pub at: PointNm,
    pub pad_diameter_nm: Nm,
    pub mask_diameter_nm: Nm,
    #[serde(default = "default_top")]
    pub side: Layer,
}

fn default_top() -> Layer {
    Layer::Top
}

/// Recorded engineering rationale explaining why a panel configuration was
/// chosen (typically populated by `fab.panel_suggest`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PanelRationale {
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
    /// Unit-board edges where V-scoring was explicitly forbidden.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub avoided_vscore_edges: Vec<PanelEdge>,
    /// Panel area utilization in parts per million (`0..=1_000_000`).
    #[serde(default)]
    pub utilization_ppm: u32,
}

/// Complete, persisted manufacturing panel specification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PanelSpec {
    pub layout: PanelLayout,
    pub depanel: DepanelMethod,
    #[serde(default)]
    pub rails: PerimeterRails,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tooling_holes: Vec<PanelToolingHole>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fiducials: Vec<PanelFiducial>,
    /// Optional mouse-bite parameters when [`DepanelMethod::Hybrid`] is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hybrid_mouse_bite: Option<MouseBiteSpec>,
    /// For [`DepanelMethod::Hybrid`], whether horizontal seams (parallel to X)
    /// use V-score (`true`) or mouse-bite (`false`). Defaults to `false` when
    /// omitted if north/south edges are avoided, otherwise `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hybrid_vscore_horizontal: Option<bool>,
    /// For [`DepanelMethod::Hybrid`], whether vertical seams (parallel to Y)
    /// use V-score (`true`) or mouse-bite (`false`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hybrid_vscore_vertical: Option<bool>,
    /// Distinct board definitions for heterogeneous / mixed-board panels.
    /// Empty for standard single-board panels (100% backwards-compatible).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boards: Vec<PanelBoardRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<PanelRationale>,
}

impl PanelSpec {
    /// Returns `true` when this panel combines multiple distinct board
    /// definitions or explicitly declares [`PanelSpec::boards`].
    pub fn is_mixed_boards(&self) -> bool {
        if !self.boards.is_empty() {
            return true;
        }
        matches!(
            &self.layout,
            PanelLayout::Mixed { slots } if slots.iter().any(|s| s.board_id.is_some())
        )
    }

    /// Look up a board definition by `id`.
    pub fn board_ref(&self, id: &str) -> Option<&PanelBoardRef> {
        self.boards.iter().find(|b| b.id == id)
    }

    /// Total number of unit boards in the panel (expanding any [`SlotArray`]).
    pub fn unit_count(&self) -> usize {
        match &self.layout {
            PanelLayout::Grid { cols, rows, .. } => (*cols as usize).saturating_mul(*rows as usize),
            PanelLayout::Mixed { slots } => slots
                .iter()
                .map(|s| {
                    s.array.map_or(1usize, |a| {
                        (a.cols as usize).saturating_mul(a.rows as usize)
                    })
                })
                .fold(0usize, usize::saturating_add),
        }
    }

    /// Effective mouse-bite parameters for `MouseBite` or `Hybrid`.
    pub fn mouse_bite_spec(&self) -> Option<MouseBiteSpec> {
        match self.depanel {
            DepanelMethod::VScore => None,
            DepanelMethod::MouseBite {
                hole_dia_nm,
                pitch_nm,
                hole_count,
                tab_width_nm,
            } => Some(MouseBiteSpec {
                hole_dia_nm,
                pitch_nm,
                hole_count,
                tab_width_nm,
            }),
            DepanelMethod::Hybrid => Some(self.hybrid_mouse_bite.unwrap_or_default()),
        }
    }

    /// Document-level structural validation (bounds, positive sizes, quarter
    /// turns, printable text).
    pub fn validate(&self) -> Result<()> {
        let count = self.unit_count();
        if count == 0 || count > MAX_PANEL_SLOTS {
            return Err(Error::Invalid(format!(
                "fabrication.panel_bounds: a panel must hold 1–{MAX_PANEL_SLOTS} unit boards"
            )));
        }
        if self.boards.len() > MAX_PANEL_BOARDS {
            return Err(Error::Invalid(format!(
                "fabrication.panel_bounds: at most {MAX_PANEL_BOARDS} distinct board definitions per panel"
            )));
        }
        let mut board_ids = std::collections::BTreeSet::new();
        for b in &self.boards {
            if b.id.is_empty() || b.id.len() > MAX_PANEL_TEXT || b.id.chars().any(char::is_control)
            {
                return Err(Error::Invalid(
                    "fabrication.panel_bounds: board id must be non-empty bounded printable text"
                        .into(),
                ));
            }
            if !board_ids.insert(b.id.as_str()) {
                return Err(Error::Invalid(format!(
                    "fabrication.panel_bounds: duplicate board id '{}'",
                    b.id
                )));
            }
            if b.width_nm.get() <= 0 || b.height_nm.get() <= 0 {
                return Err(Error::Invalid(format!(
                    "fabrication.panel_bounds: board '{}' dimensions must be positive",
                    b.id
                )));
            }
            if b.count == 0 || b.count as usize > MAX_PANEL_SLOTS {
                return Err(Error::Invalid(format!(
                    "fabrication.panel_bounds: board '{}' count must be 1–{MAX_PANEL_SLOTS}",
                    b.id
                )));
            }
            for text in [&b.project_path, &b.title, &b.prefix].into_iter().flatten() {
                if text.len() > MAX_PANEL_TEXT || text.chars().any(char::is_control) {
                    return Err(Error::Invalid(format!(
                        "fabrication.panel_bounds: board '{}' metadata must be bounded printable text",
                        b.id
                    )));
                }
            }
        }
        match &self.layout {
            PanelLayout::Grid {
                cols,
                rows,
                pitch_x_nm,
                pitch_y_nm,
                ..
            } => {
                if *cols == 0 || *rows == 0 || *cols > MAX_PANEL_DIM || *rows > MAX_PANEL_DIM {
                    return Err(Error::Invalid(format!(
                        "fabrication.panel_bounds: grid dimensions must be 1–{MAX_PANEL_DIM}"
                    )));
                }
                if pitch_x_nm.get() <= 0 || pitch_y_nm.get() <= 0 {
                    return Err(Error::Invalid(
                        "fabrication.panel_bounds: grid pitches must be positive".into(),
                    ));
                }
            }
            PanelLayout::Mixed { slots } => {
                for slot in slots {
                    if !matches!(
                        slot.rotation_mdeg.millidegrees(),
                        0 | 90_000 | 180_000 | 270_000
                    ) {
                        return Err(Error::Invalid(format!(
                            "fabrication.panel_bounds: slot rotation {}° must be 0, 90, 180 or 270",
                            slot.rotation_mdeg.to_degrees_f64()
                        )));
                    }
                    if let Some(board_id) = &slot.board_id {
                        if board_id.is_empty()
                            || board_id.len() > MAX_PANEL_TEXT
                            || board_id.chars().any(char::is_control)
                        {
                            return Err(Error::Invalid(
                                "fabrication.panel_bounds: slot board_id must be non-empty bounded printable text"
                                    .into(),
                            ));
                        }
                        if !board_ids.is_empty() && !board_ids.contains(board_id.as_str()) {
                            return Err(Error::Invalid(format!(
                                "fabrication.panel_bounds: slot references unknown board_id '{board_id}'"
                            )));
                        }
                    }
                    if let Some(arr) = slot.array {
                        if arr.cols == 0
                            || arr.rows == 0
                            || arr.cols > MAX_PANEL_DIM
                            || arr.rows > MAX_PANEL_DIM
                        {
                            return Err(Error::Invalid(format!(
                                "fabrication.panel_bounds: slot array dimensions must be 1–{MAX_PANEL_DIM}"
                            )));
                        }
                        if arr.pitch_x_nm.get() <= 0 || arr.pitch_y_nm.get() <= 0 {
                            return Err(Error::Invalid(
                                "fabrication.panel_bounds: slot array pitches must be positive"
                                    .into(),
                            ));
                        }
                    }
                    if let Some(label) = &slot.label
                        && (label.len() > MAX_PANEL_TEXT || label.chars().any(char::is_control))
                    {
                        return Err(Error::Invalid(
                            "fabrication.panel_bounds: slot labels must be bounded printable text"
                                .into(),
                        ));
                    }
                }
            }
        }
        if self.rails.top_nm.get() < 0
            || self.rails.bottom_nm.get() < 0
            || self.rails.left_nm.get() < 0
            || self.rails.right_nm.get() < 0
        {
            return Err(Error::Invalid(
                "fabrication.panel_bounds: perimeter rail widths cannot be negative".into(),
            ));
        }
        if let Some(mb) = self.mouse_bite_spec() {
            validate_mouse_bite(mb)?;
        }
        if self.tooling_holes.len() > MAX_PANEL_FEATURES
            || self.fiducials.len() > MAX_PANEL_FEATURES
        {
            return Err(Error::Invalid(format!(
                "fabrication.panel_bounds: at most {MAX_PANEL_FEATURES} tooling holes and {MAX_PANEL_FEATURES} fiducials"
            )));
        }
        for hole in &self.tooling_holes {
            if hole.diameter_nm.get() <= 0 {
                return Err(Error::Invalid(
                    "fabrication.panel_bounds: tooling hole diameters must be positive".into(),
                ));
            }
        }
        for fid in &self.fiducials {
            if fid.pad_diameter_nm.get() <= 0
                || fid.mask_diameter_nm.get() < fid.pad_diameter_nm.get()
            {
                return Err(Error::Invalid(
                    "fabrication.panel_bounds: fiducial pad must be positive and mask opening at least pad diameter".into(),
                ));
            }
        }
        if let Some(r) = &self.rationale {
            let printable = |t: &str| !t.chars().any(char::is_control);
            if r.summary.len() > MAX_PANEL_TEXT
                || !printable(&r.summary)
                || r.reasons.len() > MAX_PANEL_REASONS
                || r.reasons
                    .iter()
                    .any(|s| s.len() > MAX_PANEL_TEXT || !printable(s))
                || r.utilization_ppm > 1_000_000
            {
                return Err(Error::Invalid(
                    "fabrication.panel_bounds: rationale text must be bounded and printable, utilization <= 1_000_000 ppm".into(),
                ));
            }
        }
        Ok(())
    }

    /// Structural bounds check matching [`Production::within_bounds`].
    pub fn within_bounds(&self) -> bool {
        self.validate().is_ok()
    }
}

fn validate_mouse_bite(mb: MouseBiteSpec) -> Result<()> {
    if mb.hole_dia_nm.get() <= 0
        || mb.pitch_nm.get() <= mb.hole_dia_nm.get()
        || mb.hole_count < 2
        || mb.hole_count > MAX_MOUSE_BITE_HOLES
        || mb.tab_width_nm.get() <= mb.hole_dia_nm.get()
    {
        return Err(Error::Invalid(format!(
            "fabrication.panel_bounds: mouse-bite needs positive hole diameter < pitch, 2–{MAX_MOUSE_BITE_HOLES} holes, and tab width > hole diameter"
        )));
    }
    Ok(())
}
