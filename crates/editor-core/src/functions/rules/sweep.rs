//! The over-blocking sweep (decision engine §7.1 step 2): every function
//! that is not a terminal's default made active alone, then every pair of
//! them on two different terminals, each resolved and its rules evaluated
//! as a design's resolution would be. A rule that forbids a function or a
//! pair it does not already forbid with nothing selected is listed with
//! what it blocks and whether it cites a source, so a rule that blocks
//! legal pairs (the 24 November run's 168) is found before it ships.
//!
//! A pair the declarations themselves refuse (capacity, `Excludes`) is
//! counted apart and never charged to a rule. A function a rule or the
//! declarations refuse alone is left out of the pairs: every pair with it
//! would say the same. Pure and wasm-safe; it changes nothing.
use super::{
    Evaluator, MAX_RESOLUTION_OPERATIONS, MAX_RULE_OPERATIONS, PinRule, RuleBudget, RuleVerdict,
    compile, evaluate_with, view,
};
use crate::diagnostics::Result;
use crate::functions::pin_config::PinConfigs;
use crate::functions::{
    FunctionConstraint, FunctionSelections, Resolution, Resource, TerminalDeclaration, resolve,
};
use crate::ids::{FunctionId, TerminalId};
use schemars::JsonSchema;
use serde::Serialize;

/// Pairs one sweep evaluates at most (target, sized for the ESP32 module
/// of the example board: 268 selectable functions on 54 terminals, about
/// 35 000 pairs).
pub const MAX_SWEEP_PAIRS: usize = 100_000;
/// Rhai operations one sweep spends at most (target: [`MAX_SWEEP_PAIRS`]
/// resolutions at 10 000 operations each).
pub const MAX_SWEEP_OPERATIONS: u64 = 1_000_000_000;
/// Blocked functions and pairs one rule lists by name; the counts are
/// whole.
pub const MAX_LISTED: usize = 32;

/// What one rule blocks.
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct RuleBlocks {
    pub label: String,
    /// The rule cites where it came from (`source`).
    pub sourced: bool,
    /// It forbids already with nothing selected: every function and pair
    /// is blocked, so none is listed.
    pub forbids_default: bool,
    /// Functions it forbids made active alone.
    pub alone: usize,
    /// Pairs it forbids, neither function forbidden alone.
    pub pairs: usize,
    /// The first [`MAX_LISTED`] of them, `"IO36.gpio_out"` or
    /// `"IO36.gpio_out + IO37.uart_tx"`.
    pub listed: Vec<String>,
    /// Evaluations in which the rule failed (error or budget).
    pub failures: usize,
}

/// The answer of [`sweep`].
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct RuleSweep {
    /// Functions that are not their terminal's default: each made active
    /// alone.
    pub functions: usize,
    /// Pairs of them on two different terminals, neither refused alone.
    pub pairs_total: usize,
    pub pairs_swept: usize,
    /// Every pair was swept.
    pub complete: bool,
    /// Where the sweep stopped short and why, when it did.
    pub stopped: Option<String>,
    /// Functions and pairs the declarations refuse (capacity, excludes),
    /// charged to no rule.
    pub declaration_conflicts: usize,
    pub operations: u64,
    pub rules: Vec<RuleBlocks>,
    /// One line per rule that blocks something, and the stop.
    pub words: Vec<String>,
}

struct Candidate {
    terminal: TerminalId,
    function: FunctionId,
    name: String,
}

