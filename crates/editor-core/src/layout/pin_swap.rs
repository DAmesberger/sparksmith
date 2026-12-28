//! Function-aware pin-swap engine with live geometric schematic backpropagation.
//!
//! Supports both:
//! - [`PinSwapScope::DeclaredGroup`]: library-declared `SwapGroup`s on a binding
//!   (resistor arrays, connector banks, symmetric passives, logic gates).
//! - [`PinSwapScope::FunctionCompatible`]: programmable IC / MCU alternate-function
//!   pin-mux compatibility verified against `TerminalFunctions`, `PinOption`s,
//!   shared `Resource`/`Role` capacities, `Excludes`/`Requires` constraints, and
//!   sandboxed Rhai [`PinRule`](crate::functions::PinRule)s.
//!
//! Every mutation runs atomically on a forked candidate and updates schematic
//! wires, net labels (cleanly re-anchoring stubs to the new pin coordinates and
//! exit direction without diagonal crossings through the symbol body), `nets`,
//! `no_connect`, `functions`, `pin_config`, `diff_pairs`, and unlocked copper.
use crate::diagnostics::{Error, Result};
use crate::functions::pin_config::{PinConfig, check_config};
use crate::functions::rules::RuleNote;
use crate::functions::{
    ActiveFunction, Direction, Function, FunctionSelections, Resolution, SignalKind,
};
use crate::geometry::{Bounds, Point, distance};
use crate::ids::{Endpoint, FunctionId, Id, SheetId, TerminalId};
use crate::instances::{self, Resolved};
use crate::layout::autoroute::unroute::{self, UnrouteRequest};
use crate::layout::{self, blocks};
use crate::library::{ComponentDefinition, SwapGroupSource};
use crate::model::{Corner, Label, LabelKind, Project, Wire, WireEnd};
use crate::nets;
use crate::schematic::{self, PlacedUnit, labels};
use crate::units::{NM_PER_MM, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// One pair of electrical terminals to exchange on an instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PinSwapPair {
    pub terminal_a: TerminalId,
    pub terminal_b: TerminalId,
}

/// Authority under which two terminals may be swapped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", content = "group", rename_all = "snake_case")]
pub enum PinSwapScope {
    /// Library-declared `SwapGroupSource::Declared` swap group on the binding.
    DeclaredGroup(String),
    /// Alternate-function / pin-mux compatible terminals on a programmable IC / MCU.
    FunctionCompatible,
}

impl PinSwapScope {
    /// Human-readable group or scope label for summaries.
    pub fn label(&self) -> &str {
        match self {
            Self::DeclaredGroup(g) => g.as_str(),
            Self::FunctionCompatible => "function_compatible",
        }
    }
}

/// Request to atomically swap terminals on `instance`, updating schematic wires
/// & net labels, netlists, `pin_config`, `functions`, `no_connect`, `diff_pairs`,
/// and unlocked layout copper together in one undo step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PinSwapRequest {
    pub instance: Id,
    pub scope: PinSwapScope,
    pub swaps: Vec<PinSwapPair>,
    /// Explicitly allow swapping boot/strapping pins (defaults to `false`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_strapping: bool,
}

/// One legally compatible target terminal for interactive or automated pin-swap.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PinSwapCandidate {
    pub target_terminal: TerminalId,
    pub target_pin_name: String,
    pub scope: PinSwapScope,
    /// Matched function label when swapping under [`PinSwapScope::FunctionCompatible`]
    /// (or active function label if known).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_function: Option<String>,
    /// Net currently attached to `target_terminal`, if occupied (`None` if free).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occupied_net: Option<String>,
    /// Change in airwire crossings on this instance (`< 0` means fewer crossings).
    pub crossing_delta: i32,
    /// Change in Manhattan HPWL on this instance in millimetres (`< 0` means shorter).
    pub hpwl_delta_mm: f64,
}

/// Compact summary of one committed pin swap (for `AutorouteReport` and UI banners).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PinSwapSummary {
    pub instance: Id,
    pub designator: String,
    pub scope: PinSwapScope,
    pub terminal_a: TerminalId,
    pub pin_a_name: String,
    pub terminal_b: TerminalId,
    pub pin_b_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_a: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_b: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_function: Option<String>,
    pub crossing_delta: i32,
    pub hpwl_delta_mm: f64,
}

/// Outcome of atomically applying a [`PinSwapRequest`] to both schematic and layout.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PinSwapOutcome {
    pub instance: Id,
    pub scope: PinSwapScope,
    pub swaps_applied: usize,
    pub wires_updated: usize,
    pub labels_updated: usize,
    pub nets_updated: usize,
    pub tracks_unrouted: usize,
    pub vias_unrouted: usize,
    pub crossings_before: usize,
    pub crossings_after: usize,
    pub hpwl_before_mm: f64,
    pub hpwl_after_mm: f64,
}

/// Maximum number of 2-opt rounds per component during automatic pin-swap optimization.
const MAX_OPT_ROUNDS_PER_INSTANCE: usize = 16;
/// Minimum HPWL reduction (mm) required to commit a zero-crossing-delta automatic swap.
const AUTO_SWAP_MIN_HPWL_GAIN_MM: f64 = 2.0;
/// Maximum HPWL penalty (mm) tolerated when committing a crossing-reducing automatic swap.
const AUTO_SWAP_MAX_HPWL_PENALTY_MM: f64 = 5.0;

/// List all legally compatible swap targets for `(instance, terminal)`, combining
/// both declared `SwapGroup`s and function-compatible MCU alternate-function pins.
///
/// Every returned [`PinSwapCandidate`] is fork-verified via [`apply_pin_swap`],
/// guaranteeing zero pin-mux conflicts, zero locked-pin/copper violations, and
/// clean schematic backpropagation. Sorted by `(crossing_delta, hpwl_delta_mm)`.
pub fn compatible_swap_targets(
    project: &Project,
    instance: Id,
    terminal: TerminalId,
    allow_strapping: bool,
) -> Result<Vec<PinSwapCandidate>> {
    let inst = project
        .instance(instance)
        .ok_or_else(|| Error::NotFound(format!("pin_swap: unknown instance {instance}")))?;
    let resolved = instances::resolve(&project.library, inst)?;
    let comp = &resolved.component.definition;
    let source_term = comp.terminal(terminal).ok_or_else(|| {
        Error::NotFound(format!(
            "pin_swap: {} has no terminal {}",
            inst.designator, terminal.0
        ))
    })?;
    if !source_term.is_electrical() {
        return Ok(Vec::new());
    }
    if inst.pin_config.get(&terminal).is_some_and(|c| c.locked) {
        return Ok(Vec::new());
    }
    let Some(physical) = resolved.physical else {
        return Ok(Vec::new());
    };
    let binding = &physical.binding.definition;

    // Collect candidate (target_terminal, scope) pairs: DeclaredGroup takes priority
    // over FunctionCompatible when both apply to the same target terminal.
    let mut candidate_scopes: BTreeMap<TerminalId, PinSwapScope> = BTreeMap::new();
    for group in &binding.swap_groups {
        if group.source == SwapGroupSource::Declared && group.terminals.contains(&terminal) {
            for &t in &group.terminals {
                if t != terminal {
                    candidate_scopes
                        .entry(t)
                        .or_insert_with(|| PinSwapScope::DeclaredGroup(group.name.clone()));
                }
            }
        }
    }
    for t in &comp.terminals {
        if t.id != terminal && t.is_electrical() {
            candidate_scopes
                .entry(t.id)
                .or_insert(PinSwapScope::FunctionCompatible);
        }
    }

    let base_res = resolve_instance_functions(&resolved, &inst.functions, &inst.pin_config)?;
    let source_active = base_res.active(terminal).map(|a| a.label.clone());

    let mut out = Vec::new();
    for (target_terminal, scope) in candidate_scopes {
        let req = PinSwapRequest {
            instance,
            scope: scope.clone(),
            swaps: vec![PinSwapPair {
                terminal_a: terminal,
                terminal_b: target_terminal,
            }],
            allow_strapping,
        };
        let mut trial = project.clone();
        let Ok(outcome) = apply_pin_swap(&mut trial, &req) else {
            continue;
        };
        let target_pin_name = comp
            .terminal(target_terminal)
            .map(|t| t.name.clone())
            .unwrap_or_else(|| format!("{}", target_terminal.0));
        let occupied_net = project
            .net_of(Endpoint {
                instance,
                terminal: target_terminal,
            })
            .map(|n| n.name.clone());
        let matched_function = match &scope {
            PinSwapScope::FunctionCompatible => {
                // Report the active function now carried on `target_terminal` after swap.
                trial
                    .instance(instance)
                    .and_then(|ti| instances::resolve(&trial.library, ti).ok())
                    .and_then(|tr| {
                        let ti = trial.instance(instance)?;
                        resolve_instance_functions(&tr, &ti.functions, &ti.pin_config).ok()
                    })
                    .and_then(|res| res.active(target_terminal).map(|a| a.label.clone()))
                    .or_else(|| source_active.clone())
            }
            PinSwapScope::DeclaredGroup(_) => source_active.clone(),
        };
        let crossing_delta = outcome.crossings_after as i32 - outcome.crossings_before as i32;
        let hpwl_delta_mm = round3(outcome.hpwl_after_mm - outcome.hpwl_before_mm);
        out.push(PinSwapCandidate {
            target_terminal,
            target_pin_name,
            scope,
            matched_function,
            occupied_net,
            crossing_delta,
            hpwl_delta_mm,
        });
    }

    out.sort_by(|a, b| {
        a.crossing_delta
            .cmp(&b.crossing_delta)
            .then_with(|| a.hpwl_delta_mm.total_cmp(&b.hpwl_delta_mm))
            .then_with(|| a.target_terminal.cmp(&b.target_terminal))
    });
    Ok(out)
}

