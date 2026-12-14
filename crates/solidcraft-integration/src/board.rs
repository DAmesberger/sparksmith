//! The board shape evaluator: [`SketchBoardEvaluator`] implements the
//! core's [`BoardShapeEvaluator`] on the same Solidcraft sketch machinery
//! as the footprint evaluator ([`crate::footprint`]): the canonical sketch
//! check, parameters in Solidcraft's expression language, bound
//! dimensions and the solver. It turns the solved sketch into the board's
//! outer outline, cutouts and slots, mounting holes and named edges, and
//! solves dimensioned parts against the solved board ([`parts`]).
//!
//! The outline is whatever closed region the drawn curves make
//! (Solidcraft's `find_drawn_profiles`): its outer loop is the outline and
//! each hole a cutout, unless a slot role names the hole's curves. Splines,
//! ellipses and conics reach the solved board fitted with lines and arcs
//! within `board.outline_fit` (Solidcraft's arc fitting), which is all that
//! fills, checks, fabrication output and the laminate read. Curves that do
//! not make one board (open ends from `loose_ends`, crossings, more than
//! one region) leave the last valid shape in place with a [`ShapeFault`].
//!
//! Corners are rounded by real sketch fillets ([`fillet`](SketchBoardEvaluator)):
//! the two lines are shortened to a tangent arc and the corner stays as
//! their virtual intersection (a point on both lines), so dimensions to it
//! keep holding and a named edge still runs corner to corner.

use crate::geom::prelude::*;
use sparksmith_core::diagnostics::FindingCode;
use std::collections::{BTreeMap, BTreeSet};
use std::f64::consts::TAU;

use crate::geom::Vec2;
use solidcraft_engine::sketch::{
    ConstraintKind, CurveKind, ENDPOINT_JOIN_TOL, MAX_SPLINE_POINTS, Sketch, determined_by,
    find_drawn_profiles, loose_ends,
};
use sparksmith_core::diagnostics::{Error, Finding, ObjectRef, Result};
use sparksmith_core::geometry::Point;
use sparksmith_core::layout::dimensions::{PartsRequest, PartsSolution};
use sparksmith_core::layout::limits;
use sparksmith_core::layout::outline::{
    BoardEvaluation, BoardShapeEvaluator, DrawnSlot, FATAL_PREFIX, Fillets, FixedEdit,
    FreeFormCurve, refuses,
};
use sparksmith_core::library::footprint_source::{
    DimValue, EvaluatorRef, Expr, FootprintParam, ParamName, ParamUnit, ParamValue, SketchBlob,
    SketchCurveId, SketchEdit, SketchOutcome, SketchPointId, SketchRef, SolveStatus, SolveSummary,
};
use sparksmith_core::library::{MAX_OUTLINE_SEGMENTS, Outline, Segment};
use sparksmith_core::model::board::{
    BoardSketch, CutoutKind, CutoutRole, EdgeName, NamedEdge, ParameterValue, RECT_EDGES,
    ShapeFault, ShapeFaultKind, SolvedBoard, SolvedCutout, SolvedEdge, SolvedMountingHole,
};
use sparksmith_core::model::dimension::FeatureGeometry;
use sparksmith_core::rules::OUTLINE_FIT_RANGE_MM;

use crate::geom::Seg2;

use crate::footprint::check::{self, MAX_COORD_MM};
use crate::footprint::evaluate::{fnv, q, solve};
use crate::footprint::params::{self, Values};
use crate::footprint::{ENGINE, Outcome, Problem, evaluator_ref, problem};

/// Two loop ends closer than this join, mm: where Solidcraft's profile
/// search joins them.
const JOIN_MM: f64 = ENDPOINT_JOIN_TOL;
/// Crossings or open ends one fault names at most.
const FAULT_POINTS: usize = 8;
/// Dimensions a refused redundant one is said to be set by, at most.
const DETERMINED_NAMED: usize = 3;

const OUTLINE: FindingCode = FindingCode::BoardShapeOutline;
const CURVE: FindingCode = FindingCode::BoardShapeCurve;
const HOLE: FindingCode = FindingCode::BoardShapeHole;
const EDGE: FindingCode = FindingCode::BoardShapeEdge;
const RANGE: FindingCode = FindingCode::BoardShapeRange;
const EDIT: FindingCode = FindingCode::BoardSketchEdit;

/// Solidcraft's sketch solver as Sparksmith's board shape evaluator.
/// Stateless; every call is pure in its inputs.
#[derive(Clone, Copy, Debug, Default)]
pub struct SketchBoardEvaluator;

fn sketch_error(e: impl std::fmt::Display) -> Problem {
    problem(EDIT, e.to_string())
}

fn mm(v: f64) -> Expr {
    Expr(crate::native::mm(v))
}

impl BoardShapeEvaluator for SketchBoardEvaluator {
    fn evaluator(&self) -> EvaluatorRef {
        evaluator_ref()
    }

    fn rectangle(&self, size: Point, outline_fit: f64) -> Result<BoardSketch> {
        let [w, h] = size;
        if !(w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0)
            || w > MAX_COORD_MM
            || h > MAX_COORD_MM
        {
            return Err(Error::Invalid(format!(
                "board.size: {w} × {h} mm is not a board size"
            )));
        }
        let mut sk = Sketch::new();
        let corners = [Vec2::new(w, 0.0), Vec2::new(w, h), Vec2::new(0.0, h)];
        let mut pts = vec![0];
        for c in corners {
            pts.push(sk.add_point(c, None).map_err(sketch_error)?);
        }
        let mut lines = Vec::new();
        for k in 0..4 {
            let (a, b) = (pts[k], pts[(k + 1) % 4]);
            lines.push(sk.add_line_pts(a, b, None).map_err(sketch_error)?);
        }
        let kinds = [
            (ConstraintKind::Horizontal { l: lines[0] }, None),
            (ConstraintKind::Vertical { l: lines[1] }, None),
            (ConstraintKind::Horizontal { l: lines[2] }, None),
            (ConstraintKind::Vertical { l: lines[3] }, None),
            (
                ConstraintKind::DistanceX {
                    p: 0,
                    q: pts[1],
                    value: w,
                },
                Some("width".to_owned()),
            ),
            (
                ConstraintKind::DistanceY {
                    p: pts[1],
                    q: pts[2],
                    value: h,
                },
                Some("height".to_owned()),
            ),
        ];
        for (kind, param) in kinds {
            sk.add_constraint(kind, param).map_err(sketch_error)?;
        }
        let ids: Vec<SketchCurveId> = lines
            .iter()
            .filter_map(|l| sk.curves.get(*l).map(|c| SketchCurveId(c.id.clone())))
            .collect();
        let param = |name: &str, v: f64, comment: &str| FootprintParam {
            name: ParamName(name.into()),
            expr: mm(v),
            unit: ParamUnit::Mm,
            comment: comment.into(),
        };
        let mut board = BoardSketch {
            evaluator: evaluator_ref(),
            sketch: SketchBlob(check::canonical(&sk)?),
            parameters: vec![
                param("width", w, "Board width"),
                param("height", h, "Board height"),
            ],
            cutouts: Vec::new(),
            holes: Vec::new(),
            edges: RECT_EDGES
                .iter()
                .zip(&ids)
                .map(|(name, curve)| NamedEdge {
                    name: EdgeName((*name).into()),
                    curve: curve.clone(),
                })
                .collect(),
            next_feature: 1,
            solve: SolveSummary::default(),
            solved: SolvedBoard::rectangle(sparksmith_core::units::PointNm::from_mm_f64_rounded(
                size,
            )?),
            current: true,
            outline_fit_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(outline_fit)?,
            fault: None,
            idle: Vec::new(),
        };
        let evaluation = self.evaluate(&board)?;
        if let Some(f) = evaluation.findings.iter().find(|f| refuses(&f.code)) {
            return Err(Error::Invalid(format!("{}: {}", f.code, f.message)));
        }
        board.solve = evaluation.solve;
        board.solved = evaluation
            .solved
            .ok_or_else(|| problem(OUTLINE, "the rectangle makes no outline"))?;
        if let Some(s) = evaluation.sketch_out {
            board.sketch = s;
        }
        Ok(board)
    }

