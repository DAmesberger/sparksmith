//! Pure-Rust 2D schematic sheet PNG renderer.
//!
//! Renders the active schematic sheet directly from
//! `sparksmith_core::schematic::scene::sheet_scene_in` onto an offscreen RGBA
//! canvas with EDA colour coding and crisp bitmap labels — requiring no GPU,
//! display server, or interactive window.
use super::SchematicSnapshotOutput;
use crate::{Error, Result};
use sparksmith_core::geometry::{Point, Shape};
use sparksmith_core::library::{Fill, HAlign, Justify, VAlign};
use sparksmith_core::model::LabelKind;
use sparksmith_core::model::sheet::SheetPath;
use sparksmith_core::schematic::scene::{self, Drawing, PlacedText, SheetScene};
use sparksmith_core::{Project, SheetId};

const SCHEMATIC_CHORD_MM: f64 = 0.15;
const SCHEMATIC_DOT_MM: f64 = 0.45;
const MARGIN_PX: f64 = 12.0;

const PAPER_BG: [u8; 4] = [252, 252, 250, 255];
const FRAME_COL: [u8; 4] = [46, 51, 61, 255];
const NOTE_COL: [u8; 4] = [56, 62, 74, 255];
const WIRE_COL: [u8; 4] = [0, 128, 54, 255];
const BUS_COL: [u8; 4] = [20, 77, 184, 255];
const BUS_FILL: [u8; 4] = [237, 245, 255, 255];
const SYMBOL_STROKE: [u8; 4] = [133, 20, 20, 255];
const SYMBOL_BODY_FILL: [u8; 4] = [254, 250, 236, 255];
const PIN_TEXT_COL: [u8; 4] = [38, 46, 61, 255];
const REFDES_COL: [u8; 4] = [31, 46, 117, 255];
const VALUE_COL: [u8; 4] = [20, 92, 92, 255];
const POWER_COL: [u8; 4] = [184, 26, 36, 255];
const LABEL_STROKE: [u8; 4] = [31, 87, 173, 255];
const LABEL_FILL: [u8; 4] = [237, 245, 255, 255];
const LABEL_TEXT_COL: [u8; 4] = [20, 46, 107, 255];
const NO_CONNECT_COL: [u8; 4] = [199, 51, 26, 255];
const SHEET_STROKE: [u8; 4] = [31, 107, 133, 255];
const SHEET_FILL: [u8; 4] = [242, 250, 252, 255];

struct SchematicCanvas {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

impl SchematicCanvas {
    fn new(width: usize, height: usize, bg: [u8; 4]) -> Self {
        let mut pixels = vec![0u8; width.saturating_mul(height).saturating_mul(4)];
        for px in pixels.chunks_exact_mut(4) {
            px.copy_from_slice(&bg);
        }
        Self {
            width,
            height,
            pixels,
        }
    }

    fn blend_pixel(&mut self, x: i32, y: i32, col: [u8; 4]) {
        if x < 0 || y < 0 {
            return;
        }
        let Ok(ux) = usize::try_from(x) else {
            return;
        };
        let Ok(uy) = usize::try_from(y) else {
            return;
        };
        if ux >= self.width || uy >= self.height {
            return;
        }
        let idx = (uy * self.width + ux) * 4;
        let Some(dst) = self.pixels.get_mut(idx..idx + 4) else {
            return;
        };
        let a = u16::from(col[3]);
        if a == 255 {
            dst.copy_from_slice(&col);
        } else if a > 0 {
            let inv = 255u16.saturating_sub(a);
            dst[0] = ((u16::from(col[0]) * a + u16::from(dst[0]) * inv) / 255) as u8;
            dst[1] = ((u16::from(col[1]) * a + u16::from(dst[1]) * inv) / 255) as u8;
            dst[2] = ((u16::from(col[2]) * a + u16::from(dst[2]) * inv) / 255) as u8;
            dst[3] = 255;
        }
    }

    fn fill_circle(&mut self, cx: f64, cy: f64, r: f64, col: [u8; 4]) {
        let rad = r.max(0.5);
        let x0 = (cx - rad).floor() as i32;
        let x1 = (cx + rad).ceil() as i32;
        let y0 = (cy - rad).floor() as i32;
        let y1 = (cy + rad).ceil() as i32;
        let r2 = rad * rad;
        for y in y0..=y1 {
            let dy = f64::from(y) + 0.5 - cy;
            for x in x0..=x1 {
                let dx = f64::from(x) + 0.5 - cx;
                if dx * dx + dy * dy <= r2 {
                    self.blend_pixel(x, y, col);
                }
            }
        }
    }

