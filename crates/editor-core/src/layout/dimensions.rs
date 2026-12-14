//! Dimensioned parts (docs/board-sketch-references.md §5.2): the
//! `layout.dimension_*` commands, the parts solve that runs after the
//! board solve, and the reference findings.
//!
//! Only parts a [`PartDimension`] names are solved; every other part keeps
//! its stored pose. Dimensioned parts are grouped into connected components
//! (two parts are connected when a dimension names both), and each
//! component an operation touched is solved by the host's board evaluator
//! ([`super::outline::BoardShapeEvaluator::solve_parts`]) in a scratch
//! Solidcraft sketch: the named board (and assembly) geometry held fixed, per
//! part an origin and a construction axis, its referenced features bound to
//! that frame, and the dimensions. A degree of freedom no dimension fixes
//! keeps its stored value. A move or rotate of a dimensioned part is a
//! solver drag: the part slides along what holds it ([`landing`] previews
//! it), and a move that cannot land is refused ([`held`] says so before a
//! client tries).
//!
//! A reference whose source is gone (a deleted part, pad, anchor or board
//! curve) stops its dimension driving, so the parts keep the poses it gave,
//! and is reported by [`checks`] (`board.reference_lost`), which blocks
//! fabrication output with no waiver.
use crate::diagnostics::FindingCode;
use crate::diagnostics::{Error, Finding, ObjectRef, Result};
use crate::geometry::{Point, point_valid};
use crate::ids::Id;
use crate::library::footprint_source::{
    DimKind, DimValue, SketchCurveId, SketchPointId, SketchRef, SolveStatus,
};
use crate::library::{Outline, Segment};
use crate::model::Project;
use crate::model::assembly_link::FollowedFace;
use crate::model::board::{BoardShape, BoardSketch, ConstraintTarget};
pub use crate::model::dimension::FeatureGeometry;
use crate::model::dimension::{
    BoardRef, FeatureRef, FollowedFaceId, MAX_DIMENSION_REFS, PartAxis, PartDimension,
    PartDimensionSpec, PartRelation, ReferenceStatus,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

mod carry;
pub mod features;
pub mod model;
pub mod view;

pub use carry::carry;
pub(crate) use carry::protect_connections;

/// Finding code: a reference whose source is gone (a deleted part, pad,
/// anchor, board curve or model face). It keeps its last geometry and
/// blocks fabrication output with no waiver (§5.5).
pub const REFERENCE_LOST: &str = crate::diagnostics::FindingCode::BoardReferenceLost.as_str();
/// Finding code: a reference found again but not provably the same
/// geometry (a renamed or unverified model face). It blocks fabrication
/// output with no waiver until acknowledged in an impact preview (§5.5).
pub const REFERENCE_INEXACT: &str = crate::diagnostics::FindingCode::BoardReferenceInexact.as_str();

/// Part-dimension mutations; each is one undo step.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "command", content = "params", deny_unknown_fields)]
pub enum DimensionCommand {
    /// Add a part dimension and solve the parts it names; the outcome names
    /// it (`Outcome::DimensionAdded`). Refused when the parts would not
    /// solve.
    #[serde(rename = "layout.dimension_add")]
    Add { dimension: PartDimensionSpec },
    /// Replace a part dimension, by id, and re-solve.
    #[serde(rename = "layout.dimension_edit")]
    Edit { dimension: PartDimension },
    /// Delete a part dimension; the parts it named keep their poses.
    #[serde(rename = "layout.dimension_delete")]
    Delete { id: Id },
    /// Put part dimensions in the order `ids` lists them (the Dimensions
    /// list's order: a drag or ⌥↑/⌥↓). The listed dimensions keep the
    /// places they hold among all part dimensions and fill them in this
    /// order; the others stay where they are. Order is document data and
    /// changes no geometry. Refused, changing nothing, when an id is
    /// missing or listed twice.
    #[serde(rename = "layout.dimension_order")]
    Order { ids: Vec<Id> },
}

// A new command chooses its permission class here.
declare_entries!(DimensionCommand in layout {
    Add "layout.dimension_add" Edit "Dimension a part" [returns(dimension_added)],
    Edit "layout.dimension_edit" Edit "Edit a part dimension",
    Delete "layout.dimension_delete" Edit "Delete a part dimension",
    Order "layout.dimension_order" Edit "Reorder part dimensions",
});

/// What a dimension command produced for its caller.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum DimensionApplied {
    #[default]
    Nothing,
    /// The dimension `layout.dimension_add` allocated.
    Added(Id),
}

/// The refusal of a board evaluator that cannot solve dimensioned parts
/// (the trait's default).
pub fn not_yet() -> Error {
    Error::Unsupported(
        "layout.dimension: this board evaluator cannot solve dimensioned parts".into(),
    )
}

fn needs_evaluator() -> Error {
    Error::Unsupported(
        "layout.dimension: dimensioned parts need the host's sketch evaluator".into(),
    )
}

fn missing(id: Id) -> Error {
    Error::NotFound(format!("layout.dimension_missing: no part dimension {id}"))
}

/// Apply a dimension command to a candidate. The parts it names are placed
/// by [`follow`], which the engine runs after every operation; a dimension
/// that over-constrains them is refused there.
pub fn apply(
    project: &mut Project,
    command: DimensionCommand,
    evaluator: Option<&dyn super::outline::BoardShapeEvaluator>,
) -> Result<DimensionApplied> {
    match command {
        DimensionCommand::Add { dimension } => {
            let id = project.allocate()?;
            let dimension = PartDimension::from_spec(id, dimension);
            project.part_dimensions.push(dimension.clone());
            model::refresh(project, evaluator, &dimension.refs)?;
            check_new(project, &dimension)?;
            Ok(DimensionApplied::Added(id))
        }
        DimensionCommand::Edit { dimension } => {
            let slot = project
                .part_dimensions
                .iter_mut()
                .find(|d| d.id == dimension.id)
                .ok_or_else(|| missing(dimension.id))?;
            *slot = dimension.clone();
            model::refresh(project, evaluator, &dimension.refs)?;
            check_new(project, &dimension)?;
            Ok(DimensionApplied::Nothing)
        }
        DimensionCommand::Delete { id } => {
            let before = project.part_dimensions.len();
            project.part_dimensions.retain(|d| d.id != id);
            if project.part_dimensions.len() == before {
                return Err(missing(id));
            }
            model::refresh(project, evaluator, &[])?;
            Ok(DimensionApplied::Nothing)
        }
        DimensionCommand::Order { ids } => {
            reorder(project, &ids)?;
            Ok(DimensionApplied::Nothing)
        }
    }
}

/// `layout.dimension_order`: the listed dimensions refill their own places
/// in the listed order.
fn reorder(project: &mut Project, ids: &[Id]) -> Result<()> {
    let listed: BTreeSet<Id> = ids.iter().copied().collect();
    if listed.len() != ids.len() {
        return Err(Error::Invalid(
            "layout.dimension_order: a dimension is listed twice".into(),
        ));
    }
    let slots: Vec<usize> = project
        .part_dimensions
        .iter()
        .enumerate()
        .filter(|(_, d)| listed.contains(&d.id))
        .map(|(i, _)| i)
        .collect();
    let by_id: BTreeMap<Id, &PartDimension> =
        project.part_dimensions.iter().map(|d| (d.id, d)).collect();
    let mut ordered = Vec::with_capacity(ids.len());
    for id in ids {
        let d = by_id
            .get(id)
            .map(|d| (*d).clone())
            .ok_or_else(|| missing(*id))?;
        ordered.push(d);
    }
    for (slot, d) in slots.into_iter().zip(ordered) {
        if let Some(place) = project.part_dimensions.get_mut(slot) {
            *place = d;
        }
    }
    Ok(())
}

