//! Deterministic schematic bus and harness syntax parsing, expansion,
//! and integer-nanometre bus geometry.
//!
//! Supported syntaxes:
//! - Vector bus: `DATA[0..7]` and `DATA[7..0]` -> canonical members
//!   `DATA[0]`..`DATA[7]`.
//! - Named harness (inline or project-level): `SPI1{SCK,MOSI,MISO,CS}` ->
//!   canonical members `SPI1.SCK`, `SPI1.MOSI`, `SPI1.MISO`, `SPI1.CS`,
//!   supporting nested harnesses and vector sub-members.
use crate::ids::SheetId;
use crate::model::{
    Bus, BusEntry, BusKind, HarnessDefinition, HarnessMember, HarnessMemberKind, Project,
};
use std::collections::BTreeSet;

/// Maximum number of signals a single vector bus may expand to.
pub const MAX_BUS_WIDTH: usize = 256;

/// Maximum nesting depth when expanding nested harnesses.
pub const MAX_HARNESS_DEPTH: usize = 8;

/// Maximum number of direct members in one harness definition.
pub const MAX_HARNESS_MEMBERS: usize = 256;

/// Snap tolerance for point-on-bus and bus-entry tap matching, in nanometres (0.05 mm).
pub const BUS_SNAP_TOL_NM: i64 = 50_000;

/// Parsed bus or inline-harness notation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParsedBusSyntax {
    Vector {
        base: String,
        start: u16,
        end: u16,
    },
    Harness {
        name: String,
        members: Vec<HarnessMember>,
    },
}

/// Whether `text` is a valid bus base name, harness name, or harness member identifier.
pub fn valid_ident(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && !text.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || matches!(c, '[' | ']' | '{' | '}' | ',' | '.' | ':')
        })
}

/// Parse vector bus syntax (`DATA[0..7]`, `DATA[7..0]`) or inline harness syntax
/// (`SPI1{SCK,MOSI,MISO,CS}`, `MEM{ADDR[0..3],RD,WR}`, `TOP{SPI:SPI1,INT}`).
pub fn parse_bus_syntax(text: &str) -> Option<ParsedBusSyntax> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(open) = trimmed.find('{') {
        let rest = trimmed.strip_suffix('}')?;
        let name = &rest[..open];
        if !valid_ident(name) {
            return None;
        }
        let body = &rest[open + 1..];
        if body.trim().is_empty() {
            return None;
        }
        let mut members = Vec::new();
        let mut seen = BTreeSet::new();
        for raw in body.split(',') {
            let item = raw.trim();
            let member = parse_harness_member_spec(item)?;
            if !seen.insert(member.name.to_lowercase()) {
                return None;
            }
            members.push(member);
            if members.len() > MAX_HARNESS_MEMBERS {
                return None;
            }
        }
        return Some(ParsedBusSyntax::Harness {
            name: name.to_owned(),
            members,
        });
    }
    parse_vector_spec(trimmed).map(|(base, start, end)| ParsedBusSyntax::Vector {
        base,
        start,
        end,
    })
}

fn parse_vector_spec(text: &str) -> Option<(String, u16, u16)> {
    let open = text.find('[')?;
    let inner = text.strip_suffix(']')?;
    let base = &inner[..open];
    if !valid_ident(base) {
        return None;
    }
    let range = &inner[open + 1..];
    let (lo, hi) = range.split_once("..")?;
    if lo.is_empty()
        || hi.is_empty()
        || !lo.bytes().all(|b| b.is_ascii_digit())
        || !hi.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let start: u16 = lo.parse().ok()?;
    let end: u16 = hi.parse().ok()?;
    let width = usize::from(start.abs_diff(end)).checked_add(1)?;
    if width > MAX_BUS_WIDTH {
        return None;
    }
    Some((base.to_owned(), start, end))
}

