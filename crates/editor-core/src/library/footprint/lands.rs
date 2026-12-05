//! A footprint's lands against the numbers a land pattern states (pad size,
//! pitch, row span, exposed pad, count): the core of
//! `library.compare_lands`, for any part's footprint. Sizes are each pad's
//! [`PadShape::extent`](super::PadShape::extent), positions its stored
//! centre; nothing here is read from a pad's number or name.
use super::{FootprintDefinition, Pad, PadKind};
use crate::diagnostics::{Error, Result};
use crate::rules::requirement::number;
use crate::units::{Length, Nm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A stated value equals a built one within this when no tolerance is
/// given, mm: stored lengths are whole nanometres, so the two differ by
/// rounding alone.
pub const EXACT_MM: f64 = 0.001;
/// With no stated exposed pad, the largest land is taken as one when it has
/// at least this many times the area of the next largest.
pub const EXPOSED_AREA: f64 = 4.0;
/// Positions within this are one row or column, mm.
const SAME_LINE_MM: f64 = 0.001;

/// One stated length, with how far a built one may be from it. Lengths
/// are [`Length`]s, as the surface's other length parameters: a number of
/// millimetres or text with a unit (`"0.5mm"`, `"500um"`).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Stated {
    pub value: Length,
    /// Either way; exact (to rounding) when left out.
    #[serde(default)]
    pub tolerance: Option<Length>,
}

/// A stated land size: its two sides in either order.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatedSize {
    pub width: Length,
    pub length: Length,
    #[serde(default)]
    pub tolerance: Option<Length>,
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

/// One stated value against what was built.
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct LandRow {
    /// `pad`, `pitch`, `row_span`, `exposed_pad` or `count`.
    pub what: String,
    /// What the footprint has, in words (`1.7 × 1.7 mm`).
    pub built: String,
    pub stated: String,
    pub tolerance: Length,
    pub ok: bool,
    /// The row for a person: "Exposed pad 1.7 × 1.7 mm built, 1.68 × 1.68
    /// mm stated".
    pub words: String,
}

/// How the exposed pad was told from the terminal lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExposedBy {
    /// The largest land, at least [`EXPOSED_AREA`] times the next. The
    /// footprint model has no exposed or thermal pad kind or role
    /// ([`PadKind`] is surface, plated, unplated hole, fiducial or
    /// mechanical; a pad's number is a label, never identity), so nothing
    /// the footprint states can name it.
    LargestArea,
    /// No land is that much larger than the rest: no exposed pad.
    NoneFound,
}

/// The terminal lands and the exposed pad of a footprint.
#[derive(Clone, Debug)]
pub struct Lands<'a> {
    /// Numbered pads (not unplated holes or fiducials), the exposed pad not
    /// among them, largest first.
    pub terminals: Vec<&'a Pad>,
    pub exposed: Option<&'a Pad>,
    pub exposed_by: ExposedBy,
}

/// The answer of [`compare`].
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct LandsCompared {
    /// Some value is stated, and every stated value matches: with none
    /// stated nothing is held, and `ok` is false with no rows.
    pub ok: bool,
    pub rows: Vec<LandRow>,
    /// How the exposed pad was found.
    pub exposed_by: ExposedBy,
    /// The same for a person: which pad, and why it was taken.
    pub exposed_words: String,
}

fn sorted(a: f64, b: f64) -> [f64; 2] {
    if a <= b { [a, b] } else { [b, a] }
}

/// A pad's two sides in its own frame, shorter first, mm.
pub fn land_size(pad: &Pad) -> [f64; 2] {
    let [w, l] = pad.shape.extent();
    sorted(w, l)
}

fn area(pad: &Pad) -> f64 {
    let [w, l] = pad.shape.extent();
    w * l
}

/// The terminal lands and the exposed pad of `footprint`.
pub fn lands(footprint: &FootprintDefinition) -> Lands<'_> {
    let mut terminals: Vec<&Pad> = footprint
        .pads
        .iter()
        .filter(|p| !p.number.trim().is_empty())
        .filter(|p| !matches!(p.kind, PadKind::NonPlatedHole | PadKind::Fiducial))
        .collect();
    terminals.sort_by(|a, b| area(b).total_cmp(&area(a)));
    let exposed = match terminals.as_slice() {
        [first, second, ..] if area(first) >= EXPOSED_AREA * area(second) => Some(*first),
        _ => None,
    };
    if exposed.is_some() {
        terminals.remove(0);
    }
    Lands {
        exposed_by: if exposed.is_some() {
            ExposedBy::LargestArea
        } else {
            ExposedBy::NoneFound
        },
        terminals,
        exposed,
    }
}

