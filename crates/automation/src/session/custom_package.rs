//! `library.create_custom_package`: atomic ground-up creation of a linked
//! custom component, symbol, package, footprint and binding directly from
//! datasheet geometry (including `PadShape::Custom` stepped copper polygons
//! and explicit paste windows), without requiring a shipped generator family.
use super::kicad::MountingStyle;
use super::{Error, Result, Session, hosted};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sparksmith_core::commands::Outcome;
use sparksmith_core::diagnostics::Stage;
use sparksmith_core::functions::{Direction, TerminalFunctions};
use sparksmith_core::geometry::{
    Bounds, Point, Shape, distance, polygon_self_intersects, signed_area2, size_valid,
};
use sparksmith_core::ids::{
    BindingRef, DefinitionId, DefinitionKind, DefinitionRef, FootprintRef, FunctionId, GraphicId,
    PackageRef, PackageTerminalId, PadId, Revision, SymbolRef, TerminalId,
};
use sparksmith_core::library::footprint_drawings::{
    ASSEMBLY_STROKE_MM, COURTYARD_EXCESS_MM, COURTYARD_ROUND_MM, COURTYARD_STROKE_MM,
    SILK_PAD_CLEARANCE_MM, courtyard_from, silk_outline,
};
use sparksmith_core::library::graphics::{
    DrawingLayer, FOOTPRINT_TEXT_HEIGHT_MM, Fill, FootprintGraphic, Item, Polarity, SILK_STROKE_MM,
    ShapeNm, Side, designator_placeholder,
};
use sparksmith_core::library::pad_table::{
    self, FootprintFromPads, HoleRow, MaskWindowSpec, PadMaskSpec, PadPasteSpec, PadRow,
    PadTableReport, SlotRow,
};
use sparksmith_core::library::{
    BindingDefinition, CHECK_CHORD_MM, ComponentDefinition, Definition, DefinitionMeta,
    FootprintDefinition, FootprintKeepout, KeepoutScope, MAX_FOOTPRINT_KEEPOUTS, MAX_LABEL,
    MAX_NOTE, MAX_PADS, ModelPlacement, Outline, PackageDefinition, PackageLead, PackageModel,
    PackageTerminal, Pad, PadKind, PadShape, PadSide, Terminal, TerminalClass, TerminalMap,
    designator_prefix_valid, package_fit, symbol_blocks,
};
use sparksmith_core::units::{Angle, Nm, PointNm};
use sparksmith_core::{LibraryCommand, Operation, Query, QueryResult};
use std::collections::{BTreeMap, BTreeSet};

/// Minimum declared terminals on a custom package.
const MIN_TERMINALS: usize = 1;
/// Maximum declared terminals on a custom package.
const MAX_CUSTOM_TERMINALS: usize = 512;
/// Minimum vertices in a custom pad polygon outline.
const MIN_CUSTOM_OUTLINE_VERTICES: usize = 3;
/// Maximum vertices in a custom pad polygon outline.
const MAX_CUSTOM_OUTLINE_VERTICES: usize = 64;
/// Maximum allowed distance (mm) from a declared lead contact to the bounding
/// box of at least one assigned copper pad (supports small datasheet land
/// shifts such as BME280's 0.05 mm outward shift and WS2812B-2020's 1.00 vs
/// 1.10 mm pitch while catching misnumbered or mirrored pad tables).
const MAX_CONTACT_OFFSET_MM: f64 = 0.50;
/// Radius of the silkscreen pin-1 polarity dot, in millimetres.
const PIN1_DOT_RADIUS_MM: f64 = 0.15;

/// One datasheet terminal and its exact seating-plane lead contact point (`z = 0`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CustomTerminalSpec {
    /// Exact datasheet terminal designation (e.g. `"1"`, `"A1"`, `"TAB"`).
    pub designation: String,
    /// Exact lead contact point `[x_mm, y_mm]` at `z = 0` in the package frame,
    /// stored separately from PCB land centres. Required unless `unlanded: true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact_mm: Option<[f64; 2]>,
    /// Explicit opt-in for a numbered physical terminal with no PCB land
    /// (e.g. a cropped TO-252 center lead or upright TO-220 tab internally
    /// tied to a landed terminal via `logical_terminals`).
    #[serde(default)]
    pub unlanded: bool,
}

/// One copper keep-out zone on a custom package (e.g. an RF module's PCB
/// antenna keep-out area), in footprint-local millimetres.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CustomKeepoutSpec {
    /// Display name (e.g. `"antenna"`, `"rf_keepout"`).
    #[serde(default)]
    pub name: String,
    /// Closed polygon vertices `[x_mm, y_mm]` (3..=64 unique vertices).
    /// Provide either `outline` or `rect`, not both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outline: Option<Vec<[f64; 2]>>,
    /// Axis-aligned rectangle `[[min_x, min_y], [max_x, max_y]]` in mm.
    /// Provide either `rect` or `outline`, not both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rect: Option<[[f64; 2]; 2]>,
    /// Which copper layers the keep-out covers (`all_copper`, `component_side`, `opposite_side`).
    #[serde(default)]
    pub scope: KeepoutScope,
    /// Also forbid other components' pads inside this keep-out.
    #[serde(default)]
    pub forbid_pads: bool,
}

pub use sparksmith_core::library::pad_table::PasteWindowSpec;

/// One custom closed-polygon copper pad (for stepped thermal flanges, etc.).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CustomPadRow {
    /// Pad number as printed in the datasheet.
    pub number: String,
    /// Pad origin `[x_mm, y_mm]` in the footprint frame.
    pub at: [f64; 2],
    /// 3..=64 closed-polygon vertices `[x_mm, y_mm]` in pad-local millimetres.
    pub outline: Vec<[f64; 2]>,
    #[serde(default)]
    pub side: PadSide,
    /// Package terminal designation this pad lands (required unless `mechanical`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
    /// Copper that intentionally lands no terminal (mounting tab / shield anchor).
    #[serde(default)]
    pub mechanical: bool,
    /// Exposed thermal pad (`PadKind::ExposedThermal`).
    #[serde(default)]
    pub exposed_thermal: bool,
    /// Optional per-pad solder-paste mode (`inherit`, `none`, or structured reduction).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paste: Option<PadPasteSpec>,
    /// Optional explicit rectangular solder-paste stencil apertures in pad-local mm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paste_windows: Option<Vec<PasteWindowSpec>>,
    /// Optional per-pad solder-mask mode (`inherit`, `tented`, `smd`, `nsmd`, or structured expansion).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mask: Option<PadMaskSpec>,
    /// Optional per-pad solder-mask expansion in mm (positive for NSMD, negative for SMD).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mask_expansion_mm: Option<f64>,
    /// Optional explicit rectangular solder-mask aperture windows in pad-local mm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mask_windows: Option<Vec<MaskWindowSpec>>,
}

/// One logical electrical component terminal mapping one or more permanently
/// tied physical package terminals (e.g. switch contacts 1+2 or regulator pin 3 + TAB).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LogicalTerminalSpec {
    /// Electrical terminal name (e.g. `"A"`, `"B"`, `"GND"`, `"1"`).
    pub name: String,
    /// Non-empty list of physical `terminals[].designation` values permanently
    /// tied to this electrical terminal.
    pub terminals: Vec<String>,
}

/// `library.create_custom_package`: atomically create a linked custom
/// component, symbol, package, footprint and binding directly from datasheet
/// geometry.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CreateCustomPackageParams {
    /// Display name of the custom component/package (e.g. `"Bosch BME280 LGA-8"`).
    pub name: String,
    /// Component designator prefix (1–8 uppercase ASCII letters, e.g. `"U"`, `"D"`, `"SW"`).
    pub designator_prefix: String,
    /// Optional human-readable description.
    #[serde(default)]
    pub description: String,
    /// Datasheet or drawing provenance note.
    pub provenance: String,
    /// Optional canonical package code (e.g. `"LGA-8"`, `"KTT0005B"`), indexed
    /// in package metadata so `pkg:` catalog search finds it cleanly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_code: Option<String>,
    /// Physical PCB mounting style (`surface_mount`, `through_hole`, or `mixed`).
    pub mounting: MountingStyle,
    /// Nominal package envelope `[length_x, width_y, height_z]` in millimetres.
    pub envelope_mm: [f64; 3],
    /// Optional maximum-tolerance envelope `[length_x, width_y, height_z]` in mm;
    /// the courtyard encloses `max(envelope_mm, envelope_max_mm, pad_extents)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub envelope_max_mm: Option<[f64; 3]>,
    /// Optional declared depth below `z = 0` (in mm, `0.0..=25.0`) for mid-mount
    /// connectors whose body intentionally sits inside a board cutout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mid_mount_depth_mm: Option<f64>,
    /// 1..=512 package terminals with their exact seating-plane contact points.
    pub terminals: Vec<CustomTerminalSpec>,
    /// Optional explicit logical electrical terminals grouping permanently tied
    /// physical terminals (e.g. switch pairs 1+2 / 3+4 or regulator pin 3 + TAB).
    /// When provided, every physical terminal in `terminals` must appear in
    /// exactly one group. When omitted, each physical terminal maps 1-to-1.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub logical_terminals: Vec<LogicalTerminalSpec>,
    /// Standard pad rows (`rect`, `rounded`, `oblong`, `circle`, SMD or drilled).
    #[serde(default)]
    pub pads: Vec<PadRow>,
    /// Custom closed-polygon copper pads (`PadShape::Custom`).
    #[serde(default)]
    pub custom_pads: Vec<CustomPadRow>,
    /// Plated or unplated milled slots.
    #[serde(default)]
    pub slots: Vec<SlotRow>,
    /// Unplated locating/mounting holes (NPTH).
    #[serde(default)]
    pub holes: Vec<HoleRow>,
    /// Optional copper/antenna keep-out zones in footprint-local millimetres.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keepouts: Vec<CustomKeepoutSpec>,
    /// Optional explicit datasheet courtyard `[width_x, height_y]` in mm,
    /// centred on the footprint origin (must enclose max envelope and all pads).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub courtyard_mm: Option<[f64; 2]>,
    /// Validate and check publish readiness on a fork without modifying the project.
    #[serde(default)]
    pub dry_run: bool,
    /// Expected document revision.
    pub expected_revision: u64,
}

/// Created component root and all 5 linked draft revisions, matching the shape
/// `part-design` reads at `/outcome/report/root` and `/outcome/report/revisions`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct CustomPackageReport {
    pub root: DefinitionRef,
    pub revisions: Vec<DefinitionRef>,
}

/// Outcome envelope matching `library.generate_part`'s `outcome.report` path.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct CustomPackageOutcome {
    pub report: CustomPackageReport,
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Document(sparksmith_core::Error::Invalid(format!(
        "custom_package: {}",
        message.into()
    )))
}

fn is_printable_label(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= MAX_LABEL && !s.chars().any(char::is_control)
}

fn is_printable_note(s: &str) -> bool {
    s.len() <= MAX_NOTE && !s.chars().any(|c| c.is_control() && c != '\n')
}

fn bounded_label(base: &str, suffix: &str) -> String {
    let base = base.trim();
    if base.len() + suffix.len() <= MAX_LABEL {
        return format!("{base}{suffix}");
    }
    let keep = MAX_LABEL.saturating_sub(suffix.len());
    let mut end = keep.min(base.len());
    while end > 0 && !base.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", base[..end].trim_end())
}

fn bounded_note(text: &str) -> String {
    if text.len() <= MAX_NOTE {
        return text.to_owned();
    }
    let mut end = MAX_NOTE;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].trim_end().to_owned()
}

fn distance_to_bounds(pt: Point, bounds: Bounds) -> f64 {
    let dx = if pt[0] < bounds.min[0] {
        bounds.min[0] - pt[0]
    } else if pt[0] > bounds.max[0] {
        pt[0] - bounds.max[0]
    } else {
        0.0
    };
    let dy = if pt[1] < bounds.min[1] {
        bounds.min[1] - pt[1]
    } else if pt[1] > bounds.max[1] {
        pt[1] - bounds.max[1]
    } else {
        0.0
    };
    dx.hypot(dy)
}

fn resolve_terminal(
    package: &PackageDefinition,
    pad_number: &str,
    terminal: Option<&str>,
) -> Result<Option<PackageTerminalId>> {
    let Some(designation) = terminal else {
        return Ok(None);
    };
    let mut matches = package
        .terminals
        .iter()
        .filter(|t| t.designation == designation);
    match (matches.next(), matches.next()) {
        (Some(t), None) => Ok(Some(t.id)),
        (None, _) => Err(invalid(format!(
            "custom pad {pad_number} names terminal '{designation}', which is not declared in terminals"
        ))),
        (Some(_), Some(_)) => Err(invalid(format!(
            "custom pad {pad_number} names terminal '{designation}', which appears more than once"
        ))),
    }
}

