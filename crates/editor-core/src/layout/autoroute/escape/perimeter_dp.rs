//! Exact $O(n \cdot |S|^2)$ Unified Cyclic Perimeter DP Escape Engine covering
//! **QFN**, **QFP**, **dual-row USB-C**, and **FFC/FPC** connectors.
//!
//! Features:
//! - **8-Heading Pad-Access Preflight:** probes all 8 octilinear headings per pad
//!   against board edges, keepouts, locked copper, central exposed pads (`EP`),
//!   and neighboring pads; enforces QFN `pad|EP` portal protection.
//! - **Exact Cyclic Perimeter DP:** states
//!   `{DirectTop, ViaDrop(layer, ring), InwardCenter, CoupledPairEscape(layer, ring)}`
//!   with monotonic non-crossing transitions around every side and corner,
//!   ratsnest direction alignment, optional external congestion duals, and
//!   strict preservation of Track 0 `no_connect`/single-pin skip, locked copper,
//!   and exclusive reference planes.
//! - **Track 3 Placement Integration:** exports [`EscapeCongestionSummary`],
//!   [`analyze_escape_congestion`], and [`score_instance_escape_at_rotation`]
//!   so outer placement loops can score component rotations and escape pressure
//!   in microseconds.
use super::super::connect::{inner_reference_planes_for, own_plane_layers, plane_layers_for};
use super::{
    PlannedEscape, default_escape_layers, fanout_net_obligations, mm_to_nm,
    pad_has_fanout_obligation,
};
use crate::geometry::{Point, distance};
use crate::ids::{Id, PadId};
use crate::layout::limits::BoardRules;
use crate::layout::route_space::{RouteSpace, ViaSiteKind};
use crate::layout::{self, WorldPad, via_class};
use crate::model::board::flatten;
use crate::model::{CopperLayer, Project, ViaFill};
use crate::rules::CopperObject;
use crate::rules::signal::DiffPairId;
use crate::units::{Angle, Nm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// 8 canonical octilinear unit direction vectors (`E, NE, N, NW, W, SW, S, SE`).
const OCT_DIRS: [[f64; 2]; 8] = [
    [1.0, 0.0],
    [
        std::f64::consts::FRAC_1_SQRT_2,
        std::f64::consts::FRAC_1_SQRT_2,
    ],
    [0.0, 1.0],
    [
        -std::f64::consts::FRAC_1_SQRT_2,
        std::f64::consts::FRAC_1_SQRT_2,
    ],
    [-1.0, 0.0],
    [
        -std::f64::consts::FRAC_1_SQRT_2,
        -std::f64::consts::FRAC_1_SQRT_2,
    ],
    [0.0, -1.0],
    [
        std::f64::consts::FRAC_1_SQRT_2,
        -std::f64::consts::FRAC_1_SQRT_2,
    ],
];

/// Classified fine-pitch perimeter package topology.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PerimeterKind {
    /// 4-sided perimeter with a central exposed thermal/ground pad (`EP`).
    Qfn,
    /// 4-sided perimeter gull-wing package without a central exposed pad.
    Qfp,
    /// 2 parallel rows of fine-pitch SMD pads (e.g., 16-pin / 24-pin dual-row USB-C).
    DualRowConnector,
    /// Single row of fine-pitch SMD pads (e.g., 24-pin 0.5 mm FFC/FPC ZIF).
    SingleRowConnector,
}

/// Package side classification for cyclic ordering and per-side congestion reporting.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PackageSide {
    South,
    East,
    North,
    West,
    Interior,
}

impl PackageSide {
    pub const fn outward_normal_i8(self) -> [i8; 2] {
        match self {
            Self::South => [0, -1],
            Self::East => [1, 0],
            Self::North => [0, 1],
            Self::West => [-1, 0],
            Self::Interior => [0, 0],
        }
    }

    pub const fn outward_normal_f64(self) -> [f64; 2] {
        match self {
            Self::South => [0.0, -1.0],
            Self::East => [1.0, 0.0],
            Self::North => [0.0, 1.0],
            Self::West => [-1.0, 0.0],
            Self::Interior => [0.0, 0.0],
        }
    }

    /// Tangent vector running counter-clockwise along the package perimeter.
    pub const fn ccw_tangent_f64(self) -> [f64; 2] {
        match self {
            Self::South => [1.0, 0.0],
            Self::East => [0.0, 1.0],
            Self::North => [-1.0, 0.0],
            Self::West => [0.0, -1.0],
            Self::Interior => [1.0, 0.0],
        }
    }
}

/// DP state space $S$ for one perimeter pad.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EscapeState {
    /// Escape directly outward on the pad's own layer (`flare_slot`: 0 = straight,
    /// 1 = flared outward along side).
    DirectTop { flare_slot: u8 },
    /// Drop a staggered via at radial `ring` (`0..=3`) and continue on `layer`
    /// (never a foreign reference plane).
    ViaDrop { layer: CopperLayer, ring: u8 },
    /// Escape inward toward package center (e.g., QFN same-net EP tie, open QFP
    /// center, or rear row of dual-row USB-C / back of FFC).
    InwardCenter,
    /// Coupled differential-pair escape preserving P/N adjacency on `layer`.
    CoupledPairEscape { layer: CopperLayer, ring: u8 },
}

/// 8-heading pad-access preflight result for one pad.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PadAccessPreflight {
    pub pad: PadId,
    pub net: Id,
    /// Bitmask over `OCT_DIRS[0..8]` indicating geometrically clear exit headings.
    pub legal_headings_mask: u8,
    /// Whether inward routing across a `pad|EP` portal is blocked by clearance.
    pub inward_ep_blocked: bool,
}

/// Per-side escape congestion summary exported to Track 3 placement/rotation scoring.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SideEscapeCongestion {
    pub side: PackageSide,
    pub outward_normal: [i8; 2],
    pub pad_count: usize,
    pub escaped_count: usize,
    pub blocked_count: usize,
    pub direct_count: usize,
    pub via_drop_count: usize,
    pub inward_count: usize,
    pub coupled_pair_count: usize,
    pub avg_escape_cost_nm: i64,
    /// Normalized congestion pressure in parts-per-million (`0` = effortless direct
    /// escape, `1_000_000` = saturated/heavily blocked side).
    pub pressure_ppm: u32,
}

/// Per-component escape congestion & rotation difficulty summary for Track 3.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ComponentEscapeCongestion {
    pub instance: Id,
    pub designator: String,
    pub package_kind: PerimeterKind,
    pub pitch_nm: Nm,
    pub total_pads: usize,
    pub escaped_pads: usize,
    pub blocked_pads: Vec<PadId>,
    pub sides: Vec<SideEscapeCongestion>,
    pub total_cost_nm: i64,
    /// Aggregate component escape pressure in parts-per-million (`0..=2_000_000`).
    pub pressure_ppm: u32,
}

/// Whole-board escape congestion summary exported for Track 3 placement & rotation
/// optimization.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EscapeCongestionSummary {
    pub components: Vec<ComponentEscapeCongestion>,
    pub total_pads: usize,
    pub total_escaped_pads: usize,
    pub total_blocked_pads: usize,
    pub max_component_pressure_ppm: u32,
}

/// Optional external PathFinder/placement congestion duals priced per side.
#[derive(Clone, Debug, Default)]
pub struct SideDualWeights {
    /// Additional cost in nanometres per side when escaping outward along that side.
    pub side_penalty_nm: BTreeMap<PackageSide, i64>,
}

/// Result of solving the exact cyclic perimeter DP for one package instance.
#[derive(Clone, Debug)]
pub(crate) struct PerimeterDpSolution {
    pub plans: Vec<PlannedEscape>,
    pub total_cost_nm: i64,
    pub congestion: ComponentEscapeCongestion,
    pub preflight: Vec<PadAccessPreflight>,
}

/// Concrete candidate geometry for one `(pad, EscapeState)` entry in the DP table.
#[derive(Clone, Debug)]
struct StateCandidate {
    state: EscapeState,
    escape_layer: CopperLayer,
    via_pos: Option<Point>,
    via_kind: Option<ViaSiteKind>,
    waypoints: Vec<Point>,
    /// Start-to-end segments on `pad_layer` (for exact non-crossing transition checks).
    pad_layer_segs: Vec<(Point, Point)>,
    /// Post-via segments on `escape_layer` (when `escape_layer != pad_layer`).
    esc_layer_segs: Vec<(Point, Point)>,
    /// Outward endpoint projection along the side's CCW tangent (for monotonic order).
    tangent_end_coord: f64,
    unary_cost_nm: i64,
}

/// One ordered perimeter pad item participating in the DP.
#[derive(Clone, Debug)]
struct OrderedPad {
    pad_idx: usize,
    side: PackageSide,
    out_n: [f64; 2],
    ccw_t: [f64; 2],
    rank_on_side: usize,
    side_len: usize,
    /// `0` for outer/primary row, `1` for rear/inner row on `DualRowConnector`.
    row_group: u8,
    diff_pair: Option<(DiffPairId, bool)>,
    ratsnest_dir: Option<[f64; 2]>,
    candidates: Vec<StateCandidate>,
}

