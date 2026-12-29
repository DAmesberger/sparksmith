//! What a sheet draws besides symbols, resolved to plain shapes and text in
//! sheet millimetres (y up): label flags, power ports, sheet symbols with
//! their pins, notes, lines and rectangles, and the page frame with its
//! title block. The canvas and the PDF export both draw only from this, so
//! the screen and the print agree. Original geometry; the power port
//! shapes repeat the ground and supply drawings of
//! `library::symbol_style`.
use super::{PlacedUnit, junction_dots, labels, placed_unit, wiring};
use crate::geometry::{Bounds, Point, Shape, Transform2};
use crate::ids::Id;
use crate::ids::SheetId;
use crate::label_solve::{self, LabelItem, LabelSlot, SolveConfig};
use crate::library::Rotation;
use crate::library::graphics::{PIN_TEXT_HEIGHT_MM, SYMBOL_MODULE_MM, TEXT_LINE_SPACING};
use crate::library::{HAlign, Justify, TextMetric, VAlign};
use crate::model::{
    Bus, BusEntry, Label, LabelKind, PortShape, PowerStyle, Project, SheetItem, SheetSide,
    SheetSymbol,
};
pub use crate::schematic::PlacedText;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Label, power-port and sheet-pin text height, mm: the pin name and
/// number height, so a net name reads as one with the pins it labels and
/// its outline fits a pin pitch.
pub const LABEL_TEXT_MM: f64 = PIN_TEXT_HEIGHT_MM;
/// Half the height of a label's outline (a global label's flag, a local
/// label's tag), mm: 2 mm tall, so outlines on adjacent 2.5 mm pins keep a
/// gap, and the name's underscores clear the edge.
const FLAG_HALF_MM: f64 = 0.4 * SYMBOL_MODULE_MM;
/// A local label's tag: space either side of the name, and its corner
/// radius, mm.
const TAG_PAD_MM: f64 = 0.6;
const TAG_RADIUS_MM: f64 = 0.5;
/// The steps a label that places itself may stand off its pin, along a
/// leader, to clear what is drawn there: a symbol module each.
const LEADER_STEP_MM: f64 = SYMBOL_MODULE_MM;
const MAX_LEADER_STEPS: usize = 6;
/// How wide label text is measured, per cap height: net names are mostly
/// capitals and digits, which print at about 0.68 em in Helvetica against
/// its 0.718 em cap height, so the core metric's 0.6 is too narrow for
/// them. Flags are sized and labels kept apart by it.
pub const LABEL_METRIC: TextMetric = TextMetric { advance: 0.95 };
/// The gap a label that places itself keeps from other drawing, mm.
const LABEL_CLEARANCE_MM: f64 = 0.2;
/// Stroke widths, mm.
pub const LINE_MM: f64 = 0.2;
pub const WIRE_MM: f64 = 0.25;
/// Distinct thicker bus spine stroke width, mm.
pub const BUS_MM: f64 = 0.75;
/// 45-degree bus-entry stroke width, mm.
pub const BUS_ENTRY_MM: f64 = 0.35;
/// The gap between a bus entry's member name and its wire end, in text
/// heights.
const ENTRY_LABEL_GAP: f64 = 0.5;
pub const FRAME_MM: f64 = 0.35;
/// Page frame margins: the zone band lies between them, mm.
pub const FRAME_OUTER_MM: f64 = 5.0;
pub const FRAME_INNER_MM: f64 = 10.0;
/// Title block size, mm.
pub const TITLE_BLOCK_MM: Point = [110.0, 32.0];
/// Pitch of the frame's zone references, mm (nominal).
pub const ZONE_MM: f64 = 50.0;

/// One stroked (or filled) shape.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Stroke {
    pub shape: Shape,
    pub width: f64,
    pub filled: bool,
}

/// Shapes and text of one object.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Drawing {
    pub strokes: Vec<Stroke>,
    pub texts: Vec<PlacedText>,
}

impl Drawing {
    fn line(&mut self, a: Point, b: Point, width: f64) {
        self.strokes.push(Stroke {
            shape: Shape::Line { a, b },
            width,
            filled: false,
        });
    }
    fn polygon(&mut self, points: Vec<Point>, filled: bool) {
        self.strokes.push(Stroke {
            shape: Shape::polygon(points),
            width: LINE_MM,
            filled,
        });
    }
    fn rect(&mut self, a: Point, b: Point, width: f64) {
        self.strokes.push(Stroke {
            shape: Shape::rect(a, b),
            width,
            filled: false,
        });
    }
    fn text(&mut self, text: impl Into<String>, at: Point, height: f64, justify: Justify) {
        self.texts.push(PlacedText {
            graphic: None,
            text: text.into(),
            at,
            height,
            rotation_deg: 0.0,
            justify,
            mirrored: false,
            line_spacing: TEXT_LINE_SPACING,
        });
    }
    fn extend(&mut self, other: Drawing) {
        self.strokes.extend(other.strokes);
        self.texts.extend(other.texts);
    }
    /// Everything drawn, under the core text metric; `None` when empty.
    pub fn bounds(&self, m: TextMetric) -> Option<Bounds> {
        self.strokes
            .iter()
            .map(|s| s.shape.bounds(s.width))
            .chain(self.texts.iter().map(|t| t.bounds(m)))
            .reduce(Bounds::union)
    }
    /// Whether `p` lies within `tol` of anything drawn.
    pub fn hit(&self, p: Point, tol: f64, m: TextMetric) -> bool {
        self.texts
            .iter()
            .any(|t| t.bounds(m).inflated(tol).contains(p))
            || self.on_strokes(p, tol)
    }

    /// Whether `p` lies on a stroke of the drawing, not counting its text.
    pub fn on_strokes(&self, p: Point, tol: f64) -> bool {
        self.strokes.iter().any(|s| {
            s.shape.coarse_bounds(s.width).inflated(tol).contains(p)
                && s.shape.distance(p, s.filled) <= tol + s.width / 2.0
        })
    }
}

fn justify(h: HAlign, v: VAlign) -> Justify {
    Justify { h, v }
}

/// Text anchored at the end of direction `d` stays horizontal and reads
/// away from the point it labels.
fn away(d: Point) -> Justify {
    if d[0].abs() >= d[1].abs() {
        justify(
            if d[0] >= 0.0 {
                HAlign::Left
            } else {
                HAlign::Right
            },
            VAlign::Middle,
        )
    } else {
        justify(
            HAlign::Center,
            if d[1] >= 0.0 {
                VAlign::Bottom
            } else {
                VAlign::Top
            },
        )
    }
}

fn text_width(text: &str, height: f64) -> f64 {
    LABEL_METRIC.advance * height * crate::library::rich_text::visual_columns(text)
}

/// A flag outline along +x from the origin, `length` long and `2 * half`
/// high: the point faces the origin for an input, away for an output,
/// both ways for bidirectional, none for passive.
fn flag(shape: PortShape, length: f64, half: f64) -> Vec<Point> {
    match shape {
        PortShape::Passive => vec![[0.0, half], [length, half], [length, -half], [0.0, -half]],
        PortShape::Input => vec![
            [0.0, 0.0],
            [half, half],
            [length, half],
            [length, -half],
            [half, -half],
        ],
        PortShape::Output => vec![
            [0.0, half],
            [length - half, half],
            [length, 0.0],
            [length - half, -half],
            [0.0, -half],
        ],
        PortShape::Bidirectional => vec![
            [0.0, 0.0],
            [half, half],
            [length - half, half],
            [length, 0.0],
            [length - half, -half],
            [half, -half],
        ],
    }
}

