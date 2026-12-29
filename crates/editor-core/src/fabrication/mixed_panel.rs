//! Heterogeneous / mixed-board smart panelization engine, overhang-aware
//! shelf/bin-packing optimizer, and unified manufacturing output.
//!
//! Combines multiple distinct Sparksmith projects (for example a mainboard,
//! daughterboard, and UI board from a multi-board assembly) onto a single
//! shared fabrication panel:
//!
//! - **Automatic shelf/bin packing (`suggest_mixed`):** Packs heterogeneous
//!   board footprints onto one panel with conveyor rails, 4 NPTH tooling holes,
//!   and 3 asymmetric global SMT fiducials.
//! - **Overhang- & alignment-aware depanelization:** Selects continuous
//!   full-panel V-score cut lines ONLY where straight rectangular board edges
//!   have zero overhang, adequate copper-to-edge clearance, and run edge-to-edge
//!   without slicing through any other board slot; automatically falls back to
//!   routed separation channels + mouse-bite breakaway tabs (skipping tabs under
//!   overhanging connectors) around staggered or overhanging edges.
//! - **Unified fabrication export (`generate_mixed_panel`):** Emits merged
//!   Gerber X2 copper/mask/paste/legend/profile/vscore/rout layers, unified
//!   Excellon plated & non-plated drills, native multi-step ODB++ v8.1 archives
//!   with per-board steps and `STEP-REPEAT` matrix entries, and unified panel
//!   pick-and-place (`CPL`) and BOM CSVs with disambiguated designators
//!   (`B1:U1`, `B2:J1`, or `B1_1:U1` when a board has multiple copies).
use super::assembly::{self, BottomRotation, PlacementConvention, PlacementOrigin, PlacementRow};
use super::drill::{self, DrillHole, HoleFeature, HoleFunction};
use super::gerber::{Aperture, Seg, Writer};
use super::panel::{self, ResolvedFiducial, UnitOverhang, VScoreAxis, VScoreLine};
use super::panel_suggest::{self, DepanelPreference, EdgeHazard};
use super::snapshot::Identity;
use super::{FabFile, FabricationOptions, FileGroup};
use crate::completeness;
use crate::diagnostics::{Error, Result};
use crate::geometry::{Bounds, Point, Transform2};
use crate::instances;
use crate::model::panel::{
    DepanelMethod, MAX_PANEL_BOARDS, MAX_PANEL_SLOTS, MouseBiteSpec, PanelBoardRef, PanelEdge,
    PanelLayout, PanelRationale, PanelSlot, PanelSpec, PerimeterRails,
};
use crate::model::{BoardShape, Layer, Project, ViaFill};
use crate::units::{Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_fabcheck::panel::{
    self as fc_panel, Box2, FiducialCheck, MouseBiteParams, PanelCheckInput, PanelCheckReport,
    PanelOverhang, PanelRuleConfig, PanelSlotBox, ToolingHoleCheck, VScoreSegment,
};
use std::collections::{BTreeMap, BTreeSet};

/// Default maximum panel dimension when omitted (250 mm).
const DEFAULT_MAX_PANEL_NM: i64 = 250_000_000;
/// Default conveyor rail width when omitted (5 mm).
const DEFAULT_RAIL_WIDTH_NM: i64 = 5_000_000;
/// Default router bit diameter for routed channels (2.0 mm).
const DEFAULT_ROUTER_BIT_NM: i64 = 2_000_000;
/// Default copper-to-V-score clearance (0.40 mm).
const DEFAULT_VSCORE_CLEARANCE_NM: i64 = 400_000;
/// Extra safety clearance added beyond overhanging bodies in routed channels (0.50 mm).
const OVERHANG_CHANNEL_MARGIN_NM: i64 = 500_000;
/// Pen diameter used on `{stem}-rout.gbr` when a routed slot has no width override.
pub const ROUT_DEFAULT_WIDTH_MM: f64 = 2.0;

/// One distinct board definition supplied to the mixed-board panelizer.
#[derive(Clone, Copy, Debug)]
pub struct MixedBoardInput<'a> {
    /// Stable identifier (e.g. `"mainboard"`, `"B1"`).
    pub id: &'a str,
    /// Short designator prefix used in unified CPL/BOM (e.g. `"B1"` -> `"B1:U1"`).
    pub prefix: &'a str,
    /// Optional human-readable title.
    pub title: Option<&'a str>,
    /// Optional project file path stored in [`PanelBoardRef::project_path`].
    pub project_path: Option<&'a str>,
    /// Loaded Sparksmith project for this board.
    pub project: &'a Project,
    /// Number of copies of this board to pack onto the shared panel.
    pub count: u32,
}

/// Configuration for automatic mixed-board panel packing (`suggest_mixed`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MixedPanelSuggestRequest {
    /// Maximum panel width in nm (defaults to 250 mm).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_panel_x_nm: Option<Nm>,
    /// Maximum panel height in nm (defaults to 250 mm).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_panel_y_nm: Option<Nm>,
    /// Conveyor rail width in nm (defaults to 5 mm).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rail_width_nm: Option<Nm>,
    /// Router bit diameter in nm for routed channels (defaults to 2.0 mm).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub router_bit_nm: Option<Nm>,
    /// Minimum copper-to-V-score clearance in nm (defaults to 0.40 mm).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vscore_clearance_nm: Option<Nm>,
    /// Optional depanelization preference (`auto` picks V-score on continuous
    /// zero-overhang full-panel lines and routed slots + mouse-bites elsewhere).
    #[serde(default)]
    pub prefer_method: DepanelPreference,
    /// Allow 90° quarter-turn rotation during shelf packing to improve density.
    #[serde(default = "default_true")]
    pub allow_rotation_90: bool,
}

fn default_true() -> bool {
    true
}

impl Default for MixedPanelSuggestRequest {
    fn default() -> Self {
        Self {
            max_panel_x_nm: None,
            max_panel_y_nm: None,
            rail_width_nm: None,
            router_bit_nm: None,
            vscore_clearance_nm: None,
            prefer_method: DepanelPreference::Auto,
            allow_rotation_90: true,
        }
    }
}

/// Per-board overhang and V-score edge hazard summary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MixedBoardHazard {
    pub board_id: String,
    pub edge_hazards: Vec<EdgeHazard>,
}

/// One routed milling slot segment along a non-V-scored board separation edge.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoutedSlot {
    pub from: Point,
    pub to: Point,
    pub width_mm: f64,
}

/// Metadata for one distinct board inside a [`ResolvedMixedPanel`].
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedBoardMeta {
    pub id: String,
    pub prefix: String,
    pub step_name: String,
    pub unit_bounds: Bounds,
    pub copy_count: usize,
    pub rectangular: bool,
    pub unit_overhangs: Vec<UnitOverhang>,
    pub forbidden_unit_edges: BTreeSet<PanelEdge>,
}

/// One placed board instance inside a [`ResolvedMixedPanel`].
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedMixedSlot {
    pub index: usize,
    pub board_id: String,
    /// 1-based copy index among slots sharing this `board_id`.
    pub board_copy: usize,
    /// Total copies of `board_id` on this panel.
    pub board_copies_total: usize,
    /// Disambiguated prefix used for CPL/BOM (`B1` if single copy, `B1_1` if multiple).
    pub designator_prefix: String,
    /// Sanitized ODB++ step name for this board (e.g. `pcb_mainboard`).
    pub step_name: String,
    pub label: String,
    pub origin_mm: Point,
    pub rotation_deg: u16,
    pub transform: Transform2,
    pub box_mm: Box2,
}

impl ResolvedMixedSlot {
    /// Format a disambiguated component designator for unified panel CPL/BOM
    /// (e.g. `B1:U1` when a single copy of `B1` exists, or `B1_2:U1` for copy 2).
    pub fn disambiguate(&self, unit_designator: &str) -> String {
        format!("{}:{unit_designator}", self.designator_prefix)
    }
}

/// Complete resolved geometry of a heterogeneous / mixed-board panel.
#[derive(Clone, Debug)]
pub struct ResolvedMixedPanel {
    pub panel_bounds: Box2,
    pub rails_mm: [f64; 4],
    pub boards: BTreeMap<String, ResolvedBoardMeta>,
    pub slots: Vec<ResolvedMixedSlot>,
    pub vscores: Vec<VScoreLine>,
    pub routed_slots: Vec<RoutedSlot>,
    pub tooling_holes: Vec<DrillHole>,
    pub mouse_bite_holes: Vec<DrillHole>,
    pub fiducials: Vec<ResolvedFiducial>,
    pub panel_overhangs: Vec<PanelOverhang>,
    pub inter_board_gap_mm: Option<f64>,
    pub router_bit_mm: f64,
}

impl ResolvedMixedPanel {
    /// Area utilization in parts per million (`0..=1_000_000`).
    pub fn utilization_ppm(&self) -> u32 {
        let panel_area = self.panel_bounds.width() * self.panel_bounds.height();
        if panel_area <= 0.0 {
            return 0;
        }
        let used: f64 = self
            .slots
            .iter()
            .map(|s| s.box_mm.width() * s.box_mm.height())
            .sum();
        let ratio = (used / panel_area).clamp(0.0, 1.0);
        (ratio * 1_000_000.0).round() as u32
    }

