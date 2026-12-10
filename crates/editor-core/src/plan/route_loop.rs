//! Deterministic offline neurosymbolic placement-floorplan-routing closed loop.
//!
//! Combines the complete `beta.1` offline pipeline in one deterministic,
//! strictly DRC-gated, monotonically improving orchestrator:
//! 1. Optional `L5` + `L4` floorplan-respecting placement optimization
//!    (`plan::sample::sample_placements`) keeping all locked anchors fixed at 0 nm.
//! 2. Layer 1 + Layer 2 autorouting (`plan_autoroute_with_strategy`: Yan-Wong
//!    MCF escape fanout, Unified PathFinder v2 with `L3a`/`L3b`/`L6`, `A9`
//!    exact window repair, and DRC-gated Gloss polish).
//! 3. Bounded diagnostic repair rounds (`1..=max_repair_rounds`): consumes
//!    `RouteDiagnostics` + `A9` UNSAT conflict cores, evaluates fork-verified
//!    `plan.suggest` proposals and atomic `PinSwap` proposals, selectively
//!    unroutes affected nets, and commits ONLY strictly improving candidates
//!    under the lexicographic A5 board objective.
//! 4. Post-route differential-pair & length-group tuning (`layout.tune_pairs`)
//!    with pour refill and exact DRC rollback protection.
//!
//! Lives in `crate::plan` so `crate::layout` never imports `crate::plan`
//! (preserving the `core-modules` layering invariant).
use super::propose::{
    PinSwapRequest, apply_pin_swap, apply_proposal_ops, suggest_pin_swaps,
    suggest_proposals_with_diagnostics,
};
use super::sample::{SamplePlacementsRequest, sample_placements};
use crate::diagnostics::{Error, Result};
use crate::ids::Id;
use crate::layout::autoroute::board::{AutorouteHooks, AutorouteReport};
use crate::layout::autoroute::diagnostics::diagnose_board;
use crate::layout::autoroute::global::AutorouteBrief;
use crate::layout::autoroute::profile::RoutingProfile;
use crate::layout::autoroute::strategy::{RoutingStrategy, plan_autoroute_with_strategy_and_hooks};
use crate::layout::autoroute::synth::{
    CraftsmanshipMetrics, apply_plan_to_clone, evaluate_craftsmanship,
};
use crate::layout::autoroute::tune::{TunePairsRequest, plan_tune_pairs};
use crate::layout::autoroute::unroute::{self, UnrouteRequest};
use crate::layout::fill::{FillCache, compute_stale};
use crate::layout::{self, apply_routes};
use crate::model::{Project, floorplan::ProposalOp};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Configuration for [`run_neurosymbolic_route_loop`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NeuroLoopOptions {
    /// Maximum bounded diagnostic repair rounds after the initial autoroute.
    pub max_repair_rounds: usize,
    /// Allow `L5` floorplan-respecting placement optimization of unlocked parts
    /// (locked anchors and locked layout blocks NEVER move).
    pub optimize_placement: bool,
    /// Run `layout.tune_pairs` after routing when differential pairs or length
    /// groups exist on the board.
    pub run_tune_pairs: bool,
    /// Base autoroute brief (`prefer_floorplan`, `profile`, `mode`, etc.).
    pub brief: AutorouteBrief,
}

impl Default for NeuroLoopOptions {
    fn default() -> Self {
        let brief = AutorouteBrief {
            prefer_floorplan: true,
            rip_up_existing: true,
            ..Default::default()
        };
        Self {
            max_repair_rounds: 3,
            optimize_placement: true,
            run_tune_pairs: true,
            brief,
        }
    }
}

/// Telemetry for one executed repair round in [`NeuroLoopReport`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct NeuroLoopRound {
    pub round: usize,
    pub action: String,
    pub accepted: bool,
    pub open_before: usize,
    pub open_after: usize,
    pub drc_after: usize,
    pub craftsmanship_after: f64,
}

/// Complete outcome of [`run_neurosymbolic_route_loop`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct NeuroLoopReport {
    pub initial_report: AutorouteReport,
    pub final_report: AutorouteReport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement_option_used: Option<String>,
    pub repair_rounds_run: usize,
    pub proposals_accepted: usize,
    pub pin_swaps_applied: usize,
    pub tuned_pairs: usize,
    pub craftsmanship: CraftsmanshipMetrics,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub round_trace: Vec<NeuroLoopRound>,
}

/// Lexicographic A5 board objective (higher is strictly better):
/// `(clean_pass, -drc_new, -open_connections, craftsmanship_milli, -vias, -length_tenth_mm)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct BoardScore {
    clean: u8,
    neg_drc: i64,
    neg_open: i64,
    craft_milli: i64,
    neg_vias: i64,
    neg_len_tenth: i64,
}

