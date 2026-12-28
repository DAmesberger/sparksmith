//! A footprint from a datasheet's pad table (`library.footprint_from_pads`):
//! rows of lands, slots and holes become an explicit footprint with the
//! standard drawings (`footprint_drawings`). Pure; the command stores the
//! result. Pads land terminals only as the request says: a row's `terminal`,
//! or `assign_by_number` through the same rule as `library.assign_terminals`.
use super::footprint_drawings::add_standard_graphics;
use super::footprint_edit::{self, AssignRule};
use super::graphics::ShapeNm;
use super::package_fit;
use super::{
    ApertureId, CHECK_CHORD_MM, CornerMask, FootprintDefinition, Hole, HoleShape, MAX_MASK_WINDOWS,
    MAX_PADS, MAX_PASTE_WINDOWS, MaskRule, MaskWindow, ModelPlacement, PackageDefinition, Pad,
    PadKind, PadShape, PadSide, PasteRule, PasteWindow,
};
use crate::diagnostics::{Error, Finding, Result, Stage};
use crate::geometry::{Shape, size_valid};
use crate::ids::{DefinitionId, GraphicId, MAX_LABEL, PackageTerminalId, PadId};
use crate::rules::ProjectRules;
use crate::units::{self, Angle, Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Corner ratio of a `rounded` land (of the short side).
const ROUNDED_RATIO: f64 = 0.25;

/// One explicit rectangular solder-mask aperture window in pad-local mm.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MaskWindowSpec {
    /// Aperture centre `[x_mm, y_mm]` in the pad frame.
    pub at: [f64; 2],
    /// Aperture size `[width_x_mm, height_y_mm]`.
    pub size: [f64; 2],
}

/// One explicit rectangular solder-paste stencil aperture in pad-local mm.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PasteWindowSpec {
    /// Aperture centre `[x_mm, y_mm]` in the pad frame.
    pub at: [f64; 2],
    /// Aperture size `[width_x_mm, height_y_mm]`.
    pub size: [f64; 2],
}

/// Per-pad solder-paste mode or structured reduction rule.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum PadPasteSpec {
    /// Inherit footprint/board default paste reduction.
    Inherit,
    /// No solder paste aperture on this pad.
    None,
    /// Direct reduction in nanometres (matching `PasteRule::Reduction`).
    ReductionNm(Nm),
    /// Direct reduction in millimetres.
    ReductionMm(f64),
}

/// Validate and resolve per-pad solder-paste fields into a [`PasteRule`].
pub fn resolve_pad_paste(
    pad_label: &str,
    paste: Option<&PadPasteSpec>,
    paste_windows: Option<&[PasteWindowSpec]>,
) -> Result<PasteRule> {
    let build_windows = |windows: &[PasteWindowSpec]| -> Result<PasteRule> {
        if windows.is_empty() {
            return Err(invalid(format!(
                "pad {pad_label} paste_windows must not be empty; use paste: \"none\" for no paste or omit paste_windows to inherit default paste"
            )));
        }
        if windows.len() > MAX_PASTE_WINDOWS {
            return Err(invalid(format!(
                "pad {pad_label} has {} paste_windows (at most {MAX_PASTE_WINDOWS} allowed)",
                windows.len()
            )));
        }
        let mut out = Vec::with_capacity(windows.len());
        for (idx, w) in windows.iter().enumerate() {
            if !w.at[0].is_finite() || !w.at[1].is_finite() || !size_valid(&w.size) {
                return Err(invalid(format!(
                    "pad {pad_label} paste window {} needs finite centre and positive finite size",
                    idx + 1
                )));
            }
            let half_x = w.size[0] / 2.0;
            let half_y = w.size[1] / 2.0;
            let shape = ShapeNm::from_mm_rounded(&Shape::rect(
                [w.at[0] - half_x, w.at[1] - half_y],
                [w.at[0] + half_x, w.at[1] + half_y],
            ))?;
            let ap_id = u32::try_from(idx + 1)
                .map_err(|_| invalid("paste window index overflow".into()))?;
            out.push(PasteWindow {
                id: ApertureId(ap_id),
                shape,
            });
        }
        Ok(PasteRule::Windows(out))
    };
    let build_reduction = |by_mm: f64| -> Result<PasteRule> {
        if !by_mm.is_finite() {
            return Err(invalid(format!(
                "pad {pad_label} paste reduction must be finite"
            )));
        }
        Ok(PasteRule::Reduction(Nm::from_mm_f64_rounded(by_mm)?))
    };

    match (paste, paste_windows) {
        (None, None) => Ok(PasteRule::Inherit),
        (None, Some(w)) => build_windows(w),
        (Some(PadPasteSpec::Inherit), None) => Ok(PasteRule::Inherit),
        (Some(PadPasteSpec::Inherit), Some(_)) => Err(invalid(format!(
            "pad {pad_label} paste 'inherit' conflicts with paste_windows"
        ))),
        (Some(PadPasteSpec::None), None) => Ok(PasteRule::None),
        (Some(PadPasteSpec::None), Some(_)) => Err(invalid(format!(
            "pad {pad_label} paste 'none' conflicts with paste_windows"
        ))),
        (Some(PadPasteSpec::ReductionNm(by_nm)), None) => build_reduction(by_nm.to_mm_f64()),
        (Some(PadPasteSpec::ReductionMm(mm)), None) => build_reduction(*mm),
        (Some(PadPasteSpec::ReductionNm(_) | PadPasteSpec::ReductionMm(_)), Some(_)) => {
            Err(invalid(format!(
                "pad {pad_label} structured paste reduction conflicts with paste_windows"
            )))
        }
    }
}

