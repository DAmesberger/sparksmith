//! The marking layout: where each item of a spec sits in the marking area.
//!
//! Text lines (templates and codes) stack top to bottom in item order,
//! centred vertically in the area minus its margin and minus the room
//! polarity marks take at the ends. Lines without an explicit height share
//! one auto-fitted height, at most the spec's text height
//! ([`MarkingSpec::text_height_mm`], [`MAX_AUTO_TEXT_HEIGHT_MM`] by default). A line that
//! does not fit at the minimum legible height is dropped from the end with
//! a `marking.does_not_fit` finding; text never shrinks below the minimum.
use super::codes;
use super::template::{self, Missing};
use super::{
    AREA_MARGIN, Align, Anchor, Chart, LINE_GAP, LaidElement, LaidText, MAX_RENDERED_LINE,
    MarkingInputs, MarkingItem, MarkingLayout, MarkingSpec, PolarityMark, TEXT_ADVANCE, positive,
};
use crate::diagnostics::FindingCode;
use crate::diagnostics::{Error, Finding, Result};
use crate::quantity::format_number;
use crate::units::Nm;
use std::collections::BTreeMap;

/// The tallest auto-fitted text, mm: typical package top marks are 0.5–1.2
/// mm tall (an estimate, data rather than a rule), so large bodies do not
/// get poster-sized marks.
pub const MAX_AUTO_TEXT_HEIGHT_MM: f64 = 1.2;

struct Line {
    text: String,
    height: Option<f64>,
    align: Align,
}

struct Context<'a> {
    inputs: &'a MarkingInputs,
    findings: Vec<Finding>,
    area: [f64; 2],
    min_height: f64,
    /// The tallest an auto-fitted line is set ([`MarkingSpec::text_height_mm`]).
    text_height: f64,
}

impl Context<'_> {
    fn note(&mut self, code: FindingCode, message: String) {
        let message = if self.inputs.designator.is_empty() {
            format!("{message}; nothing is drawn.")
        } else {
            format!("{}: {message}; nothing is drawn.", self.inputs.designator)
        };
        self.findings.push(Finding::new(code, message, Vec::new()));
    }
    /// Two drawn items overlap (`marking.overlap`): both are drawn, one
    /// over the other, so the marking may not read as meant.
    fn overlap(&mut self, a: &str, b: &str) {
        let message =
            format!("{a} overlaps {b}; move one (At, Offset) or enlarge the marking area");
        let message = if self.inputs.designator.is_empty() {
            format!("{message}.")
        } else {
            format!("{}: {message}.", self.inputs.designator)
        };
        self.findings.push(Finding::new(
            FindingCode::MarkingOverlap,
            message,
            Vec::new(),
        ));
    }
    fn unrepresentable(&mut self, message: String) {
        self.note(FindingCode::MarkingUnrepresentable, message);
    }
    fn does_not_fit(&mut self, what: &str) {
        let [w, h] = self.area;
        let message = format!(
            "{what} does not fit the {} × {} mm marking area at {} mm",
            format_number(w),
            format_number(h),
            format_number(self.min_height)
        );
        self.note(FindingCode::MarkingDoesNotFit, message);
    }
}

fn width(text: &str, height: f64) -> f64 {
    text.chars().count() as f64 * TEXT_ADVANCE * height
}

/// The flow rectangle: [x0, x1, y0, y1].
type Rect = [f64; 4];

/// Default Pin-1 corner in chart coordinates: `-x, -y` (IPC-7351B / JEDEC
/// counter-clockwise leaded packages such as SOT-23, SOIC, QFP, QFN, DIP).
const DEFAULT_PIN1_CORNER: [f64; 2] = [-1.0, -1.0];

