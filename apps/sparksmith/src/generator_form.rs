//! The one generator form (slice D1): every generator's parameters, built
//! from its description (`library.generators`) alone. Each parameter's
//! type gives its control and range (lengths in mm, angles in degrees,
//! counts, choices, switches, text, quantities and lists), its group a
//! section, its project setting a hint; the rules are listed in the
//! module's words, and a value the module would refuse is marked on its own
//! field (the core's `library::generated::complete` check, which runs no
//! module). A preset fills every value; an edited value keeps the rest.
//!
//! The form shows what the module marks primary up front and the rest in a
//! folded `Advanced geometry` section, which opens by itself when the
//! module refuses a value in it; a parameter that does not apply to the
//! values set (its `visible_when`) is not shown. A whole number has `−`
//! and `+` that take its step, and a parameter with standard values offers
//! them as chips. A parameter the module derives from others (its
//! `derived_from`) follows them: when one changes, the module's
//! suggestions (`derive-params`, off the UI thread) fill every such value
//! the person has not set by hand, marked `Auto`; one set by hand is
//! pinned until its `↺ Auto` lets it follow again.
//!
//! The form also says where the part stands in the project, as
//! `library.generate` would decide it (G15): not yet made, held (nothing
//! changes), made by an older version (making it again makes its next
//! revision; placed instances keep theirs until the update is applied), or
//! made by a newer version (refused: never downgraded). No family has code
//! of its own here.
use crate::generators::{MakeRequest, Offer};
use crate::kit;
use egui::{Response, Ui};
use sparksmith_automation::session::generators::v1;
use sparksmith_core::library::generated::{GeneratorParams, ParamProblem, ParamValue, Standing};
use std::collections::{BTreeMap, BTreeSet};

/// nm in one mm.
const NM_PER_MM: f64 = 1e6;
/// Millidegrees in one degree.
const MDEG_PER_DEG: f64 = 1e3;
/// Items a list parameter's text takes at most.
const MAX_LIST_TEXT: usize = 2048;

/// The values being edited for one generator.
#[derive(Clone, Debug, PartialEq)]
pub struct Values {
    /// The generator's id.
    pub generator: String,
    /// The preset the values started from, while none was edited away
    /// from it.
    pub preset: Option<String>,
    /// Every value the person set or the preset gave (the rest are the
    /// module's defaults and the project's settings).
    pub params: GeneratorParams,
    /// List parameters as typed, until they read.
    texts: BTreeMap<String, String>,
    /// Parameters set by hand: the module's suggestions leave them as
    /// they are. Empty when a preset is chosen.
    pub pinned: BTreeSet<String>,
    /// Open the advanced section when the form is next drawn (a refusal
    /// of a value in it, or a test that reads every field).
    pub reveal_advanced: bool,
}

