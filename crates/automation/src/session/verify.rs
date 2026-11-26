//! Verifiers of a part's values against its datasheet, with no model
//! (decision engine §3.3): `library.compare_lands` holds a footprint's lands
//! to the numbers its land pattern states, and `library.value_on_page` finds
//! a value's text on the page it is cited to.
use super::{Error, Result, Session};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sparksmith_core::library::{Definition, FootprintDefinition, Pad};
use sparksmith_core::{DefinitionId, FootprintRef};
use std::collections::BTreeMap;

/// A stated value equals a built one within this when no tolerance is
/// given, mm: stored lengths are whole nanometres, so the two differ by
/// rounding alone.
const EXACT_MM: f64 = 0.001;
/// An exposed pad is the largest pad, at least this many times the area of
/// the next largest.
const EXPOSED_AREA: f64 = 4.0;
/// Positions within this are one row or column, mm.
const SAME_LINE_MM: f64 = 0.001;
/// The longest document title or value text, bytes.
const MAX_NAME: usize = 256;
/// The matches a page answers at most.
const MAX_MATCHES: usize = 32;
/// The other pages named at most.
const MAX_ELSEWHERE: usize = 64;
/// The words kept on each side of a match, characters.
const CONTEXT_CHARS: usize = 40;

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

/// One stated length, mm, with how far a built one may be from it.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Stated {
    pub value: f64,
    /// Either way; exact (to rounding) when left out.
    #[serde(default)]
    pub tolerance: Option<f64>,
}

/// A stated land size, mm: its two sides in either order.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatedSize {
    pub width: f64,
    pub length: f64,
    #[serde(default)]
    pub tolerance: Option<f64>,
}

/// What a land pattern states; any may be left out.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatedLands {
    /// Each terminal land's size.
    #[serde(default)]
    pub pad: Option<StatedSize>,
    /// The least centre distance of two neighbouring lands in a row.
    #[serde(default)]
    pub pitch: Option<Stated>,
    /// The centre distance of two opposite rows.
    #[serde(default)]
    pub row_span: Option<Stated>,
    /// The exposed (thermal) pad's size.
    #[serde(default)]
    pub exposed_pad: Option<StatedSize>,
    /// The terminal lands, the exposed pad not counted.
    #[serde(default)]
    pub count: Option<usize>,
}

/// `library.compare_lands`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompareLandsParams {
    pub footprint: FootprintTarget,
    pub stated: StatedLands,
}

