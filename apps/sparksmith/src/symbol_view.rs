//! Paints a resolved symbol unit. The schematic and the Component editor's
//! Symbol view both draw only what core resolves
//! ([`schematic::placed_unit`], [`schematic::definition_unit`]); this module
//! maps millimetres to pixels, applies the upright text rule from core and
//! picks theme colours. It never decides geometry.
use egui::epaint::{Mesh, TextShape};
use egui::{Color32, Painter, Pos2, Stroke, pos2};
use sparksmith_core::Point;
use sparksmith_core::geometry::{Shape, signed_area2};
use sparksmith_core::library::graphics::SYMBOL_STROKE_MM;
use sparksmith_core::library::{Fill, HAlign, TextMetric, VAlign};
use sparksmith_core::schematic::{
    OVERLINE_CLEARANCE_RATIO, OVERLINE_STROKE_RATIO, PlacedText, PlacedUnit, SCRIPT_SCALE,
    SUBSCRIPT_SHIFT_RATIO, SUPERSCRIPT_SHIFT_RATIO, TextScript, has_rich_text_markup,
    parse_rich_text,
};
use sparksmith_ui::ui_kit::type_face;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, OnceLock};

/// Cap height over font size for the bundled UI font, so a text's height in
/// millimetres is the drawn cap height.
const CAP_HEIGHT: f32 = 0.7;
/// Text smaller than this many pixels is not drawn; it would not be legible.
const MIN_TEXT_PX: f32 = 3.0;
/// Curves are flattened to this chord error in pixels.
const CHORD_PX: f64 = 0.25;

/// The text box rule views pick and outline text with: the core metric
/// with the bundled font's mean upper-case advance per cap height, never
/// narrower than the core default. The core's approximate advance is
/// narrower than this font's capitals, so text drawn with it overran its
/// selection box; picking, box selection and the outline all use this one
/// metric, so the box that picks is the box drawn.
pub fn metric(painter: &Painter) -> TextMetric {
    const SAMPLE: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let size = 100.0;
    let width = painter
        .layout_no_wrap(SAMPLE.to_owned(), type_face::medium(size), Color32::WHITE)
        .size()
        .x;
    let advance = f64::from(width / SAMPLE.len() as f32 / (size * CAP_HEIGHT));
    let core = TextMetric::default();
    TextMetric {
        advance: if advance.is_finite() {
            advance.max(core.advance)
        } else {
            core.advance
        },
    }
}

/// Millimetres (y up) to screen pixels (y down).
#[derive(Clone, Copy, Debug)]
pub struct View {
    /// Screen position of the millimetre origin.
    pub origin: Pos2,
    /// Pixels per millimetre.
    pub scale: f32,
}

impl View {
    pub fn screen(&self, p: Point) -> Pos2 {
        pos2(
            self.origin.x + p[0] as f32 * self.scale,
            self.origin.y - p[1] as f32 * self.scale,
        )
    }
    pub fn world(&self, p: Pos2) -> Point {
        [
            f64::from((p.x - self.origin.x) / self.scale),
            f64::from((self.origin.y - p.y) / self.scale),
        ]
    }
    /// Stroke width in pixels for `mm`, at least one pixel when drawn.
    fn width(&self, mm: f64) -> f32 {
        (mm as f32 * self.scale).max(1.0)
    }
}

/// Theme colours for one drawn unit.
#[derive(Clone, Copy, Debug)]
pub struct Ink {
    /// Outlines and `Fill::Solid`.
    pub stroke: Color32,
    /// `Fill::Body`: the theme's symbol background.
    pub body: Color32,
    /// Graphic text such as designator and values.
    pub text: Color32,
    /// Pin stubs and decorations.
    pub pin: Color32,
    /// Pin names and numbers.
    pub pin_text: Color32,
}

/// Paint everything `unit` resolves to, in order: shapes, pins, text.
pub fn paint(painter: &Painter, view: View, unit: &PlacedUnit, ink: Ink) {
    for shape in &unit.shapes {
        let fill = match shape.fill {
            Fill::None => None,
            Fill::Body => Some(ink.body),
            Fill::Solid => Some(ink.stroke),
        };
        let stroke = (shape.width > 0.0).then(|| Stroke::new(view.width(shape.width), ink.stroke));
        paint_shape(painter, view, &shape.shape, fill, stroke);
    }
    let pin_stroke = Stroke::new(view.width(SYMBOL_STROKE_MM), ink.pin);
    for pin in &unit.pins {
        painter.line_segment(
            [view.screen(pin.end), view.screen(pin.line_end)],
            pin_stroke,
        );
        for decoration in &pin.decorations {
            paint_shape(painter, view, decoration, None, Some(pin_stroke));
        }
        for text in pin.name.iter().chain(&pin.number) {
            paint_text(painter, view, text, ink.pin_text);
        }
    }
    for text in unit.texts.iter().chain(&unit.fields) {
        paint_text(painter, view, text, ink.text);
    }
}

