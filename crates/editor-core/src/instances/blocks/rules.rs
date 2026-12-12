//! Sandboxed Rhai evaluator for [`BlockBlueprint`] verification rules and
//! advisory component-value compute scripts, plus ERC integration.
//!
//! Uses the exact hardened `rhai::Engine` sandbox conventions from
//! `crate::functions::rules::sandbox`: zero I/O, zero modules, zero
//! `eval`/`import`/`print`/`debug`, bounded operations and recursion depth,
//! deterministic and WASM-safe.
//!
//! **Rule vs Compute separation:**
//! - `rules` (`ok` / `warn` / `require` / `forbid`) run automatically in ERC.
//! - `computes` (`snap_e12` / `snap_e24` / `snap_e96`) are strictly **advisory**
//!   and NEVER mutate BOM values silently; values change only when the user
//!   explicitly invokes [`apply_suggested_values`].
use super::matcher::{
    extract_fields_si, extract_mpn, extract_package, extract_primary_si, format_si_value,
    infer_slot_role, normalize_key,
};
use super::{effective_blueprint, find};
use crate::diagnostics::{Error, Finding, FindingCode, ObjectRef, Result};
use crate::fields::{FieldValue, PropertyEdit, PropertyInput, ValueType};
use crate::ids::Id;
use crate::instances;
use crate::model::Project;
use crate::model::block::{Block, BlockBlueprint, SlotRole};
use crate::quantity::Decimal;
use rhai::packages::{Package, StandardPackage};
use rhai::{Array, Dynamic, Engine, EvalAltResult, ImmutableString, Shared};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// Maximum Rhai source bytes per blueprint rule or compute script.
pub const MAX_BLUEPRINT_SCRIPT_BYTES: usize = 4 * 1024;
/// Maximum Rhai operations per individual rule or compute script.
pub const MAX_RULE_OPERATIONS: u64 = 10_000;
/// Maximum Rhai operations across all rules and computes of one block evaluation.
pub const MAX_BLOCK_OPERATIONS: u64 = 200_000;
/// Maximum Rhai call depth inside a script.
const MAX_CALL_DEPTH: usize = 16;
/// Maximum expression nesting depth (top level / inside functions).
const MAX_EXPR_DEPTH: usize = 64;
const MAX_FN_EXPR_DEPTH: usize = 32;
/// Maximum variables, functions, and container sizes inside a script.
const MAX_VARIABLES: usize = 256;
const MAX_FUNCTIONS: usize = 16;
const MAX_STRING_SIZE: usize = 1024;
const MAX_ARRAY_SIZE: usize = 1024;
const MAX_MAP_SIZE: usize = 256;
/// Maximum verdict message bytes.
const MAX_MESSAGE_BYTES: usize = 512;

type ScriptResult<T> = std::result::Result<T, Box<EvalAltResult>>;

/// Outcome severity of one evaluated [`BlueprintRule`].
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BlueprintVerdictKind {
    Ok,
    Warn,
    Require,
    Forbid,
    /// The script failed to compile, hit a sandbox budget limit, or raised a runtime error.
    Error,
}

/// Evaluation result of one [`BlueprintRule`].
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BlueprintRuleResult {
    pub id: String,
    pub summary: String,
    pub kind: BlueprintVerdictKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Semantic slots named by the verdict.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slots: Vec<String>,
    /// Physical component instances resolved from `slots` via `block.slot_bindings`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instances: Vec<Id>,
    /// Datasheet equation / page citation copied from the rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Advisory component-value suggestion produced by one [`BlueprintCompute`] script.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ComputedSuggestion {
    pub slot: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub designator: Option<String>,
    pub label: String,
    pub unit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_si: Option<f64>,
    pub suggested_si: f64,
    /// Human-readable engineering value (e.g. `"52.3 kΩ"`).
    pub suggested_text: String,
    /// True when `suggested_si` differs from `current_si` by more than 0.5% (or `current_si` is unset).
    pub differs: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Complete read-only evaluation of a block's [`BlockBlueprint`] rules and advisory computes.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BlueprintEvaluation {
    pub block: Id,
    pub block_name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unbound_required_slots: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<BlueprintRuleResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggestions: Vec<ComputedSuggestion>,
    pub operations: u64,
}

// ---------------------------------------------------------------------------
// IEC 60063 E-Series Standard Value Snapping
// ---------------------------------------------------------------------------

