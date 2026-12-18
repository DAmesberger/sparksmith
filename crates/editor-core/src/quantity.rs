//! Checked dimensional arithmetic and the one unit-scaling and unit-text rule.
//!
//! Units are data: a [`UnitSet`] supplies a dimension and the linear units
//! that measure it, so nothing here is chosen by a component name or a unit
//! symbol. Quantity kinds (`fields`) use this module; it knows nothing
//! about them, and nothing about Rhai.
use crate::diagnostics::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

mod decimal;
pub use decimal::{Decimal, MAX_DIGITS};

/// SI exponents: length, mass, time, current, temperature, amount, luminosity.
pub type Dimension = [i8; 7];
pub const DIMENSIONLESS: Dimension = [0; 7];
pub const LENGTH: Dimension = [1, 0, 0, 0, 0, 0, 0];

/// The largest SI magnitude a quantity may hold.
pub const MAX_MAGNITUDE: f64 = 1e100;
/// Units in one set.
pub const MAX_UNITS: usize = 32;
/// Aliases of one unit.
pub const MAX_ALIASES: usize = 8;
/// Bytes of one unit symbol or alias.
pub const MAX_SYMBOL: usize = 32;
/// Bytes of one quantity text, checked before parsing.
pub const MAX_TEXT: usize = 128;

/// SI prefixes from pico to giga. `u` and the Greek small letter mu are
/// accepted spellings of the micro sign `µ`; parsed values are recorded with
/// the first spelling of each factor.
pub const SI_PREFIXES: &[(&str, f64)] = &[
    ("p", 1e-12),
    ("n", 1e-9),
    ("µ", 1e-6),
    ("u", 1e-6),
    ("\u{3bc}", 1e-6),
    ("m", 1e-3),
    ("c", 1e-2),
    ("d", 1e-1),
    ("da", 1e1),
    ("h", 1e2),
    ("k", 1e3),
    ("M", 1e6),
    ("G", 1e9),
];

/// Prefixes used when formatting without a recorded display unit, by
/// power of ten.
const ENGINEERING: &[(&str, i32)] = &[
    ("G", 9),
    ("M", 6),
    ("k", 3),
    ("", 0),
    ("m", -3),
    ("µ", -6),
    ("n", -9),
    ("p", -12),
];

fn failure(message: &str) -> Error {
    Error::Invalid(message.into())
}

/// A value with a dimension, independent of Rhai. Construction and every
/// operation are checked: results are finite and within ±1e100 SI units.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, JsonSchema)]
pub struct Quantity {
    value: f64,
    dimension: Dimension,
}

impl Quantity {
    pub fn new(value: f64, dimension: Dimension) -> Result<Self> {
        if !value.is_finite() || value.abs() > MAX_MAGNITUDE {
            return Err(failure(
                "quantity must be finite and within ±1e100 SI units",
            ));
        }
        if dimension.iter().any(|d| !(-16..=16).contains(d)) {
            return Err(failure("dimension exponent exceeds ±16"));
        }
        Ok(Self { value, dimension })
    }
    /// The SI value.
    pub fn value(&self) -> f64 {
        self.value
    }
    pub fn dimension(&self) -> Dimension {
        self.dimension
    }

    pub fn checked_add(self, other: Self) -> Result<Self> {
        if self.dimension != other.dimension {
            return Err(failure("cannot add quantities with different dimensions"));
        }
        Self::new(self.value + other.value, self.dimension)
    }

    pub fn checked_sub(self, other: Self) -> Result<Self> {
        self.checked_add(Self::new(-other.value, other.dimension)?)
    }

    pub fn checked_mul(self, other: Self) -> Result<Self> {
        self.product(other, false)
    }

    pub fn checked_div(self, other: Self) -> Result<Self> {
        self.product(other, true)
    }

