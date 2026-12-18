//! Pure-Rust 2D Layout Set-of-Mark (`[1]..[N]` net badges + `V1..Vk` via
//! markers + board-edge mm coordinate ruler) and per-net spotlight renderer
//! for `view.render_snapshot` (`mode: "layout"`).
use crate::{Error, Result};
use serde_json::{Map, Value, json};
use sparksmith_core::diagnostics::ObjectRef;
use sparksmith_core::geometry::{Bounds, Point};
use sparksmith_core::ids::Id;
use sparksmith_core::layout::connectivity::CopperGraph;
use sparksmith_core::layout::fill::FILL_CHORD_MM;
use sparksmith_core::layout::return_path::{
    ReferencePlaneIndex, ReturnPathStatus, ViaStitchVerdict, analyze_via_transitions,
};
use sparksmith_core::layout::signal_class::classify_all_nets;
use sparksmith_core::layout::{PlacedPad, WorldPad, placed_pads};
use sparksmith_core::model::fill::FillRegion;
use sparksmith_core::model::{CopperLayer, Project, Track, Via};
use sparksmith_core::rules::signal::SignalClass;
use std::collections::{BTreeMap, BTreeSet};

/// Output of rendering a 2D Layout SoM / spotlight snapshot.
pub struct SomSnapshot {
    pub png: Vec<u8>,
    pub legend: Value,
}

/// Render a 2D Layout copper snapshot with optional Set-of-Mark badges, mm
/// coordinate ruler, and/or per-net spotlight dimming.
pub fn render_layout_som_snapshot(
    project: &Project,
    width_px: u32,
    height_px: u32,
    som_overlay: bool,
    highlight_nets: &[String],
) -> Result<SomSnapshot> {
    let w = width_px as usize;
    let h = height_px as usize;
    let mut canvas = Canvas::new(w, h, [18, 19, 23, 255]);

    let layers = project.stackup.layers();
    let board = project.board();
    let outer_ring = board.outer.flatten(0.15);
    let cutout_rings: Vec<Vec<Point>> = board
        .cutouts
        .iter()
        .map(|c| c.outline.flatten(0.15))
        .collect();
    let bounds = board_outer_bounds(project);
    let pads = placed_pads(project);

    // Reserve slightly more margin so mm ruler ticks & labels fit cleanly around the board.
    let vp = Viewport::fit(bounds, width_px, height_px, 0.085);

    // 1. Board substrate + outline.
    canvas.fill_polygon_with_holes(&vp, &outer_ring, &cutout_rings, [30, 38, 32, 255]);
    canvas.stroke_closed_ring(&vp, &outer_ring, [95, 115, 98, 255], 1.5);

    // 2. Resolve spotlight net ids (case-insensitive exact match on net name).
    let highlight_ids = resolve_highlight_net_ids(project, highlight_nets);
    let spotlight_mode = !highlight_nets.is_empty();

    // 3. Faint 5 mm coordinate grid across board bounds.
    draw_mm_grid(&mut canvas, &vp, bounds);

    // 4. Copper layers (bottom -> inner -> top).
    let mut ordered_layers: Vec<CopperLayer> = layers.clone();
    ordered_layers.sort_by_key(|l| match l {
        CopperLayer::Bottom => 0usize,
        CopperLayer::Inner(n) => (*n as usize).saturating_add(1),
        CopperLayer::Top => 1000,
    });

    if spotlight_mode {
        // Dim all non-highlighted copper to ~15% opacity (alpha ~38).
        for &layer in &ordered_layers {
            draw_fills_on_layer(&mut canvas, &vp, project, layer, 22, None);
        }
        for &layer in &ordered_layers {
            draw_copper_on_layer(&mut canvas, &vp, project, &pads, &layers, layer, 38, None);
        }
        // Render highlighted nets at 100% brightness color-coded by layer with bright halo.
        for &layer in &ordered_layers {
            draw_fills_on_layer(&mut canvas, &vp, project, layer, 90, Some(&highlight_ids));
        }
        for &net_id in &highlight_ids {
            draw_spotlight_net(&mut canvas, &vp, project, &pads, net_id);
        }
    } else {
        for &layer in &ordered_layers {
            draw_fills_on_layer(&mut canvas, &vp, project, layer, 54, None);
        }
        for &layer in &ordered_layers {
            draw_copper_on_layer(&mut canvas, &vp, project, &pads, &layers, layer, 215, None);
        }
    }

    draw_drills(&mut canvas, &vp, project, &pads);

    // 5. Board-edge mm coordinate ruler.
    draw_mm_ruler(&mut canvas, &vp, bounds);

    // 6. Build deterministic Set-of-Mark badges + legend JSON.
    let ann = build_som_annotation(project, &highlight_ids, som_overlay, spotlight_mode);

    // 7. Stamp numbered via markers (`V1..Vk`) and net callout badges (`[1]..[N]`).
    let mut placed_pills: Vec<(f32, f32, f32, f32)> = Vec::new();
    for vb in &ann.vias {
        let (tx, ty) = vp.pt(vb.pos_mm);
        let border = match vb.stitched {
            Some(true) => [90, 225, 255, 255],
            Some(false) => [255, 90, 170, 255],
            None => [200, 180, 110, 255],
        };
        canvas.stroke_circle(tx, ty, 6.0, border, 1.8);
        draw_badge_pill(&mut canvas, tx, ty, &vb.label, border, 1, &mut placed_pills);
    }

    for nb in &ann.nets {
        let (tx, ty) = vp.pt(nb.midpoint_mm);
        let border = if nb.is_open || nb.has_drc {
            [255, 72, 108, 255]
        } else if nb.is_diff_pair || nb.is_critical {
            [64, 232, 255, 255]
        } else {
            [255, 212, 56, 255]
        };
        canvas.fill_circle(tx, ty, 3.0, border);
        draw_badge_pill(&mut canvas, tx, ty, &nb.label, border, 1, &mut placed_pills);
    }

    let png = encode_png(&canvas)?;
    Ok(SomSnapshot {
        png,
        legend: ann.to_json(project, bounds, som_overlay, spotlight_mode),
    })
}

// ---------------------------------------------------------------------------
// Set-of-Mark Annotation & Legend Builder
// ---------------------------------------------------------------------------

pub(super) struct SomNetBadge {
    pub(super) label: String,
    pub(super) net_id: Id,
    pub(super) net_name: String,
    pub(super) signal_class: SignalClass,
    pub(super) routed_mm: f64,
    pub(super) detour_ratio: f64,
    pub(super) vias: usize,
    pub(super) layers: Vec<String>,
    pub(super) ref_gap_mm: f64,
    pub(super) unstitched_ref_changes: usize,
    pub(super) midpoint_mm: Point,
    pub(super) is_open: bool,
    pub(super) has_drc: bool,
    pub(super) is_diff_pair: bool,
    pub(super) is_critical: bool,
}

pub(super) struct SomViaBadge {
    pub(super) label: String,
    pub(super) net_name: String,
    pub(super) pos_mm: Point,
    pub(super) span: String,
    pub(super) connected_layers: Vec<String>,
    pub(super) from_layer: Option<String>,
    pub(super) to_layer: Option<String>,
    pub(super) stitch_status: String,
    pub(super) stitched: Option<bool>,
}

