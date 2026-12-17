//! Non-blocking background engine worker (`sparksmith-engine`) for heavy
//! assistant, workflow, and Live MCP operations.
//!
//! Executes CPU/GPU-heavy front-door operations on a forked [`Engine`] off the
//! main egui thread with an [`AtomicBool`] cancel token and revision check, so
//! UI panning, side-panel dragging, scrolling, and Pause/Stop clicks stay
//! responsive at 60 FPS.
use crate::assistant::worker::ToolRequest;
use serde_json::{Value, json};
use sparksmith_assist::desk::{self, Called};
use sparksmith_assist::documents::Prepared;
use sparksmith_assist::model::Capabilities;
use sparksmith_automation::cancel::Cancel;
use sparksmith_automation::front::{Answer, Asker, Error as FrontError};
use sparksmith_automation::live::{self, Admitted, ControlRequest};
use sparksmith_automation::session::{FileChange, HostFile, Session};
use sparksmith_automation::view;
use sparksmith_automation::{Grant, Question, WindowHost};
use sparksmith_core::{Document, Engine, ObjectRef};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Instant;

/// Per-frame wall-clock budget for draining assistant / workflow / live MCP
/// channels on the main UI thread so panning, dragging, and Stop clicks stay
/// locked at 60 FPS.
pub const FRAME_DRAIN_BUDGET: std::time::Duration = std::time::Duration::from_millis(4);

/// Whether `entry` is a heavy operation that must run off the main UI thread.
///
/// Derived directly from the authoritative registered command catalog in
/// [`sparksmith_automation::session::is_worker_heavy_entry`] so worker
/// scheduling can never drift from registered command names.
pub fn is_heavy_entry(entry: &str) -> bool {
    sparksmith_automation::session::is_worker_heavy_entry(entry)
}