/// What a label or power port draws where a person put it: at its stored
/// position and rotation. A label that places itself is drawn by
/// [`sheet_labels`].
pub fn label(label: &Label) -> Drawing {
    label_at(
        label,
        label.position.to_mm_f64(),
        label.rotation,
        0.0,
        false,
    )
}

/// What a label draws with its connection point at `at`, turned by
/// `rotation`, standing `leader` mm off that point along its facing on a
/// wire-width leader. With `upright_name`, a power port's name reads
/// along its stem rather than across, so ports pointing up or down from a
/// dense row of pins fit the pitch.
fn label_at(
    label: &Label,
    at: Point,
    rotation: Rotation,
    leader: f64,
    upright_name: bool,
) -> Drawing {
    let turn = Transform2 {
        translate: [0.0, 0.0],
        rotation_deg: rotation.degrees(),
        mirror: false,
    };
    // The way the drawing faces: along +x for flags and text, up for a
    // supply port, down for a ground.
    let facing = match label.kind {
        LabelKind::Power {
            style: PowerStyle::Ground,
        } => [0.0, -1.0],
        LabelKind::Power { .. } => [0.0, 1.0],
        _ => [1.0, 0.0],
    };
    let out = turn.apply(facing);
    let mut d = Drawing::default();
    let origin = if leader > 0.0 {
        let end = [at[0] + out[0] * leader, at[1] + out[1] * leader];
        d.line(at, end, WIRE_MM);
        end
    } else {
        at
    };
    let t = Transform2 {
        translate: origin,
        ..turn
    };
    let dir = {
        let o = t.apply([0.0, 0.0]);
        let x = t.apply([1.0, 0.0]);
        [x[0] - o[0], x[1] - o[1]]
    };
    let h = LABEL_TEXT_MM;
    match label.kind {
        LabelKind::Local => {
            // A tag with rounded corners, square to the wire, set apart
            // from a global label's pointed flag; the name runs along it.
            let half = FLAG_HALF_MM;
            let length = text_width(&label.name, h) + 2.0 * TAG_PAD_MM;
            let corners = [[0.0, half], [length, half], [length, -half], [0.0, -half]];
            d.strokes.push(Stroke {
                shape: Shape::Polygon {
                    points: corners.into_iter().map(|p| t.apply(p)).collect(),
                    radii: vec![TAG_RADIUS_MM; 4],
                },
                width: LINE_MM,
                filled: false,
            });
            let mut text = along(label.name.clone(), t.apply([length / 2.0, 0.0]), dir);
            text.justify.h = HAlign::Center;
            d.texts.push(text);
        }
        LabelKind::Global { shape } => {
            let half = FLAG_HALF_MM;
            let length = text_width(&label.name, h) + 2.0 * half + 1.0;
            let outline = flag(shape, length, half)
                .into_iter()
                .map(|p| t.apply(p))
                .collect();
            d.polygon(outline, false);
            // The name runs along the flag: across, or up a standing flag.
            let mut text = along(label.name.clone(), t.apply([length / 2.0, 0.0]), dir);
            text.justify.h = HAlign::Center;
            d.texts.push(text);
        }
        LabelKind::Hierarchical { shape } => {
            let half = h * 0.6;
            let length = 2.0 * half;
            let outline = flag(shape, length, half)
                .into_iter()
                .map(|p| t.apply(p))
                .collect();
            d.polygon(outline, false);
            d.texts
                .push(along(label.name.clone(), t.apply([length + 0.6, 0.0]), dir));
        }
        LabelKind::Power { style } => {
            let up = {
                let o = t.apply([0.0, 0.0]);
                let y = t.apply([0.0, 1.0]);
                [y[0] - o[0], y[1] - o[1]]
            };
            let p = |x: f64, y: f64| t.apply([x, y]);
            let (name_at, facing) = match style {
                PowerStyle::Ground => {
                    d.line(p(0.0, 0.0), p(0.0, -2.5), LINE_MM);
                    d.line(p(-1.5, -2.5), p(1.5, -2.5), LINE_MM);
                    d.line(p(-1.0, -3.1), p(1.0, -3.1), LINE_MM);
                    d.line(p(-0.5, -3.7), p(0.5, -3.7), LINE_MM);
                    (p(0.0, -4.3), [-up[0], -up[1]])
                }
                PowerStyle::Bar => {
                    d.line(p(0.0, 0.0), p(0.0, 2.5), LINE_MM);
                    d.line(p(-1.5, 2.5), p(1.5, 2.5), LINE_MM);
                    (p(0.0, 3.1), up)
                }
                PowerStyle::Arrow => {
                    d.line(p(0.0, 0.0), p(0.0, 1.5), LINE_MM);
                    d.polygon(vec![p(-1.0, 1.5), p(1.0, 1.5), p(0.0, 3.0)], true);
                    (p(0.0, 3.6), up)
                }
            };
            if upright_name {
                d.texts.push(along(label.name.clone(), name_at, facing));
            } else {
                d.text(label.name.clone(), name_at, h, away(facing));
            }
        }
    }
    d
}

/// Label text starting at `at` and reading along the axis `dir`: across
/// for a horizontal axis, bottom to top for a vertical one (the upright
/// rule turns text facing left or down).
fn along(text: String, at: Point, dir: Point) -> PlacedText {
    let rotation_deg = if dir[0].abs() >= dir[1].abs() {
        if dir[0] >= 0.0 { 0.0 } else { 180.0 }
    } else if dir[1] >= 0.0 {
        90.0
    } else {
        270.0
    };
    PlacedText {
        graphic: None,
        text,
        at,
        height: LABEL_TEXT_MM,
        rotation_deg,
        justify: justify(HAlign::Left, VAlign::Middle),
        mirrored: false,
        line_spacing: TEXT_LINE_SPACING,
    }
}

/// The usable inner page rectangle and title-block exclusion box of `sheet`,
/// in sheet millimetres (y up). Single source of truth shared by scene label
/// placement, auto-layout packing, channel routing, and print verification.
pub fn page_safe_rect(project: &Project, sheet: SheetId) -> Option<(Bounds, Bounds)> {
    let page = project.sheet(sheet)?;
    let [left, top] = page.top_left();
    let [w, h] = page.size_mm();
    let i = FRAME_INNER_MM;
    let inner = Bounds {
        min: [left + i, top - h + i],
        max: [left + w - i, top - i],
    };
    let [bw, bh] = TITLE_BLOCK_MM;
    let title_block = Bounds {
        min: [left + w - i - bw, top - h + i],
        max: [left + w - i, top - h + i + bh],
    };
    Some((inner, title_block))
}

/// Boxes of everything a drawing inks, one per stroke and text.
fn ink_boxes(d: &Drawing, m: TextMetric) -> Vec<Bounds> {
    d.strokes
        .iter()
        .map(|s| s.shape.bounds(s.width))
        .chain(d.texts.iter().map(|t| t.bounds(m)))
        .collect()
}

/// Tight bounding box of a label's symbol/flag/text (excluding thin leader
/// wires added before the label origin), used for conflict-graph solving.
fn label_core_bounds(d: &Drawing, leader_stroke_count: usize, m: TextMetric) -> Bounds {
    d.strokes
        .iter()
        .skip(leader_stroke_count)
        .map(|s| s.shape.bounds(s.width))
        .chain(d.texts.iter().map(|t| t.bounds(m)))
        .reduce(Bounds::union)
        .or_else(|| d.bounds(m))
        .unwrap_or_else(|| Bounds::point([0.0, 0.0]))
}

