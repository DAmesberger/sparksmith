//! Schematic printing: a vector PDF with one page per sheet at its paper
//! size, drawn only from `sparksmith_core::schematic::scene::sheet_scene`
//! (page frame and title block, labels, power ports, sheet symbols,
//! furniture, wires, junction dots, no-connect crosses and units), so the
//! print matches the canvas. Black ink on white, through the shared PDF
//! canvas ([`crate::pdf`]). A sheet symbol links to its child sheet's page
//! when that page is printed.
use crate::pdf::{Align, Colour, Document, Font, Page, Stroke};
use crate::persistence::{WriteProtected, atomic_write_over};
use crate::{Error, Result};
use sparksmith_core::geometry::{Point, Shape};
use sparksmith_core::library::{Fill, HAlign, PlacedText};
use sparksmith_core::schematic::scene::{self, Drawing, SheetScene};
use sparksmith_core::schematic::{
    OVERLINE_CLEARANCE_RATIO, OVERLINE_STROKE_RATIO, SCRIPT_SCALE, SUBSCRIPT_SHIFT_RATIO,
    SUPERSCRIPT_SHIFT_RATIO, TextScript, has_rich_text_markup, parse_rich_text,
};
use sparksmith_core::{Project, SheetId};
use std::path::Path;

/// Pages one schematic PDF holds.
pub const MAX_PAGES: usize = 256;
/// Helvetica's cap height per unit of font size (Adobe core-font metrics).
const CAP_HEIGHT: f64 = 0.718;
/// How far curves may stray from their chords, mm.
const CHORD_MM: f64 = 0.02;
/// Thinnest printed stroke, mm.
const MIN_STROKE_MM: f64 = 0.1;
/// Junction dot radius, mm. The no-connect cross is core's
/// `schematic::NO_CONNECT_MM`, as on the canvas.
const DOT_MM: f64 = 0.4;
const WHITE: Colour = Colour::Grey(1.0);

/// Text the WinAnsi canvas can set: Ω (resistance values) is spelled
/// "Ohm"; anything else the encoding lacks prints as `?`.
fn printable(text: &str) -> String {
    text.replace(['\u{3a9}', '\u{2126}'], "Ohm")
}

/// Sheet millimetres (y up, page top-left corner at `top_left`) to page
/// millimetres (y up from the bottom-left corner).
struct Frame {
    height: f64,
    top_left: Point,
}

impl Frame {
    fn of(scene: &SheetScene) -> Self {
        Self {
            height: scene.size[1],
            top_left: scene.top_left,
        }
    }
    fn map(&self, p: Point) -> Point {
        [
            p[0] - self.top_left[0],
            p[1] - self.top_left[1] + self.height,
        ]
    }
}

fn ink(width: f64) -> Stroke {
    Stroke::new(width.max(MIN_STROKE_MM), Colour::BLACK)
}

/// Stroke a shape, filling it first with `fill` when given.
fn shape(page: &mut Page, f: &Frame, shape: &Shape, width: f64, fill: Option<Colour>) {
    let points: Vec<Point> = shape
        .flatten(CHORD_MM)
        .into_iter()
        .map(|p| f.map(p))
        .collect();
    let closed = shape.is_closed();
    if let Some(colour) = fill
        && closed
    {
        page.fill(std::slice::from_ref(&points), colour, false);
    }
    if fill.is_none() || width > 0.0 {
        page.polyline(&points, closed, &ink(width));
    }
}

fn line(page: &mut Page, f: &Frame, a: Point, b: Point) {
    page.line(f.map(a), f.map(b), &ink(scene::LINE_MM));
}