/// One stated value against what was built.
#[derive(Serialize, JsonSchema)]
pub(super) struct LandRow {
    /// `pad`, `pitch`, `row_span`, `exposed_pad` or `count`.
    what: String,
    /// What the footprint has, in words (`1.70 × 1.70 mm`).
    built: String,
    stated: String,
    tolerance: f64,
    ok: bool,
    /// The row for a person: "Exposed pad 1.70 mm built, 1.68 mm stated".
    words: String,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct CompareLandsReply {
    /// Every stated value matches.
    ok: bool,
    rows: Vec<LandRow>,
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
    /// The value, as a number.
    pub value: f64,
    /// Its unit as printed (`mm`, `V`), when the match should name it.
    #[serde(default)]
    pub unit: Option<String>,
}

/// One place a value is printed.
#[derive(Serialize, JsonSchema)]
pub(super) struct PageMatch {
    /// The words around it.
    words: String,
    /// The unit follows it.
    with_unit: bool,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct ValueOnPageReply {
    document: String,
    page: u32,
    /// The value is printed on the page (with its unit, when one is given).
    found: bool,
    matches: Vec<PageMatch>,
    /// Other pages that print it, when the cited one does not.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    elsewhere: Vec<u32>,
}

/// A length for a row: at most three decimals.
fn mm(v: f64) -> String {
    sparksmith_core::layout::limits::mm(v)
}

fn sorted(a: f64, b: f64) -> [f64; 2] {
    if a <= b { [a, b] } else { [b, a] }
}

/// A pad's two sides in its own frame, shorter first, mm.
fn size(pad: &Pad) -> [f64; 2] {
    let [w, l] = pad.shape.extent();
    sorted(w, l)
}

fn area(pad: &Pad) -> f64 {
    let [w, l] = pad.shape.extent();
    w * l
}

/// The terminal lands (numbered surface or plated pads) and the exposed pad.
fn lands(footprint: &FootprintDefinition) -> (Vec<&Pad>, Option<&Pad>) {
    let mut pads: Vec<&Pad> = footprint
        .pads
        .iter()
        .filter(|p| !p.number.trim().is_empty())
        .filter(|p| !matches!(p.kind, sparksmith_core::library::PadKind::NonPlatedHole))
        .collect();
    pads.sort_by(|a, b| area(b).total_cmp(&area(a)));
    let exposed = match pads.as_slice() {
        [first, second, ..] if area(first) >= EXPOSED_AREA * area(second) => Some(*first),
        _ => None,
    };
    if exposed.is_some() {
        pads.remove(0);
    }
    (pads, exposed)
}

/// The centre distances of opposite rows: per axis, between the outermost
/// lines of two or more lands across it.
fn spans(pads: &[&Pad]) -> Vec<f64> {
    let mut out = Vec::new();
    for axis in 0..2 {
        let mut lines: BTreeMap<i64, usize> = BTreeMap::new();
        for pad in pads {
            let at = pad.position.to_mm_f64()[axis];
            *lines.entry((at / SAME_LINE_MM).round() as i64).or_default() += 1;
        }
        let rows: Vec<i64> = lines
            .into_iter()
            .filter(|(_, n)| *n >= 2)
            .map(|(k, _)| k)
            .collect();
        if let (Some(first), Some(last)) = (rows.first(), rows.last())
            && first != last
        {
            out.push((last - first) as f64 * SAME_LINE_MM);
        }
    }
    out
}

/// The least centre distance of two lands on one line, mm.
fn pitch(pads: &[&Pad]) -> Option<f64> {
    let mut least: Option<f64> = None;
    for (k, a) in pads.iter().enumerate() {
        let [ax, ay] = a.position.to_mm_f64();
        for b in &pads[k + 1..] {
            let [bx, by] = b.position.to_mm_f64();
            let on_line = (ax - bx).abs() <= SAME_LINE_MM || (ay - by).abs() <= SAME_LINE_MM;
            if on_line {
                let d = (ax - bx).hypot(ay - by);
                least = Some(least.map_or(d, |l| l.min(d)));
            }
        }
    }
    least
}

fn tolerance(t: Option<f64>) -> Result<f64> {
    match t {
        None => Ok(EXACT_MM),
        Some(t) if t.is_finite() && (0.0..100.0).contains(&t) => Ok(t.max(EXACT_MM)),
        Some(_) => Err(refused(
            "library.compare_lands",
            "give a tolerance as a length of 0 to 100 mm".into(),
        )),
    }
}

fn length(what: &str, v: f64) -> Result<()> {
    if v.is_finite() && v > 0.0 && v < 1e3 {
        Ok(())
    } else {
        Err(refused(
            "library.compare_lands",
            format!("give the {what} as a positive length below 1000 mm"),
        ))
    }
}

/// `stated` against what `footprint` has.
pub(super) fn compare_lands(
    footprint: &FootprintDefinition,
    stated: &StatedLands,
) -> Result<Vec<LandRow>> {
    let (pads, exposed) = lands(footprint);
    let mut rows = Vec::new();
    let mut row =
        |what: &str, label: &str, built: String, stated: String, tolerance: f64, ok: bool| {
            rows.push(LandRow {
                what: what.to_owned(),
                words: format!("{label} {built} built, {stated} stated"),
                built,
                stated,
                tolerance,
                ok,
            });
        };
    let size_words = |s: [f64; 2]| format!("{} × {} mm", mm(s[0]), mm(s[1]));
    let same =
        |a: [f64; 2], b: [f64; 2], t: f64| (a[0] - b[0]).abs() <= t && (a[1] - b[1]).abs() <= t;
    if let Some(s) = stated.pad {
        length("pad width", s.width)?;
        length("pad length", s.length)?;
        let t = tolerance(s.tolerance)?;
        let want = sorted(s.width, s.length);
        let mut built: Vec<[f64; 2]> = Vec::new();
        for pad in &pads {
            let got = size(pad);
            if !built.iter().any(|b| same(*b, got, 1e-9)) {
                built.push(got);
            }
        }
        let ok = !built.is_empty() && built.iter().all(|b| same(*b, want, t));
        let words = if built.is_empty() {
            "no terminal lands".to_owned()
        } else {
            built
                .iter()
                .map(|b| size_words(*b))
                .collect::<Vec<_>>()
                .join(", ")
        };
        row("pad", "Pad size", words, size_words(want), t, ok);
    }
    if let Some(s) = stated.exposed_pad {
        length("exposed pad width", s.width)?;
        length("exposed pad length", s.length)?;
        let t = tolerance(s.tolerance)?;
        let want = sorted(s.width, s.length);
        let (words, ok) = match exposed {
            Some(pad) => (size_words(size(pad)), same(size(pad), want, t)),
            None => ("no exposed pad".to_owned(), false),
        };
        row("exposed_pad", "Exposed pad", words, size_words(want), t, ok);
    }
    if let Some(s) = stated.pitch {
        length("pitch", s.value)?;
        let t = tolerance(s.tolerance)?;
        let (words, ok) = match pitch(&pads) {
            Some(p) => (format!("{} mm", mm(p)), (p - s.value).abs() <= t),
            None => ("no two lands in a row".to_owned(), false),
        };
        row(
            "pitch",
            "Pitch",
            words,
            format!("{} mm", mm(s.value)),
            t,
            ok,
        );
    }
    if let Some(s) = stated.row_span {
        length("row span", s.value)?;
        let t = tolerance(s.tolerance)?;
        let built = spans(&pads);
        let ok = built.iter().any(|b| (b - s.value).abs() <= t);
        let words = if built.is_empty() {
            "no opposite rows".to_owned()
        } else {
            built
                .iter()
                .map(|b| format!("{} mm", mm(*b)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        row(
            "row_span",
            "Row span",
            words,
            format!("{} mm", mm(s.value)),
            t,
            ok,
        );
    }
    if let Some(count) = stated.count {
        let n = pads.len();
        row(
            "count",
            "Lands",
            n.to_string(),
            count.to_string(),
            0.0,
            n == count,
        );
    }
    Ok(rows)
}

/// Each number printed in `text` equal to `value`, with the words around it
/// and whether `unit` follows it. A decimal comma reads as a point.
pub(super) fn printed(text: &str, value: f64, unit: Option<&str>) -> Vec<(String, bool)> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut k = 0;
    while k < chars.len() && out.len() < MAX_MATCHES {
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
        let Ok(number) = digits.parse::<f64>() else {
            continue;
        };
        let negative = begin > 0 && matches!(chars[begin - 1], '-' | '−');
        let number = if negative { -number } else { number };
        if (number - value).abs() <= value.abs().max(1.0) * 1e-9 {
            let rest: String = chars[k..]
                .iter()
                .skip_while(|c| **c == ' ')
                .take(16)
                .collect();
            let with_unit =
                unit.is_some_and(|u| rest.to_lowercase().starts_with(&u.to_lowercase()));
            let from = begin.saturating_sub(CONTEXT_CHARS);
            let to = (k + CONTEXT_CHARS).min(chars.len());
            let words: String = chars[from..to].iter().collect();
            out.push((
                words.split_whitespace().collect::<Vec<_>>().join(" "),
                with_unit,
            ));
        }
    }
    out
}

impl Session {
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
        let rows = compare_lands(&footprint, &params.stated)?;
        Ok(serde_json::to_value(CompareLandsReply {
            ok: rows.iter().all(|r| r.ok),
            rows,
        })?)
    }

    /// `library.value_on_page`.
    pub(super) fn value_on_page(&mut self, params: ValueOnPageParams) -> Result<Value> {
        if !params.value.is_finite() {
            return Err(refused(
                "library.value_on_page",
                "give the value as a number".into(),
            ));
        }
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
        let hits = printed(text, params.value, unit);
        let counts = |hits: &[(String, bool)]| {
            if unit.is_some() {
                hits.iter().any(|(_, u)| *u)
            } else {
                !hits.is_empty()
            }
        };
        let found = counts(&hits);
        let elsewhere = if found {
            Vec::new()
        } else {
            pages
                .iter()
                .filter(|(n, _)| *n != params.page)
                .filter(|(_, t)| counts(&printed(t, params.value, unit)))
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
                .map(|(words, with_unit)| PageMatch { words, with_unit })
                .collect(),
            elsewhere,
        })?)
    }
}

#[cfg(test)]
#[path = "verify_tests.rs"]
mod tests;
