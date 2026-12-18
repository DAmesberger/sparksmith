//! Shared `label_solve` PCB silkscreen reference-designator solver (`plan::silkscreen`).
//!
//! Wires PCB silkscreen refdes placement directly onto Track 4's deterministic
//! 2-SAT + MRV + 1/2-opt conflict-graph engine ([`crate::label_solve`]) without
//! mutating footprint definitions or moving any component (`0 nm` drift on all
//! placements, locked or unlocked!).
//!
//! Every candidate slot is evaluated against exact stroke geometry from
//! [`crate::layout::legend::text_strokes`], exact solder-mask pad openings from
//! [`crate::layout::placed::placed_pads`], vias, board mounting holes, cutouts,
//! board edge clearances, foreign component courtyards, and peer refdes labels —
//! targeting **0 `board.silk_over_pad`**, **0 off-board text**, and **0 overlapping
//! reference designators** on dense 4-layer boards.
use super::place::LocalPartFootprint;
use crate::diagnostics::Result;
use crate::geometry::{
    Bounds, Point, distance, polygon_contains, polyline_polygon_distance, segment_distance,
};
use crate::ids::{GraphicId, Id};
use crate::instances;
use crate::label_solve::{LabelItem, LabelSlot, SolveConfig, boxes_overlap, solve};
use crate::layout::board_edge::{BoardEdges, EdgeVerdict};
use crate::layout::legend::text_strokes;
use crate::layout::legend_check::{SilkOverPads, legend_off_board, silk_over_pads};
use crate::layout::{
    BoardDrawing, CopperRing, GraphicOwner, PlacedItem, placed_graphics, placed_pads,
    placement_transform,
};
use crate::library::graphics::{DrawingLayer, Item, PlacedText, Rotation};
use crate::model::{CopperLayer, Layer, Project, TextPlacement, Track};
use crate::rules::SilkscreenRules;
use crate::units::{Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Chord tolerance matching `layout::legend_check::CHORD_MM`.
const CHORD_MM: f64 = 0.01;
/// Extra safety clearance around solder-mask pad openings (mm) beyond stroke half-width.
const PAD_SAFETY_MM: f64 = 0.06;
/// Minimum spacing between two silkscreen designator ink boxes (mm).
const INTER_LABEL_CLEARANCE_MM: f64 = 0.15;

/// Configuration for [`solve_silkscreen_refdes`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SilkscreenSolveConfig {
    /// Minimum clearance between two silkscreen labels (mm).
    pub label_clearance_mm: f64,
    /// Extra safety margin around pad solder-mask openings (mm).
    pub pad_safety_mm: f64,
    /// Extra safety margin around vias & mounting holes (mm).
    pub hole_safety_mm: f64,
    /// Maximum 2-opt conflict-repair sweeps passed to [`crate::label_solve::solve`].
    pub max_2opt_passes: usize,
}

impl Default for SilkscreenSolveConfig {
    fn default() -> Self {
        Self {
            label_clearance_mm: INTER_LABEL_CLEARANCE_MM,
            pad_safety_mm: PAD_SAFETY_MM,
            hole_safety_mm: 0.08,
            max_2opt_passes: 8,
        }
    }
}

/// Summary report returned by [`solve_silkscreen_refdes`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SilkscreenSolveReport {
    pub total_designators: usize,
    pub moved_designators: usize,
    pub solved_by_2sat_top: bool,
    pub solved_by_2sat_bottom: bool,
    pub label_overlaps_remaining: usize,
    pub silk_over_pad_before: usize,
    pub silk_over_pad_after: usize,
    pub off_board_before: usize,
    pub off_board_after: usize,
}

#[derive(Clone, Debug)]
struct MaskOpening {
    ring: Vec<Point>,
    bounds: Bounds,
}

#[derive(Clone, Copy, Debug)]
struct CircleObstacle {
    center: Point,
    radius: f64,
}

#[derive(Clone, Debug)]
struct CandidateChoice {
    placement: Option<TextPlacement>,
}