impl BoardScore {
    fn of(report: &AutorouteReport, craft: &CraftsmanshipMetrics) -> Self {
        let clean = u8::from(
            report.clean_pass && report.findings_new.is_empty() && report.open_connections == 0,
        );
        Self {
            clean,
            neg_drc: -(report.findings_new.len() as i64),
            neg_open: -(report.open_connections as i64),
            craft_milli: (craft.craftsmanship_score * 1000.0).round() as i64,
            neg_vias: -(report.total_vias as i64),
            neg_len_tenth: -((report.total_length_mm * 10.0).round() as i64),
        }
    }
}

/// Execute the full deterministic offline neurosymbolic routing closed loop on
/// a cloned candidate without mutating `project`.
pub fn run_neurosymbolic_route_loop(
    project: &Project,
    profile: &RoutingProfile,
    strategy: Option<&RoutingStrategy>,
    options: &NeuroLoopOptions,
) -> Result<(Project, NeuroLoopReport)> {
    run_neurosymbolic_route_loop_with_hooks(
        project,
        profile,
        strategy,
        options,
        &AutorouteHooks::default(),
    )
}

/// Cancellable, progress-streaming form of [`run_neurosymbolic_route_loop`].
pub fn run_neurosymbolic_route_loop_with_hooks(
    project: &Project,
    profile: &RoutingProfile,
    strategy: Option<&RoutingStrategy>,
    options: &NeuroLoopOptions,
    hooks: &AutorouteHooks<'_>,
) -> Result<(Project, NeuroLoopReport)> {
    if hooks.is_cancelled() {
        return Err(Error::Invalid(
            "autoroute.cancelled: routing cancelled".into(),
        ));
    }
    let mut base = project.clone();
    if options.brief.rip_up_existing {
        let req = UnrouteRequest {
            nets: options.brief.nets.clone(),
            all: options.brief.nets.is_empty(),
            ..Default::default()
        };
        let _ = unroute::apply(&mut base, &req);
    }

    // Step 1: Initial Layer 1 + Layer 2 autoroute on the starting placement.
    let initial_plan =
        plan_autoroute_with_strategy_and_hooks(&base, &options.brief, profile, strategy, hooks)?;
    let initial_report = initial_plan.report.clone();
    let mut best_project = apply_plan_to_clone(&base, &initial_plan);
    let mut best_report = initial_plan.report;
    let mut best_craft = evaluate_craftsmanship(&best_project, &best_report);
    let mut best_score = BoardScore::of(&best_report, &best_craft);

    let mut placement_option_used: Option<String> = None;
    let mut repair_rounds_run = 0usize;
    let mut proposals_accepted = 0usize;
    let mut pin_swaps_applied = 0usize;
    let mut round_trace: Vec<NeuroLoopRound> = Vec::new();
    let mut tried_l5 = false;

    // Step 2: Bounded diagnostic repair rounds (`1..=max_repair_rounds`) while
    // open connections or new DRC findings remain.
    for round in 1..=options.max_repair_rounds {
        if hooks.is_cancelled() {
            return Err(Error::Invalid(
                "autoroute.cancelled: routing cancelled".into(),
            ));
        }
        if best_report.clean_pass
            && best_report.open_connections == 0
            && best_report.findings_new.is_empty()
        {
            break;
        }
        repair_rounds_run = round;
        let open_before = best_report.open_connections;

        // Track best candidate discovered in this round under strict monotone A5 guard.
        #[allow(clippy::type_complexity)]
        let mut round_best: Option<(
            BoardScore,
            Project,
            AutorouteReport,
            CraftsmanshipMetrics,
            String,
            Option<String>,
            bool,
            bool,
        )> = None;

        // (a) Declarative atomic pin swaps (untwists crossings on SwapGroups).
        let swap_proposals = suggest_pin_swaps(&best_project);
        for sp in swap_proposals.iter().take(2) {
            let mut cand = best_project.clone();
            let req = PinSwapRequest {
                instance: sp.instance,
                group: sp.group.clone(),
                swaps: sp.swaps.clone(),
            };
            if apply_pin_swap(&mut cand, &req).is_err() {
                continue;
            }
            let mut reroute_brief = options.brief.clone();
            reroute_brief.rip_up_existing = false;
            let Ok(plan) = plan_autoroute_with_strategy_and_hooks(
                &cand,
                &reroute_brief,
                profile,
                strategy,
                hooks,
            ) else {
                if hooks.is_cancelled() {
                    return Err(Error::Invalid(
                        "autoroute.cancelled: routing cancelled".into(),
                    ));
                }
                continue;
            };
            let routed = apply_plan_to_clone(&cand, &plan);
            let craft = evaluate_craftsmanship(&routed, &plan.report);
            let score = BoardScore::of(&plan.report, &craft);
            if score > best_score && round_best.as_ref().is_none_or(|(bs, ..)| score > *bs) {
                round_best = Some((
                    score,
                    routed,
                    plan.report,
                    craft,
                    format!("pin_swap: {}", sp.summary),
                    None,
                    false,
                    true,
                ));
            }
        }

        // (b) Fork-verified floorplan & placement suggestions driven by RouteDiagnostics.
        let diag = best_report
            .diagnostics
            .clone()
            .unwrap_or_else(|| diagnose_board(&best_project, profile).2);
        let suggestions = suggest_proposals_with_diagnostics(&best_project, Some(&diag));
        for prop in suggestions.iter().take(2) {
            if round_best.as_ref().is_some_and(|(bs, ..)| bs.clean == 1) {
                break;
            }
            let mut cand = best_project.clone();
            let Ok(outcome) = apply_proposal_ops(&mut cand, &prop.operations) else {
                continue;
            };
            let mut moved_part = false;
            for cmd in outcome.layout_commands {
                if layout::apply(&mut cand, cmd).is_err() {
                    moved_part = false;
                    break;
                }
                moved_part = true;
            }
            // Selectively unroute affected nets (or full rip-up if a part moved
            // or corridor geometry changed significantly).
            let affected_nets = affected_nets_from_ops(&cand, &prop.operations, &best_report);
            let mut reroute_brief = options.brief.clone();
            if moved_part || affected_nets.is_empty() {
                reroute_brief.rip_up_existing = true;
            } else {
                let un_req = UnrouteRequest {
                    nets: affected_nets.into_iter().collect(),
                    ..Default::default()
                };
                let _ = unroute::apply(&mut cand, &un_req);
                reroute_brief.rip_up_existing = false;
            }

            let Ok(plan) = plan_autoroute_with_strategy_and_hooks(
                &cand,
                &reroute_brief,
                profile,
                strategy,
                hooks,
            ) else {
                if hooks.is_cancelled() {
                    return Err(Error::Invalid(
                        "autoroute.cancelled: routing cancelled".into(),
                    ));
                }
                continue;
            };
            let routed = apply_plan_to_clone(&cand, &plan);
            let craft = evaluate_craftsmanship(&routed, &plan.report);
            let score = BoardScore::of(&plan.report, &craft);
            if score > best_score && round_best.as_ref().is_none_or(|(bs, ..)| score > *bs) {
                round_best = Some((
                    score,
                    routed,
                    plan.report,
                    craft,
                    format!("proposal: {}", prop.summary),
                    None,
                    true,
                    false,
                ));
            }
        }

        // (c) Floorplan-respecting `L5` placement optimization (runs once when
        // unlocked parts exist and routing is not yet 100% clean, preserving all
        // locked mechanical anchors at 0 nm).
        if options.optimize_placement
            && !tried_l5
            && round_best.as_ref().is_none_or(|(bs, ..)| bs.clean != 1)
        {
            tried_l5 = true;
            let req = SamplePlacementsRequest {
                instances: Vec::new(),
                relocate_unlocked: true,
                batch_size: 32,
                num_steps: 12,
                seed: 0,
            };
            if let Ok(sampled) = sample_placements(&base, &req, strategy) {
                for opt in sampled.options.iter().take(2) {
                    if round_best.as_ref().is_some_and(|(bs, ..)| bs.clean == 1) {
                        break;
                    }
                    if opt.metrics.unplaceable > 0 {
                        continue;
                    }
                    let mut cand = base.clone();
                    let mut applied_ok = true;
                    for cmd in &opt.plan.operations {
                        if layout::apply(&mut cand, cmd.clone()).is_err() {
                            applied_ok = false;
                            break;
                        }
                    }
                    if !applied_ok {
                        continue;
                    }
                    let mut reroute_brief = options.brief.clone();
                    reroute_brief.rip_up_existing = true;
                    let Ok(plan) = plan_autoroute_with_strategy_and_hooks(
                        &cand,
                        &reroute_brief,
                        profile,
                        strategy,
                        hooks,
                    ) else {
                        if hooks.is_cancelled() {
                            return Err(Error::Invalid(
                                "autoroute.cancelled: routing cancelled".into(),
                            ));
                        }
                        continue;
                    };
                    let routed = apply_plan_to_clone(&cand, &plan);
                    let craft = evaluate_craftsmanship(&routed, &plan.report);
                    let score = BoardScore::of(&plan.report, &craft);
                    if score > best_score && round_best.as_ref().is_none_or(|(bs, ..)| score > *bs)
                    {
                        round_best = Some((
                            score,
                            routed,
                            plan.report,
                            craft,
                            format!("l5_placement: {} ({})", opt.id, opt.label),
                            Some(opt.id.clone()),
                            false,
                            false,
                        ));
                    }
                }
            }
        }

        if let Some((new_score, new_proj, new_rep, new_craft, action, l5_opt, was_prop, was_swap)) =
            round_best
        {
            let open_after = new_rep.open_connections;
            let drc_after = new_rep.findings_new.len();
            let craft_after = new_craft.craftsmanship_score;
            best_score = new_score;
            best_project = new_proj;
            best_report = new_rep;
            best_craft = new_craft;
            if let Some(opt_id) = l5_opt {
                placement_option_used = Some(opt_id);
            }
            if was_prop {
                proposals_accepted += 1;
            }
            if was_swap {
                pin_swaps_applied += 1;
            }
            round_trace.push(NeuroLoopRound {
                round,
                action,
                accepted: true,
                open_before,
                open_after,
                drc_after,
                craftsmanship_after: craft_after,
            });
        } else {
            round_trace.push(NeuroLoopRound {
                round,
                action: "no strictly improving repair candidate".into(),
                accepted: false,
                open_before,
                open_after: open_before,
                drc_after: best_report.findings_new.len(),
                craftsmanship_after: best_craft.craftsmanship_score,
            });
            break;
        }
    }

    // Step 3: Optional post-route diff-pair & length-group tuning with exact
    // DRC rollback protection and pour refill.
    let mut tuned_pairs = 0usize;
    if options.run_tune_pairs
        && (!best_project.rules.diff_pairs.is_empty()
            || !best_project.rules.length_groups.is_empty())
    {
        let tune_req = TunePairsRequest::default();
        if let Ok(tune_plan) = plan_tune_pairs(&best_project, &tune_req)
            && tune_plan.report.tuned
            && tune_plan.report.findings_new.is_empty()
        {
            let mut tuned_proj = best_project.clone();
            if apply_routes(&mut tuned_proj, tune_plan.edits).is_ok() {
                refill_stale_pours(&mut tuned_proj);
                let new_craft = evaluate_craftsmanship(&tuned_proj, &best_report);
                best_project = tuned_proj;
                best_craft = new_craft;
                tuned_pairs = tune_plan
                    .report
                    .pairs
                    .iter()
                    .filter(|p| p.satisfied)
                    .count();
            }
        }
    }

    let report = NeuroLoopReport {
        initial_report,
        final_report: best_report,
        placement_option_used,
        repair_rounds_run,
        proposals_accepted,
        pin_swaps_applied,
        tuned_pairs,
        craftsmanship: best_craft,
        round_trace,
    };
    Ok((best_project, report))
}