/// A new or edited dimension is well formed, names at least one part, and
/// every reference it names resolves now.
fn check_new(project: &Project, d: &PartDimension) -> Result<()> {
    if !well_formed(d) {
        return Err(Error::Invalid(format!(
            "layout.dimension: a part dimension needs 1–{MAX_DIMENSION_REFS} well-formed \
             references and a finite value"
        )));
    }
    if !d.refs.iter().any(|r| matches!(r, BoardRef::Part(_))) {
        return Err(Error::Invalid(
            "layout.dimension: a part dimension names at least one part".into(),
        ));
    }
    match (d.kind, &d.value) {
        (PartRelation::Dim(_), None) if !d.reference => {
            return Err(Error::Invalid(
                "layout.dimension: a driving dimension needs a value".into(),
            ));
        }
        (PartRelation::Geom(_) | PartRelation::PointAlong { .. }, Some(_)) => {
            return Err(Error::Invalid(
                "layout.dimension: a geometric constraint takes no value".into(),
            ));
        }
        _ => {}
    }
    let ids = board_ids(project);
    for r in &d.refs {
        match r {
            BoardRef::FollowedFace { link, id } => {
                let face = followed_face(project, *link, *id).ok_or_else(|| {
                    Error::NotFound(format!(
                        "layout.dimension_reference: no followed face {}",
                        id.0
                    ))
                })?;
                if face.status == ReferenceStatus::Lost {
                    return Err(Error::Conflict(format!(
                        "layout.dimension_reference: {} is lost; pick it again before \
                         dimensioning to it",
                        face.name
                    )));
                }
                if ids.as_ref().is_some_and(|ids| !ids.contains(&face.sketch)) {
                    return Err(Error::NotFound(format!(
                        "layout.dimension_reference: followed face {} has no geometry in the \
                         board sketch",
                        face.name
                    )));
                }
            }
            BoardRef::Board(SketchRef::Constraint(_)) => {
                return Err(Error::Invalid(
                    "layout.dimension: a dimension names board points and curves, not \
                     constraints"
                        .into(),
                ));
            }
            BoardRef::Board(b) => {
                if ids.as_ref().is_some_and(|ids| !ids.contains(b)) {
                    return Err(Error::NotFound(format!(
                        "layout.dimension_reference: the board sketch has no {}",
                        sketch_ref_name(b)
                    )));
                }
            }
            BoardRef::Part(f) => {
                features::geometry(project, f)?;
            }
        }
    }
    Ok(())
}

fn sketch_ref_name(r: &SketchRef) -> String {
    match r {
        SketchRef::Point(p) => format!("point `{}`", p.0),
        SketchRef::Curve(c) => format!("curve `{}`", c.0),
        SketchRef::Constraint(k) => format!("constraint `{}`", k.0),
    }
}

/// The point and curve ids of a sketch board, read from the sketch's
/// canonical JSON (only its entity ids; the core interprets nothing else of
/// it). `None` for a rectangle board (the evaluator's rectangle, whose
/// sketch the core does not hold) or a sketch it cannot read.
pub fn board_ids(project: &Project) -> Option<BTreeSet<SketchRef>> {
    #[derive(Deserialize)]
    struct Entity {
        id: String,
    }
    #[derive(Deserialize)]
    struct Entities {
        #[serde(default)]
        points: Vec<Entity>,
        #[serde(default)]
        curves: Vec<Entity>,
    }
    let BoardShape::Sketch(sketch) = &project.board_shape else {
        return None;
    };
    let e: Entities = serde_json::from_str(&sketch.sketch.0).ok()?;
    Some(
        e.points
            .into_iter()
            .map(|p| SketchRef::Point(SketchPointId(p.id)))
            .chain(
                e.curves
                    .into_iter()
                    .map(|c| SketchRef::Curve(SketchCurveId(c.id))),
            )
            .collect(),
    )
}

fn followed_face(
    project: &Project,
    link: crate::model::AssemblyLinkId,
    id: FollowedFaceId,
) -> Option<&FollowedFace> {
    project
        .assembly_link(link)?
        .references
        .iter()
        .find(|r| r.id == id)
}

/// Replace each `BoardRef::FollowedFace { link, id }` with the board-sketch
/// entity (`BoardRef::Board(face.sketch)`) that holds its fixed trace, so the
/// sketch solver constrains parts directly against that fixed geometry.
fn resolve_followed_faces(project: &Project, d: &PartDimension) -> PartDimension {
    let mut out = d.clone();
    for r in &mut out.refs {
        if let BoardRef::FollowedFace { link, id } = r
            && let Some(face) = followed_face(project, *link, *id)
        {
            *r = BoardRef::Board(face.sketch.clone());
        }
    }
    out
}

/// How one reference resolves now (§5.5): a 3D model reference as its
/// host trace says ([`model::status`]), a followed face as its assembly link
/// snapshot says; any other one is found or lost.
pub fn reference_status(
    project: &Project,
    ids: Option<&BTreeSet<SketchRef>>,
    r: &BoardRef,
) -> ReferenceStatus {
    match r {
        BoardRef::Board(b) => {
            if ids.is_none_or(|ids| ids.contains(b)) {
                ReferenceStatus::Resolved
            } else {
                ReferenceStatus::Lost
            }
        }
        BoardRef::FollowedFace { link, id } => match followed_face(project, *link, *id) {
            Some(face) if ids.is_none_or(|ids| ids.contains(&face.sketch)) => face.status,
            _ => ReferenceStatus::Lost,
        },
        BoardRef::Part(f) if f.is_model() => {
            if !features::target_exists(project, f.target()) {
                return ReferenceStatus::Lost;
            }
            model::status(project, f)
        }
        BoardRef::Part(f) => {
            if features::geometry(project, f).is_ok() {
                ReferenceStatus::Resolved
            } else {
                ReferenceStatus::Lost
            }
        }
    }
}

/// Whether every reference of `d` resolves.
fn resolves(project: &Project, ids: Option<&BTreeSet<SketchRef>>, d: &PartDimension) -> bool {
    d.refs
        .iter()
        .all(|r| reference_status(project, ids, r) == ReferenceStatus::Resolved)
}

/// The words for a target: a part's designator, a fill's or keepout's
/// name.
fn target_words(project: &Project, target: ConstraintTarget) -> String {
    match target {
        ConstraintTarget::Placement(id) => super::outline::part_name(project, id),
        ConstraintTarget::Fill(id) => project
            .fill(id)
            .map_or_else(|| "A fill".into(), |f| format!("Fill {}", f.name)),
        ConstraintTarget::Keepout(id) => project
            .keepout(id)
            .map_or_else(|| "A keepout".into(), |k| format!("Keepout {}", k.name)),
    }
}

fn objects_of(target: ConstraintTarget) -> Vec<ObjectRef> {
    match target {
        ConstraintTarget::Placement(id) => vec![ObjectRef::Instance { id }],
        ConstraintTarget::Fill(_) | ConstraintTarget::Keepout(_) => vec![ObjectRef::Board],
    }
}

