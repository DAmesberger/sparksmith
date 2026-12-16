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
use crate::ids::{Id, PackageTerminalId, TerminalId};
use crate::instances;
use crate::library::datum::{DatumName, DatumProfile, PackageDatum, PackageDatumGeometry};
use crate::library::port::{ContactSide, Keying, MatingPort, PortInterface};
use crate::library::{BindingDefinition, Outline, PackageDefinition, Segment};
use crate::model::board::BoardFeatureId;
use crate::model::{CopperLayer, Layer, Project};
use crate::units::{ArcDirection, ArcNm, Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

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

/// What owns a placed mating port on a board.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlacedPortOwner {
    /// A mating port declared on a placed component's package.
    Component { instance: Id, designator: String },
    /// A synthesized clearance-hole port on one face of a board mounting hole.
    BoardHole {
        feature_id: BoardFeatureId,
        face: Layer,
    },
    /// A SolidCraft `NamedOrigin` extracted from a linked `.sc` mechanical design.
    Mechanical { name: String },
    /// A synthetic planar frame picked on a board or linked mechanical face.
    FaceFrame {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        face: Option<String>,
    },
}

/// One electrical contact of a placed mating port, in board coordinates (mm).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PlacedPortContact {
    pub index: u32,
    pub package_terminal: PackageTerminalId,
    pub component_terminal: Option<TerminalId>,
    pub designation: String,
    pub position_mm: [f64; 3],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact_side: Option<ContactSide>,
}

/// Insertion / clearance keepout of a placed mating port, in millimetres.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PlacedPortKeepout {
    pub aperture_mm: [f64; 2],
    pub corner_radius_mm: f64,
    pub reach_mm: f64,
}

/// A mating port placed in board coordinates (mm, z up from the bottom face
/// of the lowest dielectric).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PlacedPort {
    pub owner: PlacedPortOwner,
    pub name: String,
    /// Mating reference origin in board millimetres.
    pub origin_mm: [f64; 3],
    /// Outward mating / cable-exit / stud-extension unit vector (+Z).
    pub mating_axis: [f64; 3],
    /// Pin-1 → pin-N or keying reference unit vector (+X).
    pub index_axis: [f64; 3],
    /// Contact-side / ribbon-normal unit vector (+Y = `mating_axis × index_axis`).
    pub normal_axis: [f64; 3],
    pub interface: PortInterface,
    pub keying: Keying,
    pub engagement_mm: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keepout: Option<PlacedPortKeepout>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contacts: Vec<PlacedPortContact>,
    pub external: bool,
}

/// Transform a package `port` from model coordinates into board coordinates via
/// `to_board`, resolving electrical contacts through `binding` when available.
pub fn placed_port(
    owner: PlacedPortOwner,
    port: &MatingPort,
    package: &PackageDefinition,
    binding: Option<&BindingDefinition>,
    to_board: &Transform3,
) -> PlacedPort {
    let origin_mm = to_board.apply(port.frame.origin_mm());
    let mating_axis = to_board.apply_vector(port.frame.mating_axis);
    let index_axis = to_board.apply_vector(port.frame.index_axis);
    let normal_axis = to_board.apply_vector(port.frame.normal_axis());
    let keepout = port.keepout.map(|k| PlacedPortKeepout {
        aperture_mm: k.aperture_nm.map(Nm::to_mm_f64),
        corner_radius_mm: k.corner_radius_nm.to_mm_f64(),
        reach_mm: k.reach_nm.to_mm_f64(),
    });
    let contacts = port
        .contacts
        .iter()
        .map(|c| {
            let component_terminal = binding.and_then(|b| b.terminal_of(c.terminal));
            let designation = package
                .terminal(c.terminal)
                .map(|t| t.designation.clone())
                .unwrap_or_else(|| c.index.to_string());
            PlacedPortContact {
                index: c.index,
                package_terminal: c.terminal,
                component_terminal,
                designation,
                position_mm: to_board.apply(c.position_nm.map(Nm::to_mm_f64)),
                contact_side: c.contact_side,
            }
        })
        .collect();
    PlacedPort {
        owner,
        name: port.name.clone(),
        origin_mm,
        mating_axis,
        index_axis,
        normal_axis,
        interface: port.interface.clone(),
        keying: port.keying.clone(),
        engagement_mm: port.engagement_nm.to_mm_f64(),
        keepout,
        contacts,
        external: port.external,
    }
}