    fn product(self, other: Self, divide: bool) -> Result<Self> {
        if divide && other.value == 0.0 {
            return Err(failure("quantity division by zero"));
        }
        let mut dimension = DIMENSIONLESS;
        for ((out, a), b) in dimension
            .iter_mut()
            .zip(self.dimension)
            .zip(other.dimension)
        {
            *out = if divide {
                a.checked_sub(b)
            } else {
                a.checked_add(b)
            }
            .ok_or_else(|| failure("dimension exponent overflow"))?;
        }
        let value = if divide {
            self.value / other.value
        } else {
            self.value * other.value
        };
        if value == 0.0 && self.value != 0.0 && other.value != 0.0 {
            return Err(failure("quantity arithmetic underflow"));
        }
        Self::new(value, dimension)
    }

    pub fn scale(self, factor: f64) -> Result<Self> {
        self.product(Self::new(factor, DIMENSIONLESS)?, false)
    }

    pub fn scale_integer(self, factor: i64) -> Result<Self> {
        if !(-9_007_199_254_740_992..=9_007_199_254_740_992).contains(&factor) {
            return Err(failure(
                "integer quantity multiplier exceeds exact floating-point range",
            ));
        }
        self.scale(factor as f64)
    }
}

/// One linear or affine unit (`si = value * scale + offset`). It has no
/// dimension of its own; its [`UnitSet`] supplies it.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct UnitOfMeasure {
    pub symbol: String,
    /// Other spellings accepted in text, e.g. `ohm`. Never identity.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Multiply by this positive factor to obtain an SI value.
    pub scale: f64,
    /// Optional additive SI offset applied after scaling (e.g. `273.15` for `°C`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<f64>,
    /// Whether an SI prefix may precede the symbol or an alias.
    pub si_prefixes: bool,
}

/// A dimension and the units that measure it.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct UnitSet {
    pub dimension: Dimension,
    pub units: Vec<UnitOfMeasure>,
}

/// A unit text resolved through a [`UnitSet`].
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedUnit {
    /// Multiply by this factor to obtain an SI value.
    pub factor: f64,
    /// `factor` as the exact product of the prefix and the unit scale.
    pub exact: Decimal,
    /// Additive SI offset (zero for linear units; e.g. `273.15` for `°C`).
    pub offset: Decimal,
    /// The text in canonical spelling: prefix and unit symbol.
    pub canonical: String,
}

/// A symbol or alias the text grammar can recognise after a number.
fn symbol_valid(text: &str) -> bool {
    let mut chars = text.chars();
    let first = chars.next();
    let exponent_like = matches!(first, Some('e' | 'E'))
        && chars.next().is_some_and(|c| "+-0123456789".contains(c));
    !text.is_empty()
        && text.len() <= MAX_SYMBOL
        && !exponent_like
        && !first.is_some_and(|c| c.is_ascii_digit() || "+-.±\u{2212}".contains(c))
        && !text.contains("..")
        && !text.contains('/')
        && !text.chars().any(|c| c.is_whitespace() || c.is_control())
}

impl UnitSet {
    /// Counts and text lengths only: what an unfinished draft must respect.
    pub fn within_bounds(&self) -> bool {
        self.units.len() <= MAX_UNITS
            && self.units.iter().all(|u| {
                u.symbol.len() <= MAX_SYMBOL
                    && u.aliases.len() <= MAX_ALIASES
                    && u.aliases.iter().all(|a| a.len() <= MAX_SYMBOL)
            })
    }

    /// Every unit text, symbols and aliases.
    pub fn texts(&self) -> impl Iterator<Item = &str> {
        self.units.iter().flat_map(|u| {
            std::iter::once(u.symbol.as_str()).chain(u.aliases.iter().map(String::as_str))
        })
    }

