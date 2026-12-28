//! Rated specifications and the one comparison between an instance
//! requirement and a manufacturer part's rated value (S2).
//!
//! `satisfies` is shared by catalog search, `instance.assign_part` and
//! purchasing completeness. It compares by the spec's declared meaning,
//! never by matching names or text.
use super::{FieldValue, ToleranceBasis, ValueType, tolerance_interval};
use crate::diagnostics::FindingCode;
use crate::diagnostics::{Finding, ObjectRef};
use crate::ids::FieldRef;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Rated specs one Part revision carries.
pub const MAX_RATED_SPECS: usize = 64;
/// Operating conditions one rated spec carries.
pub const MAX_SPEC_CONDITIONS: usize = 16;
/// Bytes of one condition or citation location.
pub const MAX_SPEC_TEXT: usize = 256;
/// Bytes of one citation quote.
pub const MAX_SPEC_QUOTE: usize = 512;
/// Relative tolerance of quantity equality, as in catalog search.
pub const QUANTITY_EPSILON: f64 = 1e-9;

/// How a rated value meets a requirement of the same field.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum SpecMeaning {
    /// The part's value is the required value (resistance 10 kΩ, an
    /// enumeration choice, an integer, text). Quantities compare within a
    /// relative [`QUANTITY_EPSILON`].
    ExactNominal,
    /// The part is rated at least the required value (a 25 V part meets a
    /// 16 V requirement; an operating range covers the required range).
    MinimumRating,
    /// The part's value is at most the required ceiling (a 10 mΩ RDS(on) or
    /// 200 mV dropout meets a 20 mΩ / 300 mV maximum; a protective current
    /// limit stays within a ceiling). Quantities and integers only.
    MaximumLimit,
    /// The part's tolerance is no wider than the required one, each side
    /// compared (±0.5 % meets ±1 %). Tolerances only.
    MaximumTolerance,
    /// A typical datasheet characterization (e.g. typ 0.7 MHz GBW, typ
    /// 0.3 V/µs slew rate) rather than a guaranteed min/max bound.
    Typical,
}

/// Semantic role of a rated specification, distinguishing guaranteed operating
/// capability from protective/threshold limits, nominal targets, operating
/// ranges and typical characterizations.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum RatingKind {
    /// Fixed nominal value (e.g. 3.3 V regulated output).
    Nominal,
    /// Continuous operating capability (e.g. 600 mA output drive, ±200 mA source/sink).
    Capability,
    /// Protective or threshold limit (e.g. short-circuit current limit, ceiling).
    Limit,
    /// Recommended operating range (e.g. 3–30 V supply, 0–70 °C ambient).
    OperatingRange,
    /// Typical datasheet characterization (e.g. typ 0.7 MHz GBW, typ 0.3 V/µs slew rate).
    Typical,
}

/// Per-fact datasheet provenance for one extracted specification.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SpecCitation {
    /// 1-based PDF page number where this fact is printed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    /// Section, table, or printed parameter label (e.g. "§5.3", "Electrical Characteristics").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// Verbatim printed excerpt supporting this single fact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
}

impl SpecCitation {
    pub fn is_empty(&self) -> bool {
        self.page.is_none() && self.location.is_none() && self.quote.is_none()
    }

    pub fn within_bounds(&self) -> bool {
        let ok_text = |s: &String, max: usize| {
            s.len() <= max
                && !s
                    .chars()
                    .any(|c| c.is_control() || crate::ids::is_private_use(c))
        };
        self.location
            .as_ref()
            .is_none_or(|s| ok_text(s, MAX_SPEC_TEXT))
            && self
                .quote
                .as_ref()
                .is_none_or(|s| ok_text(s, MAX_SPEC_QUOTE))
    }
}

/// One rated value of a Part: a typed field value with its meaning, optional
/// semantic kind, operating conditions and per-fact citation.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RatedSpec {
    /// The field revision this value is typed by. It is matched to a
    /// requirement by field lineage.
    pub field: FieldRef,
    pub value: FieldValue,
    pub meaning: SpecMeaning,
    /// Semantic role distinguishing capability vs limit vs nominal/range/typical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<RatingKind>,
    /// Operating or test conditions qualifying this value (e.g. `"VIN = 4.3 V"`, `"TA = 25 °C"`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<String>,
    /// Per-fact datasheet provenance (page, table/location, verbatim quote).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub citation: Option<SpecCitation>,
}