/// Candidate drawing for one self-placing label.
struct LabelCandidate {
    drawing: Drawing,
    rotation: Rotation,
    core_bounds: Bounds,
    ink: Vec<Bounds>,
    pref_cost: i64,
}

/// Build all legal candidate placements for a self-placing label attached to
/// pin `end` with outward axis `d`.
///
/// Enforces the strict power-port polarity invariant: every `LabelKind::Power`
/// port ALWAYS uses `Rotation::R0` (positive rails UP, grounds DOWN) — never
/// `R180` upside-down or sideways `R90`/`R270`. Horizontal or opposite-facing
/// power pins take crisp orthogonal `2.54 mm` stubs before turning UP/DOWN.
#[allow(clippy::too_many_arguments)]
fn build_label_candidates(
    l: &Label,
    end: Point,
    d: Point,
    start_offset: f64,
    crowded: bool,
    prefer_tuck_supply: bool,
    tuck_min_h: f64,
    prefer_tall_gnd_split: bool,
    m: TextMetric,
) -> Vec<LabelCandidate> {
    let mut cands = Vec::new();
    let step_mm = SYMBOL_MODULE_MM;

    match l.kind {
        LabelKind::Power { style } => {
            let up = if matches!(style, PowerStyle::Ground) {
                -1.0
            } else {
                1.0
            };
            let names: &[bool] = if crowded {
                &[true, false]
            } else {
                &[false, true]
            };

            let push_power = |cands: &mut Vec<LabelCandidate>,
                              drawing: Drawing,
                              leader_strokes: usize,
                              cost: i64| {
                let core_bounds = label_core_bounds(&drawing, leader_strokes, m);
                let ink = ink_boxes(&drawing, m);
                cands.push(LabelCandidate {
                    drawing,
                    rotation: Rotation::R0,
                    core_bounds,
                    ink,
                    pref_cost: cost,
                });
            };

            if d[1] * up > 0.5 {
                // Aligned vertical pin (supply pointing UP, or ground pointing DOWN):
                // straight stem along `d` with R0, then step-aside L-stubs if blocked.
                for step in 0..=MAX_LEADER_STEPS {
                    let leader = start_offset + step as f64 * step_mm;
                    for (ni, &upright) in names.iter().enumerate() {
                        let d_draw = label_at(l, end, Rotation::R0, leader, upright);
                        let leader_strokes = usize::from(leader > 0.0);
                        let cost = (step as i64) * 20 + (ni as i64) * 5;
                        push_power(&mut cands, d_draw, leader_strokes, cost);
                    }
                }
                for step in 1..=MAX_LEADER_STEPS {
                    for side in [1.0_f64, -1.0] {
                        for (ti, turn) in [0.5_f64, 0.2, 0.8].into_iter().enumerate() {
                            let out = start_offset + turn * step_mm;
                            let bend = [end[0], end[1] + d[1] * out];
                            let corner = [bend[0] + side * step as f64 * step_mm, bend[1]];
                            for (ni, &upright) in names.iter().enumerate() {
                                let mut dr = Drawing::default();
                                dr.line(end, bend, WIRE_MM);
                                dr.line(bend, corner, WIRE_MM);
                                dr.extend(label_at(l, corner, Rotation::R0, 0.0, upright));
                                let cost =
                                    200 + (step as i64) * 25 + (ti as i64) * 3 + (ni as i64) * 5;
                                push_power(&mut cands, dr, 2, cost);
                            }
                        }
                    }
                }
            } else if d[0].abs() > 0.5 {
                // Horizontal pin (LEFT or RIGHT):
                // - Ground ports NEVER hook upward over their own ground bars:
                //   they extend cleanly outward along `d` (staggering outward
                //   in clean steps when adjacent pins sit nearby) and drop
                //   strictly downward with upright `R0`.
                // - Supply ports (`Bar`/`Arrow`) extend cleanly outward along
                //   `d` and rise upward with upright `R0`; only when strictly
                //   blocked above by an adjacent GND horizontal stub do they
                //   fall back to a compact downward tuck-under so GND never
                //   hooks upward and stubs never intersect or overlap.
                let is_ground = matches!(style, PowerStyle::Ground);
                let straight_bias: i64 =
                    if (!is_ground && prefer_tuck_supply) || (is_ground && prefer_tall_gnd_split) {
                        120
                    } else {
                        0
                    };

                // 1. Direct upright R0 at pin end when clear.
                if start_offset <= 0.0 {
                    let dr = label_at(l, end, Rotation::R0, 0.0, false);
                    push_power(&mut cands, dr, 0, straight_bias);
                }
                // 2. Crisp orthogonal horizontal stub along `d` (staggered
                //    outward at clean 1.4-module pitches so adjacent power/GND
                //    pins and vertical stacks form neat non-overlapping staircases),
                //    then turn UP (supply) or DOWN (ground) with R0!
                //    Total candidates stay <= 48 so 2-opt in `label_solve`
                //    evaluates every slot including fallbacks.
                let h_stubs: &[f64] = if is_ground {
                    &[
                        1.0, 2.0, 0.5, 1.4, 2.8, 4.2, 5.6, 7.0, 8.4, 9.8, 11.2, 12.6, 14.0, 15.4,
                        16.8, 18.2, 19.6, 21.0, 22.4, 23.8, 25.2,
                    ]
                } else {
                    &[
                        1.0, 2.0, 0.5, 1.4, 2.8, 4.2, 5.6, 7.0, 8.4, 9.8, 11.2, 12.6, 14.0, 15.4,
                        16.8, 18.2,
                    ]
                };
                for (hi, &h_mult) in h_stubs.iter().enumerate() {
                    let h_len = start_offset + h_mult * step_mm;
                    let bend = [end[0] + d[0] * h_len, end[1]];
                    let mut dr = Drawing::default();
                    dr.line(end, bend, WIRE_MM);
                    dr.extend(label_at(l, bend, Rotation::R0, 0.0, false));
                    let cost = straight_bias + 15 + (hi as i64) * 5;
                    push_power(&mut cands, dr, 1, cost);
                }
                // 3. Compact horizontal stub + vertical leader extension in the
                //    port's natural `up` direction (`v_step = 1..=2`: strictly
                //    downward for Ground, strictly upward for Supply).
                for v_step in 1..=2usize {
                    let v_leader = v_step as f64 * step_mm;
                    for (hi, &h_mult) in [0.5_f64, 1.0, 2.0].iter().enumerate() {
                        let h_len = start_offset + h_mult * step_mm;
                        let bend = [end[0] + d[0] * h_len, end[1]];
                        let mut dr = Drawing::default();
                        dr.line(end, bend, WIRE_MM);
                        dr.extend(label_at(l, bend, Rotation::R0, v_leader, false));
                        let cost = straight_bias + 135 + (v_step as i64) * 14 + (hi as i64) * 6;
                        push_power(&mut cands, dr, 2, cost);
                    }
                }
                // 4. Fallback jog:
                //    - For Supply (`Bar`/`Arrow`): compact downward tuck-under
                //      so an adjacent Ground pin above it can extend cleanly
                //      outward and drop strictly downward without hooking upward
                //      (and without 3-label deadlocks when stacked below 2 GNDs).
                //    - For Ground (`Ground`): emergency upward escape (500+ cost,
                //      or prioritized only in the upper half of a >= 12-pin
                //      contiguous GND thermal-pad stack so 27-pin MCU stacks fit).
                if !is_ground {
                    let tuck_base: i64 = if prefer_tuck_supply { 12 } else { 190 };
                    let tuck_hs: &[f64] = &[0.4, 0.8, 1.0, 1.6, 2.1, 2.8, 4.2, 5.6];
                    let base_h = start_offset.max(tuck_min_h);
                    for (hi, &h_mult) in tuck_hs.iter().enumerate() {
                        let h_len = base_h + h_mult * step_mm;
                        let bend = [end[0] + d[0] * h_len, end[1]];
                        for (vi, &(v_jog, tip_mm, upright)) in [
                            (0.78_f64, 1.95_f64, false),
                            (1.0, 1.95, false),
                            (1.4, 1.95, false),
                        ]
                        .iter()
                        .enumerate()
                        {
                            let corner = [bend[0], bend[1] - up * v_jog * step_mm];
                            let tip = [corner[0] + d[0] * tip_mm, corner[1]];
                            let mut dr = Drawing::default();
                            dr.line(end, bend, WIRE_MM);
                            dr.line(bend, corner, WIRE_MM);
                            dr.line(corner, tip, WIRE_MM);
                            dr.extend(label_at(l, tip, Rotation::R0, 0.0, upright));
                            let cost = tuck_base + (hi as i64) * 6 + (vi as i64) * 4;
                            push_power(&mut cands, dr, 3, cost);
                        }
                    }
                } else {
                    let esc_base: i64 = if prefer_tall_gnd_split { 10 } else { 500 };
                    // 1.6-module pitch (`4.0 mm > 3.675 mm` bar + wire + clearance)
                    // with `tip_mm = 1.95` keeps every escape leg strictly disjoint.
                    let esc_hs: &[f64] = &[
                        0.5, 2.1, 3.7, 5.3, 6.9, 8.5, 10.1, 11.7, 13.3, 14.9, 16.5, 18.1, 19.7,
                        21.3, 22.9, 24.5, 26.1, 27.7,
                    ];
                    for (hi, &h_mult) in esc_hs.iter().enumerate() {
                        let h_len = start_offset + h_mult * step_mm;
                        let bend = [end[0] + d[0] * h_len, end[1]];
                        let corner = [bend[0], bend[1] - up * 4.0 * step_mm];
                        let tip = [corner[0] + d[0] * 1.95, corner[1]];
                        let mut dr = Drawing::default();
                        dr.line(end, bend, WIRE_MM);
                        dr.line(bend, corner, WIRE_MM);
                        dr.line(corner, tip, WIRE_MM);
                        dr.extend(label_at(l, tip, Rotation::R0, 0.0, true));
                        let cost = esc_base + (hi as i64) * 5;
                        push_power(&mut cands, dr, 3, cost);
                    }
                }
            } else {
                // Opposite-facing vertical pin (e.g. Ground on TOP pin or Supply on
                // BOTTOM pin): NEVER rotate to R180! Take a crisp vertical stem away
                // from the symbol body, jog sideways by >= 2.54 mm, and place an
                // upright R0 power port strictly beyond the pin end.
                let min_clear_mm = if matches!(style, PowerStyle::Ground) {
                    6.35
                } else {
                    5.80
                };
                for v_step in 0..=5usize {
                    let out = start_offset + min_clear_mm + v_step as f64 * step_mm;
                    let bend = [end[0], end[1] + d[1] * out];
                    for h_step in 1..=6usize {
                        for side in [1.0_f64, -1.0] {
                            let corner = [bend[0] + side * h_step as f64 * step_mm, bend[1]];
                            for (ni, &upright) in names.iter().enumerate() {
                                let mut dr = Drawing::default();
                                dr.line(end, bend, WIRE_MM);
                                dr.line(bend, corner, WIRE_MM);
                                dr.extend(label_at(l, corner, Rotation::R0, 0.0, upright));
                                let cost = 30
                                    + (v_step as i64) * 16
                                    + (h_step as i64) * 14
                                    + (ni as i64) * 40;
                                push_power(&mut cands, dr, 2, cost);
                            }
                        }
                    }
                }
            }
        }
        _ => {
            // Non-power label (Local, Global, Hierarchical): align outward along `d`,
            // stepping out along a straight leader or stepping aside on a bent leader.
            let rotation = labels::auto_rotation(l.kind, d);
            for step in 0..=MAX_LEADER_STEPS {
                let leader = start_offset + step as f64 * LEADER_STEP_MM;
                let dr = label_at(l, end, rotation, leader, false);
                let leader_strokes = usize::from(leader > 0.0);
                let core_bounds = label_core_bounds(&dr, leader_strokes, m);
                let ink = ink_boxes(&dr, m);
                cands.push(LabelCandidate {
                    drawing: dr,
                    rotation,
                    core_bounds,
                    ink,
                    pref_cost: (step as i64) * 20,
                });
            }
            let across = [-d[1], d[0]];
            for step in 1..=MAX_LEADER_STEPS {
                for side in [1.0_f64, -1.0] {
                    for (ti, turn) in [0.5_f64, 0.2, 0.8].into_iter().enumerate() {
                        let out = start_offset + turn * LEADER_STEP_MM;
                        let bend = [end[0] + d[0] * out, end[1] + d[1] * out];
                        let by = side * step as f64 * LEADER_STEP_MM;
                        let corner = [bend[0] + across[0] * by, bend[1] + across[1] * by];
                        let mut dr = Drawing::default();
                        dr.line(end, bend, WIRE_MM);
                        dr.line(bend, corner, WIRE_MM);
                        dr.extend(label_at(l, corner, rotation, 0.0, false));
                        let core_bounds = label_core_bounds(&dr, 2, m);
                        let ink = ink_boxes(&dr, m);
                        let cost = 200 + (step as i64) * 25 + (ti as i64) * 3;
                        cands.push(LabelCandidate {
                            drawing: dr,
                            rotation,
                            core_bounds,
                            ink,
                            pref_cost: cost,
                        });
                    }
                }
            }
        }
    }

    cands
}

