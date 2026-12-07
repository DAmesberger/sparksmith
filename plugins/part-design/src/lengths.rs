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

/// A length as printed, in nanometres: a number with up to six decimals
/// and a unit (mm, µm or um, mil, in); a bare number is millimetres. A
/// nominal with its tolerance (`22±0.2`, `3.5 ± 0.15 mm`) is its nominal,
/// in the unit printed after either. None when it does not read.
pub fn length_nm(text: &str) -> Option<i64> {
    let text = text.trim();
    if let Some((nominal, tolerance)) = text.split_once('±') {
        let nominal = nominal.trim();
        let unit_after = tolerance
            .trim()
            .trim_start_matches(|c: char| c.is_ascii_digit() || c == '.')
            .trim();
        // The nominal's own unit, else the one after the tolerance.
        return if nominal.ends_with(|c: char| c.is_ascii_digit()) && !unit_after.is_empty() {
            length_nm(&format!("{nominal} {unit_after}"))
        } else {
            length_nm(nominal)
        };
    }
    let split = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let unit = unit.trim();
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
    Some(nm)
}

/// One parameter as the model gave it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Given {
    Whole(i64),
    Text(String),
    Flag(bool),
    /// A printed range: its least and greatest, as printed.
    Range {
        min: Option<String>,
        max: Option<String>,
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
                let (mut min, mut max, mut other) = (None, None, false);
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "min" => min = Some(map.next_value::<Given>()?),
                        "max" => max = Some(map.next_value::<Given>()?),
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
                match (text(min), text(max)) {
                    (Ok(min), Ok(max)) if !other && (min.is_some() || max.is_some()) => {
                        Ok(Given::Range { min, max })
                    }
                    _ => Ok(Given::Other),
                }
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

/// The model's values in the generator's units: each length in
/// nanometres, a range's middle (rounded to the nanometre), the rest as
/// given. Every value that does not read, in words that say what to give.
pub fn convert(
    given: &BTreeMap<String, Given>,
    lengths: &[String],
) -> Result<BTreeMap<String, Param>, String> {
    let mut out = BTreeMap::new();
    let mut wrong = Vec::new();
    let read = |key: &str, text: &str, wrong: &mut Vec<String>| {
        let nm = length_nm(text);
        if nm.is_none() {
            wrong.push(format!(
                "{key}: \"{text}\" is not a length as printed (give it with its unit, such as \"2.90 mm\")"
            ));
        }
        nm
    };
    for (key, value) in given {
        let length = lengths.iter().any(|l| l == key);
        let param = match (length, value) {
            (true, Given::Text(text)) => read(key, text, &mut wrong).map(Param::Whole),
            (true, Given::Range { min, max }) => {
                let min = min.as_deref().map(|t| read(key, t, &mut wrong));
                let max = max.as_deref().map(|t| read(key, t, &mut wrong));
                match (min, max) {
                    (Some(Some(a)), Some(Some(b))) => {
                        let (a, b) = (a.min(b), a.max(b));
                        // The middle, rounded half up to the nanometre.
                        Some(Param::Whole(a + (b - a + 1) / 2))
                    }
                    (Some(Some(a)), None) | (None, Some(Some(a))) => Some(Param::Whole(a)),
                    _ => None,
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
            (false, Given::Range { .. }) | (_, Given::Other) => {
                wrong.push(format!(
                    "{key}: give a length as printed (\"2.90 mm\") or a printed range ({{\"min\": \"2.75 mm\", \"max\": \"3.05 mm\"}}), a whole number, or a choice's key"
                ));
                None
            }
        };
        if let Some(param) = param {
            out.insert(key.clone(), param);
        }
    }
    if wrong.is_empty() {
        Ok(out)
    } else {
        Err(format!(
            "Some values do not read: {}. Give each as printed: no conversion, no arithmetic.",
            wrong.join("; ")
        ))
    }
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
}
