//! The package's values as the model reads them off the drawing: each
//! length as printed with its unit ("2.90 mm", "114 mil"), a printed
//! range as its least and greatest ({"min": "2.75 mm", "max": "3.05 mm"}).
//! The plugin converts them to the generator's nanometres and takes the
//! middle of a range, so the model does no arithmetic. Integer arithmetic
//! only: no float reaches a module.
use crate::values::mm;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;
use sparksmith_generator_sdk::step::serde::de::{self, IgnoredAny, MapAccess, Visitor};
use sparksmith_generator_sdk::step::serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Tolerance bounds read from a printed length or range, in nanometres.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bounds {
    pub min: Option<i64>,
    pub nom: Option<i64>,
    pub max: Option<i64>,
}

/// A derived pad-row centre span with a traceable arithmetic expression
/// referencing the printed inputs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DerivedSpan {
    /// Centre-to-centre span between opposite pad rows, in nanometres.
    pub center_span_nm: i64,
    /// Optional implied pad length `(outer - inner) / 2`, in nanometres.
    pub pad_length_nm: Option<i64>,
    /// Human-readable traceable expression, e.g. `"(7.75 + 6.00) / 2 = 6.875 mm"`.
    pub expression: String,
}

/// An outward per-side pad-row offset derived from target and baseline row
/// spans, with a traceable arithmetic expression.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DerivedOffset {
    /// Outward offset per side, in nanometres (negative is inward).
    pub offset_nm: i64,
    /// Human-readable traceable expression, e.g. `"(5.4 - 5.165) / 2 = 0.1175 mm"`.
    pub expression: String,
}

/// Converted generator parameters together with any printed `[min, max]`
/// tolerance bounds and traceable derived row-span expressions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConvertedParams {
    pub params: BTreeMap<String, Param>,
    pub bounds: BTreeMap<String, Bounds>,
    pub derived_spans: BTreeMap<String, DerivedSpan>,
}

/// Divide `value` by 2, rounding half away from zero.
fn half_round(value: i64) -> i64 {
    if value >= 0 {
        value.saturating_add(1) / 2
    } else {
        value.saturating_sub(1) / 2
    }
}

/// Split a printed length into `(number_part, unit_part)`.
fn split_number_unit(text: &str) -> (&str, &str) {
    let text = text.trim();
    let split = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    (number.trim(), unit.trim())
}

/// Parse a single length without `±`, returning `(nm, unit)`.
fn single_length_nm(text: &str) -> Option<(i64, &str)> {
    let (number, unit) = split_number_unit(text);
    // The number in millionths of the unit.
    let millionths = crate::values::nm(number.trim_start_matches('+'))?;
    let nm = match unit {
        "" | "mm" => Some(millionths),
        "µm" | "um" | "μm" => Some(millionths / 1_000),
        // 1 mil = 25.4 µm; 1 in = 25.4 mm.
        "mil" | "mils" => millionths.checked_mul(254)?.checked_div(10_000),
        "in" | "inch" | "\"" => millionths.checked_mul(254)?.checked_div(10),
        _ => None,
    }?;
    Some((nm, unit))
}

/// Format a printed length for a traceable mm expression: keep the printed
/// millimetre digits when already printed in mm (e.g. `"6.00 mm"` -> `"6.00"`),
/// otherwise render the converted millimetre value.
fn printed_mm_token(text: &str, nm: i64) -> String {
    let (number, unit) = split_number_unit(text);
    if matches!(unit, "" | "mm") && !number.is_empty() {
        number.trim_start_matches('+').to_string()
    } else {
        mm(nm)
    }
}