    /// Resolve a mixed-board [`PanelSpec`] against loaded board projects.
    pub fn resolve(
        boards: &BTreeMap<String, &Project>,
        spec: &PanelSpec,
        vscore_clearance_nm: i64,
        router_bit_nm: i64,
    ) -> Result<Self> {
        spec.validate()?;
        if boards.is_empty() {
            return Err(Error::Invalid(
                "fabrication.mixed_panel: at least one board project is required".into(),
            ));
        }

        let default_board_id = spec
            .boards
            .first()
            .map(|b| b.id.clone())
            .or_else(|| boards.keys().next().cloned())
            .ok_or_else(|| {
                Error::Invalid("fabrication.mixed_panel: no board id available".into())
            })?;

        let raw_slots = match &spec.layout {
            PanelLayout::Mixed { slots } => slots.as_slice(),
            PanelLayout::Grid { .. } => {
                return Err(Error::Invalid(
                    "fabrication.mixed_panel: heterogeneous panel requires PanelLayout::Mixed"
                        .into(),
                ));
            }
        };

        // Expand slots & count copies per board_id.
        let mut copy_totals: BTreeMap<String, usize> = BTreeMap::new();
        for s in raw_slots {
            let bid = s
                .board_id
                .clone()
                .unwrap_or_else(|| default_board_id.clone());
            let copies = s.array.map_or(1usize, |a| {
                (a.cols as usize).saturating_mul(a.rows as usize)
            });
            *copy_totals.entry(bid).or_insert(0) += copies;
        }

        // Build per-board metadata.
        let mut board_meta: BTreeMap<String, ResolvedBoardMeta> = BTreeMap::new();
        let mut used_step_names: BTreeSet<String> = BTreeSet::new();
        for (bid, &count) in &copy_totals {
            let project = boards.get(bid).copied().ok_or_else(|| {
                Error::Invalid(format!(
                    "fabrication.mixed_panel: missing project for board_id '{bid}'"
                ))
            })?;
            super::representable(project)?;
            let unit_bounds = project.board().bounds();
            if unit_bounds.size()[0] <= 0.0 || unit_bounds.size()[1] <= 0.0 {
                return Err(Error::Invalid(format!(
                    "fabrication.mixed_panel: board '{bid}' outline has zero area"
                )));
            }
            let unit_ovs = panel::unit_overhangs(project);
            let hazards =
                panel_suggest::analyze_edges(project, unit_bounds, &unit_ovs, vscore_clearance_nm)?;
            let forbidden_unit_edges: BTreeSet<PanelEdge> = hazards
                .iter()
                .filter(|h| h.vscore_forbidden)
                .map(|h| h.edge)
                .collect();
            let rectangular = match &project.board_shape {
                BoardShape::Rectangle => true,
                BoardShape::Sketch(_) => {
                    panel_suggest::outline_is_axis_aligned_rectangle(&project.board().outer, 1e-3)
                }
            };
            let prefix = spec
                .board_ref(bid)
                .and_then(|r| r.prefix.clone())
                .unwrap_or_else(|| bid.clone());
            let base_step = format!("pcb_{}", sanitize_step_token(bid));
            let mut step_name = base_step.clone();
            let mut suffix = 2usize;
            while !used_step_names.insert(step_name.clone()) {
                step_name = format!("{base_step}_{suffix}");
                suffix += 1;
            }
            board_meta.insert(
                bid.clone(),
                ResolvedBoardMeta {
                    id: bid.clone(),
                    prefix,
                    step_name,
                    unit_bounds,
                    copy_count: count,
                    rectangular,
                    unit_overhangs: unit_ovs,
                    forbidden_unit_edges,
                },
            );
        }
        // Verify all participating boards share one compatible physical stackup
        // and mask/silkscreen configuration (order-independent).
        let _ = resolve_mixed_panel_stackup(boards, board_meta.keys().map(String::as_str))?;

        let rail_t = spec.rails.top_nm.to_mm_f64();
        let rail_b = spec.rails.bottom_nm.to_mm_f64();
        let rail_l = spec.rails.left_nm.to_mm_f64();
        let rail_r = spec.rails.right_nm.to_mm_f64();
        let rails_mm = [rail_t, rail_b, rail_l, rail_r];

        let mut slots = Vec::with_capacity(spec.unit_count());
        let mut copy_seen: BTreeMap<String, usize> = BTreeMap::new();
        let mut lo = [f64::INFINITY, f64::INFINITY];
        let mut hi = [f64::NEG_INFINITY, f64::NEG_INFINITY];

        for s in raw_slots {
            let bid = s
                .board_id
                .clone()
                .unwrap_or_else(|| default_board_id.clone());
            let meta = board_meta.get(&bid).ok_or_else(|| {
                Error::Invalid(format!(
                    "fabrication.mixed_panel: board metadata missing for '{bid}'"
                ))
            })?;
            let unit_w = meta.unit_bounds.size()[0];
            let unit_h = meta.unit_bounds.size()[1];
            let rot = s.rotation_deg() % 360;
            let (sw, sh) = if rot == 90 || rot == 270 {
                (unit_h, unit_w)
            } else {
                (unit_w, unit_h)
            };
            let base_origin = s.origin.to_mm_f64();
            let (cols, rows, px, py) = match s.array {
                Some(a) => (
                    a.cols,
                    a.rows,
                    a.pitch_x_nm.to_mm_f64(),
                    a.pitch_y_nm.to_mm_f64(),
                ),
                None => (1, 1, 0.0, 0.0),
            };
            for r in 0..rows {
                for c in 0..cols {
                    let origin = [
                        base_origin[0] + f64::from(c) * px,
                        base_origin[1] + f64::from(r) * py,
                    ];
                    let transform = panel::slot_transform(meta.unit_bounds, origin, rot);
                    let b = Box2 {
                        min: origin,
                        max: [origin[0] + sw, origin[1] + sh],
                    };
                    lo[0] = lo[0].min(b.min[0]);
                    lo[1] = lo[1].min(b.min[1]);
                    hi[0] = hi[0].max(b.max[0]);
                    hi[1] = hi[1].max(b.max[1]);

                    let copy_idx = {
                        let e = copy_seen.entry(bid.clone()).or_insert(0);
                        *e += 1;
                        *e
                    };
                    let total_copies = meta.copy_count;
                    let designator_prefix = if total_copies <= 1 {
                        meta.prefix.clone()
                    } else {
                        format!("{}_{copy_idx}", meta.prefix)
                    };
                    let label = match (&s.label, s.array) {
                        (Some(base), Some(_)) => format!("{base}_C{}R{}", c + 1, r + 1),
                        (Some(base), None) => base.clone(),
                        (None, _) => designator_prefix.clone(),
                    };
                    let idx = slots.len();
                    slots.push(ResolvedMixedSlot {
                        index: idx,
                        board_id: bid.clone(),
                        board_copy: copy_idx,
                        board_copies_total: total_copies,
                        designator_prefix,
                        step_name: meta.step_name.clone(),
                        label,
                        origin_mm: origin,
                        rotation_deg: rot,
                        transform,
                        box_mm: b,
                    });
                }
            }
        }

        let panel_bounds = Box2 {
            min: [lo[0] - rail_l, lo[1] - rail_b],
            max: [hi[0] + rail_r, hi[1] + rail_t],
        };

        // Project all overhanging component bodies across all distinct boards.
        let panel_overhangs = project_mixed_overhangs(&slots, &board_meta);

        // Compute safe full-panel V-score cut lines (respecting board alignment,
        // overhangs, rectangularity, and copper clearance!).
        let allow_vscore = !matches!(spec.depanel, DepanelMethod::MouseBite { .. });
        let allow_h = allow_vscore && spec.hybrid_vscore_horizontal.unwrap_or(true);
        let allow_v = allow_vscore && spec.hybrid_vscore_vertical.unwrap_or(true);
        let vscores = compute_safe_mixed_vscores(
            panel_bounds,
            &slots,
            &board_meta,
            &panel_overhangs,
            allow_h,
            allow_v,
        );

        let router_bit_mm = router_bit_nm as f64 / 1e6;
        let mb_spec = spec.mouse_bite_spec().unwrap_or_default();
        let (routed_slots, mouse_bite_holes) = compute_routed_and_mouse_bites(
            panel_bounds,
            &slots,
            &vscores,
            &panel_overhangs,
            mb_spec,
            router_bit_mm,
            matches!(spec.depanel, DepanelMethod::VScore),
        );

        let inter_board_gap_mm = min_routed_gap_mm(&slots, &vscores);

        let tooling_holes: Vec<DrillHole> = spec
            .tooling_holes
            .iter()
            .map(|h| DrillHole {
                feature: HoleFeature::Round {
                    at: h.at.to_mm_f64(),
                    diameter: h.diameter_nm.to_mm_f64(),
                },
                plated: false,
                function: HoleFunction::Mechanical,
                fill: ViaFill::None,
                net: None,
                component: None,
                pad: None,
            })
            .collect();

        let fiducials: Vec<ResolvedFiducial> = spec
            .fiducials
            .iter()
            .map(|f| ResolvedFiducial {
                at: f.at.to_mm_f64(),
                pad_dia_mm: f.pad_diameter_nm.to_mm_f64(),
                mask_dia_mm: f.mask_diameter_nm.to_mm_f64(),
                side: f.side,
            })
            .collect();

        Ok(Self {
            panel_bounds,
            rails_mm,
            boards: board_meta,
            slots,
            vscores,
            routed_slots,
            tooling_holes,
            mouse_bite_holes,
            fiducials,
            panel_overhangs,
            inter_board_gap_mm,
            router_bit_mm,
        })
    }
}

/// Output of [`suggest_mixed`].
#[derive(Clone, Debug)]
pub struct MixedPanelSuggestion {
    pub spec: PanelSpec,
    pub resolved: ResolvedMixedPanel,
    pub panel_width_nm: Nm,
    pub panel_height_nm: Nm,
    pub unit_count: usize,
    pub distinct_boards: usize,
    pub utilization_ppm: u32,
    pub board_hazards: Vec<MixedBoardHazard>,
    pub check_findings: Vec<String>,
}

