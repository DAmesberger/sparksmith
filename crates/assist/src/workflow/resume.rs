//! Deterministic board-state analyzer and continuation helpers for resuming
//! `build-board` from any of its 6 engineering stages.
//!
//! Single source of truth for:
//! - Canonical `build-board` stage IDs, titles and ordering ([`BUILD_BOARD_STAGES`]).
//! - [`StartStep`] (`AutoDetect` vs explicit `Stage(id)`).
//! - Read-only board progress inspection ([`analyze_board_progress`],
//!   [`analyze_engine_progress`], [`analyze_session_progress`]) yielding
//!   [`BoardProgressAssessment`] with per-stage status facts and synthesized
//!   prior-stage context for skipped model steps.
//! - Natural-language continuation intent detection ([`detect_continue_intent`]).
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sparksmith_automation::Session;
use sparksmith_core::diagnostics::FindingCode;
use sparksmith_core::issues::{self, IssueArea, IssueReport, IssueScope, Severity};
use sparksmith_core::layout::autoroute::route_report;
use sparksmith_core::layout::{CheckSettings, fill, sync_preview};
use sparksmith_core::library::Drafts;
use sparksmith_core::model::Project;
use std::collections::{BTreeMap, BTreeSet};

/// Workflow ID for the end-to-end board build workflow.
pub const BUILD_BOARD_WORKFLOW_ID: &str = "build-board";

/// Dropdown/UI value representing automatic board-state detection.
pub const AUTO_DETECT_VALUE: &str = "auto";

/// Dropdown/UI display label for automatic board-state detection.
pub const AUTO_DETECT_LABEL: &str = "Auto-detect (analyze board)";

/// Prefix emitted on skipped step rows so UI and CLI recognize skipped stages.
pub const SKIPPED_SUMMARY_PREFIX: &str = "Skipped (already complete)";

/// Stage 1 model step ID.
pub const STAGE_REQUIREMENTS_AND_PARTS: &str = "requirements_and_parts";
/// Stage 2 model step ID.
pub const STAGE_SCHEMATIC_AND_ERC: &str = "schematic_and_erc";
/// Stage 3 model step ID.
pub const STAGE_FLOORPLAN_ANCHOR_LOCK: &str = "floorplan_anchor_lock";
/// Stage 4 model step ID.
pub const STAGE_PLACEMENT_PICKER: &str = "placement_picker";
/// Stage 5 model step ID.
pub const STAGE_AUTOROUTE_REPAIR: &str = "autoroute_repair";
/// Stage 6 model step ID.
pub const STAGE_VISUAL_CRITIQUE_FAB: &str = "visual_critique_fab";

/// Metadata for one canonical stage of the `build-board` workflow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StageMeta {
    /// 1-based stage index (`1..=6`).
    pub number: u8,
    /// Model step ID in `library/assist/workflows/build-board/workflow.json`.
    pub step_id: &'static str,
    /// Clear human-readable dropdown/banner title (e.g. `"Stage 3 · Floorplan & anchor lock"`).
    pub title: &'static str,
    /// Short stage title without the `"Stage N · "` prefix.
    pub short_title: &'static str,
}

/// The 6 model stages of `build-board` in execution order.
pub const BUILD_BOARD_STAGES: &[StageMeta] = &[
    StageMeta {
        number: 1,
        step_id: STAGE_REQUIREMENTS_AND_PARTS,
        title: "Stage 1 · Requirements & parts",
        short_title: "Requirements & parts",
    },
    StageMeta {
        number: 2,
        step_id: STAGE_SCHEMATIC_AND_ERC,
        title: "Stage 2 · Schematic & ERC",
        short_title: "Schematic & ERC",
    },
    StageMeta {
        number: 3,
        step_id: STAGE_FLOORPLAN_ANCHOR_LOCK,
        title: "Stage 3 · Floorplan & anchor lock",
        short_title: "Floorplan & anchor lock",
    },
    StageMeta {
        number: 4,
        step_id: STAGE_PLACEMENT_PICKER,
        title: "Stage 4 · 3-option placement",
        short_title: "3-option placement",
    },
    StageMeta {
        number: 5,
        step_id: STAGE_AUTOROUTE_REPAIR,
        title: "Stage 5 · Autoroute & repair",
        short_title: "Autoroute & repair",
    },
    StageMeta {
        number: 6,
        step_id: STAGE_VISUAL_CRITIQUE_FAB,
        title: "Stage 6 · Visual critique & fab",
        short_title: "Visual critique & fab",
    },
];