fn parse_harness_member_spec(spec: &str) -> Option<HarnessMember> {
    if spec.is_empty() {
        return None;
    }
    if let Some((member_name, nested_harness)) = spec.split_once(':') {
        let member_name = member_name.trim();
        let nested_harness = nested_harness.trim();
        if !valid_ident(member_name) || !valid_ident(nested_harness) {
            return None;
        }
        return Some(HarnessMember {
            name: member_name.to_owned(),
            kind: HarnessMemberKind::Harness {
                harness: nested_harness.to_owned(),
            },
        });
    }
    if let Some((base, start, end)) = parse_vector_spec(spec) {
        return Some(HarnessMember {
            name: base,
            kind: HarnessMemberKind::Vector { start, end },
        });
    }
    if valid_ident(spec) {
        return Some(HarnessMember {
            name: spec.to_owned(),
            kind: HarnessMemberKind::Signal,
        });
    }
    None
}

/// Infer a [`BusKind`] from a label or pin name, using explicit vector/inline-harness
/// syntax or matching an existing project [`HarnessDefinition`].
pub fn infer_bus_kind(text: &str, harnesses: &[HarnessDefinition]) -> Option<BusKind> {
    match parse_bus_syntax(text) {
        Some(ParsedBusSyntax::Vector { base, start, end }) => {
            Some(BusKind::Vector { base, start, end })
        }
        Some(ParsedBusSyntax::Harness { name, .. }) => Some(BusKind::Harness { name }),
        None => {
            let trimmed = text.trim();
            harnesses
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case(trimmed))
                .map(|h| BusKind::Harness {
                    name: h.name.clone(),
                })
        }
    }
}

/// Expand a vector bus `base[start..end]` into canonical ascending member names
/// (`DATA[0]`..`DATA[7]`), for both ascending (`0..7`) and descending (`7..0`) ranges.
pub fn vector_members(base: &str, start: u16, end: u16) -> Vec<String> {
    let lo = start.min(end);
    let hi = start.max(end);
    let width = usize::from(hi - lo).saturating_add(1).min(MAX_BUS_WIDTH);
    (0..width)
        .map(|offset| {
            let index = usize::from(lo) + offset;
            format!("{base}[{index}]")
        })
        .collect()
}

/// Expand a list of harness members under `prefix` into canonical dot-separated
/// signal names, resolving nested harnesses from `harnesses`.
pub fn expand_harness_members(
    prefix: &str,
    members: &[HarnessMember],
    harnesses: &[HarnessDefinition],
) -> Option<Vec<String>> {
    let mut visited = BTreeSet::new();
    visited.insert(prefix.to_lowercase());
    let mut out = Vec::new();
    expand_members_inner(prefix, members, harnesses, &mut visited, 0, &mut out)?;
    Some(out)
}

fn expand_members_inner(
    prefix: &str,
    members: &[HarnessMember],
    harnesses: &[HarnessDefinition],
    visited: &mut BTreeSet<String>,
    depth: usize,
    out: &mut Vec<String>,
) -> Option<()> {
    if depth > MAX_HARNESS_DEPTH || members.is_empty() {
        return None;
    }
    for member in members {
        if !valid_ident(&member.name) {
            return None;
        }
        match &member.kind {
            HarnessMemberKind::Signal => {
                out.push(format!("{prefix}.{}", member.name));
            }
            HarnessMemberKind::Vector { start, end } => {
                let width = usize::from(start.abs_diff(*end)).checked_add(1)?;
                if width > MAX_BUS_WIDTH {
                    return None;
                }
                let sub_base = format!("{prefix}.{}", member.name);
                out.extend(vector_members(&sub_base, *start, *end));
            }
            HarnessMemberKind::Harness { harness } => {
                let key = harness.to_lowercase();
                if visited.contains(&key) {
                    return None;
                }
                let def = harnesses
                    .iter()
                    .find(|h| h.name.to_lowercase() == key)?;
                visited.insert(key.clone());
                let nested_prefix = format!("{prefix}.{}", member.name);
                expand_members_inner(
                    &nested_prefix,
                    &def.members,
                    harnesses,
                    visited,
                    depth + 1,
                    out,
                )?;
                visited.remove(&key);
            }
        }
        if out.len() > MAX_BUS_WIDTH * 2 {
            return None;
        }
    }
    Some(())
}

