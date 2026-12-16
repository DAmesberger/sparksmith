//! SolidCraft-backed kinematic multi-mate assembly solver implementing
//! [`sparksmith_assembly::solver::AssemblySolver`] via
//! `solidcraft_engine::doc::joints::solve_holding_with_analysis`.
//!
//! Builds an in-memory SolidCraft [`Document`](solidcraft_engine::doc::Document)
//! with one [`Occurrence`](solidcraft_engine::doc::Occurrence) per board and
//! linked mechanical design, maps each flex-folded [`SolverPortFrame`] to a
//! [`JointOrigin`](solidcraft_engine::doc::joints::JointOrigin) using
//! `Snap::Frame`, maps each [`SolverMateInput`] to a native SolidCraft
//! [`Joint`](solidcraft_engine::doc::joints::Joint), and runs full closed-loop
//! kinematic solving with [`Analysis::DegreesOfFreedom`].
use solidcore_record::Vec3;
use solidcraft_engine::doc::joints::{
    Analysis, ConflictKind, Held, Joint, JointExprs, JointKind, JointOrigin, Snap,
    solve_holding_with_analysis,
};
use solidcraft_engine::doc::{Document, Mat, ModelState};
use sparksmith_assembly::model::MateKind;
use sparksmith_assembly::solver::{
    AssemblySolveRequest, AssemblySolver, MateConflict, MateConflictKind, MateSolveError,
    SolvedAssemblyTransforms,
};
use sparksmith_core::geometry::Transform3;
use std::collections::BTreeMap;

/// Authoritative kinematic assembly solver backed by SolidCraft's native
/// closed-loop joint-graph solver (`solidcraft_doc::joints`).
#[derive(Clone, Copy, Debug, Default)]
pub struct SolidCraftAssemblySolver;

