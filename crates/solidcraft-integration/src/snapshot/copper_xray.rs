//! Pure-Rust all-layers 2D `copper_xray` offscreen snapshot renderer.
//!
//! Renders every copper layer simultaneously on a crisp dark EDA background
//! (`#0d1117`) with unmistakable layer color coding (`F.Cu` red, `B.Cu` blue,
//! `In1.Cu` green, `In2.Cu` amber, `In3+` distinct hues), translucent inner
//! copper fills with staggered dashed boundaries so RF/antenna cutouts and
//! plane splits stand out immediately, exact physical track widths, gold THT
//! pads, silver/dark-drill vias, white-rimmed mounting holes, component
//! courtyards, readable refdes labels, and a compact bottom layer legend bar.
//!
//! Zero GPU or display server required — works identically in headless CLI,
//! MCP (`view.render_snapshot`), and Desktop.
use super::som::{
    Canvas, Viewport, board_outer_bounds, build_som_annotation, draw_badge_pill, draw_mm_grid,
    draw_mm_ruler, encode_png, resolve_highlight_net_ids, seg_len,
};
use super::{SnapshotCamera, SnapshotOutput, SnapshotOverlayOptions};
use crate::Result;
use sparksmith_core::geometry::{Point, Shape};
use sparksmith_core::ids::Id;
use sparksmith_core::layout::fill::FILL_CHORD_MM;
use sparksmith_core::layout::{
    BoardDrawing, GraphicOwner, PlacedItem, PlacedPad, placed_graphics, placed_keepouts,
    placed_pads,
};
use sparksmith_core::library::PadKind;
use sparksmith_core::model::fill::FillRegion;
use sparksmith_core::model::{CopperLayer, Project};
use std::collections::{BTreeMap, BTreeSet};

const BG_DARK: [u8; 4] = [13, 17, 23, 255]; // #0d1117
const SUBSTRATE_DARK: [u8; 4] = [19, 25, 34, 255];
const BOARD_OUTLINE: [u8; 4] = [226, 232, 240, 255]; // #e2e8f0
const COURTYARD_COL: [u8; 4] = [148, 163, 184, 130];
const KEEPOUT_BORDER: [u8; 4] = [244, 63, 94, 185];
const THT_GOLD: [u8; 4] = [234, 179, 8, 245]; // #eab308
const VIA_SILVER: [u8; 4] = [203, 213, 225, 245]; // #cbd5e1
const REFDES_TEXT: [u8; 4] = [241, 245, 249, 240];
const REFDES_BG: [u8; 4] = [13, 17, 23, 175];
const LEGEND_BG: [u8; 4] = [18, 24, 33, 250];
const LEGEND_BORDER: [u8; 4] = [51, 65, 85, 255];
const LEGEND_TEXT: [u8; 4] = [226, 232, 240, 255];

/// Canonical EDA copper-layer colors for `copper_xray` snapshots.
pub(super) fn xray_layer_rgb(layer: CopperLayer) -> (u8, u8, u8) {
    match layer {
        CopperLayer::Top => (255, 69, 69),       // #ff4545 F.Cu
        CopperLayer::Bottom => (59, 158, 255),   // #3b9eff B.Cu
        CopperLayer::Inner(1) => (34, 197, 94),  // #22c55e In1.Cu
        CopperLayer::Inner(2) => (245, 158, 11), // #f59e0b In2.Cu
        CopperLayer::Inner(3) => (6, 182, 212),  // #06b6d4 In3.Cu
        CopperLayer::Inner(4) => (168, 85, 247), // #a855f7 In4.Cu
        CopperLayer::Inner(5) => (236, 72, 153), // #ec4899 In5.Cu
        CopperLayer::Inner(_) => (20, 184, 166), // #14b8a6 In6+
    }
}

fn xray_layer_short_name(layer: CopperLayer) -> String {
    match layer {
        CopperLayer::Top => "F.CU".to_owned(),
        CopperLayer::Bottom => "B.CU".to_owned(),
        CopperLayer::Inner(n) => format!("IN{n}"),
    }
}

/// Render an all-layers 2D `copper_xray` PNG (without SoM/spotlight overlays).
pub(super) fn render_copper_xray_png(
    project: &Project,
    camera: SnapshotCamera,
    width_px: u32,
    height_px: u32,
) -> Result<Vec<u8>> {
    let out = render_copper_xray_snapshot(
        project,
        camera,
        width_px,
        height_px,
        &SnapshotOverlayOptions::default(),
    )?;
    Ok(out.png)
}

