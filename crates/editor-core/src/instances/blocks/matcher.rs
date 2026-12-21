//! Automatic netlist topology matcher for slot-keyed [`BlockBlueprint`]s.
//!
//! Given a [`Project`], a [`Block`], and a [`BlockBlueprint`], binds each
//! [`BlueprintSlot`] to a distinct physical [`ComponentInstance`] in
//! `block.members` via bounded backtracking graph isomorphism over schematic
//! [`Net`]s, with deterministic tie-breaking by package hint, nominal SI value,
//! and natural designator order.
use crate::fields::FieldValue;
use crate::ids::Id;
use crate::instances;
use crate::model::block::{Block, BlockBlueprint, BlueprintSlot, SlotRole};
use crate::model::{ComponentInstance, Project};
use crate::quantity::SI_PREFIXES;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Upper bound on backtracking nodes so dense symmetric blocks stay fast and WASM-safe.
const MAX_MATCH_STEPS: usize = 4096;

/// Result of matching a [`BlockBlueprint`]'s semantic slots onto a [`Block`]'s members.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MatchReport {
    /// Resolved `slot_name -> instance_id` bindings.
    pub bindings: BTreeMap<String, Id>,
    /// Required slots (`optional == false`) that could not be matched.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmatched_required: Vec<String>,
    /// Slots where multiple candidates tied on topology, package hint, and nominal value.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ambiguous_slots: Vec<String>,
    /// Match confidence in `[0.0, 1.0]`.
    pub confidence: f64,
}

// ---------------------------------------------------------------------------
// Shared SI Parsing, Formatting, Package & Instance Feature Extraction
// ---------------------------------------------------------------------------

/// Normalize a field label or identifier to lower snake_case (e.g. `"Voltage Rating"` -> `"voltage_rating"`).
pub(crate) fn normalize_key(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_sep = false;
    for ch in text.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if !prev_sep && !out.is_empty() {
            out.push('_');
            prev_sep = true;
        }
    }
    if out.ends_with('_') {
        out.pop();
    }
    out
}

/// Normalize a package or footprint name to a concise canonical label
/// (e.g. `"Chip 0402 (1005 Metric)"` -> `"0402"`, `"R_0805_2012Metric"` -> `"0805"`,
/// `"TSOT-23-6"` -> `"TSOT-23-6"`).
pub fn normalize_package(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    const IMPERIAL_CHIPS: &[&str] = &[
        "01005", "0201", "0402", "0603", "0805", "1206", "1210", "1812", "2010", "2512",
    ];
    for code in IMPERIAL_CHIPS {
        if contains_bounded_token(trimmed, code) {
            return (*code).to_owned();
        }
    }
    trimmed.to_owned()
}

fn contains_bounded_token(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    for (start, _) in haystack.match_indices(needle) {
        let left_ok = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_digit());
        let right_ok = haystack[start + needle.len()..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_digit());
        if left_ok && right_ok {
            return true;
        }
    }
    false
}

/// Check whether an instance's normalized package matches a blueprint `package_hint`.
/// Returns `2` for exact normalized match, `1` for case-insensitive token/substring match, `0` otherwise.
fn package_match_score(actual: &str, hint: &str) -> u8 {
    let norm_actual = normalize_package(actual);
    let norm_hint = normalize_package(hint);
    if norm_actual.is_empty() || norm_hint.is_empty() {
        return 0;
    }
    if norm_actual.eq_ignore_ascii_case(&norm_hint) {
        return 2;
    }
    let a_low = actual.to_ascii_lowercase();
    let h_low = norm_hint.to_ascii_lowercase();
    if a_low.contains(&h_low) || h_low.contains(&norm_actual.to_ascii_lowercase()) {
        return 1;
    }
    0
}

/// Known electrical unit suffixes (beyond bare SI prefixes) accepted by [`parse_si_text`].
fn is_electrical_unit(unit: &str) -> bool {
    matches!(
        unit,
        "" | "Ω"
            | "\u{2126}"
            | "ohm"
            | "Ohm"
            | "OHM"
            | "ohms"
            | "Ohms"
            | "R"
            | "F"
            | "H"
            | "V"
            | "A"
            | "Hz"
            | "hz"
            | "HZ"
            | "W"
            | "s"
            | "S"
    )
}

fn si_prefix_factor(prefix: &str) -> Option<f64> {
    if prefix == "K" {
        return Some(1e3);
    }
    SI_PREFIXES
        .iter()
        .find(|(p, _)| *p == prefix)
        .map(|(_, f)| *f)
}

/// Parse an SI engineering value string (e.g. `"31.6k"`, `"10 kΩ"`, `"4.7uH"`,
/// `"22µF"`, `"100nF"`, `"4k7"`, `"4R7"`, `"±1%"`, `"16V"`, `"2.5A"`).
pub fn parse_si_text(text: &str) -> Option<f64> {
    let mut s = text.trim();
    if s.is_empty() || s.len() > 128 {
        return None;
    }
    // Take first whitespace-delimited value token if extra qualifiers follow (e.g. "10uF 16V X7R").
    // Keep a space between number and unit (e.g. "10 kΩ") by merging two tokens when the second is a unit.
    if let Some(rest) = s.strip_prefix('±') {
        s = rest.trim();
    }
    let mut tokens = s.split_whitespace();
    let first = tokens.next()?;
    let second = tokens.next();

    // Try compact RKM notation on `first` first (e.g. "4k7", "4R7", "2u2", "1n5", "10M2").
    if let Some(v) = parse_rkm(first) {
        return v.is_finite().then_some(v);
    }

    // Parse leading number from `first`.
    let num_end = scan_float_prefix(first);
    if num_end == 0 {
        return None;
    }
    let num: f64 = first.get(..num_end)?.parse().ok()?;
    if !num.is_finite() {
        return None;
    }
    let tail = first.get(num_end..)?.trim();
    let unit_str = if !tail.is_empty() {
        tail
    } else if let Some(next_tok) = second {
        if parse_unit_scale(next_tok).is_some() {
            next_tok
        } else {
            ""
        }
    } else {
        ""
    };

    if unit_str.is_empty() {
        return Some(num);
    }
    let scale = parse_unit_scale(unit_str)?;
    let out = num * scale;
    out.is_finite().then_some(out)
}

