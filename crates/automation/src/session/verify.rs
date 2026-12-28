//! Verifiers of a part's values against its datasheet, with no model
//! (decision engine §3.3): `library.compare_lands` holds a footprint's lands
//! to the numbers its land pattern states (the core's
//! [`sparksmith_core::library::lands`]), and
//! `library.value_on_page` finds a value's text on the page it is cited to,
//! alone, in a min/nom/max row or inside a printed range.
use super::{Error, Result, Session};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sparksmith_core::library::Definition;
use sparksmith_core::library::lands::{self, StatedLands};
use sparksmith_core::library::pinout::{
    MAX_PINOUT_PINS, MAX_PINOUT_VARIANTS, MAX_ROW_NUMBERS, PinNumbers, PinoutDocument, numbers,
};
use sparksmith_core::{DefinitionId, FootprintRef, PackageRef};
use std::collections::BTreeMap;

/// The longest document title or value text, bytes.
const MAX_NAME: usize = 256;
/// The matches a page answers at most.
const MAX_MATCHES: usize = 32;
/// The other pages named at most.
const MAX_ELSEWHERE: usize = 64;
/// The words kept on each side of a match, characters.
const CONTEXT_CHARS: usize = 40;
/// A page with less text than this, characters, is read as a drawing whose
/// numbers are graphics rather than text (local models' first part-plugin
/// run: drawing pages carried under about 300).
const SPARSE_CHARS: usize = 300;
/// Minimum count of non-GD&T linear decimal dimensions required for a
/// non-sparse page to be treated as carrying a searchable dimension table
/// rather than prose/headers around vector-drawn CAD artwork.
const MIN_LINEAR_DECIMALS: usize = 4;
/// What may stand between the two ends of a printed range, trimmed.
const RANGE_MARKS: [&str; 7] = ["-", "–", "—", "~", "to", "...", "…"];

fn refused(code: &str, message: String) -> Error {
    Error::refused(Box::new(crate::front::Error {
        code: code.to_owned(),
        message,
        ..crate::front::Error::default()
    }))
}

/// A footprint to check: a draft, or a published revision.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum FootprintTarget {
    Draft(DefinitionId),
    Revision(FootprintRef),
}

/// `library.compare_lands`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompareLandsParams {
    pub footprint: FootprintTarget,
    pub stated: StatedLands,
}

/// `library.value_on_page`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ValueOnPageParams {
    /// An attached document's title; may be left out when one is attached.
    #[serde(default)]
    pub document: Option<String>,
    /// The page it is cited to, 1-based.
    pub page: u32,
    /// The value: a number, or the number as text (`"1.68"`, `"1,68"`),
    /// since a plugin's wire carries integers and text only.
    pub value: GivenValue,
    /// Its unit as printed (`mm`, `V`), when the match should name it.
    #[serde(default)]
    pub unit: Option<String>,
}

/// A value given to `library.value_on_page`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum GivenValue {
    Number(f64),
    Text(String),
}

impl GivenValue {
    /// The number, a decimal comma read as a point.
    fn number(&self) -> Option<f64> {
        match self {
            Self::Number(v) => Some(*v),
            Self::Text(t) if t.len() <= MAX_NAME => t.trim().replace(',', ".").parse::<f64>().ok(),
            Self::Text(_) => None,
        }
        .filter(|v| v.is_finite())
    }
}

/// How a value was found printed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    /// A number on its own.
    Exact,
    /// The first of a min/nom/max row (`1.63 1.68 1.73`) or the low end of
    /// a range (`1.63–1.73`).
    Min,
    /// The middle of a min/nom/max row.
    Nom,
    /// The last of a min/nom/max row or the high end of a range.
    Max,
    /// Between the ends of a min/nom/max row or a range, equal to neither.
    InRange,
}

/// How much text a page has to check against.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PageText {
    /// None: an image or vector drawing with no text layer.
    None,
    /// Under 300 characters: likely a drawing whose dimensions are graphics.
    Sparse,
    Text,
}

/// One place a value is printed.
#[derive(Serialize, JsonSchema)]
pub(super) struct PageMatch {
    /// The words around it.
    words: String,
    /// The numbers as printed: the one number, the row or the range.
    printed: String,
    kind: MatchKind,
    /// The unit follows the number, row or range.
    with_unit: bool,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct ValueOnPageReply {
    document: String,
    page: u32,
    /// The value is printed on the page: alone with its unit following
    /// (when one is given), or in a row or range with its unit following
    /// or printed elsewhere on the page (a column heading).
    found: bool,
    matches: Vec<PageMatch>,
    /// The unit is printed on the page as a word; false when none is given.
    unit_on_page: bool,
    /// How well the page could be checked: a value not found on a page
    /// with no or little text is unverified, not wrong.
    page_text: PageText,
    /// The page's text, characters, spaces left out.
    page_chars: usize,
    /// The answer for a person: "page 41 has no text to check against".
    words: String,
    /// Other pages that print it, when the cited one does not.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    elsewhere: Vec<u32>,
}

/// One printed number: its value and where it stands, in characters.
struct Number {
    value: f64,
    begin: usize,
    end: usize,
}

/// The unsigned numbers printed in `chars`. A decimal comma reads as a
/// point; a digit run joined to a letter or another number is no number,
/// except a decimal dimension immediately following a CAD quantity multiplier
/// such as `24X0.60` or `4x0.50`.
fn numbers(chars: &[char]) -> Vec<Number> {
    let mut out = Vec::new();
    let mut k = 0;
    while k < chars.len() {
        let starts_after_multiplier = k >= 2
            && matches!(chars[k - 1], 'X' | 'x')
            && chars[k - 2].is_ascii_digit()
            && !(chars[k - 2] == '0' && (k == 2 || !chars[k - 3].is_ascii_digit()));
        let has_decimal_ahead = |start: usize| -> bool {
            let mut j = start;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            j < chars.len()
                && matches!(chars[j], '.' | ',')
                && chars.get(j + 1).is_some_and(char::is_ascii_digit)
        };
        let starts = chars[k].is_ascii_digit()
            && (k == 0
                || !(chars[k - 1].is_ascii_alphanumeric() || matches!(chars[k - 1], '.' | ','))
                || (starts_after_multiplier && has_decimal_ahead(k)));
        if !starts {
            k += 1;
            continue;
        }
        let begin = k;
        let mut digits = String::new();
        let mut decimal = false;
        while k < chars.len() {
            let c = chars[k];
            if c.is_ascii_digit() {
                digits.push(c);
            } else if matches!(c, '.' | ',')
                && !decimal
                && chars.get(k + 1).is_some_and(char::is_ascii_digit)
            {
                decimal = true;
                digits.push('.');
            } else {
                break;
            }
            k += 1;
        }
        if let Ok(value) = digits.parse::<f64>() {
            out.push(Number {
                value,
                begin,
                end: k,
            });
        }
    }
    out
}

/// How two numbers printed one after the other are joined.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Join {
    /// Only spaces or tabs: neighbouring table columns.
    Column,
    /// A range mark (`–`, `-`, `~`, `to`).
    Range,
    /// A symmetric tolerance mark (`±`, `+/-`).
    Tolerance,
    None,
}

