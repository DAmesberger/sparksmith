//! Single-source-of-truth copper impact analysis for board outline resizes and
//! assembly link updates.
//!
//! Shared by `interface::assembly_link` (for `AssemblyPreview::copper_impact`)
//! and the desktop resize-reroute observer so both report identical affected
//! nets, stretched/detached tracks, opened airwires, stale fills, and copper
//! DRC deltas.
use crate::diagnostics::ObjectRef;
use crate::geometry::Point;
use crate::ids::{Id, PadId};
use crate::layout;
use crate::library::Outline;
use crate::model::board::{BoardShape, SolvedBoard};
use crate::model::{CopperLayer, Project};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Minimum board outline shift (width, height, edge, or sketch geometry) in mm
/// that qualifies as a major resize.
pub const MAJOR_RESIZE_MM: f64 = 2.0;

/// Tolerance when comparing against [`MAJOR_RESIZE_MM`] so an exact 2.0 mm
/// resize is not lost to floating-point rounding.
const RESIZE_EPS_MM: f64 = 1e-6;

/// Tolerance for detecting track/via/pad geometry changes across an update.
const COPPER_EPS_MM: f64 = 1e-4;

/// Maximum new copper DRC finding messages retained on [`CopperImpact`].
const MAX_IMPACT_FINDINGS: usize = 64;

/// Summary of how a major board resize affected routed nets (used by the
/// opt-in resize reroute banner).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResizeImpact {
    pub affected_nets: Vec<Id>,
    pub stretched_count: usize,
}

/// Summary of how a board-geometry or part-placement update affects routed
/// copper, pours, connectivity, and copper DRC findings.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct CopperImpact {
    /// Sorted, deduplicated net IDs whose copper stretched/changed, detached
    /// from a moved pad, opened an airwire, or gained a copper DRC finding.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub affected_nets: Vec<Id>,
    /// Human-readable net names matching `affected_nets`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub affected_net_names: Vec<String>,
    /// Count of affected nets whose track/via geometry changed directly.
    #[serde(default)]
    pub stretched_nets: usize,
    /// Count of individual track segments whose geometry changed or whose
    /// endpoint detached from a moved pad.
    #[serde(default)]
    pub affected_tracks: usize,
    /// Newly opened unrouted connections (positive delta in `board.unrouted`).
    #[serde(default)]
    pub opened_airwires: usize,
    /// Count of copper fills that are stale after the update.
    #[serde(default)]
    pub stale_fills: usize,
    /// Net delta in copper DRC findings (`after - before`; positive means new
    /// violations).
    #[serde(default)]
    pub drc_delta: i32,
    /// Newly introduced copper DRC finding messages (bounded).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub new_drc_findings: Vec<String>,
}

impl CopperImpact {
    /// Whether the update leaves copper, fills, airwires, and DRC unaffected.
    pub fn is_empty(&self) -> bool {
        self.affected_nets.is_empty()
            && self.affected_tracks == 0
            && self.opened_airwires == 0
            && self.stale_fills == 0
            && self.drc_delta <= 0
            && self.new_drc_findings.is_empty()
    }

    /// One-line human-readable summary of the copper impact.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if !self.affected_nets.is_empty() {
            let n = self.affected_nets.len();
            parts.push(format!("{n} affected net{}", if n == 1 { "" } else { "s" }));
        }
        if self.affected_tracks > 0 {
            let n = self.affected_tracks;
            parts.push(format!(
                "{n} track{} affected",
                if n == 1 { "" } else { "s" }
            ));
        }
        if self.opened_airwires > 0 {
            let n = self.opened_airwires;
            parts.push(format!(
                "{n} opened airwire{}",
                if n == 1 { "" } else { "s" }
            ));
        }
        if self.stale_fills > 0 {
            let n = self.stale_fills;
            parts.push(format!("{n} stale fill{}", if n == 1 { "" } else { "s" }));
        }
        if self.drc_delta > 0 {
            parts.push(format!("+{} DRC", self.drc_delta));
        } else if self.drc_delta < 0 {
            parts.push(format!("{} DRC", self.drc_delta));
        }
        if parts.is_empty() {
            "No copper impact".into()
        } else {
            parts.join(" · ")
        }
    }
}