    fn draw_segment(&mut self, ax: f64, ay: f64, bx: f64, by: f64, width: f64, col: [u8; 4]) {
        let half = (width * 0.5).max(0.55);
        let dx = bx - ax;
        let dy = by - ay;
        let len2 = dx * dx + dy * dy;
        if len2 < 1e-9 {
            self.fill_circle(ax, ay, half, col);
            return;
        }
        let x0 = (ax.min(bx) - half - 1.0).floor() as i32;
        let x1 = (ax.max(bx) + half + 1.0).ceil() as i32;
        let y0 = (ay.min(by) - half - 1.0).floor() as i32;
        let y1 = (ay.max(by) + half + 1.0).ceil() as i32;
        let h2 = half * half;
        for y in y0..=y1 {
            let py = f64::from(y) + 0.5;
            for x in x0..=x1 {
                let px = f64::from(x) + 0.5;
                let t = (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0);
                let nx = ax + t * dx;
                let ny = ay + t * dy;
                let ddx = px - nx;
                let ddy = py - ny;
                if ddx * ddx + ddy * ddy <= h2 {
                    self.blend_pixel(x, y, col);
                }
            }
        }
    }

    fn fill_polygon(&mut self, pts: &[[f64; 2]], col: [u8; 4]) {
        if pts.len() < 3 {
            return;
        }
        let mut min_y = f64::INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for p in pts {
            min_y = min_y.min(p[1]);
            max_y = max_y.max(p[1]);
        }
        let y0 = (min_y.floor() as i32).max(0);
        let y1 = (max_y.ceil() as i32).min(self.height as i32 - 1);
        let mut xs: Vec<f64> = Vec::with_capacity(pts.len());
        for y in y0..=y1 {
            let sy = f64::from(y) + 0.5;
            xs.clear();
            let n = pts.len();
            for i in 0..n {
                let a = pts[i];
                let b = pts[(i + 1) % n];
                if (a[1] <= sy && b[1] > sy) || (b[1] <= sy && a[1] > sy) {
                    let t = (sy - a[1]) / (b[1] - a[1]);
                    xs.push(a[0] + t * (b[0] - a[0]));
                }
            }
            xs.sort_by(f64::total_cmp);
            for pair in xs.chunks_exact(2) {
                let x0 = (pair[0].floor() as i32).max(0);
                let x1 = (pair[1].ceil() as i32).min(self.width as i32 - 1);
                for x in x0..=x1 {
                    self.blend_pixel(x, y, col);
                }
            }
        }
    }

    fn draw_text(
        &mut self,
        text: &str,
        anchor: [f64; 2],
        height_px: f64,
        justify: Justify,
        col: [u8; 4],
    ) {
        let trimmed = text.trim();
        if trimmed.is_empty() || !height_px.is_finite() || height_px < 2.5 {
            return;
        }
        let [anchor_x, anchor_y] = anchor;
        let scale = (height_px / 7.0).clamp(0.55, 3.0);
        let char_w = 5.0 * scale;
        let step = 6.0 * scale;
        let char_h = 7.0 * scale;
        let count = trimmed.chars().count();
        let total_w = if count == 0 {
            0.0
        } else {
            (count as f64 - 1.0) * step + char_w
        };
        let x0 = match justify.h {
            HAlign::Left => anchor_x,
            HAlign::Center => anchor_x - total_w * 0.5,
            HAlign::Right => anchor_x - total_w,
        };
        let y0 = match justify.v {
            VAlign::Top => anchor_y,
            VAlign::Middle => anchor_y - char_h * 0.5,
            VAlign::Bottom => anchor_y - char_h,
        };
        let px_size = scale.ceil().max(1.0) as i32;
        for (idx, ch) in trimmed.chars().enumerate() {
            let glyph = glyph_5x7(ch);
            let gx = x0 + (idx as f64) * step;
            for (row, bits) in glyph.iter().enumerate() {
                for col_i in 0..5 {
                    if (bits >> (4 - col_i)) & 1 == 1 {
                        let px = (gx + (col_i as f64) * scale).round() as i32;
                        let py = (y0 + (row as f64) * scale).round() as i32;
                        for dy in 0..px_size {
                            for dx in 0..px_size {
                                self.blend_pixel(px + dx, py + dy, col);
                            }
                        }
                    }
                }
            }
        }
    }