fn parse_rkm(tok: &str) -> Option<f64> {
    // Pattern: <digits><R|r|k|K|M|G|m|u|µ|n|p><digits>[optional unit]
    let mut chars = tok.char_indices().peekable();
    let mut int_end = 0;
    while let Some(&(idx, ch)) = chars.peek() {
        if ch.is_ascii_digit() {
            int_end = idx + ch.len_utf8();
            chars.next();
        } else {
            break;
        }
    }
    if int_end == 0 {
        return None;
    }
    let (mid_idx, mid_ch) = chars.next()?;
    let scale = match mid_ch {
        'R' | 'r' => 1.0,
        'k' | 'K' => 1e3,
        'M' => 1e6,
        'G' => 1e9,
        'm' => 1e-3,
        'u' | 'µ' | '\u{3bc}' => 1e-6,
        'n' => 1e-9,
        'p' => 1e-12,
        _ => return None,
    };
    let frac_start = mid_idx + mid_ch.len_utf8();
    let mut frac_end = frac_start;
    while let Some(&(idx, ch)) = chars.peek() {
        if ch.is_ascii_digit() {
            frac_end = idx + ch.len_utf8();
            chars.next();
        } else {
            break;
        }
    }
    if frac_end == frac_start {
        return None;
    }
    let suffix = tok.get(frac_end..)?;
    if !is_electrical_unit(suffix) {
        return None;
    }
    let combined = format!("{}.{}", tok.get(..int_end)?, tok.get(frac_start..frac_end)?);
    let mantissa: f64 = combined.parse().ok()?;
    Some(mantissa * scale)
}

fn scan_float_prefix(s: &str) -> usize {
    let bytes = s.as_bytes();
    let mut i = 0;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let mut has_digit = false;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        has_digit = true;
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            has_digit = true;
            i += 1;
        }
    }
    if !has_digit {
        return 0;
    }
    // Optional exponent (only if followed by digits or sign+digits, so "10E" doesn't eat unit).
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        let mut j = i + 1;
        if j < bytes.len() && (bytes[j] == b'+' || bytes[j] == b'-') {
            j += 1;
        }
        let exp_start = j;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j > exp_start {
            i = j;
        }
    }
    i
}

fn parse_unit_scale(unit: &str) -> Option<f64> {
    if unit == "%" {
        return Some(0.01);
    }
    if is_electrical_unit(unit) {
        return Some(1.0);
    }
    // Try longest SI prefix first (`"da"` before `"d"`, multi-byte `"µ"` cleanly).
    let mut prefixes: Vec<(&str, f64)> = SI_PREFIXES.to_vec();
    prefixes.push(("K", 1e3));
    prefixes.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
    for (prefix, factor) in prefixes {
        if let Some(rest) = unit.strip_prefix(prefix)
            && is_electrical_unit(rest)
        {
            return Some(factor);
        }
    }
    si_prefix_factor(unit)
}

/// Format an SI value with clean engineering prefix and unit (e.g. `52300.0, "Ω"` -> `"52.3 kΩ"`).
pub fn format_si_value(si: f64, unit: &str) -> String {
    let display_unit = match unit.trim() {
        "Ohm" | "ohm" | "OHM" => "Ω",
        other => other,
    };
    if !si.is_finite() {
        return format!("NaN {display_unit}").trim().to_owned();
    }
    if si == 0.0 {
        return if display_unit.is_empty() {
            "0".to_owned()
        } else {
            format!("0 {display_unit}")
        };
    }
    let abs = si.abs();
    const STEPS: &[(&str, f64)] = &[
        ("G", 1e9),
        ("M", 1e6),
        ("k", 1e3),
        ("", 1.0),
        ("m", 1e-3),
        ("µ", 1e-6),
        ("n", 1e-9),
        ("p", 1e-12),
    ];
    let (prefix, scale) = STEPS
        .iter()
        .copied()
        .find(|(_, s)| abs >= *s * 0.999_999)
        .unwrap_or(("p", 1e-12));
    let scaled = si / scale;
    let num = format_compact_f64(scaled);
    if display_unit.is_empty() && prefix.is_empty() {
        num
    } else {
        format!("{num} {prefix}{display_unit}")
    }
}

fn format_compact_f64(v: f64) -> String {
    // Round to 4 significant digits to avoid IEEE-754 display noise (e.g. 52.300000000000004 -> 52.3).
    let abs = v.abs();
    let text = if abs >= 100.0 {
        format!("{v:.2}")
    } else if abs >= 10.0 {
        format!("{v:.3}")
    } else {
        format!("{v:.4}")
    };
    if text.contains('.') {
        let trimmed = text.trim_end_matches('0').trim_end_matches('.');
        trimmed.to_owned()
    } else {
        text
    }
}