/// Atomically apply a [`PinSwapRequest`] to both schematic and layout.
///
/// Validates either declared `SwapGroup` membership or full function-mux
/// compatibility, refuses locked pins/copper/protected pins, re-anchors schematic
/// net-label stubs and wires cleanly without diagonal symbol crossings, updates
/// `nets`, `no_connect`, `functions`, `pin_config`, and `diff_pairs`, and
/// unroutes unlocked copper on the swapped nets.
pub fn apply_pin_swap(project: &mut Project, request: &PinSwapRequest) -> Result<PinSwapOutcome> {
    if request.swaps.is_empty() {
        return Err(Error::Invalid(
            "pin_swap: at least one terminal pair is required".into(),
        ));
    }
    let inst = project.instance(request.instance).ok_or_else(|| {
        Error::NotFound(format!("pin_swap: unknown instance {}", request.instance))
    })?;
    let resolved = instances::resolve(&project.library, inst)?;
    let comp = &resolved.component.definition;
    let physical = resolved.physical.ok_or_else(|| {
        Error::Invalid(format!(
            "pin_swap: instance {} has no physical binding",
            inst.designator
        ))
    })?;
    let binding = &physical.binding.definition;

    // Build deterministic terminal permutation and check basic terminal validity.
    let mut perm: BTreeMap<TerminalId, TerminalId> = BTreeMap::new();
    for pair in &request.swaps {
        if pair.terminal_a == pair.terminal_b {
            return Err(Error::Invalid(
                "pin_swap: cannot swap a terminal with itself".into(),
            ));
        }
        for t in [pair.terminal_a, pair.terminal_b] {
            if let Some(term) = comp.terminal(t) {
                if !term.is_electrical() {
                    return Err(Error::Invalid(format!(
                        "pin_swap: terminal {} on {} is not electrical",
                        term.name, inst.designator
                    )));
                }
            } else if matches!(request.scope, PinSwapScope::FunctionCompatible) {
                return Err(Error::NotFound(format!(
                    "pin_swap: {} has no terminal {}",
                    inst.designator, t.0
                )));
            }
            if inst.pin_config.get(&t).is_some_and(|c| c.locked) {
                return Err(Error::Conflict(format!(
                    "pin_swap: terminal {} on {} is locked",
                    terminal_name(comp, t),
                    inst.designator
                )));
            }
        }
        let img_a = perm
            .get(&pair.terminal_a)
            .copied()
            .unwrap_or(pair.terminal_a);
        let img_b = perm
            .get(&pair.terminal_b)
            .copied()
            .unwrap_or(pair.terminal_b);
        perm.insert(pair.terminal_a, img_b);
        perm.insert(pair.terminal_b, img_a);
    }
    perm.retain(|k, v| k != v);
    if perm.is_empty() {
        return Err(Error::Invalid("pin_swap: swaps cancel to identity".into()));
    }

    // Scope-specific validation & target function resolution.
    let mut new_functions_override: Option<FunctionSelections> = None;
    let mut new_pin_config_override: Option<BTreeMap<TerminalId, PinConfig>> = None;

    match &request.scope {
        PinSwapScope::DeclaredGroup(group_name) => {
            let group = binding
                .swap_groups
                .iter()
                .find(|g| g.name == *group_name && g.source == SwapGroupSource::Declared)
                .ok_or_else(|| {
                    Error::Invalid(format!(
                        "pin_swap: binding for {} has no declared swap group named {}",
                        inst.designator, group_name
                    ))
                })?;
            for pair in &request.swaps {
                if !group.terminals.contains(&pair.terminal_a)
                    || !group.terminals.contains(&pair.terminal_b)
                {
                    return Err(Error::Invalid(format!(
                        "pin_swap: terminals ({}, {}) are not both in declared swap group {}",
                        pair.terminal_a.0, pair.terminal_b.0, group.name
                    )));
                }
            }
        }
        PinSwapScope::FunctionCompatible => {
            let (fn_sel, cfg_map) = validate_function_compatible_swap(
                project,
                inst,
                &resolved,
                &perm,
                request.allow_strapping,
            )?;
            new_functions_override = Some(fn_sel);
            new_pin_config_override = Some(cfg_map);
        }
    }

    let (crossings_before, hpwl_before_mm) =
        measure_instance_airwire_metrics(project, request.instance);

    // Identify affected nets and refuse if any affected net has locked copper.
    let mut affected_nets: BTreeSet<Id> = BTreeSet::new();
    for &t in perm.keys() {
        let ep = Endpoint {
            instance: request.instance,
            terminal: t,
        };
        if let Some(net) = project.net_of(ep) {
            affected_nets.insert(net.id);
        }
    }
    for &nid in &affected_nets {
        let locked_copper = project.tracks.iter().any(|t| t.net == nid && t.locked)
            || project.vias.iter().any(|v| v.net == nid && v.locked);
        if locked_copper {
            return Err(Error::Conflict(format!(
                "pin_swap: net {} has locked copper and cannot be swapped",
                project.net_name(nid)
            )));
        }
    }

    // Apply atomically on a forked candidate.
    let mut candidate = project.clone();

    // 1. Geometric schematic backpropagation (wires & net labels).
    let (wires_updated, labels_updated) =
        backpropagate_schematic_geometry(&mut candidate, request.instance, &perm)?;

    // 2. Update instance per-terminal metadata (`no_connect`, `functions`, `pin_config`).
    if let Some(ci) = candidate
        .instances
        .iter_mut()
        .find(|i| i.id == request.instance)
    {
        let old_nc = ci.no_connect.clone();
        ci.no_connect.clear();
        for t in old_nc {
            ci.no_connect.insert(perm.get(&t).copied().unwrap_or(t));
        }
        if let Some(cfg_map) = new_pin_config_override {
            ci.pin_config = cfg_map;
        } else {
            let old_cfg = std::mem::take(&mut ci.pin_config);
            for (t, cfg) in old_cfg {
                ci.pin_config
                    .insert(perm.get(&t).copied().unwrap_or(t), cfg);
            }
        }
        if let Some(fn_sel) = new_functions_override {
            ci.functions = fn_sel;
        } else {
            // In a DeclaredGroup swap, FunctionIds are unique per terminal, so
            // remap any explicit selection onto the destination terminal's matching
            // function (or drop it so the destination's fixed/default function applies).
            let unavailable: BTreeSet<(TerminalId, FunctionId)> = binding
                .unavailable
                .iter()
                .map(|u| (u.terminal, u.function))
                .collect();
            let old_fn = std::mem::take(&mut ci.functions);
            for (src_t, src_fn_id) in old_fn {
                let dst_t = perm.get(&src_t).copied().unwrap_or(src_t);
                if dst_t == src_t {
                    ci.functions.insert(src_t, src_fn_id);
                } else if let Some(src_fn) = find_function(comp, src_t, src_fn_id)
                    && let Some(dst_tf) = comp.terminal(dst_t).and_then(|t| t.functions())
                    && let Some(matched) =
                        match_compatible_function(comp, src_fn, dst_t, dst_tf, &unavailable)
                {
                    ci.functions.insert(dst_t, matched.id);
                }
            }
        }
    }

    // 3. Update schematic/layout net terminal assignments atomically.
    let mut nets_updated = 0usize;
    for net in &mut candidate.nets {
        let mut touched = false;
        for ep in &mut net.terminals {
            if ep.instance == request.instance
                && let Some(&new_t) = perm.get(&ep.terminal)
            {
                ep.terminal = new_t;
                touched = true;
            }
        }
        if touched {
            nets_updated += 1;
        }
    }

    // 4. Update explicit DiffPair endpoints if any reference swapped terminals.
    for dp in &mut candidate.rules.diff_pairs {
        if let Some(ref mut ends) = dp.endpoints {
            for ep in ends.positive.iter_mut().chain(ends.negative.iter_mut()) {
                if ep.instance == request.instance
                    && let Some(&new_t) = perm.get(&ep.terminal)
                {
                    ep.terminal = new_t;
                }
            }
        }
    }

    // 5. Unroute unlocked layout copper on the swapped nets so zero shorted
    //    copper remains after the pads exchange nets.
    let mut tracks_unrouted = 0usize;
    let mut vias_unrouted = 0usize;
    if !affected_nets.is_empty() {
        let req = UnrouteRequest {
            nets: affected_nets.into_iter().collect(),
            ..Default::default()
        };
        let un_rep = unroute::apply(&mut candidate, &req)?;
        tracks_unrouted = un_rep.tracks_removed;
        vias_unrouted = un_rep.vias_removed;
    }

    // 6. Validate instance invariants when this instance has schematic occurrences
    //    so no invalid function selection, pin_config, or wire reference can commit.
    if candidate.occurrences_of(request.instance).next().is_some() {
        instances::check_instance(&candidate, request.instance)?;
    }

    let (crossings_after, hpwl_after_mm) =
        measure_instance_airwire_metrics(&candidate, request.instance);
    *project = candidate;

    Ok(PinSwapOutcome {
        instance: request.instance,
        scope: request.scope.clone(),
        swaps_applied: request.swaps.len(),
        wires_updated,
        labels_updated,
        nets_updated,
        tracks_unrouted,
        vias_unrouted,
        crossings_before,
        crossings_after,
        hpwl_before_mm: round3(hpwl_before_mm),
        hpwl_after_mm: round3(hpwl_after_mm),
    })
}