const E12_MANTISSAS: &[i32] = &[100, 120, 150, 180, 220, 270, 330, 390, 470, 560, 680, 820];

const E24_MANTISSAS: &[i32] = &[
    100, 110, 120, 130, 150, 160, 180, 200, 220, 240, 270, 300, 330, 360, 390, 430, 470, 510, 560,
    620, 680, 750, 820, 910,
];

const E96_MANTISSAS: &[i32] = &[
    100, 102, 105, 107, 110, 113, 115, 118, 121, 124, 127, 130, 133, 137, 140, 143, 147, 150, 154,
    158, 162, 165, 169, 174, 178, 182, 187, 191, 196, 200, 205, 210, 215, 221, 226, 232, 237, 243,
    249, 255, 261, 267, 274, 280, 287, 294, 301, 309, 316, 324, 332, 340, 348, 357, 365, 374, 383,
    392, 402, 412, 422, 432, 442, 453, 464, 475, 487, 499, 511, 523, 536, 549, 562, 576, 590, 604,
    619, 634, 649, 665, 681, 698, 715, 732, 750, 768, 787, 806, 825, 845, 866, 887, 909, 931, 953,
    976,
];

/// Snap a positive SI value `x` to the nearest standard IEC 60063 E-series value
/// using geometric (logarithmic) distance across decades.
fn snap_e_series(x: f64, mantissas: &[i32]) -> f64 {
    if !x.is_finite() || x <= 0.0 {
        return x;
    }
    let decade = x.log10().floor() as i32;
    let mut best_val = x;
    let mut best_dist = f64::INFINITY;

    // Check adjacent decades too so values near 9.8–10.0 snap cleanly to 1.0 of the next decade.
    for exp in (decade - 1)..=(decade + 1) {
        let scale = 10.0_f64.powi(exp - 2);
        for &m in mantissas {
            // Reconstruct via decimal parsing for clean IEEE-754 representation (e.g. 52300.0).
            let cand = format!("{m}e{}", exp - 2)
                .parse::<f64>()
                .unwrap_or(f64::from(m) * scale);
            if cand <= 0.0 || !cand.is_finite() {
                continue;
            }
            let dist = (x / cand).ln().abs();
            if dist < best_dist {
                best_dist = dist;
                best_val = cand;
            }
        }
    }
    best_val
}

pub fn snap_e12(x: f64) -> f64 {
    snap_e_series(x, E12_MANTISSAS)
}

pub fn snap_e24(x: f64) -> f64 {
    snap_e_series(x, E24_MANTISSAS)
}

pub fn snap_e96(x: f64) -> f64 {
    snap_e_series(x, E96_MANTISSAS)
}

// ---------------------------------------------------------------------------
// Read-Only View & Hardened Rhai Sandbox
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct BoundSlotInfo {
    instance: Id,
    designator: String,
    primary_si: Option<f64>,
    fields: BTreeMap<String, f64>,
    package: String,
    mpn: String,
}

#[derive(Clone, Debug, Default)]
struct EvalView {
    params: BTreeMap<String, f64>,
    slots: BTreeMap<String, BoundSlotInfo>,
}

impl EvalView {
    fn build(project: &Project, block: &Block, bp: &BlockBlueprint) -> Self {
        let mut params = BTreeMap::new();
        for p in &bp.params {
            params.insert(p.name.clone(), p.default_si);
        }
        for (k, &v) in &block.param_values {
            if v.is_finite() {
                params.insert(k.clone(), v);
            }
        }
        let mut slots = BTreeMap::new();
        for (slot_name, &inst_id) in &block.slot_bindings {
            if block.members.binary_search(&inst_id).is_err() {
                continue;
            }
            let Some(inst) = project.instance(inst_id) else {
                continue;
            };
            slots.insert(
                slot_name.clone(),
                BoundSlotInfo {
                    instance: inst_id,
                    designator: inst.designator.clone(),
                    primary_si: extract_primary_si(project, inst),
                    fields: extract_fields_si(project, inst),
                    package: extract_package(project, inst),
                    mpn: extract_mpn(project, inst),
                },
            );
        }
        Self { params, slots }
    }