    fn apply_sketch(&self, sketch: &SketchBlob, edit: &SketchEdit) -> Result<SketchOutcome> {
        let stored = check::check_board_sketch(&sketch.0)?;
        let edited = crate::footprint::edit::apply(&stored, edit)?;
        match edit {
            SketchEdit::AddDimension { .. } => not_set_already(&edited)?,
            SketchEdit::AddConstraint { .. } => {
                if let Some(added) = edited.constraints.last() {
                    holds_on_free_form(&edited, &added.kind)?;
                }
            }
            _ => {}
        }
        Ok(finish(&stored, &edited)?)
    }

    fn evaluate(&self, board: &BoardSketch) -> Result<BoardEvaluation> {
        if board.evaluator.engine != ENGINE {
            return Err(Error::Unsupported(format!(
                "board.evaluator: the board sketch was made with {}, this build has {ENGINE}",
                board.evaluator.engine
            )));
        }
        let stored = check::check_board_sketch(&board.sketch.0)?;
        Ok(match run(board, &stored) {
            Ok(evaluation) => evaluation,
            Err(p) => unsolved(p),
        })
    }

    fn fillet(
        &self,
        board: &BoardSketch,
        corners: &[SketchPointId],
        radius: &DimValue,
    ) -> Result<Fillets> {
        Ok(fillet(board, corners, radius)?)
    }

    fn slot(&self, board: &BoardSketch, a: Point, b: Point, width: &DimValue) -> Result<DrawnSlot> {
        Ok(slot(board, a, b, width)?)
    }

    fn add_curve(&self, board: &BoardSketch, curve: &FreeFormCurve) -> Result<SketchOutcome> {
        Ok(free_form(board, curve)?)
    }

    fn solve_parts(&self, request: &PartsRequest<'_>) -> Result<PartsSolution> {
        parts::solve(request)
    }

    fn trace_model(
        &self,
        request: &sparksmith_core::layout::dimensions::model::TraceRequest<'_>,
    ) -> Result<sparksmith_core::layout::dimensions::model::Traced> {
        model_refs::trace(request)
    }

    fn pick_model(
        &self,
        request: &sparksmith_core::layout::dimensions::model::PickRequest<'_>,
    ) -> Result<sparksmith_core::layout::dimensions::model::ModelPicked> {
        model_refs::pick(request)
    }

    fn model_faces(
        &self,
        request: &sparksmith_core::layout::dimensions::model::FacesRequest<'_>,
    ) -> Result<Vec<sparksmith_core::layout::dimensions::model::BodyFace>> {
        model_refs::faces(request)
    }

    fn fixed_geometry(
        &self,
        sketch: &SketchBlob,
        edit: &FixedEdit<'_>,
    ) -> Result<(SketchBlob, Option<SketchRef>)> {
        Ok(fixed_geometry(sketch, edit)?)
    }

    fn fixed_geometry_of(
        &self,
        sketch: &SketchBlob,
        owned: &SketchRef,
    ) -> Result<Option<(FeatureGeometry, Vec<SketchRef>)>> {
        Ok(fixed_geometry_of(sketch, owned)?)
    }
}

/// [`BoardShapeEvaluator::fixed_geometry_of`]: where an owned point or
/// line stands now, with the entities that hold it, or `None` when the
/// sketch no longer has it.
fn fixed_geometry_of(
    blob: &SketchBlob,
    owned: &SketchRef,
) -> Outcome<Option<(FeatureGeometry, Vec<SketchRef>)>> {
    let sk = check::check_board_sketch(&blob.0)?;
    let Ok(points) = owned_points(&sk, owned) else {
        return Ok(None);
    };
    let at = |i: usize| {
        sk.points.get(i).and_then(|p| {
            sparksmith_core::units::PointNm::from_mm_f64_rounded([p.pos.x, p.pos.y]).ok()
        })
    };
    let mut holders = vec![owned.clone()];
    if matches!(owned, SketchRef::Curve(_)) {
        holders.extend(
            points
                .iter()
                .filter_map(|&i| sk.points.get(i))
                .map(|p| SketchRef::Point(SketchPointId(p.id.clone()))),
        );
    }
    let geometry = match points.as_slice() {
        [p] => at(*p).map(|at| FeatureGeometry::Point { at }),
        [a, b] => at(*a)
            .zip(at(*b))
            .map(|(a, b)| FeatureGeometry::Line { a, b }),
        _ => None,
    };
    Ok(geometry.map(|g| (g, holders)))
}

/// A point of the sketch at `at`, board mm.
fn fixed_point(at: sparksmith_core::units::PointNm) -> Outcome<Vec2> {
    let at = at.to_mm_f64();
    if !at.iter().all(|v| v.is_finite() && v.abs() <= MAX_COORD_MM) {
        return Err(problem(EDIT, "fixed geometry leaves the coordinate range"));
    }
    Ok(Vec2::new(at[0], at[1]))
}

/// The points that hold an owned entity: a point, or a line's two ends.
fn owned_points(sk: &Sketch, owned: &SketchRef) -> Outcome<Vec<usize>> {
    match owned {
        SketchRef::Point(p) => {
            Ok(vec![sk.point_index(&p.0).ok_or_else(|| {
                problem(EDIT, format!("no sketch point `{}`", p.0))
            })?])
        }
        SketchRef::Curve(c) => {
            let i = sk
                .curve_index(&c.0)
                .ok_or_else(|| problem(EDIT, format!("no sketch curve `{}`", c.0)))?;
            match sk.curves.get(i).map(|c| &c.kind) {
                Some(CurveKind::Line { a, b }) => Ok(vec![*a, *b]),
                _ => Err(problem(EDIT, format!("`{}` is not a fixed line", c.0))),
            }
        }
        SketchRef::Constraint(k) => Err(problem(EDIT, format!("`{}` holds no geometry", k.0))),
    }
}

/// [`BoardShapeEvaluator::fixed_geometry`]: a fixed point, or a
/// construction line between two fixed points, owned outside the sketch.
fn fixed_geometry(
    blob: &SketchBlob,
    edit: &FixedEdit<'_>,
) -> Outcome<(SketchBlob, Option<SketchRef>)> {
    let stored = check::check_board_sketch(&blob.0)?;
    let mut sk = stored.clone();
    let mut made = None;
    match *edit {
        FixedEdit::Add { geometry } => match *geometry {
            FeatureGeometry::Point { at } => {
                let p = sk.add_point(fixed_point(at)?, None).map_err(sketch_error)?;
                let point = sk
                    .points
                    .get_mut(p)
                    .ok_or_else(|| problem(EDIT, "the point is gone"))?;
                point.fixed = true;
                made = Some(SketchRef::Point(SketchPointId(point.id.clone())));
            }
            FeatureGeometry::Line { a, b } => {
                let pa = sk.add_point(fixed_point(a)?, None).map_err(sketch_error)?;
                let pb = sk.add_point(fixed_point(b)?, None).map_err(sketch_error)?;
                for p in [pa, pb] {
                    if let Some(point) = sk.points.get_mut(p) {
                        point.fixed = true;
                    }
                }
                let l = sk.add_line_pts(pa, pb, None).map_err(sketch_error)?;
                let line = sk
                    .curves
                    .get_mut(l)
                    .ok_or_else(|| problem(EDIT, "the line is gone"))?;
                line.construction = true;
                made = Some(SketchRef::Curve(SketchCurveId(line.id.clone())));
            }
            _ => {
                return Err(problem(
                    EDIT,
                    "only a fixed point or a fixed line is held in the board sketch",
                ));
            }
        },
        FixedEdit::Move { owned, geometry } => {
            let points = owned_points(&sk, owned)?;
            let to: Vec<Vec2> = match (*geometry, points.len()) {
                (FeatureGeometry::Point { at }, 1) => vec![fixed_point(at)?],
                (FeatureGeometry::Line { a, b }, 2) => vec![fixed_point(a)?, fixed_point(b)?],
                _ => return Err(problem(EDIT, "the fixed geometry changed shape")),
            };
            for (p, at) in points.into_iter().zip(to) {
                if let Some(point) = sk.points.get_mut(p) {
                    point.pos = at;
                }
            }
        }
        FixedEdit::Remove { owned } => {
            let points = owned_points(&sk, owned)?;
            // By id: removing the line shifts the points after it.
            let ids: Vec<String> = points
                .iter()
                .filter_map(|&i| sk.points.get(i).map(|p| p.id.clone()))
                .collect();
            if let SketchRef::Curve(c) = owned
                && let Some(i) = sk.curve_index(&c.0)
            {
                sk.remove_curves(&[i]);
            }
            let points: Vec<usize> = ids.iter().filter_map(|id| sk.point_index(id)).collect();
            sk.remove_points(&points);
        }
    }
    let outcome = finish(&stored, &sk)?;
    Ok((outcome.sketch, made))
}