/// A length as printed, in nanometres, together with any `±` tolerance bounds.
pub fn length_bounds_nm(text: &str) -> Option<(i64, Bounds)> {
    let text = text.trim();
    if let Some((nominal_raw, tol_raw)) = text.split_once('±') {
        let (nom_num, nom_unit) = split_number_unit(nominal_raw);
        let (tol_num, tol_unit) = split_number_unit(tol_raw);
        let nom_effective = if nom_unit.is_empty() && !tol_unit.is_empty() {
            format!("{nom_num} {tol_unit}")
        } else {
            nominal_raw.trim().to_string()
        };
        let (nominal_nm, resolved_nom_unit) = single_length_nm(&nom_effective)?;
        let tol_effective = if tol_unit.is_empty() && !resolved_nom_unit.is_empty() {
            format!("{tol_num} {resolved_nom_unit}")
        } else {
            tol_raw.trim().to_string()
        };
        let (tol_nm, _) = single_length_nm(&tol_effective)?;
        let tol_abs = tol_nm.abs();
        let min = nominal_nm.checked_sub(tol_abs)?;
        let max = nominal_nm.checked_add(tol_abs)?;
        return Some((
            nominal_nm,
            Bounds {
                min: Some(min),
                nom: Some(nominal_nm),
                max: Some(max),
            },
        ));
    }
    let (nm, _) = single_length_nm(text)?;
    Some((nm, Bounds::default()))
}

/// A length as printed, in nanometres: a number with up to six decimals
/// and a unit (mm, µm or um, mil, in); a bare number is millimetres. A
/// nominal with its tolerance (`22±0.2`, `3.5 ± 0.15 mm`) is its nominal,
/// in the unit printed after either. None when it does not read.
pub fn length_nm(text: &str) -> Option<i64> {
    length_bounds_nm(text).map(|(nm, _)| nm)
}

/// Derive a centre-to-centre pad-row span from explicit printed inner and
/// outer land-pattern extents (e.g. `inner = "6.00 mm"`, `outer = "7.75 mm"`
/// → `(7.75 + 6.00) / 2 = 6.875 mm`, pad length `0.875 mm`).
pub fn derive_row_span_from_extents(
    inner_text: &str,
    outer_text: &str,
) -> Result<DerivedSpan, String> {
    let inner_nm = length_nm(inner_text).ok_or_else(|| {
        format!("inner extent \"{inner_text}\" is not a length as printed (e.g. \"6.00 mm\")")
    })?;
    let outer_nm = length_nm(outer_text).ok_or_else(|| {
        format!("outer extent \"{outer_text}\" is not a length as printed (e.g. \"7.75 mm\")")
    })?;
    if outer_nm <= inner_nm {
        return Err(format!(
            "outer extent {} mm must exceed inner extent {} mm",
            mm(outer_nm),
            mm(inner_nm)
        ));
    }
    let sum = outer_nm
        .checked_add(inner_nm)
        .ok_or_else(|| "land extents overflow nanometre range".to_string())?;
    let diff = outer_nm
        .checked_sub(inner_nm)
        .ok_or_else(|| "land extents overflow nanometre range".to_string())?;
    let center_span_nm = half_round(sum);
    let pad_length_nm = half_round(diff);
    let outer_tok = printed_mm_token(outer_text, outer_nm);
    let inner_tok = printed_mm_token(inner_text, inner_nm);
    let expression = format!(
        "({outer_tok} + {inner_tok}) / 2 = {} mm",
        mm(center_span_nm)
    );
    Ok(DerivedSpan {
        center_span_nm,
        pad_length_nm: Some(pad_length_nm),
        expression,
    })
}

/// Derive a centre-to-centre pad-row span from a single printed extent
/// (outer or inner) and a printed pad length.
#[allow(dead_code)]
pub fn derive_row_span_from_extent_and_pad(
    extent_text: &str,
    pad_length_text: &str,
    is_outer: bool,
) -> Result<DerivedSpan, String> {
    let extent_nm = length_nm(extent_text).ok_or_else(|| {
        format!("land extent \"{extent_text}\" is not a length as printed (e.g. \"7.75 mm\")")
    })?;
    let pad_nm = length_nm(pad_length_text).ok_or_else(|| {
        format!("pad length \"{pad_length_text}\" is not a length as printed (e.g. \"0.875 mm\")")
    })?;
    if pad_nm <= 0 {
        return Err("pad length must be positive".into());
    }
    let (center_span_nm, op) = if is_outer {
        if extent_nm <= pad_nm {
            return Err(format!(
                "outer extent {} mm must exceed pad length {} mm",
                mm(extent_nm),
                mm(pad_nm)
            ));
        }
        (
            extent_nm
                .checked_sub(pad_nm)
                .ok_or_else(|| "land span overflow".to_string())?,
            "-",
        )
    } else {
        (
            extent_nm
                .checked_add(pad_nm)
                .ok_or_else(|| "land span overflow".to_string())?,
            "+",
        )
    };
    let ext_tok = printed_mm_token(extent_text, extent_nm);
    let pad_tok = printed_mm_token(pad_length_text, pad_nm);
    let expression = format!("({ext_tok} {op} {pad_tok}) = {} mm", mm(center_span_nm));
    Ok(DerivedSpan {
        center_span_nm,
        pad_length_nm: Some(pad_nm),
        expression,
    })
}