/// Expand a named project [`HarnessDefinition`] into canonical member names (`SPI1.SCK`, ...).
pub fn expand_harness(name: &str, harnesses: &[HarnessDefinition]) -> Option<Vec<String>> {
    let def = harnesses
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(name))?;
    expand_harness_members(&def.name, &def.members, harnesses)
}

/// Check whether `def` (if inserted/updated into `harnesses`) creates a nested harness cycle.
pub fn harness_has_cycle(
    name: &str,
    members: &[HarnessMember],
    harnesses: &[HarnessDefinition],
) -> bool {
    let mut visited = BTreeSet::new();
    visited.insert(name.to_lowercase());
    has_cycle_inner(members, harnesses, &mut visited, 0)
}

fn has_cycle_inner(
    members: &[HarnessMember],
    harnesses: &[HarnessDefinition],
    visited: &mut BTreeSet<String>,
    depth: usize,
) -> bool {
    if depth > MAX_HARNESS_DEPTH {
        return true;
    }
    for member in members {
        if let HarnessMemberKind::Harness { harness } = &member.kind {
            let key = harness.to_lowercase();
            if visited.contains(&key) {
                return true;
            }
            if let Some(def) = harnesses.iter().find(|h| h.name.to_lowercase() == key) {
                visited.insert(key.clone());
                let cyclic = has_cycle_inner(&def.members, harnesses, visited, depth + 1);
                visited.remove(&key);
                if cyclic {
                    return true;
                }
            }
        }
    }
    false
}

/// Expand a [`BusKind`] (with optional inline syntax label) into canonical member names.
/// Returns `None` if a harness definition is missing or cyclic, or a vector is invalid.
pub fn expand_bus_kind(
    kind: &BusKind,
    label: Option<&str>,
    harnesses: &[HarnessDefinition],
) -> Option<Vec<String>> {
    match kind {
        BusKind::Vector { base, start, end } => {
            if !valid_ident(base) {
                return None;
            }
            let width = usize::from(start.abs_diff(*end)).checked_add(1)?;
            if width > MAX_BUS_WIDTH {
                return None;
            }
            Some(vector_members(base, *start, *end))
        }
        BusKind::Harness { name } => {
            if let Some(inline) = label.and_then(parse_bus_syntax)
                && let ParsedBusSyntax::Harness {
                    name: inline_name,
                    members,
                } = inline
                && inline_name.eq_ignore_ascii_case(name)
            {
                return expand_harness_members(&inline_name, &members, harnesses);
            }
            expand_harness(name, harnesses)
        }
    }
}

/// Resolve a candidate `member` string against a bus, returning its canonical member name
/// (e.g. `"DATA[0]"` or `"SPI1.SCK"`). Accepts short member names (e.g. `"SCK"`) on a
/// harness bus `SPI1`. Returns `None` if `member` does not belong to the bus.
pub fn resolve_bus_member(
    kind: &BusKind,
    label: Option<&str>,
    member: &str,
    harnesses: &[HarnessDefinition],
) -> Option<String> {
    let trimmed = member.trim();
    if trimmed.is_empty() {
        return None;
    }
    let members = expand_bus_kind(kind, label, harnesses)?;
    let lower = trimmed.to_lowercase();
    if let Some(found) = members.iter().find(|m| m.to_lowercase() == lower) {
        return Some(found.clone());
    }
    if let BusKind::Harness { name } = kind {
        let qualified = format!("{name}.{trimmed}").to_lowercase();
        if let Some(found) = members.iter().find(|m| m.to_lowercase() == qualified) {
            return Some(found.clone());
        }
    }
    None
}

