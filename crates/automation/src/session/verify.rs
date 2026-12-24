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
/// point; a digit run joined to a letter or another number is no number.
fn numbers(chars: &[char]) -> Vec<Number> {
    let mut out = Vec::new();
    let mut k = 0;
    while k < chars.len() {
        let starts = chars[k].is_ascii_digit()
            && (k == 0
                || !(chars[k - 1].is_ascii_alphanumeric() || matches!(chars[k - 1], '.' | ',')));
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
    None,
}

fn join(chars: &[char], a: &Number, b: &Number) -> Join {
    let gap: String = chars[a.end..b.begin].iter().collect();
    if !gap.is_empty() && gap.chars().all(|c| c == ' ' || c == '\t') {
        Join::Column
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

/// Each place `value` is printed in `text`: a number equal to it, or a
/// min/nom/max row (three ascending numbers apart by spaces only) or a
/// range (two ascending numbers about a range mark) that holds it, with the
/// words around it and whether `unit` follows. A number alone may carry a
/// minus sign; a row or range is read unsigned.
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
        if row || range {
            let after_bracket = bracket_span(&chars, first.begin, last.end);
            let incompatible = has_incompatible_unit(&chars, first.end, unit, declared_linear)
                || has_incompatible_unit(&chars, last.end, unit, declared_linear)
                || after_bracket.is_some_and(|after| {
                    has_incompatible_unit(&chars, after, unit, declared_linear)
                });
            let nom = row.then_some(v[1]);
            if !incompatible
                && let Some(kind) = within([v[0], v[group.len() - 1]], nom, value)
            {
                out.push(hit(first.begin, last.end, kind));
            }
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
/// millimeters."`, `"PACKAGE OUTLINE (mm)"`, `"UNITS: mm"`, or `"DIMENSIONS [mm]"`.
fn page_declares_unit(text: &str, unit: &str) -> bool {
    const CONTEXT_WORDS: [&str; 8] = [
        "dimension",
        "dimensions",
        "unit",
        "units",
        "scale",
        "outline",
        "layout",
        "drawing",
    ];
    let unit_lower = unit.to_lowercase();
    let Some(aliases) = linear_unit_aliases(&unit_lower) else {
        return false;
    };
    text.lines().any(|line| {
        let collapsed: String = line
            .to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !CONTEXT_WORDS
            .iter()
            .any(|kw| word_printed(&collapsed, kw))
        {
            return false;
        }
        aliases.iter().any(|alias| {
            let in_phrase = format!("in {alias}");
            let colon_spaced = format!(": {alias}");
            let colon_tight = format!(":{alias}");
            let paren = format!("({alias})");
            let bracket = format!("[{alias}]");
            word_printed(&collapsed, &in_phrase)
                || phrase_with_trailing_boundary(&collapsed, &colon_spaced)
                || phrase_with_trailing_boundary(&collapsed, &colon_tight)
                || collapsed.contains(&paren)
                || collapsed.contains(&bracket)
        })
    })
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
                || ((h.kind != MatchKind::Exact
                    || h.reference_bracketed
                    || page_declares_unit)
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
        let page_text = match page_chars {
            0 => PageText::None,
            n if n < SPARSE_CHARS => PageText::Sparse,
            _ => PageText::Text,
        };
        let page = params.page;
        let words = match (found, page_text) {
            (true, _) => format!("page {page} prints it"),
            (false, PageText::None) => format!("page {page} has no text to check against"),
            (false, PageText::Sparse) => format!(
                "page {page} has only {page_chars} characters of text, so a drawing may print \
                 it as graphics: unverified, not wrong"
            ),
            (false, PageText::Text) => format!("page {page} does not print it"),
        };
        let elsewhere = if found {
            Vec::new()
        } else {
            pages
                .iter()
                .filter(|(n, _)| *n != params.page)
                .filter(|(_, t)| holds(&printed(t, value, unit), unit, on_page(t), declares(t)))
                .map(|(n, _)| *n)
                .take(MAX_ELSEWHERE)
                .collect()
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
        assert!(!found_on_text("ALL DIMENSIONS IN mm\nVIN 2.5 - 5.5 V", 3.3, Some("mm")));
        assert!(!found_on_text("ALL DIMENSIONS IN mm\nPITCH 25 - 50 mil", 30.0, Some("mm")));
        assert!(!found_on_text("ALL DIMENSIONS IN mm\nCAP 1 - 10 µF", 4.7, Some("mm")));
        assert!(!found_on_text("ALL DIMENSIONS IN mm\nANGLE 0 - 8 deg", 3.0, Some("mm")));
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
        assert!(!found_on_text("Output current 2 A typical", 2.0, Some("mm")));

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
}