#[derive(Clone, Debug)]
struct RefdesTarget {
    instance: Id,
    graphic: GraphicId,
    choices: Vec<CandidateChoice>,
}

/// Relocate PCB silkscreen reference designators on `project` using the shared
/// [`crate::label_solve`] engine so they clear pads, vias, mounting holes,
/// cutouts, board edges, foreign courtyards, and peer designators.
///
/// Never moves any component (`0 nm` placement drift), never hides designators,
/// and never mutates footprint definitions (edits only `Instance::text_placements`).
pub fn solve_silkscreen_refdes(
    project: &mut Project,
    config: &SilkscreenSolveConfig,
) -> Result<SilkscreenSolveReport> {
    let silk_over_pad_before = count_silk_over_pad(project);
    let off_board_before = legend_off_board(project).len();

    let mut report = SilkscreenSolveReport {
        silk_over_pad_before,
        off_board_before,
        ..Default::default()
    };

    for side in [Layer::Top, Layer::Bottom] {
        let printed = match side {
            Layer::Top => project.stackup.silkscreen_top,
            Layer::Bottom => project.stackup.silkscreen_bottom,
        };
        if !printed {
            continue;
        }
        let side_res = solve_side(project, side, config)?;
        report.total_designators += side_res.total;
        report.moved_designators += side_res.moved;
        report.label_overlaps_remaining += side_res.overlaps;
        match side {
            Layer::Top => report.solved_by_2sat_top = side_res.solved_by_2sat,
            Layer::Bottom => report.solved_by_2sat_bottom = side_res.solved_by_2sat,
        }
    }

    report.silk_over_pad_after = count_silk_over_pad(project);
    report.off_board_after = legend_off_board(project).len();
    Ok(report)
}

struct SideSolveSummary {
    total: usize,
    moved: usize,
    overlaps: usize,
    solved_by_2sat: bool,
}

