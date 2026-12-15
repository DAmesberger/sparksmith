//! File › Export Studio Render… (and 3D Studio popover › Export Studio Render…):
//! configures and runs an off-thread progressive Halton sub-pixel AA 4K/8K
//! studio render (`1920×1200`, `3840×2160` 4K, or `7680×4320` 8K; 8-bit or
//! 16-bit PNG; strictly tack-sharp edge-to-edge focus with zero DoF blur).

use crate::kit::severity::Level;
use crate::lighting::{StudioBackdrop, ToneMapMode};
use crate::pcb_renderer::{
    StudioBitDepth, StudioCameraPreset, StudioPreset, StudioRenderOptions, StudioRenderWatch,
    StudioResolution, StudioSamples, render_studio_png,
};
use sparksmith_core::Project;
use sparksmith_solidcraft::viewport::Camera;
use sparksmith_ui::ui_kit::{self, Button};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};

/// The dialog window's title.
pub(crate) const TITLE: &str = "Export Studio Render";
/// Primary action button label.
pub(crate) const EXPORT: &str = "Export…";
/// Cancel running render button label.
pub(crate) const STOP: &str = "Stop";

/// Outcome returned from the background Studio Render thread.
#[derive(Debug)]
struct RenderReport {
    width: u32,
    height: u32,
    samples: u32,
    bit_depth: StudioBitDepth,
    bytes: usize,
}

/// Definitive outcome returned from the background Studio Render thread.
///
/// The worker reports `Written` only after the staged PNG temp file has been
/// atomically renamed into place, so a late Stop click can never contradict a
/// file that was already committed to disk.
#[derive(Debug)]
enum RenderOutcome {
    Written(RenderReport),
    Cancelled,
    Failed(String),
}

struct Running {
    watch: Arc<StudioRenderWatch>,
    receiver: Receiver<RenderOutcome>,
    path: PathBuf,
    resolution: StudioResolution,
    samples: StudioSamples,
    bit_depth: StudioBitDepth,
    project: Arc<Project>,
    started: f64,
}

/// Modal state and background worker handle for **File › Export Studio Render…**.
pub(crate) struct StudioRenderExport {
    ctx: egui::Context,
    choosing: bool,
    pub(crate) resolution: StudioResolution,
    pub(crate) backdrop: StudioBackdrop,
    pub(crate) studio_preset: StudioPreset,
    pub(crate) samples: StudioSamples,
    pub(crate) camera_preset: StudioCameraPreset,
    pub(crate) bit_depth: StudioBitDepth,
    camera_snapshot: Option<Camera>,
    running: Option<Running>,
    status: Option<(Level, String)>,
    now: f64,
}

/// Answer returned from [`StudioRenderExport::show`] when the user commits the
/// render settings and asks to pick a `.png` destination path.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    Pick,
}

impl StudioRenderExport {
    pub(crate) fn new(ctx: &egui::Context) -> Self {
        Self {
            ctx: ctx.clone(),
            choosing: false,
            resolution: StudioResolution::Uhd4k,
            backdrop: StudioBackdrop::StudioLight,
            studio_preset: StudioPreset::MacroTent,
            samples: StudioSamples::Standard16,
            camera_preset: StudioCameraPreset::CurrentView,
            bit_depth: StudioBitDepth::Png8,
            camera_snapshot: None,
            running: None,
            status: None,
            now: 0.0,
        }
    }

    /// Open the Studio Render configuration modal, pre-populated from the active
    /// 3D viewport's backdrop, studio lighting preset, and camera framing.
    pub(crate) fn open(
        &mut self,
        backdrop: StudioBackdrop,
        studio_preset: StudioPreset,
        camera: Option<Camera>,
    ) {
        if self.running.is_some() {
            self.status = Some((
                Level::Warning,
                "A Studio Render export is still running".into(),
            ));
            return;
        }
        self.backdrop = backdrop;
        self.studio_preset = studio_preset;
        self.camera_snapshot = camera;
        self.choosing = true;
    }

    /// Close any open choice modal when another project is opened.
    pub(crate) fn document_opened(&mut self) {
        self.choosing = false;
    }

    /// Cancel an in-progress Studio Render at the next Halton sample boundary.
    pub(crate) fn stop(&mut self) {
        if let Some(running) = &self.running {
            running.watch.cancel();
        }
    }

    /// Take the latest completion/failure status message.
    pub(crate) fn take_status(&mut self) -> Option<(Level, String)> {
        self.status.take()
    }

    /// Whether a studio render is currently running off the UI thread.
    pub(crate) fn busy(&self) -> bool {
        self.running.is_some()
    }