/// Render an all-layers 2D `copper_xray` snapshot, preserving `som_overlay` and
/// `highlight_nets` compatibility when requested.
pub(super) fn render_copper_xray_snapshot(
    project: &Project,
    camera: SnapshotCamera,
    width_px: u32,
    height_px: u32,
    overlay: &SnapshotOverlayOptions,
) -> Result<SnapshotOutput> {
    let w = width_px as usize;
    let h = height_px as usize;
    let mut canvas = Canvas::new(w, h, BG_DARK);

    let legend_h: f64 = if height_px >= 320 {
        26.0
    } else if height_px >= 160 {
        20.0
    } else {
        16.0
    };
    let draw_h = (f64::from(height_px) - legend_h).max(32.0);
    let mirror_x = camera == SnapshotCamera::Bottom;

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
    let graphics = placed_graphics(project);

    let highlight_ids = resolve_highlight_net_ids(project, &overlay.highlight_nets);
    let spotlight_mode = !overlay.highlight_nets.is_empty();
    let show_som = overlay.som_overlay || spotlight_mode;

    let pad_frac = if show_som { 0.085 } else { 0.055 };
    let vp = Viewport::fit_rect(
        bounds,
        0.0,
        0.0,
        f64::from(width_px),
        draw_h,
        pad_frac,
        mirror_x,
    );

    // 1. Subtle dark board substrate with cutouts + 5 mm coordinate grid.
    canvas.fill_polygon_with_holes(&vp, &outer_ring, &cutout_rings, SUBSTRATE_DARK);
    draw_mm_grid(&mut canvas, &vp, bounds);

    // 2. Partition layers: inner layers first (bottom-most visual z), then outer layers.
    let mut inner_layers: Vec<CopperLayer> = layers
        .iter()
        .copied()
        .filter(|l| matches!(l, CopperLayer::Inner(_)))
        .collect();
    inner_layers.sort_by_key(|l| match l {
        CopperLayer::Inner(n) => *n,
        _ => 0,
    });
    let outer_order = if camera == SnapshotCamera::Bottom {
        [CopperLayer::Top, CopperLayer::Bottom]
    } else {
        [CopperLayer::Bottom, CopperLayer::Top]
    };

    // 3. Draw inner copper fills (translucent fill + staggered dashed boundary) and inner tracks.
    let fill_alpha = if spotlight_mode { 22 } else { 68 };
    let fill_border_alpha = if spotlight_mode { 64 } else { 220 };
    let track_alpha_inner = if spotlight_mode { 42 } else { 235 };

    for (idx, &layer) in inner_layers.iter().enumerate() {
        let phase = (idx as f32) * 5.0;
        draw_xray_fills_on_layer(
            &mut canvas,
            &vp,
            project,
            layer,
            fill_alpha,
            fill_border_alpha,
            phase,
            None,
        );
    }
    for &layer in &inner_layers {
        draw_xray_tracks_on_layer(&mut canvas, &vp, project, layer, track_alpha_inner, None);
    }

    // 4. Outer copper fills (translucent + dashed boundary) so top/bottom pours stand out.
    let outer_fill_alpha = if spotlight_mode { 18 } else { 52 };
    let outer_border_alpha = if spotlight_mode { 55 } else { 190 };
    for (idx, &layer) in outer_order.iter().enumerate() {
        let phase = ((inner_layers.len() + idx) as f32) * 5.0;
        draw_xray_fills_on_layer(
            &mut canvas,
            &vp,
            project,
            layer,
            outer_fill_alpha,
            outer_border_alpha,
            phase,
            None,
        );
    }

    // 5. Keepout perimeter outlines (both board keepouts and footprint antenna keepouts).
    draw_keepout_outlines(&mut canvas, &vp, project);

    // 6. Outer SMD pads & tracks (B.Cu blue, F.Cu red) with exact physical track widths.
    for (idx, &layer) in outer_order.iter().enumerate() {
        let (pad_alpha, track_alpha) = if spotlight_mode {
            (40, 42)
        } else if idx == 0 {
            (220, 235)
        } else {
            (230, 245)
        };
        draw_xray_smd_pads_on_layer(&mut canvas, &vp, &pads, layer, pad_alpha, None);
        draw_xray_tracks_on_layer(&mut canvas, &vp, project, layer, track_alpha, None);
    }

    // 7. Spotlight overlay for `highlight_nets` when active.
    if spotlight_mode {
        for (idx, &layer) in inner_layers.iter().chain(outer_order.iter()).enumerate() {
            draw_xray_fills_on_layer(
                &mut canvas,
                &vp,
                project,
                layer,
                96,
                235,
                (idx as f32) * 5.0,
                Some(&highlight_ids),
            );
        }
        for &net_id in &highlight_ids {
            draw_xray_spotlight_net(&mut canvas, &vp, project, &pads, net_id);
        }
    }

    // 8. Gold THT pads + dark drills.
    draw_xray_tht_pads(&mut canvas, &vp, &pads, spotlight_mode, &highlight_ids);

    // 9. Vias (silver ring + dark drill).
    draw_xray_vias(&mut canvas, &vp, project, spotlight_mode, &highlight_ids);

    // 10. Mounting holes (dark circle + crisp white rim).
    draw_xray_mounting_holes(&mut canvas, &vp, project, &pads);

    // 11. Crisp white board outline + cutouts.
    canvas.stroke_closed_ring(&vp, &outer_ring, BOARD_OUTLINE, 1.8);
    for cutout in &cutout_rings {
        canvas.stroke_closed_ring(&vp, cutout, BOARD_OUTLINE, 1.4);
    }

    // 12. Component courtyards.
    draw_courtyards(&mut canvas, &vp, &graphics);

    // 13. Readable refdes labels.
    draw_refdes_labels(&mut canvas, &vp, project, &graphics, draw_h as f32);

    // 14. Optional Set-of-Mark badges + mm ruler (when `som_overlay` or `highlight_nets`).
    let som_legend = if show_som {
        draw_mm_ruler(&mut canvas, &vp, bounds);
        let ann =
            build_som_annotation(project, &highlight_ids, overlay.som_overlay, spotlight_mode);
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
        Some(ann.to_json(project, bounds, overlay.som_overlay, spotlight_mode))
    } else {
        None
    };

    // 15. Compact bottom legend bar with per-layer track counts, lengths, vias, and fills.
    draw_legend_bar(&mut canvas, project, &layers, legend_h as f32);

    let png = encode_png(&canvas)?;
    Ok(SnapshotOutput { png, som_legend })
}