/// Reference findings: [`REFERENCE_LOST`] and [`REFERENCE_INEXACT`], one per
/// unresolved reference. A lost reference keeps the poses it gave (its
/// dimension stops driving) and blocks fabrication output.
pub fn checks(project: &Project) -> Vec<Finding> {
    let mut out = Vec::new();
    if project.part_dimensions.is_empty() {
        return out;
    }
    let ids = board_ids(project);
    for d in project.part_dimensions.iter() {
        // Whom the dimension holds: the first live target it names.
        let target = targets_of(d).find(|t| features::target_exists(project, *t));
        let who = target.map_or_else(|| "A part".into(), |t| target_words(project, t));
        for r in &d.refs {
            let status = reference_status(project, ids.as_ref(), r);
            if status == ReferenceStatus::Resolved {
                continue;
            }
            // A followed face that still exists in the assembly link (as Lost
            // or Inexact) is already reported by `interface::assembly_link::checks`
            // as `assembly.reference_lost` / `assembly.reference_inexact` (which
            // blocks publishing rather than fabrication output).
            if let BoardRef::FollowedFace { link, id } = r
                && followed_face(project, *link, *id).is_some()
            {
                continue;
            }
            let objects = target.map_or_else(|| vec![ObjectRef::Board], objects_of);
            if let BoardRef::Part(f) = r
                && f.is_model()
                && features::target_exists(project, f.target())
            {
                let (code, message) = model_words(project, f, status);
                out.push(Finding::new(code, message, objects));
                continue;
            }
            let message = match r {
                BoardRef::Board(_) => {
                    format!("{who} is dimensioned to board geometry that was deleted")
                }
                BoardRef::FollowedFace { .. } => {
                    format!("{who} is dimensioned to a missing followed face")
                }
                BoardRef::Part(f) if !features::target_exists(project, f.target()) => {
                    "A dimension names a part that is no longer on the board".into()
                }
                BoardRef::Part(FeatureRef::Pad { placement, .. }) => format!(
                    "{} is dimensioned by a pad it no longer has",
                    super::outline::part_name(project, *placement)
                ),
                BoardRef::Part(FeatureRef::Anchor { placement, name }) => format!(
                    "{} is dimensioned by anchor ‘{}’, which it no longer has",
                    super::outline::part_name(project, *placement),
                    name.0
                ),
                BoardRef::Part(FeatureRef::Datum {
                    placement,
                    name: Some(name),
                }) => format!(
                    "{} is dimensioned by datum ‘{}’, which it no longer has",
                    super::outline::part_name(project, *placement),
                    name.0
                ),
                BoardRef::Part(f) => format!(
                    "{} is dimensioned by a feature it no longer has",
                    target_words(project, f.target())
                ),
            };
            out.push(Finding::new(
                FindingCode::BoardReferenceLost,
                message,
                objects,
            ));
        }
    }
    out
}

/// "J1 · front face", "R5 · left end face" for a 3D model reference
/// ([`model::feature_term`]); its persistent name stays in the reference.
pub fn model_feature_words(project: &Project, f: &FeatureRef) -> String {
    model_feature_words_with(project, f, None, true)
}

/// [`model_feature_words`] for a reference picked but not yet stored, with
/// its trace in the part frame, and whether a face is an outside one
/// ([`model::feature_term_on`]).
pub fn model_feature_words_with(
    project: &Project,
    f: &FeatureRef,
    geometry: Option<&FeatureGeometry>,
    outer: bool,
) -> String {
    let name = target_words(project, f.target());
    let term = model::feature_term_on(project, f, geometry, outer).unwrap_or_else(|| {
        match f {
            FeatureRef::Edge { .. } | FeatureRef::Vertex { .. } => "model edge",
            _ => "model face",
        }
        .into()
    });
    format!("{name} · {term}")
}

/// The finding code and words of an unresolved 3D model reference.
fn model_words(
    project: &Project,
    f: &FeatureRef,
    status: ReferenceStatus,
) -> (FindingCode, String) {
    let what = model_feature_words(project, f);
    let why = model::find(project, f)
        .map(|t| t.note.trim_end_matches('.').to_owned())
        .filter(|n| !n.is_empty());
    match (status, why) {
        (ReferenceStatus::Inexact, Some(why)) => (
            FindingCode::BoardReferenceInexact,
            format!("{what} may not be the face it was: {why}; pick it again"),
        ),
        (ReferenceStatus::Inexact, None) => (
            FindingCode::BoardReferenceInexact,
            format!("{what} may not be the face it was; pick it again"),
        ),
        // The host's reason already names it ("J1 · top face is parallel
        // to the board; …").
        (_, Some(why)) if why.starts_with(&what) => (FindingCode::BoardReferenceLost, why),
        (_, Some(why)) => (
            FindingCode::BoardReferenceLost,
            format!("{what} is lost: {why}"),
        ),
        (_, None) => (FindingCode::BoardReferenceLost, format!("{what} is lost")),
    }
}

/// A stable key for a target, for ordered maps.
fn key(t: ConstraintTarget) -> (u8, Id) {
    match t {
        ConstraintTarget::Placement(id) => (0, id),
        ConstraintTarget::Fill(id) => (1, id),
        ConstraintTarget::Keepout(id) => (2, id),
    }
}

/// One connected component of dimensioned targets: the targets (in first
/// mention order) and the live dimensions among them.
#[derive(Clone, Debug)]
struct Component {
    targets: Vec<ConstraintTarget>,
    dimensions: Vec<PartDimension>,
}

fn targets_of(d: &PartDimension) -> impl Iterator<Item = ConstraintTarget> + '_ {
    d.refs.iter().filter_map(|r| match r {
        BoardRef::Part(f) => Some(f.target()),
        _ => None,
    })
}

fn find(parent: &mut [usize], mut i: usize) -> usize {
    while let Some(&p) = parent.get(i) {
        if p == i {
            break;
        }
        let grand = parent.get(p).copied().unwrap_or(p);
        if let Some(slot) = parent.get_mut(i) {
            *slot = grand;
        }
        i = p;
    }
    i
}

/// Group the live (fully resolving) dimensions into connected components:
/// two targets are connected when a dimension names both.
fn components(project: &Project) -> Vec<Component> {
    let ids = board_ids(project);
    let live: Vec<&PartDimension> = project
        .part_dimensions
        .iter()
        .filter(|d| resolves(project, ids.as_ref(), d))
        .collect();
    let mut index: BTreeMap<(u8, Id), usize> = BTreeMap::new();
    let mut targets: Vec<ConstraintTarget> = Vec::new();
    let mut parent: Vec<usize> = Vec::new();
    for d in &live {
        let mut first = None;
        for t in targets_of(d) {
            let i = *index.entry(key(t)).or_insert_with(|| {
                targets.push(t);
                parent.push(parent.len());
                parent.len() - 1
            });
            match first {
                None => first = Some(i),
                Some(f) => {
                    let (a, b) = (find(&mut parent, f), find(&mut parent, i));
                    if a != b
                        && let Some(slot) = parent.get_mut(b)
                    {
                        *slot = a;
                    }
                }
            }
        }
    }
    let mut groups: BTreeMap<usize, Component> = BTreeMap::new();
    for (i, t) in targets.iter().enumerate() {
        let root = find(&mut parent, i);
        groups
            .entry(root)
            .or_insert_with(|| Component {
                targets: Vec::new(),
                dimensions: Vec::new(),
            })
            .targets
            .push(*t);
    }
    for d in live {
        let Some(t) = targets_of(d).next() else {
            continue;
        };
        let Some(&i) = index.get(&key(t)) else {
            continue;
        };
        let root = find(&mut parent, i);
        if let Some(g) = groups.get_mut(&root) {
            g.dimensions.push(d.clone());
        }
    }
    groups.into_values().collect()
}