fn join(chars: &[char], a: &Number, b: &Number) -> Join {
    let gap: String = chars[a.end..b.begin].iter().collect();
    if !gap.is_empty() && gap.chars().all(|c| c == ' ' || c == '\t') {
        Join::Column
    } else if !gap.contains('\n') && matches!(gap.trim(), "±" | "+/-" | "+/–" | "+/−") {
        Join::Tolerance
    } else if !gap.contains('\n') && RANGE_MARKS.contains(&gap.trim()) {
        // An asymmetric dash with leading whitespace and no trailing whitespace
        // (e.g. `0 -8`, `0 -12` on mechanical angle callouts or negative next
        // columns) is not a length range.
        let trimmed = gap.trim();
        let asymmetric_dash = matches!(trimmed, "-" | "–" | "—")
            && gap.starts_with(char::is_whitespace)
            && !gap.ends_with(char::is_whitespace);
        if asymmetric_dash {
            Join::None
        } else {
            Join::Range
        }
    } else {
        Join::None
    }
}

fn equal(a: f64, b: f64) -> bool {
    (a - b).abs() <= b.abs().max(1.0) * 1e-9
}

/// How `value` stands to a min/nom/max row or a range.
fn within(ends: [f64; 2], nom: Option<f64>, value: f64) -> Option<MatchKind> {
    if equal(ends[0], value) {
        Some(MatchKind::Min)
    } else if nom.is_some_and(|n| equal(n, value)) {
        Some(MatchKind::Nom)
    } else if equal(ends[1], value) {
        Some(MatchKind::Max)
    } else if ends[0] < value && value < ends[1] {
        Some(MatchKind::InRange)
    } else {
        None
    }
}

/// One place `value` is printed in `text`.
pub(super) struct Hit {
    pub(super) words: String,
    pub(super) printed: String,
    pub(super) kind: MatchKind,
    pub(super) with_unit: bool,
    pub(super) reference_bracketed: bool,
}

/// Immediate trailing text on the same line after `end` (skipping horizontal
/// spaces/tabs only, never newlines).
fn rest_after(chars: &[char], end: usize) -> String {
    chars[end..]
        .iter()
        .skip_while(|c| **c == ' ' || **c == '\t')
        .take(16)
        .collect()
}

/// Whether `rest` begins with `unit` (case-insensitive, respecting an
/// alphanumeric word boundary when `unit` ends with a letter or digit).
fn matches_unit(rest: &str, unit: &str) -> bool {
    let rest_lower = rest.to_lowercase();
    let unit_lower = unit.to_lowercase();
    if !rest_lower.starts_with(&unit_lower) {
        return false;
    }
    if unit.chars().last().is_some_and(char::is_alphanumeric) {
        let after = rest_lower[unit_lower.len()..].chars().next();
        if after.is_some_and(char::is_alphanumeric) {
            return false;
        }
    }
    true
}

/// Extract a leading unit token from `rest` if it names a known physical/
/// electrical/angular unit, so incompatible units (such as `°`, `deg`, `%`,
/// `mil`, `in`, `V`, `A`, `Hz`, `Ω`, `°C`, `pF`, `nF`, `µF`) are rejected
/// when searching for a different unit (such as `"mm"`).
fn leading_unit_token(rest: &str) -> Option<&str> {
    for sym in ["°C", "°F", "°", "%", "Ω", "\u{2126}"] {
        if rest.starts_with(sym) {
            return Some(sym);
        }
    }
    for prefix in ["µ", "μ"] {
        if let Some(after) = rest.strip_prefix(prefix) {
            let alpha_len = after.bytes().take_while(u8::is_ascii_alphabetic).count();
            if alpha_len > 0 {
                let next = after[alpha_len..].chars().next();
                if !next.is_some_and(char::is_alphanumeric) {
                    let lower_suffix = after[..alpha_len].to_ascii_lowercase();
                    if matches!(
                        lower_suffix.as_str(),
                        "f" | "a" | "v" | "s" | "m" | "h" | "w"
                    ) {
                        return Some(&rest[..prefix.len() + alpha_len]);
                    }
                }
            }
        }
    }
    let alpha_len = rest.bytes().take_while(u8::is_ascii_alphabetic).count();
    if alpha_len == 0 {
        return None;
    }
    let next = rest[alpha_len..].chars().next();
    if next.is_some_and(char::is_alphanumeric) {
        return None;
    }
    let word = &rest[..alpha_len];
    if matches!(word, "k" | "K" | "M" | "m" | "u")
        && let Some(ohm) = rest[alpha_len..].chars().next()
        && matches!(ohm, 'Ω' | '\u{2126}')
    {
        return Some(&rest[..alpha_len + ohm.len_utf8()]);
    }
    // Single-letter SI units stay case-sensitive so English articles like "a"
    // never look like Amperes.
    if matches!(word, "V" | "A") {
        return Some(word);
    }
    let lower = word.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "deg"
            | "mil"
            | "mils"
            | "in"
            | "inch"
            | "inches"
            | "mm"
            | "cm"
            | "um"
            | "hz"
            | "khz"
            | "mhz"
            | "ghz"
            | "pf"
            | "nf"
            | "uf"
            | "mf"
            | "ma"
            | "ua"
            | "mv"
            | "uv"
            | "kv"
            | "ohm"
            | "ohms"
    ) {
        return Some(word);
    }
    None
}

