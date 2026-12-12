//! Non-blocking background autoroute worker (`sparksmith-autoroute`).
//!
//! Runs `plan_autoroute_with_strategy_and_hooks` off the egui UI thread for
//! both manual UI triggers (Toolbar `Autoroute`, Floorplan `SparkRoute`) and
//! Assistant `layout.autoroute` tool calls, keeping the viewport at 60 fps,
//! streaming live [`AutorouteProgress`] updates, and allowing cooperative
//! cancellation via an `Arc<AtomicBool>` token (`< 50 ms` worker halt).
use crate::assistant::worker::ToolRequest;
use egui_wgpu::wgpu;
use sparksmith_core::layout::autoroute::escape::{FanoutPlan, FanoutRequest, plan_fanout};
use sparksmith_core::layout::autoroute::strategy::plan_autoroute_with_strategy_and_hooks;
use sparksmith_core::layout::autoroute::tune::{TunePairsPlan, TunePairsRequest, plan_tune_pairs};
use sparksmith_core::layout::autoroute::{
    AutorouteBrief, AutorouteHooks, AutoroutePlan, AutorouteProgress,
};
use sparksmith_core::model::Project;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Instant;

/// Who initiated an off-thread autoroute job.
pub enum AutorouteOrigin {
    /// Manual click from Toolbar `Autoroute` or Floorplan `SparkRoute`.
    Manual,
    /// Assistant chat or workflow `layout.autoroute` tool call held while routing.
    Assistant {
        request: Box<ToolRequest>,
        allowed: bool,
    },
}

struct ActiveJob {
    opening: u64,
    base_revision: u64,
    started: Instant,
    origin: AutorouteOrigin,
    cancel: Arc<AtomicBool>,
    progress_rx: Receiver<AutorouteProgress>,
    latest_progress: Option<AutorouteProgress>,
    rx: Receiver<Result<AutoroutePlan, String>>,
}

/// What a completed background autoroute job returns to [`crate::app::App`].
pub struct FinishedAutoroute {
    pub opening: u64,
    pub base_revision: u64,
    pub elapsed_secs: f32,
    pub elapsed_ms: u64,
    pub origin: AutorouteOrigin,
    pub outcome: Result<AutoroutePlan, String>,
}

/// The learned routing prior (Settings › Routing).
#[derive(Clone, Debug, PartialEq)]
pub struct PriorConfig {
    pub enabled: bool,
    /// `None`: the default model folder.
    pub folder: Option<std::path::PathBuf>,
    /// Prior guidance strength (`0.0..=1.0`).
    pub strength: f32,
}

impl Default for PriorConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            folder: None,
            strength: 1.0,
        }
    }
}

#[derive(Default)]
pub struct AutorouteWorker {
    active: Option<ActiveJob>,
    prior: PriorConfig,
    /// The app's device and queue, shared with the prior's compute kernels.
    gpu: Option<(Arc<wgpu::Device>, Arc<wgpu::Queue>)>,
    /// Loaded models survive between runs (and reload when their files change).
    priors: Arc<sparksmith_route_infer::PriorRegistry>,
}

impl AutorouteWorker {
    /// Use the learned routing prior as Settings say.
    pub fn set_prior(&mut self, prior: PriorConfig) {
        self.prior = prior;
    }

    /// Run the prior on the app's own GPU device.
    pub fn set_gpu(&mut self, device: Arc<wgpu::Device>, queue: Arc<wgpu::Queue>) {
        self.gpu = Some((device, queue));
    }

    /// The prior's backend for a run of `brief`, when Settings enable it, a
    /// model is installed and the app has a GPU; `None` routes classically.
    fn prior_backend(
        &self,
        brief: &mut AutorouteBrief,
    ) -> Option<Arc<sparksmith_route_infer::HotSwapPriorBackend>> {
        if !self.prior.enabled
            || self.prior.strength <= 0.0
            || brief
                .prior_model
                .as_deref()
                .is_some_and(|m| m.trim().eq_ignore_ascii_case("none"))
        {
            return None;
        }
        let dir = match &self.prior.folder {
            Some(f) => Some(f.clone()),
            None => sparksmith_route_infer::resolve_model_dir("auto"),
        }
        .filter(|d| d.join("model.json").is_file())?;
        let (device, queue) = self.gpu.clone()?;
        if brief.prior_model.is_none() {
            brief.prior_model = Some(dir.display().to_string());
        }
        self.priors.get(
            &dir,
            &sparksmith_route_infer::DeviceSource::Shared { device, queue },
        )
    }