/// A target's pose on the board now and whether it is mirrored; `None`
/// when it is gone.
fn pose_of(project: &Project, target: ConstraintTarget) -> Option<(PartPose, bool)> {
    let at = |position: Point| PartPose {
        position,
        rotation_deg: 0.0,
    };
    match target {
        ConstraintTarget::Placement(id) => project.placement_of(id).map(|p| {
            (
                PartPose {
                    position: p.position_mm(),
                    rotation_deg: p.rotation_deg(),
                },
                p.layer == crate::model::Layer::Bottom,
            )
        }),
        ConstraintTarget::Fill(id) => project
            .fill(id)
            .map(|f| (at(f.outline.start.to_mm_f64()), false)),
        ConstraintTarget::Keepout(id) => project
            .keepout(id)
            .map(|k| (at(k.outline.start.to_mm_f64()), false)),
    }
}

/// The solve inputs of a component's targets in `project`, with every
/// feature its dimensions name; `None` when a target or feature is gone.
fn solve_parts(project: &Project, c: &Component) -> Option<Vec<SolvePart>> {
    let mut parts = Vec::with_capacity(c.targets.len());
    for t in &c.targets {
        let (pose, mirrored) = pose_of(project, *t)?;
        let mut features: Vec<(FeatureRef, FeatureGeometry)> = Vec::new();
        for d in &c.dimensions {
            for r in &d.refs {
                if let BoardRef::Part(f) = r
                    && f.target() == *t
                    && !features.iter().any(|(g, _)| g == f)
                {
                    features.push((f.clone(), features::geometry(project, f).ok()?));
                }
            }
        }
        parts.push(SolvePart {
            target: *t,
            pose,
            mirrored,
            features,
        });
    }
    Some(parts)
}

/// Whether nothing a dimensioned pose depends on can have changed: the
/// board, the dimensions, the targets and the library they resolve in.
fn untouched(before: &Project, after: &Project) -> bool {
    // A shared section is unchanged when both handles point at the same
    // value (an edit copies the section it writes).
    fn same<T>(a: &T, b: &T) -> bool {
        std::ptr::eq(a, b)
    }
    let (a, b) = (&before.library, &after.library);
    before.board_size == after.board_size
        && before.board_shape == after.board_shape
        && same(&*before.assembly_links, &*after.assembly_links)
        && same(&*before.part_dimensions, &*after.part_dimensions)
        && same(&*before.placements, &*after.placements)
        && same(&*before.instances, &*after.instances)
        && same(&*before.fills, &*after.fills)
        && same(&*before.keepouts, &*after.keepouts)
        && same(&*a.components, &*b.components)
        && same(&*a.packages, &*b.packages)
        && same(&*a.footprints, &*b.footprints)
        && same(&*a.bindings, &*b.bindings)
}

/// The board the parts solve holds fixed: the sketch, or the evaluator's
/// sketch of a rectangle board. That one is four lines and is not kept, so
/// no fit of free-form curves enters it and it needs no fab profile.
pub fn board_sketch<'a>(
    project: &'a Project,
    evaluator: &dyn super::outline::BoardShapeEvaluator,
) -> Result<Cow<'a, BoardSketch>> {
    Ok(match &project.board_shape {
        BoardShape::Sketch(s) => Cow::Borrowed(&**s),
        BoardShape::Rectangle => Cow::Owned(evaluator.rectangle(
            project.board_size_mm(),
            *crate::rules::OUTLINE_FIT_RANGE_MM.start(),
        )?),
    })
}

/// How far two poses may differ and count as the same, mm or degrees.
const SAME: f64 = 1e-9;

fn same_position(a: Point, b: Point) -> bool {
    let near = |x: f64, y: f64| (x - y).abs() <= SAME * x.abs().max(y.abs()).max(1.0);
    near(a[0], b[0]) && near(a[1], b[1])
}

fn same_angle(a: f64, b: f64) -> bool {
    let d = (a - b).rem_euclid(360.0);
    d <= SAME || 360.0 - d <= SAME
}

fn same_pose(a: &PartPose, b: &PartPose) -> bool {
    same_position(a.position, b.position) && same_angle(a.rotation_deg, b.rotation_deg)
}

/// What solving one component found.
struct Solved {
    parts: Vec<SolvePart>,
    drags: Vec<PartDrag>,
    solution: PartsSolution,
}

/// Solve one component as `follow` does: each target starts at its pose in
/// `before`, and a target `project` moved from there is dragged to where it
/// was put.
fn solve_component(
    before: &Project,
    project: &Project,
    c: &Component,
    board: &BoardSketch,
    evaluator: &dyn super::outline::BoardShapeEvaluator,
) -> Result<Solved> {
    let mut parts = solve_parts(project, c).ok_or_else(|| {
        Error::NotFound("layout.dimension_reference: a dimensioned part is gone".into())
    })?;
    let mut drags = Vec::new();
    for p in &mut parts {
        if let Some((stored, _)) = pose_of(before, p.target)
            && !same_pose(&stored, &p.pose)
        {
            drags.push(PartDrag {
                target: p.target,
                to: p.pose,
            });
            p.pose = stored;
        }
    }
    let previous_board = match &before.board_shape {
        BoardShape::Sketch(prev) if prev.as_ref() != board => Some(prev.as_ref()),
        _ => None,
    };
    let resolved_dims: Vec<PartDimension> = c
        .dimensions
        .iter()
        .map(|d| resolve_followed_faces(project, d))
        .collect();
    let solution = evaluator.solve_parts(&PartsRequest {
        board,
        previous_board,
        parts: &parts,
        dimensions: &resolved_dims,
        drags: &drags,
    })?;
    if matches!(
        solution.status,
        SolveStatus::OverConstrained | SolveStatus::Failed
    ) {
        // The dimensions this operation added or changed.
        let new: Vec<Id> = c
            .dimensions
            .iter()
            .filter(|d| !before.part_dimensions.iter().any(|b| b == *d))
            .map(|d| d.id)
            .collect();
        return Err(Error::Conflict(conflict_message(
            project,
            board,
            &c.dimensions,
            &new,
            &solution,
        )));
    }
    Ok(Solved {
        parts,
        drags,
        solution,
    })
}