fn affected_nets_from_ops(
    project: &Project,
    ops: &[ProposalOp],
    report: &AutorouteReport,
) -> BTreeSet<Id> {
    let mut nets = BTreeSet::new();
    // Always include any currently open nets so they get routed alongside the repair.
    for row in &report.nets {
        if row.open_connections > 0 {
            nets.insert(row.net);
        }
    }
    for op in ops {
        match op {
            ProposalOp::MovePart { instance, .. } => {
                for net in &project.nets {
                    if net.terminals.iter().any(|ep| ep.instance == *instance) {
                        nets.insert(net.id);
                    }
                }
            }
            ProposalOp::ReshapeCorridor { corridor, .. }
            | ProposalOp::ChangeCorridorLayer { corridor, .. } => {
                for lm in &project.floorplan.layers {
                    if let Some(c) = lm.corridors.iter().find(|c| c.id == *corridor) {
                        for grp in &c.net_groups {
                            match grp {
                                crate::model::floorplan::CorridorNetGroup::Net { net } => {
                                    nets.insert(*net);
                                }
                                crate::model::floorplan::CorridorNetGroup::DiffPair { pair } => {
                                    if let Some(dp) = project.rules.diff_pair(*pair) {
                                        nets.insert(dp.positive);
                                        nets.insert(dp.negative);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    nets
}

fn refill_stale_pours(project: &mut Project) {
    if project.fills.is_empty() {
        return;
    }
    let mut cache = FillCache::default();
    if let Ok(computed) = compute_stale(project, &mut cache)
        && !computed.is_empty()
    {
        let by_id: BTreeMap<Id, crate::model::fill::FilledCopper> = computed.into_iter().collect();
        for fill in project.fills.iter_mut() {
            if let Some(fc) = by_id.get(&fill.id) {
                fill.computed = Some(fc.clone());
            }
        }
    }
}
