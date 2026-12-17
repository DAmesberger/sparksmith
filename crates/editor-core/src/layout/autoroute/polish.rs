//! Slice A6: Pro-grade post-route Gloss pass (`polish.rs`).
//!
//! Deterministic, DRC-gated, bounded-budget copper beautification run at the
//! end of `plan_autoroute`:
//! 1. Redundant 2-via jog elimination (re-routing single-layer bridges through
//!    `router::plan`).
//! 2. Collinear / vanishing-leg / loop / U-turn / stairstep cleanup.
//! 3. Micro-jog elimination (collapsing `< 2 * width` kinks into crisp 45°/90°).
//! 4. Centerline SMD pad-exit alignment (straight orthogonal pad exits instead
//!    of crooked diagonal pad-corner exits).
//! 5. Gentle obstacle-centering relaxation (nudging wall-hugging straight runs
//!    toward the middle of open channel space).
//!
//! Every single gloss edit is strictly gated on a forked `Project` by exact DRC
//! (`layout::checks` delta) and `CopperGraph` connectivity preservation.
use super::connect::{
    LocalDrcAnchor, adds_drc_defect, drc_defect_counts, fill_covers_point, net_constraints,
    plane_layers_for,
};
use super::journal::{CopperJournal, IncrementalCopperState};
use super::sketch::{bisector_shove_shortfall_nm, bundle_chamfer_leg_nm};
use crate::geometry::{Point, distance, segments_cross};
use crate::ids::Id;
use crate::layout::connectivity::CopperGraph;
use crate::layout::limits::BoardRules;
use crate::layout::obstacles::Obstacles;
use crate::layout::posture::{MIN_SEGMENT_MM, Posture};
use crate::layout::router::{self, RouteIndex, RouteMode, RouteStepRequest};
use crate::layout::{self, RouteEditSet, RouteRequest, WorldPad, apply_routes};
use crate::model::{CopperLayer, Project, Track, Via};
use crate::rules::CopperObject;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};

/// Counted budget caps so gloss stays fast and deterministic even on dense boards.
const MAX_REDUNDANT_VIA_ATTEMPTS: usize = 512;
const MAX_NECKDOWN_WIDEN_EDITS: usize = 1024;
const MAX_CHAIN_CLEANUP_EDITS: usize = 2048;
const MAX_MICRO_JOG_EDITS: usize = 2048;
const MAX_PAD_EXIT_EDITS: usize = 1024;
const MAX_CENTER_RELAX_EDITS: usize = 512;
const MAX_GLOSS_OUTER_ROUNDS: usize = 4;
/// Exact full-board candidate checks (connectivity + `layout::checks`) cost
/// time proportional to the board's object count, so one gloss run may spend
/// `POLISH_CHECK_WORK / objects` of them, clamped to
/// `[MIN_POLISH_EXACT_CHECKS, MAX_POLISH_EXACT_CHECKS]`. This keeps gloss to
/// seconds on dense boards; edits are ordered so the most valuable ones (via
/// removal, shortcuts) come first.
const POLISH_CHECK_WORK: usize = 120_000;
const MIN_POLISH_EXACT_CHECKS: usize = 48;
const MAX_POLISH_EXACT_CHECKS: usize = 400;
const MAX_ACUTE_EDITS: usize = 1024;
const MAX_ACUTE_ATTEMPTS: usize = 4096;
/// Largest distance between matching positive/negative kink vertices of a
/// differential pair.
const PAIR_KINK_SPAN_MM: f64 = 2.0;
/// Vertices on each side of an acute bend a chain-window rewrite may replace.
const ACUTE_WINDOW: usize = 3;
/// Longest window (segments) a sawtooth slide may replace.
const SAWTOOTH_MAX_SPAN: usize = 8;
/// Lateral offset step and step count tried when sliding a segment.
const SAWTOOTH_OFFSET_STEP_MM: f64 = 0.05;
const SAWTOOTH_OFFSET_STEPS: usize = 30;
/// Exact-DRC commits tried per chain and per board by the sawtooth pass.
const SAWTOOTH_COMMITS_PER_CHAIN: usize = 3;
const MAX_SAWTOOTH_ATTEMPTS: usize = 768;
const MAX_CHAIN_FIXED_POINT_ITERS: usize = 12;
/// Segments shorter than this read as a jog (the grader's micro-jog length).
const JOG_MM: f64 = 0.8;
/// 45° chamfer lengths tried, longest first, when a short chamfer on a 90°
/// corner is enlarged; squaring the corner is the last resort.
const CORNER_CHAMFERS_MM: [f64; 2] = [1.0, JOG_MM];
/// Most points one line-intersection collapse replaces.
const MAX_COLLAPSE_WINDOW: usize = 6;
/// Length a jog collapse may add (squaring a 0.4 mm chamfer adds 0.17 mm;
/// moving a run across a Z offset adds nothing).
const COLLAPSE_SLACK_MM: f64 = 0.3;
const MAX_COLLAPSE_ATTEMPTS: usize = 1024;

/// Summary of gloss improvements applied by [`gloss_board`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PolishReport {
    pub vias_removed: usize,
    #[serde(default)]
    pub neckdowns_widened: usize,
    pub stairsteps_cleaned: usize,
    pub micro_jogs_collapsed: usize,
    #[serde(default)]
    pub acute_bends_flattened: usize,
    /// Fold-backs (a track doubling back over itself) and duplicate
    /// segments removed.
    #[serde(default)]
    pub foldbacks_collapsed: usize,
    pub pad_exits_aligned: usize,
    pub segments_centered: usize,
    #[serde(default)]
    pub right_angles_chamfered: usize,
    pub length_saved_mm: f64,
}

/// Run the complete deterministic, per-edit DRC-gated Gloss pass in place on
/// `project`.
///
/// Only unlocked copper belonging to nets in `scope` (when `Some`) and NOT in
/// `protected_nets` (e.g. differential pairs whose coupling & skew are owned by
/// `pair_plan` / `tune_pairs`) is modified.
pub fn gloss_board(
    project: &mut Project,
    scope: Option<&BTreeSet<Id>>,
    protected_nets: &BTreeSet<Id>,
) -> PolishReport {
    gloss_board_cancellable(project, scope, protected_nets, &BTreeSet::new(), None)
}

/// Cancellable variant of [`gloss_board`].
///
/// `jog_nets` are protected nets whose short jogs may still be collapsed
/// (differential pairs: the exact gate holds their gap, coupling and skew,
/// so a collapse that splits a pair is refused).
pub fn gloss_board_cancellable(
    project: &mut Project,
    scope: Option<&BTreeSet<Id>>,
    protected_nets: &BTreeSet<Id>,
    jog_nets: &BTreeSet<Id>,
    cancel: Option<&AtomicBool>,
) -> PolishReport {
    let is_cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    let mut report = PolishReport::default();
    if project.tracks.is_empty() || is_cancelled() {
        return report;
    }

    let length_before = total_track_length(project);
    let baseline_drc = polish_drc_keys(project);
    let open_before = CopperGraph::of(project).airwires().len();
    let mut anchor = drc_defect_counts(project);
    let objects = (project.tracks.len() + project.vias.len() + layout::pads(project).len()).max(1);
    anchor.exact_budget =
        (POLISH_CHECK_WORK / objects).clamp(MIN_POLISH_EXACT_CHECKS, MAX_POLISH_EXACT_CHECKS);

    let mut target_nets: Vec<Id> = project
        .tracks
        .iter()
        .filter(|t| !t.locked)
        .map(|t| t.net)
        .filter(|n| scope.is_none_or(|s| s.contains(n)) && !protected_nets.contains(n))
        .collect::<BTreeSet<Id>>()
        .into_iter()
        .collect();
    target_nets.sort_unstable();
    let mut collapse_nets: Vec<Id> = target_nets.clone();
    collapse_nets.extend(
        project
            .tracks
            .iter()
            .filter(|t| !t.locked && jog_nets.contains(&t.net))
            .map(|t| t.net)
            .filter(|n| scope.is_none_or(|s| s.contains(n)))
            .collect::<BTreeSet<Id>>(),
    );
    collapse_nets.sort_unstable();
    collapse_nets.dedup();

    // Fold-backs and duplicates first: they are pure overlap, so removing
    // them changes no copper outline and never needs the exact DRC budget.
    let fold_nets: Vec<Id> = project
        .tracks
        .iter()
        .filter(|t| !t.locked)
        .map(|t| t.net)
        .filter(|n| scope.is_none_or(|s| s.contains(n)))
        .collect::<BTreeSet<Id>>()
        .into_iter()
        .collect();
    if !is_cancelled() {
        report.foldbacks_collapsed += collapse_foldbacks(project, &fold_nets, open_before);
    }

    // Every single edit inside each sub-pass is individually gated against BOTH
    // fast local DRC (`LocalDrcAnchor`) AND exact `polish_drc_keys` delta so one
    // failing candidate rolls back ONLY itself and never discards clean edits.

    // Pre-pass: widen spurious neckdown segments back to nominal net width
    // whenever clearance allows so artificially split chains merge before gloss.
    if !is_cancelled() {
        report.neckdowns_widened += widen_spurious_neckdowns(
            project,
            &target_nets,
            open_before,
            &mut anchor,
            &baseline_drc,
            cancel,
        );
    }

    // Bounded fixed-point Pareto gloss loop: each round monotonically reduces
    // vias, spurious neckdowns, bends/length, and micro-jogs, terminating as
    // soon as a full round makes zero edits.
    for _round in 0..MAX_GLOSS_OUTER_ROUNDS {
        if is_cancelled() {
            break;
        }
        let vias_before = report.vias_removed;
        let widen_before = report.neckdowns_widened;
        let clean_before = report.stairsteps_cleaned;
        let jogs_before = report.micro_jogs_collapsed;

        // 1. Full-branch 0-via collapse & multi-via excursion elimination.
        if !is_cancelled() {
            report.vias_removed += eliminate_redundant_vias(
                project,
                &target_nets,
                open_before,
                &mut anchor,
                &baseline_drc,
                cancel,
            );
        }

        // 2. Widen any newly freed spurious neckdown segments.
        if !is_cancelled() {
            report.neckdowns_widened += widen_spurious_neckdowns(
                project,
                &target_nets,
                open_before,
                &mut anchor,
                &baseline_drc,
                cancel,
            );
        }

        // 2b. Acute-bend flattening (V-notches, hairpins, acute pad entries).
        let acute_before = report.acute_bends_flattened;
        if !is_cancelled() {
            report.acute_bends_flattened += flatten_acute_bends(
                project,
                &target_nets,
                open_before,
                &mut anchor,
                &baseline_drc,
                cancel,
            );
        }

        // 3. Fixed-point stairstep, 45° zigzag, U-turn, full-chain octilinear
        //    visibility shortcut, collinear, vanishing-leg, and loop cleanup.
        if !is_cancelled() {
            report.stairsteps_cleaned += cleanup_polylines(
                project,
                &target_nets,
                open_before,
                &mut anchor,
                &baseline_drc,
                cancel,
            );
        }

        // 4. Fixed-point micro-jog elimination (< max(2.5 * width, 0.8 mm)).
        if !is_cancelled() {
            report.micro_jogs_collapsed += eliminate_micro_jogs(
                project,
                &target_nets,
                open_before,
                &mut anchor,
                &baseline_drc,
                cancel,
            );
        }

        // 4b. Jog collapse by line intersection (Z offsets, short corner
        //     chamfers, staircases).
        if !is_cancelled() {
            report.micro_jogs_collapsed += collapse_jogs(
                project,
                &collapse_nets,
                open_before,
                &mut anchor,
                &baseline_drc,
                cancel,
            );
        }

        // 4a. Sawtooth / bump flattening by lateral segment sliding.
        if !is_cancelled() {
            report.stairsteps_cleaned += flatten_sawtooth(
                project,
                &target_nets,
                open_before,
                &mut anchor,
                &baseline_drc,
                cancel,
            );
        }

        if report.vias_removed == vias_before
            && report.acute_bends_flattened == acute_before
            && report.neckdowns_widened == widen_before
            && report.stairsteps_cleaned == clean_before
            && report.micro_jogs_collapsed == jogs_before
        {
            break;
        }
    }

    // 5. Centerline SMD pad-exit alignment (run after polyline fixed-point so
    //    clean orthogonal pad exits are not shortcut back to diagonals).
    if !is_cancelled() {
        report.pad_exits_aligned = align_smd_pad_exits(
            project,
            &target_nets,
            open_before,
            &mut anchor,
            &baseline_drc,
            cancel,
        );
    }

    // 6. Gentle obstacle-centering relaxation (up to 2 passes).
    for _ in 0..2 {
        if is_cancelled() {
            break;
        }
        let centered = relax_wall_hugging_segments(
            project,
            &target_nets,
            open_before,
            &mut anchor,
            &baseline_drc,
            cancel,
        );
        report.segments_centered += centered;
        if centered == 0 {
            break;
        }
    }

    // 6b. Pad-exit alignment and centering slide segments and leave new
    //     short jogs behind; collapse them again.
    if !is_cancelled() {
        report.micro_jogs_collapsed += collapse_jogs(
            project,
            &collapse_nets,
            open_before,
            &mut anchor,
            &baseline_drc,
            cancel,
        );
    }

    // 7. Final acute-bend sweep: pad-exit alignment and centering may leave
    //    new acute joins.
    if !is_cancelled() {
        report.acute_bends_flattened += flatten_acute_bends(
            project,
            &target_nets,
            open_before,
            &mut anchor,
            &baseline_drc,
            cancel,
        );
    }

    // 7b. Fold-backs the later passes may have left behind.
    if !is_cancelled() {
        report.foldbacks_collapsed += collapse_foldbacks(project, &fold_nets, open_before);
    }

    // 8. Differential pairs (protected from single-net gloss) are pulled
    //    taut as a unit.
    let pair_list: Vec<[Id; 2]> = project
        .rules
        .diff_pairs
        .iter()
        .filter(|dp| scope.is_none_or(|s| s.contains(&dp.positive) || s.contains(&dp.negative)))
        .map(|dp| [dp.positive, dp.negative])
        .collect();
    if !pair_list.is_empty() && !is_cancelled() {
        report.acute_bends_flattened += flatten_pair_kinks(
            project,
            &pair_list,
            open_before,
            &mut anchor,
            &baseline_drc,
            cancel,
        );
    }

    // 9. Track 1 closed-form concentric parallel bundle 45° chamfering
    //    (b_k = a + k·(2 - √2)·p) and residual 90°-bend elimination, driven by
    //    incremental CopperJournal + SpatialDirtyBoxDrc with final exact DRC
    //    certification.
    if !is_cancelled() {
        report.right_angles_chamfered += chamfer_right_angle_bends_with_bundles(
            project,
            &target_nets,
            open_before,
            &baseline_drc,
            cancel,
        );
    }

    let length_after = total_track_length(project);
    report.length_saved_mm = round4((length_before - length_after).max(0.0));
    report
}

// ---------------------------------------------------------------------------
// Sub-pass 0: Spurious neckdown widening
// ---------------------------------------------------------------------------

/// Widen unlocked tracks that are narrower than their net-class nominal width
/// back to nominal whenever exact DRC clearance and rules allow. Preserves
/// genuine fine-pitch pad breakout neckdowns and impedance-constrained widths
/// while merging artificially width-split chains for cleaner downstream gloss.
fn widen_spurious_neckdowns(
    project: &mut Project,
    nets: &[Id],
    open_before: usize,
    anchor: &mut LocalDrcAnchor,
    baseline_drc: &BTreeMap<String, String>,
    cancel: Option<&AtomicBool>,
) -> usize {
    let mut widened = 0usize;

    for &net in nets {
        if widened >= MAX_NECKDOWN_WIDEN_EDITS || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
        {
            break;
        }
        let nominal = project
            .rules
            .track_width(layout::net_class(project, net))
            .value;
        if !nominal.is_finite() || nominal <= 0.0 {
            continue;
        }
        let nominal_nm = crate::units::Nm::from_mm_f64_rounded(nominal).unwrap_or_default();
        let mut narrow_by_layer: BTreeMap<CopperLayer, Vec<Id>> = BTreeMap::new();
        for t in &project.tracks {
            if t.net == net && !t.locked && t.width_mm() + 1e-4 < nominal {
                narrow_by_layer.entry(t.layer).or_default().push(t.id);
            }
        }
        if narrow_by_layer.is_empty() {
            continue;
        }

        for (_layer, mut ids) in narrow_by_layer {
            if widened >= MAX_NECKDOWN_WIDEN_EDITS
                || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
            {
                break;
            }
            ids.sort_unstable();

            // Fast batch attempt: try widening all narrow tracks on `(net, layer)` together.
            if ids.len() >= 2 {
                let id_set: BTreeSet<Id> = ids.iter().copied().collect();
                let mut trial = project.clone();
                for t in &mut trial.tracks {
                    if id_set.contains(&t.id) {
                        t.width_nm = nominal_nm;
                    }
                }
                if router::check_committed(&trial, &id_set, &BTreeSet::new()).is_ok()
                    && candidate_valid(&trial, open_before, anchor, baseline_drc)
                {
                    *project = trial;
                    anchor.sync_copper(project);
                    widened += ids.len();
                    continue;
                }
            }

            // Per-track fallback: widen every individual track that clears exact DRC.
            for tid in ids {
                if widened >= MAX_NECKDOWN_WIDEN_EDITS
                    || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
                {
                    break;
                }
                let mut trial = project.clone();
                let Some(tr) = trial.tracks.iter_mut().find(|t| t.id == tid) else {
                    continue;
                };
                if tr.width_mm() + 1e-4 >= nominal {
                    continue;
                }
                tr.width_nm = nominal_nm;
                let mut changed = BTreeSet::new();
                changed.insert(tid);
                if router::check_committed(&trial, &changed, &BTreeSet::new()).is_ok()
                    && candidate_valid(&trial, open_before, anchor, baseline_drc)
                {
                    *project = trial;
                    anchor.sync_copper(project);
                    widened += 1;
                }
            }
        }
    }
    widened
}

// ---------------------------------------------------------------------------
// Sub-pass 1: Full-branch 0-via collapse & multi-via excursion elimination
// ---------------------------------------------------------------------------

fn via_touches_own_fill(project: &Project, net: Id, pos: Point) -> bool {
    project
        .fills
        .iter()
        .any(|f| f.net == Some(net) && fill_covers_point(project, f, pos))
}

