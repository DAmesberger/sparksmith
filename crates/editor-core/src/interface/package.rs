//! Package datums on the board (slice B2): a datum a package declares in
//! its model frame ([`PackageDatum`]), placed with its instance into the
//! board frame as [`DatumGeometry`] in millimetres, x and y on the board,
//! z up from the bottom face of the lowest dielectric (the stackup's).
//!
//! A part sits as the 3D board holds it (`layout::placement_transform` in
//! the plane, the seating plane on the top of its side's land copper): the
//! model frame moves by the package's model placement into the package
//! datum frame, turns over on the bottom (a rigid half turn about x), turns
//! by the placement angle and moves to the placement's position and its
//! side's seating height. Selection and the camera never reach here; the
//! geometry is derived from the document each time it is needed and never
//! stored.
use super::{DatumGeometry, Frame, Vec3};
use crate::diagnostics::{Error, Result};
use crate::geometry::Transform3;
use crate::ids::Id;
use crate::instances;
use crate::library::datum::{DatumName, DatumProfile, PackageDatum, PackageDatumGeometry};
use crate::library::{Outline, PackageDefinition, Segment};

use crate::model::Project;
use crate::units::{ArcDirection, ArcNm, Nm, PointNm};

/// A package datum of one placed instance, in the board frame.
#[derive(Clone, Debug, PartialEq)]
pub struct PlacedDatum {
    pub instance: Id,
    pub name: DatumName,
    /// Marked for the linked design (the `external_datums` rule exports it).
    pub external: bool,
    pub clearance_mm: Option<f64>,
    pub geometry: DatumGeometry,
}

/// Model frame → board frame of one placement (the layout's one
/// transform for a placed model).
pub use crate::layout::model_to_board;

/// `datum` placed by `to_board` (model → board).
pub fn placed_geometry(datum: &PackageDatum, to_board: &Transform3) -> DatumGeometry {
    let point = |p: [Nm; 3]| Vec3(to_board.apply(p.map(Nm::to_mm_f64)));
    let vector = |v: [f64; 3]| Vec3(to_board.apply_vector(v));
    let frame = |f: &crate::library::datum::DatumFrame| Frame {
        origin: point(f.origin_nm),
        x: vector(f.x),
        y: vector(f.y),
    };
    match &datum.geometry {
        PackageDatumGeometry::Frame { frame: f } => DatumGeometry::Frame { frame: frame(f) },
        PackageDatumGeometry::Plane { origin_nm, normal } => DatumGeometry::Plane {
            origin: point(*origin_nm),
            normal: vector(*normal),
        },
        PackageDatumGeometry::Axis {
            point_nm,
            direction,
            diameter_nm,
        } => DatumGeometry::Axis {
            point: point(*point_nm),
            direction: vector(*direction),
            diameter: diameter_nm.map(Nm::to_mm_f64),
        },
        PackageDatumGeometry::Profile { frame: f, profile } => DatumGeometry::Profile {
            frame: frame(f),
            loops: vec![outline(profile)],
        },
        PackageDatumGeometry::Volume {
            frame: f,
            profile,
            height_nm,
        } => DatumGeometry::Volume {
            frame: frame(f),
            loops: vec![outline(profile)],
            height: height_nm.to_mm_f64(),
        },
    }
}

/// A profile as one counter-clockwise loop in its frame's x–y plane,
/// centred on the origin: lines and quarter arcs, without zero-length
/// lines (a stadium has two straight sides).
pub fn outline(profile: &DatumProfile) -> Outline {
    let ([w, h], r) = profile.rect_mm();
    let hx = Nm::from_mm_f64_rounded(w / 2.0).unwrap_or(Nm::ZERO).get();
    let hy = Nm::from_mm_f64_rounded(h / 2.0).unwrap_or(Nm::ZERO).get();
    let r_nm = Nm::from_mm_f64_rounded(r)
        .unwrap_or(Nm::ZERO)
        .get()
        .clamp(0, hx.min(hy));
    let pt = |x: i64, y: i64| PointNm::new(Nm::const_new(x), Nm::const_new(y));
    let start = pt(-hx + r_nm, -hy);
    let corners = [
        (
            pt(hx - r_nm, -hy),
            pt(hx, -hy + r_nm),
            pt(hx - r_nm, -hy + r_nm),
        ),
        (
            pt(hx, hy - r_nm),
            pt(hx - r_nm, hy),
            pt(hx - r_nm, hy - r_nm),
        ),
        (
            pt(-hx + r_nm, hy),
            pt(-hx, hy - r_nm),
            pt(-hx + r_nm, hy - r_nm),
        ),
        (pt(-hx, -hy + r_nm), start, pt(-hx + r_nm, -hy + r_nm)),
    ];
    let mut segments = Vec::with_capacity(8);
    let mut at = start;
    for (line_to, arc_to, centre) in corners {
        if line_to != at {
            segments.push(Segment::Line { to: line_to });
        }
        if r_nm > 0 {
            segments.push(Segment::Arc(ArcNm {
                end: arc_to,
                centre,
                direction: ArcDirection::CounterClockwise,
            }));
            at = arc_to;
        } else {
            at = line_to;
        }
    }
    if at != start {
        segments.push(Segment::Line { to: start });
    }
    Outline { start, segments }
}

/// The datums `instance`'s package declares, in the board frame, in the
/// package's order. Refused when the instance is not on the board or has
/// no footprint and package; an instance whose package declares none has
/// none (nothing is inferred from its name or category).
pub fn instance_datums(project: &Project, instance: Id) -> Result<Vec<PlacedDatum>> {
    let lost = |what: &str| Error::NotFound(format!("interface.datum: {what}"));
    let placement = project
        .placement_of(instance)
        .ok_or_else(|| lost("the part is not on the board"))?;
    let package = package_of(project, instance).ok_or_else(|| lost("the part has no package"))?;
    let to_board = model_to_board(placement, package, &project.stackup)?;
    Ok(package
        .datums
        .iter()
        .map(|d| PlacedDatum {
            instance,
            name: d.name.clone(),
            external: d.external,
            clearance_mm: d.clearance_nm.map(Nm::to_mm_f64),
            geometry: placed_geometry(d, &to_board),
        })
        .collect())
}

/// Every placed instance's datums marked `external`, by instance in board
/// order: what the `external_datums` rule exports. Instances that do not
/// resolve to a package are skipped (their own findings report them).
pub fn external_datums(project: &Project) -> Vec<PlacedDatum> {
    project
        .placements
        .iter()
        .filter_map(|p| instance_datums(project, p.instance).ok())
        .flatten()
        .filter(|d| d.external)
        .collect()
}

fn package_of(project: &Project, instance: Id) -> Option<&PackageDefinition> {
    let instance = project.instance(instance)?;
    let physical = instances::resolve(&project.library, instance)
        .ok()?
        .physical?;
    Some(&physical.package.definition)
}

/// The datums `instance`'s package declares, in the board frame, for the
/// automatic rules, `interface.export` and `interface.list`: empty when the
/// part is not placed, has no package or cannot be seated (those report
/// themselves through their own findings).
pub fn placed(project: &Project, instance: Id) -> Vec<PlacedDatum> {
    instance_datums(project, instance).unwrap_or_default()
}