/// One placed text: each line's cap box is centred on its anchor, then
/// aligned horizontally by the text's justification. KiCad rich-text spans
/// (`~{...}`, `_{...}`, `^{...}`) emit plain text at normal/script baselines
/// and exact vector overline bars (`m ... l S`) above every overlined span.
fn text(page: &mut Page, f: &Frame, t: &PlacedText) {
    if t.text.trim().is_empty() || !(t.height.is_finite() && t.height > 0.0) {
        return;
    }
    let size = t.height / CAP_HEIGHT;
    let script_size = size * SCRIPT_SCALE;
    let (rotation_deg, lines) = t.lines();
    let h_align = t.line_justify().h;
    let align = match h_align {
        HAlign::Left => Align::Left,
        HAlign::Center => Align::Centre,
        HAlign::Right => Align::Right,
    };
    let (s, c) = rotation_deg.to_radians().sin_cos();
    let base_y = -t.height / 2.0;
    for l in lines {
        if l.text.is_empty() {
            continue;
        }
        let [ax, ay] = f.map(l.at);
        if !has_rich_text_markup(l.text) {
            let baseline = [ax - base_y * s, ay + base_y * c];
            page.text(
                baseline,
                size,
                &printable(l.text),
                Font::Regular,
                align,
                rotation_deg,
                Colour::BLACK,
            );
            continue;
        }
        let spans = parse_rich_text(l.text);
        if spans.is_empty() {
            continue;
        }
        struct MeasuredSpan {
            text: String,
            x_start: f64,
            x_end: f64,
            overline: bool,
            script: TextScript,
        }
        let mut measured = Vec::with_capacity(spans.len());
        let mut cursor_x = 0.0;
        for sp in spans {
            let clean = printable(&sp.text);
            let span_size = match sp.script {
                TextScript::Normal => size,
                TextScript::Sub | TextScript::Super => script_size,
            };
            let w = crate::pdf::text_width(&clean, span_size);
            measured.push(MeasuredSpan {
                text: clean,
                x_start: cursor_x,
                x_end: cursor_x + w,
                overline: sp.overline,
                script: sp.script,
            });
            cursor_x += w;
        }
        let x0 = match h_align {
            HAlign::Left => 0.0,
            HAlign::Center => -cursor_x / 2.0,
            HAlign::Right => -cursor_x,
        };
        let to_page = |lx: f64, ly: f64| [ax + lx * c - ly * s, ay + lx * s + ly * c];

        // Emit contiguous runs of the same script together so normal text such
        // as `R/~{W}` or `~{CS}/~{SS}` stays a single searchable PDF text run
        // (`(R/W) Tj`, `(CS/SS) Tj`).
        let mut idx = 0usize;
        while idx < measured.len() {
            let script = measured[idx].script;
            let run_x = x0 + measured[idx].x_start;
            let mut run_text = measured[idx].text.clone();
            idx += 1;
            while idx < measured.len() && measured[idx].script == script {
                run_text.push_str(&measured[idx].text);
                idx += 1;
            }
            if run_text.is_empty() {
                continue;
            }
            let (run_size, run_y) = match script {
                TextScript::Normal => (size, base_y),
                TextScript::Sub => (script_size, base_y - SUBSCRIPT_SHIFT_RATIO * t.height),
                TextScript::Super => (script_size, base_y + SUPERSCRIPT_SHIFT_RATIO * t.height),
            };
            page.text(
                to_page(run_x, run_y),
                run_size,
                &run_text,
                Font::Regular,
                Align::Left,
                rotation_deg,
                Colour::BLACK,
            );
        }

        // Emit contiguous overline bars directly above each `overline == true`
        // span run, respecting alignment and rotation.
        let bar_stroke = ink(t.height * OVERLINE_STROKE_RATIO);
        let clearance = OVERLINE_CLEARANCE_RATIO * t.height;
        let mut idx = 0usize;
        while idx < measured.len() {
            if !measured[idx].overline {
                idx += 1;
                continue;
            }
            let span_top = |script: TextScript| match script {
                TextScript::Normal | TextScript::Sub => base_y + t.height,
                TextScript::Super => base_y + (SUPERSCRIPT_SHIFT_RATIO + SCRIPT_SCALE) * t.height,
            };
            let run_x0 = measured[idx].x_start;
            let mut run_x1 = measured[idx].x_end;
            let mut top = span_top(measured[idx].script);
            idx += 1;
            while idx < measured.len() && measured[idx].overline {
                run_x1 = measured[idx].x_end;
                top = top.max(span_top(measured[idx].script));
                idx += 1;
            }
            if run_x1 > run_x0 {
                let bar_y = top + clearance;
                page.line(
                    to_page(x0 + run_x0, bar_y),
                    to_page(x0 + run_x1, bar_y),
                    &bar_stroke,
                );
            }
        }
    }
}

fn drawing(page: &mut Page, f: &Frame, d: &Drawing) {
    for s in &d.strokes {
        shape(
            page,
            f,
            &s.shape,
            s.width,
            s.filled.then_some(Colour::BLACK),
        );
    }
    for t in &d.texts {
        text(page, f, t);
    }
}

