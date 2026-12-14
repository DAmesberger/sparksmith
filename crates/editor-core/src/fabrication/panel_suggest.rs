//! AI-callable Smart Panel Optimizer (`fab.panel_suggest`).
//!
//! Reads placed 3D component bodies ([`crate::layout::bodies::bodies`] and
//! package model/envelope bounds), [`crate::layout::board_edge::BoardEdges::overhang`],
//! board keepouts, copper-to-edge clearance, and fabricator panel limits
//! (`RuleProfile::panel`) to propose a manufacturable [`PanelSpec`]:
//!
//! - Automatically forbids V-scores along any board edge with overhanging
//!   connectors, shrouds, curved geometry, or insufficient copper clearance.
//! - Selects mouse-bite breakaway tabs, hybrid depanelization, or 180°
//!   alternating row/column flip when single-sided overhangs are present.
//! - Optimizes grid dimensions for panel area utilization within fabricator
//!   bounds, places rigid conveyor rails with 4 tooling holes and 3 asymmetric
//!   SMT fiducials, and self-verifies the proposal against every
//!   `fabcheck::panel` rule.
use super::panel::{self, ResolvedPanel, UnitOverhang};
use crate::diagnostics::{Error, Result};
use crate::geometry::Bounds;
use crate::model::panel::{
    DepanelMethod, MouseBiteSpec, PanelEdge, PanelFiducial, PanelLayout, PanelRationale, PanelSpec,
    PanelToolingHole, PerimeterRails,
};
use crate::model::{BoardShape, Layer, Project};
use crate::units::{Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Default maximum panel dimension when the fab profile states none (250 mm).
const DEFAULT_MAX_PANEL_NM: i64 = 250_000_000;
/// Default conveyor rail width when the fab profile states none (5 mm).
const DEFAULT_RAIL_WIDTH_NM: i64 = 5_000_000;
/// Default minimum copper-to-V-score clearance (0.40 mm).
const DEFAULT_VSCORE_CLEARANCE_NM: i64 = 400_000;
/// Default routing bit diameter for tab-routed channels (2.0 mm).
const DEFAULT_ROUTER_BIT_NM: i64 = 2_000_000;
/// Standard panel tooling hole diameter (3.0 mm NPTH).
const TOOLING_DIA_NM: i64 = 3_000_000;
/// Standard global SMT fiducial pad diameter (1.0 mm) and mask opening (2.0 mm).
const FIDUCIAL_PAD_NM: i64 = 1_000_000;
const FIDUCIAL_MASK_NM: i64 = 2_000_000;

/// Optional depanelization preference supplied to `fab.panel_suggest`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DepanelPreference {
    #[default]
    Auto,
    VScore,
    MouseBite,
    Hybrid,
}

/// Parameters for `fab.panel_suggest`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PanelSuggestRequest {
    /// Target column count (auto-optimized when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u32>,
    /// Target row count (auto-optimized when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u32>,
    /// Override maximum panel width in nm (defaults to profile limit or 250 mm).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_panel_x_nm: Option<Nm>,
    /// Override maximum panel height in nm (defaults to profile limit or 250 mm).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_panel_y_nm: Option<Nm>,
    /// Override conveyor rail width in nm (defaults to profile min rail or 5 mm).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rail_width_nm: Option<Nm>,
    /// Optional depanel preference (`auto` lets the optimizer choose safely).
    #[serde(default)]
    pub prefer_method: DepanelPreference,
    /// Optional fab profile to read panel limits from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<crate::rules::ProfileChoice>,
}

/// Per-edge hazard analysis returned with [`PanelSuggestion`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EdgeHazard {
    pub edge: PanelEdge,
    pub max_overhang_nm: Nm,
    pub overhanging_parts: Vec<String>,
    pub vscore_forbidden: bool,
    pub reason: String,
}

/// Result of `fab.panel_suggest`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PanelSuggestion {
    /// Recommended manufacturable panel specification ready for `fab.panel_set`.
    pub spec: PanelSpec,
    /// Resulting panel width in nm.
    pub panel_width_nm: Nm,
    /// Resulting panel height in nm.
    pub panel_height_nm: Nm,
    /// Number of unit boards per panel.
    pub unit_count: usize,
    /// Area utilization in parts per million (`0..=1_000_000`).
    pub utilization_ppm: u32,
    /// Edge-by-edge overhang and V-score hazard report.
    pub edge_hazards: Vec<EdgeHazard>,
    /// Panel rule findings (empty when the suggestion passes every check).
    pub check_findings: Vec<String>,
}