impl AssemblySolver for SolidCraftAssemblySolver {
    fn solve(&self, request: &AssemblySolveRequest) -> Result<SolvedAssemblyTransforms, String> {
        let mut out = SolvedAssemblyTransforms::default();
        if request.bodies.is_empty() {
            return Ok(out);
        }

        let mut doc = Document::default();
        let mut occ_by_body: BTreeMap<(String, bool), u64> = BTreeMap::new();
        let mut body_by_occ: BTreeMap<u64, (String, bool)> = BTreeMap::new();

        let any_grounded = request.bodies.iter().any(|b| b.grounded);

        for (idx, body) in request.bodies.iter().enumerate() {
            let label = if body.is_mechanical {
                format!("mech:{}", body.id)
            } else {
                format!("board:{}", body.id)
            };
            let comp_id = doc
                .add_component(Some(&label), 0)
                .map_err(|e| format!("solidcraft.assembly_solver: failed adding '{label}': {e}"))?;
            let occ_id = doc
                .occurrences
                .iter()
                .find(|o| o.component == comp_id)
                .map(|o| o.id)
                .ok_or_else(|| {
                    format!("solidcraft.assembly_solver: missing occurrence for '{label}'")
                })?;
            let is_grounded = body.grounded
                || (!any_grounded
                    && idx
                        == request
                            .bodies
                            .iter()
                            .position(|b| !b.is_mechanical)
                            .unwrap_or(0));

            if let Some(occ) = doc.occurrences.iter_mut().find(|o| o.id == occ_id) {
                occ.transform = transform3_to_mat(&body.initial_pose);
                occ.grounded = is_grounded;
            }
            occ_by_body.insert((body.id.clone(), body.is_mechanical), occ_id);
            body_by_occ.insert(occ_id, (body.id.clone(), body.is_mechanical));
        }

        let mut mate_by_joint_id: BTreeMap<u64, (String, Vec<String>)> = BTreeMap::new();
        let mut next_joint_id: u64 = 1;

        for mate in &request.mates {
            let Some(&occ_a) = occ_by_body.get(&(mate.body_a.clone(), mate.body_a_is_mechanical))
            else {
                out.errors.push(MateSolveError {
                    mate_id: mate.id.clone(),
                    message: format!("unknown body '{}'", mate.body_a),
                });
                continue;
            };
            let Some(&occ_b) = occ_by_body.get(&(mate.body_b.clone(), mate.body_b_is_mechanical))
            else {
                out.errors.push(MateSolveError {
                    mate_id: mate.id.clone(),
                    message: format!("unknown body '{}'", mate.body_b),
                });
                continue;
            };

            let (kind, values, limits) = match mate.kind {
                MateKind::Rigid => (JointKind::Rigid, Vec::new(), Vec::new()),
                MateKind::Coaxial => {
                    if mate.coaxial_seated {
                        (JointKind::Revolute, vec![0.0], vec![None])
                    } else {
                        (JointKind::Cylindrical, vec![0.0, 0.0], vec![None, None])
                    }
                }
                MateKind::PlanarFlush => (
                    JointKind::Planar,
                    vec![0.0, 0.0, 0.0],
                    vec![None, None, None],
                ),
                MateKind::Slider { min_nm, max_nm } => {
                    let limit = match (min_nm, max_nm) {
                        (Some(lo), Some(hi)) => Some((lo.to_mm_f64(), hi.to_mm_f64())),
                        (Some(lo), None) => Some((lo.to_mm_f64(), 1e6)),
                        (None, Some(hi)) => Some((-1e6, hi.to_mm_f64())),
                        (None, None) => None,
                    };
                    let init_v = limit.map_or(0.0, |(lo, hi)| 0.0_f64.clamp(lo, hi));
                    (JointKind::Slider, vec![init_v], vec![limit])
                }
            };

            let origin_a = JointOrigin::new(
                occ_a,
                Snap::Frame {
                    origin: vec3(mate.frame_a.origin_mm),
                    z: vec3(mate.frame_a.mating_axis),
                    x: Some(vec3(mate.frame_a.index_axis)),
                },
            );
            let origin_b = JointOrigin::new(
                occ_b,
                Snap::Frame {
                    origin: vec3(mate.frame_b.origin_mm),
                    z: vec3(mate.frame_b.mating_axis),
                    x: Some(vec3(mate.frame_b.index_axis)),
                },
            );

            let jid = next_joint_id;
            next_joint_id += 1;

            // Note on SolidCraft's `flip` convention (`solidcraft_doc::joints::flip_of`):
            // For non-datum snaps (`Snap::Frame`), `flip = false` mates the two frames
            // face-to-face (`z_a · z_b = -1`, applying `Rx(180°)`), matching Sparksmith's
            // universal `PortFrame` mating convention.
            let joint = Joint {
                id: jid,
                name: mate.id.clone(),
                kind,
                a: origin_a,
                b: origin_b,
                values,
                limits,
                flip: false,
                offset: mate.axial_offset_mm,
                offset_xy: [0.0, 0.0],
                angle: mate.clocking_rad,
                suppressed: false,
                exprs: JointExprs::default(),
                captured: None,
                base_values: None,
                base_exprs: Vec::new(),
                starts_at: None,
                constraint: None,
                dynamics: Vec::new(),
            };
            doc.assembly.joints.push(joint);

            let mut boards = Vec::new();
            if !mate.body_a_is_mechanical {
                boards.push(mate.body_a.clone());
            }
            if !mate.body_b_is_mechanical && !boards.iter().any(|b| b == &mate.body_b) {
                boards.push(mate.body_b.clone());
            }
            mate_by_joint_id.insert(jid, (mate.id.clone(), boards));
        }

        let st = ModelState::default();
        let held = Held::new();
        let solution = solve_holding_with_analysis(&doc, &st, &held, Analysis::DegreesOfFreedom);

        for body in &request.bodies {
            let Some(&occ_id) = occ_by_body.get(&(body.id.clone(), body.is_mechanical)) else {
                continue;
            };
            let world_tf = solution
                .world
                .get(&occ_id)
                .map(mat_to_transform3)
                .unwrap_or(body.initial_pose);
            let dof =
                solution
                    .dof
                    .get(&occ_id)
                    .copied()
                    .unwrap_or(if solution.fixed.contains(&occ_id) {
                        0
                    } else {
                        6
                    });
            if body.is_mechanical {
                out.mechanical_transforms.insert(body.id.clone(), world_tf);
                out.mechanical_dof.insert(body.id.clone(), dof);
            } else {
                out.board_transforms.insert(body.id.clone(), world_tf);
                out.board_dof.insert(body.id.clone(), dof);
            }
        }

        // Map conflicts with structured `ConflictKind` when available.
        let detail_by_joint: BTreeMap<u64, ConflictKind> = solution
            .conflict_details
            .iter()
            .map(|d| (d.joint, d.kind))
            .collect();
        for (jid, jname, why) in &solution.conflicts {
            let (mate_id, boards) = mate_by_joint_id
                .get(jid)
                .cloned()
                .unwrap_or_else(|| (jname.clone(), Vec::new()));
            let kind = match detail_by_joint.get(jid).copied() {
                Some(ConflictKind::BothPartsHeld) => MateConflictKind::BothPartsHeld,
                Some(ConflictKind::LoopCannotStayClosed) => MateConflictKind::LoopCannotStayClosed,
                Some(ConflictKind::OverConstrainedLoop) | None => {
                    MateConflictKind::OverConstrainedLoop
                }
            };
            out.conflicts.push(MateConflict {
                mate_id,
                kind,
                boards,
                message: why.clone(),
            });
        }

        for (jid, jname, why) in &solution.errors {
            let mate_id = mate_by_joint_id
                .get(jid)
                .map(|(id, _)| id.clone())
                .unwrap_or_else(|| jname.clone());
            out.errors.push(MateSolveError {
                mate_id,
                message: why.clone(),
            });
        }

        let _ = &body_by_occ;
        Ok(out)
    }
}

