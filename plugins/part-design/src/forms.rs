//! A package no preset makes, from its drawing: the generator family that
//! makes the package's form, with no preset, and the land pattern the
//! datasheet prints as that family's own land parameters. Which family
//! makes which form, the parameters it cannot do without and how a printed
//! land pattern becomes its land parameters are the bundle's data
//! (`data/maps/forms.json`), never this code: a family is a new entry
//! there. Integer arithmetic only: no float reaches a module.
use crate::lengths::Param;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use sparksmith_generator_sdk::step::serde::{Deserialize, Serialize};

/// The bundle file the forms are read from.
pub const FILE: &str = "data/maps/forms.json";

/// The longest form name the model may give.
pub const MAX_FORM: usize = 64;

/// Sentinel form value when the model read the drawing cleanly but the
/// package's lead/body geometry is not supported by any shipped form.
pub const UNSUPPORTED_FORM: &str = "unsupported";

/// Sentinel form value when the drawing could not be read.
pub const UNREAD_FORM: &str = "unread";

/// Normalize a model-provided form string into a valid hyphenated lower-case
/// ASCII key (`[a-z0-9-]`), or empty when invalid or over [`MAX_FORM`].
pub fn normalize_form(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_FORM {
        return String::new();
    }
    let mut out = String::with_capacity(trimmed.len());
    for c in trimmed.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if c == '-' || c == '_' {
            out.push('-');
        } else {
            return String::new();
        }
    }
    out
}

/// Whether `form` explicitly indicates the drawing could not be read.
pub fn is_unread_form(form: &str) -> bool {
    matches!(form, UNREAD_FORM | "unread-drawing" | "unread_drawing")
}

/// Normalize a model-provided PCB mounting style into `"surface_mount"`,
/// `"through_hole"`, or `"mixed"`, or empty when absent/unrecognized.
pub fn normalize_mounting(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 32 {
        return String::new();
    }
    let mut key = String::with_capacity(trimmed.len());
    for c in trimmed.chars() {
        if c.is_ascii_alphanumeric() {
            key.push(c.to_ascii_lowercase());
        } else if matches!(c, '-' | '_' | ' ') {
            key.push('_');
        } else {
            return String::new();
        }
    }
    match key.as_str() {
        "surface_mount" | "surfacemount" | "smt" | "smd" => String::from("surface_mount"),
        "through_hole" | "throughhole" | "tht" | "pth" | "thru_hole" => {
            String::from("through_hole")
        }
        "mixed" | "hybrid" | "smt_tht" | "tht_smt" => String::from("mixed"),
        _ => String::new(),
    }
}

/// Whether a package form spans both SMT and through-hole real-world parts
/// (such as tactile switches, headers, or electromechanical connectors), so
/// explicit `mounting` evidence is required and no preset may be auto-taken or
/// recommended when mounting is omitted.
pub fn is_hybrid_mounting_form(form: &str) -> bool {
    matches!(
        form,
        "tactile-switch"
            | "tactile"
            | "pin-header"
            | "header"
            | "wire-to-board"
            | "board-to-board"
            | "usb-c"
            | "usb-c-receptacle"
            | "usb-micro-b"
            | "microsd"
            | "rj45"
            | "buzzer"
            | "reed-switch"
            | "reed"
            | "barrel-jack"
            | "sma-coax"
            | "ffc-zif"
            | "standoff"
            | "radial-electrolytic"
            | "electrolytic"
            | "power-inductor"
    )
}

/// Whether a generator family produces electromechanical, connector, or
/// passive parts that exist in both surface-mount and through-hole/mixed
/// mounting styles, so presets from this family must never be auto-taken or
/// recommended when `mounting` was omitted.
pub fn is_hybrid_mounting_generator(generator: &str) -> bool {
    matches!(
        generator,
        "tactile"
            | "header"
            | "wire-to-board"
            | "board-to-board"
            | "usb-c-receptacle"
            | "usb-micro-b"
            | "microsd"
            | "rj45"
            | "buzzer"
            | "reed"
            | "barrel-jack"
            | "sma-coax"
            | "ffc-zif"
            | "standoff"
            | "electrolytic"
            | "power-inductor"
    )
}

/// Whether `form` is a generic sentinel meaning "unsupported package form"
/// rather than a specific package form key.
pub fn is_generic_unsupported(form: &str) -> bool {
    matches!(
        form,
        UNSUPPORTED_FORM
            | "unsupported-form"
            | "unsupported-package-form"
            | "unsupported_package_form"
            | "other"
    )
}