/// Per-pad solder-mask mode or structured expansion rule.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum PadMaskSpec {
    /// Inherit footprint/board default mask expansion.
    Inherit,
    /// Covered by solder mask (no opening).
    Tented,
    /// Solder-mask-defined pad (requires negative `mask_expansion_mm` or explicit `mask_windows`).
    Smd,
    /// Non-solder-mask-defined pad (non-negative `mask_expansion_mm`, `mask_windows`, or inherited default).
    Nsmd,
    /// Direct expansion in nanometres (matching `MaskRule::Expansion`).
    ExpansionNm(Nm),
    /// Direct expansion in millimetres.
    ExpansionMm(f64),
}

/// Validate and resolve per-pad solder-mask fields into a [`MaskRule`].
pub fn resolve_pad_mask(
    pad_label: &str,
    shape: &PadShape,
    mask: Option<&PadMaskSpec>,
    mask_expansion_mm: Option<f64>,
    mask_windows: Option<&[MaskWindowSpec]>,
) -> Result<MaskRule> {
    if mask_expansion_mm.is_some() && mask_windows.is_some() {
        return Err(invalid(format!(
            "pad {pad_label} cannot specify both mask_expansion_mm and mask_windows"
        )));
    }
    let build_windows = |windows: &[MaskWindowSpec]| -> Result<MaskRule> {
        if windows.is_empty() {
            return Err(invalid(format!(
                "pad {pad_label} mask_windows must not be empty; use mask: \"tented\" for no opening"
            )));
        }
        if windows.len() > MAX_MASK_WINDOWS {
            return Err(invalid(format!(
                "pad {pad_label} has {} mask_windows (at most {MAX_MASK_WINDOWS} allowed)",
                windows.len()
            )));
        }
        let mut out = Vec::with_capacity(windows.len());
        for (idx, w) in windows.iter().enumerate() {
            if !w.at[0].is_finite() || !w.at[1].is_finite() || !size_valid(&w.size) {
                return Err(invalid(format!(
                    "pad {pad_label} mask window {} needs finite centre and positive finite size",
                    idx + 1
                )));
            }
            let half_x = w.size[0] / 2.0;
            let half_y = w.size[1] / 2.0;
            let win_shape = ShapeNm::from_mm_rounded(&Shape::rect(
                [w.at[0] - half_x, w.at[1] - half_y],
                [w.at[0] + half_x, w.at[1] + half_y],
            ))?;
            let ap_id =
                u32::try_from(idx + 1).map_err(|_| invalid("mask window index overflow".into()))?;
            out.push(MaskWindow {
                id: ApertureId(ap_id),
                shape: win_shape,
            });
        }
        Ok(MaskRule::Windows(out))
    };
    let build_expansion = |by_mm: f64| -> Result<MaskRule> {
        if !by_mm.is_finite() {
            return Err(invalid(format!(
                "pad {pad_label} mask_expansion_mm must be finite"
            )));
        }
        let by_nm = Nm::from_mm_f64_rounded(by_mm)?;
        if by_nm < Nm::ZERO
            && shape
                .offset_pieces(by_nm.to_mm_f64(), CHECK_CHORD_MM)
                .is_empty()
        {
            return Err(invalid(format!(
                "pad {pad_label} negative mask_expansion_mm ({by_mm} mm) shrinks mask opening to empty (<= 0)"
            )));
        }
        Ok(MaskRule::Expansion(by_nm))
    };

    match (mask, mask_expansion_mm, mask_windows) {
        (None, None, None) => Ok(MaskRule::Inherit),
        (None, Some(mm), None) => build_expansion(mm),
        (None, None, Some(w)) => build_windows(w),
        (Some(PadMaskSpec::Inherit), None, None) => Ok(MaskRule::Inherit),
        (Some(PadMaskSpec::Inherit), _, _) => Err(invalid(format!(
            "pad {pad_label} mask 'inherit' conflicts with mask_expansion_mm or mask_windows"
        ))),
        (Some(PadMaskSpec::Tented), None, None) => Ok(MaskRule::Tented),
        (Some(PadMaskSpec::Tented), _, _) => Err(invalid(format!(
            "pad {pad_label} mask 'tented' conflicts with mask_expansion_mm or mask_windows"
        ))),
        (Some(PadMaskSpec::Smd), Some(mm), None) => {
            if !mm.is_finite() || mm >= 0.0 {
                return Err(invalid(format!(
                    "pad {pad_label} mask 'smd' requires a negative mask_expansion_mm"
                )));
            }
            build_expansion(mm)
        }
        (Some(PadMaskSpec::Smd), None, Some(w)) => build_windows(w),
        (Some(PadMaskSpec::Smd), None, None) => Err(invalid(format!(
            "pad {pad_label} mask 'smd' requires a negative mask_expansion_mm or explicit mask_windows"
        ))),
        (Some(PadMaskSpec::Nsmd), None, None) => Ok(MaskRule::Inherit),
        (Some(PadMaskSpec::Nsmd), Some(mm), None) => {
            if !mm.is_finite() || mm < 0.0 {
                return Err(invalid(format!(
                    "pad {pad_label} mask 'nsmd' requires a non-negative mask_expansion_mm"
                )));
            }
            build_expansion(mm)
        }
        (Some(PadMaskSpec::Nsmd), None, Some(w)) => build_windows(w),
        (Some(PadMaskSpec::ExpansionNm(by_nm)), None, None) => build_expansion(by_nm.to_mm_f64()),
        (Some(PadMaskSpec::ExpansionMm(mm)), None, None) => build_expansion(*mm),
        (Some(PadMaskSpec::ExpansionNm(_) | PadMaskSpec::ExpansionMm(_)), _, _) => {
            Err(invalid(format!(
                "pad {pad_label} structured mask expansion conflicts with mask_expansion_mm or mask_windows"
            )))
        }
        (_, Some(_), Some(_)) => Err(invalid(format!(
            "pad {pad_label} cannot specify both mask_expansion_mm and mask_windows"
        ))),
    }
}