/// A failed solve: no outline of this solve, a fatal finding.
fn unsolved(p: Problem) -> BoardEvaluation {
    let status = if p.code == "footprint.solve_failed" {
        SolveStatus::OverConstrained
    } else {
        SolveStatus::Failed
    };
    let code = if p.code.starts_with(FATAL_PREFIX) {
        p.code
    } else {
        FindingCode::BoardShapeUnsolved
    };
    BoardEvaluation {
        solved: None,
        solve: SolveSummary {
            evaluator: evaluator_ref(),
            status,
            ..SolveSummary::default()
        },
        findings: vec![Finding::new(code, p.message, vec![ObjectRef::Board])],
        fault: None,
        idle: Vec::new(),
        sketch_out: None,
    }
}

/// One span of a loop, in loop order: a line or a counter-clockwise
/// (positive bulge) or clockwise arc.
#[derive(Clone, Debug)]
struct Piece {
    curve: String,
    a: Vec2,
    b: Vec2,
    bulge: f64,
}

impl Piece {
    fn reversed(&self) -> Self {
        Self {
            curve: self.curve.clone(),
            a: self.b,
            b: self.a,
            bulge: -self.bulge,
        }
    }
}

fn pos(sk: &Sketch, i: usize) -> Outcome<Vec2> {
    sk.point(i)
        .ok_or_else(|| problem(CURVE, "a curve names a missing point"))
}

/// A curve as loop pieces in its direction of travel: a line, an arc, a
/// circle as two half arcs, or a free-form curve fitted with lines and arcs
/// within `fit` mm.
fn pieces_of(sk: &Sketch, id: &str, fit: f64) -> Outcome<Vec<Piece>> {
    let index = sk
        .curve_index(id)
        .ok_or_else(|| problem(CURVE, format!("no sketch curve `{id}`")))?;
    let c = sk
        .curves
        .get(index)
        .ok_or_else(|| problem(CURVE, format!("no sketch curve `{id}`")))?;
    let piece = |a, b, bulge| Piece {
        curve: id.to_owned(),
        a,
        b,
        bulge,
    };
    Ok(match c.kind {
        CurveKind::Line { a, b } => vec![piece(pos(sk, a)?, pos(sk, b)?, 0.0)],
        CurveKind::Arc { c, a, b } => {
            let (pc, pa, pb) = (pos(sk, c)?, pos(sk, a)?, pos(sk, b)?);
            let sweep = ((pb - pc).angle() - (pa - pc).angle()).rem_euclid(TAU);
            if sweep < 1e-9 {
                return Err(problem(CURVE, format!("arc `{id}` has no sweep")));
            }
            vec![piece(pa, pb, (sweep / 4.0).tan())]
        }
        CurveKind::Circle { c, r } => {
            let pc = pos(sk, c)?;
            let (e, w) = (pc + Vec2::new(r, 0.0), pc - Vec2::new(r, 0.0));
            vec![piece(e, w, 1.0), piece(w, e, 1.0)]
        }
        _ => {
            let mut out = Vec::new();
            for seg in sk.exact_pieces(index) {
                let fitted = seg.fit_arcs(fit).ok_or_else(|| {
                    problem(
                        OUTLINE,
                        format!("curve `{id}` cannot be fitted with arcs within {fit} mm"),
                    )
                })?;
                for s in fitted {
                    out.push(fitted_piece(id, s)?);
                }
                if out.len() > MAX_OUTLINE_SEGMENTS {
                    return Err(problem(
                        OUTLINE,
                        format!(
                            "curve `{id}` needs more than {MAX_OUTLINE_SEGMENTS} arcs at a {fit} mm \
                             outline fit; loosen the board.outline_fit rule"
                        ),
                    ));
                }
            }
            if out.is_empty() {
                return Err(problem(CURVE, format!("curve `{id}` has no length")));
            }
            out
        }
    })
}

/// A fitted span as a loop piece.
fn fitted_piece(id: &str, s: Seg2) -> Outcome<Piece> {
    let bulge = match s {
        Seg2::Line { .. } => 0.0,
        Seg2::Arc { sweep, .. } => (sweep / 4.0).tan(),
        _ => return Err(problem(CURVE, format!("curve `{id}` was not fitted"))),
    };
    Ok(Piece {
        curve: id.to_owned(),
        a: s.start(),
        b: s.end(),
        bulge,
    })
}

/// The closed loop the curves form, joined end to end in any order and
/// direction. A closed curve (circle, ellipse, periodic spline) is a loop
/// by itself.
fn loop_of(sk: &Sketch, ids: &[String], what: &str, fit: f64) -> Outcome<Vec<Piece>> {
    let mut runs: Vec<Option<Vec<Piece>>> = Vec::new();
    for id in ids {
        let closed = sk
            .curve_index(id)
            .and_then(|c| sk.curves.get(c))
            .is_some_and(|c| c.kind.ends().is_none());
        let pieces = pieces_of(sk, id, fit)?;
        if closed {
            if ids.len() > 1 {
                return Err(problem(
                    OUTLINE,
                    format!("{what}: a closed curve is a loop by itself"),
                ));
            }
            return Ok(pieces);
        }
        runs.push(Some(pieces));
    }
    let mut rest = runs.into_iter();
    let mut out = rest
        .next()
        .flatten()
        .ok_or_else(|| problem(OUTLINE, format!("{what} has no curves")))?;
    let mut rest: Vec<Option<Vec<Piece>>> = rest.collect();
    let (Some(start), Some(mut at)) = (out.first().map(|p| p.a), out.last().map(|p| p.b)) else {
        return Err(problem(OUTLINE, format!("{what} has no curves")));
    };
    for _ in 0..rest.len() {
        let next = rest.iter_mut().find_map(|slot| {
            let run = slot.as_ref()?;
            let (a, b) = (run.first()?.a, run.last()?.b);
            let joined: Vec<Piece> = if a.dist(at) <= JOIN_MM {
                run.clone()
            } else if b.dist(at) <= JOIN_MM {
                run.iter().rev().map(Piece::reversed).collect()
            } else {
                return None;
            };
            *slot = None;
            Some(joined)
        });
        let next = next.ok_or_else(|| {
            problem(
                OUTLINE,
                format!(
                    "{what} is not one closed loop (it breaks at {:.4}, {:.4})",
                    at.x, at.y
                ),
            )
        })?;
        if let Some(last) = next.last() {
            at = last.b;
        }
        out.extend(next);
    }
    if at.dist(start) > JOIN_MM {
        return Err(problem(OUTLINE, format!("{what} does not close")));
    }
    Ok(out)
}

/// The curves of the one board region the drawn curves make: its outer
/// loop's and each hole's (sorted ids).
struct Region {
    outer: Vec<String>,
    holes: Vec<Vec<String>>,
}

/// A point as a message names it: `(12.5, 0)`, to the micrometre.
fn at_text(p: Vec2) -> String {
    let r = |v: f64| (v * 1000.0).round() / 1000.0 + 0.0;
    format!("({}, {})", r(p.x), r(p.y))
}

fn fault(kind: ShapeFaultKind, message: String, at: &[Vec2]) -> ShapeFault {
    ShapeFault {
        kind,
        message,
        at: at
            .iter()
            .take(FAULT_POINTS)
            .filter_map(|p| {
                sparksmith_core::units::PointNm::from_mm_f64_rounded([p.x + 0.0, p.y + 0.0]).ok()
            })
            .collect(),
    }
}