#[allow(clippy::too_many_arguments)]
fn route_single_layer_replacement(
    trial: &Project,
    net: Id,
    from: Point,
    to: Point,
    width: f64,
    layer: CopperLayer,
    old_total_len: f64,
    max_total_len: f64,
    open_before: usize,
    anchor: &LocalDrcAnchor,
    baseline_drc: &BTreeMap<String, String>,
) -> Option<Project> {
    let index = RouteIndex::of(trial);
    let mut best: Option<(f64, Project)> = None;
    for &mode in &[RouteMode::Ignore, RouteMode::Walkaround] {
        for &flipped in &[false, true] {
            let mut probe = trial.clone();
            let step_req = RouteStepRequest {
                net,
                head: from,
                to,
                width,
                layer,
                posture: Posture::Diagonal,
                flipped,
                via: None,
                via_layer: None,
                mode,
                move_vias: false,
                max_detour: Some(1.6),
            };
            let plan = router::plan(&probe, &index, &step_req);
            let applied = distance(plan.end, to) <= 0.02
                && (!plan.edits.add.is_empty() || !plan.edits.replace.is_empty())
                && apply_routes(&mut probe, plan.edits).is_ok();
            if !applied {
                continue;
            }
            let new_len = total_track_length(&probe);
            if new_len <= max_total_len
                && new_len <= old_total_len * 1.35 + 2.0
                && candidate_valid(&probe, open_before, anchor, baseline_drc)
            {
                let score = new_len + (probe.tracks.len() as f64) * 0.1;
                if best.as_ref().is_none_or(|(bs, _)| score + 1e-6 < *bs) {
                    best = Some((score, probe));
                }
            }
        }
        // Prefer crisp 0-shove Ignore result whenever one succeeds cleanly.
        if best.is_some() {
            break;
        }
    }
    best.map(|(_, p)| p)
}

fn eliminate_redundant_vias(
    project: &mut Project,
    nets: &[Id],
    open_before: usize,
    anchor: &mut LocalDrcAnchor,
    baseline_drc: &BTreeMap<String, String>,
    cancel: Option<&AtomicBool>,
) -> usize {
    let mut removed = 0usize;
    let mut attempts = 0usize;
    let pads = layout::pads(project);

    for &net in nets {
        if attempts >= MAX_REDUNDANT_VIA_ATTEMPTS
            || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
        {
            break;
        }
        if !project.vias.iter().any(|v| v.net == net && !v.locked) {
            continue;
        }

        let foreign_planes = plane_layers_for(project, &[net]);
        let allowed_layers = net_constraints(project, net, None)
            .map(|(ls, _)| ls)
            .unwrap_or_else(|_| project.stackup.layers());
        let allowed_signal: BTreeSet<CopperLayer> = allowed_layers
            .iter()
            .copied()
            .filter(|l| !foreign_planes.contains(l))
            .collect();
        if allowed_signal.is_empty() {
            continue;
        }

        // Strategy A: Full-branch 0-via collapse across any unbranched
        // pad-to-pad / junction-to-junction path containing >= 1 unlocked vias
        // (handles 1-via-to-TH, 2-via, and 3+-via hopping branches cleanly).
        let mut tried_branches: BTreeSet<Vec<Id>> = BTreeSet::new();
        for _ in 0..32 {
            if attempts >= MAX_REDUNDANT_VIA_ATTEMPTS
                || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
            {
                break;
            }
            let Some(branch) =
                find_collapsible_via_branch(project, &pads, net, &allowed_signal, &tried_branches)
            else {
                break;
            };
            let mut key: Vec<Id> = branch.via_ids.iter().copied().collect();
            key.sort_unstable();
            tried_branches.insert(key);
            attempts += 1;

            let old_total = total_track_length(project);
            let max_total = old_total + branch.branch_len * 0.25 + 1.5;
            let mut trial = project.clone();
            trial.vias.retain(|v| !branch.via_ids.contains(&v.id));
            trial.tracks.retain(|t| !branch.track_ids.contains(&t.id));

            for &target_layer in &branch.candidate_layers {
                if let Some(probe) = route_single_layer_replacement(
                    &trial,
                    net,
                    branch.start_pt,
                    branch.end_pt,
                    branch.width,
                    target_layer,
                    old_total,
                    max_total,
                    open_before,
                    anchor,
                    baseline_drc,
                ) {
                    *project = probe;
                    anchor.sync_copper(project);
                    removed += branch.via_ids.len();
                    break;
                }
            }
        }

        // Strategy B: Multi-via excursion collapse between any two unlocked
        // vias sharing a common non-plane `main_layer` (also catches 2-via and
        // 3+-via intermediate hops inside branches that require >= 1 via).
        let mut tried_pairs: BTreeSet<(Id, Id)> = BTreeSet::new();
        for _ in 0..32 {
            if attempts >= MAX_REDUNDANT_VIA_ATTEMPTS
                || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
            {
                break;
            }
            let Some(jog) =
                find_redundant_via_jog(project, &pads, net, &allowed_signal, &tried_pairs)
            else {
                break;
            };
            let pair_key = if jog.via_a.id <= jog.via_b.id {
                (jog.via_a.id, jog.via_b.id)
            } else {
                (jog.via_b.id, jog.via_a.id)
            };
            tried_pairs.insert(pair_key);
            attempts += 1;

            let old_total = total_track_length(project);
            let max_total = old_total * 1.35 + 2.0;
            let mut trial = project.clone();
            trial.vias.retain(|v| !jog.via_ids.contains(&v.id));
            trial
                .tracks
                .retain(|t| !jog.bridge_track_ids.contains(&t.id));

            if let Some(probe) = route_single_layer_replacement(
                &trial,
                net,
                jog.via_a.position_mm(),
                jog.via_b.position_mm(),
                jog.width,
                jog.main_layer,
                old_total,
                max_total,
                open_before,
                anchor,
                baseline_drc,
            ) {
                *project = probe;
                anchor.sync_copper(project);
                removed += jog.via_ids.len();
            }
        }
    }
    removed
}

struct ViaBranch {
    start_pt: Point,
    end_pt: Point,
    width: f64,
    branch_len: f64,
    via_ids: BTreeSet<Id>,
    track_ids: BTreeSet<Id>,
    candidate_layers: Vec<CopperLayer>,
}

/// Find a maximal unbranched multi-layer branch on `net` containing `>= 1`
/// unlocked interior vias whose two terminal anchors (pads or T-junctions)
/// share at least one allowed non-plane signal layer.
fn find_collapsible_via_branch(
    project: &Project,
    pads: &[WorldPad],
    net: Id,
    allowed_signal: &BTreeSet<CopperLayer>,
    tried_branches: &BTreeSet<Vec<Id>>,
) -> Option<ViaBranch> {
    let stack = project.stackup.layers();
    let net_tracks: Vec<&Track> = project.tracks.iter().filter(|t| t.net == net).collect();
    let net_vias: Vec<&Via> = project.vias.iter().filter(|v| v.net == net).collect();
    if net_tracks.is_empty() || net_vias.is_empty() {
        return None;
    }

    let mut pad_layers_by_q: BTreeMap<(i64, i64), BTreeSet<CopperLayer>> = BTreeMap::new();
    for p in pads {
        if p.net != net {
            continue;
        }
        let q = quant_pt(p.position);
        let entry = pad_layers_by_q.entry(q).or_default();
        for &l in allowed_signal {
            if p.on(l) {
                entry.insert(l);
            }
        }
    }

    let mut adj_2d: BTreeMap<(i64, i64), Vec<usize>> = BTreeMap::new();
    for (idx, t) in net_tracks.iter().enumerate() {
        adj_2d.entry(quant_pt(t.start_mm())).or_default().push(idx);
        adj_2d.entry(quant_pt(t.end_mm())).or_default().push(idx);
    }

    let mut via_by_q: BTreeMap<(i64, i64), usize> = BTreeMap::new();
    for (vi, v) in net_vias.iter().enumerate() {
        via_by_q.insert(quant_pt(v.position_mm()), vi);
    }

    let is_interior_node = |q: (i64, i64)| -> bool {
        if pad_layers_by_q.contains_key(&q) {
            return false;
        }
        let Some(inc) = adj_2d.get(&q) else {
            return false;
        };
        if inc.len() != 2 {
            return false;
        }
        let t0 = net_tracks[inc[0]];
        let t1 = net_tracks[inc[1]];
        if t0.locked || t1.locked {
            return false;
        }
        if let Some(&vi) = via_by_q.get(&q) {
            let v = net_vias[vi];
            if v.locked || via_touches_own_fill(project, net, v.position_mm()) {
                return false;
            }
            v.on(t0.layer, &stack) && v.on(t1.layer, &stack)
        } else {
            t0.layer == t1.layer
        }
    };

    let nominal = project
        .rules
        .track_width(layout::net_class(project, net))
        .value;

    let mut sorted_vias: Vec<(usize, Id)> = net_vias
        .iter()
        .enumerate()
        .filter(|(_, v)| !v.locked)
        .map(|(i, v)| (i, v.id))
        .collect();
    sorted_vias.sort_by_key(|&(_, id)| id);

    for (vi, _) in sorted_vias {
        let seed_via = net_vias[vi];
        let q_seed = quant_pt(seed_via.position_mm());
        if !is_interior_node(q_seed) {
            continue;
        }
        let Some(inc0) = adj_2d.get(&q_seed) else {
            continue;
        };
        if inc0.len() != 2 {
            continue;
        }

        // Walk both directions from `q_seed` until reaching terminal endpoints.
        let mut branch_tracks: BTreeSet<Id> = BTreeSet::new();
        let mut branch_vias: BTreeSet<Id> = BTreeSet::new();
        branch_vias.insert(seed_via.id);
        let mut branch_len = 0.0_f64;
        let mut width = nominal;

        let mut walk_arm = |start_track_idx: usize| -> Option<((i64, i64), Point, CopperLayer)> {
            let mut cur_ti = start_track_idx;
            let mut prev_q = q_seed;
            for _ in 0..256 {
                let tr = net_tracks[cur_ti];
                if tr.locked {
                    return None;
                }
                if !branch_tracks.insert(tr.id) {
                    return None;
                }
                let tr_start = tr.start_mm();
                let tr_end = tr.end_mm();
                branch_len += distance(tr_start, tr_end);
                width = width.max(tr.width_mm());
                let (next_pt, next_q) = if quant_pt(tr_start) == prev_q {
                    (tr_end, quant_pt(tr_end))
                } else {
                    (tr_start, quant_pt(tr_start))
                };
                if !is_interior_node(next_q) {
                    return Some((next_q, next_pt, tr.layer));
                }
                if let Some(&nvi) = via_by_q.get(&next_q) {
                    branch_vias.insert(net_vias[nvi].id);
                }
                let inc = adj_2d.get(&next_q)?;
                let &next_ti = inc.iter().find(|&&ti| ti != cur_ti)?;
                prev_q = next_q;
                cur_ti = next_ti;
            }
            None
        };

        let Some((q_a, pt_a, layer_a)) = walk_arm(inc0[0]) else {
            continue;
        };
        let Some((q_b, pt_b, layer_b)) = walk_arm(inc0[1]) else {
            continue;
        };
        if q_a == q_b || branch_vias.is_empty() || branch_tracks.is_empty() {
            continue;
        }
        let mut key: Vec<Id> = branch_vias.iter().copied().collect();
        key.sort_unstable();
        if tried_branches.contains(&key) {
            continue;
        }

        let layers_a: BTreeSet<CopperLayer> = if let Some(pl) = pad_layers_by_q.get(&q_a) {
            pl.clone()
        } else if allowed_signal.contains(&layer_a) {
            BTreeSet::from([layer_a])
        } else {
            BTreeSet::new()
        };
        let layers_b: BTreeSet<CopperLayer> = if let Some(pl) = pad_layers_by_q.get(&q_b) {
            pl.clone()
        } else if allowed_signal.contains(&layer_b) {
            BTreeSet::from([layer_b])
        } else {
            BTreeSet::new()
        };
        let mut candidate_layers: Vec<CopperLayer> =
            layers_a.intersection(&layers_b).copied().collect();
        if candidate_layers.is_empty() {
            continue;
        }
        // Prefer Top, then Bottom, then inner layers in stack order.
        candidate_layers.sort_by_key(|&l| match l {
            CopperLayer::Top => 0usize,
            CopperLayer::Bottom => 1usize,
            _ => 2usize,
        });

        return Some(ViaBranch {
            start_pt: pt_a,
            end_pt: pt_b,
            width,
            branch_len,
            via_ids: branch_vias,
            track_ids: branch_tracks,
            candidate_layers,
        });
    }
    None
}

struct ViaJog {
    via_a: Via,
    via_b: Via,
    main_layer: CopperLayer,
    width: f64,
    via_ids: BTreeSet<Id>,
    bridge_track_ids: BTreeSet<Id>,
}

/// Find an unlocked 2-via or multi-via excursion on `net`: two unlocked vias
/// `(va, vb)` that both connect to a common non-plane `main_layer`, joined by
/// an isolated unlocked excursion subgraph off `main_layer` (possibly crossing
/// intermediate unlocked vias on other layers, with no pads or external leaks).
fn find_redundant_via_jog(
    project: &Project,
    pads: &[WorldPad],
    net: Id,
    allowed_signal: &BTreeSet<CopperLayer>,
    tried_pairs: &BTreeSet<(Id, Id)>,
) -> Option<ViaJog> {
    let vias: Vec<&Via> = project
        .vias
        .iter()
        .filter(|v| {
            v.net == net && !v.locked && !via_touches_own_fill(project, net, v.position_mm())
        })
        .collect();
    if vias.len() < 2 {
        return None;
    }
    let net_tracks: Vec<&Track> = project.tracks.iter().filter(|t| t.net == net).collect();
    let all_net_vias: Vec<&Via> = project.vias.iter().filter(|v| v.net == net).collect();

    // Group tracks touching each via by layer.
    let via_layers = |v: &Via| -> BTreeMap<CopperLayer, Vec<&Track>> {
        let mut by_l: BTreeMap<CopperLayer, Vec<&Track>> = BTreeMap::new();
        let tol = (v.diameter_mm() * 0.5).max(0.05);
        let v_pos = v.position_mm();
        for &t in &net_tracks {
            if distance(t.start_mm(), v_pos) <= tol || distance(t.end_mm(), v_pos) <= tol {
                by_l.entry(t.layer).or_default().push(t);
            }
        }
        by_l
    };

    let mut sorted_vias = vias;
    sorted_vias.sort_by_key(|v| v.id);

    for i in 0..sorted_vias.len() {
        let va = sorted_vias[i];
        let la = via_layers(va);
        if la.len() < 2 {
            continue;
        }
        for vb in &sorted_vias[(i + 1)..] {
            let pair_key = if va.id <= vb.id {
                (va.id, vb.id)
            } else {
                (vb.id, va.id)
            };
            if tried_pairs.contains(&pair_key) {
                continue;
            }
            let lb = via_layers(vb);
            if lb.len() < 2 {
                continue;
            }
            // Any shared non-plane allowed layer can serve as `main_layer`.
            let common_mains: Vec<CopperLayer> = la
                .keys()
                .copied()
                .filter(|l| lb.contains_key(l) && allowed_signal.contains(l))
                .collect();
            for main_layer in common_mains {
                // Ensure no pad at `va` or `vb` depends on a non-main layer.
                let pad_off_main_at_via = pads.iter().any(|p| {
                    p.net == net
                        && !p.on(main_layer)
                        && (distance(p.position, va.position_mm()) <= va.diameter_mm()
                            || distance(p.position, vb.position_mm()) <= vb.diameter_mm())
                });
                if pad_off_main_at_via {
                    continue;
                }
                if let Some((bridge_ids, interior_vias, width)) = trace_isolated_excursion(
                    project,
                    &net_tracks,
                    &all_net_vias,
                    pads,
                    net,
                    main_layer,
                    va,
                    vb,
                ) {
                    let mut via_ids = interior_vias;
                    via_ids.insert(va.id);
                    via_ids.insert(vb.id);
                    return Some(ViaJog {
                        via_a: va.clone(),
                        via_b: (*vb).clone(),
                        main_layer,
                        width,
                        via_ids,
                        bridge_track_ids: bridge_ids,
                    });
                }
            }
        }
    }
    None
}

