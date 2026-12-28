//! Ground-up generator-free package and SolidCraft 3D body authoring.
//!
//! When no shipped preset or parametric generator family fits a readable
//! mechanical drawing (or when the drawing requires custom polygonal copper
//! or geometry that no generator expresses, e.g. stepped thermal flanges),
//! this stage builds the package atomically from scratch:
//! 1. Reads the drawing and land-pattern pages.
//! 2. Asks the model for explicit terminal contacts, pads / custom polygonal
//!    pads / slots / holes, envelope and mounting style (`custom-package`).
//! 3. Validates via `library.create_custom_package` (`dry_run: true`), feeding
//!    any refusal back to the model, then applies (`dry_run: false`) creating
//!    the 5 linked drafts (`Component`, `Symbol`, `Package`, `Footprint`,
//!    `Binding`) in one undo step.
//! 4. Asks the model for a native parametric SolidCraft 3D body (`custom-body`)
//!    given the drawing pages and authored package geometry, validates via
//!    `library.author_part_file` (`dry_run: true` + lead-body check), then
//!    attaches (`dry_run: false`) to the package draft.
//! 5. Hands off seamlessly to `pins::start` → defaults → modes → rules →
//!    marking → blueprints → ratings → check → publish.
//!
//! Integer and text only — zero floating-point types or operations enter WASM.
//! Decimal millimetre coordinates stay in the host's held model-answer blobs
//! and are forwarded to engine commands via `{"$ref": handle, "at": "..."}`.

use crate::{
    Phase, STAGE_PACKAGE, STATUS_DONE, STATUS_OPEN, State, answer, ask, cut_to, drawing_pages,
    forms, json, pins, report, result, stated_page, text_map, verified,
};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use sparksmith_generator_sdk::step::serde::{Deserialize, Serialize};
use sparksmith_generator_sdk::step::wire::{
    Confidence, Decision, Outcome, Refusal, Request, Status, limits,
};

/// Decision kind for ground-up custom package & footprint authoring.
pub const KIND_CUSTOM: &str = "package.custom";
/// Decision kind for native SolidCraft 3D body authoring on a custom package.
pub const KIND_BODY: &str = "package.body";
/// Candidate value on the generator choice card to build a custom package directly.
pub const CUSTOM_CHOICE: &str = "custom";
/// Result `path` value when the package was authored ground-up without a generator.
pub const PATH_CUSTOM: &str = "custom";

/// Compact state for ground-up custom package & 3D body authoring.
/// Holds only blob handles and field-presence flags so `State` stays tiny
/// regardless of pad count or SolidCraft operation count.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
#[serde(deny_unknown_fields)]
pub struct CustomPkgWork {
    /// True once the run has entered the ground-up custom package route.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub active: bool,
    /// Held blob handle of the latest `custom-package` model answer.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pkg_handle: String,
    /// Held blob handle of the latest `custom-body` model answer.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body_handle: String,
    /// Presence flags discovered by `custom-pkg-inspect` so `$ref` only points
    /// at fields that actually exist and are non-null in `pkg_handle`.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub has_name: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub has_description: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub has_provenance: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub has_package_code: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub has_mounting: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub has_envelope_max: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub has_mid_mount_depth: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub has_logical_terminals: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub has_pads: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub has_custom_pads: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub has_slots: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub has_holes: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub has_keepouts: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub has_courtyard: bool,
    /// Presence & outcome flags for `custom-body`.
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub body_has_name: bool,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub body_attached: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub body_unmatched: Vec<String>,
}

impl CustomPkgWork {
    pub fn is_default(&self) -> bool {
        !self.active
            && self.pkg_handle.is_empty()
            && self.body_handle.is_empty()
            && !self.body_attached
            && self.body_unmatched.is_empty()
    }

    fn clear_pkg_flags(&mut self) {
        self.has_name = false;
        self.has_description = false;
        self.has_provenance = false;
        self.has_package_code = false;
        self.has_mounting = false;
        self.has_envelope_max = false;
        self.has_mid_mount_depth = false;
        self.has_logical_terminals = false;
        self.has_pads = false;
        self.has_custom_pads = false;
        self.has_slots = false;
        self.has_holes = false;
        self.has_keepouts = false;
        self.has_courtyard = false;
    }
}

/// Enter the ground-up custom package stage.
pub fn start(state: &mut State) -> Vec<Request> {
    state.custom.active = true;
    state.custom.pkg_handle.clear();
    state.custom.body_handle.clear();
    state.custom.clear_pkg_flags();
    state.custom.body_has_name = false;
    state.custom.body_attached = false;
    state.custom.body_unmatched.clear();
    state.form_generators = None;
    state.form_constraints.clear();
    state.form_diagnostic.clear();
    state.family = None;
    state.generator = PATH_CUSTOM.into();
    state.preset.clear();
    state.attempt = 1;
    state.note.clear();
    ask(state, "custom-pkg-pages", Phase::CustomPackage)
}

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Ref<'a> {
    #[serde(rename = "$ref")]
    handle: &'a str,
    at: &'a str,
}

fn ref_json(handle: &str, at: &str) -> String {
    json(&Ref { handle, at })
}

/// Whether this package form or code-less module is likely an RF module whose
/// datasheet may specify an antenna/copper keep-out zone.
fn is_rf_module_hint(form: &str, code_none: bool) -> bool {
    code_none || matches!(form, "castellated-module" | "module" | "lga-module")
}