/// Suggest an optimal, overhang-aware mixed-board panel combining all input
/// boards onto a single shared fabrication panel.
pub fn suggest_mixed(
    inputs: &[MixedBoardInput<'_>],
    request: &MixedPanelSuggestRequest,
) -> Result<MixedPanelSuggestion> {
    if inputs.is_empty() {
        return Err(Error::Invalid(
            "fabrication.mixed_panel: at least one board is required".into(),
        ));
    }
    if inputs.len() > MAX_PANEL_BOARDS {
        return Err(Error::Invalid(format!(
            "fabrication.mixed_panel: at most {MAX_PANEL_BOARDS} distinct boards per panel"
        )));
    }

    let max_x_nm = request
        .max_panel_x_nm
        .map(Nm::get)
        .unwrap_or(DEFAULT_MAX_PANEL_NM);
    let max_y_nm = request
        .max_panel_y_nm
        .map(Nm::get)
        .unwrap_or(DEFAULT_MAX_PANEL_NM);
    let rail_nm = request
        .rail_width_nm
        .map(Nm::get)
        .unwrap_or(DEFAULT_RAIL_WIDTH_NM)
        .max(DEFAULT_RAIL_WIDTH_NM);
    let router_bit_nm = request
        .router_bit_nm
        .map(Nm::get)
        .unwrap_or(DEFAULT_ROUTER_BIT_NM)
        .max(500_000);
    let vscore_clear_nm = request
        .vscore_clearance_nm
        .map(Nm::get)
        .unwrap_or(DEFAULT_VSCORE_CLEARANCE_NM);

    let mut project_map: BTreeMap<String, &Project> = BTreeMap::new();
    let mut board_refs: Vec<PanelBoardRef> = Vec::with_capacity(inputs.len());
    let mut board_hazards: Vec<MixedBoardHazard> = Vec::with_capacity(inputs.len());
    let mut item_specs: Vec<PackItemSpec> = Vec::new();
    let mut total_units = 0usize;

    for inp in inputs {
        if inp.id.is_empty() || inp.count == 0 {
            return Err(Error::Invalid(
                "fabrication.mixed_panel: every board must have a non-empty id and count >= 1"
                    .into(),
            ));
        }
        if project_map.insert(inp.id.to_owned(), inp.project).is_some() {
            return Err(Error::Invalid(format!(
                "fabrication.mixed_panel: duplicate board id '{}'",
                inp.id
            )));
        }
        super::representable(inp.project)?;
        let bounds = inp.project.board().bounds();
        let w_nm = Nm::from_mm_f64_rounded(bounds.size()[0])?.get();
        let h_nm = Nm::from_mm_f64_rounded(bounds.size()[1])?.get();
        if w_nm <= 0 || h_nm <= 0 {
            return Err(Error::Invalid(format!(
                "fabrication.mixed_panel: board '{}' outline has zero area",
                inp.id
            )));
        }
        total_units = total_units.saturating_add(inp.count as usize);
        if total_units > MAX_PANEL_SLOTS {
            return Err(Error::Invalid(format!(
                "fabrication.mixed_panel: total unit count exceeds {MAX_PANEL_SLOTS}"
            )));
        }

        let overhangs = panel::unit_overhangs(inp.project);
        let hazards =
            panel_suggest::analyze_edges(inp.project, bounds, &overhangs, vscore_clear_nm)?;
        let mut edge_ov = [0i64; 4]; // [N, S, E, W]
        let mut edge_forbid = [false; 4];
        for h in &hazards {
            let idx = edge_idx(h.edge);
            edge_ov[idx] = h.max_overhang_nm.get();
            edge_forbid[idx] = h.vscore_forbidden;
        }

        board_refs.push(PanelBoardRef {
            id: inp.id.to_owned(),
            project_path: inp.project_path.map(str::to_owned),
            title: inp.title.map(str::to_owned),
            prefix: Some(inp.prefix.to_owned()),
            width_nm: Nm::new(w_nm)?,
            height_nm: Nm::new(h_nm)?,
            count: inp.count,
        });
        board_hazards.push(MixedBoardHazard {
            board_id: inp.id.to_owned(),
            edge_hazards: hazards,
        });

        for copy in 0..inp.count {
            item_specs.push(PackItemSpec {
                board_id: inp.id.to_owned(),
                copy_index: copy,
                width_nm: w_nm,
                height_nm: h_nm,
                edge_overhang_nm: edge_ov,
                edge_vscore_forbidden: edge_forbid,
            });
        }
    }

    // Verify all participating boards share one compatible physical stackup
    // and mask/silkscreen configuration before packing (order-independent).
    let _ = resolve_mixed_panel_stackup(&project_map, project_map.keys().map(String::as_str))?;

    // Usable interior width (excluding left/right rails when present).
    let usable_w_nm = (max_x_nm - 2 * rail_nm).max(10_000_000);
    let usable_h_nm = (max_y_nm - 2 * rail_nm).max(10_000_000);

    // Evaluate multiple deterministic shelf-packing strategies:
    // 1. Grouped by board id (height desc) -> maximizes identical-height shelves & clean V-scores!
    // 2. Sorted by height desc -> classic Next-Fit Decreasing Height (NFDH) shelf packing.
    // 3. Sorted by width desc.
    // Plus testing optional 90° orientation normalization (tall vs wide) and 180° overhang flip.
    let orderings = [
        PackOrder::HeightDescGrouped,
        PackOrder::HeightDesc,
        PackOrder::WidthDesc,
    ];
    let orient_modes = if request.allow_rotation_90 {
        vec![
            OrientMode::Natural,
            OrientMode::Landscape,
            OrientMode::Portrait,
        ]
    } else {
        vec![OrientMode::Natural]
    };
    let rail_modes = [
        (PerimeterRails::top_bottom(Nm::new(rail_nm)?), true, false),
        (PerimeterRails::uniform(Nm::new(rail_nm)?), true, true),
    ];

    let mut best: Option<(i64, PanelSpec, ResolvedMixedPanel, Vec<String>)> = None;

    for order in orderings {
        for orient in &orient_modes {
            let Some(packed) = pack_shelves(
                &item_specs,
                order,
                *orient,
                usable_w_nm,
                router_bit_nm,
                request.prefer_method,
            ) else {
                continue;
            };

            for (rails, rails_tb, rails_lr) in rail_modes {
                let Ok(spec) = build_mixed_spec(
                    &board_refs,
                    &packed,
                    rails,
                    rails_tb,
                    rails_lr,
                    request.prefer_method,
                    &board_hazards,
                ) else {
                    continue;
                };
                let Ok(resolved) = ResolvedMixedPanel::resolve(
                    &project_map,
                    &spec,
                    vscore_clear_nm,
                    router_bit_nm,
                ) else {
                    continue;
                };
                let report = check_mixed_resolved(
                    &project_map,
                    &spec,
                    &resolved,
                    vscore_clear_nm,
                    router_bit_nm,
                );
                let pw_nm = (resolved.panel_bounds.width() * 1e6).round() as i64;
                let ph_nm = (resolved.panel_bounds.height() * 1e6).round() as i64;
                let fits = pw_nm <= max_x_nm + 1000 && ph_nm <= max_y_nm + 1000;
                let util = i64::from(resolved.utilization_ppm());
                let passed_bonus = if report.passed() { 20_000_000i64 } else { 0 };
                let fits_bonus = if fits { 10_000_000i64 } else { 0 };
                // Prefer fewer findings, higher area utilization, and clean V-scores where safe.
                let vscore_bonus = (resolved.vscores.len() as i64) * 25_000;
                let overshoot_penalty =
                    ((pw_nm - max_x_nm).max(0) + (ph_nm - max_y_nm).max(0)) / 1000;
                let score = passed_bonus + fits_bonus + util + vscore_bonus
                    - (report.findings.len() as i64) * 2_000_000
                    - overshoot_penalty;
                let findings: Vec<String> =
                    report.findings.iter().map(|f| f.message.clone()).collect();

                if best.as_ref().is_none_or(|(b, _, _, _)| score > *b) {
                    best = Some((score, spec, resolved, findings));
                }
            }
        }
    }

    let _ = usable_h_nm;
    let (_, mut spec, resolved, check_findings) = best.ok_or_else(|| {
        Error::Invalid("fabrication.mixed_panel: unable to pack boards into a valid panel".into())
    })?;
    let util_ppm = resolved.utilization_ppm();
    if let Some(ref mut rat) = spec.rationale {
        rat.utilization_ppm = util_ppm;
    }

    Ok(MixedPanelSuggestion {
        panel_width_nm: Nm::from_mm_f64_rounded(resolved.panel_bounds.width())?,
        panel_height_nm: Nm::from_mm_f64_rounded(resolved.panel_bounds.height())?,
        unit_count: resolved.slots.len(),
        distinct_boards: resolved.boards.len(),
        utilization_ppm: util_ppm,
        spec,
        resolved,
        board_hazards,
        check_findings,
    })
}

/// Run all `fabcheck::panel` manufacturability checks across ALL distinct
/// boards in a [`ResolvedMixedPanel`].
pub fn check_mixed_resolved(
    boards: &BTreeMap<String, &Project>,
    spec: &PanelSpec,
    resolved: &ResolvedMixedPanel,
    vscore_clearance_nm: i64,
    router_bit_nm: i64,
) -> PanelCheckReport {
    let mut config = PanelRuleConfig {
        vscore_copper_clearance_mm: vscore_clearance_nm as f64 / 1e6,
        router_bit_mm: router_bit_nm as f64 / 1e6,
        ..PanelRuleConfig::default()
    };
    // Inherit tightest fabricator limits if any board specifies a profile.
    for project in boards.values() {
        if let Some(limits) = project
            .rules
            .profile
            .as_ref()
            .and_then(|p| p.panel.as_ref())
        {
            let vsc = limits.vscore_copper_clearance_nm.to_mm_f64();
            config.vscore_copper_clearance_mm = config.vscore_copper_clearance_mm.max(vsc);
            let rb = limits.router_bit_dia_nm.to_mm_f64();
            config.router_bit_mm = config.router_bit_mm.max(rb);
            let mr = limits.min_rail_width_nm.to_mm_f64();
            config.min_rail_width_mm =
                Some(config.min_rail_width_mm.map_or(mr, |prev| prev.max(mr)));
        }
    }

    let mut unit_copper_by_board: BTreeMap<String, Vec<Bounds>> = BTreeMap::new();
    for (bid, project) in boards {
        unit_copper_by_board.insert(bid.clone(), panel::collect_unit_copper_boxes(project));
    }

    let mut copper_boxes = Vec::new();
    for slot in &resolved.slots {
        let Some(unit_cu) = unit_copper_by_board.get(&slot.board_id) else {
            continue;
        };
        for cu in unit_cu {
            let corners = [
                [cu.min[0], cu.min[1]],
                [cu.max[0], cu.min[1]],
                [cu.max[0], cu.max[1]],
                [cu.min[0], cu.max[1]],
            ]
            .map(|p| slot.transform.apply(p));
            if let Some(b) = Bounds::of(corners) {
                copper_boxes.push(Box2 {
                    min: b.min,
                    max: b.max,
                });
            }
        }
    }

    let mouse_bite = if !resolved.mouse_bite_holes.is_empty() || !resolved.routed_slots.is_empty() {
        let mb = spec.mouse_bite_spec().unwrap_or_default();
        Some(MouseBiteParams {
            hole_dia_mm: mb.hole_dia_nm.to_mm_f64(),
            pitch_mm: mb.pitch_nm.to_mm_f64(),
            hole_count: mb.hole_count,
            tab_width_mm: mb.tab_width_nm.to_mm_f64(),
            inter_board_gap_mm: resolved.inter_board_gap_mm,
        })
    } else {
        None
    };

    let input = PanelCheckInput {
        panel_bounds: resolved.panel_bounds,
        rails_mm: resolved.rails_mm,
        slots: resolved
            .slots
            .iter()
            .map(|s| PanelSlotBox {
                slot_index: s.index,
                label: s.label.clone(),
                outline: s.box_mm,
            })
            .collect(),
        copper_boxes,
        vscores: resolved
            .vscores
            .iter()
            .map(|v| VScoreSegment {
                from: v.from,
                to: v.to,
            })
            .collect(),
        mouse_bite,
        tooling_holes: resolved
            .tooling_holes
            .iter()
            .filter_map(|h| match h.feature {
                HoleFeature::Round { at, diameter } => Some(ToolingHoleCheck {
                    at,
                    diameter_mm: diameter,
                }),
                HoleFeature::Slot { .. } | HoleFeature::Rect { .. } => None,
            })
            .collect(),
        fiducials: resolved
            .fiducials
            .iter()
            .map(|f| FiducialCheck {
                at: f.at,
                pad_dia_mm: f.pad_dia_mm,
                mask_dia_mm: f.mask_dia_mm,
            })
            .collect(),
        overhangs: resolved.panel_overhangs.clone(),
        config,
    };
    fc_panel::check_panel(&input)
}

/// All drill holes of a mixed-board panel: every distinct board's unit holes
/// transformed into each of its slots, plus panel tooling & mouse-bite NPTHs.
pub fn mixed_panel_holes(
    boards: &BTreeMap<String, &Project>,
    resolved: &ResolvedMixedPanel,
) -> Vec<DrillHole> {
    mixed_panel_span_holes(boards, resolved)
        .into_iter()
        .map(|item| item.hole)
        .collect()
}

/// All drill holes of a mixed-board panel paired with their physical copper
/// layer span: every distinct board's spanned unit holes transformed into each
/// of its slots, plus panel tooling & mouse-bite NPTHs (`ViaSpan::Through`).
pub fn mixed_panel_span_holes(
    boards: &BTreeMap<String, &Project>,
    resolved: &ResolvedMixedPanel,
) -> Vec<drill::SpanDrillHole> {
    let mut unit_holes: BTreeMap<&str, Vec<drill::SpanDrillHole>> = BTreeMap::new();
    for (bid, project) in boards {
        unit_holes.insert(bid.as_str(), drill::span_holes(project));
    }
    let mut out = Vec::new();
    for slot in &resolved.slots {
        let Some(holes) = unit_holes.get(slot.board_id.as_str()) else {
            continue;
        };
        for item in holes {
            let feature = match item.hole.feature {
                HoleFeature::Round { at, diameter } => HoleFeature::Round {
                    at: slot.transform.apply(at),
                    diameter,
                },
                HoleFeature::Slot { from, to, width } => HoleFeature::Slot {
                    from: slot.transform.apply(from),
                    to: slot.transform.apply(to),
                    width,
                },
                HoleFeature::Rect {
                    at,
                    size,
                    rotation_deg,
                } => {
                    let center = slot.transform.apply(at);
                    let (c, s) = crate::geometry::cos_sin(rotation_deg);
                    let axis_end = slot.transform.apply([at[0] + c, at[1] + s]);
                    let rot = (axis_end[1] - center[1])
                        .atan2(axis_end[0] - center[0])
                        .to_degrees()
                        .rem_euclid(180.0);
                    HoleFeature::Rect {
                        at: center,
                        size,
                        rotation_deg: rot,
                    }
                }
            };
            out.push(drill::SpanDrillHole {
                hole: DrillHole {
                    feature,
                    plated: item.hole.plated,
                    function: item.hole.function,
                    fill: item.hole.fill,
                    net: item.hole.net,
                    component: item.hole.component,
                    pad: item.hole.pad.clone(),
                },
                span: item.span,
            });
        }
    }
    for hole in resolved
        .tooling_holes
        .iter()
        .chain(&resolved.mouse_bite_holes)
    {
        out.push(drill::SpanDrillHole {
            hole: hole.clone(),
            span: crate::model::ViaSpan::Through,
        });
    }
    out
}

/// Whether any board participating in `resolved` contains blind, buried, or
/// laser microvia drill spans.
pub fn has_non_through_vias(
    boards: &BTreeMap<String, &Project>,
    resolved: &ResolvedMixedPanel,
) -> bool {
    resolved
        .boards
        .keys()
        .filter_map(|bid| boards.get(bid).copied())
        .any(drill::has_non_through_vias)
}

/// Emit `{stem}-vscore.gbr` for a mixed-board panel when V-score lines exist.
pub fn mixed_vscore_gerber(
    resolved: &ResolvedMixedPanel,
    identity: &Identity,
    options: &FabricationOptions,
    stem: &str,
) -> Result<Option<FabFile>> {
    if resolved.vscores.is_empty() {
        return Ok(None);
    }
    let mut attributes = super::artwork::common_attributes(identity, options);
    attributes.push(("FileFunction", "Other,VScore".into()));
    attributes.push(("FilePolarity", "Positive".into()));
    let mut w = Writer::new(&attributes);
    let pen = w.aperture(Aperture::circle(panel::VSCORE_PEN_MM)?, None);
    for line in &resolved.vscores {
        w.stroke(pen, line.from, &[Seg::Line(line.to)])?;
    }
    Ok(Some(FabFile {
        name: format!("{stem}-vscore.gbr"),
        group: FileGroup::Gerber,
        description: "Mixed-board panel V-score cut lines".into(),
        bytes: w.finish()?,
    }))
}

/// Emit `{stem}-rout.gbr` for a mixed-board panel when routed separation slots exist.
pub fn mixed_rout_gerber(
    resolved: &ResolvedMixedPanel,
    identity: &Identity,
    options: &FabricationOptions,
    stem: &str,
) -> Result<Option<FabFile>> {
    if resolved.routed_slots.is_empty() {
        return Ok(None);
    }
    let mut attributes = super::artwork::common_attributes(identity, options);
    attributes.push(("FileFunction", "Other,Routing".into()));
    attributes.push(("FilePolarity", "Positive".into()));
    let mut w = Writer::new(&attributes);
    for slot in &resolved.routed_slots {
        let pen = w.aperture(Aperture::circle(slot.width_mm.max(0.1))?, Some("Profile"));
        w.stroke(pen, slot.from, &[Seg::Line(slot.to)])?;
    }
    Ok(Some(FabFile {
        name: format!("{stem}-rout.gbr"),
        group: FileGroup::Gerber,
        description: "Mixed-board panel routed separation channels".into(),
        bytes: w.finish()?,
    }))
}

/// Unified panel pick-and-place (`CPL`) rows across ALL distinct boards with
/// panel-frame coordinates, composed rotations, and disambiguated designators
/// (`B1:U1`, `B2:J1`, or `B1_1:U1` when multiple copies of a board exist).
pub fn mixed_panel_placement_rows(
    boards: &BTreeMap<String, &Project>,
    resolved: &ResolvedMixedPanel,
    convention: &PlacementConvention,
) -> Result<Vec<PlacementRow>> {
    convention.validate()?;
    let unit_conv = PlacementConvention {
        origin: PlacementOrigin::BoardOrigin,
        bottom: BottomRotation::ViewedFromTop,
        mirror_bottom_x: false,
        rotation_offsets: convention.rotation_offsets.clone(),
    };
    let mut unit_rows_by_board: BTreeMap<&str, Vec<PlacementRow>> = BTreeMap::new();
    for (bid, project) in boards {
        unit_rows_by_board.insert(bid.as_str(), assembly::rows(project, &unit_conv)?);
    }
    let origin = panel::panel_placement_origin(resolved.panel_bounds.min, convention);

    let mut out = Vec::new();
    for slot in &resolved.slots {
        let Some(unit_rows) = unit_rows_by_board.get(slot.board_id.as_str()) else {
            continue;
        };
        for row in unit_rows {
            out.push(panel::transform_panel_placement_row(
                row,
                &slot.transform,
                slot.rotation_deg,
                origin,
                convention,
                slot.disambiguate(&row.designator),
            ));
        }
    }
    Ok(out)
}

/// Unified panel assembly CSV files: top/bottom pick-and-place (`CPL`) +
/// unified grouped BOM + per-instance BOM.
pub fn mixed_panel_assembly_files(
    boards: &BTreeMap<String, &Project>,
    resolved: &ResolvedMixedPanel,
    options: &FabricationOptions,
    stem: &str,
) -> Result<Vec<FabFile>> {
    let rows = mixed_panel_placement_rows(boards, resolved, &options.placement)?;
    let mut out = Vec::new();
    for (side, suffix, description) in [
        (
            Layer::Top,
            "pos-top",
            "Mixed-board panel pick-and-place, top side",
        ),
        (
            Layer::Bottom,
            "pos-bottom",
            "Mixed-board panel pick-and-place, bottom side",
        ),
    ] {
        let side_rows: Vec<PlacementRow> =
            rows.iter().filter(|r| r.side == side).cloned().collect();
        if side_rows.is_empty() {
            continue;
        }
        out.push(FabFile {
            name: format!("{stem}-{suffix}.csv"),
            group: FileGroup::Assembly,
            description: description.into(),
            bytes: assembly::placement_csv(&side_rows).into_bytes(),
        });
    }
    out.push(FabFile {
        name: format!("{stem}-bom.csv"),
        group: FileGroup::Assembly,
        description: "Mixed-board panel bill of materials, unified across all boards".into(),
        bytes: mixed_panel_bom_csv(boards, resolved)?.into_bytes(),
    });
    out.push(FabFile {
        name: format!("{stem}-bom-parts.csv"),
        group: FileGroup::Assembly,
        description: "Mixed-board panel bill of materials, one row per placed part".into(),
        bytes: mixed_panel_bom_parts_csv(boards, resolved)?.into_bytes(),
    });
    Ok(out)
}

fn csv_record(out: &mut String, fields: &[&str]) {
    let quoted: Vec<String> = fields.iter().map(|f| assembly::csv_field(f)).collect();
    out.push_str(&quoted.join(","));
    out.push('\n');
}

/// Unified grouped BOM CSV across all distinct boards on the panel, rolling up
/// identical `(Value, Package, Manufacturer, MPN)` lines with disambiguated
/// designators (`B1:R1`, `B2:R1`).
pub fn mixed_panel_bom_csv(
    boards: &BTreeMap<String, &Project>,
    resolved: &ResolvedMixedPanel,
) -> Result<String> {
    #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct BomKey {
        mpn: String,
        manufacturer: String,
        value: String,
        package: String,
        status: String,
    }
    let mut grouped: BTreeMap<BomKey, Vec<String>> = BTreeMap::new();
    for slot in &resolved.slots {
        let Some(project) = boards.get(&slot.board_id).copied() else {
            continue;
        };
        let report = completeness::bom(project)?;
        for line in report.lines.iter().filter(|l| l.fitted) {
            let value = match line.instances.first().and_then(|id| project.instance(*id)) {
                Some(first) => assembly::instance_value(
                    project,
                    first,
                    &completeness::assembly(project, first),
                )?,
                None => String::new(),
            };
            let pkg = line
                .instances
                .first()
                .and_then(|id| project.instance(*id))
                .and_then(|i| assembly::package_name(project, i))
                .unwrap_or_default();
            let status = match line.state {
                completeness::PurchasingState::Resolved => "resolved",
                completeness::PurchasingState::Unresolved => "unresolved",
                completeness::PurchasingState::NoPart => "no part",
            };
            let key = BomKey {
                mpn: line.mpn.clone().unwrap_or_default(),
                manufacturer: line.manufacturer.clone().unwrap_or_default(),
                value,
                package: pkg,
                status: status.to_owned(),
            };
            let entry = grouped.entry(key).or_default();
            for d in &line.designators {
                entry.push(slot.disambiguate(d));
            }
        }
    }

    let mut out = String::new();
    csv_record(
        &mut out,
        &[
            "Line",
            "Quantity",
            "Designators",
            "Value",
            "Package",
            "Manufacturer",
            "MPN",
            "Status",
        ],
    );
    for (k, (key, designators)) in grouped.into_iter().enumerate() {
        csv_record(
            &mut out,
            &[
                &(k + 1).to_string(),
                &designators.len().to_string(),
                &designators.join(" "),
                &key.value,
                &key.package,
                &key.manufacturer,
                &key.mpn,
                &key.status,
            ],
        );
    }
    Ok(out)
}