/// One evaluation's verdict for each rule: `Some(forbids)`, or `None`
/// when the rule failed. `None` overall when the declarations refuse the
/// selection.
fn verdicts(
    evaluator: &mut Evaluator,
    compiled: &super::CompiledRules,
    rules: &[PinRule],
    resolution: Resolution,
    terminals: &[TerminalDeclaration<'_>],
    resources: &[Resource],
    operations: &mut u64,
) -> Result<Vec<Option<bool>>> {
    let view = view(terminals, resources, &resolution, &PinConfigs::new());
    let budget = RuleBudget {
        per_rule: MAX_RULE_OPERATIONS,
        total: MAX_RESOLUTION_OPERATIONS,
    };
    let evaluation = evaluate_with(evaluator, compiled, view, budget)?;
    *operations = operations.saturating_add(evaluation.operations);
    Ok(rules
        .iter()
        .map(|rule| {
            evaluation
                .outcomes
                .iter()
                .find(|o| o.rule == rule.id)
                .map(|o| matches!(o.verdict, RuleVerdict::Forbid { .. }))
        })
        .collect())
}

/// Sweep `rules` over the functions of `terminals`.
pub fn sweep(
    terminals: &[TerminalDeclaration<'_>],
    resources: &[Resource],
    constraints: &[FunctionConstraint],
    rules: &[PinRule],
) -> Result<RuleSweep> {
    let compiled = compile(rules)?;
    let mut evaluator = Evaluator::new();
    let mut operations = 0u64;
    let base = resolve(
        terminals,
        resources,
        constraints,
        None,
        &FunctionSelections::new(),
    )?;
    let base_conflicts = base.conflicts.len();
    let mut candidates = Vec::new();
    for declaration in terminals {
        let Some(declared) = declaration.functions else {
            continue;
        };
        if declared.functions.len() < 2 {
            continue;
        }
        let default = base.active(declaration.terminal).map(|a| a.function);
        for f in &declared.functions {
            if Some(f.id) != default {
                candidates.push(Candidate {
                    terminal: declaration.terminal,
                    function: f.id,
                    name: format!("{}.{}", declaration.name, f.label),
                });
            }
        }
    }
    let default_verdicts = verdicts(
        &mut evaluator,
        &compiled,
        rules,
        base,
        terminals,
        resources,
        &mut operations,
    )?;
    let mut blocks: Vec<RuleBlocks> = rules
        .iter()
        .zip(&default_verdicts)
        .map(|(rule, verdict)| RuleBlocks {
            label: rule.label.clone(),
            sourced: rule.source.is_some(),
            forbids_default: *verdict == Some(true),
            alone: 0,
            pairs: 0,
            listed: Vec::new(),
            failures: usize::from(verdict.is_none()),
        })
        .collect();
    let mut declaration_conflicts = 0usize;
    // Evaluate one selection; true when nothing refused it.
    let mut run = |selection: FunctionSelections,
                   name: &str,
                   evaluator: &mut Evaluator,
                   operations: &mut u64,
                   blocks: &mut Vec<RuleBlocks>,
                   alone: bool|
     -> Result<bool> {
        let resolution = resolve(terminals, resources, constraints, None, &selection)?;
        if resolution.conflicts.len() > base_conflicts {
            declaration_conflicts += 1;
            return Ok(false);
        }
        let found = verdicts(
            evaluator, &compiled, rules, resolution, terminals, resources, operations,
        )?;
        let mut free = true;
        for (rule, verdict) in blocks.iter_mut().zip(found) {
            match verdict {
                None => rule.failures += 1,
                Some(true) if !rule.forbids_default => {
                    free = false;
                    if alone {
                        rule.alone += 1;
                    } else {
                        rule.pairs += 1;
                    }
                    if rule.listed.len() < MAX_LISTED {
                        rule.listed.push(name.to_owned());
                    }
                }
                Some(_) => {}
            }
        }
        Ok(free)
    };
    let mut open = Vec::new();
    for c in &candidates {
        let selection = FunctionSelections::from([(c.terminal, c.function)]);
        if run(
            selection,
            &c.name,
            &mut evaluator,
            &mut operations,
            &mut blocks,
            true,
        )? {
            open.push(c);
        }
    }
    let pairs_total = (0..open.len())
        .map(|i| {
            open[i + 1..]
                .iter()
                .filter(|b| b.terminal != open[i].terminal)
                .count()
        })
        .sum();
    let mut pairs_swept = 0usize;
    let mut stopped = None;
    'pairs: for (i, a) in open.iter().enumerate() {
        for b in open[i + 1..].iter().filter(|b| b.terminal != a.terminal) {
            let name = format!("{} + {}", a.name, b.name);
            let bound = if pairs_swept >= MAX_SWEEP_PAIRS {
                Some(format!("the bound of {MAX_SWEEP_PAIRS} pairs"))
            } else if operations >= MAX_SWEEP_OPERATIONS {
                Some(format!(
                    "the bound of {MAX_SWEEP_OPERATIONS} rule operations"
                ))
            } else {
                None
            };
            if let Some(bound) = bound {
                stopped = Some(format!(
                    "Stopped after {pairs_swept} of {pairs_total} pairs, before {name}: {bound}."
                ));
                break 'pairs;
            }
            let selection =
                FunctionSelections::from([(a.terminal, a.function), (b.terminal, b.function)]);
            run(
                selection,
                &name,
                &mut evaluator,
                &mut operations,
                &mut blocks,
                false,
            )?;
            pairs_swept += 1;
        }
    }
    let mut words = Vec::new();
    for rule in &blocks {
        let source = if rule.sourced {
            "cites a source"
        } else {
            "cites no source"
        };
        if rule.forbids_default {
            words.push(format!(
                "Rule ‘{}’ forbids with nothing selected ({source}).",
                rule.label
            ));
        } else if rule.alone + rule.pairs > 0 {
            let example = rule
                .listed
                .first()
                .map(|l| format!(", e.g. {l}"))
                .unwrap_or_default();
            words.push(format!(
                "Rule ‘{}’ forbids {} functions alone and {} pairs{example} ({source}).",
                rule.label, rule.alone, rule.pairs
            ));
        }
        if rule.failures > 0 {
            words.push(format!(
                "Rule ‘{}’ failed in {} evaluations.",
                rule.label, rule.failures
            ));
        }
    }
    if let Some(stop) = &stopped {
        words.push(stop.clone());
    }
    Ok(RuleSweep {
        functions: candidates.len(),
        pairs_total,
        pairs_swept,
        complete: stopped.is_none(),
        stopped,
        declaration_conflicts,
        operations,
        rules: blocks,
        words,
    })
}