/// Board-level obstacle snapshot for fast deterministic preflight & DP feasibility checks.
struct PreflightObstacles {
    board_bounds: Option<[Point; 2]>,
    edge_clr: f64,
    track_clr: f64,
    pad_clr: f64,
    via_clr: f64,
    via_pad_clr: f64,
    via_track_clr: f64,
    locked_tracks: Vec<(Point, Point, f64, CopperLayer, Id)>,
    locked_vias: Vec<(Point, f64, Id)>,
    foreign_pads: Vec<(Point, f64, CopperLayer, Id)>,
    keepout_bounds: Vec<([Point; 2], bool /* tracks */, bool /* vias */)>,
}

impl PreflightObstacles {
    fn of(project: &Project, inst_id: Id, all_pads: &[WorldPad]) -> Self {
        let rules = BoardRules::of(project);
        let edge_clr = rules.clearance(CopperObject::Track, None, CopperObject::BoardEdge, None);
        let track_clr = rules.clearance(CopperObject::Track, None, CopperObject::Track, None);
        let pad_clr = rules.clearance(CopperObject::Track, None, CopperObject::Pad, None);
        let via_clr = rules.clearance(CopperObject::Via, None, CopperObject::Via, None);
        let via_pad_clr = rules.clearance(CopperObject::Via, None, CopperObject::Pad, None);
        let via_track_clr = rules.clearance(CopperObject::Via, None, CopperObject::Track, None);

        let outer = flatten(&project.board().outer, 0.25);
        let board_bounds = if outer.is_empty() {
            None
        } else {
            let mut min = [f64::INFINITY; 2];
            let mut max = [f64::NEG_INFINITY; 2];
            for p in outer {
                min[0] = min[0].min(p[0]);
                min[1] = min[1].min(p[1]);
                max[0] = max[0].max(p[0]);
                max[1] = max[1].max(p[1]);
            }
            Some([min, max])
        };

        let locked_tracks = project
            .tracks
            .iter()
            .filter(|t| t.locked)
            .map(|t| (t.start_mm(), t.end_mm(), 0.5 * t.width_mm(), t.layer, t.net))
            .collect();
        let locked_vias = project
            .vias
            .iter()
            .filter(|v| v.locked)
            .map(|v| (v.position_mm(), 0.5 * v.diameter_mm(), v.net))
            .collect();
        let foreign_pads = all_pads
            .iter()
            .filter(|p| p.instance != inst_id)
            .map(|p| {
                (
                    p.position,
                    0.5 * p.size[0].max(p.size[1]),
                    CopperLayer::from(p.layer),
                    p.net,
                )
            })
            .collect();
        let mut keepout_bounds = Vec::new();
        for ko in &project.keepouts {
            let pts = flatten(&ko.outline, 0.25);
            if pts.is_empty() {
                continue;
            }
            let mut min = [f64::INFINITY; 2];
            let mut max = [f64::NEG_INFINITY; 2];
            for p in pts {
                min[0] = min[0].min(p[0]);
                min[1] = min[1].min(p[1]);
                max[0] = max[0].max(p[0]);
                max[1] = max[1].max(p[1]);
            }
            if min[0].is_finite() {
                keepout_bounds.push(([min, max], ko.forbid.tracks, ko.forbid.vias));
            }
        }

        Self {
            board_bounds,
            edge_clr,
            track_clr,
            pad_clr,
            via_clr,
            via_pad_clr,
            via_track_clr,
            locked_tracks,
            locked_vias,
            foreign_pads,
            keepout_bounds,
        }
    }

    fn point_inside_board(&self, pt: Point, radius: f64) -> bool {
        let Some([bmin, bmax]) = self.board_bounds else {
            return true;
        };
        let m = radius + self.edge_clr;
        pt[0] >= bmin[0] + m && pt[0] <= bmax[0] - m && pt[1] >= bmin[1] + m && pt[1] <= bmax[1] - m
    }

    fn point_in_keepout(&self, pt: Point, is_via: bool) -> bool {
        for &([kmin, kmax], forbid_tracks, forbid_vias) in &self.keepout_bounds {
            if ((is_via && forbid_vias) || (!is_via && forbid_tracks))
                && pt[0] >= kmin[0]
                && pt[0] <= kmax[0]
                && pt[1] >= kmin[1]
                && pt[1] <= kmax[1]
            {
                return true;
            }
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn segment_clear_of_board_and_locked(
        &self,
        a: Point,
        b: Point,
        half_w: f64,
        layer: CopperLayer,
        net: Id,
        inst_pads: &[WorldPad],
        own_pad_idx: usize,
    ) -> bool {
        if !self.point_inside_board(b, half_w) {
            return false;
        }
        let mid = [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])];
        if self.point_in_keepout(b, false) || self.point_in_keepout(mid, false) {
            return false;
        }
        for &(ta, tb, tr, tlayer, tnet) in &self.locked_tracks {
            if tlayer == layer
                && tnet != net
                && seg_seg_distance(a, b, ta, tb) < half_w + tr + self.track_clr
            {
                return false;
            }
        }
        for &(vp, vr, vnet) in &self.locked_vias {
            if vnet != net && point_seg_dist(vp, a, b) < half_w + vr + self.via_track_clr {
                return false;
            }
        }
        for &(fp, fr, flayer, fnet) in &self.foreign_pads {
            if flayer == layer
                && fnet != net
                && point_seg_dist(fp, a, b) < half_w + fr + self.pad_clr
            {
                return false;
            }
        }
        // Check against other pads of the SAME component on the same layer.
        for (oi, op) in inst_pads.iter().enumerate() {
            if oi == own_pad_idx || op.net == net || CopperLayer::from(op.layer) != layer {
                continue;
            }
            if seg_hits_rect_pad(a, b, op, half_w + self.pad_clr - 0.005) {
                return false;
            }
        }
        true
    }

    fn via_clear(
        &self,
        pos: Point,
        via_r: f64,
        net: Id,
        inst_pads: &[WorldPad],
        own_pad_idx: usize,
    ) -> bool {
        if !self.point_inside_board(pos, via_r) || self.point_in_keepout(pos, true) {
            return false;
        }
        for &(ta, tb, tr, _, tnet) in &self.locked_tracks {
            if tnet != net && point_seg_dist(pos, ta, tb) < via_r + tr + self.via_track_clr {
                return false;
            }
        }
        for &(vp, vr, vnet) in &self.locked_vias {
            if vnet != net && distance(pos, vp) < via_r + vr + self.via_clr {
                return false;
            }
        }
        for &(fp, fr, _, fnet) in &self.foreign_pads {
            if fnet != net && distance(pos, fp) < via_r + fr + self.via_pad_clr {
                return false;
            }
        }
        for (oi, op) in inst_pads.iter().enumerate() {
            if oi == own_pad_idx || op.net == net {
                continue;
            }
            if point_hits_rect_pad(pos, op, via_r + self.via_pad_clr - 0.005) {
                return false;
            }
        }
        true
    }
}

/// Classify a non-BGA perimeter package into `Qfn`, `Qfp`, `DualRowConnector`,
/// or `SingleRowConnector`, returning `(kind, ep_indices, perimeter_indices)`.
pub(crate) fn classify_perimeter_kind(
    pads: &[WorldPad],
    min_x: f64,
    max_x: f64,
    min_y: f64,
    max_y: f64,
) -> (PerimeterKind, Vec<usize>, Vec<usize>) {
    let mut areas: Vec<f64> = pads.iter().map(|p| p.size[0] * p.size[1]).collect();
    areas.sort_by(f64::total_cmp);
    let median_area = areas.get(areas.len() / 2).copied().unwrap_or(0.1).max(1e-4);

    let span_x = (max_x - min_x).abs();
    let span_y = (max_y - min_y).abs();

    // Detect central exposed thermal pad(s) (`EP`): strictly interior AND either
    // much larger than perimeter pads (`>= 3x` median area) or sitting well inside
    // all 4 outer edges.
    let mut ep_indices = Vec::new();
    let mut perim_indices = Vec::new();
    for (i, p) in pads.iter().enumerate() {
        let area = p.size[0] * p.size[1];
        let strictly_inside = span_x > 1.5
            && span_y > 1.5
            && p.position[0] > min_x + 0.25 * span_x
            && p.position[0] < max_x - 0.25 * span_x
            && p.position[1] > min_y + 0.25 * span_y
            && p.position[1] < max_y - 0.25 * span_y;
        if strictly_inside && (area >= 2.5 * median_area || pads.len() >= 16) {
            ep_indices.push(i);
        } else {
            perim_indices.push(i);
        }
    }

    if perim_indices.is_empty() {
        perim_indices = (0..pads.len()).collect();
        ep_indices.clear();
    }

    // Count distinct coordinate clusters along X and Y among perimeter pads.
    let mut ux: Vec<f64> = Vec::new();
    let mut uy: Vec<f64> = Vec::new();
    for &i in &perim_indices {
        push_unique(&mut ux, pads[i].position[0], 0.12);
        push_unique(&mut uy, pads[i].position[1], 0.12);
    }

    // Single-row connector (e.g. 24-pin 0.5 mm FFC-ZIF): all pads share 1 Y or 1 X coordinate.
    if uy.len() == 1 || ux.len() == 1 {
        return (PerimeterKind::SingleRowConnector, ep_indices, perim_indices);
    }

    // Dual-row connector (e.g. 16-pin / 24-pin USB-C): 2 parallel rows along one axis
    // with >= 4 columns along the orthogonal axis, and no pads on the two short ends.
    if (uy.len() == 2 && ux.len() >= 4 && span_y <= 4.5)
        || (ux.len() == 2 && uy.len() >= 4 && span_x <= 4.5)
    {
        return (PerimeterKind::DualRowConnector, ep_indices, perim_indices);
    }

    let kind = if !ep_indices.is_empty() {
        PerimeterKind::Qfn
    } else {
        PerimeterKind::Qfp
    };
    (kind, ep_indices, perim_indices)
}