/// Solve the dimensioned parts an operation touched (after the board
/// solve), taking the project from `before` to `project`. A part that a
/// command moved away from where its dimensions put it is dragged by the
/// solver: it slides as far as its free degrees of freedom let it. A move
/// that cannot land (the part cannot move that way at all) is refused in
/// [`held_message`]'s words, and dimensions that do not solve together
/// refuse the operation. Returns the parts the solve placed, for [`carry`]
/// to bring their copper along.
///
/// While the board's solve is not current (`BoardSketch::current`) nothing is
/// placed: the parts stay with the stored shape and values, a command that
/// would move them is refused, and the edit that makes the outline valid
/// places them all. A board edit is still refused when the parts do not
/// solve on it.
pub fn follow(
    before: &Project,
    project: &mut Project,
    evaluator: Option<&dyn super::outline::BoardShapeEvaluator>,
) -> Result<Vec<Id>> {
    if untouched(before, project) {
        return Ok(Vec::new());
    }
    // The 3D model references first: a new package revision re-traces
    // them, and one that no longer resolves stops driving.
    model::refresh(project, evaluator, &[])?;
    if project.part_dimensions.is_empty() {
        return Ok(Vec::new());
    }
    let invalid = project.board_shape.invalid();
    let board_changed =
        before.board_size != project.board_size || before.board_shape != project.board_shape;
    let before_ids = board_ids(before);
    let mut touched = Vec::new();
    for c in components(project) {
        if !board_changed || invalid.is_some() {
            let same_dims = c.dimensions.iter().all(|d| {
                let resolved_now = resolve_followed_faces(project, d);
                before.part_dimensions.iter().any(|b| {
                    b.id == d.id
                        && resolves(before, before_ids.as_ref(), b)
                        && resolve_followed_faces(before, b) == resolved_now
                })
            });
            let parts_now = solve_parts(project, &c);
            if same_dims && parts_now.is_some() && solve_parts(before, &c) == parts_now {
                if board_changed {
                    let evaluator = evaluator.ok_or_else(needs_evaluator)?;
                    let board = board_sketch(project, evaluator)?;
                    solve_component(before, project, &c, &board, evaluator)?;
                }
                continue;
            }
        }
        touched.push(c);
    }
    if touched.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(why) = invalid {
        return Err(Error::Conflict(format!(
            "layout.dimension_outline: the board outline is not valid: {why} Parts held by \
             dimensions, and their dimensions, wait until it is"
        )));
    }
    let evaluator = evaluator.ok_or_else(needs_evaluator)?;
    let mut placed = Vec::new();
    let board = board_sketch(project, evaluator)?.into_owned();
    for c in touched {
        let Solved {
            parts,
            drags,
            solution,
        } = solve_component(before, project, &c, &board, evaluator)?;
        for drag in &drags {
            let stored = parts
                .iter()
                .find(|p| p.target == drag.target)
                .map(|p| p.pose);
            let solved = solution
                .poses
                .iter()
                .find(|(t, _)| *t == drag.target)
                .map(|(_, p)| *p);
            let (Some(stored), Some(solved)) = (stored, solved) else {
                continue;
            };
            let moved = !same_position(drag.to.position, stored.position);
            let turned = !same_angle(drag.to.rotation_deg, stored.rotation_deg);
            let verb = if moved && same_position(solved.position, stored.position) {
                Some("move")
            } else if turned && same_angle(solved.rotation_deg, stored.rotation_deg) {
                Some("turn")
            } else {
                None
            };
            if let Some(verb) = verb {
                let at = held_at(project, &board, drag.target, &solution.measured);
                return Err(Error::Conflict(held_message(
                    &target_words(project, drag.target),
                    at.as_deref(),
                    verb,
                )));
            }
        }
        for (target, pose) in &solution.poses {
            place(project, *target, pose)?;
            if let ConstraintTarget::Placement(id) = target {
                placed.push(*id);
            }
        }
    }
    Ok(placed)
}

/// The parts the solve put over the board's edge, for a person to be told
/// at once: those with a pad beyond the outline (as
/// `board.outside_outline` judges it) in `solved` that had none `before`,
/// and stand elsewhere than the edit `asked`. One line per dimension that
/// did it: the one without which the part stays where it was asked. A distance
/// holds the part's feature, not the side of the edge the part lies on, so
/// a flipped or turned part can satisfy it from outside.
pub fn put_over_edge(
    before: &Project,
    asked: &Project,
    solved: &Project,
    evaluator: Option<&dyn super::outline::BoardShapeEvaluator>,
) -> Vec<String> {
    let displaced: BTreeSet<Id> = solved
        .placements
        .iter()
        .filter(|p| {
            asked
                .placement_of(p.instance)
                .is_some_and(|a| !same_position(a.position_mm(), p.position_mm()))
        })
        .map(|p| p.instance)
        .collect();
    let Some(evaluator) = evaluator.filter(|_| !displaced.is_empty()) else {
        return Vec::new();
    };
    let over = |project: &Project| -> BTreeSet<Id> {
        let edges = super::board_edge::BoardEdges::of(project);
        super::placed_pads(project)
            .iter()
            .filter(|p| displaced.contains(&p.instance))
            .filter(|p| {
                let ring = super::CopperRing::of_placed_pad(p);
                matches!(
                    edges.verdict(&ring, 0.0),
                    super::board_edge::EdgeVerdict::Outside
                )
            })
            .map(|p| p.instance)
            .collect()
    };
    let parts: Vec<Id> = over(solved).difference(&over(before)).copied().collect();
    let Ok(board) = board_sketch(solved, evaluator) else {
        return Vec::new();
    };
    let mut by: Vec<(Option<PartDimension>, Vec<Id>)> = Vec::new();
    for id in parts {
        let found = put_by(before, asked, id, &board, evaluator, &by);
        match by.iter_mut().find(|(d, _)| *d == found) {
            Some((_, ids)) => ids.push(id),
            None => by.push((found, vec![id])),
        }
    }
    by.into_iter()
        .map(|(d, ids)| {
            let first = ids
                .first()
                .map(|id| super::outline::part_name(solved, *id))
                .unwrap_or_default();
            let who = match ids.len() {
                0 | 1 => format!("{first} extends"),
                n => format!("{first} and {} more extend", n - 1),
            };
            let why = d.map_or_else(
                || "held there by dimensions".to_owned(),
                |d| dimension_words(solved, &board, &d),
            );
            format!("{who} beyond the board: {why}")
        })
        .collect()
}

/// The dimension that put `id` elsewhere than `asked` has it: one without
/// which it stays there. The ones found already are tried first.
fn put_by(
    before: &Project,
    asked: &Project,
    id: Id,
    board: &BoardSketch,
    evaluator: &dyn super::outline::BoardShapeEvaluator,
    found: &[(Option<PartDimension>, Vec<Id>)],
) -> Option<PartDimension> {
    let target = ConstraintTarget::Placement(id);
    let at = asked.placement_of(id)?.position_mm();
    let c = component_of(asked, target)?;
    let known = found.iter().filter_map(|(d, _)| d.as_ref());
    known
        .chain(c.dimensions.iter().filter(|d| !d.reference))
        .find(|d| {
            let mut without = c.clone();
            without.dimensions.retain(|o| o.id != d.id);
            solve_component(before, asked, &without, board, evaluator).is_ok_and(|s| {
                s.solution
                    .poses
                    .iter()
                    .any(|(t, pose)| *t == target && same_position(pose.position, at))
            })
        })
        .cloned()
}

