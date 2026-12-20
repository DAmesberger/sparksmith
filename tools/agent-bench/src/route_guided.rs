//! Layer-3 Guided AI Workflow Routing Arm (`plan-and-route` via `sparksmith-assist`).
//!
//! Runs the real Sparksmith chat/workflow engine on a board file (live against
//! `ai.sparksmith.io` or any OpenAI-compatible endpoint, OR deterministically
//! replaying a recorded `trace.jsonl`), then evaluates the routed board with
//! the exact same A5 metrics (`clean_pass`, `drc_new`, `open_connections`,
//! `vias`, `total_length_mm`, `CraftsmanshipMetrics`) used by `cargo xtask route-bench`.
use crate::snapshot_host::BenchSnapshotHost;
use crate::trace::{self, Measured, Observer, Row, Trace};
use crate::{Result, live};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sparksmith_assist::chat::{self, ChatConfig, ChatLibrary, End, Tools};
use sparksmith_assist::model::{Budget, ModelProfile, Part, record::WorkflowMark};
use sparksmith_assist::verbs::Agent;
use sparksmith_automation::{Grant, Mode, Session, front::NoOne, session::SchemaDetail};
use sparksmith_core::layout::autoroute::board::AutorouteReport;
use sparksmith_core::layout::autoroute::report::route_report;
use sparksmith_core::layout::autoroute::synth::{CraftsmanshipMetrics, evaluate_craftsmanship};
use sparksmith_core::layout::{self};
use sparksmith_core::model::Project;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

/// Structured per-board result emitted by `sparksmith-agent-bench route-guided`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GuidedBoardResult {
    pub board_id: String,
    pub success: bool,
    pub clean_pass: bool,
    pub drc_new: usize,
    pub open_connections: usize,
    pub total_vias: usize,
    pub total_length_mm: f64,
    pub bend_count: usize,
    pub micro_jog_count: usize,
    pub corridor_adherence: f64,
    pub clearance_margin_score: f64,
    pub craftsmanship_score: f64,
    pub elapsed_ms: f64,
    pub requests: u32,
    pub estimated_prompt_tokens: u64,
    pub provider_input_tokens: u64,
    pub provider_output_tokens: u64,
}

struct GuidedCalls<'a> {
    session: &'a mut Session,
    grant: Grant,
    pending: &'a RefCell<Option<(String, trace::Call)>>,
}

impl Tools for GuidedCalls<'_> {
    fn call(&mut self, verb: &str, input: &Value) -> Value {
        let key = json!({"verb": verb, "arguments": input}).to_string();
        let started = Instant::now();
        let mut host = BenchSnapshotHost;
        let reply = Agent {
            session: self.session,
            grant: &self.grant,
            turn: None,
            window: Some(&mut host),
            asker: &mut NoOne,
        }
        .verb(verb, input.clone());
        let server_ms = started.elapsed().as_secs_f64() * 1000.0;
        let entry = trace::entry(input);
        let ok = reply["ok"] == true;
        let body = reply[if ok { "result" } else { "error" }].to_string();
        let wire = trace::Call {
            transport: trace::Transport::InProcess,
            request: None,
            call: None,
            visible_bytes: 0,
            verb: verb.to_owned(),
            entry,
            request_bytes: key.len(),
            ok,
            server_ms,
            reply_bytes: reply.to_string().len(),
            result_sha256: trace::digest(body.as_bytes()),
        };
        *self.pending.borrow_mut() = Some((key, wire));
        reply
    }
}