/// Paint one core shape, flattened to sub-pixel chords. The flattened ring
/// and a concave fill's triangles come from a per-frame cache in
/// millimetres ([`flat`]), so an unchanged shape is flattened and
/// triangulated once per zoom step, not on every frame.
pub fn paint_shape(
    painter: &Painter,
    view: View,
    shape: &Shape,
    fill: Option<Color32>,
    stroke: Option<Stroke>,
) {
    let flat = flat(painter.ctx(), shape, view.scale);
    let screen: Vec<Pos2> = flat.points.iter().map(|p| view.screen(*p)).collect();
    if screen.len() < 2 {
        return;
    }
    let closed = shape.is_closed();
    if closed && let Some(color) = fill {
        fill_polygon(painter, &flat, &screen, color);
    }
    if let Some(stroke) = stroke {
        painter.add(if closed {
            egui::Shape::closed_line(screen, stroke)
        } else {
            egui::Shape::line(screen, stroke)
        });
    }
}

/// A shape's outline as a dashed line (courtyards): `dash` and `gap` in
/// screen points. No fill.
pub fn paint_dashed(
    painter: &Painter,
    view: View,
    shape: &Shape,
    stroke: Stroke,
    dash: f32,
    gap: f32,
) {
    let flat = flat(painter.ctx(), shape, view.scale);
    let mut screen: Vec<Pos2> = flat.points.iter().map(|p| view.screen(*p)).collect();
    if screen.len() < 2 {
        return;
    }
    if shape.is_closed()
        && let Some(first) = screen.first().copied()
    {
        screen.push(first);
    }
    painter.extend(egui::Shape::dashed_line(&screen, stroke, dash, gap));
}

/// A shape flattened for one zoom step, in millimetres.
struct Flat {
    /// The shape flattened, kept to tell hash collisions apart.
    shape: Shape,
    points: Vec<Point>,
    convex: bool,
    /// Ear-clipped triangles of a concave ring, built when first filled.
    triangles: OnceLock<Vec<[u32; 3]>>,
}

/// Flattened shapes by shape hash and zoom step. Entries live while they
/// are drawn: each frame keeps what it used and drops what the frame
/// before used and this one did not, like egui's frame caches.
#[derive(Clone, Default)]
struct FlatCache {
    frame: u64,
    current: HashMap<(u64, i32), Arc<Flat>>,
    previous: HashMap<(u64, i32), Arc<Flat>>,
}

/// Zoom steps per doubling of scale: the chord stays under [`CHORD_PX`]
/// within a step, so a cached ring is never coarser than drawing it anew.
const ZOOM_STEPS_PER_OCTAVE: f32 = 4.0;

fn shape_hash(shape: &Shape) -> u64 {
    let mut h = DefaultHasher::new();
    let mut put = |values: &[f64]| values.iter().for_each(|v| v.to_bits().hash(&mut h));
    match shape {
        Shape::Line { a, b } => put(&[0.0, a[0], a[1], b[0], b[1]]),
        Shape::Rect { a, b, radius } => put(&[1.0, a[0], a[1], b[0], b[1], *radius]),
        Shape::Circle { center, radius } => put(&[2.0, center[0], center[1], *radius]),
        Shape::Arc {
            center,
            radius,
            start_deg,
            sweep_deg,
        } => put(&[3.0, center[0], center[1], *radius, *start_deg, *sweep_deg]),
        Shape::Polyline { points, radii } | Shape::Polygon { points, radii } => {
            put(&[if shape.is_closed() { 5.0 } else { 4.0 }]);
            points.iter().for_each(|p| put(p));
            put(&[-1.0]);
            put(radii);
        }
    }
    h.finish()
}

