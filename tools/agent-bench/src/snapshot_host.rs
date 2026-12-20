//! Headless offscreen `WindowHost` for `sparksmith-agent-bench`.
//!
//! Serves `view.render_snapshot` natively in pure Rust without any GPU, display
//! server, or interactive window:
//! - PCB `copper_xray`, `layout` (including `som_overlay` and `highlight_nets`),
//!   `floorplan`, and `3d` delegate to `sparksmith_solidcraft::snapshot` (which
//!   uses pure-Rust 2D copper/SoM rasterizers and `solidcraft_viewport`'s 2x
//!   supersampled CPU rasterizer).
//! - `schematic` renders the active schematic sheet directly from
//!   `sparksmith_core::schematic::scene::sheet_scene_in` onto an offscreen RGBA
//!   canvas with EDA colour coding and crisp bitmap labels.
//!
//! All window-only actions (`view.context`, `view.select`, `view.open`,
//! `assist.offer`, `assist.ask`) continue to return `host.unavailable` because
//! `has_window()` returns `false`, preserving existing headless semantics.
use base64::Engine as _;
use sparksmith_automation::front::Error as FrontError;
use sparksmith_automation::view::{
    self, Context, OpenParams, SnapshotCamera, SnapshotMode, SnapshotParams, SnapshotReply,
    SnapshotWorkspace, WindowHost,
};
use sparksmith_core::diagnostics::ObjectRef;
use sparksmith_core::geometry::{Point, Shape};
use sparksmith_core::library::{Fill, HAlign, Justify, VAlign};
use sparksmith_core::model::LabelKind;
use sparksmith_core::schematic::scene::{self, Drawing, PlacedText, SheetScene};
use sparksmith_core::{Engine, Project};
use sparksmith_solidcraft::snapshot::{
    self, SnapshotCamera as RenderCamera, SnapshotMode as RenderMode, SnapshotOverlayOptions,
};

/// Headless snapshot-only `WindowHost` wired into `agent-bench` sessions.
#[derive(Clone, Copy, Debug, Default)]
pub struct BenchSnapshotHost;

impl WindowHost for BenchSnapshotHost {
    fn has_window(&self) -> bool {
        false
    }

    fn busy(&self) -> Option<String> {
        None
    }

    fn context(&self, engine: &Engine) -> Context {
        Context {
            revision: engine.revision(),
            workspace: view::Workspace::Pcb,
            view: None,
            sheet: None,
            selection: Vec::new(),
        }
    }

    fn select(
        &mut self,
        _engine: &Engine,
        _objects: &[ObjectRef],
    ) -> std::result::Result<(), Box<FrontError>> {
        Err(view::unavailable("view.select"))
    }

    fn open(
        &mut self,
        _engine: &Engine,
        _params: &OpenParams,
    ) -> std::result::Result<Context, Box<FrontError>> {
        Err(view::unavailable("view.open"))
    }

    fn render_snapshot(
        &mut self,
        engine: &Engine,
        params: &SnapshotParams,
    ) -> std::result::Result<SnapshotReply, Box<FrontError>> {
        let _scope = engine.enter_context();
        render_headless_snapshot(engine.project(), params)
    }
}