/// Deterministic pre-route 2-opt pin-swap optimizer across all unlocked placed
/// components (both declared `SwapGroup`s and function-compatible MCU pins).
///
/// Strictly skips locked components, locked blocks, locked pins, locked copper,
/// strapping pins, power/reset/clock/USB pins, and diff-pair pins. Commits swaps
/// that strictly reduce crossings (without blowing up HPWL) or keep crossings
/// non-increasing while reducing HPWL by at least `2.0 mm`.
pub fn optimize_board_pin_swaps(
    project: &mut Project,
    net_scope: Option<&BTreeSet<Id>>,
    out_requests: &mut Vec<PinSwapRequest>,
    out_summaries: &mut Vec<PinSwapSummary>,
) {
    let mut inst_ids: Vec<Id> = project.placements.iter().map(|p| p.instance).collect();
    inst_ids.sort_unstable();
    inst_ids.dedup();

    for inst_id in inst_ids {
        // Respect locked placements and locked blocks.
        if project.placement_of(inst_id).is_some_and(|p| p.locked)
            || blocks::lock_refusal(project, inst_id, "swap pins on").is_some()
        {
            continue;
        }
        let Some(inst) = project.instance(inst_id).cloned() else {
            continue;
        };
        let Ok(resolved) = instances::resolve(&project.library, &inst) else {
            continue;
        };
        let Some(physical) = resolved.physical else {
            continue;
        };
        let comp = &resolved.component.definition;
        let binding = &physical.binding.definition;

        // Collect all candidate pairs for this component (declared groups first,
        // then function-compatible mux terminals).
        let mut candidate_pairs: Vec<(PinSwapScope, TerminalId, TerminalId)> = Vec::new();
        let mut seen_pairs: BTreeSet<(TerminalId, TerminalId)> = BTreeSet::new();

        for group in &binding.swap_groups {
            if group.source != SwapGroupSource::Declared || group.terminals.len() < 2 {
                continue;
            }
            let mut terms = group.terminals.clone();
            terms.sort_unstable();
            terms.dedup();
            for i in 0..terms.len() {
                for j in (i + 1)..terms.len() {
                    let key = (terms[i], terms[j]);
                    if seen_pairs.insert(key) {
                        candidate_pairs.push((
                            PinSwapScope::DeclaredGroup(group.name.clone()),
                            terms[i],
                            terms[j],
                        ));
                    }
                }
            }
        }

        // Collect mux-capable terminals on this component (at least 2 functions).
        let mut mux_terms: Vec<TerminalId> = comp
            .terminals
            .iter()
            .filter(|t| {
                t.is_electrical()
                    && t.functions().is_some_and(|tf| tf.functions.len() >= 2)
                    && !inst.pin_config.get(&t.id).is_some_and(|c| c.locked)
            })
            .map(|t| t.id)
            .collect();
        mux_terms.sort_unstable();
        if mux_terms.len() >= 2 {
            for i in 0..mux_terms.len() {
                for j in (i + 1)..mux_terms.len() {
                    let key = (mux_terms[i], mux_terms[j]);
                    if seen_pairs.insert(key) {
                        candidate_pairs.push((
                            PinSwapScope::FunctionCompatible,
                            mux_terms[i],
                            mux_terms[j],
                        ));
                    }
                }
            }
        }

        if candidate_pairs.is_empty() {
            continue;
        }

        // Deterministic bounded 2-opt descent on `inst_id`.
        for _round in 0..MAX_OPT_ROUNDS_PER_INSTANCE {
            let (cur_cr, cur_hpwl) = measure_instance_airwire_metrics(project, inst_id);
            let mut best: Option<(PinSwapRequest, PinSwapOutcome, Project, i32, f64)> = None;

            for (scope, ta, tb) in &candidate_pairs {
                // Skip pairs where neither terminal is connected to a net.
                let net_a = project.net_of(Endpoint {
                    instance: inst_id,
                    terminal: *ta,
                });
                let net_b = project.net_of(Endpoint {
                    instance: inst_id,
                    terminal: *tb,
                });
                if net_a.is_none() && net_b.is_none() {
                    continue;
                }
                if let Some(sc) = net_scope {
                    let a_ok = net_a.is_none_or(|n| sc.contains(&n.id));
                    let b_ok = net_b.is_none_or(|n| sc.contains(&n.id));
                    if !a_ok || !b_ok {
                        continue;
                    }
                }
                let req = PinSwapRequest {
                    instance: inst_id,
                    scope: scope.clone(),
                    swaps: vec![PinSwapPair {
                        terminal_a: *ta,
                        terminal_b: *tb,
                    }],
                    allow_strapping: false,
                };
                let mut trial = project.clone();
                let Ok(outcome) = apply_pin_swap(&mut trial, &req) else {
                    continue;
                };
                let cr_delta = outcome.crossings_after as i32 - cur_cr as i32;
                let hpwl_delta = outcome.hpwl_after_mm - cur_hpwl;
                let qualifies = (cr_delta < 0 && hpwl_delta <= AUTO_SWAP_MAX_HPWL_PENALTY_MM)
                    || (cr_delta <= 0 && hpwl_delta <= -AUTO_SWAP_MIN_HPWL_GAIN_MM);
                if !qualifies {
                    continue;
                }
                let is_better = best.as_ref().is_none_or(|(_, _, _, b_cr, b_hw)| {
                    cr_delta < *b_cr || (cr_delta == *b_cr && hpwl_delta < *b_hw - 1e-6)
                });
                if is_better {
                    best = Some((req, outcome, trial, cr_delta, hpwl_delta));
                }
            }

            let Some((best_req, best_outcome, next_proj, cr_delta, hpwl_delta)) = best else {
                break;
            };
            let summary =
                build_swap_summary(project, &next_proj, &best_req, cr_delta, round3(hpwl_delta));
            let _ = best_outcome;
            *project = next_proj;
            out_requests.push(best_req);
            if let Some(s) = summary {
                out_summaries.push(s);
            }
        }
    }
}

