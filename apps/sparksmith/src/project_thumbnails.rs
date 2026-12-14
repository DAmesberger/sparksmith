//! Async non-blocking cached project thumbnails for the Home screen.
//!
//! Thumbnails are stored as `320×200` PNGs under
//! `<SPARKSMITH_CACHE_DIR>/thumbnails/<path-hash>.png` alongside a small
//! `.mtime` sidecar recording the project file's canonical path and last
//! modification timestamp.
//!
//! **Performance invariant:** thumbnail generation NEVER runs synchronously
//! inside `File › Save` (`Cmd+S`). Captures are scheduled asynchronously on a
//! throttled background worker after a save completes, and disk loads happen
//! off the UI thread. Whenever no cached PNG exists yet, callers paint the
//! stylized dark-green PCB vector graphic placeholder via
//! [`paint_pcb_placeholder`].

use egui::{
    Color32, CornerRadius, Painter, Rect, Stroke, TextureHandle, TextureId, Vec2, pos2, vec2,
};
use image::{ImageBuffer, Rgba};
use sparksmith_core::{MaskColour, Project};
use sparksmith_ui::theme::Tokens;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{SystemTime, UNIX_EPOCH};

/// Cached thumbnail width in pixels.
pub const THUMB_WIDTH: u32 = 320;
/// Cached thumbnail height in pixels.
pub const THUMB_HEIGHT: u32 = 200;

/// Minimum interval between background thumbnail captures so rapid saves never
/// queue duplicate renders.
const CAPTURE_MIN_INTERVAL_SECS: f64 = 3.0;

#[derive(Clone)]
enum ThumbEntry {
    Loading {
        mtime_ns: Option<u128>,
    },
    Ready {
        mtime_ns: Option<u128>,
        handle: TextureHandle,
    },
    Missing {
        mtime_ns: Option<u128>,
    },
}

struct LoadedThumb {
    path: PathBuf,
    mtime_ns: Option<u128>,
    image: Option<egui::ColorImage>,
}

struct CapturedThumb {
    path: PathBuf,
    mtime_ns: Option<u128>,
    image: Option<egui::ColorImage>,
}

/// Non-blocking thumbnail cache owned by [`crate::app::App`].
pub struct ProjectThumbnails {
    cache_dir: Option<PathBuf>,
    entries: HashMap<PathBuf, ThumbEntry>,
    load_tx: Sender<LoadedThumb>,
    load_rx: Receiver<LoadedThumb>,
    capture_rx: Option<Receiver<CapturedThumb>>,
    last_capture_at: Option<f64>,
}

impl Default for ProjectThumbnails {
    fn default() -> Self {
        Self::new(default_cache_dir())
    }
}

impl ProjectThumbnails {
    /// Create a thumbnail cache backed by `cache_dir` (e.g.
    /// `<SPARKSMITH_CACHE_DIR>/thumbnails`).
    pub fn new(cache_dir: Option<PathBuf>) -> Self {
        let (load_tx, load_rx) = channel();
        Self {
            cache_dir,
            entries: HashMap::new(),
            load_tx,
            load_rx,
            capture_rx: None,
            last_capture_at: None,
        }
    }

    /// Drain completed off-thread loads and background captures into GPU
    /// textures. Safe and cheap to call every frame.
    pub fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(loaded) = self.load_rx.try_recv() {
            let entry = match loaded.image {
                Some(image) => {
                    let key = format!("project-thumb-{}", path_hash(&loaded.path));
                    let handle = ctx.load_texture(key, image, egui::TextureOptions::LINEAR);
                    ThumbEntry::Ready {
                        mtime_ns: loaded.mtime_ns,
                        handle,
                    }
                }
                None => ThumbEntry::Missing {
                    mtime_ns: loaded.mtime_ns,
                },
            };
            self.entries.insert(loaded.path, entry);
        }