impl RatedSpec {
    /// Text and list bounds a draft must respect to persist.
    pub fn within_bounds(&self) -> bool {
        self.value.within_bounds()
            && self.conditions.len() <= MAX_SPEC_CONDITIONS
            && self.conditions.iter().all(|c| {
                !c.trim().is_empty()
                    && c.len() <= MAX_SPEC_TEXT
                    && !c
                        .chars()
                        .any(|ch| ch.is_control() || crate::ids::is_private_use(ch))
            })
            && self
                .citation
                .as_ref()
                .is_none_or(SpecCitation::within_bounds)
    }
}

/// An instance's effective value of one field, with what comparing it needs.
/// `instances` and `completeness` build it from the effective field; here it
/// is plain data.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Requirement {
    pub field: FieldRef,
    /// The field's name, for messages.
    pub label: String,
    pub value: FieldValue,
    /// The requirement's value type; the spec is read in it.
    pub value_type: ValueType,
    /// The nominal SI value a tolerance applies to, when the instance has
    /// one. Only comparing tolerances of different bases needs it, through
    /// [`super::tolerance_interval`].
    pub nominal: Option<f64>,
}

fn close(a: f64, b: f64) -> bool {
    a == b || (a - b).abs() <= QUANTITY_EPSILON * a.abs().max(b.abs())
}

/// `a ≥ b`, or equal within [`QUANTITY_EPSILON`].
fn at_least(a: f64, b: f64) -> bool {
    a >= b || close(a, b)
}

impl SpecMeaning {
    /// Whether this meaning can compare values of `value_type`: exact
    /// nominal for every type but tolerances, a minimum rating for
    /// quantities, integers and ranges (the rated range covers the required
    /// one), a maximum tolerance for tolerances only.
    pub fn fits(self, value_type: &ValueType) -> bool {
        match self {
            Self::ExactNominal => !matches!(value_type, ValueType::Tolerance { .. }),
            Self::MinimumRating | Self::Typical => matches!(
                value_type,
                ValueType::Quantity { .. } | ValueType::Integer { .. } | ValueType::Range { .. }
            ),
            Self::MaximumLimit => matches!(
                value_type,
                ValueType::Quantity { .. } | ValueType::Integer { .. }
            ),
            Self::MaximumTolerance => matches!(value_type, ValueType::Tolerance { .. }),
        }
    }

    /// How the meaning reads in messages.
    pub fn label(self) -> &'static str {
        match self {
            Self::ExactNominal => "exact nominal",
            Self::MinimumRating => "minimum rating",
            Self::MaximumLimit => "maximum limit",
            Self::MaximumTolerance => "maximum tolerance",
            Self::Typical => "typical value",
        }
    }
}

/// Whether two value types of one field lineage read values the same way:
/// the same value type in the same quantity-kind lineage. Tolerance bases
/// are compared separately, through the nominal value.
fn same_reading(a: &ValueType, b: &ValueType) -> bool {
    use std::mem::discriminant;
    match (a, b) {
        (ValueType::Tolerance { .. }, ValueType::Tolerance { .. }) => true,
        _ => discriminant(a) == discriminant(b) && a.kind().map(|k| k.id) == b.kind().map(|k| k.id),
    }
}

/// Whether the rated tolerance is no wider than the required one. Equal
/// bases compare magnitudes side by side; different bases compare the
/// intervals both give around `nominal`, which absolute bases of different
/// quantity-kind lineages never share.
fn tolerance_met(
    required: (f64, f64, &ToleranceBasis),
    rated: (f64, f64, &ToleranceBasis),
    nominal: Option<f64>,
) -> Option<bool> {
    let (rm, rp, rb) = required;
    let (sm, sp, sb) = rated;
    match (rb, sb) {
        (ToleranceBasis::Relative, ToleranceBasis::Relative) => {
            return Some(at_least(rm, sm) && at_least(rp, sp));
        }
        (ToleranceBasis::Absolute { kind: a }, ToleranceBasis::Absolute { kind: b }) => {
            return (a.id == b.id).then(|| at_least(rm, sm) && at_least(rp, sp));
        }
        _ => {}
    }
    let nominal = nominal?;
    let (r_low, r_high) = tolerance_interval(nominal, rm, rp, rb).ok()?;
    let (s_low, s_high) = tolerance_interval(nominal, sm, sp, sb).ok()?;
    Some(at_least(s_low, r_low) && at_least(r_high, s_high))
}