/// Trace an isolated unlocked excursion off `main_layer` from `va` to `vb`
/// (allowing intermediate unlocked vias that do not touch pads, locked copper,
/// own-plane fills, or `main_layer` outside `va`/`vb`).
#[allow(clippy::too_many_arguments)]
fn trace_isolated_excursion(
    project: &Project,
    net_tracks: &[&Track],
    all_net_vias: &[&Via],
    pads: &[WorldPad],
    net: Id,
    main_layer: CopperLayer,
    va: &Via,
    vb: &Via,
) -> Option<(BTreeSet<Id>, BTreeSet<Id>, f64)> {
    let off_tracks: Vec<&Track> = net_tracks
        .iter()
        .copied()
        .filter(|t| t.layer != main_layer)
        .collect();
    if off_tracks.is_empty() {
        return None;
    }

    let mut visited_tracks: BTreeSet<Id> = BTreeSet::new();
    let mut interior_vias: BTreeSet<Id> = BTreeSet::new();
    let mut visited_nodes: BTreeSet<(CopperLayer, (i64, i64))> = BTreeSet::new();
    let mut frontier: Vec<(CopperLayer, Point)> = Vec::new();
    let mut width = 0.0_f64;
    let mut reached_b = false;

    let va_pos = va.position_mm();
    let vb_pos = vb.position_mm();
    // Seed with every off-main layer track incident to `va`.
    for &t in &off_tracks {
        if distance(t.start_mm(), va_pos) <= 0.05 || distance(t.end_mm(), va_pos) <= 0.05 {
            let key = (t.layer, quant_pt(va_pos));
            if visited_nodes.insert(key) {
                frontier.push((t.layer, va_pos));
            }
        }
    }
    if frontier.is_empty() {
        return None;
    }

    while let Some((cur_layer, pt)) = frontier.pop() {
        for &t in &off_tracks {
            if t.layer != cur_layer || visited_tracks.contains(&t.id) {
                continue;
            }
            let t_start = t.start_mm();
            let t_end = t.end_mm();
            let other = if distance(t_start, pt) <= 0.05 {
                t_end
            } else if distance(t_end, pt) <= 0.05 {
                t_start
            } else {
                continue;
            };
            if t.locked {
                return None;
            }
            visited_tracks.insert(t.id);
            width = width.max(t.width_mm());

            if distance(other, vb_pos) <= 0.05 {
                reached_b = true;
                continue;
            }
            if distance(other, va_pos) <= 0.05 {
                continue;
            }

            // Interior point must not touch a pad on `cur_layer` or a `main_layer` track.
            if pads
                .iter()
                .any(|p| p.net == net && p.on(cur_layer) && distance(p.position, other) <= 0.15)
            {
                return None;
            }
            if net_tracks.iter().any(|mt| {
                mt.layer == main_layer
                    && (distance(mt.start_mm(), other) <= 0.05
                        || distance(mt.end_mm(), other) <= 0.05)
            }) {
                return None;
            }

            // If an intermediate via sits at `other`, traverse across it if unlocked and not a plane stitch.
            if let Some(&iv) = all_net_vias.iter().find(|v| {
                v.id != va.id
                    && v.id != vb.id
                    && distance(v.position_mm(), other) <= v.diameter_mm() * 0.6
            }) {
                let iv_pos = iv.position_mm();
                if iv.locked || via_touches_own_fill(project, net, iv_pos) {
                    return None;
                }
                if pads
                    .iter()
                    .any(|p| p.net == net && distance(p.position, iv_pos) <= iv.diameter_mm())
                {
                    return None;
                }
                interior_vias.insert(iv.id);
                for &ot in &off_tracks {
                    if !visited_tracks.contains(&ot.id)
                        && (distance(ot.start_mm(), iv_pos) <= 0.05
                            || distance(ot.end_mm(), iv_pos) <= 0.05)
                    {
                        let nkey = (ot.layer, quant_pt(iv_pos));
                        if visited_nodes.insert(nkey) {
                            frontier.push((ot.layer, iv_pos));
                        }
                    }
                }
            }

            let nkey = (cur_layer, quant_pt(other));
            if visited_nodes.insert(nkey) {
                frontier.push((cur_layer, other));
            }
        }
    }

    if !reached_b || visited_tracks.is_empty() || width <= 0.0 {
        return None;
    }

    // Verify no unvisited off-main track touches `va`, `vb`, or any interior node.
    let qa = quant_pt(va_pos);
    let qb = quant_pt(vb_pos);
    let mut interior_qs: BTreeSet<(i64, i64)> = BTreeSet::new();
    for &t in &off_tracks {
        if visited_tracks.contains(&t.id) {
            interior_qs.insert(quant_pt(t.start_mm()));
            interior_qs.insert(quant_pt(t.end_mm()));
        }
    }
    for &t in &off_tracks {
        if visited_tracks.contains(&t.id) {
            continue;
        }
        let qs = quant_pt(t.start_mm());
        let qe = quant_pt(t.end_mm());
        if qs == qa
            || qe == qa
            || qs == qb
            || qe == qb
            || interior_qs.contains(&qs)
            || interior_qs.contains(&qe)
        {
            return None;
        }
    }

    Some((visited_tracks, interior_vias, width))
}

// ---------------------------------------------------------------------------
// Chain extraction for polyline gloss sub-passes 2, 3, 4, 5
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct TrackChain {
    net: Id,
    layer: CopperLayer,
    width: f64,
    track_ids: Vec<Id>,
    points: Vec<Point>,
}

/// Extract maximal simple unlocked degree-2 track chains on `net`, stopping at
/// pads, vias, T-junctions, layer changes, width changes, or locked tracks.
fn extract_chains(project: &Project, net: Id) -> Vec<TrackChain> {
    let pads = layout::pads(project);
    let mut fixed_anchors: BTreeSet<(CopperLayer, (i64, i64))> = BTreeSet::new();
    let layers = project.stackup.layers();
    for p in &pads {
        if p.net != net {
            continue;
        }
        let q = quant_pt(p.position);
        for &l in &layers {
            if p.on(l) {
                fixed_anchors.insert((l, q));
            }
        }
    }
    for v in &project.vias {
        if v.net != net {
            continue;
        }
        let q = quant_pt(v.position_mm());
        for &l in &layers {
            if v.on(l, &layers) {
                fixed_anchors.insert((l, q));
            }
        }
    }

    // Group all tracks of `net` by layer.
    let mut by_layer: BTreeMap<CopperLayer, Vec<&Track>> = BTreeMap::new();
    for t in &project.tracks {
        if t.net == net {
            by_layer.entry(t.layer).or_default().push(t);
        }
    }

    let mut chains = Vec::new();
    for (layer, mut tracks) in by_layer {
        tracks.sort_by_key(|t| t.id);
        let mut adj: BTreeMap<(i64, i64), Vec<usize>> = BTreeMap::new();
        for (idx, t) in tracks.iter().enumerate() {
            adj.entry(quant_pt(t.start_mm())).or_default().push(idx);
            adj.entry(quant_pt(t.end_mm())).or_default().push(idx);
        }

        let is_junction = |q: (i64, i64), width: f64| -> bool {
            if fixed_anchors.contains(&(layer, q)) {
                return true;
            }
            let Some(inc) = adj.get(&q) else {
                return true;
            };
            if inc.len() != 2 {
                return true;
            }
            let t0 = tracks[inc[0]];
            let t1 = tracks[inc[1]];
            t0.locked
                || t1.locked
                || (t0.width_mm() - width).abs() > 1e-9
                || (t1.width_mm() - width).abs() > 1e-9
        };

        let mut used = vec![false; tracks.len()];
        for start_idx in 0..tracks.len() {
            if used[start_idx] || tracks[start_idx].locked {
                continue;
            }
            let w = tracks[start_idx].width_mm();
            // Walk backward to one chain end, then forward to the other.
            let mut chain_indices: Vec<usize> = vec![start_idx];
            let mut chain_pts: Vec<Point> =
                vec![tracks[start_idx].start_mm(), tracks[start_idx].end_mm()];
            used[start_idx] = true;

            // Extend forward from the tail.
            loop {
                let tail = *chain_pts.last().unwrap_or(&[0.0, 0.0]);
                let qt = quant_pt(tail);
                if is_junction(qt, w) {
                    break;
                }
                let Some(inc) = adj.get(&qt) else { break };
                let Some(&next_idx) = inc.iter().find(|&&i| !used[i]) else {
                    break;
                };
                used[next_idx] = true;
                let nt = tracks[next_idx];
                let next_pt = if quant_pt(nt.start_mm()) == qt {
                    nt.end_mm()
                } else {
                    nt.start_mm()
                };
                chain_indices.push(next_idx);
                chain_pts.push(next_pt);
            }

            // Extend backward from the head.
            loop {
                let head = *chain_pts.first().unwrap_or(&[0.0, 0.0]);
                let qh = quant_pt(head);
                if is_junction(qh, w) {
                    break;
                }
                let Some(inc) = adj.get(&qh) else { break };
                let Some(&prev_idx) = inc.iter().find(|&&i| !used[i]) else {
                    break;
                };
                used[prev_idx] = true;
                let pt = tracks[prev_idx];
                let prev_pt = if quant_pt(pt.end_mm()) == qh {
                    pt.start_mm()
                } else {
                    pt.end_mm()
                };
                chain_indices.insert(0, prev_idx);
                chain_pts.insert(0, prev_pt);
            }

            chains.push(TrackChain {
                net,
                layer,
                width: w,
                track_ids: chain_indices.into_iter().map(|i| tracks[i].id).collect(),
                points: chain_pts,
            });
        }
    }
    chains
}

/// Replace `chain` in `project` with `new_points` on a forked copy; commits
/// ONLY when `apply_routes` succeeds, octilinearity is preserved, connectivity
/// is preserved, and zero new DRC findings are introduced.
fn try_commit_chain(
    project: &mut Project,
    chain: &TrackChain,
    new_points: &[Point],
    open_before: usize,
    anchor: &mut LocalDrcAnchor,
    baseline_drc: &BTreeMap<String, String>,
) -> bool {
    let cleaned = simplify_polyline(new_points);
    if cleaned.len() < 2 {
        return false;
    }
    if points_equal(&chain.points, &cleaned) {
        return false;
    }
    // Never degrade an octilinear chain into non-octilinear angles.
    if is_all_octilinear(&chain.points) && !is_all_octilinear(&cleaned) {
        return false;
    }
    let mut edits = RouteEditSet::default();
    edits.remove.extend(chain.track_ids.iter().copied());
    for w in cleaned.windows(2) {
        if distance(w[0], w[1]) >= MIN_SEGMENT_MM {
            edits.add.push(RouteRequest {
                net: chain.net,
                start: w[0],
                end: w[1],
                width: chain.width,
                layer: chain.layer,
            });
        }
    }
    if edits.add.is_empty() {
        return false;
    }
    let mut journal = CopperJournal::new();
    let mark = journal.mark(project);
    if journal.apply_route_edits(project, edits).is_err() {
        journal.rollback(project, mark);
        return false;
    }
    if candidate_valid(project, open_before, anchor, baseline_drc) {
        journal.commit();
        anchor.sync_copper(project);
        true
    } else {
        journal.rollback(project, mark);
        false
    }
}

// ---------------------------------------------------------------------------
// Sub-pass 2: Collinear, vanishing-leg, loop, U-turn, stairstep, 45° zigzag,
//             and multi-segment octilinear shortcut cleanup
// ---------------------------------------------------------------------------

/// Fast geometric obstacle pre-filter for a proposed octilinear bridge so
/// obviously blocked shortcuts are rejected in microseconds before running
/// full project cloning and exact DRC verification.
fn bridge_obstacles_clear(
    obstacles: &Obstacles,
    rules: &BoardRules<'_>,
    chain: &TrackChain,
    bridge: &[Point],
) -> bool {
    bridge.windows(2).all(|w| {
        distance(w[0], w[1]) < MIN_SEGMENT_MM
            || obstacles
                .conflict(rules, chain.net, chain.layer, w[0], w[1], chain.width)
                .is_none()
    })
}

fn cleanup_polylines(
    project: &mut Project,
    nets: &[Id],
    open_before: usize,
    anchor: &mut LocalDrcAnchor,
    baseline_drc: &BTreeMap<String, String>,
    cancel: Option<&AtomicBool>,
) -> usize {
    let mut cleaned = 0usize;
    let mut obstacles = Obstacles::of(project);

    for &net in nets {
        if cleaned >= MAX_CHAIN_CLEANUP_EDITS || cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }
        // Iterate each net to a bounded Pareto fixed point (monotonic decrease
        // in bends / length) instead of stopping after a single peephole edit.
        for _iter in 0..MAX_CHAIN_FIXED_POINT_ITERS {
            if cleaned >= MAX_CHAIN_CLEANUP_EDITS
                || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
            {
                break;
            }
            let mut net_changed = false;
            let chains = extract_chains(project, net);
            for chain in chains {
                if cleaned >= MAX_CHAIN_CLEANUP_EDITS
                    || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
                {
                    break;
                }
                if chain.points.len() < 3 {
                    continue;
                }
                // Step A: basic simplification (vanishing legs, collinear merges, loops).
                let best = simplify_polyline(&chain.points);
                // Step B: U-turn, 90° stairstep, and 45° zigzag collapse.
                if best.len() >= 4 {
                    let mut committed = false;
                    for alt in [false, true] {
                        if let Some(shortened) = collapse_uturns_and_stairsteps(&best, alt)
                            && !has_acute(&shortened)
                            && try_commit_chain(
                                project,
                                &chain,
                                &shortened,
                                open_before,
                                anchor,
                                baseline_drc,
                            )
                        {
                            cleaned += 1;
                            committed = true;
                            net_changed = true;
                            obstacles = Obstacles::of(project);
                            break;
                        }
                    }
                    if committed {
                        continue;
                    }
                }
                // Step C: Full-chain octilinear visibility shortcutting (`span = n-1..=2`).
                if best.len() >= 3
                    && try_shortcut_chain(
                        project,
                        &obstacles,
                        &chain,
                        &best,
                        open_before,
                        anchor,
                        baseline_drc,
                    )
                {
                    cleaned += 1;
                    net_changed = true;
                    obstacles = Obstacles::of(project);
                    continue;
                }
                if !points_equal(&chain.points, &best)
                    && try_commit_chain(project, &chain, &best, open_before, anchor, baseline_drc)
                {
                    cleaned += 1;
                    net_changed = true;
                    obstacles = Obstacles::of(project);
                }
            }
            if !net_changed {
                break;
            }
        }
    }
    cleaned
}