/// Advance a vector member name such as `DATA[0]` to `DATA[1]`.
pub fn increment_vector_member(member: &str) -> Option<String> {
    let trimmed = member.trim();
    let open = trimmed.rfind('[')?;
    let body = trimmed.strip_suffix(']')?;
    let base = &body[..open];
    let index_str = &body[open + 1..];
    if base.is_empty()
        || index_str.is_empty()
        || !index_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let index: u16 = index_str.parse().ok()?;
    let next = index.checked_add(1)?;
    Some(format!("{base}[{next}]"))
}

/// Given the `current` member just placed on `bus`, return the next member to prime
/// in the UI (advancing `DATA[0]` -> `DATA[1]`, or stepping through `HarnessDefinition` members).
pub fn next_member_name(
    current: &str,
    bus: &Bus,
    harnesses: &[HarnessDefinition],
) -> String {
    if let Some(members) = expand_bus_kind(&bus.kind, bus.label.as_deref(), harnesses)
        && !members.is_empty()
    {
        if let Some(resolved) =
            resolve_bus_member(&bus.kind, bus.label.as_deref(), current, harnesses)
            && let Some(pos) = members.iter().position(|m| m == &resolved)
        {
            return members[(pos + 1) % members.len()].clone();
        }
        return members[0].clone();
    }
    increment_vector_member(current).unwrap_or_else(|| current.to_owned())
}

/// Whether two integer nanometre points are within `tol_nm`.
pub fn point_near_point_nm(a: [i64; 2], b: [i64; 2], tol_nm: i64) -> bool {
    let dx = i128::from(a[0]) - i128::from(b[0]);
    let dy = i128::from(a[1]) - i128::from(b[1]);
    let tol = i128::from(tol_nm);
    dx.abs() <= tol && dy.abs() <= tol && dx * dx + dy * dy <= tol * tol
}

/// Whether integer nanometre point `p` lies within `tol_nm` of segment `(a, b)`.
/// Uses pure integer arithmetic (`i128`) without floating-point lengths.
pub fn point_near_segment_nm(p: [i64; 2], a: [i64; 2], b: [i64; 2], tol_nm: i64) -> bool {
    let min_x = a[0].min(b[0]).saturating_sub(tol_nm);
    let max_x = a[0].max(b[0]).saturating_add(tol_nm);
    let min_y = a[1].min(b[1]).saturating_sub(tol_nm);
    let max_y = a[1].max(b[1]).saturating_add(tol_nm);
    if p[0] < min_x || p[0] > max_x || p[1] < min_y || p[1] > max_y {
        return false;
    }
    if a == b {
        return point_near_point_nm(p, a, tol_nm);
    }
    let dx = i128::from(b[0]) - i128::from(a[0]);
    let dy = i128::from(b[1]) - i128::from(a[1]);
    let px = i128::from(p[0]) - i128::from(a[0]);
    let py = i128::from(p[1]) - i128::from(a[1]);
    let dot = px * dx + py * dy;
    let len2 = dx * dx + dy * dy;
    if dot <= 0 {
        return point_near_point_nm(p, a, tol_nm);
    }
    if dot >= len2 {
        return point_near_point_nm(p, b, tol_nm);
    }
    let cross = px * dy - py * dx;
    if cross == 0 {
        return true;
    }
    // Scale down to micrometres so cross^2 stays far below i128::MAX (~1.7e38).
    let dx_um = dx / 1_000;
    let dy_um = dy / 1_000;
    let px_um = px / 1_000;
    let py_um = py / 1_000;
    let len2_um = dx_um * dx_um + dy_um * dy_um;
    if len2_um == 0 {
        return point_near_point_nm(p, a, tol_nm);
    }
    let cross_um = px_um * dy_um - py_um * dx_um;
    let tol_um = i128::from((tol_nm + 999) / 1_000);
    cross_um * cross_um <= tol_um * tol_um * len2_um
}