/// Whether `chars[end..]` begins with a known unit incompatible with `unit`,
/// or continues directly into an asymmetric negative-number callout with an
/// incompatible unit (e.g. `0 -8°`, `0 -10°`, `0 -8 deg`).
fn has_incompatible_unit(
    chars: &[char],
    end: usize,
    unit: Option<&str>,
    declared_linear: bool,
) -> bool {
    let Some(want) = unit else {
        return false;
    };
    let rest = rest_after(chars, end);
    if matches_unit(&rest, want) {
        return false;
    }
    if let Some(tok) = leading_unit_token(&rest) {
        // On a mechanical drawing declaring its linear unit (e.g. "All linear
        // dimensions are in millimeters"), a space-separated uppercase `A` is
        // GD&T Datum A (e.g. `B 1.3 1.1 A 2.2 2.0`), not Amperes.
        let is_gdt_datum_a = declared_linear
            && tok == "A"
            && chars.get(end).is_some_and(|c| matches!(*c, ' ' | '\t'));
        if !is_gdt_datum_a {
            return true;
        }
    }
    if let Some(after_dash) = rest
        .strip_prefix('-')
        .or_else(|| rest.strip_prefix('–'))
        .or_else(|| rest.strip_prefix('—'))
        .or_else(|| rest.strip_prefix('−'))
    {
        let bytes = after_dash.as_bytes();
        let mut idx = 0;
        let mut saw_digit = false;
        let mut saw_dot = false;
        while idx < bytes.len() {
            let b = bytes[idx];
            if b.is_ascii_digit() {
                saw_digit = true;
                idx += 1;
            } else if matches!(b, b'.' | b',')
                && !saw_dot
                && saw_digit
                && bytes.get(idx + 1).is_some_and(u8::is_ascii_digit)
            {
                saw_dot = true;
                idx += 1;
            } else {
                break;
            }
        }
        if saw_digit {
            let tail = after_dash[idx..].trim_start_matches([' ', '\t']);
            if !matches_unit(tail, want) && leading_unit_token(tail).is_some() {
                return true;
            }
        }
    }
    false
}

/// If `chars[begin..end]` is directly enclosed in matching reference
/// parentheses `(...)` or brackets `[...]`, return the character index
/// immediately past the closing bracket.
fn bracket_span(chars: &[char], begin: usize, end: usize) -> Option<usize> {
    let mut open = begin;
    while open > 0 && matches!(chars[open - 1], ' ' | '\t') {
        open -= 1;
    }
    if open == 0 {
        return None;
    }
    let expected_close = match chars[open - 1] {
        '(' => ')',
        '[' => ']',
        _ => return None,
    };
    let mut close = end;
    while close < chars.len() && matches!(chars[close], ' ' | '\t') {
        close += 1;
    }
    (chars.get(close) == Some(&expected_close)).then_some(close + 1)
}

/// True when `first .. last` is a bare unitless `0 - N` / `0 ~ N` / `0 to N`
/// integer range (`lo == 0`, pure integer `hi >= 2` with no decimal point and
/// no explicit linear unit), such as TI's `0° - 8°` whose vector-drawn degree
/// symbol is dropped by PDF text extraction. Real linear standoff ranges
/// always have a decimal upper bound (e.g. `0 - 0.10`, `0.0 - 0.15`).
fn is_bare_integer_angle_range(
    chars: &[char],
    first: &Number,
    last: &Number,
    unit: Option<&str>,
    after_bracket: Option<usize>,
) -> bool {
    let Some(want) = unit else {
        return false;
    };
    if linear_unit_aliases(&want.to_lowercase()).is_none() {
        return false;
    }
    if !equal(first.value, 0.0) || last.value < 2.0 {
        return false;
    }
    let hi_has_decimal = chars[last.begin..last.end]
        .iter()
        .any(|c| matches!(*c, '.' | ','));
    if hi_has_decimal {
        return false;
    }
    let rest_inner = rest_after(chars, last.end);
    let rest_outer = after_bracket.map(|after| rest_after(chars, after));
    let has_explicit_unit = matches_unit(&rest_inner, want)
        || rest_outer.as_deref().is_some_and(|r| matches_unit(r, want));
    !has_explicit_unit
}

/// Each place `value` is printed in `text`: a number equal to it, or a
/// min/nom/max row (three ascending numbers apart by spaces only) or a
/// range (two ascending numbers about a range mark) or a tolerance
/// (`nom ± tol`) that holds it, with the words around it and whether `unit`
/// follows. A number alone may carry a minus sign; a row or range is read
/// unsigned.
pub(super) fn printed(text: &str, value: f64, unit: Option<&str>) -> Vec<Hit> {
    let chars: Vec<char> = text.chars().collect();
    let found = numbers(&chars);
    let declared_linear = unit.is_some_and(|u| page_declares_unit(text, u));
    let mut out = Vec::new();
    let hit = |begin: usize, end: usize, kind: MatchKind| {
        let after_bracket = bracket_span(&chars, begin, end);
        let rest_inner = rest_after(&chars, end);
        let rest_outer = after_bracket.map(|after| rest_after(&chars, after));
        let with_unit = unit.is_some_and(|u| {
            matches_unit(&rest_inner, u)
                || rest_outer.as_deref().is_some_and(|r| matches_unit(r, u))
        });
        let from = begin.saturating_sub(CONTEXT_CHARS);
        let to = (end + CONTEXT_CHARS).min(chars.len());
        let words: String = chars[from..to].iter().collect();
        Hit {
            words: words.split_whitespace().collect::<Vec<_>>().join(" "),
            printed: chars[begin..end].iter().collect(),
            kind,
            with_unit,
            reference_bracketed: after_bracket.is_some(),
        }
    };
    let check_span = |out: &mut Vec<Hit>,
                      first: &Number,
                      last: &Number,
                      ends: [f64; 2],
                      nom: Option<f64>,
                      is_range: bool| {
        if out.len() >= MAX_MATCHES {
            return;
        }
        let after_bracket = bracket_span(&chars, first.begin, last.end);
        let incompatible = has_incompatible_unit(&chars, first.end, unit, declared_linear)
            || has_incompatible_unit(&chars, last.end, unit, declared_linear)
            || after_bracket
                .is_some_and(|after| has_incompatible_unit(&chars, after, unit, declared_linear))
            || (is_range && is_bare_integer_angle_range(&chars, first, last, unit, after_bracket));
        if !incompatible && let Some(kind) = within(ends, nom, value) {
            out.push(hit(first.begin, last.end, kind));
        }
    };
    let mut k = 0;
    while k < found.len() && out.len() < MAX_MATCHES {
        // The run of numbers joined to this one.
        let mut run = k + 1;
        while run < found.len() && join(&chars, &found[run - 1], &found[run]) != Join::None {
            run += 1;
        }
        let group = &found[k..run];
        let joins: Vec<Join> = group
            .windows(2)
            .map(|w| join(&chars, &w[0], &w[1]))
            .collect();
        let v: Vec<f64> = group.iter().map(|n| n.value).collect();
        let (first, last) = (&group[0], &group[group.len() - 1]);
        let row = group.len() == 3
            && joins.iter().all(|j| *j == Join::Column)
            && v[0] <= v[1]
            && v[1] <= v[2]
            && v[0] < v[2];
        let range = group.len() == 2 && joins == [Join::Range] && v[0] < v[1];
        let tolerance =
            group.len() == 2 && joins == [Join::Tolerance] && v[1] > 0.0 && v[1] <= v[0];
        let dual_row = group.len() == 6
            && joins.iter().all(|j| *j == Join::Column)
            && v[0] <= v[1]
            && v[1] <= v[2]
            && v[0] < v[2]
            && v[3] <= v[4]
            && v[4] <= v[5]
            && v[3] < v[5];
        let dual_range = group.len() == 4
            && joins == [Join::Range, Join::Column, Join::Range]
            && v[0] < v[1]
            && v[2] < v[3];
        if row || range {
            check_span(
                &mut out,
                first,
                last,
                [v[0], v[group.len() - 1]],
                row.then_some(v[1]),
                range,
            );
        } else if tolerance {
            check_span(
                &mut out,
                first,
                last,
                [v[0] - v[1], v[0] + v[1]],
                Some(v[0]),
                false,
            );
        } else if dual_row {
            check_span(
                &mut out,
                &group[0],
                &group[2],
                [v[0], v[2]],
                Some(v[1]),
                false,
            );
            check_span(
                &mut out,
                &group[3],
                &group[5],
                [v[3], v[5]],
                Some(v[4]),
                false,
            );
        } else if dual_range {
            check_span(&mut out, &group[0], &group[1], [v[0], v[1]], None, true);
            check_span(&mut out, &group[2], &group[3], [v[2], v[3]], None, true);
        } else {
            for n in group {
                let negative = n.begin > 0 && matches!(chars[n.begin - 1], '-' | '−');
                let number = if negative { -n.value } else { n.value };
                if equal(number, value) && out.len() < MAX_MATCHES {
                    let begin = if negative { n.begin - 1 } else { n.begin };
                    let after_bracket = bracket_span(&chars, begin, n.end);
                    let incompatible = has_incompatible_unit(&chars, n.end, unit, declared_linear)
                        || after_bracket.is_some_and(|after| {
                            has_incompatible_unit(&chars, after, unit, declared_linear)
                        });
                    if !incompatible {
                        out.push(hit(begin, n.end, MatchKind::Exact));
                    }
                }
            }
        }
        k = run;
    }
    out
}

