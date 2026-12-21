//! `cargo xtask route-dataset` (`L0`/`L1` parallel self-play JSONL exporter)
//! and `cargo xtask route-bench` (`A5` multi-arm `no-plan`/`no-model`/`full`
//! benchmark harness with Craftsmanship metrics and byte-identical replay check).
use crate::{Result, root};
use serde::Serialize;
use sparksmith_core::layout::autoroute::floorplan::FloorplanGuidance;
use sparksmith_core::layout::autoroute::global::AutorouteBrief;
use sparksmith_core::layout::autoroute::profile::RoutingProfile;
use sparksmith_core::layout::autoroute::strategy::{
    RoutingStrategy, build_l3b_portal_graph, build_l4_floorplan_graph, build_l6_state,
    extract_l3a_features, plan_autoroute_with_strategy,
};
use sparksmith_core::layout::autoroute::synth::{
    CraftsmanshipMetrics, DifficultyGrade, StackupKind, SynthBoardConfig, TraceBundle,
    apply_plan_to_clone, evaluate_craftsmanship, extract_trace_record, generate_synth_board,
};
use sparksmith_core::layout::route_space::RouteSpace;
use sparksmith_core::model::Project;
use sparksmith_core::plan::route_loop::{NeuroLoopOptions, run_neurosymbolic_route_loop};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

struct BoardCase {
    board_id: String,
    difficulty: String,
    project: Project,
}

/// Structural sanity guard preventing degenerate/empty boards from counting as
/// a vacuous `clean_pass` in `route-bench`.
fn is_non_degenerate_board(project: &Project) -> bool {
    !project.placements.is_empty() && !project.nets.is_empty()
}

/// Entry point for `cargo xtask route-dataset`.
pub fn run_dataset(args: &[String]) -> Result<()> {
    let mut boards: usize = 64;
    let mut seed: u64 = 1_000;
    let mut out_path = root()?.join("target/route-dataset.jsonl");
    let mut threads: usize = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4);
    let mut real_boards: Vec<PathBuf> = Vec::new();
    let mut include_examples = true;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--boards" => {
                i += 1;
                boards = args
                    .get(i)
                    .ok_or("--boards requires a count")?
                    .parse::<usize>()?;
            }
            "--seed" => {
                i += 1;
                seed = args
                    .get(i)
                    .ok_or("--seed requires an integer")?
                    .parse::<u64>()?;
            }
            "--out" => {
                i += 1;
                out_path = PathBuf::from(args.get(i).ok_or("--out requires a path")?);
            }
            "--threads" => {
                i += 1;
                threads = args
                    .get(i)
                    .ok_or("--threads requires a count")?
                    .parse::<usize>()?
                    .max(1);
            }
            "--real-board" => {
                i += 1;
                real_boards.push(PathBuf::from(
                    args.get(i).ok_or("--real-board requires a path")?,
                ));
            }
            "--no-examples" => {
                include_examples = false;
            }
            other => {
                return Err(format!(
                    "unknown route-dataset flag '{other}'; usage: cargo xtask route-dataset \
                     [--boards N] [--out PATH] [--seed S] [--threads T] [--real-board PATH]... [--no-examples]"
                )
                .into());
            }
        }
        i += 1;
    }

    let cases = collect_cases(boards, seed, include_examples, &real_boards)?;
    let profile = load_routing_profile()?;
    let t0 = Instant::now();
    let total = cases.len();
    let worker_count = threads.min(total.max(1));
    let cursor = AtomicUsize::new(0);

    let mut bundles: Vec<TraceBundle> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let cases_ref = &cases;
            let profile_ref = &profile;
            let cursor_ref = &cursor;
            handles.push(scope.spawn(move || -> Vec<TraceBundle> {
                let mut local = Vec::new();
                loop {
                    let idx = cursor_ref.fetch_add(1, Ordering::Relaxed);
                    if idx >= cases_ref.len() {
                        break;
                    }
                    let case = &cases_ref[idx];
                    if let Ok(bundle) = extract_trace_record(
                        case.board_id.clone(),
                        case.difficulty.clone(),
                        &case.project,
                        profile_ref,
                    ) {
                        local.push(bundle);
                    }
                }
                local
            }));
        }
        let mut merged = Vec::with_capacity(total);
        for h in handles {
            if let Ok(part) = h.join() {
                merged.extend(part);
            }
        }
        merged
    });

    // Deterministic output order regardless of worker thread timing.
    bundles.sort_by(|a, b| a.board_id.cmp(&b.board_id));

    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let file = File::create(&out_path)?;
    let mut writer = BufWriter::new(file);
    let mut clean_count = 0usize;
    let mut l3a_total = 0usize;
    let mut l3b_nodes = 0usize;
    let mut l4_total = 0usize;
    let mut l6_total = 0usize;
    let mut craft_sum = 0.0;
    for bundle in &bundles {
        if bundle.clean_pass {
            clean_count += 1;
        }
        l3a_total += bundle.l3a_records.len();
        l3b_nodes += bundle.l3b_record.node_features.len();
        if bundle.l4_record.is_some() {
            l4_total += 1;
        }
        l6_total += bundle.l6_records.len();
        craft_sum += bundle.craftsmanship.craftsmanship_score;
        let line = serde_json::to_string(bundle)?;
        writeln!(writer, "{line}")?;
    }
    writer.flush()?;

    let secs = t0.elapsed().as_secs_f64();
    let n = bundles.len().max(1) as f64;
    println!(
        "route-dataset: wrote {} boards to {} in {:.2}s ({} threads)",
        bundles.len(),
        out_path.display(),
        secs,
        worker_count
    );
    println!(
        "  clean_pass: {}/{} ({:.1}%)  mean_craftsmanship: {:.3}",
        clean_count,
        bundles.len(),
        100.0 * clean_count as f64 / n,
        craft_sum / n
    );
    println!(
        "  records: L3a={} nets, L3b={} portal nodes, L4={} floorplans, L6={} rounds",
        l3a_total, l3b_nodes, l4_total, l6_total
    );
    Ok(())
}

