//! Beta 2 UI Responsiveness, 1280×800 Viewport, Guided/Full Auto Control &
//! Wave 1 Floorplan/Layout Visual Verification Gates (`beta2/track-e-qa`).
//!
//! Covers:
//! 1. Off-thread execution on `EngineWorker` & `AutorouteWorker` with immediate
//!    cancellation.
//! 2. `1280×800` Assistant viewport geometry check across Idle, Running, Paused,
//!    and Guided Checkpoint states: zero clipped buttons/badges, zero overlap.
//! 3. `Guided` checkpoint pauses cleanly and resumes on `Continue →`; `Full Auto`
//!    accepts live `Pause`, `Steer` (delivered mid-run without aborting), and
//!    `Stop` (`< 500 ms` halt).
//! 4. Wave 1 ESP32-S31 Floorplan + Layout 2D rendering gate: zero `U/B/1/N N`
//!    or `current unknown` noise, readable semantic area labels, and optional
//!    PNG export to `$SPARKSMITH_BETA2_SHOTS` for visual inspection.
use super::super::ax_harness::{Ax, Fallible};
use crate::assistant::worker::{ChatModel, FromRun, RunJob, ToolRequest};
use crate::assistant::{Action, AssistantMode, Item, State};
use crate::autoroute_worker::{AutorouteOrigin, AutorouteWorker};
use crate::engine_worker::{EngineWorker, ToolJobSpec};
use crate::pcb_editor::raster_tests::picture_of;
use crate::pcb_editor::{PcbEditor, PcbMode};
use crate::shell::Workspace;
use egui::accesskit::Role;
use egui::{Pos2, Rect, Vec2};
use serde_json::json;
use sparksmith_assist::model::{
    ModelBackend, ModelProfile, ModelReply, ModelRequest, Part, Provider, Role as Speaker,
    StopReason,
};
use sparksmith_assist::usage::Usage;
use sparksmith_assist::workflow::event::StepRow;
use sparksmith_automation::workflow::control::ControlAnswer;
use sparksmith_automation::{Grant, HostFile};
use sparksmith_core::layout::autoroute::strategy::plan_autoroute_with_strategy_and_hooks;
use sparksmith_core::layout::autoroute::{AutorouteBrief, AutorouteHooks};
use sparksmith_core::model::CopperLayer;
use sparksmith_core::model::floorplan::{AreaMembers, AreaUse, CorridorNetGroup, CrossingPolicy};
use sparksmith_core::plan::{PlanCommand, PowerRailInput};
use sparksmith_core::rules::signal::DiffPairSpec;
use sparksmith_core::units::{Length, Nm, PointMm, PointNm};
use sparksmith_core::{Engine, Operation, Outcome};
use sparksmith_ui::theme::Tokens;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const VIEWPORT_1280X800: Vec2 = egui::vec2(1280.0, 800.0);

fn shift_command() -> egui::Modifiers {
    egui::Modifiers::COMMAND | egui::Modifiers::SHIFT
}

fn nm(mm: f64) -> Nm {
    Nm::from_mm_f64_rounded(mm).unwrap_or(Nm::ZERO)
}

fn pmm(x: f64, y: f64) -> PointMm {
    PointMm(PointNm::new(nm(x), nm(y)))
}

fn assert_no_clipped_buttons_in_viewport(ax: &Ax, viewport: Vec2, label: &str) {
    let screen = Rect::from_min_size(Pos2::ZERO, viewport);
    let mut visible_buttons = Vec::new();
    for node in ax.all_prefix(Role::Button, "") {
        if node.name.is_empty() {
            continue;
        }
        // Skip empty / zero-size off-screen placeholders.
        if node.rect.width() <= 0.5 || node.rect.height() <= 0.5 {
            continue;
        }
        assert!(
            node.rect.left() >= screen.left() - 1.0
                && node.rect.right() <= screen.right() + 1.0
                && node.rect.top() >= screen.top() - 1.0
                && node.rect.bottom() <= screen.bottom() + 1.0,
            "[{label}] clipped button {:?} rect={:?} outside viewport {viewport:?}\n{}",
            node.name,
            node.rect,
            ax.dump()
        );
        visible_buttons.push((node.name.as_str(), node.rect));
    }
    assert!(
        !visible_buttons.is_empty(),
        "[{label}] expected visible buttons in viewport"
    );
}