/// Derive the outward per-side pad-row offset from a target centre-to-centre
/// row span and a baseline row span, with a traceable arithmetic expression.
#[allow(dead_code)]
pub fn derive_row_offset(target_span_nm: i64, base_span_nm: i64) -> DerivedOffset {
    let diff = target_span_nm.saturating_sub(base_span_nm);
    let offset_nm = half_round(diff);
    let expression = format!(
        "({} - {}) / 2 = {} mm",
        mm(target_span_nm),
        mm(base_span_nm),
        mm(offset_nm)
    );
    DerivedOffset {
        offset_nm,
        expression,
    }
}

/// One parameter as the model gave it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Given {
    Whole(i64),
    Text(String),
    Flag(bool),
    /// A printed range: its least, optional nominal/typical, and greatest, as printed.
    Range {
        min: Option<String>,
        nom: Option<String>,
        max: Option<String>,
    },
    /// Explicit inner and outer land-pattern extents, as printed:
    /// `{"inner": "6.00 mm", "outer": "7.75 mm"}`.
    Extent {
        inner: String,
        outer: String,
    },
    /// Anything else (a list, an object of other fields).
    Other,
}

impl<'de> Deserialize<'de> for Given {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Seen;
        impl<'de> Visitor<'de> for Seen {
            type Value = Given;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a value as printed")
            }
            fn visit_bool<E>(self, v: bool) -> Result<Given, E> {
                Ok(Given::Flag(v))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Given, E> {
                Ok(Given::Whole(v))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Given, E> {
                i64::try_from(v)
                    .map(Given::Whole)
                    .map_err(|_| E::custom("too large"))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Given, E> {
                Ok(Given::Other)
            }
            fn visit_unit<E>(self) -> Result<Given, E> {
                Ok(Given::Other)
            }
            fn visit_none<E>(self) -> Result<Given, E> {
                Ok(Given::Other)
            }
            fn visit_str<E>(self, v: &str) -> Result<Given, E> {
                Ok(Given::Text(v.to_string()))
            }
            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Given, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Given::Other)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Given, A::Error> {
                let (mut min, mut nom, mut max, mut inner, mut outer, mut other) =
                    (None, None, None, None, None, false);
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "min" => min = Some(map.next_value::<Given>()?),
                        "nom" | "nominal" | "typ" => nom = Some(map.next_value::<Given>()?),
                        "max" => max = Some(map.next_value::<Given>()?),
                        "inner" => inner = Some(map.next_value::<Given>()?),
                        "outer" => outer = Some(map.next_value::<Given>()?),
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                            other = true;
                        }
                    }
                }
                let text = |g: Option<Given>| match g {
                    Some(Given::Text(t)) => Ok(Some(t)),
                    Some(Given::Whole(n)) => Ok(Some(n.to_string())),
                    None => Ok(None),
                    Some(_) => Err(()),
                };
                if !other && min.is_none() && nom.is_none() && max.is_none() {
                    if let (Ok(Some(inner)), Ok(Some(outer))) = (text(inner), text(outer)) {
                        return Ok(Given::Extent { inner, outer });
                    }
                    return Ok(Given::Other);
                }
                if !other
                    && inner.is_none()
                    && outer.is_none()
                    && let (Ok(min), Ok(nom), Ok(max)) = (text(min), text(nom), text(max))
                    && (min.is_some() || nom.is_some() || max.is_some())
                {
                    return Ok(Given::Range { min, nom, max });
                }
                Ok(Given::Other)
            }
        }
        deserializer.deserialize_any(Seen)
    }
}