/// The open ends of the drawn curves (Solidcraft's `loose_ends`): ends
/// that touch no other curve, so no loop runs through them.
fn open_ends(sk: &Sketch) -> Option<ShapeFault> {
    let mut ends: Vec<Vec2> = Vec::new();
    for p in loose_ends(sk).open {
        if let Some(at) = sk.point(p)
            && !ends.iter().any(|e| e.dist(at) <= JOIN_MM)
        {
            ends.push(at);
        }
    }
    if ends.is_empty() {
        return None;
    }
    ends.sort_by(|a, b| a.x.total_cmp(&b.x).then(a.y.total_cmp(&b.y)));
    let named: Vec<String> = ends
        .iter()
        .take(FAULT_POINTS)
        .map(|p| at_text(*p))
        .collect();
    Some(fault(
        ShapeFaultKind::Open,
        format!(
            "The board outline is open: curve ends at {} touch nothing. Join them to close it.",
            named.join(", ")
        ),
        &ends,
    ))
}

/// Where the profile search cut curves apart: the corners of `profile`'s
/// loops that are no curve's end (a crossing, or a hole touching).
fn cuts(sk: &Sketch, profile: &solidcraft_engine::sketch::Profile) -> Vec<Vec2> {
    let ends: Vec<Vec2> = sk
        .curves
        .iter()
        .filter(|c| !c.construction)
        .filter_map(|c| c.kind.ends())
        .flat_map(|(a, b)| [sk.point(a), sk.point(b)])
        .flatten()
        .collect();
    let mut out: Vec<Vec2> = Vec::new();
    let loops = std::iter::once(&profile.region.outer).chain(profile.region.holes.iter());
    for corner in loops.flat_map(|l| l.segs.iter().map(|s| s.start())) {
        if !ends.iter().any(|e| e.dist(corner) <= JOIN_MM)
            && !out.iter().any(|o| o.dist(corner) <= JOIN_MM)
        {
            out.push(corner);
        }
        if out.len() >= FAULT_POINTS {
            break;
        }
    }
    out
}

/// The one region the drawn curves make: exactly one region (holes filled
/// by plain discs aside), its curves whole (nothing crosses or touches),
/// every hole inside it and apart from the others.
fn region(sk: &Sketch) -> std::result::Result<Region, ShapeFault> {
    let profiles = find_drawn_profiles(sk);
    if profiles.is_empty() {
        return Err(fault(
            ShapeFaultKind::Invalid,
            "The board's curves make no closed region; draw a closed outline.".into(),
            &[],
        ));
    }
    let mut whole = Vec::with_capacity(profiles.len());
    for p in &profiles {
        let Some(boundaries) = p.whole_curve_boundaries() else {
            let at = cuts(sk, p);
            let named: Vec<String> = at.iter().map(|p| at_text(*p)).collect();
            let place = if named.is_empty() {
                String::new()
            } else {
                format!(" at {}", named.join(", "))
            };
            return Err(fault(
                ShapeFaultKind::Invalid,
                format!(
                    "The board's curves cross or touch{place}: the outline may not cross \
                     itself, and a cutout lies inside it apart from the others."
                ),
                &at,
            ));
        };
        whole.push(boundaries);
    }
    let set = |ids: &[String]| ids.iter().cloned().collect::<BTreeSet<String>>();
    let holes: Vec<BTreeSet<String>> = whole
        .iter()
        .flat_map(|(_, h)| h.iter().map(|h| set(h)))
        .collect();
    let main: Vec<usize> = (0..whole.len())
        .filter(|i| whole.get(*i).is_some_and(|(o, _)| !holes.contains(&set(o))))
        .collect();
    let [m] = main.as_slice() else {
        return Err(fault(
            ShapeFaultKind::Invalid,
            format!(
                "The board's curves make {} separate regions; a board is one.",
                main.len()
            ),
            &[],
        ));
    };
    let (outer, outer_holes) = whole
        .get(*m)
        .cloned()
        .ok_or_else(|| fault(ShapeFaultKind::Invalid, "No board region.".into(), &[]))?;
    let mine: Vec<BTreeSet<String>> = outer_holes.iter().map(|h| set(h)).collect();
    for (i, (o, h)) in whole.iter().enumerate() {
        if i != *m && (!h.is_empty() || !mine.contains(&set(o))) {
            return Err(fault(
                ShapeFaultKind::Invalid,
                "A region lies inside a cutout; a board is one piece.".into(),
                &[],
            ));
        }
    }
    Ok(Region {
        outer,
        holes: outer_holes,
    })
}

/// Twice the signed area of a loop (positive counter-clockwise), arcs
/// included.
fn area2(pieces: &[Piece]) -> f64 {
    pieces
        .iter()
        .map(|p| {
            let chord = p.a.cross(p.b);
            let segment = if p.bulge == 0.0 {
                0.0
            } else {
                let theta = 4.0 * p.bulge.atan();
                let c = p.a.dist(p.b);
                let r = c / (2.0 * (theta / 2.0).sin().abs());
                r * r * (theta.abs() - theta.abs().sin()) * theta.signum()
            };
            chord + segment
        })
        .sum()
}

/// The loop counter-clockwise (`ccw`) or clockwise.
fn oriented(pieces: Vec<Piece>, ccw: bool) -> Vec<Piece> {
    if (area2(&pieces) > 0.0) == ccw {
        pieces
    } else {
        pieces.iter().rev().map(Piece::reversed).collect()
    }
}

fn qv(v: Vec2) -> Outcome<sparksmith_core::units::PointNm> {
    let x = q(v.x)?;
    let y = q(v.y)?;
    sparksmith_core::units::PointNm::from_mm_f64_rounded([x, y])
        .map_err(|e| problem(RANGE, e.to_string()))
}

fn qnm(v: f64) -> Outcome<sparksmith_core::units::Nm> {
    let v = q(v)?;
    sparksmith_core::units::Nm::from_mm_f64_rounded(v).map_err(|e| problem(RANGE, e.to_string()))
}

fn outline_of(pieces: &[Piece]) -> Outcome<Outline> {
    let first = pieces
        .first()
        .ok_or_else(|| problem(OUTLINE, "an empty loop"))?;
    let start = qv(first.a)?;
    let mut segments = Vec::with_capacity(pieces.len());
    let mut from = start;
    for (k, p) in pieces.iter().enumerate() {
        // The last span ends exactly where the loop started.
        let to = if k + 1 == pieces.len() {
            start
        } else {
            qv(p.b)?
        };
        segments.push(if p.bulge == 0.0 {
            Segment::Line { to }
        } else {
            let arc = sparksmith_core::units::ArcNm::from_bulge_mm(
                from.to_mm_f64(),
                to.to_mm_f64(),
                p.bulge,
            )
            .map_err(|e| problem(OUTLINE, e.to_string()))?;
            Segment::Arc(arc)
        });
        from = to;
    }
    if segments.len() > sparksmith_core::library::MAX_OUTLINE_SEGMENTS {
        return Err(problem(OUTLINE, "a loop has too many curves"));
    }
    Ok(Outline { start, segments })
}

/// Lines each point is held on (`PointOnCurve`), for virtual corners.
fn held_on(sk: &Sketch) -> BTreeMap<usize, BTreeSet<usize>> {
    let mut out: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    for k in &sk.constraints {
        if let ConstraintKind::PointOnCurve { p, c } = k.kind
            && matches!(
                sk.curves.get(c).map(|c| &c.kind),
                Some(CurveKind::Line { .. })
            )
        {
            out.entry(p).or_default().insert(c);
        }
    }
    out
}

/// A straight named edge reaches out to the virtual corners on its line
/// (a filleted corner's intersection), so it still runs corner to corner.
fn extended(
    sk: &Sketch,
    curve: usize,
    piece: &Piece,
    held: &BTreeMap<usize, BTreeSet<usize>>,
) -> (Vec2, Vec2) {
    let (a, b) = (piece.a, piece.b);
    let Some(u) = (b - a).normalized() else {
        return (a, b);
    };
    let len = a.dist(b);
    let used: BTreeSet<usize> = sk.curves.iter().flat_map(|c| c.kind.point_ids()).collect();
    let (mut lo, mut hi) = (0.0_f64, len);
    for (p, lines) in held {
        if !lines.contains(&curve) || lines.len() < 2 || used.contains(p) {
            continue;
        }
        let Some(at) = sk.point(*p) else {
            continue;
        };
        let t = (at - a).dot(u);
        if t < 0.0 && (lo == 0.0 || t > lo) {
            lo = t;
        } else if t > len && (hi == len || t < hi) {
            hi = t;
        }
    }
    (a + u * lo, a + u * hi)
}