/// A polarity mark's size and centre.
fn polarity(
    mark: PolarityMark,
    at: Anchor,
    area: [f64; 2],
    margin: f64,
    pin1_corner: [f64; 2],
) -> ([f64; 2], [f64; 2]) {
    let [w, h] = area;
    let size = match mark {
        PolarityMark::Dot => {
            let d = 0.2 * w.min(h);
            [d, d]
        }
        PolarityMark::Bar => [0.1 * w, h - 2.0 * margin],
        PolarityMark::Band | PolarityMark::Stripe => [0.15 * w, h],
    };
    // A band sits on the body edge; the others keep the margin.
    let inset = if matches!(mark, PolarityMark::Band | PolarityMark::Stripe) {
        0.0
    } else {
        margin
    };
    let [sx, sy] = pin1_corner;
    let start = -w / 2.0 + inset + size[0] / 2.0;
    let pin1_x = sx * (w / 2.0 - inset - size[0] / 2.0);
    let pin1_y = sy * (h / 2.0 - margin - size[1] / 2.0);
    let centre = match (mark, at) {
        (_, Anchor::Centre) => [0.0, 0.0],
        (PolarityMark::Dot, Anchor::Pin1Corner) => [pin1_x, pin1_y],
        (_, Anchor::Pin1Corner) => [pin1_x, 0.0],
        (_, Anchor::Start) => [start, 0.0],
        (_, Anchor::End) => [-start, 0.0],
    };
    (size, centre)
}

/// Narrow the text's flow rectangle past a mark anchored at a side (a
/// centred one leaves it; text may run over it).
fn shrink(rect: &mut Rect, at: Anchor, origin: [f64; 2], size: [f64; 2], margin: f64) {
    match at {
        Anchor::Centre => {}
        Anchor::End => rect[1] = rect[1].min(origin[0] - size[0] / 2.0 - margin),
        Anchor::Start => {
            rect[0] = rect[0].max(origin[0] + size[0] / 2.0 + margin);
        }
        Anchor::Pin1Corner => {
            if origin[0] >= 0.0 {
                rect[1] = rect[1].min(origin[0] - size[0] / 2.0 - margin);
            } else {
                rect[0] = rect[0].max(origin[0] + size[0] / 2.0 + margin);
            }
        }
    }
}

/// The symbol of a 2D code item and its module size, or nothing with a
/// finding.
fn code2d(
    cx: &mut Context<'_>,
    symbology: super::Symbology,
    payload: &str,
    size_mm: f64,
    ecc: super::Ecc,
) -> Option<(super::Symbol, f64)> {
    let rendered = template::parse(payload)
        .map_err(|problem| Missing::Value(format!("the payload \"{payload}\" has {problem}")))
        .and_then(|pieces| template::render(&pieces, cx.inputs));
    let text = match rendered {
        Ok(text) => text,
        Err(Missing::Value(message) | Missing::Code(message)) => {
            cx.unrepresentable(message);
            return None;
        }
    };
    let symbol = match super::matrix::encode(symbology, &text, ecc) {
        Ok(symbol) => symbol,
        Err(message) => {
            cx.unrepresentable(message);
            return None;
        }
    };
    let module = size_mm / f64::from(symbol.size.max(1));
    if !(module.is_finite() && module >= super::matrix::MIN_MODULE_MM) {
        cx.unrepresentable(format!(
            "a {size_mm} mm code of {} modules has modules under {} mm",
            symbol.size,
            super::matrix::MIN_MODULE_MM
        ));
        return None;
    }
    Some((symbol, module))
}

/// An electrolytic's text lines from its values: the capacitance in µF
/// and the rated voltage. Whether the values are there for a stripe too.
fn electrolytic(
    cx: &mut Context<'_>,
    capacitance: crate::ids::DefinitionId,
    voltage: Option<crate::ids::DefinitionId>,
) -> (Vec<Line>, bool) {
    let value = |cx: &mut Context<'_>, id, what: &str| -> Option<f64> {
        match cx.inputs.fields.get(&id).cloned() {
            Some((_, Some(si))) if si.is_finite() && si > 0.0 => Some(si),
            Some((text, _)) => {
                cx.unrepresentable(format!("{text} is not a {what}"));
                None
            }
            None => {
                cx.unrepresentable(format!("{} has no {what}", cx.inputs.field_label(id)));
                None
            }
        }
    };
    let Some(farads) = value(cx, capacitance, "capacitance") else {
        return (Vec::new(), false);
    };
    let mut lines = vec![Line {
        text: format!("{}µF", format_number(farads * 1e6)),
        height: None,
        align: Align::Centre,
    }];
    if let Some(volts) = voltage.and_then(|v| value(cx, v, "voltage")) {
        lines.push(Line {
            text: format!("{}V", format_number(volts)),
            height: None,
            align: Align::Centre,
        });
    }
    (lines, true)
}