fn build_custom_pad(id: PadId, row: &CustomPadRow, package: &PackageDefinition) -> Result<Pad> {
    if !is_printable_label(&row.number) {
        return Err(invalid(
            "every custom pad needs a non-empty printable number (at most 128 bytes)",
        ));
    }
    if row.mechanical && row.exposed_thermal {
        return Err(invalid(format!(
            "custom pad {} cannot be both mechanical and exposed_thermal",
            row.number
        )));
    }
    if row.mechanical && row.terminal.is_some() {
        return Err(invalid(format!(
            "custom pad {} is mechanical and cannot bind a terminal",
            row.number
        )));
    }
    if !row.at[0].is_finite() || !row.at[1].is_finite() {
        return Err(invalid(format!(
            "custom pad {} position must be finite",
            row.number
        )));
    }
    let position = PointNm::from_mm_f64_rounded(row.at)?;

    let mut pts: Vec<Point> = Vec::with_capacity(row.outline.len());
    for pt in &row.outline {
        if !pt[0].is_finite() || !pt[1].is_finite() {
            return Err(invalid(format!(
                "custom pad {} outline vertices must be finite",
                row.number
            )));
        }
        pts.push(*pt);
    }
    while pts.len() >= 2 {
        if let (Some(&first), Some(&last)) = (pts.first(), pts.last())
            && distance(first, last) <= 1e-9
        {
            pts.pop();
        } else {
            break;
        }
    }
    if !(MIN_CUSTOM_OUTLINE_VERTICES..=MAX_CUSTOM_OUTLINE_VERTICES).contains(&pts.len()) {
        return Err(invalid(format!(
            "custom pad {} outline needs {MIN_CUSTOM_OUTLINE_VERTICES}..={MAX_CUSTOM_OUTLINE_VERTICES} unique vertices (got {})",
            row.number,
            pts.len()
        )));
    }
    let outline = Outline::from_polygon_mm(&pts)?;
    let ring = outline.flatten(CHECK_CHORD_MM);
    if !outline.closed() || ring.len() < MIN_CUSTOM_OUTLINE_VERTICES {
        return Err(invalid(format!(
            "custom pad {} outline must be a closed polygon with at least {MIN_CUSTOM_OUTLINE_VERTICES} vertices",
            row.number
        )));
    }
    if polygon_self_intersects(&ring) {
        return Err(invalid(format!(
            "custom pad {} outline must not self-intersect",
            row.number
        )));
    }
    if signed_area2(&ring).abs() <= 1e-9
        || !Bounds::of(ring.iter().copied()).is_some_and(|b| size_valid(&b.size()))
    {
        return Err(invalid(format!(
            "custom pad {} outline must be a closed non-degenerate polygon with positive area",
            row.number
        )));
    }

    let kind = if row.mechanical {
        PadKind::Mechanical
    } else if row.exposed_thermal {
        PadKind::ExposedThermal
    } else {
        PadKind::Smd
    };
    let terminal = resolve_terminal(package, &row.number, row.terminal.as_deref())?;

    let paste = pad_table::resolve_pad_paste(
        &row.number,
        row.paste.as_ref(),
        row.paste_windows.as_deref(),
    )?;

    let pad_shape = PadShape::Custom { outline };
    let mask = pad_table::resolve_pad_mask(
        &row.number,
        &pad_shape,
        row.mask.as_ref(),
        row.mask_expansion_mm,
        row.mask_windows.as_deref(),
    )?;

    Ok(Pad {
        id,
        kind,
        fiducial_role: None,
        terminal,
        number: row.number.clone(),
        position,
        rotation_mdeg: Angle::ZERO,
        side: row.side,
        shape: pad_shape,
        hole: None,
        mask,
        paste,
        vias: Vec::new(),
    })
}

fn build_custom_keepout(idx: usize, spec: &CustomKeepoutSpec) -> Result<FootprintKeepout> {
    let label = if spec.name.trim().is_empty() {
        format!("#{}", idx + 1)
    } else {
        spec.name.trim().to_owned()
    };
    if !spec.name.is_empty() && !is_printable_label(&spec.name) {
        return Err(invalid(format!(
            "keepouts[{idx}].name must be printable and at most {MAX_LABEL} bytes"
        )));
    }
    let pts: Vec<Point> = match (&spec.outline, &spec.rect) {
        (Some(_), Some(_)) => {
            return Err(invalid(format!(
                "keepout {label} must specify either outline or rect, not both"
            )));
        }
        (None, None) => {
            return Err(invalid(format!(
                "keepout {label} must specify either outline or rect"
            )));
        }
        (Some(raw), None) => {
            let mut pts = Vec::with_capacity(raw.len());
            for pt in raw {
                if !pt[0].is_finite() || !pt[1].is_finite() {
                    return Err(invalid(format!(
                        "keepout {label} outline vertices must be finite"
                    )));
                }
                pts.push(*pt);
            }
            while pts.len() >= 2 {
                if let (Some(&first), Some(&last)) = (pts.first(), pts.last())
                    && distance(first, last) <= 1e-9
                {
                    pts.pop();
                } else {
                    break;
                }
            }
            if !(MIN_CUSTOM_OUTLINE_VERTICES..=MAX_CUSTOM_OUTLINE_VERTICES).contains(&pts.len()) {
                return Err(invalid(format!(
                    "keepout {label} outline needs {MIN_CUSTOM_OUTLINE_VERTICES}..={MAX_CUSTOM_OUTLINE_VERTICES} unique vertices (got {})",
                    pts.len()
                )));
            }
            pts
        }
        (None, Some([min, max])) => {
            if !min[0].is_finite()
                || !min[1].is_finite()
                || !max[0].is_finite()
                || !max[1].is_finite()
            {
                return Err(invalid(format!(
                    "keepout {label} rect coordinates must be finite"
                )));
            }
            let size = [max[0] - min[0], max[1] - min[1]];
            if !size_valid(&size) {
                return Err(invalid(format!(
                    "keepout {label} rect must have positive finite dimensions (got max < min or zero area)"
                )));
            }
            vec![*min, [max[0], min[1]], *max, [min[0], max[1]]]
        }
    };
    let outline = Outline::from_polygon_mm(&pts)?;
    let ring = outline.flatten(CHECK_CHORD_MM);
    if !outline.closed() || ring.len() < MIN_CUSTOM_OUTLINE_VERTICES {
        return Err(invalid(format!(
            "keepout {label} must be a closed polygon with at least {MIN_CUSTOM_OUTLINE_VERTICES} vertices"
        )));
    }
    if polygon_self_intersects(&ring) {
        return Err(invalid(format!(
            "keepout {label} outline must not self-intersect"
        )));
    }
    if signed_area2(&ring).abs() <= 1e-9
        || !Bounds::of(ring.iter().copied()).is_some_and(|b| size_valid(&b.size()))
    {
        return Err(invalid(format!(
            "keepout {label} must be a non-degenerate polygon with positive area"
        )));
    }
    Ok(FootprintKeepout {
        name: spec.name.trim().to_owned(),
        outline,
        scope: spec.scope,
        forbid_pads: spec.forbid_pads,
    })
}

fn shape_graphic(
    id: GraphicId,
    layer: DrawingLayer,
    shape: Shape,
    width_mm: f64,
    fill: Fill,
) -> Result<FootprintGraphic> {
    Ok(FootprintGraphic {
        id,
        layer,
        side: Side::Component,
        item: Item::Shape {
            shape: ShapeNm::from_mm_rounded(&shape)?,
            width_nm: Nm::from_mm_f64_rounded(width_mm)?,
            fill,
        },
    })
}

fn allocate_graphic_id(footprint: &mut FootprintDefinition) -> Result<GraphicId> {
    let id = GraphicId(footprint.next_local);
    footprint.next_local = footprint
        .next_local
        .checked_add(1)
        .ok_or_else(|| invalid("footprint local identities exhausted"))?;
    Ok(id)
}

fn build_footprint_graphics(
    footprint: &mut FootprintDefinition,
    nominal_bounds: Bounds,
    max_envelope_bounds: Bounds,
    courtyard_mm: Option<[f64; 2]>,
    pin1_terminal: Option<PackageTerminalId>,
) -> Result<Vec<GraphicId>> {
    let required_bounds = footprint
        .pads
        .iter()
        .map(Pad::bounds)
        .chain(std::iter::once(max_envelope_bounds))
        .reduce(Bounds::union)
        .unwrap_or(max_envelope_bounds);

    let courtyard_shape = match courtyard_mm {
        Some([cw, ch]) => {
            let cy_bounds = Bounds {
                min: [-cw / 2.0, -ch / 2.0],
                max: [cw / 2.0, ch / 2.0],
            };
            const TOL: f64 = 1e-6;
            if cy_bounds.min[0] > required_bounds.min[0] + TOL
                || cy_bounds.max[0] < required_bounds.max[0] - TOL
                || cy_bounds.min[1] > required_bounds.min[1] + TOL
                || cy_bounds.max[1] < required_bounds.max[1] - TOL
            {
                let min_w = 2.0
                    * required_bounds.min[0]
                        .abs()
                        .max(required_bounds.max[0].abs());
                let min_h = 2.0
                    * required_bounds.min[1]
                        .abs()
                        .max(required_bounds.max[1].abs());
                return Err(invalid(format!(
                    "courtyard_mm [{cw:.3}, {ch:.3}] does not enclose the max envelope and all pads (need at least [{min_w:.3}, {min_h:.3}] mm)"
                )));
            }
            Shape::rect(cy_bounds.min, cy_bounds.max)
        }
        None => courtyard_from(
            &footprint.pads,
            Some(max_envelope_bounds),
            COURTYARD_EXCESS_MM,
            COURTYARD_ROUND_MM,
        )
        .unwrap_or_else(|| Shape::rect(max_envelope_bounds.min, max_envelope_bounds.max)),
    };

    let courtyard_bounds = courtyard_shape.bounds(0.0);
    let mut added = Vec::new();

    // 1. Assembly outline (nominal body).
    let id = allocate_graphic_id(footprint)?;
    footprint.graphics.push(shape_graphic(
        id,
        DrawingLayer::Assembly,
        Shape::rect(nominal_bounds.min, nominal_bounds.max),
        ASSEMBLY_STROKE_MM,
        Fill::None,
    )?);
    added.push(id);

    // 2. Silkscreen outline broken cleanly around all pad mask openings.
    for seg in silk_outline(footprint, max_envelope_bounds) {
        let id = allocate_graphic_id(footprint)?;
        footprint.graphics.push(shape_graphic(
            id,
            DrawingLayer::Silkscreen,
            seg,
            SILK_STROKE_MM,
            Fill::None,
        )?);
        added.push(id);
    }

    // 3. Courtyard outline.
    let id = allocate_graphic_id(footprint)?;
    footprint.graphics.push(shape_graphic(
        id,
        DrawingLayer::Courtyard,
        courtyard_shape,
        COURTYARD_STROKE_MM,
        Fill::None,
    )?);
    added.push(id);

    // 4. Pin-1 polarity dot placed cleanly outside all pad mask keep-outs and max envelope.
    let pin1_pad = pin1_terminal
        .and_then(|t| {
            footprint
                .pads
                .iter()
                .find(|p| p.terminal == Some(t) && p.kind != PadKind::NonPlatedHole)
        })
        .or_else(|| {
            footprint
                .pads
                .iter()
                .find(|p| p.terminal.is_some() && p.kind != PadKind::NonPlatedHole)
        });
    if let Some(pin1) = pin1_pad {
        let pin1_id = pin1.id;
        let pin1_pos = pin1.position();
        let keepout_bounds = footprint
            .pads
            .iter()
            .map(|p| {
                let margin = SILK_PAD_CLEARANCE_MM + SILK_STROKE_MM / 2.0;
                if let Some(grow) = p.mask_expansion(&footprint.defaults) {
                    p.bounds().inflated(grow.max(0.0) + margin)
                } else {
                    let mask_bounds = p
                        .mask_openings(&footprint.defaults, CHECK_CHORD_MM * 10.0)
                        .into_iter()
                        .map(|s| s.bounds(0.0))
                        .reduce(Bounds::union);
                    let combined = match mask_bounds {
                        Some(mb) => p.bounds().union(mb),
                        None => p.bounds(),
                    };
                    combined.inflated(margin)
                }
            })
            .chain(std::iter::once(
                max_envelope_bounds.inflated(SILK_STROKE_MM),
            ))
            .reduce(Bounds::union)
            .unwrap_or(max_envelope_bounds);
        let pad_margin = PIN1_DOT_RADIUS_MM + SILK_STROKE_MM;
        let dot_center = if pin1_pos[0].abs() >= pin1_pos[1].abs() {
            let x = if pin1_pos[0] >= 0.0 {
                keepout_bounds.max[0] + pad_margin
            } else {
                keepout_bounds.min[0] - pad_margin
            };
            [x, pin1_pos[1]]
        } else {
            let y = if pin1_pos[1] >= 0.0 {
                keepout_bounds.max[1] + pad_margin
            } else {
                keepout_bounds.min[1] - pad_margin
            };
            [pin1_pos[0], y]
        };
        let dot_id = allocate_graphic_id(footprint)?;
        footprint.graphics.push(shape_graphic(
            dot_id,
            DrawingLayer::Silkscreen,
            Shape::Circle {
                center: dot_center,
                radius: PIN1_DOT_RADIUS_MM,
            },
            SILK_STROKE_MM,
            Fill::Solid,
        )?);
        added.push(dot_id);
        footprint.polarity = Some(Polarity {
            pad: pin1_id,
            markers: vec![dot_id],
        });
    }

    // 5. Silkscreen and assembly designator placeholders.
    let centre = nominal_bounds.center();
    let silk_at = [
        centre[0],
        courtyard_bounds.max[1] + FOOTPRINT_TEXT_HEIGHT_MM / 2.0 + SILK_STROKE_MM,
    ];
    let silk_id = allocate_graphic_id(footprint)?;
    footprint.graphics.push(designator_placeholder(
        silk_id,
        PointNm::from_mm_f64_rounded(silk_at)?,
        DrawingLayer::Silkscreen,
    ));
    added.push(silk_id);

    let asm_id = allocate_graphic_id(footprint)?;
    let mut assembly_text = designator_placeholder(
        asm_id,
        PointNm::from_mm_f64_rounded(centre)?,
        DrawingLayer::Assembly,
    );
    if let Item::Text(text) = &mut assembly_text.item {
        let [w, h] = nominal_bounds.size();
        text.height_nm =
            Nm::from_mm_f64_rounded((0.5 * w.min(h)).clamp(0.1, FOOTPRINT_TEXT_HEIGHT_MM))?;
    }
    footprint.graphics.push(assembly_text);
    added.push(asm_id);

    Ok(added)
}