/// Entry point for:
/// - `sparksmith-agent-bench route-guided live BOARD OUT_DIR BASE_URL MODEL KEY_VAR`
/// - `sparksmith-agent-bench route-guided replay BOARD OUT_DIR TRACE_JSONL`
pub fn run(args: &[String]) -> Result<()> {
    match args {
        [mode, board, out_dir, base_url, model, key_var] if mode == "live" => {
            let arm = live::openai_arm(base_url, model, key_var, SchemaDetail::Input)?;
            let res = run_board(Path::new(board), Path::new(out_dir), arm, "live")?;
            println!("{}", serde_json::to_string(&res)?);
            Ok(())
        }
        [mode, board, out_dir, trace_path] if mode == "replay" => {
            let mark = board_mark(Path::new(board))?;
            let backend = trace::replay(Path::new(trace_path), &mark)?;
            let arm = crate::run::Arm {
                runner: "replay".into(),
                backend: Box::new(backend),
                profile: ModelProfile::anthropic("recorded"),
                budget: Budget::default(),
                detail: SchemaDetail::Input,
                reports_usage: false,
            };
            let res = run_board(Path::new(board), Path::new(out_dir), arm, "replay")?;
            println!("{}", serde_json::to_string(&res)?);
            Ok(())
        }
        _ => Err("usage: sparksmith-agent-bench route-guided live BOARD OUT_DIR BASE_URL MODEL KEY_VAR | replay BOARD OUT_DIR TRACE_JSONL".into()),
    }
}

fn board_mark(board_path: &Path) -> Result<WorkflowMark> {
    let bytes = std::fs::read(board_path)?;
    Ok(WorkflowMark {
        id: "route-guided".into(),
        version: "1.0".into(),
        digest: trace::digest(&bytes),
    })
}

fn copper_drc_keys(project: &Project) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for f in layout::checks(project, &Default::default()) {
        if matches!(
            f.code.as_str(),
            "board.clearance"
                | "board.overlap"
                | "board.outside_outline"
                | "board.edge_clearance"
                | "keepout.track"
                | "keepout.via"
                | "board.via_class"
                | "board.class_layer"
        ) {
            let key = format!("{}:{}", f.code.as_str(), f.message);
            out.insert(key, format!("{}: {}", f.code.as_str(), f.message));
        }
    }
    out
}