fn solve_side(
    project: &mut Project,
    side: Layer,
    config: &SilkscreenSolveConfig,
) -> Result<SideSolveSummary> {
    let rules = project.rules.effective();
    let silk = rules.silkscreen;
    let edge_limit = silk.edge_clearance_nm.to_mm_f64();
    let board = project.board();
    let board_edges = BoardEdges::of(project);
    let board_bounds = board.bounds();

    // 1. Collect exact solder-mask pad openings on `side` (matching `legend_check`).
    let mut openings: Vec<MaskOpening> = Vec::new();
    for pad in placed_pads(project) {
        if !pad.pad.kind.through_hole() && pad.layer != side {
            continue;
        }
        let Some(by) = pad.mask_expansion(rules.mask.expansion_nm.to_mm_f64()) else {
            continue;
        };
        for piece in pad.pad.shape.offset_pieces(by, CHORD_MM) {
            let ring = piece
                .outer
                .transformed(&pad.pad_transform())
                .flatten(CHORD_MM);
            if let Some(bounds) = Bounds::of(ring.iter().copied()) {
                openings.push(MaskOpening { ring, bounds });
            }
        }
    }

    // 2. Collect vias & board mounting holes (both sides).
    let mut circles: Vec<CircleObstacle> = Vec::new();
    for via in &project.vias {
        circles.push(CircleObstacle {
            center: via.position_mm(),
            radius: via.diameter_nm.to_mm_f64() * 0.5 + config.hole_safety_mm,
        });
    }
    for hole in &board.holes {
        let r = hole
            .pad_diameter_mm()
            .unwrap_or_else(|| hole.drill_mm())
            .max(hole.drill_mm())
            * 0.5
            + config.hole_safety_mm;
        circles.push(CircleObstacle {
            center: hole.at_mm(),
            radius: r,
        });
    }

    // 3. Collect fixed board text boxes on `side` as forbidden static rects.
    let mut fixed_text_rects: Vec<Bounds> = Vec::new();
    for g in placed_graphics(project) {
        if g.layer != BoardDrawing::Silkscreen(side) {
            continue;
        }
        if matches!(g.owner, GraphicOwner::BoardText { .. })
            && let PlacedItem::Text(text) = &g.item
            && let Some(bb) = text_ink_bounds(text, &silk)
        {
            fixed_text_rects.push(bb);
        }
    }

    // 4. Collect per-instance component courtyard boxes on `side`.
    let mut courtyards: BTreeMap<Id, Bounds> = BTreeMap::new();
    for pl in &project.placements {
        if pl.layer != side {
            continue;
        }
        if let Some(fp) = LocalPartFootprint::of(project, pl.instance) {
            let tr =
                LocalPartFootprint::pose_transform(pl.position_mm(), pl.rotation_mdeg, pl.layer);
            let mut bb: Option<Bounds> = None;
            for (_, ring) in &fp.courtyards {
                if let Some(rb) = Bounds::of(ring.iter().map(|&p| tr.apply(p))) {
                    bb = Some(match bb {
                        Some(prev) => prev.union(rb),
                        None => rb,
                    });
                }
            }
            if let Some(b) = bb {
                courtyards.insert(pl.instance, b);
            }
        }
    }

    // 5. Build deterministic `LabelItem`s for every component with a silkscreen designator on `side`.
    let mut placements: Vec<crate::model::Placement> = project
        .placements
        .iter()
        .filter(|p| p.layer == side)
        .cloned()
        .collect();
    placements.sort_by_key(|p| p.instance);

    let mut targets: Vec<RefdesTarget> = Vec::new();
    let mut label_items: Vec<LabelItem> = Vec::new();

    for pl in &placements {
        let Some(inst) = project.instance(pl.instance) else {
            continue;
        };
        let Ok(graphic_id) = instances::text::target(project, pl.instance, None) else {
            continue;
        };
        let Ok(resolved) = instances::resolve(&project.library, inst) else {
            continue;
        };
        let Some(physical) = resolved.physical else {
            continue;
        };
        let footprint = &physical.footprint.definition;
        let Some(graphic) = footprint.graphics.iter().find(|g| g.id == graphic_id) else {
            continue;
        };
        let Item::Text(base_text) = &graphic.item else {
            continue;
        };
        if !base_text.visible || graphic.layer != DrawingLayer::Silkscreen {
            continue;
        }
        // Check effective side of this graphic.
        let eff_side = match graphic.side {
            crate::library::graphics::Side::Component => pl.layer,
            crate::library::graphics::Side::Opposite => match pl.layer {
                Layer::Top => Layer::Bottom,
                Layer::Bottom => Layer::Top,
            },
        };
        if eff_side != side {
            continue;
        }

        let t = placement_transform(pl, &footprint.datum);
        let t_inv = t.inverse();
        let base_local = base_text.at.to_mm_f64();
        let comp_bb = courtyards
            .get(&pl.instance)
            .copied()
            .unwrap_or_else(|| Bounds::point(pl.position_mm()).inflated(1.0));
        let comp_center = [
            0.5 * (comp_bb.min[0] + comp_bb.max[0]),
            0.5 * (comp_bb.min[1] + comp_bb.max[1]),
        ];

        // Choose canonical turns yielding upright horizontal (0 deg) and vertical (90 deg) world text.
        let (turn_horiz, turn_vert) = upright_turns(base_text.rotation, &t);

        let est_h = base_text.height_nm.to_mm_f64().max(0.4);
        let est_w = (inst.designator.chars().count().max(1) as f64) * 0.6 * est_h;
        let hw = est_w * 0.5;
        let hh = est_h * 0.5;

        // Build candidate world positions & turns in deterministic preference order.
        let mut raw_cands: Vec<(Option<TextPlacement>, i64)> = Vec::new();
        // Candidate 0: footprint default placement (cost 0).
        raw_cands.push((None, 0));

        // Candidate ring slots around the component courtyard (N, S, E, W + lateral shifts + corners + center).
        let rings_mm = [0.25_f64, 0.70, 1.25, 1.90, 2.70, 3.60];
        let shifts_mm = [0.0_f64, -1.2, 1.2, -2.4, 2.4];

        let mut push_world_cand = |world_pt: Point, turn: Rotation, base_cost: i64| {
            let local_pt = t_inv.apply(world_pt);
            let dx = local_pt[0] - base_local[0];
            let dy = local_pt[1] - base_local[1];
            if let Ok(offset) = PointNm::from_mm_f64_rounded([dx, dy]) {
                let tp = TextPlacement {
                    offset,
                    turn,
                    hidden: false,
                };
                let stored = (tp != TextPlacement::default()).then_some(tp);
                raw_cands.push((stored, base_cost));
            }
        };

        // Interior center candidate (great for large ICs with clear center).
        push_world_cand(comp_center, turn_horiz, 15);
        push_world_cand(comp_center, turn_vert, 35);

        for (ri, &gap) in rings_mm.iter().enumerate() {
            let ring_pen = (ri as i64) * 60;
            for &shift in &shifts_mm {
                let shift_pen = (shift.abs() * 20.0).round() as i64;
                // North & South (horizontal upright preferred)
                push_world_cand(
                    [comp_center[0] + shift, comp_bb.max[1] + hh + gap],
                    turn_horiz,
                    20 + ring_pen + shift_pen,
                );
                push_world_cand(
                    [comp_center[0] + shift, comp_bb.min[1] - hh - gap],
                    turn_horiz,
                    25 + ring_pen + shift_pen,
                );
                // East & West (both horizontal and vertical upright)
                push_world_cand(
                    [comp_bb.max[0] + hw + gap, comp_center[1] + shift],
                    turn_horiz,
                    30 + ring_pen + shift_pen,
                );
                push_world_cand(
                    [comp_bb.min[0] - hw - gap, comp_center[1] + shift],
                    turn_horiz,
                    35 + ring_pen + shift_pen,
                );
                push_world_cand(
                    [comp_bb.max[0] + hh + gap, comp_center[1] + shift],
                    turn_vert,
                    45 + ring_pen + shift_pen,
                );
                push_world_cand(
                    [comp_bb.min[0] - hh - gap, comp_center[1] + shift],
                    turn_vert,
                    50 + ring_pen + shift_pen,
                );
            }
            // Diagonal corners of ring.
            for (sx, sy) in [(-1.0, 1.0), (1.0, 1.0), (-1.0, -1.0), (1.0, -1.0)] {
                let cx = if sx > 0.0 {
                    comp_bb.max[0] + hw + gap
                } else {
                    comp_bb.min[0] - hw - gap
                };
                let cy = if sy > 0.0 {
                    comp_bb.max[1] + hh + gap
                } else {
                    comp_bb.min[1] - hh - gap
                };
                push_world_cand([cx, cy], turn_horiz, 65 + ring_pen);
            }
        }

        // Deduplicate candidates by quantized offset + turn and score against exact ink geometry.
        let mut seen_keys: BTreeMap<(i64, i64, u8), usize> = BTreeMap::new();
        let mut choices: Vec<CandidateChoice> = Vec::new();
        let mut slots: Vec<LabelSlot> = Vec::new();

        for (tp_opt, base_cost) in raw_cands {
            let tp = tp_opt.unwrap_or_default();
            let turn_code = match tp.turn {
                Rotation::R0 => 0,
                Rotation::R90 => 1,
                Rotation::R180 => 2,
                Rotation::R270 => 3,
            };
            let key = (
                tp.offset.x_nm.get() / 10_000,
                tp.offset.y_nm.get() / 10_000,
                turn_code,
            );
            if seen_keys.contains_key(&key) {
                continue;
            }
            seen_keys.insert(key, choices.len());

            let m = tp.offset_mm();
            let at_local = [base_local[0] + m[0], base_local[1] + m[1]];
            let rot_local = base_text.rotation.degrees() + tp.turn.degrees();
            let placed = PlacedText {
                graphic: Some(graphic_id),
                text: inst.designator.clone(),
                at: t.apply(at_local),
                height: base_text.height_nm.to_mm_f64(),
                rotation_deg: t.apply_angle(rot_local).rem_euclid(360.0),
                justify: base_text.justify,
                mirrored: t.mirror,
                line_spacing: base_text.line_spacing,
            };

            let strokes = text_strokes(&placed, &silk);
            let Some(ink_bb) = strokes_ink_bounds(&strokes.strokes, strokes.width) else {
                continue;
            };

            // Exact static hazard evaluation:
            let pad_hits = count_stroke_pad_hits(
                &strokes.strokes,
                strokes.width,
                &ink_bb,
                &openings,
                config.pad_safety_mm,
            );
            let hole_hits =
                count_stroke_circle_hits(&strokes.strokes, strokes.width, &ink_bb, &circles);
            let edge_hits = usize::from(strokes_off_board(
                &strokes.strokes,
                strokes.width,
                side,
                &board_edges,
                edge_limit,
            ));
            let foreign_cy_hits = courtyards
                .iter()
                .filter(|&(&other_id, &other_bb)| {
                    other_id != pl.instance && boxes_overlap(&ink_bb, &other_bb)
                })
                .count();

            // Hard static obstacle hits = pad openings + vias/holes + off-board/edge + foreign courtyards!
            // Keep pad/hole/edge strictly weighted so `label_solve` always picks 0-hit slots first.
            let static_hits = pad_hits * 10 + hole_hits * 6 + edge_hits * 10 + foreign_cy_hits;
            let dist_pen = (distance(placed.at, comp_center) * 15.0).round() as i64;

            let slot = LabelSlot {
                bounds: ink_bb,
                detail_boxes: Vec::new(),
                cost: base_cost + dist_pen,
                static_hits,
                tag: choices.len() as u32,
            };
            slots.push(slot);
            choices.push(CandidateChoice { placement: tp_opt });
        }

        if !slots.is_empty() {
            label_items.push(LabelItem {
                id: pl.instance,
                slots,
            });
            targets.push(RefdesTarget {
                instance: pl.instance,
                graphic: graphic_id,
                choices,
            });
        }
    }

    if label_items.is_empty() {
        return Ok(SideSolveSummary {
            total: 0,
            moved: 0,
            overlaps: 0,
            solved_by_2sat: false,
        });
    }

    let safe_inset = edge_limit + silk.text_stroke(1.0) * 0.5;
    let safe_rect = Bounds {
        min: [
            board_bounds.min[0] + safe_inset,
            board_bounds.min[1] + safe_inset,
        ],
        max: [
            board_bounds.max[0] - safe_inset,
            board_bounds.max[1] - safe_inset,
        ],
    };
    let solve_cfg = SolveConfig {
        clearance_mm: config.label_clearance_mm,
        safe_rect: (safe_rect.max[0] > safe_rect.min[0] && safe_rect.max[1] > safe_rect.min[1])
            .then_some(safe_rect),
        forbidden_rects: fixed_text_rects,
        max_2opt_passes: config.max_2opt_passes,
    };

    // Invoke Track 4's shared exact 2-SAT + MRV + 2-opt conflict-graph solver!
    let solved = solve(&label_items, &solve_cfg);

    let mut moved = 0usize;
    for target in &targets {
        let Some(&chosen_idx) = solved.chosen.get(&target.instance) else {
            continue;
        };
        let Some(choice) = target.choices.get(chosen_idx) else {
            continue;
        };
        let prev = project
            .instance(target.instance)
            .and_then(|i| i.text_placements.get(&target.graphic).copied());
        if prev != choice.placement {
            instances::text::set(
                project,
                target.instance,
                Some(target.graphic),
                choice.placement,
            )?;
            moved += 1;
        }
    }

    Ok(SideSolveSummary {
        total: targets.len(),
        moved,
        overlaps: solved.overlaps,
        solved_by_2sat: solved.solved_by_2sat,
    })
}