impl Values {
    /// The values of `preset` of `offer` (its defaults without one).
    pub fn of(offer: &Offer, preset: Option<&str>) -> Self {
        let params = preset
            .and_then(|key| offer.preset(key))
            .map(|p| {
                p.params
                    .iter()
                    .map(|(k, v)| (k.clone(), ParamValue::from_wire(v)))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            generator: offer.description.id.clone(),
            preset: preset
                .filter(|k| offer.preset(k).is_some())
                .map(str::to_owned),
            params,
            texts: BTreeMap::new(),
            pinned: BTreeSet::new(),
            reveal_advanced: false,
        }
    }

    /// The values `request` asks for.
    pub fn of_request(offer: &Offer, request: &MakeRequest) -> Self {
        let mut values = Self::of(offer, request.preset.as_deref());
        values.params = request.given(offer);
        if !request.params.is_empty()
            && let Some(preset) = values.preset.as_deref().and_then(|k| offer.preset(k))
            && !same_as(&values.params, preset)
        {
            values.preset = None;
        }
        values
    }

    /// Take the module's `suggested` values for every parameter not set by
    /// hand; whether any value changed. The preset is kept only while the
    /// values are still its own.
    pub fn apply_suggested(&mut self, offer: &Offer, suggested: &GeneratorParams) -> bool {
        let mut changed = false;
        for (key, value) in suggested {
            if self.pinned.contains(key) || self.params.get(key) == Some(value) {
                continue;
            }
            self.params.insert(key.clone(), value.clone());
            self.texts.remove(key);
            changed = true;
        }
        if changed {
            self.preset = self
                .preset
                .take()
                .filter(|k| offer.preset(k).is_some_and(|p| same_as(&self.params, p)));
        }
        changed
    }

    /// The values of the parameters others are derived from, by key: a
    /// suggestion made at these values still applies while they hold.
    pub fn drivers(&self, offer: &Offer) -> GeneratorParams {
        let keys = drivers(offer);
        let complete = complete(self, offer);
        complete
            .into_iter()
            .filter(|(k, _)| keys.contains(k))
            .map(|(k, v)| (k, ParamValue::from_wire(&v)))
            .collect()
    }

    /// The request that makes these values, named `name`.
    pub fn request(&self, name: Option<String>) -> MakeRequest {
        MakeRequest {
            generator: self.generator.clone(),
            preset: None,
            params: self.params.clone(),
            name,
            values: Vec::new(),
        }
    }
}

fn same_as(params: &GeneratorParams, preset: &v1::Preset) -> bool {
    params.len() == preset.params.len()
        && params
            .iter()
            .all(|(k, v)| preset.params.get(k) == Some(&v.wire()))
}

/// The keys other parameters are derived from.
pub fn drivers(offer: &Offer) -> BTreeSet<String> {
    offer
        .summary
        .params
        .iter()
        .flat_map(|p| p.derived_from.iter().cloned())
        .collect()
}

/// Every parameter's value now, in wire form: the value set, else its
/// default.
fn complete(values: &Values, offer: &Offer) -> v1::Params {
    offer
        .summary
        .params
        .iter()
        .map(|p| (p.key.clone(), current(values, p).wire()))
        .collect()
}

/// The parameters the form shows at `values`, primary then advanced, in
/// the module's order: those whose `visible_when` holds.
pub fn form_params<'a>(
    offer: &'a Offer,
    values: &Values,
) -> (Vec<&'a v1::Param>, Vec<&'a v1::Param>) {
    let complete = complete(values, offer);
    offer
        .summary
        .params
        .iter()
        .filter(|p| p.visible(&complete))
        .partition(|p| p.tier == v1::ParamTier::Primary)
}

/// A problem in the person's words: the module's message after the label
/// of the field it names (never the parameter's key), with any quoted key
/// of the generator's parameters read as its label.
pub fn problem_text(offer: &Offer, problem: &ParamProblem) -> String {
    let mut message = problem.message.clone();
    for param in &offer.summary.params {
        message = message.replace(&format!("\"{}\"", param.key), &format!("“{}”", param.label));
    }
    match problem
        .field
        .as_deref()
        .and_then(|f| offer.summary.params.iter().find(|p| p.key == f))
    {
        Some(param) => format!("{}: {message}", param.label),
        None => message,
    }
}

/// A length in mm as a quick pick shows it: at least two decimals
/// (`1.27`, `2.00`), integers only.
pub fn mm_label(nm: i64) -> String {
    let sign = if nm < 0 { "-" } else { "" };
    let abs = nm.unsigned_abs();
    let mut digits = format!("{:06}", abs % 1_000_000);
    while digits.len() > 2 && digits.ends_with('0') {
        digits.pop();
    }
    format!("{sign}{}.{digits}", abs / 1_000_000)
}

/// What a parameter holds now: the value set, else its default.
fn current(values: &Values, param: &v1::Param) -> ParamValue {
    values
        .params
        .get(&param.key)
        .cloned()
        .unwrap_or_else(|| ParamValue::from_wire(&param.default))
}

/// A whole-number value as the control shows it, and back.
fn shown(value: i64, scale: f64) -> f64 {
    value as f64 / scale
}

fn stored(value: f64, scale: f64) -> Option<i64> {
    let v = (value * scale).round();
    (v.is_finite() && v.abs() < 9.0e15).then_some(v as i64)
}

/// A number control of `param` in `unit` at `scale` per unit over
/// `min..=max` (whole stored numbers).
fn number(
    ui: &mut Ui,
    param: &v1::Param,
    value: i64,
    unit: &str,
    scale: f64,
    (min, max): (i64, i64),
) -> (Option<i64>, Response, Option<String>) {
    let mut shown_value = shown(value, scale);
    let range = shown(min, scale)..=shown(max, scale);
    let input = kit::row(ui, &param.label, |ui| {
        kit::number_input(ui, &param.key, &mut shown_value, unit, range)
    });
    let changed = input
        .changed
        .then(|| stored(shown_value, scale))
        .flatten()
        .filter(|v| *v != value);
    (changed, input.response, input.invalid)
}