        if let Some(rx) = &self.capture_rx {
            match rx.try_recv() {
                Ok(captured) => {
                    self.capture_rx = None;
                    if let Some(image) = captured.image {
                        let key = format!("project-thumb-{}", path_hash(&captured.path));
                        let handle = ctx.load_texture(key, image, egui::TextureOptions::LINEAR);
                        self.entries.insert(
                            captured.path,
                            ThumbEntry::Ready {
                                mtime_ns: captured.mtime_ns,
                                handle,
                            },
                        );
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.capture_rx = None;
                }
            }
        }
    }

    /// Return the cached thumbnail texture for `path`, kicking off an off-thread
    /// disk read if the cache entry has not been checked for `mtime_ns` yet.
    ///
    /// Never blocks the UI thread on disk IO or PNG decoding.
    pub fn texture_for(
        &mut self,
        ctx: &egui::Context,
        path: &Path,
        mtime_ns: Option<u128>,
    ) -> Option<(TextureId, Vec2)> {
        if let Some(entry) = self.entries.get(path) {
            match entry {
                ThumbEntry::Ready {
                    mtime_ns: cached,
                    handle,
                } if *cached == mtime_ns => {
                    return Some((handle.id(), handle.size_vec2()));
                }
                ThumbEntry::Loading { mtime_ns: cached }
                | ThumbEntry::Missing { mtime_ns: cached }
                    if *cached == mtime_ns =>
                {
                    return None;
                }
                _ => {}
            }
        }

        let Some(dir) = self.cache_dir.clone() else {
            self.entries
                .insert(path.to_path_buf(), ThumbEntry::Missing { mtime_ns });
            return None;
        };

        self.entries
            .insert(path.to_path_buf(), ThumbEntry::Loading { mtime_ns });
        let tx = self.load_tx.clone();
        let req_path = path.to_path_buf();
        let repaint = ctx.clone();
        let _ = std::thread::Builder::new()
            .name("sparksmith-thumb-load".into())
            .spawn(move || {
                let image = load_cached_thumbnail(&dir, &req_path, mtime_ns);
                let _ = tx.send(LoadedThumb {
                    path: req_path,
                    mtime_ns,
                    image,
                });
                repaint.request_repaint();
            });
        None
    }

    /// Schedule an asynchronous background thumbnail capture for `path` after a
    /// project save.
    ///
    /// Throttled so rapid saves never queue duplicate work, and strictly off
    /// the save critical path.
    pub fn schedule_capture(
        &mut self,
        ctx: &egui::Context,
        path: PathBuf,
        project: Arc<Project>,
        now: f64,
    ) {
        if self.capture_rx.is_some() {
            return;
        }
        if self
            .last_capture_at
            .is_some_and(|at| now >= at && now - at < CAPTURE_MIN_INTERVAL_SECS)
        {
            return;
        }
        let Some(dir) = self.cache_dir.clone() else {
            return;
        };
        self.last_capture_at = Some(now);
        let (tx, rx) = channel();
        self.capture_rx = Some(rx);
        let repaint = ctx.clone();
        if std::thread::Builder::new()
            .name("sparksmith-thumb-capture".into())
            .spawn(move || {
                let mtime_ns = file_mtime_ns(&path);
                let image = render_and_store_thumbnail(&dir, &path, mtime_ns, &project);
                let _ = tx.send(CapturedThumb {
                    path,
                    mtime_ns,
                    image,
                });
                repaint.request_repaint();
            })
            .is_err()
        {
            self.capture_rx = None;
        }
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

/// Read and decode a cached thumbnail PNG if present and still fresh for
/// `expected_mtime_ns`.
pub fn load_cached_thumbnail(
    cache_dir: &Path,
    project_path: &Path,
    expected_mtime_ns: Option<u128>,
) -> Option<egui::ColorImage> {
    let png_path = thumbnail_png_path(cache_dir, project_path);
    if !png_path.is_file() {
        return None;
    }
    if let Some(expected) = expected_mtime_ns {
        let meta_path = thumbnail_meta_path(cache_dir, project_path);
        if let Ok(stored) = std::fs::read_to_string(&meta_path) {
            let stored_ns = stored.trim().parse::<u128>().ok();
            if stored_ns != Some(expected) {
                return None;
            }
        }
    }
    let bytes = std::fs::read(&png_path).ok()?;
    let rgba = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
        .ok()?
        .to_rgba8();
    let (w, h) = rgba.dimensions();
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [w as usize, h as usize],
        rgba.as_raw(),
    ))
}