/// Per-board outcome stored in `BenchReport` JSON for stackup/difficulty analysis.
#[derive(Clone, Debug, Serialize)]
struct BoardOutcome {
    board_id: String,
    stackup_layers: usize,
    difficulty: String,
    clean_pass: bool,
    drc_new: usize,
    open_connections: usize,
    vias: usize,
    length_mm: f64,
    bends: usize,
    craftsmanship: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    repair_rounds: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    placement_option: Option<String>,
}

/// Aggregated metrics for one A5 benchmark arm
/// (`no-plan`, `no-model`, `single-shot-ml`, `neuro-loop`, `guided-ai`).
#[derive(Clone, Debug, Serialize)]
struct ArmSummary {
    arm: String,
    boards: usize,
    clean_pass_count: usize,
    clean_pass_pct: f64,
    total_drc_new: usize,
    total_open_conns: usize,
    total_vias: usize,
    total_length_mm: f64,
    total_bends: usize,
    total_micro_jogs: usize,
    mean_corridor_adherence: f64,
    mean_clearance_margin: f64,
    mean_craftsmanship: f64,
    solver_ms_total: f64,
    inference_ms_total: f64,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    repair_rounds_total: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    proposals_accepted_total: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pin_swaps_total: usize,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    ai_requests_total: u32,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    ai_tokens_total: u64,
    lex_score: [f64; 6],
    replay_identical: bool,
    boards_detail: Vec<BoardOutcome>,
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}
fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}
fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

#[derive(Clone, Debug, Serialize)]
struct BenchReport {
    boards: usize,
    models_loaded: bool,
    arms: Vec<ArmSummary>,
}

enum GuidedMode {
    Live {
        base_url: String,
        model: String,
        key_var: String,
    },
    Replay {
        trace_dir: PathBuf,
    },
}