/// A list value of `of` as text: items separated by commas, lengths in mm
/// and angles in degrees with their unit, as the single-value fields show
/// them (and as [`read_list`] reads them back).
fn list_text(of: &v1::ParamType, value: &ParamValue) -> String {
    match value {
        ParamValue::List(items) => items
            .iter()
            .map(|item| match (of, item) {
                (v1::ParamType::Length { .. }, ParamValue::Int(v)) => {
                    format!("{} mm", kit::number_text(shown(*v, NM_PER_MM)))
                }
                (v1::ParamType::Angle { .. }, ParamValue::Int(v)) => {
                    format!("{}°", kit::number_text(shown(*v, MDEG_PER_DEG)))
                }
                (_, ParamValue::Int(v)) => v.to_string(),
                (_, ParamValue::Bool(v)) => v.to_string(),
                (_, ParamValue::Text(v)) => v.clone(),
                (_, ParamValue::List(_)) => String::new(),
            })
            .collect::<Vec<_>>()
            .join(", "),
        _ => String::new(),
    }
}

/// `text` as a list of `of`, when every item reads.
fn read_list(of: &v1::ParamType, text: &str) -> Option<ParamValue> {
    let items = text
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|item| match of {
            v1::ParamType::Length { .. } => kit::parse_number(item, "mm")
                .and_then(|mm| stored(mm, NM_PER_MM))
                .map(ParamValue::Int),
            v1::ParamType::Angle { .. } => kit::parse_number(item, "°")
                .and_then(|deg| stored(deg, MDEG_PER_DEG))
                .map(ParamValue::Int),
            v1::ParamType::Count { .. } => item.parse().ok().map(ParamValue::Int),
            v1::ParamType::Bool => item.parse().ok().map(ParamValue::Bool),
            _ => Some(ParamValue::Text(item.to_owned())),
        })
        .collect::<Option<Vec<_>>>()?;
    Some(ParamValue::List(items))
}

/// One parameter's row; the new value when it was edited, and the field's
/// response with why its text is invalid.
fn param_row(
    ui: &mut Ui,
    values: &mut Values,
    param: &v1::Param,
) -> (Option<ParamValue>, Option<Response>, Option<String>) {
    let value = current(values, param);
    let int = match value {
        ParamValue::Int(v) => v,
        _ => 0,
    };
    match &param.ty {
        v1::ParamType::Length { min_nm, max_nm, .. } => {
            let (new, response, invalid) =
                number(ui, param, int, "mm", NM_PER_MM, (*min_nm, *max_nm));
            (new.map(ParamValue::Int), Some(response), invalid)
        }
        v1::ParamType::Angle { min_mdeg, max_mdeg } => {
            let (new, response, invalid) =
                number(ui, param, int, "°", MDEG_PER_DEG, (*min_mdeg, *max_mdeg));
            (new.map(ParamValue::Int), Some(response), invalid)
        }
        v1::ParamType::Count { min, max, step } => {
            let (new, input) = kit::row(ui, &param.label, |ui| {
                kit::stepper(ui, &param.key, int, *min, *max, step.unwrap_or(1))
            });
            (
                new.map(ParamValue::Int),
                Some(input.response),
                input.invalid,
            )
        }
        v1::ParamType::Enum { choices } => {
            let mut chosen = match &value {
                ParamValue::Text(key) => key.clone(),
                _ => String::new(),
            };
            let options: Vec<(String, String)> = choices
                .iter()
                .map(|c| (c.key.clone(), c.label.clone()))
                .collect();
            let changed = kit::choice_row(ui, &param.label, &mut chosen, &options);
            (changed.then_some(ParamValue::Text(chosen)), None, None)
        }
        v1::ParamType::Bool => {
            let mut on = matches!(value, ParamValue::Bool(true));
            let changed = kit::check_row(ui, &param.label, &mut on);
            (changed.then_some(ParamValue::Bool(on)), None, None)
        }
        v1::ParamType::Text { max_chars } => {
            let mut text = match &value {
                ParamValue::Text(t) => t.clone(),
                _ => String::new(),
            };
            let before = text.clone();
            let too_long = text.chars().count() > *max_chars as usize;
            let response = kit::checked_text_row(ui, &param.label, &mut text, "", too_long);
            let changed = text != before && text.chars().count() <= *max_chars as usize;
            (
                changed.then_some(ParamValue::Text(text)),
                Some(response),
                too_long.then(|| format!("At most {max_chars} characters")),
            )
        }
        v1::ParamType::Quantity { unit, .. } => {
            let mut text = match &value {
                ParamValue::Text(t) => t.clone(),
                _ => String::new(),
            };
            let before = text.clone();
            let response = kit::checked_text_row(ui, &param.label, &mut text, unit.as_str(), false);
            (
                (text != before).then(|| ParamValue::Text(text.trim().to_owned())),
                Some(response),
                None,
            )
        }
        v1::ParamType::List { of, max_len } => {
            let mut text = values
                .texts
                .get(&param.key)
                .cloned()
                .unwrap_or_else(|| list_text(of, &value));
            let before = text.clone();
            let read = read_list(of, &text);
            let too_many =
                matches!(&read, Some(ParamValue::List(items)) if items.len() > *max_len as usize);
            let invalid = read.is_none() || too_many || text.len() > MAX_LIST_TEXT;
            let response = kit::checked_text_row(
                ui,
                &param.label,
                &mut text,
                "items, separated by commas",
                invalid,
            );
            let mut new = None;
            if text != before {
                if let Some(list) = read_list(of, &text)
                    .filter(|l| !matches!(l, ParamValue::List(i) if i.len() > *max_len as usize))
                    .filter(|_| text.len() <= MAX_LIST_TEXT)
                {
                    new = Some(list);
                }
                values.texts.insert(param.key.clone(), text);
            }
            let why = invalid.then(|| {
                if too_many {
                    format!("At most {max_len} items")
                } else {
                    "Separate the items with commas".to_owned()
                }
            });
            (new, Some(response), why)
        }
    }
}