/// Whether two boxes overlap by more than touching.
fn overlap(a: &Bounds, b: &Bounds) -> bool {
    a.min[0] < b.max[0] && b.min[0] < a.max[0] && a.min[1] < b.max[1] && b.min[1] < a.max[1]
}

/// What the symbols of a sheet ink, as boxes a label must stay clear of:
/// body shapes, texts and fields, pin names and numbers, and pin stubs
/// with the end each stub's pin connects at.
fn unit_obstacles(units: &[PlacedUnit], m: TextMetric) -> (Vec<Bounds>, Vec<(Point, Bounds)>) {
    let mut boxes = Vec::new();
    let mut stubs = Vec::new();
    for unit in units {
        boxes.extend(unit.shapes.iter().map(|s| s.shape.bounds(s.width)));
        boxes.extend(unit.texts.iter().chain(&unit.fields).map(|t| t.bounds(m)));
        for pin in &unit.pins {
            boxes.extend(pin.name.iter().chain(&pin.number).map(|t| t.bounds(m)));
            boxes.extend(pin.decorations.iter().map(|d| d.bounds(LINE_MM)));
            stubs.push((
                pin.end,
                Bounds::point(pin.end)
                    .including(pin.body_end)
                    .inflated(LINE_MM / 2.0),
            ));
        }
    }
    (boxes, stubs)
}

/// Every label and power port of a sheet with what it draws, in the
/// project's order: the one placement the canvas, the PDF and previews
/// share.
///
/// A label a person placed (or one not attached to a pin) is drawn where
/// it was put. A label that places itself ([`labels::attached_pin`]) sits
/// on its pin's end facing away from the symbol, and stands off along a
/// leader, a module at a time, until it clears every symbol's body, text
/// and pins and every label drawn before it. Labels are placed down each
/// row of pins in turn, so a dense row alternates between two depths.
pub fn sheet_labels(project: &Project, sheet: SheetId) -> Vec<(Id, Drawing)> {
    let units: Vec<PlacedUnit> = project
        .occurrences
        .iter()
        .filter(|o| o.sheet == sheet)
        .filter_map(|o| placed_unit(project, o.id).ok())
        .collect();
    labels_on(project, sheet, &units)
}