/// Build a [`PinSwapSummary`] describing one applied single-pair swap request.
pub fn build_swap_summary(
    before: &Project,
    after: &Project,
    req: &PinSwapRequest,
    crossing_delta: i32,
    hpwl_delta_mm: f64,
) -> Option<PinSwapSummary> {
    let pair = req.swaps.first()?;
    let inst = before.instance(req.instance)?;
    let resolved = instances::resolve(&before.library, inst).ok()?;
    let comp = &resolved.component.definition;
    let pin_a_name = comp
        .terminal(pair.terminal_a)
        .map(|t| t.name.clone())
        .unwrap_or_else(|| format!("{}", pair.terminal_a.0));
    let pin_b_name = comp
        .terminal(pair.terminal_b)
        .map(|t| t.name.clone())
        .unwrap_or_else(|| format!("{}", pair.terminal_b.0));
    let net_a = before
        .net_of(Endpoint {
            instance: req.instance,
            terminal: pair.terminal_a,
        })
        .map(|n| n.name.clone());
    let net_b = before
        .net_of(Endpoint {
            instance: req.instance,
            terminal: pair.terminal_b,
        })
        .map(|n| n.name.clone());
    let matched_function = after
        .instance(req.instance)
        .and_then(|ai| instances::resolve(&after.library, ai).ok())
        .and_then(|ar| {
            let ai = after.instance(req.instance)?;
            resolve_instance_functions(&ar, &ai.functions, &ai.pin_config).ok()
        })
        .and_then(|res| {
            res.active(pair.terminal_b)
                .or_else(|| res.active(pair.terminal_a))
                .map(|a| a.label.clone())
        });
    Some(PinSwapSummary {
        instance: req.instance,
        designator: inst.designator.clone(),
        scope: req.scope.clone(),
        terminal_a: pair.terminal_a,
        pin_a_name,
        terminal_b: pair.terminal_b,
        pin_b_name,
        net_a,
        net_b,
        matched_function,
        crossing_delta,
        hpwl_delta_mm,
    })
}

/// Measure `(airwire_crossings, manhattan_hpwl_mm)` for all nets incident to `instance`.
pub fn measure_instance_airwire_metrics(project: &Project, instance: Id) -> (usize, f64) {
    let all_pads = layout::pads(project);
    let mut segs: Vec<(Id, Point, Point)> = Vec::new();
    let mut hpwl = 0.0_f64;
    for pad in &all_pads {
        if pad.instance != instance {
            continue;
        }
        let nearest = all_pads
            .iter()
            .filter(|o| o.net == pad.net && o.instance != instance)
            .min_by(|a, b| {
                distance(pad.position, a.position)
                    .total_cmp(&distance(pad.position, b.position))
                    .then(a.instance.cmp(&b.instance))
            });
        if let Some(other) = nearest {
            hpwl += (pad.position[0] - other.position[0]).abs()
                + (pad.position[1] - other.position[1]).abs();
            segs.push((pad.net, pad.position, other.position));
        }
    }
    let mut crossings = 0usize;
    for i in 0..segs.len() {
        for j in (i + 1)..segs.len() {
            if segs[i].0 != segs[j].0
                && segs_cross_strict(segs[i].1, segs[i].2, segs[j].1, segs[j].2)
            {
                crossings += 1;
            }
        }
    }
    (crossings, hpwl)
}

// ---------------------------------------------------------------------------
// Function-Compatible Pin-Mux Solver & Rule Verification
// ---------------------------------------------------------------------------

fn resolve_instance_functions(
    resolved: &Resolved<'_>,
    selections: &FunctionSelections,
    config: &BTreeMap<TerminalId, PinConfig>,
) -> Result<Resolution> {
    let comp = &resolved.component.definition;
    let unavailable = resolved
        .physical
        .map(|p| p.binding.definition.unavailable.as_slice());
    crate::functions::resolve_with_rules(
        &comp.declarations(),
        &comp.resources,
        &comp.constraints,
        unavailable,
        selections,
        &comp.pin_rules,
        config,
    )
}

/// Validate a [`PinSwapScope::FunctionCompatible`] permutation on `inst` and
/// compute the post-swap `FunctionSelections` and `PinConfigs`.
fn validate_function_compatible_swap(
    project: &Project,
    inst: &crate::model::ComponentInstance,
    resolved: &Resolved<'_>,
    perm: &BTreeMap<TerminalId, TerminalId>,
    allow_strapping: bool,
) -> Result<(FunctionSelections, BTreeMap<TerminalId, PinConfig>)> {
    let comp = &resolved.component.definition;
    let unavailable: BTreeSet<(TerminalId, FunctionId)> = resolved
        .physical
        .map(|p| {
            p.binding
                .definition
                .unavailable
                .iter()
                .map(|u| (u.terminal, u.function))
                .collect()
        })
        .unwrap_or_default();

    let diff_pair_nets: BTreeSet<Id> = project
        .rules
        .diff_pairs
        .iter()
        .flat_map(|dp| [dp.positive, dp.negative])
        .collect();

    let before_res = resolve_instance_functions(resolved, &inst.functions, &inst.pin_config)?;

    // Pre-check every terminal participating in the permutation.
    for &t in perm.keys() {
        let term = comp.terminal(t).ok_or_else(|| {
            Error::NotFound(format!(
                "pin_swap: {} has no terminal {}",
                inst.designator, t.0
            ))
        })?;
        let tf = term.functions().ok_or_else(|| {
            Error::Invalid(format!(
                "pin_swap: terminal {} on {} declares no functions",
                term.name, inst.designator
            ))
        })?;

        // 1. Refuse fixed non-muxed pins (< 2 available functions).
        let avail_count = tf
            .functions
            .iter()
            .filter(|f| !unavailable.contains(&(t, f.id)))
            .count();
        if avail_count < 2 {
            return Err(Error::Invalid(format!(
                "pin_swap: terminal {} on {} is fixed (non-muxed) and cannot be function-swapped",
                term.name, inst.designator
            )));
        }

        // 2. Refuse power/ground, reset, clock/crystal, USB dedicated pins.
        let active = before_res.active(t);
        if is_hard_protected_pin(comp, term.name.as_str(), tf, active) {
            return Err(Error::Invalid(format!(
                "pin_swap: terminal {} on {} is a dedicated power/reset/clock/USB pin",
                term.name, inst.designator
            )));
        }

        // 3. Refuse strapping/boot pins unless explicitly allowed.
        if !allow_strapping && is_strapping_pin(term.name.as_str(), active, &before_res.notes, t) {
            return Err(Error::Conflict(format!(
                "pin_swap: terminal {} on {} is a protected strapping/boot pin",
                term.name, inst.designator
            )));
        }

        // 4. Protect differential-pair nets from accidental single-pin swaps.
        if let Some(net) = project.net_of(Endpoint {
            instance: inst.id,
            terminal: t,
        }) && diff_pair_nets.contains(&net.id)
        {
            return Err(Error::Conflict(format!(
                "pin_swap: terminal {} on {} belongs to differential pair net {}",
                term.name, inst.designator, net.name
            )));
        }
    }

    // Build post-swap function selections and pin_config.
    // `perm` maps `old_terminal -> new_terminal` (where the signal on `old_terminal`
    // moves to `new_terminal`).
    let mut next_functions = inst.functions.clone();
    let mut next_pin_config = inst.pin_config.clone();

    // Clear explicit selections/configs for every destination terminal first.
    for &dst in perm.values() {
        next_functions.remove(&dst);
        next_pin_config.remove(&dst);
    }

    for (&src, &dst) in perm {
        let src_connected = project
            .net_of(Endpoint {
                instance: inst.id,
                terminal: src,
            })
            .is_some();
        let src_explicit = inst.functions.contains_key(&src);
        let src_active = before_res.active(src);

        // If `src` carries a net or an explicit function selection, `dst` MUST
        // support a compatible function for it.
        if src_connected || src_explicit {
            let src_fn = src_active
                .and_then(|a| find_function(comp, src, a.function))
                .ok_or_else(|| {
                    Error::Invalid(format!(
                        "pin_swap: terminal {} on {} has no active function to swap",
                        terminal_name(comp, src),
                        inst.designator
                    ))
                })?;

            let dst_term = comp.terminal(dst).ok_or_else(|| {
                Error::NotFound(format!(
                    "pin_swap: {} has no terminal {}",
                    inst.designator, dst.0
                ))
            })?;
            let dst_tf = dst_term.functions().ok_or_else(|| {
                Error::Invalid(format!(
                    "pin_swap: terminal {} on {} has no functions",
                    dst_term.name, inst.designator
                ))
            })?;

            let matched = match_compatible_function(comp, src_fn, dst, dst_tf, &unavailable)
                .ok_or_else(|| {
                    Error::Invalid(format!(
                        "pin_swap: terminal {} on {} does not support function ‘{}’ from {}",
                        dst_term.name,
                        inst.designator,
                        src_fn.label,
                        terminal_name(comp, src)
                    ))
                })?;

            next_functions.insert(dst, matched.id);
        }

        // Carry `PinConfig` from `src` to `dst`, validating against `dst`'s options.
        if let Some(cfg) = inst.pin_config.get(&src) {
            let dst_opts = comp
                .terminal(dst)
                .and_then(|t| t.functions())
                .map(|tf| tf.options.as_slice())
                .unwrap_or(&[]);
            check_config(dst_opts, cfg).map_err(|e| {
                Error::Invalid(format!(
                    "pin_swap: terminal {} on {} cannot accept pin config from {}: {e}",
                    terminal_name(comp, dst),
                    inst.designator,
                    terminal_name(comp, src)
                ))
            })?;
            next_pin_config.insert(dst, cfg.clone());
        }
    }

    // Validate the post-swap assignment through `functions::resolve_with_rules`!
    let after_res = resolve_instance_functions(resolved, &next_functions, &next_pin_config)?;

    // Reject if ANY conflict or new unmet requirement or rule failure appears.
    if !after_res.conflicts.is_empty() {
        let msg = after_res
            .conflicts
            .first()
            .map(|c| c.message())
            .unwrap_or("pin-mux conflict");
        return Err(Error::Conflict(format!(
            "pin_swap: post-swap pin-mux conflict on {}: {msg}",
            inst.designator
        )));
    }
    if after_res.incomplete.len() > before_res.incomplete.len() {
        return Err(Error::Conflict(format!(
            "pin_swap: post-swap assignment on {} introduces an unmet peripheral requirement",
            inst.designator
        )));
    }
    if after_res.rule_failures.len() > before_res.rule_failures.len() {
        return Err(Error::Conflict(format!(
            "pin_swap: pin rule failed on {} after swap",
            inst.designator
        )));
    }
    // Reject if the swap triggers a new strapping/boot warning when `!allow_strapping`.
    if !allow_strapping {
        let before_warn_keys: BTreeSet<(u32, &str)> = before_res
            .notes
            .iter()
            .map(|n| (n.rule.0, n.message.as_str()))
            .collect();
        for note in &after_res.notes {
            if !before_warn_keys.contains(&(note.rule.0, note.message.as_str()))
                && mentions_strapping(&note.message)
            {
                return Err(Error::Conflict(format!(
                    "pin_swap: swap triggers strapping pin rule on {}: {}",
                    inst.designator, note.message
                )));
            }
        }
    }

    Ok((next_functions, next_pin_config))
}