/// One of `stated`'s single values: `{"value": …}` as asked, or a bare
/// number in its place.
#[derive(Clone, Copy, Debug, Default)]
pub struct One {
    pub value: bool,
    pub bare: bool,
}

impl<'de> Deserialize<'de> for One {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Seen;
        impl<'de> Visitor<'de> for Seen {
            type Value = One;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("{\"value\": …}")
            }
            fn visit_str<E>(self, _: &str) -> Result<One, E> {
                Ok(One {
                    value: false,
                    bare: true,
                })
            }
            fn visit_i64<E>(self, _: i64) -> Result<One, E> {
                Ok(One {
                    value: false,
                    bare: true,
                })
            }
            fn visit_u64<E>(self, _: u64) -> Result<One, E> {
                Ok(One {
                    value: false,
                    bare: true,
                })
            }
            fn visit_f64<E>(self, _: f64) -> Result<One, E> {
                Ok(One {
                    value: false,
                    bare: true,
                })
            }
            fn visit_unit<E>(self) -> Result<One, E> {
                Ok(One::default())
            }
            fn visit_none<E>(self) -> Result<One, E> {
                Ok(One::default())
            }
            fn visit_bool<E>(self, _: bool) -> Result<One, E> {
                Ok(One::default())
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<One, A::Error> {
                let mut one = One::default();
                while let Some(key) = map.next_key::<String>()? {
                    map.next_value::<IgnoredAny>()?;
                    one.value |= key == "value";
                }
                Ok(one)
            }
        }
        deserializer.deserialize_any(Seen)
    }
}

/// A parameter as the generator takes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub enum Param {
    Whole(i64),
    Text(String),
    Flag(bool),
}

/// The parameters as the generator's call carries them: each a bare
/// value.
pub struct Bare<'a>(pub &'a BTreeMap<String, Param>);

impl Serialize for Bare<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use sparksmith_generator_sdk::step::serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in self.0 {
            match value {
                Param::Whole(n) => map.serialize_entry(key, n)?,
                Param::Text(t) => map.serialize_entry(key, t)?,
                Param::Flag(b) => map.serialize_entry(key, b)?,
            }
        }
        map.end()
    }
}