    /// The validity rule for a set: 1–32 units with positive finite scales
    /// within 1e-30–1e30, unique symbols and aliases the text grammar can
    /// recognise, and a dimension within ±16.
    pub fn check(&self) -> Result<()> {
        Quantity::new(0.0, self.dimension)?;
        if self.units.is_empty() || !self.within_bounds() {
            return Err(failure(
                "a unit set needs 1–32 units with at most 8 aliases each",
            ));
        }
        let mut seen = BTreeSet::new();
        for unit in &self.units {
            if !unit.scale.is_finite() || !(1e-30..=1e30).contains(&unit.scale) {
                return Err(Error::Invalid(format!(
                    "unit {} needs a finite scale within 1e-30–1e30",
                    unit.symbol
                )));
            }
            if let Some(offset) = unit.offset {
                if !offset.is_finite() || offset.abs() > MAX_MAGNITUDE {
                    return Err(Error::Invalid(format!(
                        "unit {} needs a finite offset within ±1e100",
                        unit.symbol
                    )));
                }
                if unit.si_prefixes {
                    return Err(Error::Invalid(format!(
                        "offset unit {} cannot accept SI prefixes",
                        unit.symbol
                    )));
                }
            }
        }
        for text in self.texts() {
            if !symbol_valid(text) {
                return Err(Error::Invalid(format!(
                    "unit text ‘{text}’ must be 1–32 bytes without spaces, control characters, '/', '..' or a leading digit, sign or exponent"
                )));
            }
            if !seen.insert(text) {
                return Err(Error::Invalid(format!("unit text ‘{text}’ is not unique")));
            }
        }
        Ok(())
    }

    /// The unit with this exact symbol or alias.
    pub fn unit(&self, text: &str) -> Option<&UnitOfMeasure> {
        self.units
            .iter()
            .find(|u| u.symbol == text || u.aliases.iter().any(|a| a == text))
    }

    /// Resolve a unit text: an exact symbol or alias first, then an SI
    /// prefix followed by the symbol or an alias of a prefix-accepting unit.
    pub fn resolve(&self, text: &str) -> Option<ResolvedUnit> {
        if let Some(unit) = self.unit(text) {
            let offset = match unit.offset {
                Some(off) => Decimal::from_f64(off).ok()?,
                None => Decimal::ZERO,
            };
            return Some(ResolvedUnit {
                factor: unit.scale,
                exact: Decimal::from_f64(unit.scale).ok()?,
                offset,
                canonical: unit.symbol.clone(),
            });
        }
        let mut prefixes: Vec<&(&str, f64)> = SI_PREFIXES.iter().collect();
        prefixes.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
        for (prefix, factor) in prefixes {
            if let Some(rest) = text.strip_prefix(prefix)
                && let Some(unit) = self
                    .unit(rest)
                    .filter(|u| u.si_prefixes && u.offset.is_none())
            {
                return Some(ResolvedUnit {
                    factor: factor * unit.scale,
                    exact: prefixed(*factor, unit.scale)?,
                    offset: Decimal::ZERO,
                    canonical: format!("{}{}", canonical_prefix(*factor), unit.symbol),
                });
            }
        }
        None
    }

    /// Case-insensitive unit lookup against symbols, aliases, or a search-mode
    /// alias table. Never used by strict [`Self::resolve`].
    fn unit_search(
        &self,
        text: &str,
        unit_aliases: &std::collections::BTreeMap<String, String>,
    ) -> Option<&UnitOfMeasure> {
        if let Some(unit) = self.unit(text) {
            return Some(unit);
        }
        let lower = text.to_lowercase();
        if let Some(unit) = self.units.iter().find(|u| {
            u.symbol.to_lowercase() == lower || u.aliases.iter().any(|a| a.to_lowercase() == lower)
        }) {
            return Some(unit);
        }
        unit_aliases
            .get(&lower)
            .and_then(|canonical| self.unit(canonical))
    }

