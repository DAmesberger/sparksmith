//! `chart`: rows as bars, lines or points. `x` names the column along the
//! axis, `y` the columns drawn as series, each in its own theme role, with
//! a legend, the zero line and the extreme values. The chart is built as
//! typed shapes and painted by the drawing's painter ([`super::drawing`]),
//! so it adds no renderer. Choosing a mark (a click, or the arrow keys
//! while the chart has the keyboard) answers its row by its `x` value.
use super::drawing::{Look, paint};
use super::{Draw, read, shown};
use serde_json::Value;
use sparksmith_items::{ChartKind, Drawing, Geometry, ItemAnswer, Role, Shape};

/// The chart's box in the drawing's units: values, then labels.
const WIDTH: i64 = 1000;
const HEIGHT: i64 = 600;
const LEFT: i64 = 110;
const RIGHT: i64 = 20;
const BOTTOM: i64 = 70;
const TOP: i64 = 60;
/// Rows whose `x` is written under the axis; past it the marks name them.
const LABELLED: usize = 24;
/// The series' roles, in order; more series reuse them.
const SERIES: [Role; 5] = [Role::First, Role::Second, Role::Accent, Role::Warn, Role::Ok];

pub(super) struct Spec<'a> {
    pub id: &'a str,
    pub at: &'a str,
    pub kind: ChartKind,
    pub x: &'a str,
    pub y: &'a [String],
}

/// A cell's value as a number: a JSON number, or a decimal as text, which
/// is how an item's data carries one (the host takes only integers as
/// numbers, so `12.4` arrives as `"12.4"`).
fn number_of(value: &Value) -> Option<f64> {
    let v = value.as_f64().or_else(|| value.as_str().and_then(|s| s.trim().parse::<f64>().ok()))?;
    v.is_finite().then_some(v)
}