    /// Whether any background autoroute job is currently running.
    pub fn is_running(&self) -> bool {
        self.active.is_some()
    }

    /// Whether an Assistant `layout.autoroute` job is currently running.
    pub fn is_assistant_running(&self) -> bool {
        matches!(
            self.active.as_ref().map(|j| &j.origin),
            Some(AutorouteOrigin::Assistant { .. })
        )
    }

    /// Return the latest live [`AutorouteProgress`] snapshot from the running
    /// worker thread, draining any queued progress updates without blocking.
    #[allow(dead_code)]
    pub fn progress(&mut self) -> Option<AutorouteProgress> {
        let job = self.active.as_mut()?;
        while let Ok(p) = job.progress_rx.try_recv() {
            job.latest_progress = Some(p);
        }
        job.latest_progress.clone()
    }

    /// Cancel any active job immediately: flips the worker's `AtomicBool`
    /// cancel flag so routing halts promptly (`< 50 ms`) and drops the job.
    pub fn cancel(&mut self) -> bool {
        if let Some(job) = self.active.take() {
            job.cancel.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    /// Spawn a background `"sparksmith-autoroute"` worker thread for `project`.
    /// Returns `Err` if a job is already running or thread spawn fails.
    pub fn start(
        &mut self,
        ctx: egui::Context,
        opening: u64,
        base_revision: u64,
        project: Project,
        mut brief: AutorouteBrief,
        origin: AutorouteOrigin,
    ) -> Result<(), (String, AutorouteOrigin)> {
        if self.active.is_some() {
            return Err(("SparkRoute is already running".to_owned(), origin));
        }
        let prior = self.prior_backend(&mut brief);
        let (tx, rx) = mpsc::channel();
        let (prog_tx, progress_rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        let spawned = std::thread::Builder::new()
            .name("sparksmith-autoroute".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let profile = sparksmith_io::shipped::load_routing_profile(&brief.profile)
                    .unwrap_or_default();
                let strategy = sparksmith_io::shipped::load_routing_strategy();
                let ctx_prog = ctx.clone();
                let progress_cb = move |p: AutorouteProgress| {
                    let _ = prog_tx.send(p);
                    ctx_prog.request_repaint();
                };
                let hooks = AutorouteHooks {
                    cancel: Some(&cancel_worker),
                    progress: Some(&progress_cb),
                    prior: prior
                        .as_deref()
                        .map(|b| b as &dyn sparksmith_core::layout::autoroute::PortalPriorBackend),
                };
                let result = plan_autoroute_with_strategy_and_hooks(
                    &project,
                    &brief,
                    &profile,
                    strategy.as_ref(),
                    &hooks,
                )
                .map_err(|e| e.to_string());
                let _ = tx.send(result);
                ctx.request_repaint();
            }));
        match spawned {
            Ok(_) => {
                self.active = Some(ActiveJob {
                    opening,
                    base_revision,
                    started: Instant::now(),
                    origin,
                    cancel,
                    progress_rx,
                    latest_progress: None,
                    rx,
                });
                Ok(())
            }
            Err(err) => Err((format!("could not start SparkRoute worker: {err}"), origin)),
        }
    }

    /// Poll for completion without blocking the UI thread.
    pub fn poll(&mut self) -> Option<FinishedAutoroute> {
        if let Some(job) = self.active.as_mut() {
            while let Ok(p) = job.progress_rx.try_recv() {
                job.latest_progress = Some(p);
            }
        }
        let outcome = match self.active.as_ref()?.rx.try_recv() {
            Ok(outcome) => outcome,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("SparkRoute worker exited unexpectedly".into()),
        };
        let job = self.active.take()?;
        let elapsed = job.started.elapsed();
        Some(FinishedAutoroute {
            opening: job.opening,
            base_revision: job.base_revision,
            elapsed_secs: elapsed.as_secs_f32(),
            elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            origin: job.origin,
            outcome,
        })
    }
}

/// Which manual off-thread routing power-tool job is running.
#[derive(Clone, Debug)]
pub enum RoutingToolKind {
    Fanout(FanoutRequest),
    TunePairs(TunePairsRequest),
}

impl RoutingToolKind {
    pub fn status_label(&self) -> &'static str {
        match self {
            Self::Fanout(_) => "Fanout running\u{2026}",
            Self::TunePairs(_) => "Tuning pairs\u{2026}",
        }
    }
}