pub(super) struct SomAnnotation {
    pub(super) nets: Vec<SomNetBadge>,
    pub(super) vias: Vec<SomViaBadge>,
}

impl SomAnnotation {
    pub(super) fn to_json(
        &self,
        project: &Project,
        bounds: Bounds,
        som_overlay: bool,
        spotlight_mode: bool,
    ) -> Value {
        let mut nets_map = Map::new();
        for nb in &self.nets {
            nets_map.insert(
                nb.label.clone(),
                json!({
                    "net_id": nb.net_id,
                    "net_name": nb.net_name,
                    "signal_class": nb.signal_class.as_str(),
                    "routed_mm": round2(nb.routed_mm),
                    "detour_ratio": round3(nb.detour_ratio),
                    "vias": nb.vias,
                    "layers": nb.layers,
                    "ref_gap_mm": round2(nb.ref_gap_mm),
                    "unstitched_ref_changes": nb.unstitched_ref_changes,
                    "midpoint_mm": [round2(nb.midpoint_mm[0]), round2(nb.midpoint_mm[1])],
                }),
            );
        }
        let mut vias_map = Map::new();
        for vb in &self.vias {
            vias_map.insert(
                vb.label.clone(),
                json!({
                    "net_name": vb.net_name,
                    "pos_mm": [round2(vb.pos_mm[0]), round2(vb.pos_mm[1])],
                    "span": vb.span,
                    "connected_layers": vb.connected_layers,
                    "from_layer": vb.from_layer,
                    "to_layer": vb.to_layer,
                    "stitch_status": vb.stitch_status,
                    "stitched": vb.stitched,
                }),
            );
        }
        let mode = match (som_overlay, spotlight_mode) {
            (true, true) => "som+spotlight",
            (false, true) => "spotlight",
            _ => "som",
        };
        json!({
            "board": project.name,
            "mode": mode,
            "board_bounds_mm": {
                "min": [round2(bounds.min[0]), round2(bounds.min[1])],
                "max": [round2(bounds.max[0]), round2(bounds.max[1])],
            },
            "nets": nets_map,
            "vias": vias_map,
        })
    }
}

pub(super) fn resolve_highlight_net_ids(project: &Project, names: &[String]) -> BTreeSet<Id> {
    let mut out = BTreeSet::new();
    for req in names {
        let trimmed = req.trim();
        if trimmed.is_empty() {
            continue;
        }
        for net in &*project.nets {
            if net.name.eq_ignore_ascii_case(trimmed) {
                out.insert(net.id);
            }
        }
    }
    out
}