#[allow(clippy::too_many_arguments)]
fn draw_xray_fills_on_layer(
    canvas: &mut Canvas,
    vp: &Viewport,
    project: &Project,
    layer: CopperLayer,
    fill_alpha: u8,
    border_alpha: u8,
    dash_phase: f32,
    filter_nets: Option<&BTreeSet<Id>>,
) {
    let (r, g, b) = xray_layer_rgb(layer);
    let fill_col = [r, g, b, fill_alpha];
    let border_col = [r, g, b, border_alpha];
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
                canvas.fill_polygon_with_holes(vp, &outer_mm, &holes_mm, fill_col);
                canvas.stroke_dashed_closed_ring(
                    vp, &outer_mm, border_col, 1.4, 6.0, 4.0, dash_phase,
                );
                for hole in &holes_mm {
                    canvas
                        .stroke_dashed_closed_ring(vp, hole, border_col, 1.2, 5.0, 4.0, dash_phase);
                }
            }
        } else {
            let outline = match fill.region {
                FillRegion::Board => project.board().outer.flatten(FILL_CHORD_MM),
                FillRegion::Drawn => fill.outline.flatten(FILL_CHORD_MM),
            };
            canvas.stroke_dashed_closed_ring(
                vp,
                &outline,
                [r, g, b, border_alpha / 2],
                1.2,
                6.0,
                4.0,
                dash_phase,
            );
        }
    }
}

fn draw_keepout_outlines(canvas: &mut Canvas, vp: &Viewport, project: &Project) {
    for ko in &project.keepouts {
        let ring = ko.outline.flatten(0.15);
        if ring.len() >= 3 {
            canvas.stroke_dashed_closed_ring(vp, &ring, KEEPOUT_BORDER, 1.2, 4.0, 4.0, 0.0);
        }
    }
    for pko in placed_keepouts(project) {
        let ring = pko.keepout.outline.flatten(0.15);
        if ring.len() >= 3 {
            canvas.stroke_dashed_closed_ring(vp, &ring, KEEPOUT_BORDER, 1.2, 4.0, 4.0, 2.0);
        }
    }
}