    fn param(&self, name: &str) -> std::result::Result<f64, String> {
        let key = name.trim();
        if let Some(&v) = self.params.get(key) {
            return Ok(v);
        }
        let lower = key.to_ascii_lowercase();
        if let Some((_, &v)) = self
            .params
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == lower)
        {
            return Ok(v);
        }
        Err(format!("unknown blueprint parameter '{key}'"))
    }

    fn slot(&self, name: &str) -> Option<&BoundSlotInfo> {
        self.slots.get(name.trim())
    }
}

#[derive(Clone, Debug)]
enum ScriptVerdict {
    Ok,
    Warn(String, Vec<String>),
    Require(String, Vec<String>),
    Forbid(String, Vec<String>),
}

fn standard_package() -> Shared<rhai::Module> {
    static PACKAGE: OnceLock<Shared<rhai::Module>> = OnceLock::new();
    PACKAGE
        .get_or_init(|| StandardPackage::new().as_shared_module())
        .clone()
}

fn bounded(mut text: String) -> String {
    if text.len() > MAX_MESSAGE_BYTES {
        let mut end = MAX_MESSAGE_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

fn check_message(text: &str) -> ScriptResult<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("verdict message must not be empty".into());
    }
    if trimmed.len() > MAX_MESSAGE_BYTES {
        return Err("verdict message exceeds 512 bytes".into());
    }
    Ok(trimmed.to_owned())
}

fn extract_slot_list(arr: &Array) -> ScriptResult<Vec<String>> {
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let name = item
            .clone()
            .into_immutable_string()
            .map_err(|_| -> Box<EvalAltResult> { "verdict slots must be strings".into() })?;
        let trimmed = name.trim().to_owned();
        if !trimmed.is_empty() && !out.contains(&trimmed) {
            out.push(trimmed);
        }
    }
    Ok(out)
}