pub(super) fn build_som_annotation(
    project: &Project,
    highlight_ids: &BTreeSet<Id>,
    som_overlay: bool,
    spotlight_mode: bool,
) -> SomAnnotation {
    let graph = CopperGraph::of(project);
    let pads = graph.pads();
    let ref_index = ReferencePlaneIndex::of(project);
    let signal_classes = classify_all_nets(project);

    let open_net_ids: BTreeSet<Id> = graph.airwires().into_iter().map(|(a, _)| a.net).collect();

    // Identify DRC-flagged nets via core board checks.
    let mut drc_net_ids: BTreeSet<Id> = BTreeSet::new();
    for f in sparksmith_core::layout::checks(project, &Default::default()) {
        if f.code.severity() != sparksmith_core::diagnostics::Severity::Error {
            continue;
        }
        for obj in &f.objects {
            match *obj {
                ObjectRef::Track { id } => {
                    if let Some(t) = project.tracks.iter().find(|t| t.id == id) {
                        drc_net_ids.insert(t.net);
                    }
                }
                ObjectRef::Via { id } => {
                    if let Some(v) = project.vias.iter().find(|v| v.id == id) {
                        drc_net_ids.insert(v.net);
                    }
                }
                ObjectRef::Pad { instance, pad } => {
                    if let Some(p) = pads.iter().find(|p| p.instance == instance && p.pad == pad) {
                        drc_net_ids.insert(p.net);
                    }
                }
                ObjectRef::Net { id } => {
                    drc_net_ids.insert(id);
                }
                _ => {}
            }
        }
    }

    let mut diff_pair_nets = BTreeSet::new();
    for dp in &project.rules.diff_pairs {
        diff_pair_nets.insert(dp.positive);
        diff_pair_nets.insert(dp.negative);
    }

    let mut pads_by_net: BTreeMap<Id, Vec<&WorldPad>> = BTreeMap::new();
    for p in pads {
        pads_by_net.entry(p.net).or_default().push(p);
    }
    let mut tracks_by_net: BTreeMap<Id, Vec<&Track>> = BTreeMap::new();
    for t in &project.tracks {
        tracks_by_net.entry(t.net).or_default().push(t);
    }
    let mut vias_by_net: BTreeMap<Id, Vec<&Via>> = BTreeMap::new();
    for v in &project.vias {
        vias_by_net.entry(v.net).or_default().push(v);
    }

    let plane_nets: BTreeSet<Id> = project.fills.iter().filter_map(|f| f.net).collect();

    // Authoritative per-via span, copper-graph connectivity, and return-path stitching analysis.
    struct ViaInfo {
        via_id: Id,
        net_id: Id,
        net_name: String,
        pos_mm: Point,
        span: String,
        connected_layers: Vec<CopperLayer>,
        from_layer: Option<CopperLayer>,
        to_layer: Option<CopperLayer>,
        verdict: ViaStitchVerdict,
        is_critical: bool,
        net_via_count: usize,
    }

    let mut unstitched_by_net: BTreeMap<Id, usize> = BTreeMap::new();
    let mut via_infos: Vec<ViaInfo> = Vec::new();
    let has_non_plane_vias = project.vias.iter().any(|v| !plane_nets.contains(&v.net));
    let via_analyses = analyze_via_transitions(project, &graph, &ref_index, &signal_classes);
    for analysis in via_analyses {
        if has_non_plane_vias
            && plane_nets.contains(&analysis.net_id)
            && !highlight_ids.contains(&analysis.net_id)
        {
            continue;
        }
        if analysis.verdict.is_unstitched() {
            *unstitched_by_net.entry(analysis.net_id).or_default() += 1;
        }
        let pair = analysis.observed_layer_pair();
        let net_name = net_name_or_id(project, analysis.net_id);
        let net_via_count = vias_by_net.get(&analysis.net_id).map_or(0, Vec::len);
        via_infos.push(ViaInfo {
            via_id: analysis.via_id,
            net_id: analysis.net_id,
            net_name,
            pos_mm: analysis.position_mm,
            span: analysis.span.label(),
            connected_layers: analysis.connected_layers,
            from_layer: pair.map(|(f, _)| f),
            to_layer: pair.map(|(_, t)| t),
            verdict: analysis.verdict,
            is_critical: analysis.signal_class.is_critical()
                || diff_pair_nets.contains(&analysis.net_id),
            net_via_count,
        });
    }

    // Per-net metrics + deterministic priority ranking.
    struct NetCand {
        badge: SomNetBadge,
        priority_bucket: u8,
        sort_score: f64,
    }

    let mut cands: Vec<NetCand> = Vec::new();
    for net in &*project.nets {
        let net_id = net.id;
        let in_highlight = highlight_ids.contains(&net_id);
        if spotlight_mode && !som_overlay && !in_highlight {
            continue;
        }
        let net_pads = pads_by_net.get(&net_id).map(Vec::as_slice).unwrap_or(&[]);
        let net_tracks = tracks_by_net.get(&net_id).map(Vec::as_slice).unwrap_or(&[]);
        let net_vias = vias_by_net.get(&net_id).map(Vec::as_slice).unwrap_or(&[]);
        if net_pads.len() < 2 && net_tracks.is_empty() && !in_highlight {
            continue;
        }
        // Skip pure plane nets unless highlighted, open, or DRC-flagged.
        let is_open = open_net_ids.contains(&net_id);
        let has_drc = drc_net_ids.contains(&net_id);
        if plane_nets.contains(&net_id) && !in_highlight && !is_open && !has_drc {
            continue;
        }

        let sc = if diff_pair_nets.contains(&net_id) {
            SignalClass::HighSpeedDiff
        } else {
            signal_classes
                .get(&net_id)
                .copied()
                .unwrap_or(SignalClass::SlowDigital)
        };
        let is_diff_pair = diff_pair_nets.contains(&net_id) || sc == SignalClass::HighSpeedDiff;
        let is_critical = sc.is_critical() || is_diff_pair;

        let routed_mm: f64 = net_tracks
            .iter()
            .map(|t| seg_len(t.start.to_mm_f64(), t.end.to_mm_f64()))
            .sum();
        let mst_mm = manhattan_mst_length(net_pads);
        let detour_ratio = if routed_mm > 1e-6 && mst_mm >= 0.5 {
            routed_mm / mst_mm
        } else {
            1.0
        };
        let mut layer_set: BTreeSet<CopperLayer> = BTreeSet::new();
        for t in net_tracks {
            layer_set.insert(t.layer);
        }
        let layer_names: Vec<String> = layer_set.into_iter().map(layer_label).collect();

        let mut ref_gap_mm = 0.0_f64;
        for t in net_tracks {
            if let ReturnPathStatus::Gap { uncovered_mm, .. } = ref_index.check_segment(
                t.layer,
                t.start.to_mm_f64(),
                t.end.to_mm_f64(),
                0.35,
                0.35,
                0.60,
            ) {
                ref_gap_mm += uncovered_mm;
            }
        }
        let unstitched_ref_changes = unstitched_by_net.get(&net_id).copied().unwrap_or(0);
        let midpoint_mm = net_midpoint(net_tracks, net_pads);

        // Priority buckets (lower = higher priority):
        // 0: highlighted in spotlight
        // 1: open or DRC error net
        // 2: high-speed diff pair
        // 3: critical net with ref_gap or unstitched ref changes
        // 4: critical net
        // 5: worst detour / highest via signal net
        let (bucket, score) = if in_highlight {
            (0u8, detour_ratio * 10.0 + net_vias.len() as f64)
        } else if is_open || has_drc {
            (1u8, if is_open { 100.0 } else { 50.0 } + detour_ratio)
        } else if is_diff_pair {
            (
                2u8,
                10.0 + ref_gap_mm + unstitched_ref_changes as f64 * 5.0 + detour_ratio,
            )
        } else if is_critical && (ref_gap_mm > 0.0 || unstitched_ref_changes > 0) {
            (
                3u8,
                ref_gap_mm * 2.0 + unstitched_ref_changes as f64 * 5.0 + detour_ratio,
            )
        } else if is_critical {
            (4u8, detour_ratio * 2.0 + net_vias.len() as f64)
        } else {
            (
                5u8,
                (detour_ratio - 1.0).max(0.0) * 10.0
                    + (net_vias.len() as f64) * 2.5
                    + routed_mm * 0.02,
            )
        };

        cands.push(NetCand {
            badge: SomNetBadge {
                label: String::new(),
                net_id,
                net_name: net_name_or_id(project, net_id),
                signal_class: sc,
                routed_mm,
                detour_ratio,
                vias: net_vias.len(),
                layers: layer_names,
                ref_gap_mm,
                unstitched_ref_changes,
                midpoint_mm,
                is_open,
                has_drc,
                is_diff_pair,
                is_critical,
            },
            priority_bucket: bucket,
            sort_score: score,
        });
    }

    cands.sort_by(|a, b| {
        a.priority_bucket
            .cmp(&b.priority_bucket)
            .then_with(|| b.sort_score.total_cmp(&a.sort_score))
            .then(a.badge.net_id.cmp(&b.badge.net_id))
    });
    let max_nets = if som_overlay {
        12
    } else {
        highlight_ids.len().max(1)
    };
    cands.truncate(max_nets);

    let mut nets: Vec<SomNetBadge> = Vec::with_capacity(cands.len());
    for (idx, mut c) in cands.into_iter().enumerate() {
        c.badge.label = format!("[{}]", idx + 1);
        nets.push(c.badge);
    }

    // Select vias (`V1..V8` for SoM, or all vias of spotlighted nets).
    let selected_net_ids: BTreeSet<Id> = nets.iter().map(|n| n.net_id).collect();
    if spotlight_mode && !som_overlay {
        via_infos.retain(|v| highlight_ids.contains(&v.net_id));
    }
    via_infos.sort_by(|a, b| {
        let a_in = selected_net_ids.contains(&a.net_id);
        let b_in = selected_net_ids.contains(&b.net_id);
        let rank = |verdict: ViaStitchVerdict| -> u8 {
            match verdict {
                ViaStitchVerdict::Unstitched => 0,
                ViaStitchVerdict::Unknown => 1,
                ViaStitchVerdict::Stitched | ViaStitchVerdict::SameReference => 2,
                ViaStitchVerdict::NotRequired => 3,
            }
        };
        rank(a.verdict)
            .cmp(&rank(b.verdict))
            .then(b.is_critical.cmp(&a.is_critical))
            .then(b_in.cmp(&a_in))
            .then(b.net_via_count.cmp(&a.net_via_count))
            .then(a.via_id.cmp(&b.via_id))
    });
    if som_overlay {
        via_infos.truncate(8);
    } else {
        via_infos.truncate(16);
    }

    let vias: Vec<SomViaBadge> = via_infos
        .into_iter()
        .enumerate()
        .map(|(idx, v)| SomViaBadge {
            label: format!("V{}", idx + 1),
            net_name: v.net_name,
            pos_mm: v.pos_mm,
            span: v.span,
            connected_layers: v.connected_layers.into_iter().map(layer_label).collect(),
            from_layer: v.from_layer.map(layer_label),
            to_layer: v.to_layer.map(layer_label),
            stitch_status: v.verdict.as_str().to_owned(),
            stitched: v.verdict.is_stitched(),
        })
        .collect();

    SomAnnotation { nets, vias }
}