/// Extract numeric SI value from a [`FieldValue`].
fn field_value_to_si(val: &FieldValue) -> Option<f64> {
    match val {
        FieldValue::Quantity { si, .. } => {
            let v = si.to_f64();
            v.is_finite().then_some(v)
        }
        FieldValue::Integer(n) => Some(*n as f64),
        FieldValue::Tolerance { minus, plus } => {
            let m = minus.to_f64().abs();
            let p = plus.to_f64().abs();
            let v = m.max(p);
            v.is_finite().then_some(v)
        }
        FieldValue::Text(s) => parse_si_text(s),
        FieldValue::Boolean(_) | FieldValue::Enum(_) | FieldValue::Range { .. } => None,
    }
}

/// Extract all numeric SI fields of `instance` (combining `effective_fields` and
/// assigned `PartDefinition::specs`), keyed by normalized snake_case label.
pub(crate) fn extract_fields_si(
    project: &Project,
    instance: &ComponentInstance,
) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
    if let Ok(effective) = instances::effective_fields(&project.library, instance) {
        for ef in effective {
            let key = normalize_key(&ef.label);
            if key.is_empty() {
                continue;
            }
            if let Some(val) = &ef.value
                && let Some(si) = field_value_to_si(val)
            {
                out.insert(key, si);
            } else if let Some(text) = &ef.text
                && let Some(si) = parse_si_text(text)
            {
                out.insert(key, si);
            }
        }
    }
    // Overlay rated specs from an assigned manufacturer Part (if not already present or more specific).
    if let Some(part_ref) = instance.part
        && let Some(part) = project.library.part(part_ref)
    {
        for spec in &part.definition.specs {
            if let Some(field) = project.library.field(spec.field)
                && let Some(si) = field_value_to_si(&spec.value)
            {
                let key = normalize_key(&field.meta.name);
                if !key.is_empty() {
                    out.entry(key).or_insert(si);
                }
            }
        }
    }
    // Register convenient aliases for common datasheet rating fields.
    const ALIASES: &[(&str, &[&str])] = &[
        (
            "voltage_rating",
            &["rated_voltage", "max_voltage", "voltage", "v_rated"],
        ),
        (
            "current_rating",
            &["rated_current", "max_current", "i_rms", "irms", "current"],
        ),
        ("saturation_current", &["i_sat", "isat"]),
        ("power_rating", &["rated_power", "power"]),
        ("esr", &["max_esr"]),
        ("dcr", &["dc_resistance", "max_dcr"]),
        ("tolerance", &["tol"]),
    ];
    for &(canonical, aliases) in ALIASES {
        if !out.contains_key(canonical) {
            for &alias in aliases {
                if let Some(&v) = out.get(alias) {
                    out.insert(canonical.to_owned(), v);
                    break;
                }
            }
        }
    }
    out
}

/// Extract the primary electrical SI value of `instance` (resistance, capacitance,
/// inductance, frequency, or generic value field), checking typed `FieldValue::Quantity`
/// first and falling back to SI text parsing.
pub fn extract_primary_si(project: &Project, instance: &ComponentInstance) -> Option<f64> {
    if let Ok(effective) = instances::effective_fields(&project.library, instance) {
        // 1. Standard value field (by recorded origin) when standards are loaded.
        if let Ok(stds) = crate::library::standards::get() {
            for ef in &effective {
                if stds.fields.is_value_field(&project.library, ef.field)
                    && let Some(val) = &ef.value
                    && let Some(si) = field_value_to_si(val)
                {
                    return Some(si);
                }
            }
        }
        // 2. Named primary electrical value fields (typed Quantity first).
        const PRIMARY_KEYS: &[&str] = &[
            "resistance",
            "capacitance",
            "inductance",
            "frequency",
            "value",
            "part_value",
        ];
        for wanted in PRIMARY_KEYS {
            for ef in &effective {
                if normalize_key(&ef.label) == *wanted
                    && let Some(val) = &ef.value
                    && let Some(si) = field_value_to_si(val)
                {
                    return Some(si);
                }
            }
        }
        // 3. Any non-rating typed Quantity field.
        for ef in &effective {
            let key = normalize_key(&ef.label);
            if matches!(ef.value, Some(FieldValue::Quantity { .. }))
                && !key.contains("voltage")
                && !key.contains("current")
                && !key.contains("power")
                && !key.contains("temp")
                && !key.contains("tolerance")
                && !key.contains("esr")
                && !key.contains("dcr")
                && let Some(val) = &ef.value
                && let Some(si) = field_value_to_si(val)
            {
                return Some(si);
            }
        }
    }
    // 4. Fallback to rendered value text.
    if let Ok(Some(text)) = instances::value_text(&project.library, instance)
        && let Some(si) = parse_si_text(&text)
    {
        return Some(si);
    }
    None
}

/// Extract normalized package name for `instance` (e.g. `"0402"`, `"0805"`, `"SOT-23-6"`).
pub fn extract_package(project: &Project, instance: &ComponentInstance) -> String {
    if let Ok(resolved) = instances::resolve(&project.library, instance)
        && let Some(physical) = resolved.physical
    {
        let pkg = normalize_package(&physical.package.meta.name);
        if !pkg.is_empty() {
            return pkg;
        }
        let fp = normalize_package(&physical.footprint.meta.name);
        if !fp.is_empty() {
            return fp;
        }
    }
    if let Ok(effective) = instances::effective_fields(&project.library, instance) {
        for ef in effective {
            let key = normalize_key(&ef.label);
            if (key == "package" || key == "footprint" || key == "case")
                && let Some(text) = ef.text
            {
                let norm = normalize_package(&text);
                if !norm.is_empty() {
                    return norm;
                }
            }
        }
    }
    String::new()
}