/// Entry point for `cargo xtask route-bench`.
pub fn run_bench(args: &[String]) -> Result<()> {
    let mut boards: usize = 16;
    let mut seed: u64 = 90_000;
    let mut models_dir = root()?.join("library/models");
    let mut real_boards: Vec<PathBuf> = Vec::new();
    let mut include_examples = true;
    let mut out_json: Option<PathBuf> = None;
    let mut keep_placement = false;
    let mut guided: Option<GuidedMode> = None;
    let mut guided_limit: usize = 6;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--boards" => {
                i += 1;
                boards = args
                    .get(i)
                    .ok_or("--boards requires a count")?
                    .parse::<usize>()?;
            }
            "--seed" => {
                i += 1;
                seed = args
                    .get(i)
                    .ok_or("--seed requires an integer")?
                    .parse::<u64>()?;
            }
            "--models-dir" => {
                i += 1;
                models_dir = PathBuf::from(args.get(i).ok_or("--models-dir requires a dir")?);
            }
            "--real-board" => {
                i += 1;
                real_boards.push(PathBuf::from(
                    args.get(i).ok_or("--real-board requires a path")?,
                ));
            }
            "--no-examples" => {
                include_examples = false;
            }
            "--keep-placement" => {
                keep_placement = true;
            }
            "--guided-limit" => {
                i += 1;
                guided_limit = args
                    .get(i)
                    .ok_or("--guided-limit requires a count")?
                    .parse::<usize>()?
                    .max(1);
            }
            "--guided-ai" => {
                let base_url = args
                    .get(i + 1)
                    .ok_or("--guided-ai requires BASE_URL MODEL KEY_ENV")?
                    .clone();
                let model = args
                    .get(i + 2)
                    .ok_or("--guided-ai requires BASE_URL MODEL KEY_ENV")?
                    .clone();
                let key_var = args
                    .get(i + 3)
                    .ok_or("--guided-ai requires BASE_URL MODEL KEY_ENV")?
                    .clone();
                i += 3;
                guided = Some(GuidedMode::Live {
                    base_url,
                    model,
                    key_var,
                });
            }
            "--guided-replay" => {
                i += 1;
                let trace_dir = PathBuf::from(
                    args.get(i)
                        .ok_or("--guided-replay requires a directory of traces")?,
                );
                guided = Some(GuidedMode::Replay { trace_dir });
            }
            "--out" => {
                i += 1;
                out_json = Some(PathBuf::from(args.get(i).ok_or("--out requires a path")?));
            }
            other => {
                return Err(format!(
                    "unknown route-bench flag '{other}'; usage: cargo xtask route-bench \
                     [--boards N] [--models-dir DIR] [--seed S] [--real-board PATH]... [--no-examples] \
                     [--keep-placement] [--guided-ai BASE_URL MODEL KEY_ENV | --guided-replay DIR] [--guided-limit N] [--out FILE]"
                )
                .into());
            }
        }
        i += 1;
    }

    let strategy = sparksmith_io::shipped::load_routing_strategy_from_dir(&models_dir)?;
    let models_loaded = strategy.is_some();
    let cases = collect_cases(boards, seed, include_examples, &real_boards)?;
    let profile = load_routing_profile()?;

    let mut arms = vec![
        eval_arm("no-plan", &cases, &profile, false, None)?,
        eval_arm("no-model", &cases, &profile, true, None)?,
        eval_arm("single-shot-ml", &cases, &profile, true, strategy.as_ref())?,
        eval_neuro_loop_arm(
            "neuro-loop",
            &cases,
            &profile,
            strategy.as_ref(),
            !keep_placement,
        )?,
    ];
    if let Some(ref gmode) = guided {
        let subset = select_guided_subset(&cases, guided_limit);
        arms.push(eval_guided_ai_arm("guided-ai", &subset, gmode)?);
    }

    println!(
        "A5 Neurosymbolic Route Benchmark ({} boards, models={}, L5_place={})",
        cases.len(),
        if models_loaded {
            "loaded"
        } else {
            "none (classical fallback)"
        },
        if keep_placement { "locked" } else { "enabled" }
    );
    println!(
        "{:<15} {:>8} {:>5} {:>5} {:>6} {:>9} {:>7} {:>6} {:>7} {:>7} {:>7} {:>9} {:>8} {:>7}",
        "arm",
        "clean%",
        "drc",
        "open",
        "vias",
        "len_mm",
        "bends",
        "jogs",
        "corr%",
        "margin",
        "craft",
        "solve_ms",
        "inf_ms",
        "replay"
    );
    for a in &arms {
        println!(
            "{:<15} {:>7.1}% {:>5} {:>5} {:>6} {:>9.1} {:>7} {:>6} {:>6.1}% {:>7.3} {:>7.3} {:>9.1} {:>8.2} {:>7}",
            a.arm,
            a.clean_pass_pct,
            a.total_drc_new,
            a.total_open_conns,
            a.total_vias,
            a.total_length_mm,
            a.total_bends,
            a.total_micro_jogs,
            a.mean_corridor_adherence * 100.0,
            a.mean_clearance_margin,
            a.mean_craftsmanship,
            a.solver_ms_total,
            a.inference_ms_total,
            if a.replay_identical { "ok" } else { "DIFF" }
        );
        if a.repair_rounds_total > 0 || a.ai_requests_total > 0 {
            println!(
                "   -> boards={} repair_rounds={} proposals={} pin_swaps={} ai_reqs={} ai_tokens={}",
                a.boards,
                a.repair_rounds_total,
                a.proposals_accepted_total,
                a.pin_swaps_total,
                a.ai_requests_total,
                a.ai_tokens_total
            );
        }
    }

    if let Some(path) = out_json {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let report = BenchReport {
            boards: cases.len(),
            models_loaded,
            arms,
        };
        std::fs::write(&path, serde_json::to_string_pretty(&report)?)?;
        println!("wrote benchmark report to {}", path.display());
    }
    Ok(())
}