/// Suggest an optimal, manufacturable panel for `project`.
pub fn suggest(project: &Project, request: &PanelSuggestRequest) -> Result<PanelSuggestion> {
    super::representable(project)?;
    let unit_bounds = project.board().bounds();
    let unit_w_nm = Nm::from_mm_f64_rounded(unit_bounds.size()[0])?.get();
    let unit_h_nm = Nm::from_mm_f64_rounded(unit_bounds.size()[1])?.get();
    if unit_w_nm <= 0 || unit_h_nm <= 0 {
        return Err(Error::Invalid(
            "fabrication.panel: board outline has zero size".into(),
        ));
    }

    let limits = project
        .rules
        .profile
        .as_ref()
        .and_then(|p| p.panel.as_ref());
    let max_x_nm = request
        .max_panel_x_nm
        .map(Nm::get)
        .or_else(|| limits.map(|l| l.max_panel_x_nm.get()))
        .unwrap_or(DEFAULT_MAX_PANEL_NM);
    let max_y_nm = request
        .max_panel_y_nm
        .map(Nm::get)
        .or_else(|| limits.map(|l| l.max_panel_y_nm.get()))
        .unwrap_or(DEFAULT_MAX_PANEL_NM);
    let min_rail_nm = limits
        .map(|l| l.min_rail_width_nm.get())
        .unwrap_or(DEFAULT_RAIL_WIDTH_NM)
        .max(DEFAULT_RAIL_WIDTH_NM);
    let rail_nm = request
        .rail_width_nm
        .map(Nm::get)
        .unwrap_or(min_rail_nm)
        .max(min_rail_nm);
    let vscore_clear_nm = limits
        .map(|l| l.vscore_copper_clearance_nm.get())
        .unwrap_or(DEFAULT_VSCORE_CLEARANCE_NM);
    let router_bit_nm = limits
        .map(|l| l.router_bit_dia_nm.get())
        .unwrap_or(DEFAULT_ROUTER_BIT_NM);

    let overhangs = panel::unit_overhangs(project);
    let edge_hazards = analyze_edges(project, unit_bounds, &overhangs, vscore_clear_nm)?;
    let forbidden_edges: BTreeSet<PanelEdge> = edge_hazards
        .iter()
        .filter(|h| h.vscore_forbidden)
        .map(|h| h.edge)
        .collect();

    let north_ov = edge_overhang_nm(&edge_hazards, PanelEdge::North);
    let south_ov = edge_overhang_nm(&edge_hazards, PanelEdge::South);
    let east_ov = edge_overhang_nm(&edge_hazards, PanelEdge::East);
    let west_ov = edge_overhang_nm(&edge_hazards, PanelEdge::West);

    let forbid_h =
        forbidden_edges.contains(&PanelEdge::North) || forbidden_edges.contains(&PanelEdge::South);
    let forbid_v =
        forbidden_edges.contains(&PanelEdge::East) || forbidden_edges.contains(&PanelEdge::West);
    // A style the caller chose is made as chosen or refused with the edge
    // that rules it out; never swapped for another style silently.
    preference_allowed(request.prefer_method, &edge_hazards, forbid_h, forbid_v)?;

    // Determine candidate grid sizes `(cols, rows)`.
    let candidates_dims = candidate_grid_dims(
        request.cols,
        request.rows,
        unit_w_nm,
        unit_h_nm,
        rail_nm,
        router_bit_nm,
        max_x_nm,
        max_y_nm,
    );

    let mut best: Option<(i64, PanelSpec, ResolvedPanel, Vec<String>)> = None;

    for (cols, rows) in candidates_dims {
        let strategies = candidate_strategies(
            cols,
            rows,
            forbid_h,
            forbid_v,
            north_ov,
            south_ov,
            east_ov,
            west_ov,
            request.prefer_method,
        );
        for strat in strategies {
            let Ok(spec) = build_candidate_spec(
                unit_w_nm,
                unit_h_nm,
                cols,
                rows,
                rail_nm,
                router_bit_nm,
                north_ov,
                south_ov,
                east_ov,
                west_ov,
                &edge_hazards,
                strat,
            ) else {
                continue;
            };
            let Ok(resolved) = ResolvedPanel::resolve(project, &spec) else {
                continue;
            };
            let report = panel::check_resolved(project, &spec, &resolved);
            let pw = (resolved.panel_bounds.width() * 1e6).round() as i64;
            let ph = (resolved.panel_bounds.height() * 1e6).round() as i64;
            if pw > max_x_nm + 1000 || ph > max_y_nm + 1000 {
                // Only reject oversize if caller did not explicitly fix cols & rows.
                if request.cols.is_none() && request.rows.is_none() {
                    continue;
                }
            }
            let util = i64::from(resolved.utilization_ppm());
            let passed_bonus = if report.passed() { 10_000_000i64 } else { 0 };
            let count_bonus = (resolved.slots.len() as i64) * 50_000;
            let score =
                passed_bonus + util + count_bonus - (report.findings.len() as i64) * 1_000_000;
            let findings: Vec<String> = report.findings.iter().map(|f| f.message.clone()).collect();

            if best.as_ref().is_none_or(|(b, _, _, _)| score > *b) {
                best = Some((score, spec, resolved, findings));
            }
        }
    }

    let (_, mut spec, resolved, check_findings) = best.ok_or_else(|| {
        Error::Invalid(
            "fabrication.panel_suggest: unable to construct a valid panel within size limits"
                .into(),
        )
    })?;
    let util_ppm = resolved.utilization_ppm();
    if let Some(ref mut rat) = spec.rationale {
        rat.utilization_ppm = util_ppm;
    }

    Ok(PanelSuggestion {
        spec,
        panel_width_nm: Nm::from_mm_f64_rounded(resolved.panel_bounds.width())?,
        panel_height_nm: Nm::from_mm_f64_rounded(resolved.panel_bounds.height())?,
        unit_count: resolved.slots.len(),
        utilization_ppm: util_ppm,
        edge_hazards,
        check_findings,
    })
}