impl Lands<'_> {
    /// Which pad is the exposed one and how it was found, in words.
    pub fn exposed_words(&self) -> String {
        const NO_KIND: &str =
            "the footprint model has no exposed or thermal pad kind, so nothing stated it";
        match (self.exposed, self.terminals.first()) {
            (Some(pad), Some(next)) => format!(
                "Pad {} taken as the exposed pad: the largest land, {}× the next ({NO_KIND})",
                pad.number,
                number(area(pad) / area(next).max(f64::MIN_POSITIVE)),
            ),
            (Some(pad), None) => format!("Pad {} taken as the exposed pad ({NO_KIND})", pad.number),
            (None, _) => format!(
                "No exposed pad: no land has {}× the area of the next ({NO_KIND})",
                number(EXPOSED_AREA)
            ),
        }
    }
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

/// A tolerance in mm, and as a [`Length`] for the row: at least
/// [`EXACT_MM`].
fn tolerance(t: Option<Length>) -> Result<(f64, Length)> {
    let t = t.map_or(EXACT_MM, |t| t.0.to_mm_f64());
    match t {
        t if (0.0..100.0).contains(&t) => {
            let t = t.max(EXACT_MM);
            Ok((t, Length(Nm::from_mm_f64_rounded(t)?)))
        }
        _ => Err(Error::Invalid(
            "library.compare_lands: give a tolerance as a length of 0 to 100 mm".into(),
        )),
    }
}

fn length(what: &str, v: Length) -> Result<f64> {
    let v = v.0.to_mm_f64();
    if v > 0.0 && v < 1e3 {
        Ok(v)
    } else {
        Err(Error::Invalid(format!(
            "library.compare_lands: give the {what} as a positive length below 1000 mm"
        )))
    }
}

fn mm(v: f64) -> String {
    format!("{} mm", number(v))
}

fn size_words(s: [f64; 2]) -> String {
    format!("{} × {} mm", number(s[0]), number(s[1]))
}

fn same(a: [f64; 2], b: [f64; 2], t: f64) -> bool {
    (a[0] - b[0]).abs() <= t && (a[1] - b[1]).abs() <= t
}

/// `stated` against what `footprint` has, one row per stated value.
pub fn compare(footprint: &FootprintDefinition, stated: &StatedLands) -> Result<LandsCompared> {
    let found = lands(footprint);
    let pads = &found.terminals;
    let exposed_words = found.exposed_words();
    let mut rows = Vec::new();
    let mut row =
        |what: &str, label: &str, built: String, stated: String, tolerance: Length, ok: bool| {
            rows.push(LandRow {
                what: what.to_owned(),
                words: format!("{label} {built} built, {stated} stated"),
                built,
                stated,
                tolerance,
                ok,
            });
        };
    if let Some(s) = stated.pad {
        let want = sorted(
            length("pad width", s.width)?,
            length("pad length", s.length)?,
        );
        let (t, tl) = tolerance(s.tolerance)?;
        let mut built: Vec<[f64; 2]> = Vec::new();
        for pad in pads {
            let got = land_size(pad);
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
        row("pad", "Pad size", words, size_words(want), tl, ok);
    }
    if let Some(s) = stated.exposed_pad {
        let want = sorted(
            length("exposed pad width", s.width)?,
            length("exposed pad length", s.length)?,
        );
        let (t, tl) = tolerance(s.tolerance)?;
        let (words, ok) = match found.exposed {
            Some(pad) => (size_words(land_size(pad)), same(land_size(pad), want, t)),
            None => ("no exposed pad".to_owned(), false),
        };
        row(
            "exposed_pad",
            "Exposed pad",
            words,
            size_words(want),
            tl,
            ok,
        );
    }
    if let Some(s) = stated.pitch {
        let value = length("pitch", s.value)?;
        let (t, tl) = tolerance(s.tolerance)?;
        let (words, ok) = match pitch(pads) {
            Some(p) => (mm(p), (p - value).abs() <= t),
            None => ("no two lands in a row".to_owned(), false),
        };
        row("pitch", "Pitch", words, mm(value), tl, ok);
    }
    if let Some(s) = stated.row_span {
        let value = length("row span", s.value)?;
        let (t, tl) = tolerance(s.tolerance)?;
        let built = spans(pads);
        let ok = built.iter().any(|b| (b - value).abs() <= t);
        let words = if built.is_empty() {
            "no opposite rows".to_owned()
        } else {
            built.iter().map(|b| mm(*b)).collect::<Vec<_>>().join(", ")
        };
        row("row_span", "Row span", words, mm(value), tl, ok);
    }
    if let Some(count) = stated.count {
        let n = pads.len();
        row(
            "count",
            "Lands",
            n.to_string(),
            count.to_string(),
            Length::default(),
            n == count,
        );
    }
    Ok(LandsCompared {
        // Nothing stated holds nothing: not a match.
        ok: !rows.is_empty() && rows.iter().all(|r| r.ok),
        rows,
        exposed_by: found.exposed_by,
        exposed_words,
    })
}