    /// Search-mode unit resolution: tries strict [`Self::resolve`] first, then
    /// resolves case-insensitive base units and ontology aliases while strictly
    /// preserving `m` (milli) vs `M` (mega). Never used for strict display or
    /// property validation.
    pub fn resolve_search(
        &self,
        text: &str,
        unit_aliases: &std::collections::BTreeMap<String, String>,
    ) -> Option<ResolvedUnit> {
        if let Some(resolved) = self.resolve(text) {
            return Some(resolved);
        }
        // Try splitting an SI prefix first (so `mOhm` -> milli + Ohm and
        // `MOhm` -> mega + Ohm, preserving `m` vs `M` strictly).
        if let Some((factor, rest)) = split_search_prefix(text)
            && !rest.is_empty()
            && let Some(unit) = self
                .unit_search(rest, unit_aliases)
                .filter(|u| u.si_prefixes && u.offset.is_none())
        {
            return Some(ResolvedUnit {
                factor: factor * unit.scale,
                exact: prefixed(factor, unit.scale)?,
                offset: Decimal::ZERO,
                canonical: format!("{}{}", canonical_prefix(factor), unit.symbol),
            });
        }
        // Whole-token base unit without prefix (`v` -> `V`, `hz` -> `Hz`, `ohm` -> `Ω`).
        if let Some(unit) = self.unit_search(text, unit_aliases) {
            let offset = match unit.offset {
                Some(off) => Decimal::from_f64(off).ok()?,
                None => Decimal::ZERO,
            };
            return Some(ResolvedUnit {
                factor: unit.scale,
                exact: Decimal::from_f64(unit.scale).ok()?,
                offset,
                canonical: unit.symbol.clone(),
            });
        }
        None
    }

    /// The single scaling rule: `value` in the unit `text` as an SI quantity.
    pub fn to_si(&self, value: f64, text: &str) -> Result<Quantity> {
        if text.len() > MAX_SYMBOL {
            return Err(failure("unit symbol exceeds 32 bytes"));
        }
        let unit = self
            .resolve(text)
            .ok_or_else(|| Error::Invalid(format!("unknown unit ‘{text}’")))?;
        let scaled = Quantity::new(value, self.dimension)?.scale(unit.factor)?;
        if unit.offset.is_zero() {
            Ok(scaled)
        } else {
            scaled.checked_add(Quantity::new(unit.offset.to_f64(), self.dimension)?)
        }
    }

    fn listing(&self) -> String {
        self.texts().collect::<Vec<_>>().join(", ")
    }
}

/// The exact factor of an SI prefix applied to a unit scale.
fn prefixed(prefix: f64, scale: f64) -> Option<Decimal> {
    Decimal::from_f64(prefix)
        .and_then(|p| p.checked_mul(Decimal::from_f64(scale)?))
        .ok()
}

/// The recorded spelling of a prefix factor.
fn canonical_prefix(factor: f64) -> &'static str {
    SI_PREFIXES
        .iter()
        .find(|(_, f)| *f == factor)
        .map_or("", |(p, _)| p)
}

/// Split an SI prefix from a search unit suffix, strictly preserving lowercase
/// `m` (milli, 1e-3) vs uppercase `M` (mega, 1e6), while allowing case-insensitive
/// unambiguous prefixes (`k`/`K`, `u`/`U`, `n`/`N`, `p`/`P`, `g`/`G`).
fn split_search_prefix(text: &str) -> Option<(f64, &str)> {
    if let Some(rest) = text.strip_prefix("da") {
        return Some((1e1, rest));
    }
    let first = text.chars().next()?;
    let rest = text.get(first.len_utf8()..)?;
    let factor = match first {
        'p' | 'P' => 1e-12,
        'n' | 'N' => 1e-9,
        'µ' | '\u{3bc}' | 'u' | 'U' => 1e-6,
        'm' => 1e-3,
        'M' => 1e6,
        'c' => 1e-2,
        'd' => 1e-1,
        'h' => 1e2,
        'k' | 'K' => 1e3,
        'g' | 'G' => 1e9,
        _ => return None,
    };
    Some((factor, rest))
}

/// A parsed quantity text.
#[derive(Clone, Debug, PartialEq)]
pub struct Parsed {
    pub quantity: Quantity,
    /// The exact SI value; `quantity` holds the nearest `f64`.
    pub si: Decimal,
    /// The unit written, in canonical spelling; `None` without a suffix.
    pub unit: Option<String>,
    /// Unscaled number and normalized suffix, for catalog interpretation
    /// rules (plain size codes and explicit-unit predicates).
    pub(crate) number: Decimal,
    pub(crate) suffix: String,
}