/// Solve the exact $O(n \cdot |S|^2)$ cyclic perimeter DP for one component.
#[allow(clippy::too_many_arguments)]
pub(crate) fn solve_perimeter_dp(
    project: &Project,
    space: Option<&RouteSpace>,
    inst_id: Id,
    inst_pads: &[WorldPad],
    min_x: f64,
    max_x: f64,
    min_y: f64,
    max_y: f64,
    pitch: f64,
    requested_layers: &[CopperLayer],
    allow_microvia: bool,
    margin: f64,
    duals: Option<&SideDualWeights>,
) -> PerimeterDpSolution {
    let desig = project
        .instance(inst_id)
        .map_or_else(|| format!("inst#{inst_id}"), |i| i.designator.clone());
    let pad_layer = CopperLayer::from(inst_pads[0].layer);
    let stack_layers = project.stackup.layers();
    let escape_layers: Vec<CopperLayer> = if requested_layers.is_empty() {
        default_escape_layers(project, &stack_layers)
    } else {
        requested_layers
            .iter()
            .copied()
            .filter(|l| stack_layers.contains(l))
            .collect()
    };

    let all_pads = layout::pads(project);
    let obstacles = PreflightObstacles::of(project, inst_id, &all_pads);
    let rules = BoardRules::of(project);
    let (_default_drill, default_via_d) = project.rules.via_size(None).value;
    let min_w_default = project.rules.track_width_min(None).value.max(0.05);
    let pref_w_default = project.rules.track_width(None).value;
    let clr = rules.clearance(CopperObject::Track, None, CopperObject::Track, None);
    let fan_w = pref_w_default
        .min((pitch - clr - 0.02).max(min_w_default))
        .max(min_w_default);

    let via_via_clr = rules.clearance(CopperObject::Via, None, CopperObject::Via, None);
    let via_pad_clr = rules.clearance(CopperObject::Via, None, CopperObject::Pad, None);
    let via_track_clr = rules.clearance(CopperObject::Via, None, CopperObject::Track, None);
    let min_via_sep = default_via_d + via_via_clr + 0.025;
    let min_trace_sep = fan_w + clr + 0.01;
    let via_r = 0.5 * default_via_d;

    // Radial step between consecutive stagger rings so adjacent pins (`pitch` apart)
    // dropping vias on different rings satisfy `hypot(pitch, ring_step) >= min_via_sep`.
    let ring_step = if pitch < min_via_sep {
        (min_via_sep * min_via_sep - pitch * pitch)
            .max(0.0)
            .sqrt()
            .max(0.35)
            + 0.05
    } else {
        min_via_sep.max(0.55)
    };
    let num_rings: u8 = if min_via_sep > 2.0 * pitch { 3 } else { 2 };

    // Map net -> diff pair membership (`(DiffPairId, is_positive)`).
    let mut net_to_pair: BTreeMap<Id, (DiffPairId, bool)> = BTreeMap::new();
    for dp in &project.rules.diff_pairs {
        net_to_pair.insert(dp.positive, (dp.id, true));
        net_to_pair.insert(dp.negative, (dp.id, false));
    }

    // Precompute ratsnest target centroids for every net present on `inst_pads`.
    let mut net_targets: BTreeMap<Id, Vec<Point>> = BTreeMap::new();
    let inst_nets: BTreeSet<Id> = inst_pads.iter().map(|p| p.net).collect();
    for p in &all_pads {
        if p.instance != inst_id && inst_nets.contains(&p.net) {
            net_targets.entry(p.net).or_default().push(p.position);
        }
    }

    let (pkg_kind, ep_indices, perim_indices) =
        classify_perimeter_kind(inst_pads, min_x, max_x, min_y, max_y);
    let ep_pads: Vec<&WorldPad> = ep_indices.iter().map(|&i| &inst_pads[i]).collect();

    // Order perimeter pads according to package geometry.
    let mut ordered = build_ordered_pads(
        inst_pads,
        &perim_indices,
        pkg_kind,
        min_x,
        max_x,
        min_y,
        max_y,
        &obstacles,
        &net_to_pair,
        &net_targets,
    );

    // 1. Run 8-heading pad-access preflight + generate candidate states for each pad.
    let mut preflight = Vec::with_capacity(ordered.len());
    let cx = 0.5 * (min_x + max_x);
    let cy = 0.5 * (min_y + max_y);

    for item in &mut ordered {
        let pad = &inst_pads[item.pad_idx];
        let probe_len = (0.5 * pad.size[0].max(pad.size[1]) + 0.45).max(0.65);
        let mut mask = 0u8;
        for (hi, dir) in OCT_DIRS.iter().enumerate() {
            let p_end = [
                pad.position[0] + dir[0] * probe_len,
                pad.position[1] + dir[1] * probe_len,
            ];
            if obstacles.segment_clear_of_board_and_locked(
                pad.position,
                p_end,
                0.5 * fan_w,
                pad_layer,
                pad.net,
                inst_pads,
                item.pad_idx,
            ) {
                mask |= 1u8 << hi;
            }
        }

        // Check QFN `pad|EP` portal clearance: forbid inward signal crossing when
        // an exposed pad of a DIFFERENT net sits closer than `fan_w + 2 * clr`.
        let inward_ep_blocked = ep_pads
            .iter()
            .any(|ep| ep.net != pad.net && pad_to_pad_edge_gap(pad, ep) < fan_w + 2.0 * clr);

        preflight.push(PadAccessPreflight {
            pad: pad.pad,
            net: pad.net,
            legal_headings_mask: mask,
            inward_ep_blocked,
        });

        // Legal non-pad escape layers (STRICTLY excluding foreign reference planes!).
        let own_planes = own_plane_layers(project, pad.net);
        let foreign_planes = plane_layers_for(project, &[pad.net]);
        let inner_ref_planes = inner_reference_planes_for(project, &[pad.net]);

        let mut via_layers: Vec<CopperLayer> = Vec::new();
        for &pl in &own_planes {
            if via_class::check_change(project, pad.net, pl, true).is_ok()
                && !via_layers.contains(&pl)
            {
                via_layers.push(pl);
            }
        }
        for &el in &escape_layers {
            if el == pad_layer {
                continue;
            }
            // Hard invariant: never route signals onto foreign reference/GND planes!
            if foreign_planes.contains(&el) || inner_ref_planes.contains(&el) {
                continue;
            }
            if via_class::check_change(project, pad.net, el, true).is_ok()
                && !via_layers.contains(&el)
            {
                via_layers.push(el);
            }
        }
        // Cap to 2 distinct non-pad layers in DP state space to keep `|S| <= 12`.
        via_layers.truncate(2);

        let out_n = item.out_n;
        let ccw_t = item.ccw_t;
        let pad_half_out = if out_n[0].abs() > 0.5 {
            0.5 * pad.size[0]
        } else {
            0.5 * pad.size[1]
        };
        let dual_pen = duals
            .and_then(|d| d.side_penalty_nm.get(&item.side).copied())
            .unwrap_or(0);
        let dir_align_cost = |exit_dir: [f64; 2]| -> i64 {
            match item.ratsnest_dir {
                Some(tdir) => {
                    let dot = (exit_dir[0] * tdir[0] + exit_dir[1] * tdir[1]).clamp(-1.0, 1.0);
                    mm_to_nm(0.45 * (1.0 - dot))
                }
                None => 0,
            }
        };

        let center_offset =
            item.rank_on_side as f64 - 0.5 * (item.side_len.saturating_sub(1)) as f64;
        // Sign of tangent along outward flare: align with side's natural coordinate ordering.
        let flare_step = (margin * 0.10).min(0.22);
        let exit_stub_len = (pad_half_out + 0.35).max(0.55);
        let fan_dist = margin.max(exit_stub_len + 0.55);

        // --- Candidate Family 1: DirectTop (straight + gently flared) ---
        if item.row_group == 0 {
            let p_exit = [
                pad.position[0] + out_n[0] * exit_stub_len,
                pad.position[1] + out_n[1] * exit_stub_len,
            ];
            let p_straight = [
                pad.position[0] + out_n[0] * fan_dist,
                pad.position[1] + out_n[1] * fan_dist,
            ];
            let p_flared = [
                p_straight[0] + ccw_t[0] * (center_offset * flare_step),
                p_straight[1] + ccw_t[1] * (center_offset * flare_step),
            ];
            for (flare_slot, target) in [(0u8, p_straight), (1u8, p_flared)] {
                if flare_slot == 1 && distance(p_straight, p_flared) < 0.05 {
                    continue;
                }
                let ok1 = obstacles.segment_clear_of_board_and_locked(
                    pad.position,
                    p_exit,
                    0.5 * fan_w,
                    pad_layer,
                    pad.net,
                    inst_pads,
                    item.pad_idx,
                );
                let ok2 = obstacles.segment_clear_of_board_and_locked(
                    p_exit,
                    target,
                    0.5 * fan_w,
                    pad_layer,
                    pad.net,
                    inst_pads,
                    item.pad_idx,
                );
                if ok1 && ok2 {
                    let len = distance(pad.position, p_exit) + distance(p_exit, target);
                    let cost = mm_to_nm(len)
                        + dir_align_cost(out_n)
                        + dual_pen
                        + if flare_slot == 1 { mm_to_nm(0.05) } else { 0 };
                    let state = if item.diff_pair.is_some() && flare_slot == 0 {
                        EscapeState::CoupledPairEscape {
                            layer: pad_layer,
                            ring: 0,
                        }
                    } else {
                        EscapeState::DirectTop { flare_slot }
                    };
                    item.candidates.push(StateCandidate {
                        state,
                        escape_layer: pad_layer,
                        via_pos: None,
                        via_kind: None,
                        waypoints: vec![p_exit, target],
                        pad_layer_segs: vec![(pad.position, p_exit), (p_exit, target)],
                        esc_layer_segs: Vec::new(),
                        tangent_end_coord: target[0] * ccw_t[0] + target[1] * ccw_t[1],
                        unary_cost_nm: cost,
                    });
                    // For diff-pair pads, also keep plain DirectTop if needed.
                    if item.diff_pair.is_some() && flare_slot == 0 {
                        item.candidates.push(StateCandidate {
                            state: EscapeState::DirectTop { flare_slot: 0 },
                            escape_layer: pad_layer,
                            via_pos: None,
                            via_kind: None,
                            waypoints: vec![p_exit, target],
                            pad_layer_segs: vec![(pad.position, p_exit), (p_exit, target)],
                            esc_layer_segs: Vec::new(),
                            tangent_end_coord: target[0] * ccw_t[0] + target[1] * ccw_t[1],
                            unary_cost_nm: cost + mm_to_nm(0.25),
                        });
                    }
                }
            }
        }

        // --- Candidate Family 2: InwardCenter ---
        // Legal when:
        // (a) QFN perimeter pad sharing the SAME net as `EP` (direct tie into EP!), OR
        // (b) Open-center QFP / connector with NO blocking EP and clear inward path!
        let inward_dir = [-out_n[0], -out_n[1]];
        if let Some(same_net_ep) = ep_pads.iter().find(|ep| ep.net == pad.net) {
            let target = same_net_ep.position;
            if obstacles.segment_clear_of_board_and_locked(
                pad.position,
                target,
                0.5 * fan_w,
                pad_layer,
                pad.net,
                inst_pads,
                item.pad_idx,
            ) {
                item.candidates.push(StateCandidate {
                    state: EscapeState::InwardCenter,
                    escape_layer: pad_layer,
                    via_pos: None,
                    via_kind: None,
                    waypoints: vec![target],
                    pad_layer_segs: vec![(pad.position, target)],
                    esc_layer_segs: Vec::new(),
                    tangent_end_coord: target[0] * ccw_t[0] + target[1] * ccw_t[1],
                    // Strong bonus for tying GND/power perimeter pins directly into same-net EP!
                    unary_cost_nm: mm_to_nm(distance(pad.position, target) * 0.4),
                });
            }
        } else if !inward_ep_blocked {
            let inward_dist = match pkg_kind {
                PerimeterKind::DualRowConnector if item.row_group == 1 => {
                    margin.max(pad_half_out + 0.85)
                }
                PerimeterKind::SingleRowConnector => margin.max(pad_half_out + 0.85),
                PerimeterKind::Qfp => {
                    let to_center = (cx - pad.position[0]) * inward_dir[0]
                        + (cy - pad.position[1]) * inward_dir[1];
                    (to_center * 0.45).clamp(pad_half_out + 0.35, 1.4)
                }
                _ => 0.0,
            };
            if inward_dist > pad_half_out + 0.25 {
                let target = [
                    pad.position[0] + inward_dir[0] * inward_dist,
                    pad.position[1] + inward_dir[1] * inward_dist,
                ];
                if obstacles.segment_clear_of_board_and_locked(
                    pad.position,
                    target,
                    0.5 * fan_w,
                    pad_layer,
                    pad.net,
                    inst_pads,
                    item.pad_idx,
                ) {
                    let base_pen =
                        if pkg_kind == PerimeterKind::DualRowConnector && item.row_group == 1 {
                            0.1
                        } else {
                            1.4
                        };
                    let cost = mm_to_nm(inward_dist + base_pen) + dir_align_cost(inward_dir);
                    item.candidates.push(StateCandidate {
                        state: EscapeState::InwardCenter,
                        escape_layer: pad_layer,
                        via_pos: None,
                        via_kind: None,
                        waypoints: vec![target],
                        pad_layer_segs: vec![(pad.position, target)],
                        esc_layer_segs: Vec::new(),
                        tangent_end_coord: target[0] * ccw_t[0] + target[1] * ccw_t[1],
                        unary_cost_nm: cost,
                    });
                }
            }
        }

        // --- Candidate Family 3 & 4: ViaDrop(layer, ring) & CoupledPairEscape(layer, ring) ---
        // For rear row of DualRowConnector, drop vias along `inward_dir` (behind rear row,
        // away from front row!) and continue escaping on `vlayer`!
        let via_dir = if pkg_kind == PerimeterKind::DualRowConnector && item.row_group == 1 {
            inward_dir
        } else {
            out_n
        };
        let first_via_dist = (pad_half_out + via_r + via_pad_clr + 0.08).max(0.65);

        for &vlayer in &via_layers {
            let is_own_plane = own_planes.contains(&vlayer);
            for ring in 0..num_rings {
                let vdist = first_via_dist + f64::from(ring) * ring_step;
                let vpos_nom = [
                    pad.position[0] + via_dir[0] * vdist,
                    pad.position[1] + via_dir[1] * vdist,
                ];
                let (vpos, vkind) =
                    snap_to_route_space_via(space, vpos_nom, vlayer, allow_microvia, 0.18);
                if !obstacles.via_clear(vpos, via_r, pad.net, inst_pads, item.pad_idx) {
                    continue;
                }
                if !obstacles.segment_clear_of_board_and_locked(
                    pad.position,
                    vpos,
                    0.5 * fan_w,
                    pad_layer,
                    pad.net,
                    inst_pads,
                    item.pad_idx,
                ) {
                    continue;
                }
                let post_wps = if is_own_plane {
                    Vec::new()
                } else {
                    let cont_dist = (margin * 0.75).max(0.8);
                    let cont = [
                        vpos[0] + via_dir[0] * cont_dist,
                        vpos[1] + via_dir[1] * cont_dist,
                    ];
                    if obstacles.segment_clear_of_board_and_locked(
                        vpos,
                        cont,
                        0.5 * fan_w,
                        vlayer,
                        pad.net,
                        inst_pads,
                        item.pad_idx,
                    ) {
                        vec![cont]
                    } else {
                        Vec::new()
                    }
                };
                let esc_segs = if let Some(&c) = post_wps.first() {
                    vec![(vpos, c)]
                } else {
                    Vec::new()
                };
                // Own-plane stitching vias are strongly preferred over long surface stubs!
                let base_cost = if is_own_plane {
                    vdist * 0.45
                } else if pkg_kind == PerimeterKind::DualRowConnector && item.row_group == 1 {
                    vdist + 0.65 + f64::from(ring) * 0.15
                } else {
                    vdist + 1.35 + f64::from(ring) * 0.20
                };
                let cost = mm_to_nm(base_cost) + dir_align_cost(via_dir) + dual_pen;
                let end_pt = post_wps.last().copied().unwrap_or(vpos);
                let tang_end = end_pt[0] * ccw_t[0] + end_pt[1] * ccw_t[1];

                if item.diff_pair.is_some() && !is_own_plane {
                    item.candidates.push(StateCandidate {
                        state: EscapeState::CoupledPairEscape {
                            layer: vlayer,
                            ring,
                        },
                        escape_layer: vlayer,
                        via_pos: Some(vpos),
                        via_kind: Some(vkind),
                        waypoints: post_wps.clone(),
                        pad_layer_segs: vec![(pad.position, vpos)],
                        esc_layer_segs: esc_segs.clone(),
                        tangent_end_coord: tang_end,
                        unary_cost_nm: cost,
                    });
                }

                item.candidates.push(StateCandidate {
                    state: EscapeState::ViaDrop {
                        layer: vlayer,
                        ring,
                    },
                    escape_layer: vlayer,
                    via_pos: Some(vpos),
                    via_kind: Some(vkind),
                    waypoints: post_wps,
                    pad_layer_segs: vec![(pad.position, vpos)],
                    esc_layer_segs: esc_segs,
                    tangent_end_coord: tang_end,
                    unary_cost_nm: cost
                        + if item.diff_pair.is_some() && !is_own_plane {
                            mm_to_nm(0.35)
                        } else {
                            0
                        },
                });
            }
        }
    }

    // 2. Solve exact O(n * |S|^2) Cyclic / Linear Perimeter DP!
    let is_closed_cycle = matches!(pkg_kind, PerimeterKind::Qfn | PerimeterKind::Qfp);
    let (chosen_indices, total_cost_nm) = if pkg_kind == PerimeterKind::DualRowConnector {
        // Solve outer row (row_group == 0) and inner row (row_group == 1) linearly.
        let mut chosen = vec![None; ordered.len()];
        let mut cost_sum = 0_i64;
        for rg in [0u8, 1u8] {
            let sub_idx: Vec<usize> = ordered
                .iter()
                .enumerate()
                .filter(|(_, o)| o.row_group == rg)
                .map(|(i, _)| i)
                .collect();
            if sub_idx.is_empty() {
                continue;
            }
            let (sub_chosen, sub_cost) = run_dp_chain(
                &ordered,
                &sub_idx,
                false,
                min_trace_sep,
                min_via_sep,
                via_r + 0.5 * fan_w + via_track_clr,
            );
            for (k, &orig_i) in sub_idx.iter().enumerate() {
                chosen[orig_i] = sub_chosen[k];
            }
            cost_sum = cost_sum.saturating_add(sub_cost);
        }
        (chosen, cost_sum)
    } else {
        let all_idx: Vec<usize> = (0..ordered.len()).collect();
        run_dp_chain(
            &ordered,
            &all_idx,
            is_closed_cycle,
            min_trace_sep,
            min_via_sep,
            via_r + 0.5 * fan_w + via_track_clr,
        )
    };

    // 3. Emit PlannedEscape entries + per-side EscapeCongestionSummary.
    let mut plans: Vec<PlannedEscape> = Vec::with_capacity(ordered.len() + ep_indices.len());
    let mut side_acc: BTreeMap<PackageSide, SideAccum> = BTreeMap::new();
    let mut blocked_pads: Vec<PadId> = Vec::new();
    let mut escaped_count = 0usize;

    for (i, item) in ordered.iter().enumerate() {
        let pad = &inst_pads[item.pad_idx];
        let acc = side_acc.entry(item.side).or_default();
        acc.pad_count += 1;

        if let Some(ci) = chosen_indices[i] {
            let cand = &item.candidates[ci];
            escaped_count += 1;
            acc.escaped_count += 1;
            acc.cost_sum_nm = acc.cost_sum_nm.saturating_add(cand.unary_cost_nm);
            match cand.state {
                EscapeState::DirectTop { .. } => acc.direct_count += 1,
                EscapeState::ViaDrop { .. } => acc.via_drop_count += 1,
                EscapeState::InwardCenter => acc.inward_count += 1,
                EscapeState::CoupledPairEscape { .. } => acc.coupled_pair_count += 1,
            }
            plans.push(PlannedEscape {
                pad_idx: item.pad_idx,
                escape_layer: cand.escape_layer,
                via_pos: cand.via_pos,
                via_kind: cand.via_kind,
                via_fill: ViaFill::None,
                waypoints: cand.waypoints.clone(),
                ring_depth: match cand.state {
                    EscapeState::ViaDrop { ring, .. }
                    | EscapeState::CoupledPairEscape { ring, .. } => usize::from(ring),
                    _ => 0,
                },
            });
        } else {
            acc.blocked_count += 1;
            blocked_pads.push(pad.pad);
        }
    }

    // Also include exposed pad(s) (`EP`) if they have an own plane to stitch via-in-pad!
    for &ep_idx in &ep_indices {
        let ep = &inst_pads[ep_idx];
        let own_planes = own_plane_layers(project, ep.net);
        let acc = side_acc.entry(PackageSide::Interior).or_default();
        acc.pad_count += 1;
        if let Some(&pl) = own_planes.first()
            && via_class::check_change(project, ep.net, pl, true).is_ok()
        {
            escaped_count += 1;
            acc.escaped_count += 1;
            acc.via_drop_count += 1;
            plans.push(PlannedEscape {
                pad_idx: ep_idx,
                escape_layer: pl,
                via_pos: Some(ep.position),
                via_kind: Some(ViaSiteKind::Through),
                via_fill: ViaFill::None,
                waypoints: Vec::new(),
                ring_depth: 0,
            });
        } else {
            // EP without an own plane is typically stitched by thermal farm / copper fill later;
            // still record as escaped if same-net perimeter pins tied into it.
            let has_tie = plans
                .iter()
                .any(|p| inst_pads[p.pad_idx].net == ep.net && p.waypoints.contains(&ep.position));
            if has_tie {
                escaped_count += 1;
                acc.escaped_count += 1;
            }
        }
    }

    let mut sides: Vec<SideEscapeCongestion> = Vec::new();
    let mut max_side_pressure = 0u32;
    for (side, acc) in side_acc {
        let avg_cost = if acc.escaped_count > 0 {
            acc.cost_sum_nm / (acc.escaped_count as i64)
        } else {
            0
        };
        // Pressure combines blocked ratio (heavy weight) + via-drop ratio + excess cost.
        let blocked_ppm = if acc.pad_count > 0 {
            ((acc.blocked_count as u64) * 1_000_000 / (acc.pad_count as u64)) as u32
        } else {
            0
        };
        let via_ppm = if acc.pad_count > 0 {
            ((acc.via_drop_count as u64) * 350_000 / (acc.pad_count as u64)) as u32
        } else {
            0
        };
        let pressure_ppm = blocked_ppm.saturating_add(via_ppm).min(2_000_000);
        max_side_pressure = max_side_pressure.max(pressure_ppm);
        sides.push(SideEscapeCongestion {
            side,
            outward_normal: side.outward_normal_i8(),
            pad_count: acc.pad_count,
            escaped_count: acc.escaped_count,
            blocked_count: acc.blocked_count,
            direct_count: acc.direct_count,
            via_drop_count: acc.via_drop_count,
            inward_count: acc.inward_count,
            coupled_pair_count: acc.coupled_pair_count,
            avg_escape_cost_nm: avg_cost,
            pressure_ppm,
        });
    }

    let total_pads = ordered.len() + ep_indices.len();
    let comp_blocked_ppm = if total_pads > 0 {
        ((blocked_pads.len() as u64) * 1_000_000 / (total_pads as u64)) as u32
    } else {
        0
    };
    let comp_pressure = comp_blocked_ppm.max(max_side_pressure);

    let congestion = ComponentEscapeCongestion {
        instance: inst_id,
        designator: desig,
        package_kind: pkg_kind,
        pitch_nm: Nm::from_mm_f64_rounded(pitch).unwrap_or(Nm::const_new(500_000)),
        total_pads,
        escaped_pads: escaped_count,
        blocked_pads,
        sides,
        total_cost_nm,
        pressure_ppm: comp_pressure,
    };

    PerimeterDpSolution {
        plans,
        total_cost_nm,
        congestion,
        preflight,
    }
}