/// Refuse a chosen depanel style the board's edges rule out: V-score
/// with any edge V-score may not cut, hybrid with both axes ruled out.
/// `Auto` and mouse-bite tabs are always possible.
fn preference_allowed(
    pref: DepanelPreference,
    hazards: &[EdgeHazard],
    forbid_h: bool,
    forbid_v: bool,
) -> Result<()> {
    let blocked = match pref {
        DepanelPreference::Auto | DepanelPreference::MouseBite => false,
        DepanelPreference::VScore => forbid_h || forbid_v,
        DepanelPreference::Hybrid => forbid_h && forbid_v,
    };
    if !blocked {
        return Ok(());
    }
    // A part over the edge is the reason a person can act on; name it
    // before an edge ruled out by the outline alone.
    let Some(hazard) = hazards
        .iter()
        .filter(|h| h.vscore_forbidden)
        .max_by_key(|h| !h.overhanging_parts.is_empty())
    else {
        return Ok(());
    };
    let edge = match hazard.edge {
        PanelEdge::North => "north",
        PanelEdge::South => "south",
        PanelEdge::East => "east",
        PanelEdge::West => "west",
    };
    let cause = if hazard.overhanging_parts.is_empty() {
        hazard.reason.clone()
    } else {
        format!("{} overhangs it", hazard.overhanging_parts.join(", "))
    };
    let (style, instead) = match pref {
        DepanelPreference::Hybrid => ("Hybrid V-score", "mouse-bite tabs"),
        _ => ("V-score", "mouse-bite or hybrid tabs"),
    };
    Err(Error::Invalid(format!(
        "{style} can't cut the {edge} edge: {cause}. Choose {instead} instead"
    )))
}

fn edge_overhang_nm(hazards: &[EdgeHazard], edge: PanelEdge) -> i64 {
    hazards
        .iter()
        .find(|h| h.edge == edge)
        .map_or(0, |h| h.max_overhang_nm.get())
}

/// Returns `true` when `outline` evaluates to an axis-aligned rectangle within
/// `tol` mm — including a solved board sketch whose segments form a plain
/// rectangle (even if an edge is subdivided into collinear line segments).
/// Arcs, rounded corners, notches, or non-orthogonal edges return `false`.
pub(crate) fn outline_is_axis_aligned_rectangle(
    outline: &crate::library::Outline,
    tol: f64,
) -> bool {
    use crate::library::Segment;
    if outline.segments.len() < 4 {
        return false;
    }
    let mut pts = Vec::with_capacity(outline.segments.len() + 1);
    let mut from_nm = outline.start;
    pts.push(from_nm.to_mm_f64());
    for seg in &outline.segments {
        match *seg {
            Segment::Line { to } => {
                pts.push(to.to_mm_f64());
                from_nm = to;
            }
            Segment::Arc(arc_nm) => {
                if from_nm == arc_nm.end || arc_nm.to_bulge(from_nm).abs() > 1e-6 {
                    return false;
                }
                pts.push(arc_nm.end.to_mm_f64());
                from_nm = arc_nm.end;
            }
        }
    }
    // Remove closing duplicate if closed back onto start.
    if pts.len() > 1
        && (pts[0][0] - pts[pts.len() - 1][0]).abs() <= tol
        && (pts[0][1] - pts[pts.len() - 1][1]).abs() <= tol
    {
        pts.pop();
    }
    // Deduplicate consecutive identical points.
    let mut dedup: Vec<[f64; 2]> = Vec::with_capacity(pts.len());
    for p in pts {
        if dedup
            .last()
            .is_none_or(|q| (p[0] - q[0]).abs() > tol || (p[1] - q[1]).abs() > tol)
        {
            dedup.push(p);
        }
    }
    if dedup.len() < 4 {
        return false;
    }
    // Collapse collinear intermediate vertices (horizontal or vertical runs).
    let n = dedup.len();
    let mut corners = Vec::with_capacity(n);
    for i in 0..n {
        let prev = dedup[(i + n - 1) % n];
        let curr = dedup[i];
        let next = dedup[(i + 1) % n];
        let same_x = (prev[0] - curr[0]).abs() <= tol && (curr[0] - next[0]).abs() <= tol;
        let same_y = (prev[1] - curr[1]).abs() <= tol && (curr[1] - next[1]).abs() <= tol;
        if !(same_x || same_y) {
            corners.push(curr);
        }
    }
    if corners.len() != 4 {
        return false;
    }
    let min_x = corners.iter().map(|p| p[0]).fold(f64::INFINITY, f64::min);
    let max_x = corners
        .iter()
        .map(|p| p[0])
        .fold(f64::NEG_INFINITY, f64::max);
    let min_y = corners.iter().map(|p| p[1]).fold(f64::INFINITY, f64::min);
    let max_y = corners
        .iter()
        .map(|p| p[1])
        .fold(f64::NEG_INFINITY, f64::max);
    if max_x - min_x <= tol || max_y - min_y <= tol {
        return false;
    }
    // Every consecutive edge must be strictly horizontal or vertical, and every
    // corner must sit on one of the 4 bounding-box corners.
    for i in 0..4 {
        let a = corners[i];
        let b = corners[(i + 1) % 4];
        let horiz = (a[1] - b[1]).abs() <= tol;
        let vert = (a[0] - b[0]).abs() <= tol;
        if !(horiz || vert) {
            return false;
        }
        let on_x = (a[0] - min_x).abs() <= tol || (a[0] - max_x).abs() <= tol;
        let on_y = (a[1] - min_y).abs() <= tol || (a[1] - max_y).abs() <= tol;
        if !(on_x && on_y) {
            return false;
        }
    }
    true
}