fn run(board: &BoardSketch, stored: &Sketch) -> Outcome<BoardEvaluation> {
    let unread = |why: String| {
        problem(
            FindingCode::BoardShapeUnsolved,
            format!("board parameters: {why}"),
        )
    };
    let values = params::evaluate(&board.parameters, &[]).map_err(|p| unread(p.message))?;
    let evaluated = solved_values(board, &values).map_err(unread)?;
    let outline_fit_mm = board.outline_fit_nm.to_mm_f64();
    if !OUTLINE_FIT_RANGE_MM.contains(&outline_fit_mm) {
        return Err(problem(
            RANGE,
            format!("an outline fit of {outline_fit_mm} mm is out of range"),
        ));
    }
    let (sk, dof) = solve(stored, &values)?;
    if sk
        .points
        .iter()
        .any(|p| p.pos.x.abs() > MAX_COORD_MM || p.pos.y.abs() > MAX_COORD_MM)
    {
        return Err(problem(
            RANGE,
            "the solved sketch leaves the coordinate range",
        ));
    }
    // Curves that are not one board give no solve; open ends are named even
    // when the closed curves make a board. With the outline open, a cutout of
    // the board is the one region left: that is no board either.
    let mut cutout_alone = false;
    let shaped = match region(&sk) {
        Ok(region) => {
            cutout_alone = board.cutouts.iter().any(|role| {
                let mut outer = region.outer.iter();
                outer.all(|c| role.curves.iter().any(|k| k.0 == *c))
            });
            shape(board, &sk, &values, evaluated, &region)?
        }
        Err(fault) => Err(fault),
    };
    let (solved, fault) = match shaped {
        Ok(solved) => {
            let open = open_ends(&sk);
            let board_open = cutout_alone && open.is_some();
            ((!board_open).then_some(solved), open)
        }
        Err(fault) => (None, Some(open_ends(&sk).unwrap_or(fault))),
    };
    let idle = if fault.is_none() {
        idle(board, &sk)
    } else {
        Vec::new()
    };
    let bytes = serde_json::to_vec(solved.as_ref().unwrap_or(&board.solved))
        .map_err(|e| problem(FindingCode::BoardInternal, e.to_string()))?;
    let dof = u32::try_from(dof).unwrap_or(u32::MAX);
    Ok(BoardEvaluation {
        solved,
        solve: SolveSummary {
            evaluator: evaluator_ref(),
            status: if dof > 0 {
                SolveStatus::UnderConstrained
            } else {
                SolveStatus::Solved
            },
            dof,
            result_hash: format!("{:016x}", fnv(&bytes)),
        },
        findings: Vec::new(),
        fault,
        sketch_out: Some(SketchBlob(check::canonical(&sk)?)),
        idle,
    })
}

/// Each parameter's value, to the nanometre as the solved points are; or
/// why one has none, naming it.
fn solved_values(
    board: &BoardSketch,
    values: &Values,
) -> std::result::Result<Vec<ParameterValue>, String> {
    board
        .parameters
        .iter()
        .map(|p| {
            let rounded =
                |v: f64| q(v).map_err(|_| format!("`{}` = {v} is out of range", p.name.0));
            let value = match values
                .of(p)
                .map_err(|why| format!("`{}`: {why}", p.name.0))?
            {
                ParamValue::Length(mm) => ParamValue::Length(rounded(mm)?),
                ParamValue::Angle(deg) => ParamValue::Angle(rounded(deg)?),
                count => count,
            };
            Ok(ParameterValue {
                name: p.name.clone(),
                value,
            })
        })
        .collect()
}

/// The board parameters that drive a sketch dimension but move no outline
/// curve or mounting hole: each, nudged by 1 %, re-solved from `sk` (the
/// solved sketch) by the same solve; one whose nudge moves no point or
/// radius of a drawn curve and no hole centre drives nothing of the board.
/// A nudge that does not evaluate or solve is not reported.
fn idle(board: &BoardSketch, sk: &Sketch) -> Vec<ParamName> {
    /// Moves smaller than this are the solver's, not the nudge's, mm.
    const STILL_MM: f64 = 1e-6;
    let mut used: BTreeSet<usize> = board
        .holes
        .iter()
        .filter_map(|h| sk.point_index(&h.center.0))
        .collect();
    let radius = |k: &CurveKind| match k {
        CurveKind::Circle { r, .. } | CurveKind::Ellipse { r, .. } => *r,
        _ => 0.0,
    };
    for c in sk.curves.iter().filter(|c| !c.construction) {
        used.extend(c.kind.point_ids());
    }
    let moves = |b: &Sketch| -> bool {
        used.iter().any(|&p| {
            sk.point(p)
                .zip(b.point(p))
                .is_none_or(|(pa, pb)| pa.dist(pb) > STILL_MM)
        }) || sk
            .curves
            .iter()
            .zip(&b.curves)
            .any(|(ca, cb)| (radius(&ca.kind) - radius(&cb.kind)).abs() > STILL_MM)
    };
    let driving = sk.driving_values();
    let mut out = Vec::new();
    for (k, p) in board.parameters.iter().enumerate() {
        if p.unit == ParamUnit::Count {
            continue;
        }
        let mut nudged = board.parameters.clone();
        if let Some(n) = nudged.get_mut(k) {
            n.expr = Expr(format!("({}) * 1.01", p.expr.0));
        }
        let Ok(values) = params::evaluate(&nudged, &[]) else {
            continue;
        };
        let mut applied = sk.clone();
        if crate::footprint::evaluate::apply_values(&mut applied, &values).is_err()
            || applied.driving_values() == driving
        {
            continue;
        }
        if let Ok((moved, _)) = solve(sk, &values)
            && !moves(&moved)
        {
            out.push(p.name.clone());
        }
    }
    out
}