fn eval_arm(
    arm_name: &str,
    cases: &[BoardCase],
    profile: &RoutingProfile,
    prefer_floorplan: bool,
    strategy: Option<&RoutingStrategy>,
) -> Result<ArmSummary> {
    let brief = AutorouteBrief {
        prefer_floorplan,
        rip_up_existing: true,
        ..Default::default()
    };

    let threads = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .min(16)
        .min(cases.len().max(1));
    let cursor = AtomicUsize::new(0);

    type SingleArmRow = (usize, BoardOutcome, usize, f64, f64, f64, f64, bool);
    let mut per_board: Vec<SingleArmRow> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let cursor_ref = &cursor;
            let brief_ref = &brief;
            handles.push(scope.spawn(move || {
                let mut local = Vec::new();
                loop {
                    let idx = cursor_ref.fetch_add(1, Ordering::Relaxed);
                    if idx >= cases.len() {
                        break;
                    }
                    let case = &cases[idx];
                    let mut bare = case.project.clone();
                    bare.tracks.retain(|t| t.locked);
                    bare.vias.retain(|v| v.locked);

                    let inf_ms =
                        strategy.map_or(0.0, |strat| measure_inference_ms(&bare, profile, strat));

                    let t0 = Instant::now();
                    let Ok(plan) =
                        plan_autoroute_with_strategy(&bare, brief_ref, profile, strategy)
                    else {
                        continue;
                    };
                    let solve_ms = t0.elapsed().as_secs_f64() * 1000.0;

                    let mut replay_ok = true;
                    if idx == 0 {
                        if let Ok(plan2) =
                            plan_autoroute_with_strategy(&bare, brief_ref, profile, strategy)
                        {
                            if plan.edits.add != plan2.edits.add
                                || plan.edits.vias != plan2.edits.vias
                                || plan.report.clean_pass != plan2.report.clean_pass
                            {
                                replay_ok = false;
                            }
                        } else {
                            replay_ok = false;
                        }
                    }

                    let routed = apply_plan_to_clone(&bare, &plan);
                    let craft: CraftsmanshipMetrics = evaluate_craftsmanship(&routed, &plan.report);
                    let outcome = BoardOutcome {
                        board_id: case.board_id.clone(),
                        stackup_layers: bare.stackup.layers().len(),
                        difficulty: case.difficulty.clone(),
                        clean_pass: plan.report.clean_pass && is_non_degenerate_board(&bare),
                        drc_new: plan.report.findings_new.len(),
                        open_connections: plan.report.open_connections,
                        vias: plan.report.total_vias,
                        length_mm: plan.report.total_length_mm,
                        bends: craft.bend_count,
                        craftsmanship: craft.craftsmanship_score,
                        repair_rounds: None,
                        placement_option: None,
                    };
                    local.push((
                        idx,
                        outcome,
                        craft.micro_jog_count,
                        craft.corridor_adherence,
                        craft.clearance_margin_score,
                        solve_ms,
                        inf_ms,
                        replay_ok,
                    ));
                }
                local
            }));
        }
        let mut merged = Vec::with_capacity(cases.len());
        for h in handles {
            if let Ok(part) = h.join() {
                merged.extend(part);
            }
        }
        merged
    });
    per_board.sort_by_key(|r| r.0);

    let mut clean_pass_count = 0usize;
    let mut total_drc_new = 0usize;
    let mut total_open_conns = 0usize;
    let mut total_vias = 0usize;
    let mut total_length_mm = 0.0;
    let mut total_bends = 0usize;
    let mut total_micro_jogs = 0usize;
    let mut corr_sum = 0.0;
    let mut margin_sum = 0.0;
    let mut craft_sum = 0.0;
    let mut solver_ms_total = 0.0;
    let mut inference_ms_total = 0.0;
    let mut replay_identical = true;
    let mut boards_detail = Vec::with_capacity(per_board.len());

    for (_, out, jogs, corr, margin, sms, ims, rok) in per_board {
        if out.clean_pass {
            clean_pass_count += 1;
        }
        total_drc_new += out.drc_new;
        total_open_conns += out.open_connections;
        total_vias += out.vias;
        total_length_mm += out.length_mm;
        total_bends += out.bends;
        total_micro_jogs += jogs;
        corr_sum += corr;
        margin_sum += margin;
        craft_sum += out.craftsmanship;
        solver_ms_total += sms;
        inference_ms_total += ims;
        replay_identical &= rok;
        boards_detail.push(out);
    }

    let denom = cases.len().max(1) as f64;
    let mean_corridor_adherence = corr_sum / denom;
    let mean_clearance_margin = margin_sum / denom;
    let mean_craftsmanship = craft_sum / denom;
    let lex_score = [
        clean_pass_count as f64,
        -(total_drc_new as f64),
        -(total_open_conns as f64),
        (mean_craftsmanship * 1000.0).round() / 1000.0,
        -(total_vias as f64),
        -(total_length_mm * 10.0).round() / 10.0,
    ];

    Ok(ArmSummary {
        arm: arm_name.into(),
        boards: cases.len(),
        clean_pass_count,
        clean_pass_pct: 100.0 * clean_pass_count as f64 / denom,
        total_drc_new,
        total_open_conns,
        total_vias,
        total_length_mm,
        total_bends,
        total_micro_jogs,
        mean_corridor_adherence,
        mean_clearance_margin,
        mean_craftsmanship,
        solver_ms_total,
        inference_ms_total,
        repair_rounds_total: 0,
        proposals_accepted_total: 0,
        pin_swaps_total: 0,
        ai_requests_total: 0,
        ai_tokens_total: 0,
        lex_score,
        replay_identical,
        boards_detail,
    })
}