fn terminal_name(comp: &ComponentDefinition, t: TerminalId) -> String {
    comp.terminal(t)
        .map(|term| term.name.clone())
        .unwrap_or_else(|| format!("{}", t.0))
}

fn find_function(
    comp: &ComponentDefinition,
    terminal: TerminalId,
    fn_id: FunctionId,
) -> Option<&Function> {
    comp.terminal(terminal)?
        .functions()?
        .functions
        .iter()
        .find(|f| f.id == fn_id)
}

/// True for dedicated non-swappable pins: power/ground, reset, clock/crystal, USB.
fn is_hard_protected_pin(
    comp: &ComponentDefinition,
    term_name: &str,
    tf: &crate::functions::TerminalFunctions,
    active: Option<&ActiveFunction>,
) -> bool {
    // Electrical power pins are never swappable.
    if let Some(a) = active {
        if a.signal == SignalKind::Power
            || matches!(a.direction, Direction::PowerInput | Direction::PowerOutput)
        {
            return true;
        }
        if let Some(func) = tf.functions.iter().find(|f| f.id == a.function)
            && let Some(rr) = func.resource_role
            && let Some(res) = comp.resources.iter().find(|r| r.id == rr.resource)
            && is_protected_resource(res)
        {
            return true;
        }
    }
    if tf.functions.iter().all(|f| {
        f.signal == SignalKind::Power
            || matches!(f.direction, Direction::PowerInput | Direction::PowerOutput)
    }) {
        return true;
    }

    let up = term_name.trim().to_ascii_uppercase();
    let hard_exact = [
        "GND", "AGND", "DGND", "PGND", "VSS", "VSSA", "VDD", "VDDA", "VDDIO", "VCC", "VBAT",
        "VBUS", "3V3", "5V", "RESET", "NRST", "RST", "RSTN", "NRESET", "MCLR", "USB_DP", "USB_DM",
        "USB_D+", "USB_D-", "D+", "D-", "DP", "DM", "SWDIO", "SWCLK", "SWO", "XTAL", "XTAL1",
        "XTAL2", "OSC_IN", "OSC_OUT", "OSCIN", "OSCOUT", "XI", "XO",
    ];
    if hard_exact.contains(&up.as_str()) {
        return true;
    }
    if up.starts_with("VDD")
        || up.starts_with("VSS")
        || up.starts_with("GND")
        || up.starts_with("VCC")
        || up.starts_with("NRST")
        || up.starts_with("XTAL")
        || up.starts_with("OSC_")
        || up.starts_with("USB_D")
    {
        return true;
    }
    if let Some(a) = active {
        let fl = a.label.trim().to_ascii_uppercase();
        if fl.contains("USB_DP")
            || fl.contains("USB_DM")
            || fl.contains("USB_D+")
            || fl.contains("USB_D-")
            || fl.contains("XTAL")
            || fl.contains("OSC_IN")
            || fl.contains("OSC_OUT")
            || fl == "RESET"
            || fl == "NRST"
            || fl == "SWDIO"
            || fl == "SWCLK"
        {
            return true;
        }
    }
    false
}

fn is_protected_resource(res: &crate::functions::Resource) -> bool {
    let check = |s: &str| {
        let low = s.to_ascii_lowercase();
        matches!(
            low.as_str(),
            "usb"
                | "usb2"
                | "usb_otg"
                | "clock"
                | "osc"
                | "xtal"
                | "reset"
                | "power"
                | "swd"
                | "jtag"
        )
    };
    res.interface.as_deref().is_some_and(check) || res.kind.as_deref().is_some_and(check)
}

/// True for strapping/boot/enable pins (`BOOT*`, `GPIO0`, `IO0`, `EN`, `STRAP*`,
/// or terminals flagged by a strapping pin rule note).
fn is_strapping_pin(
    term_name: &str,
    active: Option<&ActiveFunction>,
    notes: &[RuleNote],
    terminal: TerminalId,
) -> bool {
    let up = term_name.trim().to_ascii_uppercase();
    if matches!(
        up.as_str(),
        "EN" | "CHIP_EN" | "CHIP_PU" | "BOOT" | "BOOT0" | "BOOT1" | "GPIO0" | "IO0" | "STRAP"
    ) || up.starts_with("BOOT")
        || up.starts_with("STRAP")
    {
        return true;
    }
    if let Some(a) = active {
        let fl = a.label.trim().to_ascii_uppercase();
        if fl.contains("BOOT") || fl.contains("STRAP") {
            return true;
        }
    }
    notes
        .iter()
        .any(|n| n.terminals.contains(&terminal) && mentions_strapping(&n.message))
}

fn mentions_strapping(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    low.contains("strapping") || low.contains("boot mode") || low.contains("boot pin")
}