/// Split `number [whitespace] [suffix]`. The number is a decimal with
/// optional sign and exponent and `.` as the separator.
fn split_number(text: &str) -> Option<(&str, &str)> {
    let bytes = text.as_bytes();
    let mut end = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        end += 1;
    }
    let digits = |from: usize| {
        bytes[from..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count()
    };
    let integer = digits(end);
    end += integer;
    let mut fraction = 0;
    if bytes.get(end) == Some(&b'.') {
        fraction = digits(end + 1);
        end += 1 + fraction;
    }
    if integer + fraction == 0 {
        return None;
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let mut at = end + 1;
        if matches!(bytes.get(at), Some(b'+' | b'-')) {
            at += 1;
        }
        let exponent = digits(at);
        if exponent > 0 {
            end = at + exponent;
        }
    }
    Some((&text[..end], text[end..].trim_start()))
}

/// Read letter-as-decimal notation using only this set's units and SI
/// prefixes. A unit letter may be followed by the same unit spelled out
/// (`1R0Ω`); a multiplier may be followed by a unit (`4k7Ω`).
fn rkm(text: &str, units: &UnitSet) -> Option<String> {
    // A declared unit/alias containing digits must keep its exact meaning.
    if split_number(text).is_some_and(|(_, suffix)| units.resolve(suffix).is_some()) {
        return None;
    }
    let (sign, text) = if text.starts_with(['+', '-']) {
        text.split_at(1)
    } else {
        ("", text)
    };
    let end = text.bytes().take_while(u8::is_ascii_digit).count();
    let (whole, rest) = text.split_at(end);
    let letter = rest.chars().next()?;
    if matches!(letter, 'e' | 'E') {
        return None;
    }
    let marker = letter.to_string();
    let unit = units.unit(&marker);
    let marker = if letter == 'K' && unit.is_none() {
        "k"
    } else {
        &marker
    };
    let prefix = SI_PREFIXES.iter().any(|(p, _)| *p == marker);
    if unit.is_none() && (!prefix || whole.is_empty()) {
        return None;
    }
    let tail = rest.get(letter.len_utf8()..)?;
    let end = tail.bytes().take_while(u8::is_ascii_digit).count();
    if end == 0 {
        return None;
    }
    let (fraction, after) = tail.split_at(end);
    let after = after.trim_start();
    let suffix = if let Some(unit) = unit {
        if !after.is_empty() && units.unit(after) != Some(unit) {
            return None;
        }
        unit.symbol.clone()
    } else {
        format!("{marker}{after}")
    };
    let whole = if whole.is_empty() { "0" } else { whole };
    Some(format!("{sign}{whole}.{fraction}{suffix}"))
}

/// Parse quantity text against a unit set. The suffix resolves, first match
/// winning: (1) a unit symbol or alias; (2) an SI prefix and a
/// prefix-accepting unit; (3) a bare SI prefix applied to `default_unit`;
/// (4) no suffix, so `default_unit` applies. RKM notation (`4k7`, `1R0`)
/// and uppercase kilo (`4K7`, `4.7K`) follow the same rules. A declared
/// unit `K` retains its meaning; other unit text is never case-folded.
pub fn parse(text: &str, units: &UnitSet, default_unit: &str) -> Result<Parsed> {
    parse_in_unit(text, units, default_unit, None)
}