/// `shape` flattened for `scale` pixels per millimetre, from the cache.
fn flat(ctx: &egui::Context, shape: &Shape, scale: f32) -> Arc<Flat> {
    let step = (scale.max(f32::EPSILON).log2() * ZOOM_STEPS_PER_OCTAVE).ceil();
    let step = if step.is_finite() {
        step.clamp(-400.0, 400.0)
    } else {
        0.0
    };
    // The finest scale of the step, so its chord error stays sub-pixel.
    let step_scale = 2f64.powf(f64::from(step / ZOOM_STEPS_PER_OCTAVE));
    let key = (shape_hash(shape), step as i32);
    let frame = ctx.cumulative_frame_nr();
    ctx.data_mut(|data| {
        let cache = data.get_temp_mut_or_default::<FlatCache>(egui::Id::unique("symbol-view-flat"));
        if cache.frame != frame {
            cache.previous = std::mem::take(&mut cache.current);
            cache.frame = frame;
        }
        let reuse = |f: &Arc<Flat>| f.shape == *shape;
        if let Some(f) = cache.current.get(&key).filter(|f| reuse(f)) {
            return Arc::clone(f);
        }
        let f = match cache.previous.remove(&key).filter(reuse) {
            Some(f) => f,
            None => {
                let tolerance = (CHORD_PX / step_scale).max(1e-4);
                let points = shape.flatten(tolerance);
                Arc::new(Flat {
                    shape: shape.clone(),
                    convex: is_convex(&points),
                    points,
                    triangles: OnceLock::new(),
                })
            }
        };
        cache.current.insert(key, Arc::clone(&f));
        f
    })
}

/// Fill a simple polygon. Convex outlines go to egui directly; concave ones
/// are ear-clipped into a mesh once per cached ring, since egui fills only
/// convex paths.
fn fill_polygon(painter: &Painter, flat: &Flat, screen: &[Pos2], color: Color32) {
    if flat.convex {
        painter.add(egui::Shape::convex_polygon(
            screen.to_vec(),
            color,
            Stroke::NONE,
        ));
        return;
    }
    let mut mesh = Mesh::default();
    for p in screen {
        mesh.colored_vertex(*p, color);
    }
    for [a, b, c] in flat.triangles.get_or_init(|| ear_clip(&flat.points)) {
        mesh.add_triangle(*a, *b, *c);
    }
    painter.add(egui::Shape::mesh(mesh));
}

fn cross(o: Point, a: Point, b: Point) -> f64 {
    (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0])
}

fn is_convex(points: &[Point]) -> bool {
    let n = points.len();
    let mut sign = 0.0_f64;
    for i in 0..n {
        let c = cross(points[i], points[(i + 1) % n], points[(i + 2) % n]);
        if c.abs() <= 1e-12 {
            continue;
        }
        if sign != 0.0 && c.signum() != sign {
            return false;
        }
        sign = c.signum();
    }
    true
}

/// Triangles of a simple polygon by ear clipping. Bounded by the core's
/// point limits; stops (leaving the rest unfilled) if no ear is found, as
/// on a self-intersecting outline that publishing would refuse anyway.
fn ear_clip(points: &[Point]) -> Vec<[u32; 3]> {
    let ccw = signed_area2(points) >= 0.0;
    let mut remaining: Vec<usize> = (0..points.len()).collect();
    if !ccw {
        remaining.reverse();
    }
    let mut out = Vec::new();
    while remaining.len() > 3 {
        let n = remaining.len();
        let ear = (0..n).find(|&i| {
            let (a, b, c) = (
                remaining[(i + n - 1) % n],
                remaining[i],
                remaining[(i + 1) % n],
            );
            let (pa, pb, pc) = (points[a], points[b], points[c]);
            cross(pa, pb, pc) > 1e-12
                && remaining.iter().all(|&k| {
                    k == a
                        || k == b
                        || k == c
                        || !(cross(pa, pb, points[k]) >= 0.0
                            && cross(pb, pc, points[k]) >= 0.0
                            && cross(pc, pa, points[k]) >= 0.0)
                })
        });
        let Some(i) = ear else {
            return out;
        };
        let (a, b, c) = (
            remaining[(i + n - 1) % n],
            remaining[i],
            remaining[(i + 1) % n],
        );
        out.push([a as u32, b as u32, c as u32]);
        remaining.remove(i);
    }
    if let [a, b, c] = remaining[..] {
        out.push([a as u32, b as u32, c as u32]);
    }
    out
}

/// How far to lower `galley` so its glyphs keep clear of the line above:
/// Latin text has room at the top of its line box, a taller fallback font
/// (CJK) reaches its top or beyond.
fn above_line_box(galley: &egui::Galley) -> f32 {
    const CLEAR: f32 = 0.12;
    let height = galley.size().y;
    (CLEAR * height - galley.mesh_bounds.top()).clamp(0.0, height)
}