/// Render a fast `320×200` 2D board preview PNG from `project` and store it
/// atomically under `cache_dir`. Returns the decoded image for immediate UI
/// texture upload.
pub fn render_and_store_thumbnail(
    cache_dir: &Path,
    project_path: &Path,
    mtime_ns: Option<u128>,
    project: &Project,
) -> Option<egui::ColorImage> {
    let (rgba, png_bytes) = render_board_thumbnail_png(project, THUMB_WIDTH, THUMB_HEIGHT)?;
    if std::fs::create_dir_all(cache_dir).is_err() {
        return None;
    }
    let png_path = thumbnail_png_path(cache_dir, project_path);
    let tmp_path = cache_dir.join(format!("{}.png.tmp", path_hash(project_path)));
    if std::fs::write(&tmp_path, &png_bytes).is_ok() {
        let _ = std::fs::rename(&tmp_path, &png_path);
    }
    let stamp = mtime_ns.or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_nanos())
    });
    if let Some(ns) = stamp {
        let _ = std::fs::write(thumbnail_meta_path(cache_dir, project_path), ns.to_string());
    }
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [THUMB_WIDTH as usize, THUMB_HEIGHT as usize],
        rgba.as_raw(),
    ))
}

/// Rendered RGBA bitmap and encoded PNG bytes for a cached board thumbnail.
pub type RenderedThumbnail = (ImageBuffer<Rgba<u8>, Vec<u8>>, Vec<u8>);

struct MaskPalette {
    bg: Rgba<u8>,
    board_fill: Rgba<u8>,
    board_edge: Rgba<u8>,
    trace_col: Rgba<u8>,
    part_fill: Rgba<u8>,
    part_edge: Rgba<u8>,
}

