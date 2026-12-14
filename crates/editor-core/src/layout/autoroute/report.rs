//! `layout.route_report`: per-net routing status, layers, lengths, vias,
//! detour factors, compact lines, and cuts/blockers for open nets
//! (`docs/design/autorouter.md` §5).
use super::connect::own_plane_layers;
use super::diagnostics::{RouteDiagnostics, diagnose_board};
use super::floorplan::nets_leaving_floorplan_corridors;
use super::profile::RoutingProfile;
use super::topo::CutReport;
use crate::geometry::Point;
use crate::ids::Id;
use crate::layout::connectivity::CopperGraph;
use crate::model::{CopperLayer, Project};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Routing completion status of one net.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NetRouteStatus {
    /// Every pad of the net lies in one connected copper island (or joins its
    /// own board-wide fill layer).
    Routed,
    /// Some copper exists, but open connections remain.
    Partial,
    /// No routed copper yet and open connections remain.
    Open,
}

/// Per-net row in `layout.route_report` and `layout.autoroute`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct NetRouteRow {
    pub net: Id,
    pub name: String,
    pub status: NetRouteStatus,
    pub open_connections: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layers: Vec<CopperLayer>,
    pub length_mm: f64,
    pub vias: usize,
    pub detour_factor: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left_corridor: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cuts: Vec<CutReport>,
    /// Compact one-line summary (`"ok   USB_DP top 26.4mm vias0 detour1.06"`).
    pub line: String,
}

/// Board-wide read report (`layout.route_report`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RouteReport {
    pub nets_total: usize,
    pub nets_routed: usize,
    pub nets_open: usize,
    pub open_connections: usize,
    pub total_tracks: usize,
    pub total_vias: usize,
    pub total_length_mm: f64,
    pub nets: Vec<NetRouteRow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<RouteDiagnostics>,
}

/// Compute a fresh `RouteReport` for `project` from its `CopperGraph` and copper.
pub fn route_report(
    project: &Project,
    extra_blockers: &BTreeMap<Id, (Option<String>, Vec<CutReport>)>,
    left_corridors: &BTreeSet<Id>,
) -> RouteReport {
    route_report_with_diagnostics(project, extra_blockers, left_corridors, None)
}

/// Compute a fresh `RouteReport` including recomputed open-net cut blockers,
/// left-corridor detection, and structured [`RouteDiagnostics`].
pub fn route_report_diagnosed(project: &Project, profile: &RoutingProfile) -> RouteReport {
    let (blockers, left_corridors, diagnostics) = diagnose_board(project, profile);
    route_report_with_diagnostics(project, &blockers, &left_corridors, Some(diagnostics))
}