/// Extract the MPN (or fallback component name) for `instance`.
pub fn extract_mpn(project: &Project, instance: &ComponentInstance) -> String {
    if let Some(part_ref) = instance.part
        && let Some(part) = project.library.part(part_ref)
        && !part.definition.mpn.trim().is_empty()
    {
        return part.definition.mpn.trim().to_owned();
    }
    if let Ok(effective) = instances::effective_fields(&project.library, instance) {
        for ef in effective {
            let key = normalize_key(&ef.label);
            if (key == "mpn" || key == "part_number" || key == "manufacturer_part_number")
                && let Some(text) = ef.text
                && !text.trim().is_empty()
            {
                return text.trim().to_owned();
            }
        }
    }
    project
        .library
        .component(instance.component)
        .map(|c| c.meta.name.trim().to_owned())
        .unwrap_or_default()
}

/// Infer a generic [`SlotRole`] for `instance` from its designator prefix,
/// typed value fields, and terminal count.
pub fn infer_slot_role(project: &Project, instance: &ComponentInstance) -> SlotRole {
    let prefix = project
        .library
        .component(instance.component)
        .map(|c| c.definition.designator_prefix.as_str())
        .filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| {
            let end = instance
                .designator
                .find(|c: char| c.is_ascii_digit())
                .unwrap_or(instance.designator.len());
            &instance.designator[..end]
        })
        .trim()
        .to_ascii_uppercase();

    match prefix.as_str() {
        "R" | "RN" | "RV" => return SlotRole::Resistor,
        "C" => return SlotRole::Capacitor,
        "L" | "FB" => return SlotRole::Inductor,
        "D" | "LED" | "Z" | "TVS" | "VD" => return SlotRole::Diode,
        "Q" | "M" | "VT" => return SlotRole::Transistor,
        "Y" | "X" | "XTAL" => return SlotRole::Crystal,
        "J" | "P" | "CN" | "CON" | "USB" => return SlotRole::Connector,
        "U" | "IC" => return SlotRole::Ic,
        _ => {}
    }

    if let Ok(effective) = instances::effective_fields(&project.library, instance) {
        for ef in &effective {
            match normalize_key(&ef.label).as_str() {
                "resistance" => return SlotRole::Resistor,
                "capacitance" => return SlotRole::Capacitor,
                "inductance" => return SlotRole::Inductor,
                "frequency" => return SlotRole::Crystal,
                _ => {}
            }
        }
    }

    if let Some(comp) = project.library.component(instance.component)
        && comp.definition.terminals.len() >= 4
    {
        return SlotRole::Ic;
    }

    SlotRole::Any
}

// ---------------------------------------------------------------------------
// Netlist Graph Isomorphism Matcher
// ---------------------------------------------------------------------------

struct MemberInfo {
    id: Id,
    designator_key: (String, u64, String),
    role: SlotRole,
    mpn: String,
    component_name: String,
    package: String,
    primary_si: Option<f64>,
    terminal_count: usize,
    /// Lower-case pin alias (terminal name, terminal id, or pad number) -> nets connected on that pin.
    pin_nets: BTreeMap<String, BTreeSet<Id>>,
    /// All nets touching any terminal of this instance (for `"*"` wildcard edges).
    all_nets: BTreeSet<Id>,
    /// All lower-case pin aliases declared by this component (even if unconnected).
    known_pins: BTreeSet<String>,
}

impl MemberInfo {
    fn of(project: &Project, inst: &ComponentInstance) -> Self {
        let role = infer_slot_role(project, inst);
        let mpn = extract_mpn(project, inst);
        let component_name = project
            .library
            .component(inst.component)
            .map(|c| c.meta.name.trim().to_owned())
            .unwrap_or_default();
        let package = extract_package(project, inst);
        let primary_si = extract_primary_si(project, inst);

        // Map TerminalId -> net IDs.
        let mut term_nets: BTreeMap<crate::ids::TerminalId, BTreeSet<Id>> = BTreeMap::new();
        let mut all_nets = BTreeSet::new();
        for net in &*project.nets {
            for ep in &net.terminals {
                if ep.instance == inst.id {
                    term_nets.entry(ep.terminal).or_default().insert(net.id);
                    all_nets.insert(net.id);
                }
            }
        }

        let mut pin_nets: BTreeMap<String, BTreeSet<Id>> = BTreeMap::new();
        let mut known_pins = BTreeSet::new();
        let mut terminal_count = 0usize;

        if let Some(comp) = project.library.component(inst.component) {
            terminal_count = comp.definition.terminals.len();
            for term in &comp.definition.terminals {
                let name_key = term.name.trim().to_ascii_lowercase();
                let id_key = term.id.0.to_string();
                if !name_key.is_empty() {
                    known_pins.insert(name_key.clone());
                }
                known_pins.insert(id_key.clone());
                if let Some(nets) = term_nets.get(&term.id) {
                    if !name_key.is_empty() {
                        pin_nets.entry(name_key).or_default().extend(nets);
                    }
                    pin_nets.entry(id_key).or_default().extend(nets);
                }
            }
        }

        // Also register footprint pad numbers as pin aliases.
        if let Ok(resolved) = instances::resolve(&project.library, inst)
            && let Some(physical) = resolved.physical
        {
            for pad in &physical.footprint.definition.pads {
                let pad_key = pad.number.trim().to_ascii_lowercase();
                if pad_key.is_empty() {
                    continue;
                }
                known_pins.insert(pad_key.clone());
                if let Some(pkg_term) = pad.terminal
                    && let Some(term) = physical.binding.definition.terminal_of(pkg_term)
                    && let Some(nets) = term_nets.get(&term)
                {
                    pin_nets.entry(pad_key).or_default().extend(nets);
                }
            }
        }

        Self {
            id: inst.id,
            designator_key: instances::designator_key(&inst.designator),
            role,
            mpn,
            component_name,
            package,
            primary_si,
            terminal_count,
            pin_nets,
            all_nets,
            known_pins,
        }
    }

