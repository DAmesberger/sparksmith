//! Faces, edges and vertices of a part's 3D model as dimension references
//! (docs/board-sketch-references.md §5.4, §5.5, §6.2; slices S3 and S4):
//! the host side of `layout::dimensions::model`.
//!
//! A reference names a face or edge by its persistent Solidcraft name in
//! the model's own design, on a named body, with a pick point in the model
//! frame. The design is the one the 3D build uses ([`ModelDesign`]): a
//! part file evaluated through the part-file cache ([`part_file::
//! evaluate`]); a generated model's standalone design, which the board
//! inserts, or the envelope's one-box design ([`named::package`]); the
//! design that imports a STEP model ([`named::step`]). The name is
//! re-found with Solidcraft's own lookup (`naming::locate_face_on_body`,
//! `naming::locate_edge`), which reports whether the name follows exact
//! history (`verified`) and whether the stored pick still lies on the face
//! or edge (`on_point`). The pick must lie on it for `Resolved`. In the
//! design the reference was picked on (`TraceRequest::picked_here`) every
//! name is the one picked; in another design a name worked out from
//! geometry (every STEP face's, some generated faces') is only `Inexact`
//! until the face is picked again (upstream's `face_on_body` `inexact`
//! flag is not at our pin).
//!
//! The part sits on the board with only x, y and the rotation free, so a
//! face square to the board traces an exact line in the board plane, a
//! vertical cylinder or cone (a hole or a boss) its axis point, an edge
//! parallel to the board its line or arc, and a vertex its point. A sloped
//! face, a face parallel to the board and a free-form face have no single
//! trace and are refused ("pick an edge of it").
use crate::geom::Vec3;
use crate::geom::prelude::*;
use crate::models::named::{self, NamedDesign};
use crate::models::part_file::{self, EvaluatedPart};
use solidcraft_engine::doc::naming;
use solidcraft_engine::doc::{ModelBody, ModelState};
use solidcraft_engine::kernel::{FaceSurface, edge_circle, face_surface};
use sparksmith_core::diagnostics::{Error, Result};
use sparksmith_core::geometry::Transform3;
use sparksmith_core::layout::dimensions::FeatureGeometry;
use sparksmith_core::layout::dimensions::model::{
    BodyFace, FacesRequest, ModelPicked, PickRequest, TraceModel, TraceRequest, Traced,
};
use sparksmith_core::model::dimension::{
    BodyName, End, FaceName, FeatureRef, ModelEdgeName, ModelEdgeRef, ModelFaceRef, ReferenceStatus,
};
use std::f64::consts::TAU;
use std::sync::Arc;

/// How far from square to the board (the sine of the angle) a direction
/// may be and still count as square.
const SQUARE: f64 = 1e-6;
/// How far past a face more of its body must lie (mm) for it to be no outside
/// face: above the mesh of a curved face.
const BEFORE_MM: f64 = 1e-3;
/// How far from flat an edge's points may lie (mm) and still count as
/// parallel to the board, or as a straight edge.
const FLAT_MM: f64 = 1e-6;
/// Faces a refusal lists for an agent to pick from.
const LISTED: usize = 12;
/// A point a note offers to pick again lies this far from the stored pick
/// at least (mm), so picking it is a new reference.
const REPICK_MM: f64 = 1e-3;

fn arr(v: Vec3) -> [f64; 3] {
    [v.x, v.y, v.z]
}

fn nm3_arr(p: [f64; 3]) -> Option<[sparksmith_core::units::Nm; 3]> {
    Some([
        sparksmith_core::units::Nm::from_mm_f64_rounded(p[0]).ok()?,
        sparksmith_core::units::Nm::from_mm_f64_rounded(p[1]).ok()?,
        sparksmith_core::units::Nm::from_mm_f64_rounded(p[2]).ok()?,
    ])
}

fn nm3(v: Vec3) -> Option<[sparksmith_core::units::Nm; 3]> {
    nm3_arr(arr(v))
}

fn from_nm3(p: [sparksmith_core::units::Nm; 3]) -> [f64; 3] {
    p.map(sparksmith_core::units::Nm::to_mm_f64)
}