fn run_board(
    board_path: &Path,
    out_dir: &Path,
    arm: crate::run::Arm,
    runner_label: &str,
) -> Result<GuidedBoardResult> {
    std::fs::create_dir_all(out_dir)?;
    let dir = out_dir.canonicalize()?;
    let board_id = board_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("board")
        .to_owned();

    // Load starting board and strip unlocked copper so every arm starts from
    // the exact same unrouted baseline (locked copper preserved).
    let mut file = sparksmith_io::read_project(board_path)?;
    file.project.tracks.retain(|t| t.locked);
    file.project.vias.retain(|v| v.locked);
    let baseline_drc = copper_drc_keys(&file.project);

    let start_path = dir.join("start.sparksmith");
    let routed_path = dir.join("routed.sparksmith");
    sparksmith_io::write_project(&start_path, &file)?;
    std::fs::copy(&start_path, &routed_path)?;

    let mark = board_mark(&start_path)?;
    let trace_path = dir.join("trace.jsonl");
    if trace_path.exists() {
        std::fs::remove_file(&trace_path)?;
    }
    let trace = Trace::create(
        &trace_path,
        &Row::Start {
            workflow: mark,
            runner: runner_label.into(),
            detail: "input".into(),
        },
    )?;

    let defaults = sparksmith_io::new_project::shipped()?;
    let mut engine =
        sparksmith_core::Engine::from_file_with(file.clone(), &defaults.presets.glass_dk)?;
    engine.set_context(sparksmith_io::standards::shipped_context()?);
    let mut session = Session::fixture(engine);
    let lib = ChatLibrary::locate()?;
    let mut cfg = ChatConfig::new(&lib, arm.profile, arm.budget)?;
    cfg.surface_view.strategy = arm.detail;

    let mut grant = lib.reach.grant();
    grant.mode = Mode::AllowAll;
    grant.folders = vec![dir.clone()];

    // Open the board through the front door.
    let revision = session.engine().revision();
    let opened = Agent {
        session: &mut session,
        grant: &grant,
        turn: None,
        window: None,
        asker: &mut NoOne,
    }
    .verb(
        "act",
        json!({"name": "project.open", "expected_revision": revision, "params": {"path": routed_path}}),
    );
    if opened["ok"] != true {
        return Err(format!("route-guided: failed to open board: {opened}").into());
    }

    let goal = format!(
        "Run the complete neurosymbolic plan-and-route workflow unattended on the open board ({board_id}) to achieve 0 open connections, 0 new DRC errors, and clean pro-grade routing:\n\
         1. Inspect the floorplan (plan.get, plan.notes) and board rules; do not move locked placements or locked edges.\n\
         2. If fine-pitch BGAs or high-density QFNs are present, run layout.fanout.\n\
         3. Run layout.autoroute with prefer_floorplan=true and inspect layout.route_report + RouteDiagnostics (portal_overflows, via_overflows, left_corridor, A9 UNSAT cores).\n\
         4. If any connections remain open or DRC issues appear, use plan.suggest -> plan.propose -> plan.decide (or plan.sample_placements respecting locked anchors and floorplan corridors), selectively unroute affected nets, and re-run layout.autoroute for up to 3 bounded repair rounds.\n\
         5. Run layout.tune_pairs if differential pairs exist, refill pours if stale, verify project.issues has 0 copper errors, and save the board with project.save.\n\
         Do not ask interactive questions; proceed autonomously and finish with a concise summary."
    );

    let pending = RefCell::new(None);
    let mut calls = GuidedCalls {
        session: &mut session,
        grant,
        pending: &pending,
    };
    let mut observer = Observer::new(&trace, &pending, trace::Transport::InProcess);
    let mut io_result = Ok(());
    let mut model = Measured {
        backend: arm.backend,
        trace: &trace,
    };

    let started = Instant::now();
    let outcome = chat::turn(
        &cfg,
        &mut model,
        &mut Vec::new(),
        vec![Part::text(goal)],
        &mut calls,
        &mut |e| {
            if io_result.is_ok() {
                io_result = observer.event(e);
            }
        },
        &AtomicBool::new(false),
    );
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    io_result?;

    let success = matches!(outcome.end, End::Answered);

    // Inspect the final project directly from the live session (and persist it
    // to routed.sparksmith for offline inspection even if the model skipped save).
    let final_project = session.engine().project().clone();
    let mut save_file = file;
    save_file.project = final_project.clone();
    let _ = sparksmith_io::write_project(&routed_path, &save_file);

    let after_drc = copper_drc_keys(&final_project);
    let drc_new = after_drc
        .keys()
        .filter(|k| !baseline_drc.contains_key(*k))
        .count();
    let rr = route_report(&final_project, &BTreeMap::new(), &BTreeSet::new());
    let synth_report = AutorouteReport {
        clean_pass: drc_new == 0 && rr.open_connections == 0,
        profile: "default".into(),
        nets_total: rr.nets_total,
        nets_routed: rr.nets_routed,
        nets_open: rr.nets_open,
        open_connections: rr.open_connections,
        tracks_added: rr.total_tracks,
        vias_added: rr.total_vias,
        total_tracks: rr.total_tracks,
        total_vias: rr.total_vias,
        total_length_mm: rr.total_length_mm,
        negotiation_rounds: 0,
        ripup_rounds: 0,
        nets: rr.nets,
        cuts: Vec::new(),
        findings_new: Vec::new(),
        findings_resolved: 0,
        summary_lines: rr.lines,
        diagnostics: rr.diagnostics,
        prior_backend: None,
        prior_infer_ms: None,
        prior_nets: None,
        stage_grades: Vec::new(),
        pin_swaps_applied: Vec::new(),
    };
    let craft: CraftsmanshipMetrics = evaluate_craftsmanship(&final_project, &synth_report);

    let metrics = trace.metrics.borrow();
    let result = GuidedBoardResult {
        board_id,
        success,
        clean_pass: synth_report.clean_pass,
        drc_new,
        open_connections: synth_report.open_connections,
        total_vias: synth_report.total_vias,
        total_length_mm: synth_report.total_length_mm,
        bend_count: craft.bend_count,
        micro_jog_count: craft.micro_jog_count,
        corridor_adherence: craft.corridor_adherence,
        clearance_margin_score: craft.clearance_margin_score,
        craftsmanship_score: craft.craftsmanship_score,
        elapsed_ms,
        requests: metrics.model_requests as u32,
        estimated_prompt_tokens: metrics.estimated_prompt_tokens,
        provider_input_tokens: metrics.estimated_prompt_tokens,
        provider_output_tokens: metrics.estimated_output_tokens,
    };
    std::fs::write(
        dir.join("guided-result.json"),
        serde_json::to_string_pretty(&result)?,
    )?;
    Ok(result)
}