fn draw_xray_smd_pads_on_layer(
    canvas: &mut Canvas,
    vp: &Viewport,
    pads: &[PlacedPad],
    layer: CopperLayer,
    alpha: u8,
    filter_nets: Option<&BTreeSet<Id>>,
) {
    let (r, g, b) = xray_layer_rgb(layer);
    let col = [r, g, b, alpha];
    for p in pads {
        if matches!(p.pad.kind, PadKind::PlatedThrough | PadKind::NonPlatedHole) {
            continue;
        }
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
}

fn draw_xray_tracks_on_layer(
    canvas: &mut Canvas,
    vp: &Viewport,
    project: &Project,
    layer: CopperLayer,
    alpha: u8,
    filter_nets: Option<&BTreeSet<Id>>,
) {
    let (r, g, b) = xray_layer_rgb(layer);
    let col = [r, g, b, alpha];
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
        // Preserve true physical track width so thin vs. wide power trunks jump out.
        let width_px = vp.px(t.width_nm.to_mm_f64()).max(1.2);
        canvas.stroke_line(x0, y0, x1, y1, col, width_px);
    }
}

fn draw_xray_spotlight_net(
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
        let (r, g, b) = xray_layer_rgb(t.layer);
        canvas.stroke_line(x0, y0, x1, y1, [r, g, b, 255], vp.px(w).max(1.8));
    }
    for p in pads {
        if p.net != Some(net_id) {
            continue;
        }
        let ring = p.outline().flatten(0.08);
        if ring.len() >= 3 {
            let col = if p.pad.kind == PadKind::PlatedThrough {
                THT_GOLD
            } else if p.on_copper(CopperLayer::Top) {
                let (r, g, b) = xray_layer_rgb(CopperLayer::Top);
                [r, g, b, 255]
            } else {
                let (r, g, b) = xray_layer_rgb(CopperLayer::Bottom);
                [r, g, b, 255]
            };
            canvas.fill_polygon_with_holes(vp, &ring, &[], col);
            canvas.stroke_closed_ring(vp, &ring, halo, 1.8);
        }
    }
}

fn draw_xray_tht_pads(
    canvas: &mut Canvas,
    vp: &Viewport,
    pads: &[PlacedPad],
    spotlight_mode: bool,
    highlight_ids: &BTreeSet<Id>,
) {
    for p in pads {
        if p.pad.kind != PadKind::PlatedThrough {
            continue;
        }
        let highlighted = !spotlight_mode || p.net.is_some_and(|n| highlight_ids.contains(&n));
        let alpha = if highlighted { THT_GOLD[3] } else { 70 };
        let col = [THT_GOLD[0], THT_GOLD[1], THT_GOLD[2], alpha];
        let ring = p.outline().flatten(0.08);
        if ring.len() >= 3 {
            canvas.fill_polygon_with_holes(vp, &ring, &[], col);
        }
        for hole in p.holes() {
            let hring = hole.shape.flatten(0.08);
            if hring.len() >= 3 {
                canvas.fill_polygon_with_holes(vp, &hring, &[], BG_DARK);
            }
        }
    }
}

fn draw_xray_vias(
    canvas: &mut Canvas,
    vp: &Viewport,
    project: &Project,
    spotlight_mode: bool,
    highlight_ids: &BTreeSet<Id>,
) {
    for v in &project.vias {
        let (vx, vy) = vp.pt(v.position.to_mm_f64());
        let highlighted = !spotlight_mode || highlight_ids.contains(&v.net);
        let outer_r = vp.px(0.5 * v.diameter_nm.to_mm_f64()).max(2.2);
        let drill_r = vp
            .px(0.5 * v.drill_nm.to_mm_f64())
            .max(1.0)
            .min((outer_r - 0.8).max(0.8));
        if spotlight_mode && highlighted {
            canvas.stroke_circle(vx, vy, outer_r + 2.2, [255, 250, 220, 230], 1.6);
        }
        let ring_col = if highlighted {
            VIA_SILVER
        } else {
            [VIA_SILVER[0], VIA_SILVER[1], VIA_SILVER[2], 75]
        };
        canvas.fill_circle(vx, vy, outer_r, ring_col);
        canvas.fill_circle(vx, vy, drill_r, BG_DARK);
    }
}