/// Result returned by a background [`RoutingToolsWorker`] job.
pub enum RoutingToolOutcome {
    Fanout(Result<FanoutPlan, String>),
    TunePairs(Result<TunePairsPlan, String>),
}

/// Completed off-thread routing power-tool result delivered to [`crate::app::App`].
pub struct FinishedRoutingTool {
    pub opening: u64,
    pub base_revision: u64,
    pub elapsed_secs: f32,
    pub outcome: RoutingToolOutcome,
}

struct ActiveToolJob {
    opening: u64,
    base_revision: u64,
    started: Instant,
    label: &'static str,
    cancel: Arc<AtomicBool>,
    rx: Receiver<RoutingToolOutcome>,
}

/// Non-blocking background worker for interactive routing power-tools
/// (`layout.fanout` and `layout.tune_pairs`) so the UI never freezes.
#[derive(Default)]
pub struct RoutingToolsWorker {
    active: Option<ActiveToolJob>,
}

impl RoutingToolsWorker {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_running(&self) -> bool {
        self.active.is_some()
    }

    pub fn active_label(&self) -> Option<&'static str> {
        self.active.as_ref().map(|j| j.label)
    }

    pub fn cancel(&mut self) -> bool {
        if let Some(job) = self.active.take() {
            job.cancel.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    pub fn start(
        &mut self,
        ctx: egui::Context,
        opening: u64,
        base_revision: u64,
        project: Project,
        kind: RoutingToolKind,
    ) -> Result<(), String> {
        if self.active.is_some() {
            return Err("Another routing tool is already running".to_owned());
        }
        let label = kind.status_label();
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        let spawned = std::thread::Builder::new()
            .name("sparksmith-route-tool".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                if cancel_worker.load(Ordering::Relaxed) {
                    return;
                }
                let outcome = match kind {
                    RoutingToolKind::Fanout(req) => RoutingToolOutcome::Fanout(
                        plan_fanout(&project, &req).map_err(|e| e.to_string()),
                    ),
                    RoutingToolKind::TunePairs(req) => RoutingToolOutcome::TunePairs(
                        plan_tune_pairs(&project, &req).map_err(|e| e.to_string()),
                    ),
                };
                if !cancel_worker.load(Ordering::Relaxed) {
                    let _ = tx.send(outcome);
                    ctx.request_repaint();
                }
            }));
        match spawned {
            Ok(_) => {
                self.active = Some(ActiveToolJob {
                    opening,
                    base_revision,
                    started: Instant::now(),
                    label,
                    cancel,
                    rx,
                });
                Ok(())
            }
            Err(err) => Err(format!("could not start routing tool worker: {err}")),
        }
    }

    pub fn poll(&mut self) -> Option<FinishedRoutingTool> {
        let outcome = match self.active.as_ref()?.rx.try_recv() {
            Ok(outcome) => outcome,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => {
                let job = self.active.take()?;
                return Some(FinishedRoutingTool {
                    opening: job.opening,
                    base_revision: job.base_revision,
                    elapsed_secs: job.started.elapsed().as_secs_f32(),
                    outcome: RoutingToolOutcome::Fanout(Err(
                        "Routing tool worker exited unexpectedly".into(),
                    )),
                });
            }
        };
        let job = self.active.take()?;
        Some(FinishedRoutingTool {
            opening: job.opening,
            base_revision: job.base_revision,
            elapsed_secs: job.started.elapsed().as_secs_f32(),
            outcome,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::Engine;
    use std::time::Duration;

    #[test]
    fn background_worker_routes_off_ui_thread_and_returns_plan()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();
        let mut worker = AutorouteWorker::default();
        let ctx = egui::Context::default();
        worker
            .start(
                ctx,
                engine.opening(),
                engine.revision(),
                p,
                AutorouteBrief::default(),
                AutorouteOrigin::Manual,
            )
            .map_err(|(e, _)| e)?;
        assert!(worker.is_running());

        let mut saw_progress = false;
        let deadline = Instant::now() + Duration::from_secs(30);
        let finished = loop {
            if worker.progress().is_some() {
                saw_progress = true;
            }
            if let Some(done) = worker.poll() {
                break done;
            }
            assert!(Instant::now() < deadline, "background autoroute timed out");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(!worker.is_running());
        let plan = finished.outcome?;
        assert_eq!(plan.report.open_connections, 0);
        let _ = saw_progress;
        Ok(())
    }

    #[test]
    fn cancel_sets_atomic_flag_and_discards_in_flight_job_immediately()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut worker = AutorouteWorker::default();
        let ctx = egui::Context::default();
        worker
            .start(
                ctx,
                engine.opening(),
                engine.revision(),
                engine.project().clone(),
                AutorouteBrief::default(),
                AutorouteOrigin::Manual,
            )
            .map_err(|(e, _)| e)?;
        let cancel_handle = worker.active.as_ref().map(|j| Arc::clone(&j.cancel));
        assert!(worker.cancel());
        assert!(
            cancel_handle.is_some_and(|c| c.load(Ordering::Relaxed)),
            "cancel() must immediately flip the worker's AtomicBool"
        );
        assert!(!worker.is_running());
        assert!(worker.poll().is_none());
        Ok(())
    }

    #[test]
    fn routing_tools_worker_runs_fanout_and_tune_pairs_off_thread()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let ctx = egui::Context::default();
        let mut worker = RoutingToolsWorker::default();

        // 1. Fanout off-thread
        let t0 = Instant::now();
        worker.start(
            ctx.clone(),
            engine.opening(),
            engine.revision(),
            engine.project().clone(),
            RoutingToolKind::Fanout(FanoutRequest::default()),
        )?;
        assert!(t0.elapsed() < Duration::from_millis(50));
        assert!(worker.is_running());
        assert_eq!(worker.active_label(), Some("Fanout running\u{2026}"));

        let deadline = Instant::now() + Duration::from_secs(15);
        let done = loop {
            if let Some(d) = worker.poll() {
                break d;
            }
            assert!(Instant::now() < deadline, "fanout off-thread timed out");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(!worker.is_running());
        match done.outcome {
            RoutingToolOutcome::Fanout(Ok(_plan)) => {}
            RoutingToolOutcome::Fanout(Err(e)) => return Err(e.into()),
            RoutingToolOutcome::TunePairs(_) => return Err("unexpected TunePairs outcome".into()),
        }

        // 2. TunePairs off-thread
        worker.start(
            ctx,
            engine.opening(),
            engine.revision(),
            engine.project().clone(),
            RoutingToolKind::TunePairs(TunePairsRequest::default()),
        )?;
        assert_eq!(worker.active_label(), Some("Tuning pairs\u{2026}"));
        let deadline = Instant::now() + Duration::from_secs(15);
        let done = loop {
            if let Some(d) = worker.poll() {
                break d;
            }
            assert!(Instant::now() < deadline, "tune_pairs off-thread timed out");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(!worker.is_running());
        match done.outcome {
            RoutingToolOutcome::TunePairs(Ok(_plan)) => {}
            RoutingToolOutcome::TunePairs(Err(e)) => return Err(e.into()),
            RoutingToolOutcome::Fanout(_) => return Err("unexpected Fanout outcome".into()),
        }
        Ok(())
    }
}