impl Requirement {
    /// [`satisfies`], with the rated value read in `spec_type`: the value
    /// type of the spec's own field revision, which may be another revision
    /// of the requirement's field lineage (a tolerance basis may change
    /// between revisions; the comparison then goes through `nominal`).
    pub fn satisfied_by(&self, spec: &RatedSpec, spec_type: &ValueType) -> Vec<Finding> {
        let objects = vec![ObjectRef::Definition { id: self.field.id }];
        let label = &self.label;
        if spec.field.id != self.field.id {
            return vec![Finding::new(
                FindingCode::PartSpecFieldMismatch,
                format!("The rated value is not a value of {label}."),
                objects,
            )];
        }
        let met = if same_reading(&self.value_type, spec_type) && spec.meaning.fits(spec_type) {
            compare(self, spec, spec_type)
        } else {
            None
        };
        let meaning = spec.meaning.label();
        match met {
            Some(true) => Vec::new(),
            Some(false) => vec![Finding::new(
                FindingCode::PartSpecMismatch,
                format!("The rated {label} ({meaning}) does not meet the requirement."),
                objects,
            )],
            None => vec![Finding::new(
                FindingCode::PartSpecUncomparable,
                format!("The rated {label} ({meaning}) cannot be compared with the requirement."),
                objects,
            )],
        }
    }
}

fn compare(requirement: &Requirement, spec: &RatedSpec, spec_type: &ValueType) -> Option<bool> {
    use FieldValue as V;
    use SpecMeaning as M;
    match (spec.meaning, &requirement.value, &spec.value) {
        (M::ExactNominal, V::Quantity { si: r, .. }, V::Quantity { si: s, .. }) => {
            Some(close(r.to_f64(), s.to_f64()))
        }
        (M::ExactNominal, V::Integer(r), V::Integer(s)) => Some(r == s),
        (M::ExactNominal, V::Boolean(r), V::Boolean(s)) => Some(r == s),
        (M::ExactNominal, V::Enum(r), V::Enum(s)) => Some(r == s),
        (M::ExactNominal, V::Text(r), V::Text(s)) => Some(r == s),
        (
            M::ExactNominal,
            V::Range {
                min: r_min,
                max: r_max,
            },
            V::Range {
                min: s_min,
                max: s_max,
            },
        ) => Some(close(r_min.to_f64(), s_min.to_f64()) && close(r_max.to_f64(), s_max.to_f64())),
        (M::MinimumRating, V::Quantity { si: r, .. }, V::Quantity { si: s, .. }) => {
            Some(at_least(s.to_f64(), r.to_f64()))
        }
        (M::MinimumRating, V::Integer(r), V::Integer(s)) => Some(s >= r),
        (M::MaximumLimit, V::Quantity { si: r, .. }, V::Quantity { si: s, .. }) => {
            Some(at_least(r.to_f64(), s.to_f64()))
        }
        (M::MaximumLimit, V::Integer(r), V::Integer(s)) => Some(s <= r),
        // A rated range covers the required one: an operating range of
        // −40 … 125 °C meets a requirement of −20 … 85 °C.
        (
            M::MinimumRating,
            V::Range {
                min: r_min,
                max: r_max,
            },
            V::Range {
                min: s_min,
                max: s_max,
            },
        ) => Some(
            at_least(r_min.to_f64(), s_min.to_f64()) && at_least(s_max.to_f64(), r_max.to_f64()),
        ),
        (
            M::MaximumTolerance,
            V::Tolerance {
                minus: rm,
                plus: rp,
            },
            V::Tolerance {
                minus: sm,
                plus: sp,
            },
        ) => {
            let (ValueType::Tolerance { basis: rb }, ValueType::Tolerance { basis: sb }) =
                (&requirement.value_type, spec_type)
            else {
                return None;
            };
            tolerance_met(
                (rm.to_f64(), rp.to_f64(), rb),
                (sm.to_f64(), sp.to_f64(), sb),
                requirement.nominal,
            )
        }
        _ => None,
    }
}

/// Why `spec` does not meet `requirement`; empty when it does. Findings are
/// advisory here: purchasing completeness and `instance.assign_part` decide
/// what they block. Codes: `part.spec_mismatch` (the comparison fails),
/// `part.spec_field_mismatch` (different field lineages) and
/// `part.spec_uncomparable` (the meaning does not apply to the value, or the
/// comparison needs data it does not have). The spec is read in the
/// requirement's value type; [`Requirement::satisfied_by`] takes the spec's
/// own.
pub fn satisfies(requirement: &Requirement, spec: &RatedSpec) -> Vec<Finding> {
    requirement.satisfied_by(spec, &requirement.value_type)
}

#[cfg(test)]
mod tests;
