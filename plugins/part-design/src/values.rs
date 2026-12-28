//! The person gives the package's values: after the generator kept
//! refusing those read off the drawing, an editable table of the last
//! values the model gave, with the generator's refusal beside them. Each
//! committed cell is checked against the generator's rules (a dry run of
//! `library.generate_part`), and its words come back into the same item;
//! Make makes the package with the person's values.
use crate::{Phase, Request, State, ask, json, stated_page};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use sparksmith_generator_sdk::step::serde::{Deserialize, Serialize};
use sparksmith_generator_sdk::step::wire::{Evidence, Source, Waits};

/// The layout of the values item (`data/items/values.json`).
pub const VALUES_LAYOUT: &str = "values";
/// Its actions.
pub const MAKE: &str = "make";
pub const LEAVE: &str = "leave";

/// Nanometres per millimetre: the generators' unit.
const NM: i64 = 1_000_000;

/// `nm` as millimetres, as few digits as it needs (`450000` → `0.45`).
pub fn mm(nm: i64) -> String {
    let sign = if nm < 0 { "-" } else { "" };
    let nm = nm.unsigned_abs();
    let whole = nm / NM.unsigned_abs();
    let part = nm % NM.unsigned_abs();
    if part == 0 {
        return format!("{sign}{whole}");
    }
    let digits = format!("{part:06}");
    format!("{sign}{whole}.{}", digits.trim_end_matches('0'))
}

/// Millimetres as text (`0.45`, `2`, `-0.1`) in nanometres; None when it
/// is not a number or has more than six decimals.
pub fn nm(text: &str) -> Option<i64> {
    let text = text.trim();
    let (negative, text) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (whole, part) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty() && part.is_empty() || part.len() > 6 {
        return None;
    }
    if !whole
        .chars()
        .chain(part.chars())
        .all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let whole: i64 = if whole.is_empty() {
        0
    } else {
        whole.parse().ok()?
    };
    let mut digits = String::from(part);
    while digits.len() < 6 {
        digits.push('0');
    }
    let part: i64 = digits.parse().ok()?;
    let value = whole.checked_mul(NM)?.checked_add(part)?;
    Some(if negative { -value } else { value })
}

/// A parameter that is not a length (a count): shown and taken as it is.
/// The generator's description declares which parameters are lengths
/// (`ParamType::Length`, read into the state's `lengths` when the
/// generator is described); a name says nothing.
fn counted(state: &State, name: &str) -> bool {
    !state.lengths.iter().any(|length| length == name)
}

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Row<'a> {
    param: &'a str,
    value: String,
    unit: &'static str,
    state: &'static str,
}

#[derive(Serialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Data<'a> {
    title: String,
    summary: String,
    rows: Vec<Row<'a>>,
    source: Evidence,
}

/// The item's data: each value, the generator's words on them, and the
/// drawing's page.
fn data(state: &State) -> String {
    let refused = !state.values_check.is_empty();
    json(&Data {
        title: crate::pins::cut(format!(
            "Values of the package {} of {}",
            state.code, state.part
        )),
        summary: crate::pins::cut(if refused {
            format!(
                "The generator {} refuses them: {}",
                state.generator, state.values_check
            )
        } else {
            format!("The generator {} accepts these values.", state.generator)
        }),
        rows: state
            .person_params
            .iter()
            .map(|(name, value)| Row {
                param: name,
                value: if counted(state, name) {
                    value.to_string()
                } else {
                    mm(*value)
                },
                unit: if counted(state, name) { "" } else { "mm" },
                state: if refused { "check" } else { "ok" },
            })
            .collect(),
        source: Evidence {
            source: Source::Document,
            reference: state.pages.document.clone(),
            page: stated_page(&state.pages),
            location: "drawing".into(),
            quote: state.code.clone(),
        },
    })
}

/// The values item, shown first or again with new data under its id.
pub fn item(state: &State, id: u32) -> Request {
    Request::Item {
        id,
        layout: VALUES_LAYOUT.into(),
        data: data(state),
        waits: Waits::Open,
        place: crate::PLACE_CHAT.into(),
    }
}

/// The model's last values, read from its answer: shown to the person.
pub fn read(state: &mut State) -> Vec<Request> {
    // The values the plugin converted from the model's, lengths in
    // nanometres, counts as they are.
    state.person_params = state
        .read_params
        .iter()
        .filter_map(|(key, value)| match value {
            crate::lengths::Param::Whole(n) => Some((key.clone(), *n)),
            _ => None,
        })
        .collect();
    // The refusal that brought the person here, beside the values.
    state.values_check = state.note.clone();
    let requests = ask(state, "values-edit", Phase::Asking);
    state.values_item = state.open.last().map_or(0, |o| o.id);
    requests
}

/// A cell's value as the item answers it: an integer, or a decimal as
/// text.
struct Cellular(String);