/// Whether a preset from `generator` is compatible with the package form's
/// resolved generator allow-list.
///
/// - `None`: no form was given/checked, so no form-based filtering applies.
/// - `Some(generators)`: only presets from a generator in `generators` are
///   compatible; an empty slice means the form is unsupported by every
///   shipped generator (fail closed).
pub fn allows_generator(allowed: Option<&[String]>, generator: &str) -> bool {
    match allowed {
        None => true,
        Some(generators) => generators.iter().any(|g| g == generator),
    }
}

/// Whether `why` from the top row of `library.match_generators` proves the
/// package code or part number positively named the matched preset(s) (rather
/// than falling back to weak terminal-count / pitch matching alone).
pub fn is_named_match(first_why: &str) -> bool {
    first_why.starts_with("named ")
}

/// Whether a preset from `generator` may be offered or taken, given:
/// - `form`: normalized package form (empty when absent/unknown),
/// - `allowed`: generator allow-list loaded from `data/maps/forms.json`
///   (`None` if not loaded; for a present form, that form's compatible
///   generators — empty if unsupported; for an absent form, the set of generic
///   package-family generators declared in `forms.json`),
/// - `named_match`: whether `library.match_generators` positively matched by
///   package code or part number.
///
/// Rules:
/// 1. When a package `form` was reported (supported or unsupported), ONLY
///    generators compatible with that form are allowed (an unsupported form
///    yields an empty allow-list and fails closed).
/// 2. When `form` is absent/unknown and the preset was NOT positively named
///    by package code or part number, only generic package-family generators
///    from `forms.json` are eligible — unrelated connectors and specialty
///    presets are never recommended from weak pitch/pin-count coincidences.
pub fn allows_candidate(
    form: &str,
    allowed: Option<&[String]>,
    named_match: bool,
    generator: &str,
) -> bool {
    if !form.is_empty() {
        return allows_generator(allowed, generator);
    }
    if named_match {
        return true;
    }
    allows_generator(allowed, generator)
}

/// Why a package with no matching preset could not be made from its drawing.
/// Strictly distinguishes a cleanly-read unsupported geometry
/// (`unsupported_package_form`) from an unreadable drawing (`unread_drawing`),
/// so unsupported forms never loop extraction retries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnmadeReason {
    /// The drawing itself was not read (unreadable text / no geometry read, or
    /// explicitly reported as unread).
    UnreadDrawing,
    /// The drawing was read cleanly, but no shipped generator family supports
    /// its lead/body form. Carries the reported form name when present.
    UnsupportedPackageForm(String),
}

impl UnmadeReason {
    /// Machine-readable diagnostic code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnreadDrawing => "unread_drawing",
            Self::UnsupportedPackageForm(_) => "unsupported_package_form",
        }
    }

    /// Plain-language diagnostic for summaries and ledger notes.
    pub fn message(&self) -> String {
        match self {
            Self::UnreadDrawing => "unread_drawing: the drawing could not be read".into(),
            Self::UnsupportedPackageForm(form) if form.is_empty() => {
                "unsupported_package_form: the drawing was read, but no shipped generator supports this package form".into()
            }
            Self::UnsupportedPackageForm(form) => {
                format!(
                    "unsupported_package_form: no generator family of the bundle makes the form {form}"
                )
            }
        }
    }

    /// Unsupported package forms fail closed and never retry extraction.
    #[cfg(test)]
    pub fn should_retry_extraction(&self) -> bool {
        false
    }
}

/// Classify why a package with no matching preset and no supporting family in
/// `data/maps/forms.json` could not be routed from its drawing.
pub fn diagnose_unmade(form: &str, drawing_read: bool) -> UnmadeReason {
    let normalized = normalize_form(form);
    if is_unread_form(&normalized) {
        return UnmadeReason::UnreadDrawing;
    }
    if !normalized.is_empty() {
        if is_generic_unsupported(&normalized) {
            return UnmadeReason::UnsupportedPackageForm(String::new());
        }
        return UnmadeReason::UnsupportedPackageForm(normalized);
    }
    if drawing_read {
        UnmadeReason::UnsupportedPackageForm(String::new())
    } else {
        UnmadeReason::UnreadDrawing
    }
}

