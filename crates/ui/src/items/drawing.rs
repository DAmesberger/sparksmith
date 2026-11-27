//! `drawing`: typed shapes (lines, paths, circles, arcs, labels) in the
//! theme's roles, fitted to the room, x to the right and y up. A shape with
//! an id can be chosen: a click on it, or the arrow keys while the drawing
//! has the keyboard, choose it, which the answer names. Shapes sharing an
//! id are chosen together. A plugin names roles, never colours.
use super::{Draw, read, role_ink};
use crate::theme::Tokens;
use egui::{Pos2, Rect, Sense, Stroke, Ui, pos2, vec2};
use serde_json::Value;
use sparksmith_items::{Geometry, ItemAnswer};
use std::collections::BTreeMap;

/// The tallest drawing, in points.
const MAX_HEIGHT: f32 = 360.0;
/// The smallest target a chosen shape offers the pointer, in points.
const TARGET: f32 = 10.0;
/// Segments of a full turn when an arc is drawn.
const ARC_STEPS: f32 = 72.0;

/// The box the shapes lie in, in the drawing's units: its stated size, or
/// the shapes' extent when it states none.
fn extent(drawing: &sparksmith_items::Drawing) -> Option<([f64; 2], [f64; 2])> {
    if drawing.width > 0 && drawing.height > 0 {
        return Some(([0.0, 0.0], [drawing.width as f64, drawing.height as f64]));
    }
    let mut points: Vec<[f64; 2]> = Vec::new();
    for shape in &drawing.shapes {
        let p = |q: &[i64; 2]| [q[0] as f64, q[1] as f64];
        match &shape.draw {
            Geometry::Line { from, to } => points.extend([p(from), p(to)]),
            Geometry::Path { points: list, .. } => points.extend(list.iter().map(p)),
            Geometry::Circle { centre, radius, .. } | Geometry::Arc { centre, radius, .. } => {
                let (c, r) = (p(centre), *radius as f64);
                points.extend([[c[0] - r, c[1] - r], [c[0] + r, c[1] + r]]);
            }
            Geometry::Label { at, .. } => points.push(p(at)),
        }
    }
    let first = *points.first()?;
    Some(points.iter().fold((first, first), |(lo, hi), q| ([lo[0].min(q[0]), lo[1].min(q[1])], [hi[0].max(q[0]), hi[1].max(q[1])])))
}

pub(super) fn show(ui: &mut Ui, draw: &mut Draw<'_, '_>, id: &str, at: &str, data: &Value, suffix: &str) {
    let part = format!("{id}{suffix}");
    if read(data, at).is_null() {
        crate::chat_cards::note(ui, "The drawing is empty");
        return;
    }
    let drawing =
        serde_json::from_value::<sparksmith_items::Drawing>(read(data, at).clone()).map_err(|e| e.to_string()).and_then(|d| d.check().map(|()| d));
    let drawing = match drawing {
        Ok(d) => d,
        Err(why) => {
            crate::chat_cards::note(ui, &format!("The drawing cannot be shown: {why}"));
            return;
        }
    };
    let chosen: Option<String> = draw.state.answer.chosen.get(&part).and_then(|c| c.first().cloned());
    let words = |name: &str| name.to_owned();
    let count = format!("{} shapes", drawing.shapes.len());
    let look = Look { what: "Drawing", count: &count, chosen: chosen.as_deref(), live: draw.live(), large: draw.item.large, words: &words };
    if let Some(name) = paint(ui, &part, &drawing, &look) {
        let mut change = ItemAnswer::default();
        change.chosen.insert(part.clone(), vec![name]);
        draw.change(&part, change);
    }
}

/// How [`paint`] shows a drawing: what it is called and how much it
/// holds ("Chart", "3 rows"), which id is chosen, whether choosing is
/// live, and the accessible words for a shape's id.
pub(super) struct Look<'a> {
    pub what: &'a str,
    pub count: &'a str,
    pub chosen: Option<&'a str>,
    pub live: bool,
    /// Drawn in the item's own larger window: it takes the room there.
    pub large: bool,
    pub words: &'a dyn Fn(&str) -> String,
}