impl<'de> Deserialize<'de> for Cellular {
    fn deserialize<D: sparksmith_generator_sdk::step::serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        struct Seen;
        impl sparksmith_generator_sdk::step::serde::de::Visitor<'_> for Seen {
            type Value = Cellular;
            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("a number, as text or a whole number")
            }
            fn visit_str<E>(self, v: &str) -> Result<Cellular, E> {
                Ok(Cellular(v.to_string()))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Cellular, E> {
                Ok(Cellular(v.to_string()))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Cellular, E> {
                Ok(Cellular(v.to_string()))
            }
        }
        deserializer.deserialize_any(Seen)
    }
}

#[derive(Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Cell {
    row: String,
    column: String,
    value: Cellular,
}

#[derive(Default, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
struct Changed {
    #[serde(default)]
    cells: Vec<Cell>,
}

/// Something the person did in the values item: a changed value is
/// checked against the generator's rules; Make makes the package with the
/// values; Leave leaves it unmade.
pub fn input_by(state: &mut State, action: &str, values: &str, actor: &str) -> Vec<Request> {
    state.values_actor = crate::respondent(actor).into();
    match action {
        MAKE => ask(state, "make", Phase::Making),
        LEAVE => crate::unmade_by(state, actor),
        _ => {
            let changed: Changed = decode!(state, values, "the person's answer");
            for cell in changed.cells.iter().filter(|c| c.column == "value") {
                let value = if counted(state, &cell.row) {
                    cell.value.0.trim().parse().ok()
                } else {
                    nm(&cell.value.0)
                };
                if let (Some(value), Some(held)) = (value, state.person_params.get_mut(&cell.row)) {
                    *held = value;
                }
            }
            ask(state, "values-check", Phase::Asking)
        }
    }
}

/// The generator's words on the values (none: it takes them), shown in
/// the same item.
pub fn checked(state: &mut State, refusal: Option<&str>) -> Vec<Request> {
    state.values_check = refusal.unwrap_or_default().to_string();
    alloc::vec![item(state, state.values_item)]
}

/// Kind of tolerance or geometric envelope bound violation.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundKind {
    BelowMin,
    AboveMax,
    CourtyardUnderMaxBody,
    HeightUnderMaxEnvelope,
}

/// One violation found when checking generated model or footprint values
/// against printed `[min, max]` tolerances or worst-case envelopes.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundViolation {
    pub key: String,
    pub actual_nm: i64,
    pub bound_nm: i64,
    pub kind: BoundKind,
    pub message: String,
}

/// Validate generated model values against both ends (`min` and `max`) of
/// every printed tolerance bound.
#[allow(dead_code)]
pub fn validate_tolerance_bounds(
    actual: &BTreeMap<String, i64>,
    bounds: &BTreeMap<String, crate::lengths::Bounds>,
) -> Vec<BoundViolation> {
    let mut violations = Vec::new();
    for (key, bound) in bounds {
        let Some(&value) = actual.get(key) else {
            continue;
        };
        if let Some(min) = bound.min
            && value < min
        {
            violations.push(BoundViolation {
                key: key.clone(),
                actual_nm: value,
                bound_nm: min,
                kind: BoundKind::BelowMin,
                message: format!("{key}: {} mm < {} mm min", mm(value), mm(min)),
            });
        }
        if let Some(max) = bound.max
            && value > max
        {
            violations.push(BoundViolation {
                key: key.clone(),
                actual_nm: value,
                bound_nm: max,
                kind: BoundKind::AboveMax,
                message: format!("{key}: {} mm > {} mm max", mm(value), mm(max)),
            });
        }
    }
    violations
}