fn vec3(p: [f64; 3]) -> Vec3 {
    Vec3::new(p[0], p[1], p[2])
}

/// Convert row-major [`Transform3`] to SolidCraft column-major [`Mat`].
fn transform3_to_mat(t: &Transform3) -> Mat {
    let r = &t.rotation;
    let p = &t.translation;
    [
        [r[0][0], r[1][0], r[2][0], 0.0],
        [r[0][1], r[1][1], r[2][1], 0.0],
        [r[0][2], r[1][2], r[2][2], 0.0],
        [p[0], p[1], p[2], 1.0],
    ]
}

/// Convert SolidCraft column-major [`Mat`] back to row-major [`Transform3`].
fn mat_to_transform3(m: &Mat) -> Transform3 {
    Transform3 {
        rotation: [
            [m[0][0], m[1][0], m[2][0]],
            [m[0][1], m[1][1], m[2][1]],
            [m[0][2], m[1][2], m[2][2]],
        ],
        translation: [m[3][0], m[3][1], m[3][2]],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_assembly::solver::{SolverBody, SolverMateInput, SolverPortFrame};

    fn assert_close(a: [f64; 3], b: [f64; 3], tol: f64) {
        for k in 0..3 {
            assert!(
                (a[k] - b[k]).abs() <= tol,
                "axis {k}: got {:.5}, expected {:.5} (tol {tol})",
                a[k],
                b[k]
            );
        }
    }

    /// 4 aligned standoffs (`Coaxial` seated -> `Revolute`) + 1 aligned mezzanine
    /// header (`Rigid`) between grounded Board A and ungrounded Board B:
    /// must solve cleanly to Z = 15.0 mm with **0 DOF and 0 conflicts**!
    #[test]
    fn four_aligned_standoffs_plus_mezzanine_solve_zero_dof_zero_conflict() -> Result<(), String> {
        let standoff_xy = [[10.0, 10.0], [70.0, 10.0], [70.0, 40.0], [10.0, 40.0]];
        let mut mates = Vec::new();
        for (i, &[x, y]) in standoff_xy.iter().enumerate() {
            mates.push(SolverMateInput {
                id: format!("standoff_{}", i + 1),
                body_a: "main".into(),
                body_a_is_mechanical: false,
                frame_a: SolverPortFrame {
                    origin_mm: [x, y, 15.0],
                    mating_axis: [0.0, 0.0, 1.0],
                    index_axis: [1.0, 0.0, 0.0],
                },
                body_b: "daughter".into(),
                body_b_is_mechanical: false,
                frame_b: SolverPortFrame {
                    origin_mm: [x, y, 0.0],
                    mating_axis: [0.0, 0.0, -1.0],
                    index_axis: [1.0, 0.0, 0.0],
                },
                kind: MateKind::Coaxial,
                clocking_rad: 0.0,
                axial_offset_mm: 0.0,
                coaxial_seated: true,
            });
        }
        // Plus 1 rigid mezzanine connector at (40, 25) with height 15.0 mm.
        mates.push(SolverMateInput {
            id: "mezz_j1".into(),
            body_a: "main".into(),
            body_a_is_mechanical: false,
            frame_a: SolverPortFrame {
                origin_mm: [40.0, 25.0, 7.5],
                mating_axis: [0.0, 0.0, 1.0],
                index_axis: [1.0, 0.0, 0.0],
            },
            body_b: "daughter".into(),
            body_b_is_mechanical: false,
            frame_b: SolverPortFrame {
                origin_mm: [40.0, 25.0, -7.5],
                mating_axis: [0.0, 0.0, -1.0],
                index_axis: [1.0, 0.0, 0.0],
            },
            kind: MateKind::Rigid,
            clocking_rad: 0.0,
            axial_offset_mm: 0.0,
            coaxial_seated: false,
        });

        let req = AssemblySolveRequest {
            bodies: vec![
                SolverBody {
                    id: "main".into(),
                    is_mechanical: false,
                    grounded: true,
                    initial_pose: Transform3::IDENTITY,
                },
                SolverBody {
                    id: "daughter".into(),
                    is_mechanical: false,
                    grounded: false,
                    initial_pose: Transform3::IDENTITY,
                },
            ],
            mates,
        };

        let solved = SolidCraftAssemblySolver.solve(&req)?;
        assert!(
            solved.conflicts.is_empty(),
            "unexpected conflicts: {:?}",
            solved.conflicts
        );
        assert!(
            solved.errors.is_empty(),
            "unexpected errors: {:?}",
            solved.errors
        );
        assert_eq!(solved.board_dof.get("main"), Some(&0));
        assert_eq!(solved.board_dof.get("daughter"), Some(&0));

        let tf_b = solved
            .board_transforms
            .get("daughter")
            .ok_or_else(|| "missing daughter transform".to_owned())?;
        assert_close(tf_b.translation, [0.0, 0.0, 15.0], 1e-4);
        assert_close(tf_b.apply_vector([0.0, 0.0, 1.0]), [0.0, 0.0, 1.0], 1e-4);
        Ok(())
    }

    /// Shifting one mounting hole on Board B by 0.5 mm must produce a SolidCraft
    /// `OverConstrainedLoop` mate conflict!
    #[test]
    fn shifted_standoff_hole_reports_overconstrained_conflict() -> Result<(), String> {
        let standoff_xy = [[10.0, 10.0], [70.0, 10.0], [70.0, 40.0], [10.0, 40.0]];
        let mut mates = Vec::new();
        for (i, &[x, y]) in standoff_xy.iter().enumerate() {
            // Shift hole 4 on daughterboard by +0.5 mm in X!
            let bx = if i == 3 { x + 0.5 } else { x };
            mates.push(SolverMateInput {
                id: format!("standoff_{}", i + 1),
                body_a: "main".into(),
                body_a_is_mechanical: false,
                frame_a: SolverPortFrame {
                    origin_mm: [x, y, 15.0],
                    mating_axis: [0.0, 0.0, 1.0],
                    index_axis: [1.0, 0.0, 0.0],
                },
                body_b: "daughter".into(),
                body_b_is_mechanical: false,
                frame_b: SolverPortFrame {
                    origin_mm: [bx, y, 0.0],
                    mating_axis: [0.0, 0.0, -1.0],
                    index_axis: [1.0, 0.0, 0.0],
                },
                kind: MateKind::Coaxial,
                clocking_rad: 0.0,
                axial_offset_mm: 0.0,
                coaxial_seated: true,
            });
        }

        let req = AssemblySolveRequest {
            bodies: vec![
                SolverBody {
                    id: "main".into(),
                    is_mechanical: false,
                    grounded: true,
                    initial_pose: Transform3::IDENTITY,
                },
                SolverBody {
                    id: "daughter".into(),
                    is_mechanical: false,
                    grounded: false,
                    initial_pose: Transform3::IDENTITY,
                },
            ],
            mates,
        };

        let solved = SolidCraftAssemblySolver.solve(&req)?;
        assert!(
            !solved.conflicts.is_empty(),
            "expected SolidCraft over-constraint conflict for 0.5 mm shifted hole"
        );
        assert!(
            solved
                .conflicts
                .iter()
                .any(|c| c.kind == MateConflictKind::OverConstrainedLoop),
            "expected OverConstrainedLoop, got {:?}",
            solved.conflicts
        );
        Ok(())
    }

    /// A single seated standoff leaves exactly 1 rotational DOF on Board B.
    #[test]
    fn single_standoff_leaves_one_rotational_dof() -> Result<(), String> {
        let req = AssemblySolveRequest {
            bodies: vec![
                SolverBody {
                    id: "main".into(),
                    is_mechanical: false,
                    grounded: true,
                    initial_pose: Transform3::IDENTITY,
                },
                SolverBody {
                    id: "daughter".into(),
                    is_mechanical: false,
                    grounded: false,
                    initial_pose: Transform3::IDENTITY,
                },
            ],
            mates: vec![SolverMateInput {
                id: "standoff_1".into(),
                body_a: "main".into(),
                body_a_is_mechanical: false,
                frame_a: SolverPortFrame {
                    origin_mm: [10.0, 10.0, 15.0],
                    mating_axis: [0.0, 0.0, 1.0],
                    index_axis: [1.0, 0.0, 0.0],
                },
                body_b: "daughter".into(),
                body_b_is_mechanical: false,
                frame_b: SolverPortFrame {
                    origin_mm: [10.0, 10.0, 0.0],
                    mating_axis: [0.0, 0.0, -1.0],
                    index_axis: [1.0, 0.0, 0.0],
                },
                kind: MateKind::Coaxial,
                clocking_rad: 0.0,
                axial_offset_mm: 0.0,
                coaxial_seated: true,
            }],
        };

        let solved = SolidCraftAssemblySolver.solve(&req)?;
        assert!(solved.conflicts.is_empty());
        assert_eq!(solved.board_dof.get("main"), Some(&0));
        assert_eq!(solved.board_dof.get("daughter"), Some(&1));
        Ok(())
    }

    /// `PortRef::FaceFrame` + `SolidCraftAssemblySolver` solves a `PlanarFlush`
    /// mate with `offset_nm` cleanly against a grounded enclosure wall, and
    /// `LoadedMechanicalDesign::named_origins` wires `PortRef::Mechanical`!
    #[test]
    fn face_frame_and_named_origin_solve_against_enclosure_via_solidcraft_solver()
    -> Result<(), Box<dyn std::error::Error>> {
        use sparksmith_assembly::{
            AssemblyMate, AssemblySpec, BoardEntry, BoardSubstrate, LinkedMechanicalRef, MateKind,
            PortRef, ResolvedAssembly, TransformSpec,
        };
        use sparksmith_core::Engine;
        use sparksmith_core::units::{Angle, Nm};

        let mut sc = crate::linked_design::LinkedDesign::new("Chassis")?;
        sc.solid_box("Wall", [0.0, 0.0, 0.0], [80.0, 50.0, 20.0])?;
        sc.native_mut().call(
            "joint.origin",
            serde_json::json!({
                "name": "wall.datum_z",
                "occurrence": 0,
                "point": [10.0, 10.0, 20.0],
                "z": [0.0, 0.0, -1.0],
                "x": [1.0, 0.0, 0.0],
            }),
        )?;
        let loaded_mech = sc.extract_mechanical_bodies(None)?;
        let mut mech_ports = BTreeMap::new();
        mech_ports.insert("chassis".to_owned(), loaded_mech.named_origins);

        let project = Engine::demo()?.project().clone();
        let mut projects = BTreeMap::new();
        projects.insert("main".to_owned(), &project);

        let mut spec = AssemblySpec::new(
            "EnclosureFlush",
            vec![BoardEntry {
                id: "main".into(),
                title: None,
                prefix: None,
                board_id: None,
                project_path: Some("main.sparksmith".into()),
                grounded: false,
                initial_pose: TransformSpec::IDENTITY,
                substrate: BoardSubstrate::Rigid,
                thickness_override_nm: None,
                bend_angle_overrides_mdeg: BTreeMap::new(),
            }],
        );
        spec.linked_mechanicals.push(LinkedMechanicalRef {
            id: "chassis".into(),
            mechanical_id: None,
            design_path: Some("chassis.sc".into()),
            name: Some("Chassis".into()),
            grounded: true,
            initial_pose: TransformSpec::IDENTITY,
            default_opacity: Some(35),
            inner_bounds_nm: None,
        });
        spec.mates.push(AssemblyMate {
            id: "board_to_wall".into(),
            port_a: PortRef::mechanical("chassis", "wall.datum_z"),
            port_b: PortRef::face_frame(
                "main",
                false,
                TransformSpec::from_frame(
                    [10.0, 10.0, 1.6],
                    [0.0, 0.0, 1.0],
                    Some([1.0, 0.0, 0.0]),
                ),
                Some("main".into()),
                Some("top_face".into()),
            ),
            kind: MateKind::PlanarFlush,
            clocking_mdeg: Angle::ZERO,
            offset_nm: Nm::from_mm_f64_rounded(5.0)?,
            suppressed: false,
        });

        let resolved =
            ResolvedAssembly::solve_with(&spec, &projects, &mech_ports, &SolidCraftAssemblySolver)?;
        assert!(
            resolved.conflicts.is_empty(),
            "conflicts: {:?}",
            resolved.conflicts
        );
        assert!(
            resolved.solver_errors.is_empty(),
            "errors: {:?}",
            resolved.solver_errors
        );
        let rb = resolved.boards.get("main").ok_or("main board")?;
        // NamedOrigin at z=20 facing -Z with +5 mm offset along -Z => board top (local z=1.6) sits at z=15.0 => board origin z=13.4!
        let board_top_z = rb.transform.apply([10.0, 10.0, 1.6])[2];
        assert!(
            (board_top_z - 15.0).abs() < 1e-3,
            "expected board top at z=15.0 mm (5 mm below wall z=20), got {board_top_z:.4}"
        );
        assert_eq!(rb.dof, 3, "PlanarFlush leaves 3 in-plane DOF");
        Ok(())
    }
}