#[derive(Default)]
struct SideAccum {
    pad_count: usize,
    escaped_count: usize,
    blocked_count: usize,
    direct_count: usize,
    via_drop_count: usize,
    inward_count: usize,
    coupled_pair_count: usize,
    cost_sum_nm: i64,
}

/// Core exact $O(n \cdot |S|^2)$ DP over an ordered sequence of perimeter pads
/// (with cyclic wrap-around when `closed_cycle == true`).
fn run_dp_chain(
    ordered: &[OrderedPad],
    indices: &[usize],
    closed_cycle: bool,
    min_trace_sep: f64,
    min_via_sep: f64,
    min_via_track_sep: f64,
) -> (Vec<Option<usize>>, i64) {
    let m = indices.len();
    if m == 0 {
        return (Vec::new(), 0);
    }

    // Filter to pads that have at least one legal candidate; pads with 0 candidates
    // remain `None` (explicitly reported blocked) without breaking the chain for neighbors.
    let active_pos: Vec<usize> = (0..m)
        .filter(|&k| !ordered[indices[k]].candidates.is_empty())
        .collect();
    let k_len = active_pos.len();
    if k_len == 0 {
        return (vec![None; m], 0);
    }
    if k_len == 1 {
        let p0 = &ordered[indices[active_pos[0]]];
        let best_c = p0
            .candidates
            .iter()
            .enumerate()
            .min_by_key(|(ci, c)| (c.unary_cost_nm, *ci))
            .map(|(ci, c)| (ci, c.unary_cost_nm));
        let mut out = vec![None; m];
        if let Some((ci, cost)) = best_c {
            out[active_pos[0]] = Some(ci);
            return (out, cost);
        }
        return (out, 0);
    }

    let s0_count = ordered[indices[active_pos[0]]].candidates.len();
    let run_closed = closed_cycle && k_len >= 3;
    let start_choices: Vec<Option<usize>> = if run_closed {
        (0..s0_count).map(Some).collect()
    } else {
        vec![None]
    };

    let mut best_global_cost = i64::MAX;
    let mut best_global_seq: Option<Vec<usize>> = None;

    for fixed_start in start_choices {
        let mut dp: Vec<Vec<i64>> = active_pos
            .iter()
            .map(|&pos| vec![i64::MAX; ordered[indices[pos]].candidates.len()])
            .collect();
        let mut parent: Vec<Vec<usize>> = active_pos
            .iter()
            .map(|&pos| vec![usize::MAX; ordered[indices[pos]].candidates.len()])
            .collect();

        let p0 = &ordered[indices[active_pos[0]]];
        match fixed_start {
            Some(s0) => {
                dp[0][s0] = p0.candidates[s0].unary_cost_nm;
            }
            None => {
                for (si, cand) in p0.candidates.iter().enumerate() {
                    dp[0][si] = cand.unary_cost_nm;
                }
            }
        }

        for step in 1..k_len {
            let prev_item = &ordered[indices[active_pos[step - 1]]];
            let cur_item = &ordered[indices[active_pos[step]]];
            let adjacent_phys = active_pos[step] == active_pos[step - 1] + 1;

            for (sc, cur_cand) in cur_item.candidates.iter().enumerate() {
                let mut best_prev_cost = i64::MAX;
                let mut best_sp = usize::MAX;
                for (sp, prev_cand) in prev_item.candidates.iter().enumerate() {
                    let prev_dp = dp[step - 1][sp];
                    if prev_dp == i64::MAX {
                        continue;
                    }
                    let tcost = if adjacent_phys {
                        transition_cost_nm(
                            prev_item,
                            prev_cand,
                            cur_item,
                            cur_cand,
                            min_trace_sep,
                            min_via_sep,
                            min_via_track_sep,
                        )
                    } else {
                        Some(0)
                    };
                    let Some(tc) = tcost else {
                        continue;
                    };
                    let total = prev_dp
                        .saturating_add(tc)
                        .saturating_add(cur_cand.unary_cost_nm);
                    if total < best_prev_cost {
                        best_prev_cost = total;
                        best_sp = sp;
                    }
                }
                dp[step][sc] = best_prev_cost;
                parent[step][sc] = best_sp;
            }
        }

        let last_step = k_len - 1;
        let last_item = &ordered[indices[active_pos[last_step]]];
        let wraps_phys = run_closed && active_pos[0] == 0 && active_pos[last_step] + 1 == m;

        for (sn, last_cand) in last_item.candidates.iter().enumerate() {
            let end_dp = dp[last_step][sn];
            if end_dp == i64::MAX {
                continue;
            }
            let close_cost = if let Some(s0) = fixed_start
                && wraps_phys
            {
                let Some(tc) = transition_cost_nm(
                    last_item,
                    last_cand,
                    p0,
                    &p0.candidates[s0],
                    min_trace_sep,
                    min_via_sep,
                    min_via_track_sep,
                ) else {
                    continue;
                };
                tc
            } else {
                0
            };
            let total = end_dp.saturating_add(close_cost);
            if total < best_global_cost {
                best_global_cost = total;
                let mut seq = vec![0usize; k_len];
                let mut cur_s = sn;
                for step in (0..k_len).rev() {
                    seq[step] = cur_s;
                    if step > 0 {
                        cur_s = parent[step][cur_s];
                    }
                }
                best_global_seq = Some(seq);
            }
        }
    }

    let mut out = vec![None; m];
    if let Some(seq) = best_global_seq {
        for (step, &ci) in seq.iter().enumerate() {
            out[active_pos[step]] = Some(ci);
        }
        return (out, best_global_cost);
    }

    // Graceful fallback if strict cyclic coupling hit an infeasible corner:
    // greedily assign non-conflicting lowest-cost candidates in order so all
    // feasible pads still escape and only truly blocked pads are reported.
    let mut chosen_cands: Vec<&StateCandidate> = Vec::new();
    let mut fallback_cost = 0_i64;
    for &pos in &active_pos {
        let item = &ordered[indices[pos]];
        let mut sorted: Vec<(usize, i64)> = item
            .candidates
            .iter()
            .enumerate()
            .map(|(ci, c)| (ci, c.unary_cost_nm))
            .collect();
        sorted.sort_by_key(|&(ci, cost)| (cost, ci));
        for (ci, cost) in sorted {
            let cand = &item.candidates[ci];
            let ok = chosen_cands.iter().all(|prev| {
                candidates_geometrically_compatible(
                    prev,
                    cand,
                    min_trace_sep,
                    min_via_sep,
                    min_via_track_sep,
                )
            });
            if ok {
                out[pos] = Some(ci);
                chosen_cands.push(cand);
                fallback_cost = fallback_cost.saturating_add(cost);
                break;
            }
        }
    }
    (out, fallback_cost)
}