/// Find the best compatible function on `dst` matching `src_fn`.
fn match_compatible_function<'a>(
    comp: &ComponentDefinition,
    src_fn: &Function,
    dst: TerminalId,
    dst_tf: &'a crate::functions::TerminalFunctions,
    unavailable: &BTreeSet<(TerminalId, FunctionId)>,
) -> Option<&'a Function> {
    let avail: Vec<&Function> = dst_tf
        .functions
        .iter()
        .filter(|f| !unavailable.contains(&(dst, f.id)))
        .collect();

    // Case 1: Source function takes a peripheral ResourceRole.
    if let Some(src_rr) = src_fn.resource_role {
        // 1a: Exact same peripheral & role (e.g. STM32 AF remap or ESP32 GPIO matrix).
        if let Some(f) = avail
            .iter()
            .find(|f| f.resource_role == Some(src_rr) && electrical_compatible(src_fn, f))
        {
            return Some(*f);
        }

        // 1b: Same peripheral kind/interface and matching role signal/interface_role
        // (e.g. swapping ADC1_CH0 -> ADC1_CH3 or I2C1_SDA -> I2C2_SDA when valid).
        let src_res = comp.resources.iter().find(|r| r.id == src_rr.resource);
        let src_role = src_res.and_then(|r| r.roles.iter().find(|ro| ro.id == src_rr.role));
        if let (Some(sr), Some(sro)) = (src_res, src_role) {
            // First try same resource, compatible channel/role (e.g. ADC channels / PWM channels).
            if let Some(f) = avail.iter().find(|f| {
                let Some(drr) = f.resource_role else {
                    return false;
                };
                if drr.resource != src_rr.resource || !electrical_compatible(src_fn, f) {
                    return false;
                }
                let Some(dro) = sr.roles.iter().find(|ro| ro.id == drr.role) else {
                    return false;
                };
                roles_compatible(sr, sro, sr, dro)
            }) {
                return Some(*f);
            }
            // Next try another resource of the exact same interface/kind and matching role signal.
            if let Some(f) = avail.iter().find(|f| {
                let Some(drr) = f.resource_role else {
                    return false;
                };
                if !electrical_compatible(src_fn, f) {
                    return false;
                }
                let Some(dr) = comp.resources.iter().find(|r| r.id == drr.resource) else {
                    return false;
                };
                let Some(dro) = dr.roles.iter().find(|ro| ro.id == drr.role) else {
                    return false;
                };
                same_resource_family(sr, dr) && roles_compatible(sr, sro, dr, dro)
            }) {
                return Some(*f);
            }
        }
        return None;
    }

    // Case 2: Source function has NO ResourceRole (e.g. GPIO, generic digital/analog).
    // 2a: Exact case-insensitive label match with compatible electrical type.
    if let Some(f) = avail.iter().find(|f| {
        f.resource_role.is_none()
            && f.label.eq_ignore_ascii_case(&src_fn.label)
            && electrical_compatible(src_fn, f)
    }) {
        return Some(*f);
    }

    // 2b: Same general-purpose non-resource function with compatible signal/direction/drive.
    // Match generic GPIO/digital/analog roles without crossing Analog <-> Digital.
    if is_generic_gpio_label(&src_fn.label)
        && let Some(f) = avail.iter().find(|f| {
            f.resource_role.is_none()
                && is_generic_gpio_label(&f.label)
                && electrical_compatible(src_fn, f)
        })
    {
        return Some(*f);
    }

    // 2c: Same functional class prefix for non-resource functions (e.g. "ADC_IN0" <-> "ADC_IN3",
    // "PWM_CH0" <-> "PWM_CH2", "I2C_SDA" <-> "I2C_SDA").
    if let Some(src_class) = function_class_token(&src_fn.label)
        && let Some(f) = avail.iter().find(|f| {
            f.resource_role.is_none()
                && function_class_token(&f.label) == Some(src_class)
                && electrical_compatible(src_fn, f)
        })
    {
        return Some(*f);
    }

    None
}

fn electrical_compatible(src: &Function, dst: &Function) -> bool {
    if src.signal != dst.signal {
        return false;
    }
    let dir_ok = match (src.direction, dst.direction) {
        (a, b) if a == b => true,
        (Direction::Input | Direction::Output, Direction::Bidirectional) => true,
        _ => false,
    };
    if !dir_ok {
        return false;
    }
    // Open-drain nets (like I2C) require open-drain or bidirectional/unspecified drive;
    // push-pull outputs cannot be dropped onto Drive::None (input-only).
    match (src.drive, dst.drive) {
        (a, b) if a == b => true,
        (_, crate::functions::Drive::Unspecified) => true,
        (crate::functions::Drive::Unspecified, _) => true,
        (crate::functions::Drive::None, _) => true,
        (crate::functions::Drive::OpenDrain, crate::functions::Drive::PushPull) => false,
        (_, crate::functions::Drive::None) => false,
        _ => true,
    }
}

fn same_resource_family(a: &crate::functions::Resource, b: &crate::functions::Resource) -> bool {
    if let (Some(ia), Some(ib)) = (&a.interface, &b.interface) {
        return ia.eq_ignore_ascii_case(ib);
    }
    if let (Some(ka), Some(kb)) = (&a.kind, &b.kind) {
        return ka.eq_ignore_ascii_case(kb);
    }
    false
}

fn roles_compatible(
    sr: &crate::functions::Resource,
    sro: &crate::functions::Role,
    dr: &crate::functions::Resource,
    dro: &crate::functions::Role,
) -> bool {
    if let (Some(sa), Some(sb)) = (&sro.interface_role, &dro.interface_role) {
        return sa.eq_ignore_ascii_case(sb);
    }
    if let (Some(sa), Some(sb)) = (&sro.signal, &dro.signal) {
        return sa.eq_ignore_ascii_case(sb);
    }
    if sro.label.eq_ignore_ascii_case(&dro.label) {
        return true;
    }
    // Interchangeable ADC / PWM / timer channels on an ADC/timer resource:
    let is_channel_resource = |r: &crate::functions::Resource| {
        let check = |s: &str| {
            let l = s.to_ascii_lowercase();
            matches!(l.as_str(), "adc" | "pwm" | "dac" | "gpio")
        };
        r.kind.as_deref().is_some_and(check) || r.interface.as_deref().is_some_and(check)
    };
    is_channel_resource(sr) && is_channel_resource(dr)
}

fn is_generic_gpio_label(label: &str) -> bool {
    let up = label.trim().to_ascii_uppercase();
    up == "GPIO"
        || up.starts_with("GPIO_")
        || up.starts_with("GPIO ")
        || up == "DIO"
        || up == "DIGITAL"
        || up == "IO"
}

