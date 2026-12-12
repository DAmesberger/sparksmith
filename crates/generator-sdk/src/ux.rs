//! How a form shows a generator's parameters, and the values it suggests.
//!
//! [`ParamUx`] adds a form's metadata to a [`Param`] as it is declared:
//! its tier ([`ParamUx::advanced`]), when it applies
//! ([`ParamUx::visible_when_is`]), the parameters it follows
//! ([`ParamUx::derived_from`]), its quick picks ([`ParamUx::quick_values`])
//! and a count's step ([`ParamUx::step`]). The metadata changes nothing a
//! module makes: the module still checks every value it is given.
//!
//! A generator that suggests dependent values implements
//! [`crate::Generator::derive_params`] over the form's current values,
//! read with [`int`], [`text`] and [`flag`] (the values may be incomplete or
//! out of range while a person edits them). [`derived`] keeps only
//! suggestions a form can take: for declared parameters that follow others,
//! of their type and in range, and different from the current value.
use alloc::string::String;
use alloc::vec::Vec;
use sparksmith_generator_abi::params::fits;
use sparksmith_generator_abi::v1::{
    Description, Param, ParamTier, ParamType, ParamValue, Params, VisibleWhen,
};

/// Builder methods for a parameter's form metadata.
pub trait ParamUx: Sized {
    /// This parameter in `tier`.
    fn with_tier(self, tier: ParamTier) -> Self;
    /// This parameter in the form's advanced section.
    fn advanced(self) -> Self {
        self.with_tier(ParamTier::Advanced)
    }
    /// This parameter shown only under `when`.
    fn visible_when(self, when: VisibleWhen) -> Self;
    /// Shown only while enum or text parameter `param` is one of `keys`.
    fn visible_when_is(self, param: &str, keys: &[&str]) -> Self {
        self.visible_when(VisibleWhen::Equals {
            param: param.into(),
            values: keys.iter().map(|k| ParamValue::Text((*k).into())).collect(),
        })
    }
    /// Shown only while enum or text parameter `param` is none of `keys`.
    fn visible_unless(self, param: &str, keys: &[&str]) -> Self {
        self.visible_when(VisibleWhen::NotEquals {
            param: param.into(),
            values: keys.iter().map(|k| ParamValue::Text((*k).into())).collect(),
        })
    }
    /// Shown only while boolean parameter `param` is `value`.
    fn visible_when_flag(self, param: &str, value: bool) -> Self {
        self.visible_when(VisibleWhen::Equals {
            param: param.into(),
            values: alloc::vec![ParamValue::Bool(value)],
        })
    }
    /// Suggested anew ([`crate::Generator::derive_params`]) when any of
    /// `drivers` changes.
    fn derived_from(self, drivers: &[&str]) -> Self;
    /// Standard values a form offers at once.
    fn quick_values(self, values: Vec<ParamValue>) -> Self;
    /// Standard lengths in nm a form offers at once.
    fn quick_lengths_nm(self, lengths: &[i64]) -> Self {
        self.quick_values(lengths.iter().map(|nm| ParamValue::Int(*nm)).collect())
    }
    /// A count's step for a form's `−` and `+`; no change to another type.
    fn step(self, step: i64) -> Self;
}

impl ParamUx for Param {
    fn with_tier(mut self, tier: ParamTier) -> Self {
        self.tier = tier;
        self
    }

    fn visible_when(mut self, when: VisibleWhen) -> Self {
        self.visible_when = Some(when);
        self
    }

    fn derived_from(mut self, drivers: &[&str]) -> Self {
        self.derived_from = drivers.iter().map(|d| String::from(*d)).collect();
        self
    }

    fn quick_values(mut self, values: Vec<ParamValue>) -> Self {
        self.quick_values = values;
        self
    }

    fn step(mut self, step: i64) -> Self {
        if let ParamType::Count { step: s, .. } = &mut self.ty {
            *s = Some(step);
        }
        self
    }
}

/// Mark every parameter of the description's part capability named in
/// `keys` as advanced: for a generator that declares its parameters in one
/// table and sorts them once.
pub fn advanced(mut description: Description, keys: &[&str]) -> Description {
    for capability in &mut description.capabilities {
        for param in &mut capability.params {
            if keys.contains(&param.key.as_str()) {
                param.tier = ParamTier::Advanced;
            }
        }
    }
    description
}

/// An integer value in the form's current `params`, if present.
pub fn int(params: &Params, key: &str) -> Option<i64> {
    match params.get(key) {
        Some(ParamValue::Int(v)) => Some(*v),
        _ => None,
    }
}

/// A text or enum value in the form's current `params`, if present.
pub fn text<'a>(params: &'a Params, key: &str) -> Option<&'a str> {
    match params.get(key) {
        Some(ParamValue::Text(v)) => Some(v),
        _ => None,
    }
}