fn net_midpoint(tracks: &[&Track], pads: &[&WorldPad]) -> Point {
    if !tracks.is_empty() {
        // Length-weighted midpoint along the longest segment or median-length segment.
        let mut total = 0.0_f64;
        for t in tracks {
            total += seg_len(t.start.to_mm_f64(), t.end.to_mm_f64());
        }
        let half = 0.5 * total;
        let mut acc = 0.0_f64;
        for t in tracks {
            let s = t.start.to_mm_f64();
            let e = t.end.to_mm_f64();
            let l = seg_len(s, e);
            if acc + l >= half && l > 1e-9 {
                let frac = ((half - acc) / l).clamp(0.0, 1.0);
                return [s[0] + (e[0] - s[0]) * frac, s[1] + (e[1] - s[1]) * frac];
            }
            acc += l;
        }
        let t = tracks[0];
        let s = t.start.to_mm_f64();
        let e = t.end.to_mm_f64();
        return [0.5 * (s[0] + e[0]), 0.5 * (s[1] + e[1])];
    }
    if !pads.is_empty() {
        let mut sx = 0.0;
        let mut sy = 0.0;
        for p in pads {
            sx += p.position[0];
            sy += p.position[1];
        }
        return [sx / pads.len() as f64, sy / pads.len() as f64];
    }
    [0.0, 0.0]
}

fn net_name_or_id(project: &Project, id: Id) -> String {
    let name = project.net_name(id);
    if name.is_empty() {
        format!("net_{id}")
    } else {
        name.to_owned()
    }
}

fn layer_label(layer: CopperLayer) -> String {
    match layer {
        CopperLayer::Top => "Top".into(),
        CopperLayer::Bottom => "Bottom".into(),
        CopperLayer::Inner(n) => format!("In{n}"),
    }
}

fn layer_rgb(layer: CopperLayer) -> (u8, u8, u8) {
    match layer {
        CopperLayer::Top => (235, 62, 52),
        CopperLayer::Bottom => (62, 118, 248),
        CopperLayer::Inner(1) => (238, 202, 42),
        CopperLayer::Inner(2) => (56, 206, 94),
        CopperLayer::Inner(3) => (50, 210, 225),
        CopperLayer::Inner(_) => (215, 90, 230),
    }
}

// ---------------------------------------------------------------------------
// Copper, Ruler & Badge Drawing
// ---------------------------------------------------------------------------

pub(super) fn draw_mm_grid(canvas: &mut Canvas, vp: &Viewport, bounds: Bounds) {
    let grid_col = [255, 255, 255, 22];
    let x_start = (bounds.min[0] / 5.0).ceil() * 5.0;
    let mut x = x_start;
    while x <= bounds.max[0] + 1e-6 {
        let (px, py0) = vp.pt([x, bounds.min[1]]);
        let (_, py1) = vp.pt([x, bounds.max[1]]);
        canvas.stroke_line(px, py0, px, py1, grid_col, 1.0);
        x += 5.0;
    }
    let y_start = (bounds.min[1] / 5.0).ceil() * 5.0;
    let mut y = y_start;
    while y <= bounds.max[1] + 1e-6 {
        let (px0, py) = vp.pt([bounds.min[0], y]);
        let (px1, _) = vp.pt([bounds.max[0], y]);
        canvas.stroke_line(px0, py, px1, py, grid_col, 1.0);
        y += 5.0;
    }
}

pub(super) fn draw_mm_ruler(canvas: &mut Canvas, vp: &Viewport, bounds: Bounds) {
    let bw = (bounds.max[0] - bounds.min[0]).max(1.0);
    let bh = (bounds.max[1] - bounds.min[1]).max(1.0);
    let step = if bw.max(bh) <= 32.0 {
        5.0
    } else if bw.max(bh) <= 140.0 {
        10.0
    } else {
        20.0
    };
    let tick_col = [185, 196, 210, 215];
    let text_col = [205, 214, 226, 255];

    // Bottom X-axis ruler
    let (bx0, by_bot) = vp.pt([bounds.min[0], bounds.min[1]]);
    let (bx1, _) = vp.pt([bounds.max[0], bounds.min[1]]);
    let ry = by_bot + 5.0;
    canvas.stroke_line(bx0, ry, bx1, ry, tick_col, 1.0);
    let mut x = (bounds.min[0] / step).ceil() * step;
    while x <= bounds.max[0] + 1e-6 {
        let (px, _) = vp.pt([x, bounds.min[1]]);
        canvas.stroke_line(px, ry, px, ry + 4.0, tick_col, 1.2);
        let lbl = format!("{}", x.round() as i64);
        let tw = (lbl.len() as i32) * 6;
        canvas.draw_text((px as i32) - tw / 2, (ry as i32) + 6, &lbl, 1, text_col);
        x += step;
    }
    canvas.draw_text(
        (bx1 as i32) + 5,
        (ry as i32) + 2,
        "MM",
        1,
        [145, 158, 174, 255],
    );

    // Left Y-axis ruler
    let (_, by_top) = vp.pt([bounds.min[0], bounds.max[1]]);
    let rx = bx0 - 5.0;
    canvas.stroke_line(rx, by_bot, rx, by_top, tick_col, 1.0);
    let mut y = (bounds.min[1] / step).ceil() * step;
    while y <= bounds.max[1] + 1e-6 {
        let (_, py) = vp.pt([bounds.min[0], y]);
        canvas.stroke_line(rx - 4.0, py, rx, py, tick_col, 1.2);
        let lbl = format!("{}", y.round() as i64);
        let tw = (lbl.len() as i32) * 6;
        canvas.draw_text((rx as i32) - tw - 6, (py as i32) - 3, &lbl, 1, text_col);
        y += step;
    }
}