// ---------------------------------------------------------------------------
// Internal geometry helpers
// ---------------------------------------------------------------------------

fn count_silk_over_pad(project: &Project) -> usize {
    match silk_over_pads(project) {
        SilkOverPads::Found(list) => list.len(),
        SilkOverPads::Limit => usize::MAX,
    }
}

fn upright_turns(base_rot: Rotation, t: &crate::geometry::Transform2) -> (Rotation, Rotation) {
    let all = [Rotation::R0, Rotation::R90, Rotation::R180, Rotation::R270];
    let mut horiz = Rotation::R0;
    let mut vert = Rotation::R90;
    for turn in all {
        let wdeg = t
            .apply_angle(base_rot.degrees() + turn.degrees())
            .rem_euclid(360.0);
        if (wdeg - 0.0).abs() < 1.0 || (wdeg - 360.0).abs() < 1.0 {
            horiz = turn;
        } else if (wdeg - 90.0).abs() < 1.0 {
            vert = turn;
        }
    }
    (horiz, vert)
}

fn text_ink_bounds(text: &PlacedText, silk: &SilkscreenRules) -> Option<Bounds> {
    let strokes = text_strokes(text, silk);
    strokes_ink_bounds(&strokes.strokes, strokes.width)
}

fn strokes_ink_bounds(strokes: &[Vec<Point>], width: f64) -> Option<Bounds> {
    let mut bb: Option<Bounds> = None;
    for s in strokes {
        if let Some(sb) = Bounds::of(s.iter().copied()) {
            bb = Some(match bb {
                Some(prev) => prev.union(sb),
                None => sb,
            });
        }
    }
    bb.map(|b| b.inflated(width * 0.5))
}