/// The solved board of a valid region: the outline counter-clockwise, its
/// holes as cutouts (or the slots their roles make them), the mounting
/// holes, the named edges and the parameter values. A slot role whose
/// curves no longer bound one hole is a fault.
fn shape(
    board: &BoardSketch,
    sk: &Sketch,
    values: &Values,
    evaluated: Vec<ParameterValue>,
    region: &Region,
) -> Outcome<std::result::Result<SolvedBoard, ShapeFault>> {
    let fit = board.outline_fit_nm.to_mm_f64();
    let outer = oriented(loop_of(sk, &region.outer, "the board outline", fit)?, true);
    let outer_outline = outline_of(&outer)?;
    // Edge orientation: material on the left. The outer loop runs
    // counter-clockwise, cutouts clockwise.
    let mut loops: BTreeMap<String, Piece> = BTreeMap::new();
    for p in &outer {
        loops.insert(p.curve.clone(), p.clone());
    }
    let mut cutouts = Vec::new();
    // Each hole keeps the role (and with it the stable id) of its curves:
    // the role with exactly its curves, else one sharing a curve with it
    // (the loop gained or lost a curve). One role per hole.
    let sets: Vec<BTreeSet<&String>> = region.holes.iter().map(|h| h.iter().collect()).collect();
    let mut roles: Vec<Option<&CutoutRole>> = vec![None; sets.len()];
    let mut matched = BTreeSet::new();
    for (k, curves) in sets.iter().enumerate() {
        if let Some(r) = board.cutouts.iter().find(|r| {
            !matched.contains(&r.id)
                && r.curves.iter().map(|c| &c.0).collect::<BTreeSet<_>>() == *curves
        }) {
            matched.insert(r.id);
            roles[k] = Some(r);
        }
    }
    for (k, curves) in sets.iter().enumerate() {
        if roles[k].is_some() {
            continue;
        }
        if let Some(r) = board
            .cutouts
            .iter()
            .find(|r| !matched.contains(&r.id) && r.curves.iter().any(|c| curves.contains(&c.0)))
        {
            matched.insert(r.id);
            roles[k] = Some(r);
        }
    }
    for (k, hole) in region.holes.iter().enumerate() {
        let role = roles.get(k).copied().flatten();
        let what = format!("cutout {}", k + 1);
        let pieces = oriented(loop_of(sk, hole, &what, fit)?, true);
        let outline = outline_of(&pieces)?;
        for p in pieces.iter().rev() {
            loops.insert(p.curve.clone(), p.reversed());
        }
        cutouts.push(SolvedCutout {
            id: role.map(|r| r.id),
            kind: role.map_or(CutoutKind::Cutout, |r| r.kind),
            outline,
            curves: pieces
                .iter()
                .map(|p| SketchCurveId(p.curve.clone()))
                .collect(),
        });
    }
    // A plain cutout's role whose loop is gone goes with it; a slot's is a
    // fault.
    if let Some(lost) = board
        .cutouts
        .iter()
        .find(|r| !matched.contains(&r.id) && r.kind != CutoutKind::Cutout)
    {
        return Ok(Err(fault(
            ShapeFaultKind::Invalid,
            format!(
                "Slot {}'s curves no longer bound one hole of the board; redraw it or make it a \
                 cutout.",
                lost.id.0
            ),
            &[],
        )));
    }
    let mut holes = Vec::new();
    for h in &board.holes {
        let what = format!("mounting hole {}", h.id.0);
        let at = sk
            .point_index(&h.center.0)
            .and_then(|i| sk.point(i))
            .ok_or_else(|| problem(HOLE, format!("{what}: no sketch point `{}`", h.center.0)))?;
        let drill = values
            .positive(&h.drill.0)
            .map_err(|p| problem(HOLE, format!("{what}: {}", p.message)))?;
        let pad = h
            .pad_diameter
            .as_ref()
            .map(|e| values.positive(&e.0))
            .transpose()
            .map_err(|p| problem(HOLE, format!("{what}: {}", p.message)))?;
        if pad.is_some_and(|d| d <= drill) {
            return Err(problem(
                HOLE,
                format!("{what}: the copper ring must be wider than the drill"),
            ));
        }
        if !h.plated && pad.is_some() {
            return Err(problem(
                HOLE,
                format!("{what}: only a plated hole has a copper ring"),
            ));
        }
        holes.push(SolvedMountingHole {
            id: h.id,
            at: qv(at)?,
            drill_nm: qnm(drill)?,
            plated: h.plated,
            pad_diameter_nm: pad.map(qnm).transpose()?,
        });
    }
    let held = held_on(sk);
    let mut edges = Vec::new();
    for e in &board.edges {
        let what = format!("edge `{}`", e.name.0);
        let index = sk
            .curve_index(&e.curve.0)
            .ok_or_else(|| problem(EDGE, format!("{what}: no sketch curve `{}`", e.curve.0)))?;
        let mut drawn = pieces_of(sk, &e.curve.0, fit)?;
        let straight_or_arc = matches!(
            sk.curves.get(index).map(|c| &c.kind),
            Some(CurveKind::Line { .. } | CurveKind::Arc { .. })
        );
        if drawn.len() != 1 || !straight_or_arc {
            return Err(problem(
                EDGE,
                format!("{what}: a named edge is a line or an arc"),
            ));
        }
        let piece = match loops.get(&e.curve.0) {
            Some(p) => p.clone(),
            None => drawn.remove(0),
        };
        let (a, b) = if piece.bulge == 0.0 {
            extended(sk, index, &piece, &held)
        } else {
            (piece.a, piece.b)
        };
        let a_nm = qv(a)?;
        let b_nm = qv(b)?;
        let arc = if piece.bulge == 0.0 {
            None
        } else {
            Some(
                sparksmith_core::units::ArcNm::from_bulge_mm(
                    a_nm.to_mm_f64(),
                    b_nm.to_mm_f64(),
                    piece.bulge,
                )
                .map_err(|e| problem(EDGE, e.to_string()))?,
            )
        };
        edges.push(SolvedEdge {
            name: e.name.clone(),
            a: a_nm,
            b: b_nm,
            arc,
        });
    }
    Ok(Ok(SolvedBoard {
        outer: outer_outline,
        outer_curves: outer
            .iter()
            .map(|p| SketchCurveId(p.curve.clone()))
            .collect(),
        cutouts,
        holes,
        edges,
        values: evaluated,
    }))
}

/// A dimension value: the number (mm) and the parameter it binds.
fn dim(values: &Values, value: &DimValue) -> Outcome<(f64, Option<String>)> {
    let (v, param) = match value {
        DimValue::Fixed(v) => (*v, None),
        DimValue::Param(name) => (values.positive(&name.0)?, Some(name.0.clone())),
        DimValue::Expr(_) => {
            return Err(problem(
                EDIT,
                "a board sketch dimension takes a number or a board parameter",
            ));
        }
    };
    if !(v.is_finite() && v > 0.0 && v <= MAX_COORD_MM) {
        return Err(problem(EDIT, format!("{v} mm is not a positive size")));
    }
    Ok((v, param))
}

/// What already determines the constraint at `index`, for a message: the
/// dimensions and, apart, the kinds of the geometric constraints. `None` when
/// it removes a degree of freedom.
fn set_by(sk: &Sketch, index: usize) -> Option<(Vec<String>, Vec<String>)> {
    let by = determined_by(sk, index);
    if by.is_empty() {
        return None;
    }
    let (mut dimensions, mut kinds) = (Vec::new(), Vec::new());
    for k in by.iter().filter_map(|i| sk.constraints.get(*i)) {
        let (list, name) = match (k.kind.value(), &k.param) {
            (None, _) => (&mut kinds, k.kind.name().to_owned()),
            (Some(_), Some(p)) => (&mut dimensions, format!("‘{p}’")),
            (Some(v), None) if k.kind.is_angle() => (
                &mut dimensions,
                format!("the {}° angle", limits::mm(v.to_degrees())),
            ),
            (Some(v), None) => (
                &mut dimensions,
                format!("the {} mm dimension", limits::mm(v)),
            ),
        };
        if !list.contains(&name) {
            list.push(name);
        }
    }
    Some((dimensions, kinds))
}

/// `names`, at most [`DETERMINED_NAMED`] of them.
fn listed(names: &[String]) -> String {
    let shown: Vec<&str> = names
        .iter()
        .take(DETERMINED_NAMED)
        .map(String::as_str)
        .collect();
    match names.len().saturating_sub(DETERMINED_NAMED) {
        0 => shown.join(", "),
        n => format!("{} and {n} more", shown.join(", ")),
    }
}

/// Refuses the dimension just added (the last constraint) when other
/// constraints already determine it: it would remove no freedom, which
/// Solidcraft's Dimension command calls over-constraining (there it can
/// become a driven dimension; a board sketch has none).
fn not_set_already(sk: &Sketch) -> Result<()> {
    let last = sk.constraints.len().checked_sub(1);
    let Some((names, _)) = last.and_then(|last| set_by(sk, last)) else {
        return Ok(());
    };
    let what = match names.as_slice() {
        [] => "this is already set by the sketch's constraints; it needs no dimension".into(),
        [one] => format!("{one} already sets this; edit that instead of adding a dimension"),
        _ => format!(
            "{} already set this; edit those instead of adding a dimension",
            listed(&names)
        ),
    };
    Err(Error::Conflict(format!(
        "board.dimension_redundant: {what}"
    )))
}

/// Refuses the last constraint of `sketch` when others already determine it,
/// naming them: what the window's Constrain tools ask before they add one. A
/// geometric constraint sent as a `board.edit` follows Solidcraft's rule (one
/// that holds is kept, one that does not is refused by the solve).
pub fn refuse_redundant_constraint(sketch: &SketchBlob) -> Result<()> {
    let sk = check::check_board_sketch(&sketch.0)?;
    let last = sk.constraints.len().checked_sub(1);
    let Some((mut names, kinds)) = last.and_then(|last| set_by(&sk, last)) else {
        return Ok(());
    };
    names.extend(kinds);
    let verb = if names.len() == 1 { "sets" } else { "set" };
    Err(Error::Conflict(format!(
        "board.constraint_redundant: {} already {verb} this; it would hold nothing more",
        listed(&names)
    )))
}

