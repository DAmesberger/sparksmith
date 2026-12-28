//! Schematic printing: a vector PDF with one page per sheet at its paper
//! size, drawn from `sparksmith_core::schematic::scene` (page frame and title
//! block, labels, power ports, buses, sheet symbols, furniture, wires,
//! junction dots, no-connect crosses and units), so the print matches the
//! canvas. Defaults to a high-contrast colour EDA palette on white paper, with
//! an explicit monochrome black-ink style ([`SchematicPdfStyle::Monochrome`]),
//! through the shared PDF canvas ([`crate::pdf`]). A sheet symbol links to its
//! child sheet's page when that page is printed.
use crate::pdf::{Align, Colour, Document, Font, Page, Stroke};
use crate::persistence::{WriteProtected, atomic_write_over};
use crate::{Error, Result};
use sparksmith_core::geometry::{Point, Shape};
use sparksmith_core::instances;
use sparksmith_core::library::{Fill, HAlign, Item, PlacedText, TextContent};
use sparksmith_core::model::LabelKind;
use sparksmith_core::schematic::PlacedUnit;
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

/// Colour style for schematic PDF export.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SchematicPdfStyle {
    /// High-contrast EDA colour palette on white paper (default).
    #[default]
    Color,
    /// Traditional black ink on white paper.
    Monochrome,
}

#[derive(Clone, Copy)]
struct Palette {
    frame: Colour,
    note: Colour,
    wire: Colour,
    dot: Colour,
    bus: Colour,
    bus_badge_fill: Option<Colour>,
    symbol_stroke: Colour,
    symbol_body_fill: Colour,
    symbol_solid_fill: Colour,
    pin_stroke: Colour,
    pin_text: Colour,
    refdes_text: Colour,
    refdes_font: Font,
    value_text: Colour,
    symbol_literal_text: Colour,
    power: Colour,
    label_stroke: Colour,
    label_fill: Option<Colour>,
    label_text: Colour,
    no_connect: Colour,
    sheet_stroke: Colour,
    sheet_fill: Option<Colour>,
    sheet_pin_fill: Option<Colour>,
    sheet_text: Colour,
}

impl Palette {
    const fn of(style: SchematicPdfStyle) -> Self {
        match style {
            SchematicPdfStyle::Color => Self {
                frame: Colour::Rgb(0.18, 0.20, 0.24),
                note: Colour::Rgb(0.18, 0.20, 0.24),
                wire: Colour::Rgb(0.00, 0.48, 0.20),
                dot: Colour::Rgb(0.00, 0.48, 0.20),
                bus: Colour::Rgb(0.08, 0.30, 0.72),
                bus_badge_fill: Some(Colour::Rgb(0.93, 0.96, 1.00)),
                symbol_stroke: Colour::Rgb(0.52, 0.08, 0.08),
                symbol_body_fill: Colour::Rgb(0.996, 0.988, 0.945),
                symbol_solid_fill: Colour::Rgb(0.52, 0.08, 0.08),
                pin_stroke: Colour::Rgb(0.52, 0.08, 0.08),
                pin_text: Colour::Rgb(0.15, 0.18, 0.24),
                refdes_text: Colour::Rgb(0.12, 0.18, 0.46),
                refdes_font: Font::Bold,
                value_text: Colour::Rgb(0.08, 0.36, 0.36),
                symbol_literal_text: Colour::Rgb(0.18, 0.20, 0.24),
                power: Colour::Rgb(0.72, 0.10, 0.14),
                label_stroke: Colour::Rgb(0.12, 0.34, 0.68),
                label_fill: Some(Colour::Rgb(0.93, 0.96, 1.00)),
                label_text: Colour::Rgb(0.08, 0.18, 0.42),
                no_connect: Colour::Rgb(0.78, 0.20, 0.10),
                sheet_stroke: Colour::Rgb(0.12, 0.42, 0.52),
                sheet_fill: Some(Colour::Rgb(0.95, 0.985, 0.99)),
                sheet_pin_fill: Some(Colour::Rgb(0.88, 0.96, 0.98)),
                sheet_text: Colour::Rgb(0.08, 0.30, 0.40),
            },
            SchematicPdfStyle::Monochrome => Self {
                frame: Colour::BLACK,
                note: Colour::BLACK,
                wire: Colour::BLACK,
                dot: Colour::BLACK,
                bus: Colour::BLACK,
                bus_badge_fill: None,
                symbol_stroke: Colour::BLACK,
                symbol_body_fill: WHITE,
                symbol_solid_fill: Colour::BLACK,
                pin_stroke: Colour::BLACK,
                pin_text: Colour::BLACK,
                refdes_text: Colour::BLACK,
                refdes_font: Font::Regular,
                value_text: Colour::BLACK,
                symbol_literal_text: Colour::BLACK,
                power: Colour::BLACK,
                label_stroke: Colour::BLACK,
                label_fill: None,
                label_text: Colour::BLACK,
                no_connect: Colour::BLACK,
                sheet_stroke: Colour::BLACK,
                sheet_fill: None,
                sheet_pin_fill: None,
                sheet_text: Colour::BLACK,
            },
        }
    }
}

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

