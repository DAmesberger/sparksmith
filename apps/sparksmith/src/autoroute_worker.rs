//! Non-blocking background autoroute worker (`sparksmith-autoroute`).
//!
//! Runs `plan_autoroute_with_strategy` off the egui UI thread for both manual
//! UI triggers (Toolbar `Autoroute`, Floorplan `SparkRoute`) and Assistant
//! `layout.autoroute` tool calls, keeping the viewport at 60 fps and allowing
//! immediate cancellation via `Cancel` / Assistant `Stop`.
use crate::assistant::worker::ToolRequest;
use sparksmith_core::layout::autoroute::strategy::plan_autoroute_with_strategy;
use sparksmith_core::layout::autoroute::{AutorouteBrief, AutoroutePlan};
use sparksmith_core::model::Project;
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
    rx: Receiver<Result<AutoroutePlan, String>>,
}

/// What a completed background autoroute job returns to [`crate::app::App`].
pub struct FinishedAutoroute {
    pub opening: u64,
    pub base_revision: u64,
    pub elapsed_secs: f32,
    pub origin: AutorouteOrigin,
    pub outcome: Result<AutoroutePlan, String>,
}

#[derive(Default)]
pub struct AutorouteWorker {
    active: Option<ActiveJob>,
}

impl AutorouteWorker {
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

    /// Cancel any active job immediately (worker result is discarded on drop).
    pub fn cancel(&mut self) -> bool {
        self.active.take().is_some()
    }

    /// Spawn a background `"sparksmith-autoroute"` worker thread for `project`.
    /// Returns `Err` if a job is already running or thread spawn fails.
    pub fn start(
        &mut self,
        ctx: egui::Context,
        opening: u64,
        base_revision: u64,
        project: Project,
        brief: AutorouteBrief,
        origin: AutorouteOrigin,
    ) -> Result<(), (String, AutorouteOrigin)> {
        if self.active.is_some() {
            return Err(("SparkRoute is already running".to_owned(), origin));
        }
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("sparksmith-autoroute".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let profile = sparksmith_io::shipped::load_routing_profile(&brief.profile)
                    .unwrap_or_default();
                let strategy = sparksmith_io::shipped::load_routing_strategy();
                let result =
                    plan_autoroute_with_strategy(&project, &brief, &profile, strategy.as_ref())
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
                    rx,
                });
                Ok(())
            }
            Err(err) => Err((format!("could not start SparkRoute worker: {err}"), origin)),
        }
    }

    /// Poll for completion without blocking the UI thread.
    pub fn poll(&mut self) -> Option<FinishedAutoroute> {
        let outcome = match self.active.as_ref()?.rx.try_recv() {
            Ok(outcome) => outcome,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("SparkRoute worker exited unexpectedly".into()),
        };
        let job = self.active.take()?;
        Some(FinishedAutoroute {
            opening: job.opening,
            base_revision: job.base_revision,
            elapsed_secs: job.started.elapsed().as_secs_f32(),
            origin: job.origin,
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

        let deadline = Instant::now() + Duration::from_secs(30);
        let finished = loop {
            if let Some(done) = worker.poll() {
                break done;
            }
            assert!(Instant::now() < deadline, "background autoroute timed out");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(!worker.is_running());
        let plan = finished.outcome?;
        assert_eq!(plan.report.open_connections, 0);
        Ok(())
    }

    #[test]
    fn cancel_discards_in_flight_job_immediately() -> Result<(), Box<dyn std::error::Error>> {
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
        assert!(worker.cancel());
        assert!(!worker.is_running());
        assert!(worker.poll().is_none());
        Ok(())
    }
}