/// Share of a full turn an electrolytic's negative stripe spans (est.:
/// sleeves print it over a fifth to a quarter of the circumference).
pub const STRIPE_TURN_SHARE: f64 = 0.22;

/// An electrolytic's negative stripe on the negative lead's side: at
/// angle 0 of a sleeve wrapped round its axis (where the anchor's zero
/// direction faces lead 2), as a band at the +x end of an axial chart, or
/// at the +x end of a flat area. The text's rectangle keeps clear of it.
fn stripe_element(
    cx: &mut Context<'_>,
    out: &mut MarkingLayout,
    rect: &mut Rect,
    area: [f64; 2],
    margin: f64,
) {
    let [w, h] = area;
    let tau = std::f64::consts::TAU;
    match cx.inputs.chart {
        Chart::Wrap {
            radius_mm,
            centre,
            span,
            along_u: false,
        } => {
            let width = (STRIPE_TURN_SHARE * tau * radius_mm).min(w / 2.0);
            // The arc from the layout centre to angle 0, within half a turn.
            let d = (-centre + std::f64::consts::PI).rem_euclid(tau) - std::f64::consts::PI;
            let u0 = d * radius_mm;
            let full = span >= tau - 1e-9;
            if !full && u0.abs() + width / 2.0 > w / 2.0 + 1e-9 {
                cx.unrepresentable(
                    "the wrap does not reach the negative lead's side for the stripe".into(),
                );
                return;
            }
            out.elements.push(LaidElement::Polarity {
                mark: PolarityMark::Stripe,
                origin: [u0, 0.0],
                size_mm: [width, h],
            });
            // The text goes in the widest stretch beside the stripe; on a
            // full turn that is the far side, centred opposite it.
            let half = if full {
                (w - width) / 2.0 - margin
            } else {
                0.0
            };
            if full {
                let mut c = u0 + w / 2.0;
                if c > w / 2.0 {
                    c -= w;
                }
                rect[0] = c - half;
                rect[1] = c + half;
            } else {
                let left = (u0 - width / 2.0 - margin) - rect[0];
                let right = rect[1] - (u0 + width / 2.0 + margin);
                if left >= right {
                    rect[1] = rect[0] + left.max(0.0);
                } else {
                    rect[0] = rect[1] - right.max(0.0);
                }
            }
        }
        Chart::Wrap { along_u: true, .. } | Chart::Flat => {
            let (size, origin) = polarity(
                PolarityMark::Stripe,
                Anchor::End,
                area,
                margin,
                DEFAULT_PIN1_CORNER,
            );
            rect[1] = rect[1].min(origin[0] - size[0] / 2.0 - margin);
            out.elements.push(LaidElement::Polarity {
                mark: PolarityMark::Stripe,
                origin,
                size_mm: size,
            });
        }
    }
}

fn anchored(
    at: Anchor,
    size: [f64; 2],
    area: [f64; 2],
    margin: f64,
    pin1_corner: [f64; 2],
) -> [f64; 2] {
    let [sx, sy] = pin1_corner;
    let x = -area[0] / 2.0 + margin + size[0] / 2.0;
    match at {
        Anchor::Centre => [0.0, 0.0],
        Anchor::Pin1Corner => [
            sx * (area[0] / 2.0 - margin - size[0] / 2.0),
            sy * (area[1] / 2.0 - margin - size[1] / 2.0),
        ],
        Anchor::Start => [x, 0.0],
        Anchor::End => [-x, 0.0],
    }
}

/// The lines a text item renders, or nothing with a finding.
fn text_lines(
    cx: &mut Context<'_>,
    template: &str,
    height: Option<f64>,
    align: Align,
) -> Vec<Line> {
    let rendered = template::parse(template)
        .map_err(|problem| Missing::Value(format!("the template \"{template}\" has {problem}")))
        .and_then(|pieces| template::render(&pieces, cx.inputs));
    match rendered {
        Ok(text) => text
            .split('\n')
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| Line {
                text: line.to_string(),
                height,
                align,
            })
            .collect(),
        Err(Missing::Value(message) | Missing::Code(message)) => {
            cx.unrepresentable(message);
            Vec::new()
        }
    }
}

