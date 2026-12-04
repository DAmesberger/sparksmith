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
        Join::Range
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
}

/// Each place `value` is printed in `text`: a number equal to it, or a
/// min/nom/max row (three ascending numbers apart by spaces only) or a
/// range (two ascending numbers about a range mark) that holds it, with the
/// words around it and whether `unit` follows. A number alone may carry a
/// minus sign; a row or range is read unsigned.
pub(super) fn printed(text: &str, value: f64, unit: Option<&str>) -> Vec<Hit> {
    let chars: Vec<char> = text.chars().collect();
    let found = numbers(&chars);
    let mut out = Vec::new();
    let hit = |begin: usize, end: usize, kind: MatchKind| {
        let rest: String = chars[end..]
            .iter()
            .skip_while(|c| **c == ' ')
            .take(16)
            .collect();
        let with_unit = unit.is_some_and(|u| rest.to_lowercase().starts_with(&u.to_lowercase()));
        let from = begin.saturating_sub(CONTEXT_CHARS);
        let to = (end + CONTEXT_CHARS).min(chars.len());
        let words: String = chars[from..to].iter().collect();
        Hit {
            words: words.split_whitespace().collect::<Vec<_>>().join(" "),
            printed: chars[begin..end].iter().collect(),
            kind,
            with_unit,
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
            let nom = row.then_some(v[1]);
            if let Some(kind) = within([v[0], v[group.len() - 1]], nom, value) {
                out.push(hit(first.begin, last.end, kind));
            }
        } else {
            for n in group {
                let negative = n.begin > 0 && matches!(chars[n.begin - 1], '-' | '−');
                let number = if negative { -n.value } else { n.value };
                if equal(number, value) && out.len() < MAX_MATCHES {
                    let begin = if negative { n.begin - 1 } else { n.begin };
                    out.push(hit(begin, n.end, MatchKind::Exact));
                }
            }
        }
        k = run;
    }
    out
}

/// `unit` printed in `text` as a word of its own, any case.
fn unit_printed(text: &str, unit: &str) -> bool {
    let text = text.to_lowercase();
    let unit = unit.to_lowercase();
    text.match_indices(&unit).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + unit.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

/// The page holds the value: see [`ValueOnPageReply::found`].
fn holds(hits: &[Hit], unit: Option<&str>, unit_on_page: bool) -> bool {
    match unit {
        None => !hits.is_empty(),
        Some(_) => hits
            .iter()
            .any(|h| h.with_unit || (h.kind != MatchKind::Exact && unit_on_page)),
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
        let hits = printed(text, value, unit);
        let unit_on_page = on_page(text);
        let found = holds(&hits, unit, unit_on_page);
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
                .filter(|(_, t)| holds(&printed(t, value, unit), unit, on_page(t)))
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