pub(super) fn analyze_edges(
    project: &Project,
    unit_bounds: Bounds,
    overhangs: &[UnitOverhang],
    vscore_clear_nm: i64,
) -> Result<Vec<EdgeHazard>> {
    let curved = match &project.board_shape {
        BoardShape::Rectangle => false,
        BoardShape::Sketch(_) => !outline_is_axis_aligned_rectangle(&project.board().outer, 1e-3),
    };
    let min_cu_gaps = min_copper_edge_gaps_mm(project, unit_bounds);
    let keepout_edges = keepouts_touching_edges(project, unit_bounds);
    let clear_mm = vscore_clear_nm as f64 / 1e6;

    let mut out = Vec::with_capacity(4);
    for edge in [
        PanelEdge::North,
        PanelEdge::South,
        PanelEdge::East,
        PanelEdge::West,
    ] {
        let mut max_ov_mm = 0.0f64;
        let mut parts = Vec::new();
        for ov in overhangs {
            let d = match edge {
                PanelEdge::North => ov.north_mm,
                PanelEdge::South => ov.south_mm,
                PanelEdge::East => ov.east_mm,
                PanelEdge::West => ov.west_mm,
            };
            if d > 1e-4 {
                max_ov_mm = max_ov_mm.max(d);
                parts.push(ov.designator.clone());
            }
        }
        let cu_gap = match edge {
            PanelEdge::North => min_cu_gaps[0],
            PanelEdge::South => min_cu_gaps[1],
            PanelEdge::East => min_cu_gaps[2],
            PanelEdge::West => min_cu_gaps[3],
        };
        let keepout_near = keepout_edges.contains(&edge);
        let mut reasons = Vec::new();
        let mut forbidden = false;
        if max_ov_mm > 1e-4 {
            forbidden = true;
            reasons.push(format!(
                "overhanging component(s) {} extend {:.2} mm past {} edge",
                parts.join(", "),
                max_ov_mm,
                edge.label()
            ));
        }
        if curved {
            forbidden = true;
            reasons.push("non-rectangular board outline requires routed separation".into());
        }
        if cu_gap < clear_mm - 1e-4 {
            forbidden = true;
            reasons.push(format!(
                "copper is {:.3} mm from {} edge (< {:.2} mm V-score clearance)",
                cu_gap,
                edge.label(),
                clear_mm
            ));
        }
        if keepout_near {
            reasons.push(format!("keepout zone borders {} edge", edge.label()));
        }
        let reason = if reasons.is_empty() {
            format!("{} edge is clear for V-scoring", edge.label())
        } else {
            reasons.join("; ")
        };
        out.push(EdgeHazard {
            edge,
            max_overhang_nm: Nm::from_mm_f64_rounded(max_ov_mm)?,
            overhanging_parts: parts,
            vscore_forbidden: forbidden,
            reason,
        });
    }
    Ok(out)
}

/// Minimum copper distance to `[North, South, East, West]` edges of `unit_bounds`.
fn min_copper_edge_gaps_mm(project: &Project, unit_bounds: Bounds) -> [f64; 4] {
    let mut gaps = [f64::INFINITY; 4];
    let mut consider = |b: Bounds| {
        gaps[0] = gaps[0].min((unit_bounds.max[1] - b.max[1]).max(0.0));
        gaps[1] = gaps[1].min((b.min[1] - unit_bounds.min[1]).max(0.0));
        gaps[2] = gaps[2].min((unit_bounds.max[0] - b.max[0]).max(0.0));
        gaps[3] = gaps[3].min((b.min[0] - unit_bounds.min[0]).max(0.0));
    };
    for t in &project.tracks {
        consider(
            Bounds::point(t.start_mm())
                .including(t.end_mm())
                .inflated(t.width_mm() * 0.5),
        );
    }
    for v in &project.vias {
        consider(Bounds::point(v.position_mm()).inflated(v.diameter_mm() * 0.5));
    }
    for pad in crate::layout::placed_pads(project) {
        if let Some(shape) = pad.pad.shape.grown(0.0, crate::library::CHECK_CHORD_MM) {
            let pts = shape
                .transformed(&pad.pad_transform())
                .flatten(crate::library::CHECK_CHORD_MM);
            if let Some(b) = Bounds::of(pts) {
                consider(b);
            }
        }
    }
    gaps
}