/// The quick picks of a whole-number parameter under its field; the one
/// clicked.
fn quick_row(ui: &mut Ui, param: &v1::Param, value: &ParamValue) -> Option<ParamValue> {
    let picks: Vec<(String, bool)> = param
        .quick_values
        .iter()
        .map(|v| {
            let label = match (&param.ty, v) {
                (v1::ParamType::Length { .. }, v1::ParamValue::Int(nm)) => mm_label(*nm),
                (v1::ParamType::Angle { .. }, v1::ParamValue::Int(mdeg)) => {
                    format!("{}°", kit::number_text(shown(*mdeg, MDEG_PER_DEG)))
                }
                (_, v1::ParamValue::Int(n)) => n.to_string(),
                (_, v1::ParamValue::Bool(b)) => b.to_string(),
                (_, v1::ParamValue::Text(t)) => t.clone(),
                (_, v1::ParamValue::List(_)) => String::new(),
            };
            (label, &ParamValue::from_wire(v) == value)
        })
        .collect();
    if picks.is_empty() {
        return None;
    }
    let unit = match param.ty {
        v1::ParamType::Length { .. } => " mm",
        _ => "",
    };
    let clicked = kit::row(ui, "", |ui| {
        ui.horizontal(|ui| {
            let clicked = kit::quick_picks(ui, &picks);
            if !unit.is_empty() {
                kit::note_line(ui, unit.trim());
            }
            clicked
        })
        .inner
    })?;
    param.quick_values.get(clicked).map(ParamValue::from_wire)
}