/// Board outline bounding box `[min_x, min_y, max_x, max_y]` in mm.
pub fn board_bounds(project: &Project) -> [f64; 4] {
    let [bw, bh] = project.board_size_mm();
    match &project.board_shape {
        BoardShape::Rectangle => [0.0, 0.0, bw, bh],
        BoardShape::Sketch(sketch) => {
            let b = sketch.solved.bounds();
            if b.min.iter().all(|v| v.is_finite()) && b.max.iter().all(|v| v.is_finite()) {
                [b.min[0], b.min[1], b.max[0], b.max[1]]
            } else {
                [0.0, 0.0, bw, bh]
            }
        }
    }
}

/// Maximum delta across width, height, and all four bounding-box edges (mm).
pub fn bounds_shift(a: [f64; 4], b: [f64; 4]) -> f64 {
    let w_a = a[2] - a[0];
    let h_a = a[3] - a[1];
    let w_b = b[2] - b[0];
    let h_b = b[3] - b[1];
    [
        (a[0] - b[0]).abs(),
        (a[1] - b[1]).abs(),
        (a[2] - b[2]).abs(),
        (a[3] - b[3]).abs(),
        (w_a - w_b).abs(),
        (h_a - h_b).abs(),
    ]
    .into_iter()
    .fold(0.0_f64, f64::max)
}

fn point_distance(a: Point, b: Point) -> f64 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

fn outline_vertices(outline: &Outline) -> Vec<Point> {
    let mut pts = Vec::with_capacity(outline.segments.len() + 1);
    pts.push(outline.start.to_mm_f64());
    for seg in &outline.segments {
        pts.push(seg.to().to_mm_f64());
    }
    pts
}

/// Maximum vertex shift (mm) between two board outlines.
pub fn outline_shift(a: &Outline, b: &Outline) -> f64 {
    let va = outline_vertices(a);
    let vb = outline_vertices(b);
    if va.is_empty() || vb.is_empty() {
        return 0.0;
    }
    if va.len() == vb.len() {
        va.iter()
            .zip(vb.iter())
            .map(|(&p, &q)| point_distance(p, q))
            .fold(0.0_f64, f64::max)
    } else {
        let dir = |from: &[Point], to: &[Point]| -> f64 {
            from.iter()
                .map(|&p| {
                    to.iter()
                        .map(|&q| point_distance(p, q))
                        .fold(f64::INFINITY, f64::min)
                })
                .fold(0.0_f64, f64::max)
        };
        dir(&va, &vb).max(dir(&vb, &va))
    }
}

fn solved_geometry_shift(a: &SolvedBoard, b: &SolvedBoard) -> f64 {
    let mut max_shift = outline_shift(&a.outer, &b.outer);

    let edges_b: BTreeMap<&str, (Point, Point)> = b
        .edges
        .iter()
        .map(|e| (e.name.0.as_str(), (e.a.to_mm_f64(), e.b.to_mm_f64())))
        .collect();
    for edge in &a.edges {
        if let Some(&(ba, bb)) = edges_b.get(edge.name.0.as_str()) {
            max_shift = max_shift
                .max(point_distance(edge.a.to_mm_f64(), ba))
                .max(point_distance(edge.b.to_mm_f64(), bb));
        }
    }

    let holes_b: BTreeMap<u32, Point> = b.holes.iter().map(|h| (h.id.0, h.at_mm())).collect();
    for hole in &a.holes {
        if let Some(&bat) = holes_b.get(&hole.id.0) {
            max_shift = max_shift.max(point_distance(hole.at_mm(), bat));
        }
    }

    let cutouts_b: BTreeMap<u32, &Outline> = b
        .cutouts
        .iter()
        .filter_map(|c| c.id.map(|id| (id.0, &c.outline)))
        .collect();
    for cutout in &a.cutouts {
        if let Some(id) = cutout.id
            && let Some(other) = cutouts_b.get(&id.0)
        {
            max_shift = max_shift.max(outline_shift(&cutout.outline, other));
        }
    }

    max_shift
}