/// Pairwise transition cost between consecutive perimeter pads `a -> b`.
/// Returns `None` if the two escape geometries cross or violate clearance.
fn transition_cost_nm(
    item_a: &OrderedPad,
    a: &StateCandidate,
    item_b: &OrderedPad,
    b: &StateCandidate,
    min_trace_sep: f64,
    min_via_sep: f64,
    min_via_track_sep: f64,
) -> Option<i64> {
    // 1. Strict monotonic non-crossing order along the same side on DirectTop.
    if item_a.side == item_b.side
        && item_a.row_group == item_b.row_group
        && a.escape_layer == b.escape_layer
        && a.via_pos.is_none()
        && b.via_pos.is_none()
        && b.tangent_end_coord + 1e-4 < a.tangent_end_coord
    {
        return None;
    }

    // 2. Exact geometric clearance between segments & vias of `a` and `b`.
    if !candidates_geometrically_compatible(a, b, min_trace_sep, min_via_sep, min_via_track_sep) {
        return None;
    }

    // 3. Coupled differential-pair transition scoring.
    let same_diff_pair = matches!(
        (item_a.diff_pair, item_b.diff_pair),
        (Some((pa, pol_a)), Some((pb, pol_b))) if pa == pb && pol_a != pol_b
    );
    if same_diff_pair {
        let both_coupled = matches!(
            (a.state, b.state),
            (
                EscapeState::CoupledPairEscape { layer: la, .. },
                EscapeState::CoupledPairEscape { layer: lb, .. }
            ) if la == lb
        );
        if both_coupled {
            return Some(0);
        }
        if a.escape_layer == b.escape_layer {
            return Some(mm_to_nm(0.25));
        }
        // Heavily penalize splitting a coupled differential pair across layers.
        return Some(mm_to_nm(3.5));
    }

    // Encourage smooth ring progression when adjacent pins both drop vias.
    let via_transition = match (a.state, b.state) {
        (EscapeState::ViaDrop { ring: ra, .. }, EscapeState::ViaDrop { ring: rb, .. })
            if ra == rb =>
        {
            mm_to_nm(0.10)
        }
        _ => 0,
    };
    Some(via_transition)
}