/// One shaped span within a laid-out rich-text line (unrotated screen pixels,
/// y down, relative to the line box's top-left corner).
pub(crate) struct LaidOutSpan {
    pub galley: Arc<egui::Galley>,
    pub x_start: f32,
    pub x_end: f32,
    pub y_offset: f32,
    pub overline: bool,
}

/// One contiguous vector overline bar in unrotated line-local screen pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct OverlineBar {
    pub x_start: f32,
    pub x_end: f32,
    pub y: f32,
    pub stroke_width: f32,
}

/// Measured spans and overline bars for one line of KiCad rich text.
pub(crate) struct LaidOutRichLine {
    pub spans: Vec<LaidOutSpan>,
    pub overlines: Vec<OverlineBar>,
    pub total_size: egui::Vec2,
    pub top_adjust: f32,
}

/// Screen-space geometry of one laid-out line after alignment and rotation.
pub(crate) struct PlacedRichLine {
    pub spans: Vec<(Pos2, Arc<egui::Galley>)>,
    pub overlines: Vec<([Pos2; 2], f32)>,
    pub angle: f32,
}

/// Shape one line of KiCad rich text (`~{...}`, `_{...}`, `^{...}`) at base
/// font size `size` (px), returning exact glyph advances and vector overline
/// bar coordinates in unrotated line-local screen pixels (y down).
pub(crate) fn layout_rich_line(
    painter: &Painter,
    text: &str,
    size: f32,
    color: Color32,
) -> Option<LaidOutRichLine> {
    if text.is_empty() {
        return None;
    }
    if !has_rich_text_markup(text) {
        let galley = painter.layout_no_wrap(text.to_owned(), type_face::medium(size), color);
        let total_size = galley.size();
        let top_adjust = above_line_box(&galley);
        return Some(LaidOutRichLine {
            spans: vec![LaidOutSpan {
                galley,
                x_start: 0.0,
                x_end: total_size.x,
                y_offset: 0.0,
                overline: false,
            }],
            overlines: Vec::new(),
            total_size,
            top_adjust,
        });
    }
    let parsed = parse_rich_text(text);
    if parsed.is_empty() {
        return None;
    }
    let ref_galley = painter.layout_no_wrap("H".to_owned(), type_face::medium(size), color);
    let line_h = ref_galley.size().y;
    let top_adjust = above_line_box(&ref_galley);
    let cap_px = size * CAP_HEIGHT;
    let (cap_top, baseline, cap_h) =
        if ref_galley.mesh_bounds.is_positive() && ref_galley.mesh_bounds.height() > 0.5 {
            let ct = ref_galley.mesh_bounds.top();
            let bl = ref_galley.mesh_bounds.bottom();
            (ct, bl, (bl - ct).max(cap_px * 0.5))
        } else {
            let ct = (line_h - cap_px) * 0.5;
            (ct, ct + cap_px, cap_px)
        };
    let has_scripts = parsed.iter().any(|s| s.script != TextScript::Normal);
    let script_size = (size * SCRIPT_SCALE as f32).max(1.0);
    let (sub_cap_top, sub_baseline) = if has_scripts {
        let sub_ref = painter.layout_no_wrap("H".to_owned(), type_face::medium(script_size), color);
        let sub_line_h = sub_ref.size().y;
        let sub_cap_px = script_size * CAP_HEIGHT;
        if sub_ref.mesh_bounds.is_positive() && sub_ref.mesh_bounds.height() > 0.5 {
            (sub_ref.mesh_bounds.top(), sub_ref.mesh_bounds.bottom())
        } else {
            let ct = (sub_line_h - sub_cap_px) * 0.5;
            (ct, ct + sub_cap_px)
        }
    } else {
        (cap_top, baseline)
    };

    let mut spans = Vec::with_capacity(parsed.len());
    let mut span_tops = Vec::with_capacity(parsed.len());
    let mut cursor_x = 0.0_f32;
    for sp in parsed {
        let span_font = match sp.script {
            TextScript::Normal => type_face::medium(size),
            TextScript::Sub | TextScript::Super => type_face::medium(script_size),
        };
        let galley = painter.layout_no_wrap(sp.text, span_font, color);
        let w = galley.size().x;
        let y_offset = match sp.script {
            TextScript::Normal => 0.0,
            TextScript::Sub => (baseline + SUBSCRIPT_SHIFT_RATIO as f32 * cap_h) - sub_baseline,
            TextScript::Super => (baseline - SUPERSCRIPT_SHIFT_RATIO as f32 * cap_h) - sub_baseline,
        };
        let span_top = match sp.script {
            TextScript::Normal | TextScript::Sub => cap_top,
            TextScript::Super => y_offset + sub_cap_top,
        };
        spans.push(LaidOutSpan {
            galley,
            x_start: cursor_x,
            x_end: cursor_x + w,
            y_offset,
            overline: sp.overline,
        });
        span_tops.push(span_top);
        cursor_x += w;
    }

    // Merge consecutive `overline == true` spans into single crisp bars.
    let mut overlines = Vec::new();
    let stroke_width = (cap_h * OVERLINE_STROKE_RATIO as f32).max(1.0);
    let clearance = OVERLINE_CLEARANCE_RATIO as f32 * cap_h;
    let mut idx = 0usize;
    while idx < spans.len() {
        if !spans[idx].overline {
            idx += 1;
            continue;
        }
        let x_start = spans[idx].x_start;
        let mut x_end = spans[idx].x_end;
        let mut run_top = span_tops[idx];
        idx += 1;
        while idx < spans.len() && spans[idx].overline {
            x_end = spans[idx].x_end;
            run_top = run_top.min(span_tops[idx]);
            idx += 1;
        }
        if x_end > x_start {
            overlines.push(OverlineBar {
                x_start,
                x_end,
                y: run_top - clearance,
                stroke_width,
            });
        }
    }

    Some(LaidOutRichLine {
        spans,
        overlines,
        total_size: egui::vec2(cursor_x, line_h),
        top_adjust,
    })
}