/// Returns `true` when the board outline shifted by `>= 2.0 mm` in bounding
/// box (width, height, or edge position) OR a board sketch parameter changed
/// with an outline geometry shift `>= 2.0 mm`.
pub fn is_major_outline_resize(prev: &Project, curr: &Project) -> bool {
    let bbox_delta = bounds_shift(board_bounds(prev), board_bounds(curr));
    if bbox_delta >= MAJOR_RESIZE_MM - RESIZE_EPS_MM {
        return true;
    }
    if let (BoardShape::Sketch(s_prev), BoardShape::Sketch(s_curr)) =
        (&prev.board_shape, &curr.board_shape)
        && s_prev.solved.values != s_curr.solved.values
        && solved_geometry_shift(&s_prev.solved, &s_curr.solved) >= MAJOR_RESIZE_MM - RESIZE_EPS_MM
    {
        return true;
    }
    false
}

#[derive(Clone, Copy, Debug)]
struct TrackGeom {
    start: Point,
    end: Point,
    layer: CopperLayer,
}

fn tracks_by_net(project: &Project) -> BTreeMap<Id, BTreeMap<Id, TrackGeom>> {
    let mut out: BTreeMap<Id, BTreeMap<Id, TrackGeom>> = BTreeMap::new();
    for track in &project.tracks {
        out.entry(track.net).or_default().insert(
            track.id,
            TrackGeom {
                start: track.start_mm(),
                end: track.end_mm(),
                layer: track.layer,
            },
        );
    }
    out
}

fn vias_by_net(project: &Project) -> BTreeMap<Id, BTreeMap<Id, Point>> {
    let mut out: BTreeMap<Id, BTreeMap<Id, Point>> = BTreeMap::new();
    for via in &project.vias {
        out.entry(via.net)
            .or_default()
            .insert(via.id, via.position_mm());
    }
    out
}