fn function_class_token(label: &str) -> Option<&'static str> {
    let up = label.trim().to_ascii_uppercase();
    if up.contains("ADC") {
        Some("ADC")
    } else if up.contains("DAC") {
        Some("DAC")
    } else if up.contains("PWM") {
        Some("PWM")
    } else if up.contains("I2C") && up.contains("SDA") {
        Some("I2C_SDA")
    } else if up.contains("I2C") && up.contains("SCL") {
        Some("I2C_SCL")
    } else if up.contains("SPI") && up.contains("MOSI") {
        Some("SPI_MOSI")
    } else if up.contains("SPI") && up.contains("MISO") {
        Some("SPI_MISO")
    } else if up.contains("SPI") && (up.contains("SCK") || up.contains("CLK")) {
        Some("SPI_SCK")
    } else if up.contains("SPI") && (up.contains("CS") || up.contains("SS") || up.contains("NSS")) {
        Some("SPI_CS")
    } else if (up.contains("UART") || up.contains("USART")) && up.contains("TX") {
        Some("UART_TX")
    } else if (up.contains("UART") || up.contains("USART")) && up.contains("RX") {
        Some("UART_RX")
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Clean Geometric Schematic Backpropagation
// ---------------------------------------------------------------------------

struct PinGeom {
    sheet: SheetId,
    end: Point,
    outward: Point,
    body_bounds: Option<Bounds>,
}

/// Locate the placed schematic pin geometry for `(instance, terminal)`.
fn placed_pin_geom(
    project: &Project,
    instance: Id,
    terminal: TerminalId,
    preferred_sheet: Option<SheetId>,
) -> Option<PinGeom> {
    let mut occs: Vec<_> = project.occurrences_of(instance).collect();
    if let Some(sheet) = preferred_sheet {
        occs.sort_by_key(|o| usize::from(o.sheet != sheet));
    }
    for occ in occs {
        let Ok(unit) = schematic::placed_unit(project, occ.id) else {
            continue;
        };
        let Some(pin) = unit.pins.iter().find(|p| p.terminal == terminal) else {
            continue;
        };
        let dir = labels::outward(&unit, terminal).unwrap_or([1.0, 0.0]);
        let body_bounds = symbol_body_bounds(&unit);
        return Some(PinGeom {
            sheet: occ.sheet,
            end: pin.end,
            outward: dir,
            body_bounds,
        });
    }
    None
}

fn symbol_body_bounds(unit: &PlacedUnit) -> Option<Bounds> {
    unit.shapes
        .iter()
        .map(|s| s.shape.bounds(s.width))
        .reduce(Bounds::union)
}

/// Re-anchor all schematic wires and net labels attached to swapped terminals
/// on `instance`, keeping net-label stubs cleanly anchored to the new pin
/// coordinates & exit direction and preventing diagonal wires across the IC body.
fn backpropagate_schematic_geometry(
    project: &mut Project,
    instance: Id,
    perm: &BTreeMap<TerminalId, TerminalId>,
) -> Result<(usize, usize)> {
    // Snapshot initial pin geometry, net names, and label wire degrees before mutating.
    let mut net_name_by_term: BTreeMap<TerminalId, String> = BTreeMap::new();
    for &t in perm.keys() {
        if let Some(net) = project.net_of(Endpoint {
            instance,
            terminal: t,
        }) {
            net_name_by_term.insert(t, net.name.clone());
        }
    }

    let mut label_degree: BTreeMap<Id, usize> = BTreeMap::new();
    for wire in &project.wires {
        if let Some(lid) = wire.from.label_id() {
            *label_degree.entry(lid).or_default() += 1;
        }
        if let Some(lid) = wire.to.label_id() {
            *label_degree.entry(lid).or_default() += 1;
        }
    }

    let stub_mm_default = labels::DEFAULT_STUB_NM as f64 / NM_PER_MM as f64;
    let mut wires_updated = 0usize;
    let mut labels_updated = 0usize;

    // Collect indices of wires touching any swapped terminal on `instance`.
    let wire_ids: Vec<Id> = project
        .wires
        .iter()
        .filter(|w| {
            matches!(w.from, WireEnd::Terminal(ep) if ep.instance == instance && perm.contains_key(&ep.terminal))
                || matches!(w.to, WireEnd::Terminal(ep) if ep.instance == instance && perm.contains_key(&ep.terminal))
        })
        .map(|w| w.id)
        .collect();

    let mut wires_to_remove: BTreeSet<Id> = BTreeSet::new();
    let mut new_labels: Vec<Label> = Vec::new();
    let mut new_wires: Vec<Wire> = Vec::new();
    let mut used_names: BTreeSet<String> = project
        .nets
        .iter()
        .map(|n| n.name.to_ascii_lowercase())
        .chain(project.labels.iter().map(|l| l.name.to_ascii_lowercase()))
        .collect();

    for wid in wire_ids {
        let Some(wire_snapshot) = project.wires.iter().find(|w| w.id == wid).cloned() else {
            continue;
        };
        let from_swapped = match wire_snapshot.from {
            WireEnd::Terminal(ep) if ep.instance == instance => {
                perm.get(&ep.terminal).copied().map(|nt| (ep.terminal, nt))
            }
            _ => None,
        };
        let to_swapped = match wire_snapshot.to {
            WireEnd::Terminal(ep) if ep.instance == instance => {
                perm.get(&ep.terminal).copied().map(|nt| (ep.terminal, nt))
            }
            _ => None,
        };

        // Case 1: Net-label stub wire (`Terminal <-> degree-1 Label`).
        let single_label_stub = match (
            from_swapped,
            to_swapped,
            wire_snapshot.from,
            wire_snapshot.to,
        ) {
            (Some((old_t, new_t)), None, _, WireEnd::Label(lref))
                if label_degree.get(&lref.label).copied().unwrap_or(0) == 1 =>
            {
                Some((old_t, new_t, lref.label, true))
            }
            (None, Some((old_t, new_t)), WireEnd::Label(lref), _)
                if label_degree.get(&lref.label).copied().unwrap_or(0) == 1 =>
            {
                Some((old_t, new_t, lref.label, false))
            }
            _ => None,
        };

        if let Some((old_t, new_t, label_id, term_is_from)) = single_label_stub {
            let old_geom = placed_pin_geom(project, instance, old_t, Some(wire_snapshot.sheet));
            let new_geom = placed_pin_geom(project, instance, new_t, Some(wire_snapshot.sheet));

            // Preserve existing stub length when reasonable, otherwise use 2.54 mm.
            let stub_len = project
                .label(label_id)
                .and_then(|l| {
                    let old_end = old_geom.as_ref()?.end;
                    let d = distance(old_end, l.position.to_mm_f64());
                    (d > 0.25 && d <= 10.16).then_some(d)
                })
                .unwrap_or(stub_mm_default);

            if let Some(w) = project.wires.iter_mut().find(|w| w.id == wid) {
                let new_ep = WireEnd::Terminal(Endpoint {
                    instance,
                    terminal: new_t,
                });
                if term_is_from {
                    w.from = new_ep;
                } else {
                    w.to = new_ep;
                }
                w.corners.clear();
                if let Some(ref ng) = new_geom {
                    w.sheet = ng.sheet;
                }
                wires_updated += 1;
            }

            if let Some(ng) = new_geom
                && let Some(lbl) = project.labels.iter_mut().find(|l| l.id == label_id)
            {
                let pos_mm = [
                    ng.end[0] + ng.outward[0] * stub_len,
                    ng.end[1] + ng.outward[1] * stub_len,
                ];
                lbl.sheet = ng.sheet;
                lbl.position = PointNm::from_mm_f64_rounded(pos_mm)?;
                lbl.rotation = labels::auto_rotation(lbl.kind, ng.outward);
                lbl.manual = false;
                labels_updated += 1;
            }
            continue;
        }

        // Case 2: Both ends on the same swapped instance, or direct wire to another
        // terminal / junction / sheet-pin / multi-wire label.
        if from_swapped.is_some() && to_swapped.is_some() {
            // Simple internal jumper on the same component: update both endpoints and clear corners.
            if let Some(w) = project.wires.iter_mut().find(|w| w.id == wid) {
                if let Some((_, nt)) = from_swapped {
                    w.from = WireEnd::Terminal(Endpoint {
                        instance,
                        terminal: nt,
                    });
                }
                if let Some((_, nt)) = to_swapped {
                    w.to = WireEnd::Terminal(Endpoint {
                        instance,
                        terminal: nt,
                    });
                }
                w.corners.clear();
                wires_updated += 1;
            }
            continue;
        }

        let (old_t, new_t, other_end, term_is_from) = if let Some((ot, nt)) = from_swapped {
            (ot, nt, wire_snapshot.to, true)
        } else if let Some((ot, nt)) = to_swapped {
            (ot, nt, wire_snapshot.from, false)
        } else {
            continue;
        };

        let new_geom = placed_pin_geom(project, instance, new_t, Some(wire_snapshot.sheet));
        let other_pos = schematic::end_position(project, other_end);

        // If no schematic geometry exists (headless PCB-only fixture), simply re-anchor.
        let (Some(ng), Some(far_pt)) = (new_geom, other_pos) else {
            if let Some(w) = project.wires.iter_mut().find(|w| w.id == wid) {
                let new_ep = WireEnd::Terminal(Endpoint {
                    instance,
                    terminal: new_t,
                });
                if term_is_from {
                    w.from = new_ep;
                } else {
                    w.to = new_ep;
                }
                wires_updated += 1;
            }
            continue;
        };

        let same_sheet = ng.sheet == wire_snapshot.sheet;
        let can_reanchor_cleanly =
            same_sheet && can_route_orthogonally_clear(&ng, far_pt, stub_mm_default);

        if can_reanchor_cleanly {
            let dogleg =
                build_clean_orthogonal_corners(ng.end, ng.outward, far_pt, stub_mm_default)?;
            if let Some(w) = project.wires.iter_mut().find(|w| w.id == wid) {
                let new_ep = WireEnd::Terminal(Endpoint {
                    instance,
                    terminal: new_t,
                });
                if term_is_from {
                    w.from = new_ep;
                    w.corners = dogleg;
                } else {
                    w.to = new_ep;
                    let mut rev = dogleg;
                    rev.reverse();
                    w.corners = rev;
                }
                wires_updated += 1;
            }
        } else {
            // Re-anchoring directly would cross the symbol body or change sheets:
            // convert cleanly to a matched NetLabel pair using the net's name!
            let raw_name = net_name_by_term
                .get(&old_t)
                .cloned()
                .filter(|n| nets::name_valid(n))
                .unwrap_or_else(|| allocate_clean_net_name(&mut used_names, old_t));
            let label_kind = if same_sheet {
                LabelKind::Local
            } else {
                LabelKind::Global {
                    shape: crate::model::PortShape::Bidirectional,
                }
            };

            // 1. Clean net-label stub on the new terminal `new_t`.
            let new_lbl_id = project.allocate()?;
            let new_wire_id = project.allocate()?;
            let new_lbl_pos = PointNm::from_mm_f64_rounded([
                ng.end[0] + ng.outward[0] * stub_mm_default,
                ng.end[1] + ng.outward[1] * stub_mm_default,
            ])?;
            new_labels.push(Label {
                id: new_lbl_id,
                sheet: ng.sheet,
                name: raw_name.clone(),
                kind: label_kind,
                position: new_lbl_pos,
                rotation: labels::auto_rotation(label_kind, ng.outward),
                manual: false,
                bus: None,
            });
            new_wires.push(Wire {
                id: new_wire_id,
                sheet: ng.sheet,
                from: WireEnd::Terminal(Endpoint {
                    instance,
                    terminal: new_t,
                }),
                to: WireEnd::label(new_lbl_id),
                corners: Vec::new(),
            });
            labels_updated += 1;
            wires_updated += 1;

            // 2. Replace the far side cleanly with a matching NetLabel.
            match other_end {
                WireEnd::Label(_) => {
                    // Far side is already a label (multi-wire): just drop the old wire to `old_t`.
                    wires_to_remove.insert(wid);
                }
                WireEnd::Terminal(far_ep) => {
                    // Place a clean stub label on `far_ep` and remove the old cross-body wire.
                    wires_to_remove.insert(wid);
                    let far_geom = placed_pin_geom(
                        project,
                        far_ep.instance,
                        far_ep.terminal,
                        Some(wire_snapshot.sheet),
                    );
                    let (far_pos, far_dir) = far_geom
                        .map(|g| (g.end, g.outward))
                        .unwrap_or((far_pt, [1.0, 0.0]));
                    let far_lbl_id = project.allocate()?;
                    let far_wire_id = project.allocate()?;
                    let far_lbl_pos = PointNm::from_mm_f64_rounded([
                        far_pos[0] + far_dir[0] * stub_mm_default,
                        far_pos[1] + far_dir[1] * stub_mm_default,
                    ])?;
                    new_labels.push(Label {
                        id: far_lbl_id,
                        sheet: wire_snapshot.sheet,
                        name: raw_name,
                        kind: label_kind,
                        position: far_lbl_pos,
                        rotation: labels::auto_rotation(label_kind, far_dir),
                        manual: false,
                        bus: None,
                    });
                    new_wires.push(Wire {
                        id: far_wire_id,
                        sheet: wire_snapshot.sheet,
                        from: WireEnd::Terminal(far_ep),
                        to: WireEnd::label(far_lbl_id),
                        corners: Vec::new(),
                    });
                    labels_updated += 1;
                }
                WireEnd::Junction(_) | WireEnd::SheetPin(_) | WireEnd::Free(_) => {
                    // Attach a clean label at the far junction/sheet-pin/free point and drop the old wire.
                    wires_to_remove.insert(wid);
                    let far_lbl_id = project.allocate()?;
                    let far_wire_id = project.allocate()?;
                    let far_lbl_pos = PointNm::from_mm_f64_rounded(far_pt)?;
                    new_labels.push(Label {
                        id: far_lbl_id,
                        sheet: wire_snapshot.sheet,
                        name: raw_name,
                        kind: label_kind,
                        position: far_lbl_pos,
                        rotation: labels::auto_rotation(label_kind, [1.0, 0.0]),
                        manual: true,
                        bus: None,
                    });
                    new_wires.push(Wire {
                        id: far_wire_id,
                        sheet: wire_snapshot.sheet,
                        from: other_end,
                        to: WireEnd::label(far_lbl_id),
                        corners: Vec::new(),
                    });
                    labels_updated += 1;
                }
            }
        }
    }

    if !wires_to_remove.is_empty() {
        project.wires.retain(|w| !wires_to_remove.contains(&w.id));
    }
    project.labels.extend(new_labels);
    project.wires.extend(new_wires);

    Ok((wires_updated, labels_updated))
}

/// Check whether an orthogonal path exiting `ng.end` along `ng.outward` to `far_pt`
/// stays strictly outside the symbol body (no wire crossing through the IC!).
fn can_route_orthogonally_clear(ng: &PinGeom, far_pt: Point, stub_mm: f64) -> bool {
    let dx = far_pt[0] - ng.end[0];
    let dy = far_pt[1] - ng.end[1];
    // Far point must lie generally on the outward half-plane of the new pin.
    let dot = dx * ng.outward[0] + dy * ng.outward[1];
    if dot < -0.5 {
        return false;
    }
    let Some(body) = ng.body_bounds else {
        return true;
    };
    let elbow = [
        ng.end[0] + ng.outward[0] * stub_mm,
        ng.end[1] + ng.outward[1] * stub_mm,
    ];
    let mid = if ng.outward[0].abs() > 0.5 {
        [elbow[0], far_pt[1]]
    } else {
        [far_pt[0], elbow[1]]
    };
    let segs = [(ng.end, elbow), (elbow, mid), (mid, far_pt)];
    for (a, b) in segs {
        if segment_intersects_box_interior(a, b, body) {
            return false;
        }
    }
    true
}

fn build_clean_orthogonal_corners(
    start: Point,
    outward: Point,
    end: Point,
    stub_mm: f64,
) -> Result<Vec<Corner>> {
    const EPS: f64 = 1e-4;
    if (start[0] - end[0]).abs() < EPS || (start[1] - end[1]).abs() < EPS {
        return Ok(Vec::new());
    }
    let mut pts = Vec::new();
    let elbow = [
        start[0] + outward[0] * stub_mm,
        start[1] + outward[1] * stub_mm,
    ];
    let mid = if outward[0].abs() > 0.5 {
        [elbow[0], end[1]]
    } else {
        [end[0], elbow[1]]
    };
    if distance(start, elbow) > EPS && distance(elbow, mid) > EPS {
        pts.push(Corner::sharp_mm(elbow)?);
    }
    if distance(mid, end) > EPS && pts.last().is_none_or(|c| distance(c.at_mm(), mid) > EPS) {
        pts.push(Corner::sharp_mm(mid)?);
    }
    Ok(pts)
}

fn segment_intersects_box_interior(a: Point, b: Point, box_b: Bounds) -> bool {
    const PAD: f64 = 0.05;
    let min_x = box_b.min[0] + PAD;
    let max_x = box_b.max[0] - PAD;
    let min_y = box_b.min[1] + PAD;
    let max_y = box_b.max[1] - PAD;
    if min_x >= max_x || min_y >= max_y {
        return false;
    }
    // Liang-Barsky clip test for interior intersection.
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let mut t0 = 0.0_f64;
    let mut t1 = 1.0_f64;
    let edges = [
        (-dx, a[0] - min_x),
        (dx, max_x - a[0]),
        (-dy, a[1] - min_y),
        (dy, max_y - a[1]),
    ];
    for (p, q) in edges {
        if p.abs() < 1e-9 {
            if q < 0.0 {
                return false;
            }
        } else {
            let r = q / p;
            if p < 0.0 {
                if r > t1 {
                    return false;
                }
                if r > t0 {
                    t0 = r;
                }
            } else {
                if r < t0 {
                    return false;
                }
                if r < t1 {
                    t1 = r;
                }
            }
        }
    }
    t0 < t1
}

fn allocate_clean_net_name(used: &mut BTreeSet<String>, terminal: TerminalId) -> String {
    let mut idx = terminal.0;
    loop {
        let candidate = format!("SWAP_{idx}");
        if used.insert(candidate.to_ascii_lowercase()) {
            return candidate;
        }
        idx = idx.saturating_add(1);
    }
}

fn segs_cross_strict(a: Point, b: Point, c: Point, d: Point) -> bool {
    let orient = |p: Point, q: Point, r: Point| -> f64 {
        (q[0] - p[0]) * (r[1] - p[1]) - (q[1] - p[1]) * (r[0] - p[0])
    };
    let o1 = orient(a, b, c);
    let o2 = orient(a, b, d);
    let o3 = orient(c, d, a);
    let o4 = orient(c, d, b);
    const EPS: f64 = 1e-6;
    ((o1 > EPS && o2 < -EPS) || (o1 < -EPS && o2 > EPS))
        && ((o3 > EPS && o4 < -EPS) || (o3 < -EPS && o4 > EPS))
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}