/// The pose that puts `instance` on the other side where its dimensions
/// keep it: mirrored in place or turned by 180° with it, whichever leaves
/// it at its position (a part held by a face on an edge keeps the face on
/// that edge). `None` for a part no live dimension names, and when neither
/// does: the flip is then asked for in place, and the engine places or
/// refuses it.
pub fn flipped(
    project: &Project,
    instance: Id,
    evaluator: &dyn super::outline::BoardShapeEvaluator,
) -> Option<PartPose> {
    let target = ConstraintTarget::Placement(instance);
    let c = component_of(project, target)?;
    let board = board_sketch(project, evaluator).ok()?;
    let here = project.placement_of(instance)?;
    [0.0, 180.0].into_iter().find_map(|turn| {
        let to = PartPose {
            position: here.position_mm(),
            rotation_deg: (here.rotation_deg() + turn).rem_euclid(360.0),
        };
        let mut moved = project.clone();
        let p = moved
            .placements
            .iter_mut()
            .find(|p| p.instance == instance)?;
        p.layer = match p.layer {
            crate::model::Layer::Top => crate::model::Layer::Bottom,
            crate::model::Layer::Bottom => crate::model::Layer::Top,
        };
        p.rotation_mdeg = crate::units::Angle::from_degrees_f64_rounded(to.rotation_deg).ok()?;
        let solved = solve_component(project, &moved, &c, &board, evaluator).ok()?;
        let pose = solved.solution.poses.iter().find(|(t, _)| *t == target)?.1;
        same_pose(&pose, &to).then_some(to)
    })
}

/// Put a target at a solved pose (a fill or keepout only translates).
fn place(project: &mut Project, target: ConstraintTarget, pose: &PartPose) -> Result<()> {
    if !pose.valid() {
        return Err(Error::Invalid(
            "layout.dimension: the dimensions put a part out of range".into(),
        ));
    }
    match target {
        ConstraintTarget::Placement(id) => {
            let pos = crate::units::PointNm::from_mm_f64_rounded(pose.position)?;
            let rot = crate::units::Angle::from_degrees_f64_rounded(pose.rotation_deg)?;
            let changed = project
                .placement_of(id)
                .is_some_and(|p| p.position != pos || p.rotation_mdeg != rot);
            if changed && let Some(p) = project.placements.iter_mut().find(|p| p.instance == id) {
                p.position = pos;
                p.rotation_mdeg = rot;
            }
        }
        ConstraintTarget::Fill(id) => {
            let pos = crate::units::PointNm::from_mm_f64_rounded(pose.position)?;
            let changed = project.fill(id).is_some_and(|f| f.outline.start != pos);
            if changed && let Some(f) = project.fills.iter_mut().find(|f| f.id == id) {
                translate(&mut f.outline, pose.position)?;
            }
        }
        ConstraintTarget::Keepout(id) => {
            let pos = crate::units::PointNm::from_mm_f64_rounded(pose.position)?;
            let changed = project.keepout(id).is_some_and(|k| k.outline.start != pos);
            if changed && let Some(k) = project.keepouts.iter_mut().find(|k| k.id == id) {
                translate(&mut k.outline, pose.position)?;
            }
        }
    }
    Ok(())
}

/// Move an outline so it starts at `to`.
fn translate(outline: &mut Outline, to: Point) -> Result<()> {
    let start_mm = outline.start.to_mm_f64();
    let d = [to[0] - start_mm[0], to[1] - start_mm[1]];
    let shift = |p: crate::units::PointNm| -> Result<crate::units::PointNm> {
        let pm = p.to_mm_f64();
        let next = [pm[0] + d[0], pm[1] + d[1]];
        if !point_valid(next) {
            return Err(Error::Invalid(
                "layout.dimension: the dimensions put an outline out of range".into(),
            ));
        }
        crate::units::PointNm::from_mm_f64_rounded(next)
    };
    outline.start = crate::units::PointNm::from_mm_f64_rounded(to)?;
    for s in &mut outline.segments {
        match s {
            Segment::Line { to } => *to = shift(*to)?,
            Segment::Arc(arc) => {
                arc.end = shift(arc.end)?;
                arc.centre = shift(arc.centre)?;
            }
        }
    }
    Ok(())
}

/// The component holding `target`, if a live dimension names it.
fn component_of(project: &Project, target: ConstraintTarget) -> Option<Component> {
    components(project)
        .into_iter()
        .find(|c| c.targets.contains(&target))
}

/// Which of a dimensioned target's degrees of freedom its dimensions leave
/// free, and the solve's measured values; `None` for a target no live
/// dimension names.
pub fn freedom(
    project: &Project,
    target: ConstraintTarget,
    evaluator: &dyn super::outline::BoardShapeEvaluator,
) -> Option<Result<(PartFreedom, Measured)>> {
    let c = component_of(project, target)?;
    let solve = || -> Result<(PartFreedom, Measured)> {
        let board = board_sketch(project, evaluator)?;
        let solved = solve_component(project, project, &c, &board, evaluator)?;
        let free = solved
            .solution
            .freedom
            .iter()
            .find(|(t, _)| *t == target)
            .map(|(_, f)| *f)
            .unwrap_or_default();
        Ok((free, solved.solution.measured))
    };
    Some(solve())
}

/// Where a drag of `instance` to `to` lands: the pose the engine's
/// `layout.move` would leave it at (a dimensioned part slides along what
/// holds it), for a canvas to preview. `None` for a part no live dimension
/// names (it lands where it is put).
pub fn landing(
    project: &Project,
    instance: Id,
    to: PartPose,
    evaluator: &dyn super::outline::BoardShapeEvaluator,
) -> Option<Result<PartPose>> {
    let target = ConstraintTarget::Placement(instance);
    let c = component_of(project, target)?;
    let mut moved = project.clone();
    if let Some(p) = moved.placements.iter_mut().find(|p| p.instance == instance) {
        let Ok(pos) = crate::units::PointNm::from_mm_f64_rounded(to.position) else {
            return Some(Err(Error::Invalid(
                "layout.dimension: the target position is out of range".into(),
            )));
        };
        let Ok(rot) = crate::units::Angle::from_degrees_f64_rounded(to.rotation_deg) else {
            return Some(Err(Error::Invalid(
                "layout.dimension: the target rotation is out of range".into(),
            )));
        };
        p.position = pos;
        p.rotation_mdeg = rot;
    }
    let solve = || -> Result<PartPose> {
        let board = board_sketch(project, evaluator)?;
        let solved = solve_component(project, &moved, &c, &board, evaluator)?;
        solved
            .solution
            .poses
            .iter()
            .find(|(t, _)| *t == target)
            .map(|(_, p)| *p)
            .ok_or_else(|| Error::NotFound("layout.dimension: the part was not solved".into()))
    };
    Some(solve())
}

/// Why no operation may move `instance`: its dimensions fix its position
/// (in [`held_message`]'s words). `None` for a part that can still move:
/// free, or dimensioned with a position left free (a drag slides it).
/// Without an evaluator a dimensioned part cannot be solved, so cannot
/// move.
pub fn held(
    project: &Project,
    instance: Id,
    evaluator: Option<&dyn super::outline::BoardShapeEvaluator>,
) -> Option<Error> {
    let target = ConstraintTarget::Placement(instance);
    let Some(evaluator) = evaluator else {
        return component_of(project, target).map(|_| needs_evaluator());
    };
    match freedom(project, target, evaluator)? {
        Ok((free, measured)) if !free.x && !free.y => {
            let at = board_sketch(project, evaluator)
                .ok()
                .and_then(|board| held_at(project, &board, target, &measured));
            Some(Error::Conflict(held_message(
                &target_words(project, target),
                at.as_deref(),
                "move",
            )))
        }
        Ok(_) => None,
        Err(e) => Some(e),
    }
}