fn stroke_ink(width: f64, colour: Colour) -> Stroke {
    Stroke::new(width.max(MIN_STROKE_MM), colour)
}

/// Stroke a shape, filling it first with `fill` when given.
fn shape(
    page: &mut Page,
    f: &Frame,
    shape: &Shape,
    width: f64,
    stroke_colour: Colour,
    fill: Option<Colour>,
) {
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
        page.polyline(&points, closed, &stroke_ink(width, stroke_colour));
    }
}

fn line(page: &mut Page, f: &Frame, a: Point, b: Point, colour: Colour) {
    page.line(f.map(a), f.map(b), &stroke_ink(scene::LINE_MM, colour));
}

/// One placed text: each line's cap box is centred on its anchor, then
/// aligned horizontally by the text's justification. KiCad rich-text spans
/// (`~{...}`, `_{...}`, `^{...}`) emit plain text at normal/script baselines
/// and exact vector overline bars (`m ... l S`) above every overlined span.
fn text(page: &mut Page, f: &Frame, t: &PlacedText, font: Font, colour: Colour) {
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
                font,
                align,
                rotation_deg,
                colour,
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
                font,
                Align::Left,
                rotation_deg,
                colour,
            );
        }

        // Emit contiguous overline bars directly above each `overline == true`
        // span run, respecting alignment and rotation.
        let bar_stroke = stroke_ink(t.height * OVERLINE_STROKE_RATIO, colour);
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

fn drawing(
    page: &mut Page,
    f: &Frame,
    d: &Drawing,
    stroke_colour: Colour,
    text_colour: Colour,
    closed_fill: Option<Colour>,
) {
    for s in &d.strokes {
        let fill = if s.filled {
            Some(stroke_colour)
        } else if s.shape.is_closed() {
            closed_fill
        } else {
            None
        };
        shape(page, f, &s.shape, s.width, stroke_colour, fill);
    }
    for t in &d.texts {
        text(page, f, t, Font::Regular, text_colour);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnitTextRole {
    Refdes,
    Value,
    Literal,
}

fn unit_text_role(
    symbol_unit: Option<&sparksmith_core::library::Unit>,
    t: &PlacedText,
) -> UnitTextRole {
    let Some(sym_unit) = symbol_unit else {
        return UnitTextRole::Literal;
    };
    let Some(graphic_id) = t.graphic else {
        return UnitTextRole::Literal;
    };
    let Some(graphic) = sym_unit.graphics.iter().find(|g| g.id == graphic_id) else {
        return UnitTextRole::Literal;
    };
    match &graphic.item {
        Item::Text(gt) => match gt.content {
            TextContent::Designator => UnitTextRole::Refdes,
            TextContent::ComponentName | TextContent::Field(_) => UnitTextRole::Value,
            TextContent::Literal(_) | TextContent::UnitLabel => UnitTextRole::Literal,
        },
        Item::Shape { .. } => UnitTextRole::Literal,
    }
}

fn resolve_symbol_unit<'a>(
    project: &'a Project,
    unit: &PlacedUnit,
) -> Option<&'a sparksmith_core::library::Unit> {
    let occ_id = unit.occurrence?;
    let occ = project.occurrence(occ_id)?;
    let inst = project.drawing_instance(occ.instance)?;
    let resolved = instances::resolve(&project.library, inst).ok()?;
    resolved.symbol.definition.unit(occ.unit)
}