/// Compute `[span_x, span_y]` in nanometres from a courtyard polygon's vertices.
#[allow(dead_code)]
pub fn courtyard_span_from_points(points: &[[i64; 2]]) -> Option<[i64; 2]> {
    let first = *points.first()?;
    let (mut min_x, mut max_x) = (first[0], first[0]);
    let (mut min_y, mut max_y) = (first[1], first[1]);
    for &[x, y] in points.iter().skip(1) {
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    Some([max_x.saturating_sub(min_x), max_y.saturating_sub(min_y)])
}

/// Validate that a footprint courtyard encloses the maximum body dimensions
/// along both axes (plus `2 * min_clearance_per_side_nm`, or strictly larger
/// than max body when `min_clearance_per_side_nm == 0`).
#[allow(dead_code)]
pub fn validate_courtyard_against_max_body(
    courtyard_span_nm: [i64; 2],
    max_body_nm: [i64; 2],
    min_clearance_per_side_nm: i64,
) -> Vec<BoundViolation> {
    let mut violations = Vec::new();
    let axes = [
        (0usize, "courtyard_x", "body_length"),
        (1usize, "courtyard_y", "body_width"),
    ];
    for (axis, courtyard_key, body_key) in axes {
        let max_body = max_body_nm[axis];
        if max_body <= 0 {
            continue;
        }
        let actual = courtyard_span_nm[axis];
        if min_clearance_per_side_nm <= 0 {
            if actual <= max_body {
                let cmp = if actual < max_body { "<" } else { "<=" };
                violations.push(BoundViolation {
                    key: courtyard_key.into(),
                    actual_nm: actual,
                    bound_nm: max_body,
                    kind: BoundKind::CourtyardUnderMaxBody,
                    message: format!(
                        "{courtyard_key}: {} mm {cmp} {} mm max {body_key}",
                        mm(actual),
                        mm(max_body)
                    ),
                });
            }
        } else {
            let required = max_body.saturating_add(min_clearance_per_side_nm.saturating_mul(2));
            if actual < required {
                violations.push(BoundViolation {
                    key: courtyard_key.into(),
                    actual_nm: actual,
                    bound_nm: required,
                    kind: BoundKind::CourtyardUnderMaxBody,
                    message: format!(
                        "{courtyard_key}: {} mm < {} mm required ({} mm max {body_key} + 2×{} mm clearance)",
                        mm(actual),
                        mm(required),
                        mm(max_body),
                        mm(min_clearance_per_side_nm)
                    ),
                });
            }
        }
    }
    violations
}

/// Validate that the package clearance height envelope (`max_envelope_height_nm`
/// when present, otherwise nominal `envelope_height_nm`) preserves the printed
/// maximum overall seated height while allowing nominal `envelope_nm` to match
/// the 3D model.
#[allow(dead_code)]
pub fn validate_envelope_max_height(
    nominal_envelope_height_nm: i64,
    max_envelope_height_nm: Option<i64>,
    printed_max_height_nm: i64,
) -> Option<BoundViolation> {
    if printed_max_height_nm <= 0 {
        return None;
    }
    if let Some(max_env_z) = max_envelope_height_nm
        && max_env_z < nominal_envelope_height_nm
    {
        return Some(BoundViolation {
            key: "max_envelope_z".into(),
            actual_nm: max_env_z,
            bound_nm: nominal_envelope_height_nm,
            kind: BoundKind::HeightUnderMaxEnvelope,
            message: format!(
                "max_envelope_z: {} mm < {} mm nominal envelope_z",
                mm(max_env_z),
                mm(nominal_envelope_height_nm)
            ),
        });
    }
    let clearance_z = max_envelope_height_nm.unwrap_or(nominal_envelope_height_nm);
    if clearance_z < printed_max_height_nm {
        let key = if max_envelope_height_nm.is_some() {
            "max_envelope_z"
        } else {
            "envelope_z"
        };
        Some(BoundViolation {
            key: key.into(),
            actual_nm: clearance_z,
            bound_nm: printed_max_height_nm,
            kind: BoundKind::HeightUnderMaxEnvelope,
            message: format!(
                "{key}: {} mm < {} mm max overall height",
                mm(clearance_z),
                mm(printed_max_height_nm)
            ),
        })
    } else {
        None
    }
}

/// Axis along which opposite pad rows are separated.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowAxis {
    /// Opposite rows at `x = ±row_span / 2`.
    X,
    /// Opposite rows at `y = ±row_span / 2`.
    Y,
    /// Square four-sided package: every perimeter pad sits on either
    /// `|x| = row_span / 2` or `|y| = row_span / 2`.
    Both,
}

/// One pad whose centre misses the target pad-row centre span.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PadRowViolation {
    pub pad_key: String,
    pub actual_center_nm: [i64; 2],
    pub expected_half_span_nm: i64,
    pub drift_nm: i64,
    pub message: String,
}

/// Validate every perimeter pad centre `(key, [x, y])` against the target
/// centre-to-centre `target_row_span_nm` within `tolerance_nm` per side.
/// Pads centred at `[0, 0]` (e.g. a centred exposed thermal pad) are ignored.
#[allow(dead_code)]
pub fn validate_pad_row_centers(
    pads: &[(&str, [i64; 2])],
    target_row_span_nm: i64,
    axis: RowAxis,
    tolerance_nm: i64,
) -> Vec<PadRowViolation> {
    let expected_half = if target_row_span_nm >= 0 {
        target_row_span_nm.saturating_add(1) / 2
    } else {
        target_row_span_nm.saturating_sub(1) / 2
    };
    let tol = tolerance_nm.max(0);
    let mut violations = Vec::new();
    let mut checked_any = false;
    for &(key, at) in pads {
        if at == [0, 0] {
            continue;
        }
        checked_any = true;
        let actual_half = match axis {
            RowAxis::X => at[0].abs(),
            RowAxis::Y => at[1].abs(),
            RowAxis::Both => at[0].abs().max(at[1].abs()),
        };
        let drift = actual_half.saturating_sub(expected_half);
        if drift.abs() > tol {
            violations.push(PadRowViolation {
                pad_key: key.to_string(),
                actual_center_nm: at,
                expected_half_span_nm: expected_half,
                drift_nm: drift,
                message: format!(
                    "pad {key}: row half-span {} mm (span {} mm) misses target {} mm by {} mm",
                    mm(actual_half),
                    mm(actual_half.saturating_mul(2)),
                    mm(target_row_span_nm),
                    mm(drift)
                ),
            });
        }
    }
    if !checked_any {
        violations.push(PadRowViolation {
            pad_key: String::new(),
            actual_center_nm: [0, 0],
            expected_half_span_nm: expected_half,
            drift_nm: -expected_half,
            message: format!(
                "no perimeter pads found to match target row span {} mm",
                mm(target_row_span_nm)
            ),
        });
    }
    violations
}