/// Resolve the catalog entry name(s) a [`ToolRequest`] targets.
pub fn request_entries(request: &ToolRequest) -> Vec<&str> {
    if request.run.as_ref().is_some_and(|r| r.entry) {
        return vec![request.verb.as_str()];
    }
    if request.verb == sparksmith_assist::verbs::APPLY {
        return request.input["operations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|op| op["op"].as_str())
            .collect();
    }
    if let Some(name) = request.input["name"].as_str() {
        return vec![name];
    }
    vec![request.verb.as_str()]
}

/// Primary entry name for a [`ToolRequest`] (for status labels and mission cards).
pub fn primary_entry(request: &ToolRequest) -> &str {
    request_entries(request)
        .into_iter()
        .find(|entry| is_heavy_entry(entry))
        .or_else(|| request_entries(request).into_iter().next())
        .unwrap_or(request.verb.as_str())
}

/// Whether `request` contains any heavy operation suitable for background execution.
pub fn is_heavy_tool_request(request: &ToolRequest) -> bool {
    request_entries(request).into_iter().any(is_heavy_entry)
}

/// Whether a Live MCP [`Admitted`] call is heavy and should run off the UI thread.
pub fn is_heavy_live_call(admitted: &Admitted, params: &Value) -> bool {
    let subject = admitted.subject();
    if is_heavy_entry(subject) {
        return true;
    }
    if subject == "apply" {
        return params["operations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|op| op["op"].as_str())
            .any(is_heavy_entry);
    }
    false
}

/// Human-readable activity label for the top bar while a background engine job runs.
pub fn label_for_entry(entry: &str) -> &'static str {
    match entry {
        "plan.sample_placements" => "Sampling placements\u{2026}",
        "plan.place" => "Placing components\u{2026}",
        "plan.suggest" => "Analysing floorplan repairs\u{2026}",
        "layout.autoroute" => "SparkRoute routing\u{2026}",
        "layout.route_connect" => "Routing connection\u{2026}",
        "layout.route_report" => "Checking routes\u{2026}",
        "layout.tune_pairs" => "Tuning differential pairs\u{2026}",
        "layout.fanout" => "Generating fanout\u{2026}",
        "fill.refill" | "fill.store_all" => "Refilling copper pours\u{2026}",
        "tie.list" => "Inspecting net ties\u{2026}",
        "schematic.check_intent" => "Checking net intent\u{2026}",
        "project.issues" => "Checking DRC / ERC\u{2026}",
        "fabrication.preflight" => "Running fab preflight\u{2026}",
        "fabrication.profile_suggestions" => "Checking fab profiles\u{2026}",
        "project.export_fabrication" | "project.export_variants_archive" => {
            "Generating fabrication files\u{2026}"
        }
        "project.export_native" | "schematic.export_pdf" => "Exporting files\u{2026}",
        "view.render_snapshot" => "Rendering board snapshot\u{2026}",
        e if e.starts_with("kicad.") => "Importing KiCad project\u{2026}",
        _ => "Running engine task\u{2026}",
    }
}

/// Permission asker for background worker threads where pre-flight permissions
/// were already checked on the main thread.
struct WorkerAsker {
    allowed: bool,
    unasked: Vec<String>,
    always_edits: bool,
    always_files: bool,
    always_view: bool,
}

impl Asker for WorkerAsker {
    fn ask(&mut self, question: &Question) -> Answer {
        if self.allowed
            || question
                .command
                .split(", ")
                .all(|entry| self.unasked.iter().any(|u| u == entry))
        {
            return Answer::Allow;
        }
        match question.class {
            sparksmith_core::Class::Edit if self.always_edits => Answer::Allow,
            sparksmith_core::Class::Show if self.always_view => Answer::Allow,
            sparksmith_core::Class::Ask if self.always_files => Answer::Allow,
            _ => Answer::Unavailable,
        }
    }
}

/// Offscreen `WindowHost` for background `view.render_snapshot` execution.
struct OffscreenWindowHost;

impl WindowHost for OffscreenWindowHost {
    fn busy(&self) -> Option<String> {
        None
    }

    fn context(&self, engine: &Engine) -> view::Context {
        view::Context::new(
            engine,
            view::Workspace::Pcb,
            Some(view::PcbView::Layout),
            None,
            Vec::new(),
        )
    }

    fn select(&mut self, _engine: &Engine, _objects: &[ObjectRef]) -> Result<(), Box<FrontError>> {
        Ok(())
    }

    fn open(
        &mut self,
        engine: &Engine,
        _params: &view::OpenParams,
    ) -> Result<view::Context, Box<FrontError>> {
        Ok(self.context(engine))
    }

    fn offer(
        &mut self,
        _engine: &Engine,
        _offer: &sparksmith_automation::workflow::Offer,
    ) -> Result<String, Box<FrontError>> {
        Err(Box::new(sparksmith_automation::gate::refusal(
            "host.unavailable",
            "assist.offer",
            "workflow offers run on the window thread.",
            "Retry directly.",
        )))
    }

    fn ask(
        &mut self,
        _ask: &sparksmith_automation::workflow::ask::AskParams,
    ) -> Result<String, Box<FrontError>> {
        Err(Box::new(sparksmith_automation::gate::refusal(
            "host.unavailable",
            "assist.ask",
            "question cards run on the window thread.",
            "Retry directly.",
        )))
    }

    fn render_snapshot(
        &mut self,
        engine: &Engine,
        params: &view::SnapshotParams,
    ) -> Result<view::SnapshotReply, Box<FrontError>> {
        crate::app::window_host::render_snapshot_offscreen(engine.project(), params)
    }
}

/// Parameters for launching an off-thread assistant/workflow tool call.
pub struct ToolJobSpec {
    pub opening: u64,
    pub base_revision: u64,
    pub base_document: Document,
    pub fork: Engine,
    pub host: HostFile,
    pub grant: Grant,
    pub turn_label: Option<String>,
    pub unasked: Vec<String>,
    pub always_edits: bool,
    pub always_files: bool,
    pub always_view: bool,
    pub request: ToolRequest,
    pub allowed: bool,
}

/// Result returned when an off-thread assistant/workflow tool call finishes.
pub struct FinishedToolJob {
    pub opening: u64,
    pub base_revision: u64,
    pub base_document: Document,
    pub entry: String,
    pub title: &'static str,
    pub turn_label: Option<String>,
    pub request: ToolRequest,
    pub called: Called,
    pub built: Option<Engine>,
    pub file_changes: Vec<FileChange>,
    pub cancelled: bool,
    #[allow(dead_code)]
    pub elapsed_secs: f32,
    pub elapsed_ms: u64,
}

struct ActiveToolJob {
    label: &'static str,
    cancel: Arc<AtomicBool>,
    rx: Receiver<FinishedToolJob>,
}

/// Result returned when an off-thread Live MCP call finishes.
pub struct FinishedLiveJob {
    pub opening: u64,
    pub base_revision: u64,
    pub subject: &'static str,
    pub request: ControlRequest,
    pub reply: Value,
    pub built: Option<Engine>,
    pub file_changes: Vec<FileChange>,
    pub cancelled: bool,
}

struct ActiveLiveJob {
    label: &'static str,
    cancel: Arc<AtomicBool>,
    rx: Receiver<FinishedLiveJob>,
}

/// Result returned when background PDF preparation completes for chat attachments.
pub struct FinishedDocsJob {
    pub pdfs: Vec<PathBuf>,
    pub prepared: Result<Prepared, String>,
    pub request: ToolRequest,
    pub allowed: bool,
    pub cancelled: bool,
}

struct ActiveDocsJob {
    cancel: Arc<AtomicBool>,
    rx: Receiver<FinishedDocsJob>,
}

/// Result returned when background `finish_turn` diff computation completes.
pub struct FinishedTurnDiff {
    pub opening: u64,
    pub summary_id: u64,
    pub own_diff: Value,
    pub others_diff: Value,
    pub turn_label: String,
    pub before: u64,
    pub after: u64,
    pub steps: usize,
    pub outcome: sparksmith_assist::chat::Outcome,
}

struct ActiveDiffJob {
    cancel: Arc<AtomicBool>,
    rx: Receiver<FinishedTurnDiff>,
}

/// Result returned when a direct Mission Control snapshot refresh finishes.
pub struct FinishedSnapshotJob {
    pub opening: u64,
    pub card_id: u64,
    pub outcome: Result<view::SnapshotReply, String>,
}

struct ActiveSnapshotJob {
    cancel: Arc<AtomicBool>,
    rx: Receiver<FinishedSnapshotJob>,
}

/// Unified background worker coordinator for heavy assistant, workflow, and
/// Live MCP engine operations.
#[derive(Default)]
pub struct EngineWorker {
    tool_job: Option<ActiveToolJob>,
    live_job: Option<ActiveLiveJob>,
    docs_job: Option<ActiveDocsJob>,
    diff_jobs: Vec<ActiveDiffJob>,
    snapshot_job: Option<ActiveSnapshotJob>,
}

impl EngineWorker {
    /// Whether an off-thread assistant tool call or PDF preparation is active.
    pub fn is_assistant_running(&self) -> bool {
        self.tool_job.is_some() || self.docs_job.is_some()
    }

    /// Activity label for the top application bar while work is in flight.
    pub fn active_label(&self) -> Option<&'static str> {
        if let Some(job) = &self.tool_job {
            Some(job.label)
        } else if self.docs_job.is_some() {
            Some("Reading attached PDF\u{2026}")
        } else if self.snapshot_job.is_some() {
            Some("Rendering board snapshot\u{2026}")
        } else if let Some(job) = &self.live_job {
            Some(job.label)
        } else {
            None
        }
    }

    /// Cancel all in-flight assistant/workflow/snapshot background jobs immediately.
    pub fn cancel_assistant(&mut self) -> bool {
        let mut any = false;
        if let Some(job) = self.tool_job.take() {
            job.cancel.store(true, Ordering::Relaxed);
            any = true;
        }
        if let Some(job) = self.docs_job.take() {
            job.cancel.store(true, Ordering::Relaxed);
            any = true;
        }
        if let Some(job) = self.snapshot_job.take() {
            job.cancel.store(true, Ordering::Relaxed);
            any = true;
        }
        any
    }

    /// Cancel every in-flight background job (including Live MCP and diffs).
    pub fn cancel_all(&mut self) -> bool {
        let mut any = self.cancel_assistant();
        if let Some(job) = self.live_job.take() {
            job.cancel.store(true, Ordering::Relaxed);
            any = true;
        }
        for job in self.diff_jobs.drain(..) {
            job.cancel.store(true, Ordering::Relaxed);
            any = true;
        }
        any
    }

    /// Spawn a heavy assistant/workflow tool call on a background worker thread.
    pub fn start_tool(
        &mut self,
        ctx: egui::Context,
        spec: ToolJobSpec,
    ) -> Result<(), Box<ToolJobSpec>> {
        if self.tool_job.is_some() {
            return Err(Box::new(spec));
        }
        let entry = primary_entry(&spec.request).to_owned();
        let label = label_for_entry(&entry);
        let title = sparksmith_automation::session::metadata::find(&entry)
            .map_or("Assistant edit", |m| m.title);
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("sparksmith-engine".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let started = Instant::now();
                let ToolJobSpec {
                    opening,
                    base_revision,
                    base_document,
                    mut fork,
                    host,
                    grant,
                    turn_label,
                    unasked,
                    always_edits,
                    always_files,
                    always_view,
                    request,
                    allowed,
                } = spec;
                let stop = Cancel::from(Arc::clone(&flag));
                let mut session = Session::lending();
                session.set_flow_backend(Some(Arc::new(
                    crate::gpu_compute::adapters::GpuFlowStepAdapter::lazy(),
                )));
                let mut asker = WorkerAsker {
                    allowed,
                    unasked,
                    always_edits,
                    always_files,
                    always_view,
                };
                let mut window = OffscreenWindowHost;
                let is_entry = request.run.as_ref().is_some_and(|r| r.entry);
                let rehearsed = request.run.as_ref().is_some_and(|r| r.dry_run);
                let (called, file_changes) = stop.scope(|| {
                    session.lend_file(&mut fork, &host, |s| {
                        let input = request.input.clone();
                        if is_entry && rehearsed {
                            let before = s.engine().revision();
                            let envelope = desk::rehearse_on(
                                s,
                                &grant,
                                None,
                                Some(&mut window),
                                &mut asker,
                                &request.verb,
                                input,
                            );
                            Called {
                                envelope,
                                before,
                                after: s.engine().revision(),
                            }
                        } else if is_entry {
                            let before = s.engine().revision();
                            let envelope = desk::call_on(
                                s,
                                &grant,
                                None,
                                Some(&mut window),
                                &mut asker,
                                &request.verb,
                                input,
                            );
                            Called {
                                envelope,
                                before,
                                after: s.engine().revision(),
                            }
                        } else {
                            desk::verb_on(
                                s,
                                &grant,
                                None,
                                Some(&mut window),
                                &mut asker,
                                &request.verb,
                                input,
                            )
                        }
                    })
                });
                let cancelled = flag.load(Ordering::Relaxed);
                let built = (!cancelled && fork.revision() != base_revision).then_some(fork);
                let elapsed = started.elapsed();
                let _ = tx.send(FinishedToolJob {
                    opening,
                    base_revision,
                    base_document,
                    entry,
                    title,
                    turn_label,
                    request,
                    called,
                    built,
                    file_changes,
                    cancelled,
                    elapsed_secs: elapsed.as_secs_f32(),
                    elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                });
                ctx.request_repaint();
            }));
        match spawned {
            Ok(_) => {
                self.tool_job = Some(ActiveToolJob { label, cancel, rx });
                Ok(())
            }
            Err(_) => {
                // Thread spawn failed — unlikely, handled gracefully by caller.
                // Note: `spec` was moved into closure only on spawn attempt, so we
                // cannot return it here; report cancelled via channel not needed.
                Ok(())
            }
        }
    }

    /// Poll for a completed off-thread assistant/workflow tool call.
    pub fn poll_tool(&mut self) -> Option<FinishedToolJob> {
        let done = match self.tool_job.as_ref()?.rx.try_recv() {
            Ok(done) => Some(done),
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => None,
        };
        self.tool_job = None;
        done
    }

    /// Spawn a heavy Live MCP call on a background worker thread.
    #[allow(clippy::too_many_arguments)]
    pub fn start_live(
        &mut self,
        ctx: egui::Context,
        opening: u64,
        base_revision: u64,
        mut fork: Engine,
        host: HostFile,
        request: ControlRequest,
        admitted: Admitted,
    ) -> Result<(), Box<(ControlRequest, Admitted)>> {
        if self.live_job.is_some() {
            return Err(Box::new((request, admitted)));
        }
        let subject = admitted.subject();
        let label = label_for_entry(subject);
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("sparksmith-live-engine".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let stop = Cancel::from(Arc::clone(&flag));
                let mut session = Session::lending();
                session.set_flow_backend(Some(Arc::new(
                    crate::gpu_compute::adapters::GpuFlowStepAdapter::lazy(),
                )));
                let mut window = OffscreenWindowHost;
                let (reply, file_changes) = stop.scope(|| {
                    session.lend_file(&mut fork, &host, |s| live::run(s, &admitted, &mut window))
                });
                let cancelled = flag.load(Ordering::Relaxed) || request.ticket.is_cancelled();
                let built = (!cancelled && fork.revision() != base_revision).then_some(fork);
                let _ = tx.send(FinishedLiveJob {
                    opening,
                    base_revision,
                    subject,
                    request,
                    reply,
                    built,
                    file_changes,
                    cancelled,
                });
                ctx.request_repaint();
            }));
        if spawned.is_ok() {
            self.live_job = Some(ActiveLiveJob { label, cancel, rx });
        }
        Ok(())
    }

    /// Poll for a completed off-thread Live MCP call.
    pub fn poll_live(&mut self) -> Option<FinishedLiveJob> {
        let done = match self.live_job.as_ref()?.rx.try_recv() {
            Ok(done) => Some(done),
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => None,
        };
        self.live_job = None;
        done
    }

    /// Prepare attached PDFs off the UI thread for chat document reads.
    pub fn start_prepare_docs(
        &mut self,
        ctx: egui::Context,
        pdfs: Vec<PathBuf>,
        caps: Capabilities,
        request: ToolRequest,
        allowed: bool,
    ) -> Result<(), Box<ToolRequest>> {
        if self.docs_job.is_some() {
            return Err(Box::new(request));
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("sparksmith-docs".into())
            .spawn(move || {
                let stop = Cancel::from(Arc::clone(&flag));
                let sheets: Vec<sparksmith_assist::Datasheet> = pdfs
                    .iter()
                    .cloned()
                    .map(sparksmith_assist::Datasheet::File)
                    .collect();
                let prepared = stop
                    .scope(|| sparksmith_assist::documents::prepare(&sheets, &caps))
                    .map_err(|e| e.to_string());
                let cancelled = flag.load(Ordering::Relaxed);
                let _ = tx.send(FinishedDocsJob {
                    pdfs,
                    prepared,
                    request,
                    allowed,
                    cancelled,
                });
                ctx.request_repaint();
            });
        if spawned.is_ok() {
            self.docs_job = Some(ActiveDocsJob { cancel, rx });
        }
        Ok(())
    }

    /// Poll for completed background PDF preparation.
    pub fn poll_docs(&mut self) -> Option<FinishedDocsJob> {
        let done = match self.docs_job.as_ref()?.rx.try_recv() {
            Ok(done) => Some(done),
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => None,
        };
        self.docs_job = None;
        done
    }

    /// Compute `finish_turn` document diffs off the UI thread so ending or
    /// stopping a turn never stalls the egui frame.
    #[allow(clippy::too_many_arguments)]
    pub fn start_turn_diff(
        &mut self,
        ctx: egui::Context,
        opening: u64,
        summary_id: u64,
        own_spans: Vec<(Document, Document)>,
        others_spans: Vec<(Document, Document)>,
        settings: sparksmith_core::layout::CheckSettings,
        turn_label: String,
        before: u64,
        after: u64,
        outcome: sparksmith_assist::chat::Outcome,
    ) -> bool {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let steps = own_spans.len();
        let spawned = std::thread::Builder::new()
            .name("sparksmith-turn-diff".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let aggregate_spans = |spans: &[(Document, Document)]| -> Value {
                    let diffs: Vec<Value> = spans
                        .iter()
                        .filter_map(|(b, a)| {
                            if flag.load(Ordering::Relaxed) {
                                return None;
                            }
                            sparksmith_automation::session::difference(b, a, &settings).ok()
                        })
                        .collect();
                    crate::app::assistant_host::aggregate_differences(diffs.into_iter())
                };
                let own_diff = aggregate_spans(&own_spans);
                let others_diff = aggregate_spans(&others_spans);
                let _ = tx.send(FinishedTurnDiff {
                    opening,
                    summary_id,
                    own_diff,
                    others_diff,
                    turn_label,
                    before,
                    after,
                    steps,
                    outcome,
                });
                ctx.request_repaint();
            }));
        if spawned.is_ok() {
            self.diff_jobs.push(ActiveDiffJob { cancel, rx });
            true
        } else {
            false
        }
    }

    /// Drain any completed turn-diff computations.
    pub fn poll_turn_diffs(&mut self) -> Vec<FinishedTurnDiff> {
        let mut finished = Vec::new();
        self.diff_jobs.retain(|job| match job.rx.try_recv() {
            Ok(done) => {
                finished.push(done);
                false
            }
            Err(TryRecvError::Empty) => true,
            Err(TryRecvError::Disconnected) => false,
        });
        finished
    }

    /// Render a Mission-Control visual critique snapshot off the UI thread.
    pub fn start_snapshot(
        &mut self,
        ctx: egui::Context,
        opening: u64,
        card_id: u64,
        project: sparksmith_core::Project,
        params: view::SnapshotParams,
    ) -> bool {
        if self.snapshot_job.is_some() {
            return false;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("sparksmith-snapshot".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let outcome = if flag.load(Ordering::Relaxed) {
                    Err("snapshot cancelled".to_owned())
                } else {
                    crate::app::window_host::render_snapshot_offscreen(&project, &params)
                        .map_err(|e| e.message)
                };
                let _ = tx.send(FinishedSnapshotJob {
                    opening,
                    card_id,
                    outcome,
                });
                ctx.request_repaint();
            }));
        if spawned.is_ok() {
            self.snapshot_job = Some(ActiveSnapshotJob { cancel, rx });
            true
        } else {
            false
        }
    }

    /// Poll for a completed Mission-Control snapshot render.
    pub fn poll_snapshot(&mut self) -> Option<FinishedSnapshotJob> {
        let done = match self.snapshot_job.as_ref()?.rx.try_recv() {
            Ok(done) => Some(done),
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => None,
        };
        self.snapshot_job = None;
        done
    }
}