fn eval_neuro_loop_arm(
    arm_name: &str,
    cases: &[BoardCase],
    profile: &RoutingProfile,
    strategy: Option<&RoutingStrategy>,
    optimize_placement: bool,
) -> Result<ArmSummary> {
    let opts = NeuroLoopOptions {
        optimize_placement,
        ..Default::default()
    };

    let threads = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .min(16)
        .min(cases.len().max(1));
    let cursor = AtomicUsize::new(0);

    #[allow(clippy::type_complexity)]
    type LoopArmRow = (
        usize,
        BoardOutcome,
        usize,
        f64,
        f64,
        f64,
        f64,
        usize,
        usize,
        usize,
        bool,
    );
    let mut per_board: Vec<LoopArmRow> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let cursor_ref = &cursor;
            let opts_ref = &opts;
            handles.push(scope.spawn(move || {
                let mut local = Vec::new();
                loop {
                    let idx = cursor_ref.fetch_add(1, Ordering::Relaxed);
                    if idx >= cases.len() {
                        break;
                    }
                    let case = &cases[idx];
                    let mut bare = case.project.clone();
                    bare.tracks.retain(|t| t.locked);
                    bare.vias.retain(|v| v.locked);

                    let inf_ms =
                        strategy.map_or(0.0, |strat| measure_inference_ms(&bare, profile, strat));

                    let t0 = Instant::now();
                    let Ok((routed, rep)) =
                        run_neurosymbolic_route_loop(&bare, profile, strategy, opts_ref)
                    else {
                        continue;
                    };
                    let solve_ms = t0.elapsed().as_secs_f64() * 1000.0;

                    let mut replay_ok = true;
                    if idx == 0 {
                        if let Ok((routed2, rep2)) =
                            run_neurosymbolic_route_loop(&bare, profile, strategy, opts_ref)
                        {
                            if routed.tracks != routed2.tracks
                                || routed.vias != routed2.vias
                                || rep.final_report.clean_pass != rep2.final_report.clean_pass
                            {
                                replay_ok = false;
                            }
                        } else {
                            replay_ok = false;
                        }
                    }

                    let final_rep = &rep.final_report;
                    let craft = &rep.craftsmanship;
                    let outcome = BoardOutcome {
                        board_id: case.board_id.clone(),
                        stackup_layers: bare.stackup.layers().len(),
                        difficulty: case.difficulty.clone(),
                        clean_pass: final_rep.clean_pass && is_non_degenerate_board(&bare),
                        drc_new: final_rep.findings_new.len(),
                        open_connections: final_rep.open_connections,
                        vias: final_rep.total_vias,
                        length_mm: final_rep.total_length_mm,
                        bends: craft.bend_count,
                        craftsmanship: craft.craftsmanship_score,
                        repair_rounds: Some(rep.repair_rounds_run),
                        placement_option: rep.placement_option_used.clone(),
                    };
                    local.push((
                        idx,
                        outcome,
                        craft.micro_jog_count,
                        craft.corridor_adherence,
                        craft.clearance_margin_score,
                        solve_ms,
                        inf_ms,
                        rep.repair_rounds_run,
                        rep.proposals_accepted,
                        rep.pin_swaps_applied,
                        replay_ok,
                    ));
                }
                local
            }));
        }
        let mut merged = Vec::with_capacity(cases.len());
        for h in handles {
            if let Ok(part) = h.join() {
                merged.extend(part);
            }
        }
        merged
    });
    per_board.sort_by_key(|r| r.0);

    let mut clean_pass_count = 0usize;
    let mut total_drc_new = 0usize;
    let mut total_open_conns = 0usize;
    let mut total_vias = 0usize;
    let mut total_length_mm = 0.0;
    let mut total_bends = 0usize;
    let mut total_micro_jogs = 0usize;
    let mut corr_sum = 0.0;
    let mut margin_sum = 0.0;
    let mut craft_sum = 0.0;
    let mut solver_ms_total = 0.0;
    let mut inference_ms_total = 0.0;
    let mut repair_rounds_total = 0usize;
    let mut proposals_accepted_total = 0usize;
    let mut pin_swaps_total = 0usize;
    let mut replay_identical = true;
    let mut boards_detail = Vec::with_capacity(per_board.len());

    for (_, out, jogs, corr, margin, sms, ims, rr, pa, ps, rok) in per_board {
        if out.clean_pass {
            clean_pass_count += 1;
        }
        total_drc_new += out.drc_new;
        total_open_conns += out.open_connections;
        total_vias += out.vias;
        total_length_mm += out.length_mm;
        total_bends += out.bends;
        total_micro_jogs += jogs;
        corr_sum += corr;
        margin_sum += margin;
        craft_sum += out.craftsmanship;
        solver_ms_total += sms;
        inference_ms_total += ims;
        repair_rounds_total += rr;
        proposals_accepted_total += pa;
        pin_swaps_total += ps;
        replay_identical &= rok;
        boards_detail.push(out);
    }

    let denom = cases.len().max(1) as f64;
    let mean_corridor_adherence = corr_sum / denom;
    let mean_clearance_margin = margin_sum / denom;
    let mean_craftsmanship = craft_sum / denom;
    let lex_score = [
        clean_pass_count as f64,
        -(total_drc_new as f64),
        -(total_open_conns as f64),
        (mean_craftsmanship * 1000.0).round() / 1000.0,
        -(total_vias as f64),
        -(total_length_mm * 10.0).round() / 10.0,
    ];

    Ok(ArmSummary {
        arm: arm_name.into(),
        boards: cases.len(),
        clean_pass_count,
        clean_pass_pct: 100.0 * clean_pass_count as f64 / denom,
        total_drc_new,
        total_open_conns,
        total_vias,
        total_length_mm,
        total_bends,
        total_micro_jogs,
        mean_corridor_adherence,
        mean_clearance_margin,
        mean_craftsmanship,
        solver_ms_total,
        inference_ms_total,
        repair_rounds_total,
        proposals_accepted_total,
        pin_swaps_total,
        ai_requests_total: 0,
        ai_tokens_total: 0,
        lex_score,
        replay_identical,
        boards_detail,
    })
}