/// Place a laid-out rich-text line at world anchor `line_at` with upright
/// justification and counter-clockwise `rotation_deg`.
pub(crate) fn place_rich_line(
    view: View,
    line_at: Point,
    rotation_deg: f64,
    justify: sparksmith_core::library::Justify,
    layout: LaidOutRichLine,
) -> PlacedRichLine {
    let box_size = layout.total_size;
    let dx = match justify.h {
        HAlign::Left => 0.0,
        HAlign::Center => -box_size.x / 2.0,
        HAlign::Right => -box_size.x,
    };
    let dy = match justify.v {
        VAlign::Top => layout.top_adjust,
        VAlign::Middle => -box_size.y / 2.0,
        VAlign::Bottom => -box_size.y,
    };
    // World counter-clockwise is screen clockwise-negative.
    let angle = -(rotation_deg as f32).to_radians();
    let (s, c) = angle.sin_cos();
    let anchor = view.screen(line_at);
    let to_screen = |lx: f32, ly: f32| anchor + egui::vec2(lx * c - ly * s, lx * s + ly * c);
    let spans = layout
        .spans
        .into_iter()
        .map(|sp| (to_screen(dx + sp.x_start, dy + sp.y_offset), sp.galley))
        .collect();
    let overlines = layout
        .overlines
        .into_iter()
        .map(|bar| {
            (
                [
                    to_screen(dx + bar.x_start, dy + bar.y),
                    to_screen(dx + bar.x_end, dy + bar.y),
                ],
                bar.stroke_width,
            )
        })
        .collect();
    PlacedRichLine {
        spans,
        overlines,
        angle,
    }
}

/// Paint an already laid-out rich-text line horizontally at screen top-left `pos`.
pub(crate) fn paint_rich_inline(
    painter: &Painter,
    pos: Pos2,
    layout: LaidOutRichLine,
    color: Color32,
) {
    for sp in layout.spans {
        painter.galley(pos + egui::vec2(sp.x_start, sp.y_offset), sp.galley, color);
    }
    for bar in layout.overlines {
        painter.line_segment(
            [
                pos + egui::vec2(bar.x_start, bar.y),
                pos + egui::vec2(bar.x_end, bar.y),
            ],
            Stroke::new(bar.stroke_width, color),
        );
    }
}