fn draw_fills_on_layer(
    canvas: &mut Canvas,
    vp: &Viewport,
    project: &Project,
    layer: CopperLayer,
    alpha: u8,
    filter_nets: Option<&BTreeSet<Id>>,
) {
    let (r, g, b) = layer_rgb(layer);
    let col = [r, g, b, alpha];
    for fill in &project.fills {
        if fill.layer != layer {
            continue;
        }
        if let Some(allowed) = filter_nets
            && !fill.net.is_some_and(|n| allowed.contains(&n))
        {
            continue;
        }
        if let Some(ref computed) = fill.computed {
            for region in &computed.regions {
                let outer_mm: Vec<Point> = region.outer.iter().map(|p| p.to_mm_f64()).collect();
                let holes_mm: Vec<Vec<Point>> = region
                    .holes
                    .iter()
                    .map(|h| h.iter().map(|p| p.to_mm_f64()).collect())
                    .collect();
                canvas.fill_polygon_with_holes(vp, &outer_mm, &holes_mm, col);
            }
        } else {
            let outline = match fill.region {
                FillRegion::Board => project.board().outer.flatten(FILL_CHORD_MM),
                FillRegion::Drawn => fill.outline.flatten(FILL_CHORD_MM),
            };
            canvas.stroke_closed_ring(vp, &outline, [r, g, b, alpha / 2], 1.0);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_copper_on_layer(
    canvas: &mut Canvas,
    vp: &Viewport,
    project: &Project,
    pads: &[PlacedPad],
    layers: &[CopperLayer],
    layer: CopperLayer,
    alpha: u8,
    filter_nets: Option<&BTreeSet<Id>>,
) {
    let (r, g, b) = layer_rgb(layer);
    let col = [r, g, b, alpha];
    for p in pads {
        if !p.on_copper(layer) {
            continue;
        }
        if let Some(allowed) = filter_nets
            && !p.net.is_some_and(|n| allowed.contains(&n))
        {
            continue;
        }
        let ring = p.outline().flatten(0.08);
        if ring.len() >= 3 {
            canvas.fill_polygon_with_holes(vp, &ring, &[], col);
        }
    }
    for t in &project.tracks {
        if t.layer != layer {
            continue;
        }
        if let Some(allowed) = filter_nets
            && !allowed.contains(&t.net)
        {
            continue;
        }
        let (x0, y0) = vp.pt(t.start.to_mm_f64());
        let (x1, y1) = vp.pt(t.end.to_mm_f64());
        canvas.stroke_line(x0, y0, x1, y1, col, vp.px(t.width_nm.to_mm_f64()).max(1.2));
    }
    let via_col = [
        r.saturating_add(20),
        g.saturating_add(20),
        b.saturating_add(20),
        alpha,
    ];
    for v in &project.vias {
        if !v.on(layer, layers) {
            continue;
        }
        if let Some(allowed) = filter_nets
            && !allowed.contains(&v.net)
        {
            continue;
        }
        let (vx, vy) = vp.pt(v.position.to_mm_f64());
        canvas.fill_circle(
            vx,
            vy,
            vp.px(0.5 * v.diameter_nm.to_mm_f64()).max(1.6),
            via_col,
        );
    }
}

fn draw_spotlight_net(
    canvas: &mut Canvas,
    vp: &Viewport,
    project: &Project,
    pads: &[PlacedPad],
    net_id: Id,
) {
    let halo = [255, 250, 220, 230];
    for t in &project.tracks {
        if t.net != net_id {
            continue;
        }
        let (x0, y0) = vp.pt(t.start.to_mm_f64());
        let (x1, y1) = vp.pt(t.end.to_mm_f64());
        let w = t.width_nm.to_mm_f64();
        canvas.stroke_line(x0, y0, x1, y1, halo, (vp.px(w) + 3.0).max(3.6));
        let (r, g, b) = layer_rgb(t.layer);
        canvas.stroke_line(x0, y0, x1, y1, [r, g, b, 255], vp.px(w).max(1.8));
    }
    for p in pads {
        if p.net != Some(net_id) {
            continue;
        }
        let ring = p.outline().flatten(0.08);
        if ring.len() >= 3 {
            let (r, g, b) = if p.on_copper(CopperLayer::Top) {
                layer_rgb(CopperLayer::Top)
            } else {
                layer_rgb(CopperLayer::Bottom)
            };
            canvas.fill_polygon_with_holes(vp, &ring, &[], [r, g, b, 255]);
            canvas.stroke_closed_ring(vp, &ring, halo, 1.8);
        }
    }
    for v in &project.vias {
        if v.net != net_id {
            continue;
        }
        let (vx, vy) = vp.pt(v.position.to_mm_f64());
        let r = vp.px(0.5 * v.diameter_nm.to_mm_f64()).max(2.2);
        canvas.fill_circle(vx, vy, r, [255, 225, 70, 255]);
        canvas.stroke_circle(vx, vy, r + 2.5, halo, 1.8);
    }
}

fn draw_drills(canvas: &mut Canvas, vp: &Viewport, project: &Project, pads: &[PlacedPad]) {
    let drill_col = [242, 242, 242, 255];
    for v in &project.vias {
        let (vx, vy) = vp.pt(v.position.to_mm_f64());
        canvas.fill_circle(
            vx,
            vy,
            vp.px(0.5 * v.drill_nm.to_mm_f64()).max(1.0),
            drill_col,
        );
    }
    for p in pads {
        for hole in p.holes() {
            let ring = hole.shape.flatten(0.08);
            if ring.len() >= 3 {
                canvas.fill_polygon_with_holes(vp, &ring, &[], drill_col);
            }
        }
    }
    for mh in &project.board().holes {
        let (hx, hy) = vp.pt(mh.at.to_mm_f64());
        canvas.fill_circle(
            hx,
            hy,
            vp.px(0.5 * mh.drill_nm.to_mm_f64()).max(1.5),
            drill_col,
        );
    }
}

pub(super) fn draw_badge_pill(
    canvas: &mut Canvas,
    target_x: f32,
    target_y: f32,
    label: &str,
    border: [u8; 4],
    scale: i32,
    placed: &mut Vec<(f32, f32, f32, f32)>,
) {
    let pad_x = 4.0;
    let pad_y = 3.0;
    let text_w = (label.chars().count() as f32) * 6.0 * (scale as f32);
    let text_h = 7.0 * (scale as f32);
    let pill_w = text_w + 2.0 * pad_x;
    let pill_h = text_h + 2.0 * pad_y;

    let max_x = (canvas.w as f32 - pill_w - 4.0).max(4.0);
    let max_y = (canvas.h as f32 - pill_h - 4.0).max(4.0);

    // Deterministic short-nudge offsets (10-14+ px adjacent: N, S, E, W,
    // diagonals, then outer ring) BEFORE falling back to `(0.0, 0.0)` so
    // badges stay immediately next to the target feature without covering
    // vias or bends.
    let nudge_y = (0.5 * pill_h + 6.0).max(12.0);
    let nudge_x = (0.5 * pill_w + 6.0).max(12.0);
    let diag_x = (0.5 * pill_w + 4.0).max(11.0);
    let diag_y = (0.5 * pill_h + 4.0).max(11.0);
    let offsets: [(f32, f32); 13] = [
        (0.0, -nudge_y),
        (0.0, nudge_y),
        (nudge_x, 0.0),
        (-nudge_x, 0.0),
        (diag_x, -diag_y),
        (-diag_x, -diag_y),
        (diag_x, diag_y),
        (-diag_x, diag_y),
        (0.0, -(pill_h + 10.0)),
        (0.0, pill_h + 10.0),
        (pill_w + 10.0, 0.0),
        (-(pill_w + 10.0), 0.0),
        (0.0, 0.0),
    ];

    let mut chosen = (
        (target_x - 0.5 * pill_w).clamp(4.0, max_x),
        (target_y - 0.5 * pill_h).clamp(4.0, max_y),
    );
    for (ox, oy) in offsets {
        let cx = (target_x - 0.5 * pill_w + ox).clamp(4.0, max_x);
        let cy = (target_y - 0.5 * pill_h + oy).clamp(4.0, max_y);
        let collides = placed.iter().any(|&(px, py, pw, ph)| {
            cx < px + pw + 2.0
                && cx + pill_w + 2.0 > px
                && cy < py + ph + 2.0
                && cy + pill_h + 2.0 > py
        });
        if !collides {
            chosen = (cx, cy);
            break;
        }
    }

    let (x, y) = chosen;
    let anchor_x = target_x.clamp(x, x + pill_w);
    let anchor_y = target_y.clamp(y, y + pill_h);
    if (anchor_x - target_x).hypot(anchor_y - target_y) > 1.5 {
        canvas.stroke_line(target_x, target_y, anchor_x, anchor_y, border, 1.0);
    }

    canvas.fill_rect(x, y, pill_w, pill_h, [10, 12, 16, 165]);
    canvas.stroke_rect(x, y, pill_w, pill_h, border, 1.0);
    canvas.draw_text(
        (x + pad_x) as i32,
        (y + pad_y) as i32,
        label,
        scale,
        [255, 255, 255, 255],
    );
    placed.push((x, y, pill_w, pill_h));
}

// ---------------------------------------------------------------------------
// Minimal Pure-Rust Safe RGBA Rasterizer + PNG Encoder (zero new crates)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub(super) struct Viewport {
    min_x: f64,
    min_y: f64,
    max_x: f64,
    scale: f64,
    off_x: f64,
    off_y: f64,
    top_y: f32,
    box_h: f32,
    mirror_x: bool,
}

impl Viewport {
    pub(super) fn fit(bounds: Bounds, width_px: u32, height_px: u32, pad_frac: f64) -> Self {
        Self::fit_rect(
            bounds,
            0.0,
            0.0,
            f64::from(width_px),
            f64::from(height_px),
            pad_frac,
            false,
        )
    }

    pub(super) fn fit_rect(
        bounds: Bounds,
        rect_x: f64,
        rect_y: f64,
        rect_w: f64,
        rect_h: f64,
        pad_frac: f64,
        mirror_x: bool,
    ) -> Self {
        let bw = (bounds.max[0] - bounds.min[0]).max(1.0);
        let bh = (bounds.max[1] - bounds.min[1]).max(1.0);
        let avail_w = (rect_w * (1.0 - 2.0 * pad_frac)).max(1.0);
        let avail_h = (rect_h * (1.0 - 2.0 * pad_frac)).max(1.0);
        let scale = (avail_w / bw).min(avail_h / bh).max(0.01);
        let draw_w = bw * scale;
        let draw_h = bh * scale;
        let off_x = rect_x + 0.5 * (rect_w - draw_w);
        let off_y = 0.5 * (rect_h - draw_h);
        Self {
            min_x: bounds.min[0],
            min_y: bounds.min[1],
            max_x: bounds.max[0],
            scale,
            off_x,
            off_y,
            top_y: rect_y as f32,
            box_h: rect_h as f32,
            mirror_x,
        }
    }

    pub(super) fn pt(&self, p: Point) -> (f32, f32) {
        let dx = if self.mirror_x {
            self.max_x - p[0]
        } else {
            p[0] - self.min_x
        };
        let x = (self.off_x + dx * self.scale) as f32;
        let y = self.top_y + self.box_h - (self.off_y + (p[1] - self.min_y) * self.scale) as f32;
        (x, y)
    }

    pub(super) fn px(&self, mm: f64) -> f32 {
        (mm * self.scale) as f32
    }
}

pub(super) struct Canvas {
    pub(super) w: usize,
    pub(super) h: usize,
    pub(super) data: Vec<u8>,
}

impl Canvas {
    pub(super) fn new(w: usize, h: usize, bg: [u8; 4]) -> Self {
        let mut data = vec![0u8; w * h * 4];
        for px in data.chunks_exact_mut(4) {
            px.copy_from_slice(&bg);
        }
        Self { w, h, data }
    }

    #[inline]
    pub(super) fn blend_px(&mut self, x: i32, y: i32, col: [u8; 4], cov: f32) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 {
            return;
        }
        let a = (f32::from(col[3]) / 255.0) * cov.clamp(0.0, 1.0);
        if a <= 0.001 {
            return;
        }
        let idx = ((y as usize) * self.w + (x as usize)) * 4;
        let inv = 1.0 - a;
        self.data[idx] = (f32::from(col[0]) * a + f32::from(self.data[idx]) * inv).round() as u8;
        self.data[idx + 1] =
            (f32::from(col[1]) * a + f32::from(self.data[idx + 1]) * inv).round() as u8;
        self.data[idx + 2] =
            (f32::from(col[2]) * a + f32::from(self.data[idx + 2]) * inv).round() as u8;
        self.data[idx + 3] = 255;
    }

    pub(super) fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, col: [u8; 4]) {
        let x0 = x.floor().max(0.0) as i32;
        let y0 = y.floor().max(0.0) as i32;
        let x1 = (x + w).ceil().min(self.w as f32) as i32;
        let y1 = (y + h).ceil().min(self.h as f32) as i32;
        for py in y0..y1 {
            for px in x0..x1 {
                self.blend_px(px, py, col, 1.0);
            }
        }
    }

    pub(super) fn stroke_rect(&mut self, x: f32, y: f32, w: f32, h: f32, col: [u8; 4], width: f32) {
        self.stroke_line(x, y, x + w, y, col, width);
        self.stroke_line(x + w, y, x + w, y + h, col, width);
        self.stroke_line(x + w, y + h, x, y + h, col, width);
        self.stroke_line(x, y + h, x, y, col, width);
    }

    pub(super) fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, col: [u8; 4]) {
        let r = r.max(0.5);
        let x0 = (cx - r - 1.0).floor().max(0.0) as i32;
        let y0 = (cy - r - 1.0).floor().max(0.0) as i32;
        let x1 = (cx + r + 1.0).ceil().min(self.w as f32) as i32;
        let y1 = (cy + r + 1.0).ceil().min(self.h as f32) as i32;
        for py in y0..=y1 {
            for px in x0..=x1 {
                let d = ((px as f32 + 0.5 - cx).hypot(py as f32 + 0.5 - cy)) - r;
                if d < 0.75 {
                    let cov = (0.75 - d).clamp(0.0, 1.0);
                    self.blend_px(px, py, col, cov);
                }
            }
        }
    }

    pub(super) fn stroke_circle(&mut self, cx: f32, cy: f32, r: f32, col: [u8; 4], width: f32) {
        let r = r.max(0.5);
        let half = (0.5 * width).max(0.5);
        let outer = r + half + 1.0;
        let x0 = (cx - outer).floor().max(0.0) as i32;
        let y0 = (cy - outer).floor().max(0.0) as i32;
        let x1 = (cx + outer).ceil().min(self.w as f32) as i32;
        let y1 = (cy + outer).ceil().min(self.h as f32) as i32;
        for py in y0..=y1 {
            for px in x0..=x1 {
                let dist = (px as f32 + 0.5 - cx).hypot(py as f32 + 0.5 - cy);
                let d = (dist - r).abs() - half;
                if d < 0.75 {
                    let cov = (0.75 - d).clamp(0.0, 1.0);
                    self.blend_px(px, py, col, cov);
                }
            }
        }
    }

    pub(super) fn stroke_line(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        col: [u8; 4],
        width: f32,
    ) {
        let half = (0.5 * width).max(0.5);
        let pad = half + 1.0;
        let min_x = (x0.min(x1) - pad).floor().max(0.0) as i32;
        let max_x = (x0.max(x1) + pad).ceil().min(self.w as f32) as i32;
        let min_y = (y0.min(y1) - pad).floor().max(0.0) as i32;
        let max_y = (y0.max(y1) + pad).ceil().min(self.h as f32) as i32;
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len_sq = dx * dx + dy * dy;
        for py in min_y..=max_y {
            let fy = py as f32 + 0.5;
            for px in min_x..=max_x {
                let fx = px as f32 + 0.5;
                let t = if len_sq > 1e-6 {
                    (((fx - x0) * dx + (fy - y0) * dy) / len_sq).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let cx = x0 + t * dx;
                let cy = y0 + t * dy;
                let d = (fx - cx).hypot(fy - cy) - half;
                if d < 0.75 {
                    let cov = (0.75 - d).clamp(0.0, 1.0);
                    self.blend_px(px, py, col, cov);
                }
            }
        }
    }

    pub(super) fn stroke_closed_ring(
        &mut self,
        vp: &Viewport,
        ring: &[Point],
        col: [u8; 4],
        width: f32,
    ) {
        if ring.len() < 3 {
            return;
        }
        for i in 0..ring.len() {
            let (x0, y0) = vp.pt(ring[i]);
            let (x1, y1) = vp.pt(ring[(i + 1) % ring.len()]);
            self.stroke_line(x0, y0, x1, y1, col, width);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn stroke_dashed_closed_ring(
        &mut self,
        vp: &Viewport,
        ring: &[Point],
        col: [u8; 4],
        width: f32,
        dash_px: f32,
        gap_px: f32,
        phase_px: f32,
    ) {
        if ring.len() < 3 {
            return;
        }
        let period = (dash_px + gap_px).max(2.0);
        let dash = dash_px.clamp(1.0, period);
        let mut cursor = phase_px.rem_euclid(period);
        for i in 0..ring.len() {
            let (x0, y0) = vp.pt(ring[i]);
            let (x1, y1) = vp.pt(ring[(i + 1) % ring.len()]);
            let seg = (x1 - x0).hypot(y1 - y0);
            if seg < 1e-4 {
                continue;
            }
            let ux = (x1 - x0) / seg;
            let uy = (y1 - y0) / seg;
            let mut pos = 0.0_f32;
            while pos < seg {
                let in_period = (cursor + pos).rem_euclid(period);
                if in_period < dash {
                    let take = (dash - in_period).min(seg - pos);
                    if take > 0.25 {
                        self.stroke_line(
                            x0 + ux * pos,
                            y0 + uy * pos,
                            x0 + ux * (pos + take),
                            y0 + uy * (pos + take),
                            col,
                            width,
                        );
                    }
                    pos += take.max(0.25);
                } else {
                    let skip = (period - in_period).min(seg - pos);
                    pos += skip.max(0.25);
                }
            }
            cursor = (cursor + seg).rem_euclid(period);
        }
    }

    pub(super) fn fill_polygon_with_holes(
        &mut self,
        vp: &Viewport,
        outer: &[Point],
        holes: &[Vec<Point>],
        col: [u8; 4],
    ) {
        if outer.len() < 3 {
            return;
        }
        let mut rings: Vec<Vec<(f32, f32)>> = Vec::with_capacity(1 + holes.len());
        let outer_px: Vec<(f32, f32)> = outer.iter().map(|&p| vp.pt(p)).collect();
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for &(_, y) in &outer_px {
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
        rings.push(outer_px);
        for hole in holes {
            if hole.len() >= 3 {
                rings.push(hole.iter().map(|&p| vp.pt(p)).collect());
            }
        }
        let y0 = min_y.floor().max(0.0) as i32;
        let y1 = max_y.ceil().min((self.h as f32) - 1.0) as i32;
        let mut xs: Vec<f32> = Vec::new();
        for py in y0..=y1 {
            let sy = py as f32 + 0.5;
            xs.clear();
            for ring in &rings {
                let n = ring.len();
                for i in 0..n {
                    let (ax, ay) = ring[i];
                    let (bx, by) = ring[(i + 1) % n];
                    if (ay <= sy && by > sy) || (by <= sy && ay > sy) {
                        let t = (sy - ay) / (by - ay);
                        xs.push(ax + t * (bx - ax));
                    }
                }
            }
            xs.sort_by(f32::total_cmp);
            for pair in xs.chunks_exact(2) {
                let x_start = pair[0].floor().max(0.0) as i32;
                let x_end = pair[1].ceil().min((self.w as f32) - 1.0) as i32;
                for px in x_start..=x_end {
                    self.blend_px(px, py, col, 1.0);
                }
            }
        }
    }

    pub(super) fn draw_text(&mut self, x0: i32, y0: i32, text: &str, scale: i32, col: [u8; 4]) {
        let s = scale.max(1);
        let mut cursor_x = x0;
        for ch in text.chars() {
            let glyph = glyph_5x7(ch.to_ascii_uppercase());
            for (row, &bits) in glyph.iter().enumerate() {
                for c in 0..5 {
                    if (bits >> (4 - c)) & 1 != 0 {
                        for dy in 0..s {
                            for dx in 0..s {
                                self.blend_px(
                                    cursor_x + c * s + dx,
                                    y0 + (row as i32) * s + dy,
                                    col,
                                    1.0,
                                );
                            }
                        }
                    }
                }
            }
            cursor_x += 6 * s;
        }
    }
}

pub(super) fn encode_png(canvas: &Canvas) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, canvas.w as u32, canvas.h as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| Error::Invalid(format!("SoM PNG header encode failed: {e}")))?;
        writer
            .write_image_data(&canvas.data)
            .map_err(|e| Error::Invalid(format!("SoM PNG pixel encode failed: {e}")))?;
    }
    Ok(out)
}

