//! Length tuning: meanders that add an exact length to one straight
//! track segment. A trombone raises bumps on one side of the segment; an
//! accordion swings to both sides. Corners are 45° chamfers. The bump
//! count is the fewest whose height stays within the amplitude limit;
//! the height is then solved (by bisection on the built polyline, so the
//! added length is exact to well under a micrometre) and the side with
//! room is chosen through the obstacle index ([`super::obstacles`]).
//! Copper joined to the track in mid-span (a T, a via on the track, as
//! the copper graph finds it) stays joined: the meander goes in the
//! longest stretch between those joints, with straight leads through
//! them.
//! Spacing between legs is at least the track width plus the track
//! clearance. The same pure [`plan`] drives the Tune tool's live preview
//! and `layout.tune_length`, and a future shove router can take its edit
//! set as a proposal.
use super::CopperGraph;
use super::connectivity::Meets;
use super::limits::BoardRules;
use super::obstacles::Obstacles;
use super::posture::MIN_SEGMENT_MM;
use super::{RouteEditSet, RouteRequest};
use crate::diagnostics::{Error, Result};
use crate::geometry::Point;
use crate::ids::Id;
use crate::model::{Project, Track};
use crate::rules::{CopperObject, RuleKey, RuleValue};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The lowest bump the tuner builds, mm.
pub const MIN_AMPLITUDE_MM: f64 = 0.05;
/// The added length is solved to within this, mm: 1 µm.
pub const LENGTH_TOLERANCE_MM: f64 = 1e-3;
/// Most bumps one meander has.
const MAX_BUMPS: usize = 200;

/// How a meander swings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MeanderStyle {
    /// Bumps on one side, like a trombone's slide.
    #[default]
    Trombone,
    /// A serpentine swinging to both sides of the segment.
    Accordion,
}

impl MeanderStyle {
    pub const ALL: [Self; 2] = [Self::Trombone, Self::Accordion];

    pub fn label(self) -> &'static str {
        match self {
            Self::Trombone => "Trombone",
            Self::Accordion => "Accordion",
        }
    }
}

/// Which side of a segment (seen from its start) a trombone bumps to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Left,
    Right,
}

impl Side {
    fn sign(self) -> f64 {
        match self {
            Side::Left => 1.0,
            Side::Right => -1.0,
        }
    }

    pub fn other(self) -> Self {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
        }
    }
}

/// How much length to add.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "by", rename_all = "snake_case", deny_unknown_fields)]
pub enum TuneAmount {
    /// Add exactly `mm` to the segment.
    Add { mm: f64 },
    /// Bring the net's routed length (`layout::length`) to `mm`.
    Target { mm: f64 },
}

/// `layout.tune_length`: meander one track segment.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TuneRequest {
    pub track: Id,
    pub amount: TuneAmount,
    #[serde(default)]
    pub style: MeanderStyle,
    /// Highest bump, mm (default: three spacings).
    #[serde(default)]
    pub amplitude: Option<f64>,
    /// Centre distance between neighbouring legs, mm (default: the track
    /// width plus the larger of the track clearance and two widths).
    #[serde(default)]
    pub spacing: Option<f64>,
    /// A trombone's side; omitted, the side with room (left first).
    #[serde(default)]
    pub side: Option<Side>,
}

/// What [`plan`] proposes: the edit set and the meander it builds.
#[derive(Clone, Debug)]
pub struct MeanderPlan {
    pub edits: RouteEditSet,
    /// The length the meander adds, mm.
    pub added: f64,
    pub amplitude: f64,
    pub bumps: usize,
    pub spacing: f64,
    pub side: Side,
    /// The new centre line, start to end.
    pub points: Vec<Point>,
}

/// `layout.tune_preview`: what `layout.tune_length` would build.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TunePreview {
    pub added: f64,
    pub amplitude: f64,
    pub bumps: usize,
    pub spacing: f64,
    pub side: Side,
    pub points: Vec<Point>,
}

impl MeanderPlan {
    pub fn preview(&self) -> TunePreview {
        TunePreview {
            added: self.added,
            amplitude: self.amplitude,
            bumps: self.bumps,
            spacing: self.spacing,
            side: self.side,
            points: self.points.clone(),
        }
    }
}

fn track_clearance(project: &Project) -> f64 {
    match (RuleKey::Clearance {
        a: CopperObject::Track,
        b: CopperObject::Track,
    })
    .get(&project.rules.effective())
    {
        RuleValue::Length(nm) => nm.to_mm_f64(),
        _ => 0.0,
    }
}

/// The smallest leg spacing the rules allow for `width`.
pub fn min_spacing(project: &Project, width: f64) -> f64 {
    width + track_clearance(project)
}

/// The default leg spacing for `width`.
pub fn default_spacing(project: &Project, width: f64) -> f64 {
    width + track_clearance(project).max(2.0 * width)
}

/// The centre line of a meander along a segment of `length` (local frame:
/// `u` along, `v` to the left), with `bumps` bumps (trombone) or runs
/// (accordion) of height `a`, leg spacing `s` and 45° chamfers, bumping
/// toward `side`. Starts at (0, 0) and ends at (length, 0).
fn local(style: MeanderStyle, length: f64, bumps: usize, a: f64, s: f64, side: f64) -> Vec<Point> {
    let along = match style {
        MeanderStyle::Trombone => (2.0 * bumps as f64 - 1.0) * s,
        MeanderStyle::Accordion => bumps as f64 * s,
    };
    let u0 = (length - along) / 2.0;
    let v = |x: f64| x * side;
    let mut corners = vec![[0.0, 0.0]];
    match style {
        MeanderStyle::Trombone => {
            for i in 0..bumps {
                let x = u0 + 2.0 * i as f64 * s;
                corners.extend([[x, 0.0], [x, v(a)], [x + s, v(a)], [x + s, 0.0]]);
            }
        }
        MeanderStyle::Accordion => {
            corners.push([u0, 0.0]);
            for i in 0..bumps {
                let level = if i % 2 == 0 { a } else { -a };
                let x = u0 + i as f64 * s;
                corners.extend([[x, v(level)], [x + s, v(level)]]);
            }
            corners.push([u0 + along, 0.0]);
        }
    }
    corners.push([length, 0.0]);
    chamfer(&corners, (s / 4.0).min(a / 2.0))
}