/// Render a `view.render_snapshot` request offscreen for `project`.
pub fn render_headless_snapshot(
    project: &Project,
    params: &SnapshotParams,
) -> std::result::Result<SnapshotReply, Box<FrontError>> {
    let (width_px, height_px) = params.clamped_dimensions();
    if params.workspace == SnapshotWorkspace::Schematic {
        let png = render_schematic_png(project, width_px, height_px).map_err(|why| {
            Box::new(sparksmith_automation::gate::refusal(
                "host.unavailable",
                "view.render_snapshot",
                &format!("headless schematic snapshot render failed: {why}"),
                "Ensure the project contains a valid schematic sheet and retry.",
            ))
        })?;
        return Ok(SnapshotReply {
            png_base64: base64::engine::general_purpose::STANDARD.encode(png),
            width_px,
            height_px,
            view: "schematic".to_owned(),
            som_legend: None,
        });
    }

    let mode = match params.mode {
        Some(SnapshotMode::CopperXray) => RenderMode::CopperXray,
        Some(SnapshotMode::Floorplan) => RenderMode::Floorplan,
        Some(SnapshotMode::ThreeD) => RenderMode::ThreeD,
        Some(SnapshotMode::Layout) | None => RenderMode::Layout,
    };
    let camera = match params.camera {
        Some(SnapshotCamera::Top) => RenderCamera::Top,
        Some(SnapshotCamera::Bottom) => RenderCamera::Bottom,
        Some(SnapshotCamera::Iso) => RenderCamera::Iso,
        Some(SnapshotCamera::Current) | None => match mode {
            RenderMode::ThreeD => RenderCamera::Iso,
            RenderMode::Layout | RenderMode::Floorplan | RenderMode::CopperXray => {
                RenderCamera::Top
            }
        },
    };
    let overlay = SnapshotOverlayOptions {
        som_overlay: params.som_overlay,
        highlight_nets: params.highlight_nets.clone(),
    };
    let (png_base64, som_legend) = snapshot::render_project_snapshot_base64(
        project, mode, camera, width_px, height_px, &overlay,
    )
    .map_err(|why| {
        Box::new(sparksmith_automation::gate::refusal(
            "host.unavailable",
            "view.render_snapshot",
            &format!("headless offscreen snapshot render failed: {why}"),
            "Check that the project board outline is valid and retry.",
        ))
    })?;
    let view_label = match mode {
        RenderMode::CopperXray => "pcb:copper_xray",
        RenderMode::Floorplan => "pcb:floorplan",
        RenderMode::ThreeD => "pcb:3d",
        RenderMode::Layout => "pcb:layout",
    };
    Ok(SnapshotReply {
        png_base64,
        width_px,
        height_px,
        view: view_label.to_owned(),
        som_legend,
    })
}

// ---------------------------------------------------------------------------
// Pure-Rust 2D Schematic Sheet PNG Renderer
// ---------------------------------------------------------------------------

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

    fn encode_png(&self) -> std::result::Result<Vec<u8>, String> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, self.width as u32, self.height as u32);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder
                .write_header()
                .map_err(|e| format!("PNG header error: {e}"))?;
            writer
                .write_image_data(&self.pixels)
                .map_err(|e| format!("PNG data error: {e}"))?;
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