fn build_sandbox_engine(view: Arc<EvalView>) -> (Engine, Arc<AtomicU64>) {
    let mut engine = Engine::new_raw();
    engine.register_global_module(standard_package());
    engine
        .set_max_operations(MAX_RULE_OPERATIONS)
        .set_max_call_levels(MAX_CALL_DEPTH)
        .set_max_expr_depths(MAX_EXPR_DEPTH, MAX_FN_EXPR_DEPTH)
        .set_max_variables(MAX_VARIABLES)
        .set_max_functions(MAX_FUNCTIONS)
        .set_max_string_size(MAX_STRING_SIZE)
        .set_max_array_size(MAX_ARRAY_SIZE)
        .set_max_map_size(MAX_MAP_SIZE)
        .set_max_modules(0)
        .set_strict_variables(true)
        .set_allow_anonymous_fn(false)
        .disable_symbol("eval")
        .disable_symbol("import")
        .disable_symbol("print")
        .disable_symbol("debug");

    let spent = Arc::new(AtomicU64::new(0));
    let counter = spent.clone();
    engine.on_progress(move |ops| {
        counter.store(ops, Ordering::Relaxed);
        None
    });

    // Verdict constructors.
    engine.register_type_with_name::<ScriptVerdict>("BlueprintVerdict");
    engine.register_fn("ok", || ScriptVerdict::Ok);
    type MakeVerdict = fn(String, Vec<String>) -> ScriptVerdict;
    for (name, make) in [
        ("warn", ScriptVerdict::Warn as MakeVerdict),
        ("require", ScriptVerdict::Require as MakeVerdict),
        ("forbid", ScriptVerdict::Forbid as MakeVerdict),
    ] {
        engine.register_fn(name, move |msg: ImmutableString| -> ScriptResult<_> {
            Ok(make(check_message(&msg)?, Vec::new()))
        });
        engine.register_fn(
            name,
            move |msg: ImmutableString, slots: Array| -> ScriptResult<_> {
                Ok(make(check_message(&msg)?, extract_slot_list(&slots)?))
            },
        );
    }

    // Read-only blueprint inspection helpers.
    let v = view.clone();
    engine.register_fn("param", move |name: ImmutableString| -> ScriptResult<f64> {
        v.param(&name)
            .map_err(|e| -> Box<EvalAltResult> { e.into() })
    });

    let v = view.clone();
    engine.register_fn("bound", move |slot: ImmutableString| -> bool {
        v.slot(&slot).is_some()
    });

    let v = view.clone();
    engine.register_fn("has_value", move |slot: ImmutableString| -> bool {
        v.slot(&slot).and_then(|s| s.primary_si).is_some()
    });

    let v = view.clone();
    engine.register_fn("value", move |slot: ImmutableString| -> ScriptResult<f64> {
        let info = v.slot(&slot).ok_or_else(|| -> Box<EvalAltResult> {
            format!("slot '{}' is not bound", slot.trim()).into()
        })?;
        info.primary_si.ok_or_else(|| -> Box<EvalAltResult> {
            format!(
                "slot '{}' ({}) has no numeric SI value",
                slot.trim(),
                info.designator
            )
            .into()
        })
    });

    let v = view.clone();
    engine.register_fn(
        "has_field",
        move |slot: ImmutableString, field_name: ImmutableString| -> bool {
            let key = normalize_key(&field_name);
            v.slot(&slot).is_some_and(|s| s.fields.contains_key(&key))
        },
    );

    let v = view.clone();
    engine.register_fn(
        "field",
        move |slot: ImmutableString, field_name: ImmutableString| -> ScriptResult<f64> {
            let info = v.slot(&slot).ok_or_else(|| -> Box<EvalAltResult> {
                format!("slot '{}' is not bound", slot.trim()).into()
            })?;
            let key = normalize_key(&field_name);
            Ok(info.fields.get(&key).copied().unwrap_or(f64::NAN))
        },
    );

    let v = view.clone();
    engine.register_fn("package", move |slot: ImmutableString| -> String {
        v.slot(&slot).map(|s| s.package.clone()).unwrap_or_default()
    });

    let v = view;
    engine.register_fn("mpn", move |slot: ImmutableString| -> String {
        v.slot(&slot).map(|s| s.mpn.clone()).unwrap_or_default()
    });

    // Math & E-series helpers.
    engine.register_fn("abs", |x: f64| x.abs());
    engine.register_fn("abs", |x: i64| x.saturating_abs());
    engine.register_fn("min", |a: f64, b: f64| a.min(b));
    engine.register_fn("min", |a: i64, b: i64| a.min(b));
    engine.register_fn("min", |a: f64, b: i64| a.min(b as f64));
    engine.register_fn("min", |a: i64, b: f64| (a as f64).min(b));
    engine.register_fn("max", |a: f64, b: f64| a.max(b));
    engine.register_fn("max", |a: i64, b: i64| a.max(b));
    engine.register_fn("max", |a: f64, b: i64| a.max(b as f64));
    engine.register_fn("max", |a: i64, b: f64| (a as f64).max(b));
    engine.register_fn("sqrt", |x: f64| x.sqrt());
    engine.register_fn("ln", |x: f64| x.ln());
    engine.register_fn("log10", |x: f64| x.log10());
    engine.register_fn("pow", |a: f64, b: f64| a.powf(b));
    engine.register_fn("pow", |a: f64, b: i64| a.powf(b as f64));
    engine.register_fn("round", |x: f64| x.round());
    engine.register_fn("floor", |x: f64| x.floor());
    engine.register_fn("ceil", |x: f64| x.ceil());
    engine.register_fn("is_nan", |x: f64| x.is_nan());
    engine.register_fn("snap_e12", snap_e12);
    engine.register_fn("snap_e24", snap_e24);
    engine.register_fn("snap_e96", snap_e96);

    (engine, spent)
}

fn format_eval_error(err: &EvalAltResult) -> String {
    match err.unwrap_inner() {
        EvalAltResult::ErrorTooManyOperations(..) | EvalAltResult::ErrorTerminated(..) => {
            "Rule exceeded operation limit.".into()
        }
        EvalAltResult::ErrorStackOverflow(..) => "Rule exceeded call depth limit.".into(),
        EvalAltResult::ErrorDataTooLarge(what, ..) => {
            format!("Rule exceeded data size limit ({what}).")
        }
        EvalAltResult::ErrorTooManyVariables(..) => "Rule exceeded variable limit.".into(),
        EvalAltResult::ErrorRuntime(val, ..) if val.is_string() => val.to_string(),
        _ => err.to_string(),
    }
}