fn keepouts_touching_edges(project: &Project, unit_bounds: Bounds) -> BTreeSet<PanelEdge> {
    let mut out = BTreeSet::new();
    let eps = 0.25;
    for ko in &project.keepouts {
        let Some(b) = Bounds::of(ko.outline.flatten(crate::library::CHECK_CHORD_MM)) else {
            continue;
        };
        if (unit_bounds.max[1] - b.max[1]).abs() <= eps {
            out.insert(PanelEdge::North);
        }
        if (b.min[1] - unit_bounds.min[1]).abs() <= eps {
            out.insert(PanelEdge::South);
        }
        if (unit_bounds.max[0] - b.max[0]).abs() <= eps {
            out.insert(PanelEdge::East);
        }
        if (b.min[0] - unit_bounds.min[0]).abs() <= eps {
            out.insert(PanelEdge::West);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn candidate_grid_dims(
    req_cols: Option<u32>,
    req_rows: Option<u32>,
    unit_w_nm: i64,
    unit_h_nm: i64,
    rail_nm: i64,
    router_bit_nm: i64,
    max_x_nm: i64,
    max_y_nm: i64,
) -> Vec<(u32, u32)> {
    if let (Some(c), Some(r)) = (req_cols, req_rows) {
        return vec![(c.max(1), r.max(1))];
    }
    let avail_x = (max_x_nm - 2 * rail_nm).max(unit_w_nm);
    let avail_y = (max_y_nm - 2 * rail_nm).max(unit_h_nm);
    let max_c = ((avail_x + router_bit_nm) / (unit_w_nm + router_bit_nm).max(1)).clamp(1, 8) as u32;
    let max_r = ((avail_y + router_bit_nm) / (unit_h_nm + router_bit_nm).max(1)).clamp(1, 8) as u32;
    let cols_range: Vec<u32> = match req_cols {
        Some(c) => vec![c.max(1)],
        None => (1..=max_c.min(6)).collect(),
    };
    let rows_range: Vec<u32> = match req_rows {
        Some(r) => vec![r.max(1)],
        None => (1..=max_r.min(6)).collect(),
    };
    let mut dims = Vec::new();
    for &c in &cols_range {
        for &r in &rows_range {
            if c * r >= 2
                || (req_cols.is_some() && req_rows.is_some())
                || (max_c == 1 && max_r == 1)
            {
                dims.push((c, r));
            }
        }
    }
    if dims.is_empty() {
        dims.push((1, 1));
    }
    dims
}

#[derive(Clone, Copy)]
struct Strategy {
    depanel: StrategyKind,
    alt_rows_180: bool,
    alt_cols_180: bool,
    vscore_h: bool,
    vscore_v: bool,
    rails_tb: bool,
    rails_lr: bool,
}

#[derive(Clone, Copy)]
enum StrategyKind {
    VScore,
    MouseBite,
    Hybrid,
}

#[allow(clippy::too_many_arguments)]
fn candidate_strategies(
    cols: u32,
    rows: u32,
    forbid_h: bool,
    forbid_v: bool,
    north_ov: i64,
    south_ov: i64,
    east_ov: i64,
    west_ov: i64,
    pref: DepanelPreference,
) -> Vec<Strategy> {
    let mut out = Vec::new();
    let single_h_ov = (north_ov > 0) ^ (south_ov > 0);
    let single_v_ov = (east_ov > 0) ^ (west_ov > 0);

    // 1. Pure V-score (only when no edge forbids V-score!)
    if !forbid_h && !forbid_v && matches!(pref, DepanelPreference::Auto | DepanelPreference::VScore)
    {
        out.push(Strategy {
            depanel: StrategyKind::VScore,
            alt_rows_180: false,
            alt_cols_180: false,
            vscore_h: true,
            vscore_v: true,
            rails_tb: true,
            rails_lr: false,
        });
        out.push(Strategy {
            depanel: StrategyKind::VScore,
            alt_rows_180: false,
            alt_cols_180: false,
            vscore_h: true,
            vscore_v: true,
            rails_tb: false,
            rails_lr: true,
        });
    }

    // 2. Hybrid: V-score along the safe axis, mouse-bite along the overhanging axis!
    if matches!(pref, DepanelPreference::Auto | DepanelPreference::Hybrid) {
        if pref == DepanelPreference::Hybrid && !forbid_h && !forbid_v {
            // Chosen on a board V-score may cut anywhere: V-scored
            // horizontal seams, tabbed vertical ones.
            out.push(Strategy {
                depanel: StrategyKind::Hybrid,
                alt_rows_180: false,
                alt_cols_180: false,
                vscore_h: true,
                vscore_v: false,
                rails_tb: true,
                rails_lr: false,
            });
        }
        if forbid_h && !forbid_v {
            // Vertical seams can be V-scored; horizontal seams use mouse-bite + left/right rails
            // so north/south overhangs never hit a rail or V-score!
            out.push(Strategy {
                depanel: StrategyKind::Hybrid,
                alt_rows_180: false,
                alt_cols_180: false,
                vscore_h: false,
                vscore_v: true,
                rails_tb: false,
                rails_lr: true,
            });
            if single_h_ov && rows >= 2 {
                // 180° row alternation keeps overhangs facing opposite ways!
                out.push(Strategy {
                    depanel: StrategyKind::Hybrid,
                    alt_rows_180: true,
                    alt_cols_180: false,
                    vscore_h: false,
                    vscore_v: true,
                    rails_tb: false,
                    rails_lr: true,
                });
            }
        }
        if forbid_v && !forbid_h {
            out.push(Strategy {
                depanel: StrategyKind::Hybrid,
                alt_rows_180: false,
                alt_cols_180: false,
                vscore_h: true,
                vscore_v: false,
                rails_tb: true,
                rails_lr: false,
            });
            if single_v_ov && cols >= 2 {
                out.push(Strategy {
                    depanel: StrategyKind::Hybrid,
                    alt_rows_180: false,
                    alt_cols_180: true,
                    vscore_h: true,
                    vscore_v: false,
                    rails_tb: true,
                    rails_lr: false,
                });
            }
        }
    }

    // 3. Full MouseBite (always safe when routing channel clears overhangs & router bit!)
    if matches!(pref, DepanelPreference::Auto | DepanelPreference::MouseBite) {
        // Prefer rails on the non-overhanging axis when possible.
        let (tb, lr) = if !forbid_v && forbid_h {
            (false, true)
        } else {
            (true, false)
        };
        out.push(Strategy {
            depanel: StrategyKind::MouseBite,
            alt_rows_180: false,
            alt_cols_180: false,
            vscore_h: false,
            vscore_v: false,
            rails_tb: tb,
            rails_lr: lr,
        });
        if single_h_ov && rows >= 2 {
            out.push(Strategy {
                depanel: StrategyKind::MouseBite,
                alt_rows_180: true,
                alt_cols_180: false,
                vscore_h: false,
                vscore_v: false,
                rails_tb: false,
                rails_lr: true,
            });
        }
        if single_v_ov && cols >= 2 {
            out.push(Strategy {
                depanel: StrategyKind::MouseBite,
                alt_rows_180: false,
                alt_cols_180: true,
                vscore_h: false,
                vscore_v: false,
                rails_tb: true,
                rails_lr: false,
            });
        }
    }

    out
}

#[allow(clippy::too_many_arguments)]
fn build_candidate_spec(
    unit_w_nm: i64,
    unit_h_nm: i64,
    cols: u32,
    rows: u32,
    rail_nm: i64,
    router_bit_nm: i64,
    north_ov: i64,
    south_ov: i64,
    east_ov: i64,
    west_ov: i64,
    edge_hazards: &[EdgeHazard],
    strat: Strategy,
) -> Result<PanelSpec> {
    let clear_pad_nm = 500_000i64; // 0.5 mm clearance margin beyond overhangs
    let gap_x_nm = if strat.vscore_v {
        0
    } else {
        let ov_need = if strat.alt_cols_180 {
            if cols <= 2 {
                // Row/col 0 faces outward, col 1 rotated 180° faces outward -> clean internal seam!
                if east_ov > 0 {
                    0
                } else {
                    2 * west_ov + clear_pad_nm
                }
            } else {
                2 * east_ov.max(west_ov) + clear_pad_nm
            }
        } else {
            east_ov + west_ov + clear_pad_nm
        };
        router_bit_nm.max(ov_need)
    };
    let gap_y_nm = if strat.vscore_h {
        0
    } else {
        let ov_need = if strat.alt_rows_180 {
            if rows <= 2 {
                // Row 0 south overhang faces south (outward), Row 1 rotated 180° faces north (outward)!
                if south_ov > 0 && north_ov == 0 {
                    0
                } else {
                    2 * north_ov.max(south_ov) + clear_pad_nm
                }
            } else {
                2 * north_ov.max(south_ov) + clear_pad_nm
            }
        } else {
            north_ov + south_ov + clear_pad_nm
        };
        router_bit_nm.max(ov_need)
    };

    let pitch_x_nm = Nm::new(unit_w_nm + gap_x_nm)?;
    let pitch_y_nm = Nm::new(unit_h_nm + gap_y_nm)?;

    let rails = PerimeterRails {
        top_nm: Nm::new(if strat.rails_tb { rail_nm } else { 0 })?,
        bottom_nm: Nm::new(if strat.rails_tb { rail_nm } else { 0 })?,
        left_nm: Nm::new(if strat.rails_lr { rail_nm } else { 0 })?,
        right_nm: Nm::new(if strat.rails_lr { rail_nm } else { 0 })?,
    };

    let panel_w_nm = rails.left_nm.get()
        + i64::from(cols.saturating_sub(1)) * pitch_x_nm.get()
        + unit_w_nm
        + rails.right_nm.get();
    let panel_h_nm = rails.bottom_nm.get()
        + i64::from(rows.saturating_sub(1)) * pitch_y_nm.get()
        + unit_h_nm
        + rails.top_nm.get();

    // Place 4 tooling holes and 3 asymmetric global SMT fiducials on the rails.
    let (tooling_holes, fiducials) = place_rail_features(
        panel_w_nm,
        panel_h_nm,
        rails,
        strat.rails_tb,
        strat.rails_lr,
    )?;

    let mb = MouseBiteSpec::default();
    let (depanel, hybrid_mb, hybrid_h, hybrid_v) = match strat.depanel {
        StrategyKind::VScore => (DepanelMethod::VScore, None, None, None),
        StrategyKind::MouseBite => (
            DepanelMethod::MouseBite {
                hole_dia_nm: mb.hole_dia_nm,
                pitch_nm: mb.pitch_nm,
                hole_count: mb.hole_count,
                tab_width_nm: mb.tab_width_nm,
            },
            None,
            None,
            None,
        ),
        StrategyKind::Hybrid => (
            DepanelMethod::Hybrid,
            Some(mb),
            Some(strat.vscore_h),
            Some(strat.vscore_v),
        ),
    };

    let avoided: Vec<PanelEdge> = edge_hazards
        .iter()
        .filter(|h| h.vscore_forbidden)
        .map(|h| h.edge)
        .collect();
    let mut reasons: Vec<String> = edge_hazards
        .iter()
        .filter(|h| h.vscore_forbidden)
        .map(|h| format!("V-score forbidden on {} edge: {}", h.edge.label(), h.reason))
        .collect();
    if strat.alt_rows_180 {
        reasons.push("Alternating 180-degree row rotation directs overhangs outward away from internal seams".into());
    }
    if strat.alt_cols_180 {
        reasons.push("Alternating 180-degree column rotation directs overhangs outward away from internal seams".into());
    }
    let method_word = match depanel {
        DepanelMethod::VScore => "V-score",
        DepanelMethod::MouseBite { .. } => "mouse-bite tab-routed",
        DepanelMethod::Hybrid => "hybrid (V-score + mouse-bite)",
    };
    let summary = format!(
        "{cols}x{rows} {method_word} panel ({:.1} x {:.1} mm) with {} mm conveyor rails and asymmetric SMT fiducials",
        panel_w_nm as f64 / 1e6,
        panel_h_nm as f64 / 1e6,
        rail_nm as f64 / 1e6,
    );

    Ok(PanelSpec {
        layout: PanelLayout::Grid {
            cols,
            rows,
            pitch_x_nm,
            pitch_y_nm,
            alternate_rows_180: strat.alt_rows_180,
            alternate_cols_180: strat.alt_cols_180,
        },
        depanel,
        rails,
        tooling_holes,
        fiducials,
        hybrid_mouse_bite: hybrid_mb,
        hybrid_vscore_horizontal: hybrid_h,
        hybrid_vscore_vertical: hybrid_v,
        boards: Vec::new(),
        rationale: Some(PanelRationale {
            summary,
            reasons,
            avoided_vscore_edges: avoided,
            utilization_ppm: 0,
        }),
    })
}

pub(super) fn place_rail_features(
    panel_w_nm: i64,
    panel_h_nm: i64,
    rails: PerimeterRails,
    rails_tb: bool,
    rails_lr: bool,
) -> Result<(Vec<PanelToolingHole>, Vec<PanelFiducial>)> {
    let mut tooling = Vec::new();
    let mut fiducials = Vec::new();
    let tool_dia = Nm::new(TOOLING_DIA_NM)?;
    let fid_pad = Nm::new(FIDUCIAL_PAD_NM)?;
    let fid_mask = Nm::new(FIDUCIAL_MASK_NM)?;
    let inset = 4_000_000i64; // 4 mm from outer corner along rail

    if rails_tb && rails.bottom_nm.get() >= 5_000_000 && rails.top_nm.get() >= 5_000_000 {
        let yb = rails.bottom_nm.get() / 2;
        let yt = panel_h_nm - rails.top_nm.get() / 2;
        let xl = inset.min(panel_w_nm / 4);
        let xr = (panel_w_nm - inset).max(panel_w_nm * 3 / 4);
        for (x, y) in [(xl, yb), (xr, yb), (xl, yt), (xr, yt)] {
            tooling.push(PanelToolingHole {
                at: PointNm::new(Nm::new(x)?, Nm::new(y)?),
                diameter_nm: tool_dia,
            });
        }
        // 3 asymmetric global SMT fiducials: bottom-left, bottom-right, top-left shifted +5 mm.
        let f_off = 5_000_000i64;
        let fxl = (xl + f_off).min(panel_w_nm / 2 - 2_000_000);
        let fxr = (xr - f_off).max(panel_w_nm / 2 + 2_000_000);
        let fxt = (fxl + 4_000_000).min(fxr - 2_000_000);
        if fxl < fxr && (fxl - xl).abs() >= 3_500_000 {
            for (x, y) in [(fxl, yb), (fxr, yb), (fxt, yt)] {
                fiducials.push(PanelFiducial {
                    at: PointNm::new(Nm::new(x)?, Nm::new(y)?),
                    pad_diameter_nm: fid_pad,
                    mask_diameter_nm: fid_mask,
                    side: Layer::Top,
                });
            }
        }
    } else if rails_lr && rails.left_nm.get() >= 5_000_000 && rails.right_nm.get() >= 5_000_000 {
        let xl = rails.left_nm.get() / 2;
        let xr = panel_w_nm - rails.right_nm.get() / 2;
        let yb = inset.min(panel_h_nm / 4);
        let yt = (panel_h_nm - inset).max(panel_h_nm * 3 / 4);
        for (x, y) in [(xl, yb), (xr, yb), (xl, yt), (xr, yt)] {
            tooling.push(PanelToolingHole {
                at: PointNm::new(Nm::new(x)?, Nm::new(y)?),
                diameter_nm: tool_dia,
            });
        }
        let f_off = 5_000_000i64;
        let fyb = (yb + f_off).min(panel_h_nm / 2 - 2_000_000);
        let fyt = (yt - f_off).max(panel_h_nm / 2 + 2_000_000);
        let fyr = (fyb + 4_000_000).min(fyt - 2_000_000);
        if fyb < fyt && (fyb - yb).abs() >= 3_500_000 {
            for (x, y) in [(xl, fyb), (xl, fyt), (xr, fyr)] {
                fiducials.push(PanelFiducial {
                    at: PointNm::new(Nm::new(x)?, Nm::new(y)?),
                    pad_diameter_nm: fid_pad,
                    mask_diameter_nm: fid_mask,
                    side: Layer::Top,
                });
            }
        }
    }
    Ok((tooling, fiducials))
}

#[cfg(test)]
mod rectangular_vscore_tests {
    use super::*;
    use crate::library::footprint_source::{EvaluatorRef, SketchBlob, SolveSummary};
    use crate::library::{Outline, Segment};
    use crate::model::NewBoard;
    use crate::model::board::{BoardSketch, SolvedBoard};
    use crate::units::{ArcDirection, ArcNm, Nm, PointNm};

    fn pt(x: f64, y: f64) -> PointNm {
        PointNm::from_mm_f64_rounded([x, y]).unwrap_or_default()
    }

    #[test]
    fn sketched_35x25_rectangle_is_recognized_for_vscore() -> Result<()> {
        let mut project = Project::new(&NewBoard {
            size: [35.0, 25.0],
            ..NewBoard::fixture()
        });
        let outer = Outline {
            start: pt(0.0, 0.0),
            segments: vec![
                Segment::Line { to: pt(35.0, 0.0) },
                Segment::Line { to: pt(35.0, 25.0) },
                Segment::Line { to: pt(0.0, 25.0) },
                Segment::Line { to: pt(0.0, 0.0) },
            ],
        };
        assert!(outline_is_axis_aligned_rectangle(&outer, 1e-3));
        let evaluator = EvaluatorRef {
            engine: "test".into(),
            rev: "0".into(),
        };
        let mut solved = SolvedBoard::rectangle(pt(35.0, 25.0));
        solved.outer = outer;
        project.board_shape = BoardShape::Sketch(Box::new(BoardSketch {
            evaluator: evaluator.clone(),
            sketch: SketchBlob("{}".into()),
            parameters: Vec::new(),
            cutouts: Vec::new(),
            holes: Vec::new(),
            edges: Vec::new(),
            next_feature: 1,
            solve: SolveSummary {
                evaluator,
                status: Default::default(),
                dof: 0,
                result_hash: String::new(),
            },
            solved,
            current: true,
            outline_fit_nm: Nm::from_mm_f64_rounded(0.01)?,
            fault: None,
            idle: Vec::new(),
        }));

        let req = PanelSuggestRequest {
            prefer_method: DepanelPreference::VScore,
            cols: Some(2),
            rows: Some(2),
            ..PanelSuggestRequest::default()
        };
        let report = suggest(&project, &req)?;
        assert!(
            report.edge_hazards.iter().all(|h| !h.vscore_forbidden),
            "sketched 35x25 rectangle must allow V-score on all edges: {:?}",
            report.edge_hazards
        );
        assert_eq!(report.spec.depanel, DepanelMethod::VScore);
        Ok(())
    }

    #[test]
    fn sketched_rounded_or_notched_outline_still_refuses_vscore() -> Result<()> {
        let rounded = Outline {
            start: pt(2.0, 0.0),
            segments: vec![
                Segment::Line { to: pt(33.0, 0.0) },
                Segment::Arc(ArcNm {
                    end: pt(35.0, 2.0),
                    centre: pt(33.0, 2.0),
                    direction: ArcDirection::CounterClockwise,
                }),
                Segment::Line { to: pt(35.0, 25.0) },
                Segment::Line { to: pt(0.0, 25.0) },
                Segment::Line { to: pt(0.0, 2.0) },
                Segment::Arc(ArcNm {
                    end: pt(2.0, 0.0),
                    centre: pt(2.0, 2.0),
                    direction: ArcDirection::CounterClockwise,
                }),
            ],
        };
        assert!(!outline_is_axis_aligned_rectangle(&rounded, 1e-3));

        let notched = Outline {
            start: pt(0.0, 0.0),
            segments: vec![
                Segment::Line { to: pt(35.0, 0.0) },
                Segment::Line { to: pt(35.0, 25.0) },
                Segment::Line { to: pt(25.0, 25.0) },
                Segment::Line { to: pt(25.0, 20.0) },
                Segment::Line { to: pt(10.0, 20.0) },
                Segment::Line { to: pt(10.0, 25.0) },
                Segment::Line { to: pt(0.0, 25.0) },
                Segment::Line { to: pt(0.0, 0.0) },
            ],
        };
        assert!(!outline_is_axis_aligned_rectangle(&notched, 1e-3));
        Ok(())
    }
}