/// The mating ports declared by `instance`'s package, transformed into board
/// coordinates via [`model_to_board`] with each contact's component terminal
/// resolved through the instance's binding.
pub fn instance_ports(project: &Project, instance: Id) -> Result<Vec<PlacedPort>> {
    let lost = |what: &str| Error::NotFound(format!("Mating port: {what}."));
    let placement = project
        .placement_of(instance)
        .ok_or_else(|| lost("the part is not on the board"))?;
    let inst = project
        .instance(instance)
        .ok_or_else(|| lost("the component instance does not exist"))?;
    let physical = instances::resolve(&project.library, inst)?
        .physical
        .ok_or_else(|| lost("the part has no physical package"))?;
    let package = &physical.package.definition;
    let binding = &physical.binding.definition;
    let to_board = model_to_board(placement, package, &project.stackup)?;
    let owner = PlacedPortOwner::Component {
        instance,
        designator: inst.designator.clone(),
    };
    Ok(package
        .ports
        .iter()
        .map(|port| placed_port(owner.clone(), port, package, Some(binding), &to_board))
        .collect())
}

/// Synthesize Top and Bottom [`PortInterface::ClearanceHole`] mating ports on
/// every solved board mounting hole (`SolvedBoard::holes`).
pub fn board_feature_ports(project: &Project) -> Vec<PlacedPort> {
    let board = project.board();
    let top_z = project
        .stackup
        .copper_span(CopperLayer::Top)
        .map(|(_, hi)| hi)
        .unwrap_or_else(|| project.stackup.laminate_mm());
    let bottom_z = project
        .stackup
        .copper_span(CopperLayer::Bottom)
        .map(|(lo, _)| lo)
        .unwrap_or(0.0);
    let mut out = Vec::with_capacity(board.holes.len() * 2);
    for hole in &board.holes {
        let [x, y] = hole.at_mm();
        let interface = PortInterface::ClearanceHole {
            diameter_nm: hole.drill_nm,
            head_clearance_diameter_nm: hole.pad_diameter_nm,
            plated: hole.plated,
        };
        out.push(PlacedPort {
            owner: PlacedPortOwner::BoardHole {
                feature_id: hole.id,
                face: Layer::Top,
            },
            name: format!("hole_{}_top", hole.id.0),
            origin_mm: [x, y, top_z],
            mating_axis: [0.0, 0.0, 1.0],
            index_axis: [1.0, 0.0, 0.0],
            normal_axis: [0.0, 1.0, 0.0],
            interface: interface.clone(),
            keying: Keying::FreeRotation,
            engagement_mm: 0.0,
            keepout: None,
            contacts: Vec::new(),
            external: false,
        });
        out.push(PlacedPort {
            owner: PlacedPortOwner::BoardHole {
                feature_id: hole.id,
                face: Layer::Bottom,
            },
            name: format!("hole_{}_bottom", hole.id.0),
            origin_mm: [x, y, bottom_z],
            mating_axis: [0.0, 0.0, -1.0],
            index_axis: [1.0, 0.0, 0.0],
            normal_axis: [0.0, -1.0, 0.0],
            interface,
            keying: Keying::FreeRotation,
            engagement_mm: 0.0,
            keepout: None,
            contacts: Vec::new(),
            external: false,
        });
    }
    out
}

/// Every mating port on the board: all placed component ports (in placement
/// order) followed by all synthesized mounting-hole ports.
pub fn all_board_ports(project: &Project) -> Vec<PlacedPort> {
    let mut out: Vec<PlacedPort> = project
        .placements
        .iter()
        .filter_map(|p| instance_ports(project, p.instance).ok())
        .flatten()
        .collect();
    out.extend(board_feature_ports(project));
    out
}

#[cfg(test)]
mod port_tests {
    use super::*;
    use crate::library::port::{EntryOrientation, PortContact, PortFrame, PortKeepout, PortOrigin};
    use crate::model::board::{BoardShape, SolvedBoard, SolvedMountingHole};
    use crate::tests::support::{mdeg, nm, pt};

    fn assert_vec3_close(actual: [f64; 3], expected: [f64; 3]) {
        for i in 0..3 {
            assert!(
                (actual[i] - expected[i]).abs() < 1e-6,
                "axis {i}: got {}, expected {}",
                actual[i],
                expected[i]
            );
        }
    }