/// A boolean value in the form's current `params`, if present.
pub fn flag(params: &Params, key: &str) -> Option<bool> {
    match params.get(key) {
        Some(ParamValue::Bool(v)) => Some(*v),
        _ => None,
    }
}

/// Of `suggested`, what a form can take at `current`: values for
/// parameters of `description` that follow others
/// ([`Param::derived_from`]), of their type and in range, and not what
/// they already are.
pub fn derived(description: &Description, current: &Params, suggested: Params) -> Params {
    suggested
        .into_iter()
        .filter(|(key, value)| {
            description
                .params()
                .iter()
                .any(|p| &p.key == key && !p.derived_from.is_empty() && fits(&p.ty, value))
                && current.get(key) != Some(value)
        })
        .collect()
}

/// `value` clamped into `[min, max]`; `min` when the range is empty.
pub fn clamp(value: i64, min: i64, max: i64) -> i64 {
    if max < min {
        return min;
    }
    value.max(min).min(max)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use sparksmith_generator_abi::v1::{ABI, Capability, Effect, GENERATE_PART, PartOffer, Scope};

    fn description() -> Description {
        let length = |key: &str| Param {
            key: key.into(),
            label: key.into(),
            ty: ParamType::Length {
                min_nm: 100_000,
                max_nm: 5_000_000,
                step_nm: None,
            },
            default: ParamValue::Int(1_000_000),
            ..Param::BLANK
        };
        Description {
            abi: ABI,
            id: "fixture".into(),
            version: 1,
            title: "Fixture".into(),
            licence: "MIT OR Apache-2.0".into(),
            deterministic: true,
            capabilities: vec![Capability {
                name: GENERATE_PART.into(),
                effect: Effect::None,
                title: None,
                params: vec![
                    length("pitch").quick_lengths_nm(&[1_270_000, 2_540_000]),
                    length("width").derived_from(&["pitch"]).advanced(),
                    length("free"),
                ],
                rules: Vec::new(),
                presets: Vec::new(),
                part: Some(PartOffer {
                    families: vec!["chip".into()],
                    scopes: vec![Scope::Package],
                    grammar: Vec::new(),
                    instance_fields: Vec::new(),
                }),
            }],
            needs: Vec::new(),
        }
    }

    #[test]
    fn builders_set_the_form_metadata() {
        let d = description();
        let width = &d.params()[1];
        assert_eq!(width.tier, ParamTier::Advanced);
        assert_eq!(width.derived_from, vec![String::from("pitch")]);
        assert_eq!(d.params()[0].quick_values.len(), 2);
        let count = Param {
            ty: ParamType::Count {
                min: 2,
                max: 64,
                step: None,
            },
            ..Param::BLANK
        }
        .step(2)
        .visible_when_is("style", &["dual"]);
        assert!(matches!(count.ty, ParamType::Count { step: Some(2), .. }));
        let mut at = Params::new();
        at.insert("style".into(), ParamValue::Text("dual".into()));
        assert!(count.visible(&at));
        at.insert("style".into(), ParamValue::Text("single".into()));
        assert!(!count.visible(&at));
        let d = advanced(d, &["free"]);
        assert_eq!(d.params()[2].tier, ParamTier::Advanced);
        assert_eq!(d.params()[0].tier, ParamTier::Primary);
    }

    /// Only a following parameter's fitting, changed value is suggested.
    #[test]
    fn derived_keeps_what_a_form_can_take() {
        let d = description();
        let mut current = Params::new();
        current.insert("width".into(), ParamValue::Int(900_000));
        let suggest = |pairs: &[(&str, ParamValue)]| -> Params {
            pairs
                .iter()
                .map(|(k, v)| ((*k).into(), v.clone()))
                .collect()
        };
        let kept = derived(
            &d,
            &current,
            suggest(&[
                ("width", ParamValue::Int(1_200_000)),
                ("free", ParamValue::Int(1_200_000)),
                ("unknown", ParamValue::Int(1)),
            ]),
        );
        assert_eq!(kept, suggest(&[("width", ParamValue::Int(1_200_000))]));
        let out_of_range = derived(&d, &current, suggest(&[("width", ParamValue::Int(1))]));
        assert!(out_of_range.is_empty());
        let unchanged = derived(
            &d,
            &current,
            suggest(&[("width", ParamValue::Int(900_000))]),
        );
        assert!(unchanged.is_empty());
    }

    #[test]
    fn clamps_into_a_range() {
        assert_eq!(clamp(5, 1, 3), 3);
        assert_eq!(clamp(-5, 1, 3), 1);
        assert_eq!(clamp(2, 1, 3), 2);
        assert_eq!(clamp(2, 4, 3), 4);
    }
}
