//! Home thumbnails. One serialized queue serves cold opens and completed saves.
//! Only the worker touches project paths (including canonicalization), decodes
//! PNGs or builds geometry. The UI only uploads the resulting pixels.

use egui::{Color32, CornerRadius, Painter, Rect, Stroke, TextureHandle, TextureId, Vec2, vec2};
use image::{Rgba, RgbaImage};
use sparksmith_core::geometry::{Shape, stroke_outline};
use sparksmith_core::layout::{self, BoardDrawing, PlacedItem};
use sparksmith_core::{CopperLayer, Layer, MaskColour, Point, Project, SilkscreenColour};
use sparksmith_io::settings::MAX_RECENT_PROJECTS;
use sparksmith_solidcraft::material::BodyKind;
use sparksmith_solidcraft::pad_outline::{Contour, FLATTEN_TOLERANCE_MM};
use sparksmith_solidcraft::project::plan;
use sparksmith_ui::theme::Tokens;
use std::collections::VecDeque;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::{Arc, Weak};
use std::time::UNIX_EPOCH;

pub const THUMB_WIDTH: u32 = 640;
pub const THUMB_HEIGHT: u32 = 400;

struct Entry {
    path: PathBuf,
    // The availability poll can lag the worker. Remember both timestamps
    // so catching up doesn't trigger another decode.
    requested: Option<u128>,
    actual: Option<u128>,
    texture: Option<TextureHandle>,
}

struct Job {
    path: PathBuf,
    saved: Option<Weak<Project>>,
}

struct Active {
    path: PathBuf,
    result: Receiver<(Option<u128>, Option<egui::ColorImage>)>,
}

/// At most one active worker and one pending job per recent path. No joins,
/// blocking sends, or queued copies of potentially large project documents.
pub struct ProjectThumbnails {
    cache_dir: Option<PathBuf>,
    entries: VecDeque<Entry>,
    pending: VecDeque<Job>,
    active: Option<Active>,
}

impl Default for ProjectThumbnails {
    fn default() -> Self {
        Self::new(default_cache_dir())
    }
}

impl ProjectThumbnails {
    pub fn new(cache_dir: Option<PathBuf>) -> Self {
        Self {
            cache_dir,
            entries: VecDeque::new(),
            pending: VecDeque::new(),
            active: None,
        }
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        let Some(active) = &self.active else { return };
        let (actual, image) = match active.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => (None, None),
        };
        // A newer save or timestamp supersedes even a successful render.
        if !self.pending.iter().any(|job| job.path == active.path)
            && let Some(entry) = self.entries.iter_mut().find(|e| e.path == active.path)
        {
            entry.actual = actual;
            entry.texture = image.map(|pixels| {
                ctx.load_texture(
                    format!("project-thumb-{}", active.path.display()),
                    pixels,
                    egui::TextureOptions::LINEAR,
                )
            });
        }
        self.active = None;
        self.start_next(ctx);
    }

    pub fn texture_for(
        &mut self,
        ctx: &egui::Context,
        path: &Path,
        mtime_ns: Option<u128>,
    ) -> Option<(TextureId, Vec2)> {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.path == path) {
            if mtime_ns.is_none() || entry.requested == mtime_ns || entry.actual == mtime_ns {
                if mtime_ns.is_some() {
                    entry.requested = mtime_ns;
                }
                return entry
                    .texture
                    .as_ref()
                    .map(|tex| (tex.id(), tex.size_vec2()));
            }
            // Availability often supplies the initial stamp mid-load. Compare
            // it with the result on the next frame before scheduling more work.
            if entry.requested.is_none() && self.active.as_ref().is_some_and(|job| job.path == path)
            {
                return None;
            }
        }
        self.enqueue(ctx, path.to_owned(), mtime_ns, None);
        None
    }

    /// The editor may have advanced since the file worker took its snapshot.
    /// For files the worker uses the saved bytes. Folder projects can only
    /// be previewed from the supplied model without taking a save lock.
    pub fn schedule_capture(
        &mut self,
        ctx: &egui::Context,
        path: PathBuf,
        project: Arc<Project>,
        _now: f64,
    ) {
        self.enqueue(ctx, path, None, Some(Arc::downgrade(&project)));
    }

    fn enqueue(
        &mut self,
        ctx: &egui::Context,
        path: PathBuf,
        stamp: Option<u128>,
        saved: Option<Weak<Project>>,
    ) {
        self.entries.retain(|entry| entry.path != path);
        if let Some(job) = self.pending.iter_mut().find(|job| job.path == path) {
            if saved.is_some() {
                job.saved = saved;
            }
        } else {
            if self.pending.len() >= MAX_RECENT_PROJECTS {
                // A visible miss will retry after the next completion.
                return;
            }
            self.pending.push_back(Job {
                path: path.clone(),
                saved,
            });
        }
        self.entries.push_front(Entry {
            path,
            requested: stamp,
            actual: None,
            texture: None,
        });
        self.entries.truncate(2 * MAX_RECENT_PROJECTS);
        self.start_next(ctx);
    }

    fn start_next(&mut self, ctx: &egui::Context) {
        while self.active.is_none() {
            let Some(job) = self.pending.pop_front() else {
                break;
            };
            let path = job.path.clone();
            let dir = self.cache_dir.clone();
            let repaint = ctx.clone();
            let (tx, result) = channel();
            let work = sparksmith_core::library::standards::carried(move || {
                let stamp = file_mtime_ns(&job.path);
                let image = load_or_render(dir.as_deref(), &job, stamp);
                let _ = tx.send((stamp, image));
                repaint.request_repaint();
            });
            if std::thread::Builder::new()
                .name("sparksmith-thumbnail".into())
                .spawn(work)
                .is_ok()
            {
                self.active = Some(Active { path, result });
            }
        }
    }
}