/// Look up canonical metadata for a `build-board` model step ID.
pub fn stage_meta(step_id: &str) -> Option<&'static StageMeta> {
    BUILD_BOARD_STAGES
        .iter()
        .find(|stage| stage.step_id == step_id)
}

/// Where a resumable workflow run should begin executing model steps.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", content = "step", rename_all = "snake_case")]
pub enum StartStep {
    /// Inspect the live board deterministically and resume at the first
    /// incomplete stage.
    AutoDetect,
    /// Start explicitly at the named model step ID (e.g. `"floorplan_anchor_lock"`).
    Stage(String),
}

impl StartStep {
    /// Convert a UI dropdown value (`"auto"` or a stage step ID) into a [`StartStep`].
    pub fn from_selector_value(value: &str) -> Self {
        if value == AUTO_DETECT_VALUE || value.trim().is_empty() {
            Self::AutoDetect
        } else {
            Self::Stage(value.to_owned())
        }
    }

    /// The UI dropdown value corresponding to this [`StartStep`].
    pub fn selector_value(&self) -> &str {
        match self {
            Self::AutoDetect => AUTO_DETECT_VALUE,
            Self::Stage(id) => id.as_str(),
        }
    }
}

/// Completion status of one stage in [`BoardProgressAssessment`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageProgress {
    Complete,
    Current,
    Pending,
}

/// Per-stage progress snapshot across the 6 `build-board` stages.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageStatus {
    pub step_id: String,
    pub title: String,
    pub state: StageProgress,
    pub detail: String,
}

/// Deterministic read-only assessment of an open board's progress through
/// the 6 `build-board` stages.
#[derive(Clone, Debug, PartialEq)]
pub struct BoardProgressAssessment {
    /// Whether the board currently has zero component instances.
    pub is_empty_board: bool,
    /// Recommended `build-board` model step ID to start or resume from.
    pub recommended_step: String,
    /// Clear human-readable title of [`Self::recommended_step`].
    pub recommended_title: String,
    /// Crystal-clear 1-line summary explaining *why* that stage is recommended.
    pub detected_summary: String,
    /// Status for all 6 `build-board` stages in order.
    pub stage_statuses: Vec<StageStatus>,
    /// Synthesized `steps/<step_id>` JSON payloads derived from live board state
    /// so skipped earlier steps provide grounded context to resumed stages and
    /// to the final `summary` result card.
    pub synthesized_earlier_steps: Map<String, Value>,
    /// Concise board description used to synthesize a default `brief` when the
    /// user continues an existing board without re-typing requirements.
    board_overview: String,
}

impl BoardProgressAssessment {
    /// Synthesize a concise default `brief` when continuing an existing board
    /// from `target_step_id` without explicit user requirements text.
    pub fn synthesized_brief_for(&self, target_step_id: &str) -> String {
        let target_title = stage_meta(target_step_id)
            .map(|stage| stage.title)
            .unwrap_or(target_step_id);
        if self.board_overview.is_empty() {
            format!("Continue existing board from {target_title}.")
        } else {
            format!(
                "Continue existing board ({}) from {target_title}.",
                self.board_overview
            )
        }
    }
}

/// Analyze a [`Project`] directly (with empty drafts and default check settings)
/// to determine which `build-board` stage should run next.
pub fn analyze_board_progress(project: &Project) -> BoardProgressAssessment {
    let drafts = Drafts::default();
    let settings = CheckSettings::default();
    let report = issues::report(project, &drafts, &IssueScope::All, &settings).ok();
    analyze_with_issues(project, report.as_ref())
}