fn pt2(p: [f64; 2]) -> Option<sparksmith_core::units::PointNm> {
    sparksmith_core::units::PointNm::from_mm_f64_rounded(p).ok()
}

fn vec(p: [f64; 3]) -> Vec3 {
    Vec3::new(p[0], p[1], p[2])
}

fn mm(v: f64) -> String {
    sparksmith_core::layout::limits::mm(v)
}

fn point_words(p: [f64; 3]) -> String {
    format!("({}, {}, {})", mm(p[0]), mm(p[1]), mm(p[2]))
}

/// The evaluated design a model reference is traced on, and a pick in the
/// 3D view is named on (`naming::face_name_at_body` on [`Self::state`],
/// the pick in the model frame).
#[derive(Clone, Debug)]
pub enum ModelDesign {
    Part(Arc<EvaluatedPart>),
    Named(Arc<NamedDesign>),
}

impl ModelDesign {
    /// The design of `model`, from the cache the 3D build fills.
    pub fn of(model: &TraceModel<'_>) -> Result<Self> {
        let read = |e: crate::Error| Error::Invalid(format!("model.read: {e}"));
        match *model {
            TraceModel::PartFile { part, bytes } => part_file::evaluate(bytes, &part.values)
                .map(Self::Part)
                .map_err(|e| Error::Invalid(format!("part_file.read: {e}"))),
            TraceModel::Package { package } => {
                named::package(package).map(Self::Named).map_err(read)
            }
            TraceModel::Step { model, bytes } => {
                named::step(model, bytes).map(Self::Named).map_err(read)
            }
        }
    }

    /// Its evaluated bodies with their persistent face names, model frame.
    pub fn state(&self) -> &ModelState {
        match self {
            Self::Part(part) => part.state(),
            Self::Named(design) => design.state(),
        }
    }
}

/// Trace one reference of a part's 3D model (the evaluator's
/// `trace_model`).
pub fn trace(request: &TraceRequest<'_>) -> Result<Traced> {
    let design = ModelDesign::of(&request.model)?;
    let state = design.state();
    // An imported file has no history: its import numbers the faces of
    // each body in file order, so a name is exact for those bytes only
    // (§6.2). Another file is another design, and `picked_here` is false.
    let here = Trust {
        picked_here: request.picked_here,
        history: !matches!(request.model, TraceModel::Step { .. }),
    };
    match request.feature {
        FeatureRef::Face { face, .. } => {
            trace_face(state, face, request.words, &request.frame, here)
        }
        FeatureRef::Edge { edge, .. } => {
            trace_edge(state, edge, request.words, None, &request.frame, here)
        }
        FeatureRef::Vertex { edge, end, .. } => {
            trace_edge(state, edge, request.words, Some(*end), &request.frame, here)
        }
        _ => Err(Error::Invalid(
            "layout.dimension: only faces, edges and vertices are traced on a 3D model".into(),
        )),
    }
}

/// Name the face or edge of a part's 3D model at a picked point (the
/// evaluator's `pick_model`), on the design a trace reads
/// ([`ModelDesign::of`]): the point goes back into the model frame,
/// the face holding it is named with Solidcraft's own capture
/// (`naming::face_name_at_body`), and an edge of that face within the
/// request's reach is taken instead, picked at its nearest point.
pub fn pick(request: &PickRequest<'_>) -> Result<ModelPicked> {
    let design = ModelDesign::of(&request.model)?;
    let at = vec(inverse(&request.frame).apply(request.at));
    let none = || {
        Error::NotFound("layout.dimension_reference: no named face of the 3D model is there".into())
    };
    if !at.is_finite() {
        return Err(none());
    }
    let wanted = |b: &&ModelBody| !b.body.is_mesh() && request.body.is_none_or(|n| n == b.name);
    for b in design.state().bodies.iter().filter(wanted) {
        let Some(face) = naming::face_name_at_body(b, at) else {
            continue;
        };
        if let Some(edge) = nearest_edge(b, &face, at, request.reach) {
            return Ok(edge);
        }
        let pick = nm3(at).ok_or_else(|| {
            Error::Invalid("layout.dimension_reference: pick point is out of range".into())
        })?;
        return Ok(ModelPicked::Face(ModelFaceRef {
            body: BodyName(b.name.clone()),
            face: FaceName(face),
            pick,
        }));
    }
    Err(none())
}