/// Cut each corner of `points` by `c` along both legs (never more than a
/// leg's half), as a 45° chamfer for the meander's right angles.
fn chamfer(points: &[Point], c: f64) -> Vec<Point> {
    let mut out: Vec<Point> = Vec::with_capacity(points.len() * 2);
    let len = |a: Point, b: Point| crate::geometry::distance(a, b);
    for (i, p) in points.iter().enumerate() {
        let (Some(prev), Some(next)) = (
            i.checked_sub(1).and_then(|j| points.get(j)),
            points.get(i + 1),
        ) else {
            out.push(*p);
            continue;
        };
        let (l_in, l_out) = (len(*prev, *p), len(*p, *next));
        if l_in < 1e-12 || l_out < 1e-12 {
            continue;
        }
        let d_in = [(p[0] - prev[0]) / l_in, (p[1] - prev[1]) / l_in];
        let d_out = [(next[0] - p[0]) / l_out, (next[1] - p[1]) / l_out];
        let cross = d_in[0] * d_out[1] - d_in[1] * d_out[0];
        if cross.abs() < 1e-9 {
            continue;
        }
        let cut = c.min(l_in / 2.0).min(l_out / 2.0);
        out.push([p[0] - d_in[0] * cut, p[1] - d_in[1] * cut]);
        out.push([p[0] + d_out[0] * cut, p[1] + d_out[1] * cut]);
    }
    out
}

fn polyline_length(points: &[Point]) -> f64 {
    points
        .windows(2)
        .map(|w| crate::geometry::distance(w[0], w[1]))
        .sum()
}

/// Board coordinates of a local meander along `track`, its first and last
/// legs drawn out to the track's ends.
fn placed(track: &Track, local: &[Point]) -> Vec<Point> {
    let start = track.start_mm();
    let end = track.end_mm();
    let length = crate::geometry::distance(start, end).max(1e-12);
    let u = [(end[0] - start[0]) / length, (end[1] - start[1]) / length];
    let n = [-u[1], u[0]];
    let mut out: Vec<Point> = local
        .iter()
        .map(|p| {
            [
                start[0] + u[0] * p[0] + n[0] * p[1],
                start[1] + u[1] * p[0] + n[1] * p[1],
            ]
        })
        .collect();
    // The ends are exactly the track's, so the joints there stay joined.
    if let Some(first) = out.first_mut() {
        *first = start;
    }
    if let Some(last) = out.last_mut() {
        *last = end;
    }
    out
}

/// The fewest bumps (at most `max`) that add `want` within height `cap`,
/// and the height they need. More bumps add more length at one height,
/// so the count is found by bisection too.
fn fewest(
    style: MeanderStyle,
    length: f64,
    max: usize,
    s: f64,
    cap: f64,
    want: f64,
) -> Option<(usize, f64)> {
    let reaches = |n: usize| {
        polyline_length(&local(style, length, n, cap, s, 1.0)) - length + LENGTH_TOLERANCE_MM
            >= want
    };
    if !reaches(max) {
        return None;
    }
    let (mut lo, mut hi) = (1usize, max);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if reaches(mid) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    solve(style, length, lo, s, cap, want).map(|a| (lo, a))
}

/// The height giving `want` added length with `bumps` bumps, at most
/// `cap`; `None` when even `cap` adds too little.
fn solve(
    style: MeanderStyle,
    length: f64,
    bumps: usize,
    s: f64,
    cap: f64,
    want: f64,
) -> Option<f64> {
    let added = |a: f64| polyline_length(&local(style, length, bumps, a, s, 1.0)) - length;
    if added(cap) + LENGTH_TOLERANCE_MM < want {
        return None;
    }
    let (mut lo, mut hi) = (0.0, cap);
    for _ in 0..200 {
        let mid = 0.5 * (lo + hi);
        if added(mid) < want {
            lo = mid;
        } else {
            hi = mid;
        }
        if hi - lo < 1e-12 {
            break;
        }
    }
    Some(hi)
}

/// The track a tuning request names, unlocked.
fn tuned_track(project: &Project, id: Id) -> Result<&Track> {
    let track = project
        .tracks
        .iter()
        .find(|t| t.id == id)
        .ok_or_else(|| Error::NotFound("unknown track".into()))?;
    if track.locked {
        return Err(Error::Conflict("This track is locked".into()));
    }
    Ok(track)
}

/// The length to add for `amount` on `track`'s net, measured on `graph`,
/// the copper graph of `project`.
pub fn wanted(
    project: &Project,
    graph: &CopperGraph,
    track: &Track,
    amount: TuneAmount,
) -> Result<f64> {
    let want = match amount {
        TuneAmount::Add { mm } => mm,
        TuneAmount::Target { mm } => {
            if !mm.is_finite() {
                return Err(Error::Invalid("Target length must be a number".into()));
            }
            mm - super::length::signal_length_with(project, graph, track.net)
        }
    };
    if !want.is_finite() || want > super::length::MAX_TUNE_MM {
        return Err(Error::Invalid(
            "Length to add must be at most 1000 mm".into(),
        ));
    }
    if want <= LENGTH_TOLERANCE_MM {
        return Err(Error::Invalid(format!(
            "{} is already at or past its target",
            project.net_name(track.net)
        )));
    }
    Ok(want)
}

/// The stretch of `track` (at `index` on the board) between the joints
/// that meet it in mid-span on `graph` where a meander goes: the longest
/// one, as stations (from, to), and the joint stations. A fill joint
/// holds nothing: the pour is refilled round the meander.
fn free_stretch(graph: &CopperGraph, index: usize, length: f64) -> ((f64, f64), Vec<f64>) {
    let mut joints: Vec<f64> = graph
        .joints_on(index)
        .into_iter()
        .filter(|j| j.end.is_none() && j.meets != Meets::Fill)
        .map(|j| j.station.clamp(0.0, length))
        .collect();
    joints.sort_by(f64::total_cmp);
    joints.dedup();
    let mut cuts = vec![0.0];
    cuts.extend(joints.iter().copied());
    cuts.push(length);
    let stretch = cuts
        .windows(2)
        .map(|w| (w[0], w[1]))
        .max_by(|a, b| (a.1 - a.0).total_cmp(&(b.1 - b.0)))
        .unwrap_or((0.0, length));
    (stretch, joints)
}