    fn nets_for_pin(&self, pin: &str) -> &BTreeSet<Id> {
        static EMPTY: BTreeSet<Id> = BTreeSet::new();
        let p = pin.trim();
        if p == "*" {
            return &self.all_nets;
        }
        self.pin_nets.get(&p.to_ascii_lowercase()).unwrap_or(&EMPTY)
    }

    fn has_pin(&self, pin: &str) -> bool {
        let p = pin.trim();
        if p == "*" {
            return self.terminal_count > 0;
        }
        self.known_pins.contains(&p.to_ascii_lowercase())
    }

    fn matches_mpn_prefix(&self, prefix: &str) -> bool {
        let want = prefix.trim().to_ascii_lowercase();
        if want.is_empty() {
            return true;
        }
        let mpn_low = self.mpn.to_ascii_lowercase();
        let name_low = self.component_name.to_ascii_lowercase();
        mpn_low.starts_with(&want)
            || name_low.starts_with(&want)
            || mpn_low.contains(&want)
            || name_low.contains(&want)
    }
}

/// Ordered candidate score (excluding final `designator_key` tie-breaker).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct HintScore {
    /// MPN prefix match (`2` match, `1` no prefix specified, `0` mismatch).
    mpn: i32,
    /// Explicit role match (`2` exact, `1` `SlotRole::Any`, `0` wildcard member).
    role: i32,
    /// Distinct non-wildcard topology pins present on this member.
    pin_overlap: i32,
    /// Package hint match (`2` exact, `1` substring/no hint, `0` mismatch).
    package: i32,
    /// Quantized negative log-distance to `nominal_si` (higher = closer, `0` = exact).
    value_closeness: i64,
    /// Soft bonus for matching schematic net names to `net_tag`.
    net_tag_bonus: i32,
}

impl HintScore {
    fn add(self, other: Self) -> Self {
        Self {
            mpn: self.mpn + other.mpn,
            role: self.role + other.role,
            pin_overlap: self.pin_overlap + other.pin_overlap,
            package: self.package + other.package,
            value_closeness: self.value_closeness + other.value_closeness,
            net_tag_bonus: self.net_tag_bonus + other.net_tag_bonus,
        }
    }
}

fn role_compatible(slot: &BlueprintSlot, member: &MemberInfo) -> bool {
    slot.role == SlotRole::Any || member.role == SlotRole::Any || member.role == slot.role
}

fn slot_hint_score(
    slot: &BlueprintSlot,
    member: &MemberInfo,
    explicit_pins: &BTreeSet<String>,
) -> HintScore {
    let mpn = match &slot.mpn_prefix {
        Some(prefix) if member.matches_mpn_prefix(prefix) => 2,
        Some(_) => 0,
        None => 1,
    };
    let role = if slot.role != SlotRole::Any && member.role == slot.role {
        2
    } else if slot.role == SlotRole::Any {
        1
    } else {
        0
    };
    let pin_overlap = explicit_pins.iter().filter(|p| member.has_pin(p)).count() as i32;
    let package = match &slot.package_hint {
        Some(hint) => i32::from(package_match_score(&member.package, hint)),
        None => 1,
    };
    let value_closeness = match (slot.nominal_si, member.primary_si) {
        (Some(nom), Some(val)) if nom > 0.0 && val > 0.0 => {
            let log_dist = (val / nom).ln().abs();
            // Quantize to 1e-4 so tiny float jitter never causes false non-ties.
            -((log_dist * 10_000.0).round() as i64)
        }
        (Some(_), _) => -1_000_000,
        (None, _) => 0,
    };
    HintScore {
        mpn,
        role,
        pin_overlap,
        package,
        value_closeness,
        net_tag_bonus: 0,
    }
}

/// Pre-indexed edge between two slot indices.
struct IndexedEdge {
    from_slot: usize,
    from_pin: String,
    to_slot: usize,
    to_pin: String,
    net_tag: Option<String>,
}