/// Minimal geometric description of one footprint pad for generic perimeter
/// vs thermal/exposed pad classification.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PadEntry<'a> {
    pub key: &'a str,
    pub terminal: &'a str,
    pub center_nm: [i64; 2],
    pub size_nm: [i64; 2],
}

/// Result of generically classifying footprint pads into perimeter leads vs
/// thermal / exposed pads (including M×K segmented thermal pad arrays).
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClassifiedPads {
    pub perimeter_terminals: usize,
    pub perimeter_pads: usize,
    pub thermal_terminals: usize,
    pub thermal_pads: usize,
    pub total_pads: usize,
}

/// Whether a terminal identifier explicitly denotes an exposed / thermal pad.
#[allow(dead_code)]
fn is_thermal_terminal_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "ep" | "epad"
            | "exp"
            | "dap"
            | "thermal"
            | "thermal_pad"
            | "exposed_pad"
            | "tab"
            | "gnd_ep"
    ) {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("ep") {
        return !rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_digit() || c == '_' || c == '-' || c == ':');
    }
    if let Some(rest) = lower.strip_prefix("epad") {
        return !rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_digit() || c == '_' || c == '-' || c == ':');
    }
    false
}

/// Generically classify pads into perimeter leads and thermal / exposed pads
/// (both single large exposed pads and multi-pad segmented thermal arrays
/// sharing a thermal/EPAD terminal).
#[allow(dead_code)]
pub fn classify_pads(pads: &[PadEntry<'_>]) -> ClassifiedPads {
    if pads.is_empty() {
        return ClassifiedPads {
            perimeter_terminals: 0,
            perimeter_pads: 0,
            thermal_terminals: 0,
            thermal_pads: 0,
            total_pads: 0,
        };
    }
    let mut areas: Vec<i128> = pads
        .iter()
        .map(|p| i128::from(p.size_nm[0].abs()) * i128::from(p.size_nm[1].abs()))
        .collect();
    areas.sort_unstable();
    let typical_area = areas.get(areas.len() / 2).copied().unwrap_or(0);

    let (mut min_x, mut max_x) = (pads[0].center_nm[0], pads[0].center_nm[0]);
    let (mut min_y, mut max_y) = (pads[0].center_nm[1], pads[0].center_nm[1]);
    for p in pads.iter().skip(1) {
        min_x = min_x.min(p.center_nm[0]);
        max_x = max_x.max(p.center_nm[0]);
        min_y = min_y.min(p.center_nm[1]);
        max_y = max_y.max(p.center_nm[1]);
    }
    let on_outer_edge = |p: &PadEntry<'_>| -> bool {
        let tol_x = (p.size_nm[0].abs() / 2).max(1_000);
        let tol_y = (p.size_nm[1].abs() / 2).max(1_000);
        (p.center_nm[0] - min_x).abs() <= tol_x
            || (max_x - p.center_nm[0]).abs() <= tol_x
            || (p.center_nm[1] - min_y).abs() <= tol_y
            || (max_y - p.center_nm[1]).abs() <= tol_y
    };

    let mut groups: BTreeMap<&str, Vec<&PadEntry<'_>>> = BTreeMap::new();
    for p in pads {
        groups.entry(p.terminal).or_default().push(p);
    }

    let mut perimeter_terminals = 0usize;
    let mut perimeter_pads = 0usize;
    let mut thermal_terminals = 0usize;
    let mut thermal_pads = 0usize;

    for (terminal, members) in groups {
        let group_area: i128 = members
            .iter()
            .map(|p| i128::from(p.size_nm[0].abs()) * i128::from(p.size_nm[1].abs()))
            .sum();
        let all_interior = members.iter().all(|p| !on_outer_edge(p));
        let is_single_large =
            members.len() == 1 && typical_area > 0 && group_area >= 4 * typical_area;
        let is_segmented_thermal = members.len() >= 2 && all_interior;
        let is_thermal =
            is_thermal_terminal_name(terminal) || is_single_large || is_segmented_thermal;

        if is_thermal {
            thermal_terminals += 1;
            thermal_pads += members.len();
        } else {
            perimeter_terminals += 1;
            perimeter_pads += members.len();
        }
    }

    ClassifiedPads {
        perimeter_terminals,
        perimeter_pads,
        thermal_terminals,
        thermal_pads,
        total_pads: pads.len(),
    }
}