/// Try replacing any full-chain span `pts[i..=j]` (`span = (n-1)..=2`, longest
/// first) with a cleaner 1- or 2-segment octilinear bridge when it strictly
/// improves the Pareto objective `(fewer bends with non-longer length)` or
/// `(strictly shorter with non-more bends)` and passes exact per-edit DRC.
fn try_shortcut_chain(
    project: &mut Project,
    obstacles: &Obstacles,
    chain: &TrackChain,
    pts: &[Point],
    open_before: usize,
    anchor: &mut LocalDrcAnchor,
    baseline_drc: &BTreeMap<String, String>,
) -> bool {
    let n = pts.len();
    if n < 3 {
        return false;
    }
    let old_total = poly_len(pts);
    let max_span = n - 1;
    for span in (2..=max_span).rev() {
        for i in 0..=(n - 1 - span) {
            let j = i + span;
            let sub = &pts[i..=j];
            let sub_old = poly_len(sub);
            let old_max_diag = max_diagonal_seg_len(sub);
            let sub_monotonic_clean = span <= 3
                && sub.windows(2).all(|w| distance(w[0], w[1]) >= JOG_MM)
                && sub.windows(3).all(|w| {
                    unit(w[0], w[1])
                        .zip(unit(w[1], w[2]))
                        .is_some_and(|(u1, u2)| dot(u1, u2) > 0.0)
                });
            let mut bridges: Vec<Vec<Point>> = Vec::with_capacity(4);
            if let Some(b) = chamfered_ortho_bridge(pts[i], pts[j], false) {
                bridges.push(b);
            }
            if let Some(b) = chamfered_ortho_bridge(pts[i], pts[j], true) {
                bridges.push(b);
            }
            bridges.push(octilinear_bridge(pts[i], pts[j]));
            bridges.push(octilinear_bridge_alt(pts[i], pts[j]));
            for bridge in bridges {
                if span == 2 && bridge.len() >= 3 {
                    continue;
                }
                let new_max_diag = max_diagonal_seg_len(&bridge);
                // Never degrade a clean monotonic chamfered orthogonal corner
                // (`H-45°-V` or `V-45°-H`) back into a giant diagonal sweep.
                if sub_monotonic_clean && new_max_diag > old_max_diag.max(4.5) + 0.5 {
                    continue;
                }
                let sub_new = poly_len(&bridge);
                let has_short_seg = sub
                    .windows(2)
                    .any(|w| distance(w[0], w[1]) < (2.5 * chain.width).max(0.8));
                let fewer_bends = (span >= 4 || (span == 3 && has_short_seg))
                    && bridge.len() < (j - i + 1)
                    && sub_new <= sub_old + 0.02;
                let shorter = sub_new + 0.02 < sub_old;
                if !fewer_bends && !shorter {
                    continue;
                }
                let mut cand = pts[..i].to_vec();
                cand.extend(bridge.iter().copied());
                cand.extend_from_slice(&pts[(j + 1)..]);
                let cand = simplify_polyline(&cand);
                let new_total = poly_len(&cand);
                let pareto_better = (cand.len() < pts.len() && new_total <= old_total + 0.02)
                    || (new_total + 0.02 < old_total && cand.len() <= pts.len());
                if !pareto_better || has_acute(&cand) {
                    continue;
                }
                let clear = {
                    let rules = BoardRules::of(project);
                    bridge_obstacles_clear(obstacles, &rules, chain, &bridge)
                };
                if clear
                    && try_commit_chain(project, chain, &cand, open_before, anchor, baseline_drc)
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Detect and collapse U-turns (`A -> B -> C -> D` where `AB` and `CD` run
/// antiparallel), 90° stairsteps (`H-V-H-V`), and 45° zigzags (`H-45-H-45`,
/// `V-45-V-45`, `45-H-45-H`, `45-135-45-135`) into clean shorter octilinear runs.
fn collapse_uturns_and_stairsteps(pts: &[Point], alt_bridge: bool) -> Option<Vec<Point>> {
    let orig_len = poly_len(pts);
    let orig_verts = pts.len();
    let mut cur = pts.to_vec();
    let mut changed = false;
    let make_bridge = |a: Point, b: Point| {
        if alt_bridge {
            octilinear_bridge_alt(a, b)
        } else {
            octilinear_bridge(a, b)
        }
    };

    // 1. U-turn pockets: 4 consecutive vertices [i..i+4] where seg(i,i+1) · seg(i+2,i+3) < -0.5.
    let mut i = 0usize;
    while i + 3 < cur.len() {
        let (a, b, c, d) = (cur[i], cur[i + 1], cur[i + 2], cur[i + 3]);
        if let (Some(u1), Some(u3)) = (unit(a, b), unit(c, d))
            && dot(u1, u3) < -0.5
        {
            let bridge = make_bridge(a, d);
            let sub_old = distance(a, b) + distance(b, c) + distance(c, d);
            let sub_new = poly_len(&bridge);
            if sub_new + 0.02 < sub_old {
                let mut next = cur[..i].to_vec();
                next.extend(bridge);
                next.extend_from_slice(&cur[(i + 4)..]);
                cur = simplify_polyline(&next);
                changed = true;
                continue;
            }
        }
        i += 1;
    }

    // 2. Alternating octilinear stairsteps & 45° zigzags: 5 consecutive vertices
    //    `[j..=j+4]` where seg0 || seg2 and seg1 || seg3 (covers H-V-H-V,
    //    V-H-V-H, H-45-H-45, V-45-V-45, 45-H-45-H, 45-V-45-V, 45-135-45-135).
    let mut j = 0usize;
    while j + 4 < cur.len() {
        let seg_slice = &cur[j..=j + 4];
        let dirs: [Option<Point>; 4] = [
            unit(seg_slice[0], seg_slice[1]),
            unit(seg_slice[1], seg_slice[2]),
            unit(seg_slice[2], seg_slice[3]),
            unit(seg_slice[3], seg_slice[4]),
        ];
        let is_zigzag = if let [Some(d0), Some(d1), Some(d2), Some(d3)] = dirs {
            let all_oct = [d0, d1, d2, d3].iter().all(|&d| is_octilinear_dir(d));
            let s0_par_s2 = cross(d0, d2).abs() < 1e-3 && dot(d0, d2) > 0.5;
            let s1_par_s3 = cross(d1, d3).abs() < 1e-3 && dot(d1, d3) > 0.5;
            let alternating = cross(d0, d1).abs() > 0.2;
            all_oct && s0_par_s2 && s1_par_s3 && alternating
        } else {
            false
        };
        if is_zigzag {
            let bridge = make_bridge(seg_slice[0], seg_slice[4]);
            let sub_old = poly_len(seg_slice);
            let sub_new = poly_len(&bridge);
            if bridge.len() < 5 && sub_new <= sub_old + 0.01 {
                let mut next = cur[..j].to_vec();
                next.extend(bridge);
                next.extend_from_slice(&cur[(j + 5)..]);
                cur = simplify_polyline(&next);
                changed = true;
                continue;
            }
        }
        j += 1;
    }

    if changed && (poly_len(&cur) + 1e-4 < orig_len || cur.len() < orig_verts) {
        Some(cur)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Sub-pass 3: Micro-jog elimination (< 2 * width interior kinks)
// ---------------------------------------------------------------------------

fn eliminate_micro_jogs(
    project: &mut Project,
    nets: &[Id],
    open_before: usize,
    anchor: &mut LocalDrcAnchor,
    baseline_drc: &BTreeMap<String, String>,
    cancel: Option<&AtomicBool>,
) -> usize {
    let mut collapsed = 0usize;
    let mut obstacles = Obstacles::of(project);

    for &net in nets {
        if collapsed >= MAX_MICRO_JOG_EDITS || cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }
        // Iterate each net to a bounded fixed point so multiple micro-jogs on
        // one chain are all collapsed cleanly.
        for _iter in 0..MAX_CHAIN_FIXED_POINT_ITERS {
            if collapsed >= MAX_MICRO_JOG_EDITS || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
            {
                break;
            }
            let mut net_changed = false;
            let chains = extract_chains(project, net);
            for chain in chains {
                if collapsed >= MAX_MICRO_JOG_EDITS
                    || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
                {
                    break;
                }
                if chain.points.len() < 4 {
                    continue;
                }
                let old_len = poly_len(&chain.points);
                let threshold = (2.5 * chain.width).max(0.8);
                // Find any interior segment `points[k] -> points[k+1]` shorter than threshold.
                for k in 1..(chain.points.len() - 2) {
                    let seg_len = distance(chain.points[k], chain.points[k + 1]);
                    if seg_len >= threshold || seg_len < MIN_SEGMENT_MM {
                        continue;
                    }
                    let a = chain.points[k - 1];
                    let d = chain.points[k + 2];
                    let mut done = false;
                    for bridge in [octilinear_bridge(a, d), octilinear_bridge_alt(a, d)] {
                        let mut cand = chain.points[..(k - 1)].to_vec();
                        cand.extend(bridge.iter().copied());
                        cand.extend_from_slice(&chain.points[(k + 3)..]);
                        let cand = simplify_polyline(&cand);
                        if cand.len() >= chain.points.len()
                            || poly_len(&cand) > old_len + 0.05
                            || has_acute(&cand)
                        {
                            continue;
                        }
                        let clear = {
                            let rules = BoardRules::of(project);
                            bridge_obstacles_clear(&obstacles, &rules, &chain, &bridge)
                        };
                        if clear
                            && try_commit_chain(
                                project,
                                &chain,
                                &cand,
                                open_before,
                                anchor,
                                baseline_drc,
                            )
                        {
                            collapsed += 1;
                            net_changed = true;
                            obstacles = Obstacles::of(project);
                            done = true;
                            break;
                        }
                    }
                    if done {
                        break;
                    }
                }
            }
            if !net_changed {
                break;
            }
        }
    }
    collapsed
}

// ---------------------------------------------------------------------------
// Sub-pass 3a: Sawtooth / bump flattening by lateral segment sliding
// ---------------------------------------------------------------------------

/// Replace a window `pts[i..=j]` (bumps around a point obstacle, sawtooth
/// teeth, staircases) with ONE segment along the window's octilinear overall
/// direction, slid sideways by the smallest offset that clears obstacles and
/// re-joined onto the lines of the segments entering and leaving the window.
/// Returns the first obstacle-clear candidate polylines, smallest offset first.
fn sawtooth_slides(
    pts: &[Point],
    obstacles: &Obstacles,
    rules: &BoardRules<'_>,
    chain: &TrackChain,
) -> Vec<Vec<Point>> {
    let n = pts.len();
    let mut out = Vec::new();
    if n < 5 {
        return out;
    }
    let old_len = poly_len(pts);
    let old_acute = acute_vertices(pts);
    for span in (2..=SAWTOOTH_MAX_SPAN.min(n - 3)).rev() {
        for i in 1..(n - 1 - span) {
            let j = i + span;
            let (Some(d), Some(u_prev), Some(u_next)) = (
                unit(pts[i], pts[j]),
                unit(pts[i - 1], pts[i]),
                unit(pts[j], pts[j + 1]),
            ) else {
                continue;
            };
            if !is_octilinear_dir(d) || cross(d, u_prev).abs() < 0.2 || cross(d, u_next).abs() < 0.2
            {
                continue;
            }
            let normal = [-d[1], d[0]];
            for k in 0..=SAWTOOTH_OFFSET_STEPS {
                let mut found = false;
                for sign in [1.0, -1.0] {
                    if k == 0 && sign < 0.0 {
                        continue;
                    }
                    let off = sign * (k as f64) * SAWTOOTH_OFFSET_STEP_MM;
                    let base = [pts[i][0] + normal[0] * off, pts[i][1] + normal[1] * off];
                    let far = [base[0] + d[0], base[1] + d[1]];
                    let (Some(p), Some(q)) = (
                        line_intersection(pts[i - 1], pts[i], base, far),
                        line_intersection(pts[j], pts[j + 1], base, far),
                    ) else {
                        continue;
                    };
                    let along_prev = dot([p[0] - pts[i - 1][0], p[1] - pts[i - 1][1]], u_prev);
                    let along_next = dot([pts[j + 1][0] - q[0], pts[j + 1][1] - q[1]], u_next);
                    if along_prev < MIN_SEGMENT_MM
                        || along_next < MIN_SEGMENT_MM
                        || dot([q[0] - p[0], q[1] - p[1]], d) < MIN_SEGMENT_MM
                    {
                        continue;
                    }
                    let mut cand = pts[..i].to_vec();
                    cand.push(p);
                    cand.push(q);
                    cand.extend_from_slice(&pts[(j + 1)..]);
                    let cand = simplify_polyline(&cand);
                    if cand.len() >= n
                        || acute_vertices(&cand) > old_acute
                        || poly_len(&cand) > old_len + 0.1
                    {
                        continue;
                    }
                    let bridge = [pts[i - 1], p, q, pts[j + 1]];
                    if bridge_obstacles_clear(obstacles, rules, chain, &bridge) {
                        out.push(cand);
                        found = true;
                        break;
                    }
                }
                if found {
                    break;
                }
            }
        }
    }
    out
}

fn flatten_sawtooth(
    project: &mut Project,
    nets: &[Id],
    open_before: usize,
    anchor: &mut LocalDrcAnchor,
    baseline_drc: &BTreeMap<String, String>,
    cancel: Option<&AtomicBool>,
) -> usize {
    let mut fixed = 0usize;
    let mut commits_tried = 0usize;
    let mut obstacles = Obstacles::of(project);
    for &net in nets {
        for _iter in 0..MAX_CHAIN_FIXED_POINT_ITERS {
            if commits_tried >= MAX_SAWTOOTH_ATTEMPTS
                || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
            {
                return fixed;
            }
            let mut changed = false;
            'chains: for chain in extract_chains(project, net) {
                let pts = simplify_polyline(&chain.points);
                let cands = {
                    let rules = BoardRules::of(project);
                    sawtooth_slides(&pts, &obstacles, &rules, &chain)
                };
                for cand in cands.into_iter().take(SAWTOOTH_COMMITS_PER_CHAIN) {
                    commits_tried += 1;
                    if try_commit_chain(project, &chain, &cand, open_before, anchor, baseline_drc) {
                        fixed += 1;
                        changed = true;
                        obstacles = Obstacles::of(project);
                        break 'chains;
                    }
                }
            }
            if !changed {
                break;
            }
        }
    }
    fixed
}

// ---------------------------------------------------------------------------
// Sub-pass 3c: Jog collapse by line intersection (L-merge, Z-straighten)
// ---------------------------------------------------------------------------

/// Candidate rewrites of `pts` that remove a jog (a segment shorter than
/// [`JOG_MM`]) by dropping the points of a window `pts[i..=j]` around it and
/// extending the segments entering and leaving the window along their own
/// lines until they meet. Every kept segment keeps its direction, so an
/// octilinear chain stays octilinear:
/// - a short 45° chamfer between two parallel runs (a Z offset) becomes one
///   straight run, the shorter run sliding onto the longer one's line;
/// - a short chamfer on a 90° corner becomes a chamfer of at least
///   [`JOG_MM`], or a square corner when the longer chamfer does not fit;
/// - a staircase of several short steps becomes one bend.
///
/// Candidates come smallest window first, each with the new polyline and
/// the bridge segments to pre-check against obstacles.
fn jog_collapses(pts: &[Point], width: f64) -> Vec<(Vec<Point>, Vec<Point>)> {
    let n = pts.len();
    let mut out = Vec::new();
    if n < 4 {
        return out;
    }
    let old_len = poly_len(pts);
    let seg = |k: usize| distance(pts[k], pts[k + 1]);
    let jog = JOG_MM.max(2.5 * width);
    for span in 1..=MAX_COLLAPSE_WINDOW {
        for i in 1..n.saturating_sub(1 + span) {
            let j = i + span;
            if j + 1 >= n {
                break;
            }
            // Only windows that own a jog (a segment inside the window).
            if !(i..j).any(|k| seg(k) < jog) {
                continue;
            }
            let (Some(u1), Some(u2)) = (unit(pts[i - 1], pts[i]), unit(pts[j], pts[j + 1])) else {
                continue;
            };
            // Mean of the window's points: a staircase is replaced by one
            // 45° run through its middle.
            let span_pts = &pts[i..=j];
            let inv = 1.0 / span_pts.len() as f64;
            let mean = [
                span_pts.iter().map(|p| p[0]).sum::<f64>() * inv,
                span_pts.iter().map(|p| p[1]).sum::<f64>() * inv,
            ];
            let Some(x) = line_intersection(pts[i - 1], pts[i], pts[j], pts[j + 1]) else {
                // Parallel entry and exit: a Z offset larger than one jog
                // becomes a single 45° connector through the window's middle.
                for centre in std::iter::once(mean).chain(span_pts.iter().copied()) {
                    if dot(u1, u2) <= 0.999 {
                        break;
                    }
                    let Some(mid) = parallel_offset_connector(pts, i, j, u1, centre) else {
                        continue;
                    };
                    let mut cand = pts[..i].to_vec();
                    cand.extend(mid.iter().copied());
                    cand.extend_from_slice(&pts[(j + 1)..]);
                    let cand = simplify_polyline(&cand);
                    if interior_jogs(&cand, jog) < interior_jogs(pts, jog)
                        && poly_len(&cand) <= old_len + COLLAPSE_SLACK_MM
                        && !has_acute(&cand)
                    {
                        let mut bridge = vec![pts[i - 1]];
                        bridge.extend(mid.iter().copied());
                        bridge.push(pts[j + 1]);
                        out.push((cand, bridge));
                    }
                }
                continue;
            };
            let reach_in = dot([x[0] - pts[i - 1][0], x[1] - pts[i - 1][1]], u1);
            let reach_out = dot([pts[j + 1][0] - x[0], pts[j + 1][1] - x[1]], u2);
            // Turning more than 90° at the meeting point would be acute.
            if reach_in < MIN_SEGMENT_MM || reach_out < MIN_SEGMENT_MM || dot(u1, u2) < -1e-6 {
                continue;
            }
            let mut middles: Vec<Vec<Point>> = Vec::new();
            if dot(u1, u2).abs() < 1e-6 {
                // Chamfer legs: the fixed lengths, then the one whose 45° run
                // passes through the window's middle (a staircase's own line).
                // and each one through a window corner, so one hugging the
                // obstacle the staircase stepped around can still clear it.
                let bisector = [u2[0] - u1[0], u2[1] - u1[1]];
                let through = |p: Point| dot([p[0] - x[0], p[1] - x[1]], bisector);
                let mut legs: Vec<f64> = CORNER_CHAMFERS_MM
                    .iter()
                    .map(|c| c * std::f64::consts::FRAC_1_SQRT_2)
                    .collect();
                legs.push(through(mean));
                legs.extend(span_pts.iter().map(|&p| through(p)));
                legs.dedup_by(|a, b| (*a - *b).abs() < 1e-3);
                for t in legs {
                    if t * std::f64::consts::SQRT_2 < JOG_MM {
                        continue;
                    }
                    if reach_in - t >= MIN_SEGMENT_MM && reach_out - t >= MIN_SEGMENT_MM {
                        middles.push(vec![
                            [x[0] - u1[0] * t, x[1] - u1[1] * t],
                            [x[0] + u2[0] * t, x[1] + u2[1] * t],
                        ]);
                    }
                }
            }
            middles.push(vec![x]);
            for mid in middles {
                let mut cand = pts[..i].to_vec();
                cand.extend(mid.iter().copied());
                cand.extend_from_slice(&pts[(j + 1)..]);
                let cand = simplify_polyline(&cand);
                let (old_jogs, new_jogs) = (interior_jogs(pts, jog), interior_jogs(&cand, jog));
                if new_jogs > old_jogs
                    || (new_jogs == old_jogs && cand.len() >= n)
                    || poly_len(&cand) > old_len + COLLAPSE_SLACK_MM
                    || has_acute(&cand)
                {
                    continue;
                }
                let mut bridge = vec![pts[i - 1]];
                bridge.extend(mid.iter().copied());
                bridge.push(pts[j + 1]);
                out.push((cand, bridge));
            }
        }
    }
    out
}

/// The two points of a 45° connector replacing the window `pts[i..=j]`
/// between parallel runs (direction `u`) offset sideways, centred on `mean`
/// along the run. `None` when it does not fit between `pts[i - 1]` and
/// `pts[j + 1]`.
fn parallel_offset_connector(
    pts: &[Point],
    i: usize,
    j: usize,
    u: Point,
    mean: Point,
) -> Option<Vec<Point>> {
    let a = pts[i - 1];
    let d = [pts[j][0] - a[0], pts[j][1] - a[1]];
    let along = dot(d, u);
    let off = [d[0] - u[0] * along, d[1] - u[1] * along];
    let side = off[0].hypot(off[1]);
    if side < MIN_SEGMENT_MM {
        return None;
    }
    let s = dot([mean[0] - a[0], mean[1] - a[1]], u) - 0.5 * side;
    let p = [a[0] + u[0] * s, a[1] + u[1] * s];
    let q = [p[0] + u[0] * side + off[0], p[1] + u[1] * side + off[1]];
    let room_out = dot([pts[j + 1][0] - q[0], pts[j + 1][1] - q[1]], u);
    (s >= MIN_SEGMENT_MM && room_out >= MIN_SEGMENT_MM).then(|| vec![p, q])
}

/// Segments of `pts` shorter than `jog`, not counting the two end segments
/// (pad and via entries).
fn interior_jogs(pts: &[Point], jog: f64) -> usize {
    let n = pts.len();
    if n < 4 {
        return 0;
    }
    (1..n - 2)
        .filter(|&k| distance(pts[k], pts[k + 1]) < jog)
        .count()
}

fn collapse_jogs(
    project: &mut Project,
    nets: &[Id],
    open_before: usize,
    anchor: &mut LocalDrcAnchor,
    baseline_drc: &BTreeMap<String, String>,
    cancel: Option<&AtomicBool>,
) -> usize {
    let mut fixed = 0usize;
    let mut attempts = 0usize;
    let mut obstacles = Obstacles::of(project);
    for &net in nets {
        for _iter in 0..MAX_CHAIN_FIXED_POINT_ITERS {
            if attempts >= MAX_COLLAPSE_ATTEMPTS
                || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
            {
                return fixed;
            }
            let mut changed = false;
            'chains: for chain in extract_chains(project, net) {
                let pts = simplify_polyline(&chain.points);
                let cands = jog_collapses(&pts, chain.width);
                for (cand, bridge) in cands {
                    let clear = {
                        let rules = BoardRules::of(project);
                        bridge_obstacles_clear(&obstacles, &rules, &chain, &bridge)
                    };
                    if !clear {
                        continue;
                    }
                    attempts += 1;
                    if try_commit_chain(project, &chain, &cand, open_before, anchor, baseline_drc) {
                        fixed += 1;
                        changed = true;
                        obstacles = Obstacles::of(project);
                        break 'chains;
                    }
                    if attempts >= MAX_COLLAPSE_ATTEMPTS {
                        return fixed;
                    }
                }
            }
            if !changed {
                break;
            }
        }
    }
    fixed
}

// ---------------------------------------------------------------------------
// Sub-pass 3b: Acute-bend flattening (V-notches, hairpins, acute pad entries)
// ---------------------------------------------------------------------------

/// Outgoing unit directions of `net`'s tracks at every `(layer, vertex)`.
fn net_vertex_tracks(
    project: &Project,
    net: Id,
) -> BTreeMap<(CopperLayer, (i64, i64)), Vec<usize>> {
    let mut out: BTreeMap<(CopperLayer, (i64, i64)), Vec<usize>> = BTreeMap::new();
    for (i, t) in project.tracks.iter().enumerate() {
        let start = t.start_mm();
        let end = t.end_mm();
        if t.net != net || distance(start, end) < 1e-6 {
            continue;
        }
        out.entry((t.layer, quant_pt(start))).or_default().push(i);
        out.entry((t.layer, quant_pt(end))).or_default().push(i);
    }
    out
}

/// Unit direction of track `t` leaving the vertex `q`.
fn outgoing_dir(t: &Track, q: (i64, i64)) -> Option<(Point, Point)> {
    let start = t.start_mm();
    let end = t.end_mm();
    if quant_pt(start) == q {
        unit(start, end).map(|u| (u, end))
    } else {
        unit(end, start).map(|u| (u, start))
    }
}

/// Dot product above which two tracks leaving one vertex form an acute
/// (< 89°) angle.
const ACUTE_DOT: f64 = 0.0175;

/// Number of acute track pairs of `net` (every pair at a shared vertex,
/// including T/Y junctions and pad centers).
fn net_acute_count(project: &Project, net: Id) -> usize {
    let mut n = 0usize;
    for (&(_, q), idxs) in &net_vertex_tracks(project, net) {
        let dirs: Vec<Point> = idxs
            .iter()
            .filter_map(|&i| {
                project
                    .tracks
                    .get(i)
                    .and_then(|t| outgoing_dir(t, q))
                    .map(|d| d.0)
            })
            .collect();
        for i in 0..dirs.len() {
            for j in (i + 1)..dirs.len() {
                if dot(dirs[i], dirs[j]) > ACUTE_DOT {
                    n += 1;
                }
            }
        }
    }
    n
}

/// One acute-bend rewrite: track ids to remove and `(start, end, width)`
/// segments to add.
type AcuteRewrite = (Vec<Id>, Vec<(Point, Point, f64)>);

/// Candidate rewrites for one acute pair `(ta, tb)` at vertex `v`, where `ta`
/// is the longer leg. Each candidate is `(remove ids, added segments)`.
fn acute_rewrites(ta: &Track, tb: &Track, v: Point, simple_vertex: bool) -> Vec<AcuteRewrite> {
    let mut out = Vec::new();
    let q = quant_pt(v);
    let (Some((ua, a)), Some((_, b))) = (outgoing_dir(ta, q), outgoing_dir(tb, q)) else {
        return out;
    };
    let len_a = distance(v, a);
    let t = dot([b[0] - v[0], b[1] - v[1]], ua);
    let p = [v[0] + ua[0] * t, v[1] + ua[1] * t];
    let pb_len = distance(p, b);
    // Foot of the short leg's far end on the long leg: replaces the acute
    // notch with a right-angle branch.
    let ta_w = ta.width_mm();
    let tb_w = tb.width_mm();
    if t >= MIN_SEGMENT_MM && pb_len >= MIN_SEGMENT_MM {
        if t + MIN_SEGMENT_MM < len_a {
            if simple_vertex {
                out.push((vec![ta.id, tb.id], vec![(a, p, ta_w), (p, b, tb_w)]));
            } else {
                out.push((
                    vec![ta.id, tb.id],
                    vec![(v, p, ta_w), (p, a, ta_w), (p, b, tb_w)],
                ));
            }
        } else if (t - len_a).abs() <= MIN_SEGMENT_MM && simple_vertex {
            out.push((vec![ta.id, tb.id], vec![(a, b, tb_w.min(ta_w))]));
        }
    }
    // Direct octilinear bridge between the two far ends.
    let w = ta_w.min(tb_w);
    for bridge in [octilinear_bridge(a, b), octilinear_bridge_alt(a, b)] {
        let segs: Vec<(Point, Point, f64)> = bridge.windows(2).map(|s| (s[0], s[1], w)).collect();
        if simple_vertex {
            out.push((vec![ta.id, tb.id], segs));
        } else {
            out.push((vec![tb.id], segs));
        }
    }
    out
}

/// Interior vertices of `pts` where the polyline turns by more than 91°.
fn acute_vertices(pts: &[Point]) -> usize {
    pts.windows(3)
        .filter(|w| {
            matches!((unit(w[1], w[0]), unit(w[1], w[2])), (Some(a), Some(b)) if dot(a, b) > ACUTE_DOT)
        })
        .count()
}

/// One acute-bend rewrite: the vertex it fixes and the edit that fixes it.
struct AcuteFix {
    vertex: Point,
    edits: RouteEditSet,
}

/// Obstacle-prefiltered rewrites for every acute pair of `net`'s unlocked
/// tracks, in deterministic vertex order.
fn acute_fixes(project: &Project, net: Id, obstacles: &Obstacles) -> Vec<AcuteFix> {
    let stack = project.stackup.layers();
    let mut anchors: BTreeSet<(CopperLayer, (i64, i64))> = BTreeSet::new();
    for p in layout::pads(project) {
        if p.net == net {
            for &l in &stack {
                if p.on(l) {
                    anchors.insert((l, quant_pt(p.position)));
                }
            }
        }
    }
    for v in project.vias.iter().filter(|v| v.net == net) {
        for &l in &stack {
            if v.on(l, &stack) {
                anchors.insert((l, quant_pt(v.position_mm())));
            }
        }
    }
    let rules = BoardRules::of(project);
    let mut out = Vec::new();
    // Chain windows: replace the vertices around an acute interior bend
    // (spikes, V-notches, sawtooth teeth) with one octilinear bridge.
    for chain in extract_chains(project, net) {
        let pts = &chain.points;
        let n = pts.len();
        if n < 3 {
            continue;
        }
        for k in 1..(n - 1) {
            let (Some(u0), Some(u1)) = (unit(pts[k], pts[k - 1]), unit(pts[k], pts[k + 1])) else {
                continue;
            };
            if dot(u0, u1) <= ACUTE_DOT {
                continue;
            }
            for back in 1..=ACUTE_WINDOW.min(k) {
                for fwd in 1..=ACUTE_WINDOW.min(n - 1 - k) {
                    let (i, j) = (k - back, k + fwd);
                    for bridge in [
                        octilinear_bridge(pts[i], pts[j]),
                        octilinear_bridge_alt(pts[i], pts[j]),
                    ] {
                        let mut cand = pts[..i].to_vec();
                        cand.extend(bridge.iter().copied());
                        cand.extend_from_slice(&pts[(j + 1)..]);
                        let cand = simplify_polyline(&cand);
                        if cand.len() < 2
                            || acute_vertices(&cand) >= acute_vertices(pts)
                            || poly_len(&cand) > poly_len(pts) + 0.05
                            || !bridge_obstacles_clear(obstacles, &rules, &chain, &bridge)
                        {
                            continue;
                        }
                        let mut edits = RouteEditSet::default();
                        edits.remove.extend(chain.track_ids.iter().copied());
                        for w in cand.windows(2) {
                            if distance(w[0], w[1]) >= MIN_SEGMENT_MM {
                                edits.add.push(RouteRequest {
                                    net,
                                    start: w[0],
                                    end: w[1],
                                    width: chain.width,
                                    layer: chain.layer,
                                });
                            }
                        }
                        out.push(AcuteFix {
                            vertex: pts[k],
                            edits,
                        });
                    }
                }
            }
        }
    }
    for ((layer, q), idxs) in net_vertex_tracks(project, net) {
        for i in 0..idxs.len() {
            for j in (i + 1)..idxs.len() {
                let (Some(t0), Some(t1)) =
                    (project.tracks.get(idxs[i]), project.tracks.get(idxs[j]))
                else {
                    continue;
                };
                if t0.locked || t1.locked {
                    continue;
                }
                let (Some((d0, _)), Some((d1, _))) = (outgoing_dir(t0, q), outgoing_dir(t1, q))
                else {
                    continue;
                };
                if dot(d0, d1) <= ACUTE_DOT {
                    continue;
                }
                let (ta, tb) = if distance(t0.start_mm(), t0.end_mm())
                    >= distance(t1.start_mm(), t1.end_mm())
                {
                    (t0, t1)
                } else {
                    (t1, t0)
                };
                let v = if quant_pt(ta.start_mm()) == q {
                    ta.start_mm()
                } else {
                    ta.end_mm()
                };
                let simple = idxs.len() == 2 && !anchors.contains(&(layer, q));
                for (remove, segs) in acute_rewrites(ta, tb, v, simple) {
                    if segs
                        .iter()
                        .any(|&(s, e, _)| distance(s, e) < MIN_SEGMENT_MM)
                    {
                        continue;
                    }
                    if !segs
                        .iter()
                        .all(|&(s, e, w)| obstacles.conflict(&rules, net, layer, s, e, w).is_none())
                    {
                        continue;
                    }
                    let mut edits = RouteEditSet::default();
                    edits.remove.extend(remove);
                    for (s, e, w) in segs {
                        edits.add.push(RouteRequest {
                            net,
                            start: s,
                            end: e,
                            width: w,
                            layer,
                        });
                    }
                    out.push(AcuteFix { vertex: v, edits });
                }
            }
        }
    }
    out
}

/// Flatten acute bends: for every acute pair of tracks sharing a vertex
/// (V-notches, hairpins, triangular pad entries, acute T-junctions), try a
/// right-angle branch or octilinear bridge. Each edit must strictly reduce
/// the net's acute count, keep connectivity and add no DRC finding.
fn flatten_acute_bends(
    project: &mut Project,
    nets: &[Id],
    open_before: usize,
    anchor: &mut LocalDrcAnchor,
    baseline_drc: &BTreeMap<String, String>,
    cancel: Option<&AtomicBool>,
) -> usize {
    let mut fixed = 0usize;
    let mut attempts = 0usize;
    let mut obstacles = Obstacles::of(project);
    for &net in nets {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }
        for _iter in 0..MAX_CHAIN_FIXED_POINT_ITERS {
            if fixed >= MAX_ACUTE_EDITS || attempts >= MAX_ACUTE_ATTEMPTS {
                return fixed;
            }
            let before = net_acute_count(project, net);
            if before == 0 {
                break;
            }
            let mut changed = false;
            for fix in acute_fixes(project, net, &obstacles) {
                attempts += 1;
                if attempts > MAX_ACUTE_ATTEMPTS {
                    break;
                }
                let mut trial = project.clone();
                if apply_routes(&mut trial, fix.edits).is_err()
                    || net_acute_count(&trial, net) >= before
                {
                    continue;
                }
                if candidate_valid(&trial, open_before, anchor, baseline_drc) {
                    *project = trial;
                    anchor.sync_copper(project);
                    obstacles = Obstacles::of(project);
                    fixed += 1;
                    changed = true;
                    break;
                }
            }
            if !changed {
                break;
            }
        }
    }
    fixed
}

/// Edits applied by [`collapse_foldbacks`] per board, a bound on the pass.
const MAX_FOLDBACK_EDITS: usize = 1024;
/// Direction dot product above which two tracks leaving one vertex overlap
/// (the second doubles back along the first).
const FOLDBACK_DOT: f64 = 0.9999;

/// Edits removing each fold-back of `net`, in deterministic vertex order.
fn foldback_edits(project: &Project, net: Id) -> Vec<RouteEditSet> {
    let mut out = Vec::new();
    let stack = project.stackup.layers();
    let vias: BTreeSet<(i64, i64)> = project
        .vias
        .iter()
        .filter(|v| v.net == net)
        .map(|v| quant_pt(v.position_mm()))
        .collect();
    let pads: BTreeSet<(CopperLayer, (i64, i64))> = layout::pads(project)
        .into_iter()
        .filter(|p| p.net == net)
        .flat_map(|p| {
            stack
                .iter()
                .filter(|&&l| p.on(l))
                .map(|&l| (l, quant_pt(p.position)))
                .collect::<Vec<_>>()
        })
        .collect();
    for ((layer, q), idxs) in net_vertex_tracks(project, net) {
        for i in 0..idxs.len() {
            for j in (i + 1)..idxs.len() {
                let (Some(t0), Some(t1)) =
                    (project.tracks.get(idxs[i]), project.tracks.get(idxs[j]))
                else {
                    continue;
                };
                if t0.locked || t1.locked {
                    continue;
                }
                let (Some((d0, f0)), Some((d1, f1))) = (outgoing_dir(t0, q), outgoing_dir(t1, q))
                else {
                    continue;
                };
                if dot(d0, d1) <= FOLDBACK_DOT {
                    continue;
                }
                let (long, short, far_long, far_short) = if distance(t0.start_mm(), t0.end_mm())
                    >= distance(t1.start_mm(), t1.end_mm())
                {
                    (t0, t1, f0, f1)
                } else {
                    (t1, t0, f1, f0)
                };
                if short.width_mm() > long.width_mm() + 1e-9 {
                    continue;
                }
                let mut edits = RouteEditSet::default();
                edits.remove.push(short.id);
                // A bare dead end (only these two tracks, no pad or via) is
                // trimmed back to the short track's far end; otherwise only
                // the covered track goes, which leaves the outline unchanged.
                let bare = idxs.len() == 2 && !vias.contains(&q) && !pads.contains(&(layer, q));
                if bare {
                    edits.remove.push(long.id);
                    if distance(far_short, far_long) >= MIN_SEGMENT_MM {
                        edits.add.push(RouteRequest {
                            net,
                            start: far_short,
                            end: far_long,
                            width: long.width_mm(),
                            layer,
                        });
                    }
                }
                out.push(edits);
            }
        }
    }
    out
}

/// Remove fold-backs: a track that doubles back over another track of the
/// same net at a shared vertex (a 0° "acute angle") or an exact duplicate.
/// The covered track is deleted; a bare dead-end overlap is trimmed. Each edit
/// only removes copper that another track of the net already covers or a
/// dead-end stub, so it is checked for connectivity only.
fn collapse_foldbacks(project: &mut Project, nets: &[Id], open_before: usize) -> usize {
    let mut fixed = 0usize;
    for &net in nets {
        let mut rejected = 0usize;
        while fixed < MAX_FOLDBACK_EDITS {
            // Each edit removes at least one track, so the net shrinks every
            // round; `rejected` skips edits already found to disconnect.
            let Some(edits) = foldback_edits(project, net).into_iter().nth(rejected) else {
                break;
            };
            let mut trial = project.clone();
            if apply_routes(&mut trial, edits).is_err()
                || CopperGraph::of(&trial).airwires().len() > open_before
            {
                rejected += 1;
                continue;
            }
            *project = trial;
            fixed += 1;
        }
    }
    fixed
}

/// Pull differential pairs taut: fix an acute kink on the positive net
/// together with the matching kink on the negative net (vertices within
/// `pair_span` of each other) in one edit, so coupling and gap checks see the
/// pair move as a unit.
fn flatten_pair_kinks(
    project: &mut Project,
    pairs: &[[Id; 2]],
    open_before: usize,
    anchor: &mut LocalDrcAnchor,
    baseline_drc: &BTreeMap<String, String>,
    cancel: Option<&AtomicBool>,
) -> usize {
    let mut fixed = 0usize;
    let mut attempts = 0usize;
    for &[pos, neg] in pairs {
        for _iter in 0..MAX_CHAIN_FIXED_POINT_ITERS {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) || attempts >= MAX_ACUTE_ATTEMPTS {
                return fixed;
            }
            let before = net_acute_count(project, pos) + net_acute_count(project, neg);
            if before == 0 {
                break;
            }
            let obstacles = Obstacles::of(project);
            let fixes_p = acute_fixes(project, pos, &obstacles);
            let fixes_n = acute_fixes(project, neg, &obstacles);
            let mut changed = false;
            'search: for fp in &fixes_p {
                for fnn in &fixes_n {
                    if distance(fp.vertex, fnn.vertex) > PAIR_KINK_SPAN_MM {
                        continue;
                    }
                    attempts += 1;
                    if attempts > MAX_ACUTE_ATTEMPTS {
                        break 'search;
                    }
                    let mut edits = fp.edits.clone();
                    edits.remove.extend(fnn.edits.remove.iter().copied());
                    edits.add.extend(fnn.edits.add.iter().cloned());
                    let mut trial = project.clone();
                    if apply_routes(&mut trial, edits).is_err()
                        || net_acute_count(&trial, pos) + net_acute_count(&trial, neg) >= before
                    {
                        continue;
                    }
                    if candidate_valid(&trial, open_before, anchor, baseline_drc) {
                        *project = trial;
                        anchor.sync_copper(project);
                        fixed += 1;
                        changed = true;
                        break 'search;
                    }
                }
            }
            if !changed {
                break;
            }
        }
    }
    fixed
}

// ---------------------------------------------------------------------------
// Sub-pass 4: Centerline SMD pad-exit alignment
// ---------------------------------------------------------------------------

fn align_smd_pad_exits(
    project: &mut Project,
    nets: &[Id],
    open_before: usize,
    anchor: &mut LocalDrcAnchor,
    baseline_drc: &BTreeMap<String, String>,
    cancel: Option<&AtomicBool>,
) -> usize {
    let mut aligned = 0usize;
    let pads = layout::pads(project);

    for &net in nets {
        if aligned >= MAX_PAD_EXIT_EDITS || cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }
        let smd_pads: Vec<&WorldPad> = pads.iter().filter(|p| p.net == net && !p.through).collect();
        if smd_pads.is_empty() {
            continue;
        }
        let chains = extract_chains(project, net);
        for chain in chains {
            if aligned >= MAX_PAD_EXIT_EDITS {
                break;
            }
            if chain.points.len() < 2 {
                continue;
            }
            // Check both ends (start and end) of `chain`.
            let mut updated = false;
            for at_start in [true, false] {
                let (pad_pt, next_pt) = if at_start {
                    (chain.points[0], chain.points[1])
                } else {
                    let n = chain.points.len();
                    (chain.points[n - 1], chain.points[n - 2])
                };
                let Some(pad) = smd_pads
                    .iter()
                    .find(|p| p.on(chain.layer) && distance(p.position, pad_pt) <= 0.05)
                else {
                    continue;
                };
                let seg_len = distance(pad_pt, next_pt);
                if seg_len < 0.3 {
                    continue;
                }
                let dx = next_pt[0] - pad_pt[0];
                let dy = next_pt[1] - pad_pt[1];
                // Already cleanly orthogonal along pad centerline? Skip!
                if dx.abs() < 0.005 || dy.abs() < 0.005 {
                    continue;
                }
                // Compute preferred orthogonal exit axis along the pad's major/minor
                // direction toward `next_pt`.
                let exit_along_x = if (pad.size[0] - pad.size[1]).abs() > 0.05 {
                    // For elongated rectangular pads, prefer exiting along the longer axis
                    // if `next_pt` has a meaningful component along it, else the nearer axis.
                    let major_x = pad.size[0] >= pad.size[1];
                    if major_x && dx.abs() >= 0.3 * dy.abs() {
                        true
                    } else if !major_x && dy.abs() >= 0.3 * dx.abs() {
                        false
                    } else {
                        dx.abs() >= dy.abs()
                    }
                } else {
                    dx.abs() >= dy.abs()
                };

                let half_axis = if exit_along_x {
                    0.5 * pad.size[0]
                } else {
                    0.5 * pad.size[1]
                };
                let avail = if exit_along_x { dx.abs() } else { dy.abs() };
                let exit_len = (half_axis + 0.5 * chain.width).max(0.25).min(avail * 0.75);
                if exit_len < 0.12 {
                    continue;
                }
                let exit_pt = if exit_along_x {
                    [pad_pt[0] + dx.signum() * exit_len, pad_pt[1]]
                } else {
                    [pad_pt[0], pad_pt[1] + dy.signum() * exit_len]
                };
                let bridge = octilinear_bridge(exit_pt, next_pt);
                let mut cand = if at_start {
                    let mut v = vec![pad_pt];
                    v.extend(bridge);
                    v.extend_from_slice(&chain.points[2..]);
                    v
                } else {
                    let n = chain.points.len();
                    let mut v = chain.points[..(n - 2)].to_vec();
                    let mut rev_bridge = bridge;
                    rev_bridge.reverse();
                    v.extend(rev_bridge);
                    v.push(pad_pt);
                    v
                };
                cand = simplify_polyline(&cand);
                if !has_acute(&cand)
                    && poly_len(&cand) <= poly_len(&chain.points) + 0.5
                    && try_commit_chain(project, &chain, &cand, open_before, anchor, baseline_drc)
                {
                    aligned += 1;
                    updated = true;
                    break;
                }
            }
            let _ = updated;
        }
    }
    aligned
}