/// Detect nets whose tracks or vias changed geometry, plus the count of
/// individual track segments affected (changed or detached from a moved pad).
fn changed_copper(prev: &Project, curr: &Project) -> (BTreeSet<Id>, BTreeSet<Id>) {
    let prev_tracks = tracks_by_net(prev);
    let curr_tracks = tracks_by_net(curr);
    let prev_vias = vias_by_net(prev);
    let curr_vias = vias_by_net(curr);

    let mut changed_nets = BTreeSet::new();
    let mut changed_track_ids = BTreeSet::new();

    for net in &curr.nets {
        let id = net.id;
        let pt = prev_tracks.get(&id);
        let ct = curr_tracks.get(&id);
        let mut net_changed = false;
        match (pt, ct) {
            (None, None) => {}
            (Some(a), None) => {
                net_changed = true;
                changed_track_ids.extend(a.keys().copied());
            }
            (None, Some(b)) => {
                net_changed = true;
                changed_track_ids.extend(b.keys().copied());
            }
            (Some(a), Some(b)) => {
                for (tid, ga) in a {
                    match b.get(tid) {
                        None => {
                            net_changed = true;
                            changed_track_ids.insert(*tid);
                        }
                        Some(gb) => {
                            if ga.layer != gb.layer
                                || point_distance(ga.start, gb.start) > COPPER_EPS_MM
                                || point_distance(ga.end, gb.end) > COPPER_EPS_MM
                            {
                                net_changed = true;
                                changed_track_ids.insert(*tid);
                            }
                        }
                    }
                }
                for tid in b.keys() {
                    if !a.contains_key(tid) {
                        net_changed = true;
                        changed_track_ids.insert(*tid);
                    }
                }
            }
        }
        let pv = prev_vias.get(&id);
        let cv = curr_vias.get(&id);
        let vias_changed = match (pv, cv) {
            (None, None) => false,
            (Some(_), None) | (None, Some(_)) => true,
            (Some(a), Some(b)) => {
                a.len() != b.len()
                    || a.iter().any(|(vid, pa)| match b.get(vid) {
                        None => true,
                        Some(pb) => point_distance(*pa, *pb) > COPPER_EPS_MM,
                    })
            }
        };
        if net_changed || vias_changed {
            changed_nets.insert(id);
        }
    }

    // Also catch tracks left behind at a moved part's previous pad location
    // (when the part moved without rubberbanding its tracks).
    let prev_pads: BTreeMap<(Id, PadId), (Id, Point)> = layout::pads(prev)
        .into_iter()
        .map(|p| ((p.instance, p.pad), (p.net, p.position)))
        .collect();
    let curr_pads: BTreeMap<(Id, PadId), Point> = layout::pads(curr)
        .into_iter()
        .map(|p| ((p.instance, p.pad), p.position))
        .collect();
    let mut moved_pad_old_centers: Vec<(Id, Point)> = Vec::new();
    for (key, (net, old_pt)) in &prev_pads {
        if let Some(&new_pt) = curr_pads.get(key)
            && point_distance(*old_pt, new_pt) > COPPER_EPS_MM
        {
            moved_pad_old_centers.push((*net, *old_pt));
        }
    }
    if !moved_pad_old_centers.is_empty() {
        for track in &curr.tracks {
            let s = track.start_mm();
            let e = track.end_mm();
            let detached = moved_pad_old_centers.iter().any(|(net, old_pt)| {
                *net == track.net
                    && (point_distance(s, *old_pt) <= COPPER_EPS_MM
                        || point_distance(e, *old_pt) <= COPPER_EPS_MM)
            });
            if detached {
                changed_track_ids.insert(track.id);
                if curr.net(track.net).is_some() {
                    changed_nets.insert(track.net);
                }
            }
        }
    }

    (changed_nets, changed_track_ids)
}

fn is_copper_drc_code(code: &str) -> bool {
    matches!(
        code,
        "board.unrouted"
            | "board.clearance"
            | "board.overlap"
            | "board.outside_outline"
            | "board.edge_clearance"
            | "keepout.track"
            | "keepout.via"
            | "board.via_class"
            | "board.class_layer"
            | "board.via_dangling"
    )
}

struct CopperFindingRow {
    code: String,
    message: String,
    nets: BTreeSet<Id>,
}

fn copper_findings_with_nets(project: &Project) -> Vec<CopperFindingRow> {
    let track_net: BTreeMap<Id, Id> = project.tracks.iter().map(|t| (t.id, t.net)).collect();
    let via_net: BTreeMap<Id, Id> = project.vias.iter().map(|v| (v.id, v.net)).collect();
    let pad_net: BTreeMap<(Id, PadId), Id> = layout::pads(project)
        .into_iter()
        .map(|p| ((p.instance, p.pad), p.net))
        .collect();

    let mut out = Vec::new();
    for finding in layout::checks(project, &Default::default()) {
        if !is_copper_drc_code(finding.code.as_str()) {
            continue;
        }
        let mut nets = BTreeSet::new();
        for obj in &finding.objects {
            match *obj {
                ObjectRef::Net { id } => {
                    if project.net(id).is_some() {
                        nets.insert(id);
                    }
                }
                ObjectRef::Track { id } => {
                    if let Some(&net) = track_net.get(&id) {
                        nets.insert(net);
                    }
                }
                ObjectRef::Via { id } => {
                    if let Some(&net) = via_net.get(&id) {
                        nets.insert(net);
                    }
                }
                ObjectRef::Pad { instance, pad } | ObjectRef::PadVia { instance, pad, .. } => {
                    if let Some(&net) = pad_net.get(&(instance, pad)) {
                        nets.insert(net);
                    }
                }
                _ => {}
            }
        }
        out.push(CopperFindingRow {
            code: finding.code.as_str().to_owned(),
            message: finding.message,
            nets,
        });
    }
    out
}