fn load_or_render(dir: Option<&Path>, job: &Job, stamp: Option<u128>) -> Option<egui::ColorImage> {
    let path = &job.path;
    if job.saved.is_none()
        && let Some(dir) = dir
        && let Some(image) = load_cached_thumbnail(dir, path, stamp)
    {
        return (file_mtime_ns(path) == stamp).then_some(image);
    }
    // Opening a folder project can replay an interrupted journal or take a
    // shared lock that refuses a concurrent save. Never do that for a preview.
    let metadata = std::fs::metadata(path).ok()?;
    let project = if metadata.is_file() {
        sparksmith_io::persistence::check_project_path(path).ok()?;
        Arc::new(
            sparksmith_io::persistence::container::read_container(path)
                .ok()?
                .project,
        )
    } else if metadata.is_dir() {
        job.saved.as_ref()?.upgrade()?
    } else {
        return None;
    };
    if let Some(dir) = dir {
        render_and_store_thumbnail(dir, path, stamp, &project)
    } else {
        let rgba = render_project_thumbnail(&project, THUMB_WIDTH, THUMB_HEIGHT)?;
        (file_mtime_ns(path) == stamp).then(|| color_image(&rgba))
    }
}

/// Default `<SPARKSMITH_CACHE_DIR>/thumbnails` directory.
pub fn default_cache_dir() -> Option<PathBuf> {
    sparksmith_io::settings::UserDirs::from_env()
        .ok()
        .map(|dirs| dirs.cache.join("thumbnails"))
}

/// Deterministic 128-bit hex hash of a canonicalized project path.
pub fn path_hash(path: &Path) -> String {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let bytes = canonical.as_os_str().as_encoded_bytes();
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for (idx, &b) in bytes.iter().enumerate() {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x0100_0000_01b3);
        h2 ^= u64::from(b).wrapping_add(idx as u64);
        h2 = h2.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    format!("{h1:016x}{h2:016x}")
}

/// Expected cached PNG path under `cache_dir` for `project_path`.
pub fn thumbnail_png_path(cache_dir: &Path, project_path: &Path) -> PathBuf {
    cache_dir.join(format!("{}.png", path_hash(project_path)))
}

fn thumbnail_meta_path(cache_dir: &Path, project_path: &Path) -> PathBuf {
    cache_dir.join(format!("{}.mtime", path_hash(project_path)))
}