/// Refuses a constraint on a free-form curve that Solidcraft's solver takes but
/// that says nothing: a point of the curve itself put on it, and Equal, which
/// compares lengths or radii.
fn holds_on_free_form(sk: &Sketch, kind: &ConstraintKind) -> Result<()> {
    let refuse = |what: &str| Err(Error::Invalid(format!("board.constraint: {what}")));
    let curve = |i: usize| sk.curves.get(i).map(|c| &c.kind);
    let free = |i: usize| {
        matches!(
            curve(i),
            Some(CurveKind::Spline { .. } | CurveKind::Ellipse { .. } | CurveKind::Conic { .. })
        )
    };
    match *kind {
        ConstraintKind::PointOnCurve { p, c } if free(c) => {
            if curve(c).is_some_and(|k| k.point_ids().contains(&p)) {
                return refuse("that point is one of the curve's own");
            }
        }
        ConstraintKind::Equal { a, b } if free(a) || free(b) => {
            return refuse("equal needs two lines, or two circles or arcs");
        }
        _ => {}
    }
    Ok(())
}

fn finish(stored: &Sketch, sk: &Sketch) -> Outcome<SketchOutcome> {
    let json = check::canonical(sk)?;
    check::check_board_sketch(&json)?;
    Ok(crate::footprint::edit::diff(stored, sk, json))
}

/// The two drawn lines that end at point `p`.
fn corner_lines(sk: &Sketch, p: usize) -> Vec<usize> {
    sk.curves
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            !c.construction && matches!(c.kind, CurveKind::Line { a, b } if a == p || b == p)
        })
        .map(|(i, _)| i)
        .collect()
}

fn other_end(sk: &Sketch, line: usize, p: usize) -> Outcome<usize> {
    match sk.curves.get(line).map(|c| &c.kind) {
        Some(CurveKind::Line { a, b }) => Ok(if *a == p { *b } else { *a }),
        _ => Err(problem(EDIT, "a corner line is gone")),
    }
}

fn fillet(board: &BoardSketch, corners: &[SketchPointId], radius: &DimValue) -> Outcome<Fillets> {
    let stored = check::check_board_sketch(&board.sketch.0)?;
    let values = params::evaluate(&board.parameters, &[])?;
    let (r, param) = dim(&values, radius)?;
    let mut sk = stored.clone();
    let mut at: Vec<usize> = Vec::new();
    if corners.is_empty() {
        // Every point where two lines of the outline meet.
        let outline: BTreeSet<usize> = board
            .solved
            .outer_curves
            .iter()
            .filter_map(|c| sk.curve_index(&c.0))
            .collect();
        let mut ends: BTreeMap<usize, usize> = BTreeMap::new();
        for c in &outline {
            if let Some(CurveKind::Line { a, b }) = sk.curves.get(*c).map(|c| &c.kind) {
                *ends.entry(*a).or_default() += 1;
                *ends.entry(*b).or_default() += 1;
            }
        }
        at.extend(ends.into_iter().filter(|(_, n)| *n == 2).map(|(p, _)| p));
        if at.is_empty() {
            return Err(problem(
                EDIT,
                "the outline has no corner where two lines meet",
            ));
        }
    } else {
        for c in corners {
            at.push(
                sk.point_index(&c.0)
                    .ok_or_else(|| problem(EDIT, format!("no sketch point `{}`", c.0)))?,
            );
        }
    }
    let mut arcs = Vec::new();
    for p in at {
        let lines = corner_lines(&sk, p);
        let [l1, l2] = lines.as_slice() else {
            return Err(problem(
                EDIT,
                format!(
                    "point `{}` is not a corner where exactly two lines meet",
                    sk.points.get(p).map_or("?", |q| q.id.as_str())
                ),
            ));
        };
        let (l1, l2) = (*l1, *l2);
        let corner = pos(&sk, p)?;
        let (e1, e2) = (other_end(&sk, l1, p)?, other_end(&sk, l2, p)?);
        let (a, b) = (pos(&sk, e1)?, pos(&sk, e2)?);
        let (Some(u1), Some(u2)) = ((a - corner).normalized(), (b - corner).normalized()) else {
            return Err(problem(EDIT, "a corner line has no length"));
        };
        let phi = u1.dot(u2).clamp(-1.0, 1.0).acos();
        if !(1e-6..std::f64::consts::PI - 1e-6).contains(&phi) {
            return Err(problem(EDIT, "the lines at the corner are parallel"));
        }
        let d = r / (phi / 2.0).tan();
        if d >= corner.dist(a) - 1e-6 || d >= corner.dist(b) - 1e-6 {
            return Err(problem(
                EDIT,
                format!("a {r} mm fillet does not fit the lines at the corner"),
            ));
        }
        let (t1, t2) = (corner + u1 * d, corner + u2 * d);
        let bis = (u1 + u2)
            .normalized()
            .ok_or_else(|| problem(EDIT, "the corner has no bisector"))?;
        let centre = corner + bis * (r / (phi / 2.0).sin());
        let pt1 = sk.add_point(t1, None).map_err(sketch_error)?;
        let pt2 = sk.add_point(t2, None).map_err(sketch_error)?;
        let pc = sk.add_point(centre, None).map_err(sketch_error)?;
        for (line, t) in [(l1, pt1), (l2, pt2)] {
            if let Some(CurveKind::Line { a, b }) = sk.curves.get_mut(line).map(|c| &mut c.kind) {
                if *a == p {
                    *a = t;
                } else {
                    *b = t;
                }
            }
        }
        // Counter-clockwise about the centre, the short way round.
        let (s, e) = if (t1 - centre).cross(t2 - centre) > 0.0 {
            (pt1, pt2)
        } else {
            (pt2, pt1)
        };
        let (ps, pe) = (pos(&sk, s)?, pos(&sk, e)?);
        let arc = sk
            .add_arc(centre, ps, pe, [Some(pc), Some(s), Some(e)], None)
            .map_err(sketch_error)?;
        let kinds = [
            (ConstraintKind::PointOnCurve { p, c: l1 }, None),
            (ConstraintKind::PointOnCurve { p, c: l2 }, None),
            (ConstraintKind::Tangent { a: l1, b: arc }, None),
            (ConstraintKind::Tangent { a: l2, b: arc }, None),
            (ConstraintKind::Radius { c: arc, value: r }, param.clone()),
        ];
        for (kind, param) in kinds {
            sk.add_constraint(kind, param).map_err(sketch_error)?;
        }
        let id = |c: usize| {
            sk.curves
                .get(c)
                .map(|c| SketchCurveId(c.id.clone()))
                .ok_or_else(|| problem(EDIT, "a fillet curve is gone"))
        };
        arcs.push((id(arc)?, id(l1)?));
    }
    Ok(Fillets {
        outcome: finish(&stored, &sk)?,
        arcs,
    })
}