/// The model's values in the generator's units, together with printed
/// tolerance bounds and traceable derived row-span expressions.
pub fn convert_with_trace(
    given: &BTreeMap<String, Given>,
    lengths: &[String],
) -> Result<ConvertedParams, String> {
    let mut out = BTreeMap::new();
    let mut bounds = BTreeMap::new();
    let mut derived_spans = BTreeMap::new();
    let mut wrong = Vec::new();
    let has_length = |name: &str| lengths.iter().any(|l| l == name);
    let read = |key: &str, text: &str, wrong: &mut Vec<String>| {
        let parsed = length_bounds_nm(text);
        if parsed.is_none() {
            wrong.push(format!(
                "{key}: \"{text}\" is not a length as printed (give it with its unit, such as \"2.90 mm\")"
            ));
        }
        parsed
    };
    for (key, value) in given {
        let length = has_length(key);
        let param = match (length, value) {
            (true, Given::Text(text)) => {
                if let Some((nm, b)) = read(key, text, &mut wrong) {
                    if b.min.is_some() || b.max.is_some() {
                        bounds.insert(key.clone(), b);
                    }
                    if let Some(max_nm) = b.max {
                        let max_key = format!("{key}_max");
                        if has_length(&max_key) && !given.contains_key(&max_key) {
                            out.entry(max_key).or_insert(Param::Whole(max_nm));
                        }
                    }
                    if key == "standoff"
                        && let Some(min_nm) = b.min
                        && has_length("min_standoff")
                        && !given.contains_key("min_standoff")
                    {
                        out.entry("min_standoff".into())
                            .or_insert(Param::Whole(min_nm));
                    }
                    Some(Param::Whole(nm))
                } else {
                    None
                }
            }
            (true, Given::Range { min, nom, max }) => {
                let min = min
                    .as_deref()
                    .map(|t| read(key, t, &mut wrong).map(|(v, _)| v));
                let nom = nom
                    .as_deref()
                    .map(|t| read(key, t, &mut wrong).map(|(v, _)| v));
                let max = max
                    .as_deref()
                    .map(|t| read(key, t, &mut wrong).map(|(v, _)| v));
                let any_err = matches!(min, Some(None))
                    || matches!(nom, Some(None))
                    || matches!(max, Some(None));
                if any_err {
                    None
                } else {
                    let mut min_v = min.flatten();
                    let nom_v = nom.flatten();
                    let mut max_v = max.flatten();
                    if let (Some(a), Some(b)) = (min_v, max_v) {
                        min_v = Some(a.min(b));
                        max_v = Some(a.max(b));
                    }
                    bounds.insert(
                        key.clone(),
                        Bounds {
                            min: min_v,
                            nom: nom_v,
                            max: max_v,
                        },
                    );
                    if let Some(max_nm) = max_v {
                        let max_key = format!("{key}_max");
                        if has_length(&max_key) && !given.contains_key(&max_key) {
                            out.entry(max_key).or_insert(Param::Whole(max_nm));
                        }
                    }
                    if key == "standoff"
                        && let Some(min_nm) = min_v
                        && has_length("min_standoff")
                        && !given.contains_key("min_standoff")
                    {
                        out.entry("min_standoff".into())
                            .or_insert(Param::Whole(min_nm));
                    }
                    match (nom_v, min_v, max_v) {
                        (Some(n), _, _) => Some(Param::Whole(n)),
                        (None, Some(a), Some(b)) => {
                            // The middle, rounded half up to the nanometre.
                            Some(Param::Whole(a + (b - a + 1) / 2))
                        }
                        (None, Some(a), None) => Some(Param::Whole(a)),
                        (None, None, Some(b)) => Some(Param::Whole(b)),
                        (None, None, None) => None,
                    }
                }
            }
            (true, Given::Extent { inner, outer }) => {
                match derive_row_span_from_extents(inner, outer) {
                    Ok(derived) => {
                        let center = derived.center_span_nm;
                        derived_spans.insert(key.clone(), derived);
                        if key == "land_row_span"
                            && has_length("land_inner_span")
                            && has_length("land_outer_span")
                        {
                            if let (Some(inner_nm), Some(outer_nm)) =
                                (length_nm(inner), length_nm(outer))
                            {
                                if !given.contains_key("land_inner_span") {
                                    out.insert("land_inner_span".into(), Param::Whole(inner_nm));
                                }
                                if !given.contains_key("land_outer_span") {
                                    out.insert("land_outer_span".into(), Param::Whole(outer_nm));
                                }
                            }
                            None
                        } else {
                            Some(Param::Whole(center))
                        }
                    }
                    Err(why) => {
                        wrong.push(format!("{key}: {why}"));
                        None
                    }
                }
            }
            (true, Given::Whole(n)) => {
                wrong.push(format!(
                    "{key}: {n} has no unit; give the length as printed with its unit, such as \"{n} mm\""
                ));
                None
            }
            (_, Given::Whole(n)) => Some(Param::Whole(*n)),
            (_, Given::Text(t)) => Some(Param::Text(t.clone())),
            (_, Given::Flag(b)) => Some(Param::Flag(*b)),
            (false, Given::Range { .. } | Given::Extent { .. }) | (_, Given::Other) => {
                wrong.push(format!(
                    "{key}: give a length as printed (\"2.90 mm\"), a printed range ({{\"min\": \"2.75 mm\", \"max\": \"3.05 mm\"}}), printed land extents ({{\"inner\": \"6.00 mm\", \"outer\": \"7.75 mm\"}}), a whole number, or a choice's key"
                ));
                None
            }
        };
        if let Some(param) = param {
            out.insert(key.clone(), param);
        }
    }
    // When explicit separate `land_inner_span` and `land_outer_span` are both
    // supplied as printed texts, record the traceable centre-span derivation.
    if let (Some(Given::Text(inner)), Some(Given::Text(outer))) =
        (given.get("land_inner_span"), given.get("land_outer_span"))
        && !derived_spans.contains_key("land_row_span")
    {
        match derive_row_span_from_extents(inner, outer) {
            Ok(derived) => {
                derived_spans.insert("land_row_span".into(), derived);
            }
            Err(why) => wrong.push(format!("land_outer_span: {why}")),
        }
    }
    if wrong.is_empty() {
        Ok(ConvertedParams {
            params: out,
            bounds,
            derived_spans,
        })
    } else {
        Err(format!(
            "Some values do not read: {}. Give each as printed: no conversion, no arithmetic.",
            wrong.join("; ")
        ))
    }
}