/// Render a crisp top-down stylized `width×height` PNG preview of `project`
/// purely on CPU so background captures never stall the GPU or save path.
pub fn render_board_thumbnail_png(
    project: &Project,
    width: u32,
    height: u32,
) -> Option<RenderedThumbnail> {
    if width < 16 || height < 16 {
        return None;
    }
    let MaskPalette {
        bg,
        board_fill,
        board_edge,
        trace_col,
        part_fill,
        part_edge,
    } = mask_palette(project.fabrication.mask_colour);

    let mut img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_pixel(width, height, bg);

    let [raw_bw, raw_bh] = project.board_size_mm();
    let bw = raw_bw.max(1.0);
    let bh = raw_bh.max(1.0);
    let margin = 22.0_f64;
    let avail_w = (f64::from(width) - 2.0 * margin).max(16.0);
    let avail_h = (f64::from(height) - 2.0 * margin).max(16.0);
    let scale = (avail_w / bw).min(avail_h / bh);
    let draw_w = (bw * scale).round().max(12.0);
    let draw_h = (bh * scale).round().max(12.0);
    let ox = ((f64::from(width) - draw_w) * 0.5).round();
    let oy = ((f64::from(height) - draw_h) * 0.5).round();

    let to_px = |x_mm: f64, y_mm: f64| -> (i32, i32) {
        let px = (ox + x_mm * scale).round() as i32;
        let py = (oy + (bh - y_mm) * scale).round() as i32;
        (px, py)
    };

    // Board substrate rectangle + 2px crisp outline.
    fill_rect(
        &mut img,
        ox as i32,
        oy as i32,
        draw_w as i32,
        draw_h as i32,
        board_fill,
    );
    stroke_rect(
        &mut img,
        ox as i32,
        oy as i32,
        draw_w as i32,
        draw_h as i32,
        2,
        board_edge,
    );

    // Copper tracks (up to 400 segments so even huge boards finish in ~1 ms).
    for track in project.tracks.iter().take(400) {
        let start = track.start_mm();
        let end = track.end_mm();
        let a = to_px(start[0], start[1]);
        let b = to_px(end[0], end[1]);
        let thick = ((track.width_mm() * scale).round() as i32).clamp(1, 3);
        draw_line(&mut img, a, b, thick, trace_col);
    }

    // Placed component footprints as crisp IC / passive blocks.
    for placement in project.placements.iter().take(250) {
        let pos = placement.position_mm();
        let (cx, cy) = to_px(pos[0], pos[1]);
        let is_ic = project.instance(placement.instance).is_some_and(|inst| {
            inst.designator.starts_with('U') || inst.designator.starts_with('J')
        });
        let half_w = if is_ic {
            (4.5 * scale).round() as i32
        } else {
            (1.8 * scale).round() as i32
        }
        .clamp(3, 28);
        let half_h = if is_ic {
            (4.5 * scale).round() as i32
        } else {
            (1.2 * scale).round() as i32
        }
        .clamp(3, 24);
        fill_rect(
            &mut img,
            cx - half_w,
            cy - half_h,
            half_w * 2,
            half_h * 2,
            part_fill,
        );
        stroke_rect(
            &mut img,
            cx - half_w,
            cy - half_h,
            half_w * 2,
            half_h * 2,
            1,
            part_edge,
        );
    }

    // If the board is still blank (no placements or tracks), draw a clean
    // schematic-style reference motif inside the board so it never looks empty.
    if project.placements.is_empty() && project.tracks.is_empty() {
        let x0 = ox as i32;
        let y0 = oy as i32;
        let w = draw_w as i32;
        let h = draw_h as i32;
        let ic_x = x0 + (w * 38) / 100;
        let ic_y = y0 + (h * 30) / 100;
        let ic_w = (w * 24) / 100;
        let ic_h = (h * 40) / 100;
        draw_line(
            &mut img,
            (x0 + w / 8, y0 + h / 4),
            (ic_x, y0 + h / 4),
            2,
            trace_col,
        );
        draw_line(
            &mut img,
            (ic_x + ic_w, y0 + h / 2),
            (x0 + (w * 7) / 8, y0 + h / 2),
            2,
            trace_col,
        );
        draw_line(
            &mut img,
            (ic_x + ic_w / 2, ic_y + ic_h),
            (ic_x + ic_w / 2, y0 + (h * 84) / 100),
            2,
            trace_col,
        );
        fill_rect(&mut img, ic_x, ic_y, ic_w, ic_h, part_fill);
        stroke_rect(&mut img, ic_x, ic_y, ic_w, ic_h, 1, part_edge);
    }

    let mut png_bytes = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut png_bytes);
    img.write_to(&mut cursor, image::ImageFormat::Png).ok()?;
    Some((img, png_bytes))
}