/// Per-instance BOM CSV across all distinct boards on the panel.
pub fn mixed_panel_bom_parts_csv(
    boards: &BTreeMap<String, &Project>,
    resolved: &ResolvedMixedPanel,
) -> Result<String> {
    let mut out = String::new();
    csv_record(
        &mut out,
        &[
            "Board",
            "Designator",
            "Value",
            "Package",
            "Manufacturer",
            "MPN",
            "Fitted",
        ],
    );
    for slot in &resolved.slots {
        let Some(project) = boards.get(&slot.board_id).copied() else {
            continue;
        };
        let mut insts: Vec<&crate::model::ComponentInstance> = project
            .instances
            .iter()
            .filter(|i| instances::on_bom(&project.library, i))
            .collect();
        insts.sort_by(|a, b| {
            instances::designator_key(&a.designator)
                .cmp(&instances::designator_key(&b.designator))
                .then_with(|| a.id.cmp(&b.id))
        });
        for inst in insts {
            let decision = completeness::assembly(project, inst);
            let value = assembly::instance_value(project, inst, &decision)?;
            let des = slot.disambiguate(&inst.designator);
            csv_record(
                &mut out,
                &[
                    &slot.board_id,
                    &des,
                    &value,
                    &assembly::package_name(project, inst).unwrap_or_default(),
                    decision.purchase.manufacturer.as_deref().unwrap_or(""),
                    decision.purchase.mpn.as_deref().unwrap_or(""),
                    if decision.populated() { "yes" } else { "no" },
                ],
            );
        }
    }
    Ok(out)
}