/// The model's values in the generator's units: each length in
/// nanometres, a range's middle (rounded to the nanometre), the rest as
/// given. Every value that does not read, in words that say what to give.
pub fn convert(
    given: &BTreeMap<String, Given>,
    lengths: &[String],
) -> Result<BTreeMap<String, Param>, String> {
    convert_with_trace(given, lengths).map(|c| c.params)
}

/// A generator parameter's type, as the description gives it.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Choice {
    pub key: String,
    #[serde(default)]
    pub label: String,
}

/// What the plugin reads of a parameter's type.
#[derive(Clone, Debug, Default)]
pub enum Kind {
    Length,
    Count {
        min: i64,
        max: i64,
    },
    Choice(Vec<Choice>),
    /// A list, a text, a flag: not read off a drawing.
    #[default]
    Other,
}

impl<'de> Deserialize<'de> for Kind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Default, Deserialize)]
        #[serde(crate = "sparksmith_generator_sdk::step::serde")]
        struct Count {
            #[serde(default)]
            min: i64,
            #[serde(default)]
            max: i64,
        }
        #[derive(Default, Deserialize)]
        #[serde(crate = "sparksmith_generator_sdk::step::serde")]
        struct Choices {
            #[serde(default)]
            choices: Vec<Choice>,
        }
        struct Seen;
        impl<'de> Visitor<'de> for Seen {
            type Value = Kind;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a parameter type")
            }
            fn visit_str<E>(self, _: &str) -> Result<Kind, E> {
                Ok(Kind::Other)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Kind, A::Error> {
                let mut kind = Kind::Other;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "length" => {
                            map.next_value::<IgnoredAny>()?;
                            kind = Kind::Length;
                        }
                        "count" => {
                            let count: Count = map.next_value()?;
                            kind = Kind::Count {
                                min: count.min,
                                max: count.max,
                            };
                        }
                        "enum" => {
                            let choices: Choices = map.next_value()?;
                            kind = Kind::Choice(choices.choices);
                        }
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(kind)
            }
        }
        deserializer.deserialize_any(Seen)
    }
}

/// A preset value as the description carries it.
#[derive(Clone, Debug)]
pub struct Shown(pub String);

impl<'de> Deserialize<'de> for Shown {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let given = Given::deserialize(deserializer)?;
        Ok(Shown(match given {
            Given::Whole(n) => n.to_string(),
            Given::Text(t) => t,
            Given::Flag(b) => b.to_string(),
            _ => String::new(),
        }))
    }
}