impl Session {
    /// `library.create_custom_package`.
    pub(super) fn create_custom_package(
        &mut self,
        params: CreateCustomPackageParams,
    ) -> Result<Value> {
        // Check revision up front so stale revisions fail before any work.
        self.engine.check_revision(params.expected_revision)?;

        // 1. Metadata & envelope validation.
        if !is_printable_label(&params.name) {
            return Err(invalid(
                "name must be non-empty, printable, and at most 128 bytes",
            ));
        }
        if !designator_prefix_valid(&params.designator_prefix) {
            return Err(invalid(format!(
                "designator_prefix '{}' must be 1–8 uppercase ASCII letters",
                params.designator_prefix
            )));
        }
        if params.provenance.trim().is_empty() || !is_printable_note(&params.provenance) {
            return Err(invalid(
                "provenance must be non-empty, printable, and at most 4096 bytes",
            ));
        }
        if !is_printable_note(&params.description) {
            return Err(invalid(
                "description must be printable and at most 4096 bytes",
            ));
        }
        if let Some(code) = &params.package_code
            && !is_printable_label(code)
        {
            return Err(invalid(
                "package_code must be non-empty, printable, and at most 128 bytes",
            ));
        }
        if !size_valid(&params.envelope_mm) {
            return Err(invalid(
                "envelope_mm must have 3 positive finite dimensions in 0.01..=1000 mm",
            ));
        }
        let max_envelope = match params.envelope_max_mm {
            Some(max_mm) => {
                if !size_valid(&max_mm) {
                    return Err(invalid(
                        "envelope_max_mm must have 3 positive finite dimensions in 0.01..=1000 mm",
                    ));
                }
                for (axis, (nom, max)) in ["length", "width", "height"]
                    .into_iter()
                    .zip(params.envelope_mm.into_iter().zip(max_mm))
                {
                    if max + 1e-9 < nom {
                        return Err(invalid(format!(
                            "envelope_max_mm {axis} ({max} mm) must be >= envelope_mm {axis} ({nom} mm)"
                        )));
                    }
                }
                [
                    params.envelope_mm[0].max(max_mm[0]),
                    params.envelope_mm[1].max(max_mm[1]),
                    params.envelope_mm[2].max(max_mm[2]),
                ]
            }
            None => params.envelope_mm,
        };
        if let Some(cy) = params.courtyard_mm
            && !size_valid(&cy)
        {
            return Err(invalid(
                "courtyard_mm must have 2 positive finite dimensions in 0.01..=1000 mm",
            ));
        }
        let mid_mount_depth_nm = match params.mid_mount_depth_mm {
            Some(depth) => {
                if !depth.is_finite() || !(0.0..=25.0).contains(&depth) {
                    return Err(invalid(format!(
                        "mid_mount_depth_mm must be finite and within 0..=25 mm (got {depth})"
                    )));
                }
                (depth > 0.0)
                    .then(|| Nm::from_mm_f64_rounded(depth))
                    .transpose()?
            }
            None => None,
        };

        // 2. Terminal validation (1..=512 unique non-empty designations + finite contacts).
        if !(MIN_TERMINALS..=MAX_CUSTOM_TERMINALS).contains(&params.terminals.len()) {
            return Err(invalid(format!(
                "terminals must contain {MIN_TERMINALS}..={MAX_CUSTOM_TERMINALS} entries (got {})",
                params.terminals.len()
            )));
        }
        let mut seen_designations = BTreeSet::new();
        let mut package_terminals = Vec::with_capacity(params.terminals.len());
        let mut package_leads = Vec::with_capacity(params.terminals.len());
        let mut declared_unlanded = Vec::new();
        for (idx, spec) in params.terminals.iter().enumerate() {
            if !is_printable_label(&spec.designation) {
                return Err(invalid(format!(
                    "terminal #{} designation must be non-empty, printable, and at most 128 bytes",
                    idx + 1
                )));
            }
            if !seen_designations.insert(spec.designation.as_str()) {
                return Err(invalid(format!(
                    "duplicate terminal designation '{}'",
                    spec.designation
                )));
            }
            let tid =
                u32::try_from(idx + 1).map_err(|_| invalid("terminal local identity overflow"))?;
            let pkg_tid = PackageTerminalId(tid);
            package_terminals.push(PackageTerminal {
                id: pkg_tid,
                designation: spec.designation.clone(),
            });
            if spec.unlanded {
                if let Some(pt) = spec.contact_mm
                    && (!pt[0].is_finite() || !pt[1].is_finite())
                {
                    return Err(invalid(format!(
                        "terminal '{}' contact_mm must be finite",
                        spec.designation
                    )));
                }
                declared_unlanded.push(pkg_tid);
            } else {
                let Some(contact) = spec.contact_mm else {
                    return Err(invalid(format!(
                        "terminal '{}' requires contact_mm (or set unlanded: true)",
                        spec.designation
                    )));
                };
                if !contact[0].is_finite() || !contact[1].is_finite() {
                    return Err(invalid(format!(
                        "terminal '{}' contact_mm must be finite",
                        spec.designation
                    )));
                }
                package_leads.push(PackageLead {
                    terminal: pkg_tid,
                    contact: PointNm::from_mm_f64_rounded(contact)?,
                });
            }
        }
        if params.keepouts.len() > MAX_FOOTPRINT_KEEPOUTS {
            return Err(invalid(format!(
                "a footprint has at most {MAX_FOOTPRINT_KEEPOUTS} keepouts (got {})",
                params.keepouts.len()
            )));
        }
        let mut footprint_keepouts = Vec::with_capacity(params.keepouts.len());
        for (idx, spec) in params.keepouts.iter().enumerate() {
            footprint_keepouts.push(build_custom_keepout(idx, spec)?);
        }

        // 3. Pad/slot count validation.
        let copper_or_slot_count =
            params.pads.len() + params.custom_pads.len() + params.slots.len();
        if copper_or_slot_count == 0 {
            return Err(invalid("at least one pad, custom_pad, or slot is required"));
        }
        let total_pads = copper_or_slot_count + params.holes.len();
        if total_pads > MAX_PADS {
            return Err(invalid(format!(
                "a footprint has at most {MAX_PADS} pads/slots/holes (got {total_pads})"
            )));
        }

        // Reserve deterministic planned IDs for the 5 linked drafts in one batch.
        let first_id = self.engine.project().next_definition_id;
        let last_id = first_id
            .checked_add(4)
            .ok_or_else(|| invalid("definition identity space exhausted"))?;
        let comp_id = DefinitionId(first_id);
        let sym_id = DefinitionId(first_id + 1);
        let pkg_id = DefinitionId(first_id + 2);
        let fp_id = DefinitionId(first_id + 3);
        let bind_id = DefinitionId(last_id);

        // Build PackageDefinition.
        let pkg_next_local = u32::try_from(package_terminals.len() + 1)
            .map_err(|_| invalid("package local identity overflow"))?;
        let envelope_nm = [
            Nm::from_mm_f64_rounded(params.envelope_mm[0])?,
            Nm::from_mm_f64_rounded(params.envelope_mm[1])?,
            Nm::from_mm_f64_rounded(params.envelope_mm[2])?,
        ];
        let max_envelope_nm = params
            .envelope_max_mm
            .map(|_| {
                Ok::<_, sparksmith_core::Error>([
                    Nm::from_mm_f64_rounded(max_envelope[0])?,
                    Nm::from_mm_f64_rounded(max_envelope[1])?,
                    Nm::from_mm_f64_rounded(max_envelope[2])?,
                ])
            })
            .transpose()?
            .filter(|&max_nm| max_nm != envelope_nm);
        let package = PackageDefinition {
            next_local: pkg_next_local,
            terminals: package_terminals,
            envelope_nm,
            max_envelope_nm,
            mid_mount_depth_nm,
            model: PackageModel::default(),
            placement: ModelPlacement::default(),
            leads: package_leads,
            ..PackageDefinition::default()
        };

        // 4. Build standard pads/slots/holes via pad_table::build, then append custom_pads.
        let base_footprint = FootprintDefinition {
            package: PackageRef::new(pkg_id, Revision::FIRST),
            next_local: 1,
            ..FootprintDefinition::default()
        };
        let mut footprint =
            if !params.pads.is_empty() || !params.slots.is_empty() || !params.holes.is_empty() {
                let built = pad_table::build(
                    &base_footprint,
                    &package,
                    &FootprintFromPads {
                        draft: fp_id,
                        pads: params.pads,
                        slots: params.slots,
                        holes: params.holes,
                        assign_by_number: false,
                        replace: true,
                    },
                    fp_id,
                    &self.engine.project().rules,
                )?;
                let mut fp = built.footprint;
                // Rebuild graphics once below after custom pads, max envelope, and pin-1 dot.
                fp.graphics.clear();
                fp.polarity = None;
                fp
            } else {
                base_footprint
            };

        for row in &params.custom_pads {
            let pad_id = PadId(footprint.next_local);
            footprint.next_local = footprint
                .next_local
                .checked_add(1)
                .ok_or_else(|| invalid("footprint local identities exhausted"))?;
            footprint
                .pads
                .push(build_custom_pad(pad_id, row, &package)?);
        }
        footprint.keepouts = footprint_keepouts;
        footprint.unlanded_terminals = declared_unlanded.clone();

        // 5. Terminal landing & pad assignment completeness check.
        let unlanded_set: BTreeSet<PackageTerminalId> = declared_unlanded.iter().copied().collect();
        for &tid in &declared_unlanded {
            if footprint.pads.iter().any(|p| p.terminal == Some(tid)) {
                let desig = package
                    .terminal(tid)
                    .map_or("?", |t| t.designation.as_str());
                return Err(invalid(format!(
                    "terminal '{desig}' is marked unlanded: true and cannot also be assigned a pad"
                )));
            }
        }
        let unassigned: Vec<String> = footprint
            .pads
            .iter()
            .filter(|p| {
                p.terminal.is_none()
                    && matches!(
                        p.kind,
                        PadKind::Smd | PadKind::PlatedThrough | PadKind::ExposedThermal
                    )
            })
            .map(|p| p.number.clone())
            .collect();
        let unlanded: Vec<String> = package
            .terminals
            .iter()
            .filter(|t| {
                !unlanded_set.contains(&t.id)
                    && !footprint.pads.iter().any(|p| p.terminal == Some(t.id))
            })
            .map(|t| t.designation.clone())
            .collect();
        if !unassigned.is_empty() || !unlanded.is_empty() {
            let mut parts = Vec::new();
            if !unlanded.is_empty() {
                parts.push(format!("unlanded terminals: [{}]", unlanded.join(", ")));
            }
            if !unassigned.is_empty() {
                parts.push(format!(
                    "unassigned non-mechanical pads: [{}]",
                    unassigned.join(", ")
                ));
            }
            return Err(invalid(format!(
                "pad/terminal binding incomplete ({})",
                parts.join("; ")
            )));
        }

        // 6. Mounting consistency check against electrical pads (NPTH holes allowed on SMT).
        let has_smd = footprint.pads.iter().any(|p| {
            p.terminal.is_some() && matches!(p.kind, PadKind::Smd | PadKind::ExposedThermal)
        });
        let has_pth = footprint
            .pads
            .iter()
            .any(|p| p.terminal.is_some() && p.kind == PadKind::PlatedThrough);
        match params.mounting {
            MountingStyle::ThroughHole => {
                if !has_pth {
                    return Err(invalid(
                        "mounting is through_hole, but no electrical plated through-hole pad or slot was provided",
                    ));
                }
                if has_smd {
                    return Err(invalid(
                        "mounting is through_hole, but electrical SMD pads were provided (use mixed if the package combines SMD and through-hole leads)",
                    ));
                }
            }
            MountingStyle::SurfaceMount => {
                if has_pth {
                    return Err(invalid(
                        "mounting is surface_mount, but electrical plated through-hole pads were provided (use through_hole or mixed, or use holes[] for unplated locating pegs)",
                    ));
                }
                if !has_smd {
                    return Err(invalid(
                        "mounting is surface_mount, but no electrical SMD pads were provided",
                    ));
                }
            }
            MountingStyle::Mixed => {
                if !(has_smd && has_pth) {
                    return Err(invalid(
                        "mounting is mixed, which requires both electrical SMD pads and electrical plated through-hole pads",
                    ));
                }
            }
        }

        // 7. Contact-to-land registration check (catches misnumbered / swapped / mirrored pads).
        for lead in &package.leads {
            let contact = lead.contact.to_mm_f64();
            let designation = package
                .terminal(lead.terminal)
                .map_or("?", |t| t.designation.as_str());
            let mut closest: Option<(f64, &str)> = None;
            for pad in footprint
                .pads
                .iter()
                .filter(|p| p.terminal == Some(lead.terminal) && p.kind != PadKind::NonPlatedHole)
            {
                let dist = distance_to_bounds(contact, pad.bounds());
                if closest.is_none_or(|(best, _)| dist < best) {
                    closest = Some((dist, pad.number.as_str()));
                }
            }
            match closest {
                None => {
                    return Err(invalid(format!(
                        "terminal '{designation}' has no assigned copper pad"
                    )));
                }
                Some((dist, pad_num)) if dist > MAX_CONTACT_OFFSET_MM + 1e-9 => {
                    return Err(invalid(format!(
                        "terminal '{designation}' contact [{:.3}, {:.3}] mm is {:.3} mm outside assigned pad '{pad_num}' (max {MAX_CONTACT_OFFSET_MM:.2} mm allowed; check pad numbering or mirroring)",
                        contact[0], contact[1], dist
                    )));
                }
                Some(_) => {}
            }
        }

        // Build final footprint graphics (assembly, silkscreen, courtyard enclosing max envelope + pads, pin-1 dot).
        let nominal_bounds = Bounds {
            min: [-params.envelope_mm[0] / 2.0, -params.envelope_mm[1] / 2.0],
            max: [params.envelope_mm[0] / 2.0, params.envelope_mm[1] / 2.0],
        };
        let max_envelope_bounds = Bounds {
            min: [-max_envelope[0] / 2.0, -max_envelope[1] / 2.0],
            max: [max_envelope[0] / 2.0, max_envelope[1] / 2.0],
        };
        let pin1_terminal = package
            .terminals
            .iter()
            .find(|t| t.designation == "1")
            .or_else(|| package.terminals.first())
            .map(|t| t.id);
        let graphic_ids = build_footprint_graphics(
            &mut footprint,
            nominal_bounds,
            max_envelope_bounds,
            params.courtyard_mm,
            pin1_terminal,
        )?;

        let pad_ids: Vec<PadId> = footprint.pads.iter().map(|p| p.id).collect();
        let mut lint_findings = footprint.lint_with(fp_id, &self.engine.project().rules);
        lint_findings.extend(package_fit::placement_findings(&package, &footprint, fp_id));
        let pad_report = PadTableReport {
            pads: pad_ids,
            graphics: graphic_ids,
            unassigned: Vec::new(),
            unlanded: Vec::new(),
            envelope_moved_to: None,
            findings: lint_findings,
        };

        // Build ComponentDefinition, SymbolDefinition, and BindingDefinition.
        // When `logical_terminals` is provided, validate a strict partition of
        // all physical package terminals onto logical electrical terminals so
        // permanent internal ties become first-class many-to-one bindings.
        let (comp_terminals, mappings): (Vec<Terminal>, Vec<TerminalMap>) = if params
            .logical_terminals
            .is_empty()
        {
            let n_terms = u32::try_from(package.terminals.len())
                .map_err(|_| invalid("terminal count overflow"))?;
            let terms: Vec<Terminal> = package
                .terminals
                .iter()
                .enumerate()
                .map(|(idx, pt)| {
                    let id_num = u32::try_from(idx + 1).unwrap_or(1);
                    let fn_num = n_terms.saturating_add(id_num);
                    Terminal {
                        id: TerminalId(id_num),
                        name: pt.designation.clone(),
                        class: TerminalClass::Electrical(TerminalFunctions::fixed(
                            FunctionId(fn_num),
                            Direction::Passive,
                        )),
                        note: None,
                    }
                })
                .collect();
            let maps: Vec<TerminalMap> = package
                .terminals
                .iter()
                .zip(terms.iter())
                .map(|(pt, t)| TerminalMap {
                    package_terminal: pt.id,
                    terminal: t.id,
                    pin_delay: None,
                })
                .collect();
            (terms, maps)
        } else {
            let n_logical = u32::try_from(params.logical_terminals.len())
                .map_err(|_| invalid("logical_terminals count overflow"))?;
            let mut seen_names = BTreeSet::new();
            let mut assigned_physical = BTreeMap::<PackageTerminalId, TerminalId>::new();
            let mut terms = Vec::with_capacity(params.logical_terminals.len());
            for (idx, group) in params.logical_terminals.iter().enumerate() {
                let gname = group.name.trim();
                if !is_printable_label(gname) {
                    return Err(invalid(format!(
                        "logical_terminals[{idx}].name must be 1..={MAX_LABEL} printable characters"
                    )));
                }
                if !seen_names.insert(gname.to_owned()) {
                    return Err(invalid(format!(
                        "duplicate logical_terminals name '{gname}'"
                    )));
                }
                if group.terminals.is_empty() {
                    return Err(invalid(format!(
                        "logical_terminals '{gname}' must list at least one physical terminal"
                    )));
                }
                let id_num = u32::try_from(idx + 1).unwrap_or(1);
                let fn_num = n_logical.saturating_add(id_num);
                let tid = TerminalId(id_num);
                for raw_desig in &group.terminals {
                    let desig = raw_desig.trim();
                    let Some(pt_id) = package
                        .terminals
                        .iter()
                        .find(|pt| pt.designation == desig)
                        .map(|pt| pt.id)
                    else {
                        return Err(invalid(format!(
                            "logical_terminals '{gname}' references unknown physical terminal '{desig}'"
                        )));
                    };
                    if assigned_physical.insert(pt_id, tid).is_some() {
                        return Err(invalid(format!(
                            "physical terminal '{desig}' appears in more than one logical_terminals entry"
                        )));
                    }
                }
                terms.push(Terminal {
                    id: tid,
                    name: gname.to_owned(),
                    class: TerminalClass::Electrical(TerminalFunctions::fixed(
                        FunctionId(fn_num),
                        Direction::Passive,
                    )),
                    note: None,
                });
            }
            let unmapped: Vec<&str> = package
                .terminals
                .iter()
                .filter(|pt| !assigned_physical.contains_key(&pt.id))
                .map(|pt| pt.designation.as_str())
                .collect();
            if !unmapped.is_empty() {
                return Err(invalid(format!(
                    "logical_terminals must cover every physical terminal; unmapped: {}",
                    unmapped.join(", ")
                )));
            }
            let mut maps = Vec::with_capacity(package.terminals.len());
            for pt in &package.terminals {
                let Some(&tid) = assigned_physical.get(&pt.id) else {
                    return Err(invalid(format!(
                        "physical terminal '{}' missing logical mapping",
                        pt.designation
                    )));
                };
                maps.push(TerminalMap {
                    package_terminal: pt.id,
                    terminal: tid,
                    pin_delay: None,
                });
            }
            (terms, maps)
        };
        let n_terms =
            u32::try_from(comp_terminals.len()).map_err(|_| invalid("terminal count overflow"))?;
        let terminal_ids: Vec<TerminalId> = comp_terminals.iter().map(|t| t.id).collect();
        let comp_next_local = n_terms
            .checked_mul(2)
            .and_then(|v| v.checked_add(1))
            .ok_or_else(|| invalid("component local identity overflow"))?;

        let component = ComponentDefinition {
            next_local: comp_next_local,
            designator_prefix: params.designator_prefix.clone(),
            terminals: comp_terminals,
            representations: vec![SymbolRef::new(sym_id, Revision::FIRST)],
            implementations: vec![BindingRef::new(bind_id, Revision::FIRST)],
            ..ComponentDefinition::default()
        };

        let symbol = symbol_blocks::block_symbol(comp_id, &terminal_ids)?;

        let binding = BindingDefinition {
            component: comp_id,
            package: PackageRef::new(pkg_id, Revision::FIRST),
            mappings,
            footprints: vec![FootprintRef::new(fp_id, Revision::FIRST)],
            ..BindingDefinition::default()
        };

        // Metadata (include package_code cleanly in package meta name and description).
        let base_name = params.name.trim();
        let provenance = bounded_note(params.provenance.trim());
        let base_description = bounded_note(params.description.trim());
        let (pkg_name, pkg_description) = match params.package_code.as_deref().map(str::trim) {
            Some(code) if !code.is_empty() => {
                let code_lower = code.to_ascii_lowercase();
                let name = if base_name.to_ascii_lowercase().contains(&code_lower) {
                    bounded_label(base_name, " package")
                } else {
                    bounded_label(&format!("{base_name} ({code})"), " package")
                };
                let desc = if base_description.is_empty() {
                    code.to_owned()
                } else if base_description.to_ascii_lowercase().contains(&code_lower) {
                    base_description.clone()
                } else {
                    bounded_note(&format!("{base_description} ({code})"))
                };
                (name, desc)
            }
            _ => (
                bounded_label(base_name, " package"),
                base_description.clone(),
            ),
        };

        let ops = vec![
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: base_name.to_owned(),
                    description: base_description.clone(),
                    provenance: provenance.clone(),
                },
                definition: Definition::Component(component),
            }),
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: bounded_label(base_name, " symbol"),
                    description: base_description.clone(),
                    provenance: provenance.clone(),
                },
                definition: Definition::Symbol(symbol),
            }),
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: pkg_name,
                    description: pkg_description,
                    provenance: provenance.clone(),
                },
                definition: Definition::Package(package),
            }),
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: bounded_label(base_name, " footprint"),
                    description: base_description.clone(),
                    provenance: provenance.clone(),
                },
                definition: Definition::Footprint(footprint),
            }),
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: bounded_label(base_name, " binding"),
                    description: base_description,
                    provenance,
                },
                definition: Definition::Binding(binding),
            }),
        ];

        // 8. Stage-verify all 5 linked drafts on a fork first (guarantees zero blocking
        // publish findings on BOTH dry_run: true and dry_run: false before touching self.engine).
        let expected_ids = [comp_id, sym_id, pkg_id, fp_id, bind_id];
        let mut fork = self.engine.fork();
        let outcomes = fork.apply_all_hosted(params.expected_revision, ops.clone(), hosted())?;
        let created_ids: Vec<DefinitionId> = outcomes
            .iter()
            .filter_map(|o| match o {
                Outcome::DraftCreated { id } => Some(*id),
                _ => None,
            })
            .collect();
        if created_ids.as_slice() != expected_ids {
            return Err(invalid(format!(
                "allocated draft IDs {created_ids:?} did not match planned IDs {expected_ids:?}"
            )));
        }
        if let QueryResult::Drafts(reports) = fork.query(Query::CheckDrafts { detail: true })? {
            let mut blocking = Vec::new();
            for report in reports
                .iter()
                .filter(|r| expected_ids.contains(&r.revision.id))
            {
                for finding in report
                    .findings
                    .iter()
                    .filter(|f| f.blocks_stage(Stage::Publish))
                {
                    blocking.push(format!("{}: {}", finding.code, finding.message));
                }
                if !report.publishable && blocking.is_empty() {
                    blocking.push(format!(
                        "{} {} is not publishable",
                        sparksmith_core::library::names::noun(report.kind),
                        report.revision.id
                    ));
                }
            }
            if !blocking.is_empty() {
                return Err(invalid(format!(
                    "draft publish check failed: {}",
                    blocking.join("; ")
                )));
            }
        }

        let root = DefinitionRef {
            kind: DefinitionKind::Component,
            id: comp_id,
            revision: Revision::FIRST,
        };
        let revisions = vec![
            root,
            DefinitionRef {
                kind: DefinitionKind::Symbol,
                id: sym_id,
                revision: Revision::FIRST,
            },
            DefinitionRef {
                kind: DefinitionKind::Package,
                id: pkg_id,
                revision: Revision::FIRST,
            },
            DefinitionRef {
                kind: DefinitionKind::Footprint,
                id: fp_id,
                revision: Revision::FIRST,
            },
            DefinitionRef {
                kind: DefinitionKind::Binding,
                id: bind_id,
                revision: Revision::FIRST,
            },
        ];
        let outcome = CustomPackageOutcome {
            report: CustomPackageReport { root, revisions },
        };

        if params.dry_run {
            return Ok(json!({
                "dry_run": true,
                "revision": self.engine.revision(),
                "can_undo": self.engine.can_undo(),
                "can_redo": self.engine.can_redo(),
                "outcome": outcome,
                "pad_report": pad_report,
            }));
        }

        // Apply all 5 linked drafts atomically as ONE undoable Engine operation.
        self.engine
            .apply_all_hosted(params.expected_revision, ops, hosted())?;
        let mut reply = self.document_reply();
        reply["outcome"] = serde_json::to_value(outcome)?;
        reply["pad_report"] = serde_json::to_value(pad_report)?;
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Request;
    use sparksmith_core::Engine;
    use sparksmith_core::library::pad_table::RowShape;
    use sparksmith_core::library::{MaskRule, PasteRule};
    use sparksmith_core::units::Degrees;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn pt(x: f64, y: f64) -> PointNm {
        PointNm::from_mm_f64_rounded([x, y]).unwrap_or(PointNm::ORIGIN)
    }

    fn nm_mm(v: f64) -> Nm {
        Nm::from_mm_f64_rounded(v).unwrap_or(Nm::ZERO)
    }

    fn smd_pad(number: &str, x: f64, y: f64, w: f64, h: f64, terminal: Option<&str>) -> PadRow {
        PadRow {
            number: number.into(),
            at: pt(x, y),
            size: pt(w, h),
            shape: RowShape::Rect,
            rotation_deg: Degrees::default(),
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

    fn pth_pad(
        number: &str,
        x: f64,
        y: f64,
        pad_d: f64,
        drill_d: f64,
        terminal: Option<&str>,
    ) -> PadRow {
        PadRow {
            number: number.into(),
            at: pt(x, y),
            size: pt(pad_d, pad_d),
            shape: RowShape::Circle,
            rotation_deg: Degrees::default(),
            side: PadSide::Top,
            drill: Some(nm_mm(drill_d)),
            terminal: terminal.map(str::to_owned),
            mechanical: false,
            mask: None,
            mask_expansion_mm: None,
            mask_windows: None,
            paste: None,
            paste_windows: None,
        }
    }

    fn bme280_params(rev: u64, dry_run: bool) -> CreateCustomPackageParams {
        // Bosch BME280 LGA-8: 2.50 x 2.50 x 0.93 mm (max 1.00 mm height).
        // 8 terminals clockwise top-view: right col top-down 1,2,3,4; left col bottom-up 5,6,7,8 (top-down 8,7,6,5).
        // Contacts at x = +/- 0.975 mm, y = +0.975, +0.325, -0.325, -0.975 mm (0.65 mm pitch).
        // PCB lands 0.50 x 0.35 mm at x = +/- 1.025 mm (0.05 mm outward shift per side).
        let ys = [0.975, 0.325, -0.325, -0.975];
        let mut terminals = Vec::new();
        let mut pads = Vec::new();
        for (idx, &y) in ys.iter().enumerate() {
            let num = (idx + 1).to_string();
            terminals.push(CustomTerminalSpec {
                designation: num.clone(),
                contact_mm: Some([0.975, y]),
                unlanded: false,
            });
            pads.push(smd_pad(&num, 1.025, y, 0.50, 0.35, Some(&num)));
        }
        // Left column: 5 at bottom (-0.975), 6 at -0.325, 7 at +0.325, 8 at top (+0.975).
        for (idx, &y) in ys.iter().rev().enumerate() {
            let num = (idx + 5).to_string();
            terminals.push(CustomTerminalSpec {
                designation: num.clone(),
                contact_mm: Some([-0.975, y]),
                unlanded: false,
            });
            pads.push(smd_pad(&num, -1.025, y, 0.50, 0.35, Some(&num)));
        }
        CreateCustomPackageParams {
            name: "Bosch BME280 LGA-8".into(),
            designator_prefix: "U".into(),
            description: "Vented metal-lid MEMS environmental sensor".into(),
            provenance: "Bosch BME280 datasheet rev 1.23 pp. 42-43".into(),
            package_code: Some("LGA-8".into()),
            mounting: MountingStyle::SurfaceMount,
            envelope_mm: [2.50, 2.50, 0.93],
            envelope_max_mm: Some([2.50, 2.50, 1.00]),
            mid_mount_depth_mm: None,
            terminals,
            logical_terminals: Vec::new(),
            pads,
            custom_pads: Vec::new(),
            slots: Vec::new(),
            holes: Vec::new(),
            keepouts: Vec::new(),
            courtyard_mm: None,
            dry_run,
            expected_revision: rev,
        }
    }

    fn rev_id(
        reply: &Value,
        index: usize,
    ) -> std::result::Result<DefinitionId, Box<dyn std::error::Error>> {
        let id = reply["outcome"]["report"]["revisions"][index]["id"]
            .as_u64()
            .ok_or("missing revision id")?;
        Ok(DefinitionId(id))
    }

    fn must_refuse(
        res: Result<Value>,
        needle: &str,
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        match res {
            Ok(v) => Err(format!("expected refusal containing '{needle}', got ok: {v}").into()),
            Err(err) => {
                let text = err.to_string();
                if !text.contains(needle) {
                    return Err(format!("expected '{needle}' in error: {text}").into());
                }
                Ok(())
            }
        }
    }

    fn verify_all_five_drafts_pass_check_and_publish(
        session: &mut Session,
        reply: &Value,
    ) -> TestResult {
        let root = &reply["outcome"]["report"]["root"];
        assert_eq!(root["kind"], "component", "{reply}");
        assert_eq!(root["revision"], 1, "{reply}");
        let revisions = reply["outcome"]["report"]["revisions"]
            .as_array()
            .ok_or("revisions")?;
        assert_eq!(revisions.len(), 5, "{reply}");
        let kinds: Vec<&str> = revisions
            .iter()
            .filter_map(|r| r["kind"].as_str())
            .collect();
        assert_eq!(
            kinds,
            vec!["component", "symbol", "package", "footprint", "binding"]
        );

        let mut draft_ids = Vec::with_capacity(revisions.len());
        for r in revisions {
            let id = DefinitionId(r["id"].as_u64().ok_or("revision id")?);
            assert!(
                session.engine().drafts().get(id).is_some(),
                "expected draft {id} in session drafts"
            );
            draft_ids.push(id);
        }

        // Verify component.check_drafts reports all 5 drafts publishable with 0 blocking findings.
        let check = session.execute(Request::Query(Query::CheckDrafts { detail: true }))?;
        let reports = check["result"].as_array().ok_or("check_drafts result")?;
        assert_eq!(reports.len(), 5, "{check}");
        for report in reports {
            assert_eq!(
                report["publishable"], true,
                "draft must be publishable: {report}"
            );
        }

        // Verify library.publish succeeds on all 5 drafts in a forked engine (leaving drafts intact for undo checks).
        let mut fork = session.engine().fork();
        fork.apply_hosted(
            fork.revision(),
            Operation::Library(LibraryCommand::Publish {
                drafts: draft_ids,
                close: true,
            }),
            hosted(),
        )?;
        Ok(())
    }

    #[test]
    fn bme280_lga8_dry_run_create_check_and_single_undo() -> TestResult {
        let mut session = Session::fixture(Engine::default());
        let rev0 = session.engine().revision();

        // Dry run validates and reports planned revisions without mutating the document.
        let dry = session.execute(Request::CreateCustomPackage(Box::new(bme280_params(
            rev0, true,
        ))))?;
        assert_eq!(dry["dry_run"], true, "{dry}");
        assert_eq!(dry["revision"], rev0, "{dry}");
        assert!(session.engine().drafts().items.is_empty());
        assert_eq!(
            dry["outcome"]["report"]["revisions"]
                .as_array()
                .ok_or("revisions")?
                .len(),
            5
        );
        assert_eq!(dry["pad_report"]["unlanded"], json!([]));
        assert_eq!(dry["pad_report"]["unassigned"], json!([]));

        // Real creation commits all 5 linked drafts atomically in one undo step.
        let made = session.execute(Request::CreateCustomPackage(Box::new(bme280_params(
            rev0, false,
        ))))?;
        assert_eq!(session.engine().revision(), rev0 + 1);
        assert!(session.engine().can_undo());
        verify_all_five_drafts_pass_check_and_publish(&mut session, &made)?;

        // Check package leads keep exact 0.975 mm contact separately from 1.025 mm pad centres.
        let pkg_id = rev_id(&made, 2)?;
        let fp_id = rev_id(&made, 3)?;
        let pkg_draft = session
            .engine()
            .drafts()
            .get(pkg_id)
            .ok_or("package draft")?;
        let Definition::Package(pkg) = &pkg_draft.definition else {
            return Err("expected package draft".into());
        };
        assert_eq!(pkg.leads.len(), 8);
        assert!((pkg.leads[0].contact.to_mm_f64()[0] - 0.975).abs() < 1e-6);
        let fp_draft = session
            .engine()
            .drafts()
            .get(fp_id)
            .ok_or("footprint draft")?;
        let Definition::Footprint(fp) = &fp_draft.definition else {
            return Err("expected footprint draft".into());
        };
        assert!((fp.pads[0].position()[0] - 1.025).abs() < 1e-6);
        assert!(fp.polarity.is_some(), "pin-1 polarity dot must be authored");

        // Single undo removes all 5 drafts cleanly.
        session.execute(Request::Undo(crate::session::RevisionParams {
            expected_revision: session.engine().revision(),
        }))?;
        assert!(session.engine().drafts().items.is_empty());
        Ok(())
    }

    #[test]
    fn ws2812b_2020_v7_castellated_led_passes_with_max_envelope_courtyard() -> TestResult {
        let mut session = Session::fixture(Engine::default());
        let rev = session.engine().revision();
        // Worldsemi WS2812B-2020-V7: 2.20 x 2.00 x 0.84 mm (max 2.35 x 2.15 x 0.99 mm).
        // 4 terminals, contact pitch 1.00 mm (y = +/-0.50), PCB lands 0.70 x 0.70 mm at (+/-0.915, +/-0.550).
        let params = CreateCustomPackageParams {
            name: "Worldsemi WS2812B-2020-V7".into(),
            designator_prefix: "D".into(),
            description: "Castellated 2020 addressable RGB LED".into(),
            provenance: "Worldsemi WS2812B-2020 V7 datasheet p. 2".into(),
            package_code: Some("LED-2020-4".into()),
            mounting: MountingStyle::SurfaceMount,
            envelope_mm: [2.20, 2.00, 0.84],
            envelope_max_mm: Some([2.35, 2.15, 0.99]),
            mid_mount_depth_mm: None,
            terminals: vec![
                CustomTerminalSpec {
                    designation: "1".into(),
                    contact_mm: Some([0.915, -0.500]),
                    unlanded: false,
                },
                CustomTerminalSpec {
                    designation: "2".into(),
                    contact_mm: Some([0.915, 0.500]),
                    unlanded: false,
                },
                CustomTerminalSpec {
                    designation: "3".into(),
                    contact_mm: Some([-0.915, 0.500]),
                    unlanded: false,
                },
                CustomTerminalSpec {
                    designation: "4".into(),
                    contact_mm: Some([-0.915, -0.500]),
                    unlanded: false,
                },
            ],
            logical_terminals: Vec::new(),
            pads: vec![
                smd_pad("1", 0.915, -0.550, 0.70, 0.70, Some("1")),
                smd_pad("2", 0.915, 0.550, 0.70, 0.70, Some("2")),
                smd_pad("3", -0.915, 0.550, 0.70, 0.70, Some("3")),
                smd_pad("4", -0.915, -0.550, 0.70, 0.70, Some("4")),
            ],
            custom_pads: Vec::new(),
            slots: Vec::new(),
            holes: Vec::new(),
            keepouts: Vec::new(),
            courtyard_mm: None,
            dry_run: false,
            expected_revision: rev,
        };
        let made = session.execute(Request::CreateCustomPackage(Box::new(params)))?;
        verify_all_five_drafts_pass_check_and_publish(&mut session, &made)?;

        // PackageDefinition persists both nominal envelope_nm and worst-case max_envelope_nm.
        let pkg_id = rev_id(&made, 2)?;
        let pkg_draft = session
            .engine()
            .drafts()
            .get(pkg_id)
            .ok_or("package draft")?;
        let Definition::Package(pkg) = &pkg_draft.definition else {
            return Err("expected package draft".into());
        };
        assert_eq!(pkg.envelope(), [2.20, 2.00, 0.84]);
        assert_eq!(pkg.clearance_envelope(), [2.35, 2.15, 0.99]);
        assert!(pkg.max_envelope_nm.is_some());

        // Courtyard must enclose envelope_max_mm (2.35 x 2.15) and pad extents (2.53 x 1.80) + margin.
        let fp_id = rev_id(&made, 3)?;
        let fp_draft = session
            .engine()
            .drafts()
            .get(fp_id)
            .ok_or("footprint draft")?;
        let Definition::Footprint(fp) = &fp_draft.definition else {
            return Err("expected footprint draft".into());
        };
        let cy = fp
            .graphics
            .iter()
            .find(|g| g.layer == DrawingLayer::Courtyard)
            .ok_or("missing courtyard")?;
        let Item::Shape { shape, .. } = &cy.item else {
            return Err("courtyard not a shape".into());
        };
        let bounds = shape.to_mm().bounds(0.0);
        assert!(
            bounds.size()[0] >= 2.53 + 0.49,
            "courtyard X too narrow: {bounds:?}"
        );
        assert!(
            bounds.size()[1] >= 2.15 + 0.49,
            "courtyard Y must enclose envelope_max_mm Y: {bounds:?}"
        );
        Ok(())
    }

    #[test]
    fn omron_b3f_1000_through_hole_switch_passes() -> TestResult {
        let mut session = Session::fixture(Engine::default());
        let rev = session.engine().revision();
        // Omron B3F-1000: 6.0 x 6.0 x 4.3 mm, through_hole, 4 plated drills Ø1.0 mm at (+/-3.25, +/-2.25) mm.
        let params = CreateCustomPackageParams {
            name: "Omron B3F-1000".into(),
            designator_prefix: "SW".into(),
            description: "6x6 mm through-hole tactile switch".into(),
            provenance: "Omron B3F datasheet p. 4".into(),
            package_code: Some("THT-SW-6x6".into()),
            mounting: MountingStyle::ThroughHole,
            envelope_mm: [6.0, 6.0, 4.3],
            envelope_max_mm: None,
            mid_mount_depth_mm: None,
            terminals: vec![
                CustomTerminalSpec {
                    designation: "1".into(),
                    contact_mm: Some([-3.25, 2.25]),
                    unlanded: false,
                },
                CustomTerminalSpec {
                    designation: "2".into(),
                    contact_mm: Some([3.25, 2.25]),
                    unlanded: false,
                },
                CustomTerminalSpec {
                    designation: "3".into(),
                    contact_mm: Some([-3.25, -2.25]),
                    unlanded: false,
                },
                CustomTerminalSpec {
                    designation: "4".into(),
                    contact_mm: Some([3.25, -2.25]),
                    unlanded: false,
                },
            ],
            logical_terminals: vec![
                LogicalTerminalSpec {
                    name: "A".into(),
                    terminals: vec!["1".into(), "2".into()],
                },
                LogicalTerminalSpec {
                    name: "B".into(),
                    terminals: vec!["3".into(), "4".into()],
                },
            ],
            pads: vec![
                pth_pad("1", -3.25, 2.25, 1.80, 1.00, Some("1")),
                pth_pad("2", 3.25, 2.25, 1.80, 1.00, Some("2")),
                pth_pad("3", -3.25, -2.25, 1.80, 1.00, Some("3")),
                pth_pad("4", 3.25, -2.25, 1.80, 1.00, Some("4")),
            ],
            custom_pads: Vec::new(),
            slots: Vec::new(),
            holes: Vec::new(),
            keepouts: Vec::new(),
            courtyard_mm: None,
            dry_run: false,
            expected_revision: rev,
        };
        let made = session.execute(Request::CreateCustomPackage(Box::new(params)))?;
        verify_all_five_drafts_pass_check_and_publish(&mut session, &made)?;

        // Verify 4 physical package terminals -> 2 logical component terminals / symbol pins / 4-to-2 binding.
        let comp_id = rev_id(&made, 0)?;
        let sym_id = rev_id(&made, 1)?;
        let pkg_id = rev_id(&made, 2)?;
        let bind_id = rev_id(&made, 4)?;
        let Definition::Component(comp) = &session
            .engine()
            .drafts()
            .get(comp_id)
            .ok_or("comp")?
            .definition
        else {
            return Err("expected component".into());
        };
        let Definition::Symbol(sym) = &session
            .engine()
            .drafts()
            .get(sym_id)
            .ok_or("sym")?
            .definition
        else {
            return Err("expected symbol".into());
        };
        let Definition::Package(pkg) = &session
            .engine()
            .drafts()
            .get(pkg_id)
            .ok_or("pkg")?
            .definition
        else {
            return Err("expected package".into());
        };
        let Definition::Binding(bind) = &session
            .engine()
            .drafts()
            .get(bind_id)
            .ok_or("bind")?
            .definition
        else {
            return Err("expected binding".into());
        };
        assert_eq!(pkg.terminals.len(), 4);
        assert_eq!(comp.terminals.len(), 2);
        assert_eq!(comp.terminals[0].name, "A");
        assert_eq!(comp.terminals[1].name, "B");
        assert_eq!(sym.units[0].pins.len(), 2);
        assert_eq!(bind.mappings.len(), 4);
        assert_eq!(bind.mappings[0].terminal, comp.terminals[0].id);
        assert_eq!(bind.mappings[1].terminal, comp.terminals[0].id);
        assert_eq!(bind.mappings[2].terminal, comp.terminals[1].id);
        assert_eq!(bind.mappings[3].terminal, comp.terminals[1].id);
        Ok(())
    }

    #[test]
    fn ti_lm2596s_ktt0005b_stepped_custom_thermal_flange_and_paste_windows_pass() -> TestResult {
        let mut session = Session::fixture(Engine::default());
        let rev = session.engine().revision();
        // TI KTT0005B (DDPAK / TO-263-5): 5 rectangular leads + 1 stepped closed-polygon
        // exposed thermal flange with explicit solder-paste stencil windows.
        let lead_ys = [-3.40, -1.70, 0.0, 1.70, 3.40];
        let mut terminals: Vec<CustomTerminalSpec> = lead_ys
            .iter()
            .enumerate()
            .map(|(i, &y)| CustomTerminalSpec {
                designation: (i + 1).to_string(),
                contact_mm: Some([-6.60, y]),
                unlanded: false,
            })
            .collect();
        terminals.push(CustomTerminalSpec {
            designation: "TAB".into(),
            contact_mm: Some([2.20, 0.0]),
            unlanded: false,
        });
        let pads: Vec<PadRow> = lead_ys
            .iter()
            .enumerate()
            .map(|(i, &y)| {
                let n = (i + 1).to_string();
                smd_pad(&n, -6.60, y, 2.40, 1.10, Some(&n))
            })
            .collect();

        // Stepped notched DDPAK flange outline in pad-local mm (8 vertices).
        let stepped_flange = CustomPadRow {
            number: "TAB".into(),
            at: [2.20, 0.0],
            outline: vec![
                [-4.20, -4.40],
                [2.00, -4.40],
                [2.00, -5.40],
                [4.60, -5.40],
                [4.60, 5.40],
                [2.00, 5.40],
                [2.00, 4.40],
                [-4.20, 4.40],
            ],
            side: PadSide::Top,
            terminal: Some("TAB".into()),
            mechanical: false,
            exposed_thermal: true,
            paste: None,
            paste_windows: Some(vec![
                PasteWindowSpec {
                    at: [-1.50, -2.00],
                    size: [3.20, 3.00],
                },
                PasteWindowSpec {
                    at: [-1.50, 2.00],
                    size: [3.20, 3.00],
                },
                PasteWindowSpec {
                    at: [2.50, -2.20],
                    size: [2.80, 3.40],
                },
                PasteWindowSpec {
                    at: [2.50, 2.20],
                    size: [2.80, 3.40],
                },
            ]),
            mask: None,
            mask_expansion_mm: None,
            mask_windows: None,
        };

        let params = CreateCustomPackageParams {
            name: "TI LM2596S-5.0/NOPB KTT0005B".into(),
            designator_prefix: "U".into(),
            description: "DDPAK/TO-263-5 buck regulator with stepped thermal flange".into(),
            provenance: "TI LM2596 datasheet KTT0005B drawing p. 45".into(),
            package_code: Some("KTT0005B".into()),
            mounting: MountingStyle::SurfaceMount,
            envelope_mm: [10.16, 9.20, 4.57],
            envelope_max_mm: Some([10.54, 9.65, 4.70]),
            mid_mount_depth_mm: None,
            terminals,
            logical_terminals: vec![
                LogicalTerminalSpec {
                    name: "VIN".into(),
                    terminals: vec!["1".into()],
                },
                LogicalTerminalSpec {
                    name: "OUT".into(),
                    terminals: vec!["2".into()],
                },
                LogicalTerminalSpec {
                    name: "GND".into(),
                    terminals: vec!["3".into(), "TAB".into()],
                },
                LogicalTerminalSpec {
                    name: "FB".into(),
                    terminals: vec!["4".into()],
                },
                LogicalTerminalSpec {
                    name: "ON_OFF".into(),
                    terminals: vec!["5".into()],
                },
            ],
            pads,
            custom_pads: vec![stepped_flange],
            slots: Vec::new(),
            holes: Vec::new(),
            keepouts: Vec::new(),
            courtyard_mm: None,
            dry_run: false,
            expected_revision: rev,
        };
        let made = session.execute(Request::CreateCustomPackage(Box::new(params)))?;
        verify_all_five_drafts_pass_check_and_publish(&mut session, &made)?;

        let comp_id = rev_id(&made, 0)?;
        let bind_id = rev_id(&made, 4)?;
        let Definition::Component(comp) = &session
            .engine()
            .drafts()
            .get(comp_id)
            .ok_or("comp")?
            .definition
        else {
            return Err("expected component".into());
        };
        let Definition::Binding(bind) = &session
            .engine()
            .drafts()
            .get(bind_id)
            .ok_or("bind")?
            .definition
        else {
            return Err("expected binding".into());
        };
        assert_eq!(comp.terminals.len(), 5);
        assert_eq!(bind.mappings.len(), 6);
        let gnd_id = comp
            .terminals
            .iter()
            .find(|t| t.name == "GND")
            .ok_or("missing GND logical terminal")?
            .id;
        assert_eq!(
            bind.mappings
                .iter()
                .filter(|m| m.terminal == gnd_id)
                .count(),
            2,
            "pin 3 and TAB must both map to GND"
        );

        let fp_id = rev_id(&made, 3)?;
        let fp_draft = session
            .engine()
            .drafts()
            .get(fp_id)
            .ok_or("footprint draft")?;
        let Definition::Footprint(fp) = &fp_draft.definition else {
            return Err("expected footprint draft".into());
        };
        assert_eq!(fp.pads.len(), 6);
        let tab = fp
            .pads
            .iter()
            .find(|p| p.number == "TAB")
            .ok_or("missing TAB pad")?;
        assert_eq!(tab.kind, PadKind::ExposedThermal);
        assert!(matches!(tab.shape, PadShape::Custom { .. }));
        assert!(matches!(&tab.paste, PasteRule::Windows(w) if w.len() == 4));
        Ok(())
    }

    #[test]
    fn smt_with_npth_locating_holes_passes() -> TestResult {
        let mut session = Session::fixture(Engine::default());
        let mut params = bme280_params(session.engine().revision(), false);
        params.holes.push(HoleRow {
            number: "MH1".into(),
            at: pt(0.0, 0.0),
            diameter: nm_mm(0.50),
        });
        let made = session.execute(Request::CreateCustomPackage(Box::new(params)))?;
        verify_all_five_drafts_pass_check_and_publish(&mut session, &made)?;
        Ok(())
    }

    #[test]
    fn negative_validation_cases_refuse_cleanly_without_writing_drafts() -> TestResult {
        let mut session = Session::fixture(Engine::default());
        let rev = session.engine().revision();

        // 1. Unlanded terminal.
        let mut unlanded = bme280_params(rev, false);
        unlanded.pads.pop();
        must_refuse(
            session.execute(Request::CreateCustomPackage(Box::new(unlanded))),
            "unlanded",
        )?;
        assert!(session.engine().drafts().items.is_empty());

        // 2. Unassigned non-mechanical pad.
        let mut unassigned = bme280_params(rev, false);
        unassigned.pads[0].terminal = None;
        must_refuse(
            session.execute(Request::CreateCustomPackage(Box::new(unassigned))),
            "unassigned",
        )?;
        assert!(session.engine().drafts().items.is_empty());

        // 3. surface_mount with electrical PTH drill.
        let mut smt_with_pth = bme280_params(rev, false);
        smt_with_pth.pads[0] = pth_pad("1", 1.025, 0.975, 0.50, 0.25, Some("1"));
        must_refuse(
            session.execute(Request::CreateCustomPackage(Box::new(smt_with_pth))),
            "surface_mount",
        )?;
        assert!(session.engine().drafts().items.is_empty());

        // 4. through_hole with only SMD pads.
        let mut tht_with_smd = bme280_params(rev, false);
        tht_with_smd.mounting = MountingStyle::ThroughHole;
        must_refuse(
            session.execute(Request::CreateCustomPackage(Box::new(tht_with_smd))),
            "through_hole",
        )?;
        assert!(session.engine().drafts().items.is_empty());

        // 5. Contact 5.0 mm away from its assigned pad (misnumbered / mirrored!).
        let mut misnumbered = bme280_params(rev, false);
        misnumbered.terminals[0].contact_mm = Some([-4.0, 0.975]);
        must_refuse(
            session.execute(Request::CreateCustomPackage(Box::new(misnumbered))),
            "outside assigned pad",
        )?;
        assert!(session.engine().drafts().items.is_empty());

        // 6. Self-intersecting custom pad polygon.
        let mut bowtie = bme280_params(rev, false);
        bowtie.terminals.push(CustomTerminalSpec {
            designation: "EP".into(),
            contact_mm: Some([0.0, 0.0]),
            unlanded: false,
        });
        bowtie.custom_pads.push(CustomPadRow {
            number: "EP".into(),
            at: [0.0, 0.0],
            outline: vec![[-0.4, -0.4], [0.4, 0.4], [0.4, -0.4], [-0.4, 0.4]],
            side: PadSide::Top,
            terminal: Some("EP".into()),
            mechanical: false,
            exposed_thermal: true,
            paste: None,
            paste_windows: None,
            mask: None,
            mask_expansion_mm: None,
            mask_windows: None,
        });
        must_refuse(
            session.execute(Request::CreateCustomPackage(Box::new(bowtie))),
            "self-intersect",
        )?;
        assert!(session.engine().drafts().items.is_empty());

        // 7. Explicit courtyard smaller than pads/envelope.
        let mut small_cy = bme280_params(rev, false);
        small_cy.courtyard_mm = Some([1.0, 1.0]);
        must_refuse(
            session.execute(Request::CreateCustomPackage(Box::new(small_cy))),
            "courtyard_mm",
        )?;
        assert!(session.engine().drafts().items.is_empty());

        // 8. Stale expected_revision refused even on dry_run: true.
        let stale = bme280_params(rev + 99, true);
        let err = session
            .execute(Request::CreateCustomPackage(Box::new(stale)))
            .err()
            .ok_or("expected stale_revision error")?;
        assert_eq!(err.diagnostic().code, "stale_revision");

        // 9. logical_terminals negative controls: duplicate name, unknown terminal,
        //    duplicate physical assignment, and unmapped physical terminal all refuse cleanly.
        let mut dup_name = bme280_params(rev, false);
        dup_name.logical_terminals = vec![
            LogicalTerminalSpec {
                name: "A".into(),
                terminals: vec!["1".into(), "2".into(), "3".into(), "4".into()],
            },
            LogicalTerminalSpec {
                name: "A".into(),
                terminals: vec!["5".into(), "6".into(), "7".into(), "8".into()],
            },
        ];
        must_refuse(
            session.execute(Request::CreateCustomPackage(Box::new(dup_name))),
            "duplicate logical_terminals name",
        )?;
        assert!(session.engine().drafts().items.is_empty());

        let mut unknown_term = bme280_params(rev, false);
        unknown_term.logical_terminals = vec![LogicalTerminalSpec {
            name: "ALL".into(),
            terminals: vec!["1".into(), "99".into()],
        }];
        must_refuse(
            session.execute(Request::CreateCustomPackage(Box::new(unknown_term))),
            "unknown physical terminal",
        )?;
        assert!(session.engine().drafts().items.is_empty());

        let mut dup_phys = bme280_params(rev, false);
        dup_phys.logical_terminals = vec![
            LogicalTerminalSpec {
                name: "A".into(),
                terminals: vec!["1".into(), "2".into(), "3".into(), "4".into()],
            },
            LogicalTerminalSpec {
                name: "B".into(),
                terminals: vec!["4".into(), "5".into(), "6".into(), "7".into(), "8".into()],
            },
        ];
        must_refuse(
            session.execute(Request::CreateCustomPackage(Box::new(dup_phys))),
            "more than one logical_terminals entry",
        )?;
        assert!(session.engine().drafts().items.is_empty());

        let mut unmapped_phys = bme280_params(rev, false);
        unmapped_phys.logical_terminals = vec![LogicalTerminalSpec {
            name: "PARTIAL".into(),
            terminals: vec!["1".into(), "2".into(), "3".into()],
        }];
        must_refuse(
            session.execute(Request::CreateCustomPackage(Box::new(unmapped_phys))),
            "unmapped",
        )?;
        assert!(session.engine().drafts().items.is_empty());
        Ok(())
    }

    #[test]
    fn front_door_rehearse_and_respond_both_work_for_custom_package() -> TestResult {
        use crate::gate::Caller;
        let mut session = Session::fixture(Engine::default());
        let rev = session.engine().revision();
        let params = bme280_params(rev, false);
        let req = json!({
            "command": "library.create_custom_package",
            "params": params,
        });

        // Front-door dry_run via Session::rehearse validates without changing the project.
        let rehearsed = session.rehearse(Caller::Operator, req.clone());
        assert_eq!(rehearsed["ok"], true, "{rehearsed}");
        assert_eq!(rehearsed["result"]["dry_run"], true, "{rehearsed}");
        assert_eq!(rehearsed["result"]["revision"], rev, "{rehearsed}");
        assert!(session.engine().drafts().items.is_empty());

        // Front-door real call via Session::respond commits all 5 drafts.
        let applied = session.respond(Caller::Operator, req);
        assert_eq!(applied["ok"], true, "{applied}");
        assert_eq!(applied["result"]["revision"], rev + 1, "{applied}");
        assert_eq!(
            applied["result"]["outcome"]["report"]["root"]["kind"],
            "component"
        );
        assert_eq!(session.engine().drafts().items.len(), 5);
        Ok(())
    }

    /// C2 (`1168` DRV8833PWPR SMD pad, `0417` BME680 dimensioned opening, `1239` SHT30 shared mask window):
    /// Per-pad `mask`, `mask_expansion_mm`, and `mask_windows` work on both `custom_pads` and `pads`,
    /// while degenerate negative expansion, empty `mask_windows`, and conflicting mask settings are refused.
    #[test]
    fn c2_custom_package_per_pad_mask_smd_dimensioned_and_windows() -> TestResult {
        use crate::gate::Caller;
        let mut session = Session::fixture(Engine::default());
        let rev = session.engine().revision();

        // 1. DRV8833PWPR-style SMD exposed pad (-0.05 mm negative expansion) + BME680 dimensioned
        //    opening (+0.10 mm -> 0.60 mm around 0.40 mm land) + SHT30 shared mask_windows.
        let req = json!({
            "command": "library.create_custom_package",
            "params": {
                "name": "C2 Mask Test Package",
                "designator_prefix": "U",
                "description": "SMD negative mask, dimensioned NSMD, and shared mask window test",
                "provenance": "DRV8833PWPR p. 27 / BME680 / SHT30",
                "mounting": "surface_mount",
                "envelope_mm": [5.0, 4.4, 1.0],
                "terminals": [
                    {"designation": "1", "contact_mm": [-2.0, -1.5]},
                    {"designation": "2", "contact_mm": [-2.0, 0.0]},
                    {"designation": "3", "contact_mm": [-2.0, 1.5]},
                    {"designation": "17", "contact_mm": [0.0, 0.0]}
                ],
                "pads": [
                    {
                        "number": "1",
                        "at": [-2.0, -1.5],
                        "size": [0.40, 0.40],
                        "terminal": "1",
                        "mask_expansion_mm": 0.10
                    },
                    {
                        "number": "2",
                        "at": [-2.0, 0.0],
                        "size": [0.40, 0.40],
                        "terminal": "2",
                        "mask_windows": [{"at": [0.0, 0.75], "size": [0.60, 2.10]}]
                    },
                    {
                        "number": "3",
                        "at": [-2.0, 1.5],
                        "size": [0.40, 0.40],
                        "terminal": "3",
                        "mask": "tented"
                    }
                ],
                "custom_pads": [
                    {
                        "number": "17",
                        "at": [0.0, 0.0],
                        "outline": [[-1.28, -1.205], [1.28, -1.205], [1.28, 1.205], [-1.28, 1.205]],
                        "terminal": "17",
                        "exposed_thermal": true,
                        "mask": "smd",
                        "mask_expansion_mm": -0.05
                    }
                ],
                "dry_run": false,
                "expected_revision": rev
            }
        });
        let applied = session.respond(Caller::Operator, req);
        assert_eq!(applied["ok"], true, "{applied}");
        let result = &applied["result"];
        verify_all_five_drafts_pass_check_and_publish(&mut session, result)?;

        let fp_id = rev_id(result, 3)?;
        let fp_draft = session
            .engine()
            .drafts()
            .get(fp_id)
            .ok_or("footprint draft")?;
        let Definition::Footprint(fp) = &fp_draft.definition else {
            return Err("expected footprint draft".into());
        };
        let p1 = fp.pads.iter().find(|p| p.number == "1").ok_or("pad 1")?;
        assert_eq!(p1.mask, MaskRule::Expansion(nm_mm(0.10)));
        let p2 = fp.pads.iter().find(|p| p.number == "2").ok_or("pad 2")?;
        assert!(matches!(&p2.mask, MaskRule::Windows(w) if w.len() == 1));
        let p3 = fp.pads.iter().find(|p| p.number == "3").ok_or("pad 3")?;
        assert_eq!(p3.mask, MaskRule::Tented);
        let p17 = fp.pads.iter().find(|p| p.number == "17").ok_or("pad 17")?;
        assert_eq!(p17.mask, MaskRule::Expansion(nm_mm(-0.05)));

        // Also test custom_pad with explicit mask_windows (DRV8833PWPR 3.4 x 5.0 copper, 2.46 x 2.31 window).
        let rev2 = session.engine().revision();
        let req_win = json!({
            "command": "library.create_custom_package",
            "params": {
                "name": "DRV8833PWPR Mask Window",
                "designator_prefix": "U",
                "provenance": "TI DRV8833PWPR p. 27",
                "mounting": "surface_mount",
                "envelope_mm": [5.0, 4.4, 1.0],
                "terminals": [{"designation": "17", "contact_mm": [0.0, 0.0]}],
                "custom_pads": [{
                    "number": "17",
                    "at": [0.0, 0.0],
                    "outline": [[-1.70, -2.50], [1.70, -2.50], [1.70, 2.50], [-1.70, 2.50]],
                    "terminal": "17",
                    "exposed_thermal": true,
                    "mask": "smd",
                    "mask_windows": [{"at": [0.0, 0.0], "size": [2.46, 2.31]}]
                }],
                "dry_run": true,
                "expected_revision": rev2
            }
        });
        let r_win = session.respond(Caller::Operator, req_win);
        assert_eq!(r_win["ok"], true, "{r_win}");

        // Negative control 1: degenerate negative expansion shrinking opening to <= 0 is refused.
        let bad_neg = json!({
            "command": "library.create_custom_package",
            "params": {
                "name": "Bad SMD",
                "designator_prefix": "U",
                "provenance": "test",
                "mounting": "surface_mount",
                "envelope_mm": [2.0, 2.0, 1.0],
                "terminals": [{"designation": "1", "contact_mm": [0.0, 0.0]}],
                "pads": [{"number": "1", "at": [0.0, 0.0], "size": [0.40, 0.40], "terminal": "1", "mask_expansion_mm": -0.25}],
                "dry_run": true,
                "expected_revision": rev2
            }
        });
        let r_bad_neg = session.respond(Caller::Operator, bad_neg);
        assert_eq!(
            r_bad_neg["ok"], false,
            "degenerate negative mask expansion must be refused: {r_bad_neg}"
        );

        // Negative control 2: empty mask_windows is refused.
        let bad_empty = json!({
            "command": "library.create_custom_package",
            "params": {
                "name": "Bad Empty Windows",
                "designator_prefix": "U",
                "provenance": "test",
                "mounting": "surface_mount",
                "envelope_mm": [2.0, 2.0, 1.0],
                "terminals": [{"designation": "1", "contact_mm": [0.0, 0.0]}],
                "custom_pads": [{
                    "number": "1",
                    "at": [0.0, 0.0],
                    "outline": [[-0.5, -0.5], [0.5, -0.5], [0.5, 0.5], [-0.5, 0.5]],
                    "terminal": "1",
                    "mask_windows": []
                }],
                "dry_run": true,
                "expected_revision": rev2
            }
        });
        let r_bad_empty = session.respond(Caller::Operator, bad_empty);
        assert_eq!(
            r_bad_empty["ok"], false,
            "empty mask_windows must be refused: {r_bad_empty}"
        );

        // Negative control 3: conflicting mask="tented" + mask_expansion_mm is refused.
        let bad_conflict = json!({
            "command": "library.create_custom_package",
            "params": {
                "name": "Bad Conflict",
                "designator_prefix": "U",
                "provenance": "test",
                "mounting": "surface_mount",
                "envelope_mm": [2.0, 2.0, 1.0],
                "terminals": [{"designation": "1", "contact_mm": [0.0, 0.0]}],
                "pads": [{"number": "1", "at": [0.0, 0.0], "size": [0.5, 0.5], "terminal": "1", "mask": "tented", "mask_expansion_mm": 0.05}],
                "dry_run": true,
                "expected_revision": rev2
            }
        });
        let r_bad_conflict = session.respond(Caller::Operator, bad_conflict);
        assert_eq!(
            r_bad_conflict["ok"], false,
            "tented + mask_expansion_mm conflict must be refused: {r_bad_conflict}"
        );
        Ok(())
    }

    /// C3 (`0371` LM1117DT-3.3/NOPB, `0449` LM78M05CDTX/NOPB, `2690` LM2940CT):
    /// Explicitly declared `unlanded: true` terminal passes creation, draft check,
    /// and publish (including when tied via `logical_terminals` to a landed tab),
    /// while an ordinary terminal without a pad still fails with `unlanded terminals`.
    #[test]
    fn c3_custom_package_unlanded_numbered_terminal_to252_and_negative_control() -> TestResult {
        use crate::gate::Caller;
        let mut session = Session::fixture(Engine::default());
        let rev = session.engine().revision();

        // Positive reproducer: TI TO-252 (NDP0003B) with cropped lead 2 (`unlanded: true`)
        // tied to tab terminal 4 via `logical_terminals`.
        let to252 = json!({
            "command": "library.create_custom_package",
            "params": {
                "name": "TI TO-252-3 NDP0003B",
                "designator_prefix": "U",
                "provenance": "LM1117DT-3.3/NOPB pp. 41-42",
                "package_code": "TO-252-3",
                "mounting": "surface_mount",
                "envelope_mm": [6.60, 10.00, 2.30],
                "terminals": [
                    {"designation": "1", "contact_mm": [-2.285, -4.50]},
                    {"designation": "2", "contact_mm": [0.0, -3.50], "unlanded": true},
                    {"designation": "3", "contact_mm": [2.285, -4.50]},
                    {"designation": "4", "contact_mm": [0.0, 2.20]}
                ],
                "logical_terminals": [
                    {"name": "INPUT", "terminals": ["1"]},
                    {"name": "VOUT", "terminals": ["2", "4"]},
                    {"name": "GND", "terminals": ["3"]}
                ],
                "pads": [
                    {"number": "1", "at": [-2.285, -4.50], "size": [1.60, 2.50], "terminal": "1"},
                    {"number": "3", "at": [2.285, -4.50], "size": [1.60, 2.50], "terminal": "3"}
                ],
                "custom_pads": [
                    {
                        "number": "4",
                        "at": [0.0, 2.20],
                        "outline": [[-3.35, -3.10], [3.35, -3.10], [3.35, 3.10], [-3.35, 3.10]],
                        "terminal": "4",
                        "exposed_thermal": true
                    }
                ],
                "dry_run": false,
                "expected_revision": rev
            }
        });
        let applied = session.respond(Caller::Operator, to252);
        assert_eq!(applied["ok"], true, "{applied}");
        verify_all_five_drafts_pass_check_and_publish(&mut session, &applied["result"])?;

        let fp_id = rev_id(&applied["result"], 3)?;
        let fp_draft = session
            .engine()
            .drafts()
            .get(fp_id)
            .ok_or("footprint draft")?;
        let Definition::Footprint(fp) = &fp_draft.definition else {
            return Err("expected footprint draft".into());
        };
        assert_eq!(fp.unlanded_terminals, vec![PackageTerminalId(2)]);

        // Strict negative control 1: ordinary terminal (`unlanded` omitted/false) with no pad MUST still fail.
        let rev2 = session.engine().revision();
        let ordinary_missing = json!({
            "command": "library.create_custom_package",
            "params": {
                "name": "Missing Land Control",
                "designator_prefix": "U",
                "provenance": "negative control",
                "mounting": "surface_mount",
                "envelope_mm": [6.60, 10.00, 2.30],
                "terminals": [
                    {"designation": "1", "contact_mm": [-2.285, -4.50]},
                    {"designation": "2", "contact_mm": [0.0, -3.50]},
                    {"designation": "3", "contact_mm": [2.285, -4.50]},
                    {"designation": "4", "contact_mm": [0.0, 2.20]}
                ],
                "logical_terminals": [
                    {"name": "INPUT", "terminals": ["1"]},
                    {"name": "VOUT", "terminals": ["2", "4"]},
                    {"name": "GND", "terminals": ["3"]}
                ],
                "pads": [
                    {"number": "1", "at": [-2.285, -4.50], "size": [1.60, 2.50], "terminal": "1"},
                    {"number": "3", "at": [2.285, -4.50], "size": [1.60, 2.50], "terminal": "3"},
                    {"number": "4", "at": [0.0, 2.20], "size": [6.70, 6.20], "terminal": "4"}
                ],
                "dry_run": true,
                "expected_revision": rev2
            }
        });
        let r_missing = session.respond(Caller::Operator, ordinary_missing);
        assert_eq!(r_missing["ok"], false, "{r_missing}");
        assert!(
            r_missing.to_string().contains("unlanded terminals: [2]"),
            "ordinary missing pad must still report unlanded terminals: [2], got {r_missing}"
        );

        // Strict negative control 2: terminal marked `unlanded: true` that ALSO has a pad is refused.
        let both_unlanded_and_padded = json!({
            "command": "library.create_custom_package",
            "params": {
                "name": "Conflicting Unlanded",
                "designator_prefix": "U",
                "provenance": "negative control",
                "mounting": "surface_mount",
                "envelope_mm": [3.0, 3.0, 1.0],
                "terminals": [
                    {"designation": "1", "contact_mm": [-1.0, 0.0]},
                    {"designation": "2", "contact_mm": [1.0, 0.0], "unlanded": true}
                ],
                "pads": [
                    {"number": "1", "at": [-1.0, 0.0], "size": [0.6, 0.6], "terminal": "1"},
                    {"number": "2", "at": [1.0, 0.0], "size": [0.6, 0.6], "terminal": "2"}
                ],
                "dry_run": true,
                "expected_revision": rev2
            }
        });
        let r_conflict = session.respond(Caller::Operator, both_unlanded_and_padded);
        assert_eq!(
            r_conflict["ok"], false,
            "unlanded terminal with an assigned pad must be refused: {r_conflict}"
        );
        Ok(())
    }

    /// E1 (`0387` ESP32-S3-WROOM-1-N8, `0790` MDBT50Q-1MV2):
    /// Custom packages accept `keepouts` (rect or closed polygon, scope, forbid_pads),
    /// persist them in `FootprintDefinition::keepouts`, and refuse degenerate/empty outlines.
    #[test]
    fn e1_custom_package_antenna_keepouts_and_degenerate_refusal() -> TestResult {
        use crate::gate::Caller;
        use sparksmith_core::library::KeepoutScope;

        let mut session = Session::fixture(Engine::default());
        let rev = session.engine().revision();

        let esp_module = json!({
            "command": "library.create_custom_package",
            "params": {
                "name": "ESP32-S3-WROOM-1-N8",
                "designator_prefix": "U",
                "provenance": "Espressif ESP32-S3-WROOM-1 datasheet pp. 10, 45",
                "package_code": "MODULE-18x25.5",
                "mounting": "surface_mount",
                "envelope_mm": [18.0, 25.5, 3.1],
                "terminals": [
                    {"designation": "1", "contact_mm": [-8.5, -8.0]},
                    {"designation": "2", "contact_mm": [8.5, -8.0]}
                ],
                "pads": [
                    {"number": "1", "at": [-8.5, -8.0], "size": [1.5, 0.9], "terminal": "1"},
                    {"number": "2", "at": [8.5, -8.0], "size": [1.5, 0.9], "terminal": "2"}
                ],
                "keepouts": [
                    {
                        "name": "antenna",
                        "rect": [[-9.0, 6.75], [9.0, 12.75]],
                        "scope": "all_copper",
                        "forbid_pads": true
                    },
                    {
                        "name": "rf_clearance",
                        "outline": [[-4.0, 4.0], [4.0, 4.0], [4.0, 6.5], [-4.0, 6.5]],
                        "scope": "component_side",
                        "forbid_pads": false
                    }
                ],
                "dry_run": false,
                "expected_revision": rev
            }
        });
        let applied = session.respond(Caller::Operator, esp_module);
        assert_eq!(applied["ok"], true, "{applied}");
        verify_all_five_drafts_pass_check_and_publish(&mut session, &applied["result"])?;

        let fp_id = rev_id(&applied["result"], 3)?;
        let fp_draft = session
            .engine()
            .drafts()
            .get(fp_id)
            .ok_or("footprint draft")?;
        let Definition::Footprint(fp) = &fp_draft.definition else {
            return Err("expected footprint draft".into());
        };
        assert_eq!(fp.keepouts.len(), 2);
        assert_eq!(fp.keepouts[0].name, "antenna");
        assert_eq!(fp.keepouts[0].scope, KeepoutScope::AllCopper);
        assert!(fp.keepouts[0].forbid_pads);
        assert!(fp.keepouts[0].outline.closed());
        assert_eq!(fp.keepouts[1].name, "rf_clearance");
        assert_eq!(fp.keepouts[1].scope, KeepoutScope::ComponentSide);
        assert!(!fp.keepouts[1].forbid_pads);

        // Negative control: degenerate/empty keepout polygon is refused cleanly.
        let rev2 = session.engine().revision();
        let bad_keepout = json!({
            "command": "library.create_custom_package",
            "params": {
                "name": "Bad Keepout Module",
                "designator_prefix": "U",
                "provenance": "negative control",
                "mounting": "surface_mount",
                "envelope_mm": [10.0, 10.0, 2.0],
                "terminals": [{"designation": "1", "contact_mm": [0.0, 0.0]}],
                "pads": [{"number": "1", "at": [0.0, 0.0], "size": [1.0, 1.0], "terminal": "1"}],
                "keepouts": [
                    {"name": "degenerate", "outline": [[0.0, 0.0], [1.0, 0.0]]}
                ],
                "dry_run": true,
                "expected_revision": rev2
            }
        });
        let r_bad = session.respond(Caller::Operator, bad_keepout);
        assert_eq!(
            r_bad["ok"], false,
            "degenerate keepout polygon must be refused: {r_bad}"
        );
        Ok(())
    }

    #[test]
    fn g1b_explicit_no_paste_and_empty_paste_windows_refusal_on_pads_and_custom_pads() -> TestResult
    {
        use crate::gate::Caller;

        let mut session = Session::fixture(Engine::default());
        let rev = session.engine().revision();

        // Positive: paste: "none" produces PasteRule::None on both pads and custom_pads,
        // and omitting both paste and paste_windows produces PasteRule::Inherit.
        let good = json!({
            "command": "library.create_custom_package",
            "params": {
                "name": "No-Paste Test Pkg",
                "designator_prefix": "U",
                "provenance": "g1b test",
                "mounting": "surface_mount",
                "envelope_mm": [4.0, 4.0, 1.0],
                "terminals": [
                    {"designation": "1", "contact_mm": [-1.5, 0.0]},
                    {"designation": "2", "contact_mm": [1.5, 0.0]},
                    {"designation": "3", "contact_mm": [0.0, 1.5]},
                    {"designation": "4", "contact_mm": [0.0, -1.5]}
                ],
                "pads": [
                    {"number": "1", "at": [-1.5, 0.0], "size": [0.6, 0.8], "terminal": "1", "paste": "none"},
                    {"number": "2", "at": [1.5, 0.0], "size": [0.6, 0.8], "terminal": "2"}
                ],
                "custom_pads": [
                    {
                        "number": "3",
                        "at": [0.0, 1.5],
                        "outline": [[-0.4, -0.3], [0.4, -0.3], [0.4, 0.3], [-0.4, 0.3]],
                        "terminal": "3",
                        "paste": "none"
                    },
                    {
                        "number": "4",
                        "at": [0.0, -1.5],
                        "outline": [[-0.4, -0.3], [0.4, -0.3], [0.4, 0.3], [-0.4, 0.3]],
                        "terminal": "4"
                    }
                ],
                "dry_run": false,
                "expected_revision": rev
            }
        });
        let applied = session.respond(Caller::Operator, good);
        assert_eq!(applied["ok"], true, "{applied}");
        let fp_id = rev_id(&applied["result"], 3)?;
        let fp_draft = session
            .engine()
            .drafts()
            .get(fp_id)
            .ok_or("footprint draft")?;
        let Definition::Footprint(fp) = &fp_draft.definition else {
            return Err("expected footprint draft".into());
        };
        let paste_of = |num: &str| {
            fp.pads
                .iter()
                .find(|p| p.number == num)
                .map(|p| p.paste.clone())
        };
        assert_eq!(paste_of("1"), Some(PasteRule::None));
        assert_eq!(paste_of("2"), Some(PasteRule::Inherit));
        assert_eq!(paste_of("3"), Some(PasteRule::None));
        assert_eq!(paste_of("4"), Some(PasteRule::Inherit));

        // Negative: paste_windows: [] is refused on BOTH pads and custom_pads (never silently Inherit).
        let rev2 = session.engine().revision();
        let empty_pad_pw = json!({
            "command": "library.create_custom_package",
            "params": {
                "name": "Empty Pad Paste Windows",
                "designator_prefix": "U",
                "provenance": "g1b negative",
                "mounting": "surface_mount",
                "envelope_mm": [4.0, 4.0, 1.0],
                "terminals": [{"designation": "1", "contact_mm": [0.0, 0.0]}],
                "pads": [{"number": "1", "at": [0.0, 0.0], "size": [0.8, 0.8], "terminal": "1", "paste_windows": []}],
                "dry_run": true,
                "expected_revision": rev2
            }
        });
        let r_pad = session.respond(Caller::Operator, empty_pad_pw);
        assert_eq!(
            r_pad["ok"], false,
            "pads[].paste_windows: [] must be refused: {r_pad}"
        );

        let empty_custom_pw = json!({
            "command": "library.create_custom_package",
            "params": {
                "name": "Empty Custom Pad Paste Windows",
                "designator_prefix": "U",
                "provenance": "g1b negative",
                "mounting": "surface_mount",
                "envelope_mm": [4.0, 4.0, 1.0],
                "terminals": [{"designation": "1", "contact_mm": [0.0, 0.0]}],
                "custom_pads": [{
                    "number": "1",
                    "at": [0.0, 0.0],
                    "outline": [[-0.4, -0.4], [0.4, -0.4], [0.4, 0.4], [-0.4, 0.4]],
                    "terminal": "1",
                    "paste_windows": []
                }],
                "dry_run": true,
                "expected_revision": rev2
            }
        });
        let r_custom = session.respond(Caller::Operator, empty_custom_pw);
        assert_eq!(
            r_custom["ok"], false,
            "custom_pads[].paste_windows: [] must be refused (never silently PasteRule::Inherit): {r_custom}"
        );
        Ok(())
    }

    #[test]
    fn g6a_and_g6b_rect_slot_and_mid_mount_depth_roundtrip_and_cross_check() -> TestResult {
        use crate::gate::Caller;
        use sparksmith_core::library::HoleShape;

        let mut session = Session::fixture(Engine::default());
        let rev = session.engine().revision();

        // G6a: Bourns PEC11R style rectangular plated opening (1.8 x 2.6 mm) in custom package.
        let pec11r = json!({
            "command": "library.create_custom_package",
            "params": {
                "name": "Bourns PEC11R",
                "designator_prefix": "SW",
                "provenance": "Bourns PEC11R datasheet p. 2",
                "mounting": "through_hole",
                "envelope_mm": [12.5, 13.2, 6.5],
                "terminals": [
                    {"designation": "A", "contact_mm": [-2.5, -7.0]},
                    {"designation": "C", "contact_mm": [0.0, -7.0]},
                    {"designation": "B", "contact_mm": [2.5, -7.0]}
                ],
                "pads": [
                    {"number": "A", "at": [-2.5, -7.0], "size": [1.8, 1.8], "shape": "circle", "drill": 1.0, "terminal": "A"},
                    {"number": "C", "at": [0.0, -7.0], "size": [1.8, 1.8], "shape": "circle", "drill": 1.0, "terminal": "C"},
                    {"number": "B", "at": [2.5, -7.0], "size": [1.8, 1.8], "shape": "circle", "drill": 1.0, "terminal": "B"}
                ],
                "slots": [
                    {"number": "MP1", "at": [-5.6, 0.0], "slot": [1.8, 2.6], "land": [2.4, 3.2], "shape": "rect", "plated": true, "mechanical": true},
                    {"number": "MP2", "at": [5.6, 0.0], "slot": [1.8, 2.6], "land": [2.4, 3.2], "shape": "rect", "plated": true, "mechanical": true}
                ],
                "dry_run": false,
                "expected_revision": rev
            }
        });
        let applied = session.respond(Caller::Operator, pec11r);
        assert_eq!(applied["ok"], true, "{applied}");
        verify_all_five_drafts_pass_check_and_publish(&mut session, &applied["result"])?;
        let fp_id = rev_id(&applied["result"], 3)?;
        let fp_draft = session
            .engine()
            .drafts()
            .get(fp_id)
            .ok_or("missing footprint draft")?;
        let Definition::Footprint(fp) = &fp_draft.definition else {
            return Err("expected footprint".into());
        };
        let mp1 = fp.pads.iter().find(|p| p.number == "MP1").ok_or("MP1")?;
        assert!(matches!(mp1.shape, PadShape::Rect { .. }));
        assert!(matches!(
            mp1.hole.as_ref().map(|h| h.shape),
            Some(HoleShape::Rect { .. })
        ));

        // G6b: Mid-mount USB-C package with mid_mount_depth_mm: 0.8 + matching 3D body passes,
        // while mismatched mid_mount_depth between package and part file is refused!
        let rev2 = session.engine().revision();
        let usbc = json!({
            "command": "library.create_custom_package",
            "params": {
                "name": "Mid-Mount USB-C",
                "designator_prefix": "J",
                "provenance": "USB-C mid-mount datasheet p. 3",
                "mounting": "surface_mount",
                "envelope_mm": [9.0, 7.5, 3.2],
                "mid_mount_depth_mm": 0.8,
                "terminals": [
                    {"designation": "1", "contact_mm": [0.0, 3.75]}
                ],
                "pads": [
                    {"number": "1", "at": [0.0, 3.75], "size": [0.4, 0.8], "terminal": "1"}
                ],
                "dry_run": false,
                "expected_revision": rev2
            }
        });
        let usbc_applied = session.respond(Caller::Operator, usbc);
        assert_eq!(usbc_applied["ok"], true, "{usbc_applied}");
        let pkg_id = rev_id(&usbc_applied["result"], 2)?;
        let pkg_draft = session
            .engine()
            .drafts()
            .get(pkg_id)
            .ok_or("missing package draft")?;
        let Definition::Package(pkg) = &pkg_draft.definition else {
            return Err("expected package".into());
        };
        assert!((pkg.mid_mount_depth_mm() - 0.8).abs() < 1e-6);

        // Matching mid_mount_depth_mm = 0.8 in author_part_file succeeds.
        let body_ok = session.respond(
            Caller::Operator,
            json!({
                "command": "library.author_part_file",
                "params": {
                    "package": pkg_id,
                    "name": "Mid-Mount USB-C",
                    "dry_run": true,
                    "spec": {
                        "title": "Mid-Mount USB-C",
                        "mid_mount_depth_mm": 0.8,
                        "operations": [
                            {"op": "box", "name": "shell", "body_name": "shell", "corner": [-4.5, -3.75, -0.8], "length": 9.0, "width": 7.5, "height": 3.2, "material": "nickel-silver"},
                            {"op": "box", "name": "lead1", "body_name": "lead1", "corner": [-0.2, 3.35, 0.0], "length": 0.4, "width": 0.8, "height": 0.15, "material": "gold"}
                        ]
                    }
                }
            }),
        );
        assert_eq!(body_ok["ok"], true, "{body_ok}");
        assert_eq!(body_ok["result"]["ok"], true, "{body_ok}");

        // Mismatched mid_mount_depth_mm = 1.2 vs package 0.8 is refused!
        let body_mismatch = session.respond(
            Caller::Operator,
            json!({
                "command": "library.author_part_file",
                "params": {
                    "package": pkg_id,
                    "name": "Mid-Mount USB-C",
                    "dry_run": true,
                    "spec": {
                        "title": "Mid-Mount USB-C",
                        "mid_mount_depth_mm": 1.2,
                        "operations": [
                            {"op": "box", "name": "shell", "body_name": "shell", "corner": [-4.5, -3.75, -1.2], "length": 9.0, "width": 7.5, "height": 3.2, "material": "nickel-silver"},
                            {"op": "box", "name": "lead1", "body_name": "lead1", "corner": [-0.2, 3.35, 0.0], "length": 0.4, "width": 0.8, "height": 0.15, "material": "gold"}
                        ]
                    }
                }
            }),
        );
        assert_eq!(
            body_mismatch["ok"], false,
            "mismatched mid_mount_depth between package and part file must be refused: {body_mismatch}"
        );
        Ok(())
    }
}