/// Generate the complete manufacturing file set for a mixed-board panel:
/// merged Gerber X2 layers (copper, mask, paste, legend, profile, vscore, rout),
/// unified (and per-span when HDI vias exist) Excellon drills, unified panel
/// CPL & BOM, and (when `options.outputs.odb`) a native multi-step ODB++ v8.1
/// `.tgz` archive with `STEP-REPEAT` matrix entries.
pub fn generate_mixed_panel(
    boards: &BTreeMap<String, &Project>,
    resolved: &ResolvedMixedPanel,
    options: &FabricationOptions,
    stem: &str,
) -> Result<Vec<FabFile>> {
    let identity = Identity {
        name: stem.to_owned(),
        guid: format!("mixed-panel-{stem}"),
        revision: "1".into(),
    };
    generate_mixed_panel_with_identity(boards, resolved, &identity, options, stem)
}

/// Generate a complete, release-identified mixed-board panel set (all Gerber,
/// per-span Excellon, assembly CSV, optional ODB++, and `{stem}-panel-spec.json`)
/// with a deterministic content-derived [`Identity`] computed over every
/// delivered file written without self-identifying fields.
pub fn generate_mixed_panel_set(
    boards: &BTreeMap<String, &Project>,
    resolved: &ResolvedMixedPanel,
    spec: &PanelSpec,
    options: &FabricationOptions,
    stem: &str,
) -> Result<(Identity, Vec<FabFile>)> {
    super::ReleasePlan::resolve(super::ReleaseKind::MixedPanel, options.outputs)?;
    let spec_file = panel_spec_file(spec, stem)?;
    let unnamed = Identity {
        name: stem.to_owned(),
        ..Identity::default()
    };
    let undated = FabricationOptions {
        creation_date: None,
        ..options.clone()
    };
    let undated_files =
        generate_mixed_panel_with_identity(boards, resolved, &unnamed, &undated, stem)?;
    let digest = super::release_digest(undated_files.iter().chain(std::iter::once(&spec_file)));
    let identity = Identity {
        name: stem.to_owned(),
        guid: crate::model::production::guid_of(&digest),
        revision: digest.iter().take(8).map(|b| format!("{b:02x}")).collect(),
    };
    let mut files = generate_mixed_panel_with_identity(boards, resolved, &identity, options, stem)?;
    files.push(spec_file);
    Ok((identity, files))
}

fn panel_spec_file(spec: &PanelSpec, stem: &str) -> Result<FabFile> {
    let mut bytes = serde_json::to_vec_pretty(spec).map_err(|e| {
        Error::Invalid(format!(
            "fabrication.mixed_panel: serialize panel spec: {e}"
        ))
    })?;
    bytes.push(b'\n');
    Ok(FabFile {
        name: format!("{stem}-panel-spec.json"),
        group: FileGroup::Job,
        description: "Mixed-board panel specification".into(),
        bytes,
    })
}

fn generate_mixed_panel_with_identity(
    boards: &BTreeMap<String, &Project>,
    resolved: &ResolvedMixedPanel,
    identity: &Identity,
    options: &FabricationOptions,
    stem: &str,
) -> Result<Vec<FabFile>> {
    super::ReleasePlan::resolve(super::ReleaseKind::MixedPanel, options.outputs)?;
    let stackup = resolve_mixed_panel_stackup(boards, resolved.boards.keys().map(String::as_str))?;
    let drill_ref_project = resolved
        .boards
        .keys()
        .find_map(|bid| boards.get(bid).copied())
        .ok_or_else(|| {
            Error::Invalid("fabrication.mixed_panel: no boards in resolved panel".into())
        })?;

    let mut files = Vec::new();
    if options.outputs.gerber {
        files.extend(super::artwork::layers_mixed_panel(
            &stackup, boards, resolved, identity, options, stem,
        )?);
    }
    if options.outputs.drill {
        files.extend(super::excellon::files_mixed_panel(
            drill_ref_project,
            boards,
            resolved,
            identity,
            options,
            stem,
        )?);
    }
    if options.outputs.assembly {
        files.extend(mixed_panel_assembly_files(boards, resolved, options, stem)?);
    }
    if options.outputs.odb {
        files.push(super::odb::mixed_panel_archive_file(
            &stackup, boards, resolved, identity, options, stem,
        )?);
    }
    Ok(files)
}

/// Order-independent physical stackup resolved across every participating board
/// in a mixed-board panel.
///
/// All boards on one shared fabrication panel must agree on copper layer count,
/// copper foil weights/thicknesses, dielectric construction & total board
/// thickness, and top/bottom solder-mask & silkscreen presence flags.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedMixedPanelStackup {
    pub copper_layers: Vec<crate::model::CopperLayer>,
    pub thickness_mm: f64,
    pub mask_top: bool,
    pub mask_bottom: bool,
    pub silkscreen_top: bool,
    pub silkscreen_bottom: bool,
    pub pad_finish: crate::model::PadFinish,
}

/// Resolve and validate one shared physical stackup across all `board_ids` in
/// `boards`.
///
/// The check is strictly order-independent: permuting board IDs or `BTreeMap`
/// key order produces the exact same resolved stackup or identical refusal.
pub fn resolve_mixed_panel_stackup<'a>(
    boards: &BTreeMap<String, &'a Project>,
    board_ids: impl IntoIterator<Item = &'a str>,
) -> Result<ResolvedMixedPanelStackup> {
    let mut participating: Vec<&Project> = Vec::new();
    for bid in board_ids {
        let project = boards.get(bid).copied().ok_or_else(|| {
            Error::Invalid(format!(
                "fabrication.mixed_panel: missing project for board '{bid}'"
            ))
        })?;
        participating.push(project);
    }
    let Some(&first) = participating.first() else {
        return Err(Error::Invalid(
            "fabrication.mixed_panel: no boards in resolved panel".into(),
        ));
    };

    // 1. Copper layer count (sorted distinct counts -> order-independent).
    let layer_counts: BTreeSet<usize> = participating
        .iter()
        .map(|p| p.stackup.copper.len())
        .collect();
    if layer_counts.len() > 1 {
        let counts: Vec<String> = layer_counts.iter().map(ToString::to_string).collect();
        return Err(Error::Invalid(format!(
            "fabrication.mixed_panel.stackup_mismatch: participating boards have incompatible copper layer counts ({})",
            counts.join(" vs "),
        )));
    }

    // 2. Copper foil thicknesses / weights.
    let foil_profiles: BTreeSet<Vec<i64>> = participating
        .iter()
        .map(|p| {
            p.stackup
                .copper
                .iter()
                .map(|c| c.thickness_nm.get())
                .collect()
        })
        .collect();
    if foil_profiles.len() > 1 {
        return Err(Error::Invalid(
            "fabrication.mixed_panel.stackup_mismatch: participating boards have incompatible copper foil weights"
                .into(),
        ));
    }

    // 3. Total board thickness and full dielectric stackup construction.
    let mut min_thick = f64::INFINITY;
    let mut max_thick = f64::NEG_INFINITY;
    for p in &participating {
        let t = p.stackup.thickness_mm();
        min_thick = min_thick.min(t);
        max_thick = max_thick.max(t);
    }
    if (max_thick - min_thick).abs() > 1e-4 {
        return Err(Error::Invalid(format!(
            "fabrication.mixed_panel.stackup_mismatch: participating boards have incompatible total board thickness ({min_thick:.3} mm vs {max_thick:.3} mm)"
        )));
    }
    if !participating
        .windows(2)
        .all(|w| w[0].stackup.same_layers(&w[1].stackup))
    {
        return Err(Error::Invalid(
            "fabrication.mixed_panel.stackup_mismatch: participating boards have incompatible dielectric stackup construction"
                .into(),
        ));
    }

    // 4. Solder mask and silkscreen presence flags (order-independent).
    let check_flag = |flag_name: &str, f: fn(&Project) -> bool| -> Result<bool> {
        let any_on = participating.iter().any(|p| f(p));
        let all_on = participating.iter().all(|p| f(p));
        if any_on != all_on {
            return Err(Error::Invalid(format!(
                "fabrication.mixed_panel.stackup_mismatch: participating boards disagree on {flag_name}"
            )));
        }
        Ok(all_on)
    };
    let mask_top = check_flag("top solder mask (mask_top)", |p| p.stackup.mask_top)?;
    let mask_bottom = check_flag("bottom solder mask (mask_bottom)", |p| {
        p.stackup.mask_bottom
    })?;
    let silkscreen_top = check_flag("top silkscreen (silkscreen_top)", |p| {
        p.stackup.silkscreen_top
    })?;
    let silkscreen_bottom = check_flag("bottom silkscreen (silkscreen_bottom)", |p| {
        p.stackup.silkscreen_bottom
    })?;

    // 5. Board fabrication finish & colours (order-independent).
    let pad_finishes: BTreeSet<&str> = participating
        .iter()
        .map(|p| p.fabrication.pad_finish.label())
        .collect();
    if pad_finishes.len() > 1 {
        let joined: Vec<&str> = pad_finishes.into_iter().collect();
        return Err(Error::Invalid(format!(
            "fabrication.mixed_panel.stackup_mismatch: participating boards disagree on surface pad finish ({})",
            joined.join(" vs "),
        )));
    }
    if mask_top || mask_bottom {
        let mask_colours: BTreeSet<&str> = participating
            .iter()
            .map(|p| p.fabrication.mask_colour.label())
            .collect();
        if mask_colours.len() > 1 {
            let joined: Vec<&str> = mask_colours.into_iter().collect();
            return Err(Error::Invalid(format!(
                "fabrication.mixed_panel.stackup_mismatch: participating boards disagree on solder mask colour ({})",
                joined.join(" vs "),
            )));
        }
        let mask_finishes: BTreeSet<&str> = participating
            .iter()
            .map(|p| p.fabrication.mask_finish.label())
            .collect();
        if mask_finishes.len() > 1 {
            let joined: Vec<&str> = mask_finishes.into_iter().collect();
            return Err(Error::Invalid(format!(
                "fabrication.mixed_panel.stackup_mismatch: participating boards disagree on solder mask finish ({})",
                joined.join(" vs "),
            )));
        }
    }
    if silkscreen_top || silkscreen_bottom {
        let silk_colours: BTreeSet<&str> = participating
            .iter()
            .map(|p| p.fabrication.silkscreen_colour.label())
            .collect();
        if silk_colours.len() > 1 {
            let joined: Vec<&str> = silk_colours.into_iter().collect();
            return Err(Error::Invalid(format!(
                "fabrication.mixed_panel.stackup_mismatch: participating boards disagree on silkscreen colour ({})",
                joined.join(" vs "),
            )));
        }
    }

    // 6. Fab profile agreement (order-independent; all `None` matches).
    let profiles: BTreeSet<Option<(&str, &str)>> = participating
        .iter()
        .map(|p| {
            p.rules
                .profile
                .as_ref()
                .map(|prof| (prof.id.as_str(), prof.name.as_str()))
        })
        .collect();
    if profiles.len() > 1 {
        let joined: Vec<String> = profiles
            .into_iter()
            .map(|entry| match entry {
                Some((id, name)) => format!("{name} ({id})"),
                None => "none".to_owned(),
            })
            .collect();
        return Err(Error::Invalid(format!(
            "fabrication.mixed_panel.stackup_mismatch: participating boards disagree on fab profile ({})",
            joined.join(" vs "),
        )));
    }

    Ok(ResolvedMixedPanelStackup {
        copper_layers: first.stackup.layers(),
        thickness_mm: first.stackup.thickness_mm(),
        mask_top,
        mask_bottom,
        silkscreen_top,
        silkscreen_bottom,
        pad_finish: first.fabrication.pad_finish,
    })
}