pub fn labels_on(project: &Project, sheet: SheetId, units: &[PlacedUnit]) -> Vec<(Id, Drawing)> {
    placed_labels(project, sheet, units).0
}

/// [`sheet_labels`] with the rotation each self-placing label settled on.
///
/// Uses the shared deterministic [`crate::label_solve`] 2-SAT / conflict-graph
/// solver to eliminate label↔label, label↔symbol, label↔wire, and
/// label↔title-block overlaps while keeping every power port strictly upright
/// (`Rotation::R0`).
fn placed_labels(
    project: &Project,
    sheet: SheetId,
    units: &[PlacedUnit],
) -> (Vec<(Id, Drawing)>, BTreeMap<Id, Rotation>) {
    let mut turns = BTreeMap::new();
    let m = LABEL_METRIC;
    let (mut taken, stubs) = unit_obstacles(units, m);
    // Keep labels clear of no-connect crosses drawn at unconnected pins.
    for o in project.occurrences.iter().filter(|o| o.sheet == sheet) {
        let Some(instance) = project.drawing_instance(o.instance) else {
            continue;
        };
        if let Some(unit) = units.iter().find(|u| u.occurrence == Some(o.id)) {
            for pin in &unit.pins {
                if instance.no_connect.contains(&pin.terminal) {
                    taken.push(Bounds::point(pin.end).inflated(super::NO_CONNECT_MM + 0.5));
                }
            }
        }
    }
    // Add sheet symbols and title block as static obstacles for self-placing labels.
    for sym in project.sheet_symbols.iter().filter(|s| s.sheet == sheet) {
        let [x, y] = sym.position_mm();
        let [w, h] = sym.size_mm();
        taken.push(Bounds {
            min: [x, y - h],
            max: [x + w, y],
        });
    }
    let page_rects = page_safe_rect(project, sheet);
    if let Some((_, title_block)) = page_rects {
        taken.push(title_block);
    }

    // Track routed signal wires on this sheet as a soft cost penalty (never a
    // hard `static_hits` obstacle that could force label<->label overlaps).
    struct WireObstacle {
        from: crate::model::WireEnd,
        to: crate::model::WireEnd,
        a: Point,
        b: Point,
        bounds: Bounds,
    }
    let mut wire_obstacles: Vec<WireObstacle> = Vec::new();
    for w in project.wires.iter().filter(|w| w.sheet == sheet) {
        let is_auto_attach = |end: crate::model::WireEnd| {
            end.label_id()
                .and_then(|id| project.label(id))
                .is_some_and(|l| !l.manual)
        };
        if is_auto_attach(w.from)
            || is_auto_attach(w.to)
            || matches!(w.from, crate::model::WireEnd::Free(_))
            || matches!(w.to, crate::model::WireEnd::Free(_))
        {
            continue;
        }
        if let Some(path) = wiring::wire_path(project, w) {
            for seg in path.windows(2) {
                let dx = seg[1][0] - seg[0][0];
                let dy = seg[1][1] - seg[0][1];
                if dx * dx + dy * dy <= 1e-12 {
                    continue;
                }
                wire_obstacles.push(WireObstacle {
                    from: w.from,
                    to: w.to,
                    a: seg[0],
                    b: seg[1],
                    bounds: Bounds::point(seg[0])
                        .including(seg[1])
                        .inflated(WIRE_MM / 2.0),
                });
            }
        }
    }

    let on_sheet: Vec<&Label> = project.labels.iter().filter(|l| l.sheet == sheet).collect();
    let mut drawn: Vec<Option<Drawing>> = vec![None; on_sheet.len()];
    // Where each self-placing label's pin ends and which way it faces.
    let mut auto: Vec<(usize, Point, Point)> = Vec::new();
    // How far past its pin's end each label starts: clear of a pin name
    // or number that runs beyond the end (a long number on a short pin).
    let mut start = vec![0.0; on_sheet.len()];
    for (i, l) in on_sheet.iter().enumerate() {
        let frame = labels::attached_pin(project, l).and_then(|e| {
            units.iter().find_map(|u| {
                let occurrence = project.occurrence(u.occurrence?)?;
                if occurrence.instance != e.instance {
                    return None;
                }
                let pin = u.pins.iter().find(|p| p.terminal == e.terminal)?;
                let d = labels::outward(u, e.terminal)?;
                let reach = |p: Point| (p[0] - pin.end[0]) * d[0] + (p[1] - pin.end[1]) * d[1];
                let past = pin
                    .name
                    .iter()
                    .chain(&pin.number)
                    .flat_map(|t| t.bounds(m).corners())
                    .map(reach)
                    .fold(f64::NEG_INFINITY, f64::max);
                Some((pin.end, d, past))
            })
        });
        match frame {
            Some((end, d, past)) => {
                if past > -LABEL_CLEARANCE_MM {
                    start[i] = past + 2.0 * LABEL_CLEARANCE_MM;
                }
                auto.push((i, end, d));
            }
            None => {
                let d = label(l);
                taken.extend(ink_boxes(&d, m));
                drawn[i] = Some(d);
            }
        }
    }

    if auto.is_empty() {
        let drawings = on_sheet
            .iter()
            .zip(drawn)
            .filter_map(|(l, d)| Some((l.id, d?)))
            .collect();
        return (drawings, turns);
    }

    // Row by row: by facing, then across the row, then along it.
    let key = |p: Point, d: Point| {
        let side = (d[0] * 2.0 + d[1]) as i64;
        let (across, along) = if d[0] != 0.0 {
            (p[0], -p[1])
        } else {
            (p[1], p[0])
        };
        (
            side,
            (across * 1000.0).round() as i64,
            (along * 1000.0).round() as i64,
        )
    };
    auto.sort_by_key(|(i, p, d)| (key(*p, *d), *i));

    // Each self-placing label's pin end, facing and name width.
    let rows: Vec<(Point, Point, f64)> = auto
        .iter()
        .filter_map(|(i, p, d)| Some((*p, *d, text_width(&on_sheet.get(*i)?.name, LABEL_TEXT_MM))))
        .collect();

    // Only enforce `safe_rect` inside `label_solve` when all self-placing pins
    // already lie inside the page frame (protects unpaginated raw tests).
    let enforce_safe = page_rects.and_then(|(inner, _)| {
        let all_in = auto
            .iter()
            .all(|(_, end, _)| label_solve::box_contained(&Bounds::point(*end), &inner));
        all_in.then_some(inner)
    });

    // Generate candidate lists and static obstacle hit counts per item.
    let mut cand_lists: Vec<(usize, Id, Point, Vec<LabelCandidate>)> =
        Vec::with_capacity(auto.len());
    let mut solve_items: Vec<LabelItem> = Vec::with_capacity(auto.len());

    for &(i, end, d) in &auto {
        let Some(l) = on_sheet.get(i) else {
            continue;
        };
        let crowded = rows.iter().any(|(p, e, width)| {
            *e == d && (p[0] - end[0]) * d[0] + (p[1] - end[1]) * d[1] == 0.0 && {
                let gap = ((p[0] - end[0]) * d[1]).abs() + ((p[1] - end[1]) * d[0]).abs();
                gap > 1e-9 && gap < (width + text_width(&l.name, LABEL_TEXT_MM)) / 2.0 + 0.5
            }
        });
        // When a horizontal Supply pin sits immediately BELOW a horizontal
        // Ground pin on the same edge (e.g. `J1.A4B9` VBUS below `J1.A1B12`
        // GND), prefer the compact downward tuck-under on the Supply port so
        // the Ground port above it can extend cleanly outward and drop
        // downward with zero upward hook and zero 3-label deadlock.
        let prefer_tuck_supply = d[0].abs() > 0.5
            && matches!(
                l.kind,
                LabelKind::Power {
                    style: PowerStyle::Bar | PowerStyle::Arrow
                }
            )
            && auto.iter().any(|&(oj, op, od)| {
                if oj == i || od != d || (op[0] - end[0]).abs() > 0.1 {
                    return false;
                }
                let dy = op[1] - end[1];
                (0.1..=6.5).contains(&dy)
                    && on_sheet.get(oj).is_some_and(|ol| {
                        matches!(
                            ol.kind,
                            LabelKind::Power {
                                style: PowerStyle::Ground
                            }
                        )
                    })
            });
        // Only split tall (`>= 12`-pin) contiguous thermal-pad Ground stacks
        // (such as ESP32 module GND rows) into lower downward + upper upward
        // halves so they stay compact inside the page frame.
        let prefer_tall_gnd_split = if d[0].abs() > 0.5
            && matches!(
                l.kind,
                LabelKind::Power {
                    style: PowerStyle::Ground
                }
            ) {
            let mut gnd_ys: Vec<f64> = auto
                .iter()
                .filter_map(|&(oj, op, od)| {
                    if od != d || (op[0] - end[0]).abs() > 0.1 {
                        return None;
                    }
                    let is_gnd = on_sheet.get(oj).is_some_and(|ol| {
                        matches!(
                            ol.kind,
                            LabelKind::Power {
                                style: PowerStyle::Ground
                            }
                        )
                    });
                    is_gnd.then_some(op[1])
                })
                .collect();
            gnd_ys.sort_by(f64::total_cmp);
            gnd_ys
                .iter()
                .position(|&y| (y - end[1]).abs() < 0.05)
                .is_some_and(|idx| {
                    let mut lo = idx;
                    while lo > 0 && (gnd_ys[lo] - gnd_ys[lo - 1]) <= 6.0 {
                        lo -= 1;
                    }
                    let mut hi = idx;
                    while hi + 1 < gnd_ys.len() && (gnd_ys[hi + 1] - gnd_ys[hi]) <= 6.0 {
                        hi += 1;
                    }
                    let run_len = hi - lo + 1;
                    let rank_from_bottom = idx - lo;
                    run_len >= 12 && rank_from_bottom >= run_len / 2
                })
        } else {
            false
        };
        // If a non-power net label sits directly below this tucking Supply pin
        // (e.g. `CC2` directly below `J1.B4A9` VBUS), start the tuck-under
        // past that label's horizontal extent so it never drops through the pill.
        let tuck_min_h = if prefer_tuck_supply {
            auto.iter()
                .filter_map(|&(oj, op, od)| {
                    if oj == i || od != d || (op[0] - end[0]).abs() > 0.1 {
                        return None;
                    }
                    let dy = end[1] - op[1];
                    if !(0.1..=3.5).contains(&dy) {
                        return None;
                    }
                    let ol = on_sheet.get(oj)?;
                    let w = match ol.kind {
                        LabelKind::Local => text_width(&ol.name, LABEL_TEXT_MM) + 2.0 * TAG_PAD_MM,
                        LabelKind::Global { .. } => {
                            text_width(&ol.name, LABEL_TEXT_MM) + 2.0 * FLAG_HALF_MM + 1.0
                        }
                        LabelKind::Hierarchical { .. } => {
                            text_width(&ol.name, LABEL_TEXT_MM) + 2.4 * LABEL_TEXT_MM + 0.6
                        }
                        LabelKind::Power { .. } => return None,
                    };
                    Some(start[oj] + w + 0.6)
                })
                .fold(0.0_f64, f64::max)
        } else {
            0.0
        };
        let cands = build_label_candidates(
            l,
            end,
            d,
            start[i],
            crowded,
            prefer_tuck_supply,
            tuck_min_h,
            prefer_tall_gnd_split,
            m,
        );
        let attached_ep = labels::attached_pin(project, l);
        let slots: Vec<LabelSlot> = cands
            .iter()
            .enumerate()
            .map(|(si, cand)| {
                // Penalize any ink box (including bent leader strokes) that hits
                // a static obstacle, foreign pin stub, or foreign routed signal wire
                // so `label_solve` prefers completely clean strokes while solving
                // pairwise label conflicts.
                let static_hits: usize = cand
                    .ink
                    .iter()
                    .map(|b| {
                        let inf = b.inflated(LABEL_CLEARANCE_MM);
                        taken.iter().filter(|t| overlap(&inf, t)).count()
                            + stubs
                                .iter()
                                .filter(|(at, s)| *at != end && overlap(&inf, s))
                                .count()
                    })
                    .sum();
                let wire_hits: usize = cand
                    .ink
                    .iter()
                    .map(|b| {
                        let inf = b.inflated(LABEL_CLEARANCE_MM);
                        wire_obstacles
                            .iter()
                            .filter(|wo| {
                                let own = attached_ep.is_some_and(|ep| {
                                    let t_end = crate::model::WireEnd::Terminal(ep);
                                    wo.from == t_end || wo.to == t_end
                                }) || ((wo.a[0] - end[0]).abs() < 1e-3
                                    && (wo.a[1] - end[1]).abs() < 1e-3)
                                    || ((wo.b[0] - end[0]).abs() < 1e-3
                                        && (wo.b[1] - end[1]).abs() < 1e-3);
                                !own && overlap(&inf, &wo.bounds)
                            })
                            .count()
                    })
                    .sum();
                let full_bounds = cand
                    .ink
                    .iter()
                    .copied()
                    .reduce(Bounds::union)
                    .unwrap_or(cand.core_bounds);
                LabelSlot {
                    bounds: full_bounds,
                    detail_boxes: cand.ink.clone(),
                    cost: cand.pref_cost + (wire_hits as i64) * 450,
                    static_hits,
                    tag: si as u32,
                }
            })
            .collect();
        solve_items.push(LabelItem { id: l.id, slots });
        cand_lists.push((i, l.id, end, cands));
    }

    let cfg = SolveConfig {
        clearance_mm: LABEL_CLEARANCE_MM,
        safe_rect: enforce_safe,
        forbidden_rects: Vec::new(), // Static hits already exact-scored per ink box!
        max_2opt_passes: 8,
    };
    let solved = label_solve::solve(&solve_items, &cfg);

    for (orig_i, id, _, cands) in cand_lists {
        let si = solved
            .chosen
            .get(&id)
            .copied()
            .filter(|&s| s < cands.len())
            .unwrap_or(0);
        if let Some(cand) = cands.into_iter().nth(si) {
            drawn[orig_i] = Some(cand.drawing);
            turns.insert(id, cand.rotation);
        }
    }

    let drawings = on_sheet
        .iter()
        .zip(drawn)
        .filter_map(|(l, d)| Some((l.id, d?)))
        .collect();
    (drawings, turns)
}

