//! `cargo xtask route-grade`: deterministic two-tier PCB routing craftsmanship
//! grader and 6-panel forensic copper PNG renderer.
//!
//! Usage:
//! ```text
//! cargo xtask route-grade <board.sparksmith|board.kicad_pcb>
//!     [--out-dir <dir>]
//!     [--json <path>]
//!     [--reroute]
//!     [--save-import <path.sparksmith>]
//!     [--save-rerouted <path.sparksmith>]
//!     [--profile <id>]
//!     [--strict-exit]
//!     [--allow-empty]
//!     [--som]
//!     [--highlight-net <NET_NAME>]
//!     [--prior-model <none|auto|DIR>] [--prior-config <prior-tuning.json>]
//!     [--prior-strength <f64>] [--prior-waves <1|2>]
//!
//! The `--prior-*` flags run `--reroute` with the learned routing prior
//! (`sparksmith-route-infer`, GPU only): `none` (default) routes classically,
//! `auto` uses `$SPARKROUTE_PRIOR_DIR` or `~/.config/sparksmith/models/routing-prior`,
//! anything else is a model folder. The folder's tuning is overlaid by
//! `--prior-config`, then by single flags; every value is recorded in the JSON.
//! ```
//!
//! Tier 1 computes zero-overfitting geometric and electrical craftsmanship
//! metrics against strict DRC (`issues::report_on` with `IssueArea::Board`) and
//! `CopperGraph`. Tier 2 renders a crisp 6-panel forensic copper PNG matching
//! `sparkroute-learn/grading/rubric.md` v2 so visual flaws (via spam, plane
//! cuts, micro-jogs, split diff pairs, detours, DRC hotspots) jump out
//! immediately.
use crate::{Result, root};
use serde::Serialize;
use sparksmith_core::diagnostics::{FindingCode, ObjectRef, Severity};
use sparksmith_core::format::{EditorFile, FILE_VERSION};
use sparksmith_core::geometry::{Bounds, Point, Shape, polygon_contains, segment_distance};
use sparksmith_core::ids::Id;
use sparksmith_core::issues::{self, IssueArea, IssueReport, IssueScope};
use sparksmith_core::layout::autoroute::PriorTuningConfig;
use sparksmith_core::layout::autoroute::board::{AutorouteHooks, plan_autoroute_with_hooks};
use sparksmith_core::layout::autoroute::global::AutorouteBrief;
use sparksmith_core::layout::autoroute::profile::RoutingProfile;
use sparksmith_core::layout::autoroute::synth::apply_plan_to_clone;
use sparksmith_core::layout::connectivity::CopperGraph;
use sparksmith_core::layout::fill::{FILL_CHORD_MM, FillCache, compute_stale};
use sparksmith_core::layout::return_path::{
    RefChangeClassMetrics, RefGapClassMetrics, ReferencePlaneIndex, ReturnPathStatus,
    ViaStitchVerdict, analyze_via_transitions, audit_return_paths,
};
use sparksmith_core::layout::signal_class::classify_all_nets;
use sparksmith_core::layout::{
    BoardDrawing, CheckSettings, PlacedGraphic, PlacedItem, PlacedPad, WorldPad, placed_graphics,
    placed_pads,
};
use sparksmith_core::library::Drafts;
use sparksmith_core::model::fill::FillRegion;
use sparksmith_core::model::{CopperLayer, Project, Track, Via};
use sparksmith_core::rules::signal::SignalClass;
use sparksmith_route_infer::{HotSwapPriorBackend, resolve_model_dir};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Instant;
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, PixmapPaint, Rect, Stroke,
    Transform,
};

// ---------------------------------------------------------------------------
// Public CLI entry point
// ---------------------------------------------------------------------------

struct CliOptions {
    input: PathBuf,
    out_dir: Option<PathBuf>,
    json_path: Option<PathBuf>,
    reroute: bool,
    save_import: Option<PathBuf>,
    save_rerouted: Option<PathBuf>,
    profile: Option<String>,
    strict_exit: bool,
    allow_empty: bool,
    som: bool,
    highlight_nets: Vec<String>,
    prior: PriorCli,
}

/// Structural grading options for [`evaluate_board_with_options`].
#[derive(Clone, Copy, Debug, Default)]
pub struct GradeOptions {
    /// Bypass degenerate/empty-board hard-fail guards (unit fixtures only).
    pub allow_empty: bool,
}

/// `--prior-*` flags.
#[derive(Clone, Debug, Default)]
struct PriorCli {
    model: Option<String>,
    config: Option<PathBuf>,
    strength: Option<f64>,
    waves: Option<u8>,
}

fn parse_args(args: &[String]) -> Result<CliOptions> {
    let mut input: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut json_path: Option<PathBuf> = None;
    let mut reroute = false;
    let mut save_import: Option<PathBuf> = None;
    let mut save_rerouted: Option<PathBuf> = None;
    let mut profile: Option<String> = None;
    let mut strict_exit = false;
    let mut allow_empty = false;
    let mut som = false;
    let mut highlight_nets: Vec<String> = Vec::new();
    let mut prior = PriorCli::default();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out-dir" => {
                i += 1;
                out_dir = Some(PathBuf::from(
                    args.get(i).ok_or("--out-dir requires a directory path")?,
                ));
            }
            "--json" => {
                i += 1;
                json_path = Some(PathBuf::from(
                    args.get(i).ok_or("--json requires a file path")?,
                ));
            }
            "--reroute" => {
                reroute = true;
            }
            "--save-import" => {
                i += 1;
                save_import = Some(PathBuf::from(
                    args.get(i)
                        .ok_or("--save-import requires a .sparksmith path")?,
                ));
            }
            "--save-rerouted" => {
                i += 1;
                save_rerouted = Some(PathBuf::from(
                    args.get(i)
                        .ok_or("--save-rerouted requires a .sparksmith path")?,
                ));
            }
            "--profile" => {
                i += 1;
                profile = Some(
                    args.get(i)
                        .ok_or("--profile requires a profile id")?
                        .clone(),
                );
            }
            "--prior-model" => {
                i += 1;
                prior.model = Some(
                    args.get(i)
                        .ok_or("--prior-model requires none, auto or a model folder")?
                        .clone(),
                );
            }
            "--prior-config" => {
                i += 1;
                prior.config = Some(PathBuf::from(
                    args.get(i)
                        .ok_or("--prior-config requires a JSON file path")?,
                ));
            }
            "--prior-strength" => {
                i += 1;
                let v: f64 = args
                    .get(i)
                    .ok_or("--prior-strength requires a number")?
                    .parse()
                    .map_err(|e| format!("--prior-strength: {e}"))?;
                prior.strength = Some(v);
            }
            "--prior-waves" => {
                i += 1;
                let v: u8 = args
                    .get(i)
                    .ok_or("--prior-waves requires 1, 2, or 3")?
                    .parse()
                    .map_err(|e| format!("--prior-waves: {e}"))?;
                if !(1..=3).contains(&v) {
                    return Err("--prior-waves must be 1, 2, or 3".into());
                }
                prior.waves = Some(v);
            }
            "--strict-exit" => {
                strict_exit = true;
            }
            "--allow-empty" => {
                allow_empty = true;
            }
            "--som" => {
                som = true;
            }
            "--highlight-net" => {
                i += 1;
                let name = args
                    .get(i)
                    .ok_or("--highlight-net requires a net name")?
                    .clone();
                highlight_nets.push(name);
            }
            other if other.starts_with('-') => {
                return Err(format!(
                    "unknown route-grade flag '{other}'; usage: cargo xtask route-grade \
                     <board.sparksmith|board.kicad_pcb> [--out-dir DIR] [--json PATH] \
                     [--reroute] [--save-import PATH] [--save-rerouted PATH] \
                     [--profile ID] [--strict-exit] [--allow-empty] [--som] [--highlight-net NET] \
                     [--prior-model none|auto|DIR] [--prior-config PATH] \
                     [--prior-strength F] [--prior-waves 1|2]"
                )
                .into());
            }
            pos => {
                if input.is_some() {
                    return Err(format!("unexpected extra argument '{pos}'").into());
                }
                input = Some(PathBuf::from(pos));
            }
        }
        i += 1;
    }

    let input = input.ok_or(
        "usage: cargo xtask route-grade <board.sparksmith|board.kicad_pcb> \
         [--out-dir DIR] [--json PATH] [--reroute] [--save-import PATH] \
         [--save-rerouted PATH] [--profile ID] [--strict-exit] [--prior-model none|auto|DIR] \
         [--prior-config PATH] [--prior-strength F] [--prior-waves 1|2]",
    )?;

    Ok(CliOptions {
        input,
        out_dir,
        json_path,
        reroute,
        save_import,
        save_rerouted,
        profile,
        strict_exit,
        allow_empty,
        som,
        highlight_nets,
        prior,
    })
}

pub fn run(args: &[String]) -> Result<()> {
    let opts = parse_args(args)?;
    let grade_opts = GradeOptions {
        allow_empty: opts.allow_empty,
    };
    let board_name = opts
        .input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("board")
        .to_owned();

    let (mut original_project, import_note) = load_board(&opts.input, opts.profile.as_deref())?;
    recompute_stale_fills(&mut original_project);

    if let Some(ref save_path) = opts.save_import {
        save_project_file(save_path, &original_project)?;
    }

    let original_eval = evaluate_board_with_options(&original_project, &board_name, grade_opts);

    if let Some(ref dir) = opts.out_dir {
        std::fs::create_dir_all(dir)?;
        let png_name = if opts.reroute {
            "original-forensic-6panel.png"
        } else {
            "forensic-6panel.png"
        };
        let png_path = dir.join(png_name);
        render_forensic_6panel(&original_project, &original_eval, &png_path)?;
    }

    if !opts.reroute {
        if opts.som || !opts.highlight_nets.is_empty() {
            let som_dir = opts.out_dir.clone().unwrap_or_else(|| PathBuf::from("."));
            std::fs::create_dir_all(&som_dir)?;
            if opts.som {
                render_som_forensic_and_legend(&original_project, &original_eval, &som_dir)?;
            }
            if !opts.highlight_nets.is_empty() {
                render_spotlight_nets(&original_project, &opts.highlight_nets, &som_dir)?;
            }
        }
        print_report(&original_eval.report, import_note.as_deref());
        if let Some(ref json_path) = opts.json_path {
            write_json(json_path, &original_eval.report)?;
        }
        if opts.strict_exit && !original_eval.report.pass {
            return Err(format!(
                "route-grade hard gate failed: {}",
                original_eval.report.fail_reasons.join("; ")
            )
            .into());
        }
        return Ok(());
    }

    // --reroute mode: strip copper on a copy, run SparkRoute headless, refill
    // stale pours, and grade side-by-side.
    let t0 = Instant::now();
    let (rerouted_project, route_summary) = strip_and_reroute(&original_project, &opts.prior)?;
    let reroute_ms = t0.elapsed().as_secs_f64() * 1000.0;

    if let Some(ref save_path) = opts.save_rerouted {
        save_project_file(save_path, &rerouted_project)?;
    }

    let rerouted_name = format!("{board_name} [rerouted]");
    let rerouted_eval = evaluate_board_with_options(&rerouted_project, &rerouted_name, grade_opts);

    if let Some(ref dir) = opts.out_dir {
        let png_path = dir.join("rerouted-forensic-6panel.png");
        render_forensic_6panel(&rerouted_project, &rerouted_eval, &png_path)?;
    }
    if opts.som || !opts.highlight_nets.is_empty() {
        let som_dir = opts.out_dir.clone().unwrap_or_else(|| PathBuf::from("."));
        std::fs::create_dir_all(&som_dir)?;
        if opts.som {
            render_som_forensic_and_legend(&rerouted_project, &rerouted_eval, &som_dir)?;
        }
        if !opts.highlight_nets.is_empty() {
            render_spotlight_nets(&rerouted_project, &opts.highlight_nets, &som_dir)?;
        }
    }

    let comparison = ComparisonReport {
        board: board_name,
        import_note: import_note.clone(),
        reroute_ms: round2(reroute_ms),
        autoroute_summary: route_summary,
        original: original_eval.report.clone(),
        rerouted: rerouted_eval.report.clone(),
    };

    print_comparison(&comparison);
    if let Some(ref json_path) = opts.json_path {
        write_json(json_path, &comparison)?;
    }

    if opts.strict_exit && !comparison.rerouted.pass {
        return Err(format!(
            "route-grade rerouted hard gate failed: {}",
            comparison.rerouted.fail_reasons.join("; ")
        )
        .into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Project loading, KiCad import & headless rerouting
// ---------------------------------------------------------------------------

fn load_board(path: &Path, profile_override: Option<&str>) -> Result<(Project, Option<String>)> {
    let is_kicad = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("kicad_pcb"));
    if !is_kicad {
        let file = sparksmith_io::read_project(path)?;
        return Ok((file.project, None));
    }

    let bytes = std::fs::read(path)?;
    let mut probe_report = sparksmith_kicad::Report::default();
    let probe = sparksmith_kicad::board::read(&bytes, &mut probe_report)?;
    let copper_count = probe.copper.len();

    let profile_id = profile_override.unwrap_or(if copper_count <= 2 {
        "jlcpcb-2-layer"
    } else {
        "jlcpcb-4-layer"
    });
    let defaults = sparksmith_io::new_project::shipped()?;
    let profile = sparksmith_io::rule_profiles::for_new_board_from_env(Some(profile_id))?;

    let kicad_pro = path.with_extension("kicad_pro");
    let pro_bytes = kicad_pro
        .is_file()
        .then(|| std::fs::read(&kicad_pro))
        .transpose()?;
    let schematic = sparksmith_io::kicad_files::schematic_files(path)?;

    let imported = sparksmith_kicad::import(
        &bytes,
        &sparksmith_kicad::Setup {
            board: &defaults.board,
            presets: &defaults.presets,
            profile: Some(&profile),
            evaluators: kicad_evaluators(),
            project_file: pro_bytes.as_deref(),
            schematic: schematic.as_ref().map(|(root_s, files)| {
                sparksmith_kicad::schematic::SchematicFiles {
                    root: root_s,
                    files,
                }
            }),
        },
    )?;

    let c = &imported.report.counts;
    let note = format!(
        "kicad import ({profile_id}): {} layers, {} footprints, {} tracks, {} vias, {} fills",
        c.copper_layers, c.footprints, c.tracks, c.vias, c.fills
    );
    Ok((imported.engine.project().clone(), Some(note)))
}

#[cfg(feature = "sketch")]
fn kicad_evaluators() -> sparksmith_core::Evaluators<'static> {
    sparksmith_core::Evaluators {
        footprint: Some(&sparksmith_solidcraft::footprint::SketchEvaluator),
        board: Some(&sparksmith_solidcraft::board::SketchBoardEvaluator),
    }
}

#[cfg(not(feature = "sketch"))]
fn kicad_evaluators() -> sparksmith_core::Evaluators<'static> {
    sparksmith_core::Evaluators::default()
}

fn save_project_file(path: &Path, project: &Project) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let file = EditorFile {
        version: FILE_VERSION,
        project: project.clone(),
        drafts: Drafts::default(),
    };
    sparksmith_io::write_project(path, &file)?;
    Ok(())
}