/// Zero-float inspected keep-out entry read from `/keepouts` during `custom-pkg-inspect`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct KeepoutInspect {
    #[serde(default)]
    name: String,
    #[serde(default)]
    rect: Option<Vec<Vec<crate::lengths::Shown>>>,
    #[serde(default)]
    outline: Option<Vec<Vec<crate::lengths::Shown>>>,
    #[serde(default)]
    scope: String,
}

fn parse_point_nm(pair: &[crate::lengths::Shown]) -> Option<[i64; 2]> {
    if pair.len() != 2 {
        return None;
    }
    let x = crate::values::nm(&pair[0].0)?;
    let y = crate::values::nm(&pair[1].0)?;
    Some([x, y])
}

/// Validate custom keep-out entries strictly without floats (zero-area rects,
/// < 3 or > 64 vertices, collinear degenerate outlines, both/neither rect &
/// outline, and invalid scopes are all refused before calling the host).
fn validate_keepouts(keepouts: &[KeepoutInspect]) -> Result<(), String> {
    if keepouts.len() > 16 {
        return Err(format!(
            "Too many keepouts ({}); give at most 16 keepout zones.",
            keepouts.len()
        ));
    }
    for (idx, ko) in keepouts.iter().enumerate() {
        let label = if ko.name.trim().is_empty() {
            format!("keepout #{}", idx + 1)
        } else {
            format!("keepout \"{}\"", ko.name.trim())
        };
        let scope = ko.scope.trim();
        if !scope.is_empty() && !matches!(scope, "all_copper" | "component_side" | "opposite_side")
        {
            return Err(format!(
                "{label} has invalid scope \"{scope}\"; use \"all_copper\", \"component_side\", or \"opposite_side\"."
            ));
        }
        match (&ko.rect, &ko.outline) {
            (Some(_), Some(_)) => {
                return Err(format!(
                    "{label} specifies both `rect` and `outline`; give exactly one."
                ));
            }
            (None, None) => {
                return Err(format!(
                    "{label} must specify either `rect: [[min_x, min_y], [max_x, max_y]]` or `outline: [[x, y], ...]`."
                ));
            }
            (Some(rect), None) => {
                if rect.len() != 2 {
                    return Err(format!(
                        "{label} `rect` must have exactly two corners [[min_x, min_y], [max_x, max_y]]."
                    ));
                }
                let Some(min_pt) = parse_point_nm(&rect[0]) else {
                    return Err(format!("{label} `rect[0]` must be [x_mm, y_mm]."));
                };
                let Some(max_pt) = parse_point_nm(&rect[1]) else {
                    return Err(format!("{label} `rect[1]` must be [x_mm, y_mm]."));
                };
                if min_pt[0] >= max_pt[0] || min_pt[1] >= max_pt[1] {
                    return Err(format!(
                        "{label} `rect` is degenerate (min must be strictly less than max on both axes)."
                    ));
                }
            }
            (None, Some(outline)) => {
                if outline.len() < 3 || outline.len() > 64 {
                    return Err(format!(
                        "{label} `outline` must have 3 to 64 [x_mm, y_mm] vertices (got {}).",
                        outline.len()
                    ));
                }
                let mut pts = Vec::with_capacity(outline.len());
                for v in outline {
                    let Some(pt) = parse_point_nm(v) else {
                        return Err(format!(
                            "{label} `outline` vertices must each be [x_mm, y_mm]."
                        ));
                    };
                    pts.push(pt);
                }
                let mut area2: i128 = 0;
                for i in 0..pts.len() {
                    let a = pts[i];
                    let b = pts[(i + 1) % pts.len()];
                    area2 = area2.saturating_add(
                        i128::from(a[0])
                            .saturating_mul(i128::from(b[1]))
                            .saturating_sub(i128::from(b[0]).saturating_mul(i128::from(a[1]))),
                    );
                }
                if area2 == 0 {
                    return Err(format!(
                        "{label} `outline` is degenerate (zero area / collinear vertices)."
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Build the `library.create_custom_package` JSON parameter string using
/// `$ref` pointers for all present model-supplied fields (zero floats in WASM!).
fn create_package_params(state: &State, dry_run: bool) -> String {
    let h = state.custom.pkg_handle.as_str();
    let mut parts: Vec<String> = Vec::new();
    let push_ref = |parts: &mut Vec<String>, field: &str, at: &str| {
        parts.push(format!("{}:{}", json(&field), ref_json(h, at)));
    };
    let push_str = |parts: &mut Vec<String>, field: &str, value: &str| {
        parts.push(format!("{}:{}", json(&field), json(&value)));
    };

    if state.custom.has_name {
        push_ref(&mut parts, "name", "/name");
    } else {
        let fallback_name = cut_to(&state.part, 128);
        push_str(&mut parts, "name", &fallback_name);
    }

    push_ref(&mut parts, "designator_prefix", "/designator_prefix");

    if state.custom.has_description {
        push_ref(&mut parts, "description", "/description");
    }

    if state.custom.has_provenance {
        push_ref(&mut parts, "provenance", "/provenance");
    } else {
        let page = stated_page(&state.pages);
        let fallback = if page > 0 && !state.pages.document.is_empty() {
            format!("{} p.{page}", state.pages.document)
        } else if !state.pages.document.is_empty() {
            state.pages.document.clone()
        } else {
            String::from("datasheet mechanical drawing")
        };
        push_str(&mut parts, "provenance", &fallback);
    }

    if state.custom.has_package_code {
        push_ref(&mut parts, "package_code", "/package_code");
    } else if !state.code_none && !state.code.is_empty() {
        push_str(&mut parts, "package_code", &state.code);
    }

    if !state.mounting.is_empty() {
        push_str(&mut parts, "mounting", &state.mounting);
    } else if state.custom.has_mounting {
        push_ref(&mut parts, "mounting", "/mounting");
    }

    push_ref(&mut parts, "envelope_mm", "/envelope_mm");
    if state.custom.has_envelope_max {
        push_ref(&mut parts, "envelope_max_mm", "/envelope_max_mm");
    }
    if state.custom.has_mid_mount_depth {
        push_ref(&mut parts, "mid_mount_depth_mm", "/mid_mount_depth_mm");
    }
    push_ref(&mut parts, "terminals", "/terminals");
    if state.custom.has_logical_terminals {
        push_ref(&mut parts, "logical_terminals", "/logical_terminals");
    }

    if state.custom.has_pads {
        push_ref(&mut parts, "pads", "/pads");
    }
    if state.custom.has_custom_pads {
        push_ref(&mut parts, "custom_pads", "/custom_pads");
    }
    if state.custom.has_slots {
        push_ref(&mut parts, "slots", "/slots");
    }
    if state.custom.has_holes {
        push_ref(&mut parts, "holes", "/holes");
    }
    if state.custom.has_keepouts {
        push_ref(&mut parts, "keepouts", "/keepouts");
    }
    if state.custom.has_courtyard {
        push_ref(&mut parts, "courtyard_mm", "/courtyard_mm");
    }

    parts.push(format!(
        "\"dry_run\":{}",
        if dry_run { "true" } else { "false" }
    ));
    parts.push(format!("\"expected_revision\":{}", state.revision));
    format!("{{{}}}", parts.join(","))
}

/// Build the `library.author_part_file` JSON parameter string using `$ref` to
/// `/spec` (zero floats in WASM!).
fn author_body_params(state: &State, dry_run: bool) -> String {
    let h = state.custom.body_handle.as_str();
    let mut parts: Vec<String> = Vec::new();
    parts.push(format!("\"package\":{}", state.package_id));
    if state.custom.body_has_name {
        parts.push(format!("\"name\":{}", ref_json(h, "/name")));
    } else {
        let fallback_name = cut_to(&state.part, 128);
        parts.push(format!("\"name\":{}", json(&fallback_name)));
    }
    parts.push(format!(
        "\"dry_run\":{}",
        if dry_run { "true" } else { "false" }
    ));
    if !dry_run {
        parts.push(format!("\"expected_revision\":{}", state.revision));
    }
    parts.push(format!("\"spec\":{}", ref_json(h, "/spec")));
    format!("{{{}}}", parts.join(","))
}

/// Rebuild any open `custom-*` request from `State` alone.
pub fn request(state: &State, what: &str, id: u32) -> Option<Request> {
    let call = |entry: &str, params: String, want: &[&str], dry_run: bool| Request::Call {
        id,
        entry: entry.into(),
        params,
        want: want.iter().map(|w| (*w).to_string()).collect(),
        dry_run,
    };
    let page_context = if state.values_text.is_empty() {
        state.text.clone()
    } else {
        state.values_text.clone()
    };
    match what {
        "custom-pkg-pages" => Some(call(
            "assist.document_text",
            text_map(&[
                ("document", state.pages.document.clone()),
                ("pages", drawing_pages(&state.pages)),
            ]),
            &[],
            false,
        )),
        "custom-pkg" => {
            let note = if state.note.is_empty() && is_rf_module_hint(&state.form, state.code_none) {
                String::from(
                    "For RF/antenna modules, check the datasheet for any antenna or copper keep-out zone and include it in `keepouts` (with `name`, `rect` or `outline`, `scope`, and `forbid_pads`).",
                )
            } else {
                state.note.clone()
            };
            Some(Request::Model {
                id,
                prompt: "custom-package".into(),
                values: text_map(&[
                    ("attempt", state.attempt.to_string()),
                    ("code", state.code.clone()),
                    ("form", state.form.clone()),
                    ("mounting", state.mounting.clone()),
                    ("note", note),
                    ("part", state.part.clone()),
                    ("pitch", state.pitch.clone()),
                    (
                        "terminals",
                        if state.terminals > 0 {
                            state.terminals.to_string()
                        } else {
                            String::from("unknown")
                        },
                    ),
                ]),
                context: vec![page_context],
                schema: "custom-package".into(),
                tools: Vec::new(),
                samples: 1,
            })
        }
        "custom-pkg-inspect" => Some(Request::Data {
            id,
            file: state.custom.pkg_handle.clone(),
            want: vec![
                "/name".into(),
                "/designator_prefix".into(),
                "/description".into(),
                "/provenance".into(),
                "/package_code".into(),
                "/mounting".into(),
                "/envelope_mm/0".into(),
                "/envelope_max_mm/0".into(),
                "/mid_mount_depth_mm".into(),
                "/terminals/*/designation".into(),
                "/terminals/*/unlanded".into(),
                "/logical_terminals/0/name".into(),
                "/pads/0/number".into(),
                "/custom_pads/0/number".into(),
                "/slots/0/number".into(),
                "/holes/0/at".into(),
                "/keepouts".into(),
                "/courtyard_mm/0".into(),
            ],
        }),
        "custom-pkg-dry" => Some(call(
            "library.create_custom_package",
            create_package_params(state, true),
            &["/dry_run", "/pad_report/unassigned", "/pad_report/unlanded"],
            true,
        )),
        "custom-pkg-apply" => Some(call(
            "library.create_custom_package",
            create_package_params(state, false),
            &[
                "/outcome/report/root",
                "/outcome/report/revisions",
                "/pad_report/unassigned",
                "/pad_report/unlanded",
            ],
            false,
        )),
        "custom-body" => {
            let mut context = vec![page_context];
            if !state.custom.pkg_handle.is_empty() {
                context.push(state.custom.pkg_handle.clone());
            }
            Some(Request::Model {
                id,
                prompt: "custom-body".into(),
                values: text_map(&[
                    ("attempt", state.attempt.to_string()),
                    ("code", state.code.clone()),
                    ("form", state.form.clone()),
                    ("mounting", state.mounting.clone()),
                    ("note", state.note.clone()),
                    ("part", state.part.clone()),
                    ("terminals", state.terminals.to_string()),
                ]),
                context,
                schema: "custom-body".into(),
                tools: Vec::new(),
                samples: 1,
            })
        }
        "custom-body-inspect" => Some(Request::Data {
            id,
            file: state.custom.body_handle.clone(),
            want: vec![
                "/skip".into(),
                "/reason".into(),
                "/name".into(),
                "/spec/title".into(),
                "/spec/operations/0/op".into(),
            ],
        }),
        "custom-body-dry" => Some(call(
            "library.author_part_file",
            author_body_params(state, true),
            &[
                "/ok",
                "/leads_matched",
                "/leads_total",
                "/unmatched_leads",
                "/bytes_len",
            ],
            true,
        )),
        "custom-body-apply" => Some(call(
            "library.author_part_file",
            author_body_params(state, false),
            &[
                "/leads_matched",
                "/leads_total",
                "/unmatched_leads",
                "/bytes_len",
            ],
            false,
        )),
        _ => None,
    }
}

fn custom_pkg_decision(state: &State, ok: bool, why: String) -> Decision {
    Decision {
        id: "package/custom".into(),
        kind: KIND_CUSTOM.into(),
        question: format!(
            "Author custom package geometry and footprint from the datasheet for {}?",
            state.part
        ),
        candidates: Vec::new(),
        answer: if ok {
            Some(answer(
                &state.custom.pkg_handle,
                "model",
                pins::cut(why),
                vec![verified("custom-package-valid", true, "")],
                Confidence::High,
            ))
        } else {
            None
        },
        status: if ok { Status::Settled } else { Status::Open },
    }
}

fn custom_body_decision(state: &State, ok: bool, leads_ok: bool, why: String) -> Decision {
    let status = if ok && leads_ok {
        Status::Settled
    } else {
        Status::Unverified
    };
    Decision {
        id: "package/body".into(),
        kind: KIND_BODY.into(),
        question: format!(
            "Author native SolidCraft 3D body for custom package {}?",
            state.part
        ),
        candidates: Vec::new(),
        answer: Some(answer(
            if state.custom.body_attached {
                "solidcraft"
            } else {
                "envelope"
            },
            "model",
            pins::cut(why),
            vec![
                verified("solidcraft-valid", ok, ""),
                verified(
                    "leads-match-contacts",
                    leads_ok,
                    &if state.custom.body_unmatched.is_empty() {
                        String::new()
                    } else {
                        format!(
                            "unmatched leads: {}",
                            state.custom.body_unmatched.join(", ")
                        )
                    },
                ),
            ],
            if ok && leads_ok {
                Confidence::High
            } else {
                Confidence::Low
            },
        )),
        status,
    }
}

fn retry_pkg(state: &mut State, why: String) -> Vec<Request> {
    let limit = state.attempts_values.max(1);
    if state.attempt < limit {
        state.attempt += 1;
        state.note = why;
        ask(state, "custom-pkg", Phase::CustomPackage)
    } else {
        state.form_diagnostic = "custom_package_failed".into();
        let reason = cut_to(&why, 160);
        report(state, STAGE_PACKAGE, STATUS_OPEN, &reason);
        let summary = cut_to(
            &format!(
                "Incomplete for {}: custom package could not be validated (0 Parts created): {reason}",
                state.part
            ),
            limits::NAME_BYTES,
        );
        let mut requests = vec![Request::Record {
            decisions: vec![custom_pkg_decision(state, false, why)],
        }];
        let res = result(state, PATH_CUSTOM, PATH_CUSTOM, "");
        requests.extend(crate::end(
            state,
            Phase::Done,
            Outcome::Partial,
            summary,
            res,
        ));
        requests
    }
}

fn retry_body(state: &mut State, why: String) -> Vec<Request> {
    let limit = state.attempts_values.max(1);
    if state.attempt < limit {
        state.attempt += 1;
        state.note = why;
        ask(state, "custom-body", Phase::CustomBody)
    } else {
        state.flag(
            "package.body_envelope_fallback",
            None,
            format!(
                "Custom 3D body was not attached after {limit} attempts; package keeps its envelope fallback ({why})."
            ),
        );
        finish_package(
            state,
            false,
            false,
            format!("Custom 3D body could not be validated ({why}); kept envelope fallback."),
        )
    }
}

fn finish_package(
    state: &mut State,
    body_ok: bool,
    leads_ok: bool,
    body_why: String,
) -> Vec<Request> {
    state.lands = PATH_CUSTOM.into();
    let stage_ok = body_ok && leads_ok;
    let summary = if stage_ok {
        format!(
            "{}: custom package ({} terminals) and validated SolidCraft 3D body authored from the datasheet.",
            state.part, state.terminals
        )
    } else {
        format!(
            "{}: custom package ({} terminals) authored from the datasheet; {body_why}",
            state.part, state.terminals
        )
    };
    report(
        state,
        STAGE_PACKAGE,
        if stage_ok { STATUS_DONE } else { STATUS_OPEN },
        &summary,
    );
    let mut requests = vec![Request::Record {
        decisions: vec![custom_body_decision(state, body_ok, leads_ok, body_why)],
    }];
    requests.extend(pins::start(state));
    requests
}

/// Handle `Event::Model` for `custom-pkg` and `custom-body`.
pub fn modelled(state: &mut State, what: &str, handles: &[String], said: String) -> Vec<Request> {
    match what {
        "custom-pkg" => match handles.first() {
            Some(handle) if !handle.is_empty() => {
                state.custom.pkg_handle = handle.clone();
                state.custom.clear_pkg_flags();
                ask(state, "custom-pkg-inspect", Phase::CustomPackage)
            }
            _ => retry_pkg(state, said),
        },
        "custom-body" => match handles.first() {
            Some(handle) if !handle.is_empty() => {
                state.custom.body_handle = handle.clone();
                state.custom.body_has_name = false;
                state.custom.body_unmatched.clear();
                ask(state, "custom-body-inspect", Phase::CustomBody)
            }
            _ => retry_body(state, said),
        },
        _ => Vec::new(),
    }
}

/// Handle `Event::Reply` for all `custom-*` requests.
pub fn replied(
    state: &mut State,
    what: &str,
    handle: String,
    view: &str,
    refusal: Option<&Refusal>,
) -> Vec<Request> {
    use sparksmith_generator_sdk::step::serde::de::IgnoredAny;

    match (what, refusal) {
        ("custom-pkg-pages", refusal) => {
            state.values_text = if refusal.is_none() {
                handle
            } else {
                String::new()
            };
            state.attempt = 1;
            state.note.clear();
            ask(state, "custom-pkg", Phase::CustomPackage)
        }
        ("custom-pkg-inspect", Some(r)) => retry_pkg(
            state,
            format!("Could not read custom package answer: {}", r.message),
        ),
        ("custom-pkg-inspect", None) => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Inspect {
                #[serde(rename = "/name", default)]
                name: Option<String>,
                #[serde(rename = "/designator_prefix", default)]
                designator_prefix: Option<String>,
                #[serde(rename = "/description", default)]
                description: Option<String>,
                #[serde(rename = "/provenance", default)]
                provenance: Option<String>,
                #[serde(rename = "/package_code", default)]
                package_code: Option<String>,
                #[serde(rename = "/mounting", default)]
                mounting: Option<String>,
                #[serde(rename = "/envelope_mm/0", default)]
                envelope_mm: Option<IgnoredAny>,
                #[serde(rename = "/envelope_max_mm/0", default)]
                envelope_max_mm: Option<IgnoredAny>,
                #[serde(rename = "/mid_mount_depth_mm", default)]
                mid_mount_depth_mm: Option<IgnoredAny>,
                #[serde(rename = "/terminals/*/designation", default)]
                terminals: Vec<String>,
                #[serde(rename = "/terminals/*/unlanded", default)]
                _unlanded: Vec<Option<bool>>,
                #[serde(rename = "/logical_terminals/0/name", default)]
                logical_terminals: Option<IgnoredAny>,
                #[serde(rename = "/pads/0/number", default)]
                pads: Option<IgnoredAny>,
                #[serde(rename = "/custom_pads/0/number", default)]
                custom_pads: Option<IgnoredAny>,
                #[serde(rename = "/slots/0/number", default)]
                slots: Option<IgnoredAny>,
                #[serde(rename = "/holes/0/at", default)]
                holes: Option<IgnoredAny>,
                #[serde(rename = "/keepouts", default)]
                keepouts: Vec<KeepoutInspect>,
                #[serde(rename = "/courtyard_mm/0", default)]
                courtyard_mm: Option<IgnoredAny>,
            }
            let seen: Inspect = decode!(state, view, "custom package answer");
            let has_text = |s: &Option<String>| s.as_ref().is_some_and(|v| !v.trim().is_empty());

            if !has_text(&seen.designator_prefix) {
                return retry_pkg(
                    state,
                    "Give `designator_prefix` (1-8 uppercase ASCII letters such as \"U\", \"D\", \"SW\", \"J\").".into(),
                );
            }
            if seen.envelope_mm.is_none() {
                return retry_pkg(
                    state,
                    "Give `envelope_mm` as [length_x, width_y, height_z] in millimetres.".into(),
                );
            }
            if seen.terminals.is_empty() {
                return retry_pkg(
                    state,
                    "Give at least one terminal in `terminals`, each with `designation` and `contact_mm` [x, y] (or `unlanded: true` for a cropped/tab-tied lead with no PCB land).".into(),
                );
            }
            if seen.pads.is_none() && seen.custom_pads.is_none() && seen.slots.is_none() {
                return retry_pkg(
                    state,
                    "Give at least one electrical pad in `pads`, `custom_pads`, or `slots`.".into(),
                );
            }
            if let Err(why) = validate_keepouts(&seen.keepouts) {
                return retry_pkg(state, why);
            }
            let reported_mounting = seen
                .mounting
                .as_deref()
                .map(forms::normalize_mounting)
                .unwrap_or_default();
            if reported_mounting.is_empty() && state.mounting.is_empty() {
                return retry_pkg(
                    state,
                    "Give `mounting` as one of \"surface_mount\", \"through_hole\", or \"mixed\"."
                        .into(),
                );
            }
            if !reported_mounting.is_empty()
                && !state.mounting.is_empty()
                && reported_mounting != state.mounting
            {
                return retry_pkg(
                    state,
                    format!(
                        "Mounting style \"{reported_mounting}\" contradicts the package mounting \"{}\"; use the mounting shown on the mechanical drawing.",
                        state.mounting
                    ),
                );
            }
            if state.mounting.is_empty() && !reported_mounting.is_empty() {
                state.mounting = reported_mounting;
            }
            state.terminals = u32::try_from(seen.terminals.len()).unwrap_or(state.terminals);
            state.custom.has_name = has_text(&seen.name);
            state.custom.has_description = has_text(&seen.description);
            state.custom.has_provenance = has_text(&seen.provenance);
            state.custom.has_package_code = has_text(&seen.package_code);
            state.custom.has_mounting = has_text(&seen.mounting);
            state.custom.has_envelope_max = seen.envelope_max_mm.is_some();
            state.custom.has_mid_mount_depth = seen.mid_mount_depth_mm.is_some();
            state.custom.has_logical_terminals = seen.logical_terminals.is_some();
            state.custom.has_pads = seen.pads.is_some();
            state.custom.has_custom_pads = seen.custom_pads.is_some();
            state.custom.has_slots = seen.slots.is_some();
            state.custom.has_holes = seen.holes.is_some();
            state.custom.has_keepouts = !seen.keepouts.is_empty();
            state.custom.has_courtyard = seen.courtyard_mm.is_some();
            ask(state, "custom-pkg-dry", Phase::CustomPackage)
        }
        ("custom-pkg-dry", Some(r)) => retry_pkg(
            state,
            format!("Custom package validation refused: {}", r.message),
        ),
        ("custom-pkg-dry", None) => ask(state, "custom-pkg-apply", Phase::CustomPackage),
        ("custom-pkg-apply", Some(r)) => retry_pkg(
            state,
            format!("Creating custom package failed: {}", r.message),
        ),
        ("custom-pkg-apply", None) => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Made {
                #[serde(default)]
                id: u64,
                #[serde(default)]
                kind: String,
                #[serde(default)]
                revision: u64,
            }
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct Report {
                #[serde(rename = "/outcome/report/root", default)]
                root: Made,
                #[serde(rename = "/outcome/report/revisions", default)]
                revisions: Vec<Made>,
            }
            let created: Report = decode!(state, view, "custom package reply");
            state.root_id = created.root.id;
            state.root_revision = created.root.revision;
            // Custom package creates all 5 definitions directly as drafts, so
            // component_draft is already ready for pins, modes, rules, marking
            // and publish closure.
            state.component_draft = created.root.id;
            if let Some(pkg) = created.revisions.iter().find(|m| m.kind == "package") {
                state.package_id = pkg.id;
                state.package_revision = pkg.revision;
            }
            if let Some(fp) = created.revisions.iter().find(|m| m.kind == "footprint") {
                state.footprint_id = fp.id;
                state.footprint_revision = fp.revision;
            }
            state.attempt = 1;
            state.note.clear();
            let decision = custom_pkg_decision(
                state,
                true,
                format!(
                    "Custom {} package ({} terminals) validated and drafted from datasheet.",
                    state.mounting, state.terminals
                ),
            );
            let mut requests = vec![Request::Record {
                decisions: vec![decision],
            }];
            requests.extend(ask(state, "custom-body", Phase::CustomBody));
            requests
        }
        ("custom-body-inspect", Some(r)) => retry_body(
            state,
            format!("Could not read custom 3D body answer: {}", r.message),
        ),
        ("custom-body-inspect", None) => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct BodyInspect {
                #[serde(rename = "/skip", default)]
                skip: bool,
                #[serde(rename = "/reason", default)]
                reason: String,
                #[serde(rename = "/name", default)]
                name: Option<String>,
                #[serde(rename = "/spec/title", default)]
                title: Option<String>,
                #[serde(rename = "/spec/operations/0/op", default)]
                first_op: Option<String>,
            }
            let seen: BodyInspect = decode!(state, view, "custom body answer");
            if seen.skip {
                let why = if seen.reason.trim().is_empty() {
                    String::from("3D body skipped; package uses envelope fallback.")
                } else {
                    format!(
                        "3D body skipped ({}); package uses envelope fallback.",
                        seen.reason.trim()
                    )
                };
                state.flag("package.body_envelope_fallback", None, why.clone());
                return finish_package(state, false, false, why);
            }
            if seen.title.as_deref().is_none_or(|t| t.trim().is_empty()) || seen.first_op.is_none()
            {
                return retry_body(
                    state,
                    "Give `spec` with a non-empty `title` and at least one SolidCraft op in `operations` (seated at z = 0, with valid Sparksmith material names).".into(),
                );
            }
            state.custom.body_has_name = seen.name.as_deref().is_some_and(|n| !n.trim().is_empty());
            ask(state, "custom-body-dry", Phase::CustomBody)
        }
        ("custom-body-dry", Some(r)) => retry_body(
            state,
            format!("SolidCraft 3D body check refused: {}", r.message),
        ),
        ("custom-body-dry", None) => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct BodyCheck {
                #[serde(rename = "/leads_matched", default)]
                leads_matched: u32,
                #[serde(rename = "/leads_total", default)]
                leads_total: u32,
                #[serde(rename = "/unmatched_leads", default)]
                unmatched_leads: Vec<String>,
            }
            let checked: BodyCheck = decode!(state, view, "custom body check reply");
            state.custom.body_unmatched = checked.unmatched_leads.clone();
            if !checked.unmatched_leads.is_empty() {
                return retry_body(
                    state,
                    format!(
                        "SolidCraft body compiled ({}/{} leads matched), but these terminal contacts had no registered metallic lead body at z = 0: {}. Add or align lead/contact bodies at the exact contact_mm coordinates.",
                        checked.leads_matched,
                        checked.leads_total,
                        checked.unmatched_leads.join(", ")
                    ),
                );
            }
            ask(state, "custom-body-apply", Phase::CustomBody)
        }
        ("custom-body-apply", Some(r)) => retry_body(
            state,
            format!("Attaching SolidCraft 3D body failed: {}", r.message),
        ),
        ("custom-body-apply", None) => {
            #[derive(Default, Deserialize)]
            #[serde(crate = "sparksmith_generator_sdk::step::serde")]
            struct BodyApplied {
                #[serde(rename = "/leads_matched", default)]
                leads_matched: u32,
                #[serde(rename = "/leads_total", default)]
                leads_total: u32,
                #[serde(rename = "/unmatched_leads", default)]
                unmatched_leads: Vec<String>,
            }
            let applied: BodyApplied = decode!(state, view, "custom body apply reply");
            state.custom.body_attached = true;
            state.custom.body_unmatched = applied.unmatched_leads.clone();
            let leads_ok = applied.unmatched_leads.is_empty();
            if !leads_ok {
                state.flag(
                    "package.body_unmatched_leads",
                    None,
                    format!(
                        "SolidCraft 3D body attached ({}/{} leads matched); unmatched contacts: {}.",
                        applied.leads_matched,
                        applied.leads_total,
                        applied.unmatched_leads.join(", ")
                    ),
                );
            }
            let why = if leads_ok {
                format!(
                    "SolidCraft 3D body authored and attached ({}/{} leads matched).",
                    applied.leads_matched, applied.leads_total
                )
            } else {
                format!(
                    "SolidCraft 3D body attached with {}/{} leads matched (unmatched: {}).",
                    applied.leads_matched,
                    applied.leads_total,
                    applied.unmatched_leads.join(", ")
                )
            };
            finish_package(state, true, leads_ok, why)
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;

    #[test]
    fn c2_c3_custom_package_forwards_pad_mask_and_unlanded_terminals() -> Result<(), String> {
        let mut st = crate::tests::started("Texas Instruments LM1117DT-3.3/NOPB")?;
        st.pages.document = "lm1117.pdf".into();
        st.pages.drawing = 22;
        st.code = "TO-252".into();
        st.mounting = "surface_mount".into();
        st.revision = 5;
        let _ = start(&mut st);
        st.custom.pkg_handle = "blob:custom-to252".into();

        // Simulate custom-pkg-inspect reply for a TO-252 with:
        // - C2: SMD pad (`mask: "smd"`, `mask_expansion_mm: -0.05`) + custom pad with `mask_windows`
        // - C3: cropped pin 2 with `unlanded: true` (no `contact_mm`)
        let inspect_view = r#"{
            "/name": "TI TO-252-3",
            "/designator_prefix": "U",
            "/description": "TO-252 with cropped middle lead and SMD thermal pad",
            "/provenance": "lm1117.pdf p.22",
            "/package_code": "TO-252",
            "/mounting": "surface_mount",
            "/envelope_mm/0": "6.6",
            "/terminals/*/designation": ["1", "2", "3", "TAB"],
            "/terminals/*/unlanded": [false, true, false, false],
            "/logical_terminals/0/name": "OUT",
            "/pads/0/number": "1",
            "/custom_pads/0/number": "TAB"
        }"#;
        let inspect_req =
            request(&st, "custom-pkg-inspect", 10).ok_or("expected custom-pkg-inspect request")?;
        let Request::Data { want, .. } = inspect_req else {
            return Err("expected Data request for custom-pkg-inspect".into());
        };
        assert!(
            want.iter().any(|w| w == "/terminals/*/unlanded"),
            "custom-pkg-inspect must inspect /terminals/*/unlanded: {want:?}"
        );
        assert!(
            want.iter().any(|w| w == "/keepouts"),
            "custom-pkg-inspect must inspect /keepouts: {want:?}"
        );

        let dry_reqs = replied(
            &mut st,
            "custom-pkg-inspect",
            String::new(),
            inspect_view,
            None,
        );
        let Some(Request::Call {
            entry,
            params,
            dry_run,
            ..
        }) = dry_reqs.first()
        else {
            return Err(format!("expected custom-pkg-dry Call: {dry_reqs:?}"));
        };
        assert_eq!(entry, "library.create_custom_package");
        assert!(*dry_run);
        assert!(
            params.contains(r#""terminals":{"$ref":"blob:custom-to252","at":"/terminals"}"#),
            "{params}"
        );
        assert!(
            params.contains(
                r#""logical_terminals":{"$ref":"blob:custom-to252","at":"/logical_terminals"}"#
            ),
            "{params}"
        );
        assert!(
            params.contains(r#""pads":{"$ref":"blob:custom-to252","at":"/pads"}"#),
            "{params}"
        );
        assert!(
            params.contains(r#""custom_pads":{"$ref":"blob:custom-to252","at":"/custom_pads"}"#),
            "{params}"
        );

        // Verify the custom-package schema and prompt document C2, C3, E1, G1b, G6a, and G6b fields.
        let schema = include_str!(
            "../../../library/assist/workflows/part-design/harnesses/baseline/schemas/custom-package.json"
        );
        let prompt = include_str!(
            "../../../library/assist/workflows/part-design/harnesses/baseline/prompts/custom-package.md"
        );
        for needle in [
            "mask_expansion_mm",
            "mask_windows",
            "unlanded",
            "keepouts",
            "mid_mount_depth_mm",
        ] {
            assert!(
                schema.contains(needle),
                "custom-package.json schema must document {needle}"
            );
            assert!(
                prompt.contains(needle),
                "custom-package.md prompt must document {needle}"
            );
        }
        Ok(())
    }

    #[test]
    fn e1_custom_package_forwards_keepouts_and_refuses_degenerate_geometry() -> Result<(), String> {
        let mut st = crate::tests::started("Espressif ESP32-S3-WROOM-1-N8")?;
        st.pages.document = "esp32-s3-wroom-1.pdf".into();
        st.pages.drawing = 42;
        st.pages.land_pattern = 45;
        st.form = "castellated-module".into();
        st.mounting = "surface_mount".into();
        st.attempts_values = 3;
        let _ = start(&mut st);
        st.custom.pkg_handle = "blob:esp32-custom".into();

        // Prompt for RF module custom package must remind about antenna/copper keepouts.
        let model_req = request(&st, "custom-pkg", 1).ok_or("expected custom-pkg request")?;
        let Request::Model { values, .. } = model_req else {
            return Err("expected Model request".into());
        };
        let vals: BTreeMap<String, String> = crate::decoded(&values, "model values")?;
        assert!(
            vals.get("note")
                .is_some_and(|n| n.to_lowercase().contains("keepout")
                    || n.to_lowercase().contains("keep-out")),
            "RF module custom-pkg prompt must ask for antenna/copper keep-out zone: {vals:?}"
        );

        // Positive: valid antenna keepout rect forwards `"keepouts"` via $ref.
        let good_inspect = r#"{
            "/name": "ESP32-S3-WROOM-1-N8",
            "/designator_prefix": "U",
            "/mounting": "surface_mount",
            "/envelope_mm/0": "18.0",
            "/terminals/*/designation": ["1", "2"],
            "/pads/0/number": "1",
            "/keepouts": [
                {"name": "antenna", "rect": [["-9.0", "6.75"], ["9.0", "12.75"]], "scope": "all_copper", "forbid_pads": true}
            ]
        }"#;
        let dry_reqs = replied(
            &mut st,
            "custom-pkg-inspect",
            String::new(),
            good_inspect,
            None,
        );
        let Some(Request::Call { entry, params, .. }) = dry_reqs.first() else {
            return Err(format!(
                "expected custom-pkg-dry Call with keepouts: {dry_reqs:?}"
            ));
        };
        assert_eq!(entry, "library.create_custom_package");
        assert!(
            params.contains(r#""keepouts":{"$ref":"blob:esp32-custom","at":"/keepouts"}"#),
            "keepouts must be forwarded into library.create_custom_package: {params}"
        );

        // Negative controls: degenerate keepout geometry (2-vertex outline, zero-area rect,
        // collinear outline, both rect+outline, neither rect nor outline, invalid scope) must
        // be refused and retry custom-pkg!
        for (label, bad_keepouts) in [
            (
                "2-vertex outline",
                r#"[{"name":"ant","outline":[[0,0],[5,0]]}]"#,
            ),
            (
                "zero-area rect",
                r#"[{"name":"ant","rect":[[5,5],[5,10]]}]"#,
            ),
            (
                "collinear outline",
                r#"[{"name":"ant","outline":[[0,0],[5,0],[10,0]]}]"#,
            ),
            (
                "both rect and outline",
                r#"[{"name":"ant","rect":[[0,0],[5,5]],"outline":[[0,0],[5,0],[5,5]]}]"#,
            ),
            (
                "neither rect nor outline",
                r#"[{"name":"ant","scope":"all_copper"}]"#,
            ),
            (
                "invalid scope",
                r#"[{"name":"ant","rect":[[0,0],[5,5]],"scope":"top_silk"}]"#,
            ),
        ] {
            st.attempt = 1;
            st.note.clear();
            let bad_view = format!(
                r#"{{"/name":"ESP32","/designator_prefix":"U","/mounting":"surface_mount","/envelope_mm/0":"18.0","/terminals/*/designation":["1"],"/pads/0/number":"1","/keepouts":{bad_keepouts}}}"#
            );
            let bad_reqs = replied(
                &mut st,
                "custom-pkg-inspect",
                String::new(),
                &bad_view,
                None,
            );
            assert!(
                bad_reqs.iter().any(
                    |r| matches!(r, Request::Model { prompt, .. } if prompt == "custom-package")
                ),
                "negative control ({label}) must refuse and retry custom-package: {bad_reqs:?}"
            );
        }
        Ok(())
    }
}