    fn encode_png(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, self.width as u32, self.height as u32);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder
                .write_header()
                .map_err(|e| Error::Invalid(format!("schematic PNG header error: {e}")))?;
            writer
                .write_image_data(&self.pixels)
                .map_err(|e| Error::Invalid(format!("schematic PNG data error: {e}")))?;
        }
        Ok(out)
    }
}

struct SheetViewport {
    origin_x: f64,
    top_y: f64,
    scale: f64,
    offset_x: f64,
    offset_y: f64,
}

impl SheetViewport {
    fn fit(scene: &SheetScene, width_px: u32, height_px: u32) -> Self {
        let sheet_w = scene.size[0].max(10.0);
        let sheet_h = scene.size[1].max(10.0);
        let avail_w = (f64::from(width_px) - 2.0 * MARGIN_PX).max(16.0);
        let avail_h = (f64::from(height_px) - 2.0 * MARGIN_PX).max(16.0);
        let scale = (avail_w / sheet_w).min(avail_h / sheet_h);
        let draw_w = sheet_w * scale;
        let draw_h = sheet_h * scale;
        let offset_x = (f64::from(width_px) - draw_w) * 0.5;
        let offset_y = (f64::from(height_px) - draw_h) * 0.5;
        Self {
            origin_x: scene.top_left[0],
            top_y: scene.top_left[1],
            scale,
            offset_x,
            offset_y,
        }
    }

    fn map(&self, p: Point) -> [f64; 2] {
        [
            self.offset_x + (p[0] - self.origin_x) * self.scale,
            self.offset_y + (self.top_y - p[1]) * self.scale,
        ]
    }

    fn stroke_px(&self, width_mm: f64) -> f64 {
        (width_mm * self.scale).max(1.0)
    }
}

fn draw_shape(
    canvas: &mut SchematicCanvas,
    vp: &SheetViewport,
    shape: &Shape,
    width_mm: f64,
    stroke: [u8; 4],
    fill: Option<[u8; 4]>,
) {
    let pts: Vec<[f64; 2]> = shape
        .flatten(SCHEMATIC_CHORD_MM)
        .into_iter()
        .map(|p| vp.map(p))
        .collect();
    if pts.is_empty() {
        return;
    }
    let closed = shape.is_closed();
    if let Some(fill_col) = fill
        && closed
        && pts.len() >= 3
    {
        canvas.fill_polygon(&pts, fill_col);
    }
    if fill.is_none() || width_mm > 0.0 {
        let w = vp.stroke_px(width_mm);
        for seg in pts.windows(2) {
            canvas.draw_segment(seg[0][0], seg[0][1], seg[1][0], seg[1][1], w, stroke);
        }
        if closed
            && pts.len() >= 2
            && let (Some(first), Some(last)) = (pts.first(), pts.last())
        {
            canvas.draw_segment(last[0], last[1], first[0], first[1], w, stroke);
        }
    }
}

fn draw_placed_text(
    canvas: &mut SchematicCanvas,
    vp: &SheetViewport,
    t: &PlacedText,
    col: [u8; 4],
) {
    if t.text.trim().is_empty() || !t.height.is_finite() || t.height <= 0.0 {
        return;
    }
    let (_, lines) = t.lines();
    let justify = t.line_justify();
    let h_px = t.height * vp.scale;
    for line in lines {
        if line.text.trim().is_empty() {
            continue;
        }
        let pos = vp.map(line.at);
        canvas.draw_text(line.text, pos, h_px, justify, col);
    }
}

fn draw_drawing(
    canvas: &mut SchematicCanvas,
    vp: &SheetViewport,
    d: &Drawing,
    stroke: [u8; 4],
    text_col: [u8; 4],
    closed_fill: Option<[u8; 4]>,
) {
    for s in &d.strokes {
        let fill = if s.filled {
            Some(stroke)
        } else if s.shape.is_closed() {
            closed_fill
        } else {
            None
        };
        draw_shape(canvas, vp, &s.shape, s.width, stroke, fill);
    }
    for t in &d.texts {
        draw_placed_text(canvas, vp, t, text_col);
    }
}