fn select_guided_subset(cases: &[BoardCase], limit: usize) -> Vec<&BoardCase> {
    let mut picked: Vec<&BoardCase> = Vec::new();
    // Always prioritize real example boards first.
    for c in cases {
        if c.difficulty == "real" && picked.len() < limit {
            picked.push(c);
        }
    }
    // Then pick stratified representatives across 8L, 6L, 4L, 2L.
    for target_layers in [8usize, 6, 4, 2] {
        for c in cases {
            if picked.len() >= limit {
                break;
            }
            if c.difficulty != "real"
                && c.project.stackup.layers().len() == target_layers
                && !picked.iter().any(|p| p.board_id == c.board_id)
            {
                picked.push(c);
                break;
            }
        }
    }
    for c in cases {
        if picked.len() >= limit {
            break;
        }
        if !picked.iter().any(|p| p.board_id == c.board_id) {
            picked.push(c);
        }
    }
    picked
}

fn eval_guided_ai_arm(
    arm_name: &str,
    cases: &[&BoardCase],
    mode: &GuidedMode,
) -> Result<ArmSummary> {
    #[derive(serde::Deserialize)]
    struct GuidedRes {
        clean_pass: bool,
        drc_new: usize,
        open_connections: usize,
        total_vias: usize,
        total_length_mm: f64,
        bend_count: usize,
        micro_jog_count: usize,
        corridor_adherence: f64,
        clearance_margin_score: f64,
        craftsmanship_score: f64,
        elapsed_ms: f64,
        requests: u32,
        estimated_prompt_tokens: u64,
        provider_input_tokens: u64,
        provider_output_tokens: u64,
    }

    let tmp = tempfile::tempdir()?;
    let mut clean_pass_count = 0usize;
    let mut total_drc_new = 0usize;
    let mut total_open_conns = 0usize;
    let mut total_vias = 0usize;
    let mut total_length_mm = 0.0;
    let mut total_bends = 0usize;
    let mut total_micro_jogs = 0usize;
    let mut corr_sum = 0.0;
    let mut margin_sum = 0.0;
    let mut craft_sum = 0.0;
    let mut solver_ms_total = 0.0;
    let mut ai_requests_total = 0u32;
    let mut ai_tokens_total = 0u64;
    let mut boards_detail = Vec::with_capacity(cases.len());

    let repo_root = root()?;
    for case in cases {
        let board_file = tmp.path().join(format!("{}.sparksmith", case.board_id));
        let editor_file = sparksmith_core::format::EditorFile {
            version: sparksmith_core::format::FILE_VERSION,
            project: case.project.clone(),
            drafts: Default::default(),
        };
        sparksmith_io::write_project(&board_file, &editor_file)?;
        let out_dir = tmp.path().join(format!("run_{}", case.board_id));

        let mut cmd = Command::new("cargo");
        cmd.current_dir(&repo_root).args([
            "run",
            "--quiet",
            "-p",
            "sparksmith-agent-bench",
            "--",
            "route-guided",
        ]);
        match mode {
            GuidedMode::Live {
                base_url,
                model,
                key_var,
            } => {
                cmd.arg("live")
                    .arg(&board_file)
                    .arg(&out_dir)
                    .arg(base_url)
                    .arg(model)
                    .arg(key_var);
            }
            GuidedMode::Replay { trace_dir } => {
                let trace_file = trace_dir.join(format!("{}.jsonl", case.board_id));
                cmd.arg("replay")
                    .arg(&board_file)
                    .arg(&out_dir)
                    .arg(&trace_file);
            }
        }
        let output = cmd.output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("guided-ai failed on {}: {stderr}", case.board_id).into());
        }
        let stdout = String::from_utf8(output.stdout)?;
        let line = stdout
            .lines()
            .rev()
            .find(|l| l.trim().starts_with('{'))
            .ok_or("guided-ai produced no JSON summary line")?;
        let res: GuidedRes = serde_json::from_str(line)?;
        if res.clean_pass {
            clean_pass_count += 1;
        }
        total_drc_new += res.drc_new;
        total_open_conns += res.open_connections;
        total_vias += res.total_vias;
        total_length_mm += res.total_length_mm;
        total_bends += res.bend_count;
        total_micro_jogs += res.micro_jog_count;
        corr_sum += res.corridor_adherence;
        margin_sum += res.clearance_margin_score;
        craft_sum += res.craftsmanship_score;
        solver_ms_total += res.elapsed_ms;
        ai_requests_total = ai_requests_total.saturating_add(res.requests);
        let tok = if res.provider_input_tokens + res.provider_output_tokens > 0 {
            res.provider_input_tokens + res.provider_output_tokens
        } else {
            res.estimated_prompt_tokens
        };
        ai_tokens_total = ai_tokens_total.saturating_add(tok);
        boards_detail.push(BoardOutcome {
            board_id: case.board_id.clone(),
            stackup_layers: case.project.stackup.layers().len(),
            difficulty: case.difficulty.clone(),
            clean_pass: res.clean_pass,
            drc_new: res.drc_new,
            open_connections: res.open_connections,
            vias: res.total_vias,
            length_mm: res.total_length_mm,
            bends: res.bend_count,
            craftsmanship: res.craftsmanship_score,
            repair_rounds: None,
            placement_option: None,
        });
    }

    let denom = cases.len().max(1) as f64;
    let mean_corridor_adherence = corr_sum / denom;
    let mean_clearance_margin = margin_sum / denom;
    let mean_craftsmanship = craft_sum / denom;
    let lex_score = [
        clean_pass_count as f64,
        -(total_drc_new as f64),
        -(total_open_conns as f64),
        (mean_craftsmanship * 1000.0).round() / 1000.0,
        -(total_vias as f64),
        -(total_length_mm * 10.0).round() / 10.0,
    ];

    Ok(ArmSummary {
        arm: arm_name.into(),
        boards: cases.len(),
        clean_pass_count,
        clean_pass_pct: 100.0 * clean_pass_count as f64 / denom,
        total_drc_new,
        total_open_conns,
        total_vias,
        total_length_mm,
        total_bends,
        total_micro_jogs,
        mean_corridor_adherence,
        mean_clearance_margin,
        mean_craftsmanship,
        solver_ms_total,
        inference_ms_total: 0.0,
        repair_rounds_total: 0,
        proposals_accepted_total: 0,
        pin_swaps_total: 0,
        ai_requests_total,
        ai_tokens_total,
        lex_score,
        replay_identical: matches!(mode, GuidedMode::Replay { .. }),
        boards_detail,
    })
}