/// Every named face of a part's 3D model with a trace in the board plane
/// (the evaluator's `model_faces`), on the design a trace reads: a planar
/// face square to the board as its line, a vertical cylinder or cone as
/// its axis point, each traced as [`trace`] traces it, with the point a
/// pick of it is made at (its spot, which Solidcraft names it at) and its
/// height range. The view draws these as the part's body in 2D.
pub fn faces(request: &FacesRequest<'_>) -> Result<Vec<BodyFace>> {
    let design = ModelDesign::of(&request.model)?;
    let frame = &request.frame;
    let mut out = Vec::new();
    for b in design.state().bodies.iter().filter(|b| !b.body.is_mesh()) {
        let names = naming::face_names(b);
        let spots = naming::face_spots(b);
        let mesh = b.mesh();
        // Index once per body. Each face then visits only its own triangles.
        let mut triangles = vec![Vec::new(); names.len()];
        for (tri, face) in mesh.triangles.iter().zip(&mesh.tri_face) {
            if let Some(list) = triangles.get_mut(*face as usize) {
                list.push(tri);
            }
        }
        let corners: Vec<[f64; 3]> = mesh
            .triangles
            .iter()
            .filter_map(|tri| mesh.tri(tri))
            .flatten()
            .map(|corner| frame.apply(arr(corner)))
            .collect();
        for (i, (name, spot)) in names.iter().zip(&spots).enumerate() {
            let Some(spot) = spot.as_ref() else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            let points = || {
                triangles[i]
                    .iter()
                    .filter_map(|tri| mesh.tri(tri))
                    .flatten()
                    .map(|corner| frame.apply(arr(corner)))
            };
            let mut outer = true;
            let trace = match face_surface(&b.body, i) {
                Some(FaceSurface::Plane { normal, point }) => {
                    let n = frame.apply_vector(arr(normal.vec()));
                    if n[2].abs() > SQUARE {
                        continue;
                    }
                    let on = frame.apply(arr(point));
                    outer = corners
                        .iter()
                        .all(|c| n[0] * (c[0] - on[0]) + n[1] * (c[1] - on[1]) <= BEFORE_MM);
                    plane_line(n, on, points())
                }
                Some(FaceSurface::Cylinder { origin, axis, .. }) => {
                    axis_point(frame, arr(origin), arr(axis.vec()))
                }
                Some(FaceSurface::Cone { apex, axis, .. }) => {
                    axis_point(frame, arr(apex), arr(axis.vec()))
                }
                _ => None,
            };
            let Some(trace) = trace else {
                continue;
            };
            let mut z: Option<[f64; 2]> = None;
            for [_, _, h] in points() {
                z = Some(z.map_or([h, h], |[lo, hi]| [lo.min(h), hi.max(h)]));
            }
            let Some(z) = z else {
                continue;
            };
            let pick = arr(spot.point);
            let Some(pick_nm) = nm3_arr(pick) else {
                continue;
            };
            out.push(BodyFace {
                face: ModelFaceRef {
                    body: BodyName(b.name.clone()),
                    face: FaceName(name.clone()),
                    pick: pick_nm,
                },
                at: frame.apply(pick),
                trace,
                outer,
                z,
            });
        }
    }
    Ok(out)
}