/// Plan a meander that adds the requested length to one track segment
/// without coming closer to other nets' copper than the rules allow,
/// without leaving the board and without detaching copper joined to the
/// track in mid-span (`graph` is the copper graph of `project`). Tries the
/// fewest bumps within the amplitude, then the other side, then lower
/// amplitudes.
pub fn plan(
    project: &Project,
    obstacles: &Obstacles,
    graph: &CopperGraph,
    request: &TuneRequest,
) -> Result<MeanderPlan> {
    let track = tuned_track(project, request.track)?;
    let want = wanted(project, graph, track, request.amount)?;
    let width = track.width_mm();
    let s_min = min_spacing(project, width);
    let s = request
        .spacing
        .unwrap_or_else(|| default_spacing(project, width));
    if !s.is_finite() || s + 1e-9 < s_min || s > 50.0 {
        return Err(Error::Invalid(format!(
            "Meander spacing needs at least {} mm (width and track clearance)",
            super::limits::mm(s_min)
        )));
    }
    let cap = request.amplitude.unwrap_or(3.0 * s);
    if !cap.is_finite() || !(MIN_AMPLITUDE_MM..=50.0).contains(&cap) {
        return Err(Error::Invalid(
            "Meander amplitude must be 0.05–50 mm".into(),
        ));
    }
    let length = crate::geometry::distance(track.start_mm(), track.end_mm());
    let index = project
        .tracks
        .iter()
        .position(|t| t.id == track.id)
        .ok_or_else(|| Error::NotFound("unknown track".into()))?;
    let ((from, to), joints) = free_stretch(graph, index, length);
    let span = to - from;
    // Straight lead-in and lead-out keep the meander off the joints.
    let margin = s.max(width);
    let room = span - 2.0 * margin;
    let max_bumps = match request.style {
        MeanderStyle::Trombone => ((room + s) / (2.0 * s)).floor(),
        MeanderStyle::Accordion => (room / s).floor(),
    };
    if max_bumps.is_nan() || max_bumps < 1.0 {
        let need = super::limits::mm(2.0 * margin + s);
        if joints.is_empty() {
            return Err(Error::Invalid(format!(
                "This segment is too short to tune: needs at least {need} mm"
            )));
        }
        let at: Vec<String> = joints.iter().map(|j| super::limits::mm(*j)).collect();
        return Err(Error::Invalid(format!(
            "Copper joins this segment at {} mm from its start; tune between joints, \
             which needs at least {need} mm",
            at.join(", ")
        )));
    }
    let max_bumps = (max_bumps as usize).min(MAX_BUMPS);
    let rules = BoardRules::of(project);
    let sides = match (request.side, request.style) {
        (Some(side), MeanderStyle::Trombone) => vec![side],
        (None, MeanderStyle::Trombone) => vec![Side::Left, Side::Right],
        (_, MeanderStyle::Accordion) => vec![request.side.unwrap_or(Side::Left)],
    };
    let mut caps = vec![cap];
    while let Some(last) = caps.last().copied()
        && last * 0.75 >= MIN_AMPLITUDE_MM
        && caps.len() < 8
    {
        caps.push(last * 0.75);
    }
    let mut refusal = None;
    for cap in caps {
        let Some((bumps, a)) = fewest(request.style, span, max_bumps, s, cap, want) else {
            continue;
        };
        if a < MIN_AMPLITUDE_MM {
            return Err(Error::Invalid(format!(
                "Too little to tune: a meander adds at least {} mm",
                super::limits::mm(
                    polyline_length(&local(request.style, span, 1, MIN_AMPLITUDE_MM, s, 1.0))
                        - span
                )
            )));
        }
        for side in &sides {
            let mut stretch = local(request.style, span, bumps, a, s, side.sign());
            for p in &mut stretch {
                p[0] += from;
            }
            let points = placed(track, &stretch);
            match check(project, obstacles, &rules, track, &points) {
                Ok(()) => {
                    let added = polyline_length(&points) - length;
                    return Ok(MeanderPlan {
                        edits: edits(track, &points),
                        added,
                        amplitude: a,
                        bumps,
                        spacing: s,
                        side: *side,
                        points,
                    });
                }
                Err(e) => {
                    refusal.get_or_insert(e);
                }
            }
        }
    }
    Err(refusal.unwrap_or_else(|| {
        Error::Invalid(format!(
            "No room to add {} mm on this segment within the amplitude",
            super::limits::mm(want)
        ))
    }))
}

/// Every new segment keeps clearance, stays inside the board outline/cutouts,
/// and respects track keepouts.
fn check(
    project: &Project,
    obstacles: &Obstacles,
    rules: &BoardRules<'_>,
    track: &Track,
    points: &[Point],
) -> Result<()> {
    let edges = super::board_edge::BoardEdges::of(project);
    let keepouts: Vec<super::CopperRing> = project
        .keepouts
        .iter()
        .cloned()
        .chain(
            super::placed_keepouts(project)
                .into_iter()
                .map(|k| k.keepout),
        )
        .filter(|k| k.forbid.tracks && k.on(track.layer))
        .map(|k| {
            let ring = k.outline.flatten(super::CURVE_SLACK_MM);
            super::CopperRing {
                bounds: crate::geometry::Bounds::of(ring.iter().copied()),
                ring,
                slack: super::CURVE_SLACK_MM,
                spine: None,
            }
        })
        .filter(|r| r.ring.len() >= 3)
        .collect();
    let width = track.width_mm();
    for w in points.windows(2) {
        let seg = super::CopperRing::of_stadium(w[0], w[1], width);
        if !matches!(
            edges.verdict(&seg, 0.0),
            super::board_edge::EdgeVerdict::Clear
        ) {
            return Err(Error::Conflict("The meander leaves the board".into()));
        }
        if let Some(bounds) = seg.bounds {
            for kr in &keepouts {
                if kr.bounds.is_some_and(|b| b.intersects(&bounds)) && seg.gap(kr, 1e-6) <= 1e-9 {
                    return Err(Error::Conflict("The meander enters a track keepout".into()));
                }
            }
        }
        if let Some(text) = obstacles.conflict(rules, track.net, track.layer, w[0], w[1], width) {
            return Err(Error::Conflict(text));
        }
    }
    Ok(())
}

/// The edit set replacing `track` by the meander: the track keeps its
/// identity as the first segment; the others are added.
fn edits(track: &Track, points: &[Point]) -> RouteEditSet {
    let mut segments = points
        .windows(2)
        .filter(|w| crate::geometry::distance(w[0], w[1]) >= MIN_SEGMENT_MM)
        .map(|w| (w[0], w[1]));
    let mut set = RouteEditSet::default();
    if let Some((start, end)) = segments.next() {
        set.replace.push(Track {
            start: crate::units::PointNm::from_mm_f64_rounded(start).unwrap_or(track.start),
            end: crate::units::PointNm::from_mm_f64_rounded(end).unwrap_or(track.end),
            ..track.clone()
        });
    }
    let width = track.width_mm();
    set.add = segments
        .map(|(start, end)| RouteRequest {
            net: track.net,
            start,
            end,
            width,
            layer: track.layer,
        })
        .collect();
    set
}

/// Extended meander shapes used by region-constrained and differential-pair
/// length tuning (`layout.tune_pairs`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConstrainedStyle {
    /// One-sided flat-top trombone bumps with 45° chamfers.
    #[default]
    Trombone,
    /// Compact 45° triangular sawtooth bumps (ideal for tight phase-matching).
    Sawtooth,
    /// Two-sided serpentine accordion waves.
    Accordion,
}