/// A row's copper outline.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RowShape {
    #[default]
    Rect,
    /// Corners of a quarter of the short side.
    Rounded,
    /// Semicircular ends on the long axis.
    Oblong,
    /// `size` gives the diameter twice.
    Circle,
}

/// One land of the table. The request carries millimetres (`Length`s) and
/// degrees.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PadRow {
    /// The pad's number as the datasheet prints it.
    pub number: String,
    #[serde(with = "units::point_mm")]
    #[schemars(with = "units::PointMm")]
    pub at: PointNm,
    /// Copper size `[along x, along y]` before `rotation_deg`.
    #[serde(with = "units::point_mm")]
    #[schemars(with = "units::PointMm")]
    pub size: PointNm,
    #[serde(default)]
    pub shape: RowShape,
    #[serde(default)]
    pub rotation_deg: units::Degrees,
    #[serde(default)]
    pub side: PadSide,
    /// A plated round drill makes the land plated through.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "units::option_length_mm"
    )]
    #[schemars(with = "Option<units::Length>")]
    pub drill: Option<Nm>,
    /// The package terminal's designation it lands. Several rows may land
    /// one terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
    /// Copper that lands no terminal on purpose (a mounting tab, or a drilled
    /// mechanical mounting pin/stake).
    #[serde(default)]
    pub mechanical: bool,
    /// Optional per-pad solder-mask mode (`inherit`, `tented`, `smd`, `nsmd`, or structured expansion).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mask: Option<PadMaskSpec>,
    /// Optional per-pad solder-mask expansion in mm (positive for NSMD, negative for SMD).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mask_expansion_mm: Option<f64>,
    /// Optional explicit rectangular solder-mask aperture windows in pad-local mm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mask_windows: Option<Vec<MaskWindowSpec>>,
    /// Optional per-pad solder-paste mode (`inherit`, `none`, or structured reduction).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paste: Option<PadPasteSpec>,
    /// Optional explicit rectangular solder-paste stencil apertures in pad-local mm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paste_windows: Option<Vec<PasteWindowSpec>>,
}

/// Shape of a milled slot/opening in a pad table row.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SlotShape {
    /// Rounded-end stadium slot (default).
    #[default]
    Oblong,
    /// Rectangular milled opening (with rectangular copper land when plated).
    Rect,
}

/// One slot of the table: an oblong or rectangular land around a milled opening.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SlotRow {
    pub number: String,
    #[serde(with = "units::point_mm")]
    #[schemars(with = "units::PointMm")]
    pub at: PointNm,
    /// The finished opening `[along x, along y]`; for `oblong`, its round ends
    /// are on the long axis.
    #[serde(with = "units::point_mm")]
    #[schemars(with = "units::PointMm")]
    pub slot: PointNm,
    /// Copper land `[along x, along y]`. Required when plated; an unplated
    /// slot has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub land: Option<units::PointMm>,
    /// Opening shape (`oblong` rounded-end slot by default, or `rect` rectangular opening).
    #[serde(default)]
    pub shape: SlotShape,
    #[serde(default = "plated")]
    pub plated: bool,
    /// Plated mechanical retention slot (e.g. an unnamed shell stake) that
    /// intentionally lands no package terminal.
    #[serde(default)]
    pub mechanical: bool,
    /// As for [`PadRow::terminal`]; an unplated or mechanical slot lands nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
}

fn plated() -> bool {
    true
}

/// One unplated round hole of the table (a locating peg).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HoleRow {
    #[serde(default)]
    pub number: String,
    #[serde(with = "units::point_mm")]
    #[schemars(with = "units::PointMm")]
    pub at: PointNm,
    #[serde(with = "units::length_mm")]
    #[schemars(with = "units::Length")]
    pub diameter: Nm,
}

/// The `library.footprint_from_pads` request.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FootprintFromPads {
    /// The footprint draft.
    pub draft: DefinitionId,
    #[serde(default)]
    pub pads: Vec<PadRow>,
    #[serde(default)]
    pub slots: Vec<SlotRow>,
    #[serde(default)]
    pub holes: Vec<HoleRow>,
    /// Pads without a `terminal` take the one whose designation equals
    /// their number, as `library.assign_terminals` by designation does.
    #[serde(default)]
    pub assign_by_number: bool,
    /// Replace the draft's pads and drawings instead of refusing them.
    #[serde(default)]
    pub replace: bool,
}

