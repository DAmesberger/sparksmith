//! Deterministic website media capture driver (`SPARKSMITH_CAPTURE_SPEC`).
//!
//! Dormant during normal runs: only activates when `SPARKSMITH_CAPTURE_SPEC`
//! points to a JSON capture spec written by `cargo xtask record-website`.
//! Launches at exact native 16:10 (`1600×1000`) with zero welcome/recovery
//! modals, settles background 3D builds and copper fills before frame 0,
//! drives eased scripted camera poses and timed workspace cues, and captures
//! pixel-exact frames via `egui::ViewportCommand::Screenshot`.
use super::{App, chrome};
use crate::issues::{Locate, Summary};
use crate::layer_view::{LayerView, ViewLayer};
use crate::pcb_editor::PcbMode;
use crate::scene::Display;
use crate::shell::Workspace;
use sparksmith_core::{BoardShape, Layer, Operation};
use std::path::{Path, PathBuf};

/// Environment variable naming the JSON capture spec file.
pub(crate) const SPEC_ENV: &str = "SPARKSMITH_CAPTURE_SPEC";

/// Window size requested by `SPARKSMITH_CAPTURE_SPEC`, read before the window
/// opens so `main.rs` creates an exact undecorated native viewport.
pub(crate) fn requested_window_size() -> Option<[f32; 2]> {
    let spec = CaptureSpec::from_env()?;
    Some([spec.width as f32, spec.height as f32])
}

#[derive(Clone, Debug)]
struct CameraPose {
    yaw_deg: f64,
    pitch_deg: f64,
    distance_scale: f64,
}

#[derive(Clone, Debug)]
enum CaptureCue {
    SetPcbMode { frame: u32, mode: String },
    SetBoardWidthMm { frame: u32, width_mm: f64 },
    TogglePeel { frame: u32, peeled: bool },
    SelectPart { frame: u32, designator: String },
    FitView { frame: u32 },
}

#[derive(Clone, Debug)]
struct CaptureSpec {
    slug: String,
    out_dir: PathBuf,
    width: u32,
    height: u32,
    fps: u32,
    frames: u32,
    workspace: String,
    pcb_mode: Option<String>,
    show_browser: bool,
    show_assistant: bool,
    show_issues_card: bool,
    show_production: bool,
    production_folder: Option<PathBuf>,
    camera_start: Option<CameraPose>,
    camera_end: Option<CameraPose>,
    cues: Vec<CaptureCue>,
}

impl CaptureSpec {
    fn from_env() -> Option<Self> {
        let path = std::env::var_os(SPEC_ENV)?;
        let raw = std::fs::read_to_string(Path::new(&path)).ok()?;
        let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
        Self::parse(&v)
    }

    fn parse(v: &serde_json::Value) -> Option<Self> {
        let slug = v.get("slug")?.as_str()?.to_owned();
        let out_dir = PathBuf::from(v.get("out_dir")?.as_str()?);
        let width = u32::try_from(v.get("width")?.as_u64()?).ok()?;
        let height = u32::try_from(v.get("height")?.as_u64()?).ok()?;
        let fps = u32::try_from(
            v.get("fps")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(30),
        )
        .ok()?;
        let frames = u32::try_from(v.get("frames")?.as_u64()?).ok()?.max(1);
        let workspace = v
            .get("workspace")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("pcb")
            .to_owned();
        let pcb_mode = v
            .get("pcb_mode")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let show_browser = v
            .get("show_browser")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        let show_assistant = v
            .get("show_assistant")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let show_issues_card = v
            .get("show_issues_card")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let show_production = v
            .get("show_production")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let production_folder = v
            .get("production_folder")
            .and_then(serde_json::Value::as_str)
            .map(PathBuf::from);
        let camera_start = v.get("camera_start").and_then(parse_pose);
        let camera_end = v.get("camera_end").and_then(parse_pose);
        let mut cues = Vec::new();
        if let Some(arr) = v.get("cues").and_then(serde_json::Value::as_array) {
            for item in arr {
                if let Some(cue) = parse_cue(item) {
                    cues.push(cue);
                }
            }
        }
        Some(Self {
            slug,
            out_dir,
            width,
            height,
            fps,
            frames,
            workspace,
            pcb_mode,
            show_browser,
            show_assistant,
            show_issues_card,
            show_production,
            production_folder,
            camera_start,
            camera_end,
            cues,
        })
    }
}