/// The family that makes one form, as `forms.json` gives it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Family {
    /// The generator.
    pub generator: String,
    /// Additional generators whose presets share a compatible lead/package
    /// form when filtering `library.match_generators` candidates. When empty,
    /// only `self.generator` is compatible.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compatible: Vec<String>,
    /// Choice parameters the form itself decides (`sides: two`), over
    /// what the model gave.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub set: BTreeMap<String, String>,
    /// The parameters a drawing must give: with no preset, the generator's
    /// default for one of these would be a value made up for this part.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required: Vec<String>,
    /// How a printed land pattern becomes the family's land parameters.
    #[serde(default, skip_serializing_if = "Lands::is_empty")]
    pub lands: Lands,
}

impl Family {
    /// All generator names whose presets are lead-form compatible with this
    /// family (`self.generator` plus any `self.compatible` entries, deduplicated).
    pub fn compatible_generators(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.generator.is_empty() {
            out.push(self.generator.clone());
        }
        for g in &self.compatible {
            if !g.is_empty() && !out.iter().any(|existing| existing == g) {
                out.push(g.clone());
            }
        }
        out
    }
}

/// A preset-backed package form entry in `data/maps/forms.json` under
/// `preset_forms`. Accepts either a plain list of compatible generator names
/// (`["module"]`) or an object with `generator` / `generators` / `compatible`
/// and optional `set` parameter constraints (`{"generator": "tabbed", "set":
/// {"construction": "led_plcc"}}`).
///
/// Uses a custom visitor rather than an untagged enum so no float buffering
/// code enters the WASM plugin.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PresetForm {
    pub generators: Vec<String>,
    pub set: BTreeMap<String, String>,
}

impl PresetForm {
    pub fn compatible_generators(&self) -> Vec<String> {
        let mut out = Vec::new();
        for g in &self.generators {
            if !g.is_empty() && !out.iter().any(|existing| existing == g) {
                out.push(g.clone());
            }
        }
        out
    }
}

impl<'de> Deserialize<'de> for PresetForm {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: sparksmith_generator_sdk::step::serde::Deserializer<'de>,
    {
        use sparksmith_generator_sdk::step::serde::de::{
            IgnoredAny, MapAccess, SeqAccess, Visitor,
        };

        struct PresetFormVisitor;

        impl<'de> Visitor<'de> for PresetFormVisitor {
            type Value = PresetForm;

            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("a list of generator names or a preset form object")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<PresetForm, A::Error> {
                let mut generators = Vec::new();
                while let Some(g) = seq.next_element::<String>()? {
                    if !g.is_empty() && !generators.iter().any(|existing| existing == &g) {
                        generators.push(g);
                    }
                }
                Ok(PresetForm {
                    generators,
                    set: BTreeMap::new(),
                })
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<PresetForm, A::Error> {
                let mut generators = Vec::new();
                let mut set = BTreeMap::new();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "generator" => {
                            let g = map.next_value::<String>()?;
                            if !g.is_empty() && !generators.iter().any(|existing| existing == &g) {
                                generators.push(g);
                            }
                        }
                        "generators" | "compatible" => {
                            let list = map.next_value::<Vec<String>>()?;
                            for g in list {
                                if !g.is_empty()
                                    && !generators.iter().any(|existing| existing == &g)
                                {
                                    generators.push(g);
                                }
                            }
                        }
                        "set" => {
                            set = map.next_value::<BTreeMap<String, String>>()?;
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(PresetForm { generators, set })
            }
        }

        deserializer.deserialize_any(PresetFormVisitor)
    }
}

/// Decoded reply of a `form-check` data request asking for both
/// `/forms/{form}` and `/preset_forms/{form}` in `data/maps/forms.json`.
///
/// Uses a custom map visitor rather than an untagged enum so no float
/// buffering code enters the WASM plugin.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FormCheck {
    pub family: Option<Family>,
    pub preset_form: Option<PresetForm>,
}

impl FormCheck {
    /// Resolve the compatible generator allow-list and parameter constraints
    /// (`set`) for a reported form: `/forms/{form}` (if present and non-empty),
    /// else `/preset_forms/{form}` (if present), else empty (fail closed).
    pub fn resolve(self) -> (Vec<String>, BTreeMap<String, String>) {
        if let Some(family) = self.family
            && !family.generator.is_empty()
        {
            let gens = family.compatible_generators();
            return (gens, family.set);
        }
        if let Some(preset) = self.preset_form {
            let gens = preset.compatible_generators();
            return (gens, preset.set);
        }
        (Vec::new(), BTreeMap::new())
    }
}

/// Check whether a preset's effective parameters contradict the active form's
/// required parameter constraints (`set` in `data/maps/forms.json`).
///
/// For each `(key, expected)` constraint:
/// - If `preset_params` explicitly specifies `key`, that value must equal
///   `expected`.
/// - Otherwise, if the preset does not declare custom explicit land lists
///   (`given_land_numbers`, which override parametric layout keys like `sides`)
///   and `param_defaults` defines a default for `key`, that default must equal
///   `expected`.
///
/// Returns `Some((key, expected, actual))` for the first contradicting
/// constraint, or `None` when the preset is compatible.
pub fn preset_contradiction(
    constraints: &BTreeMap<String, String>,
    preset_params: &BTreeMap<String, String>,
    param_defaults: &BTreeMap<String, String>,
) -> Option<(String, String, String)> {
    let explicit_lands = preset_params.contains_key("given_land_numbers");
    for (key, expected) in constraints {
        let actual = match preset_params.get(key) {
            Some(v) if !v.is_empty() => Some(v.as_str()),
            _ if !explicit_lands => param_defaults
                .get(key)
                .map(String::as_str)
                .filter(|v| !v.is_empty()),
            _ => None,
        };
        if let Some(actual) = actual
            && actual != expected
        {
            return Some((key.clone(), expected.clone(), String::from(actual)));
        }
    }
    None
}

impl<'de> Deserialize<'de> for FormCheck {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: sparksmith_generator_sdk::step::serde::Deserializer<'de>,
    {
        use sparksmith_generator_sdk::step::serde::de::{IgnoredAny, MapAccess, Visitor};