/// Paint text at its justification anchor, turned upright by the core rule.
/// Each line of a multi-line text goes where the core layout puts it
/// ([`PlacedText::lines`]), so line spacing and justification match the
/// core metric. KiCad rich-text spans (`~{...}`, `_{...}`, `^{...}`) render
/// with scaled sub/superscript baselines and vector overline bars.
pub fn paint_text(painter: &Painter, view: View, text: &PlacedText, color: Color32) {
    let size = text.height as f32 * view.scale / CAP_HEIGHT;
    if text.text.trim().is_empty() || !size.is_finite() || size < MIN_TEXT_PX {
        return;
    }
    let (rotation_deg, lines) = text.lines();
    let justify = text.line_justify();
    for line in lines {
        let Some(layout) = layout_rich_line(painter, line.text, size, color) else {
            continue;
        };
        let placed = place_rich_line(view, line.at, rotation_deg, justify, layout);
        for (pos, galley) in placed.spans {
            painter.add(TextShape::new(pos, galley, color).with_angle(placed.angle));
        }
        for (seg, width) in placed.overlines {
            painter.line_segment(seg, Stroke::new(width, color));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_ui::fonts;

    fn area(points: &[Point], triangles: &[[u32; 3]]) -> f64 {
        triangles
            .iter()
            .map(|[a, b, c]| {
                cross(
                    points[*a as usize],
                    points[*b as usize],
                    points[*c as usize],
                )
                .abs()
                    / 2.0
            })
            .sum()
    }

    #[test]
    fn concave_outlines_triangulate_to_their_area_in_either_winding() {
        // An L of area 3 (three unit squares).
        let mut l = vec![
            [0.0, 0.0],
            [2.0, 0.0],
            [2.0, 1.0],
            [1.0, 1.0],
            [1.0, 2.0],
            [0.0, 2.0],
        ];
        assert!(!is_convex(&l));
        let triangles = ear_clip(&l);
        assert_eq!(triangles.len(), 4);
        assert!((area(&l, &triangles) - 3.0).abs() < 1e-9);
        l.reverse();
        let triangles = ear_clip(&l);
        assert!((area(&l, &triangles) - 3.0).abs() < 1e-9);
        assert!(is_convex(&[[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]]));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn tall_fallback_glyphs_stay_below_a_top_anchor() {
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        fonts::load_system_fonts_in_background(&ctx);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !fonts::system_fonts_ready() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(fonts::system_fonts_ready(), "the search finished");
        fonts::setup_fonts_without_waiting(&ctx, "en");
        crate::test_frame::run(&ctx, Default::default(), |_| {});
        crate::test_frame::run(&ctx, Default::default(), |ui| {
            for (text, size) in [("基板テスト", 40.0), ("Resistor", 40.0)] {
                let galley = ui.painter().layout_no_wrap(
                    text.to_owned(),
                    type_face::medium(size),
                    egui::Color32::BLACK,
                );
                let lowered = above_line_box(&galley);
                assert!(
                    galley.mesh_bounds.top() + lowered >= 0.1 * galley.size().y,
                    "{text}"
                );
                assert_eq!(lowered > 0.0, text != "Resistor", "{text}: {lowered}");
            }
        });
    }

    #[test]
    fn view_maps_millimetres_y_up_and_back() {
        let view = View {
            origin: pos2(100.0, 50.0),
            scale: 4.0,
        };
        assert_eq!(view.screen([2.5, 1.0]), pos2(110.0, 46.0));
        assert_eq!(view.world(pos2(110.0, 46.0)), [2.5, 1.0]);
        assert_eq!(view.width(0.1), 1.0, "at least one pixel");
        assert_eq!(view.width(0.5), 2.0);
    }

    /// Every generated symbol kind resolves and paints: its arcs, solid
    /// arrow heads and body-filled outlines become egui shapes with finite
    /// positions, and its designator and name are drawn.
    #[test]
    fn every_generated_symbol_kind_paints() -> sparksmith_core::Result<()> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        use sparksmith_core::functions::{Direction, TerminalFunctions};
        use sparksmith_core::library::symbol_style::{self, SymbolConventions, SymbolKind};
        use sparksmith_core::library::{ComponentDefinition, Library, Terminal, TerminalClass};
        use sparksmith_core::schematic::{DefinitionUnit, definition_unit};
        use sparksmith_core::{DefinitionId, FunctionId, TerminalId, UnitId};

        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let view = View {
            origin: pos2(200.0, 200.0),
            scale: 12.0,
        };
        let ink = Ink {
            stroke: Color32::BLACK,
            body: Color32::LIGHT_YELLOW,
            text: Color32::DARK_GRAY,
            pin: Color32::BLACK,
            pin_text: Color32::GRAY,
        };
        let library = Library::default();
        for kind in SymbolKind::ALL {
            let Some(count) = kind.terminal_count() else {
                continue;
            };
            let terminals: Vec<TerminalId> = (1..=count as u32).map(TerminalId).collect();
            let symbol = symbol_style::generate(
                kind,
                SymbolConventions::default(),
                DefinitionId(1),
                &terminals,
            )?;
            let component = ComponentDefinition {
                designator_prefix: kind.prefix().to_owned(),
                terminals: terminals
                    .iter()
                    .map(|id| Terminal {
                        id: *id,
                        name: id.to_string(),
                        class: TerminalClass::Electrical(TerminalFunctions::fixed(
                            FunctionId(id.0 + 10),
                            Direction::Passive,
                        )),
                        note: None,
                    })
                    .collect(),
                ..ComponentDefinition::default()
            };
            let placed = definition_unit(
                &library,
                DefinitionUnit {
                    symbol: &symbol,
                    unit: UnitId(1),
                    component: &component,
                    component_name: kind.label(),
                    physical: None,
                },
            )?;
            assert_eq!(placed.pins.len(), count, "{kind:?}");
            assert!(!placed.texts.is_empty(), "{kind:?} texts");
            let output = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
                paint(ui.painter(), view, &placed, ink);
            });
            let painted = output.shapes.len();
            assert!(
                painted >= placed.shapes.len() + placed.pins.len(),
                "{kind:?}: {painted} shapes painted"
            );
            for clipped in &output.shapes {
                let rect = clipped.shape.visual_bounding_rect();
                assert!(
                    !rect.is_positive() || (rect.min.x.is_finite() && rect.max.y.is_finite()),
                    "{kind:?}: {rect:?}"
                );
            }
        }
        Ok(())
    }

    /// A concave comb at the core's point limit, every corner rounded: the
    /// worst outline to flatten and ear-clip.
    fn comb() -> Shape {
        let n = sparksmith_core::library::graphics::MAX_SHAPE_POINTS;
        let teeth = (n - 2) / 4;
        let mut points = vec![[0.0, -5.0]];
        for i in 0..teeth {
            let x = i as f64 * 2.0;
            points.extend([[x, 0.0], [x, 4.0], [x + 1.0, 4.0], [x + 1.0, 0.0]]);
        }
        points.push([teeth as f64 * 2.0, -5.0]);
        let radii = vec![0.2; points.len()];
        Shape::Polygon { points, radii }
    }

    /// Painting reuses the flattened ring and triangles across frames: a
    /// second frame of the same symbol neither flattens nor ear-clips
    /// again. Timings are printed as measurements, not asserted targets.
    #[test]
    fn repaints_reuse_flattened_shapes_and_triangles() {
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let shape = comb();
        let view = View {
            origin: pos2(0.0, 0.0),
            scale: 20.0,
        };
        let mut rings = Vec::new();
        let mut times = Vec::new();
        for _ in 0..3 {
            let start = std::time::Instant::now();
            crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
                // Sixteen occurrences of one symbol share one cached ring.
                for _ in 0..16 {
                    paint_shape(
                        ui.painter(),
                        view,
                        &shape,
                        Some(Color32::WHITE),
                        Some(Stroke::new(1.0, Color32::BLACK)),
                    );
                }
                rings.push(flat(ui.ctx(), &shape, view.scale));
            });
            times.push(start.elapsed());
        }
        let first = &rings[0];
        assert!(first.points.len() > sparksmith_core::library::graphics::MAX_SHAPE_POINTS);
        assert!(!first.convex);
        assert!(first.triangles.get().is_some(), "filled once");
        assert!(Arc::ptr_eq(first, &rings[1]) && Arc::ptr_eq(first, &rings[2]));
        // Another zoom step flattens again; the old one is dropped once a
        // frame passes without it.
        let mut zoomed = None;
        crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            zoomed = Some(flat(ui.ctx(), &shape, view.scale * 4.0));
        });
        assert!(zoomed.is_some_and(|z| !Arc::ptr_eq(first, &z)));
        eprintln!(
            "comb of {} flattened points, 16 copies: cold frame {:?}, warm frames {:?} and {:?}",
            first.points.len(),
            times[0],
            times[1],
            times[2]
        );
    }

    #[test]
    fn rich_text_layout_and_overlines_respect_rotations_and_alignments() {
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let view = View {
            origin: pos2(200.0, 200.0),
            scale: 16.0,
        };
        let size = 1.5_f32 * view.scale / CAP_HEIGHT;
        crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            let painter = ui.painter();

            // 1. Subscript lowers rendered centre, superscript raises rendered centre, ~{V_{CC}} merges into 1 bar.
            let mid_y = |sp: &LaidOutSpan| sp.y_offset + sp.galley.size().y * 0.5;
            let vcc = layout_rich_line(painter, "V_{CC}", size, Color32::BLACK);
            assert!(vcc.is_some());
            if let Some(vcc) = vcc {
                assert_eq!(vcc.spans.len(), 2);
                assert!(vcc.overlines.is_empty());
                assert!(
                    mid_y(&vcc.spans[1]) > mid_y(&vcc.spans[0]),
                    "subscript centre must be lower on screen (larger y)"
                );
            }
            let dplus = layout_rich_line(painter, "D^{+}", size, Color32::BLACK);
            assert!(dplus.is_some());
            if let Some(dplus) = dplus {
                assert_eq!(dplus.spans.len(), 2);
                assert!(
                    mid_y(&dplus.spans[1]) < mid_y(&dplus.spans[0]),
                    "superscript centre must be higher on screen (smaller y)"
                );
            }
            let over_vcc = layout_rich_line(painter, "~{V_{CC}}", size, Color32::BLACK);
            assert!(over_vcc.is_some());
            if let Some(over_vcc) = over_vcc {
                assert_eq!(over_vcc.spans.len(), 2);
                assert_eq!(
                    over_vcc.overlines.len(),
                    1,
                    "contiguous overlined normal + subscript merges into one continuous bar"
                );
                assert!((over_vcc.overlines[0].x_start - 0.0).abs() < 1e-3);
                assert!((over_vcc.overlines[0].x_end - over_vcc.total_size.x).abs() < 1e-3);
            }
            let cs_ss = layout_rich_line(painter, "~{CS}/~{SS}", size, Color32::BLACK);
            assert!(cs_ss.is_some());
            if let Some(cs_ss) = cs_ss {
                assert_eq!(
                    cs_ss.overlines.len(),
                    2,
                    "~{{CS}}/~{{SS}} emits two separate bars"
                );
                assert!(cs_ss.overlines[0].x_end < cs_ss.overlines[1].x_start);
            }

            // 2. Verify R/~{W} across all 4 rotations (0°, 90°, 180°, 270°) and Left/Center/Right.
            for rot in [0.0_f64, 90.0, 180.0, 270.0] {
                for h in [HAlign::Left, HAlign::Center, HAlign::Right] {
                    let pt = PlacedText {
                        graphic: None,
                        text: "R/~{W}".to_owned(),
                        at: [0.0, 0.0],
                        height: 1.5,
                        rotation_deg: rot,
                        justify: sparksmith_core::library::Justify {
                            h,
                            v: VAlign::Middle,
                        },
                        mirrored: false,
                        line_spacing: 1.6,
                    };
                    let (upright_rot, lines) = pt.lines();
                    let line = &lines[0];
                    let layout = layout_rich_line(painter, line.text, size, Color32::BLACK);
                    assert!(layout.is_some());
                    if let Some(layout) = layout {
                        let w_span_width = layout.spans[1].x_end - layout.spans[1].x_start;
                        let placed =
                            place_rich_line(view, line.at, upright_rot, pt.line_justify(), layout);
                        assert_eq!(placed.overlines.len(), 1);
                        let ([a, b], width) = placed.overlines[0];
                        assert!(width >= 1.0);
                        let len = a.distance(b);
                        assert!(
                            (len - w_span_width).abs() < 1e-2,
                            "rot={rot} h={h:?}: bar length {len} must match W span width {w_span_width}"
                        );
                        if (rot - 0.0).abs() < 1e-6 || (rot - 180.0).abs() < 1e-6 {
                            // Horizontal text -> horizontal bar strictly above anchor y=200.
                            assert!((a.y - b.y).abs() < 1e-2, "rot={rot} h={h:?} horizontal bar");
                            assert!(a.y < 200.0, "rot={rot} h={h:?} bar above horizontal centre");
                        } else {
                            // Vertical upright text (90°/270° -> reads bottom-to-top) -> vertical bar left of x=200.
                            assert!((a.x - b.x).abs() < 1e-2, "rot={rot} h={h:?} vertical bar");
                            assert!(a.x < 200.0, "rot={rot} h={h:?} bar above vertical text");
                        }
                    }
                }
            }
        });
    }
}