/// The rotation a self-placing label is drawn with: what its placement
/// settled on, so a turn starts from what the sheet shows.
pub(super) fn drawn_rotation(project: &Project, label: &Label) -> Option<Rotation> {
    let units: Vec<PlacedUnit> = project
        .occurrences
        .iter()
        .filter(|o| o.sheet == label.sheet)
        .filter_map(|o| placed_unit(project, o.id).ok())
        .collect();
    placed_labels(project, label.sheet, &units)
        .1
        .get(&label.id)
        .copied()
}

/// The direction from a side of a sheet symbol into its box.
fn inward(side: SheetSide) -> f64 {
    match side {
        SheetSide::Left => 0.0,
        SheetSide::Bottom => 90.0,
        SheetSide::Right => 180.0,
        SheetSide::Top => 270.0,
    }
}

/// What a sheet symbol draws: its box, the child sheet's name above it and
/// page below it, and each pin's port shape and name inside the edge.
pub fn sheet_symbol(project: &Project, symbol: &SheetSymbol) -> Drawing {
    sheet_symbol_in(project, symbol, None)
}

/// The page under a nested sheet symbol depends on its parent's occurrence.
pub fn sheet_symbol_in(
    project: &Project,
    symbol: &SheetSymbol,
    path: Option<&crate::model::sheet::SheetPath>,
) -> Drawing {
    let mut d = Drawing::default();
    let [x, y] = symbol.position_mm();
    let [w, h] = symbol.size_mm();
    d.rect([x, y], [x + w, y - h], FRAME_MM);
    let child = project.sheet(symbol.child);
    d.text(
        symbol.name.clone().unwrap_or_else(|| {
            child.map_or_else(|| "missing sheet".to_owned(), |s| s.name.clone())
        }),
        [x, y + 0.8],
        LABEL_TEXT_MM * 1.2,
        justify(HAlign::Left, VAlign::Bottom),
    );
    if let Some(page) = project.child_page(symbol, path) {
        d.text(
            format!("Page {page}"),
            [x, y - h - 0.8],
            LABEL_TEXT_MM,
            justify(HAlign::Left, VAlign::Top),
        );
    }
    for pin in &symbol.pins {
        let t = Transform2 {
            translate: symbol.pin_position(pin),
            rotation_deg: inward(pin.side),
            mirror: false,
        };
        let half = LABEL_TEXT_MM * 0.6;
        let outline = flag(pin.shape, 2.0 * half, half)
            .into_iter()
            .map(|p| t.apply(p))
            .collect();
        d.polygon(outline, false);
        let o = t.apply([0.0, 0.0]);
        let i = t.apply([1.0, 0.0]);
        d.text(
            pin.name.clone(),
            t.apply([2.0 * half + 0.6, 0.0]),
            LABEL_TEXT_MM,
            away([i[0] - o[0], i[1] - o[1]]),
        );
    }
    d
}