fn word_printed(text_lower: &str, word: &str) -> bool {
    text_lower.match_indices(word).any(|(at, _)| {
        let before = text_lower[..at].chars().next_back();
        let after = text_lower[at + word.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

fn linear_unit_aliases(unit_lower: &str) -> Option<&'static [&'static str]> {
    match unit_lower {
        "mm" | "millimeter" | "millimeters" | "millimetre" | "millimetres" => Some(&[
            "mm",
            "millimeters",
            "millimetres",
            "millimeter",
            "millimetre",
        ]),
        "in" | "inch" | "inches" => Some(&["in", "inch", "inches"]),
        "mil" | "mils" => Some(&["mil", "mils"]),
        "cm" | "centimeter" | "centimeters" | "centimetre" | "centimetres" => Some(&[
            "cm",
            "centimeters",
            "centimetres",
            "centimeter",
            "centimetre",
        ]),
        "um" | "µm" | "μm" | "micrometer" | "micrometers" | "micrometre" | "micrometres"
        | "micron" | "microns" => Some(&[
            "um",
            "µm",
            "μm",
            "micrometers",
            "micrometres",
            "micrometer",
            "micrometre",
            "microns",
            "micron",
        ]),
        _ => None,
    }
}

fn phrase_with_trailing_boundary(text_lower: &str, phrase: &str) -> bool {
    text_lower.match_indices(phrase).any(|(at, _)| {
        let after = text_lower[at + phrase.len()..].chars().next();
        !after.is_some_and(char::is_alphanumeric)
    })
}

/// Whether any line of `text` explicitly declares a drawing-wide linear unit
/// matching `unit` (case-insensitive), such as `"All linear dimensions are in
/// millimeters."`, `"PACKAGE OUTLINE (mm)"`, `"UNITS: mm"`, `"Units MILLIMETERS"`,
/// `"Unit of Measure = mm"`, `"DIMENSIONS [mm]"`, or a mechanical table unit
/// header (`"millimeters inches"` / standalone `"MILLIMETERS"` beside `"Units"`).
fn page_declares_unit(text: &str, unit: &str) -> bool {
    const CONTEXT_WORDS: [&str; 9] = [
        "dimension",
        "dimensions",
        "unit",
        "units",
        "scale",
        "outline",
        "layout",
        "drawing",
        "mechanical",
    ];
    let unit_lower = unit.to_lowercase();
    let Some(aliases) = linear_unit_aliases(&unit_lower) else {
        return false;
    };
    let lines: Vec<String> = text
        .lines()
        .map(|line| {
            line.to_lowercase()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    let has_units_or_limits = lines.iter().any(|collapsed| {
        word_printed(collapsed, "units")
            || word_printed(collapsed, "dimension limits")
            || word_printed(collapsed, "mechanical data")
    });
    lines.iter().any(|collapsed| {
        let has_alias = aliases.iter().any(|alias| word_printed(collapsed, alias));
        if !has_alias {
            return false;
        }
        // Dual-unit mechanical table header (e.g. ST `millimeters inches(14)` or `mm Inches`).
        if word_printed(collapsed, "inches") || word_printed(collapsed, "inch") {
            return true;
        }
        // Standalone unit header line (e.g. Microchip `MILLIMETERS` in a `Units`/`Dimension Limits` table).
        if has_units_or_limits && aliases.iter().any(|alias| collapsed == alias) {
            return true;
        }
        if !CONTEXT_WORDS.iter().any(|kw| word_printed(collapsed, kw)) {
            return false;
        }
        aliases.iter().any(|alias| {
            let in_phrase = format!("in {alias}");
            let units_phrase = format!("units {alias}");
            let unit_phrase = format!("unit {alias}");
            let eq_spaced = format!("= {alias}");
            let eq_tight = format!("={alias}");
            let colon_spaced = format!(": {alias}");
            let colon_tight = format!(":{alias}");
            let paren = format!("({alias})");
            let bracket = format!("[{alias}]");
            word_printed(collapsed, &in_phrase)
                || word_printed(collapsed, &units_phrase)
                || word_printed(collapsed, &unit_phrase)
                || phrase_with_trailing_boundary(collapsed, &eq_spaced)
                || phrase_with_trailing_boundary(collapsed, &eq_tight)
                || phrase_with_trailing_boundary(collapsed, &colon_spaced)
                || phrase_with_trailing_boundary(collapsed, &colon_tight)
                || collapsed.contains(&paren)
                || collapsed.contains(&bracket)
        })
    })
}

fn is_gdt_datum_callout(chars: &[char], end: usize) -> bool {
    let rest = rest_after(chars, end);
    let Some(first) = rest.split_whitespace().next() else {
        return false;
    };
    chars.get(end).is_some_and(|c| matches!(*c, ' ' | '\t'))
        && matches!(first, "A" | "B" | "C" | "D" | "E" | "H")
}

/// Whether a non-sparse page carries searchable linear dimensions in `unit`
/// (as opposed to prose, headers, or GD&T datum frames around vector CAD artwork).
fn page_has_linear_dimensions(text: &str, unit: &str) -> bool {
    if linear_unit_aliases(&unit.to_lowercase()).is_none() {
        return true;
    }
    if !unit_printed(text, unit) {
        return false;
    }
    let chars: Vec<char> = text.chars().collect();
    let declared_linear = page_declares_unit(text, unit);
    let count = numbers(&chars)
        .into_iter()
        .filter(|n| {
            let has_decimal = chars[n.begin..n.end]
                .iter()
                .any(|c| matches!(*c, '.' | ','));
            let with_unit = matches_unit(&rest_after(&chars, n.end), unit);
            (has_decimal || with_unit)
                && !has_incompatible_unit(&chars, n.end, Some(unit), declared_linear)
                && !is_gdt_datum_callout(&chars, n.end)
        })
        .count();
    count >= MIN_LINEAR_DECIMALS
}

/// `unit` printed in `text` as a word of its own, any case (including spelled-out
/// aliases for linear units such as `millimeters` / `millimetres` for `mm`).
fn unit_printed(text: &str, unit: &str) -> bool {
    let text_lower = text.to_lowercase();
    let unit_lower = unit.to_lowercase();
    if word_printed(&text_lower, &unit_lower) {
        return true;
    }
    if let Some(aliases) = linear_unit_aliases(&unit_lower) {
        return aliases.iter().any(|alias| word_printed(&text_lower, alias));
    }
    false
}

/// The page holds the value: see [`ValueOnPageReply::found`].
fn holds(hits: &[Hit], unit: Option<&str>, unit_on_page: bool, page_declares_unit: bool) -> bool {
    match unit {
        None => !hits.is_empty(),
        Some(_) => hits.iter().any(|h| {
            h.with_unit
                || ((h.kind != MatchKind::Exact || h.reference_bracketed || page_declares_unit)
                    && unit_on_page)
        }),
    }
}

/// A package to check: a draft, or a published revision.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum PackageTarget {
    Draft(DefinitionId),
    Revision(PackageRef),
}

/// `library.compare_pins`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ComparePinsParams {
    /// The pinout to check; left out, the working pinout document
    /// (`assist.pinout_edit`) that `handle` names, or the only one open.
    #[serde(default)]
    pub document: Option<PinoutDocument>,
    #[serde(default)]
    pub handle: Option<String>,
    pub package: PackageTarget,
    /// The document's package variant to compare; may be left out when it
    /// has one.
    #[serde(default)]
    pub variant: Option<String>,
}

/// What `library.compare_pins` reads of a pinout, so a working document
/// still being filled is read as far as it goes.
#[derive(Deserialize)]
struct Numbered {
    #[serde(default)]
    variants: Vec<NumberedVariant>,
    #[serde(default)]
    pins: Vec<NumberedPin>,
}

#[derive(Deserialize)]
struct NumberedVariant {
    name: String,
}

#[derive(Deserialize)]
struct NumberedPin {
    row: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    number: BTreeMap<String, PinNumbers>,
}

impl Session {
    /// `library.compare_pins`.
    pub(super) fn compare_pins(&mut self, params: ComparePinsParams) -> Result<Value> {
        let code = "library.compare_pins";
        let given = match (params.document, params.handle.as_deref()) {
            (Some(_), Some(_)) => {
                return Err(refused(code, "give document or handle, not both".into()));
            }
            (Some(document), None) => serde_json::to_value(document)?,
            (None, handle) => Value::Object(self.working_document(handle)?),
        };
        let document: Numbered = serde_json::from_value(given).map_err(|why| {
            refused(
                code,
                format!("the pinout's variants and pin rows do not read: {why}"),
            )
        })?;
        if document.pins.len() > MAX_PINOUT_PINS
            || document.variants.len() > MAX_PINOUT_VARIANTS
            || document
                .pins
                .iter()
                .any(|p| p.number.values().any(|n| n.len() > MAX_ROW_NUMBERS))
        {
            return Err(refused(
                code,
                format!(
                    "a pinout lists at most {MAX_PINOUT_PINS} pins and {MAX_PINOUT_VARIANTS} \
                     variants, each row at most {MAX_ROW_NUMBERS} numbers a variant"
                ),
            ));
        }
        let names: Vec<&str> = document.variants.iter().map(|v| v.name.as_str()).collect();
        let variant = match (params.variant.as_deref(), names.as_slice()) {
            (Some(asked), _) if names.contains(&asked) => asked.to_owned(),
            (Some(asked), _) => {
                return Err(refused(
                    code,
                    format!(
                        "the pinout has no variant {asked}; it has: {}",
                        names.join(", ")
                    ),
                ));
            }
            (None, [only]) => (*only).to_owned(),
            (None, []) => return Err(refused(code, "the pinout names no variant yet".into())),
            (None, _) => {
                return Err(refused(
                    code,
                    format!("give variant, one of: {}", names.join(", ")),
                ));
            }
        };
        let package = match params.package {
            PackageTarget::Draft(id) => match self.engine.drafts().get(id).map(|d| &d.definition) {
                Some(Definition::Package(p)) => p.clone(),
                Some(_) => {
                    return Err(refused(code, format!("draft {} is not a package", id.0)));
                }
                None => return Err(refused(code, format!("no draft {}", id.0))),
            },
            PackageTarget::Revision(r) => self
                .engine
                .project()
                .library
                .package(r)
                .map(|p| p.definition.clone())
                .ok_or_else(|| {
                    refused(
                        code,
                        "no such package revision in this project's library".into(),
                    )
                })?,
        };
        let rows = document
            .pins
            .iter()
            .map(|p| (p.row.as_str(), p.number.get(&variant), p.name.as_str()));
        Ok(serde_json::to_value(numbers::compare_named(
            &variant, rows, &package,
        ))?)
    }

    /// `library.compare_lands`.
    pub(super) fn compare_lands(&mut self, params: CompareLandsParams) -> Result<Value> {
        let footprint = match params.footprint {
            FootprintTarget::Draft(id) => match self.engine.drafts().get(id).map(|d| &d.definition)
            {
                Some(Definition::Footprint(f)) => f.clone(),
                Some(_) => {
                    return Err(refused(
                        "library.compare_lands",
                        format!("draft {} is not a footprint", id.0),
                    ));
                }
                None => {
                    return Err(refused(
                        "library.compare_lands",
                        format!("no draft {}", id.0),
                    ));
                }
            },
            FootprintTarget::Revision(r) => self
                .engine
                .project()
                .library
                .footprint(r)
                .map(|p| p.definition.clone())
                .ok_or_else(|| {
                    refused(
                        "library.compare_lands",
                        "no such footprint revision in this project's library".into(),
                    )
                })?,
        };
        Ok(serde_json::to_value(lands::compare(
            &footprint,
            &params.stated,
        )?)?)
    }

    /// `library.value_on_page`.
    pub(super) fn value_on_page(&mut self, params: ValueOnPageParams) -> Result<Value> {
        let Some(value) = params.value.number() else {
            return Err(refused(
                "library.value_on_page",
                "give the value as a number, or as its digits in text".into(),
            ));
        };
        if params
            .unit
            .as_ref()
            .is_some_and(|u| u.is_empty() || u.len() > MAX_NAME)
        {
            return Err(refused(
                "library.value_on_page",
                format!("give the unit as text of at most {MAX_NAME} bytes"),
            ));
        }
        let (document, pages) = self.document_pages(params.document.as_deref())?;
        let Some((_, text)) = pages.iter().find(|(n, _)| *n == params.page) else {
            return Err(refused(
                "library.value_on_page",
                format!("{document} has no page {}", params.page),
            ));
        };
        let unit = params.unit.as_deref();
        let on_page = |text: &str| unit.is_some_and(|u| unit_printed(text, u));
        let declares = |text: &str| unit.is_some_and(|u| page_declares_unit(text, u));
        let hits = printed(text, value, unit);
        let unit_on_page = on_page(text);
        let found = holds(&hits, unit, unit_on_page, declares(text));
        let page_chars = text.chars().filter(|c| !c.is_whitespace()).count();
        let no_linear_dims = page_chars >= SPARSE_CHARS
            && unit.is_some_and(|u| !page_has_linear_dimensions(text, u));
        let page_text = match page_chars {
            0 => PageText::None,
            n if n < SPARSE_CHARS => PageText::Sparse,
            _ if no_linear_dims => PageText::Sparse,
            _ => PageText::Text,
        };
        let page = params.page;
        let words = match (found, page_text) {
            (true, _) => format!("page {page} prints it"),
            (false, PageText::None) => format!("page {page} has no text to check against"),
            (false, PageText::Sparse) if no_linear_dims => format!(
                "page {page} has text without a searchable dimension table, so a drawing may \
                 print it as graphics: unverified, not wrong"
            ),
            (false, PageText::Sparse) => format!(
                "page {page} has only {page_chars} characters of text, so a drawing may print \
                 it as graphics: unverified, not wrong"
            ),
            (false, PageText::Text) => format!("page {page} does not print it"),
        };
        let elsewhere = if found {
            Vec::new()
        } else {
            let mut matched: Vec<u32> = Vec::new();
            // Prioritize adjacent spread pages (page + 1, page + 2, page - 1) so
            // multi-hundred-page datasheets never drop a two-page mechanical
            // table spread behind MAX_ELSEWHERE.
            let near = [
                params.page.saturating_add(1),
                params.page.saturating_add(2),
                params.page.saturating_sub(1),
            ];
            for &candidate in &near {
                if candidate > 0
                    && candidate != params.page
                    && !matched.contains(&candidate)
                    && let Some((_, t)) = pages.iter().find(|(n, _)| *n == candidate)
                    && holds(&printed(t, value, unit), unit, on_page(t), declares(t))
                {
                    matched.push(candidate);
                }
            }
            for (n, t) in &pages {
                if matched.len() >= MAX_ELSEWHERE {
                    break;
                }
                if *n != params.page
                    && !matched.contains(n)
                    && holds(&printed(t, value, unit), unit, on_page(t), declares(t))
                {
                    matched.push(*n);
                }
            }
            matched.sort_unstable();
            matched
        };
        Ok(serde_json::to_value(ValueOnPageReply {
            document,
            page: params.page,
            found,
            matches: hits
                .into_iter()
                .map(|h| PageMatch {
                    words: h.words,
                    printed: h.printed,
                    kind: h.kind,
                    with_unit: h.with_unit,
                })
                .collect(),
            unit_on_page,
            page_text,
            page_chars,
            words,
            elsewhere,
        })?)
    }
}

#[cfg(test)]
#[path = "verify_tests.rs"]
mod tests;

#[cfg(test)]
mod unit_tests {
    use super::*;

    fn found_on_text(text: &str, value: f64, unit: Option<&str>) -> bool {
        let hits = printed(text, value, unit);
        let unit_on_page = unit.is_some_and(|u| unit_printed(text, u));
        let declares_unit = unit.is_some_and(|u| page_declares_unit(text, u));
        holds(&hits, unit, unit_on_page, declares_unit)
    }

    #[test]
    fn angle_ranges_and_incompatible_units_are_rejected_for_mm() {
        let page = "PACKAGE OUTLINE (mm)\nLEAD ANGLE 0 -8° AND 0 -12°\nBODY ANGLE 0 - 8°\nASYMMETRIC 0 -8\nTEMP -40 - 85°C\nTOL 0 - 10%";
        for bogus_mm in [1.05, 2.105, 3.115, 4.0, 7.5] {
            assert!(
                !found_on_text(page, bogus_mm, Some("mm")),
                "angle/non-mm token falsely matched {bogus_mm} mm"
            );
        }
        // Genuine mm ranges on the same page still work.
        let with_real_range = format!("{page}\nL 0.45 - 0.75");
        assert!(found_on_text(&with_real_range, 0.60, Some("mm")));
        // Incompatible electrical / imperial units are rejected for mm.
        assert!(!found_on_text(
            "ALL DIMENSIONS IN mm\nVIN 2.5 - 5.5 V",
            3.3,
            Some("mm")
        ));
        assert!(!found_on_text(
            "ALL DIMENSIONS IN mm\nPITCH 25 - 50 mil",
            30.0,
            Some("mm")
        ));
        assert!(!found_on_text(
            "ALL DIMENSIONS IN mm\nCAP 1 - 10 µF",
            4.7,
            Some("mm")
        ));
        assert!(!found_on_text(
            "ALL DIMENSIONS IN mm\nANGLE 0 - 8 deg",
            3.0,
            Some("mm")
        ));
    }

    #[test]
    fn reference_bracketed_dimensions_pass_with_mm_on_page_and_fail_otherwise() {
        let drawing_millimeters =
            "NOTES: ALL DIMENSIONS IN MILLIMETERS\n14X (0.65)\n(5.8)\n(2.46)\n[3.55]";
        let drawing_mm = "NOTES: DIMENSIONS IN mm\n14X (0.65)\n(5.8)\n(2.46)\n[3.55]";
        for drawing in [drawing_millimeters, drawing_mm] {
            for val in [0.65, 5.8, 2.46, 3.55] {
                assert!(
                    found_on_text(drawing, val, Some("mm")),
                    "expected reference dimension {val} to pass on:\n{drawing}"
                );
            }
        }

        // Without any mm declaration on the page, standalone reference brackets fail.
        let no_unit_page = "14X (0.65)\n(5.8)\n(2.46)\n[3.55]";
        for val in [0.65, 5.8, 2.46, 3.55] {
            assert!(
                !found_on_text(no_unit_page, val, Some("mm")),
                "reference dimension {val} must fail without mm on page"
            );
        }

        // Direct unit after closing bracket sets with_unit = true even without mm elsewhere.
        let direct_unit = printed("(5.8) mm", 5.8, Some("mm"));
        assert_eq!(direct_unit.len(), 1);
        assert!(direct_unit[0].with_unit);
        assert!(found_on_text("(5.8) mm", 5.8, Some("mm")));

        // Conflicting unit attached to reference brackets must fail even when mm is on the page.
        assert!(!found_on_text(
            "ALL DIMENSIONS IN MILLIMETERS\n(5.8) mil",
            5.8,
            Some("mm")
        ));
        assert!(!found_on_text(
            "ALL DIMENSIONS IN MILLIMETERS\n(5.8)°",
            5.8,
            Some("mm")
        ));
        assert!(!found_on_text(
            "ALL DIMENSIONS IN MILLIMETERS\n(5.8°)",
            5.8,
            Some("mm")
        ));
        assert!(!found_on_text(
            "ALL DIMENSIONS IN mm\n[5.8] in",
            5.8,
            Some("mm")
        ));
    }

    #[test]
    fn ti_drawing_unit_declaration_accepts_bare_linear_dimensions_and_rejects_angles_and_prose() {
        let ti_page =
            "1. All linear dimensions are in millimeters.\n1.3\nB\n1.1\n0.6 MAX\n2X 0 -10°";
        assert!(page_declares_unit(ti_page, "mm"));
        for valid_mm in [1.3, 1.1, 0.6] {
            assert!(
                found_on_text(ti_page, valid_mm, Some("mm")),
                "expected {valid_mm} mm to pass on TI drawing"
            );
        }
        // Asymmetric angle callout `0 -10°` must stay strictly rejected as mm.
        for angle_val in [0.0, 8.0, 10.0, -10.0] {
            assert!(
                !found_on_text(ti_page, angle_val, Some("mm")),
                "angle value {angle_val} must not match as mm on TI drawing"
            );
        }
        assert!(!found_on_text(
            "PACKAGE OUTLINE (mm)\nLEAD ANGLE 0 -8° AND 0 -8 deg",
            0.0,
            Some("mm")
        ));
        assert!(!found_on_text(
            "PACKAGE OUTLINE (mm)\nLEAD ANGLE 0 -8° AND 0 -8 deg",
            8.0,
            Some("mm")
        ));

        // TI inline datum callout `B 1.3 1.1 A 2.2 2.0`: space-separated `A` is GD&T Datum A,
        // not Amperes, while attached `1.1A` and electrical-spec `2 A` remain rejected.
        let ti_datum = "1. All linear dimensions are in millimeters.\nB 1.3 1.1 A 2.2 2.0";
        assert!(found_on_text(ti_datum, 1.3, Some("mm")));
        assert!(found_on_text(ti_datum, 1.1, Some("mm")));
        assert!(found_on_text(ti_datum, 2.2, Some("mm")));
        assert!(found_on_text(ti_datum, 2.0, Some("mm")));
        assert!(!found_on_text(
            "1. All linear dimensions are in millimeters.\n1.1A MAX",
            1.1,
            Some("mm")
        ));
        assert!(!found_on_text(
            "Output current 2 A typical",
            2.0,
            Some("mm")
        ));

        // Bare numbers on prose pages without an explicit drawing-wide unit declaration stay refused.
        let prose_with_mm = "The device comes in a compact 3 mm x 3 mm package.\nPin 1 is VIN and section 1.3 describes startup.\n1.1";
        assert!(!page_declares_unit(prose_with_mm, "mm"));
        assert!(!found_on_text(prose_with_mm, 1.3, Some("mm")));
        assert!(!found_on_text(prose_with_mm, 1.1, Some("mm")));
        // Even if the word "drawing" and "mm" both appear in prose without a declaration phrase.
        let prose_drawing = "See the package drawing for the 5 mm standoff height.\n1.3";
        assert!(!page_declares_unit(prose_drawing, "mm"));
        assert!(!found_on_text(prose_drawing, 1.3, Some("mm")));
    }

    #[test]
    fn ti_0065_bare_zero_to_eight_angle_range_is_not_a_linear_mm_range() {
        // Exact hayro 0.10.0 extracted text of 0065@orig p. 19 (TI SOIC-14 D0014A):
        let p19 = "www.ti.com\n\nPACKAGE OUTLINE\n\nC\n\n TYP\n6.2\n5.8\n\n1.75 MAX\n\n12X 1.27\n\n14X 0.51\n0.31\n\n2X\n7.62\n\n TYP\n0.25\n0.13\n\n0 - 8\n0.25\n0.10\n\n0.25\nGAGE PLANE\n\n1.27\n0.40\n\nA\n\nNOTE 3\n8.75\n8.55\n\nB\nNOTE 4\n4.0\n3.8\n\n4220718/A  09/2016\n\nD0014A SOIC - 1.75 mm max height\nSMALL OUTLINE INTEGRATED CIRCUIT\n\nNOTES:\n\n1. All linear dimensions are in millimeters. Dimensions in parenthesis are for reference only. Dimensioning and tolerancing\n  per ASME Y14.5M.\n2. This drawing is subject to change without notice.\n3. This dimension does not include mold flash, protrusions, or gate burrs. Mold flash, protrusions, or gate burrs shall not\n  exceed 0.15 mm, per side.\n4. This dimension does not include interlead flash. Interlead flash shall not exceed 0.43 mm, per side.\n5. Reference JEDEC registration MS-012, variation AB.\n\n1 14\n\n0.25 C A B\n\n8\n7\n\nPIN 1 ID\nAREA\n\nSEATING PLANE\n\n0.1 C\n\n SEE DETAIL A\n\nDETAIL A\nTYPICAL\n\nSCALE  1.800\n";
        assert!(page_has_linear_dimensions(p19, "mm"));
        // Real printed body_width endpoints PASS.
        assert!(found_on_text(p19, 3.8, Some("mm")));
        assert!(found_on_text(p19, 4.0, Some("mm")));
        // Fake values inside [0, 8] MUST ALL BE REFUSED!
        for fake in [4.07, 3.73, 4.25, 0.33, 1.11, 7.99] {
            assert!(
                !found_on_text(p19, fake, Some("mm")),
                "0065 p.19 bare `0 - 8` angle range falsely matched {fake} mm"
            );
        }
        // Other bare unitless integer angle ranges (0 ~ 10, 0 to 12, 0 — 8, 0 - 15) are also rejected.
        let angle_variants =
            "All linear dimensions are in millimeters.\n0 ~ 10\n0 to 12\nq 0 — 8\n0 - 15";
        for fake in [1.5, 4.07, 7.99, 11.2, 14.5] {
            assert!(
                !found_on_text(angle_variants, fake, Some("mm")),
                "bare angle range falsely matched {fake} mm"
            );
        }
        // Real decimal linear standoff ranges STILL PASS.
        assert!(found_on_text(
            "All linear dimensions are in millimeters.\nA1 0.0 - 0.15",
            0.05,
            Some("mm")
        ));
        assert!(found_on_text(
            "All linear dimensions are in millimeters.\nA1 0 - 0.10",
            0.05,
            Some("mm")
        ));
        // Explicit linear unit on an integer range STILL PASSES.
        assert!(found_on_text("Travel 0 - 8 mm", 4.5, Some("mm")));
    }

    #[test]
    fn vector_artwork_pages_and_dual_unit_tolerance_multiplier_tables() {
        // Vector-artwork pages with prose/headers only (0055 CASE 318H, 0114 rev history, 0316 Sheet 1 of 2):
        let onsemi_artwork = "SOT-223 CASE 318H ISSUE B DATE 13 MAY 2020 SCALE 2:1\nGENERIC MARKING DIAGRAM*\nMECHANICAL CASE OUTLINE PACKAGE DIMENSIONS\nDOCUMENT NUMBER: 98ASH70634A\nElectronic versions are uncontrolled except when accessed directly from the Document Repository.";
        assert!(!page_has_linear_dimensions(onsemi_artwork, "mm"));

        let rev_history_artwork = "FS8205A Rev. 1.8 6/6\n10. Package Information\n11. Revision History\n1.0 2009/02/10 Version 1.0\n1.5 2011/04/27 VGS(th) MIN: 0.45V MAX: 1.2V IGSS MAX: ±0.1uA\n1.8 2025/05/09 Modified Quantity/Reel from 3000 to 4000";
        assert!(!page_has_linear_dimensions(rev_history_artwork, "mm"));

        let microchip_sheet1 = "Microchip Technology Drawing C04-126-ML Rev D Sheet 1 of 2\n0.15 C\n0.15 C\n0.10 C A B\n0.05 C\n0.10 C A B\n0.08 C\n20-Lead Plastic Quad Flat, No Lead Package (ML) - 4x4 mm Body [QFN]";
        assert!(!page_has_linear_dimensions(microchip_sheet1, "mm"));

        // ST 6-column dual-unit mechanical table (0068 p. 99):
        let st_table = "Table 62. LQFP48 – Mechanical data\nSymbol\nmillimeters inches(14)\nMin Typ Max Min Typ Max\nA - - 1.60 - - 0.0630\nA1(12) 0.05 - 0.15 0.0020 - 0.0059\nA2 1.35 1.40 1.45 0.0531 0.0551 0.0571\nL 0.45 0.60 0.75 0.0177 0.0236 0.0295\nD1 7.00 BSC 0.2756 BSC";
        assert!(page_declares_unit(st_table, "mm"));
        assert!(page_has_linear_dimensions(st_table, "mm"));
        for ok_val in [
            1.60, 0.05, 0.10, 0.15, 1.35, 1.40, 1.45, 0.45, 0.60, 0.75, 7.00,
        ] {
            assert!(
                found_on_text(st_table, ok_val, Some("mm")),
                "ST dual-unit table should match {ok_val} mm"
            );
        }
        assert!(!found_on_text(st_table, 4.99, Some("mm")));

        // Tolerance notation `0.75±0.05` / `4.00±0.05` and glued CAD multiplier `24X0.60` (2883 p. 24/25):
        let awinic_p24 =
            "All Dimensions are in Millimeters\n0.75±0.05\n4.00±0.05\n2.70±0.05\n0.40±0.05";
        assert!(page_has_linear_dimensions(awinic_p24, "mm"));
        for ok_val in [0.70, 0.75, 0.80, 3.95, 4.00, 4.05] {
            assert!(
                found_on_text(awinic_p24, ok_val, Some("mm")),
                "± tolerance drawing should match {ok_val} mm"
            );
        }
        assert!(!found_on_text(awinic_p24, 0.85, Some("mm")));
        assert!(!found_on_text(awinic_p24, 4.15, Some("mm")));

        let awinic_p25 = "All Dimensions are in Millimeter\n24X0.60\n24X0.25\n4.40\n2.70\n0.50";
        assert!(page_has_linear_dimensions(awinic_p25, "mm"));
        assert!(found_on_text(awinic_p25, 0.60, Some("mm")));
        assert!(found_on_text(awinic_p25, 0.25, Some("mm")));
        // Hex literals like `0x10` or part codes like `RGT0016C` must not match.
        assert!(!found_on_text(
            "All Dimensions are in Millimeters\n0x10 0x1.5 RGT0016C",
            1.5,
            Some("mm")
        ));
    }
}