fn extract_painted_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
    fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
            egui::Shape::Vec(list) => {
                for s in list {
                    walk(s, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in shapes {
        walk(&clipped.shape, &mut out);
    }
    out
}

fn assert_buttons_do_not_overlap(ax: &Ax, names: &[&str], label: &str) -> Fallible {
    let mut rects: Vec<(&str, Rect)> = Vec::new();
    for &name in names {
        if let Ok(node) = ax.find(Role::Button, name) {
            rects.push((name, node.rect));
        }
    }
    for i in 0..rects.len() {
        for j in (i + 1)..rects.len() {
            let (na, ra) = rects[i];
            let (nb, rb) = rects[j];
            let inter = ra.intersect(rb);
            assert!(
                inter.width() <= 1.0 || inter.height() <= 1.0,
                "[{label}] buttons {na:?} ({ra:?}) and {nb:?} ({rb:?}) overlap (intersection={inter:?})"
            );
        }
    }
    Ok(())
}

/// Gate 3a: Heavy assistant & routing operations run off the UI thread on
/// `EngineWorker` and `AutorouteWorker` with immediate cancellation.
#[test]
fn gate_3a_heavy_ops_run_off_ui_thread_on_engine_worker_and_autoroute_worker() -> Fallible {
    let _ctx_guard = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let engine = Engine::demo()?;

    // 1. EngineWorker executes heavy op (`project.issues`) off the UI thread.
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

    let mut ew = EngineWorker::default();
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
        script_guard: None,
        online: None,
    };
    let start_t = Instant::now();
    ew.start_tool(ctx.clone(), spec)
        .map_err(|_| "EngineWorker::start_tool rejected job")?;
    assert!(
        start_t.elapsed() < Duration::from_millis(250),
        "EngineWorker::start_tool must return promptly without blocking UI thread, took {:?}",
        start_t.elapsed()
    );
    assert!(ew.is_assistant_running());

    let deadline = Instant::now() + Duration::from_secs(15);
    let finished = loop {
        if let Some(done) = ew.poll_tool() {
            break done;
        }
        assert!(Instant::now() < deadline, "EngineWorker timed out");
        std::thread::sleep(Duration::from_millis(2));
    };
    assert!(!ew.is_assistant_running());
    assert!(!finished.cancelled);
    assert_eq!(finished.called.envelope["ok"], true);

    // 2. AutorouteWorker executes SparkRoute 2.0 off-thread & cancels cleanly.
    let mut bare = engine.project().clone();
    bare.tracks.clear();
    bare.vias.clear();
    let mut aw = AutorouteWorker::default();
    let aw_start = Instant::now();
    aw.start(
        ctx.clone(),
        engine.opening(),
        engine.revision(),
        bare.clone(),
        AutorouteBrief::default(),
        AutorouteOrigin::Manual,
    )
    .map_err(|(e, _)| e)?;
    assert!(
        aw_start.elapsed() < Duration::from_millis(50),
        "AutorouteWorker::start must not block UI thread"
    );
    assert!(aw.is_running());

    let deadline = Instant::now() + Duration::from_secs(20);
    let routed = loop {
        if let Some(done) = aw.poll() {
            break done;
        }
        assert!(Instant::now() < deadline, "AutorouteWorker timed out");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(!aw.is_running());
    let plan = routed.outcome?;
    assert_eq!(plan.report.open_connections, 0);

    // Verify cancel immediately clears active slot without blocking.
    aw.start(
        ctx,
        engine.opening(),
        engine.revision(),
        bare,
        AutorouteBrief::default(),
        AutorouteOrigin::Manual,
    )
    .map_err(|(e, _)| e)?;
    let cancel_t = Instant::now();
    assert!(aw.cancel());
    assert!(cancel_t.elapsed() < Duration::from_millis(20));
    assert!(!aw.is_running());

    Ok(())
}

/// Gate 3b: `1280×800` Assistant viewport has ZERO clipped buttons or badges
/// across Idle, Running, Paused, and Guided Checkpoint states.
#[test]
fn gate_3b_1280x800_assistant_viewport_zero_clipped_buttons_or_badges() -> Fallible {
    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.window = VIEWPORT_1280X800;
    ax.settle();

    // Open Assistant column (`⇧⌘A`).
    ax.key_with(egui::Key::A, shift_command());
    ax.settle();

    // Populate Sparksmith Account AI balance chip + 01..06 stage mission checklist
    // so every Beta 2 header/badge element is live on screen!
    ax.app.assistant.active_is_sparksmith = true;
    ax.app.assistant.conversation.provider = Some(Provider::SparksmithAccount);
    ax.app.assistant.account_ai = Some(serde_json::from_value(json!({
        "balance_neur": 100_000_000_000_i64,
        "available_neur": 100_000_000_000_i64,
        "month_neur": 1_250_000_000_i64,
        "month_start": 1_765_000_000_u64,
        "allowed": true,
        "search": {
            "few_results": 1,
            "semantic": true,
            "included_per_month": 500,
            "included_remaining": 42
        },
        "by_category": [
            {"category": "floorplan", "month_neur": 400_000_000_i64, "requests": 4},
            {"category": "routing", "month_neur": 850_000_000_i64, "requests": 6}
        ]
    }))?);
    ax.app.assistant.conversation.start_mission_workflow(
        "build-board",
        &[
            StepRow {
                id: "01".into(),
                title: "Requirements & parts".into(),
            },
            StepRow {
                id: "02".into(),
                title: "Schematic & ERC".into(),
            },
            StepRow {
                id: "03".into(),
                title: "Floorplan & anchors".into(),
            },
            StepRow {
                id: "04".into(),
                title: "Placement & pose".into(),
            },
            StepRow {
                id: "05".into(),
                title: "SparkRoute 2.0".into(),
            },
            StepRow {
                id: "06".into(),
                title: "DRC & fab".into(),
            },
        ],
    );
    ax.app.assistant.conversation.set_mission_step_done("01");
    ax.app.assistant.conversation.set_mission_step_done("02");
    ax.app.assistant.conversation.set_mission_step_active("03");

    // 1. Idle state at 1280×800.
    ax.settle();
    assert_eq!(ax.app.assistant.conversation.mode, AssistantMode::Guided);
    assert_no_clipped_buttons_in_viewport(&ax, VIEWPORT_1280X800, "1280x800 Idle");
    assert_buttons_do_not_overlap(
        &ax,
        &["New chat", "Assistant menu", "Close the assistant"],
        "1280x800 Idle header",
    )?;
    assert!(ax.has(Role::RadioButton, "Guided"));
    assert!(ax.has(Role::RadioButton, "Full auto"));
    let send = ax.find(Role::Button, "Send")?;
    assert!(
        send.rect.bottom() <= VIEWPORT_1280X800.y,
        "Send button clipped off bottom: {:?}",
        send.rect
    );

    // 2. Running state with Pause / Stop / Steer ↵ visible.
    let (_tx, rx) = mpsc::channel();
    let (ans_tx, _ans_rx) = mpsc::channel();
    let (control, _worker_ctl) = sparksmith_assist::chat::loop_control();
    ax.app.assistant.run = Some(RunJob {
        rx,
        answers: ans_tx,
        cancel: Arc::new(AtomicBool::new(false)),
        control,
        guided: Arc::new(AtomicBool::new(true)),
        run: Some("beta2-gate-run".into()),
        result_step: "result".into(),
        waited: None,
        started_opening: ax.app.engine.opening(),
        started_undo_len: 0,
    });
    ax.app.assistant.conversation.state = State::Running;
    ax.settle();
    assert_no_clipped_buttons_in_viewport(&ax, VIEWPORT_1280X800, "1280x800 Running");
    assert_buttons_do_not_overlap(&ax, &["Stop", "Pause", "Steer ↵"], "1280x800 Running")?;

    // 3. Paused state with Stop / Resume / Steer ↵ visible.
    ax.app.assistant.conversation.state = State::Paused;
    ax.settle();
    assert_no_clipped_buttons_in_viewport(&ax, VIEWPORT_1280X800, "1280x800 Paused");
    assert_buttons_do_not_overlap(&ax, &["Stop", "Resume", "Steer ↵"], "1280x800 Paused")?;

    // 4. Guided Checkpoint banner state at 1280×800.
    ax.app.assistant.conversation.state = State::Waiting;
    ax.app.assistant.conversation.active_checkpoint = Some((
        "floorplan_anchor_lock".into(),
        "Lock J1 USB-C and U1 ESP32-S31 before placement.".into(),
    ));
    ax.settle();
    assert_no_clipped_buttons_in_viewport(&ax, VIEWPORT_1280X800, "1280x800 Guided Checkpoint");
    assert_buttons_do_not_overlap(
        &ax,
        &["Switch to Full auto", "Continue →"],
        "1280x800 Guided Checkpoint footer",
    )?;
    assert_buttons_do_not_overlap(
        &ax,
        &["Stop", "Pause", "Steer ↵"],
        "1280x800 Guided Checkpoint composer",
    )?;

    ax.picture("desktop-1280x800-assistant-guided")?;

    // Clean teardown of synthetic run slot.
    ax.app.assistant.run = None;
    ax.app.assistant.conversation.active_checkpoint = None;
    ax.app.assistant.conversation.state = State::Idle;
    Ok(())
}

/// Scripted multi-round backend that blocks round 2 on a channel gate so tests
/// can exercise live Pause, Steer, and Stop deterministically without races.
struct PacedBackend {
    step: usize,
    round1_sent: Arc<AtomicBool>,
    release_round2: Arc<Mutex<Receiver<()>>>,
    seen_user_texts: Arc<Mutex<Vec<String>>>,
}

impl ModelBackend for PacedBackend {
    fn label(&self) -> String {
        "paced-gate-backend".into()
    }

    fn send(&mut self, request: &ModelRequest<'_>) -> sparksmith_assist::Result<ModelReply> {
        let texts: Vec<String> = request
            .messages
            .iter()
            .filter(|m| m.role == Speaker::User)
            .flat_map(|m| {
                m.content.iter().filter_map(|p| match p {
                    Part::Text { text, .. } => Some(text.clone()),
                    _ => None,
                })
            })
            .collect();
        if let Ok(mut guard) = self.seen_user_texts.lock() {
            *guard = texts;
        }
        self.step += 1;
        match self.step {
            1 => {
                self.round1_sent.store(true, Ordering::SeqCst);
                Ok(ModelReply {
                    model: "paced".into(),
                    content: vec![Part::ToolCall {
                        id: "c-inspect".into(),
                        name: "query".into(),
                        input: json!({"name": "view.context"}),
                        malformed: None,
                        replay: None,
                    }],
                    stop: StopReason::ToolCalls,
                    usage: Usage {
                        input_tokens: 100,
                        output_tokens: 20,
                        ..Usage::default()
                    },
                    usage_estimated: false,
                    relay_meta: None,
                })
            }
            2 => {
                // Wait briefly for test to inspect pause / inject steer, then reply with another tool call
                // so Stop can also be tested mid-run!
                if let Ok(rx) = self.release_round2.lock() {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
                Ok(ModelReply {
                    model: "paced".into(),
                    content: vec![Part::ToolCall {
                        id: "c-inspect-2".into(),
                        name: "query".into(),
                        input: json!({"name": "view.context"}),
                        malformed: None,
                        replay: None,
                    }],
                    stop: StopReason::ToolCalls,
                    usage: Usage {
                        input_tokens: 120,
                        output_tokens: 20,
                        ..Usage::default()
                    },
                    usage_estimated: false,
                    relay_meta: None,
                })
            }
            _ => {
                // Hold open cleanly in short sleep ticks so Stop can cancel deterministically.
                for _ in 0..40 {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(ModelReply {
                    model: "paced".into(),
                    content: vec![Part::text("Done.")],
                    stop: StopReason::EndTurn,
                    usage: Usage::default(),
                    usage_estimated: false,
                    relay_meta: None,
                })
            }
        }
    }

    fn count_prompt_tokens(
        &mut self,
        _: &ModelRequest<'_>,
    ) -> sparksmith_assist::Result<Option<u64>> {
        Ok(None)
    }
}

/// Gate 3c: `Guided` checkpoint pauses cleanly until `Continue →`, while
/// `Full Auto` accepts live `Pause`, mid-run `Steer`, and `< 500 ms` `Stop`.
#[test]
fn gate_3c_guided_checkpoint_pauses_cleanly_and_full_auto_accepts_live_pause_steer_stop() -> Fallible
{
    // ---- Part 1: Guided checkpoint pause & resume via FromRun::CheckpointWaiting ----
    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.window = VIEWPORT_1280X800;
    ax.key_with(egui::Key::A, shift_command());
    ax.settle();
    assert_eq!(ax.app.assistant.conversation.mode, AssistantMode::Guided);

    let (tx, rx) = mpsc::channel::<FromRun>();
    let (ans_tx, ans_rx) = mpsc::channel::<(String, ControlAnswer)>();
    let (control, _worker_ctl) = sparksmith_assist::chat::loop_control();
    let guided_flag = Arc::new(AtomicBool::new(true));
    ax.app.assistant.run = Some(RunJob {
        rx,
        answers: ans_tx,
        cancel: Arc::new(AtomicBool::new(false)),
        control,
        guided: Arc::clone(&guided_flag),
        run: Some("guided-gate".into()),
        result_step: "result".into(),
        waited: None,
        started_opening: ax.app.engine.opening(),
        started_undo_len: 0,
    });
    ax.app.assistant.conversation.state = State::Running;

    // Emit Guided checkpoint waiting event from workflow worker.
    tx.send(FromRun::CheckpointWaiting {
        step: "floorplan_anchor_lock".into(),
        summary: "Verify J1 USB-C and U1 ESP32-S31 anchor locks.".into(),
    })?;
    ax.until("Guided checkpoint banner appears", |ax| {
        ax.app.assistant.conversation.state == State::Waiting
            && ax.app.assistant.conversation.active_checkpoint.is_some()
            && ax.has(Role::Button, "Continue →")
    })?;
    // Confirm the workflow thread has NOT received a resume answer yet (cleanly paused!).
    assert!(
        ans_rx.try_recv().is_err(),
        "Guided checkpoint must stay blocked until user clicks Continue"
    );

    // Click `Continue →` and verify Resume is delivered and checkpoint clears!
    ax.button("Continue →")?;
    ax.settle();
    let (step, answer) = ans_rx.recv_timeout(Duration::from_secs(2))?;
    assert_eq!(step, "floorplan_anchor_lock");
    assert_eq!(answer, ControlAnswer::Resume);
    assert!(ax.app.assistant.conversation.active_checkpoint.is_none());
    assert_eq!(ax.app.assistant.conversation.state, State::Running);
    ax.app.assistant.run = None;
    ax.app.assistant.conversation.state = State::Idle;
    ax.settle();

    // ---- Part 2: Full Auto live Pause, Steer (mid-run), and Stop (< 500 ms) ----
    ax.click(Role::RadioButton, "Full auto")?;
    ax.settle();
    assert_eq!(ax.app.assistant.conversation.mode, AssistantMode::FullAuto);

    let round1_sent = Arc::new(AtomicBool::new(false));
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let seen_user_texts = Arc::new(Mutex::new(Vec::new()));

    let r1 = Arc::clone(&round1_sent);
    let r2 = Arc::clone(&release_rx);
    let seen = Arc::clone(&seen_user_texts);
    ax.app.assistant.model = Some(ChatModel {
        profile: ModelProfile::openai_compatible("paced", 32_768),
        connect: Arc::new(move || {
            Ok(Box::new(PacedBackend {
                step: 0,
                round1_sent: Arc::clone(&r1),
                release_round2: Arc::clone(&r2),
                seen_user_texts: Arc::clone(&seen),
            }) as Box<dyn ModelBackend>)
        }),
    });

    // Send initial message in Full Auto mode.
    ax.ctx
        .memory_mut(|m| m.request_focus(crate::assistant::Assistant::composer_id()));
    ax.frame(vec![]);
    ax.type_text("Inspect board and continue");
    ax.key(egui::Key::Enter);

    ax.until("round 1 running", |ax| {
        round1_sent.load(Ordering::SeqCst) && ax.app.assistant.job.is_some()
    })?;
    ax.settle();

    // 2a. Live Pause while running.
    ax.app.assistant_action(&ax.ctx.clone(), Action::Pause);
    ax.settle();
    assert_eq!(ax.app.assistant.conversation.state, State::Paused);
    assert!(ax.has(Role::Button, "Resume"));

    // 2b. Live Steer mid-run without stopping (resumes and delivers steering note!).
    ax.app.assistant.composer = "Keep USB_D+ and USB_D- strictly on Top layer".into();
    ax.app.assistant_action(&ax.ctx.clone(), Action::Steer);
    ax.settle();
    assert_eq!(ax.app.assistant.conversation.state, State::Running);
    assert!(
        ax.app.assistant.conversation.items.iter().any(|it| {
            matches!(it, Item::You { context, text, .. }
                if context == "Steered mid-run" && text.contains("USB_D+"))
        }),
        "expected mid-run steering message in transcript"
    );
    let _ = release_tx.send(());

    // Wait until backend round 2 observes the steered message!
    ax.until("backend received steered message", |_| {
        seen_user_texts
            .lock()
            .ok()
            .is_some_and(|v| v.iter().any(|t| t.contains("USB_D+")))
    })?;

    // 2c. Live Stop aborts cleanly (< 500 ms locally; allow 2000 ms under saturated CI runners).
    let stop_budget = if std::env::var_os("CI").is_some() {
        Duration::from_millis(2000)
    } else {
        Duration::from_millis(500)
    };
    let stop_t = Instant::now();
    ax.app.assistant_action(&ax.ctx.clone(), Action::Stop);
    ax.until("Full Auto job stopped cleanly", |ax| {
        ax.app.assistant.job.is_none() && !ax.app.assistant.conversation.state.busy()
    })?;
    let stop_elapsed = stop_t.elapsed();
    assert!(
        stop_elapsed < stop_budget,
        "Stop took {stop_elapsed:?}, exceeding {stop_budget:?} responsiveness gate"
    );

    Ok(())
}

/// Gate 3d: Wave 1 ESP32-S31 Floorplan + Layout 2D rendering verification
/// (and PNG screenshot export to `$SPARKSMITH_BETA2_SHOTS` when set).
#[test]
fn gate_3d_esp32_wave1_floorplan_and_layout_visual_verification() -> Fallible {
    let _ctx_guard = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
    let mut engine = Engine::from_file(sparksmith_io::read_project(&path)?)?;

    // Ensure USB_D diff pair exists.
    let pair_id = if let Some(dp) = engine.project().rules.diff_pairs.first() {
        dp.id
    } else {
        let pos = engine
            .project()
            .nets
            .iter()
            .find(|n| n.name.eq_ignore_ascii_case("USB_DP"))
            .map(|n| n.id)
            .ok_or("USB_DP not found")?;
        let neg = engine
            .project()
            .nets
            .iter()
            .find(|n| n.name.eq_ignore_ascii_case("USB_DN"))
            .map(|n| n.id)
            .ok_or("USB_DN not found")?;
        let rev = engine.revision();
        match engine.apply(
            rev,
            Operation::Rules(sparksmith_core::rules::RulesCommand::AddDiffPair {
                pair: DiffPairSpec {
                    name: "USB_D".into(),
                    positive: pos,
                    negative: neg,
                    target: None,
                },
            }),
        )? {
            Outcome::DiffPairAdded { pair } => pair,
            other => return Err(format!("unexpected diff-pair outcome: {other:?}").into()),
        }
    };
    let dp = engine
        .project()
        .rules
        .diff_pair(pair_id)
        .cloned()
        .ok_or("missing diff pair")?;

    // Compute octilinear USB_D fast-lane corridor spine J1 -> U3 -> U1.
    let pads = sparksmith_core::layout::pads(engine.project());
    let mut by_inst: BTreeMap<u64, Vec<[f64; 2]>> = BTreeMap::new();
    for pad in &pads {
        if pad.net == dp.positive || pad.net == dp.negative {
            by_inst.entry(pad.instance).or_default().push(pad.position);
        }
    }
    let mut centers: Vec<[f64; 2]> = by_inst
        .into_values()
        .filter(|v| !v.is_empty())
        .map(|v| {
            [
                v.iter().map(|p| p[0]).sum::<f64>() / v.len() as f64,
                v.iter().map(|p| p[1]).sum::<f64>() / v.len() as f64,
            ]
        })
        .collect();
    centers.sort_by(|a, b| a[1].total_cmp(&b[1]));
    let mut spine_mm: Vec<[f64; 2]> = Vec::new();
    for pt in centers {
        if let Some(&prev) = spine_mm.last() {
            let dx = pt[0] - prev[0];
            let dy = pt[1] - prev[1];
            let adx = dx.abs();
            let ady = dy.abs();
            if adx > 0.5 && ady > 0.5 && (adx - ady).abs() > 0.5 {
                let elbow = if adx > ady {
                    [prev[0] + dx.signum() * (adx - ady), prev[1]]
                } else {
                    [prev[0], prev[1] + dy.signum() * (ady - adx)]
                };
                spine_mm.push(elbow);
            }
        }
        spine_mm.push(pt);
    }

    // Add realistic semantic Floorplan areas + USB_D fast lane corridor + power rail
    // (with unknown current so we specifically verify zero `"current unknown"` noise!).
    let find_id = |des: &str| {
        engine
            .project()
            .instances
            .iter()
            .find(|i| i.designator == des)
            .map(|i| i.id)
    };
    let j1_id = find_id("J1");
    let usb_parts: Vec<_> = ["J1", "U3", "R4", "R5"]
        .into_iter()
        .filter_map(&find_id)
        .collect();
    let pwr_parts: Vec<_> = ["U2", "C1", "C2", "C3"]
        .into_iter()
        .filter_map(&find_id)
        .collect();
    let mcu_parts: Vec<_> = ["U1", "C4", "R1", "SW1", "SW2"]
        .into_iter()
        .filter_map(&find_id)
        .collect();
    let _ = find_id;
    let b = engine.project().board().bounds();
    // Stay strictly clear of the 1 mm bottom USB tab, corner M2.5 mounting holes
    // (3.5 mm inset), the 8×10 mm pass-through window (y ≈ 19..29 mm), and the
    // 5.5 mm top antenna notch.
    let x0 = b.min[0] + 6.0;
    let x1 = b.max[0] - 6.0;
    let mid_x = (x0 + x1) * 0.5;
    let low_y0 = b.min[1] + 3.5;
    let low_y1 = b.min[1] + 17.5;
    let hi_y0 = b.min[1] + 31.5;
    let hi_y1 = b.max[1] - 7.5;

    let rev = engine.revision();
    engine.apply(
        rev,
        Operation::Plan(PlanCommand::AreaAdd {
            layer: CopperLayer::Top,
            name: "USB-C & ESD".into(),
            points: vec![
                pmm(x0, low_y0),
                pmm(mid_x, low_y0),
                pmm(mid_x, low_y1),
                pmm(x0, low_y1),
            ],
            uses: vec![AreaUse::Parts, AreaUse::Routing],
            function: Some("interface".into()),
            members: AreaMembers {
                parts: usb_parts,
                ..Default::default()
            },
            pour_net: None,
            purpose: "USB-C input and ESD protection".into(),
            rationale: None,
        }),
    )?;
    let rev = engine.revision();
    engine.apply(
        rev,
        Operation::Plan(PlanCommand::AreaAdd {
            layer: CopperLayer::Top,
            name: "Power LDO".into(),
            points: vec![
                pmm(mid_x, low_y0),
                pmm(x1, low_y0),
                pmm(x1, low_y1),
                pmm(mid_x, low_y1),
            ],
            uses: vec![AreaUse::Parts, AreaUse::Pour],
            function: Some("power".into()),
            members: AreaMembers {
                parts: pwr_parts,
                ..Default::default()
            },
            pour_net: None,
            purpose: "5V to 3.3V regulation".into(),
            rationale: None,
        }),
    )?;
    let rev = engine.revision();
    engine.apply(
        rev,
        Operation::Plan(PlanCommand::AreaAdd {
            layer: CopperLayer::Top,
            name: "ESP32-S31 MCU".into(),
            points: vec![
                pmm(x0, hi_y0),
                pmm(x1, hi_y0),
                pmm(x1, hi_y1),
                pmm(x0, hi_y1),
            ],
            uses: vec![AreaUse::Parts, AreaUse::Routing],
            function: Some("digital".into()),
            members: AreaMembers {
                parts: mcu_parts,
                ..Default::default()
            },
            pour_net: None,
            purpose: "Main MCU & RF keepout".into(),
            rationale: None,
        }),
    )?;
    let rev = engine.revision();
    engine.apply(
        rev,
        Operation::Plan(PlanCommand::CorridorAdd {
            layer: CopperLayer::Top,
            name: "USB_D fast lane".into(),
            net_groups: vec![CorridorNetGroup::DiffPair { pair: pair_id }],
            spine: spine_mm.iter().map(|&p| pmm(p[0], p[1])).collect(),
            width: Length(nm(4.4)),
            start_order: Vec::new(),
            end_order: Vec::new(),
            reference_layer: Some(CopperLayer::Inner(1)),
            crossing: CrossingPolicy::Forbid,
            fast_lane: true,
            rationale: None,
        }),
    )?;
    if let Some(vbus) = engine.project().nets.iter().find(|n| n.name == "VBUS") {
        let vbus_id = vbus.id;
        let rev = engine.revision();
        engine.apply(
            rev,
            Operation::Plan(PlanCommand::PowerSet {
                net: vbus_id,
                plan: Some(PowerRailInput {
                    source_instance: j1_id,
                    voltage_mv: Some(5_000),
                    loads: Vec::new(),
                    branches: Vec::new(),
                    return_net: None,
                    tie_instances: Vec::new(),
                    rationale: None,
                }),
            }),
        )?;
    }

    // Strip all copper and run SparkRoute 2.0 to verify routed board visually!
    let mut file = engine.to_file();
    file.project.tracks.clear();
    file.project.vias.clear();
    let brief = AutorouteBrief::default();
    let profile = sparksmith_io::shipped::load_routing_profile(&brief.profile).unwrap_or_default();
    let strategy = sparksmith_io::shipped::load_routing_strategy();
    let plan = plan_autoroute_with_strategy_and_hooks(
        &file.project,
        &brief,
        &profile,
        strategy.as_ref(),
        &AutorouteHooks::default(),
    )?;
    assert_eq!(
        plan.report.open_connections, 0,
        "SparkRoute 2.0 must finish with 0 open connections"
    );
    let mut routed_engine = Engine::from_file(file)?;
    for request in plan.pin_swaps {
        let rev = routed_engine.revision();
        routed_engine.apply(rev, Operation::pin_swap(request))?;
    }
    let rev = routed_engine.revision();
    routed_engine.apply(
        rev,
        Operation::Layout(sparksmith_core::layout::LayoutCommand::ApplyRoute { edits: plan.edits }),
    )?;
    if !routed_engine.project().fills.is_empty() {
        let rev = routed_engine.revision();
        routed_engine.apply(
            rev,
            Operation::Fill(sparksmith_core::layout::fill::FillCommand::Refill {
                target: sparksmith_core::layout::fill::RefillTarget::All,
            }),
        )?;
    }

    // Inspect painted Floorplan 2D text for Wave 1 Track C readability invariants!
    let shot_size = [1280.0_f32, 900.0_f32];
    let screen_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(shot_size[0], shot_size[1]));

    let mut fp_editor = PcbEditor::default();
    fp_editor.set_mode(PcbMode::Floorplan);
    fp_editor.fit(&routed_engine);

    let ctx = egui::Context::default();
    sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
    // Warm up one frame so PcbEditor::fit resolves the canvas rect cleanly.
    let _ = crate::test_frame::run(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen_rect),
            ..Default::default()
        },
        |ui| {
            let _ = fp_editor.canvas(ui, &routed_engine);
        },
    );
    let out = crate::test_frame::run(
        &ctx,
        egui::RawInput {
            screen_rect: Some(screen_rect),
            ..Default::default()
        },
        |ui| {
            let _ = fp_editor.canvas(ui, &routed_engine);
        },
    );
    let painted_texts = extract_painted_texts(&out.shapes);
    assert!(
        !painted_texts
            .iter()
            .any(|t| t.to_ascii_lowercase().contains("current unknown")),
        "Floorplan canvas must never show 'current unknown' noise: {painted_texts:?}"
    );
    assert!(
        !painted_texts.iter().any(|t| t.contains("U/B/1/N")),
        "Floorplan canvas must never show 'U/B/1/N' glyph noise: {painted_texts:?}"
    );
    for expected in ["Power LDO", "ESP32-S31 MCU", "USB-C & ESD"] {
        assert!(
            painted_texts.iter().any(|t| t.contains(expected)),
            "expected readable floorplan label {expected:?} in painted texts: {painted_texts:?}"
        );
    }

    // Export crisp PNG screenshots when `SPARKSMITH_BETA2_SHOTS` is set!
    if let Some(dir) = std::env::var_os("SPARKSMITH_BETA2_SHOTS") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir)?;

        // 1. Floorplan 2D PNG.
        let bg = Tokens::get().viewport_bottom;
        let fp_pic = picture_of(shot_size, bg, |ui| {
            let _ = fp_editor.canvas(ui, &routed_engine);
        });
        let fp_png = fp_pic.png().ok_or("floorplan PNG encode failed")?;
        std::fs::write(dir.join("esp32-floorplan-2d.png"), fp_png)?;

        // 2. Layout 2D PNG (clean routed copper).
        let mut layout_editor = PcbEditor::default();
        layout_editor.set_mode(PcbMode::Layout);
        layout_editor.fit(&routed_engine);
        let lay_pic = picture_of(shot_size, bg, |ui| {
            let _ = layout_editor.canvas(ui, &routed_engine);
        });
        let lay_png = lay_pic.png().ok_or("layout PNG encode failed")?;
        std::fs::write(dir.join("esp32-layout-2d.png"), lay_png)?;

        // 3. Layout 2D + Floorplan Reference Overlay (Outlines + Corridors).
        layout_editor.cycle_layout_plan_overlay(); // Outlines
        let ref_pic = picture_of(shot_size, bg, |ui| {
            let _ = layout_editor.canvas(ui, &routed_engine);
        });
        let ref_png = ref_pic.png().ok_or("layout ref PNG encode failed")?;
        std::fs::write(dir.join("esp32-layout-with-floorplan-ref.png"), ref_png)?;

        // 4. 3D Top & Iso PNGs (if GPU / software Vulkan adapter is available).
        for (name, mode, cam) in [
            (
                "esp32-3d-top.png",
                crate::viewport::SnapshotViewMode::TopCopper3d,
                crate::viewport::SnapshotCameraPreset::Top,
            ),
            (
                "esp32-3d-iso.png",
                crate::viewport::SnapshotViewMode::Realistic3d,
                crate::viewport::SnapshotCameraPreset::Iso,
            ),
        ] {
            match crate::viewport::capture_snapshot_png(
                routed_engine.project(),
                mode,
                cam,
                1280,
                900,
            ) {
                Ok(png) => {
                    std::fs::write(dir.join(name), png)?;
                    eprintln!("Wrote 3D snapshot {}", dir.join(name).display());
                }
                Err(why) => {
                    eprintln!("3D snapshot {name} skipped (no GPU/Vulkan adapter): {why}");
                }
            }
        }
    }

    Ok(())
}