/// Validate that the footprint's perimeter terminal count matches the expected
/// lead count, properly excluding single exposed pads and M×K segmented
/// thermal EPAD arrays sharing a thermal terminal.
#[allow(dead_code)]
pub fn validate_perimeter_pad_count(
    pads: &[PadEntry<'_>],
    expected_perimeter_count: usize,
) -> Result<ClassifiedPads, String> {
    let classified = classify_pads(pads);
    if classified.perimeter_terminals == expected_perimeter_count {
        Ok(classified)
    } else {
        Err(format!(
            "Expected {expected_perimeter_count} perimeter lands, found {} (excluding {} thermal/exposed pad(s) across {} thermal terminal(s); {} total physical lands).",
            classified.perimeter_terminals,
            classified.thermal_pads,
            classified.thermal_terminals,
            classified.total_pads
        ))
    }
}

/// Datasheet thermal-via requirement for an exposed/thermal pad.
#[allow(dead_code)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThermalViaGuidance {
    /// Number of thermal vias specified by the datasheet (0 if count unspecified).
    pub via_count: u32,
    /// Optional finished drill diameter, in nanometres.
    pub drill_nm: Option<i64>,
    /// Optional centre-to-centre via pitch, in nanometres.
    pub pitch_nm: Option<i64>,
    /// Optional datasheet page or figure reference.
    pub reference: String,
}

/// Review finding emitted when a datasheet specifies thermal vias that the
/// footprint does not directly emit.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThermalViaReviewFinding {
    pub required_vias: u32,
    pub emitted_vias: u32,
    pub guidance_note: String,
}

/// Retain datasheet thermal-via requirements as an explicit review finding
/// whenever the footprint does not directly emit all specified thermal vias.
#[allow(dead_code)]
pub fn check_thermal_via_guidance(
    guidance: &ThermalViaGuidance,
    emitted_thermal_vias: u32,
) -> Option<ThermalViaReviewFinding> {
    let specified =
        guidance.via_count > 0 || guidance.drill_nm.is_some() || guidance.pitch_nm.is_some();
    if !specified {
        return None;
    }
    if guidance.via_count > 0 && emitted_thermal_vias >= guidance.via_count {
        return None;
    }
    if guidance.via_count == 0 && emitted_thermal_vias > 0 {
        return None;
    }
    let mut details = Vec::new();
    if let Some(drill) = guidance.drill_nm {
        details.push(format!("drill {} mm", mm(drill)));
    }
    if let Some(pitch) = guidance.pitch_nm {
        details.push(format!("pitch {} mm", mm(pitch)));
    }
    if !guidance.reference.trim().is_empty() {
        details.push(guidance.reference.trim().to_string());
    }
    let detail_text = if details.is_empty() {
        String::new()
    } else {
        format!(" ({})", details.join(", "))
    };
    let count_text = if guidance.via_count > 0 {
        format!("{} thermal via(s)", guidance.via_count)
    } else {
        "thermal vias".into()
    };
    Some(ThermalViaReviewFinding {
        required_vias: guidance.via_count,
        emitted_vias: emitted_thermal_vias,
        guidance_note: format!(
            "Layout guidance (review required): datasheet specifies {count_text} in the exposed pad{detail_text}, but footprint emits {emitted_thermal_vias}; place thermal vias on the PCB per datasheet."
        ),
    })
}

/// Maximum keep-out overhang beyond a module edge (matches `generators/module`: 50 mm).
const MAX_MODULE_KEEPOUT_NM: i64 = 50_000_000;

/// Prompt guidance appended to `param_list` for RF `module` packages so the
/// model explicitly checks for any printed antenna / copper keep-out zone.
pub fn module_keepout_prompt_hint(generator: &str) -> &'static str {
    if generator == "module" {
        "\n- RF module keep-out: if the datasheet specifies an antenna or copper keep-out zone, give keepout_left, keepout_right, keepout_top (or top-level `keepout`: {\"left\", \"right\", \"top\", \"page\", \"scope\"}) as printed with units (e.g. \"15 mm\"); omit when none is printed."
    } else {
        ""
    }
}

/// Optional structured keep-out block accepted alongside `params` on `package-values`
/// for RF `module` packages (zero-float integer/text deserialization).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct KeepoutBlock {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub left: Option<crate::lengths::Shown>,
    #[serde(default)]
    pub right: Option<crate::lengths::Shown>,
    #[serde(default)]
    pub top: Option<crate::lengths::Shown>,
    #[serde(default)]
    pub page: u32,
    #[serde(default)]
    pub scope: String,
}