fn count_stroke_pad_hits(
    strokes: &[Vec<Point>],
    width: f64,
    ink_bb: &Bounds,
    openings: &[MaskOpening],
    safety_mm: f64,
) -> usize {
    let reach = width * 0.5 + safety_mm;
    let expanded = ink_bb.inflated(safety_mm);
    let mut hits = 0usize;
    for op in openings {
        if !op.bounds.intersects(&expanded) {
            continue;
        }
        let mut hit = false;
        for pts in strokes {
            if pts.is_empty() {
                continue;
            }
            let path: Vec<Point> = if pts.len() == 1 {
                vec![pts[0], pts[0]]
            } else {
                pts.clone()
            };
            if pts.iter().any(|&p| polygon_contains(&op.ring, p))
                || polyline_polygon_distance(&path, &op.ring) < reach
            {
                hit = true;
                break;
            }
        }
        if hit {
            hits += 1;
        }
    }
    hits
}

fn count_stroke_circle_hits(
    strokes: &[Vec<Point>],
    width: f64,
    ink_bb: &Bounds,
    circles: &[CircleObstacle],
) -> usize {
    let half_w = width * 0.5;
    let mut hits = 0usize;
    for c in circles {
        let cb = Bounds::point(c.center).inflated(c.radius);
        if !cb.intersects(ink_bb) {
            continue;
        }
        let thresh = c.radius + half_w;
        let mut hit = false;
        for pts in strokes {
            if pts.len() == 1 {
                if distance(pts[0], c.center) < thresh {
                    hit = true;
                    break;
                }
            } else {
                for seg in pts.windows(2) {
                    if segment_distance(c.center, seg[0], seg[1]) < thresh {
                        hit = true;
                        break;
                    }
                }
                if hit {
                    break;
                }
            }
        }
        if hit {
            hits += 1;
        }
    }
    hits
}