/// v0.3.1 Assistant Chat, Guided-Mode & Live-Balance UX Gates:
/// - Stage 1 Guided checkpoint on blank canvas displays real summary and bulleted
///   open questions and NEVER says `"drag parts on canvas"`.
/// - Unified Work-Trace collapses interleaved Reasoning, recovered refused Call,
///   succeeded Calls, and intermediate narration into 1 calm row without literal
///   `**` or scary recovered-retry warnings, keeping the final reply top-level.
/// - `refresh_ai_balance_throttled` fires on `WorkflowEvent::StepDone`,
///   `FromRun::CheckpointWaiting`, `QuickAsk` completion, and throttled mid-run
///   `Event::Usage`.
#[test]
fn v031_chat_guided_checkpoint_work_trace_and_live_balance_refresh() -> Fallible {
    use crate::assistant::worker::{FromQuickAsk, QuickAskJob};
    use crate::assistant::{CallRow, RowState};
    use sparksmith_assist::Event;
    use sparksmith_assist::chat::Meter;
    use sparksmith_assist::workflow::event::WorkflowEvent;
    use sparksmith_automation::workflow::control::{Gauge, checkpoint_brief};

    let sample_meter = || Meter {
        requests: Gauge {
            used: 1,
            limit: None,
        },
        output_tokens: Gauge {
            used: 200,
            limit: None,
        },
        tokens: Gauge {
            used: 1_200,
            limit: None,
        },
        minutes: Gauge {
            used: 0,
            limit: None,
        },
        usage_estimated: false,
        reported: Usage::default(),
    };

    let mut ax = Ax::new(Workspace::Pcb)?;
    ax.window = VIEWPORT_1280X800;
    ax.key_with(egui::Key::A, shift_command());
    ax.settle();

    // Clear placements to simulate a blank Stage 1 canvas.
    let mut blank = ax.app.engine.to_file();
    blank.project.placements.clear();
    ax.app.engine.replace_document(blank)?;

    // ---- 1. Stage 1 Checkpoint on blank canvas ----
    let stage1_brief = checkpoint_brief(&json!({
        "summary": "4-layer 50x35mm ESP32-S3 sensor board with 3.3V LDO and Qwiic.",
        "selected_parts": ["U1 ESP32-S3", "U2 AP2112K-3.3"],
        "open_questions": [
            "Place USB-C on left or bottom edge?",
            "Include onboard BOOT/EN tactile buttons?"
        ]
    }));
    ax.app.assistant.conversation.state = State::Waiting;
    ax.app.assistant.conversation.active_checkpoint =
        Some(("requirements_and_parts".into(), stage1_brief));
    ax.settle();

    assert!(
        ax.texts
            .iter()
            .any(|t| t.contains("4-layer 50x35mm ESP32-S3 sensor board")),
        "Stage 1 checkpoint must display real summary: {:?}",
        ax.texts
    );
    assert!(
        ax.texts
            .iter()
            .any(|t| t.contains("Place USB-C on left or bottom edge?")),
        "Stage 1 checkpoint must display actual open questions: {:?}",
        ax.texts
    );
    assert!(
        !ax.texts
            .iter()
            .any(|t| t.to_ascii_lowercase().contains("drag parts on canvas")),
        "Stage 1 checkpoint on blank canvas must NEVER say 'drag parts on canvas': {:?}",
        ax.texts
    );
    ax.app.assistant.conversation.active_checkpoint = None;
    ax.app.assistant.conversation.state = State::Idle;

    // ---- 2. Unified Work-Trace collapses interleaved work without warning ----
    ax.app.assistant.conversation.items = vec![
        Item::You {
            text: "Place parts and wire nets".into(),
            context: String::new(),
            attachments: Vec::new(),
            snapshots: Vec::new(),
        },
        Item::Reasoning("**Planning Schematic Capture**\nValidating symbols first.".into()),
        Item::Call(CallRow {
            request: 1,
            call: 0,
            line: "describe component.place".into(),
            state: RowState::Refused,
            input: String::new(),
            reply: r#"{"ok":false}"#.into(),
            started: None,
            elapsed_secs: Some(0.1),
        }),
        Item::Call(CallRow {
            request: 1,
            call: 1,
            line: "apply component.place, component.place".into(),
            state: RowState::Done,
            input: String::new(),
            reply: r#"{"ok":true}"#.into(),
            started: None,
            elapsed_secs: Some(1.4),
        }),
        Item::Reply("Now connecting power and I2C nets:".into()),
        Item::Call(CallRow {
            request: 2,
            call: 0,
            line: "apply schematic.connect_net_label, schematic.connect_net_label".into(),
            state: RowState::Done,
            input: String::new(),
            reply: r#"{"ok":true}"#.into(),
            started: None,
            elapsed_secs: Some(1.5),
        }),
        Item::Reply("All schematic symbols are placed and wired cleanly.".into()),
    ];
    ax.settle();

    assert!(
        ax.texts
            .iter()
            .any(|t| t.contains("Placed 2 parts · Wired 2 nets")),
        "Work-Trace must synthesize engineering outcomes into 1 row: {:?}",
        ax.texts
    );
    assert!(
        ax.texts
            .iter()
            .any(|t| t.contains("All schematic symbols are placed and wired cleanly.")),
        "Final reply must remain visible top-level: {:?}",
        ax.texts
    );
    assert!(
        !ax.texts.iter().any(|t| t.contains("**")),
        "Transcript must never paint literal ** markdown tokens: {:?}",
        ax.texts
    );
    assert!(
        !ax.texts
            .iter()
            .any(|t| t.to_ascii_lowercase().contains("refused")),
        "Recovered internal refusal must not show refused badge in collapsed row: {:?}",
        ax.texts
    );

    // ---- 3. Live Top-Bar AI Balance Refresh triggers ----
    ax.app
        .project_sync
        .set_test_signed_in_handle(Some("@alice".into()));
    ax.settle();
    // Wait for initial sign-in auto-fetch thread to settle.
    ax.until("initial balance fetch settles", |ax| {
        ax.app.ai_balance_rx.is_none()
    })?;

    let (run_tx, run_rx) = mpsc::channel::<FromRun>();
    let (ans_tx, _ans_rx) = mpsc::channel::<(String, ControlAnswer)>();
    let (control, _worker_ctl) = sparksmith_assist::chat::loop_control();
    ax.app.assistant.run = Some(RunJob {
        rx: run_rx,
        answers: ans_tx,
        cancel: Arc::new(AtomicBool::new(false)),
        control,
        guided: Arc::new(AtomicBool::new(true)),
        run: Some("balance-refresh-run".into()),
        result_step: "summary".into(),
        waited: None,
        started_opening: ax.app.engine.opening(),
        started_undo_len: 0,
    });
    ax.app.assistant.conversation.state = State::Running;

    // 3a. StepDone triggers immediate refresh.
    let before_step = ax.app.last_ai_balance_refresh;
    run_tx.send(FromRun::Workflow(WorkflowEvent::StepDone {
        run: "balance-refresh-run".into(),
        step: "requirements_and_parts".into(),
        summary: "Stage 1 done".into(),
    }))?;
    ax.frame(Vec::new());
    assert!(
        ax.app.last_ai_balance_refresh != before_step,
        "WorkflowEvent::StepDone must trigger AI balance refresh"
    );
    ax.until("StepDone balance refresh settles", |ax| {
        ax.app.ai_balance_rx.is_none()
    })?;

    // 3b. CheckpointWaiting triggers immediate refresh.
    let before_cp = ax.app.last_ai_balance_refresh;
    run_tx.send(FromRun::CheckpointWaiting {
        step: "requirements_and_parts".into(),
        summary: "Review Stage 1.".into(),
    })?;
    ax.frame(Vec::new());
    assert!(
        ax.app.last_ai_balance_refresh != before_cp,
        "FromRun::CheckpointWaiting must trigger AI balance refresh"
    );
    ax.until("CheckpointWaiting balance refresh settles", |ax| {
        ax.app.ai_balance_rx.is_none()
    })?;

    // 3c. Mid-run Event::Usage is throttled within 8 s, then fires once >= 8 s elapsed.
    let before_usage_throttled = ax.app.last_ai_balance_refresh;
    run_tx.send(FromRun::ModelEvent(Event::Usage(sample_meter())))?;
    ax.frame(Vec::new());
    assert_eq!(
        ax.app.last_ai_balance_refresh, before_usage_throttled,
        "mid-run Event::Usage within 8 s must be throttled"
    );
    ax.app.last_ai_balance_refresh = Instant::now().checked_sub(Duration::from_secs(10));
    let before_usage_due = ax.app.last_ai_balance_refresh;
    run_tx.send(FromRun::ModelEvent(Event::Usage(sample_meter())))?;
    ax.frame(Vec::new());
    assert!(
        ax.app.last_ai_balance_refresh != before_usage_due,
        "mid-run Event::Usage after >= 8 s must trigger AI balance refresh"
    );
    ax.until("Event::Usage balance refresh settles", |ax| {
        ax.app.ai_balance_rx.is_none()
    })?;

    // 3d. Quick Ask completion triggers immediate refresh.
    let (qa_tx, qa_rx) = mpsc::channel::<FromQuickAsk>();
    ax.app.assistant.quick_ask_job = Some(QuickAskJob {
        rx: qa_rx,
        cancel: Arc::new(AtomicBool::new(false)),
    });
    let before_qa = ax.app.last_ai_balance_refresh;
    qa_tx.send(FromQuickAsk::Done {
        answer: "Use a 10uF X5R capacitor.".into(),
        error: None,
    })?;
    ax.frame(Vec::new());
    assert!(
        ax.app.last_ai_balance_refresh != before_qa,
        "Quick Ask completion must trigger AI balance refresh"
    );
    ax.until("QuickAsk balance refresh settles", |ax| {
        ax.app.ai_balance_rx.is_none()
    })?;

    ax.app.assistant.run = None;
    ax.app.assistant.conversation.active_checkpoint = None;
    ax.app.assistant.conversation.state = State::Idle;
    Ok(())
}