/// Match `bp`'s semantic slots onto `block.members` via deterministic bounded
/// backtracking graph isomorphism over schematic [`Net`]s.
pub fn match_blueprint(project: &Project, block: &Block, bp: &BlockBlueprint) -> MatchReport {
    if bp.slots.is_empty() {
        return MatchReport {
            bindings: BTreeMap::new(),
            unmatched_required: Vec::new(),
            ambiguous_slots: Vec::new(),
            confidence: 1.0,
        };
    }

    let members: Vec<MemberInfo> = block
        .members
        .iter()
        .filter_map(|&id| project.instance(id))
        .map(|inst| MemberInfo::of(project, inst))
        .collect();

    let net_names: BTreeMap<Id, String> = project
        .nets
        .iter()
        .map(|n| (n.id, n.name.trim().to_ascii_lowercase()))
        .collect();

    let slot_index: BTreeMap<&str, usize> = bp
        .slots
        .iter()
        .enumerate()
        .map(|(i, s)| (s.name.as_str(), i))
        .collect();

    let mut edges: Vec<IndexedEdge> = Vec::new();
    let mut explicit_pins_by_slot: Vec<BTreeSet<String>> = vec![BTreeSet::new(); bp.slots.len()];
    let mut degree_by_slot: Vec<usize> = vec![0; bp.slots.len()];

    for edge in &bp.topology {
        let (Some(&a), Some(&b)) = (
            slot_index.get(edge.from_slot.as_str()),
            slot_index.get(edge.to_slot.as_str()),
        ) else {
            continue;
        };
        if edge.from_pin.trim() != "*" {
            explicit_pins_by_slot[a].insert(edge.from_pin.trim().to_ascii_lowercase());
        }
        if edge.to_pin.trim() != "*" {
            explicit_pins_by_slot[b].insert(edge.to_pin.trim().to_ascii_lowercase());
        }
        degree_by_slot[a] += 1;
        degree_by_slot[b] += 1;
        edges.push(IndexedEdge {
            from_slot: a,
            from_pin: edge.from_pin.clone(),
            to_slot: b,
            to_pin: edge.to_pin.clone(),
            net_tag: edge
                .net_tag
                .as_deref()
                .map(|t| t.trim().to_ascii_lowercase())
                .filter(|t| !t.is_empty()),
        });
    }

    // Identify anchor slot index.
    let anchor_idx: usize = bp
        .anchor_slot
        .as_deref()
        .and_then(|name| slot_index.get(name).copied())
        .or_else(|| bp.slots.iter().position(|s| s.mpn_prefix.is_some()))
        .or_else(|| bp.slots.iter().position(|s| s.role == SlotRole::Ic))
        .or_else(|| (0..bp.slots.len()).max_by_key(|&i| (degree_by_slot[i], std::cmp::Reverse(i))))
        .unwrap_or(0);

    // Build initial candidate lists and per-(slot, member) base scores.
    let mut base_candidates: Vec<Vec<(usize, HintScore)>> = Vec::with_capacity(bp.slots.len());
    for (s_idx, slot) in bp.slots.iter().enumerate() {
        let mut cands: Vec<(usize, HintScore)> = members
            .iter()
            .enumerate()
            .filter(|(_, m)| role_compatible(slot, m))
            .map(|(m_idx, m)| {
                (
                    m_idx,
                    slot_hint_score(slot, m, &explicit_pins_by_slot[s_idx]),
                )
            })
            .collect();

        // If `mpn_prefix` is set on this slot and at least one candidate matches it, restrict to matches.
        if slot.mpn_prefix.is_some() && cands.iter().any(|(_, sc)| sc.mpn == 2) {
            cands.retain(|(_, sc)| sc.mpn == 2);
        }

        // Order candidates best-first for faster pruning & deterministic exploration.
        cands.sort_by(|(ma, sa), (mb, sb)| {
            sb.cmp(sa).then_with(|| {
                members[*ma]
                    .designator_key
                    .cmp(&members[*mb].designator_key)
            })
        });
        base_candidates.push(cands);
    }

    // Backtracking search state.
    struct SearchCtx<'a> {
        slots: &'a [BlueprintSlot],
        members: &'a [MemberInfo],
        edges: &'a [IndexedEdge],
        net_names: &'a BTreeMap<Id, String>,
        base_candidates: &'a [Vec<(usize, HintScore)>],
        anchor_idx: usize,
        steps: usize,
        best_key: Option<(usize, usize, HintScore)>,
        /// All optimal assignments achieving `best_key` (up to a small cap for ambiguity detection).
        best_solutions: Vec<Vec<Option<usize>>>,
    }

    impl<'a> SearchCtx<'a> {
        /// Check whether assigning `slot_idx -> m_idx` satisfies every topology edge
        /// whose other endpoint is already assigned, updating `tag_nets` consistently.
        /// Returns `Some((updated_tag_nets, net_tag_bonus))` if consistent, else `None`.
        fn check_edges(
            &self,
            slot_idx: usize,
            m_idx: usize,
            assigned: &[Option<usize>],
            tag_nets: &BTreeMap<String, Id>,
        ) -> Option<(BTreeMap<String, Id>, i32)> {
            let member = &self.members[m_idx];
            let mut next_tags = tag_nets.clone();
            let mut bonus = 0_i32;

            // Track which net each incident edge uses on `slot_idx` so a 2-pin passive
            // with distinct `net_tag`s must connect distinct nets on its two pins.
            let mut passive_tag_to_net: Vec<(Option<&str>, Id)> = Vec::new();

            for edge in self.edges {
                let (my_pin, other_slot, other_pin) = if edge.from_slot == slot_idx {
                    (&edge.from_pin, edge.to_slot, &edge.to_pin)
                } else if edge.to_slot == slot_idx {
                    (&edge.to_pin, edge.from_slot, &edge.from_pin)
                } else {
                    continue;
                };

                // Handle self-edges defensively.
                let other_m = if other_slot == slot_idx {
                    m_idx
                } else {
                    match assigned[other_slot] {
                        Some(om) => om,
                        None => continue,
                    }
                };

                let my_nets = member.nets_for_pin(my_pin);
                let other_nets = self.members[other_m].nets_for_pin(other_pin);

                let chosen_net = if let Some(ref tag) = edge.net_tag {
                    if let Some(&fixed_net) = next_tags.get(tag) {
                        if my_nets.contains(&fixed_net) && other_nets.contains(&fixed_net) {
                            fixed_net
                        } else {
                            return None;
                        }
                    } else {
                        // Pick a shared net, preferring one whose name matches `tag`.
                        let mut candidates: Vec<Id> =
                            my_nets.intersection(other_nets).copied().collect();
                        if candidates.is_empty() {
                            return None;
                        }
                        // Avoid reusing a net already claimed by a different `net_tag` on either
                        // 2-pin wildcard endpoint (e.g. an inductor's `sw` vs `vout` pins).
                        let mut forbidden_nets = BTreeSet::new();
                        if member.terminal_count == 2 && my_pin.trim() == "*" {
                            for &(prev_tag, prev_net) in &passive_tag_to_net {
                                if prev_tag != Some(tag.as_str()) {
                                    forbidden_nets.insert(prev_net);
                                }
                            }
                        }
                        for other_edge in self.edges {
                            let Some(ref ot) = other_edge.net_tag else {
                                continue;
                            };
                            if ot == tag {
                                continue;
                            }
                            let Some(&claimed) = next_tags.get(ot) else {
                                continue;
                            };
                            let touches_self_wildcard = member.terminal_count == 2
                                && my_pin.trim() == "*"
                                && ((other_edge.from_slot == slot_idx
                                    && other_edge.from_pin.trim() == "*")
                                    || (other_edge.to_slot == slot_idx
                                        && other_edge.to_pin.trim() == "*"));
                            let touches_other_wildcard = self.members[other_m].terminal_count == 2
                                && other_pin.trim() == "*"
                                && ((other_edge.from_slot == other_slot
                                    && other_edge.from_pin.trim() == "*")
                                    || (other_edge.to_slot == other_slot
                                        && other_edge.to_pin.trim() == "*"));
                            if touches_self_wildcard || touches_other_wildcard {
                                forbidden_nets.insert(claimed);
                            }
                        }
                        if !forbidden_nets.is_empty() {
                            candidates.retain(|n| !forbidden_nets.contains(n));
                            if candidates.is_empty() {
                                return None;
                            }
                        }
                        candidates.sort_by_key(|nid| {
                            let name_hit = self
                                .net_names
                                .get(nid)
                                .is_some_and(|nm| nm == tag || nm.contains(tag.as_str()));
                            (!name_hit, *nid)
                        });
                        let chosen = candidates[0];
                        next_tags.insert(tag.clone(), chosen);
                        chosen
                    }
                } else {
                    my_nets.intersection(other_nets).next().copied()?
                };

                if let Some(ref tag) = edge.net_tag {
                    if self
                        .net_names
                        .get(&chosen_net)
                        .is_some_and(|nm| nm == tag || nm.contains(tag.as_str()))
                    {
                        bonus += 1;
                    }
                    // Verify distinct tags on a 2-pin passive map to distinct nets.
                    if member.terminal_count == 2 && my_pin.trim() == "*" {
                        for &(prev_tag, prev_net) in &passive_tag_to_net {
                            if prev_tag != Some(tag.as_str()) && prev_net == chosen_net {
                                return None;
                            }
                        }
                    }
                    passive_tag_to_net.push((Some(tag.as_str()), chosen_net));
                }
            }

            // Also verify no existing assigned 2-pin passive neighbor was forced onto identical nets
            // for distinct tags.
            Some((next_tags, bonus))
        }

        fn dfs(
            &mut self,
            state: &mut SearchState,
            tag_nets: &BTreeMap<String, Id>,
            req_matched: usize,
            opt_matched: usize,
            score: HintScore,
        ) {
            if self.steps >= MAX_MATCH_STEPS {
                return;
            }
            self.steps += 1;

            // Prune if even matching every remaining slot cannot beat `best_key`'s matched counts.
            let mut rem_req = 0usize;
            let mut rem_opt = 0usize;
            for (i, s) in self.slots.iter().enumerate() {
                if !state.decided[i] {
                    if s.optional {
                        rem_opt += 1;
                    } else {
                        rem_req += 1;
                    }
                }
            }
            if let Some((best_req, best_opt, _)) = self.best_key
                && (req_matched + rem_req < best_req
                    || (req_matched + rem_req == best_req && opt_matched + rem_opt < best_opt))
            {
                return;
            }

            // Choose next undecided slot: anchor first, then MRV among required slots, then optional slots.
            let next_slot = if !state.decided[self.anchor_idx] {
                Some(self.anchor_idx)
            } else {
                let mut best_pick: Option<(bool, usize, usize)> = None;
                for (i, slot) in self.slots.iter().enumerate() {
                    if state.decided[i] {
                        continue;
                    }
                    let valid_count = self.base_candidates[i]
                        .iter()
                        .filter(|&&(m_idx, _)| {
                            !state.used_members[m_idx]
                                && self
                                    .check_edges(i, m_idx, &state.assigned, tag_nets)
                                    .is_some()
                        })
                        .count();
                    let key = (slot.optional, valid_count, i);
                    if best_pick.is_none_or(|b| key < b) {
                        best_pick = Some(key);
                    }
                }
                best_pick.map(|(_, _, idx)| idx)
            };

            let Some(slot_idx) = next_slot else {
                // Leaf: compare with best solution so far.
                let leaf_key = (req_matched, opt_matched, score);
                match self.best_key {
                    None => {
                        self.best_key = Some(leaf_key);
                        self.best_solutions.clear();
                        self.best_solutions.push(state.assigned.clone());
                    }
                    Some(prev) if leaf_key > prev => {
                        self.best_key = Some(leaf_key);
                        self.best_solutions.clear();
                        self.best_solutions.push(state.assigned.clone());
                    }
                    Some(prev) if leaf_key == prev && self.best_solutions.len() < 16 => {
                        self.best_solutions.push(state.assigned.clone());
                    }
                    _ => {}
                }
                return;
            };

            state.decided[slot_idx] = true;
            let is_optional = self.slots[slot_idx].optional;

            let mut tried_any = false;
            for &(m_idx, base_score) in &self.base_candidates[slot_idx] {
                if state.used_members[m_idx] {
                    continue;
                }
                let Some((next_tags, tag_bonus)) =
                    self.check_edges(slot_idx, m_idx, &state.assigned, tag_nets)
                else {
                    continue;
                };
                tried_any = true;
                state.assigned[slot_idx] = Some(m_idx);
                state.used_members[m_idx] = true;
                let mut delta = base_score;
                delta.net_tag_bonus += tag_bonus;
                let (next_req, next_opt) = if is_optional {
                    (req_matched, opt_matched + 1)
                } else {
                    (req_matched + 1, opt_matched)
                };
                self.dfs(state, &next_tags, next_req, next_opt, score.add(delta));
                state.used_members[m_idx] = false;
                state.assigned[slot_idx] = None;
            }

            // Allow leaving the slot unmatched (always for optional slots, or for required slots
            // so partial matches still report cleanly when a companion part is missing!).
            if is_optional
                || !tried_any
                || self
                    .best_key
                    .is_none_or(|(br, _, _)| req_matched + rem_req > br)
            {
                self.dfs(state, tag_nets, req_matched, opt_matched, score);
            }

            state.decided[slot_idx] = false;
        }
    }

    struct SearchState {
        assigned: Vec<Option<usize>>,
        decided: Vec<bool>,
        used_members: Vec<bool>,
    }

    let mut ctx = SearchCtx {
        slots: &bp.slots,
        members: &members,
        edges: &edges,
        net_names: &net_names,
        base_candidates: &base_candidates,
        anchor_idx,
        steps: 0,
        best_key: None,
        best_solutions: Vec::new(),
    };
    let mut state = SearchState {
        assigned: vec![None; bp.slots.len()],
        decided: vec![false; bp.slots.len()],
        used_members: vec![false; members.len()],
    };
    let empty_tags = BTreeMap::new();
    ctx.dfs(&mut state, &empty_tags, 0, 0, HintScore::default());

    // Pick the lexicographically deterministic winner among tied optimal solutions
    // by `(designator_key)` across slots in declaration order.
    let winner: Vec<Option<usize>> = ctx
        .best_solutions
        .iter()
        .min_by(|a, b| {
            for (sa, sb) in a.iter().zip(b.iter()) {
                let ord = match (sa, sb) {
                    (Some(ma), Some(mb)) => members[*ma]
                        .designator_key
                        .cmp(&members[*mb].designator_key),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                };
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            std::cmp::Ordering::Equal
        })
        .cloned()
        .unwrap_or_else(|| vec![None; bp.slots.len()]);

    // Any slot whose assignment differs across tied optimal solutions is ambiguous.
    let mut ambiguous_slots = Vec::new();
    if ctx.best_solutions.len() > 1 {
        for (i, slot) in bp.slots.iter().enumerate() {
            let first = ctx.best_solutions[0][i];
            if ctx.best_solutions[1..].iter().any(|sol| sol[i] != first) {
                ambiguous_slots.push(slot.name.clone());
            }
        }
    }

    let mut bindings = BTreeMap::new();
    let mut unmatched_required = Vec::new();
    let mut total_required = 0usize;
    let mut matched_required = 0usize;
    let mut matched_total = 0usize;

    for (i, slot) in bp.slots.iter().enumerate() {
        if !slot.optional {
            total_required += 1;
        }
        if let Some(m_idx) = winner[i] {
            bindings.insert(slot.name.clone(), members[m_idx].id);
            matched_total += 1;
            if !slot.optional {
                matched_required += 1;
            }
        } else if !slot.optional {
            unmatched_required.push(slot.name.clone());
        }
    }

    let base_conf = if total_required > 0 {
        matched_required as f64 / total_required as f64
    } else {
        matched_total as f64 / bp.slots.len() as f64
    };
    let penalty = 0.05 * ambiguous_slots.len() as f64;
    let confidence = (base_conf - penalty).clamp(0.0, 1.0);

    MatchReport {
        bindings,
        unmatched_required,
        ambiguous_slots,
        confidence,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_package_handles_multibyte_utf8_without_panicking() {
        assert_eq!(normalize_package("QFN-16 3×3mm"), "QFN-16 3×3mm");
        assert_eq!(
            normalize_package("Chip resistor 1.6 × 0.8 mm"),
            "Chip resistor 1.6 × 0.8 mm"
        );
        assert_eq!(normalize_package("10µF"), "10µF");
        assert_eq!(normalize_package("100Ω"), "100Ω");
        assert_eq!(normalize_package("SOT-23–6"), "SOT-23–6");
        assert_eq!(normalize_package("10µF 0603"), "0603");
        assert_eq!(normalize_package("100Ω 0402"), "0402");
        assert_eq!(normalize_package("Chip 0402 (1005 Metric)"), "0402");
        assert_eq!(normalize_package("R_0805_2012Metric"), "0805");
        assert_eq!(normalize_package("10603 0603"), "0603");
        assert_eq!(normalize_package("R106030"), "R106030");
    }
}