/// Analyze full copper impact between `before` and `after` (for assembly update
/// previews and mechanical co-design impact reviews).
pub fn analyze_copper_impact(before: &Project, after: &Project) -> CopperImpact {
    let (stretched_nets_set, affected_track_ids) = changed_copper(before, after);

    let prev_findings = copper_findings_with_nets(before);
    let curr_findings = copper_findings_with_nets(after);

    let prev_unrouted = prev_findings
        .iter()
        .filter(|f| f.code == "board.unrouted")
        .count();
    let curr_unrouted = curr_findings
        .iter()
        .filter(|f| f.code == "board.unrouted")
        .count();
    let opened_airwires = curr_unrouted.saturating_sub(prev_unrouted);

    let mut prev_counts: BTreeMap<(String, String), usize> = BTreeMap::new();
    for row in &prev_findings {
        *prev_counts
            .entry((row.code.clone(), row.message.clone()))
            .or_insert(0) += 1;
    }

    let mut curr_seen: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut new_finding_nets = BTreeSet::new();
    let mut new_drc_findings = Vec::new();
    for row in &curr_findings {
        let key = (row.code.clone(), row.message.clone());
        let idx = curr_seen.entry(key.clone()).or_insert(0);
        *idx += 1;
        let prev_count = prev_counts.get(&key).copied().unwrap_or(0);
        if *idx > prev_count {
            new_finding_nets.extend(
                row.nets
                    .iter()
                    .copied()
                    .filter(|id| after.net(*id).is_some()),
            );
            if new_drc_findings.len() < MAX_IMPACT_FINDINGS {
                new_drc_findings.push(row.message.clone());
            }
        }
    }

    let prev_stale_fills = before
        .fills
        .iter()
        .filter(|f| layout::fill::is_stale(before, f))
        .count();
    let curr_stale_fills = after
        .fills
        .iter()
        .filter(|f| layout::fill::is_stale(after, f))
        .count();
    // Report stale fills whenever fills exist and are stale after an update
    // that changed board shape, parts, or copper (or newly became stale).
    let geometry_changed = before.board_shape != after.board_shape
        || before.board_size != after.board_size
        || before.placements != after.placements
        || !affected_track_ids.is_empty();
    let stale_fills = if curr_stale_fills > prev_stale_fills || geometry_changed {
        curr_stale_fills
    } else {
        0
    };

    let drc_delta = i32::try_from(curr_findings.len()).unwrap_or(i32::MAX)
        - i32::try_from(prev_findings.len()).unwrap_or(i32::MAX);

    let affected_nets: Vec<Id> = stretched_nets_set
        .union(&new_finding_nets)
        .copied()
        .collect();
    let affected_net_names: Vec<String> = affected_nets
        .iter()
        .map(|&id| after.net_name(id).to_owned())
        .collect();

    CopperImpact {
        affected_nets,
        affected_net_names,
        stretched_nets: stretched_nets_set.len(),
        affected_tracks: affected_track_ids.len(),
        opened_airwires,
        stale_fills,
        drc_delta,
        new_drc_findings,
    }
}

/// Analyze a revision transition `prev -> curr` for the opt-in resize reroute
/// banner. Returns `Some(ResizeImpact)` only when:
/// 1. The outline shifted significantly (`>= 2.0 mm`),
/// 2. The board already had routed copper (`!prev.tracks.is_empty() && !curr.tracks.is_empty()`),
/// 3. At least one net had its copper stretched/changed or gained a new copper
///    DRC finding.
pub fn analyze_resize(prev: &Project, curr: &Project) -> Option<ResizeImpact> {
    if !is_major_outline_resize(prev, curr) {
        return None;
    }
    if prev.tracks.is_empty() || curr.tracks.is_empty() {
        return None;
    }
    let impact = analyze_copper_impact(prev, curr);
    if impact.affected_nets.is_empty() {
        return None;
    }
    Some(ResizeImpact {
        affected_nets: impact.affected_nets,
        stretched_count: impact.stretched_nets,
    })
}