    #[test]
    fn instance_ports_transforms_top_and_bottom_layers_with_rotation() -> Result<()> {
        let mut seeded = crate::Engine::demo()?.project().clone();
        let placement_idx = 0;
        let inst_id = seeded.placements[placement_idx].instance;
        let inst = seeded
            .instance(inst_id)
            .ok_or_else(|| Error::NotFound("no instance".into()))?
            .clone();
        let pkg_ref = instances::resolve(&seeded.library, &inst)?
            .physical
            .ok_or_else(|| Error::NotFound("no physical".into()))?
            .package
            .id;

        // Attach a horizontal FFC port to this instance's published package.
        let pkg = seeded
            .library
            .packages
            .iter_mut()
            .find(|p| p.id == pkg_ref)
            .ok_or_else(|| Error::NotFound("no package".into()))?;
        pkg.definition.placement = crate::library::ModelPlacement::default();
        let t1 = pkg.definition.terminals[0].id;
        let t2 = pkg.definition.terminals[1].id;
        pkg.definition.ports.push(MatingPort {
            name: "ffc_slot".into(),
            frame: PortFrame {
                origin_nm: [nm(0.0), nm(-2.0), nm(1.0)],
                mating_axis: [0.0, -1.0, 0.0],
                index_axis: [1.0, 0.0, 0.0],
            },
            interface: PortInterface::FfcFpc {
                pitch_nm: nm(0.5),
                positions: 2,
                contact_side: ContactSide::Bottom,
                cable_thickness_min_nm: nm(0.27),
                cable_thickness_max_nm: nm(0.33),
                entry: EntryOrientation::Horizontal,
            },
            keying: Keying::Polarized,
            engagement_nm: nm(2.0),
            keepout: Some(PortKeepout {
                aperture_nm: [nm(4.0), nm(1.5)],
                corner_radius_nm: nm(0.1),
                reach_nm: nm(5.0),
            }),
            contacts: vec![
                PortContact {
                    index: 1,
                    terminal: t1,
                    position_nm: [nm(-0.25), nm(-1.0), nm(1.0)],
                    contact_side: Some(ContactSide::Bottom),
                },
                PortContact {
                    index: 2,
                    terminal: t2,
                    position_nm: [nm(0.25), nm(-1.0), nm(1.0)],
                    contact_side: Some(ContactSide::Bottom),
                },
            ],
            external: false,
            origin: PortOrigin::Generator,
        });

        // Place on Top at (10, 20) rotated +90° about Z.
        seeded.placements[placement_idx].position = pt([10.0, 20.0]);
        seeded.placements[placement_idx].rotation_mdeg = mdeg(90.0);
        seeded.placements[placement_idx].layer = Layer::Top;
        let top_seat =
            crate::layout::seat_height(&seeded.placements[placement_idx], &seeded.stackup)?;

        let top_ports = instance_ports(&seeded, inst_id)?;
        assert_eq!(top_ports.len(), 1);
        let tp = &top_ports[0];
        assert_eq!(tp.name, "ffc_slot");
        assert!(matches!(
            &tp.owner,
            PlacedPortOwner::Component { instance, .. } if *instance == inst_id
        ));
        // Model (0, -2, 1) rotated +90° about Z -> (+2, 0, 1), translated by (10, 20, top_seat)
        assert_vec3_close(tp.origin_mm, [12.0, 20.0, top_seat + 1.0]);
        // Model mating_axis (0, -1, 0) rotated +90° -> (+1, 0, 0)
        assert_vec3_close(tp.mating_axis, [1.0, 0.0, 0.0]);
        // Model index_axis (1, 0, 0) rotated +90° -> (0, 1, 0)
        assert_vec3_close(tp.index_axis, [0.0, 1.0, 0.0]);
        // Model normal_axis = mating × index = (0, 0, 1) -> stays (0, 0, 1)
        assert_vec3_close(tp.normal_axis, [0.0, 0.0, 1.0]);
        assert_eq!(tp.contacts.len(), 2);
        assert!(tp.contacts[0].component_terminal.is_some());
        assert!(tp.contacts[1].component_terminal.is_some());
        // Contact 1: (-0.25, -1.0, 1.0) rotZ(90) -> (+1.0, -0.25, 1.0) + (10, 20, top_seat)
        assert_vec3_close(tp.contacts[0].position_mm, [11.0, 19.75, top_seat + 1.0]);

        // Place on Bottom at (10, 20) rotated +90° about Z:
        // First Rx(180): (x, y, z) -> (x, -y, -z); then Rz(90): (x, -y, -z) -> (y, x, -z).
        seeded.placements[placement_idx].layer = Layer::Bottom;
        let bot_seat =
            crate::layout::seat_height(&seeded.placements[placement_idx], &seeded.stackup)?;
        let bot_ports = instance_ports(&seeded, inst_id)?;
        let bp = &bot_ports[0];
        // Model (0, -2, 1) -> Rx(180) -> (0, 2, -1) -> Rz(90) -> (-2, 0, -1) + (10, 20, bot_seat)
        assert_vec3_close(bp.origin_mm, [8.0, 20.0, bot_seat - 1.0]);
        // mating_axis (0, -1, 0) -> Rx(180) -> (0, 1, 0) -> Rz(90) -> (-1, 0, 0)
        assert_vec3_close(bp.mating_axis, [-1.0, 0.0, 0.0]);
        // index_axis (1, 0, 0) -> Rx(180) -> (1, 0, 0) -> Rz(90) -> (0, 1, 0)
        assert_vec3_close(bp.index_axis, [0.0, 1.0, 0.0]);
        // normal_axis (0, 0, 1) -> Rx(180) -> (0, 0, -1) -> Rz(90) -> (0, 0, -1)
        assert_vec3_close(bp.normal_axis, [0.0, 0.0, -1.0]);

        let mut empty = Project::default();
        assert!(board_feature_ports(&empty).is_empty());
        empty.board_shape = BoardShape::Rectangle;
        assert!(board_feature_ports(&empty).is_empty());
        Ok(())
    }