    #[cfg(test)]
    pub(crate) fn stage_test_running(
        &mut self,
        project: Arc<Project>,
        path: PathBuf,
    ) -> std::sync::mpsc::Sender<()> {
        let (hold_tx, hold_rx) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        let watch = StudioRenderWatch::new();
        let watch_thread = Arc::clone(&watch);
        std::thread::spawn(move || {
            loop {
                if watch_thread.is_cancelled() {
                    let _ = tx.send(RenderOutcome::Cancelled);
                    return;
                }
                match hold_rx.try_recv() {
                    Ok(()) | Err(TryRecvError::Disconnected) => {
                        let _ = tx.send(RenderOutcome::Written(RenderReport {
                            width: 1920,
                            height: 1200,
                            samples: 1,
                            bit_depth: StudioBitDepth::Png8,
                            bytes: 16,
                        }));
                        return;
                    }
                    Err(TryRecvError::Empty) => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                }
            }
        });
        self.running = Some(Running {
            watch,
            receiver: rx,
            path,
            resolution: self.resolution,
            samples: self.samples,
            bit_depth: self.bit_depth,
            project,
            started: self.now,
        });
        hold_tx
    }

    /// Whether the modal or progress dialog is currently open.
    #[cfg(test)]
    pub(crate) fn showing(&self) -> bool {
        self.choosing || self.running.is_some()
    }

    /// Build the [`StudioRenderOptions`] from the currently chosen settings.
    pub(crate) fn options(&self) -> StudioRenderOptions {
        StudioRenderOptions {
            resolution: self.resolution,
            backdrop: self.backdrop,
            studio_preset: self.studio_preset,
            tonemap: ToneMapMode::AgXStudio,
            samples: self.samples.count(),
            bit_depth: self.bit_depth,
            camera_preset: self.camera_preset,
            camera_override: self.camera_snapshot,
        }
    }