fn is_leader_wire(width: f64) -> bool {
    (width - scene::WIRE_MM).abs() < 1e-6
}

/// Draw one sheet onto a page of its paper size using `palette`.
fn draw(
    project: &Project,
    sheet: SheetId,
    path: Option<&sparksmith_core::model::sheet::SheetPath>,
    scene: &SheetScene,
    palette: &Palette,
) -> Page {
    let f = Frame::of(scene);
    let mut page = Page::new(scene.size);

    // 1. Page frame & title block.
    drawing(
        &mut page,
        &f,
        &scene.frame,
        palette.frame,
        palette.frame,
        None,
    );

    // 2. Hierarchical sheet symbols & sheet pins.
    for symbol in project.sheet_symbols.iter().filter(|s| s.sheet == sheet) {
        let d = scene::sheet_symbol_in(project, symbol, path);
        for (idx, s) in d.strokes.iter().enumerate() {
            let fill = if s.filled {
                Some(palette.sheet_stroke)
            } else if idx == 0 {
                palette.sheet_fill
            } else if s.shape.is_closed() {
                palette.sheet_pin_fill
            } else {
                None
            };
            shape(&mut page, &f, &s.shape, s.width, palette.sheet_stroke, fill);
        }
        for t in &d.texts {
            text(&mut page, &f, t, Font::Regular, palette.sheet_text);
        }
    }

    // 3. Engineering notes, lines, and rectangles.
    for d in project.drawings.iter().filter(|d| d.sheet == sheet) {
        let drawn = scene::item(&d.item);
        drawing(&mut page, &f, &drawn, palette.note, palette.note, None);
    }

    // 4. Buses & 45-degree bus entries.
    for b in project.buses.iter().filter(|b| b.sheet == sheet) {
        let drawn = scene::bus(b);
        drawing(
            &mut page,
            &f,
            &drawn,
            palette.bus,
            palette.bus,
            palette.bus_badge_fill,
        );
    }
    for e in project.bus_entries.iter().filter(|e| e.sheet == sheet) {
        let drawn = scene::bus_entry(e);
        drawing(&mut page, &f, &drawn, palette.bus, palette.bus, None);
    }

    // 5. Signal wires.
    for wire in &scene.wires {
        shape(&mut page, &f, wire, scene::WIRE_MM, palette.wire, None);
    }

    // 6. Placed component units (bodies, pins, pin names/numbers, refdes, values).
    for unit in &scene.units {
        for s in &unit.shapes {
            let fill = match s.fill {
                Fill::None => None,
                Fill::Body => Some(palette.symbol_body_fill),
                Fill::Solid => Some(palette.symbol_solid_fill),
            };
            shape(
                &mut page,
                &f,
                &s.shape,
                s.width,
                palette.symbol_stroke,
                fill,
            );
        }
        for pin in &unit.pins {
            line(&mut page, &f, pin.end, pin.line_end, palette.pin_stroke);
            for d in &pin.decorations {
                shape(&mut page, &f, d, scene::LINE_MM, palette.pin_stroke, None);
            }
            for t in pin.name.iter().chain(&pin.number) {
                text(&mut page, &f, t, Font::Regular, palette.pin_text);
            }
        }
        let sym_unit = resolve_symbol_unit(project, unit);
        for t in &unit.texts {
            let (font, colour) = match unit_text_role(sym_unit, t) {
                UnitTextRole::Refdes => (palette.refdes_font, palette.refdes_text),
                UnitTextRole::Value => (Font::Regular, palette.value_text),
                UnitTextRole::Literal => (Font::Regular, palette.symbol_literal_text),
            };
            text(&mut page, &f, t, font, colour);
        }
        for t in &unit.fields {
            text(&mut page, &f, t, Font::Regular, palette.value_text);
        }
    }

    // 7. Power ports & net-label pills (Local / Global / Hierarchical).
    for (id, d) in scene::labels_on(project, sheet, &scene.units) {
        let is_power = project
            .label(id)
            .is_some_and(|l| matches!(l.kind, LabelKind::Power { .. }));
        if is_power {
            for s in &d.strokes {
                if is_leader_wire(s.width) && !s.filled {
                    shape(&mut page, &f, &s.shape, s.width, palette.wire, None);
                } else {
                    shape(
                        &mut page,
                        &f,
                        &s.shape,
                        s.width,
                        palette.power,
                        s.filled.then_some(palette.power),
                    );
                }
            }
            for t in &d.texts {
                text(&mut page, &f, t, Font::Regular, palette.power);
            }
        } else {
            for s in &d.strokes {
                if is_leader_wire(s.width) && !s.filled {
                    shape(&mut page, &f, &s.shape, s.width, palette.wire, None);
                } else {
                    let fill = if s.filled {
                        Some(palette.label_stroke)
                    } else if s.shape.is_closed() {
                        palette.label_fill
                    } else {
                        None
                    };
                    shape(&mut page, &f, &s.shape, s.width, palette.label_stroke, fill);
                }
            }
            for t in &d.texts {
                text(&mut page, &f, t, Font::Regular, palette.label_text);
            }
        }
    }

    // 8. Junction dots.
    for p in &scene.dots {
        page.disc(f.map(*p), DOT_MM, palette.dot);
    }

    // 9. No-connect crosses.
    for p in &scene.no_connects {
        let h = sparksmith_core::schematic::NO_CONNECT_MM;
        line(
            &mut page,
            &f,
            [p[0] - h, p[1] - h],
            [p[0] + h, p[1] + h],
            palette.no_connect,
        );
        line(
            &mut page,
            &f,
            [p[0] - h, p[1] + h],
            [p[0] + h, p[1] - h],
            palette.no_connect,
        );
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
/// page order at its paper size, using the default colour EDA palette.
pub fn schematic_pdf(project: &Project, sheets: &[SheetId]) -> Result<Vec<u8>> {
    schematic_pdf_with_style(project, sheets, SchematicPdfStyle::Color)
}

/// A vector PDF of `sheets` (all for an empty slice) rendered with `style`.
pub fn schematic_pdf_with_style(
    project: &Project,
    sheets: &[SheetId],
    style: SchematicPdfStyle,
) -> Result<Vec<u8>> {
    let pages = selection(project, sheets)?;
    let palette = Palette::of(style);
    let mut doc = Document::new();
    doc.title(if project.properties.title.trim().is_empty() {
        &project.name
    } else {
        &project.properties.title
    });
    for (sheet, path) in &pages {
        let scene = scene::sheet_scene_in(project, *sheet, *path);
        let f = Frame::of(&scene);
        let mut page = draw(project, *sheet, *path, &scene, &palette);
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
    export_schematic_pdf_with_style(project, sheets, path, protected, SchematicPdfStyle::Color)
}

/// Write [`schematic_pdf_with_style`] to `path` atomically, over a
/// write-protected file as `protected` says; returns the page count.
pub fn export_schematic_pdf_with_style(
    project: &Project,
    sheets: &[SheetId],
    path: &Path,
    protected: WriteProtected,
    style: SchematicPdfStyle,
) -> Result<usize> {
    let pages = selection(project, sheets)?.len();
    let bytes = schematic_pdf_with_style(project, sheets, style)?;
    atomic_write_over(path, &bytes, protected)?;
    Ok(pages)
}

#[cfg(test)]
mod tests;