// ---------------------------------------------------------------------------
// Sub-pass 5: Gentle obstacle-centering relaxation
// ---------------------------------------------------------------------------

fn relax_wall_hugging_segments(
    project: &mut Project,
    nets: &[Id],
    open_before: usize,
    anchor: &mut LocalDrcAnchor,
    baseline_drc: &BTreeMap<String, String>,
    cancel: Option<&AtomicBool>,
) -> usize {
    let mut centered = 0usize;
    let mut obstacles = Obstacles::of(project);

    for &net in nets {
        if centered >= MAX_CENTER_RELAX_EDITS || cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }
        let chains = extract_chains(project, net);
        for chain in chains {
            if centered >= MAX_CENTER_RELAX_EDITS
                || cancel.is_some_and(|c| c.load(Ordering::Relaxed))
            {
                break;
            }
            // Need at least 3 segments (4 points) so an interior segment `pts[k]..pts[k+1]`
            // can slide laterally along its normal without moving either fixed endpoint.
            if chain.points.len() < 4 {
                continue;
            }
            let mut pending_cand: Option<Vec<Point>> = None;
            {
                let rules = BoardRules::of(project);
                let min_clear =
                    rules.clearance(CopperObject::Track, Some(net), CopperObject::Track, None);

                for k in 1..(chain.points.len() - 2) {
                    let p0 = chain.points[k];
                    let p1 = chain.points[k + 1];
                    let seg_len = distance(p0, p1);
                    if seg_len < 4.0 * chain.width {
                        continue;
                    }
                    let Some(u) = unit(p0, p1) else {
                        continue;
                    };
                    // Only relax orthogonal or 45° segments.
                    let is_oct = u[0].abs() < 1e-4
                        || u[1].abs() < 1e-4
                        || (u[0].abs() - u[1].abs()).abs() < 1e-4;
                    if !is_oct {
                        continue;
                    }
                    let n = [-u[1], u[0]];

                    // Probe available free margin on left (+n) and right (-n) sides
                    // using binary probes up to 1.0 mm.
                    let left_room = probe_side_room(&obstacles, &rules, &chain, p0, p1, n, 1.0);
                    let right_room =
                        probe_side_room(&obstacles, &rules, &chain, p0, p1, [-n[0], -n[1]], 1.0);

                    // Trigger ONLY when one side hugs an obstacle (`< 0.15 mm` extra margin)
                    // and the opposite side has meaningfully more breathing room (`+0.25 mm`).
                    let (dir, delta) = if left_room < 0.15 && right_room > left_room + 0.25 {
                        (-1.0, ((right_room - left_room) * 0.4).min(0.35))
                    } else if right_room < 0.15 && left_room > right_room + 0.25 {
                        (1.0, ((left_room - right_room) * 0.4).min(0.35))
                    } else {
                        continue;
                    };
                    if delta < 0.04 {
                        continue;
                    }
                    let shift = [n[0] * dir * delta, n[1] * dir * delta];
                    let q0_raw = [p0[0] + shift[0], p0[1] + shift[1]];
                    let q1_raw = [p1[0] + shift[0], p1[1] + shift[1]];

                    // Slide endpoints cleanly along the adjacent legs' lines when non-parallel
                    // (preserving crisp 45°/90° corners with zero extra vertices!), falling
                    // back to octilinear bridges otherwise.
                    let prev_pt = chain.points[k - 1];
                    let next_pt = chain.points[k + 2];
                    let q0 = line_intersection(prev_pt, p0, q0_raw, q1_raw)
                        .filter(|&ix| {
                            distance(ix, p0) <= delta * 2.5 + 0.05
                                && distance(prev_pt, ix) >= MIN_SEGMENT_MM
                        })
                        .unwrap_or(q0_raw);
                    let q1 = line_intersection(p1, next_pt, q0_raw, q1_raw)
                        .filter(|&ix| {
                            distance(ix, p1) <= delta * 2.5 + 0.05
                                && distance(next_pt, ix) >= MIN_SEGMENT_MM
                        })
                        .unwrap_or(q1_raw);

                    if distance(q0, q1) < MIN_SEGMENT_MM {
                        continue;
                    }
                    let mut cand = chain.points[..(k - 1)].to_vec();
                    let pre = octilinear_bridge(prev_pt, q0);
                    cand.extend(pre);
                    cand.push(q1);
                    let post = octilinear_bridge(q1, next_pt);
                    if post.len() > 1 {
                        cand.extend_from_slice(&post[1..]);
                    }
                    cand.extend_from_slice(&chain.points[(k + 3)..]);
                    cand = simplify_polyline(&cand);

                    if !has_acute(&cand)
                        && is_all_octilinear(&cand)
                        && poly_len(&cand) <= poly_len(&chain.points) + 0.5
                        && min_clear.is_finite()
                    {
                        pending_cand = Some(cand);
                        break;
                    }
                }
            }
            if let Some(cand) = pending_cand
                && try_commit_chain(project, &chain, &cand, open_before, anchor, baseline_drc)
            {
                centered += 1;
                obstacles = Obstacles::of(project);
            }
        }
    }
    centered
}