/// What `library.footprint_from_pads` made.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PadTableReport {
    /// In order: pad rows, slots, then holes.
    pub pads: Vec<PadId>,
    pub graphics: Vec<GraphicId>,
    /// Numbers of the pads that must land a terminal and do not yet.
    pub unassigned: Vec<String>,
    /// Package terminals no pad lands yet.
    pub unlanded: Vec<String>,
    /// Where the envelope model moved, over these pads; `None` if it stayed.
    pub envelope_moved_to: Option<[f64; 3]>,
    /// Advisory lint of the result.
    pub findings: Vec<Finding>,
}

/// [`build`]'s result: the footprint, the envelope's new place and the report.
#[derive(Clone, Debug, PartialEq)]
pub struct BuiltPads {
    pub footprint: FootprintDefinition,
    pub placement: Option<ModelPlacement>,
    pub report: PadTableReport,
}

fn invalid(message: String) -> Error {
    Error::Invalid(format!("footprint.pad_table: {message}"))
}

/// The terminal a row names; a designation must name exactly one.
fn named_terminal(
    package: &PackageDefinition,
    number: &str,
    terminal: Option<&str>,
) -> Result<Option<PackageTerminalId>> {
    let Some(designation) = terminal else {
        return Ok(None);
    };
    let mut found = package
        .terminals
        .iter()
        .filter(|t| t.designation == designation);
    match (found.next(), found.next()) {
        (Some(t), None) => Ok(Some(t.id)),
        (None, _) => Err(invalid(format!(
            "pad {number} names terminal ‘{designation}’, which the package does not have"
        ))),
        (Some(_), Some(_)) => Err(invalid(format!(
            "pad {number} names terminal ‘{designation}’, which is on several package terminals"
        ))),
    }
}

fn row_pad(id: PadId, row: &PadRow, package: &PackageDefinition) -> Result<Pad> {
    let PointNm { x_nm: x, y_nm: y } = row.size;
    let shape = match row.shape {
        RowShape::Rect => PadShape::Rect { size: row.size },
        RowShape::Rounded => PadShape::RoundRect {
            size: row.size,
            radius_ratio: ROUNDED_RATIO,
            max_radius_nm: None,
            corners: CornerMask::ALL,
        },
        RowShape::Oblong => PadShape::Oblong { size: row.size },
        RowShape::Circle if x == y => PadShape::Circle { diameter_nm: x },
        RowShape::Circle => {
            return Err(invalid(format!(
                "pad {} is a circle, so its size needs two equal values",
                row.number
            )));
        }
    };
    let (kind, hole) = match (row.drill, row.mechanical) {
        (Some(diameter), true) => {
            if row.terminal.is_some() {
                return Err(invalid(format!(
                    "drilled mechanical pad {} cannot land a terminal; set mechanical: false for a plated through-hole terminal",
                    row.number
                )));
            }
            (
                PadKind::Mechanical,
                Some(Hole {
                    shape: HoleShape::Round {
                        diameter_nm: diameter,
                    },
                    plated: true,
                    offset: PointNm::ORIGIN,
                }),
            )
        }
        (Some(diameter), false) => (
            PadKind::PlatedThrough,
            Some(Hole {
                shape: HoleShape::Round {
                    diameter_nm: diameter,
                },
                plated: true,
                offset: PointNm::ORIGIN,
            }),
        ),
        (None, true) => (PadKind::Mechanical, None),
        (None, false) => (PadKind::Smd, None),
    };
    let mask = resolve_pad_mask(
        &row.number,
        &shape,
        row.mask.as_ref(),
        row.mask_expansion_mm,
        row.mask_windows.as_deref(),
    )?;
    let paste = resolve_pad_paste(
        &row.number,
        row.paste.as_ref(),
        row.paste_windows.as_deref(),
    )?;
    let mut pad = Pad {
        id,
        kind,
        terminal: named_terminal(package, &row.number, row.terminal.as_deref())?,
        number: row.number.clone(),
        position: row.at,
        rotation_mdeg: row.rotation_deg.0,
        side: row.side,
        shape,
        hole,
        mask,
        paste,
        fiducial_role: None,
        vias: Vec::new(),
    };
    pad.fold_rotation()?;
    Ok(pad)
}

/// A slot's hole: oblong (round ends on the long axis) or rectangular.
fn slot_hole(slot: PointNm, plated: bool, shape: SlotShape) -> Hole {
    let PointNm { x_nm: x, y_nm: y } = slot;
    let width_nm = x.min(y);
    let length_nm = x.max(y);
    let angle_mdeg = if y > x {
        Angle::normalized(90_000)
    } else {
        Angle::ZERO
    };
    let hole_shape = match shape {
        SlotShape::Oblong => HoleShape::Slot {
            width_nm,
            length_nm,
            angle_mdeg,
        },
        SlotShape::Rect => HoleShape::Rect {
            width_nm,
            length_nm,
            angle_mdeg,
        },
    };
    Hole {
        shape: hole_shape,
        plated,
        offset: PointNm::ORIGIN,
    }
}