// ---------------------------------------------------------------------------
// Internal shelf-packing & V-score / routing geometry helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct PackItemSpec {
    board_id: String,
    copy_index: u32,
    width_nm: i64,
    height_nm: i64,
    /// Overhang past unit [N, S, E, W] edges in nm.
    edge_overhang_nm: [i64; 4],
    /// Whether V-score is forbidden along unit [N, S, E, W] edges.
    edge_vscore_forbidden: [bool; 4],
}

#[derive(Clone, Copy, Debug)]
enum PackOrder {
    HeightDescGrouped,
    HeightDesc,
    WidthDesc,
}

#[derive(Clone, Copy, Debug)]
enum OrientMode {
    Natural,
    Landscape,
    Portrait,
}

#[derive(Clone, Debug)]
struct OrientedItem {
    board_id: String,
    width_nm: i64,
    height_nm: i64,
    rotation_deg: u16,
    /// Overhang in placed panel orientation [N, S, E, W], nm.
    ov_nm: [i64; 4],
    /// V-score forbidden in placed panel orientation [N, S, E, W].
    forbid: [bool; 4],
}

#[derive(Clone, Debug)]
struct PackedSlot {
    board_id: String,
    origin_x_nm: i64,
    origin_y_nm: i64,
    width_nm: i64,
    height_nm: i64,
    rotation_deg: u16,
}

#[derive(Clone, Debug)]
struct PackedLayout {
    slots: Vec<PackedSlot>,
    any_routed_gap: bool,
    any_vscore_seam: bool,
}

fn edge_idx(e: PanelEdge) -> usize {
    match e {
        PanelEdge::North => 0,
        PanelEdge::South => 1,
        PanelEdge::East => 2,
        PanelEdge::West => 3,
    }
}

fn orient_item(spec: &PackItemSpec, mode: OrientMode) -> OrientedItem {
    let mut rot = match mode {
        OrientMode::Natural => 0u16,
        OrientMode::Landscape => {
            if spec.height_nm > spec.width_nm {
                90
            } else {
                0
            }
        }
        OrientMode::Portrait => {
            if spec.width_nm > spec.height_nm {
                90
            } else {
                0
            }
        }
    };
    let (mut ov, mut forbid) =
        rotate_edge_arrays(spec.edge_overhang_nm, spec.edge_vscore_forbidden, rot);
    // If overhang is only on the west side (left) and east is clear, prefer
    // flipping 180° when it reduces collisions; here we keep deterministic 0°/90°
    // unless south overhangs and north is clear (flipping puts overhang at top
    // edge of top shelf if needed).
    if ov[1] > 0 && ov[0] == 0 && ov[2] == 0 && ov[3] == 0 {
        // Flip 180° so single south overhang faces north (clear into top gap).
        rot = (rot + 180) % 360;
        let pair = rotate_edge_arrays(spec.edge_overhang_nm, spec.edge_vscore_forbidden, rot);
        ov = pair.0;
        forbid = pair.1;
    }
    let (w, h) = if rot == 90 || rot == 270 {
        (spec.height_nm, spec.width_nm)
    } else {
        (spec.width_nm, spec.height_nm)
    };
    OrientedItem {
        board_id: spec.board_id.clone(),
        width_nm: w,
        height_nm: h,
        rotation_deg: rot,
        ov_nm: ov,
        forbid,
    }
}

fn rotate_edge_arrays(
    unit_ov: [i64; 4],
    unit_forbid: [bool; 4],
    rot_deg: u16,
) -> ([i64; 4], [bool; 4]) {
    let mut ov = [0i64; 4];
    let mut forbid = [false; 4];
    for unit_edge in [
        PanelEdge::North,
        PanelEdge::South,
        PanelEdge::East,
        PanelEdge::West,
    ] {
        let placed = unit_edge.rotated_ccw(rot_deg);
        let ui = edge_idx(unit_edge);
        let pi = edge_idx(placed);
        ov[pi] = unit_ov[ui];
        forbid[pi] = unit_forbid[ui];
    }
    (ov, forbid)
}

fn pack_shelves(
    specs: &[PackItemSpec],
    order: PackOrder,
    orient: OrientMode,
    max_width_nm: i64,
    router_bit_nm: i64,
    prefer: DepanelPreference,
) -> Option<PackedLayout> {
    let mut items: Vec<(OrientedItem, u32)> = specs
        .iter()
        .map(|s| (orient_item(s, orient), s.copy_index))
        .collect();

    match order {
        PackOrder::HeightDescGrouped => {
            items.sort_by(|a, b| {
                b.0.height_nm
                    .cmp(&a.0.height_nm)
                    .then_with(|| a.0.board_id.cmp(&b.0.board_id))
                    .then_with(|| a.1.cmp(&b.1))
            });
        }
        PackOrder::HeightDesc => {
            items.sort_by(|a, b| {
                b.0.height_nm
                    .cmp(&a.0.height_nm)
                    .then_with(|| b.0.width_nm.cmp(&a.0.width_nm))
                    .then_with(|| a.0.board_id.cmp(&b.0.board_id))
                    .then_with(|| a.1.cmp(&b.1))
            });
        }
        PackOrder::WidthDesc => {
            items.sort_by(|a, b| {
                b.0.width_nm
                    .cmp(&a.0.width_nm)
                    .then_with(|| b.0.height_nm.cmp(&a.0.height_nm))
                    .then_with(|| a.0.board_id.cmp(&b.0.board_id))
                    .then_with(|| a.1.cmp(&b.1))
            });
        }
    }

    let force_mouse_bite = matches!(prefer, DepanelPreference::MouseBite);

    struct Shelf {
        items: Vec<OrientedItem>,
        xs_nm: Vec<i64>,
        width_nm: i64,
        height_nm: i64,
        max_north_ov_nm: i64,
        max_south_ov_nm: i64,
        uniform_height: bool,
        north_vscore_ok: bool,
        south_vscore_ok: bool,
    }

    let mut shelves: Vec<Shelf> = Vec::new();
    let mut any_routed_gap = false;
    let mut any_vscore_seam = false;

    for (item, _) in items {
        let mut placed_on_shelf = false;
        for shelf in &mut shelves {
            let Some(prev) = shelf.items.last() else {
                continue;
            };
            // Determine horizontal gap between `prev` and `item`.
            let same_h = prev.height_nm == item.height_nm && shelf.uniform_height;
            let clear_v_seam = !force_mouse_bite
                && same_h
                && !prev.forbid[2]
                && !item.forbid[3]
                && prev.ov_nm[2] == 0
                && item.ov_nm[3] == 0;
            let gap_x = if clear_v_seam {
                // Only use 0-kerf vertical V-score inside a single-shelf panel
                // or when all shelves align; for general multi-shelf mixed
                // layouts, staggered vertical seams need router_bit gap!
                // We tentatively place at router_bit_nm if multi-shelf might stagger,
                // OR 0 if same board height & same width pattern — refined below!
                0
            } else {
                router_bit_nm.max(prev.ov_nm[2] + item.ov_nm[3] + OVERHANG_CHANNEL_MARGIN_NM)
            };
            let next_x = shelf.width_nm + gap_x;
            let next_w = next_x + item.width_nm;
            if next_w <= max_width_nm && item.height_nm <= shelf.height_nm {
                if gap_x > 0 {
                    any_routed_gap = true;
                }
                shelf.xs_nm.push(next_x);
                shelf.width_nm = next_w;
                if item.height_nm != shelf.height_nm {
                    shelf.uniform_height = false;
                    shelf.north_vscore_ok = false;
                }
                if item.forbid[0] || item.ov_nm[0] > 0 {
                    shelf.north_vscore_ok = false;
                }
                if item.forbid[1] || item.ov_nm[1] > 0 {
                    shelf.south_vscore_ok = false;
                }
                shelf.max_north_ov_nm = shelf.max_north_ov_nm.max(item.ov_nm[0]);
                shelf.max_south_ov_nm = shelf.max_south_ov_nm.max(item.ov_nm[1]);
                shelf.items.push(item.clone());
                placed_on_shelf = true;
                break;
            }
        }
        if !placed_on_shelf {
            // Start a new shelf!
            let start_x = item.ov_nm[3]; // leave clearance inside left edge if west overhangs
            shelves.push(Shelf {
                width_nm: start_x + item.width_nm,
                height_nm: item.height_nm,
                max_north_ov_nm: item.ov_nm[0],
                max_south_ov_nm: item.ov_nm[1],
                uniform_height: true,
                north_vscore_ok: !force_mouse_bite && !item.forbid[0] && item.ov_nm[0] == 0,
                south_vscore_ok: !force_mouse_bite && !item.forbid[1] && item.ov_nm[1] == 0,
                xs_nm: vec![start_x],
                items: vec![item],
            });
        }
    }

    if shelves.is_empty() {
        return None;
    }

    // Refine horizontal spacing inside each shelf: if there are multiple shelves
    // and an internal vertical boundary x on shelf `s` would slice through the
    // interior of a board on another shelf `t`, V-score cannot be used at that x,
    // so we MUST widen that horizontal seam to `router_bit_nm` for routing + mouse-bites!
    if shelves.len() > 1 {
        let mut changed = true;
        let mut iter = 0;
        while changed && iter < 4 {
            changed = false;
            iter += 1;
            // Collect all current slot X intervals across all shelves.
            let all_x_intervals: Vec<(usize, i64, i64)> = shelves
                .iter()
                .enumerate()
                .flat_map(|(si, sh)| {
                    sh.items
                        .iter()
                        .zip(&sh.xs_nm)
                        .map(move |(it, &x)| (si, x, x + it.width_nm))
                })
                .collect();

            for (si, shelf) in shelves.iter_mut().enumerate() {
                let mut cur_x = shelf.xs_nm.first().copied().unwrap_or(0);
                let mut new_xs = Vec::with_capacity(shelf.items.len());
                for (i, item) in shelf.items.iter().enumerate() {
                    if i > 0 {
                        let prev = &shelf.items[i - 1];
                        let cur_gap = shelf.xs_nm[i] - (shelf.xs_nm[i - 1] + prev.width_nm);
                        let seam_x = cur_x;
                        let cuts_other = all_x_intervals.iter().any(|&(osi, x0, x1)| {
                            osi != si && seam_x > x0 + 50_000 && seam_x < x1 - 50_000
                        });
                        let need_gap = if cuts_other || cur_gap > 0 {
                            cur_gap.max(router_bit_nm)
                        } else {
                            0
                        };
                        if need_gap > cur_gap {
                            changed = true;
                            any_routed_gap = true;
                        }
                        cur_x += need_gap;
                    }
                    new_xs.push(cur_x);
                    cur_x += item.width_nm;
                }
                shelf.xs_nm = new_xs;
                shelf.width_nm = cur_x;
            }
        }
    }

    // Stack shelves vertically with overhang- and V-score-aware Y gaps.
    let mut slots = Vec::new();
    let mut cur_y = shelves.first().map_or(0, |s| s.max_south_ov_nm);
    let mut max_right_nm = 0i64;

    for (si, shelf) in shelves.iter().enumerate() {
        if si > 0 {
            let prev = &shelves[si - 1];
            let can_vscore_h = !force_mouse_bite
                && prev.north_vscore_ok
                && shelf.south_vscore_ok
                && prev.uniform_height
                && prev.max_north_ov_nm == 0
                && shelf.max_south_ov_nm == 0;
            let gap_y = if can_vscore_h {
                any_vscore_seam = true;
                0
            } else {
                any_routed_gap = true;
                router_bit_nm
                    .max(prev.max_north_ov_nm + shelf.max_south_ov_nm + OVERHANG_CHANNEL_MARGIN_NM)
            };
            cur_y += gap_y;
        }
        for (item, &x) in shelf.items.iter().zip(&shelf.xs_nm) {
            slots.push(PackedSlot {
                board_id: item.board_id.clone(),
                origin_x_nm: x,
                origin_y_nm: cur_y,
                width_nm: item.width_nm,
                height_nm: item.height_nm,
                rotation_deg: item.rotation_deg,
            });
            max_right_nm = max_right_nm.max(x + item.width_nm + item.ov_nm[2]);
        }
        cur_y += shelf.height_nm;
    }

    let _ = shelves.last().map_or(0, |s| s.max_north_ov_nm);
    let _ = max_right_nm;
    Some(PackedLayout {
        slots,
        any_routed_gap,
        any_vscore_seam,
    })
}