/// Monotone outward sweep for how far segment `p0 -> p1` can shift along
/// `normal` (in `[0, max_probe]`) before hitting the first foreign obstacle in
/// `obstacles` (never tunneling across a thin track wall!).
fn probe_side_room(
    obstacles: &Obstacles,
    rules: &BoardRules<'_>,
    chain: &TrackChain,
    p0: Point,
    p1: Point,
    normal: Point,
    max_probe: f64,
) -> f64 {
    const STEP: f64 = 0.05;
    let steps = (max_probe / STEP).ceil() as usize;
    let mut best = 0.0_f64;
    for i in 1..=steps {
        let d = (i as f64 * STEP).min(max_probe);
        let a = [p0[0] + normal[0] * d, p0[1] + normal[1] * d];
        let b = [p1[0] + normal[0] * d, p1[1] + normal[1] * d];
        if obstacles
            .conflict(rules, chain.net, chain.layer, a, b, chain.width)
            .is_none()
        {
            best = d;
        } else {
            break;
        }
    }
    best
}

// ---------------------------------------------------------------------------
// Deterministic geometry & DRC verification helpers
// ---------------------------------------------------------------------------

/// Octilinear 45°/90° bridge from `a` to `b` (orthogonal leg first, then 45°).
fn octilinear_bridge(a: Point, b: Point) -> Vec<Point> {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let adx = dx.abs();
    let ady = dy.abs();
    if adx < 1e-6 || ady < 1e-6 || (adx - ady).abs() < 1e-6 {
        return vec![a, b];
    }
    let mid = if adx > ady {
        [a[0] + dx.signum() * (adx - ady), a[1]]
    } else {
        [a[0], a[1] + dy.signum() * (ady - adx)]
    };
    vec![a, mid, b]
}

/// Maximum length (mm) of any diagonal (non-H/V) segment in `pts`.
fn max_diagonal_seg_len(pts: &[Point]) -> f64 {
    pts.windows(2)
        .filter(|w| (w[1][0] - w[0][0]).abs() > 1e-3 && (w[1][1] - w[0][1]).abs() > 1e-3)
        .map(|w| distance(w[0], w[1]))
        .fold(0.0_f64, f64::max)
}

/// Clean 3-segment chamfered orthogonal bridge (`H -> 45° -> V` or `V -> 45° -> H`)
/// with a 1.5 mm 45° corner chamfer when `min(|dx|, |dy|) > 3.5 mm`, keeping all
/// legs `>= 0.85 mm` so no micro-jogs are introduced.
fn chamfered_ortho_bridge(a: Point, b: Point, v_first: bool) -> Option<Vec<Point>> {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let adx = dx.abs();
    let ady = dy.abs();
    if adx.min(ady) <= 3.5 {
        return None;
    }
    let c = 1.5_f64.min(adx - 0.85).min(ady - 0.85);
    if c < 0.85 {
        return None;
    }
    let sx = dx.signum();
    let sy = dy.signum();
    let (p1, p2) = if v_first {
        ([a[0], b[1] - sy * c], [a[0] + sx * c, b[1]])
    } else {
        ([b[0] - sx * c, a[1]], [b[0], a[1] + sy * c])
    };
    Some(vec![a, p1, p2, b])
}

/// Alternate octilinear 45°/90° bridge from `a` to `b` (45° leg first, then ortho).
fn octilinear_bridge_alt(a: Point, b: Point) -> Vec<Point> {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let adx = dx.abs();
    let ady = dy.abs();
    if adx < 1e-6 || ady < 1e-6 || (adx - ady).abs() < 1e-6 {
        return vec![a, b];
    }
    let diag = adx.min(ady);
    let mid = [a[0] + dx.signum() * diag, a[1] + dy.signum() * diag];
    vec![a, mid, b]
}

fn simplify_polyline(points: &[Point]) -> Vec<Point> {
    let mut pts = drop_short(points);
    for _ in 0..8 {
        let before = pts.len();
        pts = merge_collinear(&pts);
        pts = cut_loops(&pts);
        pts = drop_short(&pts);
        if pts.len() == before {
            break;
        }
    }
    pts
}

fn drop_short(points: &[Point]) -> Vec<Point> {
    let mut out: Vec<Point> = Vec::with_capacity(points.len());
    let n = points.len();
    for (i, p) in points.iter().enumerate() {
        let last = i + 1 == n;
        match out.last() {
            Some(&q) if distance(q, *p) < 1e-4 => {
                // Truly duplicate point: always safe to drop.
                if last && out.len() > 1 {
                    out.pop();
                    out.push(*p);
                }
            }
            Some(&q) if distance(q, *p) < MIN_SEGMENT_MM => {
                // Only collapse a short segment when doing so preserves
                // octilinearity with the neighboring vertex.
                let next_ok = if last {
                    out.len() > 1 && is_octilinear_seg(out[out.len() - 2], *p)
                } else {
                    points
                        .get(i + 1)
                        .is_some_and(|&nxt| is_octilinear_seg(q, nxt))
                };
                if next_ok {
                    if last && out.len() > 1 {
                        out.pop();
                        out.push(*p);
                    }
                } else {
                    out.push(*p);
                }
            }
            _ => out.push(*p),
        }
    }
    out
}

fn is_octilinear_dir(u: Point) -> bool {
    u[0].abs() < 1e-3 || u[1].abs() < 1e-3 || (u[0].abs() - u[1].abs()).abs() < 1e-3
}

fn is_octilinear_seg(a: Point, b: Point) -> bool {
    let dx = (b[0] - a[0]).abs();
    let dy = (b[1] - a[1]).abs();
    let m = dx.max(dy);
    if m < 1e-6 {
        return true;
    }
    dx < 1e-3 || dy < 1e-3 || (dx - dy).abs() < 1.5e-3 * m.max(1.0)
}

fn is_all_octilinear(pts: &[Point]) -> bool {
    pts.windows(2).all(|w| is_octilinear_seg(w[0], w[1]))
}

fn merge_collinear(points: &[Point]) -> Vec<Point> {
    let mut out: Vec<Point> = Vec::with_capacity(points.len());
    for p in points {
        if out.len() >= 2
            && let (Some(a), Some(b)) = (out.get(out.len() - 2), out.last())
            && let (Some(d1), Some(d2)) = (unit(*a, *b), unit(*b, *p))
            && cross(d1, d2).abs() < 1e-6
        {
            out.pop();
        }
        out.push(*p);
    }
    out
}

fn cut_loops(points: &[Point]) -> Vec<Point> {
    let mut pts = points.to_vec();
    'again: for _ in 0..16 {
        let n = pts.len();
        for i in 0..n.saturating_sub(1) {
            for j in (i + 2..n.saturating_sub(1)).rev() {
                let (Some(&a), Some(&b), Some(&c), Some(&d)) =
                    (pts.get(i), pts.get(i + 1), pts.get(j), pts.get(j + 1))
                else {
                    continue;
                };
                if segments_cross(a, b, c, d)
                    && let Some(x) = crossing(a, b, c, d)
                {
                    let mut cut = pts[..=i].to_vec();
                    cut.push(x);
                    cut.extend_from_slice(&pts[(j + 1)..]);
                    pts = cut;
                    continue 'again;
                }
            }
        }
        break;
    }
    pts
}

fn crossing(a: Point, b: Point, c: Point, d: Point) -> Option<Point> {
    let r = [b[0] - a[0], b[1] - a[1]];
    let s = [d[0] - c[0], d[1] - c[1]];
    let den = cross(r, s);
    if den.abs() < 1e-15 {
        return None;
    }
    let t = cross([c[0] - a[0], c[1] - a[1]], s) / den;
    Some([a[0] + r[0] * t, a[1] + r[1] * t])
}

/// Intersection of infinite lines `(a, b)` and `(c, d)`, if non-parallel.
fn line_intersection(a: Point, b: Point, c: Point, d: Point) -> Option<Point> {
    let r = [b[0] - a[0], b[1] - a[1]];
    let s = [d[0] - c[0], d[1] - c[1]];
    let den = cross(r, s);
    if den.abs() < 1e-9 {
        return None;
    }
    let t = cross([c[0] - a[0], c[1] - a[1]], s) / den;
    Some([a[0] + r[0] * t, a[1] + r[1] * t])
}

fn has_acute(points: &[Point]) -> bool {
    points.windows(3).any(
        |w| matches!((unit(w[0], w[1]), unit(w[1], w[2])), (Some(a), Some(b)) if dot(a, b) < -1e-6),
    )
}

fn unit(a: Point, b: Point) -> Option<Point> {
    let l = distance(a, b);
    (l > 1e-12).then(|| [(b[0] - a[0]) / l, (b[1] - a[1]) / l])
}

fn cross(a: Point, b: Point) -> f64 {
    a[0] * b[1] - a[1] * b[0]
}

fn dot(a: Point, b: Point) -> f64 {
    a[0] * b[0] + a[1] * b[1]
}

fn poly_len(pts: &[Point]) -> f64 {
    pts.windows(2).map(|w| distance(w[0], w[1])).sum()
}

fn points_equal(a: &[Point], b: &[Point]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(p, q)| distance(*p, *q) <= 1e-6)
}

fn quant_pt(p: Point) -> (i64, i64) {
    (
        (p[0] * 1000.0).round() as i64,
        (p[1] * 1000.0).round() as i64,
    )
}

fn total_track_length(project: &Project) -> f64 {
    project
        .tracks
        .iter()
        .map(|t| distance(t.start_mm(), t.end_mm()))
        .sum()
}

fn candidate_valid(
    trial: &Project,
    open_before: usize,
    anchor: &LocalDrcAnchor,
    baseline_drc: &BTreeMap<String, String>,
) -> bool {
    if anchor.exact_checks.get() >= anchor.exact_budget || adds_drc_defect(anchor, trial) {
        return false;
    }
    anchor.exact_checks.set(anchor.exact_checks.get() + 1);
    let g = CopperGraph::of(trial);
    if g.airwires().len() > open_before {
        return false;
    }
    // Exact per-edit DRC gate (checks clearance, dangling stubs, vias, etc.)
    // so a failing candidate rolls back ONLY itself and never discards other
    // clean edits in the sub-pass!
    let after = polish_drc_keys_with(trial, &g);
    after.keys().all(|k| baseline_drc.contains_key(k))
}

fn polish_drc_keys(project: &Project) -> BTreeMap<String, String> {
    polish_drc_keys_with(project, &CopperGraph::of(project))
}

/// Board check families a track or via edit cannot change (placement,
/// mechanical and fabrication-profile families): gloss skips them in its
/// exact gate. Baseline and candidates skip the same families.
fn gloss_skips(check: layout::BoardCheck) -> bool {
    use layout::BoardCheck as C;
    matches!(
        check,
        C::Unplaced
            | C::Courtyards
            | C::Outline
            | C::Dimensions
            | C::Bodies
            | C::MaskColour
            | C::ProfileFit
            | C::Fiducials
            | C::MaskWeb
            | C::ViaFills
            | C::Legend
    )
}

