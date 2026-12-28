//! A footprint's lands against the numbers a land pattern states (pad size,
//! pitch, row span, exposed pad, count): the core of
//! `library.compare_lands`, for any part's footprint. Sizes are each pad's
//! [`PadShape::extent`](super::PadShape::extent), positions its stored
//! centre; a single exposed pad is recognized by area dominance, and a
//! segmented thermal pad array is recognized when multiple SMD pads share
//! one terminal label.
use super::{FootprintDefinition, Pad, PadKind};
use crate::diagnostics::{Error, Result};
use crate::rules::requirement::number;
use crate::units::{Length, Nm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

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
    /// All pads belonging to the exposed/thermal pad (empty when none found,
    /// one pad for a single exposed pad, `>= 2` pads for a segmented array).
    pub exposed_pads: Vec<&'a Pad>,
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

fn is_explicit_exposed_label(label: &str) -> bool {
    matches!(
        label,
        "ep" | "epad" | "exp" | "dap" | "thermal" | "exposed_pad" | "gnd_ep"
    )
}

fn median_area(pads: &[&Pad]) -> Option<f64> {
    if pads.is_empty() {
        return None;
    }
    let mut areas: Vec<f64> = pads.iter().map(|p| area(p)).collect();
    areas.sort_by(f64::total_cmp);
    let mid = areas.len() / 2;
    if areas.len() % 2 == 1 {
        areas.get(mid).copied()
    } else {
        let lo = areas.get(mid.saturating_sub(1)).copied()?;
        let hi = areas.get(mid).copied()?;
        Some(0.5 * (lo + hi))
    }
}

/// Combined outer bounding-box extent of a non-empty pad group in footprint
/// coordinates, shorter side first, mm.
fn group_extent(pads: &[&Pad]) -> Option<[f64; 2]> {
    let mut iter = pads.iter();
    let first = iter.next()?.bounds();
    let (mut min_x, mut min_y) = (first.min[0], first.min[1]);
    let (mut max_x, mut max_y) = (first.max[0], first.max[1]);
    for pad in iter {
        let b = pad.bounds();
        min_x = min_x.min(b.min[0]);
        min_y = min_y.min(b.min[1]);
        max_x = max_x.max(b.max[0]);
        max_y = max_y.max(b.max[1]);
    }
    Some(sorted(max_x - min_x, max_y - min_y))
}

fn all_strictly_inside(group: &[&Pad], others: &[&Pad]) -> bool {
    let mut iter = others.iter();
    let Some(first) = iter.next() else {
        return false;
    };
    let b0 = first.bounds();
    let (mut min_x, mut min_y) = (b0.min[0], b0.min[1]);
    let (mut max_x, mut max_y) = (b0.max[0], b0.max[1]);
    for pad in iter {
        let b = pad.bounds();
        min_x = min_x.min(b.min[0]);
        min_y = min_y.min(b.min[1]);
        max_x = max_x.max(b.max[0]);
        max_y = max_y.max(b.max[1]);
    }
    !group.is_empty()
        && group.iter().all(|pad| {
            let b = pad.bounds();
            b.min[0] > min_x && b.max[0] < max_x && b.min[1] > min_y && b.max[1] < max_y
        })
}

/// Detect a segmented exposed/thermal pad array when no single pad dominates
/// by area: multiple hole-free SMD pads sharing one terminal number, with at
/// least four other distinct pad numbers outside the group, qualifying either
/// by explicit thermal label or by combined copper area (`>= EXPOSED_AREA`
/// times the median other pad area, with `>= 4` pads or strictly inside the
/// perimeter pads' bounding box).
fn segmented_exposed<'a>(terminals: &[&'a Pad]) -> Option<Vec<&'a Pad>> {
    let mut groups: BTreeMap<String, Vec<&'a Pad>> = BTreeMap::new();
    for &pad in terminals {
        if matches!(pad.kind, PadKind::Smd | PadKind::ExposedThermal) && pad.hole.is_none() {
            let key = pad.number.trim().to_ascii_lowercase();
            if !key.is_empty() {
                groups.entry(key).or_default().push(pad);
            }
        }
    }
    let mut candidates: Vec<(Vec<&'a Pad>, f64)> = Vec::new();
    for (key, group) in groups {
        if group.len() < 2 {
            continue;
        }
        let others: Vec<&'a Pad> = terminals
            .iter()
            .copied()
            .filter(|p| p.number.trim().to_ascii_lowercase() != key)
            .collect();
        let distinct_other: BTreeSet<String> = others
            .iter()
            .map(|p| p.number.trim().to_ascii_lowercase())
            .collect();
        if distinct_other.len() < 4 {
            continue;
        }
        let group_area: f64 = group.iter().map(|p| area(p)).sum();
        let explicit = is_explicit_exposed_label(&key);
        let area_qualifies = median_area(&others).is_some_and(|med| {
            group_area >= EXPOSED_AREA * med
                && (group.len() >= 4 || all_strictly_inside(&group, &others))
        });
        if explicit || area_qualifies {
            candidates.push((group, group_area));
        }
    }
    candidates.sort_by(|a, b| b.1.total_cmp(&a.1));
    match candidates.as_slice() {
        [(group, _)] => Some(group.clone()),
        [(group, first_area), (_, second_area), ..] if *first_area > *second_area => {
            Some(group.clone())
        }
        _ => None,
    }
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
    let single_exposed = match terminals.as_slice() {
        [first, second, ..] if area(first) >= EXPOSED_AREA * area(second) => Some(*first),
        _ => None,
    };
    if let Some(pad) = single_exposed {
        terminals.remove(0);
        return Lands {
            terminals,
            exposed: Some(pad),
            exposed_pads: vec![pad],
            exposed_by: ExposedBy::LargestArea,
        };
    }
    if let Some(exposed_pads) = segmented_exposed(&terminals) {
        terminals.retain(|p| !exposed_pads.iter().any(|ep| std::ptr::eq(*p, *ep)));
        let exposed = exposed_pads.first().copied();
        return Lands {
            terminals,
            exposed,
            exposed_pads,
            exposed_by: ExposedBy::LargestArea,
        };
    }
    Lands {
        terminals,
        exposed: None,
        exposed_pads: Vec::new(),
        exposed_by: ExposedBy::NoneFound,
    }
}