/// Build local meander coordinates for `ConstrainedStyle` over `length`.
fn local_constrained(
    style: ConstrainedStyle,
    length: f64,
    bumps: usize,
    a: f64,
    s: f64,
    side: f64,
) -> Vec<Point> {
    match style {
        ConstrainedStyle::Trombone => local(MeanderStyle::Trombone, length, bumps, a, s, side),
        ConstrainedStyle::Accordion => local(MeanderStyle::Accordion, length, bumps, a, s, side),
        ConstrainedStyle::Sawtooth => {
            // Compact 45° triangular sawtooth bumps: when `a <= half_w` each
            // tooth is a pure 45° triangle (zero parallel flat top, avoiding
            // spurious diff-pair parallel-gap impedance mismatch); taller teeth
            // rise vertically below the 45° apex.
            let pitch = 2.0 * s;
            let along = bumps as f64 * pitch;
            let u0 = ((length - along) / 2.0).max(0.0);
            let v = |x: f64| x * side;
            let half_w = if bumps > 1 { s * 0.5 } else { s * 0.85 };
            let mut corners = vec![[0.0, 0.0]];
            for i in 0..bumps {
                let xc = u0 + (i as f64 + 0.5) * pitch;
                if a <= half_w {
                    corners.push([xc - a, 0.0]);
                    corners.push([xc, v(a)]);
                    corners.push([xc + a, 0.0]);
                } else {
                    let leg = a - half_w;
                    corners.push([xc - half_w, 0.0]);
                    corners.push([xc - half_w, v(leg)]);
                    corners.push([xc, v(a)]);
                    corners.push([xc + half_w, v(leg)]);
                    corners.push([xc + half_w, 0.0]);
                }
            }
            corners.push([length, 0.0]);
            chamfer(&corners, (s / 6.0).min(a / 4.0))
        }
    }
}

fn solve_constrained(
    style: ConstrainedStyle,
    length: f64,
    bumps: usize,
    s: f64,
    cap: f64,
    want: f64,
) -> Option<f64> {
    let added =
        |a: f64| polyline_length(&local_constrained(style, length, bumps, a, s, 1.0)) - length;
    if added(cap) + LENGTH_TOLERANCE_MM < want {
        return None;
    }
    let (mut lo, mut hi) = (0.0, cap);
    for _ in 0..160 {
        let mid = 0.5 * (lo + hi);
        if added(mid) < want {
            lo = mid;
        } else {
            hi = mid;
        }
        if hi - lo < 1e-12 {
            break;
        }
    }
    Some(hi)
}

fn fewest_constrained(
    style: ConstrainedStyle,
    length: f64,
    max: usize,
    s: f64,
    cap: f64,
    want: f64,
) -> Option<(usize, f64)> {
    let reaches = |n: usize| {
        polyline_length(&local_constrained(style, length, n, cap, s, 1.0)) - length
            + LENGTH_TOLERANCE_MM
            >= want
    };
    if max == 0 || !reaches(max) {
        return None;
    }
    let (mut lo, mut hi) = (1usize, max);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if reaches(mid) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    solve_constrained(style, length, lo, s, cap, want).map(|a| (lo, a))
}

/// Find the longest continuous sub-interval `[u_lo, u_hi]` inside `(from, to)`
/// along `track` where points lie strictly inside `region`.
fn clip_span_to_region(track: &Track, from: f64, to: f64, region: &[Point]) -> Option<(f64, f64)> {
    if region.len() < 3 || to <= from + MIN_SEGMENT_MM {
        return None;
    }
    let t_start = track.start_mm();
    let t_end = track.end_mm();
    let total_len = crate::geometry::distance(t_start, t_end).max(1e-12);
    let ux = (t_end[0] - t_start[0]) / total_len;
    let uy = (t_end[1] - t_start[1]) / total_len;
    let point_at = |u: f64| [t_start[0] + ux * u, t_start[1] + uy * u];

    let steps = (((to - from) / 0.1).ceil() as usize).clamp(16, 400);
    let mut best: Option<(f64, f64)> = None;
    let mut run_start: Option<f64> = None;
    for i in 0..=steps {
        let u = from + (to - from) * (i as f64 / steps as f64);
        let inside = crate::geometry::polygon_contains(region, point_at(u));
        match (inside, run_start) {
            (true, None) => run_start = Some(u),
            (false, Some(start)) => {
                let end = from + (to - from) * ((i.saturating_sub(1)) as f64 / steps as f64);
                if end > start && best.is_none_or(|(b0, b1)| (end - start) > (b1 - b0)) {
                    best = Some((start, end));
                }
                run_start = None;
            }
            _ => {}
        }
    }
    if let Some(start) = run_start
        && to > start
        && best.is_none_or(|(b0, b1)| (to - start) > (b1 - b0))
    {
        best = Some((start, to));
    }
    best
}

/// Verify that every meandered portion of `points` (vertices away from the
/// original straight segment line `track.start -> track.end`, plus their
/// segment midpoints) stays inside `region` with half-width margin.
fn meander_stays_inside_region(track: &Track, points: &[Point], region: &[Point]) -> bool {
    if region.len() < 3 {
        return true;
    }
    let t_start = track.start_mm();
    let t_end = track.end_mm();
    let total_len = crate::geometry::distance(t_start, t_end).max(1e-12);
    let ux = (t_end[0] - t_start[0]) / total_len;
    let uy = (t_end[1] - t_start[1]) / total_len;
    let half_w = track.width_mm() * 0.5;

    let off_baseline = |p: Point| -> bool {
        let dx = p[0] - t_start[0];
        let dy = p[1] - t_start[1];
        let perp = (-uy * dx + ux * dy).abs();
        perp > 1e-4
    };

    let min_boundary_dist = |pt: Point| -> f64 {
        let mut best = f64::INFINITY;
        for i in 0..region.len() {
            let a = region[i];
            let b = region[(i + 1) % region.len()];
            best = best.min(crate::geometry::segment_distance(pt, a, b));
        }
        best
    };

    for w in points.windows(2) {
        if !off_baseline(w[0]) && !off_baseline(w[1]) {
            continue;
        }
        let mid = [0.5 * (w[0][0] + w[1][0]), 0.5 * (w[0][1] + w[1][1])];
        for pt in [w[0], mid, w[1]] {
            if !crate::geometry::polygon_contains(region, pt) {
                return false;
            }
            if half_w > 0.0 && min_boundary_dist(pt) < half_w * 0.5 {
                return false;
            }
        }
    }
    true
}