fn candidates_geometrically_compatible(
    a: &StateCandidate,
    b: &StateCandidate,
    min_trace_sep: f64,
    min_via_sep: f64,
    min_via_track_sep: f64,
) -> bool {
    // Via-to-via spacing (through vias collide across all layers).
    if let (Some(va), Some(vb)) = (a.via_pos, b.via_pos)
        && distance(va, vb) + 1e-6 < min_via_sep
    {
        return false;
    }
    // Pad-layer segment vs pad-layer segment clearance (ignoring tiny pad-center jitter).
    for &(a0, a1) in &a.pad_layer_segs {
        for &(b0, b1) in &b.pad_layer_segs {
            if seg_seg_distance(a0, a1, b0, b1) + 1e-6 < min_trace_sep {
                return false;
            }
        }
    }
    // Same escape-layer post-via segment clearance.
    if a.escape_layer == b.escape_layer {
        for &(a0, a1) in &a.esc_layer_segs {
            for &(b0, b1) in &b.esc_layer_segs {
                if seg_seg_distance(a0, a1, b0, b1) + 1e-6 < min_trace_sep {
                    return false;
                }
            }
        }
    }
    // Via of `a` vs pad-layer / same-layer segments of `b` and vice versa.
    if let Some(va) = a.via_pos {
        for &(b0, b1) in &b.pad_layer_segs {
            if point_seg_dist(va, b0, b1) + 1e-6 < min_via_track_sep {
                return false;
            }
        }
        for &(b0, b1) in &b.esc_layer_segs {
            if point_seg_dist(va, b0, b1) + 1e-6 < min_via_track_sep {
                return false;
            }
        }
    }
    if let Some(vb) = b.via_pos {
        for &(a0, a1) in &a.pad_layer_segs {
            if point_seg_dist(vb, a0, a1) + 1e-6 < min_via_track_sep {
                return false;
            }
        }
        for &(a0, a1) in &a.esc_layer_segs {
            if point_seg_dist(vb, a0, a1) + 1e-6 < min_via_track_sep {
                return false;
            }
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn build_ordered_pads(
    pads: &[WorldPad],
    perim_indices: &[usize],
    kind: PerimeterKind,
    min_x: f64,
    max_x: f64,
    min_y: f64,
    max_y: f64,
    obstacles: &PreflightObstacles,
    net_to_pair: &BTreeMap<Id, (DiffPairId, bool)>,
    net_targets: &BTreeMap<Id, Vec<Point>>,
) -> Vec<OrderedPad> {
    let ratsnest_for = |pad: &WorldPad| -> Option<[f64; 2]> {
        let targets = net_targets.get(&pad.net)?;
        if targets.is_empty() {
            return None;
        }
        let n = targets.len() as f64;
        let tx = targets.iter().map(|p| p[0]).sum::<f64>() / n;
        let ty = targets.iter().map(|p| p[1]).sum::<f64>() / n;
        let dx = tx - pad.position[0];
        let dy = ty - pad.position[1];
        let len = dx.hypot(dy);
        (len > 1e-4).then_some([dx / len, dy / len])
    };

    match kind {
        PerimeterKind::SingleRowConnector => {
            let horizontal = (max_x - min_x).abs() >= (max_y - min_y).abs();
            // Pick the open normal direction (prefers side with more board room).
            let (side, out_n, ccw_t) = if horizontal {
                let mid_x = 0.5 * (min_x + max_x);
                let y = 0.5 * (min_y + max_y);
                let north_ok = obstacles.point_inside_board([mid_x, y + 2.0], 0.2);
                let south_ok = obstacles.point_inside_board([mid_x, y - 2.0], 0.2);
                if north_ok && !south_ok {
                    (PackageSide::North, [0.0, 1.0], [1.0, 0.0])
                } else if south_ok && !north_ok {
                    (PackageSide::South, [0.0, -1.0], [1.0, 0.0])
                } else {
                    (PackageSide::North, [0.0, 1.0], [1.0, 0.0])
                }
            } else {
                let x = 0.5 * (min_x + max_x);
                let mid_y = 0.5 * (min_y + max_y);
                let east_ok = obstacles.point_inside_board([x + 2.0, mid_y], 0.2);
                let west_ok = obstacles.point_inside_board([x - 2.0, mid_y], 0.2);
                if east_ok && !west_ok {
                    (PackageSide::East, [1.0, 0.0], [0.0, 1.0])
                } else if west_ok && !east_ok {
                    (PackageSide::West, [-1.0, 0.0], [0.0, 1.0])
                } else {
                    (PackageSide::East, [1.0, 0.0], [0.0, 1.0])
                }
            };
            let mut list: Vec<usize> = perim_indices.to_vec();
            list.sort_by(|&a, &b| {
                let ca = pads[a].position[0] * ccw_t[0] + pads[a].position[1] * ccw_t[1];
                let cb = pads[b].position[0] * ccw_t[0] + pads[b].position[1] * ccw_t[1];
                ca.total_cmp(&cb).then(pads[a].pad.cmp(&pads[b].pad))
            });
            let side_len = list.len();
            list.into_iter()
                .enumerate()
                .map(|(rank, pi)| OrderedPad {
                    pad_idx: pi,
                    side,
                    out_n,
                    ccw_t,
                    rank_on_side: rank,
                    side_len,
                    row_group: 0,
                    diff_pair: net_to_pair.get(&pads[pi].net).copied(),
                    ratsnest_dir: ratsnest_for(&pads[pi]),
                    candidates: Vec::new(),
                })
                .collect()
        }
        PerimeterKind::DualRowConnector => {
            let horizontal = (max_x - min_x).abs() >= (max_y - min_y).abs();
            let mid_minor = if horizontal {
                0.5 * (min_y + max_y)
            } else {
                0.5 * (min_x + max_x)
            };
            let (outer_side, outer_n, tang, outer_is_high) = if horizontal {
                let mid_x = 0.5 * (min_x + max_x);
                let high_ok = obstacles.point_inside_board([mid_x, max_y + 2.0], 0.2);
                let low_ok = obstacles.point_inside_board([mid_x, min_y - 2.0], 0.2);
                if high_ok && !low_ok {
                    (PackageSide::North, [0.0, 1.0], [1.0, 0.0], true)
                } else if low_ok && !high_ok {
                    (PackageSide::South, [0.0, -1.0], [1.0, 0.0], false)
                } else {
                    (PackageSide::North, [0.0, 1.0], [1.0, 0.0], true)
                }
            } else {
                let mid_y = 0.5 * (min_y + max_y);
                let high_ok = obstacles.point_inside_board([max_x + 2.0, mid_y], 0.2);
                let low_ok = obstacles.point_inside_board([min_x - 2.0, mid_y], 0.2);
                if high_ok && !low_ok {
                    (PackageSide::East, [1.0, 0.0], [0.0, 1.0], true)
                } else if low_ok && !high_ok {
                    (PackageSide::West, [-1.0, 0.0], [0.0, 1.0], false)
                } else {
                    (PackageSide::East, [1.0, 0.0], [0.0, 1.0], true)
                }
            };
            let inner_side = match outer_side {
                PackageSide::North => PackageSide::South,
                PackageSide::South => PackageSide::North,
                PackageSide::East => PackageSide::West,
                PackageSide::West => PackageSide::East,
                PackageSide::Interior => PackageSide::Interior,
            };

            let mut outer_row = Vec::new();
            let mut inner_row = Vec::new();
            for &pi in perim_indices {
                let coord = if horizontal {
                    pads[pi].position[1]
                } else {
                    pads[pi].position[0]
                };
                let is_high = coord >= mid_minor;
                if is_high == outer_is_high {
                    outer_row.push(pi);
                } else {
                    inner_row.push(pi);
                }
            }
            let sort_along = |list: &mut Vec<usize>| {
                list.sort_by(|&a, &b| {
                    let ca = pads[a].position[0] * tang[0] + pads[a].position[1] * tang[1];
                    let cb = pads[b].position[0] * tang[0] + pads[b].position[1] * tang[1];
                    ca.total_cmp(&cb).then(pads[a].pad.cmp(&pads[b].pad))
                });
            };
            sort_along(&mut outer_row);
            sort_along(&mut inner_row);

            let mut out = Vec::with_capacity(outer_row.len() + inner_row.len());
            let o_len = outer_row.len();
            for (rank, pi) in outer_row.into_iter().enumerate() {
                out.push(OrderedPad {
                    pad_idx: pi,
                    side: outer_side,
                    out_n: outer_n,
                    ccw_t: tang,
                    rank_on_side: rank,
                    side_len: o_len,
                    row_group: 0,
                    diff_pair: net_to_pair.get(&pads[pi].net).copied(),
                    ratsnest_dir: ratsnest_for(&pads[pi]),
                    candidates: Vec::new(),
                });
            }
            let i_len = inner_row.len();
            for (rank, pi) in inner_row.into_iter().enumerate() {
                out.push(OrderedPad {
                    pad_idx: pi,
                    side: inner_side,
                    // Inner row keeps `outer_n` as its nominal outward axis so
                    // `inward_dir = -outer_n` points cleanly away from `outer_row`!
                    out_n: outer_n,
                    ccw_t: tang,
                    rank_on_side: rank,
                    side_len: i_len,
                    row_group: 1,
                    diff_pair: net_to_pair.get(&pads[pi].net).copied(),
                    ratsnest_dir: ratsnest_for(&pads[pi]),
                    candidates: Vec::new(),
                });
            }
            out
        }
        PerimeterKind::Qfn | PerimeterKind::Qfp => {
            let mut by_side: BTreeMap<PackageSide, Vec<usize>> = BTreeMap::new();
            for &pi in perim_indices {
                let p = &pads[pi];
                let d_left = (p.position[0] - min_x).abs();
                let d_right = (max_x - p.position[0]).abs();
                let d_bot = (p.position[1] - min_y).abs();
                let d_top = (max_y - p.position[1]).abs();
                let side = if d_bot <= d_left && d_bot <= d_right && d_bot <= d_top {
                    PackageSide::South
                } else if d_right <= d_left && d_right <= d_top {
                    PackageSide::East
                } else if d_top <= d_left {
                    PackageSide::North
                } else {
                    PackageSide::West
                };
                by_side.entry(side).or_default().push(pi);
            }
            // Counter-clockwise cyclic order around perimeter: South -> East -> North -> West.
            let mut out = Vec::with_capacity(perim_indices.len());
            for side in [
                PackageSide::South,
                PackageSide::East,
                PackageSide::North,
                PackageSide::West,
            ] {
                let Some(mut list) = by_side.remove(&side) else {
                    continue;
                };
                let ccw_t = side.ccw_tangent_f64();
                list.sort_by(|&a, &b| {
                    let ca = pads[a].position[0] * ccw_t[0] + pads[a].position[1] * ccw_t[1];
                    let cb = pads[b].position[0] * ccw_t[0] + pads[b].position[1] * ccw_t[1];
                    ca.total_cmp(&cb).then(pads[a].pad.cmp(&pads[b].pad))
                });
                let side_len = list.len();
                let out_n = side.outward_normal_f64();
                for (rank, pi) in list.into_iter().enumerate() {
                    out.push(OrderedPad {
                        pad_idx: pi,
                        side,
                        out_n,
                        ccw_t,
                        rank_on_side: rank,
                        side_len,
                        row_group: 0,
                        diff_pair: net_to_pair.get(&pads[pi].net).copied(),
                        ratsnest_dir: ratsnest_for(&pads[pi]),
                        candidates: Vec::new(),
                    });
                }
            }
            out
        }
    }
}

/// Pure read-only escape congestion analyzer exported for Track 3's outer
/// placement & rotation loop. Evaluates the exact cyclic perimeter DP on every
/// requested (or auto-selected fine-pitch perimeter) component WITHOUT mutating
/// the project or laying copper.
pub fn analyze_escape_congestion(project: &Project, instances: &[Id]) -> EscapeCongestionSummary {
    let (active_terminals_by_net, plane_nets) = fanout_net_obligations(project);
    let all_pads = layout::pads(project);
    let mut by_inst: BTreeMap<Id, Vec<WorldPad>> = BTreeMap::new();
    for p in all_pads {
        if !p.through
            && pad_has_fanout_obligation(project, &p, &active_terminals_by_net, &plane_nets)
        {
            by_inst.entry(p.instance).or_default().push(p);
        }
    }

    let targets: Vec<Id> = if instances.is_empty() {
        by_inst
            .iter()
            .filter(|(_, pads)| pads.len() >= 8)
            .map(|(&id, _)| id)
            .collect()
    } else {
        let mut v = instances.to_vec();
        v.sort_unstable();
        v.dedup();
        v
    };

    let mut summary = EscapeCongestionSummary::default();
    for inst_id in targets {
        let Some(pads) = by_inst.get(&inst_id) else {
            continue;
        };
        if pads.len() < 4 {
            continue;
        }
        let (min_x, max_x, min_y, max_y, pitch) = pads_bounds_and_pitch(pads);
        if instances.is_empty() && pitch > 0.65 {
            continue;
        }
        let sol = solve_perimeter_dp(
            project,
            None,
            inst_id,
            pads,
            min_x,
            max_x,
            min_y,
            max_y,
            pitch,
            &[],
            true,
            1.2,
            None,
        );
        summary.total_pads += sol.congestion.total_pads;
        summary.total_escaped_pads += sol.congestion.escaped_pads;
        summary.total_blocked_pads += sol.congestion.blocked_pads.len();
        summary.max_component_pressure_ppm = summary
            .max_component_pressure_ppm
            .max(sol.congestion.pressure_ppm);
        summary.components.push(sol.congestion);
    }
    summary
}

/// Run 8-heading pad-access preflight for `instance`, returning per-pad legal
/// heading bitmasks and QFN `pad|EP` portal clearance flags.
pub fn preflight_perimeter_access(project: &Project, instance: Id) -> Vec<PadAccessPreflight> {
    let (active_terminals_by_net, plane_nets) = fanout_net_obligations(project);
    let pads: Vec<WorldPad> = layout::pads(project)
        .into_iter()
        .filter(|p| {
            p.instance == instance
                && !p.through
                && pad_has_fanout_obligation(project, p, &active_terminals_by_net, &plane_nets)
        })
        .collect();
    if pads.is_empty() {
        return Vec::new();
    }
    let (min_x, max_x, min_y, max_y, pitch) = pads_bounds_and_pitch(&pads);
    solve_perimeter_dp(
        project,
        None,
        instance,
        &pads,
        min_x,
        max_x,
        min_y,
        max_y,
        pitch,
        &[],
        true,
        1.2,
        None,
    )
    .preflight
}

/// Evaluate escape congestion & ratsnest-aligned DP cost for `instance` at a
/// hypothetical board `rotation_mdeg`, enabling Track 3's placement loop to
/// rank 90° component orientations in microseconds without mutating `project`.
pub fn score_instance_escape_at_rotation(
    project: &Project,
    instance: Id,
    rotation_mdeg: Angle,
) -> Option<ComponentEscapeCongestion> {
    let mut trial = project.clone();
    let pl = trial
        .placements
        .iter_mut()
        .find(|p| p.instance == instance)?;
    pl.rotation_mdeg = rotation_mdeg;
    let summary = analyze_escape_congestion(&trial, &[instance]);
    summary.components.into_iter().next()
}

fn pads_bounds_and_pitch(pads: &[WorldPad]) -> (f64, f64, f64, f64, f64) {
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for p in pads {
        min_x = min_x.min(p.position[0]);
        max_x = max_x.max(p.position[0]);
        min_y = min_y.min(p.position[1]);
        max_y = max_y.max(p.position[1]);
    }
    let mut min_pitch = f64::INFINITY;
    for i in 0..pads.len() {
        for j in (i + 1)..pads.len() {
            let d = distance(pads[i].position, pads[j].position);
            if d > 0.05 && d < min_pitch {
                min_pitch = d;
            }
        }
    }
    let pitch = if min_pitch.is_finite() {
        min_pitch
    } else {
        0.5
    };
    (min_x, max_x, min_y, max_y, pitch)
}

fn snap_to_route_space_via(
    space: Option<&RouteSpace>,
    nom: Point,
    layer: CopperLayer,
    allow_microvia: bool,
    max_snap: f64,
) -> (Point, ViaSiteKind) {
    if let Some(sp) = space
        && let Some(vs) = sp
            .via_sites
            .iter()
            .filter(|vs| {
                (allow_microvia || vs.kind.is_through())
                    && vs.layers.contains(&layer)
                    && distance(vs.position, nom) <= max_snap
            })
            .min_by(|a, b| {
                distance(a.position, nom)
                    .total_cmp(&distance(b.position, nom))
                    .then(a.id.cmp(&b.id))
            })
    {
        return (vs.position, vs.kind);
    }
    (nom, ViaSiteKind::Through)
}

fn push_unique(vals: &mut Vec<f64>, v: f64, tol: f64) {
    if !vals.iter().any(|&x| (x - v).abs() <= tol) {
        vals.push(v);
    }
}

fn pad_to_pad_edge_gap(a: &WorldPad, b: &WorldPad) -> f64 {
    let dx = (a.position[0] - b.position[0]).abs() - 0.5 * (a.size[0] + b.size[0]);
    let dy = (a.position[1] - b.position[1]).abs() - 0.5 * (a.size[1] + b.size[1]);
    if dx > 0.0 && dy > 0.0 {
        dx.hypot(dy)
    } else {
        dx.max(dy)
    }
}

fn point_hits_rect_pad(pt: Point, pad: &WorldPad, inflate: f64) -> bool {
    let hx = 0.5 * pad.size[0] + inflate;
    let hy = 0.5 * pad.size[1] + inflate;
    (pt[0] - pad.position[0]).abs() < hx && (pt[1] - pad.position[1]).abs() < hy
}

fn seg_hits_rect_pad(a: Point, b: Point, pad: &WorldPad, inflate: f64) -> bool {
    // Sample start, end, and closest point along segment to pad center against inflated box.
    let hx = 0.5 * pad.size[0] + inflate;
    let hy = 0.5 * pad.size[1] + inflate;
    let c = pad.position;
    let vx = b[0] - a[0];
    let vy = b[1] - a[1];
    let len2 = vx * vx + vy * vy;
    let t = if len2 <= 1e-12 {
        0.0
    } else {
        (((c[0] - a[0]) * vx + (c[1] - a[1]) * vy) / len2).clamp(0.0, 1.0)
    };
    let closest = [a[0] + t * vx, a[1] + t * vy];
    for p in [a, b, closest] {
        if (p[0] - c[0]).abs() < hx && (p[1] - c[1]).abs() < hy {
            return true;
        }
    }
    false
}

fn point_seg_dist(p: Point, a: Point, b: Point) -> f64 {
    let vx = b[0] - a[0];
    let vy = b[1] - a[1];
    let len2 = vx * vx + vy * vy;
    if len2 <= 1e-12 {
        return distance(p, a);
    }
    let t = (((p[0] - a[0]) * vx + (p[1] - a[1]) * vy) / len2).clamp(0.0, 1.0);
    distance(p, [a[0] + t * vx, a[1] + t * vy])
}

/// Exact Euclidean distance between two closed 2D line segments `a0-a1` and `b0-b1`.
fn seg_seg_distance(a0: Point, a1: Point, b0: Point, b1: Point) -> f64 {
    if segments_intersect(a0, a1, b0, b1) {
        return 0.0;
    }
    point_seg_dist(a0, b0, b1)
        .min(point_seg_dist(a1, b0, b1))
        .min(point_seg_dist(b0, a0, a1))
        .min(point_seg_dist(b1, a0, a1))
}

fn orient2d(a: Point, b: Point, c: Point) -> f64 {
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

fn segments_intersect(a0: Point, a1: Point, b0: Point, b1: Point) -> bool {
    let d1 = orient2d(a0, a1, b0);
    let d2 = orient2d(a0, a1, b1);
    let d3 = orient2d(b0, b1, a0);
    let d4 = orient2d(b0, b1, a1);
    if ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0))
        && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0))
    {
        return true;
    }
    const EPS: f64 = 1e-9;
    let on_seg = |p: Point, q: Point, r: Point| -> bool {
        r[0] >= p[0].min(q[0]) - EPS
            && r[0] <= p[0].max(q[0]) + EPS
            && r[1] >= p[1].min(q[1]) - EPS
            && r[1] <= p[1].max(q[1]) + EPS
    };
    (d1.abs() <= EPS && on_seg(a0, a1, b0))
        || (d2.abs() <= EPS && on_seg(a0, a1, b1))
        || (d3.abs() <= EPS && on_seg(b0, b1, a0))
        || (d4.abs() <= EPS && on_seg(b0, b1, a1))
}