/// Read the modification timestamp of `path` in nanoseconds since Unix epoch.
pub fn file_mtime_ns(path: &Path) -> Option<u128> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_nanos())
}

fn color_image(rgba: &RgbaImage) -> egui::ColorImage {
    egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    )
}

fn read_bounded(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

/// A missing or malformed stamp, corrupt PNG or older 320×200 render is a miss.
pub fn load_cached_thumbnail(
    cache_dir: &Path,
    project_path: &Path,
    expected_mtime_ns: Option<u128>,
) -> Option<egui::ColorImage> {
    let expected = expected_mtime_ns?;
    let stamp = read_bounded(&thumbnail_meta_path(cache_dir, project_path), 48)?;
    if std::str::from_utf8(&stamp)
        .ok()?
        .trim()
        .parse::<u128>()
        .ok()?
        != expected
    {
        return None;
    }
    let bytes = read_bounded(
        &thumbnail_png_path(cache_dir, project_path),
        2 * 1024 * 1024,
    )?;
    let reader = image::ImageReader::with_format(Cursor::new(&bytes), image::ImageFormat::Png);
    if reader.into_dimensions().ok()? != (THUMB_WIDTH, THUMB_HEIGHT) {
        return None;
    }
    let rgba = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
        .ok()?
        .to_rgba8();
    Some(color_image(&rgba))
}

/// Publish the timestamp only after replacing the PNG. A read-only cache
/// directory still permits an in-memory preview.
pub fn render_and_store_thumbnail(
    cache_dir: &Path,
    project_path: &Path,
    mtime_ns: Option<u128>,
    project: &Project,
) -> Option<egui::ColorImage> {
    let (rgba, png) = render_board_thumbnail_png(project, THUMB_WIDTH, THUMB_HEIGHT)?;
    if file_mtime_ns(project_path) != mtime_ns {
        return None;
    }
    if let Some(stamp) = mtime_ns
        && std::fs::create_dir_all(cache_dir).is_ok()
        && sparksmith_io::persistence::atomic_write(
            &thumbnail_png_path(cache_dir, project_path),
            &png,
        )
        .is_ok()
    {
        let _ = sparksmith_io::persistence::atomic_write(
            &thumbnail_meta_path(cache_dir, project_path),
            stamp.to_string().as_bytes(),
        );
    }
    Some(color_image(&rgba))
}

pub type RenderedThumbnail = (RgbaImage, Vec<u8>);

pub fn render_board_thumbnail_png(
    project: &Project,
    width: u32,
    height: u32,
) -> Option<RenderedThumbnail> {
    let image = render_project_thumbnail(project, width, height)?;
    let mut bytes = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
        .ok()?;
    Some((image, bytes))
}

// Rasterize the same board-space contours as Layout, at four samples per
// output pixel. Each edge contributes crossings only to the rows it spans.
// Pairing crossings across *all* loops keeps cutouts and pour islands intact.
struct Raster {
    center: Point,
    scale: f64,
    surface: image::GrayImage,
    crossings: Vec<Vec<f64>>,
    remaining: usize,
}

impl Raster {
    fn paint(&mut self, contours: &[Contour], material: u8) -> Option<()> {
        self.paint_rings(
            contours
                .iter()
                .map(|c| c.flatten(FLATTEN_TOLERANCE_MM).ok()),
            material,
        )
    }

    fn paint_rings(
        &mut self,
        rings: impl IntoIterator<Item = Option<Vec<Point>>>,
        material: u8,
    ) -> Option<()> {
        let w = self.surface.width() as usize;
        let h = self.crossings.len();
        let mut first = h;
        let mut last = 0;
        // Limit temporary crossing storage for an individual complex pour.
        let mut crossing_budget = 2_000_000usize;
        let [cx, cy] = self.center;
        let scale = self.scale;
        let pixel = |[x, y]: Point| {
            [
                w as f64 * 0.5 + (x - cx) * scale,
                h as f64 * 0.5 + (cy - y) * scale,
            ]
        };
        for ring in rings {
            let ring = ring?;
            self.remaining = self.remaining.checked_sub(ring.len())?;
            let Some(&last_point) = ring.last() else {
                continue;
            };
            let mut previous = pixel(last_point);
            for point in ring {
                let [ax, ay] = previous;
                let [bx, by] = pixel(point);
                previous = [bx, by];
                // Half-open intervals count a shared vertex just once.
                let start = (ay.min(by).round() as usize).min(h);
                let end = (ay.max(by).round() as usize).min(h);
                if start == end {
                    continue;
                }
                crossing_budget = crossing_budget.checked_sub(end - start)?;
                self.remaining = self.remaining.checked_sub(end - start)?;
                first = first.min(start);
                last = last.max(end);
                let slope = (bx - ax) / (by - ay);
                for (offset, row) in self.crossings[start..end].iter_mut().enumerate() {
                    row.push(ax + ((start + offset) as f64 + 0.5 - ay) * slope);
                }
            }
        }
        for y in first..last {
            let row = &mut self.crossings[y];
            row.sort_unstable_by(f64::total_cmp);
            for pair in row.chunks_exact(2) {
                let left = (pair[0].round() as usize).min(w);
                let right = (pair[1].round() as usize).min(w);
                self.remaining = self.remaining.checked_sub(right.checked_sub(left)?)?;
                self.surface
                    .as_flat_samples_mut()
                    .samples
                    .get_mut(y * w + left..y * w + right)?
                    .fill(material);
            }
            row.clear();
        }
        Some(())
    }

    fn ink(&mut self, shape: &Shape, width: f64, filled: bool) -> Option<()> {
        let tolerance = (0.25 / self.scale).max(FLATTEN_TOLERANCE_MM);
        if filled && shape.is_closed() {
            self.paint_rings([Some(shape.flatten(tolerance))], SILK)?;
        }
        // Stroke caps overlap. Paint each region independently to avoid
        // punching alternating holes through the joins.
        for ring in stroke_outline(shape, width, tolerance) {
            self.paint_rings([Some(ring)], SILK)?;
        }
        Some(())
    }

    fn legend(&mut self, project: &Project) -> Option<()> {
        if project.stackup.silkscreen_top {
            let rules = project.rules.effective().silkscreen;
            for graphic in layout::placed_graphics(project) {
                if graphic.layer != BoardDrawing::Silkscreen(Layer::Top) {
                    continue;
                }
                match graphic.item {
                    PlacedItem::Shape {
                        shape,
                        width,
                        filled,
                    } => self.ink(&shape, width, filled)?,
                    PlacedItem::Text(text) => {
                        let glyphs = layout::legend::text_strokes(&text, &rules);
                        for points in glyphs.strokes {
                            self.ink(&Shape::polyline(points), glyphs.width, false)?;
                        }
                    }
                }
            }
        }
        Some(())
    }
}

const MASK: u8 = 1;
const POUR: u8 = 2;
const TRACK: u8 = 3;
const LAND: u8 = 4;
const SILK: u8 = 5;

fn mask_color(mask: MaskColour) -> Color32 {
    match mask {
        MaskColour::Green => Color32::from_rgb(22, 99, 78),
        MaskColour::Blue => Color32::from_rgb(31, 78, 136),
        MaskColour::Red => Color32::from_rgb(147, 47, 53),
        MaskColour::Purple => Color32::from_rgb(91, 56, 134),
        MaskColour::Yellow => Color32::from_rgb(197, 149, 40),
        MaskColour::Black => Color32::from_rgb(44, 49, 59),
        MaskColour::White => Color32::from_rgb(222, 229, 230),
        MaskColour::Clear => Color32::from_rgb(138, 126, 67),
    }
}

/// A top copper view, with the actual board silhouette and no invented
/// components on a blank document. The neutral studio lighting is shared by
/// both themes, so switching theme never invalidates the cached PNG.
fn render_project_thumbnail(project: &Project, width: u32, height: u32) -> Option<RgbaImage> {
    if !(16..=2048).contains(&width) || !(16..=2048).contains(&height) {
        return None;
    }
    let board = plan::of(project).ok()?;
    // The bottom dielectric has the through cuts without inner foil recesses.
    let slab = board.laminate.last()?;
    let (lo, hi) = slab.bounds().ok()?;
    let (w, h) = (2 * width, 2 * height);
    let scale = 0.84 * (f64::from(w) / (hi[0] - lo[0])).min(f64::from(h) / (hi[1] - lo[1]));
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let mut raster = Raster {
        center: [(lo[0] + hi[0]) * 0.5, (lo[1] + hi[1]) * 0.5],
        scale,
        surface: image::GrayImage::new(w, h),
        crossings: vec![Vec::new(); h as usize],
        // Bound both pathological edge density and repeated overdraw.
        remaining: 64 * 1024 * 1024,
    };
    raster.paint(&slab.board_loops(), MASK)?;
    let silhouette = image::GrayImage::from_fn(w, h, |x, y| {
        image::Luma([if raster.surface.get_pixel(x, y)[0] == MASK {
            255
        } else {
            0
        }])
    });
    let shadow = image::imageops::fast_blur(&silhouette, h as f32 * 0.018);
    // Keep exposed lands clear of silk and trace ends.
    for body in board.layer_copper(CopperLayer::Top) {
        let ink = match body.kind {
            BodyKind::FillCopper => POUR,
            BodyKind::CopperTrack => TRACK,
            _ => continue,
        };
        raster.paint(&body.board_loops(), ink)?;
    }
    raster.legend(project)?;
    for body in board.layer_copper(CopperLayer::Top) {
        if matches!(body.kind, BodyKind::PadCopper | BodyKind::ViaCopper) {
            raster.paint(&body.board_loops(), LAND)?;
        }
    }
    let silk = match project.fabrication.silkscreen_colour {
        SilkscreenColour::White => Color32::from_rgb(233, 239, 231),
        SilkscreenColour::Black => Color32::from_rgb(20, 25, 32),
        SilkscreenColour::Yellow => Color32::from_rgb(253, 226, 98),
    };

    let mask = mask_color(project.fabrication.mask_colour);
    let contrast = if matches!(
        project.fabrication.mask_colour,
        MaskColour::White | MaskColour::Yellow
    ) {
        Color32::from_rgb(65, 49, 26)
    } else {
        Color32::from_rgb(189, 237, 208)
    };
    let pour = mask.lerp_to_gamma(contrast, 0.12);
    let trace = mask.lerp_to_gamma(contrast, 0.42);
    let edge = mask.lerp_to_gamma(contrast, 0.67);
    let gold = Color32::from_rgb(239, 191, 102);
    let studio = Color32::from_rgb(25, 30, 39);
    let image = RgbaImage::from_fn(w, h, |x, y| {
        let light = 1.0 - 0.35 * x as f32 / w as f32 - 0.65 * y as f32 / h as f32;
        let color = if silhouette.get_pixel(x, y)[0] == 0 {
            let shade = shadow.get_pixel(x, y.saturating_sub(h / 55))[0];
            studio
                .lerp_to_gamma(Color32::WHITE, 0.07 * light)
                .lerp_to_gamma(Color32::BLACK, f32::from(shade) * 0.75 / 255.0)
        } else {
            let border = [
                (x.saturating_sub(2), y),
                (x + 2, y),
                (x, y.saturating_sub(2)),
                (x, y + 2),
            ]
            .into_iter()
            .any(|(px, py)| {
                silhouette
                    .get_pixel_checked(px, py)
                    .is_none_or(|p| p[0] == 0)
            });
            let base = match raster.surface.get_pixel(x, y)[0] {
                LAND => gold,
                SILK => silk,
                _ if border => edge,
                TRACK => trace,
                POUR => pour,
                _ => mask,
            };
            base.lerp_to_gamma(Color32::WHITE, 0.11 * light * light)
        };
        Rgba(color.to_array())
    });
    Some(image::imageops::resize(
        &image,
        width,
        height,
        image::imageops::FilterType::Triangle,
    ))
}

/// A small, deliberately illustrative QFN board for pending or unavailable
/// previews. All dimensions below are in a 160 × 100 drawing, independent of DPI.
pub fn paint_pcb_placeholder(
    painter: &Painter,
    rect: Rect,
    top_corners: CornerRadius,
    seed: usize,
) {
    let t = Tokens::get();
    let dark = sparksmith_ui::theme::is_dark();
    let studio = if dark {
        t.file_background
    } else {
        t.panel_header
    };
    painter.rect_filled(rect, top_corners, studio);
    let scale = (rect.width() / 160.0).min(rect.height() / 100.0);
    if scale < 0.3 {
        return;
    }
    let at = |x: f32, y: f32| rect.center() + vec2(x, y) * scale;
    let block = |x, y, w, h| Rect::from_center_size(at(x, y), vec2(w, h) * scale);
    let mask = mask_color(match seed % 4 {
        1 => MaskColour::Blue,
        2 => MaskColour::Purple,
        _ => MaskColour::Green,
    });
    let edge = mask.lerp_to_gamma(Color32::WHITE, if dark { 0.42 } else { 0.28 });
    let gold = Color32::from_rgb(240, 191, 106);
    let silk = Color32::from_rgb(208, 227, 219);
    let chip = Color32::from_rgb(26, 30, 36);
    let trace = Stroke::new(0.82 * scale, mask.lerp_to_gamma(gold, 0.64));
    let half = 62.0 + ((seed >> 3) % 4) as f32 * 2.0;
    let board = block(0.0, 0.0, half * 2.0, 78.0);
    painter.add(
        egui::epaint::Shadow {
            offset: [0, 3],
            blur: 10,
            spread: 0,
            color: Color32::from_black_alpha(if dark { 150 } else { 72 }),
        }
        .as_shape(board, t.radius_lg),
    );
    let corners = [
        (-half + 5.0, -39.0),
        (half - 5.0, -39.0),
        (half, -34.0),
        (half, 34.0),
        (half - 5.0, 39.0),
        (-half + 5.0, 39.0),
        (-half, 34.0),
        (-half, -34.0),
    ];
    for (dy, fill, stroke) in [
        (1.7, mask.lerp_to_gamma(Color32::BLACK, 0.55), Stroke::NONE),
        (0.0, mask, Stroke::new(0.8 * scale, edge)),
    ] {
        painter.add(egui::Shape::convex_polygon(
            corners.iter().map(|&(x, y)| at(x, y + dy)).collect(),
            fill,
            stroke,
        ));
    }
    let cx = ((seed >> 1) % 5) as f32 * 3.0 - 6.0;
    let via = |x, y| {
        painter.circle_filled(at(x, y), 1.25 * scale, gold);
        painter.circle_filled(at(x, y), 0.64 * scale, chip);
    };

    for side in [-1.0, 1.0] {
        let x = side * (half - 8.0);
        for y in [-31.0, 31.0] {
            painter.circle_stroke(at(x, y), 5.4 * scale, Stroke::new(0.55 * scale, silk));
            painter.circle_filled(at(x, y), 4.3 * scale, gold);
            painter.circle_filled(at(x, y), 2.85 * scale, chip);
            painter.circle_filled(at(x, y + 0.6), 2.3 * scale, studio);
        }
        // Fan out to a bank of plated vias. Offset adjacent bends to keep
        // the diagonal portions parallel, with a 45° miter at each end.
        for pin in 0..8 {
            let y = (pin as f32 - 3.5) * 3.25;
            let turn = cx + side * (21.0 + (3.5 - y.abs() / 3.25) * 2.0);
            let rise = y.signum() * (4.0 + y.abs() * 0.32);
            let end = side * (half - 10.0);
            painter.add(egui::Shape::line(
                vec![
                    at(cx + side * 15.0, y),
                    at(turn, y),
                    at(turn + side * rise.abs(), y + rise),
                    at(end, y + rise),
                ],
                trace,
            ));
            via(end, y + rise);
            painter.rect_filled(block(cx + side * 15.5, y, 4.0, 1.72), 0, gold);
            painter.rect_filled(block(cx + y, side * 15.5, 1.72, 4.0), 0, gold);
            let tail = side * (24.0 + (pin % 3) as f32 * 3.0);
            painter.line_segment([at(cx + y, side * 17.5), at(cx + y, tail)], trace);
            via(cx + y, tail);
        }
        // Ceramic bypass parts with silver end caps and silk polarity marks.
        for row in [-1.0, 1.0] {
            for j in 0..3 {
                let px = side * (23.0 + 7.0 * j as f32);
                let py = row * (26.0 + ((seed >> 5) % 3) as f32);
                painter.rect_filled(block(px, py, 4.0, 9.0), 1, silk);
                painter.rect_filled(block(px, py, 4.2, 5.6), 1, Color32::from_rgb(185, 141, 93));
            }
            painter.line_segment(
                [at(side * 19.0, row * 34.0), at(side * 41.0, row * 34.0)],
                Stroke::new(0.65 * scale, silk),
            );
        }
    }
    let body = block(cx, 0.0, 30.0, 30.0);
    painter.rect(
        body,
        1,
        chip,
        Stroke::new(0.8 * scale, Color32::from_gray(83)),
        egui::StrokeKind::Inside,
    );
    painter.circle_filled(at(cx - 11.0, -11.0), 1.35 * scale, silk);
    painter.circle_filled(at(cx - 17.0, -17.0), 1.1 * scale, silk);
    if scale >= 0.9 {
        painter.text(
            at(cx, 0.0),
            egui::Align2::CENTER_CENTER,
            "U1",
            egui::FontId::monospace(6.0 * scale),
            Color32::from_gray(173),
        );
        painter.text(
            at(-44.0, -27.0),
            egui::Align2::CENTER_CENTER,
            "C1",
            egui::FontId::monospace(4.5 * scale),
            silk,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::Engine;

    #[test]
    fn drawn_copper_preserves_a_cutout_and_flips_board_y() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut raster = Raster {
            center: [5.0, 5.0],
            scale: 1.0,
            surface: image::GrayImage::new(10, 10),
            crossings: vec![Vec::new(); 10],
            remaining: 1000,
        };
        let outer = vec![[1.0, 4.0], [9.0, 4.0], [9.0, 9.0], [1.0, 9.0]];
        let hole = vec![[3.0, 5.0], [5.0, 5.0], [5.0, 7.0], [3.0, 7.0]];
        raster
            .paint_rings([Some(outer), Some(hole)], POUR)
            .ok_or("rasterization failed")?;
        let image = raster.surface;
        assert_eq!(
            image.pixels().filter(|p| p[0] == POUR).count(),
            8 * 5 - 2 * 2
        );
        assert_eq!(image.get_pixel(4, 3)[0], 0);
        assert_eq!(image.get_pixel(4, 2)[0], POUR);
        assert_eq!(image.get_pixel(4, 7)[0], 0);
        Ok(())
    }

    #[test]
    fn renders_and_caches_640x400_thumbnail_keyed_by_path_and_mtime()
    -> Result<(), Box<dyn std::error::Error>> {
        let _scope = sparksmith_core::library::standards::Context::fixture()?.enter();
        let dir = tempfile::tempdir()?;
        let cache_dir = dir.path().join("thumbnails");
        let project_path = dir.path().join("demo.sparksmith");
        std::fs::write(&project_path, "{}")?;
        let mtime = file_mtime_ns(&project_path);

        let engine = Engine::demo()?;
        let rendered =
            render_and_store_thumbnail(&cache_dir, &project_path, mtime, engine.project())
                .ok_or("thumbnail render returned None")?;
        assert_eq!(rendered.size, [THUMB_WIDTH as usize, THUMB_HEIGHT as usize]);

        let png_path = thumbnail_png_path(&cache_dir, &project_path);
        assert!(
            png_path.is_file(),
            "cached PNG written to {}",
            png_path.display()
        );

        let reloaded = load_cached_thumbnail(&cache_dir, &project_path, mtime)
            .ok_or("cached thumbnail should reload with matching mtime")?;
        assert_eq!(reloaded.size, [THUMB_WIDTH as usize, THUMB_HEIGHT as usize]);

        assert!(
            rendered.pixels == reloaded.pixels,
            "PNG roundtrip changed the pixels"
        );
        let stale = load_cached_thumbnail(&cache_dir, &project_path, mtime.map(|n| n + 1));
        assert!(
            stale.is_none(),
            "changed mtime must invalidate cached thumbnail"
        );
        std::fs::write(thumbnail_meta_path(&cache_dir, &project_path), "bad stamp")?;
        assert!(load_cached_thumbnail(&cache_dir, &project_path, mtime).is_none());
        Ok(())
    }

    #[test]
    fn requests_coalesce_and_a_new_stamp_supersedes_an_active_load() {
        let ctx = egui::Context::default();
        let path = PathBuf::new();
        let (sender, result) = channel();
        let mut thumbs = ProjectThumbnails::new(None);
        // Hold one result in flight so no filesystem timing is involved.
        thumbs.active = Some(Active {
            path: path.clone(),
            result,
        });
        thumbs.entries.push_back(Entry {
            path: path.clone(),
            requested: Some(1),
            actual: None,
            texture: None,
        });
        for stamp in [1, 2, 2, 3] {
            assert!(thumbs.texture_for(&ctx, &path, Some(stamp)).is_none());
        }
        assert_eq!(thumbs.pending.len(), 1);
        assert_eq!(
            thumbs.entries.front().and_then(|entry| entry.requested),
            Some(3)
        );
        assert!(
            sender
                .send((
                    Some(1),
                    Some(egui::ColorImage::filled([1, 1], Color32::WHITE))
                ))
                .is_ok()
        );
        thumbs.poll(&ctx);
        assert!(
            thumbs
                .entries
                .front()
                .is_some_and(|entry| entry.texture.is_none())
        );
    }

    #[test]
    fn cold_open_replaces_stale_pixels_without_a_save() -> Result<(), Box<dyn std::error::Error>> {
        let _scope = sparksmith_core::library::standards::Context::fixture()?.enter();
        let dir = tempfile::tempdir()?;
        let cache = dir.path().join("thumbnails");
        let project_path = dir.path().join("cold.sparksmith");
        let mut file = Engine::demo()?.to_file();
        let ctx = egui::Context::default();
        let mut thumbs = ProjectThumbnails::new(Some(cache.clone()));
        let mut previous: Option<Vec<Color32>> = None;
        for mask in [MaskColour::Green, MaskColour::Blue] {
            file.project.fabrication.mask_colour = mask;
            sparksmith_io::write_project(&project_path, &file)?;
            let stamp = file_mtime_ns(&project_path).ok_or("missing timestamp")?;
            if previous.is_some() {
                // Force a stale sidecar even on coarse timestamp filesystems.
                std::fs::write(thumbnail_meta_path(&cache, &project_path), "0")?;
                thumbs = ProjectThumbnails::new(Some(cache.clone()));
            }
            assert!(
                thumbs
                    .texture_for(&ctx, &project_path, Some(stamp))
                    .is_none()
            );
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            let size = loop {
                thumbs.poll(&ctx);
                if let Some((_, size)) = thumbs.texture_for(&ctx, &project_path, Some(stamp)) {
                    break size;
                }
                if thumbs.active.is_none() || std::time::Instant::now() > deadline {
                    return Err("thumbnail worker did not produce a texture".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            };
            assert_eq!(size, vec2(640.0, 400.0));
            let pixels =
                load_cached_thumbnail(&cache, &project_path, Some(stamp)).ok_or("missing cache")?;
            if let Some(old) = previous {
                assert!(
                    pixels.pixels != old,
                    "mask change must replace stale pixels"
                );
            }
            previous = Some(pixels.pixels);
        }
        Ok(())
    }

    #[test]
    fn placeholder_paints_cleanly_in_dark_and_light_themes() {
        for dark in [true, false] {
            sparksmith_ui::theme::set_dark(dark);
            let ctx = egui::Context::default();
            let out = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
                let (rect, _) = ui.allocate_exact_size(vec2(220.0, 120.0), egui::Sense::hover());
                paint_pcb_placeholder(
                    ui.painter(),
                    rect,
                    CornerRadius {
                        nw: 6,
                        ne: 6,
                        sw: 0,
                        se: 0,
                    },
                    usize::from(dark),
                );
            });
            assert!(!out.shapes.is_empty());
        }
    }
}