/// The edge of face `face` on `b` nearest `at`, within `reach` mm, as a
/// reference picked at its nearest point.
fn nearest_edge(b: &ModelBody, face: &str, at: Vec3, reach: f64) -> Option<ModelPicked> {
    if reach.is_nan() || reach <= 0.0 {
        return None;
    }
    let mesh = b.mesh();
    let faces = naming::face_names(b);
    let names = naming::edge_names(b);
    let index = faces.iter().position(|f| f == face)?;
    let mut best: Option<(f64, usize, Vec3)> = None;
    for (i, polyline) in mesh.edges.iter().enumerate() {
        let bounds = mesh
            .edge_faces
            .get(i)
            .is_some_and(|fs| fs.iter().any(|f| *f as usize == index));
        if !bounds {
            continue;
        }
        for w in polyline.windows(2) {
            let (p, q) = (w[0], w[1]);
            let d = q - p;
            let t = if d.len2() > 0.0 {
                ((at - p).dot(d) / d.len2()).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let on = p + d * t;
            let dist = on.dist(at);
            if dist <= reach && best.is_none_or(|(b, _, _)| dist < b) {
                best = Some((dist, i, on));
            }
        }
    }
    let (_, i, on) = best?;
    let name = names.get(i).filter(|n| !n.is_empty())?;
    Some(ModelPicked::Edge(ModelEdgeRef {
        body: BodyName(b.name.clone()),
        edge: ModelEdgeName(name.clone()),
        pick: nm3(on)?,
    }))
}

/// The inverse of a rigid transform (rotation transposed).
fn inverse(t: &Transform3) -> Transform3 {
    let r = t.rotation;
    let rotation: [[f64; 3]; 3] = std::array::from_fn(|i| std::array::from_fn(|j| r[j][i]));
    let back = Transform3 {
        rotation,
        translation: [0.0; 3],
    };
    let o = back.apply(t.translation);
    Transform3 {
        rotation,
        translation: [-o[0], -o[1], -o[2]],
    }
}

/// How far a found name may be trusted.
#[derive(Clone, Copy, Debug)]
struct Trust {
    /// The design is the one the reference was picked on.
    picked_here: bool,
    /// The design has history, so a verified name follows it.
    history: bool,
}

/// The solid body of the part called `name`.
fn body<'a>(state: &'a ModelState, name: &str) -> Result<&'a ModelBody> {
    state
        .bodies
        .iter()
        .find(|b| b.name == name && !b.body.is_mesh())
        .ok_or_else(|| {
            let names: Vec<&str> = state
                .bodies
                .iter()
                .filter(|b| !b.body.is_mesh())
                .take(LISTED)
                .map(|b| b.name.as_str())
                .collect();
            Error::NotFound(format!(
                "layout.dimension_reference: the 3D model has no body ‘{name}’; it has {}",
                names.join(", ")
            ))
        })
}

/// The status of a found face or edge, and why it is not resolved. A name
/// counts as exact when it follows the model's history or the design is
/// the one it was picked on (`picked_here`). `repick` is a point on it,
/// apart from the pick, to pick it again at.
fn status(
    exact: (bool, bool),
    on_point: bool,
    pick: [f64; 3],
    repick: Option<[f64; 3]>,
) -> (ReferenceStatus, String) {
    let (verified, picked_here) = exact;
    let again = match repick {
        Some(p) => format!("; pick it again (a point on it is {})", point_words(p)),
        None => "; pick it again".into(),
    };
    if !on_point {
        return (
            ReferenceStatus::Inexact,
            format!("the pick {} is no longer on it{again}", point_words(pick)),
        );
    }
    if verified || picked_here {
        return (ReferenceStatus::Resolved, String::new());
    }
    (
        ReferenceStatus::Inexact,
        format!(
            "the 3D model changed since it was picked, and its name was worked out from the \
             geometry, not from the model's history (a STEP model's always is){again}"
        ),
    )
}