/// What a note, line or rectangle draws.
pub fn item(item: &SheetItem) -> Drawing {
    let mut d = Drawing::default();
    match item {
        SheetItem::Text {
            at,
            text,
            height_nm,
            rotation,
        } => d.texts.push(PlacedText {
            graphic: None,
            text: text.clone(),
            at: at.to_mm_f64(),
            height: height_nm.to_mm_f64(),
            rotation_deg: rotation.degrees(),
            justify: justify(HAlign::Left, VAlign::Bottom),
            mirrored: false,
            line_spacing: TEXT_LINE_SPACING,
        }),
        SheetItem::Line { from, to } => d.line(from.to_mm_f64(), to.to_mm_f64(), LINE_MM),
        SheetItem::Rect { min, max } => d.rect(min.to_mm_f64(), max.to_mm_f64(), LINE_MM),
    }
    d
}

/// Zone letters down the frame: A, B, … Z, then AA, AB, ….
fn zone_letter(i: usize) -> String {
    let letters = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut s = String::new();
    let mut n = i;
    loop {
        s.insert(0, char::from(letters[n % 26]));
        if n < 26 {
            break;
        }
        n = n / 26 - 1;
    }
    s
}

/// The page frame of a sheet: a border with zone references and the title
/// block in the bottom-right corner, filled from the project properties and
/// the sheet's page ("Sheet 2 of 5"). An empty title shows the project
/// name.
pub fn frame(project: &Project, sheet: SheetId) -> Drawing {
    frame_in(project, sheet, None)
}

pub fn frame_in(
    project: &Project,
    sheet: SheetId,
    path: Option<&crate::model::sheet::SheetPath>,
) -> Drawing {
    let mut d = Drawing::default();
    let Some(page) = project.sheet(sheet) else {
        return d;
    };
    let [w, h] = page.size_mm();
    let (o, i) = (FRAME_OUTER_MM, FRAME_INNER_MM);
    d.rect([o, -o], [w - o, -(h - o)], LINE_MM);
    d.rect([i, -i], [w - i, -(h - i)], FRAME_MM);
    // Zones: equal divisions near the nominal pitch, numbered across and
    // lettered down, in the band between the two borders.
    let small = 1.8;
    let columns = ((w - 2.0 * i) / ZONE_MM).round().max(1.0) as usize;
    let rows = ((h - 2.0 * i) / ZONE_MM).round().max(1.0) as usize;
    let cw = (w - 2.0 * i) / columns as f64;
    let rh = (h - 2.0 * i) / rows as f64;
    for c in 0..columns {
        let x0 = i + cw * c as f64;
        if c > 0 {
            d.line([x0, -o], [x0, -i], LINE_MM);
            d.line([x0, -(h - i)], [x0, -(h - o)], LINE_MM);
        }
        let mid = x0 + cw / 2.0;
        let label = (c + 1).to_string();
        let centre = justify(HAlign::Center, VAlign::Middle);
        d.text(label.clone(), [mid, -(o + i) / 2.0], small, centre);
        d.text(label, [mid, -(h - (o + i) / 2.0)], small, centre);
    }
    for r in 0..rows {
        let y0 = -(i + rh * r as f64);
        if r > 0 {
            d.line([o, y0], [i, y0], LINE_MM);
            d.line([w - i, y0], [w - o, y0], LINE_MM);
        }
        let mid = y0 - rh / 2.0;
        let label = zone_letter(r);
        let centre = justify(HAlign::Center, VAlign::Middle);
        d.text(label.clone(), [(o + i) / 2.0, mid], small, centre);
        d.text(label, [w - (o + i) / 2.0, mid], small, centre);
    }
    // Title block: five rows, two columns below the title.
    let [bw, bh] = TITLE_BLOCK_MM;
    let (x1, y0) = (w - i, -(h - i));
    let x0 = x1 - bw;
    let y1 = y0 + bh;
    d.rect([x0, y0], [x1, y1], FRAME_MM);
    let props = &project.properties;
    let title = if props.title.trim().is_empty() {
        project.name.clone()
    } else {
        props.title.clone()
    };
    let row = (bh - 12.0) / 4.0;
    let title_bottom = y1 - 12.0;
    d.line([x0, title_bottom], [x1, title_bottom], LINE_MM);
    let caption = 1.2;
    let value = 2.0;
    let top_left = justify(HAlign::Left, VAlign::Top);
    let base_left = justify(HAlign::Left, VAlign::Bottom);
    d.text("Title", [x0 + 1.0, y1 - 0.8], caption, top_left);
    d.text(title, [x0 + 2.0, title_bottom + 2.0], 4.0, base_left);
    let mid = x0 + bw / 2.0;
    let pages = project.printed_pages();
    let count = pages.len();
    let occurrence = path.filter(|p| !p.symbols.is_empty());
    let number = pages
        .iter()
        .position(|(s, p)| s.id == sheet && (occurrence.is_none() || *p == occurrence))
        .map_or(0, |i| i + 1);
    let cells: [[(&str, String); 2]; 4] = [
        [
            ("Company", props.company.clone()),
            ("Author", props.author.clone()),
        ],
        [
            ("Date", props.date.clone()),
            ("Revision", props.revision.clone()),
        ],
        [
            ("Sheet", format!("{number} of {count}")),
            ("Size", page.paper.label().to_owned()),
        ],
        [
            (
                "Sheet name",
                path.map_or_else(|| page.name.clone(), |p| p.display(project)),
            ),
            ("Project", project.name.clone()),
        ],
    ];
    for (k, pair) in cells.into_iter().enumerate() {
        let top = title_bottom - row * k as f64;
        let bottom = top - row;
        if k > 0 {
            d.line([x0, top], [x1, top], LINE_MM);
        }
        d.line([mid, top], [mid, bottom], LINE_MM);
        for (c, (name, text)) in pair.into_iter().enumerate() {
            let x = if c == 0 { x0 } else { mid };
            d.text(name, [x + 1.0, top - 0.5], caption, top_left);
            d.text(text, [x + 1.5, bottom + 0.8], value, base_left);
        }
    }
    // Drawn with the page's top-left corner at the origin, then moved to
    // where the page lies on the sheet.
    let t = Transform2 {
        translate: page.top_left(),
        rotation_deg: 0.0,
        mirror: false,
    };
    for stroke in &mut d.strokes {
        stroke.shape = stroke.shape.transformed(&t);
    }
    for text in &mut d.texts {
        text.at = t.apply(text.at);
    }
    d
}