/// Plan a region-constrained meander (`Trombone`, `Sawtooth`, or `Accordion`)
/// adding `want_mm` to `track_id`, optionally restricted to a polygon `region`
/// (such as a floorplan `AreaUse::Reserve` polygon).
#[allow(clippy::too_many_arguments)]
pub fn plan_in_region(
    project: &Project,
    obstacles: &Obstacles,
    graph: &CopperGraph,
    track_id: Id,
    want_mm: f64,
    style: ConstrainedStyle,
    amplitude: Option<f64>,
    spacing: Option<f64>,
    side: Option<Side>,
    region: Option<&[Point]>,
) -> Result<MeanderPlan> {
    let track = tuned_track(project, track_id)?;
    if !want_mm.is_finite()
        || want_mm <= LENGTH_TOLERANCE_MM
        || want_mm > super::length::MAX_TUNE_MM
    {
        return Err(Error::Invalid(
            "Length to add must be between 0.001 and 1000 mm".into(),
        ));
    }
    let width = track.width_mm();
    let s_min = min_spacing(project, width);
    let s = spacing.unwrap_or_else(|| default_spacing(project, width));
    if !s.is_finite() || s + 1e-9 < s_min || s > 50.0 {
        return Err(Error::Invalid(format!(
            "Meander spacing needs at least {} mm",
            super::limits::mm(s_min)
        )));
    }
    let cap = amplitude.unwrap_or(3.0 * s);
    if !cap.is_finite() || !(MIN_AMPLITUDE_MM..=50.0).contains(&cap) {
        return Err(Error::Invalid(
            "Meander amplitude must be 0.05–50 mm".into(),
        ));
    }
    let length = crate::geometry::distance(track.start_mm(), track.end_mm());
    let index = project
        .tracks
        .iter()
        .position(|t| t.id == track.id)
        .ok_or_else(|| Error::NotFound("unknown track".into()))?;
    let ((mut from, mut to), _) = free_stretch(graph, index, length);
    if let Some(poly) = region {
        let Some((c0, c1)) = clip_span_to_region(track, from, to, poly) else {
            return Err(Error::Conflict(
                "Track segment does not pass through the target tuning region".into(),
            ));
        };
        from = c0;
        to = c1;
    }
    let span = to - from;
    let margin = (s * 0.75).max(width);
    let room = span - 2.0 * margin;
    let max_bumps_f = match style {
        ConstrainedStyle::Trombone => ((room + s) / (2.0 * s)).floor(),
        ConstrainedStyle::Sawtooth => (room / (2.0 * s)).floor(),
        ConstrainedStyle::Accordion => (room / s).floor(),
    };
    if max_bumps_f.is_nan() || max_bumps_f < 1.0 {
        return Err(Error::Conflict(
            "Not enough straight span inside the tuning stretch for a meander".into(),
        ));
    }
    let max_bumps = (max_bumps_f as usize).min(MAX_BUMPS);
    let rules = BoardRules::of(project);
    let sides = match (side, style) {
        (Some(sd), ConstrainedStyle::Trombone | ConstrainedStyle::Sawtooth) => vec![sd],
        (None, ConstrainedStyle::Trombone | ConstrainedStyle::Sawtooth) => {
            vec![Side::Left, Side::Right]
        }
        (_, ConstrainedStyle::Accordion) => vec![side.unwrap_or(Side::Left)],
    };
    let mut caps = vec![cap];
    while let Some(last) = caps.last().copied()
        && last * 0.75 >= MIN_AMPLITUDE_MM
        && caps.len() < 10
    {
        caps.push(last * 0.75);
    }
    let mut refusal = None;
    for cur_cap in caps {
        let Some((bumps, a)) = fewest_constrained(style, span, max_bumps, s, cur_cap, want_mm)
        else {
            continue;
        };
        if a < MIN_AMPLITUDE_MM {
            continue;
        }
        for sd in &sides {
            let mut stretch = local_constrained(style, span, bumps, a, s, sd.sign());
            for p in &mut stretch {
                p[0] += from;
            }
            let points = placed(track, &stretch);
            if let Some(poly) = region
                && !meander_stays_inside_region(track, &points, poly)
            {
                refusal.get_or_insert_with(|| {
                    Error::Conflict("Meander leaves the designated reserve region".into())
                });
                continue;
            }
            match check(project, obstacles, &rules, track, &points) {
                Ok(()) => {
                    let added = polyline_length(&points) - length;
                    return Ok(MeanderPlan {
                        edits: edits(track, &points),
                        added,
                        amplitude: a,
                        bumps,
                        spacing: s,
                        side: *sd,
                        points,
                    });
                }
                Err(e) => {
                    refusal.get_or_insert(e);
                }
            }
        }
    }
    Err(refusal.unwrap_or_else(|| {
        Error::Conflict(format!(
            "No room to add {} mm on this segment within the tuning region",
            super::limits::mm(want_mm)
        ))
    }))
}

/// Determine which side of `track` is AWAY from the closest parallel segment
/// of `partner_net` on the same layer (so a differential-pair phase bump never
/// narrows the coupling gap).
pub fn side_away_from_partner(project: &Project, track: &Track, partner_net: Id) -> Option<Side> {
    let t_start = track.start_mm();
    let t_end = track.end_mm();
    let len = crate::geometry::distance(t_start, t_end);
    if len < 1e-6 {
        return None;
    }
    let ux = (t_end[0] - t_start[0]) / len;
    let uy = (t_end[1] - t_start[1]) / len;
    let nx = -uy;
    let ny = ux;
    let mid = [0.5 * (t_start[0] + t_end[0]), 0.5 * (t_start[1] + t_end[1])];

    let mut nearest: Option<(f64, f64)> = None;
    for pt in &project.tracks {
        if pt.net != partner_net || pt.layer != track.layer {
            continue;
        }
        let pt_start = pt.start_mm();
        let pt_end = pt.end_mm();
        let d = crate::geometry::segments_gap(t_start, t_end, pt_start, pt_end);
        if d > 3.0 {
            continue;
        }
        let pmid = [
            0.5 * (pt_start[0] + pt_end[0]),
            0.5 * (pt_start[1] + pt_end[1]),
        ];
        let signed = (pmid[0] - mid[0]) * nx + (pmid[1] - mid[1]) * ny;
        if nearest.is_none_or(|(bd, _)| d < bd) {
            nearest = Some((d, signed));
        }
    }
    nearest.map(|(_, signed)| {
        if signed >= 0.0 {
            Side::Right
        } else {
            Side::Left
        }
    })
}