/// The dimensions naming `target`, live or not.
pub fn dimensions_of(project: &Project, target: ConstraintTarget) -> Vec<&PartDimension> {
    project
        .part_dimensions
        .iter()
        .filter(|d| targets_of(d).any(|t| t == target))
        .collect()
}

/// How many objects dimensions hold: all of them, or those dimensioned to
/// one board curve.
pub fn dimensioned(project: &Project, to: Option<&SketchCurveId>) -> usize {
    match to {
        Some(c) => dimensioned_to(project, &[SketchRef::Curve(c.clone())]),
        None => held_count(project, |_| true),
    }
}

/// How many objects are dimensioned to any of these board points and curves.
pub fn dimensioned_to(project: &Project, any: &[SketchRef]) -> usize {
    held_count(project, |d| {
        d.refs.iter().any(|r| match r {
            BoardRef::Board(k) => any.contains(k),
            BoardRef::FollowedFace { link, id } => {
                followed_face(project, *link, *id).is_some_and(|f| any.contains(&f.sketch))
            }
            BoardRef::Part(_) => false,
        })
    })
}

fn held_count(project: &Project, by: impl Fn(&PartDimension) -> bool) -> usize {
    let mut targets = BTreeSet::new();
    for d in project.part_dimensions.iter().filter(|d| by(d)) {
        targets.extend(targets_of(d).map(key));
    }
    targets.len()
}

/// "the right edge" for the edge named `right`; a name that already says
/// "edge" is not doubled.
pub fn edge_words(name: &str) -> String {
    let name = name.trim();
    if name.to_lowercase().ends_with("edge") {
        format!("the {name}")
    } else {
        format!("the {name} edge")
    }
}

/// The named board edge a curve is, if any.
pub fn edge_name<'a>(board: &'a BoardSketch, curve: &SketchCurveId) -> Option<&'a str> {
    board
        .edges
        .iter()
        .find(|e| &e.curve == curve)
        .map(|e| e.name.0.as_str())
}

/// Where a part's dimensions hold it, as words, from its distances to
/// named board edges: "4 mm from the right edge", "on the left edge", "4 mm
/// from the right edge and 10 mm from the bottom edge". `measured` gives
/// the solved distances (mm); a distance it lacks is read from a plain
/// value, or the words say "to the right edge". `None` when no distance
/// names a board edge.
pub fn held_at(
    project: &Project,
    board: &BoardSketch,
    target: ConstraintTarget,
    measured: &[(Id, f64)],
) -> Option<String> {
    let mut words = Vec::new();
    for d in dimensions_of(project, target) {
        if d.reference || !matches!(d.kind, PartRelation::Dim(DimKind::Distance)) {
            continue;
        }
        let Some(edge) = d.refs.iter().find_map(|r| match r {
            BoardRef::Board(SketchRef::Curve(c)) => edge_name(board, c).map(edge_words),
            BoardRef::FollowedFace { link, id } => followed_face(project, *link, *id)
                .map(|f| format!("the linked design's {}", f.name)),
            _ => None,
        }) else {
            continue;
        };
        let value = measured
            .iter()
            .find(|(id, _)| *id == d.id)
            .map(|(_, v)| *v)
            .or(match &d.value {
                Some(DimValue::Fixed(v)) => Some(*v),
                _ => None,
            });
        words.push(match value {
            Some(v) if v.abs() <= 5e-4 => format!("on {edge}"),
            Some(v) => format!("{} mm from {edge}", super::limits::mm(v.abs())),
            None => format!("to {edge}"),
        });
    }
    match words.as_slice() {
        [] => None,
        [one] => Some(one.clone()),
        [a, b, ..] => Some(format!("{a} and {b}")),
    }
}

/// The refusal for a part its dimensions hold, as one message line: "R1 is
/// held 4 mm from the right edge; edit or delete its dimensions to move
/// it". `at` is [`held_at`]'s words; `verb` is what was refused ("move",
/// "turn"). Too long a line drops where it is held, then the name, so the
/// way out always shows.
pub fn held_message(name: &str, at: Option<&str>, verb: &str) -> String {
    let mut lines = Vec::new();
    if let Some(at) = at {
        lines.push(format!(
            "{name} is held {at}; edit or delete its dimensions to {verb} it"
        ));
    }
    let way_out = format!("edit or delete one to {verb} it");
    lines.push(format!("{name} is held by its dimensions; {way_out}"));
    lines.push(format!("It is held by its dimensions; {way_out}"));
    lines
        .into_iter()
        .find(|m| m.chars().count() <= crate::diagnostics::MAX_LINE)
        .unwrap_or_else(|| format!("Held by its dimensions; edit or delete one to {verb} it"))
}

/// A reference in words, for a refusal.
fn reference_words(project: &Project, board: &BoardSketch, r: &BoardRef) -> String {
    match r {
        BoardRef::Board(SketchRef::Curve(c)) => {
            edge_name(board, c).map_or_else(|| "a board curve".into(), edge_words)
        }
        BoardRef::Board(SketchRef::Point(p)) if board.holes.iter().any(|h| h.center == *p) => {
            "a mounting hole".into()
        }
        BoardRef::Board(_) => "a board point".into(),
        BoardRef::FollowedFace { link, id } => followed_face(project, *link, *id)
            .map_or_else(|| "the linked design".into(), |f| f.name.clone()),
        BoardRef::Part(f) => {
            let name = target_words(project, f.target());
            match f {
                FeatureRef::Origin { .. } | FeatureRef::Datum { name: None, .. } => name,
                FeatureRef::Axis { axis, .. } => format!(
                    "{name}'s {} axis",
                    match axis {
                        PartAxis::X => "x",
                        PartAxis::Y => "y",
                    }
                ),
                FeatureRef::Pad { placement, pad, .. } => {
                    let label = super::pad_labels(project)
                        .get(&(*placement, *pad))
                        .cloned()
                        .unwrap_or_else(|| pad.0.to_string());
                    format!("{name} pad {label}")
                }
                FeatureRef::Courtyard { .. } => format!("{name}'s courtyard"),
                FeatureRef::Anchor { name: anchor, .. } => format!("{name}'s ‘{}’", anchor.0),
                FeatureRef::Datum {
                    name: Some(datum), ..
                } => format!("{name}'s {}", datum.0),
                FeatureRef::Face { .. } | FeatureRef::Edge { .. } | FeatureRef::Vertex { .. } => {
                    model_feature_words(project, f)
                }
            }
        }
    }
}

/// "R1 to the right edge (4 mm)".
fn dimension_words(project: &Project, board: &BoardSketch, d: &PartDimension) -> String {
    let what = d
        .refs
        .iter()
        .map(|r| reference_words(project, board, r))
        .collect::<Vec<_>>()
        .join(" to ");
    let unit = match d.kind {
        PartRelation::Dim(DimKind::Angle) => "°",
        _ => " mm",
    };
    match &d.value {
        Some(DimValue::Fixed(v)) => format!("{what} ({}{unit})", super::limits::mm(*v)),
        Some(DimValue::Param(p)) => format!("{what} ({})", p.0),
        Some(DimValue::Expr(e)) => format!("{what} ({})", e.0),
        None => what,
    }
}