/// The same parser with a unit for suffix-free input, such as the `kV`
/// key in a catalog predicate. Scale directly in that unit: conversion
/// through the kind's default could overflow even when the result fits.
/// Bare multipliers retain their ordinary default-unit interpretation.
pub(crate) fn parse_in_unit(
    text: &str,
    units: &UnitSet,
    default_unit: &str,
    plain_unit: Option<&str>,
) -> Result<Parsed> {
    if text.len() > MAX_TEXT {
        return Err(Error::Limit("quantity text exceeds 128 bytes".into()));
    }
    let normalized = text.trim().replacen('\u{2212}', "-", 1);
    let normalized = rkm(&normalized, units).unwrap_or(normalized);
    let (number, suffix) = split_number(&normalized).ok_or_else(|| {
        Error::Invalid(format!(
            "‘{}’ is not a number with an optional unit",
            text.trim()
        ))
    })?;
    // Only a leading kilo marker is normalized, never letters inside a
    // unit name, and an exact unit/alias always wins.
    let kilo;
    let suffix = if units.resolve(suffix).is_none()
        && units.unit("K").is_none()
        && let Some(rest) = suffix.strip_prefix('K')
    {
        kilo = format!("k{rest}");
        kilo.as_str()
    } else {
        suffix
    };
    let number: Decimal = number.parse()?;
    let default = units.unit(default_unit).ok_or_else(|| {
        Error::Invalid(format!(
            "default unit ‘{default_unit}’ is not in the unit set"
        ))
    })?;
    let (resolved, unit) = if suffix.is_empty() {
        let resolved = units
            .resolve(plain_unit.unwrap_or(default_unit))
            .ok_or_else(|| Error::Invalid("the plain-number unit is not in the unit set".into()))?;
        (resolved, None)
    } else if let Some(resolved) = units.resolve(suffix) {
        let canonical = resolved.canonical.clone();
        (resolved, Some(canonical))
    } else if let Some(factor) = SI_PREFIXES
        .iter()
        .find(|(p, _)| *p == suffix)
        .filter(|_| default.si_prefixes)
        .map(|(_, f)| f)
    {
        let canonical = format!("{}{}", canonical_prefix(*factor), default.symbol);
        (
            ResolvedUnit {
                factor: factor * default.scale,
                exact: prefixed(*factor, default.scale)
                    .ok_or_else(|| failure("unit scale has no decimal form"))?,
                offset: Decimal::ZERO,
                canonical: canonical.clone(),
            },
            Some(canonical),
        )
    } else {
        return Err(Error::Invalid(format!(
            "‘{suffix}’ is not a unit of this quantity kind (units: {})",
            units.listing()
        )));
    };
    let si = number
        .checked_mul(resolved.exact)?
        .checked_add(resolved.offset)?;
    let quantity = Quantity::new(si.to_f64(), units.dimension)?;
    Ok(Parsed {
        quantity,
        si,
        unit,
        number,
        suffix: suffix.to_owned(),
    })
}

/// Search-mode counterpart of [`parse_in_unit`]: uses [`UnitSet::resolve_search`]
/// so queries like `3.3v`, `500ma`, `10uf`, `20mOhm`, `10MOhm`, `100hz` resolve
/// cleanly while preserving `m` vs `M`. Never used for strict property editing.
pub(crate) fn parse_search_in_unit(
    text: &str,
    units: &UnitSet,
    default_unit: &str,
    plain_unit: Option<&str>,
    unit_aliases: &std::collections::BTreeMap<String, String>,
) -> Result<Parsed> {
    if let Ok(strict) = parse_in_unit(text, units, default_unit, plain_unit) {
        return Ok(strict);
    }
    if text.len() > MAX_TEXT {
        return Err(Error::Limit("quantity text exceeds 128 bytes".into()));
    }
    let normalized = text.trim().replacen('\u{2212}', "-", 1);
    let normalized = rkm(&normalized, units).unwrap_or(normalized);
    let (number, suffix) = split_number(&normalized).ok_or_else(|| {
        Error::Invalid(format!(
            "‘{}’ is not a number with an optional unit",
            text.trim()
        ))
    })?;
    let kilo;
    let suffix = if units.resolve_search(suffix, unit_aliases).is_none()
        && units.unit("K").is_none()
        && let Some(rest) = suffix.strip_prefix('K')
    {
        kilo = format!("k{rest}");
        kilo.as_str()
    } else {
        suffix
    };
    let number: Decimal = number.parse()?;
    let default = units.unit(default_unit).ok_or_else(|| {
        Error::Invalid(format!(
            "default unit ‘{default_unit}’ is not in the unit set"
        ))
    })?;
    let (resolved, unit) = if suffix.is_empty() {
        let resolved = units
            .resolve_search(plain_unit.unwrap_or(default_unit), unit_aliases)
            .ok_or_else(|| Error::Invalid("the plain-number unit is not in the unit set".into()))?;
        (resolved, None)
    } else if let Some(resolved) = units.resolve_search(suffix, unit_aliases) {
        let canonical = resolved.canonical.clone();
        (resolved, Some(canonical))
    } else if let Some(factor) = SI_PREFIXES
        .iter()
        .find(|(p, _)| *p == suffix)
        .filter(|_| default.si_prefixes)
        .map(|(_, f)| f)
    {
        let canonical = format!("{}{}", canonical_prefix(*factor), default.symbol);
        (
            ResolvedUnit {
                factor: factor * default.scale,
                exact: prefixed(*factor, default.scale)
                    .ok_or_else(|| failure("unit scale has no decimal form"))?,
                offset: Decimal::ZERO,
                canonical: canonical.clone(),
            },
            Some(canonical),
        )
    } else {
        return Err(Error::Invalid(format!(
            "‘{suffix}’ is not a unit of this quantity kind (units: {})",
            units.listing()
        )));
    };
    let si = number
        .checked_mul(resolved.exact)?
        .checked_add(resolved.offset)?;
    let quantity = Quantity::new(si.to_f64(), units.dimension)?;
    Ok(Parsed {
        quantity,
        si,
        unit,
        number,
        suffix: suffix.to_owned(),
    })
}

