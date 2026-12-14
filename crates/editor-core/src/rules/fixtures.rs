//! Test profiles, built only for tests (`test-fixtures`). Each is a
//! profile file whose source says it is a fixture: none is shipped, offered
//! or a fabricator's capability.
use super::{ProfileFile, ProjectRules, RuleKey, RuleProfile, RuleValue};
use crate::diagnostics::{Error, Result};
use crate::units::{Angle, Nm};
use serde_json::Value;

/// The values Sparksmith's checks used before profiles were files (0.2 mm
/// copper clearance, 0.3/0.6 mm vias, tented), kept so the tests that
/// measure against them still do. Not a fabricator's numbers.
pub const PROTOTYPE_JSON: &str = include_str!("fixtures/prototype.json");

/// A second, finer test profile for switching tests.
pub const FINE_JSON: &str = include_str!("fixtures/fine.json");

/// The profile of a profile file's text.
///
/// For test fixtures read from `library/profiles/` while parallel branches
/// have not yet merged `v02/library-data`, this accepts the migrated integer
/// format first and falls back to normalizing pre-migration mm values in test
/// builds only. Production code strictly deserializes `ProfileFile` directly.
pub fn parse(json: &str) -> Result<RuleProfile> {
    if let Ok(file) = serde_json::from_str::<ProfileFile>(json) {
        return Ok(file.profile);
    }
    let mut val: Value = serde_json::from_str(json)
        .map_err(|e| Error::Invalid(format!("a fixture profile does not parse: {e}")))?;
    normalize_legacy_profile(&mut val);
    serde_json::from_value::<ProfileFile>(val)
        .map(|file| file.profile)
        .map_err(|e| Error::Invalid(format!("a fixture profile does not parse: {e}")))
}

fn mm_to_nm(v: &Value) -> Option<Value> {
    let f = v.as_f64()?;
    Nm::from_mm_f64_rounded(f)
        .ok()
        .map(|n| Value::from(n.get()))
}

fn um_to_nm(v: &Value) -> Option<Value> {
    let f = v.as_f64()?;
    Nm::from_um_f64_rounded(f)
        .ok()
        .map(|n| Value::from(n.get()))
}

fn normalize_rule_value(key: RuleKey, v: &mut Value) {
    match key.kind() {
        RuleValue::Length(_) => {
            if v.is_f64()
                && let Some(nm) = mm_to_nm(v)
            {
                *v = nm;
            }
        }
        RuleValue::Area(_) => {
            if let Some(f) = v.as_f64() {
                *v = Value::from((f * 1_000_000.0).round() as u64);
            }
        }
        RuleValue::Angle(_) => {
            if let Some(f) = v.as_f64()
                && let Ok(a) = Angle::from_degrees_f64_rounded(f)
            {
                *v = Value::from(a.millidegrees());
            }
        }
        RuleValue::ViaTenting(_) => {
            if let Some(b) = v.as_bool() {
                *v = Value::from(if b { "both" } else { "none" });
            }
        }
        _ => {}
    }
}

fn normalize_legacy_profile(root: &mut Value) {
    let Some(fp) = root.get_mut("fab_profile").and_then(Value::as_object_mut) else {
        return;
    };
    if let Some(df) = fp.get_mut("drill_files").and_then(Value::as_object_mut)
        && let Some(val) = df.remove("pth_allowance")
        && let Some(nm) = mm_to_nm(&val)
    {
        df.insert("pth_allowance_nm".into(), nm);
    }
    if let Some(charges) = fp.get_mut("charges").and_then(Value::as_array_mut) {
        for c in charges {
            if let Some(when) = c.get_mut("when").and_then(Value::as_object_mut) {
                for (old, new) in [
                    ("drill_below_mm", "drill_below_nm"),
                    ("diameter_below_mm", "diameter_below_nm"),
                    ("diameter_at_most_mm", "diameter_at_most_nm"),
                ] {
                    if let Some(v) = when.remove(old)
                        && let Some(nm) = mm_to_nm(&v)
                    {
                        when.insert(new.into(), nm);
                    }
                }
            }
        }
    }
    if let Some(options) = fp.get_mut("options").and_then(Value::as_array_mut) {
        for opt in options {
            if let Some(choices) = opt.get_mut("choices").and_then(Value::as_array_mut) {
                for ch in choices {
                    if let Some(obj) = ch.as_object_mut() {
                        if let Some(v) = obj.remove("outer_copper_um")
                            && let Some(nm) = um_to_nm(&v)
                        {
                            obj.insert("outer_copper_nm".into(), nm);
                        }
                        if let Some(req) = obj.get_mut("requires").and_then(Value::as_object_mut)
                            && let Some(v) = req.remove("board_thickness_max_mm")
                            && let Some(nm) = mm_to_nm(&v)
                        {
                            req.insert("board_thickness_max_nm".into(), nm);
                        }
                    }
                }
            }
        }
    }
    if let Some(rules) = fp.get_mut("rules").and_then(Value::as_object_mut) {
        if let Some(tent) = rules.remove("tent_vias") {
            rules.insert("via_tenting".into(), tent);
        }
        let keys: Vec<String> = rules.keys().cloned().collect();
        for name in keys {
            let Some(key) = RuleKey::from_name(&name) else {
                continue;
            };
            if let Some(entry) = rules.get_mut(&name).and_then(Value::as_object_mut) {
                if let Some(v) = entry.get_mut("value") {
                    normalize_rule_value(key, v);
                }
                if let Some(u) = entry.get_mut("unclear").and_then(Value::as_object_mut)
                    && let Some(to) = u.get_mut("to")
                {
                    normalize_rule_value(key, to);
                }
                if let Some(cases) = entry.get_mut("cases").and_then(Value::as_array_mut) {
                    for case in cases {
                        if let Some(cobj) = case.as_object_mut() {
                            if let Some(v) = cobj.get_mut("value") {
                                normalize_rule_value(key, v);
                            }
                            if let Some(u) = cobj.get_mut("unclear").and_then(Value::as_object_mut)
                                && let Some(to) = u.get_mut("to")
                            {
                                normalize_rule_value(key, to);
                            }
                        }
                    }
                }
            }
        }
    }
}

/// [`PROTOTYPE_JSON`]'s profile.
pub fn prototype() -> Result<RuleProfile> {
    serde_json::from_str::<ProfileFile>(PROTOTYPE_JSON)
        .map(|file| file.profile)
        .map_err(|e| Error::Invalid(format!("prototype fixture does not parse: {e}")))
}

/// [`FINE_JSON`]'s profile.
pub fn fine() -> Result<RuleProfile> {
    serde_json::from_str::<ProfileFile>(FINE_JSON)
        .map(|file| file.profile)
        .map_err(|e| Error::Invalid(format!("fine fixture does not parse: {e}")))
}

/// The sourced JLCPCB profile shipped in `library/profiles/` (read here as test data only).
pub const JLCPCB_EXAMPLE_JSON: &str =
    include_str!("../../../../library/profiles/jlcpcb-2-layer.json");

/// [`JLCPCB_EXAMPLE_JSON`]'s profile.
pub fn jlcpcb_example() -> Result<RuleProfile> {
    parse(JLCPCB_EXAMPLE_JSON)
}

/// Project rules on [`prototype`].
pub fn rules() -> Result<ProjectRules> {
    Ok(ProjectRules {
        profile: Some(prototype()?),
        ..ProjectRules::default()
    })
}