fn draw_xray_mounting_holes(
    canvas: &mut Canvas,
    vp: &Viewport,
    project: &Project,
    pads: &[PlacedPad],
) {
    for mh in &project.board().holes {
        let (hx, hy) = vp.pt(mh.at.to_mm_f64());
        let r = vp.px(0.5 * mh.drill_nm.to_mm_f64()).max(2.5);
        canvas.fill_circle(hx, hy, r, BG_DARK);
        canvas.stroke_circle(hx, hy, r, BOARD_OUTLINE, 1.6);
    }
    for p in pads {
        if p.pad.kind != PadKind::NonPlatedHole {
            continue;
        }
        for hole in p.holes() {
            let hring = hole.shape.flatten(0.08);
            if hring.len() >= 3 {
                canvas.fill_polygon_with_holes(vp, &hring, &[], BG_DARK);
                canvas.stroke_closed_ring(vp, &hring, BOARD_OUTLINE, 1.5);
            }
        }
    }
}

fn draw_courtyards(
    canvas: &mut Canvas,
    vp: &Viewport,
    graphics: &[sparksmith_core::layout::PlacedGraphic],
) {
    for g in graphics {
        if !matches!(g.layer, BoardDrawing::Courtyard(_)) {
            continue;
        }
        let PlacedItem::Shape { shape, .. } = &g.item else {
            continue;
        };
        let pts = shape.flatten(0.15);
        if pts.len() < 2 {
            continue;
        }
        if matches!(
            shape,
            Shape::Rect { .. } | Shape::Circle { .. } | Shape::Polygon { .. }
        ) {
            canvas.stroke_closed_ring(vp, &pts, COURTYARD_COL, 1.0);
        } else {
            for w in pts.windows(2) {
                let (x0, y0) = vp.pt(w[0]);
                let (x1, y1) = vp.pt(w[1]);
                canvas.stroke_line(x0, y0, x1, y1, COURTYARD_COL, 1.0);
            }
        }
    }
}