fn slot_pad(id: PadId, row: &SlotRow, package: &PackageDefinition) -> Result<Pad> {
    let (kind, land) = match (row.plated, row.mechanical, row.land) {
        (true, true, Some(land)) => (PadKind::Mechanical, land.0),
        (true, false, Some(land)) => (PadKind::PlatedThrough, land.0),
        (true, _, None) => {
            return Err(invalid(format!(
                "plated slot {} needs its land size",
                row.number
            )));
        }
        (false, true, _) => {
            return Err(invalid(format!(
                "unplated slot {} cannot be mechanical; omit mechanical for an unplated slot",
                row.number
            )));
        }
        (false, false, None) => (PadKind::NonPlatedHole, row.slot),
        (false, false, Some(_)) => {
            return Err(invalid(format!(
                "unplated slot {} has no copper, so no land",
                row.number
            )));
        }
    };
    if row.mechanical && row.terminal.is_some() {
        return Err(invalid(format!(
            "mechanical slot {} cannot land a terminal",
            row.number
        )));
    }
    if !row.plated && row.terminal.is_some() {
        return Err(invalid(format!(
            "unplated slot {} cannot land a terminal",
            row.number
        )));
    }
    let pad_shape = match row.shape {
        SlotShape::Oblong => PadShape::Oblong { size: land },
        SlotShape::Rect => PadShape::Rect { size: land },
    };
    Ok(Pad {
        id,
        kind,
        terminal: named_terminal(package, &row.number, row.terminal.as_deref())?,
        number: row.number.clone(),
        position: row.at,
        rotation_mdeg: Angle::ZERO,
        side: PadSide::Top,
        shape: pad_shape,
        hole: Some(slot_hole(row.slot, row.plated, row.shape)),
        mask: MaskRule::Inherit,
        paste: PasteRule::Inherit,
        fiducial_role: None,
        vias: Vec::new(),
    })
}

fn hole_pad(id: PadId, row: &HoleRow) -> Pad {
    Pad {
        id,
        kind: PadKind::NonPlatedHole,
        terminal: None,
        number: row.number.clone(),
        position: row.at,
        rotation_mdeg: Angle::ZERO,
        side: PadSide::Top,
        shape: PadShape::Circle {
            diameter_nm: row.diameter,
        },
        hole: Some(Hole {
            shape: HoleShape::Round {
                diameter_nm: row.diameter,
            },
            plated: false,
            offset: PointNm::ORIGIN,
        }),
        mask: MaskRule::Inherit,
        paste: PasteRule::Inherit,
        fiducial_role: None,
        vias: Vec::new(),
    }
}