/// Compute a fresh `RouteReport` with caller-provided blockers, left corridors,
/// and optional [`RouteDiagnostics`].
pub fn route_report_with_diagnostics(
    project: &Project,
    extra_blockers: &BTreeMap<Id, (Option<String>, Vec<CutReport>)>,
    left_corridors: &BTreeSet<Id>,
    diagnostics: Option<RouteDiagnostics>,
) -> RouteReport {
    let graph = CopperGraph::of(project);
    let airwires = graph.airwires();
    let fp_left_corridors = nets_leaving_floorplan_corridors(project);

    let mut open_by_net: BTreeMap<Id, usize> = BTreeMap::new();
    for (a, _) in &airwires {
        *open_by_net.entry(a.net).or_default() += 1;
    }

    let mut pads_by_net: BTreeMap<Id, Vec<Point>> = BTreeMap::new();
    for p in graph.pads() {
        pads_by_net.entry(p.net).or_default().push(p.position);
    }

    let mut layers_by_net: BTreeMap<Id, BTreeSet<CopperLayer>> = BTreeMap::new();
    let mut length_by_net: BTreeMap<Id, f64> = BTreeMap::new();
    let mut track_count_by_net: BTreeMap<Id, usize> = BTreeMap::new();
    for t in &project.tracks {
        layers_by_net.entry(t.net).or_default().insert(t.layer);
        *length_by_net.entry(t.net).or_default() += euclid(t.start_mm(), t.end_mm());
        *track_count_by_net.entry(t.net).or_default() += 1;
    }

    let mut vias_by_net: BTreeMap<Id, usize> = BTreeMap::new();
    for v in &project.vias {
        *vias_by_net.entry(v.net).or_default() += 1;
    }

    let mut rows = Vec::new();
    let mut lines = Vec::new();
    let mut nets_routed = 0usize;
    let mut nets_open = 0usize;
    let mut total_open_conns = 0usize;
    let mut total_length_mm = 0.0;

    let mut sorted_nets: Vec<&crate::model::Net> = project.nets.iter().collect();
    sorted_nets.sort_by_key(|n| n.id);

    for net in sorted_nets {
        let pad_pts = pads_by_net.get(&net.id).map(Vec::as_slice).unwrap_or(&[]);
        if pad_pts.len() < 2 {
            continue;
        }
        let own_planes = own_plane_layers(project, net.id);
        let open = open_by_net.get(&net.id).copied().unwrap_or(0);
        let len = length_by_net.get(&net.id).copied().unwrap_or(0.0);
        let vias = vias_by_net.get(&net.id).copied().unwrap_or(0);
        let tracks = track_count_by_net.get(&net.id).copied().unwrap_or(0);
        let layers: Vec<CopperLayer> = layers_by_net
            .get(&net.id)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default();
        let mst_lb = mst_lower_bound(pad_pts);
        let detour = if mst_lb > 0.1 && len > 0.0 {
            (len / mst_lb).max(1.0)
        } else {
            1.0
        };
        let status = if open == 0 {
            nets_routed += 1;
            NetRouteStatus::Routed
        } else {
            nets_open += 1;
            total_open_conns += open;
            if tracks > 0 || vias > 0 {
                NetRouteStatus::Partial
            } else {
                NetRouteStatus::Open
            }
        };
        total_length_mm += len;

        let (blocked, cuts) = extra_blockers
            .get(&net.id)
            .cloned()
            .unwrap_or((None, Vec::new()));
        let left_corridor = left_corridors.contains(&net.id) || fp_left_corridors.contains(&net.id);

        let layer_tag = if layers.is_empty() {
            if !own_planes.is_empty() {
                own_planes
                    .iter()
                    .map(|l| short_layer(*l))
                    .collect::<Vec<_>>()
                    .join("+")
            } else {
                "-".into()
            }
        } else {
            layers
                .iter()
                .map(|l| short_layer(*l))
                .collect::<Vec<_>>()
                .join("+")
        };

        let line = match status {
            NetRouteStatus::Routed => format!(
                "ok   {} {} {:.1}mm vias{} detour{:.2}{}",
                net.name,
                layer_tag,
                len,
                vias,
                detour,
                if left_corridor {
                    " [left corridor]"
                } else {
                    ""
                }
            ),
            NetRouteStatus::Partial | NetRouteStatus::Open => {
                if let Some(cut) = cuts.first() {
                    format!(
                        "open {}: cut {} on {} (needs {:.2}mm, has {:.2}mm)",
                        net.name,
                        cut.portal,
                        short_layer(cut.layer),
                        cut.needed_mm,
                        cut.clear_width_mm
                    )
                } else if let Some(ref msg) = blocked {
                    format!("open {}: {msg}", net.name)
                } else {
                    format!("open {}: {} open connection(s)", net.name, open)
                }
            }
        };
        lines.push(line.clone());
        rows.push(NetRouteRow {
            net: net.id,
            name: net.name.clone(),
            status,
            open_connections: open,
            layers,
            length_mm: round3(len),
            vias,
            detour_factor: round3(detour),
            left_corridor,
            blocked,
            cuts,
            line,
        });
    }

    RouteReport {
        nets_total: rows.len(),
        nets_routed,
        nets_open,
        open_connections: total_open_conns,
        total_tracks: project.tracks.len(),
        total_vias: project.vias.len(),
        total_length_mm: round3(total_length_mm),
        nets: rows,
        lines,
        diagnostics,
    }
}

fn short_layer(layer: CopperLayer) -> String {
    match layer {
        CopperLayer::Top => "top".into(),
        CopperLayer::Bottom => "bot".into(),
        CopperLayer::Inner(n) => format!("in{n}"),
    }
}

fn euclid(a: Point, b: Point) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    (dx * dx + dy * dy).sqrt()
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// Prim MST lower bound over pad positions for detour ratio reporting.
fn mst_lower_bound(pts: &[Point]) -> f64 {
    let n = pts.len();
    if n < 2 {
        return 0.0;
    }
    let mut in_tree = vec![false; n];
    let mut min_d = vec![f64::INFINITY; n];
    in_tree[0] = true;
    for j in 1..n {
        min_d[j] = euclid(pts[0], pts[j]);
    }
    let mut total = 0.0;
    for _ in 1..n {
        let mut best: Option<(usize, f64)> = None;
        for j in 0..n {
            if !in_tree[j] && best.is_none_or(|(_, d)| min_d[j] < d) {
                best = Some((j, min_d[j]));
            }
        }
        let Some((u, d)) = best else { break };
        in_tree[u] = true;
        total += d;
        for j in 0..n {
            if !in_tree[j] {
                let dj = euclid(pts[u], pts[j]);
                if dj < min_d[j] {
                    min_d[j] = dj;
                }
            }
        }
    }
    total
}