/// A number rounded to 12 significant digits, in plain or exponent notation.
pub fn format_number(value: f64) -> String {
    Decimal::from_f64(value).map_or_else(|_| value.to_string(), |d| d.to_string())
}

/// `si` in units of `factor`: exact for a power-of-ten factor, otherwise
/// rounded to 12 significant digits.
fn in_units(si: Decimal, factor: Decimal) -> Decimal {
    factor
        .power_of_ten()
        .and_then(|n| si.shift(-n).ok())
        .or_else(|| Decimal::from_f64(si.to_f64() / factor.to_f64()).ok())
        .unwrap_or(si)
}

/// [`format_decimal`] for an `f64` SI value, rounded to 12 significant digits.
pub fn format(si: f64, units: &UnitSet, default_unit: &str, display_unit: Option<&str>) -> String {
    Decimal::from_f64(si).map_or_else(
        |_| si.to_string(),
        |si| format_decimal(si, units, default_unit, display_unit),
    )
}

/// Text for an SI value: in `display_unit` when it resolves, otherwise in
/// `default_unit`, with an engineering prefix when that unit accepts one.
/// The digits are exact when the unit's scale is a power of ten.
pub fn format_decimal(
    si: Decimal,
    units: &UnitSet,
    default_unit: &str,
    display_unit: Option<&str>,
) -> String {
    if let Some(resolved) = display_unit.and_then(|d| units.resolve(d)) {
        let shifted = if resolved.offset.is_zero() {
            si
        } else {
            si.checked_sub(resolved.offset).unwrap_or(si)
        };
        return format!(
            "{} {}",
            in_units(shifted, resolved.exact),
            resolved.canonical
        );
    }
    let Some((unit, scale)) = units
        .unit(default_unit)
        .and_then(|u| Some((u, Decimal::from_f64(u.scale).ok()?)))
    else {
        return si.to_string();
    };
    let shifted = match unit.offset.and_then(|o| Decimal::from_f64(o).ok()) {
        Some(off) if !off.is_zero() => si.checked_sub(off).unwrap_or(si),
        _ => si,
    };
    let value = in_units(shifted, scale);
    let (prefix, power) = if unit.si_prefixes && !value.is_zero() {
        ENGINEERING
            .iter()
            .find(|(_, n)| value.leading_exponent() >= *n)
            .copied()
            .unwrap_or(("p", -12))
    } else {
        ("", 0)
    };
    let shown = value.shift(-power).unwrap_or(value);
    format!("{shown} {prefix}{}", unit.symbol)
}

#[cfg(test)]
mod tests;