fn recompute_stale_fills(project: &mut Project) {
    if project.fills.is_empty() {
        return;
    }
    let mut cache = FillCache::default();
    if let Ok(computed) = compute_stale(project, &mut cache) {
        for (fill_id, copper) in computed {
            if let Some(fill) = project.fills.iter_mut().find(|f| f.id == fill_id) {
                fill.computed = Some(copper);
            }
        }
    }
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

#[derive(Clone, Debug, Serialize)]
pub struct AutorouteSummary {
    pub nets_routed: usize,
    pub nets_total: usize,
    pub tracks_added: usize,
    pub vias_added: usize,
    pub open_connections: usize,
    pub status: String,
    /// `--prior-model` as given (`none` when absent).
    pub prior_model: String,
    /// Backend, device, precision and model of the learned prior, when it ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prior_backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prior_infer_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prior_nets: Option<usize>,
    /// The effective (sanitized) tuning, when a prior was requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prior_tuning: Option<PriorTuningConfig>,
    /// Why a requested prior did not run (no model, no GPU adapter, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prior_error: Option<String>,
}

/// The backend and tuning `--prior-*` asks for: `None` routes classically.
fn prior_setup(cli: &PriorCli) -> Result<Option<(HotSwapPriorBackend, PriorTuningConfig)>> {
    let spec = cli.model.as_deref().unwrap_or("none");
    let Some(dir) = resolve_model_dir(spec) else {
        if spec.trim().eq_ignore_ascii_case("auto") {
            eprintln!("  [prior] auto: no model folder found; routing classically");
        }
        return Ok(None);
    };
    let backend = HotSwapPriorBackend::headless(&dir);
    let mut tuning = sparksmith_route_infer::tuning::folder_tuning_checked(&dir)?;
    if let Some(cfg) = &cli.config {
        tuning = sparksmith_route_infer::tuning::overlay_file(&tuning, cfg)?;
    }
    if let Some(s) = cli.strength {
        tuning.strength = s;
    }
    if let Some(w) = cli.waves {
        tuning.waves = w;
    }
    Ok(Some((backend, tuning.sanitized())))
}

fn strip_and_reroute(
    original: &Project,
    prior_cli: &PriorCli,
) -> Result<(Project, AutorouteSummary)> {
    let mut stripped = original.clone();
    let keep_stitch: std::collections::BTreeSet<_> = original
        .vias
        .iter()
        .filter(|v| {
            sparksmith_core::layout::autoroute::unroute::is_plane_stitching_via(original, v)
        })
        .map(|v| v.id)
        .collect();
    stripped.tracks.clear();
    stripped.vias.retain(|v| keep_stitch.contains(&v.id));
    for fill in &mut stripped.fills {
        fill.computed = None;
    }

    let profile = load_routing_profile()?;
    let prior = prior_setup(prior_cli)?;
    let brief = AutorouteBrief {
        prior_model: prior_cli.model.clone(),
        prior_tuning: prior.as_ref().map(|(_, t)| t.clone()),
        ..AutorouteBrief::default()
    };
    // Print elapsed time at every stage transition so slow stages on dense
    // boards are visible in the benchmark log.
    let started = std::time::Instant::now();
    let last_stage = std::cell::RefCell::new(String::new());
    let on_progress = |p: sparksmith_core::layout::autoroute::board::AutorouteProgress| {
        let stage = format!("{:?}#{}", p.stage, p.pass);
        let mut last = last_stage.borrow_mut();
        if *last != stage {
            eprintln!(
                "  [stage {:>8} ms] {stage} (open={})",
                started.elapsed().as_millis(),
                p.open_connections
            );
            *last = stage;
        }
    };
    let hooks = AutorouteHooks {
        cancel: None,
        progress: Some(&on_progress),
        prior: prior
            .as_ref()
            .map(|(b, _)| b as &dyn sparksmith_core::layout::autoroute::PortalPriorBackend),
    };
    let plan = plan_autoroute_with_hooks(&stripped, &brief, &profile, &hooks)?;
    for row in plan.report.nets.iter().filter(|r| r.open_connections > 0) {
        eprintln!(
            "  [open] {} ({} open): {}",
            row.name,
            row.open_connections,
            row.blocked.as_deref().unwrap_or("-")
        );
    }
    let mut routed = apply_plan_to_clone(&stripped, &plan);
    recompute_stale_fills(&mut routed);

    let summary = AutorouteSummary {
        nets_routed: plan.report.nets_routed,
        nets_total: plan.report.nets_total,
        tracks_added: plan.edits.add.len(),
        vias_added: plan.edits.vias.len(),
        open_connections: plan.report.open_connections,
        prior_model: prior_cli.model.clone().unwrap_or_else(|| "none".into()),
        prior_backend: plan.report.prior_backend.clone(),
        prior_infer_ms: plan.report.prior_infer_ms,
        prior_nets: plan.report.prior_nets,
        prior_tuning: prior.as_ref().map(|(_, t)| t.clone()),
        prior_error: prior.as_ref().and_then(|(b, _)| {
            plan.report.prior_backend.is_none().then(|| {
                b.error()
                    .unwrap_or_else(|| "the prior predicted no nets".into())
            })
        }),
        status: if plan.report.clean_pass {
            "clean_pass".into()
        } else {
            format!(
                "open={} drc_new={}",
                plan.report.open_connections,
                plan.report.findings_new.len()
            )
        },
    };
    Ok((routed, summary))
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(value)?;
    std::fs::write(path, text)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Tier 1: Deterministic Craftsmanship Metrics
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
pub struct NetOffender {
    pub net_id: u64,
    pub net_name: String,
    pub detour_ratio: f64,
    pub routed_mm: f64,
    pub manhattan_mst_mm: f64,
    pub vias: usize,
    pub segments: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct RouteGradeReport {
    pub board: String,
    pub verdict: String,
    pub pass: bool,
    pub fail_reasons: Vec<String>,
    pub copper_layers: usize,
    pub board_width_mm: f64,
    pub board_height_mm: f64,
    pub board_outline_area_mm2: f64,
    pub components: usize,
    pub unplaced_instances: usize,
    pub nets_total: usize,
    pub pads_total: usize,

    // Strict DRC & Connectivity
    pub drc_errors: usize,
    pub drc_error_rows: usize,
    pub drc_warnings: usize,
    pub drc_errors_by_code: BTreeMap<String, usize>,
    pub open_nets: usize,
    pub open_connections: usize,
    pub total_multi_pad_nets: usize,
    pub routed_net_pct: f64,

    // Vias & Layer Discipline
    pub vias_total: usize,
    pub vias_per_net: f64,
    pub unnecessary_via_pairs: usize,

    // Path Directness & Geometry Craftsmanship
    pub detour_ratio_p50: f64,
    pub detour_ratio_p95: f64,
    pub detour_ratio_max: f64,
    pub segments_total: usize,
    pub segments_per_connection: f64,
    pub micro_jog_count: usize,
    pub micro_jog_pct: f64,
    pub bends_total: usize,
    pub bends_per_net: f64,
    pub non_45_segments: usize,
    pub acute_angles: usize,
    pub dangling_stubs: usize,

    // High-Speed / Diff-Pair Discipline
    pub diff_pair_count: usize,
    pub diff_pair_uncoupled_violations: usize,
    pub diff_pair_skew_violations: usize,
    pub diff_pair_gap_violations: usize,

    // Power & Plane Integrity (plane_signal_cut_* is informational telemetry only)
    pub plane_net_pads: usize,
    pub power_plane_short_stitch_pct: f64,
    pub plane_signal_cut_segments: usize,
    pub plane_signal_cut_mm: f64,

    // Signal-Class-Weighted Return-Path Integrity
    pub class_source: String,
    pub net_counts_by_class: BTreeMap<SignalClass, usize>,
    pub ref_gap_crossings_by_class: BTreeMap<SignalClass, RefGapClassMetrics>,
    pub ref_split_crossings_by_class: BTreeMap<SignalClass, usize>,
    pub unstitched_ref_changes_by_class: BTreeMap<SignalClass, RefChangeClassMetrics>,
    pub weighted_return_path_penalty: f64,

    // Worst offenders (used by Tier 2 zoom panels & diagnostics)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worst_detour_net: Option<NetOffender>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worst_via_net: Option<NetOffender>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ComparisonReport {
    pub board: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub import_note: Option<String>,
    pub reroute_ms: f64,
    pub autoroute_summary: AutorouteSummary,
    pub original: RouteGradeReport,
    pub rerouted: RouteGradeReport,
}

/// Internal evaluation bundle keeping spatial hotspots for the Tier 2 renderer.
pub struct EvaluatedBoard {
    pub report: RouteGradeReport,
    pub drc_hotspots: Vec<Point>,
    pub worst_offender_net_id: Option<Id>,
    pub diff_pair_net_ids: BTreeSet<Id>,
}

/// Public deterministic evaluator callable from unit tests.
#[cfg(test)]
pub fn grade_project(project: &Project, board_name: &str) -> RouteGradeReport {
    evaluate_board(project, board_name).report
}

/// Public deterministic evaluator with explicit [`GradeOptions`] for unit tests.
#[cfg(test)]
pub fn grade_project_with_options(
    project: &Project,
    board_name: &str,
    options: GradeOptions,
) -> RouteGradeReport {
    evaluate_board_with_options(project, board_name, options).report
}

type SnappedPt = (i64, i64);
type LayerAdj = BTreeMap<(CopperLayer, SnappedPt), Vec<(SnappedPt, f64)>>;
type TrackAdj = BTreeMap<SnappedPt, Vec<(SnappedPt, f64, f64)>>;

#[cfg(test)]
pub fn evaluate_board(project: &Project, board_name: &str) -> EvaluatedBoard {
    evaluate_board_with_options(project, board_name, GradeOptions::default())
}

pub fn evaluate_board_with_options(
    project: &Project,
    board_name: &str,
    options: GradeOptions,
) -> EvaluatedBoard {
    let graph = CopperGraph::of(project);
    let pads = graph.pads();
    let layers = project.stackup.layers();
    let outline_ring = project.board().outer.flatten(0.25);
    let board_outline_area_mm2 = if outline_ring.len() >= 3 {
        polygon_area(&outline_ring)
    } else {
        0.0
    };
    let board_bounds = board_outer_bounds(project);
    let board_width_mm = (board_bounds.max[0] - board_bounds.min[0]).max(0.0);
    let board_height_mm = (board_bounds.max[1] - board_bounds.min[1]).max(0.0);
    let board_area_mm2 = (board_width_mm * board_height_mm).max(1.0);

    // 1. Strict DRC via issues::report_on (Board area) — never downgrades errors.
    let issue_report = issues::report_on(
        project,
        &Drafts::default(),
        &IssueScope::Area {
            area: IssueArea::Board,
        },
        &graph,
        &CheckSettings::default(),
    )
    .unwrap_or_default();

    let (
        drc_errors,
        drc_error_rows,
        drc_warnings,
        drc_errors_by_code,
        diff_pair_uncoupled_violations,
        diff_pair_skew_violations,
        diff_pair_gap_violations,
        drc_acute_count,
        drc_hotspots,
    ) = summarize_drc(project, pads, &issue_report);

    // 2. Connectivity & Open Nets
    let airwires = graph.airwires();
    let open_connections = airwires.len();
    let mut open_net_ids: BTreeSet<Id> = BTreeSet::new();
    for (a, _) in &airwires {
        open_net_ids.insert(a.net);
    }
    let open_nets = open_net_ids.len();

    let mut pads_by_net: BTreeMap<Id, Vec<&WorldPad>> = BTreeMap::new();
    for p in pads {
        pads_by_net.entry(p.net).or_default().push(p);
    }
    let multi_pad_nets: BTreeSet<Id> = pads_by_net
        .iter()
        .filter(|(_, ps)| ps.len() >= 2)
        .map(|(&id, _)| id)
        .collect();
    let total_multi_pad_nets = multi_pad_nets.len();
    let routed_nets = total_multi_pad_nets.saturating_sub(open_nets);
    let routed_net_pct = if total_multi_pad_nets == 0 {
        if options.allow_empty { 100.0 } else { 0.0 }
    } else {
        100.0 * (routed_nets as f64) / (total_multi_pad_nets as f64)
    };
    let total_connections: usize = pads_by_net
        .values()
        .map(|ps| ps.len().saturating_sub(1))
        .sum();

    // 3. Identify Plane Fills & Plane Nets
    let plane_fills = collect_plane_fills(project, board_area_mm2);
    let plane_nets: BTreeSet<Id> = plane_fills.iter().map(|pf| pf.net).collect();

    // 4. Signal tracks cutting through inner reference planes
    let (plane_signal_cut_segments, plane_signal_cut_mm) =
        compute_plane_signal_cuts(project, &plane_fills);

    // 5. Power/plane short-stitch percentage
    let (plane_net_pads, power_plane_short_stitch_pct) =
        compute_plane_short_stitch_pct(project, pads, &plane_fills, &layers);

    // 6. Track geometry craftsmanship: micro-jogs, bends, non-45°, acute angles
    let (micro_jog_count, bends_total, non_45_segments, geom_acute_angles) =
        compute_track_geometry_metrics(project, pads);
    let acute_angles = geom_acute_angles.max(drc_acute_count);

    let segments_total = project.tracks.len();
    let micro_jog_pct = if segments_total == 0 {
        0.0
    } else {
        100.0 * (micro_jog_count as f64) / (segments_total as f64)
    };
    let routed_multi_denom = routed_nets.max(1) as f64;
    let bends_per_net = bends_total as f64 / routed_multi_denom;
    let segments_per_connection = segments_total as f64 / total_connections.max(1) as f64;

    // 7. Vias & Unnecessary Via Pairs
    let vias_total = project.vias.len();
    let vias_per_net = vias_total as f64 / total_multi_pad_nets.max(1) as f64;
    let unnecessary_via_pairs = compute_unnecessary_via_pairs(project, pads, &plane_nets, &layers);

    // 8. Dangling stubs from CopperGraph
    let dangling_stubs = graph.stubs().len();

    // 9. Detour ratios across routed signal (non-plane) nets
    let (detour_ratio_p50, detour_ratio_p95, detour_ratio_max, worst_detour_net, worst_via_net) =
        compute_detour_metrics(project, &pads_by_net, &plane_nets);

    // 9b. Signal-class-weighted return-path audit (after final pour refill)
    let (signal_classes, class_source) = resolve_grade_signal_classes(project);
    let return_audit = audit_return_paths(project, &signal_classes);
    let ref_gap_crossings_by_class: BTreeMap<SignalClass, RefGapClassMetrics> = return_audit
        .ref_gap_crossings_by_class
        .into_iter()
        .map(|(k, mut m)| {
            m.total_uncovered_mm = round2(m.total_uncovered_mm);
            m.max_uncovered_mm = round2(m.max_uncovered_mm);
            (k, m)
        })
        .collect();
    let weighted_return_path_penalty = round2(return_audit.weighted_return_path_penalty);

    // 10. Hard-fail gate (including structural sanity guards against vacuous PASS)
    let components = project.placements.len();
    let unplaced_instances = project
        .instances
        .iter()
        .filter(|inst| project.placement_of(inst.id).is_none())
        .count();
    let nets_total = project.nets.len();
    let computed_fills = project
        .fills
        .iter()
        .filter(|f| f.computed.as_ref().is_some_and(|c| !c.regions.is_empty()))
        .count();

    let mut fail_reasons = Vec::new();
    if !options.allow_empty {
        if components == 0 {
            fail_reasons
                .push("degenerate/empty board: components=0 (no placed components)".to_owned());
        }
        if unplaced_instances > 0 {
            fail_reasons.push(format!(
                "degenerate/empty board: unplaced_instances={unplaced_instances} (of {} schematic instances)",
                project.instances.len()
            ));
        }
        if nets_total == 0 {
            fail_reasons.push("degenerate/empty board: nets=0".to_owned());
        } else if total_multi_pad_nets == 0 {
            fail_reasons.push("degenerate/empty board: multi_pad_nets=0".to_owned());
        }
        if !board_outline_area_mm2.is_finite() || board_outline_area_mm2 <= 0.0 {
            fail_reasons.push("degenerate/empty board: outline_area_mm2=0".to_owned());
        }
        if pads.is_empty() {
            fail_reasons.push("degenerate/empty board: pads_total=0".to_owned());
        }
        if segments_total == 0 && vias_total == 0 && computed_fills == 0 {
            fail_reasons.push(
                "degenerate/empty board: routed_copper=0 (0 segments, 0 vias, 0 computed fills)"
                    .to_owned(),
            );
        }
    }
    if drc_errors > 0 {
        fail_reasons.push(format!("drc_errors={drc_errors}"));
    }
    if open_nets > 0 {
        fail_reasons.push(format!(
            "open_nets={open_nets} ({open_connections} airwires)"
        ));
    }
    let pass = fail_reasons.is_empty();
    let verdict = if pass { "PASS" } else { "FAIL" }.to_owned();

    // Choose primary worst offender net for Panel 5: highest detour (>=1.35) or
    // worst via-count non-plane net.
    let worst_offender_net_id = match (&worst_detour_net, &worst_via_net) {
        (Some(d), Some(v)) => {
            if d.detour_ratio >= 1.5 || v.vias < 4 {
                Some(d.net_id)
            } else {
                Some(v.net_id)
            }
        }
        (Some(d), None) => Some(d.net_id),
        (None, Some(v)) => Some(v.net_id),
        (None, None) => None,
    };

    let mut diff_pair_net_ids = BTreeSet::new();
    for dp in &project.rules.diff_pairs {
        diff_pair_net_ids.insert(dp.positive);
        diff_pair_net_ids.insert(dp.negative);
    }

    let report = RouteGradeReport {
        board: board_name.to_owned(),
        verdict,
        pass,
        fail_reasons,
        copper_layers: layers.len(),
        board_width_mm: round2(board_width_mm),
        board_height_mm: round2(board_height_mm),
        board_outline_area_mm2: round2(board_outline_area_mm2),
        components,
        unplaced_instances,
        nets_total,
        pads_total: pads.len(),
        drc_errors,
        drc_error_rows,
        drc_warnings,
        drc_errors_by_code,
        open_nets,
        open_connections,
        total_multi_pad_nets,
        routed_net_pct: round2(routed_net_pct),
        vias_total,
        vias_per_net: round2(vias_per_net),
        unnecessary_via_pairs,
        detour_ratio_p50: round3(detour_ratio_p50),
        detour_ratio_p95: round3(detour_ratio_p95),
        detour_ratio_max: round3(detour_ratio_max),
        segments_total,
        segments_per_connection: round2(segments_per_connection),
        micro_jog_count,
        micro_jog_pct: round2(micro_jog_pct),
        bends_total,
        bends_per_net: round2(bends_per_net),
        non_45_segments,
        acute_angles,
        dangling_stubs,
        diff_pair_count: project.rules.diff_pairs.len(),
        diff_pair_uncoupled_violations,
        diff_pair_skew_violations,
        diff_pair_gap_violations,
        plane_net_pads,
        power_plane_short_stitch_pct: round2(power_plane_short_stitch_pct),
        plane_signal_cut_segments,
        plane_signal_cut_mm: round2(plane_signal_cut_mm),
        class_source: class_source.to_owned(),
        net_counts_by_class: return_audit.net_counts_by_class,
        ref_gap_crossings_by_class,
        ref_split_crossings_by_class: return_audit.ref_split_crossings_by_class,
        unstitched_ref_changes_by_class: return_audit.unstitched_ref_changes_by_class,
        weighted_return_path_penalty,
        worst_detour_net,
        worst_via_net,
    };

    EvaluatedBoard {
        report,
        drc_hotspots,
        worst_offender_net_id,
        diff_pair_net_ids,
    }
}

#[allow(clippy::type_complexity)]
fn summarize_drc(
    project: &Project,
    pads: &[WorldPad],
    issue_report: &IssueReport,
) -> (
    usize,
    usize,
    usize,
    BTreeMap<String, usize>,
    usize,
    usize,
    usize,
    usize,
    Vec<Point>,
) {
    let mut drc_errors = 0usize;
    let mut drc_error_rows = 0usize;
    let mut drc_warnings = 0usize;
    let mut by_code: BTreeMap<String, usize> = BTreeMap::new();
    let mut dp_uncoupled = 0usize;
    let mut dp_skew = 0usize;
    let mut dp_gap = 0usize;
    let mut drc_acute = 0usize;
    let mut hotspots = Vec::new();

    for row in &issue_report.rows {
        let count = row.findings();
        match row.severity {
            Severity::Error => {
                drc_error_rows += 1;
                drc_errors += count;
                *by_code.entry(row.group.code.clone()).or_default() += count;
                for f in std::iter::once(&row.finding).chain(&row.also) {
                    match f.code {
                        FindingCode::PairUncoupled => dp_uncoupled += 1,
                        FindingCode::PairSkew => dp_skew += 1,
                        FindingCode::PairGap => dp_gap += 1,
                        FindingCode::BoardAcuteCopper => drc_acute += 1,
                        _ => {}
                    }
                    if let Some(pt) = locate_objects(project, pads, &f.objects) {
                        hotspots.push(pt);
                    }
                }
            }
            Severity::Warning => {
                drc_warnings += count;
            }
            Severity::ToDo | Severity::Info => {}
        }
    }

    (
        drc_errors,
        drc_error_rows,
        drc_warnings,
        by_code,
        dp_uncoupled,
        dp_skew,
        dp_gap,
        drc_acute,
        hotspots,
    )
}

fn locate_objects(project: &Project, pads: &[WorldPad], objects: &[ObjectRef]) -> Option<Point> {
    for obj in objects {
        match *obj {
            ObjectRef::Track { id } => {
                if let Some(t) = project.tracks.iter().find(|t| t.id == id) {
                    let s = t.start_mm();
                    let e = t.end_mm();
                    return Some([0.5 * (s[0] + e[0]), 0.5 * (s[1] + e[1])]);
                }
            }
            ObjectRef::Via { id } => {
                if let Some(v) = project.vias.iter().find(|v| v.id == id) {
                    return Some(v.position_mm());
                }
            }
            ObjectRef::Pad { instance, pad } => {
                if let Some(p) = pads.iter().find(|p| p.instance == instance && p.pad == pad) {
                    return Some(p.position);
                }
            }
            ObjectRef::Instance { id } => {
                if let Some(pl) = project.placements.iter().find(|pl| pl.instance == id) {
                    return Some(pl.position.to_mm_f64());
                }
            }
            _ => {}
        }
    }
    None
}

struct PlaneFillInfo {
    net: Id,
    layer: CopperLayer,
    is_inner: bool,
    ring: Vec<Point>,
}

fn collect_plane_fills(project: &Project, board_area_mm2: f64) -> Vec<PlaneFillInfo> {
    let board = project.board();
    let mut out = Vec::new();
    for fill in &project.fills {
        let Some(net) = fill.net else {
            continue;
        };
        let outline = match fill.region {
            FillRegion::Board => &board.outer,
            FillRegion::Drawn => &fill.outline,
        };
        let ring = outline.flatten(FILL_CHORD_MM);
        if ring.len() < 3 {
            continue;
        }
        let area = polygon_area(&ring);
        let is_inner = matches!(fill.layer, CopperLayer::Inner(_));
        // Any inner-layer copper pour with a net, or any outer pour covering
        // at least 15% of the board (or following the board outline), is treated
        // as a power/ground plane fill.
        if is_inner || fill.region == FillRegion::Board || area >= 0.15 * board_area_mm2 {
            out.push(PlaneFillInfo {
                net,
                layer: fill.layer,
                is_inner,
                ring,
            });
        }
    }
    out
}

fn compute_plane_signal_cuts(project: &Project, plane_fills: &[PlaneFillInfo]) -> (usize, f64) {
    let inner_planes: Vec<&PlaneFillInfo> = plane_fills.iter().filter(|pf| pf.is_inner).collect();
    if inner_planes.is_empty() {
        return (0, 0.0);
    }
    let mut cut_segments = 0usize;
    let mut cut_mm = 0.0;
    for t in &project.tracks {
        if !matches!(t.layer, CopperLayer::Inner(_)) {
            continue;
        }
        let s = t.start_mm();
        let e = t.end_mm();
        let mid = [0.5 * (s[0] + e[0]), 0.5 * (s[1] + e[1])];
        let cuts_foreign_plane = inner_planes.iter().any(|pf| {
            pf.layer == t.layer
                && pf.net != t.net
                && (polygon_contains(&pf.ring, mid)
                    || polygon_contains(&pf.ring, s)
                    || polygon_contains(&pf.ring, e))
        });
        if cuts_foreign_plane {
            cut_segments += 1;
            cut_mm += seg_len(s, e);
        }
    }
    (cut_segments, cut_mm)
}

fn compute_plane_short_stitch_pct(
    project: &Project,
    pads: &[WorldPad],
    plane_fills: &[PlaneFillInfo],
    layers: &[CopperLayer],
) -> (usize, f64) {
    if plane_fills.is_empty() {
        return (0, 100.0);
    }

    // Group plane fills by net.
    let mut fills_by_net: BTreeMap<Id, Vec<&PlaneFillInfo>> = BTreeMap::new();
    for pf in plane_fills {
        fills_by_net.entry(pf.net).or_default().push(pf);
    }

    // Index tracks and vias by net for short-stitch BFS.
    let mut tracks_by_net: BTreeMap<Id, Vec<&Track>> = BTreeMap::new();
    for t in &project.tracks {
        if fills_by_net.contains_key(&t.net) {
            tracks_by_net.entry(t.net).or_default().push(t);
        }
    }
    let mut vias_by_net: BTreeMap<Id, Vec<&Via>> = BTreeMap::new();
    for v in &project.vias {
        if fills_by_net.contains_key(&v.net) {
            vias_by_net.entry(v.net).or_default().push(v);
        }
    }

    // Maximum track length from pad to plane-entering via/pour to count as a
    // short stitch rather than a meandered power trace.
    const SHORT_STITCH_MAX_MM: f64 = 3.5;

    let mut total_plane_pads = 0usize;
    let mut short_stitched = 0usize;

    for (&net, net_fills) in &fills_by_net {
        let net_pads: Vec<&WorldPad> = pads.iter().filter(|p| p.net == net).collect();
        if net_pads.is_empty() {
            continue;
        }
        let net_tracks = tracks_by_net.get(&net).map(Vec::as_slice).unwrap_or(&[]);
        let net_vias = vias_by_net.get(&net).map(Vec::as_slice).unwrap_or(&[]);

        // Identify vias that land inside one of this net's plane fills.
        let plane_vias: Vec<&Via> = net_vias
            .iter()
            .copied()
            .filter(|v| {
                let pos = v.position_mm();
                net_fills
                    .iter()
                    .any(|pf| v.on(pf.layer, layers) && polygon_contains(&pf.ring, pos))
            })
            .collect();

        // Build adjacency on quantized endpoints per layer for this net.
        let mut adj: LayerAdj = BTreeMap::new();
        for t in net_tracks {
            let s = t.start_mm();
            let e = t.end_mm();
            let a = snap_pt(s);
            let b = snap_pt(e);
            let l = seg_len(s, e);
            adj.entry((t.layer, a)).or_default().push((b, l));
            adj.entry((t.layer, b)).or_default().push((a, l));
        }

        for pad in net_pads {
            total_plane_pads += 1;

            // Case 1: Pad itself lies directly on one of the net's plane layers
            // inside the fill outline (SMD on pour layer, or PTH piercing plane).
            let direct_plane = net_fills
                .iter()
                .any(|pf| pad.on(pf.layer) && polygon_contains(&pf.ring, pad.position));
            if direct_plane {
                short_stitched += 1;
                continue;
            }

            // Case 2: Via-in-pad or immediately adjacent plane via.
            let pad_tol = (0.5 * pad.size[0].max(pad.size[1]) + 0.35).max(0.5);
            let immediate_via = plane_vias
                .iter()
                .any(|v| seg_len(v.position_mm(), pad.position) <= pad_tol);
            if immediate_via {
                short_stitched += 1;
                continue;
            }

            // Case 3: Short track stitch (<= SHORT_STITCH_MAX_MM) along tracks
            // on the pad's layer to a plane-entering via or plane fill.
            let pad_layer = CopperLayer::from(pad.layer);
            let mut seeds: Vec<((i64, i64), f64)> = Vec::new();
            for t in net_tracks {
                if t.layer != pad_layer {
                    continue;
                }
                let s = t.start_mm();
                let e = t.end_mm();
                let ds = seg_len(s, pad.position);
                if ds <= pad_tol {
                    seeds.push((snap_pt(s), 0.0));
                }
                let de = seg_len(e, pad.position);
                if de <= pad_tol {
                    seeds.push((snap_pt(e), 0.0));
                }
            }
            if reachable_plane_within(
                &adj,
                pad_layer,
                &seeds,
                &plane_vias,
                net_fills,
                SHORT_STITCH_MAX_MM,
            ) {
                short_stitched += 1;
            }
        }
    }

    let pct = if total_plane_pads == 0 {
        100.0
    } else {
        100.0 * (short_stitched as f64) / (total_plane_pads as f64)
    };
    (total_plane_pads, pct)
}

fn reachable_plane_within(
    adj: &LayerAdj,
    layer: CopperLayer,
    seeds: &[(SnappedPt, f64)],
    plane_vias: &[&Via],
    net_fills: &[&PlaneFillInfo],
    max_dist: f64,
) -> bool {
    let mut dist: BTreeMap<(i64, i64), f64> = BTreeMap::new();
    let mut queue: VecDeque<((i64, i64), f64)> = VecDeque::new();
    for &(pt, d) in seeds {
        if dist.get(&pt).is_none_or(|&prev| d < prev) {
            dist.insert(pt, d);
            queue.push_back((pt, d));
        }
    }

    while let Some((cur, cur_d)) = queue.pop_front() {
        if cur_d > max_dist {
            continue;
        }
        let world = unsnap_pt(cur);
        // Check if this vertex reaches a plane via or a same-layer fill.
        if plane_vias
            .iter()
            .any(|v| seg_len(v.position_mm(), world) <= (0.5 * v.diameter_mm()).max(0.25))
        {
            return true;
        }
        if net_fills
            .iter()
            .any(|pf| pf.layer == layer && polygon_contains(&pf.ring, world))
        {
            return true;
        }
        if let Some(neighbors) = adj.get(&(layer, cur)) {
            for &(next, edge_len) in neighbors {
                let nd = cur_d + edge_len;
                if nd <= max_dist && dist.get(&next).is_none_or(|&prev| nd < prev) {
                    dist.insert(next, nd);
                    queue.push_back((next, nd));
                }
            }
        }
    }
    false
}

fn compute_track_geometry_metrics(
    project: &Project,
    pads: &[WorldPad],
) -> (usize, usize, usize, usize) {
    // Group pad positions & radii by net for pad-entry stub detection.
    let mut pad_anchors_by_net: BTreeMap<Id, Vec<(Point, f64, CopperLayer, bool)>> =
        BTreeMap::new();
    for p in pads {
        let half_diag = 0.5 * (p.size[0].hypot(p.size[1]));
        let entry_tol = (half_diag + 0.35).max(0.5);
        pad_anchors_by_net.entry(p.net).or_default().push((
            p.position,
            entry_tol,
            CopperLayer::from(p.layer),
            p.through,
        ));
    }

    let is_pad_entry = |net: Id, layer: CopperLayer, pt: Point| -> bool {
        pad_anchors_by_net.get(&net).is_some_and(|list| {
            list.iter().any(|&(pos, tol, p_layer, through)| {
                (through || p_layer == layer) && seg_len(pos, pt) <= tol
            })
        })
    };

    type VertexKey = (Id, CopperLayer, (i64, i64));
    let mut vertex_dirs: BTreeMap<VertexKey, Vec<[f64; 2]>> = BTreeMap::new();
    let mut micro_jog_count = 0usize;
    let mut non_45_segments = 0usize;

    for t in &project.tracks {
        let s = t.start_mm();
        let e = t.end_mm();
        let dx = e[0] - s[0];
        let dy = e[1] - s[1];
        let len = dx.hypot(dy);
        if len < 1e-6 {
            continue;
        }
        let ux = dx / len;
        let uy = dy / len;
        vertex_dirs
            .entry((t.net, t.layer, snap_pt(s)))
            .or_default()
            .push([ux, uy]);
        vertex_dirs
            .entry((t.net, t.layer, snap_pt(e)))
            .or_default()
            .push([-ux, -uy]);

        let start_at_pad = is_pad_entry(t.net, t.layer, s);
        let end_at_pad = is_pad_entry(t.net, t.layer, e);

        // Micro-jog: segment < 0.8 mm that is NOT a pad-entry stub.
        if len < 0.8 && !start_at_pad && !end_at_pad {
            micro_jog_count += 1;
        }

        // Non-45° segment: direction deviates > 1.5° from multiples of 45°,
        // ignoring tiny (< 0.35 mm) pad-centering alignment stubs.
        if len >= 0.05 && !(len < 0.35 && (start_at_pad || end_at_pad)) {
            let deg = dy.atan2(dx).to_degrees().rem_euclid(45.0);
            let off_45 = deg.min(45.0 - deg);
            if off_45 > 1.5 {
                non_45_segments += 1;
            }
        }
    }

    let mut bends_total = 0usize;
    let mut acute_angles = 0usize;

    for dirs in vertex_dirs.values() {
        if dirs.len() == 2 {
            // Outgoing unit vectors from the shared vertex:
            //   180° (collinear) => dot = -1.0
            //   135° (45° miter) => dot = -0.7071
            //    90° (right)     => dot =  0.0
            //   <89° (acute)     => dot >  0.01745
            let dot = dirs[0][0] * dirs[1][0] + dirs[0][1] * dirs[1][1];
            if dot > -0.999 {
                bends_total += 1;
            }
            if dot > 0.0175 {
                acute_angles += 1;
            }
        } else if dirs.len() > 2 {
            bends_total += dirs.len() - 2;
            // Check pairwise interior angles at T/Y junctions for acute traps.
            for i in 0..dirs.len() {
                for j in (i + 1)..dirs.len() {
                    let dot = dirs[i][0] * dirs[j][0] + dirs[i][1] * dirs[j][1];
                    if dot > 0.0175 {
                        acute_angles += 1;
                    }
                }
            }
        }
    }

    (micro_jog_count, bends_total, non_45_segments, acute_angles)
}

/// Detect unnecessary via-down -> via-up pairs on non-plane signal nets.
///
/// A pair of vias `(v1, v2)` on the same non-plane net is counted when:
/// 1. They are connected by a simple chain of tracks on an alternate layer
///    `L_alt` with NO pads of that net on `L_alt` along the chain, AND
/// 2. Both `v1` and `v2` connect to tracks on the SAME primary layer `L_main`
///    (`L_main != L_alt`), AND
/// 3. Either the straight chord `(v1, v2)` on `L_main` has NO foreign copper
///    obstacle crossing it (the hop didn't even cross anything!), OR the `L_alt`
///    excursion is a tiny redundant stub (`<= 2.0 mm`) with no pads on `L_alt`.
///
/// Plane-stitching, thermal, and BGA fanout vias are never penalized.
fn compute_unnecessary_via_pairs(
    project: &Project,
    pads: &[WorldPad],
    plane_nets: &BTreeSet<Id>,
    layers: &[CopperLayer],
) -> usize {
    // Group vias & tracks by non-plane net.
    let mut vias_by_net: BTreeMap<Id, Vec<&Via>> = BTreeMap::new();
    for v in &project.vias {
        if !plane_nets.contains(&v.net) {
            vias_by_net.entry(v.net).or_default().push(v);
        }
    }
    if vias_by_net.is_empty() {
        return 0;
    }

    let mut tracks_by_net: BTreeMap<Id, Vec<&Track>> = BTreeMap::new();
    for t in &project.tracks {
        if vias_by_net.contains_key(&t.net) {
            tracks_by_net.entry(t.net).or_default().push(t);
        }
    }
    let mut pads_by_net: BTreeMap<Id, Vec<&WorldPad>> = BTreeMap::new();
    for p in pads {
        if vias_by_net.contains_key(&p.net) {
            pads_by_net.entry(p.net).or_default().push(p);
        }
    }

    let mut unnecessary_pairs = 0usize;

    for (&net, net_vias) in &vias_by_net {
        if net_vias.len() < 2 {
            continue;
        }
        let net_tracks = tracks_by_net.get(&net).map(Vec::as_slice).unwrap_or(&[]);
        let net_pads = pads_by_net.get(&net).map(Vec::as_slice).unwrap_or(&[]);

        // Determine which layers each via actually has incident tracks on.
        let mut via_active_layers: Vec<BTreeSet<CopperLayer>> =
            vec![BTreeSet::new(); net_vias.len()];
        for (vi, v) in net_vias.iter().enumerate() {
            let vpos = v.position_mm();
            let vtol = (0.5 * v.diameter_mm() + 0.05).max(0.2);
            for t in net_tracks {
                if !v.on(t.layer, layers) {
                    continue;
                }
                if seg_len(t.start_mm(), vpos) <= vtol || seg_len(t.end_mm(), vpos) <= vtol {
                    via_active_layers[vi].insert(t.layer);
                }
            }
        }

        // For every layer, build connected track components and see which pairs
        // of vias are bridged on that layer with no pads touched.
        let mut counted_pairs: BTreeSet<(usize, usize)> = BTreeSet::new();

        for &alt_layer in layers {
            let layer_tracks: Vec<&Track> = net_tracks
                .iter()
                .copied()
                .filter(|t| t.layer == alt_layer)
                .collect();
            if layer_tracks.is_empty() {
                continue;
            }

            // Build undirected adjacency among snapped points on `alt_layer`.
            let mut adj: TrackAdj = BTreeMap::new();
            for t in &layer_tracks {
                let s = t.start_mm();
                let e = t.end_mm();
                let a = snap_pt(s);
                let b = snap_pt(e);
                let l = seg_len(s, e);
                let w = t.width_mm();
                adj.entry(a).or_default().push((b, l, w));
                adj.entry(b).or_default().push((a, l, w));
            }

            // Map each via touching `alt_layer` to its nearest snapped node.
            let mut via_nodes: Vec<(usize, (i64, i64))> = Vec::new();
            for (vi, v) in net_vias.iter().enumerate() {
                if !via_active_layers[vi].contains(&alt_layer) {
                    continue;
                }
                let vpos = v.position_mm();
                let vtol = (0.5 * v.diameter_mm() + 0.05).max(0.2);
                if let Some((&node, _)) = adj
                    .keys()
                    .map(|k| (k, seg_len(unsnap_pt(*k), vpos)))
                    .filter(|(_, d)| *d <= vtol)
                    .min_by(|a, b| a.1.total_cmp(&b.1))
                {
                    via_nodes.push((vi, node));
                }
            }
            if via_nodes.len() < 2 {
                continue;
            }

            // Flood-fill components on `alt_layer`.
            let mut visited: BTreeSet<(i64, i64)> = BTreeSet::new();
            for &(start_vi, start_node) in &via_nodes {
                if visited.contains(&start_node) {
                    continue;
                }
                let mut comp_nodes: BTreeSet<(i64, i64)> = BTreeSet::new();
                let mut comp_len = 0.0;
                let mut max_w = 0.2_f64;
                let mut queue = VecDeque::new();
                queue.push_back(start_node);
                visited.insert(start_node);
                comp_nodes.insert(start_node);
                while let Some(cur) = queue.pop_front() {
                    if let Some(nbrs) = adj.get(&cur) {
                        for &(nxt, l, w) in nbrs {
                            comp_len += 0.5 * l;
                            max_w = max_w.max(w);
                            if visited.insert(nxt) {
                                comp_nodes.insert(nxt);
                                queue.push_back(nxt);
                            }
                        }
                    }
                }

                let comp_vias: Vec<usize> = via_nodes
                    .iter()
                    .filter(|(_, n)| comp_nodes.contains(n))
                    .map(|&(vi, _)| vi)
                    .collect();
                if comp_vias.len() != 2 {
                    let _ = start_vi;
                    continue;
                }
                let (v1, v2) = (
                    comp_vias[0].min(comp_vias[1]),
                    comp_vias[0].max(comp_vias[1]),
                );
                if counted_pairs.contains(&(v1, v2)) {
                    continue;
                }

                // If any pad of this net on `alt_layer` touches this component,
                // the excursion was actually needed to reach that pad!
                let touches_pad = net_pads.iter().any(|p| {
                    p.on(alt_layer) && {
                        let ptol = (0.5 * p.size[0].max(p.size[1]) + 0.25).max(0.4);
                        comp_nodes
                            .iter()
                            .any(|&n| seg_len(unsnap_pt(n), p.position) <= ptol)
                    }
                });
                if touches_pad {
                    continue;
                }

                // Check if both vias share a common primary layer `L_main != alt_layer`.
                let common_main = via_active_layers[v1]
                    .intersection(&via_active_layers[v2])
                    .copied()
                    .find(|&l| l != alt_layer);
                let Some(main_layer) = common_main else {
                    continue;
                };

                let p1 = net_vias[v1].position_mm();
                let p2 = net_vias[v2].position_mm();
                let clear_on_main =
                    !chord_blocked_on_layer(project, pads, net, main_layer, p1, p2, max_w + 0.15);
                if clear_on_main || comp_len <= 2.0 {
                    counted_pairs.insert((v1, v2));
                    unnecessary_pairs += 1;
                }
            }
        }
    }

    unnecessary_pairs
}

fn chord_blocked_on_layer(
    project: &Project,
    pads: &[WorldPad],
    net: Id,
    layer: CopperLayer,
    a: Point,
    b: Point,
    margin: f64,
) -> bool {
    let min_x = a[0].min(b[0]) - margin - 2.0;
    let max_x = a[0].max(b[0]) + margin + 2.0;
    let min_y = a[1].min(b[1]) - margin - 2.0;
    let max_y = a[1].max(b[1]) + margin + 2.0;

    for t in &project.tracks {
        if t.net == net || t.layer != layer {
            continue;
        }
        let s = t.start_mm();
        let e = t.end_mm();
        if s[0].max(e[0]) < min_x
            || s[0].min(e[0]) > max_x
            || s[1].max(e[1]) < min_y
            || s[1].min(e[1]) > max_y
        {
            continue;
        }
        let d = seg_to_seg_dist(a, b, s, e);
        if d < margin + 0.5 * t.width_mm() {
            return true;
        }
    }

    for p in pads {
        if p.net == net || !p.on(layer) {
            continue;
        }
        if p.position[0] < min_x
            || p.position[0] > max_x
            || p.position[1] < min_y
            || p.position[1] > max_y
        {
            continue;
        }
        let pad_r = 0.5 * p.size[0].max(p.size[1]);
        if segment_distance(p.position, a, b) < margin + pad_r {
            return true;
        }
    }
    false
}

fn compute_detour_metrics(
    project: &Project,
    pads_by_net: &BTreeMap<Id, Vec<&WorldPad>>,
    plane_nets: &BTreeSet<Id>,
) -> (f64, f64, f64, Option<NetOffender>, Option<NetOffender>) {
    let mut track_len_by_net: BTreeMap<Id, f64> = BTreeMap::new();
    let mut track_cnt_by_net: BTreeMap<Id, usize> = BTreeMap::new();
    for t in &project.tracks {
        *track_len_by_net.entry(t.net).or_default() += seg_len(t.start_mm(), t.end_mm());
        *track_cnt_by_net.entry(t.net).or_default() += 1;
    }
    let mut via_cnt_by_net: BTreeMap<Id, usize> = BTreeMap::new();
    for v in &project.vias {
        *via_cnt_by_net.entry(v.net).or_default() += 1;
    }

    let net_name_of = |net_id: Id| -> String {
        project
            .nets
            .iter()
            .find(|n| n.id == net_id)
            .map(|n| n.name.clone())
            .unwrap_or_else(|| format!("net_{net_id}"))
    };

    let mut ratios: Vec<f64> = Vec::new();
    let mut worst_detour: Option<NetOffender> = None;
    let mut worst_via: Option<NetOffender> = None;

    for (&net_id, net_pads) in pads_by_net {
        if net_pads.len() < 2 || plane_nets.contains(&net_id) {
            continue;
        }
        let routed_mm = track_len_by_net.get(&net_id).copied().unwrap_or(0.0);
        if routed_mm <= 1e-6 {
            continue;
        }
        let mst_mm = manhattan_mst_length(net_pads);
        if mst_mm < 0.5 {
            continue;
        }
        let ratio = routed_mm / mst_mm;
        ratios.push(ratio);

        let offender = NetOffender {
            net_id,
            net_name: net_name_of(net_id),
            detour_ratio: round3(ratio),
            routed_mm: round2(routed_mm),
            manhattan_mst_mm: round2(mst_mm),
            vias: via_cnt_by_net.get(&net_id).copied().unwrap_or(0),
            segments: track_cnt_by_net.get(&net_id).copied().unwrap_or(0),
        };

        if worst_detour
            .as_ref()
            .is_none_or(|w| offender.detour_ratio > w.detour_ratio)
        {
            worst_detour = Some(offender.clone());
        }
        if offender.vias > 0
            && worst_via
                .as_ref()
                .is_none_or(|w| (offender.vias, offender.segments) > (w.vias, w.segments))
        {
            worst_via = Some(offender);
        }
    }

    if ratios.is_empty() {
        return (1.0, 1.0, 1.0, worst_detour, worst_via);
    }
    ratios.sort_by(f64::total_cmp);
    let p50 = percentile(&ratios, 0.50);
    let p95 = percentile(&ratios, 0.95);
    let max = ratios.last().copied().unwrap_or(1.0);
    (p50, p95, max, worst_detour, worst_via)
}

fn manhattan_mst_length(pads: &[&WorldPad]) -> f64 {
    let n = pads.len();
    if n < 2 {
        return 0.0;
    }
    let mut in_tree = vec![false; n];
    let mut best = vec![f64::INFINITY; n];
    best[0] = 0.0;
    let mut total = 0.0;

    for _ in 0..n {
        let mut pick = None;
        let mut pick_d = f64::INFINITY;
        for i in 0..n {
            if !in_tree[i] && best[i] < pick_d {
                pick_d = best[i];
                pick = Some(i);
            }
        }
        let Some(u) = pick else {
            break;
        };
        in_tree[u] = true;
        total += pick_d;
        let pu = pads[u].position;
        for v in 0..n {
            if !in_tree[v] {
                let pv = pads[v].position;
                let d = (pu[0] - pv[0]).abs() + (pu[1] - pv[1]).abs();
                if d < best[v] {
                    best[v] = d;
                }
            }
        }
    }
    total
}

fn percentile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let pos = q.clamp(0.0, 1.0) * (sorted.len().saturating_sub(1) as f64);
    let lo = pos.floor() as usize;
    let hi = (lo + 1).min(sorted.len().saturating_sub(1));
    let frac = pos - lo as f64;
    sorted[lo] * (1.0 - frac) + sorted[hi] * frac
}

// ---------------------------------------------------------------------------
// Tier 2: 6-Panel Forensic Copper PNG Renderer
// ---------------------------------------------------------------------------

const PANEL_W: u32 = 900;
const PANEL_H: u32 = 680;
const PANEL_TITLE_H: u32 = 28;
const PANEL_TOTAL_H: u32 = PANEL_H + PANEL_TITLE_H;
const HEADER_H: u32 = 46;
const GAP: u32 = 12;

#[derive(Clone, Copy)]
struct Viewport {
    min_x: f64,
    min_y: f64,
    scale: f64,
    off_x: f64,
    off_y: f64,
    height_px: f32,
}

impl Viewport {
    fn fit(bounds: Bounds, width_px: u32, height_px: u32, pad_frac: f64) -> Self {
        let bw = (bounds.max[0] - bounds.min[0]).max(1.0);
        let bh = (bounds.max[1] - bounds.min[1]).max(1.0);
        let avail_w = (width_px as f64) * (1.0 - 2.0 * pad_frac);
        let avail_h = (height_px as f64) * (1.0 - 2.0 * pad_frac);
        let scale = (avail_w / bw).min(avail_h / bh).max(0.01);
        let draw_w = bw * scale;
        let draw_h = bh * scale;
        let off_x = 0.5 * ((width_px as f64) - draw_w);
        let off_y = 0.5 * ((height_px as f64) - draw_h);
        Self {
            min_x: bounds.min[0],
            min_y: bounds.min[1],
            scale,
            off_x,
            off_y,
            height_px: height_px as f32,
        }
    }

    fn pt(&self, p: Point) -> (f32, f32) {
        let x = (self.off_x + (p[0] - self.min_x) * self.scale) as f32;
        let y = self.height_px - (self.off_y + (p[1] - self.min_y) * self.scale) as f32;
        (x, y)
    }

    fn px(&self, mm: f64) -> f32 {
        (mm * self.scale) as f32
    }
}

fn layer_rgb(layer: CopperLayer) -> (u8, u8, u8) {
    match layer {
        CopperLayer::Top => (235, 62, 52),       // vivid red
        CopperLayer::Bottom => (62, 118, 248),   // vivid blue
        CopperLayer::Inner(1) => (238, 202, 42), // bright yellow
        CopperLayer::Inner(2) => (56, 206, 94),  // bright green
        CopperLayer::Inner(3) => (50, 210, 225), // cyan
        CopperLayer::Inner(_) => (215, 90, 230), // magenta
    }
}

/// Render the 6-panel forensic copper PNG for `project` + `eval` to `out_path`.
pub fn render_forensic_6panel(
    project: &Project,
    eval: &EvaluatedBoard,
    out_path: &Path,
) -> Result<()> {
    render_forensic_6panel_inner(project, eval, out_path, None)
}

/// Render Set-of-Mark `som-forensic-6panel.png` + paired `som-legend.json` into `out_dir`.
pub fn render_som_forensic_and_legend(
    project: &Project,
    eval: &EvaluatedBoard,
    out_dir: &Path,
) -> Result<SomLegend> {
    let ann = build_som_annotation(project, eval);
    let png_path = out_dir.join("som-forensic-6panel.png");
    render_forensic_6panel_inner(project, eval, &png_path, Some(&ann))?;
    let legend = ann.to_legend(&eval.report.board, board_outer_bounds(project));
    let legend_path = out_dir.join("som-legend.json");
    write_json(&legend_path, &legend)?;
    Ok(legend)
}

#[derive(Clone, Debug, Serialize)]
pub struct SomNetLegendEntry {
    pub net_id: u64,
    pub net_name: String,
    pub signal_class: String,
    pub routed_mm: f64,
    pub detour_ratio: f64,
    pub vias: usize,
    pub layers: Vec<String>,
    pub ref_gap_mm: f64,
    pub unstitched_ref_changes: usize,
    pub midpoint_mm: [f64; 2],
}

#[derive(Clone, Debug, Serialize)]
pub struct SomViaLegendEntry {
    pub net_name: String,
    pub pos_mm: [f64; 2],
    pub span: String,
    pub connected_layers: Vec<String>,
    pub from_layer: Option<String>,
    pub to_layer: Option<String>,
    pub stitch_status: String,
    pub stitched: Option<bool>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SomLegend {
    pub board: String,
    pub board_bounds_mm: SomBoundsMm,
    pub nets: BTreeMap<String, SomNetLegendEntry>,
    pub vias: BTreeMap<String, SomViaLegendEntry>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SomBoundsMm {
    pub min: [f64; 2],
    pub max: [f64; 2],
}

struct SomNetBadge {
    label: String,
    net_id: Id,
    net_name: String,
    signal_class: SignalClass,
    routed_mm: f64,
    detour_ratio: f64,
    vias: usize,
    layers: Vec<CopperLayer>,
    ref_gap_mm: f64,
    unstitched_ref_changes: usize,
    midpoint_mm: Point,
    is_open: bool,
    has_drc: bool,
    is_diff_pair: bool,
    is_critical: bool,
}

struct SomViaBadge {
    label: String,
    net_name: String,
    pos_mm: Point,
    span: String,
    connected_layers: Vec<CopperLayer>,
    from_layer: Option<CopperLayer>,
    to_layer: Option<CopperLayer>,
    stitch_status: String,
    stitched: Option<bool>,
}

struct SomAnnotation {
    nets: Vec<SomNetBadge>,
    vias: Vec<SomViaBadge>,
}

impl SomAnnotation {
    fn to_legend(&self, board: &str, bounds: Bounds) -> SomLegend {
        let mut nets = BTreeMap::new();
        for nb in &self.nets {
            nets.insert(
                nb.label.clone(),
                SomNetLegendEntry {
                    net_id: nb.net_id,
                    net_name: nb.net_name.clone(),
                    signal_class: nb.signal_class.as_str().to_owned(),
                    routed_mm: round2(nb.routed_mm),
                    detour_ratio: round3(nb.detour_ratio),
                    vias: nb.vias,
                    layers: nb.layers.iter().copied().map(som_layer_label).collect(),
                    ref_gap_mm: round2(nb.ref_gap_mm),
                    unstitched_ref_changes: nb.unstitched_ref_changes,
                    midpoint_mm: [round2(nb.midpoint_mm[0]), round2(nb.midpoint_mm[1])],
                },
            );
        }
        let mut vias = BTreeMap::new();
        for vb in &self.vias {
            vias.insert(
                vb.label.clone(),
                SomViaLegendEntry {
                    net_name: vb.net_name.clone(),
                    pos_mm: [round2(vb.pos_mm[0]), round2(vb.pos_mm[1])],
                    span: vb.span.clone(),
                    connected_layers: vb
                        .connected_layers
                        .iter()
                        .copied()
                        .map(som_layer_label)
                        .collect(),
                    from_layer: vb.from_layer.map(som_layer_label),
                    to_layer: vb.to_layer.map(som_layer_label),
                    stitch_status: vb.stitch_status.clone(),
                    stitched: vb.stitched,
                },
            );
        }
        SomLegend {
            board: board.to_owned(),
            board_bounds_mm: SomBoundsMm {
                min: [round2(bounds.min[0]), round2(bounds.min[1])],
                max: [round2(bounds.max[0]), round2(bounds.max[1])],
            },
            nets,
            vias,
        }
    }
}

fn som_layer_label(layer: CopperLayer) -> String {
    match layer {
        CopperLayer::Top => "Top".into(),
        CopperLayer::Bottom => "Bottom".into(),
        CopperLayer::Inner(n) => format!("In{n}"),
    }
}

fn build_som_annotation(project: &Project, eval: &EvaluatedBoard) -> SomAnnotation {
    let graph = CopperGraph::of(project);
    let pads = graph.pads();
    let ref_index = ReferencePlaneIndex::of(project);
    let (signal_classes, _) = resolve_grade_signal_classes(project);

    let open_net_ids: BTreeSet<Id> = graph.airwires().into_iter().map(|(a, _)| a.net).collect();

    // Identify DRC-flagged nets via board checks (only when strict DRC errors > 0).
    let mut drc_net_ids: BTreeSet<Id> = BTreeSet::new();
    if eval.report.drc_errors > 0 {
        for f in sparksmith_core::layout::checks(project, &CheckSettings::default()) {
            if f.code.severity() != Severity::Error {
                continue;
            }
            for obj in &f.objects {
                match *obj {
                    ObjectRef::Track { id } => {
                        if let Some(t) = project.tracks.iter().find(|t| t.id == id) {
                            drc_net_ids.insert(t.net);
                        }
                    }
                    ObjectRef::Via { id } => {
                        if let Some(v) = project.vias.iter().find(|v| v.id == id) {
                            drc_net_ids.insert(v.net);
                        }
                    }
                    ObjectRef::Pad { instance, pad } => {
                        if let Some(p) =
                            pads.iter().find(|p| p.instance == instance && p.pad == pad)
                        {
                            drc_net_ids.insert(p.net);
                        }
                    }
                    ObjectRef::Net { id } => {
                        drc_net_ids.insert(id);
                    }
                    _ => {}
                }
            }
        }
    }

    let mut pads_by_net: BTreeMap<Id, Vec<&WorldPad>> = BTreeMap::new();
    for p in pads {
        pads_by_net.entry(p.net).or_default().push(p);
    }
    let mut tracks_by_net: BTreeMap<Id, Vec<&Track>> = BTreeMap::new();
    for t in &project.tracks {
        tracks_by_net.entry(t.net).or_default().push(t);
    }
    let mut vias_by_net: BTreeMap<Id, Vec<&Via>> = BTreeMap::new();
    for v in &project.vias {
        vias_by_net.entry(v.net).or_default().push(v);
    }
    let board_bounds = board_outer_bounds(project);
    let board_area = ((board_bounds.max[0] - board_bounds.min[0]).max(1.0))
        * ((board_bounds.max[1] - board_bounds.min[1]).max(1.0));
    let plane_nets: BTreeSet<Id> = collect_plane_fills(project, board_area)
        .into_iter()
        .map(|pf| pf.net)
        .collect();

    let net_name_of = |net_id: Id| -> String {
        project
            .nets
            .iter()
            .find(|n| n.id == net_id)
            .filter(|n| !n.name.is_empty())
            .map(|n| n.name.clone())
            .unwrap_or_else(|| format!("net_{net_id}"))
    };

    struct ViaInfo {
        via_id: Id,
        net_id: Id,
        net_name: String,
        pos_mm: Point,
        span: String,
        connected_layers: Vec<CopperLayer>,
        from_layer: Option<CopperLayer>,
        to_layer: Option<CopperLayer>,
        verdict: ViaStitchVerdict,
        is_critical: bool,
        net_via_count: usize,
    }
    let mut unstitched_by_net: BTreeMap<Id, usize> = BTreeMap::new();
    let mut via_infos: Vec<ViaInfo> = Vec::new();
    let has_non_plane_vias = project.vias.iter().any(|v| !plane_nets.contains(&v.net));
    for analysis in analyze_via_transitions(project, &graph, &ref_index, &signal_classes) {
        if has_non_plane_vias && plane_nets.contains(&analysis.net_id) {
            continue;
        }
        if analysis.verdict.is_unstitched() {
            *unstitched_by_net.entry(analysis.net_id).or_default() += 1;
        }
        let pair = analysis.observed_layer_pair();
        via_infos.push(ViaInfo {
            via_id: analysis.via_id,
            net_id: analysis.net_id,
            net_name: net_name_of(analysis.net_id),
            pos_mm: analysis.position_mm,
            span: analysis.span.label(),
            connected_layers: analysis.connected_layers,
            from_layer: pair.map(|(f, _)| f),
            to_layer: pair.map(|(_, t)| t),
            verdict: analysis.verdict,
            is_critical: analysis.signal_class.is_critical()
                || eval.diff_pair_net_ids.contains(&analysis.net_id),
            net_via_count: vias_by_net.get(&analysis.net_id).map_or(0, Vec::len),
        });
    }

    struct NetCand {
        badge: SomNetBadge,
        priority_bucket: u8,
        sort_score: f64,
    }
    let mut cands: Vec<NetCand> = Vec::new();
    for net in &*project.nets {
        let net_id = net.id;
        let net_pads = pads_by_net.get(&net_id).map(Vec::as_slice).unwrap_or(&[]);
        let net_tracks = tracks_by_net.get(&net_id).map(Vec::as_slice).unwrap_or(&[]);
        let net_vias = vias_by_net.get(&net_id).map(Vec::as_slice).unwrap_or(&[]);
        if net_pads.len() < 2 && net_tracks.is_empty() {
            continue;
        }
        let is_open = open_net_ids.contains(&net_id);
        let has_drc = drc_net_ids.contains(&net_id);
        if plane_nets.contains(&net_id) && !is_open && !has_drc {
            continue;
        }
        let sc = if eval.diff_pair_net_ids.contains(&net_id) {
            SignalClass::HighSpeedDiff
        } else {
            signal_classes
                .get(&net_id)
                .copied()
                .unwrap_or(SignalClass::SlowDigital)
        };
        let is_diff_pair =
            eval.diff_pair_net_ids.contains(&net_id) || sc == SignalClass::HighSpeedDiff;
        let is_critical = sc.is_critical() || is_diff_pair;

        let routed_mm: f64 = net_tracks
            .iter()
            .map(|t| seg_len(t.start_mm(), t.end_mm()))
            .sum();
        let mst_mm = manhattan_mst_length(net_pads);
        let detour_ratio = if routed_mm > 1e-6 && mst_mm >= 0.5 {
            routed_mm / mst_mm
        } else {
            1.0
        };
        let mut layer_set: BTreeSet<CopperLayer> = BTreeSet::new();
        for t in net_tracks {
            layer_set.insert(t.layer);
        }
        let mut ref_gap_mm = 0.0_f64;
        for t in net_tracks {
            if let ReturnPathStatus::Gap { uncovered_mm, .. } =
                ref_index.check_segment(t.layer, t.start_mm(), t.end_mm(), 0.35, 0.35, 0.60)
            {
                ref_gap_mm += uncovered_mm;
            }
        }
        let unstitched_ref_changes = unstitched_by_net.get(&net_id).copied().unwrap_or(0);
        let midpoint_mm = som_net_midpoint(net_tracks, net_pads);

        // Deterministic priority buckets:
        // 0: open or DRC-error nets
        // 1: high-speed differential pairs
        // 2: clocks/critical nets with return-path gaps or unstitched ref changes
        // 3: critical nets
        // 4: worst detour / highest-via nets
        let (bucket, score) = if is_open || has_drc {
            (0u8, if is_open { 100.0 } else { 50.0 } + detour_ratio)
        } else if is_diff_pair {
            (
                1u8,
                10.0 + ref_gap_mm + (unstitched_ref_changes as f64) * 5.0 + detour_ratio,
            )
        } else if is_critical && (ref_gap_mm > 0.0 || unstitched_ref_changes > 0) {
            (
                2u8,
                ref_gap_mm * 2.0 + (unstitched_ref_changes as f64) * 5.0 + detour_ratio,
            )
        } else if is_critical {
            (3u8, detour_ratio * 2.0 + net_vias.len() as f64)
        } else {
            (
                4u8,
                (detour_ratio - 1.0).max(0.0) * 10.0
                    + (net_vias.len() as f64) * 2.5
                    + routed_mm * 0.02,
            )
        };

        cands.push(NetCand {
            badge: SomNetBadge {
                label: String::new(),
                net_id,
                net_name: net_name_of(net_id),
                signal_class: sc,
                routed_mm,
                detour_ratio,
                vias: net_vias.len(),
                layers: layer_set.into_iter().collect(),
                ref_gap_mm,
                unstitched_ref_changes,
                midpoint_mm,
                is_open,
                has_drc,
                is_diff_pair,
                is_critical,
            },
            priority_bucket: bucket,
            sort_score: score,
        });
    }

    cands.sort_by(|a, b| {
        a.priority_bucket
            .cmp(&b.priority_bucket)
            .then_with(|| b.sort_score.total_cmp(&a.sort_score))
            .then(a.badge.net_id.cmp(&b.badge.net_id))
    });
    cands.truncate(12);
    let nets: Vec<SomNetBadge> = cands
        .into_iter()
        .enumerate()
        .map(|(idx, mut c)| {
            c.badge.label = format!("[{}]", idx + 1);
            c.badge
        })
        .collect();

    let selected_net_ids: BTreeSet<Id> = nets.iter().map(|n| n.net_id).collect();
    via_infos.sort_by(|a, b| {
        let a_in = selected_net_ids.contains(&a.net_id);
        let b_in = selected_net_ids.contains(&b.net_id);
        let rank = |verdict: ViaStitchVerdict| -> u8 {
            match verdict {
                ViaStitchVerdict::Unstitched => 0,
                ViaStitchVerdict::Unknown => 1,
                ViaStitchVerdict::Stitched | ViaStitchVerdict::SameReference => 2,
                ViaStitchVerdict::NotRequired => 3,
            }
        };
        rank(a.verdict)
            .cmp(&rank(b.verdict))
            .then(b.is_critical.cmp(&a.is_critical))
            .then(b_in.cmp(&a_in))
            .then(b.net_via_count.cmp(&a.net_via_count))
            .then(a.via_id.cmp(&b.via_id))
    });
    via_infos.truncate(8);
    let vias: Vec<SomViaBadge> = via_infos
        .into_iter()
        .enumerate()
        .map(|(idx, v)| SomViaBadge {
            label: format!("V{}", idx + 1),
            net_name: v.net_name,
            pos_mm: v.pos_mm,
            span: v.span,
            connected_layers: v.connected_layers,
            from_layer: v.from_layer,
            to_layer: v.to_layer,
            stitch_status: v.verdict.as_str().to_owned(),
            stitched: v.verdict.is_stitched(),
        })
        .collect();

    SomAnnotation { nets, vias }
}

fn som_net_midpoint(tracks: &[&Track], pads: &[&WorldPad]) -> Point {
    if !tracks.is_empty() {
        let total: f64 = tracks
            .iter()
            .map(|t| seg_len(t.start_mm(), t.end_mm()))
            .sum();
        let half = 0.5 * total;
        let mut acc = 0.0_f64;
        for t in tracks {
            let s = t.start_mm();
            let e = t.end_mm();
            let l = seg_len(s, e);
            if acc + l >= half && l > 1e-9 {
                let frac = ((half - acc) / l).clamp(0.0, 1.0);
                return [s[0] + (e[0] - s[0]) * frac, s[1] + (e[1] - s[1]) * frac];
            }
            acc += l;
        }
        let s = tracks[0].start_mm();
        let e = tracks[0].end_mm();
        return [0.5 * (s[0] + e[0]), 0.5 * (s[1] + e[1])];
    }
    if !pads.is_empty() {
        let mut sx = 0.0;
        let mut sy = 0.0;
        for p in pads {
            sx += p.position[0];
            sy += p.position[1];
        }
        return [sx / pads.len() as f64, sy / pads.len() as f64];
    }
    [0.0, 0.0]
}

/// Render a standalone spotlight PNG dimming all other copper to 15% opacity
/// and highlighting the requested target net(s) at 100% brightness color-coded
/// by layer with numbered via badges `V1..Vk` + board-edge mm ruler.
pub fn render_spotlight_nets(
    project: &Project,
    net_names: &[String],
    out_dir: &Path,
) -> Result<PathBuf> {
    let mut target_ids: BTreeSet<Id> = BTreeSet::new();
    for name in net_names {
        let trimmed = name.trim();
        for n in &*project.nets {
            if n.name.eq_ignore_ascii_case(trimmed) {
                target_ids.insert(n.id);
            }
        }
    }
    let slug: String = net_names
        .join("_")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let filename = format!(
        "spotlight-{}.png",
        if slug.is_empty() { "net" } else { &slug }
    );
    let out_path = out_dir.join(filename);

    const SPOT_W: u32 = 1200;
    const SPOT_H: u32 = 900;
    const BANNER_H: u32 = 34;

    let mut pix = Pixmap::new(SPOT_W, SPOT_H).ok_or("failed to allocate spotlight pixmap")?;
    pix.fill(Color::from_rgba8(18, 19, 23, 255));

    let layers = project.stackup.layers();
    let board = project.board();
    let outer_ring = board.outer.flatten(0.15);
    let cutout_rings: Vec<Vec<Point>> = board
        .cutouts
        .iter()
        .map(|c| c.outline.flatten(0.15))
        .collect();
    let full_bounds = board_outer_bounds(project);
    let pads = placed_pads(project);

    let mut body =
        Pixmap::new(SPOT_W, SPOT_H - BANNER_H).ok_or("failed to allocate spotlight body pixmap")?;
    body.fill(Color::from_rgba8(18, 19, 23, 255));
    let vp = Viewport::fit(full_bounds, SPOT_W, SPOT_H - BANNER_H, 0.085);

    fill_polygon_with_holes(
        &mut body,
        &vp,
        &outer_ring,
        &cutout_rings,
        Color::from_rgba8(30, 38, 32, 255),
    );
    stroke_closed_ring(
        &mut body,
        &vp,
        &outer_ring,
        Color::from_rgba8(95, 115, 98, 255),
        1.5,
    );
    draw_mm_grid_skia(&mut body, &vp, full_bounds);

    let mut ordered_layers: Vec<CopperLayer> = layers.clone();
    ordered_layers.sort_by_key(|l| match l {
        CopperLayer::Bottom => 0usize,
        CopperLayer::Inner(n) => (*n as usize).saturating_add(1),
        CopperLayer::Top => 1000,
    });

    // Dim all background copper to ~15% opacity (alpha 38).
    for &layer in &ordered_layers {
        draw_fills_on_layer(&mut body, &vp, project, layer, 22);
    }
    for &layer in &ordered_layers {
        draw_copper_on_layer(&mut body, &vp, project, &pads, layer, 38);
    }

    // Render spotlighted net(s) at 100% brightness color-coded by layer.
    for &net_id in &target_ids {
        draw_highlighted_net(&mut body, &vp, project, &pads, net_id, (255, 250, 210));
    }
    draw_drills(&mut body, &vp, project, &pads);
    draw_mm_ruler_skia(&mut body, &vp, full_bounds);

    // Stamp numbered via badges V1..Vk on target net vias.
    let mut target_vias: Vec<&Via> = project
        .vias
        .iter()
        .filter(|v| target_ids.contains(&v.net))
        .collect();
    target_vias.sort_by_key(|v| v.id);
    let mut placed_pills = Vec::new();
    for (idx, v) in target_vias.iter().enumerate() {
        let (vx, vy) = vp.pt(v.position_mm());
        let border = Color::from_rgba8(80, 235, 255, 255);
        stroke_circle(&mut body, vx, vy, 7.0, border, 2.0);
        draw_som_pill_skia(
            &mut body,
            vx,
            vy,
            &format!("V{}", idx + 1),
            border,
            1,
            &mut placed_pills,
        );
    }

    // Header banner.
    fill_rect(
        &mut pix,
        0.0,
        0.0,
        SPOT_W as f32,
        BANNER_H as f32,
        Color::from_rgba8(24, 27, 34, 255),
    );
    let routed_mm: f64 = project
        .tracks
        .iter()
        .filter(|t| target_ids.contains(&t.net))
        .map(|t| seg_len(t.start_mm(), t.end_mm()))
        .sum();
    let header = format!(
        "SPOTLIGHT: {} | {:.1}MM | {} VIAS | TOP=RED BOT=BLUE IN1=YELLOW IN2=GREEN",
        net_names.join(", "),
        routed_mm,
        target_vias.len()
    );
    draw_text(
        &mut pix,
        12,
        10,
        &truncate_str(&header, 95),
        2,
        (238, 242, 248),
    );
    pix.draw_pixmap(
        0,
        BANNER_H as i32,
        body.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );

    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    pix.save_png(&out_path)?;
    Ok(out_path)
}

fn render_forensic_6panel_inner(
    project: &Project,
    eval: &EvaluatedBoard,
    out_path: &Path,
    som: Option<&SomAnnotation>,
) -> Result<()> {
    let layers = project.stackup.layers();
    let board = project.board();
    let outer_ring = board.outer.flatten(0.15);
    let cutout_rings: Vec<Vec<Point>> = board
        .cutouts
        .iter()
        .map(|c| c.outline.flatten(0.15))
        .collect();
    let full_bounds = board_outer_bounds(project);
    let pads = placed_pads(project);
    let graphics = placed_graphics(project);

    // Choose Zoom 1 (worst offender net: detour/via spam, else densest region)
    let (zoom1_bounds, zoom1_label, zoom1_highlight_net) = choose_zoom1(project, eval, full_bounds);

    // Choose Zoom 2 (DRC hotspot if any, else diff-pair region, else densest IC breakout)
    let (zoom2_bounds, zoom2_label, zoom2_mode) = choose_zoom2(project, eval, &pads, full_bounds);

    // Render all 6 panels
    let p1 = render_panel(
        project,
        &layers,
        &outer_ring,
        &cutout_rings,
        &pads,
        &graphics,
        full_bounds,
        PanelMode::Overview {
            zoom1: zoom1_bounds,
            zoom2: zoom2_bounds,
        },
        &eval.drc_hotspots,
        som,
    )?;
    let p2 = render_panel(
        project,
        &layers,
        &outer_ring,
        &cutout_rings,
        &pads,
        &graphics,
        full_bounds,
        PanelMode::SingleLayer(CopperLayer::Top),
        &[],
        som,
    )?;
    let p3 = render_panel(
        project,
        &layers,
        &outer_ring,
        &cutout_rings,
        &pads,
        &graphics,
        full_bounds,
        PanelMode::SingleLayer(CopperLayer::Bottom),
        &[],
        som,
    )?;
    let p4 = render_panel(
        project,
        &layers,
        &outer_ring,
        &cutout_rings,
        &pads,
        &graphics,
        full_bounds,
        PanelMode::InnerAndVias,
        &[],
        som,
    )?;
    let p5 = render_panel(
        project,
        &layers,
        &outer_ring,
        &cutout_rings,
        &pads,
        &graphics,
        zoom1_bounds,
        PanelMode::ZoomHighlightNet {
            highlight_net: zoom1_highlight_net,
        },
        &[],
        None,
    )?;
    let p6 = render_panel(
        project,
        &layers,
        &outer_ring,
        &cutout_rings,
        &pads,
        &graphics,
        zoom2_bounds,
        zoom2_mode,
        &eval.drc_hotspots,
        None,
    )?;

    // Composite 3×2 grid + top header banner
    let total_w = 3 * PANEL_W + 4 * GAP;
    let total_h = HEADER_H + 2 * PANEL_TOTAL_H + 3 * GAP;
    let mut canvas =
        Pixmap::new(total_w, total_h).ok_or("failed to allocate forensic composite pixmap")?;
    canvas.fill(Color::from_rgba8(12, 13, 16, 255));

    // Top summary header banner
    let r = &eval.report;
    let badge_color = if r.pass {
        Color::from_rgba8(32, 155, 72, 255)
    } else {
        Color::from_rgba8(205, 42, 42, 255)
    };
    fill_rect(
        &mut canvas,
        0.0,
        0.0,
        total_w as f32,
        HEADER_H as f32,
        Color::from_rgba8(22, 24, 30, 255),
    );
    fill_rect(
        &mut canvas,
        GAP as f32,
        7.0,
        82.0,
        (HEADER_H - 14) as f32,
        badge_color,
    );
    draw_text(
        &mut canvas,
        (GAP + 14) as i32,
        15,
        &r.verdict,
        2,
        (255, 255, 255),
    );

    let header_line1 = format!(
        "{} | {:.1}x{:.1}mm {}L | DRC:{} OPEN:{}/{} ({:.0}%) | VIAS:{} (UNNEC:{}) | DETOUR p50:{:.2} p95:{:.2} max:{:.2} | JOG:{:.1}% ACUTE:{} STUB:{}",
        truncate_str(&r.board, 28),
        r.board_width_mm,
        r.board_height_mm,
        r.copper_layers,
        r.drc_errors,
        r.open_nets,
        r.total_multi_pad_nets,
        r.routed_net_pct,
        r.vias_total,
        r.unnecessary_via_pairs,
        r.detour_ratio_p50,
        r.detour_ratio_p95,
        r.detour_ratio_max,
        r.micro_jog_pct,
        r.acute_angles,
        r.dangling_stubs,
    );
    draw_text(
        &mut canvas,
        (GAP + 96) as i32,
        8,
        &header_line1,
        2,
        (232, 236, 242),
    );

    let header_line2 = format!(
        "LEGEND: TOP=RED  BOT=BLUE  IN1=YELLOW  IN2=GREEN  DRILL=WHITE | NON45:{} BENDS/NET:{:.1} STITCH:{:.0}% PLANE-CUTS:{} ({:.1}mm) DP-UNCOUP:{} DP-SKEW:{}",
        r.non_45_segments,
        r.bends_per_net,
        r.power_plane_short_stitch_pct,
        r.plane_signal_cut_segments,
        r.plane_signal_cut_mm,
        r.diff_pair_uncoupled_violations,
        r.diff_pair_skew_violations,
    );
    draw_text(
        &mut canvas,
        (GAP + 96) as i32,
        28,
        &header_line2,
        1,
        (165, 174, 188),
    );

    let panels: [(&Pixmap, String); 6] = [
        (&p1, "1. OVERVIEW (ALL COPPER + SILK + ZOOM BOXES)".into()),
        (&p2, "2. TOP COPPER (F.Cu)".into()),
        (&p3, "3. BOTTOM COPPER (B.Cu)".into()),
        (
            &p4,
            if layers.len() > 2 {
                format!(
                    "4. INNER COPPER + VIAS RINGED ({} VIAS, {} UNNEC PAIRS)",
                    r.vias_total, r.unnecessary_via_pairs
                )
            } else {
                format!(
                    "4. VIAS RINGED ON GHOSTED 2L ({} VIAS, {} UNNEC PAIRS)",
                    r.vias_total, r.unnecessary_via_pairs
                )
            },
        ),
        (&p5, format!("5. ZOOM 1: {zoom1_label}")),
        (&p6, format!("6. ZOOM 2: {zoom2_label}")),
    ];

    for (idx, (pix, title)) in panels.iter().enumerate() {
        let col = (idx % 3) as u32;
        let row = (idx / 3) as u32;
        let x0 = GAP + col * (PANEL_W + GAP);
        let y0 = HEADER_H + GAP + row * (PANEL_TOTAL_H + GAP);

        // Panel title bar
        fill_rect(
            &mut canvas,
            x0 as f32,
            y0 as f32,
            PANEL_W as f32,
            PANEL_TITLE_H as f32,
            Color::from_rgba8(28, 31, 38, 255),
        );
        draw_text(
            &mut canvas,
            (x0 + 8) as i32,
            (y0 + 7) as i32,
            &truncate_str(title, 72),
            2,
            (225, 230, 238),
        );

        // Blit panel body
        canvas.draw_pixmap(
            x0 as i32,
            (y0 + PANEL_TITLE_H) as i32,
            pix.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            None,
        );
    }

    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    canvas.save_png(out_path)?;
    Ok(())
}

#[derive(Clone)]
enum PanelMode {
    Overview {
        zoom1: Bounds,
        zoom2: Bounds,
    },
    SingleLayer(CopperLayer),
    InnerAndVias,
    ZoomHighlightNet {
        highlight_net: Option<Id>,
    },
    ZoomDiffPairOrHotspot {
        highlight_nets: BTreeSet<Id>,
        draw_drc: bool,
    },
}

#[allow(clippy::too_many_arguments)]
fn render_panel(
    project: &Project,
    layers: &[CopperLayer],
    outer_ring: &[Point],
    cutout_rings: &[Vec<Point>],
    pads: &[PlacedPad],
    graphics: &[PlacedGraphic],
    bounds: Bounds,
    mode: PanelMode,
    drc_hotspots: &[Point],
    som: Option<&SomAnnotation>,
) -> Result<Pixmap> {
    let mut pix = Pixmap::new(PANEL_W, PANEL_H).ok_or("failed to allocate panel pixmap")?;
    pix.fill(Color::from_rgba8(18, 19, 23, 255));
    let pad_frac = if som.is_some() { 0.085 } else { 0.04 };
    let vp = Viewport::fit(bounds, PANEL_W, PANEL_H, pad_frac);

    // 1. Board substrate (dark green) + cutouts
    fill_polygon_with_holes(
        &mut pix,
        &vp,
        outer_ring,
        cutout_rings,
        Color::from_rgba8(30, 38, 32, 255),
    );
    stroke_closed_ring(
        &mut pix,
        &vp,
        outer_ring,
        Color::from_rgba8(95, 115, 98, 255),
        1.5,
    );
    if som.is_some() {
        draw_mm_grid_skia(&mut pix, &vp, bounds);
    }

    // Determine draw order (bottom -> inner -> top so top reads clearly)
    let mut ordered_layers: Vec<CopperLayer> = layers.to_vec();
    ordered_layers.sort_by_key(|l| match l {
        CopperLayer::Bottom => 0usize,
        CopperLayer::Inner(n) => (*n as usize).saturating_add(1),
        CopperLayer::Top => 1000,
    });

    match &mode {
        PanelMode::Overview { zoom1, zoom2 } => {
            for &layer in &ordered_layers {
                draw_fills_on_layer(&mut pix, &vp, project, layer, 58);
            }
            for &layer in &ordered_layers {
                draw_copper_on_layer(&mut pix, &vp, project, pads, layer, 205);
            }
            draw_silkscreen(&mut pix, &vp, graphics, 110);
            draw_drills(&mut pix, &vp, project, pads);
            // Zoom callout boxes: Zoom 1 in bright yellow, Zoom 2 in bright cyan.
            draw_bounds_box(
                &mut pix,
                &vp,
                *zoom1,
                Color::from_rgba8(255, 230, 40, 235),
                2.5,
            );
            draw_bounds_box(
                &mut pix,
                &vp,
                *zoom2,
                Color::from_rgba8(60, 235, 255, 235),
                2.5,
            );
            // Subtle red dots on DRC errors in overview
            for &pt in drc_hotspots.iter().take(64) {
                let (x, y) = vp.pt(pt);
                stroke_circle(
                    &mut pix,
                    x,
                    y,
                    5.5,
                    Color::from_rgba8(255, 50, 140, 210),
                    1.5,
                );
            }
        }
        PanelMode::SingleLayer(layer) => {
            draw_fills_on_layer(&mut pix, &vp, project, *layer, 82);
            draw_copper_on_layer(&mut pix, &vp, project, pads, *layer, 245);
            draw_drills(&mut pix, &vp, project, pads);
        }
        PanelMode::InnerAndVias => {
            let inner_layers: Vec<CopperLayer> = ordered_layers
                .iter()
                .copied()
                .filter(|l| matches!(l, CopperLayer::Inner(_)))
                .collect();
            if inner_layers.is_empty() {
                // 2-layer board: ghost top/bottom copper softly, then prominently ring all vias!
                for &layer in &ordered_layers {
                    draw_fills_on_layer(&mut pix, &vp, project, layer, 28);
                    draw_copper_on_layer(&mut pix, &vp, project, pads, layer, 72);
                }
            } else {
                for &layer in &inner_layers {
                    draw_fills_on_layer(&mut pix, &vp, project, layer, 78);
                }
                for &layer in &inner_layers {
                    draw_copper_on_layer(&mut pix, &vp, project, pads, layer, 240);
                }
            }
            // Ring every single via prominently so via-spam jumps out immediately!
            for v in &project.vias {
                let (vx, vy) = vp.pt(v.position_mm());
                let r_pad = vp.px(0.5 * v.diameter_mm()).max(2.5);
                let r_ring = (r_pad + 4.5).max(6.5);
                fill_circle(
                    &mut pix,
                    vx,
                    vy,
                    r_pad,
                    Color::from_rgba8(255, 225, 70, 235),
                );
                stroke_circle(
                    &mut pix,
                    vx,
                    vy,
                    r_ring,
                    Color::from_rgba8(255, 70, 210, 235),
                    1.8,
                );
                let r_drill = vp.px(0.5 * v.drill_mm()).max(1.4);
                fill_circle(
                    &mut pix,
                    vx,
                    vy,
                    r_drill,
                    Color::from_rgba8(245, 245, 245, 255),
                );
            }
        }
        PanelMode::ZoomHighlightNet { highlight_net } => {
            for &layer in &ordered_layers {
                draw_fills_on_layer(&mut pix, &vp, project, layer, 42);
            }
            for &layer in &ordered_layers {
                draw_copper_on_layer(&mut pix, &vp, project, pads, layer, 150);
            }
            if let Some(net_id) = highlight_net {
                draw_highlighted_net(&mut pix, &vp, project, pads, *net_id, (255, 240, 55));
            }
            draw_drills(&mut pix, &vp, project, pads);
        }
        PanelMode::ZoomDiffPairOrHotspot {
            highlight_nets,
            draw_drc,
        } => {
            for &layer in &ordered_layers {
                draw_fills_on_layer(&mut pix, &vp, project, layer, 45);
            }
            for &layer in &ordered_layers {
                draw_copper_on_layer(&mut pix, &vp, project, pads, layer, 175);
            }
            for &net_id in highlight_nets {
                draw_highlighted_net(&mut pix, &vp, project, pads, net_id, (60, 245, 255));
            }
            draw_drills(&mut pix, &vp, project, pads);
            if *draw_drc {
                for &pt in drc_hotspots {
                    let (x, y) = vp.pt(pt);
                    stroke_circle(
                        &mut pix,
                        x,
                        y,
                        12.0,
                        Color::from_rgba8(255, 45, 120, 245),
                        2.4,
                    );
                    stroke_line(
                        &mut pix,
                        x - 16.0,
                        y,
                        x + 16.0,
                        y,
                        Color::from_rgba8(255, 45, 120, 220),
                        1.4,
                    );
                    stroke_line(
                        &mut pix,
                        x,
                        y - 16.0,
                        x,
                        y + 16.0,
                        Color::from_rgba8(255, 45, 120, 220),
                        1.4,
                    );
                }
            }
        }
    }

    if let Some(ann) = som {
        draw_mm_ruler_skia(&mut pix, &vp, bounds);
        let mut placed_pills: Vec<(f32, f32, f32, f32)> = Vec::new();
        match &mode {
            PanelMode::Overview { .. } => {
                for vb in &ann.vias {
                    let (vx, vy) = vp.pt(vb.pos_mm);
                    let border = match vb.stitched {
                        Some(true) => Color::from_rgba8(80, 225, 255, 255),
                        Some(false) => Color::from_rgba8(255, 80, 170, 255),
                        None => Color::from_rgba8(200, 180, 110, 255),
                    };
                    stroke_circle(&mut pix, vx, vy, 5.5, border, 1.6);
                    draw_som_pill_skia(&mut pix, vx, vy, &vb.label, border, 1, &mut placed_pills);
                }
                for nb in &ann.nets {
                    let (nx, ny) = vp.pt(nb.midpoint_mm);
                    let border = if nb.is_open || nb.has_drc {
                        Color::from_rgba8(255, 72, 108, 255)
                    } else if nb.is_diff_pair || nb.is_critical {
                        Color::from_rgba8(64, 232, 255, 255)
                    } else {
                        Color::from_rgba8(255, 212, 56, 255)
                    };
                    fill_circle(&mut pix, nx, ny, 3.0, border);
                    draw_som_pill_skia(&mut pix, nx, ny, &nb.label, border, 1, &mut placed_pills);
                }
            }
            PanelMode::SingleLayer(layer) => {
                for nb in &ann.nets {
                    if !nb.layers.contains(layer) {
                        continue;
                    }
                    let (nx, ny) = vp.pt(nb.midpoint_mm);
                    let border = if nb.is_open || nb.has_drc {
                        Color::from_rgba8(255, 72, 108, 255)
                    } else if nb.is_diff_pair || nb.is_critical {
                        Color::from_rgba8(64, 232, 255, 255)
                    } else {
                        Color::from_rgba8(255, 212, 56, 255)
                    };
                    fill_circle(&mut pix, nx, ny, 2.8, border);
                    draw_som_pill_skia(&mut pix, nx, ny, &nb.label, border, 1, &mut placed_pills);
                }
            }
            PanelMode::InnerAndVias => {
                for vb in &ann.vias {
                    let (vx, vy) = vp.pt(vb.pos_mm);
                    let border = match vb.stitched {
                        Some(true) => Color::from_rgba8(80, 225, 255, 255),
                        Some(false) => Color::from_rgba8(255, 80, 170, 255),
                        None => Color::from_rgba8(200, 180, 110, 255),
                    };
                    stroke_circle(&mut pix, vx, vy, 7.5, border, 2.0);
                    draw_som_pill_skia(&mut pix, vx, vy, &vb.label, border, 1, &mut placed_pills);
                }
            }
            PanelMode::ZoomHighlightNet { .. } | PanelMode::ZoomDiffPairOrHotspot { .. } => {}
        }
    }

    Ok(pix)
}

fn draw_mm_grid_skia(pix: &mut Pixmap, vp: &Viewport, bounds: Bounds) {
    let grid_col = Color::from_rgba8(255, 255, 255, 24);
    let mut x = (bounds.min[0] / 5.0).ceil() * 5.0;
    while x <= bounds.max[0] + 1e-6 {
        let (px, py0) = vp.pt([x, bounds.min[1]]);
        let (_, py1) = vp.pt([x, bounds.max[1]]);
        stroke_line(pix, px, py0, px, py1, grid_col, 1.0);
        x += 5.0;
    }
    let mut y = (bounds.min[1] / 5.0).ceil() * 5.0;
    while y <= bounds.max[1] + 1e-6 {
        let (px0, py) = vp.pt([bounds.min[0], y]);
        let (px1, _) = vp.pt([bounds.max[0], y]);
        stroke_line(pix, px0, py, px1, py, grid_col, 1.0);
        y += 5.0;
    }
}

fn draw_mm_ruler_skia(pix: &mut Pixmap, vp: &Viewport, bounds: Bounds) {
    let bw = (bounds.max[0] - bounds.min[0]).max(1.0);
    let bh = (bounds.max[1] - bounds.min[1]).max(1.0);
    let step = if bw.max(bh) <= 32.0 {
        5.0
    } else if bw.max(bh) <= 140.0 {
        10.0
    } else {
        20.0
    };
    let tick_col = Color::from_rgba8(185, 196, 210, 220);
    let text_rgb = (205, 214, 226);

    // Bottom X edge ruler
    let (bx0, by_bot) = vp.pt([bounds.min[0], bounds.min[1]]);
    let (bx1, _) = vp.pt([bounds.max[0], bounds.min[1]]);
    let ry = by_bot + 5.0;
    stroke_line(pix, bx0, ry, bx1, ry, tick_col, 1.0);
    let mut x = (bounds.min[0] / step).ceil() * step;
    while x <= bounds.max[0] + 1e-6 {
        let (px, _) = vp.pt([x, bounds.min[1]]);
        stroke_line(pix, px, ry, px, ry + 4.0, tick_col, 1.2);
        let lbl = format!("{}", x.round() as i64);
        let tw = (lbl.len() as i32) * 6;
        draw_text(
            pix,
            (px as i32) - tw / 2,
            (ry as i32) + 6,
            &lbl,
            1,
            text_rgb,
        );
        x += step;
    }
    draw_text(
        pix,
        (bx1 as i32) + 6,
        (ry as i32) + 2,
        "MM",
        1,
        (145, 158, 174),
    );

    // Left Y edge ruler
    let (_, by_top) = vp.pt([bounds.min[0], bounds.max[1]]);
    let rx = bx0 - 5.0;
    stroke_line(pix, rx, by_bot, rx, by_top, tick_col, 1.0);
    let mut y = (bounds.min[1] / step).ceil() * step;
    while y <= bounds.max[1] + 1e-6 {
        let (_, py) = vp.pt([bounds.min[0], y]);
        stroke_line(pix, rx - 4.0, py, rx, py, tick_col, 1.2);
        let lbl = format!("{}", y.round() as i64);
        let tw = (lbl.len() as i32) * 6;
        draw_text(
            pix,
            (rx as i32) - tw - 6,
            (py as i32) - 3,
            &lbl,
            1,
            text_rgb,
        );
        y += step;
    }
}

fn draw_som_pill_skia(
    pix: &mut Pixmap,
    target_x: f32,
    target_y: f32,
    label: &str,
    border: Color,
    scale: i32,
    placed: &mut Vec<(f32, f32, f32, f32)>,
) {
    let pad_x = 4.0;
    let pad_y = 3.0;
    let text_w = (label.chars().count() as f32) * 6.0 * (scale as f32);
    let text_h = 7.0 * (scale as f32);
    let pill_w = text_w + 2.0 * pad_x;
    let pill_h = text_h + 2.0 * pad_y;
    let max_x = (pix.width() as f32 - pill_w - 4.0).max(4.0);
    let max_y = (pix.height() as f32 - pill_h - 4.0).max(4.0);

    // Short-nudge adjacent offsets first (N, S, E, W, diagonals, then outer
    // ring) before falling back to `(0.0, 0.0)`, keeping badges right beside
    // vias/bends instead of covering them.
    let nudge_y = (0.5 * pill_h + 6.0).max(12.0);
    let nudge_x = (0.5 * pill_w + 6.0).max(12.0);
    let diag_x = (0.5 * pill_w + 4.0).max(11.0);
    let diag_y = (0.5 * pill_h + 4.0).max(11.0);
    let offsets: [(f32, f32); 13] = [
        (0.0, -nudge_y),
        (0.0, nudge_y),
        (nudge_x, 0.0),
        (-nudge_x, 0.0),
        (diag_x, -diag_y),
        (-diag_x, -diag_y),
        (diag_x, diag_y),
        (-diag_x, diag_y),
        (0.0, -(pill_h + 10.0)),
        (0.0, pill_h + 10.0),
        (pill_w + 10.0, 0.0),
        (-(pill_w + 10.0), 0.0),
        (0.0, 0.0),
    ];

    let mut chosen = (
        (target_x - 0.5 * pill_w).clamp(4.0, max_x),
        (target_y - 0.5 * pill_h).clamp(4.0, max_y),
    );
    for (ox, oy) in offsets {
        let cx = (target_x - 0.5 * pill_w + ox).clamp(4.0, max_x);
        let cy = (target_y - 0.5 * pill_h + oy).clamp(4.0, max_y);
        let collides = placed.iter().any(|&(px, py, pw, ph)| {
            cx < px + pw + 2.0
                && cx + pill_w + 2.0 > px
                && cy < py + ph + 2.0
                && cy + pill_h + 2.0 > py
        });
        if !collides {
            chosen = (cx, cy);
            break;
        }
    }

    let (x, y) = chosen;
    let anchor_x = target_x.clamp(x, x + pill_w);
    let anchor_y = target_y.clamp(y, y + pill_h);
    if (anchor_x - target_x).hypot(anchor_y - target_y) > 1.5 {
        stroke_line(pix, target_x, target_y, anchor_x, anchor_y, border, 1.0);
    }

    fill_rect(
        pix,
        x,
        y,
        pill_w,
        pill_h,
        Color::from_rgba8(10, 12, 16, 165),
    );
    stroke_line(pix, x, y, x + pill_w, y, border, 1.0);
    stroke_line(pix, x + pill_w, y, x + pill_w, y + pill_h, border, 1.0);
    stroke_line(pix, x + pill_w, y + pill_h, x, y + pill_h, border, 1.0);
    stroke_line(pix, x, y + pill_h, x, y, border, 1.0);
    draw_text(
        pix,
        (x + pad_x) as i32,
        (y + pad_y) as i32,
        label,
        scale,
        (255, 255, 255),
    );
    placed.push((x, y, pill_w, pill_h));
}

fn draw_fills_on_layer(
    pix: &mut Pixmap,
    vp: &Viewport,
    project: &Project,
    layer: CopperLayer,
    alpha: u8,
) {
    let (r, g, b) = layer_rgb(layer);
    let col = Color::from_rgba8(r, g, b, alpha);
    for fill in &project.fills {
        if fill.layer != layer {
            continue;
        }
        if let Some(ref computed) = fill.computed {
            for region in &computed.regions {
                let outer = region.outer_mm();
                let holes = region.holes_mm();
                fill_polygon_with_holes(pix, vp, &outer, &holes, col);
            }
        } else {
            // Uncomputed fill fallback: draw outline very softly.
            let outline = match fill.region {
                FillRegion::Board => project.board().outer.flatten(0.25),
                FillRegion::Drawn => fill.outline.flatten(0.25),
            };
            stroke_closed_ring(
                pix,
                vp,
                &outline,
                Color::from_rgba8(r, g, b, alpha / 2),
                1.0,
            );
        }
    }
}

fn draw_copper_on_layer(
    pix: &mut Pixmap,
    vp: &Viewport,
    project: &Project,
    pads: &[PlacedPad],
    layer: CopperLayer,
    alpha: u8,
) {
    let (r, g, b) = layer_rgb(layer);
    let col = Color::from_rgba8(r, g, b, alpha);
    let layers = project.stackup.layers();

    // Pads on this layer
    for p in pads {
        if !p.on_copper(layer) {
            continue;
        }
        let ring = p.outline().flatten(0.05);
        if ring.len() >= 3 {
            fill_polygon_with_holes(pix, vp, &ring, &[], col);
        }
    }

    // Tracks on this layer
    let mut paint = Paint::default();
    paint.set_color(col);
    paint.anti_alias = true;

    for t in &project.tracks {
        if t.layer != layer {
            continue;
        }
        let (x0, y0) = vp.pt(t.start_mm());
        let (x1, y1) = vp.pt(t.end_mm());
        let mut pb = PathBuilder::new();
        pb.move_to(x0, y0);
        pb.line_to(x1, y1);
        if let Some(path) = pb.finish() {
            let stroke = Stroke {
                width: vp.px(t.width_mm()).max(1.2),
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Stroke::default()
            };
            pix.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }

    // Via annular pads on this layer
    let via_col = Color::from_rgba8(
        r.saturating_add(20),
        g.saturating_add(20),
        b.saturating_add(20),
        alpha,
    );
    for v in &project.vias {
        if !v.on(layer, &layers) {
            continue;
        }
        let (vx, vy) = vp.pt(v.position_mm());
        let rad = vp.px(0.5 * v.diameter_mm()).max(1.6);
        fill_circle(pix, vx, vy, rad, via_col);
    }
}

fn draw_highlighted_net(
    pix: &mut Pixmap,
    vp: &Viewport,
    project: &Project,
    pads: &[PlacedPad],
    net_id: Id,
    rgb: (u8, u8, u8),
) {
    let halo = Color::from_rgba8(rgb.0, rgb.1, rgb.2, 235);
    let mut paint = Paint::default();
    paint.set_color(halo);
    paint.anti_alias = true;

    for t in &project.tracks {
        if t.net != net_id {
            continue;
        }
        let (x0, y0) = vp.pt(t.start_mm());
        let (x1, y1) = vp.pt(t.end_mm());
        let width_px = vp.px(t.width_mm());
        let mut pb = PathBuilder::new();
        pb.move_to(x0, y0);
        pb.line_to(x1, y1);
        if let Some(path) = pb.finish() {
            let stroke = Stroke {
                width: (width_px + 3.0).max(3.6),
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Stroke::default()
            };
            pix.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
        // Re-stroke core track in its layer color so layer transitions stay legible!
        let (lr, lg, lb) = layer_rgb(t.layer);
        let mut inner_paint = Paint::default();
        inner_paint.set_color(Color::from_rgba8(lr, lg, lb, 255));
        inner_paint.anti_alias = true;
        let mut pb2 = PathBuilder::new();
        pb2.move_to(x0, y0);
        pb2.line_to(x1, y1);
        if let Some(path2) = pb2.finish() {
            let stroke2 = Stroke {
                width: width_px.max(1.5),
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Stroke::default()
            };
            pix.stroke_path(&path2, &inner_paint, &stroke2, Transform::identity(), None);
        }
    }

    for p in pads {
        if p.net != Some(net_id) {
            continue;
        }
        let ring = p.outline().flatten(0.05);
        if ring.len() >= 3 {
            stroke_closed_ring(pix, vp, &ring, halo, 2.2);
        }
    }

    for v in &project.vias {
        if v.net != net_id {
            continue;
        }
        let (vx, vy) = vp.pt(v.position_mm());
        let rad = (vp.px(0.5 * v.diameter_mm()) + 3.5).max(5.5);
        stroke_circle(pix, vx, vy, rad, halo, 2.2);
    }
}

fn draw_silkscreen(pix: &mut Pixmap, vp: &Viewport, graphics: &[PlacedGraphic], alpha: u8) {
    let col = Color::from_rgba8(195, 202, 195, alpha);
    let mut paint = Paint::default();
    paint.set_color(col);
    paint.anti_alias = true;

    for g in graphics {
        if !matches!(g.layer, BoardDrawing::Silkscreen(_)) {
            continue;
        }
        let PlacedItem::Shape { shape, width, .. } = &g.item else {
            continue;
        };
        let pts = shape.flatten(0.15);
        if pts.len() < 2 {
            continue;
        }
        let mut pb = PathBuilder::new();
        let (x0, y0) = vp.pt(pts[0]);
        pb.move_to(x0, y0);
        for &p in pts.iter().skip(1) {
            let (x, y) = vp.pt(p);
            pb.line_to(x, y);
        }
        if matches!(
            shape,
            Shape::Rect { .. } | Shape::Circle { .. } | Shape::Polygon { .. }
        ) {
            pb.close();
        }
        if let Some(path) = pb.finish() {
            let stroke = Stroke {
                width: vp.px(*width).clamp(0.7, 1.8),
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Stroke::default()
            };
            pix.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }
}

fn draw_drills(pix: &mut Pixmap, vp: &Viewport, project: &Project, pads: &[PlacedPad]) {
    let drill_col = Color::from_rgba8(242, 242, 242, 255);
    for v in &project.vias {
        let (vx, vy) = vp.pt(v.position_mm());
        let rad = vp.px(0.5 * v.drill_mm()).max(1.0);
        fill_circle(pix, vx, vy, rad, drill_col);
    }
    for p in pads {
        for hole in p.holes() {
            let ring = hole.shape.flatten(0.05);
            if ring.len() >= 3 {
                fill_polygon_with_holes(pix, vp, &ring, &[], drill_col);
            }
        }
    }
    for mh in &project.board().holes {
        let (hx, hy) = vp.pt(mh.at_mm());
        let rad = vp.px(0.5 * mh.drill_mm()).max(1.5);
        fill_circle(pix, hx, hy, rad, drill_col);
    }
}

fn choose_zoom1(
    project: &Project,
    eval: &EvaluatedBoard,
    full_bounds: Bounds,
) -> (Bounds, String, Option<Id>) {
    if let Some(net_id) = eval.worst_offender_net_id {
        let mut pts = Vec::new();
        for t in &project.tracks {
            if t.net == net_id {
                pts.push(t.start_mm());
                pts.push(t.end_mm());
            }
        }
        for v in &project.vias {
            if v.net == net_id {
                pts.push(v.position_mm());
            }
        }
        if let Some(b) = bounds_of_points(&pts) {
            let zoomed = expand_and_clamp_zoom(b, full_bounds, 2.5, 8.0);
            let label = if let Some(ref w) = eval.report.worst_detour_net
                && w.net_id == net_id
            {
                format!(
                    "WORST DETOUR {} ({:.2}x, {}v)",
                    w.net_name, w.detour_ratio, w.vias
                )
            } else if let Some(ref w) = eval.report.worst_via_net
                && w.net_id == net_id
            {
                format!(
                    "VIA HOTSPOT {} ({}v, {:.2}x)",
                    w.net_name, w.vias, w.detour_ratio
                )
            } else {
                format!("OFFENDER NET {net_id}")
            };
            return (zoomed, label, Some(net_id));
        }
    }
    let dense = densest_third_bounds(project, full_bounds);
    (dense, "DENSEST REGION (3X)".into(), None)
}

fn choose_zoom2(
    project: &Project,
    eval: &EvaluatedBoard,
    pads: &[PlacedPad],
    full_bounds: Bounds,
) -> (Bounds, String, PanelMode) {
    // Priority 1: DRC error hotspot cluster
    if !eval.drc_hotspots.is_empty() {
        let center = densest_point_cluster(&eval.drc_hotspots);
        let bw = (full_bounds.max[0] - full_bounds.min[0]).max(10.0);
        let bh = (full_bounds.max[1] - full_bounds.min[1]).max(10.0);
        let half_w = (bw / 6.0).clamp(4.0, 18.0);
        let half_h = (bh / 6.0).clamp(4.0, 14.0);
        let b = clamp_bounds(
            Bounds {
                min: [center[0] - half_w, center[1] - half_h],
                max: [center[0] + half_w, center[1] + half_h],
            },
            full_bounds,
        );
        return (
            b,
            format!("DRC ERROR HOTSPOT ({} ERR)", eval.report.drc_errors),
            PanelMode::ZoomDiffPairOrHotspot {
                highlight_nets: eval.diff_pair_net_ids.clone(),
                draw_drc: true,
            },
        );
    }

    // Priority 2: Diff-pair corridor zoom
    if !eval.diff_pair_net_ids.is_empty() {
        let mut pts = Vec::new();
        for t in &project.tracks {
            if eval.diff_pair_net_ids.contains(&t.net) {
                pts.push(t.start_mm());
                pts.push(t.end_mm());
            }
        }
        if let Some(b) = bounds_of_points(&pts) {
            let zoomed = expand_and_clamp_zoom(b, full_bounds, 2.0, 8.0);
            return (
                zoomed,
                format!("DIFF PAIRS ({} PAIRS)", eval.report.diff_pair_count),
                PanelMode::ZoomDiffPairOrHotspot {
                    highlight_nets: eval.diff_pair_net_ids.clone(),
                    draw_drc: false,
                },
            );
        }
    }

    // Priority 3: Densest IC breakout (component with the most pads)
    let mut pads_per_inst: BTreeMap<Id, Vec<Point>> = BTreeMap::new();
    for p in pads {
        pads_per_inst
            .entry(p.instance)
            .or_default()
            .push(p.center());
    }
    if let Some((&inst_id, pts)) = pads_per_inst
        .iter()
        .max_by_key(|(_, pts)| pts.len())
        .filter(|(_, pts)| pts.len() >= 6)
        && let Some(b) = bounds_of_points(pts)
    {
        let des = project
            .instance(inst_id)
            .map(|i| i.designator.clone())
            .unwrap_or_else(|| format!("U{inst_id}"));
        let zoomed = expand_and_clamp_zoom(b, full_bounds, 3.0, 10.0);
        return (
            zoomed,
            format!("DENSEST IC BREAKOUT {des} ({} PADS)", pts.len()),
            PanelMode::ZoomDiffPairOrHotspot {
                highlight_nets: BTreeSet::new(),
                draw_drc: false,
            },
        );
    }

    // Fallback: densest third of copper
    let dense = densest_third_bounds(project, full_bounds);
    (
        dense,
        "DENSEST COPPER BREAKOUT (3X)".into(),
        PanelMode::ZoomDiffPairOrHotspot {
            highlight_nets: BTreeSet::new(),
            draw_drc: false,
        },
    )
}

fn densest_point_cluster(points: &[Point]) -> Point {
    let mut best_pt = points[0];
    let mut best_score = 0usize;
    for &p in points {
        let score = points.iter().filter(|&&q| seg_len(p, q) <= 10.0).count();
        if score > best_score {
            best_score = score;
            best_pt = p;
        }
    }
    best_pt
}

fn densest_third_bounds(project: &Project, full: Bounds) -> Bounds {
    let bw = (full.max[0] - full.min[0]).max(1.0);
    let bh = (full.max[1] - full.min[1]).max(1.0);
    const GRID: usize = 18;
    let mut cells = [[0u32; GRID]; GRID];
    let mut bump = |p: Point, w: u32| {
        let gx = (((p[0] - full.min[0]) / bw) * (GRID as f64))
            .floor()
            .clamp(0.0, (GRID - 1) as f64) as usize;
        let gy = (((p[1] - full.min[1]) / bh) * (GRID as f64))
            .floor()
            .clamp(0.0, (GRID - 1) as f64) as usize;
        cells[gy][gx] = cells[gy][gx].saturating_add(w);
    };
    for t in &project.tracks {
        let s = t.start_mm();
        let e = t.end_mm();
        bump(s, 1);
        bump(e, 1);
        bump([0.5 * (s[0] + e[0]), 0.5 * (s[1] + e[1])], 1);
    }
    for v in &project.vias {
        bump(v.position_mm(), 3);
    }
    let win = GRID / 3;
    let mut best = (0usize, 0usize, 0u32);
    for r0 in 0..=(GRID - win) {
        for c0 in 0..=(GRID - win) {
            let mut sum = 0u32;
            for row in &cells[r0..(r0 + win)] {
                for &val in &row[c0..(c0 + win)] {
                    sum = sum.saturating_add(val);
                }
            }
            if sum > best.2 {
                best = (c0, r0, sum);
            }
        }
    }
    let cell_w = bw / (GRID as f64);
    let cell_h = bh / (GRID as f64);
    Bounds {
        min: [
            full.min[0] + (best.0 as f64) * cell_w,
            full.min[1] + (best.1 as f64) * cell_h,
        ],
        max: [
            full.min[0] + ((best.0 + win) as f64) * cell_w,
            full.min[1] + ((best.1 + win) as f64) * cell_h,
        ],
    }
}

fn expand_and_clamp_zoom(b: Bounds, full: Bounds, pad: f64, min_span: f64) -> Bounds {
    let cx = 0.5 * (b.min[0] + b.max[0]);
    let cy = 0.5 * (b.min[1] + b.max[1]);
    let half_w = (0.5 * (b.max[0] - b.min[0]) + pad).max(0.5 * min_span);
    let half_h = (0.5 * (b.max[1] - b.min[1]) + pad).max(0.5 * min_span);
    clamp_bounds(
        Bounds {
            min: [cx - half_w, cy - half_h],
            max: [cx + half_w, cy + half_h],
        },
        full,
    )
}

fn clamp_bounds(b: Bounds, full: Bounds) -> Bounds {
    let fw = full.max[0] - full.min[0];
    let fh = full.max[1] - full.min[1];
    let w = (b.max[0] - b.min[0]).min(fw);
    let h = (b.max[1] - b.min[1]).min(fh);
    let min_x = b.min[0].clamp(full.min[0], (full.max[0] - w).max(full.min[0]));
    let min_y = b.min[1].clamp(full.min[1], (full.max[1] - h).max(full.min[1]));
    Bounds {
        min: [min_x, min_y],
        max: [min_x + w, min_y + h],
    }
}

// ---------------------------------------------------------------------------
// Low-level tiny-skia drawing helpers + built-in 5×7 bitmap ASCII font
// ---------------------------------------------------------------------------

fn fill_polygon_with_holes(
    pix: &mut Pixmap,
    vp: &Viewport,
    outer: &[Point],
    holes: &[Vec<Point>],
    color: Color,
) {
    if outer.len() < 3 {
        return;
    }
    let mut pb = PathBuilder::new();
    let (x0, y0) = vp.pt(outer[0]);
    pb.move_to(x0, y0);
    for &p in outer.iter().skip(1) {
        let (x, y) = vp.pt(p);
        pb.line_to(x, y);
    }
    pb.close();

    for hole in holes {
        if hole.len() < 3 {
            continue;
        }
        let (hx0, hy0) = vp.pt(hole[0]);
        pb.move_to(hx0, hy0);
        for &p in hole.iter().skip(1) {
            let (hx, hy) = vp.pt(p);
            pb.line_to(hx, hy);
        }
        pb.close();
    }

    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        pix.fill_path(
            &path,
            &paint,
            FillRule::EvenOdd,
            Transform::identity(),
            None,
        );
    }
}

fn stroke_closed_ring(pix: &mut Pixmap, vp: &Viewport, ring: &[Point], color: Color, width: f32) {
    if ring.len() < 3 {
        return;
    }
    let mut pb = PathBuilder::new();
    let (x0, y0) = vp.pt(ring[0]);
    pb.move_to(x0, y0);
    for &p in ring.iter().skip(1) {
        let (x, y) = vp.pt(p);
        pb.line_to(x, y);
    }
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        let stroke = Stroke {
            width,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pix.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn draw_bounds_box(pix: &mut Pixmap, vp: &Viewport, b: Bounds, color: Color, width: f32) {
    let ring = [
        [b.min[0], b.min[1]],
        [b.max[0], b.min[1]],
        [b.max[0], b.max[1]],
        [b.min[0], b.max[1]],
    ];
    stroke_closed_ring(pix, vp, &ring, color, width);
}

fn fill_circle(pix: &mut Pixmap, cx: f32, cy: f32, r: f32, color: Color) {
    if let Some(path) = PathBuilder::from_circle(cx, cy, r.max(0.5)) {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        pix.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
}

fn stroke_circle(pix: &mut Pixmap, cx: f32, cy: f32, r: f32, color: Color, width: f32) {
    if let Some(path) = PathBuilder::from_circle(cx, cy, r.max(0.5)) {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        let stroke = Stroke {
            width,
            ..Stroke::default()
        };
        pix.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn stroke_line(pix: &mut Pixmap, x0: f32, y0: f32, x1: f32, y1: f32, color: Color, width: f32) {
    let mut pb = PathBuilder::new();
    pb.move_to(x0, y0);
    pb.line_to(x1, y1);
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        let stroke = Stroke {
            width,
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        pix.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn fill_rect(pix: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, color: Color) {
    if let Some(rect) = Rect::from_xywh(x, y, w, h) {
        let mut paint = Paint::default();
        paint.set_color(color);
        pix.fill_rect(rect, &paint, Transform::identity(), None);
    }
}

/// Crisp 5×7 pixel bitmap text renderer (zero external font files).
fn draw_text(pix: &mut Pixmap, x0: i32, y0: i32, text: &str, scale: i32, rgb: (u8, u8, u8)) {
    let color = Color::from_rgba8(rgb.0, rgb.1, rgb.2, 255);
    let mut paint = Paint::default();
    paint.set_color(color);
    let s = scale.max(1);
    let mut cursor_x = x0;
    for ch in text.chars() {
        let glyph = glyph_5x7(ch.to_ascii_uppercase());
        for (row, &bits) in glyph.iter().enumerate() {
            for col in 0..5 {
                if (bits >> (4 - col)) & 1 != 0 {
                    let px = cursor_x + col * s;
                    let py = y0 + (row as i32) * s;
                    if let Some(r) = Rect::from_xywh(px as f32, py as f32, s as f32, s as f32) {
                        pix.fill_rect(r, &paint, Transform::identity(), None);
                    }
                }
            }
        }
        cursor_x += 6 * s;
    }
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        'A' => [
            0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'B' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
        ],
        'C' => [
            0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110,
        ],
        'D' => [
            0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100,
        ],
        'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        'F' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'G' => [
            0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110,
        ],
        'H' => [
            0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'I' => [
            0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        'J' => [
            0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100,
        ],
        'K' => [
            0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001,
        ],
        'L' => [
            0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
        ],
        'M' => [
            0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
        ],
        'N' => [
            0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
        ],
        'O' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'P' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'Q' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101,
        ],
        'R' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
        ],
        'S' => [
            0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        'T' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'U' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'V' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
        ],
        'W' => [
            0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001,
        ],
        'X' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001,
        ],
        'Y' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'Z' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111,
        ],
        '0' => [
            0b01110, 0b10011, 0b10101, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ],
        '3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110,
        ],
        '.' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100,
        ],
        ',' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00100, 0b00100, 0b01000,
        ],
        ':' => [
            0b00000, 0b01100, 0b01100, 0b00000, 0b01100, 0b01100, 0b00000,
        ],
        '-' => [
            0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000,
        ],
        '+' => [
            0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000,
        ],
        '_' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111,
        ],
        '/' => [
            0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000,
        ],
        '(' => [
            0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010,
        ],
        ')' => [
            0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000,
        ],
        '[' => [
            0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110,
        ],
        ']' => [
            0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110,
        ],
        '|' => [
            0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        '=' => [
            0b00000, 0b00000, 0b11111, 0b00000, 0b11111, 0b00000, 0b00000,
        ],
        '%' => [
            0b11001, 0b11010, 0b00010, 0b00100, 0b01000, 0b01011, 0b10011,
        ],
        _ => [0; 7],
    }
}

// ---------------------------------------------------------------------------
// Console formatting & geometry math helpers
// ---------------------------------------------------------------------------

fn print_report(r: &RouteGradeReport, import_note: Option<&str>) {
    println!("=== route-grade: {} ===", r.board);
    if let Some(note) = import_note {
        println!("  {note}");
    }
    if r.pass {
        println!("  VERDICT: PASS (0 DRC errors, 0 open nets)");
    } else {
        println!("  VERDICT: FAIL ({})", r.fail_reasons.join(", "));
    }
    println!(
        "  Board: {:.1}x{:.1} mm ({:.1} mm²) | {}L | {} parts ({} unplaced) | {} pads | {} nets ({} multi-pad)",
        r.board_width_mm,
        r.board_height_mm,
        r.board_outline_area_mm2,
        r.copper_layers,
        r.components,
        r.unplaced_instances,
        r.pads_total,
        r.nets_total,
        r.total_multi_pad_nets
    );
    println!(
        "  Strict DRC: {} errors ({} rows), {} warnings | Open nets: {} ({} airwires, {:.1}% routed)",
        r.drc_errors,
        r.drc_error_rows,
        r.drc_warnings,
        r.open_nets,
        r.open_connections,
        r.routed_net_pct
    );
    if !r.drc_errors_by_code.is_empty() {
        let codes: Vec<String> = r
            .drc_errors_by_code
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        println!("  DRC breakdown: {}", codes.join(", "));
    }
    println!(
        "  Vias: {} total ({:.2}/net) | unnecessary_via_pairs={}",
        r.vias_total, r.vias_per_net, r.unnecessary_via_pairs
    );
    println!(
        "  Detour ratio (vs Manhattan MST): p50={:.3} p95={:.3} max={:.3}",
        r.detour_ratio_p50, r.detour_ratio_p95, r.detour_ratio_max
    );
    println!(
        "  Geometry: {} segs ({:.2}/conn) | micro_jog={} ({:.1}%) | bends/net={:.2} | non_45={} | acute={} | stubs={}",
        r.segments_total,
        r.segments_per_connection,
        r.micro_jog_count,
        r.micro_jog_pct,
        r.bends_per_net,
        r.non_45_segments,
        r.acute_angles,
        r.dangling_stubs
    );
    println!(
        "  High-speed/Planes: diff_pairs={} (uncoupled={}, skew={}, gap={}) | plane_stitch={:.1}% ({} pads) | inner_plane_cuts[info]={} ({:.1} mm)",
        r.diff_pair_count,
        r.diff_pair_uncoupled_violations,
        r.diff_pair_skew_violations,
        r.diff_pair_gap_violations,
        r.power_plane_short_stitch_pct,
        r.plane_net_pads,
        r.plane_signal_cut_segments,
        r.plane_signal_cut_mm
    );
    println!(
        "  Return-path ({}): weighted_penalty={:.2} | classes=[{}] | gaps=[{}] | splits=[{}] | unstitched_vias=[{}]",
        r.class_source,
        r.weighted_return_path_penalty,
        format_class_counts(&r.net_counts_by_class),
        format_gap_by_class(&r.ref_gap_crossings_by_class),
        format_class_counts(&r.ref_split_crossings_by_class),
        format_ref_changes_by_class(&r.unstitched_ref_changes_by_class),
    );
}

fn format_class_counts(map: &BTreeMap<SignalClass, usize>) -> String {
    if map.is_empty() {
        return "none".into();
    }
    map.iter()
        .map(|(sc, n)| format!("{}={n}", sc.as_str()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_gap_by_class(map: &BTreeMap<SignalClass, RefGapClassMetrics>) -> String {
    if map.is_empty() {
        return "none".into();
    }
    map.iter()
        .map(|(sc, m)| format!("{}={}({:.1}mm)", sc.as_str(), m.count, m.total_uncovered_mm))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_ref_changes_by_class(map: &BTreeMap<SignalClass, RefChangeClassMetrics>) -> String {
    if map.is_empty() {
        return "none".into();
    }
    map.iter()
        .map(|(sc, m)| {
            format!(
                "{}={}/{}",
                sc.as_str(),
                m.unstitched_count,
                m.total_ref_changes
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn critical_ref_summary(r: &RouteGradeReport) -> (usize, usize, usize) {
    let mut gaps = 0usize;
    let mut splits = 0usize;
    let mut unstitched = 0usize;
    for sc in [
        SignalClass::Rf,
        SignalClass::HighSpeedDiff,
        SignalClass::FastDigitalClock,
        SignalClass::SensitiveAnalog,
    ] {
        gaps += r.ref_gap_crossings_by_class.get(&sc).map_or(0, |m| m.count);
        splits += r
            .ref_split_crossings_by_class
            .get(&sc)
            .copied()
            .unwrap_or(0);
        unstitched += r
            .unstitched_ref_changes_by_class
            .get(&sc)
            .map_or(0, |m| m.unstitched_count);
    }
    (gaps, splits, unstitched)
}

/// Resolve signal classes for grading: use authoritative `classify_all_nets`
/// whenever the project carries explicit electrical/terminal metadata, else
/// fall back to transparent `benchmark_heuristic_classes` for unannotated
/// imported KiCad corpus boards.
fn resolve_grade_signal_classes(project: &Project) -> (BTreeMap<Id, SignalClass>, &'static str) {
    let core_classes = classify_all_nets(project);
    if has_explicit_signal_metadata(project, &core_classes) {
        (core_classes, "project_metadata")
    } else {
        (
            benchmark_heuristic_classes(project, &core_classes),
            "benchmark_heuristic",
        )
    }
}

fn has_explicit_signal_metadata(
    project: &Project,
    core_classes: &BTreeMap<Id, SignalClass>,
) -> bool {
    if core_classes
        .values()
        .any(|&c| !matches!(c, SignalClass::SlowDigital | SignalClass::PowerGround))
    {
        return true;
    }
    if !project.rules.net_profiles.is_empty()
        || !project.rules.diff_pairs.is_empty()
        || !project.rules.length_groups.is_empty()
        || project.rules.net_classes.iter().any(|c| {
            c.electrical.is_some()
                || c.signal.impedance.is_some()
                || c.signal.diff_impedance.is_some()
                || c.signal.needs_unbroken_reference
        })
    {
        return true;
    }
    project.instances.iter().any(|inst| {
        sparksmith_core::instances::resolve_terminal_electrical(&project.library, inst)
            .values()
            .any(|s| {
                s.is_analog
                    || s.interface.is_some()
                    || s.max_rate_khz.is_some()
                    || s.min_edge_ps.is_some()
            })
    })
}

/// Transparent benchmark-only net-name heuristic used ONLY inside `route-grade`
/// for unannotated imported KiCad corpus boards (never used in core CAD rules).
fn benchmark_heuristic_classes(
    project: &Project,
    core_classes: &BTreeMap<Id, SignalClass>,
) -> BTreeMap<Id, SignalClass> {
    let net_names_upper: BTreeSet<String> = project
        .nets
        .iter()
        .map(|n| n.name.trim().to_ascii_uppercase())
        .collect();
    let has_diff_partner = |upper: &str| -> bool {
        for (pos, neg) in [
            ("_P", "_N"),
            ("_DP", "_DM"),
            ("_D+", "_D-"),
            ("D+", "D-"),
            ("+", "-"),
        ] {
            if let Some(stem) = upper.strip_suffix(pos)
                && !stem.is_empty()
                && net_names_upper.contains(&format!("{stem}{neg}"))
            {
                return true;
            }
            if let Some(stem) = upper.strip_suffix(neg)
                && !stem.is_empty()
                && net_names_upper.contains(&format!("{stem}{pos}"))
            {
                return true;
            }
        }
        false
    };

    let mut out = BTreeMap::new();
    for net in &*project.nets {
        if core_classes.get(&net.id) == Some(&SignalClass::PowerGround) {
            out.insert(net.id, SignalClass::PowerGround);
            continue;
        }
        let upper = net.name.trim().to_ascii_uppercase();
        let tokens: Vec<&str> = upper
            .split(['_', '-', '.', '/', ' '])
            .filter(|t| !t.is_empty())
            .collect();
        let has_tok = |t: &str| tokens.contains(&t);
        let any_tok = |pred: &dyn Fn(&str) -> bool| tokens.iter().any(|t| pred(t));

        let class = if is_heuristic_rf(&upper, &tokens) {
            SignalClass::Rf
        } else if is_heuristic_analog(&upper, &tokens) {
            SignalClass::SensitiveAnalog
        } else if is_heuristic_power(&upper, &tokens) {
            SignalClass::PowerGround
        } else if has_diff_partner(&upper)
            || has_tok("DP")
            || has_tok("DM")
            || has_tok("CANH")
            || has_tok("CANL")
            || upper.contains("USB_D")
            || upper.contains("HDMI")
            || upper.contains("MIPI")
            || upper.contains("LVDS")
            || upper.contains("PCIE")
        {
            SignalClass::HighSpeedDiff
        } else if any_tok(&|t| {
            matches!(
                t,
                "CLK"
                    | "SCLK"
                    | "SCK"
                    | "MCLK"
                    | "BCLK"
                    | "LRCLK"
                    | "XTAL"
                    | "OSC"
                    | "HSE"
                    | "LSE"
                    | "MOSI"
                    | "MISO"
                    | "SPI"
                    | "QSPI"
                    | "SDIO"
                    | "SDMMC"
                    | "RMII"
                    | "RGMII"
                    | "SWDIO"
                    | "SWCLK"
                    | "SWO"
                    | "JTAG"
                    | "TDI"
                    | "TDO"
                    | "TMS"
                    | "TCK"
                    | "I2S"
                    | "SAI"
            ) || t.starts_with("SPI")
                || t.starts_with("QSPI")
                || t.starts_with("SDIO")
                || t.starts_with("ETH")
                || t.starts_with("CLK")
                || t.ends_with("CLK")
                || t.starts_with("XTAL")
        }) {
            SignalClass::FastDigitalClock
        } else {
            SignalClass::SlowDigital
        };
        out.insert(net.id, class);
    }
    out
}

fn is_heuristic_rf(upper: &str, tokens: &[&str]) -> bool {
    tokens.iter().any(|&t| {
        matches!(
            t,
            "RF" | "ANT" | "ANTENNA" | "COAX" | "RFIN" | "RFOUT" | "LORA"
        ) || t.starts_with("RF") && t.len() <= 5
    }) || upper.contains("ANTENNA")
        || upper.contains("RF_IN")
        || upper.contains("RF_OUT")
}

fn is_heuristic_analog(upper: &str, tokens: &[&str]) -> bool {
    tokens.iter().any(|&t| {
        matches!(
            t,
            "ADC"
                | "DAC"
                | "AIN"
                | "AOUT"
                | "VREF"
                | "AREF"
                | "VSENSE"
                | "ISENSE"
                | "CSENSE"
                | "SHUNT"
                | "THERM"
                | "NTC"
                | "OPAMP"
                | "MIC"
                | "AUDIO"
                | "ANALOG"
                | "ANA"
        ) || t.starts_with("ADC")
            || t.starts_with("DAC")
            || t.starts_with("AIN")
            || t.starts_with("VREF")
            || t.starts_with("AREF")
    }) || upper.contains("SENSE")
        || upper.contains("ANALOG")
}

fn is_heuristic_power(upper: &str, tokens: &[&str]) -> bool {
    if upper.starts_with('+')
        && upper.ends_with('V')
        && upper.len() <= 8
        && upper[1..upper.len() - 1]
            .chars()
            .all(|c| c.is_ascii_digit() || c == '.')
    {
        return true;
    }
    if matches!(
        upper,
        "GND"
            | "AGND"
            | "DGND"
            | "PGND"
            | "GNDA"
            | "GNDD"
            | "VSS"
            | "AVSS"
            | "DVSS"
            | "VCC"
            | "VDD"
            | "AVCC"
            | "AVDD"
            | "DVDD"
            | "VBUS"
            | "VBAT"
            | "VIN"
            | "VOUT"
            | "VMOT"
            | "VSYS"
            | "+3V3"
            | "+3.3V"
            | "3V3"
            | "3.3V"
            | "+5V"
            | "5V"
            | "+12V"
            | "12V"
            | "+1V8"
            | "1V8"
            | "+2V5"
            | "2V5"
            | "+24V"
            | "24V"
    ) {
        return true;
    }
    tokens.iter().any(|&t| {
        matches!(
            t,
            "GND"
                | "AGND"
                | "DGND"
                | "PGND"
                | "VSS"
                | "VCC"
                | "VDD"
                | "AVDD"
                | "DVDD"
                | "VBUS"
                | "VBAT"
                | "VIN"
                | "VOUT"
                | "VSYS"
                | "3V3"
                | "5V"
                | "12V"
                | "1V8"
        )
    })
}

fn print_comparison(c: &ComparisonReport) {
    println!("=== route-grade comparison: {} ===", c.board);
    if let Some(ref note) = c.import_note {
        println!("  {note}");
    }
    println!(
        "  SparkRoute headless: {:.0} ms | status={} | routed={}/{} | +{} tracks, +{} vias",
        c.reroute_ms,
        c.autoroute_summary.status,
        c.autoroute_summary.nets_routed,
        c.autoroute_summary.nets_total,
        c.autoroute_summary.tracks_added,
        c.autoroute_summary.vias_added
    );
    println!();
    println!("  Metric                          | Original     | Rerouted");
    println!("  --------------------------------+--------------+-------------");
    let o = &c.original;
    let r = &c.rerouted;
    println!(
        "  Verdict                         | {:<12} | {}",
        o.verdict, r.verdict
    );
    println!(
        "  DRC errors (strict)             | {:<12} | {}",
        o.drc_errors, r.drc_errors
    );
    println!(
        "  Open nets                       | {:<12} | {}",
        o.open_nets, r.open_nets
    );
    println!(
        "  Routed nets %                   | {:<11.1}% | {:.1}%",
        o.routed_net_pct, r.routed_net_pct
    );
    println!(
        "  Vias total                      | {:<12} | {}",
        o.vias_total, r.vias_total
    );
    println!(
        "  Unnecessary via pairs           | {:<12} | {}",
        o.unnecessary_via_pairs, r.unnecessary_via_pairs
    );
    println!(
        "  Detour p50 / p95 / max          | {:.2}/{:.2}/{:.2} | {:.2}/{:.2}/{:.2}",
        o.detour_ratio_p50,
        o.detour_ratio_p95,
        o.detour_ratio_max,
        r.detour_ratio_p50,
        r.detour_ratio_p95,
        r.detour_ratio_max
    );
    println!(
        "  Micro-jog % (<0.8mm non-pad)    | {:<11.1}% | {:.1}%",
        o.micro_jog_pct, r.micro_jog_pct
    );
    println!(
        "  Bends / net                     | {:<12.2} | {:.2}",
        o.bends_per_net, r.bends_per_net
    );
    println!(
        "  Non-45° segments                | {:<12} | {}",
        o.non_45_segments, r.non_45_segments
    );
    println!(
        "  Acute angles                    | {:<12} | {}",
        o.acute_angles, r.acute_angles
    );
    println!(
        "  Dangling stubs                  | {:<12} | {}",
        o.dangling_stubs, r.dangling_stubs
    );
    println!(
        "  Diff-pair uncoupled / skew      | {:<5} / {:<4} | {} / {}",
        o.diff_pair_uncoupled_violations,
        o.diff_pair_skew_violations,
        r.diff_pair_uncoupled_violations,
        r.diff_pair_skew_violations
    );
    println!(
        "  Power plane short-stitch %      | {:<11.1}% | {:.1}%",
        o.power_plane_short_stitch_pct, r.power_plane_short_stitch_pct
    );
    println!(
        "  Return-path penalty ({:<9}) | {:<12.2} | {:.2}",
        if r.class_source == "project_metadata" {
            "meta"
        } else {
            "heuristic"
        },
        o.weighted_return_path_penalty,
        r.weighted_return_path_penalty
    );
    let (og, os, ou) = critical_ref_summary(o);
    let (rg, rs, ru) = critical_ref_summary(r);
    println!(
        "  Critical gap/split/unstitched   | {:<3}/{:<3}/{:<4} | {}/{}/{}",
        og, os, ou, rg, rs, ru
    );
    println!(
        "  Inner plane cuts [info] (mm)    | {:<5} ({:.1}) | {} ({:.1})",
        o.plane_signal_cut_segments,
        o.plane_signal_cut_mm,
        r.plane_signal_cut_segments,
        r.plane_signal_cut_mm
    );
}

fn board_outer_bounds(project: &Project) -> Bounds {
    let ring = project.board().outer.flatten(0.25);
    let [bw, bh] = project.board_size.to_mm_f64();
    bounds_of_points(&ring).unwrap_or(Bounds {
        min: [0.0, 0.0],
        max: [bw.max(1.0), bh.max(1.0)],
    })
}

fn bounds_of_points(pts: &[Point]) -> Option<Bounds> {
    let first = *pts.first()?;
    let mut min = first;
    let mut max = first;
    for &p in pts.iter().skip(1) {
        min[0] = min[0].min(p[0]);
        min[1] = min[1].min(p[1]);
        max[0] = max[0].max(p[0]);
        max[1] = max[1].max(p[1]);
    }
    Some(Bounds { min, max })
}

fn polygon_area(ring: &[Point]) -> f64 {
    if ring.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0;
    for i in 0..ring.len() {
        let a = ring[i];
        let b = ring[(i + 1) % ring.len()];
        sum += a[0] * b[1] - b[0] * a[1];
    }
    0.5 * sum.abs()
}

fn snap_pt(p: Point) -> (i64, i64) {
    (
        (p[0] * 1000.0).round() as i64,
        (p[1] * 1000.0).round() as i64,
    )
}

fn unsnap_pt(p: (i64, i64)) -> Point {
    [(p.0 as f64) * 1e-3, (p.1 as f64) * 1e-3]
}

fn seg_len(a: Point, b: Point) -> f64 {
    (b[0] - a[0]).hypot(b[1] - a[1])
}

fn seg_to_seg_dist(a0: Point, a1: Point, b0: Point, b1: Point) -> f64 {
    if segments_intersect(a0, a1, b0, b1) {
        return 0.0;
    }
    segment_distance(a0, b0, b1)
        .min(segment_distance(a1, b0, b1))
        .min(segment_distance(b0, a0, a1))
        .min(segment_distance(b1, a0, a1))
}

fn segments_intersect(a0: Point, a1: Point, b0: Point, b1: Point) -> bool {
    let orient = |p: Point, q: Point, r: Point| -> f64 {
        (q[0] - p[0]) * (r[1] - p[1]) - (q[1] - p[1]) * (r[0] - p[0])
    };
    let o1 = orient(a0, a1, b0);
    let o2 = orient(a0, a1, b1);
    let o3 = orient(b0, b1, a0);
    let o4 = orient(b0, b1, a1);
    (o1 * o2 < 0.0) && (o3 * o4 < 0.0)
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars && max_chars > 3 {
        out.truncate(out.len().saturating_sub(3));
        out.push_str("...");
    }
    out
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::layout::autoroute::synth::{
        DifficultyGrade, StackupKind, SynthBoardConfig, generate_synth_board,
    };
    use sparksmith_core::model::{Track, Via, ViaFill, ViaSpan, ViaTenting};
    use sparksmith_core::units::{Nm, PointNm};

    fn pt_nm(p: Point) -> Result<PointNm> {
        Ok(PointNm::from_mm_f64_rounded(p)?)
    }

    fn nm_mm(mm: f64) -> Result<Nm> {
        Ok(Nm::from_mm_f64_rounded(mm)?)
    }

    fn make_base_board(stackup: StackupKind) -> Result<Project> {
        let mut p = generate_synth_board(SynthBoardConfig {
            seed: 42,
            stackup,
            difficulty: DifficultyGrade::Easy,
        })?;
        p.tracks.clear();
        p.vias.clear();
        recompute_stale_fills(&mut p);
        Ok(p)
    }

    #[test]
    fn open_unrouted_board_triggers_hard_fail_gate() -> Result<()> {
        let project = make_base_board(StackupKind::TwoLayer)?;
        let report = grade_project(&project, "unrouted-2l");
        assert!(!report.pass, "unrouted board must fail hard gate");
        assert_eq!(report.verdict, "FAIL");
        assert!(report.open_nets > 0);
        assert!(report.routed_net_pct < 100.0);
        Ok(())
    }

    #[test]
    fn geometry_metrics_catch_micro_jogs_non_45_acute_and_unnecessary_vias() -> Result<()> {
        let mut project = make_base_board(StackupKind::TwoLayer)?;
        let graph = CopperGraph::of(&project);
        // Find a 2-pad signal net (non-GND, non-+3V3).
        let mut by_net: BTreeMap<Id, Vec<&WorldPad>> = BTreeMap::new();
        for p in graph.pads() {
            by_net.entry(p.net).or_default().push(p);
        }
        let (&sig_net, sig_pads) = by_net
            .iter()
            .find(|&(&id, ps)| {
                ps.len() == 2
                    && project
                        .nets
                        .iter()
                        .find(|n| n.id == id)
                        .is_some_and(|n| n.name != "GND" && n.name != "+3V3")
            })
            .ok_or("expected a 2-pad signal net in synthetic board")?;

        let a = sig_pads[0].position;
        let b = sig_pads[1].position;

        // Place a clean mid-board synthetic defective chain:
        // 1. Acute hairpin (< 45° interior angle) + non-45° segment + micro-jog (< 0.8 mm).
        let mid1 = [a[0] + 5.0, a[1] + 2.0]; // ~21.8° non-45°
        let mid2 = [mid1[0] + 0.4, mid1[1]]; // 0.4 mm micro-jog away from pads
        let mid3 = [mid2[0] - 2.0, mid2[1] + 0.3]; // sharp acute bend back (~8.5°)

        fn push_track(
            project: &mut Project,
            net: Id,
            start: Point,
            end: Point,
            layer: CopperLayer,
        ) -> Result<()> {
            let id = project.next_id;
            project.next_id += 1;
            project.tracks.push(Track {
                id,
                net,
                start: pt_nm(start)?,
                end: pt_nm(end)?,
                width_nm: nm_mm(0.2)?,
                layer,
                teardrop: None,
                locked: false,
                arc: None,
            });
            Ok(())
        }
        fn push_via(project: &mut Project, net: Id, pos: Point) -> Result<()> {
            let id = project.next_id;
            project.next_id += 1;
            project.vias.push(Via {
                id,
                net,
                position: pt_nm(pos)?,
                drill_nm: nm_mm(0.3)?,
                diameter_nm: nm_mm(0.6)?,
                span: ViaSpan::Through,
                tenting: ViaTenting::Both,
                fill: ViaFill::default(),
                backdrill: None,
                locked: false,
            });
            Ok(())
        }

        push_track(&mut project, sig_net, a, mid1, CopperLayer::Top)?;
        push_track(&mut project, sig_net, mid1, mid2, CopperLayer::Top)?;
        push_track(&mut project, sig_net, mid2, mid3, CopperLayer::Top)?;

        // Add an unnecessary via-down -> 1.5 mm bottom hop -> via-up pair in open space.
        let v1 = [mid3[0], mid3[1] + 2.0];
        let v2 = [v1[0] + 1.5, v1[1]];
        push_track(&mut project, sig_net, mid3, v1, CopperLayer::Top)?;
        push_via(&mut project, sig_net, v1)?;
        push_track(&mut project, sig_net, v1, v2, CopperLayer::Bottom)?;
        push_via(&mut project, sig_net, v2)?;
        push_track(&mut project, sig_net, v2, b, CopperLayer::Top)?;

        // Also add a dangling stub hanging off mid1.
        push_track(
            &mut project,
            sig_net,
            mid1,
            [mid1[0], mid1[1] - 2.5],
            CopperLayer::Top,
        )?;

        let report = grade_project(&project, "defective-synthetic");
        assert!(report.micro_jog_count >= 1, "expected micro-jog detection");
        assert!(report.non_45_segments >= 1, "expected non-45° detection");
        assert!(report.acute_angles >= 1, "expected acute angle detection");
        assert!(
            report.unnecessary_via_pairs >= 1,
            "expected unnecessary via pair detection"
        );
        assert!(
            report.dangling_stubs >= 1,
            "expected dangling stub detection"
        );
        Ok(())
    }

    #[test]
    fn inner_plane_signal_cut_and_stitch_metrics_work() -> Result<()> {
        let mut project = make_base_board(StackupKind::FourLayer)?;
        // Pick a signal net (not GND/+3V3) and put a track on Inner(1) (GND plane).
        let sig_net = project
            .nets
            .iter()
            .find(|n| n.name != "GND" && n.name != "+3V3" && n.name != "VIN")
            .ok_or("expected signal net")?
            .id;
        let id = project.next_id;
        project.next_id += 1;
        project.tracks.push(Track {
            id,
            net: sig_net,
            start: pt_nm([10.0, 10.0])?,
            end: pt_nm([25.0, 10.0])?,
            width_nm: nm_mm(0.2)?,
            layer: CopperLayer::Inner(1),
            teardrop: None,
            locked: false,
            arc: None,
        });

        let report = grade_project(&project, "plane-cut-4l");
        assert_eq!(report.plane_signal_cut_segments, 1);
        assert!((report.plane_signal_cut_mm - 15.0).abs() < 0.1);
        assert!(report.plane_net_pads > 0);
        // Unstitched SMD GND/+3V3 pads on 4L with no vias should show low short-stitch %.
        assert!(report.power_plane_short_stitch_pct < 50.0);
        Ok(())
    }

    #[test]
    fn forensic_6panel_png_renders_valid_png() -> Result<()> {
        let project = make_base_board(StackupKind::FourLayer)?;
        let eval = evaluate_board(&project, "render-smoke");
        let dir = tempfile::tempdir()?;
        let png_path = dir.path().join("forensic-6panel.png");
        render_forensic_6panel(&project, &eval, &png_path)?;
        let bytes = std::fs::read(&png_path)?;
        assert!(bytes.len() > 2048, "PNG should be non-trivial");
        assert_eq!(
            &bytes[..8],
            b"\x89PNG\r\n\x1a\n",
            "output must carry valid PNG signature"
        );
        Ok(())
    }

    #[test]
    fn route_grade_reports_class_source_and_weighted_return_path_metrics() -> Result<()> {
        // 1. Unannotated board (stripped of explicit rules/floorplan metadata,
        //    matching an imported KiCad corpus board) -> `benchmark_heuristic`.
        let mut proj = make_base_board(StackupKind::FourLayer)?;
        proj.rules.diff_pairs.clear();
        proj.rules.length_groups.clear();
        proj.rules.net_profiles.clear();
        proj.rules.net_classes.clear();
        proj.rules.assignments.clear();
        proj.floorplan = Default::default();
        let sig_net = proj
            .nets
            .iter()
            .find(|n| n.name != "GND" && n.name != "+3V3" && n.name != "VIN")
            .ok_or("expected signal net")?
            .id;
        if let Some(n) = proj.nets.iter_mut().find(|n| n.id == sig_net) {
            n.name = "SPI_SCLK".into();
        }
        // Anchor GND_L2 (In1) and PWR_L3 (In2) far from the signal via so both
        // inner planes are live connected copper pours when refilled.
        let gnd_id = proj
            .nets
            .iter()
            .find(|n| n.name == "GND")
            .ok_or("expected GND net")?
            .id;
        let pwr_id = proj
            .nets
            .iter()
            .find(|n| n.name == "+3V3")
            .ok_or("expected +3V3 net")?
            .id;
        // Add an unstitched Top -> Bottom transition on SPI_SCLK (In1=GND -> In2=+3V3).
        let id0 = proj.next_id;
        proj.next_id += 5;
        proj.vias.push(Via {
            id: id0 + 3,
            net: gnd_id,
            position: pt_nm([5.0, 38.0])?,
            drill_nm: nm_mm(0.3)?,
            diameter_nm: nm_mm(0.6)?,
            span: sparksmith_core::model::ViaSpan::Through,
            tenting: ViaTenting::Both,
            fill: Default::default(),
            backdrill: None,
            locked: false,
        });
        proj.vias.push(Via {
            id: id0 + 4,
            net: pwr_id,
            position: pt_nm([58.0, 38.0])?,
            drill_nm: nm_mm(0.3)?,
            diameter_nm: nm_mm(0.6)?,
            span: sparksmith_core::model::ViaSpan::Through,
            tenting: ViaTenting::Both,
            fill: Default::default(),
            backdrill: None,
            locked: false,
        });
        proj.tracks.push(Track {
            id: id0,
            net: sig_net,
            start: pt_nm([10.0, 10.0])?,
            end: pt_nm([20.0, 10.0])?,
            width_nm: nm_mm(0.2)?,
            layer: CopperLayer::Top,
            teardrop: None,
            locked: false,
            arc: None,
        });
        proj.tracks.push(Track {
            id: id0 + 1,
            net: sig_net,
            start: pt_nm([20.0, 10.0])?,
            end: pt_nm([30.0, 10.0])?,
            width_nm: nm_mm(0.2)?,
            layer: CopperLayer::Bottom,
            teardrop: None,
            locked: false,
            arc: None,
        });
        proj.vias.push(Via {
            id: id0 + 2,
            net: sig_net,
            position: pt_nm([20.0, 10.0])?,
            drill_nm: nm_mm(0.3)?,
            diameter_nm: nm_mm(0.6)?,
            span: sparksmith_core::model::ViaSpan::Through,
            tenting: ViaTenting::Both,
            fill: Default::default(),
            backdrill: None,
            locked: false,
        });
        recompute_stale_fills(&mut proj);

        let heur_report = grade_project(&proj, "heur-4l");
        assert_eq!(heur_report.class_source, "benchmark_heuristic");
        assert!(
            heur_report
                .net_counts_by_class
                .get(&SignalClass::FastDigitalClock)
                .copied()
                .unwrap_or(0)
                >= 1
        );
        assert!(
            heur_report
                .unstitched_ref_changes_by_class
                .get(&SignalClass::FastDigitalClock)
                .is_some_and(|m| m.total_ref_changes >= 1 && m.unstitched_count >= 1),
            "expected unstitched ref change on FastDigitalClock: {:?}",
            heur_report.unstitched_ref_changes_by_class
        );
        assert!(heur_report.weighted_return_path_penalty > 0.0);

        // 2. Explicit ConfirmedElectrical metadata -> switches `class_source` to `project_metadata`.
        sparksmith_core::rules::apply(
            &mut proj.rules,
            sparksmith_core::rules::RulesCommand::SetNetProfile {
                net: sig_net,
                profile: Some(sparksmith_core::rules::ConfirmedElectrical {
                    signal_class: Some(SignalClass::Rf),
                    source: "rf spec".into(),
                    ..Default::default()
                }),
            },
        )?;
        let meta_report = grade_project(&proj, "meta-4l");
        assert_eq!(meta_report.class_source, "project_metadata");
        assert!(
            meta_report
                .unstitched_ref_changes_by_class
                .get(&SignalClass::Rf)
                .is_some_and(|m| m.unstitched_count >= 1),
            "expected RF unstitched ref change: {:?}",
            meta_report.unstitched_ref_changes_by_class
        );
        assert!(
            meta_report.weighted_return_path_penalty > heur_report.weighted_return_path_penalty,
            "RF penalty ({}) must exceed FastDigitalClock penalty ({})",
            meta_report.weighted_return_path_penalty,
            heur_report.weighted_return_path_penalty
        );
        Ok(())
    }

    #[test]
    fn som_flag_renders_som_png_and_paired_legend_json_and_spotlight_png() -> Result<()> {
        let args: Vec<String> = [
            "board.sparksmith",
            "--reroute",
            "--som",
            "--highlight-net",
            "USB_DP",
            "--out-dir",
            "/tmp/out",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let parsed = parse_args(&args)?;
        assert!(parsed.som);
        assert!(parsed.reroute);
        assert_eq!(parsed.highlight_nets, vec!["USB_DP".to_owned()]);

        let project = make_base_board(StackupKind::FourLayer)?;
        let eval = evaluate_board(&project, "som-smoke");
        let dir = tempfile::tempdir()?;
        let legend = render_som_forensic_and_legend(&project, &eval, dir.path())?;
        let png_bytes = std::fs::read(dir.path().join("som-forensic-6panel.png"))?;
        assert_eq!(&png_bytes[..8], b"\x89PNG\r\n\x1a\n");
        let legend_raw = std::fs::read_to_string(dir.path().join("som-legend.json"))?;
        let legend_val: serde_json::Value = serde_json::from_str(&legend_raw)?;
        assert_eq!(legend_val["board"], "som-smoke");
        assert!(legend_val["nets"].is_object());
        assert!(legend_val["vias"].is_object());
        assert!(!legend.nets.is_empty(), "expected top-N SoM net badges");
        let first_entry = &legend_val["nets"]["[1]"];
        assert!(first_entry["net_id"].is_u64());
        assert!(first_entry["net_name"].is_string());
        assert!(first_entry["signal_class"].is_string());
        assert!(first_entry["midpoint_mm"].is_array());

        let target_net = project.nets[0].name.clone();
        let spot_path = render_spotlight_nets(&project, &[target_net], dir.path())?;
        let spot_bytes = std::fs::read(&spot_path)?;
        assert_eq!(&spot_bytes[..8], b"\x89PNG\r\n\x1a\n");
        Ok(())
    }

    /// X4 parity test for `xtask route-grade` SoM legend:
    /// verifies buried via without copper (never fabricates Top/Bottom),
    /// excluded-layer same-net track outside `via.span`, mid-segment track touch,
    /// 3-layer through connection, and `FastDigitalClock` 2.5 mm stitch parity.
    #[test]
    fn x4_route_grade_som_legend_matches_core_via_analyzer() -> Result<()> {
        use sparksmith_core::library::{Outline, Segment};
        use sparksmith_core::model::fill::{
            Fill, FillRegion, FillSpec, FilledCopper, FilledRegion,
        };
        use sparksmith_core::model::{Net, ViaSpan};
        use sparksmith_core::units::{Nm, PointNm};

        let pt = |x: f64, y: f64| PointNm::from_mm_f64_rounded([x, y]).unwrap_or_default();
        let nm = |mm: f64| Nm::from_mm_f64_rounded(mm).unwrap_or_default();
        let rect_ring = |x0: f64, y0: f64, x1: f64, y1: f64| {
            vec![pt(x0, y0), pt(x1, y0), pt(x1, y1), pt(x0, y1)]
        };
        let rect_outline = |x0: f64, y0: f64, x1: f64, y1: f64| Outline {
            start: pt(x0, y0),
            segments: vec![
                Segment::Line { to: pt(x1, y0) },
                Segment::Line { to: pt(x1, y1) },
                Segment::Line { to: pt(x0, y1) },
                Segment::Line { to: pt(x0, y0) },
            ],
        };

        let mut p = make_base_board(StackupKind::FourLayer)?;
        p.tracks.clear();
        p.vias.clear();
        p.fills.clear();

        let clk_net: Id = 77_001;
        let gnd_net: Id = 77_002;
        p.nets.push(Net {
            id: clk_net,
            name: "SPI_CLK".into(),
            terminals: Vec::new(),
        });
        p.nets.push(Net {
            id: gnd_net,
            name: "GND_REF_X4".into(),
            terminals: Vec::new(),
        });
        for (fid, layer) in [(7001, CopperLayer::Inner(1)), (7002, CopperLayer::Inner(2))] {
            let mut fill = Fill::from_spec(
                fid,
                FillSpec {
                    name: format!("GND_{fid}"),
                    net: Some(gnd_net),
                    layer,
                    region: FillRegion::Drawn,
                    outline: rect_outline(0.0, 0.0, 40.0, 30.0),
                    priority: 0,
                    settings: Default::default(),
                },
            );
            fill.computed = Some(FilledCopper {
                key: format!("k{fid}"),
                regions: vec![FilledRegion {
                    outer: rect_ring(0.0, 0.0, 40.0, 30.0),
                    holes: Vec::new(),
                }],
                removed_islands: 0,
                removed_spokes: Vec::new(),
            });
            p.fills.push(fill);
        }

        // Buried via Inner(1)..=Inner(2) at (10, 10) with excluded Top track over it.
        p.vias.push(Via {
            id: 8001,
            net: clk_net,
            position: pt(10.0, 10.0),
            drill_nm: nm(0.2),
            diameter_nm: nm(0.45),
            span: ViaSpan::Buried {
                start_layer: CopperLayer::Inner(1),
                end_layer: CopperLayer::Inner(2),
            },
            tenting: Default::default(),
            fill: Default::default(),
            backdrill: None,
            locked: false,
        });
        p.tracks.push(Track {
            id: 8101,
            net: clk_net,
            start: pt(5.0, 10.0),
            end: pt(15.0, 10.0),
            width_nm: nm(0.25),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });

        // 3-layer through via at (20, 15) with mid-segment Top & Bottom tracks + Inner(2).
        p.vias.push(Via {
            id: 8002,
            net: clk_net,
            position: pt(20.0, 15.0),
            drill_nm: nm(0.3),
            diameter_nm: nm(0.6),
            span: ViaSpan::Through,
            tenting: Default::default(),
            fill: Default::default(),
            backdrill: None,
            locked: false,
        });
        p.tracks.push(Track {
            id: 8102,
            net: clk_net,
            start: pt(14.0, 15.0),
            end: pt(26.0, 15.0),
            width_nm: nm(0.25),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        p.tracks.push(Track {
            id: 8103,
            net: clk_net,
            start: pt(20.0, 15.0),
            end: pt(28.0, 15.0),
            width_nm: nm(0.25),
            layer: CopperLayer::Inner(1),
            arc: None,
            teardrop: None,
            locked: false,
        });
        p.tracks.push(Track {
            id: 8104,
            net: clk_net,
            start: pt(20.0, 9.0),
            end: pt(20.0, 21.0),
            width_nm: nm(0.25),
            layer: CopperLayer::Bottom,
            arc: None,
            teardrop: None,
            locked: false,
        });
        // GND stitch via 2.5 mm away (within FastDigitalClock's 3.0 mm radius).
        p.vias.push(Via {
            id: 8003,
            net: gnd_net,
            position: pt(22.5, 15.0),
            drill_nm: nm(0.3),
            diameter_nm: nm(0.6),
            span: ViaSpan::Through,
            tenting: Default::default(),
            fill: Default::default(),
            backdrill: None,
            locked: false,
        });

        let eval = evaluate_board(&p, "x4-parity");
        let ann = build_som_annotation(&p, &eval);
        let legend = ann.to_legend("x4-parity", board_outer_bounds(&p));

        let buried = legend
            .vias
            .values()
            .find(|v| v.pos_mm == [10.0, 10.0])
            .ok_or("missing buried via in route_grade SoM legend")?;
        assert!(buried.connected_layers.is_empty());
        assert_eq!(buried.from_layer, None);
        assert_eq!(buried.to_layer, None);
        assert_eq!(buried.stitch_status, "unknown");
        assert_eq!(buried.stitched, None);

        let three = legend
            .vias
            .values()
            .find(|v| v.pos_mm == [20.0, 15.0])
            .ok_or("missing 3-layer via in route_grade SoM legend")?;
        assert_eq!(
            three.connected_layers,
            vec!["Top".to_owned(), "In1".to_owned(), "Bottom".to_owned()]
        );
        assert_eq!(three.from_layer.as_deref(), Some("Top"));
        assert_eq!(three.to_layer.as_deref(), Some("Bottom"));
        assert_eq!(three.stitch_status, "stitched");
        assert_eq!(three.stitched, Some(true));
        Ok(())
    }

    #[test]
    fn zero_component_empty_board_fails_instead_of_vacuous_pass() -> Result<()> {
        let defaults = sparksmith_io::new_project::shipped()?;
        let empty = Project::new(&defaults.board);
        let report = grade_project(&empty, "empty-board");
        assert!(
            !report.pass,
            "0-component empty board must FAIL instead of vacuous PASS"
        );
        assert_eq!(report.verdict, "FAIL");
        assert_eq!(report.components, 0);
        assert_eq!(report.nets_total, 0);
        assert_eq!(report.pads_total, 0);
        assert_eq!(report.routed_net_pct, 0.0);
        assert!(
            report
                .fail_reasons
                .iter()
                .any(|r| r.contains("degenerate/empty board") && r.contains("components=0")),
            "expected explicit degenerate/empty board reason, got {:?}",
            report.fail_reasons
        );
        assert!(
            report.fail_reasons.iter().any(|r| r.contains("nets=0")),
            "expected nets=0 reason, got {:?}",
            report.fail_reasons
        );

        // Explicit --allow-empty override is honored only when explicitly requested.
        let allowed =
            grade_project_with_options(&empty, "empty-fixture", GradeOptions { allow_empty: true });
        assert!(
            allowed.pass,
            "expected --allow-empty fixture override to pass when 0 DRC/0 opens: {:?}",
            allowed.fail_reasons
        );
        Ok(())
    }

    #[test]
    fn schematic_only_unplaced_and_zero_net_and_zero_area_boards_fail() -> Result<()> {
        // 1. Schematic-only board (instances present, 0 placed components, 0 pads, 0 tracks).
        let mut schematic_only = make_base_board(StackupKind::TwoLayer)?;
        schematic_only.placements.clear();
        schematic_only.tracks.clear();
        schematic_only.vias.clear();
        schematic_only.fills.clear();
        let rep = grade_project(&schematic_only, "schematic-only");
        assert!(!rep.pass);
        assert_eq!(rep.components, 0);
        assert!(rep.unplaced_instances > 0);
        assert!(
            rep.fail_reasons.iter().any(|r| r.contains("components=0")),
            "{:?}",
            rep.fail_reasons
        );
        assert!(
            rep.fail_reasons
                .iter()
                .any(|r| r.contains("unplaced_instances=")),
            "{:?}",
            rep.fail_reasons
        );

        // 2. Zero-net board (placed components exist, but nets were cleared -> 0 nets).
        let mut zero_net = make_base_board(StackupKind::TwoLayer)?;
        zero_net.nets.clear();
        zero_net.tracks.clear();
        zero_net.vias.clear();
        zero_net.fills.clear();
        let rep_no_nets = grade_project(&zero_net, "zero-net");
        assert!(!rep_no_nets.pass);
        assert_eq!(rep_no_nets.nets_total, 0);
        assert!(
            rep_no_nets
                .fail_reasons
                .iter()
                .any(|r| r.contains("nets=0")),
            "{:?}",
            rep_no_nets.fail_reasons
        );

        // 3. Degenerate zero-area board outline.
        let mut zero_area = make_base_board(StackupKind::TwoLayer)?;
        zero_area.board_shape = sparksmith_core::model::BoardShape::Rectangle;
        zero_area.board_size = PointNm::new(Nm::const_new(0), Nm::const_new(0));
        let rep_area = grade_project(&zero_area, "zero-area");
        assert!(!rep_area.pass);
        assert_eq!(rep_area.board_outline_area_mm2, 0.0);
        assert!(
            rep_area
                .fail_reasons
                .iter()
                .any(|r| r.contains("outline_area_mm2=0")),
            "{:?}",
            rep_area.fail_reasons
        );
        Ok(())
    }

    #[test]
    fn valid_routed_board_passes_with_structural_sanity_guards_enabled() -> Result<()> {
        let fixture = root()?.join("tests/agent-tasks/two-header/start.sparksmith");
        let (mut routed, _) = load_board(&fixture, None)?;
        recompute_stale_fills(&mut routed);
        let report = grade_project(&routed, "valid-routed-fixture");
        assert!(report.components > 0);
        assert_eq!(report.unplaced_instances, 0);
        assert!(report.nets_total > 0);
        assert!(report.pads_total > 0);
        assert!(report.board_outline_area_mm2 > 0.0);
        assert!(report.segments_total > 0);
        assert!(
            report
                .fail_reasons
                .iter()
                .all(|r| !r.contains("degenerate/empty board")),
            "valid routed board must never trip degenerate/empty guard: {:?}",
            report.fail_reasons
        );
        assert!(
            report.pass,
            "expected cleanly routed fixture board to PASS: {:?}",
            report.fail_reasons
        );
        assert_eq!(report.verdict, "PASS");
        Ok(())
    }

    #[test]
    fn allow_empty_cli_flag_parses() -> Result<()> {
        let args: Vec<String> = ["board.sparksmith", "--allow-empty", "--strict-exit"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let parsed = parse_args(&args)?;
        assert!(parsed.allow_empty);
        assert!(parsed.strict_exit);
        Ok(())
    }
}