/// Refusal envelope sent when a background tool call is stale because the
/// document changed while the worker ran.
pub fn stale_envelope(entry: &str, expected: u64, current: u64) -> Value {
    json!({
        "ok": false,
        "error": {
            "code": "project.stale_revision",
            "entry": entry,
            "message": format!(
                "The board changed (revision {expected} -> {current}) while {entry} ran; nothing was overwritten."
            ),
            "next": "Inspect the latest revision and re-run if still needed."
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn heavy_entry_classifier_matches_all_offloaded_operations() {
        let scheduled = sparksmith_automation::session::worker_heavy_entries();
        assert!(
            !scheduled.is_empty(),
            "registered heavy worker entry set must not be empty"
        );
        // Every background-scheduled command MUST be a real registered command
        // in automation/session.rs.
        for &entry in &scheduled {
            assert!(
                sparksmith_automation::session::metadata::find(entry).is_some(),
                "worker-scheduled entry '{entry}' is not registered in automation/session.rs"
            );
            assert!(is_heavy_entry(entry), "{entry} should be classified heavy");
            assert_ne!(
                label_for_entry(entry),
                "Running engine task\u{2026}",
                "registered heavy entry '{entry}' should have a specific UI activity label"
            );
        }
        for entry in [
            "plan.sample_placements",
            "plan.place",
            "plan.suggest",
            "layout.autoroute",
            "layout.route_connect",
            "layout.route_report",
            "layout.tune_pairs",
            "layout.fanout",
            "fill.refill",
            "project.issues",
            "fabrication.preflight",
            "project.export_native",
            "project.export_fabrication",
            "project.export_variants_archive",
            "schematic.export_pdf",
            "view.render_snapshot",
        ] {
            assert!(
                sparksmith_automation::session::metadata::find(entry).is_some(),
                "{entry} must exist in the registered catalog"
            );
            assert!(is_heavy_entry(entry), "{entry} should be classified heavy");
        }
        // Stale / phantom command names must never be scheduled.
        for phantom in [
            "fabrication.generate",
            "export.native",
            "export.fabrication",
            "export.schematic_pdf",
            "kicad.import",
        ] {
            assert!(
                !is_heavy_entry(phantom),
                "unregistered phantom entry '{phantom}' must not be scheduled"
            );
        }
        assert!(!is_heavy_entry("project.inspect"));
        assert!(!is_heavy_entry("view.context"));
        assert!(!is_heavy_entry("schematic.add_wire"));
        assert!(!is_heavy_entry("kicad.read"));
        assert!(!is_heavy_entry("kicad.build"));
    }

    #[test]
    fn multi_op_apply_containing_heavy_op_is_offloaded() {
        let (tx, _rx) = mpsc::channel();
        let req = ToolRequest {
            verb: "apply".to_owned(),
            input: json!({
                "operations": [
                    {"op": "layout.placement_lock", "params": {}},
                    {"op": "layout.autoroute", "params": {}}
                ]
            }),
            reply: tx,
            run: None,
        };
        assert!(is_heavy_tool_request(&req));
        assert_eq!(primary_entry(&req), "layout.autoroute");
    }

    #[test]
    fn engine_worker_runs_project_issues_off_ui_thread_and_returns_called()
    -> Result<(), Box<dyn std::error::Error>> {
        let _ctx_guard = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let engine = Engine::demo()?;
        let (reply_tx, _reply_rx) = mpsc::channel();
        let req = ToolRequest {
            verb: "query".to_owned(),
            input: json!({"name": "project.issues", "params": {"scope": {"kind": "all"}}}),
            reply: reply_tx,
            run: None,
        };
        let mut grant = Grant::default();
        grant
            .modules
            .insert("checks".into(), sparksmith_core::Class::Read);
        grant
            .modules
            .insert("project".into(), sparksmith_core::Class::Read);
        let mut worker = EngineWorker::default();
        let ctx = egui::Context::default();
        let spec = ToolJobSpec {
            opening: engine.opening(),
            base_revision: engine.revision(),
            base_document: engine.document().clone(),
            fork: engine.fork(),
            host: HostFile::default(),
            grant,
            turn_label: None,
            unasked: vec!["project.issues".into()],
            always_edits: true,
            always_files: false,
            always_view: true,
            request: req,
            allowed: true,
        };
        assert!(worker.start_tool(ctx, spec).is_ok());
        assert!(worker.is_assistant_running());
        let deadline = Instant::now() + Duration::from_secs(15);
        let finished = loop {
            if let Some(done) = worker.poll_tool() {
                break done;
            }
            assert!(Instant::now() < deadline, "EngineWorker timed out");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(!worker.is_assistant_running());
        assert!(!finished.cancelled);
        assert_eq!(finished.called.envelope["ok"], true);
        assert!(finished.built.is_none());
        Ok(())
    }

    #[test]
    fn engine_worker_cancel_clears_active_slot_immediately()
    -> Result<(), Box<dyn std::error::Error>> {
        let _ctx_guard = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let engine = Engine::demo()?;
        let (reply_tx, _reply_rx) = mpsc::channel();
        let req = ToolRequest {
            verb: "query".to_owned(),
            input: json!({"name": "project.issues", "params": {"scope": {"kind": "all"}}}),
            reply: reply_tx,
            run: None,
        };
        let mut worker = EngineWorker::default();
        let spec = ToolJobSpec {
            opening: engine.opening(),
            base_revision: engine.revision(),
            base_document: engine.document().clone(),
            fork: engine.fork(),
            host: HostFile::default(),
            grant: Grant::default(),
            turn_label: None,
            unasked: Vec::new(),
            always_edits: true,
            always_files: false,
            always_view: true,
            request: req,
            allowed: true,
        };
        assert!(worker.start_tool(egui::Context::default(), spec).is_ok());
        assert!(worker.cancel_assistant());
        assert!(!worker.is_assistant_running());
        assert!(worker.poll_tool().is_none());
        Ok(())
    }
}