/// Draw one sheet onto a page of its paper size.
fn draw(scene: &SheetScene) -> Page {
    let f = Frame::of(scene);
    let mut page = Page::new(scene.size);
    drawing(&mut page, &f, &scene.frame);
    for wire in &scene.wires {
        shape(&mut page, &f, wire, scene::WIRE_MM, None);
    }
    for unit in &scene.units {
        for s in &unit.shapes {
            let fill = match s.fill {
                Fill::None => None,
                Fill::Body => Some(WHITE),
                Fill::Solid => Some(Colour::BLACK),
            };
            shape(&mut page, &f, &s.shape, s.width, fill);
        }
        for pin in &unit.pins {
            line(&mut page, &f, pin.end, pin.line_end);
            for d in &pin.decorations {
                shape(&mut page, &f, d, scene::LINE_MM, None);
            }
            for t in pin.name.iter().chain(&pin.number) {
                text(&mut page, &f, t);
            }
        }
        for t in unit.texts.iter().chain(&unit.fields) {
            text(&mut page, &f, t);
        }
    }
    drawing(&mut page, &f, &scene.items);
    for p in &scene.dots {
        page.disc(f.map(*p), DOT_MM, Colour::BLACK);
    }
    for p in &scene.no_connects {
        let h = sparksmith_core::schematic::NO_CONNECT_MM;
        line(&mut page, &f, [p[0] - h, p[1] - h], [p[0] + h, p[1] + h]);
        line(&mut page, &f, [p[0] - h, p[1] + h], [p[0] + h, p[1] - h]);
    }
    page
}

/// The sheets to print, in page order without repeats; all for an empty
/// selection. An unknown sheet is refused.
type PrintedSheet<'a> = (
    SheetId,
    Option<&'a sparksmith_core::model::sheet::SheetPath>,
);

fn selection<'a>(project: &'a Project, sheets: &[SheetId]) -> Result<Vec<PrintedSheet<'a>>> {
    if let Some(missing) = sheets.iter().find(|s| project.sheet(**s).is_none()) {
        return Err(Error::Invalid(format!(
            "sheet {missing} is not in the project"
        )));
    }
    let pages: Vec<_> = project
        .printed_pages()
        .into_iter()
        .filter(|(s, _)| sheets.is_empty() || sheets.contains(&s.id))
        .map(|(s, path)| (s.id, path))
        .collect();
    if pages.len() > MAX_PAGES {
        return Err(Error::TooLarge(format!(
            "a schematic PDF holds at most {MAX_PAGES} pages"
        )));
    }
    Ok(pages)
}

/// A vector PDF of `sheets` (all for an empty slice), one page per sheet in
/// page order at its paper size.
pub fn schematic_pdf(project: &Project, sheets: &[SheetId]) -> Result<Vec<u8>> {
    let pages = selection(project, sheets)?;
    let mut doc = Document::new();
    doc.title(if project.properties.title.trim().is_empty() {
        &project.name
    } else {
        &project.properties.title
    });
    for (sheet, path) in &pages {
        let scene = scene::sheet_scene_in(project, *sheet, *path);
        let f = Frame::of(&scene);
        let mut page = draw(&scene);
        // A link over each sheet symbol whose child page is printed.
        for symbol in project.sheet_symbols.iter().filter(|s| s.sheet == *sheet) {
            let child = path
                .map_or_else(
                    || sparksmith_core::model::sheet::SheetPath::root(*sheet),
                    |p| p.clone(),
                )
                .child(symbol.id);
            if let Some(target) = pages
                .iter()
                .position(|(s, p)| *s == symbol.child && *p == Some(&child))
            {
                let [x, y] = symbol.position_mm();
                let [w, h] = symbol.size_mm();
                page.link(f.map([x, y - h]), f.map([x + w, y]), target);
            }
        }
        doc.push(page)?;
    }
    doc.finish()
}

/// Write [`schematic_pdf`] to `path` atomically, over a write-protected file
/// as `protected` says; returns the page count.
pub fn export_schematic_pdf(
    project: &Project,
    sheets: &[SheetId],
    path: &Path,
    protected: WriteProtected,
) -> Result<usize> {
    let pages = selection(project, sheets)?.len();
    let bytes = schematic_pdf(project, sheets)?;
    atomic_write_over(path, &bytes, protected)?;
    Ok(pages)
}

#[cfg(test)]
mod tests;