/// A value as the chart labels it: at most four significant digits.
fn number(v: f64) -> String {
    let text = format!("{v:.4}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text.is_empty() || text == "-" { "0".to_owned() } else { text.to_owned() }
}

pub(super) fn show(ui: &mut egui::Ui, draw: &mut Draw<'_, '_>, spec: &Spec<'_>, data: &Value, suffix: &str) {
    let part = format!("{}{suffix}", spec.id);
    let rows: Vec<&Value> = read(data, spec.at).as_array().into_iter().flatten().take(sparksmith_items::MAX_ROWS).collect();
    if rows.is_empty() || spec.y.is_empty() {
        crate::chat_cards::note(ui, "The chart has no rows");
        return;
    }
    let xs: Vec<String> = rows.iter().map(|r| shown(&r[spec.x])).collect();
    let values: Vec<Vec<Option<f64>>> = spec.y.iter().map(|column| rows.iter().map(|r| number_of(&r[column])).collect()).collect();
    let all = values.iter().flatten().flatten().copied();
    let (lo, hi) = all.fold((0.0_f64, 0.0_f64), |(lo, hi), v| (lo.min(v), hi.max(v)));
    let hi = if hi > lo { hi } else { lo + 1.0 };
    let plot = (HEIGHT - BOTTOM - TOP) as f64;
    let y_of = |v: f64| BOTTOM + ((v - lo) / (hi - lo) * plot).round() as i64;
    let n = rows.len() as i64;
    let slot = ((WIDTH - LEFT - RIGHT) / n).max(1);
    let centre = |i: usize| LEFT + slot * i as i64 + slot / 2;
    let mark = |i: usize| format!("row-{i}");
    let mut shapes = Vec::new();
    let mut add = |draw: Geometry, role: Role, id: String| shapes.push(Shape { draw, role, id });
    // The axes: the zero line across, the value axis up the left.
    let zero = y_of(0.0);
    add(Geometry::Line { from: [LEFT, zero], to: [WIDTH - RIGHT, zero] }, Role::Muted, String::new());
    add(Geometry::Line { from: [LEFT, BOTTOM], to: [LEFT, HEIGHT - TOP] }, Role::Muted, String::new());
    for v in [lo, hi] {
        add(Geometry::Label { at: [0, y_of(v) + 15], text: number(v) }, Role::Muted, String::new());
    }
    if rows.len() <= LABELLED {
        for (i, x) in xs.iter().enumerate() {
            let text: String = x.chars().take(12).collect();
            if !text.is_empty() {
                add(Geometry::Label { at: [centre(i) - slot / 3, BOTTOM - 15], text }, Role::Ink, mark(i));
            }
        }
    }
    let m = spec.y.len() as i64;
    for (s, series) in values.iter().enumerate() {
        let role = SERIES[s % SERIES.len()];
        match spec.kind {
            ChartKind::Bar => {
                let width = (slot * 4 / 5 / m).max(1);
                for (i, v) in series.iter().enumerate() {
                    let Some(v) = v else { continue };
                    let x0 = centre(i) - slot * 2 / 5 + width * s as i64;
                    let (a, b) = (zero, y_of(*v));
                    let (a, b) = if a == b { (a, a + 1) } else { (a, b) };
                    let points = vec![[x0, a], [x0 + width, a], [x0 + width, b], [x0, b]];
                    add(Geometry::Path { points, closed: true, filled: true }, role, mark(i));
                }
            }
            ChartKind::Line | ChartKind::Scatter => {
                let points: Vec<[i64; 2]> = series.iter().enumerate().filter_map(|(i, v)| v.map(|v| [centre(i), y_of(v)])).collect();
                if spec.kind == ChartKind::Line && points.len() > 1 {
                    add(Geometry::Path { points: points.clone(), closed: false, filled: false }, role, String::new());
                }
                for (i, v) in series.iter().enumerate() {
                    if let Some(v) = v {
                        add(Geometry::Circle { centre: [centre(i), y_of(*v)], radius: 8, filled: true }, role, mark(i));
                    }
                }
            }
        }
        // The legend: each series' name in its colour.
        let x = LEFT + (WIDTH - LEFT) * s as i64 / m;
        add(Geometry::Label { at: [x, HEIGHT - 10], text: spec.y[s].chars().take(24).collect() }, role, String::new());
    }
    let drawing = Drawing { width: WIDTH, height: HEIGHT, shapes };
    let chosen: Option<String> = draw.state.answer.chosen.get(&part).and_then(|c| c.first().cloned());
    let chosen_mark = chosen.as_ref().and_then(|c| xs.iter().position(|x| x == c)).map(mark);
    // A mark's accessible words: its row's x and every series' value.
    let words = |id: &str| -> String {
        let Some(i) = id.strip_prefix("row-").and_then(|i| i.parse::<usize>().ok()) else {
            return id.to_owned();
        };
        let cells: Vec<String> = spec
            .y
            .iter()
            .zip(&values)
            .map(|(name, series)| format!("{name} {}", series.get(i).copied().flatten().map_or_else(|| "none".to_owned(), number)))
            .collect();
        format!("{}: {}", xs.get(i).map_or("", String::as_str), cells.join(", "))
    };
    let count = match rows.len() {
        1 => "1 row".to_owned(),
        n => format!("{n} rows"),
    };
    let look = Look { what: "Chart", count: &count, chosen: chosen_mark.as_deref(), live: draw.live(), large: draw.item.large, words: &words };
    let picked = paint(ui, &part, &drawing, &look);
    let row = picked.and_then(|id| id.strip_prefix("row-").and_then(|i| i.parse::<usize>().ok())).and_then(|i| xs.get(i).cloned());
    if let Some(x) = row.filter(|x| chosen.as_ref() != Some(x)) {
        let mut change = ItemAnswer::default();
        change.chosen.insert(part.clone(), vec![x]);
        draw.change(&part, change);
    }
}