    /// Launch the off-thread Studio Render export writing to `path`.
    pub(crate) fn start(&mut self, project: Arc<Project>, mut path: PathBuf) {
        if path.extension().is_none() {
            path.set_extension("png");
        }
        if self.running.is_some() {
            self.status = Some((
                Level::Warning,
                "A Studio Render export is still running".into(),
            ));
            return;
        }
        let watch = StudioRenderWatch::new();
        let (sender, receiver) = mpsc::channel();
        let opts = self.options();
        let resolution = self.resolution;
        let samples = self.samples;
        let bit_depth = self.bit_depth;
        let thread_watch = Arc::clone(&watch);
        let thread_project = Arc::clone(&project);
        let thread_path = path.clone();
        let repaint = self.ctx.clone();

        let spawned = std::thread::Builder::new()
            .name("sparksmith-studio-render".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let result = match render_studio_png(&thread_project, &opts, Some(&thread_watch)) {
                    Ok(png_bytes) => {
                        stage_and_commit_png(&thread_path, &png_bytes, &opts, &thread_watch)
                    }
                    Err(_) if thread_watch.is_cancelled() => RenderOutcome::Cancelled,
                    Err(err) => RenderOutcome::Failed(err),
                };
                let _ = sender.send(result);
                repaint.request_repaint();
            }));

        match spawned {
            Ok(_) => {
                self.running = Some(Running {
                    watch,
                    receiver,
                    path,
                    resolution,
                    samples,
                    bit_depth,
                    project,
                    started: self.now,
                });
            }
            Err(error) => {
                self.status = Some((
                    Level::Error,
                    format!("Studio Render export could not start: {error}"),
                ));
            }
        }
    }

    /// Poll the background Studio Render worker for completion.
    pub(crate) fn poll(&mut self, now: f64, current: &Arc<Project>) {
        self.now = now;
        let Some(running) = &self.running else {
            return;
        };
        let result = match running.receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => {
                self.ctx
                    .request_repaint_after(std::time::Duration::from_millis(80));
                return;
            }
            Err(TryRecvError::Disconnected) => {
                RenderOutcome::Failed("Studio Render export stopped unexpectedly".into())
            }
        };
        let Some(running) = self.running.take() else {
            return;
        };
        let changed = !Arc::ptr_eq(&running.project, current);
        self.status = Some(outcome(&running, result, changed));
    }

    /// Draw either the Studio Render settings modal or the live progress modal.
    pub(crate) fn show(&mut self, ctx: &egui::Context) -> Option<Answer> {
        if let Some(running) = &self.running {
            let seconds = (self.now - running.started).max(0.0);
            let file = running
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let progress_text = running.watch.progress_text();
            let cancelled = running.watch.is_cancelled();
            let mut stop = false;
            ui_kit::Window::new(egui::Id::unique("studio-render-export"), "export", TITLE)
                .required()
                .show_body(ctx, |ui| {
                    super::file_ui::dialog_body(ui, |ui| {
                        crate::kit::value_row(ui, "File", &file);
                        crate::kit::value_row(ui, "Resolution", running.resolution.label());
                        crate::kit::value_row(ui, "Halton AA", running.samples.label());
                        crate::kit::value_row(ui, "Bit depth", running.bit_depth.label());
                        crate::kit::status(
                            ui,
                            &format!("{progress_text} · {seconds:.0} s"),
                            crate::kit::Tone::Dim,
                        );
                        crate::kit::note(
                            ui,
                            "You can keep working while the tack-sharp Halton studio render finishes.",
                        );
                        crate::kit::actions(ui, |ui| {
                            if ui
                                .add_enabled_ui(!cancelled, |ui| {
                                    ui_kit::button(ui, STOP, Button::Normal)
                                })
                                .inner
                                .clicked()
                            {
                                stop = true;
                            }
                        });
                    });
                });
            if stop {
                self.stop();
            }
            return None;
        }

        if !self.choosing {
            return None;
        }

        let mut resolution = self.resolution;
        let mut backdrop = self.backdrop;
        let mut studio_preset = self.studio_preset;
        let mut samples = self.samples;
        let mut camera_preset = self.camera_preset;
        let mut bit_depth = self.bit_depth;
        let mut answer = None;
        let mut cancel = false;

        let closed = ui_kit::Window::new(egui::Id::unique("studio-render-export"), "export", TITLE)
            .show_body(ctx, |ui| {
                super::file_ui::dialog_body(ui, |ui| {
                    let res_choices = StudioResolution::PRESETS.map(|r| (r, r.label().to_owned()));
                    crate::kit::choice_row(ui, "Resolution", &mut resolution, &res_choices);

                    let backdrop_choices = StudioBackdrop::ALL.map(|b| (b, b.label().to_owned()));
                    crate::kit::choice_row(ui, "Backdrop", &mut backdrop, &backdrop_choices);

                    let studio_choices = StudioPreset::ALL.map(|p| (p, p.label().to_owned()));
                    crate::kit::choice_row(ui, "Lighting", &mut studio_preset, &studio_choices);

                    let sample_choices = StudioSamples::ALL.map(|s| (s, s.label().to_owned()));
                    crate::kit::choice_row(ui, "Halton AA", &mut samples, &sample_choices);

                    let camera_choices = StudioCameraPreset::ALL.map(|c| (c, c.label().to_owned()));
                    crate::kit::choice_row(ui, "Camera", &mut camera_preset, &camera_choices);

                    let depth_choices = StudioBitDepth::ALL.map(|d| (d, d.label().to_owned()));
                    crate::kit::choice_row(ui, "Format", &mut bit_depth, &depth_choices);

                    crate::kit::note(
                        ui,
                        "Progressive Halton sub-pixel AA with soft area-light shadows and \
                         tack-sharp edge-to-edge pinhole focus.",
                    );
                    crate::kit::actions(ui, |ui| {
                        if crate::kit::primary(ui, EXPORT, true).clicked() {
                            answer = Some(Answer::Pick);
                        }
                        if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
                            cancel = true;
                        }
                    });
                });
            });

        self.resolution = resolution;
        self.backdrop = backdrop;
        self.studio_preset = studio_preset;
        self.samples = samples;
        self.camera_preset = camera_preset;
        self.bit_depth = bit_depth;
        if answer.is_some() || cancel || closed {
            self.choosing = false;
        }
        answer
    }
}

fn stage_and_commit_png(
    dest: &std::path::Path,
    png_bytes: &[u8],
    opts: &StudioRenderOptions,
    watch: &StudioRenderWatch,
) -> RenderOutcome {
    if watch.is_cancelled() {
        return RenderOutcome::Cancelled;
    }
    let parent = match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => std::path::Path::new("."),
    };
    if let Err(e) = std::fs::create_dir_all(parent) {
        return RenderOutcome::Failed(format!("Could not create export folder: {e}"));
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp = parent.join(format!(".studio-render-{}-{nanos}.tmp", std::process::id()));
    if let Err(e) = std::fs::write(&tmp, png_bytes) {
        let _ = std::fs::remove_file(&tmp);
        return RenderOutcome::Failed(format!("Could not write PNG: {e}"));
    }
    // Final cancellation check immediately before atomic rename.
    if watch.is_cancelled() {
        let _ = std::fs::remove_file(&tmp);
        return RenderOutcome::Cancelled;
    }
    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return RenderOutcome::Failed(format!("Could not finalize PNG: {e}"));
    }
    let [width, height] = opts.resolution.dimensions();
    RenderOutcome::Written(RenderReport {
        width,
        height,
        samples: opts.samples,
        bit_depth: opts.bit_depth,
        bytes: png_bytes.len(),
    })
}