fn eval_dynamic_to_f64(val: Dynamic) -> Option<f64> {
    if let Ok(f) = val.as_float() {
        f.is_finite().then_some(f)
    } else if let Ok(i) = val.as_int() {
        Some(i as f64)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Public Evaluation, Advisory Compute & ERC APIs
// ---------------------------------------------------------------------------

/// Evaluate all Rhai `rules` and advisory `computes` on `block`'s effective
/// [`BlockBlueprint`]. Pure and read-only — never mutates `project`.
pub fn evaluate_blueprint(project: &Project, block: &Block) -> BlueprintEvaluation {
    let mut out = BlueprintEvaluation {
        block: block.id,
        block_name: block.name.clone(),
        ..Default::default()
    };
    let Some(bp) = effective_blueprint(project, block) else {
        return out;
    };

    for slot in &bp.slots {
        if !slot.optional {
            let bound_ok = block.slot_bindings.get(&slot.name).is_some_and(|id| {
                block.members.binary_search(id).is_ok() && project.instance(*id).is_some()
            });
            if !bound_ok {
                out.unbound_required_slots.push(slot.name.clone());
            }
        }
    }

    out.rules.extend(slot_role_checks(project, block, bp));

    if bp.rules.is_empty() && bp.computes.is_empty() {
        return out;
    }

    let view = Arc::new(EvalView::build(project, block, bp));
    let (mut engine, spent) = build_sandbox_engine(view.clone());

    // 1. Evaluate all verification rules.
    for rule in &bp.rules {
        let remaining = MAX_BLOCK_OPERATIONS.saturating_sub(out.operations);
        let limit = MAX_RULE_OPERATIONS.min(remaining);
        if limit == 0 {
            out.rules.push(BlueprintRuleResult {
                id: rule.id.clone(),
                summary: rule.summary.clone(),
                kind: BlueprintVerdictKind::Error,
                message: Some("Blueprint rule evaluation ran out of operations.".into()),
                slots: Vec::new(),
                instances: Vec::new(),
                source: rule.source.clone(),
            });
            continue;
        }
        if rule.script.len() > MAX_BLUEPRINT_SCRIPT_BYTES {
            out.rules.push(BlueprintRuleResult {
                id: rule.id.clone(),
                summary: rule.summary.clone(),
                kind: BlueprintVerdictKind::Error,
                message: Some("Rule script exceeds maximum byte limit.".into()),
                slots: Vec::new(),
                instances: Vec::new(),
                source: rule.source.clone(),
            });
            continue;
        }
        engine.set_max_operations(limit);
        spent.store(0, Ordering::Relaxed);
        let compiled = match engine.compile(&rule.script) {
            Ok(ast) => ast,
            Err(err) => {
                out.rules.push(BlueprintRuleResult {
                    id: rule.id.clone(),
                    summary: rule.summary.clone(),
                    kind: BlueprintVerdictKind::Error,
                    message: Some(bounded(format!("Script compile error: {err}"))),
                    slots: Vec::new(),
                    instances: Vec::new(),
                    source: rule.source.clone(),
                });
                continue;
            }
        };
        let eval_res = engine.eval_ast::<Dynamic>(&compiled);
        let used = spent.load(Ordering::Relaxed).min(limit);
        out.operations = out.operations.saturating_add(used);

        match eval_res {
            Ok(val) => match val.try_cast::<ScriptVerdict>() {
                Some(ScriptVerdict::Ok) => out.rules.push(BlueprintRuleResult {
                    id: rule.id.clone(),
                    summary: rule.summary.clone(),
                    kind: BlueprintVerdictKind::Ok,
                    message: None,
                    slots: Vec::new(),
                    instances: Vec::new(),
                    source: rule.source.clone(),
                }),
                Some(ScriptVerdict::Warn(msg, slots)) => {
                    let instances = resolve_slot_instances(&view, &slots);
                    out.rules.push(BlueprintRuleResult {
                        id: rule.id.clone(),
                        summary: rule.summary.clone(),
                        kind: BlueprintVerdictKind::Warn,
                        message: Some(msg),
                        slots,
                        instances,
                        source: rule.source.clone(),
                    });
                }
                Some(ScriptVerdict::Require(msg, slots)) => {
                    let instances = resolve_slot_instances(&view, &slots);
                    out.rules.push(BlueprintRuleResult {
                        id: rule.id.clone(),
                        summary: rule.summary.clone(),
                        kind: BlueprintVerdictKind::Require,
                        message: Some(msg),
                        slots,
                        instances,
                        source: rule.source.clone(),
                    });
                }
                Some(ScriptVerdict::Forbid(msg, slots)) => {
                    let instances = resolve_slot_instances(&view, &slots);
                    out.rules.push(BlueprintRuleResult {
                        id: rule.id.clone(),
                        summary: rule.summary.clone(),
                        kind: BlueprintVerdictKind::Forbid,
                        message: Some(msg),
                        slots,
                        instances,
                        source: rule.source.clone(),
                    });
                }
                None => out.rules.push(BlueprintRuleResult {
                    id: rule.id.clone(),
                    summary: rule.summary.clone(),
                    kind: BlueprintVerdictKind::Error,
                    message: Some(
                        "Rule must end with ok(), warn(...), require(...) or forbid(...).".into(),
                    ),
                    slots: Vec::new(),
                    instances: Vec::new(),
                    source: rule.source.clone(),
                }),
            },
            Err(err) => out.rules.push(BlueprintRuleResult {
                id: rule.id.clone(),
                summary: rule.summary.clone(),
                kind: BlueprintVerdictKind::Error,
                message: Some(bounded(format_eval_error(&err))),
                slots: Vec::new(),
                instances: Vec::new(),
                source: rule.source.clone(),
            }),
        }
    }

    // 2. Evaluate all advisory value-compute scripts (read-only!).
    for compute in &bp.computes {
        let remaining = MAX_BLOCK_OPERATIONS.saturating_sub(out.operations);
        let limit = MAX_RULE_OPERATIONS.min(remaining);
        if limit == 0 || compute.script.len() > MAX_BLUEPRINT_SCRIPT_BYTES {
            continue;
        }
        engine.set_max_operations(limit);
        spent.store(0, Ordering::Relaxed);
        let Ok(ast) = engine.compile(&compute.script) else {
            continue;
        };
        let eval_res = engine.eval_ast::<Dynamic>(&ast);
        let used = spent.load(Ordering::Relaxed).min(limit);
        out.operations = out.operations.saturating_add(used);

        let Ok(val) = eval_res else {
            continue;
        };
        let Some(suggested_si) = eval_dynamic_to_f64(val) else {
            continue;
        };
        let slot_info = view.slot(&compute.slot);
        let current_si = slot_info.and_then(|s| s.primary_si);
        let differs = match current_si {
            Some(cur) if cur.abs() > 1e-30 && suggested_si.abs() > 1e-30 => {
                ((cur - suggested_si).abs() / suggested_si.abs()) > 0.005
            }
            Some(cur) => (cur - suggested_si).abs() > 1e-12,
            None => true,
        };
        out.suggestions.push(ComputedSuggestion {
            slot: compute.slot.clone(),
            instance: slot_info.map(|s| s.instance),
            designator: slot_info.map(|s| s.designator.clone()),
            label: compute.label.clone(),
            unit: compute.unit.clone(),
            current_si,
            suggested_si,
            suggested_text: format_si_value(suggested_si, &compute.unit),
            differs,
            source: compute.source.clone(),
        });
    }

    out
}

/// Id prefix of the built-in check that a slot's part is of the slot's kind
/// (`slot_role.<slot>`), listed with the blueprint's own rules.
pub const SLOT_ROLE_CHECK: &str = "slot_role";

fn role_noun(role: SlotRole) -> &'static str {
    match role {
        SlotRole::Ic => "an IC",
        SlotRole::Resistor => "a resistor",
        SlotRole::Capacitor => "a capacitor",
        SlotRole::Inductor => "an inductor",
        SlotRole::Diode => "a diode",
        SlotRole::Transistor => "a transistor",
        SlotRole::Crystal => "a crystal",
        SlotRole::Connector => "a connector",
        SlotRole::Any => "any part",
    }
}

/// One warning per bound slot whose part is plainly of another kind than
/// the slot asks for (a resistor in a capacitor slot). A part whose kind
/// cannot be told (no designator prefix or value field that names it), and
/// a slot that takes any part, pass.
fn slot_role_checks(
    project: &Project,
    block: &Block,
    bp: &BlockBlueprint,
) -> Vec<BlueprintRuleResult> {
    let mut out = Vec::new();
    for slot in &bp.slots {
        if slot.role == SlotRole::Any {
            continue;
        }
        let Some(&id) = block.slot_bindings.get(&slot.name) else {
            continue;
        };
        if block.members.binary_search(&id).is_err() {
            continue;
        }
        let Some(inst) = project.instance(id) else {
            continue;
        };
        let role = infer_slot_role(project, inst);
        if role == SlotRole::Any || role == slot.role {
            continue;
        }
        out.push(BlueprintRuleResult {
            id: format!("{SLOT_ROLE_CHECK}.{}", slot.name),
            summary: format!("Slot '{}' takes {}", slot.name, role_noun(slot.role)),
            kind: BlueprintVerdictKind::Warn,
            message: Some(bounded(format!(
                "{} is {}; slot '{}' takes {}.",
                inst.designator,
                role_noun(role),
                slot.name,
                role_noun(slot.role)
            ))),
            slots: vec![slot.name.clone()],
            instances: vec![id],
            source: None,
        });
    }
    out
}

/// Evaluate only the advisory compute suggestions for `block` without mutating `project`.
pub fn evaluate_computes(project: &Project, block: &Block) -> Vec<ComputedSuggestion> {
    evaluate_blueprint(project, block).suggestions
}

fn resolve_slot_instances(view: &EvalView, slots: &[String]) -> Vec<Id> {
    let mut out = Vec::new();
    for name in slots {
        if let Some(info) = view.slot(name)
            && !out.contains(&info.instance)
        {
            out.push(info.instance);
        }
    }
    out
}

/// Explicitly apply advisory computed suggestions to the bound component
/// instances of `block_id`. Never called automatically — only via explicit user
/// command (`block.apply_suggested_values`).
///
/// When `slots` is empty, applies every differing suggestion whose slot is
/// bound; otherwise applies only suggestions matching `slots`.
/// Returns the IDs of component instances updated.
pub fn apply_suggested_values(
    project: &mut Project,
    block_id: Id,
    slots: &[String],
) -> Result<Vec<Id>> {
    let block = find(project, block_id)?.clone();
    if effective_blueprint(project, &block).is_none() {
        return Err(Error::Conflict(format!(
            "Block {} has no blueprint or linked template blueprint",
            block.name
        )));
    }
    let filter: BTreeSet<&str> = slots.iter().map(String::as_str).collect();
    let eval = evaluate_blueprint(project, &block);
    let mut updated = Vec::new();

    for suggestion in &eval.suggestions {
        if !filter.is_empty() && !filter.contains(suggestion.slot.as_str()) {
            continue;
        }
        if filter.is_empty() && !suggestion.differs {
            continue;
        }
        let Some(inst_id) = suggestion.instance else {
            continue;
        };
        if apply_si_value_to_instance(project, inst_id, suggestion)? && !updated.contains(&inst_id)
        {
            updated.push(inst_id);
        }
    }
    Ok(updated)
}

fn apply_si_value_to_instance(
    project: &mut Project,
    inst_id: Id,
    suggestion: &ComputedSuggestion,
) -> Result<bool> {
    let inst = project
        .instance(inst_id)
        .ok_or_else(|| Error::NotFound(format!("unknown instance {inst_id}")))?
        .clone();
    let effective = instances::effective_fields(&project.library, &inst)?;
    if effective.is_empty() {
        return Ok(false);
    }

    // Find the primary value field (same priority order as `extract_primary_si`).
    let mut target_field = None;
    if let Ok(stds) = crate::library::standards::get() {
        target_field = effective
            .iter()
            .find(|ef| stds.fields.is_value_field(&project.library, ef.field))
            .map(|ef| ef.field);
    }
    if target_field.is_none() {
        const PRIMARY_KEYS: &[&str] = &[
            "resistance",
            "capacitance",
            "inductance",
            "frequency",
            "value",
            "part_value",
        ];
        for wanted in PRIMARY_KEYS {
            if let Some(ef) = effective
                .iter()
                .find(|ef| normalize_key(&ef.label) == *wanted)
            {
                target_field = Some(ef.field);
                break;
            }
        }
    }
    if target_field.is_none() {
        target_field = effective.iter().find_map(|ef| {
            let def = project.library.field(ef.field)?;
            matches!(def.definition.value_type, ValueType::Quantity { .. }).then_some(ef.field)
        });
    }

    let Some(field_ref) = target_field else {
        return Ok(false);
    };
    let value_type = project
        .library
        .field(field_ref)
        .map(|f| f.definition.value_type.clone())
        .ok_or_else(|| Error::Invalid(format!("field {field_ref} missing from library")))?;

    let updated = match value_type {
        ValueType::Quantity { .. } => {
            // Try clean engineering text first (sets canonical display_unit too),
            // falling back to direct SI Decimal assignment.
            let text_edit = PropertyEdit {
                field: field_ref.id,
                input: PropertyInput::Text(suggestion.suggested_text.clone()),
            };
            if instances::set_properties(project, inst_id, &[text_edit]).is_ok() {
                true
            } else {
                let dec = Decimal::from_f64(suggestion.suggested_si)?;
                let val_edit = PropertyEdit {
                    field: field_ref.id,
                    input: PropertyInput::Value(FieldValue::Quantity {
                        si: dec,
                        display_unit: None,
                    }),
                };
                instances::set_properties(project, inst_id, &[val_edit])?;
                true
            }
        }
        ValueType::Text { .. } => {
            let edit = PropertyEdit {
                field: field_ref.id,
                input: PropertyInput::Text(suggestion.suggested_text.clone()),
            };
            instances::set_properties(project, inst_id, &[edit])?;
            true
        }
        _ => false,
    };

    if updated {
        // Clear any stale bound Part MPN or instance-level MPN/manufacturer
        // overrides that were tied to the previous component value so the BOM
        // never carries a conflicting part number (e.g. a 470 Ω MPN on a 240 Ω
        // resistor).
        clear_stale_part_binding(project, inst_id)?;
    }

    Ok(updated)
}

fn clear_stale_part_binding(project: &mut Project, inst_id: Id) -> Result<()> {
    let has_bound_part = project.instance(inst_id).is_some_and(|i| i.part.is_some());
    if has_bound_part {
        instances::part::assign_part(project, &[inst_id], None)?;
    }
    let Some(inst) = project.instance(inst_id).cloned() else {
        return Ok(());
    };
    let effective = instances::effective_fields(&project.library, &inst)?;
    const STALE_KEYS: &[&str] = &[
        "mpn",
        "part_number",
        "manufacturer_part_number",
        "manufacturer",
        "mfr",
    ];
    let clears: Vec<PropertyEdit> = effective
        .iter()
        .filter(|ef| {
            STALE_KEYS.contains(&normalize_key(&ef.label).as_str())
                && inst.properties.contains_key(&ef.field.id)
        })
        .map(|ef| PropertyEdit {
            field: ef.field.id,
            input: PropertyInput::Unset,
        })
        .collect();
    if !clears.is_empty() {
        instances::set_properties(project, inst_id, &clears)?;
    }
    Ok(())
}

/// Emit ERC findings for every block with an effective [`BlockBlueprint`]:
/// unbound required slots (`block.slot_unbound`) and non-ok Rhai rule verdicts
/// (`block.rule_forbid`, `block.rule_unmet`, `block.rule_note`).
pub fn erc_findings(project: &Project, out: &mut Vec<Finding>) {
    for block in &*project.blocks {
        if effective_blueprint(project, block).is_none() {
            continue;
        }
        let eval = evaluate_blueprint(project, block);
        let fallback_objects: Vec<ObjectRef> = block
            .anchor()
            .or_else(|| block.members.first().copied())
            .into_iter()
            .map(|id| ObjectRef::Instance { id })
            .collect();

        for slot_name in &eval.unbound_required_slots {
            out.push(Finding::new(
                FindingCode::BlockSlotUnbound,
                format!(
                    "{}: required blueprint slot '{}' is not bound to a component.",
                    block.name, slot_name
                ),
                fallback_objects.clone(),
            ));
        }

        for rule in &eval.rules {
            let code = match rule.kind {
                BlueprintVerdictKind::Ok => continue,
                BlueprintVerdictKind::Warn => FindingCode::BlockRuleNote,
                BlueprintVerdictKind::Require | BlueprintVerdictKind::Error => {
                    FindingCode::BlockRuleUnmet
                }
                BlueprintVerdictKind::Forbid => FindingCode::BlockRuleForbid,
            };
            let source_suffix = rule
                .source
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map_or_else(String::new, |s| format!(" (source: {s})"));
            let body = rule.message.as_deref().unwrap_or(rule.summary.as_str());
            let objects = if rule.instances.is_empty() {
                fallback_objects.clone()
            } else {
                rule.instances
                    .iter()
                    .map(|&id| ObjectRef::Instance { id })
                    .collect()
            };
            out.push(Finding::new(
                code,
                format!("{} ({}): {body}{source_suffix}", block.name, rule.id),
                objects,
            ));
        }
    }
}