/// One parameter: its row, its quick picks, its `Auto` tag, its problem
/// and its hint. Whether its value changed.
fn param_block(
    ui: &mut Ui,
    offer: &Offer,
    values: &mut Values,
    param: &v1::Param,
    problems: &[ParamProblem],
    edited: &mut Edited,
) {
    let (mut new, response, invalid) = param_row(ui, values, param);
    if new.is_none() {
        new = quick_row(ui, param, &current(values, param));
    }
    if !param.derived_from.is_empty() {
        let pinned = values.pinned.contains(&param.key);
        let follows = param
            .derived_from
            .iter()
            .map(|k| {
                offer
                    .summary
                    .params
                    .iter()
                    .find(|p| &p.key == k)
                    .map_or(k.as_str(), |p| p.label.as_str())
            })
            .collect::<Vec<_>>()
            .join(", ");
        let reset = kit::row(ui, "", |ui| kit::auto_tag(ui, pinned, &follows));
        if reset {
            values.pinned.remove(&param.key);
            edited.derive = true;
        }
    }
    if let Some(new) = new {
        values.params.insert(param.key.clone(), new);
        values.pinned.insert(param.key.clone());
        values.preset = values
            .preset
            .take()
            .filter(|k| offer.preset(k).is_some_and(|p| same_as(&values.params, p)));
        edited.changed = true;
        if drivers(offer).contains(&param.key) {
            edited.derive = true;
        }
    }
    let problem = invalid.or_else(|| {
        problems
            .iter()
            .find(|p| p.field.as_deref() == Some(param.key.as_str()))
            .map(|p| {
                problem_text(
                    offer,
                    &ParamProblem {
                        field: None,
                        message: p.message.clone(),
                    },
                )
            })
    });
    match (&response, &problem) {
        // The module's sentence names values: read whole.
        (Some(response), Some(message)) => {
            kit::field_error_wrapped(ui, response, message, true);
        }
        (None, Some(message)) => {
            kit::refusal_wrapped(ui, message);
        }
        _ => {}
    }
    if let Some(setting) = &param.context
        && !values.params.contains_key(&param.key)
    {
        kit::hint(
            ui,
            "From the project's settings",
            &format!("Filled from {setting} when the part is made"),
        );
    } else if let Some(help) = &param.help {
        kit::hint(ui, help, help);
    }
}

/// What the form did this frame.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Edited {
    /// A value or the preset changed.
    pub changed: bool,
    /// A value others are derived from changed, or a derived one was let
    /// follow again: ask the module for its suggestions.
    pub derive: bool,
}

/// The preset row, then every parameter grouped as the module groups
/// them, each problem of `problems` under its field, and the rules.
pub fn rows(ui: &mut Ui, offer: &Offer, values: &mut Values, problems: &[ParamProblem]) -> Edited {
    let mut edited = Edited::default();
    let mut preset = values.preset.clone();
    let mut options: Vec<(Option<String>, String)> = vec![(None, "Custom values".to_owned())];
    options.extend(
        offer
            .summary
            .presets
            .iter()
            .map(|p| (Some(p.key.clone()), p.name.clone())),
    );
    if kit::choice_row(ui, "Preset", &mut preset, &options) {
        if preset.is_some() {
            *values = Values::of(offer, preset.as_deref());
        } else {
            values.preset = None;
        }
        edited.changed = true;
    }
    if let Some(p) = values.preset.as_deref().and_then(|k| offer.preset(k)) {
        kit::hint(ui, &basis_line(p), &p.description);
    }
    let (primary, advanced) = form_params(offer, values);
    for param in &primary {
        param_block(ui, offer, values, param, problems, &mut edited);
    }
    // Problems of fields not shown (their condition does not hold), by
    // label, so none is lost.
    for problem in problems.iter().filter(|p| {
        p.field
            .as_deref()
            .is_none_or(|f| !primary.iter().chain(advanced.iter()).any(|q| q.key == f))
    }) {
        kit::refusal_wrapped(ui, &problem_text(offer, problem));
    }
    if !advanced.is_empty() {
        let section = ("generator-advanced", offer.description.id.as_str());
        // A refusal of an advanced value opens the section, once per new
        // refusal, so the field the module names is in view.
        let refused: Vec<String> = advanced
            .iter()
            .filter(|p| {
                problems
                    .iter()
                    .any(|q| q.field.as_deref() == Some(p.key.as_str()))
            })
            .map(|p| p.key.clone())
            .collect();
        let seen = egui::Id::unique(("generator-advanced-refused", offer.description.id.as_str()));
        let before = ui
            .data(|d| d.get_temp::<Vec<String>>(seen))
            .unwrap_or_default();
        if refused != before {
            values.reveal_advanced |= !refused.is_empty();
            ui.data_mut(|d| d.insert_temp(seen, refused));
        }
        if std::mem::take(&mut values.reveal_advanced) {
            kit::open_section(ui, section);
        }
        kit::section(
            ui,
            section,
            "Advanced geometry",
            false,
            Some(advanced.len()),
            |ui| {
                // Groups in the order the module first names them.
                let mut groups: Vec<Option<&str>> = Vec::new();
                for param in &advanced {
                    let group = param.group.as_deref();
                    if !groups.contains(&group) {
                        groups.push(group);
                    }
                }
                let titled = groups.len() > 1;
                for group in groups {
                    let mut add = |ui: &mut Ui| {
                        for param in advanced.iter().filter(|p| p.group.as_deref() == group) {
                            param_block(ui, offer, values, param, problems, &mut edited);
                        }
                    };
                    if titled {
                        let title = group.map_or_else(|| "Values".to_owned(), capitalised);
                        kit::section(
                            ui,
                            ("generator-group", &offer.description.id, group),
                            &title,
                            true,
                            None,
                            add,
                        );
                    } else {
                        add(ui);
                    }
                }
            },
        );
    }
    if !offer.summary.rules.is_empty() {
        kit::section(
            ui,
            ("generator-rules", &offer.description.id),
            "Rules",
            false,
            Some(offer.summary.rules.len()),
            |ui| {
                for rule in &offer.summary.rules {
                    kit::hint(ui, rule, rule);
                }
            },
        );
    }
    edited
}