/// [`polish_drc_keys`] reusing `graph`, the copper graph of `project`.
fn polish_drc_keys_with(project: &Project, graph: &CopperGraph) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let copper = layout::BoardCopper::of(project);
    let source = layout::GraphSource::given(graph);
    let (families, _) = layout::check_families(
        project,
        &copper,
        &source,
        &Default::default(),
        &mut |check| gloss_skips(check).then(Vec::new),
    );
    for f in families.into_iter().flat_map(|(_, f)| f) {
        // Pour copper is recomputed from the final tracks after gloss, so a
        // stale pour's overlap with a moved track is not a gloss defect.
        if f.code.as_str().starts_with("fill.") {
            continue;
        }
        if f.blocks.is_some()
            || matches!(
                f.code.as_str(),
                "board.clearance"
                    | "board.overlap"
                    | "board.outside_outline"
                    | "board.edge_clearance"
                    | "board.pad_hole_spacing"
                    | "board.via_in_pad_open"
                    | "board.via_dangling"
                    | "board.track_dangling"
                    | "board.acute_copper"
                    | "keepout.track"
                    | "keepout.via"
                    | "board.via_class"
                    | "board.class_layer"
                    | "reference_plane.split"
                    | "reference_plane.gap"
                    | "impedance.mismatch"
                    | "length.mismatch"
                    | "pair.uncoupled"
                    | "pair.gap"
                    | "pair.skew"
            )
        {
            let key = format!("{}:{}", f.code.as_str(), f.message);
            out.insert(key, format!("{}: {}", f.code.as_str(), f.message));
        }
    }
    out
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

// ---------------------------------------------------------------------------
// Sub-pass 9: Closed-Form Concentric Bundle 45° Chamfers & 90°-Bend Closure
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Corner90Candidate {
    net: Id,
    layer: CopperLayer,
    width_mm: f64,
    width_nm: i64,
    track_a: Id,
    track_b: Id,
    prev_nm: (i64, i64),
    corner_nm: (i64, i64),
    next_nm: (i64, i64),
    len_a_nm: i64,
    len_b_nm: i64,
    /// Quantized unit incoming/outgoing axis pair identifying parallel corner orientation.
    dir_sig: (i8, i8, i8, i8),
    /// Inward bisector direction sign `(bx, by)` pointing from corner toward the inside of the bend.
    bisector_in: (i8, i8),
}

fn axis_sign_i8(d: i64) -> i8 {
    if d > 0 {
        1
    } else if d < 0 {
        -1
    } else {
        0
    }
}

fn dist_i64_nm(a: (i64, i64), b: (i64, i64)) -> i64 {
    let dx = b.0 as i128 - a.0 as i128;
    let dy = b.1 as i128 - a.1 as i128;
    super::sketch::isqrt_i128(dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy)))
}

fn step_pt_nm(from: (i64, i64), to: (i64, i64), dist_nm: i64) -> [f64; 2] {
    let total = dist_i64_nm(from, to) as i128;
    if total <= 0 {
        return [from.0 as f64 / 1_000_000.0, from.1 as f64 / 1_000_000.0];
    }
    let dx = to.0 as i128 - from.0 as i128;
    let dy = to.1 as i128 - from.1 as i128;
    let nx = from.0 as i128 + (dx.saturating_mul(dist_nm as i128)) / total;
    let ny = from.1 as i128 + (dy.saturating_mul(dist_nm as i128)) / total;
    [nx as f64 / 1_000_000.0, ny as f64 / 1_000_000.0]
}

fn collect_degree2_right_angle_corners(
    project: &Project,
    target_set: &BTreeSet<Id>,
) -> Vec<Corner90Candidate> {
    // Collect pad and via anchor points (nm) to avoid chamfering directly across
    // a pad center or via barrel.
    let mut anchors: BTreeMap<CopperLayer, Vec<(i64, i64)>> = BTreeMap::new();
    for pad in layout::pads(project) {
        let p = (
            (pad.position[0] * 1_000_000.0).round() as i64,
            (pad.position[1] * 1_000_000.0).round() as i64,
        );
        for l in project.stackup.layers() {
            if pad.on(l) {
                anchors.entry(l).or_default().push(p);
            }
        }
    }
    for v in project.vias.iter() {
        let p = (v.position.x_nm.get(), v.position.y_nm.get());
        for l in project.stackup.layers() {
            anchors.entry(l).or_default().push(p);
        }
    }

    // Group unlocked target-net tracks by exact integer nm endpoints per (net, layer).
    let mut incidence: BTreeMap<(Id, CopperLayer, i64, i64), Vec<usize>> = BTreeMap::new();
    for (idx, t) in project.tracks.iter().enumerate() {
        let s = (t.start.x_nm.get(), t.start.y_nm.get());
        let e = (t.end.x_nm.get(), t.end.y_nm.get());
        incidence
            .entry((t.net, t.layer, s.0, s.1))
            .or_default()
            .push(idx);
        incidence
            .entry((t.net, t.layer, e.0, e.1))
            .or_default()
            .push(idx);
    }

    let mut out = Vec::new();
    for ((net, layer, vx, vy), idxs) in incidence {
        if !target_set.contains(&net) || idxs.len() != 2 {
            continue;
        }
        let ta = &project.tracks[idxs[0]];
        let tb = &project.tracks[idxs[1]];
        if ta.locked || tb.locked || ta.id == tb.id {
            continue;
        }
        if (ta.width_nm.get() - tb.width_nm.get()).abs() > 1_000 {
            continue;
        }
        let vtx = (vx, vy);
        let near_anchor = anchors
            .get(&layer)
            .is_some_and(|pts| pts.iter().any(|&a| dist_i64_nm(a, vtx) < 50_000));
        if near_anchor {
            continue;
        }

        let other_a = if (ta.start.x_nm.get(), ta.start.y_nm.get()) == vtx {
            (ta.end.x_nm.get(), ta.end.y_nm.get())
        } else {
            (ta.start.x_nm.get(), ta.start.y_nm.get())
        };
        let other_b = if (tb.start.x_nm.get(), tb.start.y_nm.get()) == vtx {
            (tb.end.x_nm.get(), tb.end.y_nm.get())
        } else {
            (tb.start.x_nm.get(), tb.start.y_nm.get())
        };

        let len_a = dist_i64_nm(other_a, vtx);
        let len_b = dist_i64_nm(vtx, other_b);
        if len_a < 40_000 || len_b < 40_000 {
            continue;
        }

        // Exact integer orthogonality test matching `RIGHT_ANGLE_DOT_TOL` (0.0872):
        // |dot(u, v)| <= 0.0872 * |u| * |v|.
        let ux = other_a.0 as i128 - vtx.0 as i128;
        let uy = other_a.1 as i128 - vtx.1 as i128;
        let vx_d = other_b.0 as i128 - vtx.0 as i128;
        let vy_d = other_b.1 as i128 - vtx.1 as i128;
        let dot = ux
            .saturating_mul(vx_d)
            .saturating_add(uy.saturating_mul(vy_d))
            .abs();
        let prod = (len_a as i128).saturating_mul(len_b as i128);
        if dot.saturating_mul(10_000) > prod.saturating_mul(872) {
            continue;
        }

        // Canonicalize incoming/outgoing leg order so parallel corners share `dir_sig`.
        let sa = (
            axis_sign_i8(other_a.0 - vtx.0),
            axis_sign_i8(other_a.1 - vtx.1),
        );
        let sb = (
            axis_sign_i8(other_b.0 - vtx.0),
            axis_sign_i8(other_b.1 - vtx.1),
        );
        let (prev_nm, next_nm, track_a, track_b, len_a_nm, len_b_nm, d1, d2) = if sa <= sb {
            (other_a, other_b, ta.id, tb.id, len_a, len_b, sa, sb)
        } else {
            (other_b, other_a, tb.id, ta.id, len_b, len_a, sb, sa)
        };
        let bisector_in = (
            axis_sign_i8((d1.0 + d2.0) as i64),
            axis_sign_i8((d1.1 + d2.1) as i64),
        );
        out.push(Corner90Candidate {
            net,
            layer,
            width_mm: ta.width_mm(),
            width_nm: ta.width_nm.get(),
            track_a,
            track_b,
            prev_nm,
            corner_nm: vtx,
            next_nm,
            len_a_nm,
            len_b_nm,
            dir_sig: (d1.0, d1.1, d2.0, d2.1),
            bisector_in,
        });
    }
    out
}

fn build_corner_chamfer_edits(
    c: &Corner90Candidate,
    leg_nm: i64,
    edits: &mut RouteEditSet,
) -> bool {
    let min_keep = 15_000i64;
    if leg_nm < 25_000
        || leg_nm.saturating_add(min_keep) >= c.len_a_nm
        || leg_nm.saturating_add(min_keep) >= c.len_b_nm
    {
        return false;
    }
    let pa = step_pt_nm(c.corner_nm, c.prev_nm, leg_nm);
    let pb = step_pt_nm(c.corner_nm, c.next_nm, leg_nm);
    let prev_mm = [
        c.prev_nm.0 as f64 / 1_000_000.0,
        c.prev_nm.1 as f64 / 1_000_000.0,
    ];
    let next_mm = [
        c.next_nm.0 as f64 / 1_000_000.0,
        c.next_nm.1 as f64 / 1_000_000.0,
    ];
    if distance(prev_mm, pa) < MIN_SEGMENT_MM
        || distance(pa, pb) < MIN_SEGMENT_MM
        || distance(pb, next_mm) < MIN_SEGMENT_MM
    {
        return false;
    }
    edits.remove.push(c.track_a);
    edits.remove.push(c.track_b);
    edits.add.push(RouteRequest {
        net: c.net,
        start: prev_mm,
        end: pa,
        width: c.width_mm,
        layer: c.layer,
    });
    edits.add.push(RouteRequest {
        net: c.net,
        start: pa,
        end: pb,
        width: c.width_mm,
        layer: c.layer,
    });
    edits.add.push(RouteRequest {
        net: c.net,
        start: pb,
        end: next_mm,
        width: c.width_mm,
        layer: c.layer,
    });
    true
}