/// Plan a local differential-pair phase-matching bump on `track_id` strictly
/// away from `partner_net`, prioritizing compact `Sawtooth` then `Trombone`
/// inside `region` (when supplied).
#[allow(clippy::too_many_arguments)]
pub fn plan_pair_phase_bump(
    project: &Project,
    obstacles: &Obstacles,
    graph: &CopperGraph,
    track_id: Id,
    partner_net: Id,
    want_mm: f64,
    amplitude: Option<f64>,
    spacing: Option<f64>,
    region: Option<&[Point]>,
) -> Result<MeanderPlan> {
    let track = tuned_track(project, track_id)?;
    let away = side_away_from_partner(project, track, partner_net);
    let mut spacings = vec![spacing];
    if spacing.is_none() {
        let s_min = min_spacing(project, track.width_mm());
        if s_min + 1e-6 < default_spacing(project, track.width_mm()) {
            spacings.push(Some(s_min));
        }
    }
    let mut last_err = None;
    for sp in spacings {
        for style in [ConstrainedStyle::Sawtooth, ConstrainedStyle::Trombone] {
            match plan_in_region(
                project, obstacles, graph, track_id, want_mm, style, amplitude, sp, away, region,
            ) {
                Ok(plan) => return Ok(plan),
                Err(e) => last_err = Some(e),
            }
        }
    }
    // If away-side didn't have a partner nearby, also try unconstrained side.
    if away.is_none() {
        for style in [ConstrainedStyle::Trombone, ConstrainedStyle::Accordion] {
            if let Ok(plan) = plan_in_region(
                project, obstacles, graph, track_id, want_mm, style, amplitude, spacing, None,
                region,
            ) {
                return Ok(plan);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| Error::Conflict("No room for pair phase bump".into())))
}

/// Offset a polyline `pts` by `signed_offset` along its left normal using exact
/// miter joins at interior vertices (clamped to keep 45°/90° bends crisp).
fn offset_polyline(pts: &[Point], signed_offset: f64) -> Vec<Point> {
    let n = pts.len();
    if n < 2 {
        return pts.to_vec();
    }
    let normal_of = |a: Point, b: Point| -> Option<Point> {
        let l = crate::geometry::distance(a, b);
        (l > 1e-12).then(|| [-(b[1] - a[1]) / l, (b[0] - a[0]) / l])
    };
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        if i == 0 {
            let n0 = normal_of(pts[0], pts[1]).unwrap_or([0.0, 1.0]);
            out.push([
                pts[0][0] + n0[0] * signed_offset,
                pts[0][1] + n0[1] * signed_offset,
            ]);
        } else if i + 1 == n {
            let nl = normal_of(pts[n - 2], pts[n - 1]).unwrap_or([0.0, 1.0]);
            out.push([
                pts[n - 1][0] + nl[0] * signed_offset,
                pts[n - 1][1] + nl[1] * signed_offset,
            ]);
        } else {
            let n1 = normal_of(pts[i - 1], pts[i]).unwrap_or([0.0, 1.0]);
            let n2 = normal_of(pts[i], pts[i + 1]).unwrap_or(n1);
            let bx = n1[0] + n2[0];
            let by = n1[1] + n2[1];
            let blen = bx.hypot(by);
            if blen < 1e-9 {
                out.push([
                    pts[i][0] + n1[0] * signed_offset,
                    pts[i][1] + n1[1] * signed_offset,
                ]);
            } else {
                let ux = bx / blen;
                let uy = by / blen;
                let cos_half = (ux * n1[0] + uy * n1[1]).max(0.4);
                let miter = (signed_offset / cos_half)
                    .clamp(-3.0 * signed_offset.abs(), 3.0 * signed_offset.abs());
                out.push([pts[i][0] + ux * miter, pts[i][1] + uy * miter]);
            }
        }
    }
    out
}