/// A point on face `face` of `b` to pick it again at: its spot, or a
/// triangle's centre, at least [`REPICK_MM`] from `pick`.
fn face_repick(b: &ModelBody, face: usize, pick: [f64; 3]) -> Option<[f64; 3]> {
    let far = |p: &[f64; 3]| {
        let d = [p[0] - pick[0], p[1] - pick[1], p[2] - pick[2]];
        (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt() >= REPICK_MM
    };
    if let Some(spot) = naming::face_spot(b, face).map(|s| arr(s.point))
        && far(&spot)
    {
        return Some(spot);
    }
    let mesh = b.mesh();
    mesh.triangles
        .iter()
        .zip(&mesh.tri_face)
        .filter(|(_, f)| **f as usize == face)
        .filter_map(|(t, _)| mesh.tri(t))
        .map(|[a, b, c]| arr((a + b + c) / 3.0))
        .find(far)
}

/// A point on an edge (`points`, its polyline) to pick it again at: `at`,
/// or a polyline point, at least [`REPICK_MM`] from `pick`.
fn edge_repick(at: [f64; 3], points: &[Vec3], pick: [f64; 3]) -> Option<[f64; 3]> {
    let far = |p: &[f64; 3]| {
        let d = [p[0] - pick[0], p[1] - pick[1], p[2] - pick[2]];
        (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt() >= REPICK_MM
    };
    std::iter::once(at)
        .chain(points.windows(2).map(|w| arr((w[0] + w[1]) / 2.0)))
        .find(far)
}
/// Faces of `body` square to the board in the part frame, by name with a
/// point on each: what a refusal offers an agent to pick from.
fn square_faces(body: &ModelBody, frame: &Transform3) -> String {
    let names = naming::face_names(body);
    let spots = naming::face_spots(body);
    let listed: Vec<String> = names
        .iter()
        .zip(&spots)
        .enumerate()
        .filter_map(|(i, (name, spot))| {
            let spot = spot.as_ref()?;
            match face_surface(&body.body, i)? {
                FaceSurface::Plane { normal, .. } => {
                    let n = frame.apply_vector(arr(normal.vec()));
                    (n[2].abs() <= SQUARE && !name.is_empty())
                        .then(|| format!("‘{name}’ at {}", point_words(arr(spot.point))))
                }
                _ => None,
            }
        })
        .take(LISTED)
        .collect();
    if listed.is_empty() {
        "it has no face square to the board".into()
    } else {
        format!("faces square to the board: {}", listed.join(", "))
    }
}

/// Trace a face of a linked design's evaluated design in the board plane
/// (`linked_design`): `frame` takes the linked design's world frame to the board's.
/// A linked design face moves when the linked design changes, so a name that
/// follows the design's history is found where the face is now, and the
/// pick goes with it: the point on the face it returns. Without verified
/// history the stored pick must still lie on the face.
pub(crate) fn trace_linked_face(
    state: &ModelState,
    face: &ModelFaceRef,
    words: &str,
    frame: &Transform3,
) -> Result<(Traced, [f64; 3])> {
    let trust = Trust {
        picked_here: true,
        history: true,
    };
    let face_pick_mm = from_nm3(face.pick);
    let found =
        naming::locate_face_on_body(state, Some(&face.body.0), &face.face.0, vec(face_pick_mm));
    let moved = found.as_ref().and_then(|hit| {
        let b = state.bodies.get(hit.body)?;
        if hit.verified && !hit.on_point {
            naming::face_spot(b, hit.face).map(|s| arr(s.point))
        } else {
            None
        }
    });
    match moved {
        Some(pick) => {
            let pick_nm = nm3_arr(pick).ok_or_else(|| {
                Error::Invalid("layout.dimension_reference: face point is out of range".into())
            })?;
            let again = ModelFaceRef {
                pick: pick_nm,
                ..face.clone()
            };
            Ok((trace_face(state, &again, words, frame, trust)?, pick))
        }
        None => Ok((trace_face(state, face, words, frame, trust)?, face_pick_mm)),
    }
}

fn trace_face(
    state: &ModelState,
    face: &ModelFaceRef,
    words: &str,
    frame: &Transform3,
    trust: Trust,
) -> Result<Traced> {
    let named = body(state, &face.body.0)?;
    let face_pick_mm = from_nm3(face.pick);
    let pick = vec(face_pick_mm);
    let hit = naming::locate_face_on_body(state, Some(&face.body.0), &face.face.0, pick)
        .ok_or_else(|| {
            Error::NotFound(format!(
                "layout.dimension_reference: {words} is no longer on the 3D model; pick it \
                 again. Body ‘{}’ has no face ‘{}’; {}",
                face.body.0,
                face.face.0,
                square_faces(named, frame)
            ))
        })?;
    let b = state.bodies.get(hit.body).ok_or_else(|| {
        Error::NotFound("layout.dimension_reference: the face's body is gone".into())
    })?;
    let sloped = || {
        Error::Unsupported(format!(
            "layout.dimension_sloped: {words} has no single trace in the board plane; pick an \
             edge of it"
        ))
    };
    let geometry = match face_surface(&b.body, hit.face) {
        Some(FaceSurface::Plane { normal, point }) => {
            let n = frame.apply_vector(arr(normal.vec()));
            if (n[2].abs() - 1.0).abs() <= SQUARE {
                return Err(Error::Unsupported(format!(
                    "layout.dimension_sloped: {words} is parallel to the board; pick an edge of it"
                )));
            }
            if n[2].abs() > SQUARE {
                return Err(sloped());
            }
            let mesh = b.mesh();
            let points = mesh
                .triangles
                .iter()
                .zip(&mesh.tri_face)
                .filter(|(_, f)| **f as usize == hit.face)
                .filter_map(|(tri, _)| mesh.tri(tri))
                .flatten()
                .map(|corner| frame.apply(arr(corner)));
            plane_line(n, frame.apply(arr(point)), points).ok_or_else(sloped)?
        }
        Some(FaceSurface::Cylinder { origin, axis, .. }) => {
            axis_point(frame, arr(origin), arr(axis.vec())).ok_or_else(sloped)?
        }
        Some(FaceSurface::Cone { apex, axis, .. }) => {
            axis_point(frame, arr(apex), arr(axis.vec())).ok_or_else(sloped)?
        }
        _ => return Err(sloped()),
    };
    let repick = face_repick(b, hit.face, face_pick_mm);
    let (status, note) = status(
        (hit.verified && trust.history, trust.picked_here),
        hit.on_point,
        face_pick_mm,
        repick,
    );
    Ok(Traced {
        status,
        geometry,
        note,
    })
}

/// The centre of a cylinder or cone standing on the board: its axis's
/// point in the board plane. `None` for an axis that is not vertical.
fn axis_point(frame: &Transform3, origin: [f64; 3], axis: [f64; 3]) -> Option<FeatureGeometry> {
    let a = frame.apply_vector(axis);
    if a[0].hypot(a[1]) > SQUARE {
        return None;
    }
    let o = frame.apply(origin);
    Some(FeatureGeometry::Point {
        at: pt2([o[0], o[1]])?,
    })
}

/// A planar face square to the board as its line in the board plane: the
/// face's horizontal direction, counter-clockwise round the part seen from
/// above (outward normal on the right), over the face's extent.
fn plane_line(
    n: [f64; 3],
    on: [f64; 3],
    points: impl Iterator<Item = [f64; 3]>,
) -> Option<FeatureGeometry> {
    let flat = n[0].hypot(n[1]);
    if flat <= SQUARE {
        return None;
    }
    let t = [-n[1] / flat, n[0] / flat];
    let mut span: Option<(f64, f64)> = None;
    for p in points {
        let s = (p[0] - on[0]) * t[0] + (p[1] - on[1]) * t[1];
        span = Some(span.map_or((s, s), |(lo, hi)| (lo.min(s), hi.max(s))));
    }
    let (lo, hi) = span?;
    if hi - lo <= FLAT_MM {
        return None;
    }
    Some(FeatureGeometry::Line {
        a: pt2([on[0] + t[0] * lo, on[1] + t[1] * lo])?,
        b: pt2([on[0] + t[0] * hi, on[1] + t[1] * hi])?,
    })
}

fn trace_edge(
    state: &ModelState,
    edge: &ModelEdgeRef,
    words: &str,
    end: Option<End>,
    frame: &Transform3,
    trust: Trust,
) -> Result<Traced> {
    let b = body(state, &edge.body.0)?;
    let edge_pick_mm = from_nm3(edge.pick);
    let hit = naming::locate_edge(b, &edge.edge.0, vec(edge_pick_mm)).map_err(|why| {
        Error::NotFound(format!(
            "layout.dimension_reference: {words} is no longer on the 3D model; pick it again. \
             Body ‘{}’ has no edge ‘{}’: {why}",
            edge.body.0, edge.edge.0
        ))
    })?;
    let mesh = b.mesh();
    let points: Vec<[f64; 3]> = mesh
        .edges
        .get(hit.edge)
        .ok_or_else(|| Error::NotFound("layout.dimension_reference: the edge is gone".into()))?
        .iter()
        .map(|p| frame.apply(arr(*p)))
        .collect();
    let (Some(first), Some(last)) = (points.first().copied(), points.last().copied()) else {
        return Err(Error::NotFound(
            "layout.dimension_reference: the edge has no points".into(),
        ));
    };
    let flat = points.iter().all(|p| (p[2] - first[2]).abs() <= FLAT_MM);
    let geometry = match end {
        Some(End::Start) => FeatureGeometry::Point {
            at: pt2([first[0], first[1]]).ok_or_else(|| {
                Error::Invalid("layout.dimension_reference: edge start is out of range".into())
            })?,
        },
        Some(End::End) => FeatureGeometry::Point {
            at: pt2([last[0], last[1]]).ok_or_else(|| {
                Error::Invalid("layout.dimension_reference: edge end is out of range".into())
            })?,
        },
        None if !flat => {
            return Err(Error::Unsupported(format!(
                "layout.dimension_sloped: {words} is not parallel to the board; pick a vertex of \
                 it"
            )));
        }
        None => edge_trace(b, hit.edge, &points, frame).ok_or_else(|| {
            Error::Unsupported(format!(
                "layout.dimension_sloped: {words} is neither straight nor circular; pick a vertex \
                 of it"
            ))
        })?,
    };
    let polyline = mesh.edges.get(hit.edge).map_or(&[][..], Vec::as_slice);
    let repick = edge_repick(arr(hit.point), polyline, edge_pick_mm);
    let (status, note) = status(
        (hit.verified && trust.history, trust.picked_here),
        hit.on_point,
        edge_pick_mm,
        repick,
    );
    Ok(Traced {
        status,
        geometry,
        note,
    })
}

/// A flat edge's trace: a circle, an arc, or a line.
fn edge_trace(
    b: &ModelBody,
    edge: usize,
    points: &[[f64; 3]],
    frame: &Transform3,
) -> Option<FeatureGeometry> {
    if let Some(c) = edge_circle(&b.body, edge) {
        let center = frame.apply(arr(c.center));
        if (c.angle - TAU).abs() <= 1e-9 {
            return Some(FeatureGeometry::Circle {
                center: pt2([center[0], center[1]])?,
                radius_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(c.radius).ok()?,
            });
        }
        let (s, e) = (frame.apply(arr(c.start)), frame.apply(arr(c.end)));
        // Counter-clockwise about its axis; seen from above when the axis
        // points up.
        let up = frame.apply_vector(arr(c.axis.vec()))[2];
        let direction = if up >= 0.0 {
            sparksmith_core::units::ArcDirection::CounterClockwise
        } else {
            sparksmith_core::units::ArcDirection::Clockwise
        };
        return Some(FeatureGeometry::Arc {
            start: pt2([s[0], s[1]])?,
            arc: sparksmith_core::units::ArcNm {
                end: pt2([e[0], e[1]])?,
                centre: pt2([center[0], center[1]])?,
                direction,
            },
        });
    }
    let (a, z) = (*points.first()?, *points.last()?);
    let d = [z[0] - a[0], z[1] - a[1]];
    let len = d[0].hypot(d[1]);
    if len <= FLAT_MM {
        return None;
    }
    let straight = points.iter().all(|p| {
        let off = ((p[0] - a[0]) * d[1] - (p[1] - a[1]) * d[0]) / len;
        off.abs() <= FLAT_MM.max(len * 1e-9)
    });
    if !straight {
        return None;
    }
    Some(FeatureGeometry::Line {
        a: pt2([a[0], a[1]])?,
        b: pt2([z[0], z[1]])?,
    })
}

#[cfg(test)]
#[path = "model_refs_engine_tests.rs"]
mod engine_tests;
#[cfg(test)]
#[path = "model_refs_kinds_tests.rs"]
mod kinds_tests;
#[cfg(test)]
#[path = "model_refs_tests.rs"]
mod tests;