pub(super) fn board_outer_bounds(project: &Project) -> Bounds {
    let ring = project.board().outer.flatten(0.25);
    if let Some(&first) = ring.first() {
        let mut min = first;
        let mut max = first;
        for &p in ring.iter().skip(1) {
            min[0] = min[0].min(p[0]);
            min[1] = min[1].min(p[1]);
            max[0] = max[0].max(p[0]);
            max[1] = max[1].max(p[1]);
        }
        Bounds { min, max }
    } else {
        let [bw, bd] = project.board_size.to_mm_f64();
        Bounds {
            min: [0.0, 0.0],
            max: [bw.max(1.0), bd.max(1.0)],
        }
    }
}

pub(super) fn seg_len(a: Point, b: Point) -> f64 {
    (b[0] - a[0]).hypot(b[1] - a[1])
}

fn manhattan_mst_length(pads: &[&WorldPad]) -> f64 {
    let n = pads.len();
    if n < 2 {
        return 0.0;
    }
    let mut in_tree = vec![false; n];
    let mut best = vec![f64::INFINITY; n];
    best[0] = 0.0;
    let mut total = 0.0;
    for _ in 0..n {
        let mut pick = None;
        let mut pick_d = f64::INFINITY;
        for i in 0..n {
            if !in_tree[i] && best[i] < pick_d {
                pick_d = best[i];
                pick = Some(i);
            }
        }
        let Some(u) = pick else {
            break;
        };
        in_tree[u] = true;
        total += pick_d;
        let pu = pads[u].position;
        for v in 0..n {
            if !in_tree[v] {
                let pv = pads[v].position;
                let d = (pu[0] - pv[0]).abs() + (pu[1] - pv[1]).abs();
                if d < best[v] {
                    best[v] = d;
                }
            }
        }
    }
    total
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        'A' => [
            0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'B' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
        ],
        'C' => [
            0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110,
        ],
        'D' => [
            0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100,
        ],
        'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        'F' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'G' => [
            0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110,
        ],
        'H' => [
            0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'I' => [
            0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        'J' => [
            0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100,
        ],
        'K' => [
            0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001,
        ],
        'L' => [
            0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
        ],
        'M' => [
            0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
        ],
        'N' => [
            0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
        ],
        'O' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'P' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'Q' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101,
        ],
        'R' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
        ],
        'S' => [
            0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        'T' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'U' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'V' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
        ],
        'W' => [
            0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001,
        ],
        'X' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001,
        ],
        'Y' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'Z' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111,
        ],
        '0' => [
            0b01110, 0b10011, 0b10101, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ],
        '3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110,
        ],
        '[' => [
            0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110,
        ],
        ']' => [
            0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110,
        ],
        '-' => [
            0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000,
        ],
        '+' => [
            0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000,
        ],
        '.' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100,
        ],
        ':' => [
            0b00000, 0b01100, 0b01100, 0b00000, 0b01100, 0b01100, 0b00000,
        ],
        '_' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111,
        ],
        '/' => [
            0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000,
        ],
        '(' => [
            0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010,
        ],
        ')' => [
            0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000,
        ],
        ',' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00100, 0b01000,
        ],
        '|' => [
            0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        '=' => [
            0b00000, 0b00000, 0b11111, 0b00000, 0b11111, 0b00000, 0b00000,
        ],
        _ => [0; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::Engine;
    use sparksmith_core::library::{Outline, Segment};
    use sparksmith_core::model::fill::{Fill, FillRegion, FillSpec, FilledCopper, FilledRegion};
    use sparksmith_core::model::{Net, Stackup, ViaSpan};
    use sparksmith_core::units::{Nm, PointNm};

    fn pt(x: f64, y: f64) -> PointNm {
        PointNm::from_mm_f64_rounded([x, y]).unwrap_or_default()
    }

    fn nm(mm: f64) -> Nm {
        Nm::from_mm_f64_rounded(mm).unwrap_or_default()
    }

    fn rect_ring(x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<PointNm> {
        vec![pt(x0, y0), pt(x1, y0), pt(x1, y1), pt(x0, y1)]
    }

    fn rect_outline(x0: f64, y0: f64, x1: f64, y1: f64) -> Outline {
        Outline {
            start: pt(x0, y0),
            segments: vec![
                Segment::Line { to: pt(x1, y0) },
                Segment::Line { to: pt(x1, y1) },
                Segment::Line { to: pt(x0, y1) },
                Segment::Line { to: pt(x0, y0) },
            ],
        }
    }

    /// X4 parity test for SoM snapshot legends:
    /// - Buried via with no connected copper (and an excluded-layer Top track
    ///   passing over it) reports `connected_layers: []`, `from_layer: null`,
    ///   `to_layer: null`, `stitch_status: "unknown"` (never fabricated Top/Bottom).
    /// - 3-layer through via with mid-segment tracks on a `FastDigitalClock`
    ///   net and a GND stitch via 2.5 mm away reports all 3 layers and
    ///   `stitched: true` / `stitch_status: "stitched"` (3.0 mm clock radius).
    #[test]
    fn som_legend_uses_authoritative_via_span_and_clock_stitch_radius()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.stackup = Stackup::preset(6)?;
        p.tracks.clear();
        p.vias.clear();
        p.fills.clear();

        let clk_net: Id = 77;
        let gnd_net: Id = 100;
        p.nets.push(Net {
            id: clk_net,
            name: "SPI_CLK".into(),
            terminals: Vec::new(),
        });
        p.nets.push(Net {
            id: gnd_net,
            name: "GND".into(),
            terminals: Vec::new(),
        });
        for (fid, layer) in [(7001, CopperLayer::Inner(1)), (7002, CopperLayer::Inner(4))] {
            let mut fill = Fill::from_spec(
                fid,
                FillSpec {
                    name: format!("GND_{fid}"),
                    net: Some(gnd_net),
                    layer,
                    region: FillRegion::Drawn,
                    outline: rect_outline(0.0, 0.0, 40.0, 30.0),
                    priority: 0,
                    settings: Default::default(),
                },
            );
            fill.computed = Some(FilledCopper {
                key: format!("k{fid}"),
                regions: vec![FilledRegion {
                    outer: rect_ring(0.0, 0.0, 40.0, 30.0),
                    holes: Vec::new(),
                }],
                removed_islands: 0,
                removed_spokes: Vec::new(),
            });
            p.fills.push(fill);
        }

        // Buried via Inner(2)..=Inner(3) at (10, 10) with excluded Top track over it.
        p.vias.push(Via {
            id: 8001,
            net: clk_net,
            position: pt(10.0, 10.0),
            drill_nm: nm(0.2),
            diameter_nm: nm(0.45),
            span: ViaSpan::Buried {
                start_layer: CopperLayer::Inner(2),
                end_layer: CopperLayer::Inner(3),
            },
            tenting: Default::default(),
            fill: Default::default(),
            backdrill: None,
            locked: false,
        });
        p.tracks.push(Track {
            id: 8101,
            net: clk_net,
            start: pt(5.0, 10.0),
            end: pt(15.0, 10.0),
            width_nm: nm(0.25),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });

        // 3-layer through via at (20, 15) touched mid-segment on Top & Bottom + Inner(2).
        p.vias.push(Via {
            id: 8002,
            net: clk_net,
            position: pt(20.0, 15.0),
            drill_nm: nm(0.3),
            diameter_nm: nm(0.6),
            span: ViaSpan::Through,
            tenting: Default::default(),
            fill: Default::default(),
            backdrill: None,
            locked: false,
        });
        p.tracks.push(Track {
            id: 8102,
            net: clk_net,
            start: pt(14.0, 15.0),
            end: pt(26.0, 15.0),
            width_nm: nm(0.25),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        p.tracks.push(Track {
            id: 8103,
            net: clk_net,
            start: pt(20.0, 15.0),
            end: pt(28.0, 15.0),
            width_nm: nm(0.25),
            layer: CopperLayer::Inner(2),
            arc: None,
            teardrop: None,
            locked: false,
        });
        p.tracks.push(Track {
            id: 8104,
            net: clk_net,
            start: pt(20.0, 9.0),
            end: pt(20.0, 21.0),
            width_nm: nm(0.25),
            layer: CopperLayer::Bottom,
            arc: None,
            teardrop: None,
            locked: false,
        });
        // GND stitch via 2.5 mm away (within FastDigitalClock's 3.0 mm radius).
        p.vias.push(Via {
            id: 8003,
            net: gnd_net,
            position: pt(22.5, 15.0),
            drill_nm: nm(0.3),
            diameter_nm: nm(0.6),
            span: ViaSpan::Through,
            tenting: Default::default(),
            fill: Default::default(),
            backdrill: None,
            locked: false,
        });

        let snap = render_layout_som_snapshot(&p, 320, 240, true, &[])?;
        let vias_obj = snap.legend["vias"]
            .as_object()
            .ok_or("expected vias map in SoM legend")?;

        let buried = vias_obj
            .values()
            .find(|v| v["pos_mm"] == json!([10.0, 10.0]))
            .ok_or("missing buried via in SoM legend")?;
        assert_eq!(buried["connected_layers"], json!([]));
        assert!(buried["from_layer"].is_null());
        assert!(buried["to_layer"].is_null());
        assert_eq!(buried["stitch_status"], "unknown");
        assert!(buried["stitched"].is_null());

        let three = vias_obj
            .values()
            .find(|v| v["pos_mm"] == json!([20.0, 15.0]))
            .ok_or("missing 3-layer via in SoM legend")?;
        assert_eq!(three["connected_layers"], json!(["Top", "In2", "Bottom"]));
        assert_eq!(three["from_layer"], "Top");
        assert_eq!(three["to_layer"], "Bottom");
        assert_eq!(three["stitch_status"], "stitched");
        assert_eq!(three["stitched"], true);
        Ok(())
    }
}