/// Why a component's dimensions do not solve, naming the ones that
/// conflict. When the operation added or changed dimensions (`new`), the
/// refusal names the new one and the existing ones it conflicts with: "J1's
/// Shell edge to the bottom edge (1 mm) conflicts with J1's Shell face to
/// the bottom edge (0 mm), which already holds J1; edit or delete that
/// dimension instead".
fn conflict_message(
    project: &Project,
    board: &BoardSketch,
    dimensions: &[PartDimension],
    new: &[Id],
    solution: &PartsSolution,
) -> String {
    let words = |ds: &[&PartDimension]| -> Vec<String> {
        ds.iter()
            .take(3)
            .map(|d| dimension_words(project, board, d))
            .collect()
    };
    let added: Vec<&PartDimension> = dimensions.iter().filter(|d| new.contains(&d.id)).collect();
    if let Some(first) = added.first() {
        // The existing dimensions it fails with, or else those holding the
        // same parts.
        let mut existing: Vec<&PartDimension> = dimensions
            .iter()
            .filter(|d| !new.contains(&d.id) && solution.failing.contains(&d.id))
            .collect();
        if existing.is_empty() {
            let held: Vec<ConstraintTarget> = targets_of(first).collect();
            existing = dimensions
                .iter()
                .filter(|d| !new.contains(&d.id) && targets_of(d).any(|t| held.contains(&t)))
                .collect();
        }
        let who = targets_of(first)
            .next()
            .map_or_else(|| "the part".into(), |t| target_words(project, t));
        let one = words(&added).join(" and ");
        return match words(&existing).as_slice() {
            [] => format!("layout.dimension_conflict: {one} cannot hold"),
            [single] => format!(
                "layout.dimension_conflict: {one} conflicts with {single}, which already holds \
                 {who}; edit or delete that dimension instead"
            ),
            many => format!(
                "layout.dimension_conflict: {one} conflicts with {}, which already hold {who}; \
                 edit or delete one of them instead",
                many.join(" and ")
            ),
        };
    }
    let failing: Vec<&PartDimension> = dimensions
        .iter()
        .filter(|d| solution.failing.contains(&d.id))
        .collect();
    let named = words(&failing);
    let why = solution
        .findings
        .first()
        .map(|f| f.message.clone())
        .unwrap_or_default();
    match named.as_slice() {
        [] if why.is_empty() => {
            "layout.dimension_conflict: these dimensions cannot all hold".into()
        }
        [] => format!("layout.dimension_conflict: {why}"),
        [one] => format!("layout.dimension_conflict: {one} cannot hold"),
        many => format!(
            "layout.dimension_conflict: {} cannot all hold",
            many.join(" and ")
        ),
    }
}

/// Structural bounds: 1–[`MAX_DIMENSION_REFS`] references each, finite values and picks,
/// well-formed names and expressions. A reference whose source is gone is a
/// check finding ([`REFERENCE_LOST`]), not an invalid document.
pub fn validate(project: &Project) -> Result<()> {
    let mut ids = BTreeSet::new();
    for d in project.part_dimensions.iter() {
        if !ids.insert(d.id) || !well_formed(d) {
            return Err(Error::Invalid(format!(
                "layout.dimension: part dimension {} needs 1–{MAX_DIMENSION_REFS} well-formed \
                 references and a finite value",
                d.id
            )));
        }
    }
    model::validate(project)
}

fn well_formed(d: &PartDimension) -> bool {
    let value = match &d.value {
        None => true,
        Some(DimValue::Fixed(v)) => v.is_finite(),
        Some(DimValue::Param(name)) => name.valid(),
        Some(DimValue::Expr(expr)) => expr.valid(),
    };
    let kind = match d.kind {
        PartRelation::PointAlong { at_ppm } => {
            at_ppm <= crate::model::dimension::POINT_ALONG_PPM_SCALE
        }
        PartRelation::Dim(_) | PartRelation::Geom(_) => true,
    };
    value
        && kind
        && (1..=MAX_DIMENSION_REFS).contains(&d.refs.len())
        && d.refs.iter().all(reference_well_formed)
}

fn reference_well_formed(r: &BoardRef) -> bool {
    match r {
        BoardRef::Board(_) | BoardRef::FollowedFace { .. } => true,
        BoardRef::Part(f) => match f {
            FeatureRef::Origin { .. }
            | FeatureRef::Axis { .. }
            | FeatureRef::Pad { .. }
            | FeatureRef::Courtyard { .. } => true,
            FeatureRef::Anchor { name, .. } => name.valid(),
            FeatureRef::Datum { name, .. } => name.as_ref().is_none_or(|n| n.valid()),
            FeatureRef::Face { face, .. } => face.body.valid() && face.face.valid(),
            FeatureRef::Edge { edge, .. } | FeatureRef::Vertex { edge, .. } => {
                edge.body.valid() && edge.edge.valid()
            }
        },
    }
}

/// Each dimension's measured value (mm or degrees), by id.
pub type Measured = Vec<(Id, f64)>;

/// A target's pose on the board: what the parts solve finds.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PartPose {
    pub position: Point,
    pub rotation_deg: f64,
}

impl PartPose {
    pub fn valid(&self) -> bool {
        point_valid(self.position) && self.rotation_deg.is_finite()
    }
}

/// One target of a parts solve, with every feature its dimensions name.
#[derive(Clone, Debug, PartialEq)]
pub struct SolvePart {
    pub target: ConstraintTarget,
    /// The stored pose: the start, and what an unconstrained degree of
    /// freedom keeps.
    pub pose: PartPose,
    /// On the bottom side: the part frame's y is mirrored.
    pub mirrored: bool,
    pub features: Vec<(FeatureRef, FeatureGeometry)>,
}

/// A command's move of a dimensioned target: the solver drags it toward
/// `to`, and its free degrees of freedom take `to`'s values.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PartDrag {
    pub target: ConstraintTarget,
    pub to: PartPose,
}

/// One connected component of dimensioned targets to solve.
#[derive(Clone, Copy, Debug)]
pub struct PartsRequest<'a> {
    /// The board after its solve; a rectangle board as the evaluator's
    /// rectangle sketch. Its points and curves are held fixed.
    pub board: &'a BoardSketch,
    /// The board before this edit, when the board sketch changed, so parts
    /// held to a moved edge stay on the same side of that edge even when the
    /// edge moves past their previous position in one step.
    pub previous_board: Option<&'a BoardSketch>,
    pub parts: &'a [SolvePart],
    /// The dimensions among them, with their values unevaluated (the host
    /// evaluates expressions against the board parameters). Only resolving
    /// ones: lost references never reach the solve.
    pub dimensions: &'a [PartDimension],
    /// The targets the operation moved.
    pub drags: &'a [PartDrag],
}

/// Which of a target's degrees of freedom its dimensions leave free (in
/// board axes; on a slanted edge both x and y read free).
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct PartFreedom {
    pub x: bool,
    pub y: bool,
    pub rotation: bool,
}

/// What a parts solve found.
#[derive(Clone, Debug, PartialEq)]
pub struct PartsSolution {
    /// One pose per requested target.
    pub poses: Vec<(ConstraintTarget, PartPose)>,
    /// Each dimension's measured value (mm or degrees), reference ones
    /// included.
    pub measured: Vec<(Id, f64)>,
    pub status: SolveStatus,
    /// Per target, what its dimensions leave free.
    pub freedom: Vec<(ConstraintTarget, PartFreedom)>,
    /// The dimensions a failed solve could not satisfy.
    pub failing: Vec<Id>,
    pub findings: Vec<Finding>,
}

#[cfg(test)]
mod tests;