/// The generator's parameters a drawing can state, one line each, with
/// the preset's value: what the model reads the drawing for. And the
/// keys that are lengths, which the plugin converts.
pub fn listed(
    keys: &[String],
    labels: &[String],
    kinds: &[Kind],
    preset: &BTreeMap<String, Shown>,
) -> (String, Vec<String>) {
    let mut lines = Vec::new();
    let mut lengths = Vec::new();
    for ((key, label), kind) in keys.iter().zip(labels).zip(kinds) {
        let value = preset.get(key).map(|v| v.0.as_str());
        let (what, shown) = match kind {
            Kind::Length => {
                lengths.push(key.clone());
                (
                    "a length".to_string(),
                    value
                        .and_then(|v| v.parse::<i64>().ok())
                        .map(|nm_value| format!("{} mm", mm(nm_value))),
                )
            }
            Kind::Count { min, max } => (
                format!("a whole number, {min} to {max}"),
                value.map(ToString::to_string),
            ),
            Kind::Choice(choices) => (
                format!(
                    "one of {}",
                    choices
                        .iter()
                        .map(|c| if c.label.is_empty() {
                            c.key.clone()
                        } else {
                            format!("{} ({})", c.key, c.label)
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                value.map(ToString::to_string),
            ),
            Kind::Other => continue,
        };
        let preset = shown.map_or(String::new(), |v| format!("; the preset's: {v}"));
        lines.push(format!("- {key}: {label}, {what}{preset}"));
    }
    (lines.join("\n"), lengths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_read_as_printed() {
        assert_eq!(length_nm("2.90 mm"), Some(2_900_000));
        assert_eq!(length_nm("2.9mm"), Some(2_900_000));
        assert_eq!(length_nm("0.95"), Some(950_000));
        assert_eq!(length_nm("114 mil"), Some(2_895_600));
        assert_eq!(length_nm("0.1 in"), Some(2_540_000));
        assert_eq!(length_nm("450 µm"), Some(450_000));
        // A nominal with its tolerance, as a module's drawing prints it.
        assert_eq!(length_nm("22±0.2"), Some(22_000_000));
        assert_eq!(length_nm("3.5 ± 0.15 mm"), Some(3_500_000));
        assert_eq!(length_nm("30 mm ±0.2 mm"), Some(30_000_000));
        assert_eq!(length_nm("wide"), None);
        assert_eq!(length_nm("3 cm"), None);
    }

    #[test]
    fn a_range_is_its_middle_and_a_bare_length_goes_back() {
        let lengths = ["body_length".to_string(), "span".to_string()];
        let mut given = BTreeMap::new();
        given.insert(
            "body_length".to_string(),
            Given::Range {
                min: Some("2.75 mm".into()),
                nom: None,
                max: Some("3.05 mm".into()),
            },
        );
        given.insert("span".to_string(), Given::Text("2.80 mm".into()));
        given.insert("leads_s".to_string(), Given::Whole(3));
        given.insert("lands".to_string(), Given::Text("explicit".into()));
        let made = convert(&given, &lengths);
        assert_eq!(
            made.as_ref().ok().and_then(|m| m.get("body_length")),
            Some(&Param::Whole(2_900_000))
        );
        assert_eq!(
            made.as_ref().ok().and_then(|m| m.get("span")),
            Some(&Param::Whole(2_800_000))
        );
        assert_eq!(
            made.as_ref().ok().and_then(|m| m.get("leads_s")),
            Some(&Param::Whole(3))
        );
        given.insert("span".to_string(), Given::Whole(2_800_000));
        let refused = convert(&given, &lengths).err().unwrap_or_default();
        assert!(refused.contains("span: 2800000 has no unit"), "{refused}");
    }

    #[test]
    fn null_in_package_values_decodes_and_refuses_cleanly() -> Result<(), String> {
        let raw =
            r#"{"pitch": null, "body_length": {"min": null, "max": "3.05 mm"}, "span": "2.80 mm"}"#;
        let given: BTreeMap<String, Given> = crate::decoded(raw, "test")?;
        assert_eq!(given.get("pitch"), Some(&Given::Other));
        let refused = convert(
            &given,
            &["pitch".into(), "body_length".into(), "span".into()],
        )
        .err()
        .unwrap_or_default();
        assert!(refused.contains("pitch:"), "{refused}");
        assert!(!refused.contains("span:"), "{refused}");
        Ok(())
    }

    #[test]
    fn inner_outer_extents_derive_traceable_center_span_and_offset() -> Result<(), String> {
        // Outer 7.75 mm + inner 6.00 mm -> (7.75 + 6.00) / 2 = 6.875 mm, pad length 0.875 mm.
        let derived = derive_row_span_from_extents("6.00 mm", "7.75 mm")?;
        assert_eq!(derived.center_span_nm, 6_875_000);
        assert_eq!(derived.pad_length_nm, Some(875_000));
        assert_eq!(derived.expression, "(7.75 + 6.00) / 2 = 6.875 mm");

        // Outward per-side offset relative to baseline 6.600 mm row span.
        let offset = derive_row_offset(derived.center_span_nm, 6_600_000);
        assert_eq!(offset.offset_nm, 137_500);
        assert_eq!(offset.expression, "(6.875 - 6.6) / 2 = 0.1375 mm");

        // Dual-row 5.40 mm row span relative to 5.165 mm baseline -> 0.1175 mm outward per row.
        let dual_offset = derive_row_offset(5_400_000, 5_165_000);
        assert_eq!(dual_offset.offset_nm, 117_500);
        assert_eq!(dual_offset.expression, "(5.4 - 5.165) / 2 = 0.1175 mm");

        // Decoding {"inner": "6.00 mm", "outer": "7.75 mm"} in package params JSON.
        let raw = r#"{"land_row_span": {"inner": "6.00 mm", "outer": "7.75 mm"}}"#;
        let given: BTreeMap<String, Given> = crate::decoded(raw, "extents")?;
        let lengths = [
            "land_row_span".to_string(),
            "land_inner_span".to_string(),
            "land_outer_span".to_string(),
        ];
        let converted = convert_with_trace(&given, &lengths)?;
        assert_eq!(
            converted.params.get("land_inner_span"),
            Some(&Param::Whole(6_000_000))
        );
        assert_eq!(
            converted.params.get("land_outer_span"),
            Some(&Param::Whole(7_750_000))
        );
        assert_eq!(converted.derived_spans.get("land_row_span"), Some(&derived));
        Ok(())
    }

    #[test]
    fn ranges_and_nominal_max_preserve_bounds_and_max_envelope_params() -> Result<(), String> {
        let raw = r#"{
            "body_length": {"min": "9.02 mm", "max": "10.16 mm"},
            "body_width": {"min": "6.10 mm", "max": "6.60 mm"},
            "body_height": {"nom": "1.17 mm", "max": "1.45 mm"},
            "span": {"min": "6.2 mm", "max": "6.6 mm"},
            "span_x": {"min": "11.8 mm", "max": "12.2 mm"},
            "standoff": {"min": "0.51 mm"}
        }"#;
        let given: BTreeMap<String, Given> = crate::decoded(raw, "bounds")?;
        let lengths: Vec<String> = [
            "body_length",
            "body_length_max",
            "body_width",
            "body_width_max",
            "body_height",
            "body_height_max",
            "span",
            "span_max",
            "span_x",
            "span_x_max",
            "standoff",
            "min_standoff",
        ]
        .into_iter()
        .map(ToString::to_string)
        .collect();
        let converted = convert_with_trace(&given, &lengths)?;
        // Midpoints / nominals for the 3D body.
        assert_eq!(
            converted.params.get("body_length"),
            Some(&Param::Whole(9_590_000))
        );
        assert_eq!(
            converted.params.get("body_height"),
            Some(&Param::Whole(1_170_000))
        );
        assert_eq!(converted.params.get("span"), Some(&Param::Whole(6_400_000)));
        assert_eq!(
            converted.params.get("span_x"),
            Some(&Param::Whole(12_000_000))
        );
        // Maxima & min standoff auto-propagated for courtyard / clearance / tolerance checks.
        assert_eq!(
            converted.params.get("body_length_max"),
            Some(&Param::Whole(10_160_000))
        );
        assert_eq!(
            converted.params.get("body_width_max"),
            Some(&Param::Whole(6_600_000))
        );
        assert_eq!(
            converted.params.get("body_height_max"),
            Some(&Param::Whole(1_450_000))
        );
        assert_eq!(
            converted.params.get("span_max"),
            Some(&Param::Whole(6_600_000))
        );
        assert_eq!(
            converted.params.get("span_x_max"),
            Some(&Param::Whole(12_200_000))
        );
        assert_eq!(
            converted.params.get("min_standoff"),
            Some(&Param::Whole(510_000))
        );
        assert_eq!(
            converted.bounds.get("body_height"),
            Some(&Bounds {
                min: None,
                nom: Some(1_170_000),
                max: Some(1_450_000),
            })
        );
        assert_eq!(
            converted.bounds.get("standoff"),
            Some(&Bounds {
                min: Some(510_000),
                nom: None,
                max: None,
            })
        );
        Ok(())
    }
}