/// The code line of a `Code` item: the first candidate that represents the
/// value and fits `rect` at the minimum height.
fn code_line(
    cx: &mut Context<'_>,
    scheme: &codes::CodeScheme,
    field: crate::ids::DefinitionId,
    rect: Rect,
) -> Option<Line> {
    let Some((text, si)) = cx.inputs.fields.get(&field).cloned() else {
        cx.unrepresentable(format!(
            "{} has no value for its {} code",
            cx.inputs.field_label(field),
            scheme.label()
        ));
        return None;
    };
    let Some(value) = si else {
        cx.unrepresentable(format!("{text} is not a number for a {}", scheme.label()));
        return None;
    };
    if let Some(problem) = scheme.problem() {
        cx.unrepresentable(problem);
        return None;
    }
    let (fit_w, fit_h) = (rect[1] - rect[0], rect[3] - rect[2]);
    let mut representable = None;
    for candidate in scheme.candidates() {
        let code = match codes::encode(candidate, value) {
            Ok(Some(code)) => code,
            Ok(None) => continue,
            Err(error) => {
                cx.unrepresentable(error.to_string());
                return None;
            }
        };
        if width(&code, cx.min_height) <= fit_w && cx.min_height <= fit_h {
            return Some(Line {
                text: code,
                height: None,
                align: Align::Centre,
            });
        }
        representable.get_or_insert(code);
    }
    match representable {
        Some(code) => cx.does_not_fit(&format!("The code \"{code}\"")),
        None => cx.unrepresentable(format!("No {} code for {text}", scheme.label())),
    }
    None
}

/// Drop lines that cannot fit, then return the shared auto height.
fn fit(cx: &mut Context<'_>, lines: &mut Vec<Line>, rect: Rect) -> f64 {
    let (w, h) = (rect[1] - rect[0], rect[3] - rect[2]);
    let gap = LINE_GAP * cx.min_height;
    loop {
        if let Some(index) = lines.iter().position(|l| {
            l.height
                .is_some_and(|lh| lh < cx.min_height || lh > h || width(&l.text, lh) > w)
                || l.text.len() > MAX_RENDERED_LINE
        }) {
            let line = lines.remove(index);
            cx.does_not_fit(&format!("\"{}\"", line.text));
            continue;
        }
        let Some(last) = lines.last() else {
            return 0.0;
        };
        let count = lines.len() as f64;
        let explicit: f64 = lines.iter().filter_map(|l| l.height).sum();
        let auto: Vec<&Line> = lines.iter().filter(|l| l.height.is_none()).collect();
        let free = h - explicit - (count - 1.0) * gap;
        let auto_height = if auto.is_empty() {
            (free >= 0.0).then_some(0.0)
        } else {
            let by_height = free / auto.len() as f64;
            let by_width = auto
                .iter()
                .map(|l| w / (l.text.chars().count().max(1) as f64 * TEXT_ADVANCE))
                .fold(f64::INFINITY, f64::min);
            let height = by_height
                .min(by_width)
                .min(cx.text_height.max(cx.min_height));
            (height >= cx.min_height).then_some(height)
        };
        match auto_height {
            Some(height) => return height,
            None => {
                let text = last.text.clone();
                lines.pop();
                cx.does_not_fit(&format!("\"{text}\""));
            }
        }
    }
}