/// How a preset's values are sourced, in one line.
pub fn basis_line(preset: &v1::Preset) -> String {
    let source = match &preset.citation {
        Some(c) => {
            let mut text = c.document.clone();
            if let Some(revision) = &c.revision {
                text.push_str(&format!(" rev. {revision}"));
            }
            if let Some(page) = c.page {
                text.push_str(&format!(" p. {page}"));
            }
            text
        }
        None => String::new(),
    };
    match (preset.basis, source.is_empty()) {
        (v1::Basis::Cited, false) => format!("Values cited from {source}"),
        (v1::Basis::CitedUnverified, false) => {
            format!("Values cited from {source} (unverified)")
        }
        (v1::Basis::Estimated, false) => format!("Estimated values; see {source}"),
        _ => "Estimated values".to_owned(),
    }
}

fn capitalised(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Where the part stands, in one line (the G15 rule as it applies), and
/// whether the primary can act.
pub fn standing_line(standing: &Standing, name: &str) -> (String, bool) {
    match standing {
        Standing::New => ("Not yet in this project".to_owned(), true),
        Standing::Held { root, version } => (
            format!(
                "{name} is in this project ({}, version {version}): nothing changes",
                root.revision
            ),
            true,
        ),
        Standing::Update {
            root,
            made_by,
            version,
        } => (
            format!(
                "Version {made_by} made it ({}); version {version} makes its next revision. Placed parts keep theirs until you update them.",
                root.revision
            ),
            true,
        ),
        Standing::Newer { .. } | Standing::Invalid { .. } => (
            sparksmith_core::catalog::generic::generators::refusal_of(standing).unwrap_or_default(),
            false,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_automation::session::generators::GeneratorSummary;

    fn offer() -> Offer {
        let length = |key: &str, label: &str| v1::Param {
            key: key.into(),
            label: label.into(),
            ty: v1::ParamType::Length {
                min_nm: 100_000,
                max_nm: 10_000_000,
                step_nm: None,
            },
            default: v1::ParamValue::Int(2_540_000),
            ..v1::Param::BLANK
        };
        let style = v1::Param {
            key: "style".into(),
            label: "Style".into(),
            ty: v1::ParamType::Enum {
                choices: ["pin", "smd"]
                    .map(|k| v1::Choice {
                        key: k.into(),
                        label: k.into(),
                    })
                    .to_vec(),
            },
            default: v1::ParamValue::Text("pin".into()),
            ..v1::Param::BLANK
        };
        let params = vec![
            style,
            v1::Param {
                quick_values: vec![
                    v1::ParamValue::Int(1_270_000),
                    v1::ParamValue::Int(2_000_000),
                ],
                ..length("pitch", "Pitch")
            },
            v1::Param {
                derived_from: vec!["pitch".into()],
                tier: v1::ParamTier::Advanced,
                ..length("row_pitch", "Row pitch")
            },
            v1::Param {
                visible_when: Some(v1::VisibleWhen::Equals {
                    param: "style".into(),
                    values: vec![v1::ParamValue::Text("smd".into())],
                }),
                derived_from: vec!["pitch".into()],
                tier: v1::ParamTier::Advanced,
                ..length("land_span", "Land span")
            },
        ];
        let description = v1::Description {
            abi: v1::ABI,
            id: "fixture".into(),
            version: 1,
            title: "Fixture".into(),
            licence: "MIT OR Apache-2.0".into(),
            deterministic: true,
            capabilities: vec![v1::Capability {
                name: v1::GENERATE_PART.into(),
                effect: v1::Effect::None,
                title: None,
                params,
                rules: Vec::new(),
                presets: Vec::new(),
                part: Some(v1::PartOffer {
                    families: Vec::new(),
                    scopes: vec![v1::Scope::Package],
                    grammar: Vec::new(),
                    instance_fields: Vec::new(),
                }),
            }],
            needs: Vec::new(),
        };
        let summary = GeneratorSummary::of(&description);
        Offer {
            name: "fixture".into(),
            description: summary.description(),
            summary,
        }
    }

    #[test]
    fn a_stepper_steps_to_multiples_of_its_step_within_range() {
        assert_eq!(kit::stepped(8, 4, 64, 4, true), Some(12));
        assert_eq!(kit::stepped(8, 4, 64, 4, false), Some(4));
        assert_eq!(
            kit::stepped(9, 4, 64, 4, true),
            Some(12),
            "off step rounds up"
        );
        assert_eq!(kit::stepped(9, 4, 64, 4, false), Some(8), "and down");
        assert_eq!(kit::stepped(4, 4, 64, 4, false), None, "at the minimum");
        assert_eq!(kit::stepped(64, 4, 64, 4, true), None, "at the maximum");
        assert_eq!(kit::stepped(62, 2, 63, 4, true), Some(63), "clamped");
        assert_eq!(
            kit::stepped(3, 1, 9, 0, true),
            Some(4),
            "a step under 1 is 1"
        );
    }

    #[test]
    fn quick_picks_read_in_mm_with_two_decimals() {
        assert_eq!(mm_label(1_270_000), "1.27");
        assert_eq!(mm_label(2_000_000), "2.00");
        assert_eq!(mm_label(650_000), "0.65");
        assert_eq!(mm_label(1_234_500), "1.2345");
        assert_eq!(mm_label(-500_000), "-0.50");
    }

    #[test]
    fn problems_name_fields_by_label_never_by_key() {
        let offer = offer();
        let problem = ParamProblem {
            field: Some("row_pitch".into()),
            message: "It must exceed \"pitch\".".into(),
        };
        assert_eq!(
            problem_text(&offer, &problem),
            "Row pitch: It must exceed “Pitch”."
        );
        let general = ParamProblem {
            field: None,
            message: "Too many pins.".into(),
        };
        assert_eq!(problem_text(&offer, &general), "Too many pins.");
    }

    #[test]
    fn only_applicable_fields_show_split_by_tier() {
        let offer = offer();
        let mut values = Values::of(&offer, None);
        let keys = |list: Vec<&v1::Param>| list.iter().map(|p| p.key.clone()).collect::<Vec<_>>();
        let (primary, advanced) = form_params(&offer, &values);
        assert_eq!(keys(primary), ["style", "pitch"]);
        assert_eq!(keys(advanced), ["row_pitch"], "the land span is SMD only");
        values
            .params
            .insert("style".into(), ParamValue::Text("smd".into()));
        let (_, advanced) = form_params(&offer, &values);
        assert_eq!(keys(advanced), ["row_pitch", "land_span"]);
    }

    #[test]
    fn suggestions_fill_what_was_not_set_by_hand() {
        let offer = offer();
        let mut values = Values::of(&offer, None);
        assert_eq!(drivers(&offer), BTreeSet::from(["pitch".to_owned()]));
        values.pinned.insert("land_span".into());
        values
            .params
            .insert("land_span".into(), ParamValue::Int(5_000_000));
        let suggested: GeneratorParams = [
            ("row_pitch".to_owned(), ParamValue::Int(1_270_000)),
            ("land_span".to_owned(), ParamValue::Int(3_000_000)),
        ]
        .into();
        assert!(values.apply_suggested(&offer, &suggested));
        assert_eq!(
            values.params.get("row_pitch"),
            Some(&ParamValue::Int(1_270_000))
        );
        assert_eq!(
            values.params.get("land_span"),
            Some(&ParamValue::Int(5_000_000))
        );
        assert!(
            !values.apply_suggested(&offer, &suggested),
            "nothing more to take"
        );
        let at = values.drivers(&offer);
        assert_eq!(at.get("pitch"), Some(&ParamValue::Int(2_540_000)));
        assert_eq!(at.len(), 1);
    }
}