/// Paint `drawing` fitted to the width, its choosable ids as targets with
/// keys and accessible names; the id newly chosen this frame. The one
/// painter of typed shapes: `drawing` and `chart` both draw with it.
pub(super) fn paint(ui: &mut Ui, part: &str, drawing: &sparksmith_items::Drawing, look: &Look<'_>) -> Option<String> {
    let t = Tokens::get();
    let Some((lo, hi)) = extent(drawing) else {
        crate::chat_cards::note(ui, &format!("The {} is empty", look.what.to_lowercase()));
        return None;
    };
    let span = [(hi[0] - lo[0]).max(1.0), (hi[1] - lo[1]).max(1.0)];
    let width = ui.available_width();
    let height = (width * (span[1] / span[0]) as f32).min(super::room(ui, look.large, MAX_HEIGHT));
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    let area = rect.shrink(t.space_8);
    let scale = (f64::from(area.width()) / span[0]).min(f64::from(area.height()) / span[1]);
    let mid = [(lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0];
    let at = |x: f64, y: f64| -> Pos2 { pos2(area.center().x + ((x - mid[0]) * scale) as f32, area.center().y - ((y - mid[1]) * scale) as f32) };
    if look.live {
        super::hold_arrows(ui, &response);
    }
    let painter = ui.painter_at(rect);
    let chosen = look.chosen.map(str::to_owned);
    let live = look.live;
    // Each chosen-able id's screen box, in the drawing's order.
    let mut targets: BTreeMap<&str, Rect> = BTreeMap::new();
    let mut order: Vec<&str> = Vec::new();
    for shape in &drawing.shapes {
        let picked = !shape.id.is_empty() && chosen.as_deref() == Some(shape.id.as_str());
        let covers = paint_shape(&painter, shape, &at, scale, picked);
        if !shape.id.is_empty() {
            let target = targets.entry(shape.id.as_str()).or_insert(Rect::NOTHING);
            *target = target.union(covers);
            if !order.contains(&shape.id.as_str()) {
                order.push(shape.id.as_str());
            }
        }
    }
    if response.has_focus() {
        painter.rect_stroke(rect, t.radius_md, Stroke::new(2.0, t.form_primary), egui::StrokeKind::Inside);
    }
    let summary = match &chosen {
        Some(c) => format!("{}, {}, {} chosen", look.what, look.count, (look.words)(c)),
        None => format!("{}, {}", look.what, look.count),
    };
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Group, live, &summary));
    let mut picked = None;
    for (index, name) in order.iter().enumerate() {
        let Some(target) = targets.get(name) else { continue };
        let target = target.expand2(vec2((TARGET - target.width()).max(0.0) / 2.0, (TARGET - target.height()).max(0.0) / 2.0));
        let one = ui.interact(target, ui.make_persistent_id((part, "shape", index)), Sense::CLICK);
        let selected = chosen.as_deref() == Some(*name);
        let words = (look.words)(name);
        one.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, live, selected, &words));
        if one.clicked() && live {
            picked = Some((*name).to_owned());
            response.request_focus();
        }
    }
    if response.has_focus() && live && !order.is_empty() {
        let step = ui.input(|i| {
            if i.key_pressed(egui::Key::ArrowRight) || i.key_pressed(egui::Key::ArrowDown) {
                1
            } else if i.key_pressed(egui::Key::ArrowLeft) || i.key_pressed(egui::Key::ArrowUp) {
                -1
            } else {
                0
            }
        });
        if step != 0 {
            let now = chosen.as_ref().and_then(|c| order.iter().position(|n| n == c));
            let next = match (now, step) {
                (None, _) => 0,
                (Some(i), 1) => (i + 1) % order.len(),
                (Some(i), _) => (i + order.len() - 1) % order.len(),
            };
            picked = order.get(next).map(|n| (*n).to_owned());
        }
    }
    picked.filter(|n| chosen.as_ref() != Some(n))
}

/// Paint one shape with `at` from the drawing's units to the screen and
/// `scale` screen points per unit; the screen box it covers. The one place
/// a typed shape becomes paint: a drawing, a chart and a canvas's overlay.
pub(super) fn paint_shape(painter: &egui::Painter, shape: &sparksmith_items::Shape, at: &dyn Fn(f64, f64) -> Pos2, scale: f64, picked: bool) -> Rect {
    let t = Tokens::get();
    let point = |q: &[i64; 2]| at(q[0] as f64, q[1] as f64);
    let ink = role_ink(shape.role);
    let stroke = Stroke::new(if picked { 3.0 } else { 1.5 }, ink);
    let covers;
    match &shape.draw {
        Geometry::Line { from, to } => {
            let (a, b) = (point(from), point(to));
            painter.line_segment([a, b], stroke);
            covers = Rect::from_two_pos(a, b);
        }
        Geometry::Path { points, closed, filled } => {
            let list: Vec<Pos2> = points.iter().map(point).collect();
            covers = Rect::from_points(&list);
            if *closed && *filled {
                // Exactly, concave or self-crossing (even-odd), with
                // the triangulation Layout fills copper with.
                let ring: Vec<[f64; 2]> = list.iter().map(|p| [f64::from(p.x), f64::from(p.y)]).collect();
                let (vertices, triangles) = crate::fill::triangulate(&[ring]);
                let fill = ink.gamma_multiply(0.35);
                let mut mesh = egui::Mesh::default();
                for v in &vertices {
                    mesh.colored_vertex(pos2(v[0] as f32, v[1] as f32), fill);
                }
                for [a, b, c] in triangles {
                    mesh.add_triangle(a, b, c);
                }
                painter.add(mesh);
            }
            let path = if *closed { egui::epaint::PathShape::closed_line(list, stroke) } else { egui::epaint::PathShape::line(list, stroke) };
            painter.add(path);
        }
        Geometry::Circle { centre, radius, filled } => {
            let (c, r) = (point(centre), (*radius as f64 * scale) as f32);
            if *filled {
                painter.circle(c, r, ink.gamma_multiply(0.35), stroke);
            } else {
                painter.circle_stroke(c, r, stroke);
            }
            covers = Rect::from_center_size(c, vec2(2.0 * r, 2.0 * r));
        }
        Geometry::Arc { centre, radius, start, sweep } => {
            let steps = ((sweep.unsigned_abs() as f32 / 360_000.0) * ARC_STEPS).ceil().max(2.0) as usize;
            let list: Vec<Pos2> = (0..=steps)
                .map(|i| {
                    let a = ((*start as f64) + (*sweep as f64) * i as f64 / steps as f64) / 1000.0;
                    let (s, c) = a.to_radians().sin_cos();
                    at(centre[0] as f64 + *radius as f64 * c, centre[1] as f64 + *radius as f64 * s)
                })
                .collect();
            covers = Rect::from_points(&list);
            painter.add(egui::epaint::PathShape::line(list, stroke));
        }
        Geometry::Label { at: p, text } => {
            let galley = painter.layout_no_wrap(text.clone(), egui::FontId::proportional(t.font_small), ink);
            let origin = point(p);
            covers = Rect::from_min_size(origin, galley.size());
            painter.galley(origin, galley, ink);
        }
    }
    covers
}