        struct FormCheckVisitor;

        impl<'de> Visitor<'de> for FormCheckVisitor {
            type Value = FormCheck;

            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("a form-check view map from data/maps/forms.json")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<FormCheck, A::Error> {
                let mut out = FormCheck::default();
                while let Some(key) = map.next_key::<String>()? {
                    if key.starts_with("/forms/") {
                        out.family = map.next_value::<Option<Family>>()?;
                    } else if key.starts_with("/preset_forms/") {
                        out.preset_form = map.next_value::<Option<PresetForm>>()?;
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(out)
            }
        }

        deserializer.deserialize_map(FormCheckVisitor)
    }
}

/// A family's land parameters from a printed land pattern.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Lands {
    /// Choices set once the lands are given (`lands: explicit`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub set: BTreeMap<String, String>,
    /// Each land parameter as a sum of operands.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rules: BTreeMap<String, Rule>,
}

impl Lands {
    fn is_empty(&self) -> bool {
        self.set.is_empty() && self.rules.is_empty()
    }
}

/// A length as a whole multiple of operands, divided: `(row_span − span +
/// foot_length) / 2` is `{"sum": {"stated.row_span": 1, "span": -1,
/// "foot_length": 1}, "divide": 2}`. An operand is a value the land
/// pattern states (`stated.pitch`, `stated.row_span`, `stated.pad_width`,
/// `stated.pad_length`, `stated.ep_width`, `stated.ep_length`) or a length
/// parameter read off the drawing by its key; one ending in `?` counts 0
/// when it was not read.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Rule {
    pub sum: BTreeMap<String, i64>,
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub divide: i64,
}

fn one() -> i64 {
    1
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_one(n: &i64) -> bool {
    *n == 1
}

/// The required parameters the model did not give.
pub fn missing(family: &Family, params: &BTreeMap<String, Param>) -> Vec<String> {
    family
        .required
        .iter()
        .filter(|key| !params.contains_key(*key))
        .cloned()
        .collect()
}

/// The family's land parameters from what the land pattern states (by
/// operand name, in nanometres) and the parameters read: every rule's
/// value and the land choices, or the operands that were not given, by
/// name. A family without rules takes no land pattern (empty).
pub fn lands(
    family: &Family,
    stated: &BTreeMap<String, i64>,
    params: &BTreeMap<String, Param>,
) -> Result<BTreeMap<String, Param>, Vec<String>> {
    let mut out = BTreeMap::new();
    let mut absent = Vec::new();
    let explicit_row_span = ["land_row_span", "land_inner_span", "land_outer_span"]
        .iter()
        .any(|k| matches!(params.get(*k), Some(Param::Whole(n)) if *n > 0));
    for (key, rule) in &family.lands.rules {
        if key == "land_offset" && explicit_row_span {
            continue;
        }
        let mut total: i64 = 0;
        let mut whole = true;
        for (operand, times) in &rule.sum {
            let (name, optional) = match operand.strip_suffix('?') {
                Some(name) => (name, true),
                None => (operand.as_str(), false),
            };
            let value = if let Some(name) = name.strip_prefix("stated.") {
                stated.get(name).copied()
            } else {
                match params.get(name) {
                    Some(Param::Whole(n)) => Some(*n),
                    _ => None,
                }
            };
            let value = match (value, optional) {
                (Some(v), _) => v,
                (None, true) => 0,
                (None, false) => {
                    if !absent.iter().any(|a: &String| a == name) {
                        absent.push(name.into());
                    }
                    whole = false;
                    continue;
                }
            };
            match value.checked_mul(*times).and_then(|v| total.checked_add(v)) {
                Some(next) => total = next,
                None => {
                    absent.push(format!("{key} (out of range)"));
                    whole = false;
                }
            }
        }
        if whole {
            let divide = rule.divide.max(1);
            // Rounded half away from zero to the nanometre.
            let half = divide / 2;
            let rounded = if total >= 0 {
                (total + half) / divide
            } else {
                (total - half) / divide
            };
            out.insert(key.clone(), Param::Whole(rounded));
        }
    }
    if !absent.is_empty() {
        return Err(absent);
    }
    for (key, value) in &family.lands.set {
        out.insert(key.clone(), Param::Text(value.clone()));
    }
    Ok(out)
}

/// Forward stated exposed thermal pad dimensions (`stated.ep_width`,
/// `stated.ep_length`) into `gull-wing` generator parameters (`ep_width`,
/// `ep_length`) whenever the datasheet land pattern states an exposed pad
/// (e.g. HTSSOP PowerPAD, HSOP, eTSSOP, eLQFP) and `params` did not already
/// supply positive dimensions. Non-EP gull-wing packages leave `ep_width` and
/// `ep_length` completely omitted. Also strips any injected `land_offset` when
/// an explicit `land_row_span` / `land_inner_span` / `land_outer_span` is
/// already provided so gull-wing never rejects them as mutually exclusive.
pub fn apply_gull_wing_exposed_pad(
    generator: &str,
    stated: &BTreeMap<String, i64>,
    params: &mut BTreeMap<String, Param>,
) -> bool {
    if generator != "gull-wing" {
        return false;
    }
    let mut changed = false;
    let explicit_span = ["land_row_span", "land_inner_span", "land_outer_span"]
        .iter()
        .any(|k| matches!(params.get(*k), Some(Param::Whole(n)) if *n > 0));
    if explicit_span && params.remove("land_offset").is_some() {
        changed = true;
    }
    let stated_w = stated.get("ep_width").copied().filter(|&n| n > 0);
    let stated_l = stated.get("ep_length").copied().filter(|&n| n > 0);
    if let (Some(w), Some(l)) = (stated_w, stated_l) {
        let missing_or_zero = |map: &BTreeMap<String, Param>, key: &str| !matches!(map.get(key), Some(Param::Whole(n)) if *n > 0);
        if missing_or_zero(params, "ep_width") {
            params.insert("ep_width".into(), Param::Whole(w));
            changed = true;
        }
        if missing_or_zero(params, "ep_length") {
            params.insert("ep_length".into(), Param::Whole(l));
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    fn gull_wing() -> Family {
        let mut sum = BTreeMap::new();
        sum.insert("stated.row_span".to_string(), 1);
        sum.insert("span".to_string(), -1);
        sum.insert("foot_length".to_string(), 1);
        let mut rules = BTreeMap::new();
        rules.insert("land_offset".to_string(), Rule { sum, divide: 2 });
        let mut width = BTreeMap::new();
        width.insert("stated.pad_width".to_string(), 1);
        rules.insert(
            "land_width".to_string(),
            Rule {
                sum: width,
                divide: 1,
            },
        );
        Family {
            generator: "gull-wing".into(),
            compatible: Vec::new(),
            set: BTreeMap::new(),
            required: vec!["span".into(), "foot_length".into()],
            lands: Lands {
                set: BTreeMap::new(),
                rules,
            },
        }
    }

    /// OPA2333's D0008A: lands at ±2.70 mm (row span 5.40), leads 6.00
    /// tip to tip with 0.835 mm feet (the drawing's midpoints): each land's
    /// centre lies (5.40 − 6.00 + 0.835) / 2 = 0.1175 mm outward of its
    /// foot's, by hand.
    #[test]
    fn a_printed_row_span_is_the_land_offset_from_the_foot() {
        let family = gull_wing();
        let mut stated = BTreeMap::new();
        stated.insert("row_span".to_string(), 5_400_000);
        stated.insert("pad_width".to_string(), 600_000);
        let mut params = BTreeMap::new();
        params.insert("span".to_string(), Param::Whole(6_000_000));
        params.insert("foot_length".to_string(), Param::Whole(835_000));
        let lands = lands(&family, &stated, &params);
        let mut expected = BTreeMap::new();
        expected.insert("land_offset".to_string(), Param::Whole(117_500));
        expected.insert("land_width".to_string(), Param::Whole(600_000));
        assert_eq!(lands, Ok(expected));
        assert!(missing(&family, &params).is_empty());
    }

    #[test]
    fn an_operand_not_read_gives_no_lands_and_is_named() {
        let family = gull_wing();
        let mut stated = BTreeMap::new();
        stated.insert("pad_width".to_string(), 600_000);
        let mut params = BTreeMap::new();
        params.insert("span".to_string(), Param::Whole(6_000_000));
        assert_eq!(
            lands(&family, &stated, &params),
            Err(vec![
                "foot_length".to_string(),
                "stated.row_span".to_string()
            ])
        );
        assert_eq!(missing(&family, &params), vec!["foot_length".to_string()]);
    }

    #[test]
    fn an_optional_operand_counts_nothing_and_a_negative_rounds_away_from_zero() {
        let mut sum = BTreeMap::new();
        sum.insert("stated.row_span".to_string(), 1);
        sum.insert("pullback?".to_string(), 2);
        sum.insert("body_width".to_string(), -1);
        let mut rules = BTreeMap::new();
        rules.insert("land_offset".to_string(), Rule { sum, divide: 2 });
        let family = Family {
            generator: "no-lead".into(),
            lands: Lands {
                set: BTreeMap::new(),
                rules,
            },
            ..Family::default()
        };
        let mut stated = BTreeMap::new();
        stated.insert("row_span".to_string(), 2_000_001);
        let mut params = BTreeMap::new();
        params.insert("body_width".to_string(), Param::Whole(3_000_000));
        let got = lands(&family, &stated, &params);
        let mut expected = BTreeMap::new();
        // (2.000001 − 3) / 2 = −0.4999995 mm, away from zero.
        expected.insert("land_offset".to_string(), Param::Whole(-500_000));
        assert_eq!(got, Ok(expected));
    }

    #[test]
    fn dual_flat_lead_form_maps_printed_lands_to_tabbed_explicit_params() {
        let mut set = BTreeMap::new();
        set.insert("construction".to_string(), "flat".to_string());
        set.insert("tab".to_string(), "none".to_string());
        let mut land_set = BTreeMap::new();
        land_set.insert("lands".to_string(), "explicit".to_string());
        let mut rules = BTreeMap::new();
        for (target, operand) in [
            ("land_width", "stated.pad_width"),
            ("land_length", "stated.pad_length"),
            ("land_span", "stated.row_span"),
        ] {
            let mut sum = BTreeMap::new();
            sum.insert(operand.to_string(), 1);
            rules.insert(target.to_string(), Rule { sum, divide: 1 });
        }
        let family = Family {
            generator: "tabbed".into(),
            compatible: Vec::new(),
            set,
            required: vec![
                "leads_s".into(),
                "leads_n".into(),
                "pitch".into(),
                "body_length".into(),
                "body_width".into(),
                "span".into(),
                "lead_width".into(),
                "foot_length".into(),
            ],
            lands: Lands {
                set: land_set,
                rules,
            },
        };
        assert_eq!(family.compatible_generators(), vec!["tabbed".to_string()]);
        let mut stated = BTreeMap::new();
        stated.insert("pad_width".to_string(), 300_000);
        stated.insert("pad_length".to_string(), 990_000);
        stated.insert("row_span".to_string(), 1_610_000);
        let got = lands(&family, &stated, &BTreeMap::new());
        let mut expected = BTreeMap::new();
        expected.insert("lands".to_string(), Param::Text("explicit".into()));
        expected.insert("land_width".to_string(), Param::Whole(300_000));
        expected.insert("land_length".to_string(), Param::Whole(990_000));
        expected.insert("land_span".to_string(), Param::Whole(1_610_000));
        assert_eq!(got, Ok(expected));
    }

    #[test]
    fn unsupported_form_is_strictly_distinct_from_unread_drawing_and_never_retries() {
        let named = diagnose_unmade("square-lga", true);
        assert_eq!(
            named,
            UnmadeReason::UnsupportedPackageForm("square-lga".into())
        );
        assert_eq!(named.code(), "unsupported_package_form");
        assert!(named.message().contains("unsupported_package_form"));
        assert!(named.message().contains("square-lga"));
        assert!(!named.should_retry_extraction());

        let generic = diagnose_unmade("unsupported", true);
        assert_eq!(generic, UnmadeReason::UnsupportedPackageForm(String::new()));
        assert_eq!(generic.code(), "unsupported_package_form");
        assert!(!generic.message().contains("unread"));
        assert!(!generic.should_retry_extraction());

        let omitted_after_read = diagnose_unmade("", true);
        assert_eq!(
            omitted_after_read,
            UnmadeReason::UnsupportedPackageForm(String::new())
        );
        assert_eq!(omitted_after_read.code(), "unsupported_package_form");

        let unread_empty = diagnose_unmade("", false);
        assert_eq!(unread_empty, UnmadeReason::UnreadDrawing);
        assert_eq!(unread_empty.code(), "unread_drawing");
        assert!(unread_empty.message().contains("unread_drawing"));

        let unread_explicit = diagnose_unmade("unread_drawing", true);
        assert_eq!(unread_explicit, UnmadeReason::UnreadDrawing);
        assert_eq!(unread_explicit.code(), "unread_drawing");
    }

    #[test]
    fn lead_form_compatibility_guard_blocks_incompatible_generators_and_fails_closed() {
        let grid_only = vec!["grid".to_string()];
        assert!(allows_generator(Some(&grid_only), "grid"));
        assert!(!allows_generator(Some(&grid_only), "gull-wing"));
        assert!(!allows_generator(Some(&grid_only), "board-to-board"));

        let gull_wing_only = vec!["gull-wing".to_string()];
        assert!(allows_generator(Some(&gull_wing_only), "gull-wing"));
        assert!(!allows_generator(Some(&gull_wing_only), "board-to-board"));
        assert!(!allows_generator(Some(&gull_wing_only), "grid"));

        let unsupported: Vec<String> = Vec::new();
        assert!(!allows_generator(Some(&unsupported), "gull-wing"));
        assert!(!allows_generator(Some(&unsupported), "tabbed"));
        assert!(!allows_generator(Some(&unsupported), "grid"));

        // When no form was given/checked, compatibility filtering is open.
        assert!(allows_generator(None, "gull-wing"));
        assert!(allows_generator(None, "board-to-board"));

        // Absent form + unnamed weak match blocks unrelated connector generators
        // while keeping generic package families from forms.json, and positively
        // named matches (by package code / MPN) remain allowed.
        let generic_families = vec![
            "grid".to_string(),
            "gull-wing".to_string(),
            "no-lead".to_string(),
            "tabbed".to_string(),
        ];
        assert!(!allows_candidate(
            "",
            Some(&generic_families),
            false,
            "wire-to-board"
        ));
        assert!(!allows_candidate(
            "",
            Some(&generic_families),
            false,
            "board-to-board"
        ));
        assert!(allows_candidate(
            "",
            Some(&generic_families),
            false,
            "tabbed"
        ));
        assert!(allows_candidate(
            "",
            Some(&generic_families),
            true,
            "wire-to-board"
        ));
        assert!(is_named_match("named SOT-666"));
        assert!(is_named_match("named by the part number ESP32-S3-WROOM-1"));
        assert!(!is_named_match(
            "no preset that fits is named 2020, so it decides nothing"
        ));
    }

    #[test]
    fn form_check_decodes_from_drawing_and_preset_forms_views() {
        let from_drawing: FormCheck = crate::decoded(
            r#"{"/forms/dual-flat-lead":{"generator":"tabbed","set":{"construction":"flat","tab":"none"}}}"#,
            "form-check",
        )
        .unwrap_or_default();
        let (gens, set) = from_drawing.resolve();
        assert_eq!(gens, vec!["tabbed".to_string()]);
        assert_eq!(set.get("construction").map(String::as_str), Some("flat"));
        assert_eq!(set.get("tab").map(String::as_str), Some("none"));

        let preset_list: FormCheck = crate::decoded(
            r#"{"/preset_forms/castellated-module":["module"]}"#,
            "form-check",
        )
        .unwrap_or_default();
        let (gens, set) = preset_list.resolve();
        assert_eq!(gens, vec!["module".to_string()]);
        assert!(set.is_empty());

        let preset_constrained: FormCheck = crate::decoded(
            r#"{"/preset_forms/plcc":{"generator":"tabbed","set":{"construction":"led_plcc"}}}"#,
            "form-check",
        )
        .unwrap_or_default();
        let (gens, set) = preset_constrained.resolve();
        assert_eq!(gens, vec!["tabbed".to_string()]);
        assert_eq!(
            set.get("construction").map(String::as_str),
            Some("led_plcc")
        );

        let unsupported: FormCheck = crate::decoded("{}", "form-check").unwrap_or_default();
        let (gens, set) = unsupported.resolve();
        assert!(gens.is_empty());
        assert!(set.is_empty());
    }

    #[test]
    fn preset_contradiction_catches_conflicting_construction_and_defaults() {
        let mut flat_constraints = BTreeMap::new();
        flat_constraints.insert("construction".to_string(), "flat".to_string());
        flat_constraints.insert("tab".to_string(), "none".to_string());

        let mut plcc_constraints = BTreeMap::new();
        plcc_constraints.insert("construction".to_string(), "led_plcc".to_string());

        let mut defaults = BTreeMap::new();
        defaults.insert("construction".to_string(), "moulded".to_string());
        defaults.insert("tab".to_string(), "none".to_string());

        let mut plcc_preset = BTreeMap::new();
        plcc_preset.insert("construction".to_string(), "led_plcc".to_string());
        plcc_preset.insert("tab".to_string(), "none".to_string());

        let mut sot666_preset = BTreeMap::new();
        sot666_preset.insert("construction".to_string(), "flat".to_string());
        sot666_preset.insert("tab".to_string(), "none".to_string());

        let sot23_preset: BTreeMap<String, String> = BTreeMap::new();

        // Contradictory pairs
        assert_eq!(
            preset_contradiction(&flat_constraints, &plcc_preset, &defaults),
            Some((
                "construction".to_string(),
                "flat".to_string(),
                "led_plcc".to_string()
            ))
        );
        assert_eq!(
            preset_contradiction(&plcc_constraints, &sot666_preset, &defaults),
            Some((
                "construction".to_string(),
                "led_plcc".to_string(),
                "flat".to_string()
            ))
        );
        assert_eq!(
            preset_contradiction(&plcc_constraints, &sot23_preset, &defaults),
            Some((
                "construction".to_string(),
                "led_plcc".to_string(),
                "moulded".to_string()
            ))
        );

        // Compatible pairs
        assert_eq!(
            preset_contradiction(&plcc_constraints, &plcc_preset, &defaults),
            None
        );
        assert_eq!(
            preset_contradiction(&flat_constraints, &sot666_preset, &defaults),
            None
        );
    }

    #[test]
    fn c1_gull_wing_exposed_pad_helper_populates_ep_and_skips_conflicting_land_offset() {
        let mut stated = BTreeMap::new();
        stated.insert("ep_width".to_string(), 2_460_000);
        stated.insert("ep_length".to_string(), 3_550_000);
        let mut params = BTreeMap::new();
        params.insert("land_row_span".to_string(), Param::Whole(5_800_000));
        params.insert("land_offset".to_string(), Param::Whole(112_500));
        assert!(apply_gull_wing_exposed_pad(
            "gull-wing",
            &stated,
            &mut params
        ));
        assert_eq!(params.get("ep_width"), Some(&Param::Whole(2_460_000)));
        assert_eq!(params.get("ep_length"), Some(&Param::Whole(3_550_000)));
        assert!(!params.contains_key("land_offset"));

        // Non-EP gull-wing: untouched
        let empty_stated = BTreeMap::new();
        let mut non_ep = BTreeMap::new();
        assert!(!apply_gull_wing_exposed_pad(
            "gull-wing",
            &empty_stated,
            &mut non_ep
        ));
        assert!(!non_ep.contains_key("ep_width"));
        assert!(!non_ep.contains_key("ep_length"));
    }
}