fn draw_refdes_labels(
    canvas: &mut Canvas,
    vp: &Viewport,
    project: &Project,
    graphics: &[sparksmith_core::layout::PlacedGraphic],
    max_y_px: f32,
) {
    // Prefer authored silkscreen designator position if present, else placement center.
    let mut text_pos: BTreeMap<Id, Point> = BTreeMap::new();
    for g in graphics {
        let GraphicOwner::Part { instance, .. } = g.owner else {
            continue;
        };
        if !matches!(g.layer, BoardDrawing::Silkscreen(_)) {
            continue;
        }
        if let PlacedItem::Text(t) = &g.item
            && project
                .instance(instance)
                .is_some_and(|inst| !inst.designator.is_empty() && t.text == inst.designator)
        {
            text_pos.entry(instance).or_insert(t.at);
        }
    }

    let mut entries: Vec<(String, Point)> = Vec::new();
    for placement in &project.placements {
        let Some(inst) = project.instance(placement.instance) else {
            continue;
        };
        if inst.designator.is_empty() {
            continue;
        }
        let pos = text_pos
            .get(&inst.id)
            .copied()
            .unwrap_or_else(|| placement.position.to_mm_f64());
        entries.push((inst.designator.clone(), pos));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut placed: Vec<(f32, f32, f32, f32)> = Vec::new();
    let pad_x = 2.0_f32;
    let pad_y = 1.5_f32;
    for (label, pos_mm) in entries {
        let (cx, cy) = vp.pt(pos_mm);
        let tw = (label.chars().count() as f32) * 6.0;
        let th = 7.0_f32;
        let bw = tw + 2.0 * pad_x;
        let bh = th + 2.0 * pad_y;
        let limit_x = (canvas.w as f32 - bw - 2.0).max(2.0);
        let limit_y = (max_y_px - bh - 2.0).max(2.0);

        let offsets: [(f32, f32); 5] = [
            (0.0, 0.0),
            (0.0, -(bh + 2.0)),
            (0.0, bh + 2.0),
            (bw + 2.0, 0.0),
            (-(bw + 2.0), 0.0),
        ];
        let mut chosen = None;
        for (ox, oy) in offsets {
            let x = (cx - 0.5 * bw + ox).clamp(2.0, limit_x);
            let y = (cy - 0.5 * bh + oy).clamp(2.0, limit_y);
            let collides = placed.iter().any(|&(px, py, pw, ph)| {
                x < px + pw + 1.0 && x + bw + 1.0 > px && y < py + ph + 1.0 && y + bh + 1.0 > py
            });
            if !collides {
                chosen = Some((x, y));
                break;
            }
        }
        let Some((x, y)) = chosen else {
            continue;
        };
        canvas.fill_rect(x, y, bw, bh, REFDES_BG);
        canvas.draw_text(
            (x + pad_x) as i32,
            (y + pad_y) as i32,
            &label,
            1,
            REFDES_TEXT,
        );
        placed.push((x, y, bw, bh));
    }
}

fn draw_legend_bar(
    canvas: &mut Canvas,
    project: &Project,
    stackup_layers: &[CopperLayer],
    bar_h: f32,
) {
    let y0 = (canvas.h as f32 - bar_h).max(0.0);
    canvas.fill_rect(0.0, y0, canvas.w as f32, bar_h, LEGEND_BG);
    canvas.stroke_line(0.0, y0, canvas.w as f32, y0, LEGEND_BORDER, 1.0);

    // Aggregate per-layer track counts and total lengths (mm).
    let mut track_stats: BTreeMap<CopperLayer, (usize, f64)> = BTreeMap::new();
    for &l in stackup_layers {
        track_stats.entry(l).or_insert((0, 0.0));
    }
    for t in &project.tracks {
        let len = seg_len(t.start.to_mm_f64(), t.end.to_mm_f64());
        let entry = track_stats.entry(t.layer).or_insert((0, 0.0));
        entry.0 += 1;
        entry.1 += len;
    }

    // Order legend cleanly: F.Cu, B.Cu, In1, In2, In3...
    let mut ordered: Vec<CopperLayer> = track_stats.keys().copied().collect();
    ordered.sort_by_key(|l| match l {
        CopperLayer::Top => 0usize,
        CopperLayer::Bottom => 1,
        CopperLayer::Inner(n) => (*n as usize).saturating_add(2),
    });

    let text_y = (y0 + (bar_h - 7.0) * 0.5).round() as i32;
    let swatch_y = y0 + (bar_h - 7.0) * 0.5;
    let mut cursor_x = 8.0_f32;
    let max_x = (canvas.w as f32) - 8.0;

    for layer in ordered {
        let (count, len_mm) = track_stats.get(&layer).copied().unwrap_or((0, 0.0));
        let (r, g, b) = xray_layer_rgb(layer);
        let label = format!(
            "{}:{}({}MM)",
            xray_layer_short_name(layer),
            count,
            len_mm.round() as i64
        );
        let item_w = 11.0 + (label.chars().count() as f32) * 6.0 + 10.0;
        if cursor_x + item_w > max_x {
            // Try shorter label without mm if tight.
            let short = format!("{}:{}", xray_layer_short_name(layer), count);
            let short_w = 11.0 + (short.chars().count() as f32) * 6.0 + 8.0;
            if cursor_x + short_w > max_x {
                break;
            }
            canvas.fill_rect(cursor_x, swatch_y, 7.0, 7.0, [r, g, b, 255]);
            canvas.draw_text((cursor_x + 10.0) as i32, text_y, &short, 1, LEGEND_TEXT);
            cursor_x += short_w;
            continue;
        }
        canvas.fill_rect(cursor_x, swatch_y, 7.0, 7.0, [r, g, b, 255]);
        canvas.draw_text((cursor_x + 10.0) as i32, text_y, &label, 1, LEGEND_TEXT);
        cursor_x += item_w;
    }

    // Append via and fill counts.
    let via_label = format!("VIAS:{}", project.vias.len());
    let via_w = 11.0 + (via_label.chars().count() as f32) * 6.0 + 10.0;
    if cursor_x + via_w <= max_x {
        canvas.fill_circle(cursor_x + 3.5, swatch_y + 3.5, 3.5, VIA_SILVER);
        canvas.fill_circle(cursor_x + 3.5, swatch_y + 3.5, 1.5, BG_DARK);
        canvas.draw_text((cursor_x + 10.0) as i32, text_y, &via_label, 1, LEGEND_TEXT);
        cursor_x += via_w;
    }

    let fill_label = format!("FILLS:{}", project.fills.len());
    let fill_w = (fill_label.chars().count() as f32) * 6.0 + 4.0;
    if cursor_x + fill_w <= max_x {
        canvas.draw_text(
            cursor_x as i32,
            text_y,
            &fill_label,
            1,
            [160, 174, 192, 255],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::Engine;
    use sparksmith_core::library::{Outline, Segment};
    use sparksmith_core::model::fill::{
        Fill, FillRegion, FillSpec, FilledCopper, FilledRegion, Keepout, KeepoutLayers,
        KeepoutRules,
    };
    use sparksmith_core::model::{Net, Stackup, Track, Via, ViaSpan};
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

    fn decode_rgba(
        png_bytes: &[u8],
    ) -> std::result::Result<(u32, u32, Vec<u8>), Box<dyn std::error::Error>> {
        let decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
        let mut reader = decoder.read_info()?;
        let mut buf = vec![0u8; reader.output_buffer_size().ok_or("png buffer size")?];
        let info = reader.next_frame(&mut buf)?;
        buf.truncate(info.buffer_size());
        Ok((info.width, info.height, buf))
    }

    #[test]
    fn copper_xray_renders_all_layers_and_excludes_antenna_keepout()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.stackup = Stackup::preset(4)?;
        p.tracks.clear();
        p.vias.clear();
        p.fills.clear();
        p.keepouts.clear();

        // Set clean 60x40 mm rectangular board outline.
        p.board_size = pt(60.0, 40.0);
        p.board_shape = sparksmith_core::BoardShape::Rectangle;

        let gnd_net: Id = 500;
        let pwr_net: Id = 501;
        let sig_net: Id = 502;
        for (id, name) in [(gnd_net, "GND"), (pwr_net, "3V3"), (sig_net, "SIG_A")] {
            p.nets.push(Net {
                id,
                name: name.into(),
                terminals: Vec::new(),
            });
        }

        // Antenna keepout zone on the right edge: x in [45..60], y in [5..35].
        p.keepouts.push(Keepout {
            id: 9001,
            name: "RF_ANTENNA_KEEPOUT".into(),
            outline: rect_outline(45.0, 5.0, 60.0, 35.0),
            layers: KeepoutLayers::All,
            forbid: KeepoutRules::default(),
        });

        // In1.Cu (green) GND plane covering left half x=[2..22], y=[2..38] (excludes antenna zone).
        let mut in1_fill = Fill::from_spec(
            6001,
            FillSpec {
                name: "IN1_GND".into(),
                net: Some(gnd_net),
                layer: CopperLayer::Inner(1),
                region: FillRegion::Drawn,
                outline: rect_outline(2.0, 2.0, 22.0, 38.0),
                priority: 0,
                settings: Default::default(),
            },
        );
        in1_fill.computed = Some(FilledCopper {
            key: "in1".into(),
            regions: vec![FilledRegion {
                outer: rect_ring(2.0, 2.0, 22.0, 38.0),
                holes: Vec::new(),
            }],
            removed_islands: 0,
            removed_spokes: Vec::new(),
        });
        p.fills.push(in1_fill);

        // In2.Cu (amber) 3V3 plane covering middle-right x=[24..58], y=[2..38] WITH hole for antenna keepout x=[45..58], y=[5..35].
        let mut in2_fill = Fill::from_spec(
            6002,
            FillSpec {
                name: "IN2_3V3".into(),
                net: Some(pwr_net),
                layer: CopperLayer::Inner(2),
                region: FillRegion::Drawn,
                outline: rect_outline(24.0, 2.0, 58.0, 38.0),
                priority: 0,
                settings: Default::default(),
            },
        );
        in2_fill.computed = Some(FilledCopper {
            key: "in2".into(),
            regions: vec![FilledRegion {
                outer: rect_ring(24.0, 2.0, 58.0, 38.0),
                holes: vec![rect_ring(45.0, 5.0, 58.0, 35.0)],
            }],
            removed_islands: 0,
            removed_spokes: Vec::new(),
        });
        p.fills.push(in2_fill);

        // F.Cu (red) wide power track at y=10, x=6..36.
        p.tracks.push(Track {
            id: 7001,
            net: pwr_net,
            start: pt(6.0, 10.0),
            end: pt(36.0, 10.0),
            width_nm: nm(1.0),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });

        // B.Cu (blue) track at y=28, x=6..36.
        p.tracks.push(Track {
            id: 7002,
            net: sig_net,
            start: pt(6.0, 28.0),
            end: pt(36.0, 28.0),
            width_nm: nm(0.8),
            layer: CopperLayer::Bottom,
            arc: None,
            teardrop: None,
            locked: false,
        });

        // Via at (20, 20).
        p.vias.push(Via {
            id: 8001,
            net: gnd_net,
            position: pt(20.0, 20.0),
            drill_nm: nm(0.3),
            diameter_nm: nm(0.8),
            span: ViaSpan::Through,
            tenting: Default::default(),
            fill: Default::default(),
            backdrill: None,
            locked: false,
        });

        let width_px = 600;
        let height_px = 420;
        let png = render_copper_xray_png(&p, SnapshotCamera::Top, width_px, height_px)?;
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));

        let (w, h, rgba) = decode_rgba(&png)?;
        assert_eq!(w, width_px);
        assert_eq!(h, height_px);

        // Background corner pixel should be dark EDA #0d1117.
        assert_eq!(&rgba[0..3], &[13, 17, 23]);

        // Count distinct color populations across the board viewport.
        let mut red_px = 0usize;
        let mut blue_px = 0usize;
        let mut green_px = 0usize;
        let mut amber_px = 0usize;
        let board_h_limit = (h as usize).saturating_sub(30);
        for y in 0..board_h_limit {
            for x in 0..(w as usize) {
                let idx = (y * (w as usize) + x) * 4;
                let (r, g, b) = (rgba[idx], rgba[idx + 1], rgba[idx + 2]);
                if r > 200 && g < 110 && b < 110 {
                    red_px += 1;
                } else if b > 200 && r < 110 && g > 100 {
                    blue_px += 1;
                } else if g > r.saturating_add(30) && g > b.saturating_add(15) && g >= 60 {
                    green_px += 1;
                } else if r > g.saturating_add(12) && g > b.saturating_add(20) && r >= 65 {
                    amber_px += 1;
                }
            }
        }
        assert!(
            red_px > 50,
            "expected distinct F.Cu red pixels, got {red_px}"
        );
        assert!(
            blue_px > 50,
            "expected distinct B.Cu blue pixels, got {blue_px}"
        );
        assert!(
            green_px > 200,
            "expected distinct In1.Cu green pixels, got {green_px}"
        );
        assert!(
            amber_px > 200,
            "expected distinct In2.Cu amber pixels, got {amber_px}"
        );

        // Sample the center of the antenna keepout cutout at (52 mm, 20 mm):
        // It must NOT contain amber (In2) or green (In1) inner copper fill —
        // it must stay pure dark substrate!
        let bounds = board_outer_bounds(&p);
        let vp = Viewport::fit_rect(
            bounds,
            0.0,
            0.0,
            f64::from(width_px),
            f64::from(height_px) - 26.0,
            0.055,
            false,
        );
        let (kx, ky) = vp.pt([52.0, 20.0]);
        let kidx = ((ky.round() as usize) * (w as usize) + (kx.round() as usize)) * 4;
        let (kr, kg, kb) = (rgba[kidx], rgba[kidx + 1], rgba[kidx + 2]);
        assert!(
            kr < 40 && kg < 45 && kb < 55,
            "antenna keepout interior at (52,20) must be clear dark substrate, got RGB({kr},{kg},{kb})"
        );

        // Meanwhile, (32 mm, 20 mm) inside In2 amber plane (outside antenna keepout) MUST show amber fill.
        let (ax, ay) = vp.pt([32.0, 20.0]);
        let aidx = ((ay.round() as usize) * (w as usize) + (ax.round() as usize)) * 4;
        let (ar, ag, ab) = (rgba[aidx], rgba[aidx + 1], rgba[aidx + 2]);
        assert!(
            ar > ag + 10 && ag > ab + 15,
            "expected amber In2 fill at (32,20), got RGB({ar},{ag},{ab})"
        );

        // And `som_overlay` / `highlight_nets` compatibility works cleanly in copper_xray mode.
        let som_out = render_copper_xray_snapshot(
            &p,
            SnapshotCamera::Top,
            400,
            300,
            &SnapshotOverlayOptions {
                som_overlay: true,
                highlight_nets: vec!["SIG_A".into()],
            },
        )?;
        assert!(som_out.png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(som_out.som_legend.is_some());
        Ok(())
    }
}