fn outcome(running: &Running, result: RenderOutcome, changed: bool) -> (Level, String) {
    match result {
        RenderOutcome::Cancelled => (
            Level::Warning,
            "Studio Render export stopped; nothing was written".into(),
        ),
        RenderOutcome::Written(report) => {
            let file = running.path.display();
            let kib = (report.bytes as f64) / 1024.0;
            let depth = match report.bit_depth {
                StudioBitDepth::Png8 => "8-bit",
                StudioBitDepth::Png16 => "16-bit",
            };
            let stale = if changed {
                " (rendered from the board as it was when started)"
            } else {
                ""
            };
            (
                Level::Info,
                format!(
                    "Exported Studio Render to {file} ({}×{}, {}× Halton AA, {depth} PNG, {kib:.0} KiB){stale}",
                    report.width, report.height, report.samples
                ),
            )
        }
        RenderOutcome::Failed(error) => (
            Level::Error,
            format!("Studio Render export failed: {error}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_cancel_never_contradicts_committed_render_file() {
        let ctx = egui::Context::default();
        let mut export = StudioRenderExport::new(&ctx);
        let project = Arc::new(Project::default());
        let watch = StudioRenderWatch::new();
        let (tx, rx) = mpsc::channel();
        // Worker finished atomic rename and sent Written, THEN user clicked Stop.
        let report = RenderReport {
            width: 3840,
            height: 2160,
            samples: 16,
            bit_depth: StudioBitDepth::Png8,
            bytes: 16_384,
        };
        assert!(tx.send(RenderOutcome::Written(report)).is_ok());
        watch.cancel();

        export.running = Some(Running {
            watch,
            receiver: rx,
            path: PathBuf::from("/tmp/board-studio.png"),
            resolution: StudioResolution::Uhd4k,
            samples: StudioSamples::Standard16,
            bit_depth: StudioBitDepth::Png8,
            project: Arc::clone(&project),
            started: 0.0,
        });

        export.poll(1.0, &project);
        let status = export.take_status();
        assert!(status.is_some(), "expected status after poll");
        if let Some((level, msg)) = status {
            assert_eq!(level, Level::Info);
            assert!(
                msg.contains("Exported Studio Render"),
                "late cancel must not report 'nothing was written': {msg}"
            );
        }
    }

    #[test]
    fn stage_and_commit_png_is_atomic_and_respects_cancel() {
        let dir =
            std::env::temp_dir().join(format!("sparksmith-studio-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let opts = StudioRenderOptions {
            resolution: StudioResolution::Uhd4k,
            backdrop: StudioBackdrop::StudioLight,
            studio_preset: StudioPreset::MacroTent,
            tonemap: ToneMapMode::AgXStudio,
            samples: 16,
            bit_depth: StudioBitDepth::Png8,
            camera_preset: StudioCameraPreset::CurrentView,
            camera_override: None,
        };

        // 1. Cancelled before rename leaves no destination or temp file.
        let cancelled_dest = dir.join("cancelled.png");
        let watch = StudioRenderWatch::new();
        watch.cancel();
        let out = stage_and_commit_png(&cancelled_dest, b"png-bytes", &opts, &watch);
        assert!(matches!(out, RenderOutcome::Cancelled));
        assert!(!cancelled_dest.exists());

        // 2. Non-cancelled stages and atomically renames into place with no temp leftovers.
        let ok_dest = dir.join("ok.png");
        let watch_ok = StudioRenderWatch::new();
        let out_ok = stage_and_commit_png(&ok_dest, b"png-bytes", &opts, &watch_ok);
        assert!(matches!(out_ok, RenderOutcome::Written(r) if r.bytes == 9));
        assert_eq!(
            std::fs::read(&ok_dest).ok().as_deref(),
            Some(&b"png-bytes"[..])
        );
        let leftover_temps = std::fs::read_dir(&dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftover_temps, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn studio_render_modal_opens_updates_settings_and_requests_pick() {
        let ctx = egui::Context::default();
        let mut export = StudioRenderExport::new(&ctx);
        assert!(!export.showing());

        export.open(StudioBackdrop::StudioLight, StudioPreset::MacroTent, None);
        assert!(export.showing());
        assert_eq!(export.resolution, StudioResolution::Uhd4k);
        assert_eq!(export.samples, StudioSamples::Standard16);

        let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ctx| {
            let _ = export.show(ctx);
        });
        assert!(export.showing());

        let opts = export.options();
        assert_eq!(opts.resolution.dimensions(), [3840, 2160]);
        assert_eq!(opts.samples, 16);
        assert_eq!(opts.backdrop, StudioBackdrop::StudioLight);
        assert_eq!(opts.studio_preset, StudioPreset::MacroTent);
        assert_eq!(opts.tonemap, ToneMapMode::AgXStudio);
    }
}