fn strokes_off_board(
    strokes: &[Vec<Point>],
    width: f64,
    side: Layer,
    edges: &BoardEdges,
    limit: f64,
) -> bool {
    let Ok(width_nm) = Nm::from_mm_f64_rounded(width) else {
        return true;
    };
    for pts in strokes {
        let single = pts.first().map(|p| [*p, *p]);
        let pairs = pts
            .windows(2)
            .map(|w| [w[0], w[1]])
            .chain(single.filter(|_| pts.len() == 1));
        for [start, end] in pairs {
            let (Ok(start), Ok(end)) = (
                PointNm::from_mm_f64_rounded(start),
                PointNm::from_mm_f64_rounded(end),
            ) else {
                return true;
            };
            let ink = CopperRing::of_track(&Track {
                id: Id::default(),
                net: Id::default(),
                start,
                end,
                width_nm,
                layer: CopperLayer::from(side),
                arc: None,
                teardrop: None,
                locked: false,
            });
            if edges.verdict(&ink, limit) != EdgeVerdict::Clear {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use crate::ids::{DefinitionId, PackageTerminalId, PadId, TerminalId};
    use crate::library::graphics::{
        Fill, FootprintGraphic, HAlign, Justify, ShapeNm, Side, Text, TextContent, VAlign,
    };
    use crate::library::{PackageTerminal, Terminal, TerminalClass, TerminalMap};
    use crate::model::Placement;
    use crate::units::Angle;

    #[test]
    fn shared_label_solve_eliminates_all_silk_over_pad_and_refdes_overlaps()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut proj = engine.project().clone();
        let base_inst = proj.instances.first().cloned().ok_or("demo instance")?;
        let base_phys = base_inst.physical.ok_or("demo physical")?;
        let tpl_comp = proj
            .library
            .components
            .iter()
            .find(|c| c.id == base_inst.component.id)
            .cloned()
            .ok_or("demo comp")?;
        let tpl_bind = proj
            .library
            .bindings
            .iter()
            .find(|b| b.id == base_phys.binding)
            .cloned()
            .ok_or("demo bind")?;
        let tpl_fp = proj
            .library
            .footprints
            .iter()
            .find(|f| f.id == base_phys.footprint)
            .cloned()
            .ok_or("demo fp")?;
        let tpl_pkg = proj
            .library
            .packages
            .iter()
            .find(|p| p.id == tpl_bind.definition.package.id)
            .cloned()
            .ok_or("demo pkg")?;
        let tpl_pad = tpl_fp.definition.pads.first().cloned().ok_or("demo pad")?;

        proj.instances.clear();
        proj.placements.clear();
        proj.nets.clear();
        proj.tracks.clear();
        proj.vias.clear();

        let comp_id = DefinitionId(7101);
        let pkg_id = DefinitionId(7102);
        let fp_id = DefinitionId(7103);
        let bind_id = DefinitionId(7104);

        let bind_rev = tpl_bind.revision;
        let fp_rev = tpl_fp.revision;

        let mut comp = tpl_comp;
        comp.id = comp_id;
        comp.meta.name = "DenseChip".into();
        comp.definition.implementations = vec![crate::ids::BindingRef {
            id: bind_id,
            revision: bind_rev,
        }];
        comp.definition.terminals = vec![
            Terminal {
                id: TerminalId(1),
                name: "1".into(),
                class: TerminalClass::Electrical(Default::default()),
                note: None,
            },
            Terminal {
                id: TerminalId(2),
                name: "2".into(),
                class: TerminalClass::Electrical(Default::default()),
                note: None,
            },
        ];
        proj.library.components.push(comp);

        let mut pkg = tpl_pkg;
        pkg.id = pkg_id;
        pkg.meta.name = "DenseChip_pkg".into();
        pkg.definition.terminals = vec![
            PackageTerminal {
                id: PackageTerminalId(1),
                designation: "1".into(),
            },
            PackageTerminal {
                id: PackageTerminalId(2),
                designation: "2".into(),
            },
        ];
        proj.library.packages.push(pkg);

        let cy = ShapeNm::Rect {
            a: PointNm::from_mm_f64_rounded([-1.2, -0.7])?,
            b: PointNm::from_mm_f64_rounded([1.2, 0.7])?,
            radius_nm: Nm::ZERO,
        };
        let mut fp = tpl_fp;
        fp.id = fp_id;
        fp.meta.name = "DenseChip_fp".into();
        fp.definition.package.id = pkg_id;
        fp.definition.pads = [(-0.75, 0.0, 1u32), (0.75, 0.0, 2u32)]
            .into_iter()
            .map(|(x, y, idx)| {
                let mut p = tpl_pad.clone();
                p.id = PadId(idx);
                p.number = format!("{idx}");
                p.terminal = Some(PackageTerminalId(idx));
                p.position = PointNm::from_mm_f64_rounded([x, y]).unwrap_or_default();
                p
            })
            .collect();
        fp.definition.graphics = vec![
            FootprintGraphic {
                id: GraphicId(1),
                layer: DrawingLayer::Courtyard,
                side: Side::Component,
                item: Item::Shape {
                    shape: cy,
                    width_nm: Nm::from_mm_f64_rounded(0.05)?,
                    fill: Fill::None,
                },
            },
            // Default designator sits at [0, 0] right across both pads!
            FootprintGraphic {
                id: GraphicId(2),
                layer: DrawingLayer::Silkscreen,
                side: Side::Component,
                item: Item::Text(Text {
                    content: TextContent::Designator,
                    at: PointNm::default(),
                    height_nm: Nm::from_mm_f64_rounded(0.8)?,
                    rotation: Rotation::R0,
                    justify: Justify {
                        h: HAlign::Center,
                        v: VAlign::Middle,
                    },
                    line_spacing: 1.2,
                    visible: true,
                }),
            },
        ];
        proj.library.footprints.push(fp);

        let mut bind = tpl_bind;
        bind.id = bind_id;
        bind.meta.name = "DenseChip_bind".into();
        bind.definition.component = comp_id;
        bind.definition.package.id = pkg_id;
        bind.definition.footprints = vec![crate::ids::FootprintRef {
            id: fp_id,
            revision: fp_rev,
        }];
        bind.definition.mappings = vec![
            TerminalMap {
                package_terminal: PackageTerminalId(1),
                terminal: TerminalId(1),
                pin_delay: None,
            },
            TerminalMap {
                package_terminal: PackageTerminalId(2),
                terminal: TerminalId(2),
                pin_delay: None,
            },
        ];
        proj.library.bindings.push(bind);

        let mut idx = 0u64;
        for row in 0..2 {
            for col in 0..4 {
                idx += 1;
                let inst_id = 6000 + idx;
                let mut inst = base_inst.clone();
                inst.id = inst_id;
                inst.designator = format!("R{idx}");
                inst.component.id = comp_id;
                inst.physical = Some(crate::model::PhysicalChoice {
                    binding: bind_id,
                    footprint: fp_id,
                });
                proj.instances.push(inst);
                proj.placements.push(Placement {
                    instance: inst_id,
                    position: PointNm::from_mm_f64_rounded([
                        12.0 + (col as f64) * 3.4,
                        12.0 + (row as f64) * 2.4,
                    ])?,
                    rotation_mdeg: Angle::ZERO,
                    layer: Layer::Top,
                    locked: true,
                    fill_override: Default::default(),
                    pad_fill_overrides: Default::default(),
                });
            }
        }

        let original = proj.clone();
        let report = solve_silkscreen_refdes(&mut proj, &SilkscreenSolveConfig::default())?;

        assert_eq!(report.total_designators, 8);
        assert!(
            report.silk_over_pad_before >= 8,
            "expected all 8 initial designators over pads, got {}",
            report.silk_over_pad_before
        );
        assert_eq!(
            report.silk_over_pad_after, 0,
            "shared label_solve must eliminate ALL silk_over_pad findings!"
        );
        assert_eq!(
            report.label_overlaps_remaining, 0,
            "shared label_solve must eliminate ALL overlapping refdes!"
        );
        assert_eq!(
            report.off_board_after, 0,
            "all refdes must stay cleanly inside board bounds!"
        );
        crate::plan::route_loop::assert_locked_poses_unchanged(&original, &proj)?;
        Ok(())
    }
}