fn parse_pose(v: &serde_json::Value) -> Option<CameraPose> {
    Some(CameraPose {
        yaw_deg: v.get("yaw_deg")?.as_f64()?,
        pitch_deg: v.get("pitch_deg")?.as_f64()?,
        distance_scale: v
            .get("distance_scale")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(1.15),
    })
}

fn parse_cue(v: &serde_json::Value) -> Option<CaptureCue> {
    let kind = v.get("kind")?.as_str()?;
    let frame = u32::try_from(v.get("frame")?.as_u64()?).ok()?;
    match kind {
        "set_pcb_mode" => Some(CaptureCue::SetPcbMode {
            frame,
            mode: v.get("mode")?.as_str()?.to_owned(),
        }),
        "set_board_width_mm" => Some(CaptureCue::SetBoardWidthMm {
            frame,
            width_mm: v.get("width_mm")?.as_f64()?,
        }),
        "toggle_peel" => Some(CaptureCue::TogglePeel {
            frame,
            peeled: v.get("peeled")?.as_bool()?,
        }),
        "select_part" => Some(CaptureCue::SelectPart {
            frame,
            designator: v.get("designator")?.as_str()?.to_owned(),
        }),
        "fit_view" => Some(CaptureCue::FitView { frame }),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    WaitOpen,
    Configure,
    WaitSettle {
        stable_frames: u32,
    },
    Capture {
        frame: u32,
        settle_left: u32,
        waiting_screenshot: bool,
    },
    Done,
}

pub(super) struct CaptureDriver {
    spec: CaptureSpec,
    phase: Phase,
    started_at: std::time::Instant,
    captured_width: u32,
    captured_height: u32,
    cue_cursor: usize,
    applied_initial_frame: bool,
    pending_shot: Option<std::sync::mpsc::Receiver<std::sync::Arc<egui::ColorImage>>>,
}

impl CaptureDriver {
    pub(super) fn from_env() -> Option<Self> {
        let spec = CaptureSpec::from_env()?;
        let _ = std::fs::create_dir_all(&spec.out_dir);
        Some(Self {
            spec,
            phase: Phase::WaitOpen,
            started_at: std::time::Instant::now(),
            captured_width: 0,
            captured_height: 0,
            cue_cursor: 0,
            applied_initial_frame: false,
            pending_shot: None,
        })
    }
}

/// Smooth cubic-in-out ease in `[0.0, 1.0]`.
fn smoothstep(t: f64) -> f64 {
    let x = t.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

fn peel_layers(stack: Option<&sparksmith_solidcraft::stack::Stack>) -> LayerView {
    if let Some(stack) = stack {
        LayerView::x_ray(stack)
    } else {
        let mut view = LayerView::default();
        for layer in [
            ViewLayer::Bodies,
            ViewLayer::Markings,
            ViewLayer::Silkscreen(Layer::Top),
            ViewLayer::Mask(Layer::Top),
            ViewLayer::Silkscreen(Layer::Bottom),
            ViewLayer::Mask(Layer::Bottom),
        ] {
            view.set(layer, false);
        }
        view
    }
}

impl App {
    /// Advance the deterministic website capture state machine, if active.
    pub(super) fn step_capture(&mut self, ctx: &egui::Context) {
        let Some(mut driver) = self.capture.take() else {
            return;
        };

        // Guard against an infinite hang if a background job never finishes.
        if driver.started_at.elapsed() > std::time::Duration::from_secs(600)
            && driver.phase != Phase::Done
        {
            eprintln!(
                "capture [{}]: timed out after 600s in phase {:?}",
                driver.spec.slug, driver.phase
            );
            driver.phase = Phase::Done;
            self.closing = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            self.capture = Some(driver);
            return;
        }

        // Always keep welcome, transient "Opened /tmp/..." toasts, and system
        // overlays out of website captures.
        self.welcome = None;
        self.messages_open = false;
        self.parts_band = false;
        self.toasts = crate::kit::toast::Toasts::default();

        match driver.phase {
            Phase::WaitOpen => {
                if !self.files.busy() && self.files.path().is_some() {
                    driver.phase = Phase::Configure;
                }
                ctx.request_repaint();
            }
            Phase::Configure => {
                self.configure_capture_scene(&driver.spec);
                driver.phase = Phase::WaitSettle { stable_frames: 0 };
                ctx.request_repaint();
            }
            Phase::WaitSettle { mut stable_frames } => {
                // Keep enforcing peeled layers once the 3D stack is loaded.
                if driver.spec.pcb_mode.as_deref() == Some("peel")
                    && let Some(stack) = self.scene.viewport.stack().cloned()
                {
                    let want = peel_layers(Some(&stack));
                    if self.pcb.layer_view() != want {
                        self.pcb.set_layer_view(want.clone());
                        self.scene.viewport.set_layers(want);
                        stable_frames = 0;
                    }
                }
                if self.capture_is_settled(&driver.spec) {
                    if let Some(pose) = &driver.spec.camera_start {
                        self.apply_capture_camera(pose);
                    }
                    stable_frames += 1;
                    if stable_frames >= 8 {
                        driver.phase = Phase::Capture {
                            frame: 0,
                            settle_left: 2,
                            waiting_screenshot: false,
                        };
                    } else {
                        driver.phase = Phase::WaitSettle { stable_frames };
                    }
                } else {
                    driver.phase = Phase::WaitSettle { stable_frames: 0 };
                }
                ctx.request_repaint();
            }
            Phase::Capture {
                mut frame,
                mut settle_left,
                mut waiting_screenshot,
            } => {
                if waiting_screenshot {
                    let shot = driver
                        .pending_shot
                        .as_ref()
                        .and_then(|rx| rx.try_recv().ok());
                    if let Some(image) = shot {
                        driver.pending_shot = None;
                        if let Err(err) = save_frame_png(
                            &driver.spec.out_dir,
                            frame,
                            &image,
                            driver.spec.width,
                            driver.spec.height,
                        ) {
                            eprintln!(
                                "capture [{}]: failed to save frame {frame}: {err}",
                                driver.spec.slug
                            );
                        }
                        driver.captured_width = u32::try_from(image.width()).unwrap_or(0);
                        driver.captured_height = u32::try_from(image.height()).unwrap_or(0);
                        waiting_screenshot = false;
                        frame += 1;
                        if frame >= driver.spec.frames {
                            let (errors, warnings) = match self
                                .issues
                                .counted_now(&self.engine, self.workspace)
                            {
                                Summary::Counted { counts, .. } => (counts.error, counts.warning),
                                Summary::NotCounted(_) => (0, 0),
                            };
                            let done_json = serde_json::json!({
                                "slug": driver.spec.slug,
                                "frames": driver.spec.frames,
                                "fps": driver.spec.fps,
                                "requested_width": driver.spec.width,
                                "requested_height": driver.spec.height,
                                "captured_width": driver.captured_width,
                                "captured_height": driver.captured_height,
                                "errors": errors,
                                "warnings": warnings,
                            });
                            let _ = std::fs::write(
                                driver.spec.out_dir.join("capture_done.json"),
                                done_json.to_string(),
                            );
                            driver.phase = Phase::Done;
                            self.closing = true;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            self.capture = Some(driver);
                            return;
                        }
                        // Apply cues & camera for the next frame.
                        let extra_settle = self.apply_frame_state(ctx, &mut driver, frame);
                        settle_left = extra_settle;
                    }
                    driver.phase = Phase::Capture {
                        frame,
                        settle_left,
                        waiting_screenshot,
                    };
                    ctx.request_repaint();
                } else {
                    if frame == 0 && !driver.applied_initial_frame {
                        driver.applied_initial_frame = true;
                        let extra = self.apply_frame_state(ctx, &mut driver, 0);
                        settle_left = settle_left.max(extra);
                    }
                    if !self.capture_is_settled(&driver.spec) {
                        driver.phase = Phase::Capture {
                            frame,
                            settle_left: settle_left.max(2),
                            waiting_screenshot: false,
                        };
                        ctx.request_repaint();
                    } else if settle_left > 0 {
                        driver.phase = Phase::Capture {
                            frame,
                            settle_left: settle_left - 1,
                            waiting_screenshot: false,
                        };
                        ctx.request_repaint();
                    } else {
                        let (tx, rx) = std::sync::mpsc::channel();
                        let wake = ctx.clone();
                        ctx.request_screenshot(move |image| {
                            let _ = tx.send(image);
                            wake.request_repaint();
                        });
                        driver.pending_shot = Some(rx);
                        driver.phase = Phase::Capture {
                            frame,
                            settle_left: 0,
                            waiting_screenshot: true,
                        };
                        ctx.request_repaint();
                    }
                }
            }
            Phase::Done => {
                self.closing = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }

        self.capture = Some(driver);
    }

    fn configure_capture_scene(&mut self, spec: &CaptureSpec) {
        self.browser = if spec.show_browser {
            chrome::BrowserMode::Shown
        } else {
            chrome::BrowserMode::Hidden
        };
        if self.assistant.shown() != spec.show_assistant {
            self.assistant.toggle();
        }
        if self.issues.expanded() != spec.show_issues_card {
            self.issues.toggle();
        }
        if let Some(folder) = &spec.production_folder {
            self.pcb.production_folder = Some(folder.clone());
        }
        if spec.show_production {
            self.pcb.open_production_for_capture();
        } else {
            self.pcb.close_production_for_capture();
        }

        match spec.workspace.as_str() {
            "schematic" => {
                self.window().show_workspace(Workspace::Schematic);
            }
            "part" => {
                if let Some(first) = self.engine.project().library.components.first() {
                    let id = first.id;
                    self.part.open(id, &self.engine);
                }
                self.window().show_workspace(Workspace::Part);
            }
            _ => {
                let mode = match spec.pcb_mode.as_deref() {
                    Some("floorplan") => PcbMode::Floorplan,
                    Some("3d") | Some("peel") => PcbMode::ThreeD,
                    _ => PcbMode::Layout,
                };
                self.window().show_pcb_mode(mode);
                if spec.pcb_mode.as_deref() == Some("peel") {
                    let layers = peel_layers(self.scene.viewport.stack());
                    self.pcb.set_layer_view(layers.clone());
                    self.scene.viewport.set_layers(layers);
                } else {
                    let layers = LayerView::default();
                    self.pcb.set_layer_view(layers.clone());
                    self.scene.viewport.set_layers(layers);
                }
                self.scene.viewport.set_realistic(true);
                self.pcb.fit(&self.engine);
            }
        }
    }

    fn capture_is_settled(&self, _spec: &CaptureSpec) -> bool {
        if self.files.busy() || self.fills.refilling() {
            return false;
        }
        if !self.issues.has_current_report(&self.engine) {
            return false;
        }
        if self.workspace == Workspace::Pcb && self.pcb.is_3d() {
            let Some(key) = self.model_key() else {
                return false;
            };
            if self.scene.display(&key) != Display::Current {
                return false;
            }
            if !self.scene.viewport.has_model() || self.scene.viewport.is_repacking() {
                return false;
            }
        }
        true
    }

    fn apply_capture_camera(&mut self, pose: &CameraPose) {
        if !self.scene.viewport.has_model() {
            return;
        }
        let bounds = self.scene.viewport.scene_bounds();
        let mut cam = self.scene.viewport.camera();
        cam.target = bounds.center();
        cam.distance = (pose.distance_scale * bounds.diagonal()).max(8.0);
        cam.yaw = pose.yaw_deg.to_radians();
        cam.pitch = pose.pitch_deg.to_radians();
        self.scene.viewport.set_camera(cam);
    }

    fn apply_frame_state(
        &mut self,
        ctx: &egui::Context,
        driver: &mut CaptureDriver,
        frame: u32,
    ) -> u32 {
        let mut extra_settle = 0u32;
        while driver.cue_cursor < driver.spec.cues.len() {
            let cue = driver.spec.cues[driver.cue_cursor].clone();
            let cue_frame = match &cue {
                CaptureCue::SetPcbMode { frame, .. }
                | CaptureCue::SetBoardWidthMm { frame, .. }
                | CaptureCue::TogglePeel { frame, .. }
                | CaptureCue::SelectPart { frame, .. }
                | CaptureCue::FitView { frame } => *frame,
            };
            if cue_frame > frame {
                break;
            }
            driver.cue_cursor += 1;
            match cue {
                CaptureCue::SetPcbMode { mode, .. } => {
                    let target = match mode.as_str() {
                        "floorplan" => PcbMode::Floorplan,
                        "3d" | "peel" => PcbMode::ThreeD,
                        _ => PcbMode::Layout,
                    };
                    self.window().show_pcb_mode(target);
                    if mode == "peel" {
                        let layers = peel_layers(self.scene.viewport.stack());
                        self.pcb.set_layer_view(layers.clone());
                        self.scene.viewport.set_layers(layers);
                    } else if mode == "3d" {
                        let layers = LayerView::default();
                        self.pcb.set_layer_view(layers.clone());
                        self.scene.viewport.set_layers(layers);
                    }
                    extra_settle = 4;
                }
                CaptureCue::SetBoardWidthMm { width_mm, .. } => {
                    if let BoardShape::Sketch(board) = &self.engine.project().board_shape
                        && let Some(existing) =
                            board.parameters.iter().find(|p| p.name.0 == "width")
                    {
                        let mut updated = existing.clone();
                        updated.expr = sparksmith_core::library::footprint_source::Expr(format!(
                            "{width_mm:.2} mm"
                        ));
                        let op = Operation::Board(
                            sparksmith_core::layout::outline::BoardCommand::Edit {
                                edits: vec![
                                    sparksmith_core::layout::outline::BoardEdit::SetParameter {
                                        param: updated,
                                    },
                                ],
                            },
                        );
                        self.apply(ctx, crate::refusal::Origin::Command, Some(op));
                        extra_settle = 4;
                    }
                }
                CaptureCue::TogglePeel { peeled, .. } => {
                    let layers = if peeled {
                        peel_layers(self.scene.viewport.stack())
                    } else {
                        LayerView::default()
                    };
                    self.pcb.set_layer_view(layers.clone());
                    self.scene.viewport.set_layers(layers);
                    extra_settle = 4;
                }
                CaptureCue::SelectPart { designator, .. } => {
                    if let Some(inst) = self
                        .engine
                        .project()
                        .instances
                        .iter()
                        .find(|i| i.designator == designator)
                    {
                        let refs = [sparksmith_core::ObjectRef::Instance { id: inst.id }];
                        let _ = self.pcb.locate(&self.engine, &refs);
                        extra_settle = 2;
                    }
                }
                CaptureCue::FitView { .. } => {
                    self.pcb.fit(&self.engine);
                    extra_settle = 2;
                }
            }
        }

        if let (Some(start), Some(end)) = (&driver.spec.camera_start, &driver.spec.camera_end) {
            let denom = f64::from(driver.spec.frames.saturating_sub(1).max(1));
            let t = smoothstep(f64::from(frame) / denom);
            let pose = CameraPose {
                yaw_deg: lerp(start.yaw_deg, end.yaw_deg, t),
                pitch_deg: lerp(start.pitch_deg, end.pitch_deg, t),
                distance_scale: lerp(start.distance_scale, end.distance_scale, t),
            };
            self.apply_capture_camera(&pose);
        } else if let Some(start) = &driver.spec.camera_start {
            self.apply_capture_camera(start);
        }
        extra_settle
    }
}

fn save_frame_png(
    out_dir: &Path,
    frame: u32,
    image: &egui::ColorImage,
    expected_w: u32,
    expected_h: u32,
) -> Result<(), String> {
    let w = u32::try_from(image.width()).map_err(|e| e.to_string())?;
    let h = u32::try_from(image.height()).map_err(|e| e.to_string())?;
    let mut raw = Vec::with_capacity(image.pixels.len() * 4);
    for px in &image.pixels {
        raw.extend_from_slice(&px.to_array());
    }
    let rgba = image::RgbaImage::from_raw(w, h, raw)
        .ok_or_else(|| format!("invalid screenshot buffer {w}x{h}"))?;
    // If HiDPI scaling produced exact 2x pixels, keep full resolution; warn if
    // aspect ratio differs from requested.
    if u64::from(w) * u64::from(expected_h) != u64::from(h) * u64::from(expected_w) {
        eprintln!(
            "capture warning: screenshot {w}x{h} differs from requested aspect {expected_w}x{expected_h}"
        );
    }
    let path = out_dir.join(format!("frame_{frame:05}.png"));
    rgba.save(&path)
        .map_err(|e| format!("{}: {e}", path.display()))
}