    #[test]
    fn board_feature_ports_synthesizes_top_and_bottom_clearance_holes() {
        let mut project = Project::default();
        let mut solved = SolvedBoard::rectangle(pt([60.0, 40.0]));
        solved.holes.push(SolvedMountingHole {
            id: BoardFeatureId(7),
            at: pt([5.0, 8.0]),
            drill_nm: nm(3.2),
            plated: true,
            pad_diameter_nm: Some(nm(6.0)),
        });
        project.board_shape = BoardShape::Sketch(Box::new(crate::model::board::BoardSketch {
            evaluator: Default::default(),
            sketch: Default::default(),
            parameters: Vec::new(),
            cutouts: Vec::new(),
            holes: Vec::new(),
            edges: Vec::new(),
            next_feature: 8,
            solve: Default::default(),
            solved,
            current: true,
            outline_fit_nm: nm(0.05),
            fault: None,
            idle: Vec::new(),
        }));

        let ports = board_feature_ports(&project);
        assert_eq!(ports.len(), 2);

        let top_z = project
            .stackup
            .copper_span(CopperLayer::Top)
            .map(|(_, hi)| hi)
            .unwrap_or_else(|| project.stackup.laminate_mm());
        let bot_z = project
            .stackup
            .copper_span(CopperLayer::Bottom)
            .map(|(lo, _)| lo)
            .unwrap_or(0.0);

        assert_eq!(
            ports[0].owner,
            PlacedPortOwner::BoardHole {
                feature_id: BoardFeatureId(7),
                face: Layer::Top,
            }
        );
        assert_eq!(ports[0].name, "hole_7_top");
        assert_vec3_close(ports[0].origin_mm, [5.0, 8.0, top_z]);
        assert_vec3_close(ports[0].mating_axis, [0.0, 0.0, 1.0]);
        assert_vec3_close(ports[0].index_axis, [1.0, 0.0, 0.0]);
        assert_vec3_close(ports[0].normal_axis, [0.0, 1.0, 0.0]);
        assert_eq!(
            ports[0].interface,
            PortInterface::ClearanceHole {
                diameter_nm: nm(3.2),
                head_clearance_diameter_nm: Some(nm(6.0)),
                plated: true,
            }
        );

        assert_eq!(
            ports[1].owner,
            PlacedPortOwner::BoardHole {
                feature_id: BoardFeatureId(7),
                face: Layer::Bottom,
            }
        );
        assert_eq!(ports[1].name, "hole_7_bottom");
        assert_vec3_close(ports[1].origin_mm, [5.0, 8.0, bot_z]);
        assert_vec3_close(ports[1].mating_axis, [0.0, 0.0, -1.0]);
        assert_vec3_close(ports[1].index_axis, [1.0, 0.0, 0.0]);
        assert_vec3_close(ports[1].normal_axis, [0.0, -1.0, 0.0]);

        let all = all_board_ports(&project);
        assert_eq!(all.len(), 2);
    }
}