fn parse_sheet_id_selector(query: &str) -> Option<u32> {
    let trimmed = query.trim();
    let numeric = trimmed
        .strip_prefix("id:")
        .or_else(|| trimmed.strip_prefix("ID:"))
        .or_else(|| trimmed.strip_prefix("sheet:"))
        .or_else(|| trimmed.strip_prefix("SHEET:"))
        .or_else(|| trimmed.strip_prefix('#'))
        .unwrap_or(trimmed);
    numeric.parse::<u32>().ok()
}

fn select_sheet<'a>(
    project: &'a Project,
    selector: Option<&str>,
) -> Result<(SheetId, Option<&'a SheetPath>, String, usize, usize)> {
    let pages = project.printed_pages();
    if pages.is_empty() {
        let first = project.sheets.first();
        let name = project
            .sheet(first)
            .map_or_else(|| "Sheet 1".to_owned(), |s| s.name.clone());
        if let Some(raw) = selector {
            let query = raw.trim();
            let id_match = parse_sheet_id_selector(query).is_some_and(|id| id == first.0);
            if !query.eq_ignore_ascii_case(&name) && query != "1" && !id_match {
                return Err(Error::Invalid(format!(
                    "unknown schematic sheet '{raw}'; available sheets (1): 1: {name:?} (id={})",
                    first.0
                )));
            }
        }
        return Ok((first, None, name, 1, 1));
    }

    let count = pages.len();
    let Some(raw) = selector else {
        let (sheet, path) = pages[0];
        return Ok((sheet.id, path, sheet.name.clone(), 1, count));
    };

    let query = raw.trim();
    if !query.is_empty() {
        // 1. Exact case-insensitive sheet name match.
        if let Some((idx, &(sheet, path))) = pages
            .iter()
            .enumerate()
            .find(|(_, (s, _))| s.name.eq_ignore_ascii_case(query))
        {
            return Ok((sheet.id, path, sheet.name.clone(), idx + 1, count));
        }

        // 2. 1-based printed page index (e.g. "1", "2").
        if let Ok(page_num) = query.parse::<usize>()
            && page_num >= 1
            && page_num <= count
        {
            let (sheet, path) = pages[page_num - 1];
            return Ok((sheet.id, path, sheet.name.clone(), page_num, count));
        }

        // 3. Sheet ID (e.g. "5", "id:5", "sheet:5", "#5").
        if let Some(target_id) = parse_sheet_id_selector(query)
            && let Some((idx, &(sheet, path))) = pages
                .iter()
                .enumerate()
                .find(|(_, (s, _))| s.id.0 == target_id)
        {
            return Ok((sheet.id, path, sheet.name.clone(), idx + 1, count));
        }
    }

    let available = pages
        .iter()
        .enumerate()
        .map(|(i, (s, _))| format!("{}: {:?} (id={})", i + 1, s.name, s.id.0))
        .collect::<Vec<_>>()
        .join(", ");
    Err(Error::Invalid(format!(
        "unknown schematic sheet '{raw}'; available sheets ({count}): {available}"
    )))
}