/// Eliminate residual 90° bends using closed-form concentric parallel bundle
/// chamfers (`b_k = a + k·(2 - √2)·p`) and graduated isolated 45° chamfers,
/// gated by incremental [`IncrementalCopperState`] (`CopperJournal` +
/// `SpatialDirtyBoxDrc`) and final exact DRC certification across up to 4
/// sweeps so consecutive 90° corners sharing a middle segment all clear.
fn chamfer_right_angle_bends_with_bundles(
    project: &mut Project,
    target_nets: &[Id],
    open_before: usize,
    baseline_drc: &BTreeMap<String, String>,
    cancel: Option<&AtomicBool>,
) -> usize {
    let is_cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    if target_nets.is_empty() || is_cancelled() {
        return 0;
    }
    let target_set: BTreeSet<Id> = target_nets.iter().copied().collect();
    let default_clr_nm =
        (BoardRules::of(project).clearance(CopperObject::Track, None, CopperObject::Track, None)
            * 1_000_000.0)
            .round() as i64;
    let has_keepouts = !project.keepouts.is_empty();

    let mut total_chamfered = 0usize;
    for _sweep in 0..4 {
        if is_cancelled() {
            break;
        }
        let candidates = collect_degree2_right_angle_corners(project, &target_set);
        if candidates.is_empty() {
            break;
        }

        let mut state = IncrementalCopperState::build(project);
        let pass_mark = state.mark(project);
        let mut chamfered = 0usize;
        let mut used_tracks: BTreeSet<Id> = BTreeSet::new();

        // 1. Group concentric parallel corners by (layer, dir_sig) and cluster corners
        //    aligned along the 45° bend bisector into parallel bundles.
        type CornerGroupKey = (CopperLayer, (i8, i8, i8, i8));
        let mut groups: BTreeMap<CornerGroupKey, Vec<usize>> = BTreeMap::new();
        for (i, c) in candidates.iter().enumerate() {
            groups.entry((c.layer, c.dir_sig)).or_default().push(i);
        }

        let mut handled: BTreeSet<usize> = BTreeSet::new();

        for (_key, indices) in groups {
            if is_cancelled() {
                break;
            }
            if indices.len() < 2 {
                continue;
            }
            // Sort innermost-first along `bisector_in` projection (largest projection
            // onto `bisector_in` is the innermost track of the concentric turn).
            let mut sorted = indices.clone();
            sorted.sort_by(|&ia, &ib| {
                let ca = &candidates[ia];
                let cb = &candidates[ib];
                let proj_a = (ca.corner_nm.0 as i128) * (ca.bisector_in.0 as i128)
                    + (ca.corner_nm.1 as i128) * (ca.bisector_in.1 as i128);
                let proj_b = (cb.corner_nm.0 as i128) * (cb.bisector_in.0 as i128)
                    + (cb.corner_nm.1 as i128) * (cb.bisector_in.1 as i128);
                proj_b.cmp(&proj_a).then_with(|| ia.cmp(&ib))
            });

            // Build concentric chains where adjacent corners step outward along `-bisector_in`.
            let mut bundle: Vec<usize> = Vec::new();
            for &idx in &sorted {
                if handled.contains(&idx) {
                    continue;
                }
                let cur = &candidates[idx];
                if used_tracks.contains(&cur.track_a) || used_tracks.contains(&cur.track_b) {
                    continue;
                }
                let fits_bundle = match bundle.last() {
                    None => true,
                    Some(&prev_idx) => {
                        let prev = &candidates[prev_idx];
                        let dx = (cur.corner_nm.0 - prev.corner_nm.0).abs();
                        let dy = (cur.corner_nm.1 - prev.corner_nm.1).abs();
                        let max_pitch = cur
                            .width_nm
                            .saturating_add(default_clr_nm)
                            .saturating_mul(3)
                            .max(900_000);
                        dx <= max_pitch && dy <= max_pitch && (dx - dy).abs() <= max_pitch / 2
                    }
                };
                if fits_bundle {
                    bundle.push(idx);
                }
            }

            if bundle.len() >= 2 {
                let first = &candidates[bundle[0]];
                let second = &candidates[bundle[1]];
                let pitch_nm = (first.corner_nm.0 - second.corner_nm.0)
                    .abs()
                    .max((first.corner_nm.1 - second.corner_nm.1).abs())
                    .max(first.width_nm.saturating_add(default_clr_nm));

                for &inner_a_nm in &[450_000i64, 300_000, 200_000, 120_000, 60_000] {
                    let mut edits = RouteEditSet::default();
                    let mut all_built = true;
                    for (k, &ci) in bundle.iter().enumerate() {
                        let leg_k = bundle_chamfer_leg_nm(inner_a_nm, pitch_nm, k);
                        if !build_corner_chamfer_edits(&candidates[ci], leg_k, &mut edits) {
                            all_built = false;
                            break;
                        }
                    }
                    if !all_built || edits.add.is_empty() {
                        continue;
                    }
                    let trial_mark = state.mark(project);
                    let Ok(delta) = state.apply_edits(project, edits) else {
                        state.rollback(project, trial_mark);
                        continue;
                    };
                    if !state.dirty_box_clean(project, &delta)
                        || state.open_count(project, None) > open_before
                    {
                        state.rollback(project, trial_mark);
                        continue;
                    }
                    if has_keepouts {
                        let g = CopperGraph::of(project);
                        let after = polish_drc_keys_with(project, &g);
                        if g.airwires().len() > open_before
                            || after.keys().any(|k| !baseline_drc.contains_key(k))
                        {
                            state.rollback(project, trial_mark);
                            continue;
                        }
                    }
                    for &ci in &bundle {
                        handled.insert(ci);
                        used_tracks.insert(candidates[ci].track_a);
                        used_tracks.insert(candidates[ci].track_b);
                    }
                    chamfered += bundle.len();
                    break;
                }
            }
        }

        // 2. Graduated 45° chamfer (plus bisector shortfall scaling) for every
        //    remaining isolated 90° bend.
        for (idx, c) in candidates.iter().enumerate() {
            if is_cancelled() {
                break;
            }
            if handled.contains(&idx)
                || used_tracks.contains(&c.track_a)
                || used_tracks.contains(&c.track_b)
            {
                continue;
            }
            let shove_hint = bisector_shove_shortfall_nm(c.width_nm, default_clr_nm);
            let max_leg = (c.len_a_nm.min(c.len_b_nm) * 2 / 5).max(25_000);
            let try_legs = [
                500_000i64.min(max_leg),
                350_000i64.min(max_leg),
                250_000i64.min(max_leg),
                150_000i64.min(max_leg),
                shove_hint.max(80_000).min(max_leg),
                45_000i64.min(max_leg),
                25_000i64.min(max_leg),
            ];
            for leg_nm in try_legs {
                let mut edits = RouteEditSet::default();
                if !build_corner_chamfer_edits(c, leg_nm, &mut edits) {
                    continue;
                }
                let trial_mark = state.mark(project);
                let Ok(delta) = state.apply_edits(project, edits) else {
                    state.rollback(project, trial_mark);
                    continue;
                };
                if !state.dirty_box_clean(project, &delta) {
                    state.rollback(project, trial_mark);
                    continue;
                }
                if state.open_count(project, None) > open_before {
                    state.rollback(project, trial_mark);
                    continue;
                }
                if has_keepouts {
                    let g = CopperGraph::of(project);
                    let after = polish_drc_keys_with(project, &g);
                    if g.airwires().len() > open_before
                        || after.keys().any(|k| !baseline_drc.contains_key(k))
                    {
                        state.rollback(project, trial_mark);
                        continue;
                    }
                }
                used_tracks.insert(c.track_a);
                used_tracks.insert(c.track_b);
                chamfered += 1;
                break;
            }
        }

        if chamfered == 0 {
            state.commit();
            break;
        }

        // 3. Single final exact DRC certification for this sweep.
        let g = CopperGraph::of(project);
        let after = polish_drc_keys_with(project, &g);
        let regressed =
            g.airwires().len() > open_before || after.keys().any(|k| !baseline_drc.contains_key(k));
        if regressed {
            state.rollback(project, pass_mark);
            break;
        }
        state.commit();
        total_chamfered += chamfered;
    }
    total_chamfered
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use crate::layout::{LayoutCommand, RouteRequest, ViaRequest, apply};

    type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn gloss_eliminates_redundant_two_via_jog_cleanly() -> Fallible {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();
        p.fills.clear();

        // Find net 2's two pads on the demo board.
        let pads: Vec<WorldPad> = layout::pads(&p)
            .into_iter()
            .filter(|pad| pad.net == 2)
            .collect();
        assert!(pads.len() >= 2);
        let a = pads[0].position;
        let b = pads[1].position;
        let v1 = [a[0] + 1.5, a[1] + 5.0];
        let v2 = [b[0] - 1.5, b[1] + 5.0];

        // Build an unnecessary 2-via jog: Top -> via1 -> Bottom -> via2 -> Top.
        apply(
            &mut p,
            LayoutCommand::Route {
                request: RouteRequest {
                    net: 2,
                    start: a,
                    end: v1,
                    width: 0.25,
                    layer: CopperLayer::Top,
                },
            },
        )?;
        apply(
            &mut p,
            LayoutCommand::AddVia {
                via: ViaRequest::fixture(2, v1),
            },
        )?;
        apply(
            &mut p,
            LayoutCommand::Route {
                request: RouteRequest {
                    net: 2,
                    start: v1,
                    end: v2,
                    width: 0.25,
                    layer: CopperLayer::Bottom,
                },
            },
        )?;
        apply(
            &mut p,
            LayoutCommand::AddVia {
                via: ViaRequest::fixture(2, v2),
            },
        )?;
        apply(
            &mut p,
            LayoutCommand::Route {
                request: RouteRequest {
                    net: 2,
                    start: v2,
                    end: b,
                    width: 0.25,
                    layer: CopperLayer::Top,
                },
            },
        )?;
        assert_eq!(p.vias.len(), 2);

        let report = gloss_board(&mut p, None, &BTreeSet::new());
        assert_eq!(
            report.vias_removed, 2,
            "expected redundant 2-via jog eliminated: {report:?}"
        );
        assert!(p.vias.is_empty(), "expected 0 vias remaining after gloss");
        assert!(
            polish_drc_keys(&p).is_empty(),
            "expected 0 DRC errors after redundant-via gloss"
        );
        Ok(())
    }

    #[test]
    fn gloss_collapses_micro_jog_and_relaxes_wall_hugging_segment() -> Fallible {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();
        p.fills.clear();

        // Build a track on net 1 with a tiny micro-jog (< 2 * width = 0.5 mm) in clear space.
        let pts = [
            [18.0, 20.0],
            [24.0, 20.0],
            [24.0, 20.3], // 0.3 mm micro-jog!
            [30.0, 20.3],
        ];
        for w in pts.windows(2) {
            apply(
                &mut p,
                LayoutCommand::Route {
                    request: RouteRequest {
                        net: 1,
                        start: w[0],
                        end: w[1],
                        width: 0.25,
                        layer: CopperLayer::Top,
                    },
                },
            )?;
        }
        let baseline1 = polish_drc_keys(&p);
        let report = gloss_board(&mut p, None, &BTreeSet::new());
        assert!(
            report.micro_jogs_collapsed >= 1 || report.stairsteps_cleaned >= 1,
            "expected micro-jog collapsed: {report:?}"
        );
        assert!(
            polish_drc_keys(&p)
                .keys()
                .all(|k| baseline1.contains_key(k)),
            "gloss must introduce zero new DRC findings"
        );

        // Now test obstacle-centering relaxation: a locked net-2 wall at y=28.0
        // (x=21..33), and a Z-shaped net-1 route hugging tightly at y=28.5
        // (not a U-turn!) with wide open space above (y=29..32).
        p.tracks.clear();
        apply(
            &mut p,
            LayoutCommand::Route {
                request: RouteRequest {
                    net: 2,
                    start: [21.0, 28.0],
                    end: [33.0, 28.0],
                    width: 0.25,
                    layer: CopperLayer::Top,
                },
            },
        )?;
        let wall_id = p.tracks[0].id;
        apply(
            &mut p,
            LayoutCommand::LockObjects {
                objects: crate::layout::several::Objects {
                    tracks: vec![wall_id],
                    ..Default::default()
                },
                locked: true,
            },
        )?;
        let hug_pts = [[18.0, 26.5], [20.0, 28.5], [34.0, 28.5], [36.0, 30.5]];
        for w in hug_pts.windows(2) {
            apply(
                &mut p,
                LayoutCommand::Route {
                    request: RouteRequest {
                        net: 1,
                        start: w[0],
                        end: w[1],
                        width: 0.25,
                        layer: CopperLayer::Top,
                    },
                },
            )?;
        }
        let baseline2 = polish_drc_keys(&p);
        let rep2 = gloss_board(&mut p, None, &BTreeSet::new());
        assert!(
            rep2.segments_centered >= 1,
            "expected wall-hugging segment relaxed toward open space: {rep2:?}"
        );
        // Verify the relaxed horizontal segment moved upward away from y=28.0!
        let max_y_mid = p
            .tracks
            .iter()
            .filter(|t| t.net == 1 && (t.start_mm()[1] - t.end_mm()[1]).abs() < 1e-4)
            .map(|t| t.start_mm()[1])
            .fold(0.0_f64, f64::max);
        assert!(
            max_y_mid > 28.55,
            "expected relaxed segment to gain breathing room above y=28.5, got {max_y_mid}"
        );
        assert!(
            polish_drc_keys(&p)
                .keys()
                .all(|k| baseline2.contains_key(k)),
            "relaxation must introduce zero new DRC findings"
        );
        Ok(())
    }

    #[test]
    fn gloss_collapses_45_degree_zigzag_and_gates_per_edit_without_global_rollback() -> Fallible {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();
        p.fills.clear();

        // Net 1: a 4-segment H-45-H-45 zigzag in clear space that MUST collapse
        // cleanly into a crisp 2-segment octilinear run!
        let zigzag_pts = [
            [18.0, 20.0],
            [22.0, 20.0], // H
            [24.0, 22.0], // 45°
            [28.0, 22.0], // H
            [30.0, 24.0], // 45°
        ];
        for w in zigzag_pts.windows(2) {
            apply(
                &mut p,
                LayoutCommand::Route {
                    request: RouteRequest {
                        net: 1,
                        start: w[0],
                        end: w[1],
                        width: 0.25,
                        layer: CopperLayer::Top,
                    },
                },
            )?;
        }

        // Net 2: a 4-segment H-45-H-45 zigzag whose shortcut diagonal is BLOCKED
        // by a locked net-1 obstacle via sitting directly inside its elbow!
        // Because DRC gating is per-edit, net 2's blocked shortcut must fail
        // ONLY itself and NEVER roll back net 1's clean zigzag collapse!
        let blocked_pts = [
            [18.0, 28.0],
            [22.0, 28.0],
            [24.0, 30.0],
            [28.0, 30.0],
            [30.0, 32.0],
        ];
        for w in blocked_pts.windows(2) {
            apply(
                &mut p,
                LayoutCommand::Route {
                    request: RouteRequest {
                        net: 2,
                        start: w[0],
                        end: w[1],
                        width: 0.25,
                        layer: CopperLayer::Top,
                    },
                },
            )?;
        }
        // Locked obstacle track on net 1 sitting right where net 2's shortcut
        // would sweep (at y=30, x=20..22 and x=26..28 at y=28.5).
        for (s, e) in [([20.0, 30.2], [22.0, 30.2]), ([25.5, 28.2], [27.5, 28.2])] {
            apply(
                &mut p,
                LayoutCommand::Route {
                    request: RouteRequest {
                        net: 1,
                        start: s,
                        end: e,
                        width: 0.4,
                        layer: CopperLayer::Top,
                    },
                },
            )?;
            if let Some(tid) = p.tracks.last().map(|t| t.id) {
                apply(
                    &mut p,
                    LayoutCommand::LockObjects {
                        objects: crate::layout::several::Objects {
                            tracks: vec![tid],
                            ..Default::default()
                        },
                        locked: true,
                    },
                )?;
            }
        }

        let baseline = polish_drc_keys(&p);
        let report = gloss_board(&mut p, None, &BTreeSet::new());

        assert!(
            report.stairsteps_cleaned >= 1,
            "expected 45° zigzag collapsed on net 1: {report:?}"
        );
        let net1_unlocked_segs = p.tracks.iter().filter(|t| t.net == 1 && !t.locked).count();
        assert!(
            net1_unlocked_segs <= 2,
            "expected net 1 H-45-H-45 zigzag collapsed to <= 2 segments, got {net1_unlocked_segs}"
        );
        // Every remaining track segment must remain strictly octilinear.
        for t in &p.tracks {
            assert!(
                is_octilinear_seg(t.start_mm(), t.end_mm()),
                "gloss introduced non-octilinear segment: {:?} -> {:?}",
                t.start_mm(),
                t.end_mm()
            );
        }
        assert!(
            polish_drc_keys(&p).keys().all(|k| baseline.contains_key(k)),
            "gloss must introduce zero new DRC findings"
        );
        Ok(())
    }

    #[test]
    fn gloss_collapses_single_via_to_through_hole_and_three_via_branch() -> Fallible {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();
        p.fills.clear();

        // Convert pad_b's footprint pad into a PlatedThrough hole pad so pad_b
        // is reachable on both Top and Bottom (testing true 1-via-to-TH and
        // 3-via-to-TH full-branch collapse!).
        let init_pads: Vec<WorldPad> = layout::pads(&p)
            .into_iter()
            .filter(|pad| pad.net == 2)
            .collect();
        assert!(init_pads.len() >= 2);
        let th_pad_id = init_pads[1].pad;
        let hole = crate::library::Hole::round_mm(0.3, true)?;
        for fp in p.library.footprints.iter_mut() {
            for pad_def in &mut fp.definition.pads {
                if pad_def.id == th_pad_id {
                    pad_def.kind = crate::library::PadKind::PlatedThrough;
                    pad_def.hole = Some(hole);
                }
            }
        }
        let pads: Vec<WorldPad> = layout::pads(&p)
            .into_iter()
            .filter(|pad| pad.net == 2)
            .collect();
        assert!(pads.len() >= 2);
        let net_id = 2;
        let pad_a = pads[0].clone();
        let pad_b = pads[1].clone();
        assert!(
            pad_b.on(CopperLayer::Top) && pad_b.on(CopperLayer::Bottom),
            "expected pad_b to be through-hole"
        );

        // Case 1: Unnecessary 1-via branch (Top -> via -> Bottom -> TH pad_b).
        let v1 = [
            0.5 * (pad_a.position[0] + pad_b.position[0]),
            0.5 * (pad_a.position[1] + pad_b.position[1]) + 4.0,
        ];
        apply(
            &mut p,
            LayoutCommand::Route {
                request: RouteRequest {
                    net: net_id,
                    start: pad_a.position,
                    end: v1,
                    width: 0.25,
                    layer: CopperLayer::Top,
                },
            },
        )?;
        apply(
            &mut p,
            LayoutCommand::AddVia {
                via: ViaRequest::fixture(net_id, v1),
            },
        )?;
        apply(
            &mut p,
            LayoutCommand::Route {
                request: RouteRequest {
                    net: net_id,
                    start: v1,
                    end: pad_b.position,
                    width: 0.25,
                    layer: CopperLayer::Bottom,
                },
            },
        )?;
        assert_eq!(p.vias.len(), 1);
        let base1 = polish_drc_keys(&p);
        let rep1 = gloss_board(&mut p, None, &BTreeSet::new());
        assert_eq!(
            rep1.vias_removed, 1,
            "expected unnecessary 1-via-to-TH branch collapsed: {rep1:?}"
        );
        assert!(
            p.vias.is_empty(),
            "expected 0 vias after 1-via branch collapse"
        );
        assert!(
            polish_drc_keys(&p).keys().all(|k| base1.contains_key(k)),
            "1-via collapse must introduce 0 new DRC errors"
        );

        // Case 2: Unnecessary 3-via branch (Top -> v1 -> Bottom -> v2 -> Top -> v3 -> Bottom -> TH).
        p.tracks.clear();
        p.vias.clear();
        let va = [pad_a.position[0] + 1.0, pad_a.position[1] + 4.0];
        let vb = [
            0.5 * (pad_a.position[0] + pad_b.position[0]),
            pad_a.position[1] + 5.0,
        ];
        let vc = [pad_b.position[0] - 1.0, pad_b.position[1] + 4.0];
        for &(s, e, layer) in &[
            (pad_a.position, va, CopperLayer::Top),
            (va, vb, CopperLayer::Bottom),
            (vb, vc, CopperLayer::Top),
            (vc, pad_b.position, CopperLayer::Bottom),
        ] {
            apply(
                &mut p,
                LayoutCommand::Route {
                    request: RouteRequest {
                        net: net_id,
                        start: s,
                        end: e,
                        width: 0.25,
                        layer,
                    },
                },
            )?;
        }
        for &vp in &[va, vb, vc] {
            apply(
                &mut p,
                LayoutCommand::AddVia {
                    via: ViaRequest::fixture(net_id, vp),
                },
            )?;
        }
        assert_eq!(p.vias.len(), 3);
        let base2 = polish_drc_keys(&p);
        let rep2 = gloss_board(&mut p, None, &BTreeSet::new());
        assert_eq!(
            rep2.vias_removed, 3,
            "expected 3-via branch collapsed to 0 vias: {rep2:?}"
        );
        assert!(p.vias.is_empty(), "expected 0 vias after 3-via collapse");
        assert!(
            polish_drc_keys(&p).keys().all(|k| base2.contains_key(k)),
            "3-via collapse must introduce 0 new DRC errors"
        );
        Ok(())
    }

    #[test]
    fn gloss_widens_spurious_neckdown_and_collapses_long_chain_to_fixed_point() -> Fallible {
        let engine = Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();
        p.fills.clear();

        let nominal = p.rules.track_width(layout::net_class(&p, 1)).value;
        let neck = (nominal * 0.6).max(p.rules.track_width_min(layout::net_class(&p, 1)).value);
        assert!(neck + 1e-4 < nominal);

        // 8-segment meandering chain (> old 6-segment cap!) with spurious
        // mid-run neckdown splitting the chain in the middle.
        let pts = [
            [16.0, 20.0],
            [18.0, 20.0],
            [19.0, 21.0],
            [21.0, 21.0], // spurious neckdown here
            [22.0, 22.0], // spurious neckdown here
            [24.0, 22.0],
            [25.0, 23.0],
            [27.0, 23.0],
            [28.0, 24.0],
        ];
        for (idx, w) in pts.windows(2).enumerate() {
            let width = if idx == 2 || idx == 3 { neck } else { nominal };
            apply(
                &mut p,
                LayoutCommand::Route {
                    request: RouteRequest {
                        net: 1,
                        start: w[0],
                        end: w[1],
                        width,
                        layer: CopperLayer::Top,
                    },
                },
            )?;
        }

        let baseline = polish_drc_keys(&p);
        let rep = gloss_board(&mut p, None, &BTreeSet::new());
        assert!(
            rep.neckdowns_widened >= 2,
            "expected spurious neckdown widened back to nominal: {rep:?}"
        );
        for t in &p.tracks {
            assert!(
                (t.width_mm() - nominal).abs() < 1e-4,
                "expected all open-space tracks widened to nominal {nominal}, got {}",
                t.width_mm()
            );
            assert!(
                is_octilinear_seg(t.start_mm(), t.end_mm()),
                "expected strictly octilinear output"
            );
        }
        assert!(
            p.tracks.len() <= 2,
            "expected 8-segment chain collapsed to <= 2 segments by fixed-point gloss, got {}",
            p.tracks.len()
        );
        assert!(
            polish_drc_keys(&p).keys().all(|k| baseline.contains_key(k)),
            "gloss must introduce 0 new DRC findings"
        );
        Ok(())
    }

    #[test]
    fn jog_collapse_straightens_z_offset_onto_one_line() {
        // H run, 0.3 mm 45° jog, H run: one straight run remains.
        let pts = vec![[0.0, 0.0], [5.0, 0.0], [5.3, 0.3], [10.0, 0.3], [10.0, 5.0]];
        let cands = jog_collapses(&pts, 0.25);
        assert!(
            cands
                .iter()
                .any(|(c, _)| c.len() == 3 && is_all_octilinear(c)),
            "expected a 3-point straightened candidate, got {cands:?}"
        );
        for (c, _) in &cands {
            assert!(is_all_octilinear(c) && !has_acute(c));
            assert!(interior_jogs(c, 0.8) < interior_jogs(&pts, 0.8));
        }
    }

    #[test]
    fn jog_collapse_enlarges_short_corner_chamfer_before_squaring() -> Fallible {
        // H run, 0.42 mm chamfer, V run.
        let pts = vec![[0.0, 0.0], [5.0, 0.0], [5.3, 0.3], [5.3, 6.0], [8.0, 6.0]];
        let cands = jog_collapses(&pts, 0.25);
        let first = &cands.first().ok_or("no candidate")?.0;
        // The first candidate keeps a 45° chamfer of at least the jog length.
        assert_eq!(first.len(), 5);
        assert!(distance(first[1], first[2]) >= JOG_MM - 1e-9);
        // Squaring the corner is offered as a fallback.
        assert!(cands.iter().any(|(c, _)| c.len() == 4));
        Ok(())
    }

    #[test]
    fn jog_collapse_never_reverses_or_turns_acute() {
        // A U-turn: collapsing the short base would fold the run back.
        let pts = vec![[0.0, 0.0], [5.0, 0.0], [5.0, 0.5], [0.0, 0.5], [0.0, 3.0]];
        for (c, _) in jog_collapses(&pts, 0.25) {
            assert!(!has_acute(&c), "acute candidate {c:?}");
        }
    }

    #[test]
    fn jog_collapse_turns_a_staircase_into_one_diagonal() -> Fallible {
        // Vertical in, four 0.5 mm steps averaging 45°, horizontal out.
        let pts = vec![
            [0.0, 0.0],
            [0.0, 5.0],
            [0.5, 5.5],
            [0.5, 6.0],
            [1.0, 6.5],
            [1.0, 7.0],
            [1.5, 7.5],
            [6.0, 7.5],
        ];
        let cands = jog_collapses(&pts, 0.25);
        let best = cands
            .iter()
            .map(|(c, _)| c)
            .filter(|c| interior_jogs(c, 0.8) == 0)
            .min_by_key(|c| c.len())
            .ok_or("no jog-free candidate")?;
        assert!(best.len() <= 4, "staircase left {best:?}");
        assert!(is_all_octilinear(best) && !has_acute(best));
        Ok(())
    }

    #[test]
    fn parallel_offset_connector_centres_on_the_window() -> Fallible {
        let pts = vec![
            [0.0, 0.0],
            [4.0, 0.0],
            [4.4, 0.4],
            [4.8, 0.4],
            [5.2, 0.8],
            [10.0, 0.8],
        ];
        let mid = parallel_offset_connector(&pts, 1, 4, [1.0, 0.0], [4.6, 0.4])
            .ok_or("connector does not fit")?;
        assert!((mid[1][1] - 0.8).abs() < 1e-9 && mid[0][1].abs() < 1e-9);
        assert!(is_octilinear_seg(mid[0], mid[1]));
        Ok(())
    }
}