/// Validate and apply RF module antenna/copper keep-out parameters (`keepout`,
/// `keepout_left`, `keepout_right`, `keepout_top`), returning every positive
/// keep-out dimension `(key, nm)` that must be verified via `value_on_page`
/// together with any explicit keep-out citation page.
pub fn apply_module_keepout(
    generator: &str,
    params: &mut BTreeMap<String, crate::lengths::Param>,
    block: Option<&KeepoutBlock>,
) -> Result<(Vec<(String, i64)>, u32), String> {
    if generator != "module" {
        return Ok((Vec::new(), 0));
    }
    let mut cited_page = 0u32;
    let mut block_active = false;
    if let Some(kb) = block {
        let scope = kb.scope.trim();
        if !scope.is_empty() && !matches!(scope, "all_copper" | "component_side" | "opposite_side")
        {
            return Err(format!(
                "keepout scope \"{scope}\" is invalid; use \"all_copper\", \"component_side\", or \"opposite_side\"."
            ));
        }
        cited_page = kb.page;
        if kb.enabled == Some(false) {
            params.insert("keepout".into(), crate::lengths::Param::Flag(false));
            return Ok((Vec::new(), 0));
        }
        let mut parse_side = |key: &str,
                              raw: Option<&crate::lengths::Shown>|
         -> Result<bool, String> {
            let Some(shown) = raw else {
                return Ok(false);
            };
            let trimmed = shown.0.trim();
            if trimmed.is_empty() {
                return Ok(false);
            }
            let Some(val_nm) = crate::lengths::length_nm(trimmed) else {
                return Err(format!(
                    "{key}: \"{trimmed}\" is not a valid keep-out length as printed (e.g. \"15 mm\")."
                ));
            };
            params.insert(key.into(), crate::lengths::Param::Whole(val_nm));
            Ok(true)
        };
        let mut any_field = false;
        any_field |= parse_side("keepout_left", kb.left.as_ref())?;
        any_field |= parse_side("keepout_right", kb.right.as_ref())?;
        any_field |= parse_side("keepout_top", kb.top.as_ref())?;
        block_active = kb.enabled == Some(true) || any_field;
    }

    let mut checks = Vec::new();
    for key in ["keepout_left", "keepout_right", "keepout_top"] {
        if let Some(&crate::lengths::Param::Whole(val_nm)) = params.get(key) {
            if val_nm < 0 {
                return Err(format!(
                    "{key} cannot be negative ({} mm); give a non-negative printed keep-out dimension.",
                    mm(val_nm)
                ));
            }
            if val_nm > MAX_MODULE_KEEPOUT_NM {
                return Err(format!(
                    "{key} ({} mm) exceeds the 50 mm module keep-out limit.",
                    mm(val_nm)
                ));
            }
            if val_nm > 0 {
                checks.push((key.to_string(), val_nm));
            }
        }
    }

    let antenna_positive = matches!(
        params.get("antenna_length"),
        Some(crate::lengths::Param::Whole(n)) if *n > 0
    );
    if block_active && checks.is_empty() && !antenna_positive {
        let explicit_zero = ["keepout_left", "keepout_right", "keepout_top"]
            .iter()
            .any(|k| matches!(params.get(*k), Some(crate::lengths::Param::Whole(0))));
        if explicit_zero || block.is_some_and(|b| b.enabled == Some(true)) {
            return Err(
                "Degenerate keep-out geometry: give at least one positive keepout_left, keepout_right, keepout_top, or antenna_length dimension.".into(),
            );
        }
    }

    if !checks.is_empty() || block_active {
        params.insert("keepout".into(), crate::lengths::Param::Flag(true));
    }

    Ok((checks, cited_page))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn millimetres_read_and_write_without_floats() {
        assert_eq!(mm(450_000), "0.45");
        assert_eq!(mm(2_000_000), "2");
        assert_eq!(mm(-100_000), "-0.1");
        assert_eq!(mm(1), "0.000001");
        assert_eq!(nm("0.45"), Some(450_000));
        assert_eq!(nm("2"), Some(2_000_000));
        assert_eq!(nm(".5"), Some(500_000));
        assert_eq!(nm("-0.1"), Some(-100_000));
        assert_eq!(nm("0.0000001"), None);
        assert_eq!(nm("abc"), None);
        assert_eq!(nm(""), None);
    }

    #[test]
    fn pad_row_center_validation_catches_drift_and_passes_exact_rows() {
        // Quad package: 56 perimeter pads at ±3.4375 mm (6.875 mm row span) + centred EP.
        let mut exact_quad: Vec<(String, [i64; 2])> = Vec::new();
        for i in 0..14i64 {
            let along = (2 * i - 13) * 200_000;
            exact_quad.push((format!("{}", i + 1), [along, -3_437_500]));
            exact_quad.push((format!("{}", i + 15), [3_437_500, along]));
            exact_quad.push((format!("{}", i + 29), [-along, 3_437_500]));
            exact_quad.push((format!("{}", i + 43), [-3_437_500, -along]));
        }
        exact_quad.push(("EP".into(), [0, 0]));
        let refs: Vec<(&str, [i64; 2])> =
            exact_quad.iter().map(|(k, p)| (k.as_str(), *p)).collect();
        assert!(validate_pad_row_centers(&refs, 6_875_000, RowAxis::Both, 0).is_empty());

        // Unshifted pads at ±3.300 mm (6.600 mm span) fail with -0.1375 mm drift per side.
        let drifted = [
            ("1", [-2_600_000, -3_300_000]),
            ("15", [3_300_000, -2_600_000]),
        ];
        let violations = validate_pad_row_centers(&drifted, 6_875_000, RowAxis::Both, 0);
        assert_eq!(violations.len(), 2);
        assert_eq!(violations[0].drift_nm, -137_500);
        assert!(violations[0].message.contains("6.875 mm"));

        // Dual-row package: 8 pads at ±2.700 mm (5.400 mm span) pass, ±2.5825 mm fail.
        let dual_exact = [
            ("1", [-1_905_000, -2_700_000]),
            ("4", [1_905_000, -2_700_000]),
            ("5", [1_905_000, 2_700_000]),
            ("8", [-1_905_000, 2_700_000]),
        ];
        assert!(validate_pad_row_centers(&dual_exact, 5_400_000, RowAxis::Y, 0).is_empty());
        let dual_drifted = [("1", [-1_905_000, -2_582_500])];
        let dual_violations = validate_pad_row_centers(&dual_drifted, 5_400_000, RowAxis::Y, 0);
        assert_eq!(dual_violations.len(), 1);
        assert_eq!(dual_violations[0].drift_nm, -117_500);
    }

    #[test]
    fn tolerance_and_courtyard_validators_flag_both_ends_and_undersized_envelopes() {
        let mut bounds = BTreeMap::new();
        bounds.insert(
            "body_length".into(),
            crate::lengths::Bounds {
                min: Some(9_020_000),
                nom: None,
                max: Some(10_160_000),
            },
        );
        bounds.insert(
            "body_height".into(),
            crate::lengths::Bounds {
                min: None,
                nom: Some(1_170_000),
                max: Some(5_080_000),
            },
        );
        bounds.insert(
            "standoff".into(),
            crate::lengths::Bounds {
                min: Some(510_000),
                nom: None,
                max: None,
            },
        );

        // Violation case: 0.500 mm standoff < 0.51 mm min, 5.20 mm height > 5.08 mm max.
        let mut bad = BTreeMap::new();
        bad.insert("body_length".into(), 9_270_000);
        bad.insert("body_height".into(), 5_200_000);
        bad.insert("standoff".into(), 500_000);
        let violations = validate_tolerance_bounds(&bad, &bounds);
        assert_eq!(violations.len(), 2);
        assert!(violations.iter().any(|v| {
            v.key == "standoff"
                && v.kind == BoundKind::BelowMin
                && v.message.contains("0.5 mm < 0.51 mm min")
        }));
        assert!(violations.iter().any(|v| {
            v.key == "body_height"
                && v.kind == BoundKind::AboveMax
                && v.message.contains("5.2 mm > 5.08 mm max")
        }));

        // Compliant model passes both ends.
        let mut good = BTreeMap::new();
        good.insert("body_length".into(), 9_590_000);
        good.insert("body_height".into(), 3_810_000);
        good.insert("standoff".into(), 510_000);
        assert!(validate_tolerance_bounds(&good, &bounds).is_empty());

        // Courtyard 9.80 mm < 10.16 mm max body is flagged; 10.70 mm passes.
        let bad_cy =
            validate_courtyard_against_max_body([9_800_000, 9_600_000], [10_160_000, 6_600_000], 0);
        assert_eq!(bad_cy.len(), 1);
        assert_eq!(bad_cy[0].kind, BoundKind::CourtyardUnderMaxBody);
        assert!(bad_cy[0].message.contains("9.8 mm < 10.16 mm"));
        assert!(
            validate_courtyard_against_max_body(
                [10_700_000, 9_600_000],
                [10_160_000, 6_600_000],
                250_000
            )
            .is_empty()
        );

        // Max height clearance envelope check: nominal-only 1.17 mm < 1.45 mm max is flagged.
        let bad_z = validate_envelope_max_height(1_170_000, None, 1_450_000);
        assert!(bad_z.is_some_and(|v| {
            v.kind == BoundKind::HeightUnderMaxEnvelope && v.message.contains("1.17 mm < 1.45 mm")
        }));
        // Separate max clearance envelope passes when nominal matches 3D model and max >= printed max.
        assert!(validate_envelope_max_height(1_000_000, Some(1_200_000), 1_200_000).is_none());
        assert!(validate_envelope_max_height(1_630_000, Some(1_750_000), 1_750_000).is_none());
        assert!(validate_envelope_max_height(1_450_000, None, 1_450_000).is_none());
        // Undersized max clearance envelope (below printed max or below nominal) is flagged.
        let bad_max_z = validate_envelope_max_height(1_000_000, Some(1_100_000), 1_200_000);
        assert!(bad_max_z.is_some_and(|v| {
            v.kind == BoundKind::HeightUnderMaxEnvelope
                && v.key == "max_envelope_z"
                && v.message.contains("1.1 mm < 1.2 mm")
        }));
        let below_nom = validate_envelope_max_height(1_000_000, Some(950_000), 1_200_000);
        assert!(below_nom.is_some_and(|v| {
            v.kind == BoundKind::HeightUnderMaxEnvelope
                && v.key == "max_envelope_z"
                && v.message.contains("0.95 mm < 1 mm")
        }));
    }

    #[test]
    fn segmented_thermal_epad_array_does_not_trigger_perimeter_pad_count_mismatch()
    -> Result<(), String> {
        // Generic fixture: 40 perimeter leads (14 left, 14 right, 12 bottom) +
        // 3x3 (9-pad) segmented interior thermal array all sharing terminal "41" = 49 total pads.
        let mut keys = Vec::new();
        let mut entries: Vec<(String, String, [i64; 2], [i64; 2])> = Vec::new();
        for i in 0..14i64 {
            let y = 5_260_000 - i * 1_270_000;
            entries.push((
                format!("{}", i + 1),
                format!("{}", i + 1),
                [-8_750_000, y],
                [1_500_000, 900_000],
            ));
            entries.push((
                format!("{}", 40 - i),
                format!("{}", 40 - i),
                [8_750_000, y],
                [1_500_000, 900_000],
            ));
        }
        for i in 0..12i64 {
            let x = -6_985_000 + i * 1_270_000;
            entries.push((
                format!("{}", 15 + i),
                format!("{}", 15 + i),
                [x, -12_500_000],
                [900_000, 1_500_000],
            ));
        }
        // 3x3 interior segmented thermal pad array sharing terminal "41".
        for row in 0..3i64 {
            for col in 0..3i64 {
                let idx = row * 3 + col + 1;
                let key = if idx == 1 {
                    "41".into()
                } else {
                    format!("41:{idx}")
                };
                entries.push((
                    key,
                    "41".into(),
                    [-2_900_000 + col * 1_400_000, -3_860_000 + row * 1_400_000],
                    [900_000, 900_000],
                ));
            }
        }
        keys.extend(entries);
        let pad_entries: Vec<PadEntry<'_>> = keys
            .iter()
            .map(|(k, t, c, s)| PadEntry {
                key: k.as_str(),
                terminal: t.as_str(),
                center_nm: *c,
                size_nm: *s,
            })
            .collect();

        assert_eq!(pad_entries.len(), 49);
        let classified = validate_perimeter_pad_count(&pad_entries, 40)?;
        assert_eq!(classified.perimeter_terminals, 40);
        assert_eq!(classified.thermal_terminals, 1);
        assert_eq!(classified.thermal_pads, 9);
        assert_eq!(classified.total_pads, 49);

        // Genuine mismatch is still caught cleanly.
        let mismatch = validate_perimeter_pad_count(&pad_entries, 38)
            .err()
            .unwrap_or_default();
        assert!(
            mismatch.contains("Expected 38 perimeter lands, found 40"),
            "{mismatch}"
        );
        Ok(())
    }

    #[test]
    fn thermal_via_guidance_surfaces_review_finding_when_vias_not_emitted() {
        let guidance = ThermalViaGuidance {
            via_count: 12,
            drill_nm: Some(300_000),
            pitch_nm: Some(1_200_000),
            reference: "p45".into(),
        };
        let finding = check_thermal_via_guidance(&guidance, 0);
        assert!(finding.is_some_and(|f| {
            f.required_vias == 12
                && f.emitted_vias == 0
                && f.guidance_note.contains("12 thermal via(s)")
                && f.guidance_note.contains("drill 0.3 mm")
                && f.guidance_note.contains("pitch 1.2 mm")
                && f.guidance_note.contains("p45")
        }));
        // When all 12 vias are emitted in the footprint, no missing-via review finding is needed.
        assert!(check_thermal_via_guidance(&guidance, 12).is_none());
    }

    #[test]
    fn e1_module_keepout_block_validation_and_negative_controls() -> Result<(), String> {
        // Positive: structured KeepoutBlock sets keepout=true and returns all positive checks + cited page.
        let mut params = BTreeMap::new();
        let kb = KeepoutBlock {
            enabled: Some(true),
            left: Some(crate::lengths::Shown("15 mm".into())),
            right: Some(crate::lengths::Shown("15 mm".into())),
            top: Some(crate::lengths::Shown("10 mm".into())),
            page: 10,
            scope: "all_copper".into(),
        };
        let (checks, page) = apply_module_keepout("module", &mut params, Some(&kb))?;
        assert_eq!(page, 10);
        assert_eq!(
            params.get("keepout"),
            Some(&crate::lengths::Param::Flag(true))
        );
        assert_eq!(
            checks,
            alloc::vec![
                ("keepout_left".into(), 15_000_000),
                ("keepout_right".into(), 15_000_000),
                ("keepout_top".into(), 10_000_000),
            ]
        );

        // Negative controls: invalid scope, negative extent, and degenerate zero-only block are refused.
        let mut bad_scope_params = BTreeMap::new();
        let bad_scope = KeepoutBlock {
            scope: "top_silk".into(),
            ..Default::default()
        };
        assert!(apply_module_keepout("module", &mut bad_scope_params, Some(&bad_scope)).is_err());

        let mut bad_zero_params = BTreeMap::new();
        let bad_zero = KeepoutBlock {
            enabled: Some(true),
            left: Some(crate::lengths::Shown("0 mm".into())),
            ..Default::default()
        };
        assert!(apply_module_keepout("module", &mut bad_zero_params, Some(&bad_zero)).is_err());

        let mut bad_neg_params = BTreeMap::new();
        bad_neg_params.insert(
            "keepout_top".into(),
            crate::lengths::Param::Whole(-1_000_000),
        );
        assert!(apply_module_keepout("module", &mut bad_neg_params, None).is_err());
        Ok(())
    }
}