/// Everything one sheet draws, for printing and previews.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct SheetScene {
    pub sheet: SheetId,
    /// Page width and height, mm.
    pub size: Point,
    /// The page's top-left corner on the sheet; the page spans
    /// x ∈ [x, x + w], y ∈ [y − h, y].
    pub top_left: Point,
    pub frame: Drawing,
    /// Labels, power ports, sheet symbols and furniture.
    pub items: Drawing,
    /// Each wire's drawn path: a polyline through its ends and corners in
    /// order, with each rounded corner's radius (`radii`, empty when every
    /// corner is sharp). A free end is a plain line end.
    pub wires: Vec<Shape>,
    /// Junction dots.
    pub dots: Vec<Point>,
    /// No-connect crosses on decided pins.
    pub no_connects: Vec<Point>,
    pub units: Vec<PlacedUnit>,
}

/// A wire's path, its vertices with their corner radii, as the polyline
/// that draws it: rounded corners as arcs tangent to both segments, each as
/// large as fits.
pub fn wire_shape(path: &[super::wire_edit::Bend]) -> Shape {
    let radii = if path.iter().any(|c| c.radius > 0.0) {
        path.iter().map(|c| c.radius).collect()
    } else {
        Vec::new()
    };
    Shape::Polyline {
        points: path.iter().map(|c| c.at).collect(),
        radii,
    }
}

/// Resolve a bus spine (thick polyline + bus label badge) in sheet mm.
pub fn bus(bus: &Bus) -> Drawing {
    let mut out = Drawing::default();
    for seg in bus.points.windows(2) {
        out.line(seg[0].to_mm_f64(), seg[1].to_mm_f64(), BUS_MM);
    }
    if let (Some(a), Some(b)) = (bus.points.first(), bus.points.get(1)) {
        let a = a.to_mm_f64();
        let b = b.to_mm_f64();
        let mid = [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5];
        let badge = bus
            .label
            .as_deref()
            .filter(|s| !s.is_empty())
            .map_or_else(|| bus.kind.display_name(), str::to_owned);
        let width = crate::library::rich_text::visual_columns(&badge).max(2.0)
            * LABEL_TEXT_MM
            * LABEL_METRIC.advance
            + 2.0 * TAG_PAD_MM;
        let half_w = width * 0.5;
        let half_h = FLAG_HALF_MM;
        let center = [mid[0], mid[1] + half_h + BUS_MM];
        out.rect(
            [center[0] - half_w, center[1] - half_h],
            [center[0] + half_w, center[1] + half_h],
            LINE_MM,
        );
        out.text(
            badge,
            center,
            LABEL_TEXT_MM,
            justify(HAlign::Center, VAlign::Middle),
        );
    }
    out
}

/// Resolve a 45-degree bus entry (diagonal stub + member label) in sheet mm.
pub fn bus_entry(entry: &BusEntry) -> Drawing {
    let mut out = Drawing::default();
    let a = entry.at.to_mm_f64();
    let d = entry.delta.to_mm_f64();
    let b = [a[0] + d[0], a[1] + d[1]];
    out.line(a, b, BUS_ENTRY_MM);
    // The member name reads away from the stroke, a clear gap from its
    // wire end, so it never touches the 45-degree stroke.
    let (h, away) = if d[0] >= 0.0 {
        (HAlign::Right, -1.0)
    } else {
        (HAlign::Left, 1.0)
    };
    let label_pos = [
        a[0] + away * LABEL_TEXT_MM * ENTRY_LABEL_GAP,
        a[1] + LABEL_TEXT_MM * 0.4,
    ];
    out.text(
        entry.member.clone(),
        label_pos,
        LABEL_TEXT_MM,
        justify(h, VAlign::Bottom),
    );
    out
}

/// Resolve one sheet's drawing.
pub fn sheet_scene(project: &Project, sheet: SheetId) -> SheetScene {
    sheet_scene_in(project, sheet, None)
}

pub fn sheet_scene_in(
    project: &Project,
    sheet: SheetId,
    path: Option<&crate::model::sheet::SheetPath>,
) -> SheetScene {
    let mut items = Drawing::default();
    for drawing in project.drawings.iter().filter(|d| d.sheet == sheet) {
        items.extend(item(&drawing.item));
    }
    for b in project.buses.iter().filter(|b| b.sheet == sheet) {
        items.extend(bus(b));
    }
    for e in project.bus_entries.iter().filter(|e| e.sheet == sheet) {
        items.extend(bus_entry(e));
    }
    for symbol in project.sheet_symbols.iter().filter(|s| s.sheet == sheet) {
        items.extend(sheet_symbol_in(project, symbol, path));
    }
    let units: Vec<PlacedUnit> = project
        .occurrences
        .iter()
        .filter(|o| o.sheet == sheet)
        .filter_map(|o| super::placed_unit_in(project, o.id, path).ok())
        .collect();
    for (_, drawing) in labels_on(project, sheet, &units) {
        items.extend(drawing);
    }
    // A label sitting on its pin's end leaves its wire no length to draw.
    let wires = project
        .wires
        .iter()
        .filter(|w| w.sheet == sheet)
        .filter_map(|w| wiring::wire_vertices(project, w))
        .filter(|path| path.windows(2).any(|s| s[0].at != s[1].at))
        .map(|path| wire_shape(&path))
        .collect();
    let dots = junction_dots(project)
        .into_iter()
        .filter(|(end, _)| wiring::end_sheet(project, *end) == Some(sheet))
        .map(|(_, p)| p)
        .collect();
    let mut no_connects = Vec::new();
    for o in project.occurrences.iter().filter(|o| o.sheet == sheet) {
        let Some(instance) = project.drawing_instance(o.instance) else {
            continue;
        };
        if let Some(unit) = units.iter().find(|u| u.occurrence == Some(o.id)) {
            no_connects.extend(
                unit.pins
                    .iter()
                    .filter(|p| instance.no_connect.contains(&p.terminal))
                    .map(|p| p.end),
            );
        }
    }
    SheetScene {
        sheet,
        size: project.sheet(sheet).map_or([0.0, 0.0], |s| s.size_mm()),
        top_left: project
            .sheet(sheet)
            .map_or(crate::model::sheet::PAGE_TOP_LEFT, |s| s.top_left()),
        frame: frame_in(project, sheet, path),
        items,
        wires,
        dots,
        no_connects,
        units,
    }
}
