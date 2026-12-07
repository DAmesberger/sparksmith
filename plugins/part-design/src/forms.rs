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

/// The family that makes one form, as `forms.json` gives it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "sparksmith_generator_sdk::step::serde")]
pub struct Family {
    /// The generator.
    pub generator: String,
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
    for (key, rule) in &family.lands.rules {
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
}