pub(super) fn render_schematic_snapshot(
    project: &Project,
    sheet: Option<&str>,
    width_px: u32,
    height_px: u32,
) -> Result<SchematicSnapshotOutput> {
    let (sheet_id, sheet_path, sheet_name, sheet_index, sheet_count) =
        select_sheet(project, sheet)?;
    let scene = scene::sheet_scene_in(project, sheet_id, sheet_path);
    let vp = SheetViewport::fit(&scene, width_px, height_px);
    let mut canvas = SchematicCanvas::new(width_px as usize, height_px as usize, PAPER_BG);

    // 1. Page frame & title block.
    draw_drawing(&mut canvas, &vp, &scene.frame, FRAME_COL, FRAME_COL, None);

    // 2. Hierarchical sheet symbols.
    for symbol in project.sheet_symbols.iter().filter(|s| s.sheet == sheet_id) {
        let d = scene::sheet_symbol_in(project, symbol, sheet_path);
        draw_drawing(
            &mut canvas,
            &vp,
            &d,
            SHEET_STROKE,
            SHEET_STROKE,
            Some(SHEET_FILL),
        );
    }

    // 3. Engineering notes and geometric drawings.
    for item in project.drawings.iter().filter(|d| d.sheet == sheet_id) {
        let d = scene::item(&item.item);
        draw_drawing(&mut canvas, &vp, &d, NOTE_COL, NOTE_COL, None);
    }

    // 4. Buses and bus entries.
    for b in project.buses.iter().filter(|b| b.sheet == sheet_id) {
        let d = scene::bus(b);
        draw_drawing(&mut canvas, &vp, &d, BUS_COL, BUS_COL, Some(BUS_FILL));
    }
    for e in project.bus_entries.iter().filter(|e| e.sheet == sheet_id) {
        let d = scene::bus_entry(e);
        draw_drawing(&mut canvas, &vp, &d, BUS_COL, BUS_COL, None);
    }

    // 5. Signal wires.
    for wire in &scene.wires {
        draw_shape(&mut canvas, &vp, wire, scene::WIRE_MM, WIRE_COL, None);
    }

    // 6. Placed component units (symbol bodies, pins, texts).
    for unit in &scene.units {
        for s in &unit.shapes {
            let fill = match s.fill {
                Fill::None => None,
                Fill::Body => Some(SYMBOL_BODY_FILL),
                Fill::Solid => Some(SYMBOL_STROKE),
            };
            draw_shape(&mut canvas, &vp, &s.shape, s.width, SYMBOL_STROKE, fill);
        }
        for pin in &unit.pins {
            let a = vp.map(pin.end);
            let b = vp.map(pin.line_end);
            canvas.draw_segment(
                a[0],
                a[1],
                b[0],
                b[1],
                vp.stroke_px(scene::LINE_MM),
                SYMBOL_STROKE,
            );
            for dec in &pin.decorations {
                draw_shape(&mut canvas, &vp, dec, scene::LINE_MM, SYMBOL_STROKE, None);
            }
            for t in pin.name.iter().chain(&pin.number) {
                draw_placed_text(&mut canvas, &vp, t, PIN_TEXT_COL);
            }
        }
        for t in &unit.texts {
            draw_placed_text(&mut canvas, &vp, t, REFDES_COL);
        }
        for t in &unit.fields {
            draw_placed_text(&mut canvas, &vp, t, VALUE_COL);
        }
    }

    // 7. Power ports & net labels.
    for (id, d) in scene::labels_on(project, sheet_id, &scene.units) {
        let is_power = project
            .label(id)
            .is_some_and(|l| matches!(l.kind, LabelKind::Power { .. }));
        if is_power {
            draw_drawing(&mut canvas, &vp, &d, POWER_COL, POWER_COL, None);
        } else {
            draw_drawing(
                &mut canvas,
                &vp,
                &d,
                LABEL_STROKE,
                LABEL_TEXT_COL,
                Some(LABEL_FILL),
            );
        }
    }

    // 8. Junction dots.
    let dot_r = (SCHEMATIC_DOT_MM * vp.scale).max(1.5);
    for p in &scene.dots {
        let [px, py] = vp.map(*p);
        canvas.fill_circle(px, py, dot_r, WIRE_COL);
    }

    // 9. No-connect crosses.
    let nc = sparksmith_core::schematic::NO_CONNECT_MM;
    let nc_w = vp.stroke_px(scene::LINE_MM);
    for p in &scene.no_connects {
        let a = vp.map([p[0] - nc, p[1] - nc]);
        let b = vp.map([p[0] + nc, p[1] + nc]);
        let c = vp.map([p[0] - nc, p[1] + nc]);
        let d = vp.map([p[0] + nc, p[1] - nc]);
        canvas.draw_segment(a[0], a[1], b[0], b[1], nc_w, NO_CONNECT_COL);
        canvas.draw_segment(c[0], c[1], d[0], d[1], nc_w, NO_CONNECT_COL);
    }

    let png = canvas.encode_png()?;
    Ok(SchematicSnapshotOutput {
        png,
        sheet_name,
        sheet_index,
        sheet_count,
    })
}

/// Compact 5x7 uppercase/ASCII bitmap glyph table for crisp schematic text.
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x0E, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x1C],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        ']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        '=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        '~' => [0x00, 0x00, 0x08, 0x15, 0x02, 0x00, 0x00],
        '#' => [0x0A, 0x0A, 0x1F, 0x0A, 0x1F, 0x0A, 0x0A],
        '%' => [0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03],
        _ => [0x00; 7],
    }
}