/// Whether integer nanometre point `p` lies on any segment of `bus`.
pub fn point_on_bus_nm(p: [i64; 2], bus: &Bus) -> bool {
    bus.points.windows(2).any(|w| {
        let a = [w[0].x_nm.get(), w[0].y_nm.get()];
        let b = [w[1].x_nm.get(), w[1].y_nm.get()];
        point_near_segment_nm(p, a, b, BUS_SNAP_TOL_NM)
    })
}

/// Whether two buses on the same sheet touch at an endpoint (without shorting plain crossings).
pub fn buses_touch_nm(a: &Bus, b: &Bus) -> bool {
    if a.sheet != b.sheet || a.id == b.id {
        return false;
    }
    let ends = |bus: &Bus| {
        let first = bus.points.first().map(|p| [p.x_nm.get(), p.y_nm.get()]);
        let last = bus.points.last().map(|p| [p.x_nm.get(), p.y_nm.get()]);
        first.into_iter().chain(last)
    };
    ends(a).any(|p| point_on_bus_nm(p, b)) || ends(b).any(|p| point_on_bus_nm(p, a))
}

/// The wire/label tap endpoint(s) of a 45-degree bus entry (the end away from the bus spine).
pub fn entry_tap_points_nm(entry: &BusEntry, bus: &Bus) -> Vec<[i64; 2]> {
    let at = entry.at_nm();
    let Some(end) = entry.end_nm() else {
        return vec![at];
    };
    let at_on_bus = point_on_bus_nm(at, bus);
    let end_on_bus = point_on_bus_nm(end, bus);
    match (at_on_bus, end_on_bus) {
        (false, true) => vec![at],
        (true, false) => vec![end],
        _ => vec![at, end],
    }
}

/// Whether integer nanometre point `p` sits on any bus spine on `sheet`.
pub fn point_on_any_bus_nm(project: &Project, sheet: SheetId, p: [i64; 2]) -> bool {
    project
        .buses
        .iter()
        .any(|b| b.sheet == sheet && point_on_bus_nm(p, b))
}

/// Whether integer nanometre point `p` sits on any bus entry tap point on `sheet`.
pub fn point_on_any_entry_tap_nm(project: &Project, sheet: SheetId, p: [i64; 2]) -> bool {
    project.bus_entries.iter().any(|entry| {
        entry.sheet == sheet
            && project.bus(entry.bus).is_some_and(|bus| {
                entry_tap_points_nm(entry, bus)
                    .into_iter()
                    .any(|tap| point_near_point_nm(p, tap, BUS_SNAP_TOL_NM))
            })
    })
}