fn render_schematic_png(
    project: &Project,
    width_px: u32,
    height_px: u32,
) -> std::result::Result<Vec<u8>, String> {
    let pages = project.printed_pages();
    let (sheet_id, sheet_path) = if let Some((sheet, path)) = pages.first() {
        (sheet.id, *path)
    } else {
        (project.sheets.first(), None)
    };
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

    canvas.encode_png()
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use sparksmith_assist::desk::{Desk, call_on, verb_on};
    use sparksmith_automation::front::NoOne;
    use sparksmith_automation::{Grant, Mode, Session};
    use std::path::PathBuf;

    const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

    fn decode_and_verify_png(
        reply: &Value,
        expected_view: &str,
        expected_w: u32,
        expected_h: u32,
    ) -> crate::Result<Vec<u8>> {
        assert_eq!(reply["ok"], true, "view.render_snapshot failed: {reply}");
        assert_eq!(reply["result"]["view"], expected_view);
        assert_eq!(reply["result"]["width_px"], expected_w);
        assert_eq!(reply["result"]["height_px"], expected_h);
        let b64 = reply["result"]["png_base64"]
            .as_str()
            .ok_or("missing png_base64 in reply")?;
        let bytes = base64::engine::general_purpose::STANDARD.decode(b64)?;
        assert!(
            bytes.starts_with(PNG_MAGIC),
            "decoded PNG for {expected_view} missing PNG magic header"
        );
        assert!(
            bytes.len() > 256,
            "decoded PNG for {expected_view} unexpectedly tiny ({} bytes)",
            bytes.len()
        );
        let decoder = png::Decoder::new(std::io::Cursor::new(&bytes));
        let reader = decoder.read_info()?;
        assert_eq!(reader.info().width, expected_w);
        assert_eq!(reader.info().height, expected_h);
        Ok(bytes)
    }

    fn test_session_and_grant() -> crate::Result<(Session, Grant)> {
        let defaults = sparksmith_io::new_project::shipped()?;
        let mut engine = Engine::from_file_with(
            sparksmith_io::read_project(
                &PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("../../tests/agent-tasks/two-header/start.sparksmith"),
            )?,
            &defaults.presets.glass_dk,
        )?;
        engine.set_context(sparksmith_io::standards::shipped_context()?);
        let session = Session::fixture(engine);
        let mut grant = Grant::local_agent(Vec::<PathBuf>::new());
        grant.mode = Mode::AllowAll;
        Ok((session, grant))
    }

    #[test]
    fn bench_snapshot_host_renders_all_headless_modes_as_valid_png() -> crate::Result<()> {
        let (mut session, grant) = test_session_and_grant()?;
        let mut host = BenchSnapshotHost;

        let cases = [
            (
                json!({"workspace": "pcb", "mode": "copper_xray", "width_px": 400, "height_px": 300}),
                "pcb:copper_xray",
                400,
                300,
            ),
            (
                json!({"workspace": "pcb", "mode": "layout", "width_px": 360, "height_px": 240}),
                "pcb:layout",
                360,
                240,
            ),
            (
                json!({"workspace": "pcb", "mode": "floorplan", "width_px": 320, "height_px": 240}),
                "pcb:floorplan",
                320,
                240,
            ),
            (
                json!({"workspace": "pcb", "mode": "3d", "camera": "iso", "width_px": 320, "height_px": 240}),
                "pcb:3d",
                320,
                240,
            ),
            (
                json!({"workspace": "schematic", "width_px": 480, "height_px": 320}),
                "schematic",
                480,
                320,
            ),
        ];

        for (params, expected_view, w, h) in cases {
            let reply = call_on(
                &mut session,
                &grant,
                None,
                Some(&mut host),
                &mut NoOne,
                "view.render_snapshot",
                params,
            );
            decode_and_verify_png(&reply, expected_view, w, h)?;
        }

        // Also verify `som_overlay` on `layout` returns PNG + structured `som_legend`.
        let som_reply = verb_on(
            &mut session,
            &grant,
            None,
            Some(&mut host),
            &mut NoOne,
            "query",
            json!({
                "name": "view.render_snapshot",
                "params": {
                    "workspace": "pcb",
                    "mode": "layout",
                    "som_overlay": true,
                    "width_px": 320,
                    "height_px": 240
                }
            }),
        );
        decode_and_verify_png(&som_reply.envelope, "pcb:layout", 320, 240)?;
        assert!(
            som_reply.envelope["result"]["som_legend"]["nets"].is_object(),
            "expected som_legend.nets in layout SoM reply: {}",
            som_reply.envelope
        );
        Ok(())
    }

    #[test]
    fn bench_snapshot_host_preserves_host_unavailable_for_window_only_commands()
    -> crate::Result<()> {
        let (mut session, grant) = test_session_and_grant()?;
        let mut host = BenchSnapshotHost;

        for (entry, params) in [
            ("view.context", json!({})),
            ("view.open", json!({"workspace": "pcb", "view": "layout"})),
            ("view.select", json!({"designators": ["J1"]})),
            (
                "assist.ask",
                json!({
                    "title": "Confirm",
                    "questions": [{
                        "id": "q1",
                        "title": "Proceed?",
                        "type": "single",
                        "options": [
                            {"value": "yes", "title": "Yes"},
                            {"value": "no", "title": "No"}
                        ]
                    }]
                }),
            ),
            (
                "assist.offer",
                json!({"workflow": "build-board", "why": "Run the end-to-end board build workflow."}),
            ),
        ] {
            let reply = call_on(
                &mut session,
                &grant,
                None,
                Some(&mut host),
                &mut NoOne,
                entry,
                params,
            );
            assert_eq!(
                reply["ok"], false,
                "expected {entry} to remain unavailable headless: {reply}"
            );
            assert_eq!(
                reply["error"]["code"], "host.unavailable",
                "expected host.unavailable for {entry}, got: {reply}"
            );
        }
        Ok(())
    }

    #[test]
    fn workflow_live_desk_serves_copper_xray_and_schematic_snapshots() -> crate::Result<()> {
        let (session, grant) = test_session_and_grant()?;
        let mut desk =
            crate::workflow_live::shared_desk_for_test(std::sync::Arc::new(std::sync::Mutex::new(session)));
        let xray = desk.verb(
            &grant,
            None,
            "query",
            json!({
                "name": "view.render_snapshot",
                "params": {"workspace": "pcb", "mode": "copper_xray", "width_px": 320, "height_px": 240}
            }),
        );
        decode_and_verify_png(&xray.envelope, "pcb:copper_xray", 320, 240)?;

        let sch = desk.call(
            &grant,
            None,
            "view.render_snapshot",
            json!({"workspace": "schematic", "width_px": 320, "height_px": 240}),
        );
        decode_and_verify_png(&sch, "schematic", 320, 240)?;

        let ctx = desk.call(&grant, None, "view.context", json!({}));
        assert_eq!(ctx["ok"], false);
        assert_eq!(ctx["error"]["code"], "host.unavailable");
        Ok(())
    }
}