/// Plan a coupled tandem meander over two parallel unlocked differential-pair
/// segments (`pos_track_id`, `neg_track_id`) on the same layer, adding
/// approximately `want_mm` equally to BOTH halves while preserving their exact
/// coupling gap (using even-wave symmetric accordion waves when room allows, or
/// one-sided tandem trombone).
#[allow(clippy::too_many_arguments)]
pub fn plan_pair_tandem_meander(
    project: &Project,
    obstacles: &Obstacles,
    graph: &CopperGraph,
    pos_track_id: Id,
    neg_track_id: Id,
    want_mm: f64,
    amplitude: Option<f64>,
    spacing: Option<f64>,
    region: Option<&[Point]>,
) -> Result<(RouteEditSet, f64)> {
    let pos_t = tuned_track(project, pos_track_id)?;
    let neg_t = tuned_track(project, neg_track_id)?;
    if pos_t.layer != neg_t.layer {
        return Err(Error::Invalid(
            "Tandem pair meander requires segments on the same layer".into(),
        ));
    }
    if !want_mm.is_finite() || want_mm <= LENGTH_TOLERANCE_MM {
        return Err(Error::Invalid("Length to add must be positive".into()));
    }
    let pos_start = pos_t.start_mm();
    let pos_end = pos_t.end_mm();
    let pos_width = pos_t.width_mm();
    let neg_start = neg_t.start_mm();
    let neg_end = neg_t.end_mm();
    let pos_len = crate::geometry::distance(pos_start, pos_end);
    let neg_len = crate::geometry::distance(neg_start, neg_end);
    if pos_len < 1e-3 || neg_len < 1e-3 {
        return Err(Error::Invalid("Pair segments are too short to tune".into()));
    }
    let ux = (pos_end[0] - pos_start[0]) / pos_len;
    let uy = (pos_end[1] - pos_start[1]) / pos_len;
    let n_ux = (neg_end[0] - neg_start[0]) / neg_len;
    let n_uy = (neg_end[1] - neg_start[1]) / neg_len;
    let cross = (ux * n_uy - uy * n_ux).abs();
    if cross > 0.03 {
        return Err(Error::Invalid(
            "Pair segments are not parallel for tandem meandering".into(),
        ));
    }
    let neg_same_dir = ux * n_ux + uy * n_uy >= 0.0;
    let (neg_s, _neg_e) = if neg_same_dir {
        (neg_start, neg_end)
    } else {
        (neg_end, neg_start)
    };
    let nx = -uy;
    let ny = ux;
    // Signed lateral offset from pos line to neg line.
    let neg_v = (neg_s[0] - pos_start[0]) * nx + (neg_s[1] - pos_start[1]) * ny;
    let pitch = neg_v.abs();
    let half_pitch = 0.5 * pitch;
    if pitch < pos_width * 0.5 || pitch > 4.0 {
        return Err(Error::Invalid(
            "Pair segments are not coupled at a valid pitch".into(),
        ));
    }
    let neg_sign = if neg_v >= 0.0 { 1.0 } else { -1.0 };
    let pos_sign = -neg_sign;

    // Shared longitudinal interval along pos_t's frame, honoring mid-span joints.
    let pos_idx = project
        .tracks
        .iter()
        .position(|t| t.id == pos_t.id)
        .ok_or_else(|| Error::NotFound("unknown track".into()))?;
    let neg_idx = project
        .tracks
        .iter()
        .position(|t| t.id == neg_t.id)
        .ok_or_else(|| Error::NotFound("unknown track".into()))?;
    let ((pf0, pf1), _) = free_stretch(graph, pos_idx, pos_len);
    let ((nf0, nf1), _) = free_stretch(graph, neg_idx, neg_len);
    let proj = |p: Point| (p[0] - pos_start[0]) * ux + (p[1] - pos_start[1]) * uy;
    let neg_u0 = proj(neg_s);
    let (n_lo, n_hi) = if neg_same_dir {
        (neg_u0 + nf0, neg_u0 + nf1)
    } else {
        (neg_u0 + (neg_len - nf1), neg_u0 + (neg_len - nf0))
    };
    let mut u_lo = pf0.max(n_lo);
    let mut u_hi = pf1.min(n_hi);

    // Centerline origin at u = 0, midway between pos and neg.
    let center_origin = [
        pos_start[0] + nx * (0.5 * neg_v),
        pos_start[1] + ny * (0.5 * neg_v),
    ];
    let center_track = Track {
        start: crate::units::PointNm::from_mm_f64_rounded([
            center_origin[0] + ux * u_lo,
            center_origin[1] + uy * u_lo,
        ])?,
        end: crate::units::PointNm::from_mm_f64_rounded([
            center_origin[0] + ux * u_hi,
            center_origin[1] + uy * u_hi,
        ])?,
        width_nm: crate::units::Nm::from_mm_f64_rounded(pos_width + pitch)?,
        ..pos_t.clone()
    };
    if let Some(poly) = region {
        let Some((c0, c1)) = clip_span_to_region(&center_track, 0.0, u_hi - u_lo, poly) else {
            return Err(Error::Conflict(
                "Coupled pair segments do not pass through the target reserve region".into(),
            ));
        };
        let base = u_lo;
        u_lo = base + c0;
        u_hi = base + c1;
    }

    let span = u_hi - u_lo;
    let envelope_w = pos_width + pitch;
    let s_min = envelope_w + track_clearance(project).max(pos_width);
    let s = spacing
        .map(|v| v.max(s_min))
        .unwrap_or_else(|| (envelope_w + track_clearance(project).max(2.0 * pos_width)).max(s_min));
    let cap = amplitude.unwrap_or(3.0 * s);
    let margin = s.max(envelope_w);
    let room = span - 2.0 * margin;
    if room < 2.0 * s {
        return Err(Error::Conflict(
            "Coupled pair stretch is too short for a tandem meander".into(),
        ));
    }

    let rules = BoardRules::of(project);
    let to_board = |p: Point| -> Point {
        [
            center_origin[0] + ux * (u_lo + p[0]) + nx * p[1],
            center_origin[1] + uy * (u_lo + p[0]) + ny * p[1],
        ]
    };

    // Prefer even-wave symmetric Accordion (adds IDENTICAL length to both halves!),
    // then one-sided Trombone (Left / Right) if only one side has space.
    let candidates: [(ConstrainedStyle, f64, bool); 3] = [
        (ConstrainedStyle::Accordion, 1.0, true),
        (ConstrainedStyle::Trombone, 1.0, false),
        (ConstrainedStyle::Trombone, -1.0, false),
    ];

    let mut caps = vec![cap];
    while let Some(last) = caps.last().copied()
        && last * 0.75 >= (MIN_AMPLITUDE_MM + half_pitch)
        && caps.len() < 8
    {
        caps.push(last * 0.75);
    }

    for (style, side_sign, force_even) in candidates {
        let max_b = match style {
            ConstrainedStyle::Accordion => ((room / s).floor() as usize).min(MAX_BUMPS),
            ConstrainedStyle::Trombone => {
                (((room + s) / (2.0 * s)).floor() as usize).min(MAX_BUMPS)
            }
            ConstrainedStyle::Sawtooth => 0,
        };
        if max_b < if force_even { 2 } else { 1 } {
            continue;
        }
        for cur_cap in &caps {
            let max_even = if force_even {
                max_b - (max_b % 2)
            } else {
                max_b
            };
            if max_even == 0 {
                continue;
            }
            let Some((mut bumps, mut a)) =
                fewest_constrained(style, span, max_even, s, *cur_cap, want_mm)
            else {
                continue;
            };
            if force_even && bumps % 2 == 1 {
                bumps += 1;
                if bumps > max_even {
                    continue;
                }
                let Some(a_even) = solve_constrained(style, span, bumps, s, *cur_cap, want_mm)
                else {
                    continue;
                };
                a = a_even;
            }
            if a < MIN_AMPLITUDE_MM + half_pitch * 0.25 {
                continue;
            }
            let center_local = local_constrained(style, span, bumps, a, s, side_sign);
            let center_board: Vec<Point> = center_local.into_iter().map(to_board).collect();
            let mut pos_pts = offset_polyline(&center_board, pos_sign * half_pitch);
            let mut neg_pts = offset_polyline(&center_board, neg_sign * half_pitch);
            // Anchor exact ends so joints to neighboring tracks/pads remain exact.
            if pos_pts
                .first()
                .is_some_and(|&p| crate::geometry::distance(p, pos_start) > 1e-6)
            {
                pos_pts.insert(0, pos_start);
            } else if let Some(first) = pos_pts.first_mut() {
                *first = pos_start;
            }
            if pos_pts
                .last()
                .is_some_and(|&p| crate::geometry::distance(p, pos_end) > 1e-6)
            {
                pos_pts.push(pos_end);
            } else if let Some(last) = pos_pts.last_mut() {
                *last = pos_end;
            }
            if !neg_same_dir {
                neg_pts.reverse();
            }
            if neg_pts
                .first()
                .is_some_and(|&p| crate::geometry::distance(p, neg_start) > 1e-6)
            {
                neg_pts.insert(0, neg_start);
            } else if let Some(first) = neg_pts.first_mut() {
                *first = neg_start;
            }
            if neg_pts
                .last()
                .is_some_and(|&p| crate::geometry::distance(p, neg_end) > 1e-6)
            {
                neg_pts.push(neg_end);
            } else if let Some(last) = neg_pts.last_mut() {
                *last = neg_end;
            }

            if let Some(poly) = region
                && (!meander_stays_inside_region(pos_t, &pos_pts, poly)
                    || !meander_stays_inside_region(neg_t, &neg_pts, poly))
            {
                continue;
            }
            if check(project, obstacles, &rules, pos_t, &pos_pts).is_err()
                || check(project, obstacles, &rules, neg_t, &neg_pts).is_err()
            {
                continue;
            }

            let mut combined = edits(pos_t, &pos_pts);
            let neg_edits = edits(neg_t, &neg_pts);
            combined.replace.extend(neg_edits.replace);
            combined.add.extend(neg_edits.add);
            let added_pos = polyline_length(&pos_pts) - pos_len;
            let added_neg = polyline_length(&neg_pts) - neg_len;
            return Ok((combined, 0.5 * (added_pos + added_neg)));
        }
    }

    Err(Error::Conflict(format!(
        "No room for a coupled tandem meander adding {} mm",
        super::limits::mm(want_mm)
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::connectivity::keeps_joint;
    use crate::layout::{LayoutCommand, ViaRequest, apply};
    use crate::model::CopperLayer;

    type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    /// The demo's net 1.
    const NET: Id = 1;

    fn track(p: &mut Project, a: Point, b: Point) -> Fallible<Id> {
        apply(
            p,
            LayoutCommand::Route {
                request: RouteRequest {
                    net: NET,
                    start: a,
                    end: b,
                    width: 0.3,
                    layer: CopperLayer::Top,
                },
            },
        )?;
        Ok(p.tracks.last().map(|t| t.id).ok_or("no track")?)
    }

    fn via(p: &mut Project, at: Point) -> Fallible<Id> {
        apply(
            p,
            LayoutCommand::AddVia {
                via: ViaRequest::fixture(NET, at),
            },
        )?;
        Ok(p.vias.last().map(|v| v.id).ok_or("no via")?)
    }

    fn tune(p: &Project, track: Id) -> Result<MeanderPlan> {
        plan(
            p,
            &Obstacles::of(p),
            &CopperGraph::of(p),
            &TuneRequest {
                track,
                amount: TuneAmount::Add { mm: 1.0 },
                style: MeanderStyle::Trombone,
                amplitude: Some(1.0),
                spacing: None,
                side: None,
            },
        )
    }

    /// Whether every track and via of the net is in one island.
    fn joined(p: &Project) -> bool {
        let tracks: Vec<Id> = p
            .tracks
            .iter()
            .filter(|t| t.net == NET)
            .map(|t| t.id)
            .collect();
        let vias: Vec<Id> = p
            .vias
            .iter()
            .filter(|v| v.net == NET)
            .map(|v| v.id)
            .collect();
        CopperGraph::of(p).islands().iter().any(|i| {
            tracks.iter().all(|t| i.tracks.contains(t)) && vias.iter().all(|v| i.vias.contains(v))
        })
    }

    /// A via in mid-span of the tuned segment, at x = 30 on 20–40 mm. A
    /// meander over the whole segment is centred there and bumps over
    /// the via, which would leave it joined to nothing. The meander goes in
    /// a stretch between joints instead (30–40 mm here), with a
    /// straight lead through the via, and everything stays joined.
    #[test]
    fn a_meander_keeps_a_via_in_mid_span_joined() -> Fallible {
        let mut p = crate::Engine::demo()?.project().clone();
        let id = track(&mut p, [20.0, 20.0], [40.0, 20.0])?;
        let bare = tune(&p, id)?;
        let at = [30.0, 20.0];
        assert!(!keeps_joint(&bare.points, at), "{:?}", bare.points);
        via(&mut p, at)?;
        assert!(joined(&p));
        let planned = tune(&p, id)?;
        assert!(keeps_joint(&planned.points, at), "{:?}", planned.points);
        assert!((planned.added - 1.0).abs() < 1e-6);
        assert!(
            planned.points.iter().all(|q| q[0] >= at[0] || q[1] == 20.0),
            "the bumps are past the via: {:?}",
            planned.points
        );
        apply(
            &mut p,
            LayoutCommand::TuneLength {
                request: TuneRequest {
                    track: id,
                    amount: TuneAmount::Add { mm: 1.0 },
                    style: MeanderStyle::Trombone,
                    amplitude: Some(1.0),
                    spacing: None,
                    side: None,
                },
            },
        )?;
        assert!(joined(&p), "the via stays joined");
        Ok(())
    }

    /// A T in mid-span counts the same, and when the joints leave no
    /// stretch long enough the tuning is refused and names them.
    #[test]
    fn joints_too_close_together_refuse_the_meander() -> Fallible {
        let mut p = crate::Engine::demo()?.project().clone();
        let id = track(&mut p, [20.0, 20.0], [30.0, 20.0])?;
        assert!(tune(&p, id).is_ok());
        for x in [22.5, 25.0, 27.5] {
            track(&mut p, [x, 20.0], [x, 23.0])?;
        }
        let refused = tune(&p, id).err().ok_or("refused")?.to_string();
        assert!(
            refused.contains("2.5, 5, 7.5 mm") && refused.contains("tune between joints"),
            "{refused}"
        );
        Ok(())
    }

    #[test]
    fn the_meander_adds_exactly_the_solved_length() {
        for style in MeanderStyle::ALL {
            for want in [0.3, 1.0, 2.5, 7.0] {
                let length = 20.0;
                let s = 0.6;
                let (bumps, a) = (1..=30)
                    .find_map(|n| solve(style, length, n, s, 1.8, want).map(|a| (n, a)))
                    .unwrap_or_default();
                assert!(bumps > 0, "{style:?} {want}");
                let points = local(style, length, bumps, a, s, 1.0);
                let added = polyline_length(&points) - length;
                assert!((added - want).abs() < 1e-6, "{added} {want}");
                assert!(a <= 1.8 + 1e-12);
                // Every corner is 45° or 90° and every leg is long enough.
                for w in points.windows(2) {
                    assert!(crate::geometry::distance(w[0], w[1]) > 1e-6);
                    let angle = (w[1][1] - w[0][1]).atan2(w[1][0] - w[0][0]).to_degrees();
                    let rem = angle.rem_euclid(45.0);
                    assert!(rem < 1e-6 || 45.0 - rem < 1e-6, "{angle}");
                }
            }
        }
    }

    #[test]
    fn a_trombone_bumps_one_side_and_an_accordion_both() {
        let t = local(MeanderStyle::Trombone, 10.0, 2, 1.0, 1.0, -1.0);
        assert!(t.iter().all(|p| p[1] <= 1e-12));
        let a = local(MeanderStyle::Accordion, 10.0, 2, 1.0, 1.0, 1.0);
        assert!(a.iter().any(|p| p[1] > 0.5) && a.iter().any(|p| p[1] < -0.5));
    }

    /// Regression for H20: `meander::plan` must refuse candidates that enter a
    /// track keepout on the track's layer.
    #[test]
    fn meander_refuses_entering_track_keepout() -> Fallible {
        use crate::model::fill::{Keepout, KeepoutLayers, KeepoutRules};
        let mut p = crate::Engine::demo()?.project().clone();
        let id = track(&mut p, [20.0, 20.0], [30.0, 20.0])?;
        assert!(tune(&p, id).is_ok());
        // Put track keepouts tightly above and below the segment so neither side has room.
        for (kid, y0, y1) in [(9001, 20.3, 25.0), (9002, 15.0, 19.7)] {
            p.keepouts.push(Keepout {
                id: kid,
                name: format!("K{kid}"),
                outline: crate::library::FootprintKeepout::rect("", [19.0, y0], [31.0, y1]).outline,
                layers: KeepoutLayers::Only(vec![CopperLayer::Top]),
                forbid: KeepoutRules {
                    tracks: true,
                    vias: false,
                    pads: false,
                    fills: false,
                },
            });
        }
        assert!(
            tune(&p, id).is_err(),
            "meander must be refused when both sides enter track keepouts"
        );
        Ok(())
    }
}