fn build_mixed_spec(
    board_refs: &[PanelBoardRef],
    packed: &PackedLayout,
    rails: PerimeterRails,
    rails_tb: bool,
    rails_lr: bool,
    prefer: DepanelPreference,
    board_hazards: &[MixedBoardHazard],
) -> Result<PanelSpec> {
    let min_x = packed
        .slots
        .iter()
        .map(|s| s.origin_x_nm)
        .min()
        .unwrap_or(0);
    let min_y = packed
        .slots
        .iter()
        .map(|s| s.origin_y_nm)
        .min()
        .unwrap_or(0);
    let max_x = packed
        .slots
        .iter()
        .map(|s| s.origin_x_nm + s.width_nm)
        .max()
        .unwrap_or(0);
    let max_y = packed
        .slots
        .iter()
        .map(|s| s.origin_y_nm + s.height_nm)
        .max()
        .unwrap_or(0);

    let shift_x = rails.left_nm.get() - min_x;
    let shift_y = rails.bottom_nm.get() - min_y;
    let panel_w_nm = (max_x - min_x) + rails.left_nm.get() + rails.right_nm.get();
    let panel_h_nm = (max_y - min_y) + rails.bottom_nm.get() + rails.top_nm.get();

    let (tooling_holes, fiducials) =
        panel_suggest::place_rail_features(panel_w_nm, panel_h_nm, rails, rails_tb, rails_lr)?;

    let mut copy_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for s in &packed.slots {
        *copy_counts.entry(s.board_id.as_str()).or_insert(0) += 1;
    }
    let mut copy_idx: BTreeMap<&str, usize> = BTreeMap::new();
    let mut spec_slots = Vec::with_capacity(packed.slots.len());
    for s in &packed.slots {
        let prefix = board_refs
            .iter()
            .find(|b| b.id == s.board_id)
            .and_then(|b| b.prefix.as_deref())
            .unwrap_or(s.board_id.as_str());
        let idx = {
            let e = copy_idx.entry(s.board_id.as_str()).or_insert(0);
            *e += 1;
            *e
        };
        let label = if copy_counts.get(s.board_id.as_str()).copied().unwrap_or(1) <= 1 {
            prefix.to_owned()
        } else {
            format!("{prefix}_{idx}")
        };
        spec_slots.push(PanelSlot {
            board_id: Some(s.board_id.clone()),
            origin: PointNm::new(
                Nm::new(s.origin_x_nm + shift_x)?,
                Nm::new(s.origin_y_nm + shift_y)?,
            ),
            rotation_mdeg: crate::units::Angle::normalized(i64::from(s.rotation_deg) * 1_000),
            array: None,
            label: Some(label),
        });
    }

    let mb_default = MouseBiteSpec::default();
    let depanel = match prefer {
        DepanelPreference::MouseBite => DepanelMethod::MouseBite {
            hole_dia_nm: mb_default.hole_dia_nm,
            pitch_nm: mb_default.pitch_nm,
            hole_count: mb_default.hole_count,
            tab_width_nm: mb_default.tab_width_nm,
        },
        DepanelPreference::VScore if !packed.any_routed_gap => DepanelMethod::VScore,
        _ => {
            if packed.any_routed_gap || !packed.any_vscore_seam {
                DepanelMethod::Hybrid
            } else {
                DepanelMethod::VScore
            }
        }
    };

    let mut avoided = BTreeSet::new();
    let mut reasons = Vec::new();
    for bh in board_hazards {
        for h in &bh.edge_hazards {
            if h.vscore_forbidden {
                avoided.insert(h.edge);
                reasons.push(format!("{}: {}", bh.board_id, h.reason));
            }
        }
    }
    reasons.truncate(crate::model::panel::MAX_PANEL_REASONS);

    let summary = format!(
        "Mixed panel: {} distinct boards ({} units total, {:.1} x {:.1} mm)",
        board_refs.len(),
        spec_slots.len(),
        panel_w_nm as f64 / 1e6,
        panel_h_nm as f64 / 1e6
    );

    Ok(PanelSpec {
        layout: PanelLayout::Mixed { slots: spec_slots },
        depanel,
        rails,
        tooling_holes,
        fiducials,
        hybrid_mouse_bite: Some(mb_default),
        hybrid_vscore_horizontal: None,
        hybrid_vscore_vertical: None,
        boards: board_refs.to_vec(),
        rationale: Some(PanelRationale {
            summary,
            reasons,
            avoided_vscore_edges: avoided.into_iter().collect(),
            utilization_ppm: 0,
        }),
    })
}

fn project_mixed_overhangs(
    slots: &[ResolvedMixedSlot],
    board_meta: &BTreeMap<String, ResolvedBoardMeta>,
) -> Vec<PanelOverhang> {
    let mut out = Vec::new();
    for slot in slots {
        let Some(meta) = board_meta.get(&slot.board_id) else {
            continue;
        };
        for ov in &meta.unit_overhangs {
            let corners = [
                [ov.body.min[0], ov.body.min[1]],
                [ov.body.max[0], ov.body.min[1]],
                [ov.body.max[0], ov.body.max[1]],
                [ov.body.min[0], ov.body.max[1]],
            ]
            .map(|p| slot.transform.apply(p));
            let Some(b) = Bounds::of(corners) else {
                continue;
            };
            let body = Box2 {
                min: b.min,
                max: b.max,
            };
            let sb = slot.box_mm;
            let strips = [
                (body.max[1] > sb.max[1] + 1e-4).then_some(Box2 {
                    min: [body.min[0], sb.max[1]],
                    max: [body.max[0], body.max[1]],
                }),
                (body.min[1] < sb.min[1] - 1e-4).then_some(Box2 {
                    min: [body.min[0], body.min[1]],
                    max: [body.max[0], sb.min[1]],
                }),
                (body.max[0] > sb.max[0] + 1e-4).then_some(Box2 {
                    min: [sb.max[0], body.min[1]],
                    max: [body.max[0], body.max[1]],
                }),
                (body.min[0] < sb.min[0] - 1e-4).then_some(Box2 {
                    min: [body.min[0], body.min[1]],
                    max: [sb.min[0], body.max[1]],
                }),
            ];
            for strip in strips.into_iter().flatten() {
                out.push(PanelOverhang {
                    slot_index: slot.index,
                    designator: slot.disambiguate(&ov.designator),
                    body,
                    overhang_box: strip,
                });
            }
        }
    }
    out
}