/// Analyze an [`sparksmith_core::Engine`] using its cached per-revision issue
/// report (instant on unchanged revisions).
pub fn analyze_engine_progress(engine: &sparksmith_core::Engine) -> BoardProgressAssessment {
    let report = engine.issue_report().ok();
    analyze_with_issues(engine.project(), report.as_deref())
}

/// Analyze a [`Session`]'s active project.
pub fn analyze_session_progress(session: &Session) -> BoardProgressAssessment {
    analyze_engine_progress(session.engine())
}

/// Core deterministic progression analyzer.
fn analyze_with_issues(
    project: &Project,
    issues_report: Option<&IssueReport>,
) -> BoardProgressAssessment {
    let instance_count = project.instances.len();
    let is_empty_board = instance_count == 0;
    let net_count = project.nets.len();
    let copper_layers = project.stackup.copper.len();
    let [width_mm, height_mm] = project.board_size.to_mm_f64();
    let board_dims = format!("{}×{}mm", format_mm(width_mm), format_mm(height_mm));
    let fab_profile = project
        .rules
        .profile
        .as_ref()
        .map(|profile| profile.name.as_str())
        .unwrap_or("Standard");

    // Schematic symbol completeness & ERC findings.
    let placed_occ_instances: BTreeSet<_> =
        project.occurrences.iter().map(|occ| occ.instance).collect();
    let missing_occ_instances = project
        .instances
        .iter()
        .filter(|inst| !inst.board_only && !placed_occ_instances.contains(&inst.id))
        .count();

    let (erc_errors, unplaced_symbol_findings, drc_errors, erc_issue_lines) = match issues_report {
        Some(report) => {
            let mut erc_err = 0usize;
            let mut unplaced_sym = 0usize;
            let mut drc_err = 0usize;
            let mut erc_lines = Vec::new();
            for row in &report.rows {
                if row.finding.code == FindingCode::InstanceUnitUnplaced {
                    unplaced_sym = unplaced_sym.saturating_add(1);
                }
                match (row.area, row.severity) {
                    (IssueArea::Schematic, Severity::Error) => {
                        erc_err = erc_err.saturating_add(1);
                        if erc_lines.len() < 8 {
                            erc_lines.push(row.title.clone());
                        }
                    }
                    (IssueArea::Board, Severity::Error) => {
                        drc_err = drc_err.saturating_add(1);
                    }
                    _ => {}
                }
            }
            (erc_err, unplaced_sym, drc_err, erc_lines)
        }
        None => (0, 0, 0, Vec::new()),
    };
    let unplaced_symbols = missing_occ_instances.max(unplaced_symbol_findings);

    // Floorplan & locked mechanical anchors.
    let floorplan_areas: usize = project
        .floorplan
        .layers
        .iter()
        .map(|layer| layer.areas.len())
        .sum();
    let floorplan_corridors: usize = project
        .floorplan
        .layers
        .iter()
        .map(|layer| layer.corridors.len())
        .sum();
    let locked_edges: usize = project
        .floorplan
        .layers
        .iter()
        .flat_map(|layer| layer.edges.iter())
        .filter(|edge| edge.locked)
        .count();
    let locked_anchor_designators: Vec<String> = project
        .placements
        .iter()
        .filter(|placement| placement.locked)
        .map(|placement| {
            project
                .instance(placement.instance)
                .map(|inst| inst.designator.clone())
                .unwrap_or_else(|| format!("#{}", placement.instance))
        })
        .collect();
    let locked_placements = locked_anchor_designators.len();
    let has_floorplan = floorplan_areas > 0
        || floorplan_corridors > 0
        || locked_edges > 0
        || locked_placements > 0
        || !project.floorplan.power.is_empty()
        || !project.floorplan.intents.is_empty()
        || !project.floorplan.rough_positions.is_empty();

    // PCB placements (authoritative sync_preview for unplaced board-placeable parts).
    let unplaced_pcb_ids = sync_preview(project);
    let unplaced_pcb = unplaced_pcb_ids.len();
    let placed_pcb = project.placements.len();
    let placeable_total = placed_pcb.saturating_add(unplaced_pcb);

    // Routing completion & copper fills.
    let routing = route_report(project, &BTreeMap::new(), &BTreeSet::new());
    let open_nets = routing.nets_open;
    let routed_nets = routing.nets_routed;
    let routable_nets = routing.nets_total;
    let open_net_names: Vec<String> = routing
        .nets
        .iter()
        .filter(|row| row.open_connections > 0)
        .take(16)
        .map(|row| row.name.clone())
        .collect();

    let fill_statuses = fill::status(project);
    let stale_fills = fill_statuses.iter().filter(|st| st.stale).count();

    // Determine the exact recommended stage (1..=6).
    let recommended_index: usize = if is_empty_board {
        0 // Stage 1: requirements_and_parts
    } else if net_count == 0 || erc_errors > 0 || unplaced_symbols > 0 {
        1 // Stage 2: schematic_and_erc
    } else if unplaced_pcb > 0 && !has_floorplan {
        2 // Stage 3: floorplan_anchor_lock
    } else if unplaced_pcb > 0 {
        3 // Stage 4: placement_picker
    } else if open_nets > 0 || drc_errors > 0 || stale_fills > 0 {
        4 // Stage 5: autoroute_repair
    } else {
        5 // Stage 6: visual_critique_fab
    };

    let recommended_meta = BUILD_BOARD_STAGES
        .get(recommended_index)
        .copied()
        .unwrap_or(BUILD_BOARD_STAGES[0]);

    // Build concrete per-stage facts.
    let stage1_detail = if is_empty_board {
        format!("0 parts · {board_dims} · {copper_layers}L {fab_profile}")
    } else {
        format!(
            "{} · {board_dims} · {copper_layers}L {fab_profile}",
            plural(instance_count, "part", "parts")
        )
    };
    let stage2_detail = if is_empty_board {
        "No schematic yet".to_owned()
    } else if unplaced_symbols > 0 && erc_errors > 0 {
        format!(
            "{} · {} · {}",
            plural(net_count, "net", "nets"),
            plural(erc_errors, "ERC error", "ERC errors"),
            plural(unplaced_symbols, "unplaced symbol", "unplaced symbols")
        )
    } else if unplaced_symbols > 0 {
        format!(
            "{} · {}",
            plural(net_count, "net", "nets"),
            plural(unplaced_symbols, "unplaced symbol", "unplaced symbols")
        )
    } else {
        format!("{} · {} ERC", plural(net_count, "net", "nets"), erc_errors)
    };
    let stage3_detail = if !has_floorplan {
        "No floorplan or locked anchors yet".to_owned()
    } else {
        let mut bits = Vec::new();
        if floorplan_areas > 0 {
            bits.push(plural(floorplan_areas, "area", "areas"));
        }
        if floorplan_corridors > 0 {
            bits.push(plural(floorplan_corridors, "corridor", "corridors"));
        }
        if locked_placements > 0 {
            bits.push(plural(locked_placements, "locked anchor", "locked anchors"));
        }
        if locked_edges > 0 {
            bits.push(plural(locked_edges, "locked edge", "locked edges"));
        }
        if bits.is_empty() {
            "Floorplan intents recorded".to_owned()
        } else {
            bits.join(" · ")
        }
    };
    let stage4_detail = if placeable_total == 0 && is_empty_board {
        "No PCB parts yet".to_owned()
    } else {
        format!("{placed_pcb}/{placeable_total} placed")
    };
    let stage5_detail = if routable_nets == 0 {
        if drc_errors > 0 || stale_fills > 0 {
            format!(
                "0 routable nets · {} DRC · {} stale fills",
                drc_errors, stale_fills
            )
        } else {
            "0 routable nets".to_owned()
        }
    } else if drc_errors > 0 {
        format!("{routed_nets}/{routable_nets} routed · {drc_errors} DRC")
    } else if stale_fills > 0 {
        format!(
            "{routed_nets}/{routable_nets} routed · {}",
            plural(stale_fills, "stale fill", "stale fills")
        )
    } else {
        format!("{routed_nets}/{routable_nets} routed · 0 DRC")
    };
    let stage6_detail = if recommended_index == 5 {
        "Ready for visual critique & fab export".to_owned()
    } else {
        "Pending routing & DRC".to_owned()
    };

    let details = [
        stage1_detail,
        stage2_detail,
        stage3_detail,
        stage4_detail,
        stage5_detail,
        stage6_detail,
    ];

    let stage_statuses: Vec<StageStatus> = BUILD_BOARD_STAGES
        .iter()
        .enumerate()
        .map(|(idx, meta)| {
            let state = match idx.cmp(&recommended_index) {
                std::cmp::Ordering::Less => StageProgress::Complete,
                std::cmp::Ordering::Equal => StageProgress::Current,
                std::cmp::Ordering::Greater => StageProgress::Pending,
            };
            StageStatus {
                step_id: meta.step_id.to_owned(),
                title: meta.title.to_owned(),
                state,
                detail: details.get(idx).cloned().unwrap_or_default(),
            }
        })
        .collect();

    // Crystal-clear 1-line explanation of *why* this stage is recommended.
    let detected_summary = match recommended_index {
        0 => format!(
            "Blank board ({board_dims}, {copper_layers}L) → starts at {}",
            recommended_meta.title
        ),
        1 => {
            let mut reasons = Vec::new();
            reasons.push(plural(instance_count, "part", "parts"));
            if net_count == 0 {
                reasons.push("0 nets".to_owned());
            } else {
                reasons.push(plural(net_count, "net", "nets"));
            }
            if unplaced_symbols > 0 {
                reasons.push(plural(
                    unplaced_symbols,
                    "unplaced symbol",
                    "unplaced symbols",
                ));
            }
            if erc_errors > 0 {
                reasons.push(plural(erc_errors, "ERC error", "ERC errors"));
            }
            format!(
                "{} → ready for {}",
                reasons.join(", "),
                recommended_meta.title
            )
        }
        2 => format!(
            "{}, {}, 0 ERC, no floorplan yet → ready for {}",
            plural(instance_count, "part", "parts"),
            plural(net_count, "net", "nets"),
            recommended_meta.title
        ),
        3 => format!(
            "{}, floorplan ready ({}), {placed_pcb}/{placeable_total} placed → ready for {}",
            plural(instance_count, "part", "parts"),
            details[2],
            recommended_meta.title
        ),
        4 => {
            let mut reasons = vec![format!("{placed_pcb}/{placeable_total} placed")];
            if open_nets > 0 {
                reasons.push(plural(open_nets, "open net", "open nets"));
            }
            if drc_errors > 0 {
                reasons.push(plural(drc_errors, "DRC error", "DRC errors"));
            }
            if stale_fills > 0 {
                reasons.push(plural(stale_fills, "uncomputed fill", "uncomputed fills"));
            }
            format!(
                "{} → ready for {}",
                reasons.join(", "),
                recommended_meta.title
            )
        }
        _ => format!(
            "{placed_pcb}/{placeable_total} placed, {routed_nets}/{routable_nets} routed, 0 DRC → ready for {}",
            recommended_meta.title
        ),
    };

    // Synthesize schema-conformant prior-stage outputs for skipped model steps.
    let mut synthesized = Map::new();
    let selected_parts: Vec<String> = project
        .instances
        .iter()
        .take(64)
        .map(|inst| inst.designator.clone())
        .collect();
    let req_summary = format!(
        "{board_dims} {copper_layers}-layer board ({fab_profile}), {}",
        plural(instance_count, "part", "parts")
    );
    synthesized.insert(
        STAGE_REQUIREMENTS_AND_PARTS.to_owned(),
        json!({
            "summary": req_summary,
            "selected_parts": selected_parts,
            "open_questions": []
        }),
    );

    let sch_summary = format!(
        "{} symbols placed, {}, {} ERC errors",
        placed_occ_instances.len(),
        plural(net_count, "net", "nets"),
        erc_errors
    );
    synthesized.insert(
        STAGE_SCHEMATIC_AND_ERC.to_owned(),
        json!({
            "summary": sch_summary,
            "net_count": net_count,
            "erc_issues": erc_issue_lines
        }),
    );

    let fp_summary = if has_floorplan {
        format!(
            "{}, {}, {}, {}",
            plural(floorplan_areas, "area", "areas"),
            plural(floorplan_corridors, "corridor", "corridors"),
            plural(locked_placements, "locked anchor", "locked anchors"),
            plural(locked_edges, "locked edge", "locked edges")
        )
    } else {
        "No floorplan areas or locked anchors committed".to_owned()
    };
    synthesized.insert(
        STAGE_FLOORPLAN_ANCHOR_LOCK.to_owned(),
        json!({
            "summary": fp_summary,
            "locked_anchors": locked_anchor_designators,
            "short_notes": []
        }),
    );

    let place_summary = format!("{placed_pcb}/{placeable_total} PCB components placed on board");
    synthesized.insert(
        STAGE_PLACEMENT_PICKER.to_owned(),
        json!({
            "summary": place_summary,
            "chosen_option": "Existing board placement",
            "placed_count": placed_pcb
        }),
    );

    let route_summary = format!(
        "{routed_nets}/{routable_nets} nets routed ({} tracks, {} vias, {}, {} DRC errors)",
        routing.total_tracks,
        routing.total_vias,
        plural(open_nets, "open net", "open nets"),
        drc_errors
    );
    synthesized.insert(
        STAGE_AUTOROUTE_REPAIR.to_owned(),
        json!({
            "summary": route_summary,
            "routed_nets": routed_nets,
            "open_nets": open_net_names
        }),
    );

    synthesized.insert(
        STAGE_VISUAL_CRITIQUE_FAB.to_owned(),
        json!({
            "summary": details[5],
            "critique_findings": [],
            "fab_outputs": []
        }),
    );

    let board_overview = if is_empty_board {
        String::new()
    } else {
        let name = project.name.trim();
        if name.is_empty() {
            format!(
                "{board_dims}, {copper_layers}L {fab_profile}, {}, {}",
                plural(instance_count, "part", "parts"),
                plural(net_count, "net", "nets")
            )
        } else {
            format!(
                "\"{name}\", {board_dims}, {copper_layers}L {fab_profile}, {}, {}",
                plural(instance_count, "part", "parts"),
                plural(net_count, "net", "nets")
            )
        }
    };

    BoardProgressAssessment {
        is_empty_board,
        recommended_step: recommended_meta.step_id.to_owned(),
        recommended_title: recommended_meta.title.to_owned(),
        detected_summary,
        stage_statuses,
        synthesized_earlier_steps: synthesized,
        board_overview,
    }
}