fn mask_palette(mask: MaskColour) -> MaskPalette {
    let bg = Rgba([22, 46, 31, 255]);
    let gold = Rgba([214, 173, 74, 255]);
    let part = Rgba([24, 34, 30, 255]);
    match mask {
        MaskColour::Green => MaskPalette {
            bg,
            board_fill: Rgba([28, 68, 42, 255]),
            board_edge: Rgba([95, 191, 128, 255]),
            trace_col: gold,
            part_fill: part,
            part_edge: Rgba([116, 204, 146, 255]),
        },
        MaskColour::Blue => MaskPalette {
            bg: Rgba([20, 34, 54, 255]),
            board_fill: Rgba([27, 52, 84, 255]),
            board_edge: Rgba([112, 168, 232, 255]),
            trace_col: gold,
            part_fill: Rgba([22, 28, 40, 255]),
            part_edge: Rgba([130, 184, 240, 255]),
        },
        MaskColour::Red => MaskPalette {
            bg: Rgba([54, 22, 24, 255]),
            board_fill: Rgba([86, 30, 34, 255]),
            board_edge: Rgba([224, 118, 122, 255]),
            trace_col: gold,
            part_fill: Rgba([38, 20, 22, 255]),
            part_edge: Rgba([232, 144, 146, 255]),
        },
        MaskColour::Purple => MaskPalette {
            bg: Rgba([40, 24, 54, 255]),
            board_fill: Rgba([62, 34, 86, 255]),
            board_edge: Rgba([176, 134, 224, 255]),
            trace_col: gold,
            part_fill: Rgba([30, 22, 40, 255]),
            part_edge: Rgba([190, 152, 234, 255]),
        },
        MaskColour::Black => MaskPalette {
            bg: Rgba([24, 26, 30, 255]),
            board_fill: Rgba([34, 38, 44, 255]),
            board_edge: Rgba([132, 142, 156, 255]),
            trace_col: gold,
            part_fill: Rgba([18, 20, 24, 255]),
            part_edge: Rgba([158, 168, 180, 255]),
        },
        MaskColour::White => MaskPalette {
            bg: Rgba([42, 46, 52, 255]),
            board_fill: Rgba([218, 222, 226, 255]),
            board_edge: Rgba([116, 126, 138, 255]),
            trace_col: Rgba([186, 140, 48, 255]),
            part_fill: Rgba([48, 54, 62, 255]),
            part_edge: Rgba([92, 102, 114, 255]),
        },
        MaskColour::Yellow | MaskColour::Clear => MaskPalette {
            bg: Rgba([48, 40, 18, 255]),
            board_fill: Rgba([98, 82, 28, 255]),
            board_edge: Rgba([226, 196, 86, 255]),
            trace_col: Rgba([244, 212, 112, 255]),
            part_fill: Rgba([36, 32, 20, 255]),
            part_edge: Rgba([234, 208, 112, 255]),
        },
    }
}

fn fill_rect(
    img: &mut ImageBuffer<Rgba<u8>, Vec<u8>>,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    color: Rgba<u8>,
) {
    let max_x = img.width() as i32;
    let max_y = img.height() as i32;
    let x0 = x.clamp(0, max_x);
    let y0 = y.clamp(0, max_y);
    let x1 = (x + w).clamp(0, max_x);
    let y1 = (y + h).clamp(0, max_y);
    for py in y0..y1 {
        for px in x0..x1 {
            img.put_pixel(px as u32, py as u32, color);
        }
    }
}

fn stroke_rect(
    img: &mut ImageBuffer<Rgba<u8>, Vec<u8>>,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    thick: i32,
    color: Rgba<u8>,
) {
    fill_rect(img, x, y, w, thick, color);
    fill_rect(img, x, y + h - thick, w, thick, color);
    fill_rect(img, x, y, thick, h, color);
    fill_rect(img, x + w - thick, y, thick, h, color);
}

fn draw_line(
    img: &mut ImageBuffer<Rgba<u8>, Vec<u8>>,
    a: (i32, i32),
    b: (i32, i32),
    thick: i32,
    color: Rgba<u8>,
) {
    let dx = (b.0 - a.0).abs();
    let dy = (b.1 - a.1).abs();
    let steps = dx.max(dy).max(1);
    let half = thick / 2;
    for s in 0..=steps {
        let t = s as f32 / steps as f32;
        let x = (a.0 as f32 + (b.0 - a.0) as f32 * t).round() as i32;
        let y = (a.1 as f32 + (b.1 - a.1) as f32 * t).round() as i32;
        fill_rect(img, x - half, y - half, thick.max(1), thick.max(1), color);
    }
}