/// Compute continuous full-panel V-score cut lines that are geometrically and
/// electrically safe across ALL placed boards:
/// - Never cuts through the interior of any board slot.
/// - Never clips any overhanging part body.
/// - Only touches rectangular straight edges that are NOT V-score-forbidden
///   (after accounting for each slot's rotation!).
fn compute_safe_mixed_vscores(
    panel: Box2,
    slots: &[ResolvedMixedSlot],
    board_meta: &BTreeMap<String, ResolvedBoardMeta>,
    overhangs: &[PanelOverhang],
    allow_h: bool,
    allow_v: bool,
) -> Vec<VScoreLine> {
    let mut lines = Vec::new();
    let quant = |v: f64| (v * 1e4).round() as i64;
    let eps = 0.05;

    let slot_edge_allowed = |slot: &ResolvedMixedSlot, placed_edge: PanelEdge| -> bool {
        let Some(meta) = board_meta.get(&slot.board_id) else {
            return false;
        };
        if !meta.rectangular {
            return false;
        }
        // Map placed panel edge back to unit-board edge via inverse rotation.
        let inv_rot = (360 - (slot.rotation_deg % 360)) % 360;
        let unit_edge = placed_edge.rotated_ccw(inv_rot);
        !meta.forbidden_unit_edges.contains(&unit_edge)
    };

    if allow_v {
        let mut xs = BTreeSet::new();
        for s in slots {
            for x in [s.box_mm.min[0], s.box_mm.max[0]] {
                if x > panel.min[0] + eps && x < panel.max[0] - eps {
                    xs.insert(quant(x));
                }
            }
        }
        for qx in xs {
            let x = qx as f64 / 1e4;
            let from = [x, panel.min[1]];
            let to = [x, panel.max[1]];
            let cuts_interior = slots
                .iter()
                .any(|s| x > s.box_mm.min[0] + eps && x < s.box_mm.max[0] - eps);
            if cuts_interior {
                continue;
            }
            let hits_overhang = overhangs
                .iter()
                .any(|ov| ov.overhang_box.distance_to_segment(from, to) < 0.05);
            if hits_overhang {
                continue;
            }
            let mut touches_any = false;
            let mut all_touching_safe = true;
            for s in slots {
                if (s.box_mm.min[0] - x).abs() <= eps {
                    touches_any = true;
                    if !slot_edge_allowed(s, PanelEdge::West) {
                        all_touching_safe = false;
                        break;
                    }
                }
                if (s.box_mm.max[0] - x).abs() <= eps {
                    touches_any = true;
                    if !slot_edge_allowed(s, PanelEdge::East) {
                        all_touching_safe = false;
                        break;
                    }
                }
            }
            if touches_any && all_touching_safe {
                lines.push(VScoreLine {
                    from,
                    to,
                    axis: VScoreAxis::Vertical,
                });
            }
        }
    }

    if allow_h {
        let mut ys = BTreeSet::new();
        for s in slots {
            for y in [s.box_mm.min[1], s.box_mm.max[1]] {
                if y > panel.min[1] + eps && y < panel.max[1] - eps {
                    ys.insert(quant(y));
                }
            }
        }
        for qy in ys {
            let y = qy as f64 / 1e4;
            let from = [panel.min[0], y];
            let to = [panel.max[0], y];
            let cuts_interior = slots
                .iter()
                .any(|s| y > s.box_mm.min[1] + eps && y < s.box_mm.max[1] - eps);
            if cuts_interior {
                continue;
            }
            let hits_overhang = overhangs
                .iter()
                .any(|ov| ov.overhang_box.distance_to_segment(from, to) < 0.05);
            if hits_overhang {
                continue;
            }
            let mut touches_any = false;
            let mut all_touching_safe = true;
            for s in slots {
                if (s.box_mm.min[1] - y).abs() <= eps {
                    touches_any = true;
                    if !slot_edge_allowed(s, PanelEdge::South) {
                        all_touching_safe = false;
                        break;
                    }
                }
                if (s.box_mm.max[1] - y).abs() <= eps {
                    touches_any = true;
                    if !slot_edge_allowed(s, PanelEdge::North) {
                        all_touching_safe = false;
                        break;
                    }
                }
            }
            if touches_any && all_touching_safe {
                lines.push(VScoreLine {
                    from,
                    to,
                    axis: VScoreAxis::Horizontal,
                });
            }
        }
    }

    lines
}

/// For every board edge inside the panel that is NOT covered by a V-score line,
/// emit routed separation slot segments and mouse-bite breakaway perforation
/// tabs (skipping tabs wherever an overhanging component body protrudes).
fn compute_routed_and_mouse_bites(
    panel: Box2,
    slots: &[ResolvedMixedSlot],
    vscores: &[VScoreLine],
    overhangs: &[PanelOverhang],
    mb: MouseBiteSpec,
    router_bit_mm: f64,
    vscore_only: bool,
) -> (Vec<RoutedSlot>, Vec<DrillHole>) {
    if vscore_only {
        return (Vec::new(), Vec::new());
    }
    let eps = 0.05;
    let has_vscore_y = |y: f64| {
        vscores
            .iter()
            .any(|v| v.axis == VScoreAxis::Horizontal && (v.from[1] - y).abs() <= eps)
    };
    let has_vscore_x = |x: f64| {
        vscores
            .iter()
            .any(|v| v.axis == VScoreAxis::Vertical && (v.from[0] - x).abs() <= eps)
    };

    let dia = mb.hole_dia_nm.to_mm_f64();
    let pitch = mb.pitch_nm.to_mm_f64();
    let count = mb.hole_count;
    let tab_w = mb.tab_width_nm.to_mm_f64();
    let half_span = f64::from(count.saturating_sub(1)) * pitch * 0.5;
    let bit_half = router_bit_mm * 0.5;

    let mut routed = Vec::new();
    let mut holes = Vec::new();

    let mut push_tab = |center: Point, horizontal: bool| {
        for k in 0..count {
            let off = -half_span + f64::from(k) * pitch;
            let at = if horizontal {
                [center[0] + off, center[1]]
            } else {
                [center[0], center[1] + off]
            };
            holes.push(DrillHole {
                feature: HoleFeature::Round { at, diameter: dia },
                plated: false,
                function: HoleFunction::Mechanical,
                fill: ViaFill::None,
                net: None,
                component: None,
                pad: None,
            });
        }
    };

    let tab_clear_of_overhang = |center: Point, horizontal: bool| -> bool {
        let tab_box = if horizontal {
            Box2 {
                min: [center[0] - tab_w * 0.5, center[1] - dia],
                max: [center[0] + tab_w * 0.5, center[1] + dia],
            }
        } else {
            Box2 {
                min: [center[0] - dia, center[1] - tab_w * 0.5],
                max: [center[0] + dia, center[1] + tab_w * 0.5],
            }
        };
        !overhangs
            .iter()
            .any(|ov| ov.overhang_box.intersects_strict(&tab_box, 0.0))
    };

    for slot in slots {
        let b = slot.box_mm;
        let w = b.width();
        let h = b.height();

        // Horizontal edges (south = min_y, north = max_y)
        for (y, outward_sign) in [(b.min[1], -1.0f64), (b.max[1], 1.0f64)] {
            if y <= panel.min[1] + eps || y >= panel.max[1] - eps || has_vscore_y(y) {
                continue;
            }
            let xs: Vec<f64> = if w >= 3.0 * tab_w {
                vec![b.min[0] + w / 3.0, b.min[0] + 2.0 * w / 3.0]
            } else {
                vec![(b.min[0] + b.max[0]) * 0.5]
            };
            let mut placed_tabs: Vec<f64> = Vec::new();
            for &x in &xs {
                if tab_clear_of_overhang([x, y], true) {
                    push_tab([x, y], true);
                    placed_tabs.push(x);
                }
            }
            // Emit routed slot segments along the edge, leaving gaps for tabs!
            let ry = y + outward_sign * bit_half;
            let mut cursor = b.min[0];
            for tx in placed_tabs {
                let seg_end = (tx - tab_w * 0.5).max(cursor);
                if seg_end > cursor + 0.1 {
                    routed.push(RoutedSlot {
                        from: [cursor, ry],
                        to: [seg_end, ry],
                        width_mm: router_bit_mm,
                    });
                }
                cursor = (tx + tab_w * 0.5).min(b.max[0]);
            }
            if b.max[0] > cursor + 0.1 {
                routed.push(RoutedSlot {
                    from: [cursor, ry],
                    to: [b.max[0], ry],
                    width_mm: router_bit_mm,
                });
            }
        }

        // Vertical edges (west = min_x, east = max_x)
        for (x, outward_sign) in [(b.min[0], -1.0f64), (b.max[0], 1.0f64)] {
            if x <= panel.min[0] + eps || x >= panel.max[0] - eps || has_vscore_x(x) {
                continue;
            }
            let ys: Vec<f64> = if h >= 3.0 * tab_w {
                vec![b.min[1] + h / 3.0, b.min[1] + 2.0 * h / 3.0]
            } else {
                vec![(b.min[1] + b.max[1]) * 0.5]
            };
            let mut placed_tabs: Vec<f64> = Vec::new();
            for &y in &ys {
                if tab_clear_of_overhang([x, y], false) {
                    push_tab([x, y], false);
                    placed_tabs.push(y);
                }
            }
            let rx = x + outward_sign * bit_half;
            let mut cursor = b.min[1];
            for ty in placed_tabs {
                let seg_end = (ty - tab_w * 0.5).max(cursor);
                if seg_end > cursor + 0.1 {
                    routed.push(RoutedSlot {
                        from: [rx, cursor],
                        to: [rx, seg_end],
                        width_mm: router_bit_mm,
                    });
                }
                cursor = (ty + tab_w * 0.5).min(b.max[1]);
            }
            if b.max[1] > cursor + 0.1 {
                routed.push(RoutedSlot {
                    from: [rx, cursor],
                    to: [rx, b.max[1]],
                    width_mm: router_bit_mm,
                });
            }
        }
    }

    (routed, holes)
}

/// Minimum non-zero separation gap between any pair of adjacent slots not
/// separated by a zero-kerf V-score seam.
fn min_routed_gap_mm(slots: &[ResolvedMixedSlot], vscores: &[VScoreLine]) -> Option<f64> {
    let eps = 0.05;
    let mut best: Option<f64> = None;
    for (i, a) in slots.iter().enumerate() {
        for b in slots.iter().skip(i + 1) {
            let y_overlap =
                a.box_mm.min[1] < b.box_mm.max[1] - eps && a.box_mm.max[1] > b.box_mm.min[1] + eps;
            let x_overlap =
                a.box_mm.min[0] < b.box_mm.max[0] - eps && a.box_mm.max[0] > b.box_mm.min[0] + eps;
            if y_overlap {
                let gap =
                    (b.box_mm.min[0] - a.box_mm.max[0]).max(a.box_mm.min[0] - b.box_mm.max[0]);
                if gap > 1e-4 {
                    best = Some(best.map_or(gap, |cur| cur.min(gap)));
                }
            }
            if x_overlap {
                let gap =
                    (b.box_mm.min[1] - a.box_mm.max[1]).max(a.box_mm.min[1] - b.box_mm.max[1]);
                if gap > 1e-4 {
                    let seam_y = (a.box_mm.max[1] + b.box_mm.min[1]) * 0.5;
                    let on_vs = vscores.iter().any(|v| {
                        v.axis == VScoreAxis::Horizontal && (v.from[1] - seam_y).abs() <= eps
                    });
                    if !on_vs {
                        best = Some(best.map_or(gap, |cur| cur.min(gap)));
                    }
                }
            }
        }
    }
    best
}

pub(super) fn sanitize_step_token(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "board".into()
    } else {
        cleaned
    }
}