/// Detect a natural-language chat request to continue or resume the `build-board`
/// workflow (e.g. `"continue building this board"`, `"continue from floorplan"`,
/// `"analyze board and finish routing"`).
///
/// Returns `None` for normal questions, narrow single-object edits, or ambiguous
/// bare replies like `"continue"`.
pub fn detect_continue_intent(message: &str) -> Option<StartStep> {
    let trimmed = message.trim();
    if trimmed.is_empty() || trimmed.ends_with('?') {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    for question_prefix in [
        "how ",
        "what ",
        "why ",
        "when ",
        "where ",
        "can you explain",
    ] {
        if lower.starts_with(question_prefix) {
            return None;
        }
    }

    let has_continue_verb = contains_word_phrase(&lower, "continue")
        || contains_word_phrase(&lower, "resume")
        || contains_word_phrase(&lower, "pick up")
        || contains_word_phrase(&lower, "finish")
        || contains_word_phrase(&lower, "complete")
        || lower.contains("build-board from")
        || lower.contains("start build-board from")
        || (lower.contains("analyze") && lower.contains("board") && lower.contains("and"));

    if !has_continue_verb {
        return None;
    }

    // Explicit stage target takes precedence when named alongside a continuation verb.
    let explicit_stage = detect_named_stage(&lower);

    let mentions_board_or_workflow = lower.contains("build-board")
        || lower.contains("build board")
        || contains_word_phrase(&lower, "building")
        || contains_word_phrase(&lower, "this board")
        || contains_word_phrase(&lower, "the board")
        || contains_word_phrase(&lower, "my board")
        || contains_word_phrase(&lower, "board")
        || contains_word_phrase(&lower, "workflow")
        || contains_word_phrase(&lower, "pcb");

    let has_from_stage = lower.contains("from ") || lower.contains("at stage ");

    if let Some(stage_id) = explicit_stage
        && (has_from_stage
            || mentions_board_or_workflow
            || contains_word_phrase(&lower, "resume")
            || contains_word_phrase(&lower, "finish"))
    {
        return Some(StartStep::Stage(stage_id.to_owned()));
    }

    if mentions_board_or_workflow {
        let explicit_workflow = lower.contains("build-board")
            || lower.contains("build board")
            || contains_word_phrase(&lower, "workflow");
        let starts_with_readonly_action = ["inspect ", "check ", "review ", "audit ", "explain "]
            .iter()
            .any(|prefix| lower.starts_with(prefix));
        if explicit_workflow || !starts_with_readonly_action {
            return Some(StartStep::AutoDetect);
        }
    }

    None
}

fn detect_named_stage(lower: &str) -> Option<&'static str> {
    if lower.contains("stage 1")
        || lower.contains("requirements_and_parts")
        || lower.contains("requirements")
    {
        return Some(STAGE_REQUIREMENTS_AND_PARTS);
    }
    if lower.contains("stage 2")
        || lower.contains("schematic_and_erc")
        || contains_word_phrase(lower, "schematic")
        || contains_word_phrase(lower, "erc")
    {
        return Some(STAGE_SCHEMATIC_AND_ERC);
    }
    if lower.contains("stage 3")
        || lower.contains("floorplan_anchor_lock")
        || lower.contains("floorplan")
        || lower.contains("floor plan")
        || lower.contains("anchor lock")
        || lower.contains("anchors")
    {
        return Some(STAGE_FLOORPLAN_ANCHOR_LOCK);
    }
    if lower.contains("stage 4")
        || lower.contains("placement_picker")
        || contains_word_phrase(lower, "placement")
    {
        return Some(STAGE_PLACEMENT_PICKER);
    }
    if lower.contains("stage 5")
        || lower.contains("autoroute_repair")
        || lower.contains("autoroute")
        || contains_word_phrase(lower, "routing")
        || contains_word_phrase(lower, "route")
    {
        return Some(STAGE_AUTOROUTE_REPAIR);
    }
    if lower.contains("stage 6")
        || lower.contains("visual_critique_fab")
        || lower.contains("visual critique")
        || lower.contains("fab export")
        || lower.contains("fabrication")
        || contains_word_phrase(lower, "fab")
    {
        return Some(STAGE_VISUAL_CRITIQUE_FAB);
    }
    None
}

fn contains_word_phrase(haystack: &str, needle: &str) -> bool {
    let mut start = 0;
    while let Some(offset) = haystack.get(start..).and_then(|s| s.find(needle)) {
        let abs = start + offset;
        let before_ok = abs == 0
            || !haystack[..abs]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric);
        let end = abs + needle.len();
        let after_ok = end == haystack.len()
            || !haystack[end..]
                .chars()
                .next()
                .is_some_and(char::is_alphanumeric);
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
        while start < haystack.len() && !haystack.is_char_boundary(start) {
            start += 1;
        }
    }
    false
}

fn plural(count: usize, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {plural}")
    }
}

fn format_mm(mm: f64) -> String {
    if (mm - mm.round()).abs() < 0.05 {
        format!("{}", mm.round() as i64)
    } else {
        format!("{mm:.1}")
    }
}

#[cfg(test)]
#[path = "resume_tests.rs"]
mod tests;