/// The footprint a request makes of the draft `footprint` (lineage `id`),
/// landing `package`. Any problem is an error and nothing else. A pad left
/// without a terminal is reported, not refused: `library.assign_terminals`
/// can finish it and publish still requires it.
pub fn build(
    footprint: &FootprintDefinition,
    package: &PackageDefinition,
    request: &FootprintFromPads,
    id: DefinitionId,
    rules: &ProjectRules,
) -> Result<BuiltPads> {
    let count = request.pads.len() + request.slots.len() + request.holes.len();
    if count == 0 {
        return Err(invalid("the table has no rows".into()));
    }
    if count > MAX_PADS {
        return Err(Error::Limit(format!(
            "footprint.pad_table: a footprint has at most {MAX_PADS} pads"
        )));
    }
    let authored = footprint
        .graphics
        .iter()
        .any(|g| matches!(g.item, super::graphics::Item::Shape { .. }));
    if !request.replace && (!footprint.pads.is_empty() || footprint.source.is_some() || authored) {
        return Err(Error::Conflict(
            "footprint.template_not_empty: the footprint already has content; pass replace to rebuild it from the table".into(),
        ));
    }
    let numbers = request
        .pads
        .iter()
        .map(|r| &r.number)
        .chain(request.slots.iter().map(|r| &r.number))
        .chain(request.holes.iter().map(|r| &r.number));
    if numbers.into_iter().any(|n| n.len() > MAX_LABEL) {
        return Err(Error::Limit(format!(
            "footprint.pad_table: a pad number has at most {MAX_LABEL} bytes"
        )));
    }
    if request.pads.iter().any(|r| r.number.trim().is_empty())
        || request.slots.iter().any(|r| r.number.trim().is_empty())
    {
        return Err(invalid("every pad and slot row needs a number".into()));
    }

    let mut next = super::footprint_drawings::cleared(footprint);
    next.graphics.clear();
    next.next_local = next.next_local.max(1);
    let first = next.next_local;
    let last = u32::try_from(count)
        .ok()
        .and_then(|n| first.checked_add(n))
        .ok_or_else(|| Error::Limit("footprint local identities exhausted".into()))?;
    next.next_local = last;
    let mut ids = (first..last).map(PadId);
    let mut fresh = || {
        ids.next()
            .ok_or_else(|| Error::Limit("footprint local identities exhausted".into()))
    };
    for row in &request.pads {
        next.pads.push(row_pad(fresh()?, row, package)?);
    }
    for row in &request.slots {
        next.pads.push(slot_pad(fresh()?, row, package)?);
    }
    for row in &request.holes {
        next.pads.push(hole_pad(fresh()?, row));
    }
    let pads: Vec<PadId> = next.pads.iter().map(|p| p.id).collect();
    if !next.geometry_finite() {
        return Err(invalid(
            "every position and size must be finite and within ±10000 mm".into(),
        ));
    }
    if request.assign_by_number {
        next =
            footprint_edit::assign_terminals(&next, package, &AssignRule::ByPackageDesignation)?.0;
    }

    // The body first: the courtyard is drawn around it where it will sit.
    let placement = package_fit::envelope_default(package, &next)?;
    let mut placed = package.clone();
    if let Some(p) = placement {
        placed.placement = p;
    }
    let keepouts = next.keepouts.clone();
    let graphics = add_standard_graphics(&mut next, &placed)?;
    if next.keepouts.is_empty() {
        next.keepouts = keepouts;
    }

    let mut problems = Vec::new();
    next.local_findings(id, &mut problems);
    if let Some(problem) = problems
        .iter()
        .find(|f| f.blocks_stage(Stage::Publish) && f.code != "footprint.terminal_required")
    {
        return Err(Error::Invalid(format!(
            "{}: {}",
            problem.code, problem.message
        )));
    }

    let unassigned = next
        .pads
        .iter()
        .filter(|p| p.terminal.is_none() && matches!(p.kind, PadKind::Smd | PadKind::PlatedThrough))
        .map(|p| p.number.clone())
        .collect();
    let unlanded = package
        .terminals
        .iter()
        .filter(|t| !next.pads.iter().any(|p| p.terminal == Some(t.id)))
        .map(|t| t.designation.clone())
        .collect();
    let mut findings: Vec<Finding> = problems
        .into_iter()
        .filter(|f| !f.blocks_stage(Stage::Publish))
        .collect();
    findings.extend(next.lint_with(id, rules));
    findings.extend(package_fit::placement_findings(&placed, &next, id));
    let report = PadTableReport {
        pads,
        graphics,
        unassigned,
        unlanded,
        envelope_moved_to: placement.map(|p| p.translation()),
        findings,
    };
    Ok(BuiltPads {
        footprint: next,
        placement,
        report,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::PackageTerminal;
    use crate::tests::support::{nm, pt};

    fn package_with(designations: &[&str]) -> PackageDefinition {
        PackageDefinition {
            envelope_nm: [nm(10.0), nm(8.0), nm(3.0)],
            terminals: designations
                .iter()
                .enumerate()
                .map(|(idx, d)| PackageTerminal {
                    id: PackageTerminalId(u32::try_from(idx + 1).unwrap_or(1)),
                    designation: (*d).into(),
                })
                .collect(),
            ..PackageDefinition::default()
        }
    }

    fn base_pad(number: &str, at: [f64; 2], size: [f64; 2], terminal: Option<&str>) -> PadRow {
        PadRow {
            number: number.into(),
            at: pt(at),
            size: pt(size),
            shape: RowShape::Rect,
            rotation_deg: Default::default(),
            side: PadSide::Top,
            drill: None,
            terminal: terminal.map(str::to_owned),
            mechanical: false,
            mask: None,
            mask_expansion_mm: None,
            mask_windows: None,
            paste: None,
            paste_windows: None,
        }
    }

    #[test]
    fn pad_row_paste_windows_support_over_pad_warning_and_reject_detached() -> Result<()> {
        let pkg = package_with(&["1", "2"]);
        let mut p1 = base_pad("1", [-1.0, 0.0], [0.5, 0.8], Some("1"));
        p1.paste_windows = Some(vec![PasteWindowSpec {
            at: [0.0, 0.0],
            size: [0.4, 0.6],
        }]);
        let mut p2 = base_pad("2", [1.0, 0.0], [0.5, 0.8], Some("2"));
        // Over-printed stencil aperture extending past the pad while overlapping it.
        p2.paste_windows = Some(vec![PasteWindowSpec {
            at: [0.1, 0.0],
            size: [0.6, 0.9],
        }]);
        let built = build(
            &FootprintDefinition::default(),
            &pkg,
            &FootprintFromPads {
                draft: DefinitionId(1),
                pads: vec![p1, p2],
                slots: vec![],
                holes: vec![],
                assign_by_number: false,
                replace: true,
            },
            DefinitionId(1),
            &ProjectRules::default(),
        )?;
        assert!(matches!(built.footprint.pads[0].paste, PasteRule::Windows(ref w) if w.len() == 1));
        assert!(matches!(built.footprint.pads[1].paste, PasteRule::Windows(ref w) if w.len() == 1));
        assert!(
            built
                .report
                .findings
                .iter()
                .any(|f| f.code == "footprint.paste_window_outside_pad"
                    && !f.blocks_stage(Stage::Publish)),
            "expected advisory warning for over-printed paste window: {:?}",
            built.report.findings
        );

        // Completely detached paste window is refused as a blocking shape error.
        let mut detached = base_pad("1", [-1.0, 0.0], [0.5, 0.8], Some("1"));
        detached.paste_windows = Some(vec![PasteWindowSpec {
            at: [2.0, 0.0],
            size: [0.3, 0.3],
        }]);
        let err = build(
            &FootprintDefinition::default(),
            &pkg,
            &FootprintFromPads {
                draft: DefinitionId(1),
                pads: vec![detached, base_pad("2", [1.0, 0.0], [0.5, 0.8], Some("2"))],
                slots: vec![],
                holes: vec![],
                assign_by_number: false,
                replace: true,
            },
            DefinitionId(1),
            &ProjectRules::default(),
        );
        assert!(
            err.as_ref()
                .is_err_and(|e| e.rule() == Some("footprint.paste_window_shape")),
            "detached paste window must be refused: {err:?}"
        );

        // Empty paste_windows list is refused.
        let mut empty = base_pad("1", [-1.0, 0.0], [0.5, 0.8], Some("1"));
        empty.paste_windows = Some(vec![]);
        let err = build(
            &FootprintDefinition::default(),
            &pkg,
            &FootprintFromPads {
                draft: DefinitionId(1),
                pads: vec![empty],
                slots: vec![],
                holes: vec![],
                assign_by_number: false,
                replace: true,
            },
            DefinitionId(1),
            &ProjectRules::default(),
        );
        assert!(err.is_err(), "empty paste_windows must be refused");
        Ok(())
    }

    #[test]
    fn plated_mechanical_slots_and_drilled_mechanical_pads_pass_without_terminals() -> Result<()> {
        let pkg = package_with(&["1", "2"]);
        let mut drilled_mech = base_pad("MT1", [0.0, 3.0], [1.6, 1.6], None);
        drilled_mech.shape = RowShape::Circle;
        drilled_mech.drill = Some(nm(1.0));
        drilled_mech.mechanical = true;

        let slots: Vec<SlotRow> = [
            ("MP1", [-4.32, -1.5]),
            ("MP2", [4.32, -1.5]),
            ("MP3", [-4.32, 1.5]),
            ("MP4", [4.32, 1.5]),
        ]
        .into_iter()
        .map(|(num, at)| SlotRow {
            number: num.into(),
            at: pt(at),
            slot: pt([0.6, 1.6]),
            land: Some(units::PointMm(pt([1.2, 2.2]))),
            shape: SlotShape::Oblong,
            plated: true,
            mechanical: true,
            terminal: None,
        })
        .collect();

        let built = build(
            &FootprintDefinition::default(),
            &pkg,
            &FootprintFromPads {
                draft: DefinitionId(1),
                pads: vec![
                    base_pad("1", [-1.0, 0.0], [0.5, 0.8], Some("1")),
                    base_pad("2", [1.0, 0.0], [0.5, 0.8], Some("2")),
                    drilled_mech,
                ],
                slots,
                holes: vec![],
                assign_by_number: true,
                replace: true,
            },
            DefinitionId(1),
            &ProjectRules::default(),
        )?;
        assert!(built.report.unassigned.is_empty());
        assert!(built.report.unlanded.is_empty());
        let mt1 = &built.footprint.pads[2];
        assert_eq!(mt1.kind, PadKind::Mechanical);
        assert_eq!(mt1.terminal, None);
        assert!(mt1.hole.is_some_and(|h| h.plated));

        for mp in &built.footprint.pads[3..7] {
            assert_eq!(mp.kind, PadKind::Mechanical);
            assert_eq!(mp.terminal, None);
            assert!(mp.hole.is_some_and(|h| h.plated));
        }

        let mut local = Vec::new();
        built.footprint.local_findings(DefinitionId(1), &mut local);
        assert!(
            local.iter().all(|f| !f.blocks_stage(Stage::Publish)),
            "mechanical stakes and drilled tabs must pass footprint checks: {local:?}"
        );

        // Refuse mechanical: true with a terminal on a slot.
        let bad_slot_term = SlotRow {
            number: "MP1".into(),
            at: pt([-4.32, -1.5]),
            slot: pt([0.6, 1.6]),
            land: Some(units::PointMm(pt([1.2, 2.2]))),
            shape: SlotShape::Oblong,
            plated: true,
            mechanical: true,
            terminal: Some("1".into()),
        };
        assert!(slot_pad(PadId(1), &bad_slot_term, &pkg).is_err());

        // Refuse mechanical: true with plated: false on a slot.
        let bad_slot_unplated = SlotRow {
            number: "MP1".into(),
            at: pt([-4.32, -1.5]),
            slot: pt([0.6, 1.6]),
            land: None,
            shape: SlotShape::Oblong,
            plated: false,
            mechanical: true,
            terminal: None,
        };
        assert!(slot_pad(PadId(1), &bad_slot_unplated, &pkg).is_err());

        // Refuse drilled mechanical pad with a terminal.
        let mut bad_drilled = base_pad("MT1", [0.0, 3.0], [1.6, 1.6], Some("1"));
        bad_drilled.shape = RowShape::Circle;
        bad_drilled.drill = Some(nm(1.0));
        bad_drilled.mechanical = true;
        assert!(row_pad(PadId(1), &bad_drilled, &pkg).is_err());
        Ok(())
    }

    #[test]
    fn g1b_pad_paste_spec_none_inherit_reduction_and_conflict_checks() -> Result<()> {
        // Explicit paste: "none" produces PasteRule::None.
        assert_eq!(
            resolve_pad_paste("1", Some(&PadPasteSpec::None), None)?,
            PasteRule::None
        );
        // Omitting both gives PasteRule::Inherit.
        assert_eq!(resolve_pad_paste("1", None, None)?, PasteRule::Inherit);
        assert_eq!(
            resolve_pad_paste("1", Some(&PadPasteSpec::Inherit), None)?,
            PasteRule::Inherit
        );
        // ReductionMm / ReductionNm resolve cleanly.
        assert_eq!(
            resolve_pad_paste("1", Some(&PadPasteSpec::ReductionMm(0.05)), None)?,
            PasteRule::Reduction(nm(0.05))
        );
        assert_eq!(
            resolve_pad_paste("1", Some(&PadPasteSpec::ReductionNm(nm(0.02))), None)?,
            PasteRule::Reduction(nm(0.02))
        );
        // Non-finite reduction refused.
        assert!(resolve_pad_paste("1", Some(&PadPasteSpec::ReductionMm(f64::NAN)), None).is_err());
        // Empty paste_windows refused with guidance to use paste: "none".
        let err = resolve_pad_paste("1", None, Some(&[]));
        assert!(
            err.as_ref()
                .is_err_and(|e| e.to_string().contains("paste: \"none\"")),
            "expected empty paste_windows refusal with paste: \"none\" guidance, got {err:?}"
        );
        // Conflicts between paste and paste_windows refused.
        let win = [PasteWindowSpec {
            at: [0.0, 0.0],
            size: [0.4, 0.4],
        }];
        assert!(resolve_pad_paste("1", Some(&PadPasteSpec::None), Some(&win)).is_err());
        assert!(resolve_pad_paste("1", Some(&PadPasteSpec::Inherit), Some(&win)).is_err());
        assert!(
            resolve_pad_paste("1", Some(&PadPasteSpec::ReductionMm(0.05)), Some(&win)).is_err()
        );

        // End-to-end build with paste: "none" on PadRow.
        let pkg = package_with(&["1", "2"]);
        let mut p1 = base_pad("1", [-1.0, 0.0], [0.5, 0.8], Some("1"));
        p1.paste = Some(PadPasteSpec::None);
        let p2 = base_pad("2", [1.0, 0.0], [0.5, 0.8], Some("2"));
        let built = build(
            &FootprintDefinition::default(),
            &pkg,
            &FootprintFromPads {
                draft: DefinitionId(1),
                pads: vec![p1, p2],
                slots: vec![],
                holes: vec![],
                assign_by_number: false,
                replace: true,
            },
            DefinitionId(1),
            &ProjectRules::default(),
        )?;
        assert_eq!(built.footprint.pads[0].paste, PasteRule::None);
        assert_eq!(built.footprint.pads[1].paste, PasteRule::Inherit);
        Ok(())
    }

    #[test]
    fn g6a_pec11r_rectangular_plated_opening_uses_rect_hole_and_rect_land() -> Result<()> {
        let pkg = package_with(&["A", "C", "B"]);
        // Bourns PEC11R style 1.8 x 2.6 mm rectangular plated mounting opening with 2.4 x 3.2 mm rect land.
        let rect_stake = SlotRow {
            number: "MP1".into(),
            at: pt([-5.6, 0.0]),
            slot: pt([1.8, 2.6]),
            land: Some(units::PointMm(pt([2.4, 3.2]))),
            shape: SlotShape::Rect,
            plated: true,
            mechanical: true,
            terminal: None,
        };
        let built = build(
            &FootprintDefinition::default(),
            &pkg,
            &FootprintFromPads {
                draft: DefinitionId(1),
                pads: vec![
                    base_pad("A", [-2.5, -7.0], [1.6, 1.6], Some("A")),
                    base_pad("C", [0.0, -7.0], [1.6, 1.6], Some("C")),
                    base_pad("B", [2.5, -7.0], [1.6, 1.6], Some("B")),
                ],
                slots: vec![rect_stake],
                holes: vec![],
                assign_by_number: false,
                replace: true,
            },
            DefinitionId(1),
            &ProjectRules::default(),
        )?;
        let mp = &built.footprint.pads[3];
        assert_eq!(mp.kind, PadKind::Mechanical);
        assert!(matches!(mp.shape, PadShape::Rect { size } if size == pt([2.4, 3.2])));
        assert!(matches!(
            mp.hole,
            Some(Hole {
                shape: HoleShape::Rect {
                    width_nm,
                    length_nm,
                    angle_mdeg,
                },
                plated: true,
                ..
            }) if width_nm == nm(1.8)
                && length_nm == nm(2.6)
                && angle_mdeg == Angle::normalized(90_000)
        ));
        // Annular ring around all 4 corners of the 1.8 x 2.6 mm rect opening in a 2.4 x 3.2 mm rect land is 0.30 mm.
        let pad_shape = mp.shape.outline(CHECK_CHORD_MM);
        let hole_shape = mp
            .hole
            .as_ref()
            .ok_or_else(|| Error::Invalid("expected rect hole".into()))?
            .shape();
        let ring = crate::layout::annular_ring(&pad_shape, &hole_shape);
        assert!(
            (ring - 0.30).abs() < 1e-4,
            "expected 0.30 mm annular ring at rect corners, got {ring}"
        );
        Ok(())
    }
}