impl Lands<'_> {
    /// The exposed pad's size, shorter side first, mm: for a single pad, its
    /// [`land_size`]; for a segmented thermal array, the combined outer
    /// bounding-box extent of all pads in the array.
    pub fn exposed_size(&self) -> Option<[f64; 2]> {
        match self.exposed_pads.as_slice() {
            [] => self.exposed.map(land_size),
            [only] => Some(land_size(only)),
            many => group_extent(many),
        }
    }

    /// Which pad is the exposed one and how it was found, in words.
    pub fn exposed_words(&self) -> String {
        const NO_KIND: &str =
            "the footprint model has no exposed or thermal pad kind, so nothing stated it";
        if self.exposed_pads.len() > 1 {
            let label = self.exposed_pads.first().map_or("", |p| p.number.as_str());
            let extent = self
                .exposed_size()
                .map(size_words)
                .unwrap_or_else(|| "unknown size".to_owned());
            return format!(
                "Pad {label} ({}-pad segmented array, {extent} overall) taken as the exposed pad ({NO_KIND})",
                self.exposed_pads.len(),
            );
        }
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
        let (words, ok) = match found.exposed_size() {
            Some(size) => (size_words(size), same(size, want, t)),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::{PackageTerminalId, PadId};

    fn smd_pad(id: u32, terminal: u32, number: &str, pos: [f64; 2], size: [f64; 2]) -> Result<Pad> {
        Pad::smd_rect_mm(PadId(id), PackageTerminalId(terminal), number, pos, size)
    }

    fn mm_len(v: f64) -> Result<Length> {
        Ok(Length(Nm::from_mm_f64_rounded(v)?))
    }

    #[test]
    fn segmented_thermal_array_is_excluded_from_terminals_and_measured_by_envelope() -> Result<()> {
        let mut pads = Vec::new();
        let mut id = 1u32;
        // 14 left edge pads (1..=14)
        for i in 0..14u32 {
            let y = 5.26 - (i as f64) * 1.27;
            pads.push(smd_pad(id, id, &id.to_string(), [-8.75, y], [1.5, 0.9])?);
            id += 1;
        }
        // 12 bottom edge pads (15..=26)
        for i in 0..12u32 {
            let x = -6.985 + (i as f64) * 1.27;
            pads.push(smd_pad(id, id, &id.to_string(), [x, -12.5], [0.9, 1.5])?);
            id += 1;
        }
        // 14 right edge pads (27..=40)
        for i in 0..14u32 {
            let y = -11.25 + (i as f64) * 1.27;
            pads.push(smd_pad(id, id, &id.to_string(), [8.75, y], [1.5, 0.9])?);
            id += 1;
        }
        // 9-pad 3x3 thermal ground array all numbered "41" (0.9x0.9 mm on 1.4 mm pitch -> 3.7x3.7 mm envelope)
        for row in 0..3u32 {
            for col in 0..3u32 {
                let x = -2.9 + (col as f64) * 1.4;
                let y = -1.06 - (row as f64) * 1.4;
                pads.push(smd_pad(id, 41, "41", [x, y], [0.9, 0.9])?);
                id += 1;
            }
        }
        let fp = FootprintDefinition {
            pads,
            ..FootprintDefinition::default()
        };

        let found = lands(&fp);
        assert_eq!(found.terminals.len(), 40);
        assert_eq!(found.exposed_pads.len(), 9);
        assert_eq!(found.exposed_by, ExposedBy::LargestArea);
        let words = found.exposed_words();
        assert!(words.contains("9-pad segmented array"), "{words}");
        assert!(words.contains("3.7 × 3.7 mm"), "{words}");

        let compared = compare(
            &fp,
            &StatedLands {
                count: Some(40),
                pad: Some(StatedSize {
                    width: mm_len(0.9)?,
                    length: mm_len(1.5)?,
                    tolerance: None,
                }),
                pitch: Some(Stated {
                    value: mm_len(1.27)?,
                    tolerance: None,
                }),
                exposed_pad: Some(StatedSize {
                    width: mm_len(3.7)?,
                    length: mm_len(3.7)?,
                    tolerance: None,
                }),
                row_span: Some(Stated {
                    value: mm_len(17.5)?,
                    tolerance: None,
                }),
            },
        )?;
        assert!(compared.ok, "{compared:?}");
        assert_eq!(compared.exposed_by, ExposedBy::LargestArea);
        assert!(compared.rows.iter().all(|r| r.ok), "{:?}", compared.rows);
        Ok(())
    }

    #[test]
    fn explicit_thermal_label_group_is_detected_even_with_two_segments() -> Result<()> {
        let mut pads = Vec::new();
        for i in 0..8u32 {
            let x = if i < 4 { -2.0 } else { 2.0 };
            let y = ((i % 4) as f64 - 1.5) * 0.65;
            pads.push(smd_pad(
                i + 1,
                i + 1,
                &(i + 1).to_string(),
                [x, y],
                [0.8, 0.4],
            )?);
        }
        pads.push(smd_pad(9, 9, "EP", [-0.4, 0.0], [0.6, 1.0])?);
        pads.push(smd_pad(10, 9, "ep", [0.4, 0.0], [0.6, 1.0])?);
        let fp = FootprintDefinition {
            pads,
            ..FootprintDefinition::default()
        };

        let found = lands(&fp);
        assert_eq!(found.terminals.len(), 8);
        assert_eq!(found.exposed_pads.len(), 2);
        assert_eq!(found.exposed_by, ExposedBy::LargestArea);
        let extent = found
            .exposed_size()
            .ok_or_else(|| Error::Invalid("no exposed".into()))?;
        assert!(same(extent, [1.0, 1.4], EXACT_MM), "{extent:?}");
        Ok(())
    }

    #[test]
    fn single_large_epad_and_normal_packages_are_unchanged() -> Result<()> {
        // Single large exposed pad (QFN-8 style)
        let mut qfn_pads = Vec::new();
        for i in 0..8u32 {
            let x = if i < 4 { -1.5 } else { 1.5 };
            let y = ((i % 4) as f64 - 1.5) * 0.5;
            qfn_pads.push(smd_pad(
                i + 1,
                i + 1,
                &(i + 1).to_string(),
                [x, y],
                [0.6, 0.25],
            )?);
        }
        qfn_pads.push(smd_pad(9, 9, "9", [0.0, 0.0], [1.6, 1.6])?);
        let qfn = FootprintDefinition {
            pads: qfn_pads,
            ..FootprintDefinition::default()
        };
        let found_qfn = lands(&qfn);
        assert_eq!(found_qfn.terminals.len(), 8);
        assert_eq!(found_qfn.exposed_pads.len(), 1);
        assert_eq!(found_qfn.exposed_by, ExposedBy::LargestArea);
        assert!(found_qfn.exposed_words().contains("the largest land"));

        // 2-pad passive (even if both somehow shared a label) is unaffected
        let chip = FootprintDefinition {
            pads: vec![
                smd_pad(1, 1, "1", [-0.75, 0.0], [0.8, 0.9])?,
                smd_pad(2, 2, "2", [0.75, 0.0], [0.8, 0.9])?,
            ],
            ..FootprintDefinition::default()
        };
        let found_chip = lands(&chip);
        assert_eq!(found_chip.terminals.len(), 2);
        assert!(found_chip.exposed_pads.is_empty());
        assert_eq!(found_chip.exposed_by, ExposedBy::NoneFound);

        // Normal 8-pad SOIC with unique numbers is unaffected
        let mut soic_pads = Vec::new();
        for i in 0..8u32 {
            let x = if i < 4 { -2.7 } else { 2.7 };
            let y = ((i % 4) as f64 - 1.5) * 1.27;
            soic_pads.push(smd_pad(
                i + 1,
                i + 1,
                &(i + 1).to_string(),
                [x, y],
                [1.5, 0.6],
            )?);
        }
        let soic = FootprintDefinition {
            pads: soic_pads,
            ..FootprintDefinition::default()
        };
        let found_soic = lands(&soic);
        assert_eq!(found_soic.terminals.len(), 8);
        assert!(found_soic.exposed_pads.is_empty());
        assert_eq!(found_soic.exposed_by, ExposedBy::NoneFound);
        Ok(())
    }
}