/// Note each pair of drawn marks (a 2D code, artwork) that overlap one
/// another or the text, at most once per pair of kinds; text lines never
/// overlap each other (they stack).
fn overlaps(cx: &mut Context<'_>, boxes: &[(&'static str, Rect)]) {
    // Touching edges within a rounding allowance do not overlap.
    const EPS: f64 = 1e-6;
    let mut noted = std::collections::BTreeSet::new();
    for (i, (a, ra)) in boxes.iter().enumerate() {
        for (b, rb) in boxes.iter().skip(i + 1) {
            if *a == "the text" && *b == "the text" {
                continue;
            }
            let apart = ra[1] <= rb[0] + EPS
                || rb[1] <= ra[0] + EPS
                || ra[3] <= rb[2] + EPS
                || rb[3] <= ra[2] + EPS;
            if !apart && noted.insert((*a, *b)) {
                let mut first = a.to_string();
                if let Some(c) = first.get(..1) {
                    let upper = c.to_uppercase();
                    first.replace_range(..1, &upper);
                }
                cx.overlap(&first, b);
            }
        }
    }
}

pub(super) fn run(spec: &MarkingSpec, inputs: &MarkingInputs) -> Result<MarkingLayout> {
    // Stored sizes are whole nanometres: finite by type.
    let min_height = spec.min_text_height_mm();
    if !inputs.area_mm.iter().all(|a| a.is_finite()) {
        return Err(Error::Invalid(
            "marking.template: marking sizes must be finite".into(),
        ));
    }
    // The spec's code table, for `{code}`.
    let with_codes;
    let inputs = if spec.codes.is_empty() {
        inputs
    } else {
        with_codes = MarkingInputs {
            codes: spec.codes.clone(),
            ..inputs.clone()
        };
        &with_codes
    };
    let mut cx = Context {
        inputs,
        findings: Vec::new(),
        area: inputs.area_mm,
        min_height,
        text_height: spec.text_height_mm(),
    };
    let mut out = MarkingLayout {
        elements: Vec::new(),
        finish: spec.finish,
        findings: Vec::new(),
        placement: spec.placement.clone(),
        decals: Vec::new(),
    };

    if spec.items.is_empty() {
        return Ok(out);
    }
    if !inputs.area_mm.iter().all(|a| positive(*a)) || !positive(min_height) {
        cx.unrepresentable("the package has no marking area".into());
        out.findings = cx.findings;
        return Ok(out);
    }
    let area = inputs.area_mm;
    let [w, h] = area;
    let margin = AREA_MARGIN * w.min(h);
    let mut rect: Rect = [
        -w / 2.0 + margin,
        w / 2.0 - margin,
        -h / 2.0 + margin,
        h / 2.0 - margin,
    ];

    let pin1_corner = cx.inputs.pin1_corner.unwrap_or(DEFAULT_PIN1_CORNER);

    // Marks that take room first: polarity at the ends.
    for item in &spec.items {
        if let MarkingItem::Polarity { mark, at } = *item {
            let (size, origin) = polarity(mark, at, area, margin, pin1_corner);
            let shrinks =
                at != Anchor::Centre && !(mark == PolarityMark::Dot && at == Anchor::Pin1Corner);
            if shrinks {
                shrink(&mut rect, at, origin, size, margin);
            }
            out.elements.push(LaidElement::Polarity {
                mark,
                origin,
                size_mm: size,
            });
        }
    }

    // Generated marks that take room before the text: an electrolytic's
    // stripe, 2D codes and artwork at a side.
    let mut texts: Vec<Line> = Vec::new();
    // Drawn marks' boxes ([x0, x1, y0, y1]) for the overlap note.
    let mut boxes: Vec<(&'static str, Rect)> = Vec::new();
    let boxed_at = |origin: [f64; 2], size: [f64; 2]| -> Rect {
        [
            origin[0] - size[0] / 2.0,
            origin[0] + size[0] / 2.0,
            origin[1] - size[1] / 2.0,
            origin[1] + size[1] / 2.0,
        ]
    };
    for item in &spec.items {
        match item {
            MarkingItem::Electrolytic {
                capacitance,
                voltage,
                stripe,
            } => {
                let (lines, mark) = electrolytic(&mut cx, capacitance.id, voltage.map(|v| v.id));
                texts.extend(lines);
                if *stripe && mark {
                    stripe_element(&mut cx, &mut out, &mut rect, area, margin);
                }
            }
            MarkingItem::Code2d {
                symbology,
                payload,
                size_nm,
                anchor,
                ecc,
            } => {
                let size_mm = size_nm.to_mm_f64();
                if let Some(element) = code2d(&mut cx, *symbology, &payload.0, size_mm, *ecc) {
                    let (symbol, module) = element;
                    let quiet = f64::from(symbology.quiet_zone()) * module;
                    let boxed = [size_mm + 2.0 * quiet; 2];
                    if boxed[0] > w || boxed[1] > h {
                        cx.does_not_fit("The 2D code with its quiet zone");
                    } else {
                        let origin = anchored(*anchor, boxed, area, 0.0, pin1_corner);
                        shrink(&mut rect, *anchor, origin, boxed, margin);
                        boxes.push(("the 2D code", boxed_at(origin, boxed)));
                        out.elements.push(LaidElement::Matrix {
                            symbol,
                            origin,
                            module_mm: module,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    let mut lines = Vec::new();
    for item in &spec.items {
        match item {
            MarkingItem::Polarity { .. } | MarkingItem::Code2d { .. } => {}
            MarkingItem::Electrolytic { .. } => lines.append(&mut texts),
            MarkingItem::Artwork {
                svg,
                size_nm,
                anchor,
                ..
            } => {
                let size_mm = size_nm.map(Nm::to_mm_f64);
                if size_mm[0] > w - 2.0 * margin || size_mm[1] > h - 2.0 * margin {
                    cx.does_not_fit("The artwork");
                } else {
                    let origin = anchored(*anchor, size_mm, area, margin, pin1_corner);
                    shrink(&mut rect, *anchor, origin, size_mm, margin);
                    boxes.push(("the artwork", boxed_at(origin, size_mm)));
                    out.elements.push(LaidElement::Artwork {
                        svg: *svg,
                        origin,
                        size_mm,
                        bound: BTreeMap::new(),
                    });
                }
            }

            MarkingItem::Bands { value, tolerance } => {
                let value_si = inputs.fields.get(&value.id).and_then(|(_, si)| *si);
                let tolerance_si =
                    tolerance.map(|t| inputs.fields.get(&t.id).and_then(|(_, si)| *si));
                let shown = inputs
                    .fields
                    .get(&value.id)
                    .map_or_else(|| "the value".to_string(), |(text, _)| text.clone());
                let colours = match (value_si, tolerance_si) {
                    (None, _) => None,
                    (Some(_), Some(None)) => None,
                    (Some(v), t) => codes::bands(v, t.flatten())?,
                };
                match colours {
                    Some(colours) => {
                        let pitch = (w - 2.0 * margin) / (colours.len() as f64 + 1.0);
                        out.elements.push(LaidElement::Bands {
                            colours,
                            pitch_mm: pitch,
                        });
                    }
                    None => cx.unrepresentable(format!("No colour bands for {shown}")),
                }
            }
            MarkingItem::Text {
                template,
                height_nm,
                align,
            } => lines.extend(text_lines(
                &mut cx,
                &template.0,
                height_nm.map(Nm::to_mm_f64),
                *align,
            )),
            MarkingItem::Code { scheme, field } => {
                if let Some(line) = code_line(&mut cx, scheme, field.id, rect) {
                    lines.push(line);
                }
            }
        }
    }

    let auto_height = fit(&mut cx, &mut lines, rect);
    let gap = LINE_GAP * min_height;
    let heights: Vec<f64> = lines
        .iter()
        .map(|l| l.height.unwrap_or(auto_height))
        .collect();
    let stack = heights.iter().sum::<f64>() + gap * (heights.len().saturating_sub(1) as f64);
    let mut top = (rect[2] + rect[3]) / 2.0 + stack / 2.0;
    for (line, height) in lines.into_iter().zip(heights) {
        let line_width = width(&line.text, height);
        let x = match line.align {
            Align::Centre => (rect[0] + rect[1]) / 2.0 - line_width / 2.0,
            Align::Start => rect[0],
            Align::End => rect[1] - line_width,
        };
        let y = top - height;
        boxes.push(("the text", [x, x + line_width, y, y + height]));
        out.elements.push(LaidElement::Text(LaidText {
            text: line.text,
            height_mm: height,
            origin: [x, y],
        }));
        top = y - gap;
    }
    overlaps(&mut cx, &boxes);
    out.findings = cx.findings;
    Ok(out)
}