/// Whether two vector bus kinds have matching canonical index sets (width and range).
pub fn vector_ranges_match(a: &BusKind, b: &BusKind) -> bool {
    match (a, b) {
        (
            BusKind::Vector {
                start: s1,
                end: e1,
                ..
            },
            BusKind::Vector {
                start: s2,
                end: e2,
                ..
            },
        ) => s1.min(e1) == s2.min(e2) && s1.max(e1) == s2.max(e2),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::BusId;
    use crate::units::{Nm, PointNm};

    #[test]
    fn parses_ascending_and_descending_vectors_into_canonical_members() {
        let asc = parse_bus_syntax("DATA[0..7]");
        assert_eq!(
            asc,
            Some(ParsedBusSyntax::Vector {
                base: "DATA".into(),
                start: 0,
                end: 7,
            })
        );
        let desc = parse_bus_syntax("DATA[7..0]");
        assert_eq!(
            desc,
            Some(ParsedBusSyntax::Vector {
                base: "DATA".into(),
                start: 7,
                end: 0,
            })
        );
        let expected: Vec<String> = (0..=7).map(|i| format!("DATA[{i}]")).collect();
        assert_eq!(vector_members("DATA", 0, 7), expected);
        assert_eq!(vector_members("DATA", 7, 0), expected);
    }

    #[test]
    fn parses_and_expands_harnesses_including_nested_harnesses() {
        let parsed = parse_bus_syntax("SPI1{SCK,MOSI,MISO,CS}");
        assert_eq!(
            parsed,
            Some(ParsedBusSyntax::Harness {
                name: "SPI1".into(),
                members: vec![
                    HarnessMember::signal("SCK"),
                    HarnessMember::signal("MOSI"),
                    HarnessMember::signal("MISO"),
                    HarnessMember::signal("CS"),
                ],
            })
        );
        let spi = HarnessDefinition {
            name: "SPI1".into(),
            members: vec![
                HarnessMember::signal("SCK"),
                HarnessMember::signal("MOSI"),
                HarnessMember::signal("MISO"),
                HarnessMember::signal("CS"),
            ],
        };
        let sensor = HarnessDefinition {
            name: "SENSOR".into(),
            members: vec![
                HarnessMember::nested("BUS", "SPI1"),
                HarnessMember::signal("INT"),
                HarnessMember::vector("GPIO", 0, 1),
            ],
        };
        let defs = vec![spi, sensor];
        assert_eq!(
            expand_harness("SPI1", &defs),
            Some(vec![
                "SPI1.SCK".into(),
                "SPI1.MOSI".into(),
                "SPI1.MISO".into(),
                "SPI1.CS".into(),
            ])
        );
        assert_eq!(
            expand_harness("SENSOR", &defs),
            Some(vec![
                "SENSOR.BUS.SCK".into(),
                "SENSOR.BUS.MOSI".into(),
                "SENSOR.BUS.MISO".into(),
                "SENSOR.BUS.CS".into(),
                "SENSOR.INT".into(),
                "SENSOR.GPIO[0]".into(),
                "SENSOR.GPIO[1]".into(),
            ])
        );
    }

    #[test]
    fn resolves_and_steps_vector_and_harness_members() {
        let defs = vec![HarnessDefinition {
            name: "SPI1".into(),
            members: vec![
                HarnessMember::signal("SCK"),
                HarnessMember::signal("MOSI"),
                HarnessMember::signal("MISO"),
                HarnessMember::signal("CS"),
            ],
        }];
        let p0 = PointNm {
            x_nm: Nm::ZERO,
            y_nm: Nm::ZERO,
        };
        let p1 = PointNm {
            x_nm: Nm::from_mm_f64_rounded(10.0).unwrap_or(Nm::ZERO),
            y_nm: Nm::ZERO,
        };
        let vec_bus = Bus {
            id: BusId(1),
            sheet: SheetId::FIRST,
            points: vec![p0, p1],
            label: Some("DATA[0..7]".into()),
            kind: BusKind::Vector {
                base: "DATA".into(),
                start: 0,
                end: 7,
            },
        };
        assert_eq!(next_member_name("DATA[0]", &vec_bus, &defs), "DATA[1]");
        assert_eq!(next_member_name("DATA[7]", &vec_bus, &defs), "DATA[0]");
        assert_eq!(
            resolve_bus_member(&vec_bus.kind, vec_bus.label.as_deref(), "DATA[8]", &defs),
            None
        );

        let harness_bus = Bus {
            id: BusId(2),
            sheet: SheetId::FIRST,
            points: vec![p0, p1],
            label: Some("SPI1".into()),
            kind: BusKind::Harness {
                name: "SPI1".into(),
            },
        };
        assert_eq!(
            resolve_bus_member(&harness_bus.kind, None, "SCK", &defs),
            Some("SPI1.SCK".into())
        );
        assert_eq!(next_member_name("SPI1.SCK", &harness_bus, &defs), "SPI1.MOSI");
        assert_eq!(next_member_name("SPI1.CS", &harness_bus, &defs), "SPI1.SCK");
    }

    #[test]
    fn detects_harness_cycles() {
        let a = HarnessDefinition {
            name: "A".into(),
            members: vec![HarnessMember::nested("B", "B")],
        };
        let b = HarnessDefinition {
            name: "B".into(),
            members: vec![HarnessMember::nested("A", "A")],
        };
        assert!(harness_has_cycle("A", &a.members, &[a.clone(), b.clone()]));
        assert_eq!(expand_harness("A", &[a, b]), None);
    }
}