fn slot(board: &BoardSketch, a: Point, b: Point, width: &DimValue) -> Outcome<DrawnSlot> {
    let stored = check::check_board_sketch(&board.sketch.0)?;
    let values = params::evaluate(&board.parameters, &[])?;
    let (w, param) = dim(&values, width)?;
    let (a, b) = (
        crate::footprint::edit::vec2(a)?,
        crate::footprint::edit::vec2(b)?,
    );
    let u = (b - a)
        .normalized()
        .ok_or_else(|| problem(EDIT, "a slot needs two different cap centres"))?;
    let n = u.perp() * (w / 2.0);
    let mut sk = stored.clone();
    let add = |sk: &mut Sketch, v: Vec2| sk.add_point(v, None).map_err(sketch_error);
    let (ca, cb) = (add(&mut sk, a)?, add(&mut sk, b)?);
    let (t1, t2, t3, t4) = (
        add(&mut sk, a - n)?,
        add(&mut sk, b - n)?,
        add(&mut sk, b + n)?,
        add(&mut sk, a + n)?,
    );
    let lower = sk.add_line_pts(t1, t2, None).map_err(sketch_error)?;
    let arc_b = sk
        .add_arc(b, b - n, b + n, [Some(cb), Some(t2), Some(t3)], None)
        .map_err(sketch_error)?;
    let upper = sk.add_line_pts(t3, t4, None).map_err(sketch_error)?;
    let arc_a = sk
        .add_arc(a, a + n, a - n, [Some(ca), Some(t4), Some(t1)], None)
        .map_err(sketch_error)?;
    let mut kinds = Vec::new();
    for (l, arc) in [
        (lower, arc_a),
        (lower, arc_b),
        (upper, arc_a),
        (upper, arc_b),
    ] {
        kinds.push((ConstraintKind::Tangent { a: l, b: arc }, None));
    }
    kinds.push((ConstraintKind::Equal { a: arc_a, b: arc_b }, None));
    kinds.push((ConstraintKind::Diameter { c: arc_a, value: w }, param));
    for (kind, param) in kinds {
        sk.add_constraint(kind, param).map_err(sketch_error)?;
    }
    let curves = [lower, arc_b, upper, arc_a]
        .iter()
        .map(|c| {
            sk.curves
                .get(*c)
                .map(|c| SketchCurveId(c.id.clone()))
                .ok_or_else(|| problem(EDIT, "a slot curve is gone"))
        })
        .collect::<Outcome<Vec<_>>>()?;
    Ok(DrawnSlot {
        outcome: finish(&stored, &sk)?,
        curves,
    })
}

/// Draw a free-form curve over new points: a cubic spline, an ellipse or a
/// conic, as Solidcraft's own sketch does. An end drawn on an existing
/// point (a corner of the edge it replaces) is tied to it with a
/// Coincident, so the outline stays closed when the corner moves. A drawn
/// curve with both ends on the ends of a drawn line joined at both ends (an
/// edge of a loop) replaces that edge: the line turns construction (out of
/// the outline) and keeps its constraints, so the dimensions and parameters
/// that hold its corners move the curve.
fn free_form(board: &BoardSketch, curve: &FreeFormCurve) -> Outcome<SketchOutcome> {
    let stored = check::check_board_sketch(&board.sketch.0)?;
    let mut sk = stored.clone();
    let index = add_free_form(&mut sk, curve)?;
    let ends = sk.curves.get(index).and_then(|c| c.kind.ends());
    if let Some((a, b)) = ends.filter(|_| sk.curves.get(index).is_some_and(|c| !c.construction))
        && let (Some(a), Some(b)) = (sk.point(a), sk.point(b))
    {
        let on = |p: usize, at: Vec2| stored.point(p).is_some_and(|q| q.dist(at) <= JOIN_MM);
        // An edge is a line joined at both ends; a lone line the curve
        // closes into a loop stays.
        let open = loose_ends(&stored).open;
        for c in sk.curves.iter_mut().take(stored.curves.len()) {
            if let (false, CurveKind::Line { a: p, b: q }) = (c.construction, &c.kind)
                && !open.contains(p)
                && !open.contains(q)
                && ((on(*p, a) && on(*q, b)) || (on(*p, b) && on(*q, a)))
            {
                c.construction = true;
            }
        }
    }
    for p in ends.into_iter().flat_map(|(a, b)| [a, b]) {
        let Some(at) = sk.point(p) else { continue };
        let corner = (0..stored.points.len())
            .filter_map(|q| Some((q, stored.point(q)?.dist(at))))
            .filter(|(_, d)| *d <= JOIN_MM)
            .min_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((q, _)) = corner {
            sk.add_constraint(ConstraintKind::Coincident { p, q }, None)
                .map_err(sketch_error)?;
        }
    }
    finish(&stored, &sk)
}

/// The polyline a free-form curve would draw, for a drawing tool's live
/// preview: the curve alone in a scratch sketch, built as `board.edit`
/// builds it ([`add_free_form`]), so the preview is the curve the gesture
/// commits. Touches no board; `None` while the input is not a curve yet.
pub fn free_form_preview(curve: &FreeFormCurve) -> Option<Vec<Point>> {
    let mut sk = Sketch::new();
    let index = add_free_form(&mut sk, curve).ok()?;
    let line: Vec<Point> = sk.polyline(index).iter().map(|p| [p.x, p.y]).collect();
    (line.len() >= 2 && line.iter().all(|p| p[0].is_finite() && p[1].is_finite())).then_some(line)
}

/// Add a free-form curve over new points to `sk`; returns its index.
fn add_free_form(sk: &mut Sketch, curve: &FreeFormCurve) -> Outcome<usize> {
    let add = |sk: &mut Sketch, p: Point| -> Outcome<usize> {
        let v = crate::footprint::edit::vec2(p)?;
        sk.add_point(v, None).map_err(sketch_error)
    };
    let (kind, construction) = match curve {
        FreeFormCurve::Spline {
            points,
            control,
            periodic,
            construction,
        } => {
            if !(2..=MAX_SPLINE_POINTS).contains(&(points.len() + usize::from(*periodic))) {
                return Err(problem(
                    EDIT,
                    format!("a spline has 2–{MAX_SPLINE_POINTS} points"),
                ));
            }
            let mut pts = Vec::with_capacity(points.len() + 1);
            for p in points {
                pts.push(add(sk, *p)?);
            }
            // A periodic spline closes on its first point.
            if *periodic && let Some(first) = pts.first().copied() {
                pts.push(first);
            }
            (
                CurveKind::Spline {
                    pts,
                    control: *control,
                    degree: 3,
                    periodic: *periodic,
                    nurbs: None,
                    handles: Vec::new(),
                },
                *construction,
            )
        }
        FreeFormCurve::Ellipse {
            center,
            major,
            minor_radius,
            construction,
        } => {
            let r = *minor_radius;
            if !(r.is_finite() && r > 0.0 && r <= MAX_COORD_MM) {
                return Err(problem(
                    EDIT,
                    format!("{r} mm is not an ellipse's minor radius"),
                ));
            }
            let c = add(sk, *center)?;
            let m = add(sk, *major)?;
            (CurveKind::Ellipse { c, m, r }, *construction)
        }
        FreeFormCurve::Conic {
            a,
            b,
            apex,
            rho,
            construction,
        } => {
            let (a, b, apex) = (add(sk, *a)?, add(sk, *b)?, add(sk, *apex)?);
            (
                CurveKind::Conic {
                    a,
                    b,
                    apex,
                    rho: *rho,
                },
                *construction,
            )
        }
    };
    let index = sk.add_curve(kind, None).map_err(sketch_error)?;
    if let Some(c) = sk.curves.get_mut(index) {
        c.construction = construction;
    }
    Ok(index)
}

/// A sketched board's laminate for the native model: the outer outline
/// to extrude and the contours cut through it (cutouts, slots and
/// mounting holes). `None` for a rectangular board, which stays a box.
pub struct Laminate {
    pub outline: crate::pad_outline::Contour,
    pub through: Vec<crate::pad_outline::Contour>,
}

pub fn laminate(project: &sparksmith_core::Project) -> Result<Option<Laminate>> {
    use crate::pad_outline::Contour;
    if project.board_shape.is_rectangle() {
        return Ok(None);
    }
    let wall_mm = project.stackup.plating()?.wall_nm.to_mm_f64();
    let board = project.board();
    let mut through: Vec<Contour> = board
        .cutouts
        .iter()
        .map(|c| Contour::Outline(c.outline.clone()))
        .collect();
    // A plated hole is drilled its plating wider than it is finished: the
    // barrel fills the difference ([`crate::project::plan`]).
    through.extend(board.holes.iter().map(|h| {
        let drill = h.drill_nm.to_mm_f64();
        Contour::Circle {
            center: h.at.to_mm_f64(),
            radius: if h.plated {
                crate::pad_outline::plated_drill_radius(drill, wall_mm)
            } else {
                drill / 2.0
            },
        }
    }));
    Ok(Some(Laminate {
        outline: Contour::Outline(board.outer.clone()),
        through,
    }))
}

#[cfg(test)]
mod closed_loop_tests;
#[cfg(test)]
mod fixed_tests;
pub mod model_refs;
#[cfg(test)]
pub(crate) mod package_datum_tests;
mod parts;
#[cfg(test)]
mod solved_values_tests;
#[cfg(test)]
pub(crate) mod tests;