fn measure_inference_ms(
    project: &Project,
    profile: &RoutingProfile,
    strategy: &RoutingStrategy,
) -> f64 {
    let space = RouteSpace::of(project);
    let guidance = if !project.floorplan.is_empty() {
        FloorplanGuidance::from_project(project, &space, profile)
    } else {
        FloorplanGuidance::default()
    };
    let t0 = Instant::now();
    if let Some(ref l3b) = strategy.l3b {
        let graph = build_l3b_portal_graph(project, &space, &guidance, &[]);
        let _ = l3b.predict(&graph);
    }
    if let Some(ref l4) = strategy.l4
        && !project.floorplan.is_empty()
    {
        let graph = build_l4_floorplan_graph(project);
        let _ = l4.predict(&graph);
    }
    if let Some(ref l6) = strategy.l6 {
        let state = build_l6_state(0, 12, 0, 0, 10, 0, space.layers.len(), 10, 0, 4);
        let _ = l6.predict(&state);
    }
    if let Some(ref l3a) = strategy.l3a {
        let feats = extract_l3a_features(&[], &space, project.board_size.to_mm_f64());
        for f in &feats {
            let _ = l3a.order_key(f);
        }
    }
    t0.elapsed().as_secs_f64() * 1000.0
}

fn collect_cases(
    synth_count: usize,
    seed: u64,
    include_examples: bool,
    real_boards: &[PathBuf],
) -> Result<Vec<BoardCase>> {
    let mut cases = Vec::new();
    for idx in 0..synth_count {
        let stackup = StackupKind::ALL[idx % StackupKind::ALL.len()];
        let difficulty =
            DifficultyGrade::ALL[(idx / StackupKind::ALL.len()) % DifficultyGrade::ALL.len()];
        let cfg = SynthBoardConfig {
            seed: seed.wrapping_add(idx as u64),
            stackup,
            difficulty,
        };
        let project = generate_synth_board(cfg)?;
        cases.push(BoardCase {
            board_id: cfg.board_id(),
            difficulty: difficulty.label().into(),
            project,
        });
    }

    let mut real_paths: Vec<PathBuf> = Vec::new();
    if include_examples {
        let esp32 = root()?.join("examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
        if esp32.is_file() {
            real_paths.push(esp32);
        }
    }
    real_paths.extend(real_boards.iter().cloned());

    for path in real_paths {
        if let Some(case) = load_real_board(&path) {
            cases.push(case);
        }
    }
    Ok(cases)
}

fn load_real_board(path: &Path) -> Option<BoardCase> {
    let file = sparksmith_io::read_project(path).ok()?;
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("real_board");
    Some(BoardCase {
        board_id: format!("real_{stem}"),
        difficulty: "real".into(),
        project: file.project,
    })
}

fn load_routing_profile() -> Result<RoutingProfile> {
    let path = root()?.join("library/routing/default.json");
    if path.is_file() {
        let raw = std::fs::read_to_string(&path)?;
        Ok(serde_json::from_str(&raw)?)
    } else {
        Ok(RoutingProfile::default())
    }
}