/// Paint a crisp stylized dark-green PCB vector graphic placeholder when a
/// recent project does not yet have a cached PNG thumbnail.
///
/// Adapts cleanly to Dark and Light themes while keeping the distinctive PCB
/// board outline, IC silhouettes, and gold copper traces from the Home design.
pub fn paint_pcb_placeholder(
    painter: &Painter,
    rect: Rect,
    top_corners: CornerRadius,
    seed: usize,
) {
    let t = Tokens::get();
    let dark = u16::from(t.panel.r()) + u16::from(t.panel.g()) + u16::from(t.panel.b()) < 384;
    let bg = if dark {
        Color32::from_rgb(20, 48, 30)
    } else {
        Color32::from_rgb(29, 68, 43)
    };
    let board_edge = if dark {
        Color32::from_rgb(78, 178, 110)
    } else {
        Color32::from_rgb(104, 206, 136)
    };
    let ic_fill = Color32::from_rgb(18, 32, 24);
    let trace = Color32::from_rgb(218, 175, 76);

    painter.rect_filled(rect, top_corners, bg);

    // Inner PCB outline centered inside the thumbnail slot.
    let pad_x = (rect.width() * 0.16).clamp(14.0, 28.0);
    let pad_y = (rect.height() * 0.16).clamp(12.0, 22.0);
    let board = rect.shrink2(vec2(pad_x, pad_y));
    if board.width() < 24.0 || board.height() < 18.0 {
        return;
    }
    painter.rect_stroke(
        board,
        CornerRadius::same(3),
        Stroke::new(1.2, board_edge),
        egui::StrokeKind::Inside,
    );

    // Alternate IC placement slightly across cards so adjacent placeholders feel distinct.
    let flip = seed % 2 == 1;
    let bw = board.width();
    let bh = board.height();
    let ic_center = if flip {
        pos2(board.left() + bw * 0.36, board.top() + bh * 0.42)
    } else {
        pos2(board.left() + bw * 0.48, board.top() + bh * 0.44)
    };
    let ic_size = vec2((bw * 0.24).clamp(14.0, 32.0), (bh * 0.40).clamp(14.0, 30.0));
    let ic_rect = Rect::from_center_size(ic_center, ic_size);

    let aux_center = if flip {
        pos2(board.left() + bw * 0.70, board.top() + bh * 0.62)
    } else {
        pos2(board.left() + bw * 0.22, board.top() + bh * 0.68)
    };
    let aux_rect = Rect::from_center_size(
        aux_center,
        vec2((bw * 0.15).clamp(10.0, 22.0), (bh * 0.22).clamp(8.0, 16.0)),
    );

    // Gold copper trace segments and via pads.
    let trace_stroke = Stroke::new(1.3, trace);
    let top_y = board.top() + bh * 0.22;
    let mid_y = ic_rect.center().y;
    painter.line_segment(
        [
            pos2(board.left() + bw * 0.12, top_y),
            pos2(ic_rect.left(), top_y),
        ],
        trace_stroke,
    );
    painter.line_segment(
        [
            pos2(ic_rect.right(), mid_y),
            pos2(board.right() - bw * 0.12, mid_y),
        ],
        trace_stroke,
    );
    painter.line_segment(
        [
            pos2(ic_rect.center().x, ic_rect.bottom()),
            pos2(ic_rect.center().x, board.bottom() - bh * 0.12),
        ],
        trace_stroke,
    );
    painter.line_segment(
        [
            pos2(aux_rect.center().x, aux_rect.top()),
            pos2(aux_rect.center().x, mid_y),
        ],
        trace_stroke,
    );
    for via in [
        pos2(board.left() + bw * 0.12, top_y),
        pos2(board.right() - bw * 0.12, mid_y),
        pos2(ic_rect.center().x, board.bottom() - bh * 0.12),
    ] {
        painter.circle_filled(via, 2.2, trace);
    }

    // IC silhouettes on top of traces.
    painter.rect(
        ic_rect,
        CornerRadius::same(2),
        ic_fill,
        Stroke::new(1.1, board_edge),
        egui::StrokeKind::Inside,
    );
    painter.rect(
        aux_rect,
        CornerRadius::same(2),
        ic_fill,
        Stroke::new(1.0, board_edge),
        egui::StrokeKind::Inside,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::Engine;

    #[test]
    fn renders_and_caches_320x200_thumbnail_keyed_by_path_and_mtime()
    -> Result<(), Box<dyn std::error::Error>> {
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

        let stale = load_cached_thumbnail(&cache_dir, &project_path, mtime.map(|n| n + 1));
        assert!(
            stale.is_none(),
            "changed mtime must invalidate cached thumbnail"
        );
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
