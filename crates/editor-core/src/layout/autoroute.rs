//! Sparksmith Autorouter (`docs/design/autorouter.md` §§4–8):
//! - Slice A2: goal-directed single-net & differential-pair routing
//!   (`layout.route_connect`) and clean copper rip-up (`layout.unroute`).
//! - Slice A4a: PathFinder negotiated congestion global topological router
//!   (`global.rs`) with routing profiles loaded as library data (`profile.rs`).
//! - Slice A4b: Whole-board detailed realization + selective rip-up and reroute
//!   (`board.rs`) and per-net status reporting (`report.rs`).
pub mod blueprint;
pub mod board;
pub mod connect;
pub mod diagnostics;
pub mod escape;
pub mod floorplan;
pub mod funnel;
pub mod global;
pub mod journal;
pub mod polish;
pub mod prior;
pub mod profile;
pub mod repair;
pub mod report;
pub mod sketch;
pub mod strategy;
pub mod synth;
pub mod topo;
pub mod tune;
pub mod unroute;
pub mod wavefront;

pub use crate::model::{LayerRole, SignalPolicy};
pub use blueprint::BlockBlueprintAdherence;
pub use board::{
    AutorouteHooks, AutoroutePlan, AutorouteProgress, AutorouteReport, AutorouteStage,
    RIGHT_ANGLE_DOT_TOL, RightAngleBend, StageGradeSummary, build_routed_sketch,
    count_foreign_reference_plane_tracks, count_right_angle_bends, count_right_angle_bends_on_net,
    extract_sketch_congestion_duals, find_right_angle_bends, plan_autoroute,
    plan_autoroute_with_hooks, plan_autoroute_with_strategy_and_hooks,
};
pub use connect::{
    ConnectReport, DifferentialEndpoint, DifferentialEndpointKind, RouteConnectRequest,
    diff_route_edits, differential_endpoints, exclusive_reference_planes_for, plan_route_connect,
    resolve_layer_roles, route_connect,
};
pub use diagnostics::{
    BottleneckPart, CorridorTelemetry, LayerSaturation, PortalOverflow, RepairOption,
    ReturnPathBreak, ReturnPathBreakKind, RouteDiagnostics, build_diagnostics, diagnose_board,
};
pub use escape::{
    FanoutPadResult, FanoutPlan, FanoutReport, FanoutRequest, fanout_eligible, plan_fanout,
};
pub use floorplan::{
    FloorplanGuidance, FloorplanNetHint, RoutingTier, classify_routing_tiers,
    nets_leaving_floorplan_corridors,
};
pub use global::{
    AutorouteBrief, GlobalPlan, NetBrief, solve_global, solve_global_with_context,
    solve_global_with_wavefront,
};
pub use journal::{
    CopperCheckpoint, CopperJournal, DirtyBoxDelta, DirtyDrcOutcome, DirtyViolation,
    IncrementalCopperState, JournalMark, SpatialDirtyBoxDrc,
};
pub use polish::{PolishReport, gloss_board};
pub use prior::{
    NetPortalPrior, PortalPriorBackend, PriorBatch, PriorField, PriorLayer, PriorPrecision,
    PriorTuningConfig,
};
pub use profile::RoutingProfile;
pub use repair::{
    BoardRepairSummary, BottleneckPortalCore, ProofScope, UnsatCore, WindowRepairOutcome,
    repair_unresolved_windows, solve_local_window,
};
pub use report::{
    NetRouteRow, NetRouteStatus, RouteReport, route_report, route_report_diagnosed,
    route_report_with_diagnostics,
};
pub use sketch::{
    BundleChamferResult, CompactionLpStatus, CompactionResult, CutCongestionDuals, CutEdgeId,
    CutForceSensitivity, EdgeId, EdgeOccupancy, HomotopyStep, HomotopyWord, MaleyCutReport,
    MaterializedPolyline, NmCoord, ObstacleId, ObstacleKind, OctDir, OctilinearAudit,
    OctilinearCompactor, PointI64, RibbonToken, SigLayer, Sketch, SketchJournal, SketchJournalMark,
    StaticCdt, StaticObstacle, TightenedChain, TightenedWire, TransportResult, TriId, VertexId,
    ViaActivationError, ViaSiteId, WireId, audit_octilinear_polyline, bisector_shove_shortfall_nm,
    bundle_chamfer_leg_nm, chamfer_parallel_bundle_90, isqrt_i128,
};
pub use topo::{CutObstacle, CutReport, ViaSitePricing};
pub use tune::{
    TunePairsPlan, TunePairsReport, TunePairsRequest, TunedGroupResult, TunedNetResult,
    TunedPairResult, plan_tune_pairs,
};
pub use unroute::{UnrouteReport, UnrouteRequest};
pub use wavefront::{
    CpuWavefrontBackend, LARGE_BOARD_NET_THRESHOLD, WavefrontBackend, WavefrontCongestionMap,
    WavefrontHotspot, WavefrontNet, WavefrontPortal, WavefrontProblem, build_wavefront_problem,
    compute_wavefront_congestion, compute_wavefront_congestion_with_backend,
};

#[cfg(test)]
#[path = "autoroute/tests/pregate.rs"]
mod pregate_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::copper::BoardCopper;
    use crate::layout::{LayoutCommand, RouteRequest, ViaRequest};
    use crate::model::CopperLayer;
    use crate::tests::support::{mdeg, nm, pt};
    use crate::{Engine, Operation};

    #[test]
    fn route_connect_routes_demo_board_net_with_zero_coordinates_and_is_deterministic() {
        let Ok(mut engine_a) = Engine::demo() else {
            return;
        };
        let Ok(mut engine_b) = Engine::demo() else {
            return;
        };
        // Net 2 connects R1 pad 2 and R2 pad 1 on the demo board.
        let req = RouteConnectRequest {
            net: Some(2),
            ..Default::default()
        };
        let planned_a = plan_route_connect(engine_a.project(), &req);
        assert!(
            planned_a.is_ok(),
            "plan_route_connect failed: {planned_a:?}"
        );
        if let Ok((Some(edits), report)) = planned_a {
            assert!(report.routed, "expected net 2 routed: {report:?}");
            assert_eq!(report.connections_routed, 1);
            assert_eq!(report.connections_remaining, 0);
            assert!(report.tracks_added >= 1);
            assert!(
                engine_a
                    .apply(
                        engine_a.revision(),
                        Operation::Layout(LayoutCommand::ApplyRoute { edits }),
                    )
                    .is_ok()
            );
        }

        // Byte-identical determinism: second run on identical board gives identical state.
        if let Ok((Some(edits), _)) = plan_route_connect(engine_b.project(), &req) {
            assert!(
                engine_b
                    .apply(
                        engine_b.revision(),
                        Operation::Layout(LayoutCommand::ApplyRoute { edits }),
                    )
                    .is_ok()
            );
        }
        assert_eq!(
            engine_a.project().tracks,
            engine_b.project().tracks,
            "route_connect must be deterministic"
        );
        assert_eq!(engine_a.project().vias, engine_b.project().vias);

        // Zero DRC clearance errors.
        let copper = BoardCopper::of(engine_a.project());
        let (findings, _) = copper.clearance(engine_a.project());
        assert!(findings.is_empty(), "unexpected DRC findings: {findings:?}");

        // Single undo restores the board cleanly.
        assert!(engine_a.undo().is_ok());
        assert!(engine_a.project().tracks.is_empty());
        assert!(engine_a.project().vias.is_empty());
    }

    #[test]
    fn route_connect_detours_around_blocking_wall_using_via() {
        let Ok(mut engine) = Engine::demo() else {
            return;
        };
        // Build a wall of net-1 tracks right between R1 (x=8.8) and R2 (x=15.2) on Top.
        let rev = engine.revision();
        let wall = Operation::Layout(LayoutCommand::Route {
            request: RouteRequest {
                net: 1,
                start: [12.0, 2.0],
                end: [12.0, 38.0],
                width: 0.4,
                layer: CopperLayer::Top,
            },
        });
        assert!(engine.apply(rev, wall).is_ok());

        let planned = plan_route_connect(
            engine.project(),
            &RouteConnectRequest {
                net: Some(2),
                max_vias: Some(2),
                ..Default::default()
            },
        );
        assert!(
            planned.is_ok(),
            "route_connect around wall failed: {planned:?}"
        );
        if let Ok((Some(edits), report)) = planned {
            assert!(report.routed, "expected routed around wall: {report:?}");
            assert!(
                engine
                    .apply(
                        engine.revision(),
                        Operation::Layout(LayoutCommand::ApplyRoute { edits }),
                    )
                    .is_ok()
            );
        }
        let copper = BoardCopper::of(engine.project());
        let (findings, _) = copper.clearance(engine.project());
        assert!(findings.is_empty(), "DRC findings: {findings:?}");
    }

    #[test]
    fn unroute_removes_unlocked_copper_and_preserves_locked_copper_in_one_undo() {
        let Ok(mut engine) = Engine::demo() else {
            return;
        };
        if let Ok((Some(edits), _)) = plan_route_connect(
            engine.project(),
            &RouteConnectRequest {
                net: Some(2),
                ..Default::default()
            },
        ) {
            assert!(
                engine
                    .apply(
                        engine.revision(),
                        Operation::Layout(LayoutCommand::ApplyRoute { edits }),
                    )
                    .is_ok()
            );
        }
        // Add a locked via on net 2.
        assert!(
            engine
                .apply(
                    engine.revision(),
                    Operation::Layout(LayoutCommand::AddVia {
                        via: ViaRequest::fixture(2, [30.0, 20.0]),
                    }),
                )
                .is_ok()
        );
        let via_id = engine.project().vias[0].id;
        assert!(
            engine
                .apply(
                    engine.revision(),
                    Operation::Layout(LayoutCommand::LockObjects {
                        objects: crate::layout::several::Objects {
                            vias: vec![via_id],
                            ..Default::default()
                        },
                        locked: true,
                    }),
                )
                .is_ok()
        );

        let before_tracks = engine.project().tracks.len();
        assert!(before_tracks >= 1);

        let planned = unroute::plan(
            engine.project(),
            &UnrouteRequest {
                nets: vec![2],
                ..Default::default()
            },
        );
        assert!(planned.is_ok(), "unroute plan failed: {planned:?}");
        if let Ok((objects, report)) = planned {
            assert_eq!(report.tracks_removed, before_tracks);
            assert_eq!(report.vias_removed, 0);
            assert_eq!(report.locked_kept, 1);
            assert!(
                engine
                    .apply(
                        engine.revision(),
                        Operation::Layout(LayoutCommand::DeleteObjects { objects }),
                    )
                    .is_ok()
            );
        }
        assert!(engine.project().tracks.is_empty());
        assert_eq!(engine.project().vias.len(), 1);

        // One undo restores all unrouted tracks.
        assert!(engine.undo().is_ok());
        assert_eq!(engine.project().tracks.len(), before_tracks);
    }

    #[test]
    fn route_connect_blocks_and_names_cut_when_completely_walled_off() {
        let Ok(engine) = Engine::demo() else {
            return;
        };
        let mut project = engine.project().clone();
        project.keepouts.push(crate::model::Keepout {
            id: 999,
            name: "wall".into(),
            layers: crate::model::fill::KeepoutLayers::All,
            outline: crate::library::Outline {
                start: pt([11.5, 0.0]),
                segments: vec![
                    crate::library::Segment::Line {
                        to: pt([12.5, 0.0]),
                    },
                    crate::library::Segment::Line {
                        to: pt([12.5, 40.0]),
                    },
                    crate::library::Segment::Line {
                        to: pt([11.5, 40.0]),
                    },
                    crate::library::Segment::Line {
                        to: pt([11.5, 0.0]),
                    },
                ],
            },
            forbid: crate::model::fill::KeepoutRules {
                tracks: true,
                vias: true,
                fills: false,
                pads: false,
            },
        });
        let res = route_connect(
            &mut project,
            &RouteConnectRequest {
                net: Some(2),
                ..Default::default()
            },
        );
        assert!(res.is_ok());
        if let Ok(report) = res {
            assert!(!report.routed, "expected blocked by keepout wall");
            assert!(report.blocked.is_some());
            assert!(
                !report.cuts.is_empty(),
                "expected structured cut diagnostics when blocked"
            );
        }
    }

    #[test]
    fn autoroute_routes_demo_board_from_scratch_deterministically() {
        let Ok(engine) = Engine::demo() else {
            return;
        };
        let mut bare = engine.project().clone();
        bare.tracks.clear();
        bare.vias.clear();

        let profile = RoutingProfile::default();
        let brief = AutorouteBrief::default();

        // A4a global negotiated solver converges with zero overuse.
        let plan = solve_global(&bare, &brief, &profile);
        assert!(
            plan.converged && plan.cuts_by_net.is_empty(),
            "expected converged global plan with zero overused cuts on demo board: {plan:?}"
        );

        // A4b full board autoroute produces clean pass and byte-identical determinism.
        let p1 = plan_autoroute(&bare, &brief, &profile);
        let p2 = plan_autoroute(&bare, &brief, &profile);
        assert!(p1.is_ok() && p2.is_ok(), "plan_autoroute failed: {p1:?}");
        if let (Ok(plan1), Ok(plan2)) = (p1, p2) {
            assert!(
                plan1.report.clean_pass,
                "demo board should autoroute cleanly: {:?}",
                plan1.report
            );
            assert_eq!(plan1.report.open_connections, 0);
            assert!(plan1.report.findings_new.is_empty());
            assert_eq!(
                serde_json::to_vec(&plan1.edits).ok(),
                serde_json::to_vec(&plan2.edits).ok(),
                "plan_autoroute must be byte-identical across runs"
            );
        }
    }

    #[test]
    fn autoroute_reports_cuts_without_illegal_copper_when_walled_off() {
        let Ok(engine) = Engine::demo() else {
            return;
        };
        let mut bare = engine.project().clone();
        bare.tracks.clear();
        bare.vias.clear();
        bare.keepouts.push(crate::model::Keepout {
            id: 1001,
            name: "wall".into(),
            layers: crate::model::fill::KeepoutLayers::All,
            outline: crate::library::Outline {
                start: pt([11.5, 0.0]),
                segments: vec![
                    crate::library::Segment::Line {
                        to: pt([12.5, 0.0]),
                    },
                    crate::library::Segment::Line {
                        to: pt([12.5, 40.0]),
                    },
                    crate::library::Segment::Line {
                        to: pt([11.5, 40.0]),
                    },
                    crate::library::Segment::Line {
                        to: pt([11.5, 0.0]),
                    },
                ],
            },
            forbid: crate::model::fill::KeepoutRules {
                tracks: true,
                vias: true,
                fills: false,
                pads: false,
            },
        });

        let res = plan_autoroute(
            &bare,
            &AutorouteBrief::default(),
            &RoutingProfile::default(),
        );
        assert!(res.is_ok(), "plan_autoroute failed: {res:?}");
        if let Ok(plan) = res {
            assert!(
                !plan.report.clean_pass,
                "walled-off board cannot achieve a clean pass"
            );
            assert!(plan.report.open_connections > 0);
            assert!(
                !plan.report.cuts.is_empty(),
                "infeasible board must report structured cuts: {:?}",
                plan.report
            );
            assert!(
                plan.report.findings_new.is_empty(),
                "infeasible autoroute must never commit illegal copper: {:?}",
                plan.report.findings_new
            );
        }
    }

    #[test]
    fn fine_pitch_usbc_power_neckdown_and_diff_pair_ordering_routes_cleanly()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use crate::ids::{DefinitionId, Endpoint};
        use crate::library::{Hole, HoleShape, Pad, PadKind, PadShape, TerminalMap};
        use crate::model::fill::{FillRegion, FillSettings};
        use crate::model::{Fill, Layer, Net, Placement, Stackup};
        use crate::rules::netclass::{NetClass, NetClassAssignment, NetClassId, NetClassSpec};
        use crate::rules::signal::{DiffPair, DiffPairId, SignalRules};
        use crate::units::{Nm, PointNm};
        use crate::{PackageTerminalId, PadId, TerminalId};

        let engine = Engine::demo()?;
        let mut project = engine.project().clone();
        project.tracks.clear();
        project.vias.clear();
        project.fills.clear();
        project.keepouts.clear();
        project.board_size = pt([55.0, 40.0]);
        project.stackup = Stackup::preset(4)?;
        project.rules = crate::rules::ProjectRules {
            profile: Some(crate::rules::fixtures::jlcpcb_example()?),
            ..Default::default()
        };

        let nm = |mm: f64| Nm::from_mm_f64_rounded(mm).unwrap_or_default();
        let pnm = |x: f64, y: f64| PointNm::from_mm_f64_rounded([x, y]).unwrap_or_default();

        // Clone the base instance/footprint/binding templates to build J1 (GCT USB4105
        // 0.50 mm pitch USB-C receptacle), U1 (MCU target), R_CC1, and R_CC2.
        let base_inst = project.instances[0].clone();
        let base_phys = base_inst.physical.ok_or("demo instance has no physical")?;
        let base_fp = project
            .library
            .footprints
            .iter()
            .find(|f| f.id == base_phys.footprint)
            .ok_or("missing base footprint")?
            .clone();
        let base_bind = project
            .library
            .bindings
            .iter()
            .find(|b| b.id == base_phys.binding)
            .ok_or("missing base binding")?
            .clone();
        let smd_tpl = base_fp.definition.pads[0].clone();

        let make_smd = |id: u32, num: &str, term: u32, x: f64, y: f64, w: f64, h: f64| -> Pad {
            let mut p = smd_tpl.clone();
            p.id = PadId(id);
            p.number = num.into();
            p.terminal = Some(PackageTerminalId(term));
            p.kind = PadKind::Smd;
            p.position = pnm(x, y);
            p.shape = PadShape::Rect { size: pnm(w, h) };
            p.hole = None;
            p
        };
        let make_npth = |id: u32, x: f64, y: f64, dia: f64| -> Pad {
            let mut p = smd_tpl.clone();
            p.id = PadId(id);
            p.number = String::new();
            p.terminal = None;
            p.kind = PadKind::NonPlatedHole;
            p.position = pnm(x, y);
            p.shape = PadShape::Circle {
                diameter_nm: nm(dia),
            };
            p.hole = Some(Hole {
                shape: HoleShape::Round {
                    diameter_nm: nm(dia),
                },
                plated: false,
                offset: pnm(0.0, 0.0),
            });
            p
        };

        // 1. J1: GCT USB4105 geometry (0.50 mm pitch signal pads, 0.60 mm VBUS pads,
        //    0.65 mm NPTH locating holes creating the 0.784 mm portal beside A4B9/B4A9).
        let mut j1_fp = base_fp.clone();
        j1_fp.id = DefinitionId(810);
        j1_fp.definition.pads = vec![
            make_smd(1, "A1B12", 1, -3.20, 3.68, 0.60, 1.15),
            make_smd(2, "A4B9", 2, -2.40, 3.68, 0.60, 1.15),
            make_smd(3, "B8", 3, -1.75, 3.68, 0.30, 1.15),
            make_smd(4, "A5", 4, -1.25, 3.68, 0.30, 1.15),
            make_smd(5, "B7", 5, -0.75, 3.68, 0.30, 1.15),
            make_smd(6, "A6", 6, -0.25, 3.68, 0.30, 1.15),
            make_smd(7, "A7", 7, 0.25, 3.68, 0.30, 1.15),
            make_smd(8, "B6", 8, 0.75, 3.68, 0.30, 1.15),
            make_smd(9, "A8", 9, 1.25, 3.68, 0.30, 1.15),
            make_smd(10, "B5", 10, 1.75, 3.68, 0.30, 1.15),
            make_smd(11, "B4A9", 11, 2.40, 3.68, 0.60, 1.15),
            make_smd(12, "B1A12", 12, 3.20, 3.68, 0.60, 1.15),
            make_npth(17, -2.89, 2.605, 0.65),
            make_npth(18, 2.89, 2.605, 0.65),
        ];
        let mut j1_bind = base_bind.clone();
        j1_bind.id = DefinitionId(811);
        j1_bind.definition.footprints[0].id = DefinitionId(810);
        // Component terminals: 1=VBUS, 2=CC1, 3=CC2, 4=DP, 5=DM, 6=SBU1, 7=SBU2, 8=GND
        j1_bind.definition.mappings = vec![
            TerminalMap {
                package_terminal: PackageTerminalId(1),
                terminal: TerminalId(8),
                pin_delay: None,
            },
            TerminalMap {
                package_terminal: PackageTerminalId(2),
                terminal: TerminalId(1),
                pin_delay: None,
            },
            TerminalMap {
                package_terminal: PackageTerminalId(3),
                terminal: TerminalId(7),
                pin_delay: None,
            },
            TerminalMap {
                package_terminal: PackageTerminalId(4),
                terminal: TerminalId(2),
                pin_delay: None,
            },
            TerminalMap {
                package_terminal: PackageTerminalId(5),
                terminal: TerminalId(5),
                pin_delay: None,
            },
            TerminalMap {
                package_terminal: PackageTerminalId(6),
                terminal: TerminalId(4),
                pin_delay: None,
            },
            TerminalMap {
                package_terminal: PackageTerminalId(7),
                terminal: TerminalId(5),
                pin_delay: None,
            },
            TerminalMap {
                package_terminal: PackageTerminalId(8),
                terminal: TerminalId(4),
                pin_delay: None,
            },
            TerminalMap {
                package_terminal: PackageTerminalId(9),
                terminal: TerminalId(6),
                pin_delay: None,
            },
            TerminalMap {
                package_terminal: PackageTerminalId(10),
                terminal: TerminalId(3),
                pin_delay: None,
            },
            TerminalMap {
                package_terminal: PackageTerminalId(11),
                terminal: TerminalId(1),
                pin_delay: None,
            },
            TerminalMap {
                package_terminal: PackageTerminalId(12),
                terminal: TerminalId(8),
                pin_delay: None,
            },
        ];

        // 2. U1: MCU target footprint (1=VBUS, 2=USB_DP, 3=USB_DM, 4=GND).
        let mut u1_fp = base_fp.clone();
        u1_fp.id = DefinitionId(820);
        u1_fp.definition.pads = vec![
            make_smd(1, "1", 1, -3.0, 0.0, 0.80, 1.20),
            make_smd(2, "2", 2, -0.5, 0.0, 0.50, 1.20),
            make_smd(3, "3", 3, 0.5, 0.0, 0.50, 1.20),
            make_smd(4, "4", 4, 3.0, 0.0, 0.80, 1.20),
        ];
        let mut u1_bind = base_bind.clone();
        u1_bind.id = DefinitionId(821);
        u1_bind.definition.footprints[0].id = DefinitionId(820);
        u1_bind.definition.mappings = (1..=4u32)
            .map(|i| TerminalMap {
                package_terminal: PackageTerminalId(i),
                terminal: TerminalId(i),
                pin_delay: None,
            })
            .collect();

        // 3. Two-pad 0603-style SMD resistor footprint for R_CC1 / R_CC2.
        let mut r_fp = base_fp;
        r_fp.id = DefinitionId(830);
        r_fp.definition.pads = vec![
            make_smd(1, "1", 1, -0.8, 0.0, 0.70, 0.90),
            make_smd(2, "2", 2, 0.8, 0.0, 0.70, 0.90),
        ];
        let mut r_bind = base_bind;
        r_bind.id = DefinitionId(831);
        r_bind.definition.footprints[0].id = DefinitionId(830);
        r_bind.definition.mappings = (1..=2u32)
            .map(|i| TerminalMap {
                package_terminal: PackageTerminalId(i),
                terminal: TerminalId(i),
                pin_delay: None,
            })
            .collect();

        project.library.footprints.push(j1_fp);
        project.library.footprints.push(u1_fp);
        project.library.footprints.push(r_fp);
        project.library.bindings.push(j1_bind);
        project.library.bindings.push(u1_bind);
        project.library.bindings.push(r_bind);
        if let Some(comp) = project
            .library
            .components
            .iter_mut()
            .find(|c| c.id == base_inst.component.id)
        {
            for bid in [811u64, 821, 831] {
                if let Some(mut bref) = comp.definition.implementations.first().copied() {
                    bref.id = DefinitionId(bid);
                    comp.definition.implementations.push(bref);
                }
            }
        }

        let make_inst = |id: u64, des: &str, fp_id: u64, bind_id: u64| {
            let mut inst = base_inst.clone();
            inst.id = id;
            inst.designator = des.into();
            if let Some(p) = inst.physical.as_mut() {
                p.footprint = DefinitionId(fp_id);
                p.binding = DefinitionId(bind_id);
            }
            inst
        };
        *project.instances = vec![
            make_inst(901, "J1", 810, 811),
            make_inst(902, "U1", 820, 821),
            make_inst(903, "R_CC1", 830, 831),
            make_inst(904, "R_CC2", 830, 831),
        ];
        let make_place = |inst: u64, pos: [f64; 2], rot: f64| Placement {
            instance: inst,
            position: pt(pos),
            rotation_mdeg: mdeg(rot),
            layer: Layer::Top,
            locked: true,
            fill_override: Default::default(),
            pad_fill_overrides: Default::default(),
        };
        *project.placements = vec![
            make_place(901, [27.5, 4.6], 180.0),
            make_place(902, [27.5, 28.0], 0.0),
            make_place(903, [33.5, 10.5], 90.0),
            make_place(904, [21.5, 3.0], 90.0),
        ];

        // Nets: 1=VBUS, 2=USB_CC1, 3=USB_CC2, 4=USB_DP, 5=USB_DM, 6=SBU1(NC), 7=SBU2(NC), 8=GND
        *project.nets = vec![
            Net {
                id: 1,
                name: "VBUS".into(),
                terminals: vec![
                    Endpoint {
                        instance: 901,
                        terminal: TerminalId(1),
                    },
                    Endpoint {
                        instance: 902,
                        terminal: TerminalId(1),
                    },
                ],
            },
            Net {
                id: 2,
                name: "USB_CC1".into(),
                terminals: vec![
                    Endpoint {
                        instance: 901,
                        terminal: TerminalId(2),
                    },
                    Endpoint {
                        instance: 903,
                        terminal: TerminalId(1),
                    },
                ],
            },
            Net {
                id: 3,
                name: "USB_CC2".into(),
                terminals: vec![
                    Endpoint {
                        instance: 901,
                        terminal: TerminalId(3),
                    },
                    Endpoint {
                        instance: 904,
                        terminal: TerminalId(1),
                    },
                ],
            },
            Net {
                id: 4,
                name: "USB_DP".into(),
                terminals: vec![
                    Endpoint {
                        instance: 901,
                        terminal: TerminalId(4),
                    },
                    Endpoint {
                        instance: 902,
                        terminal: TerminalId(2),
                    },
                ],
            },
            Net {
                id: 5,
                name: "USB_DM".into(),
                terminals: vec![
                    Endpoint {
                        instance: 901,
                        terminal: TerminalId(5),
                    },
                    Endpoint {
                        instance: 902,
                        terminal: TerminalId(3),
                    },
                ],
            },
            Net {
                id: 6,
                name: "N_SBU1".into(),
                terminals: vec![Endpoint {
                    instance: 901,
                    terminal: TerminalId(6),
                }],
            },
            Net {
                id: 7,
                name: "N_SBU2".into(),
                terminals: vec![Endpoint {
                    instance: 901,
                    terminal: TerminalId(7),
                }],
            },
            Net {
                id: 8,
                name: "GND".into(),
                terminals: vec![
                    Endpoint {
                        instance: 901,
                        terminal: TerminalId(8),
                    },
                    Endpoint {
                        instance: 902,
                        terminal: TerminalId(4),
                    },
                    Endpoint {
                        instance: 903,
                        terminal: TerminalId(2),
                    },
                    Endpoint {
                        instance: 904,
                        terminal: TerminalId(2),
                    },
                ],
            },
        ];

        // Solid In1 GND reference plane so 90-ohm USB diff pair has unbroken reference.
        project.fills.push(Fill {
            id: 990,
            name: "GND_IN1".into(),
            net: Some(8),
            layer: CopperLayer::Inner(1),
            region: FillRegion::Board,
            outline: crate::library::Outline {
                start: pt([0.5, 0.5]),
                segments: vec![
                    crate::library::Segment::Line {
                        to: pt([54.5, 0.5]),
                    },
                    crate::library::Segment::Line {
                        to: pt([54.5, 39.5]),
                    },
                    crate::library::Segment::Line {
                        to: pt([0.5, 39.5]),
                    },
                    crate::library::Segment::Line { to: pt([0.5, 0.5]) },
                ],
            },
            priority: 0,
            settings: FillSettings::default(),
            locked: false,
            computed: None,
        });

        // Net classes: wide 0.65 mm Power VBUS (needs 1.05 mm > 0.784 mm portal at full
        // width, fits cleanly at 0.20 mm track_width_min!), 90-ohm USB pair, 0.15 mm Signal.
        let power_class = NetClass::from_spec(
            NetClassId(0),
            NetClassSpec {
                name: "Power".into(),
                track_width_nm: Some(nm(0.65)),
                track_width_min_nm: Some(nm(0.20)),
                clearance_nm: Some(nm(0.20)),
                via_drill_nm: Some(nm(0.30)),
                via_diameter_nm: Some(nm(0.70)),
                ..Default::default()
            },
        );
        let usb_class = NetClass::from_spec(
            NetClassId(1),
            NetClassSpec {
                name: "USB".into(),
                track_width_nm: Some(nm(0.20)),
                track_width_min_nm: Some(nm(0.09)),
                clearance_nm: Some(nm(0.127)),
                diff_pair_width_nm: Some(nm(0.20)),
                diff_pair_gap_nm: Some(nm(0.09)),
                via_drill_nm: Some(nm(0.30)),
                via_diameter_nm: Some(nm(0.60)),
                signal: SignalRules {
                    diff_impedance: Some(90.0),
                    impedance_tolerance: Some(10.0),
                    needs_unbroken_reference: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let sig_class = NetClass::from_spec(
            NetClassId(2),
            NetClassSpec {
                name: "Signal".into(),
                track_width_nm: Some(nm(0.15)),
                track_width_min_nm: Some(nm(0.09)),
                clearance_nm: Some(nm(0.127)),
                via_drill_nm: Some(nm(0.30)),
                via_diameter_nm: Some(nm(0.60)),
                ..Default::default()
            },
        );
        project.rules.net_classes = vec![power_class, usb_class, sig_class];
        project.rules.assignments = vec![
            NetClassAssignment {
                net: 1,
                class: NetClassId(0),
            },
            NetClassAssignment {
                net: 8,
                class: NetClassId(0),
            },
            NetClassAssignment {
                net: 4,
                class: NetClassId(1),
            },
            NetClassAssignment {
                net: 5,
                class: NetClassId(1),
            },
            NetClassAssignment {
                net: 2,
                class: NetClassId(2),
            },
            NetClassAssignment {
                net: 3,
                class: NetClassId(2),
            },
        ];
        project.rules.diff_pairs = vec![DiffPair {
            id: DiffPairId(0),
            name: "USB2".into(),
            positive: 4,
            negative: 5,
            target: None,
            endpoints: None,
        }];

        let profile = RoutingProfile::default();
        let brief = AutorouteBrief::default();

        // 1. Global ordering invariant: differential pair routes strictly ahead of
        //    single-ended USB_CC1 / USB_CC2 sharing the same fine-pitch connector.
        let global_plan = solve_global(&project, &brief, &profile);
        let first_cc_pos = global_plan
            .order
            .iter()
            .position(|&tid| matches!(global_plan.tasks[tid].net, 2 | 3));
        let last_pair_pos = global_plan
            .order
            .iter()
            .rposition(|&tid| global_plan.tasks[tid].is_pair);
        assert!(
            last_pair_pos.is_some()
                && first_cc_pos.is_some_and(|cc| last_pair_pos.unwrap_or(usize::MAX) < cc),
            "USB diff pair must order strictly ahead of USB_CC1/USB_CC2: order={:?}",
            global_plan
                .order
                .iter()
                .map(|&tid| (global_plan.tasks[tid].net, global_plan.tasks[tid].is_pair))
                .collect::<Vec<_>>()
        );

        // 2. Full board autoroute: 0 open nets, 0 new DRC errors, deterministic replay.
        let p1 = plan_autoroute(&project, &brief, &profile)?;
        let p2 = plan_autoroute(&project, &brief, &profile)?;
        assert!(
            p1.report.clean_pass,
            "expected clean pass on fine-pitch USB-C board (0 open nets): report={:#?}",
            p1.report
        );
        assert_eq!(p1.report.open_connections, 0, "report: {:#?}", p1.report);
        assert_eq!(p1.report.nets_open, 0, "report: {:#?}", p1.report);
        assert!(
            p1.report.findings_new.is_empty(),
            "expected zero new DRC findings: {:?}",
            p1.report.findings_new
        );
        assert_eq!(
            serde_json::to_vec(&p1.edits).ok(),
            serde_json::to_vec(&p2.edits).ok(),
            "fine-pitch USB-C autoroute must be byte-identical across runs"
        );

        // 3. Apply edits and verify zero clearance/min-width DRC errors AND that
        //    VBUS both necks down legally (>= 0.20 mm) at the tight pad portal
        //    and widens back to full Power trunk width (0.65 mm) in open space.
        let mut routed = project.clone();
        assert!(crate::layout::apply_routes(&mut routed, p1.edits).is_ok());
        let copper = BoardCopper::of(&routed);
        let (clearance_findings, _) = copper.clearance(&routed);
        assert!(
            clearance_findings.is_empty(),
            "unexpected clearance DRC findings: {clearance_findings:?}"
        );
        let vbus_tracks: Vec<&crate::model::Track> =
            routed.tracks.iter().filter(|t| t.net == 1).collect();
        assert!(!vbus_tracks.is_empty(), "expected routed VBUS tracks");
        for t in &vbus_tracks {
            assert!(
                t.width_mm() + 1e-6 >= 0.20,
                "VBUS track violated Power class track_width_min (0.20 mm): {t:?}"
            );
        }
        assert!(
            vbus_tracks.iter().any(|t| t.width_mm() >= 0.64),
            "expected VBUS to widen back to full 0.65 mm trunk width outside the pin field: {vbus_tracks:?}"
        );
        Ok(())
    }

    #[test]
    fn drawn_inner_fills_act_as_planes_and_stitch_smd_pads()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use super::connect::{fill_covers_point, own_plane_layers, plane_layers_for};
        use crate::ids::{DefinitionId, Endpoint};
        use crate::library::{Outline, Pad, PadKind, PadShape, Segment, TerminalMap};
        use crate::model::fill::{FillRegion, FillSettings};
        use crate::model::{Fill, Layer, Net, Placement, Stackup};
        use crate::units::PointNm;
        use crate::{PackageTerminalId, PadId, TerminalId};

        let rect_outline = |x0: f64, y0: f64, x1: f64, y1: f64| Outline {
            start: pt([x0, y0]),
            segments: vec![
                Segment::Line { to: pt([x1, y0]) },
                Segment::Line { to: pt([x1, y1]) },
                Segment::Line { to: pt([x0, y1]) },
                Segment::Line { to: pt([x0, y0]) },
            ],
        };

        let engine = Engine::demo()?;
        let mut project = engine.project().clone();
        project.tracks.clear();
        project.vias.clear();
        project.fills.clear();
        project.keepouts.clear();
        project.board_size = pt([55.0, 40.0]);
        project.stackup = Stackup::preset(4)?;
        // Mirror JLCPCB 4-layer stackups where `copper[i].plane` is false on all layers.
        for foil in &mut project.stackup.copper {
            foil.plane = false;
        }
        project.rules = crate::rules::ProjectRules {
            profile: Some(crate::rules::fixtures::jlcpcb_example()?),
            ..Default::default()
        };

        let pnm = |x: f64, y: f64| PointNm::from_mm_f64_rounded([x, y]).unwrap_or_default();
        let base_inst = project.instances[0].clone();
        let base_phys = base_inst.physical.ok_or("demo instance has no physical")?;
        let base_fp = project
            .library
            .footprints
            .iter()
            .find(|f| f.id == base_phys.footprint)
            .ok_or("missing base footprint")?
            .clone();
        let base_bind = project
            .library
            .bindings
            .iter()
            .find(|b| b.id == base_phys.binding)
            .ok_or("missing base binding")?
            .clone();
        let smd_tpl = base_fp.definition.pads[0].clone();
        let make_smd = |id: u32, num: &str, term: u32, x: f64, y: f64| -> Pad {
            let mut p = smd_tpl.clone();
            p.id = PadId(id);
            p.number = num.into();
            p.terminal = Some(PackageTerminalId(term));
            p.kind = PadKind::Smd;
            p.position = pnm(x, y);
            p.shape = PadShape::Rect {
                size: pnm(0.80, 0.80),
            };
            p.hole = None;
            p
        };

        // 4-pad SMD package: 1=GND, 2=+3V3, 3=SIG_A, 4=SIG_B.
        let mut ic_fp = base_fp.clone();
        ic_fp.id = DefinitionId(860);
        ic_fp.definition.pads = vec![
            make_smd(1, "1", 1, 0.0, -3.0),
            make_smd(2, "2", 2, 0.0, -1.0),
            make_smd(3, "3", 3, 0.0, 1.0),
            make_smd(4, "4", 4, 0.0, 3.0),
        ];
        let mut ic_bind = base_bind.clone();
        ic_bind.id = DefinitionId(861);
        ic_bind.definition.footprints[0].id = DefinitionId(860);
        ic_bind.definition.mappings = (1..=4)
            .map(|t| TerminalMap {
                package_terminal: PackageTerminalId(t),
                terminal: TerminalId(t),
                pin_delay: None,
            })
            .collect();
        project.library.footprints.push(ic_fp);
        project.library.bindings.push(ic_bind);
        if let Some(comp) = project
            .library
            .components
            .iter_mut()
            .find(|c| c.id == base_inst.component.id)
            && let Some(mut bref) = comp.definition.implementations.first().copied()
        {
            bref.id = DefinitionId(861);
            comp.definition.implementations.push(bref);
        }

        let make_inst = |id: u64, designator: &str| {
            let mut inst = base_inst.clone();
            inst.id = id;
            inst.designator = designator.into();
            let mut phys = base_phys;
            phys.footprint = DefinitionId(860);
            phys.binding = DefinitionId(861);
            inst.physical = Some(phys);
            inst
        };
        let make_place = |instance: u64, x: f64, y: f64| Placement {
            instance,
            position: pt([x, y]),
            rotation_mdeg: mdeg(0.0),
            layer: Layer::Top,
            locked: true,
            fill_override: Default::default(),
            pad_fill_overrides: Default::default(),
        };
        *project.instances = vec![make_inst(950, "U1"), make_inst(951, "U2")];
        *project.placements = vec![make_place(950, 14.0, 20.0), make_place(951, 40.0, 20.0)];
        let (gnd, v3v3, sig_a, sig_b) = (1, 2, 3, 4);
        *project.nets = vec![
            Net {
                id: gnd,
                name: "GND".into(),
                terminals: vec![
                    Endpoint {
                        instance: 950,
                        terminal: TerminalId(1),
                    },
                    Endpoint {
                        instance: 951,
                        terminal: TerminalId(1),
                    },
                ],
            },
            Net {
                id: v3v3,
                name: "+3V3".into(),
                terminals: vec![
                    Endpoint {
                        instance: 950,
                        terminal: TerminalId(2),
                    },
                    Endpoint {
                        instance: 951,
                        terminal: TerminalId(2),
                    },
                ],
            },
            Net {
                id: sig_a,
                name: "SIG_A".into(),
                terminals: vec![
                    Endpoint {
                        instance: 950,
                        terminal: TerminalId(3),
                    },
                    Endpoint {
                        instance: 951,
                        terminal: TerminalId(3),
                    },
                ],
            },
            Net {
                id: sig_b,
                name: "SIG_B".into(),
                terminals: vec![
                    Endpoint {
                        instance: 950,
                        terminal: TerminalId(4),
                    },
                    Endpoint {
                        instance: 951,
                        terminal: TerminalId(4),
                    },
                ],
            },
        ];

        // Drawn inner polygon fills (NOT FillRegion::Board!).
        *project.fills = vec![
            Fill {
                id: 980,
                name: "In1_GND".into(),
                net: Some(gnd),
                layer: CopperLayer::Inner(1),
                region: FillRegion::Drawn,
                outline: rect_outline(1.0, 1.0, 54.0, 39.0),
                priority: 0,
                settings: FillSettings::default(),
                locked: false,
                computed: None,
            },
            Fill {
                id: 981,
                name: "In2_3V3".into(),
                net: Some(v3v3),
                layer: CopperLayer::Inner(2),
                region: FillRegion::Drawn,
                outline: rect_outline(1.0, 1.0, 54.0, 39.0),
                priority: 0,
                settings: FillSettings::default(),
                locked: false,
                computed: None,
            },
        ];

        assert_eq!(own_plane_layers(&project, gnd), vec![CopperLayer::Inner(1)]);
        assert_eq!(
            own_plane_layers(&project, v3v3),
            vec![CopperLayer::Inner(2)]
        );
        let sig_planes = plane_layers_for(&project, &[sig_a]);
        assert!(sig_planes.contains(&CopperLayer::Inner(1)));
        assert!(sig_planes.contains(&CopperLayer::Inner(2)));

        let planned = plan_autoroute(
            &project,
            &AutorouteBrief::default(),
            &RoutingProfile::default(),
        )?;
        assert!(
            planned.report.clean_pass,
            "expected clean pass with drawn inner planes: {:#?}",
            planned.report
        );
        assert_eq!(planned.report.open_connections, 0);

        let mut routed = project.clone();
        assert!(crate::layout::apply_routes(&mut routed, planned.edits).is_ok());

        // SMD GND and +3V3 pads must be stitched to their drawn inner planes via vias.
        let gnd_vias = routed.vias.iter().filter(|v| v.net == gnd).count();
        let v3v3_vias = routed.vias.iter().filter(|v| v.net == v3v3).count();
        assert!(
            gnd_vias >= 2,
            "expected >= 2 GND stitching vias to drawn Inner 1 plane, got {gnd_vias}"
        );
        assert!(
            v3v3_vias >= 2,
            "expected >= 2 +3V3 stitching vias to drawn Inner 2 plane, got {v3v3_vias}"
        );

        // Zero signal tracks may cut through Inner 1 or Inner 2 reference planes.
        let inner_signal_tracks: Vec<_> = routed
            .tracks
            .iter()
            .filter(|t| {
                (t.net == sig_a || t.net == sig_b) && matches!(t.layer, CopperLayer::Inner(_))
            })
            .collect();
        assert!(
            inner_signal_tracks.is_empty(),
            "signal traces must not route on drawn inner planes: {inner_signal_tracks:?}"
        );

        // Part B: Split AGND / DGND drawn inner fills on Inner 1 stitch each pad
        // strictly inside its own covering zone (never crossing the split boundary).
        let mut split = project.clone();
        let (agnd, dgnd) = (10, 11);
        *split.instances = vec![
            make_inst(960, "U_A1"),
            make_inst(961, "U_A2"),
            make_inst(962, "U_D1"),
            make_inst(963, "U_D2"),
        ];
        *split.placements = vec![
            make_place(960, 12.0, 20.0),
            make_place(961, 24.0, 20.0), // 1.0 mm inside AGND right edge (x = 25)
            make_place(962, 29.0, 20.0), // 1.0 mm inside DGND left edge (x = 28)
            make_place(963, 42.0, 20.0),
        ];
        *split.nets = vec![
            Net {
                id: agnd,
                name: "AGND".into(),
                terminals: vec![
                    Endpoint {
                        instance: 960,
                        terminal: TerminalId(1),
                    },
                    Endpoint {
                        instance: 961,
                        terminal: TerminalId(1),
                    },
                ],
            },
            Net {
                id: dgnd,
                name: "DGND".into(),
                terminals: vec![
                    Endpoint {
                        instance: 962,
                        terminal: TerminalId(1),
                    },
                    Endpoint {
                        instance: 963,
                        terminal: TerminalId(1),
                    },
                ],
            },
        ];
        let agnd_fill = Fill {
            id: 982,
            name: "In1_AGND".into(),
            net: Some(agnd),
            layer: CopperLayer::Inner(1),
            region: FillRegion::Drawn,
            outline: rect_outline(1.0, 1.0, 25.0, 39.0),
            priority: 0,
            settings: FillSettings::default(),
            locked: false,
            computed: None,
        };
        let dgnd_fill = Fill {
            id: 983,
            name: "In1_DGND".into(),
            net: Some(dgnd),
            layer: CopperLayer::Inner(1),
            region: FillRegion::Drawn,
            outline: rect_outline(28.0, 1.0, 54.0, 39.0),
            priority: 0,
            settings: FillSettings::default(),
            locked: false,
            computed: None,
        };
        *split.fills = vec![agnd_fill.clone(), dgnd_fill.clone()];

        assert!(fill_covers_point(&split, &agnd_fill, [24.0, 17.0]));
        assert!(!fill_covers_point(&split, &agnd_fill, [29.0, 17.0]));
        assert!(fill_covers_point(&split, &dgnd_fill, [29.0, 17.0]));
        assert!(!fill_covers_point(&split, &dgnd_fill, [24.0, 17.0]));

        let rep_a = route_connect(
            &mut split,
            &RouteConnectRequest {
                net: Some(agnd),
                ..Default::default()
            },
        )?;
        let rep_d = route_connect(
            &mut split,
            &RouteConnectRequest {
                net: Some(dgnd),
                ..Default::default()
            },
        )?;
        assert!(rep_a.routed, "AGND split plane stitch failed: {rep_a:?}");
        assert!(rep_d.routed, "DGND split plane stitch failed: {rep_d:?}");

        let agnd_vias: Vec<_> = split.vias.iter().filter(|v| v.net == agnd).collect();
        let dgnd_vias: Vec<_> = split.vias.iter().filter(|v| v.net == dgnd).collect();
        assert!(agnd_vias.len() >= 2, "expected >= 2 AGND vias");
        assert!(dgnd_vias.len() >= 2, "expected >= 2 DGND vias");
        for v in &agnd_vias {
            assert!(
                fill_covers_point(&split, &agnd_fill, v.position_mm()),
                "AGND stitching via landed outside AGND zone: {v:?}"
            );
            assert!(
                !fill_covers_point(&split, &dgnd_fill, v.position_mm()),
                "AGND stitching via crossed into DGND zone: {v:?}"
            );
        }
        for v in &dgnd_vias {
            assert!(
                fill_covers_point(&split, &dgnd_fill, v.position_mm()),
                "DGND stitching via landed outside DGND zone: {v:?}"
            );
            assert!(
                !fill_covers_point(&split, &agnd_fill, v.position_mm()),
                "DGND stitching via crossed into AGND zone: {v:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn diff_pair_never_silently_splits_to_single_ended_trunks()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use super::connect::pair_impedance_defects;
        use crate::diagnostics::Error;
        use crate::ids::{DefinitionId, Endpoint};
        use crate::library::{Outline, Pad, PadKind, PadShape, Segment, TerminalMap};
        use crate::model::fill::{FillRegion, FillSettings};
        use crate::model::{Fill, Layer, Net, Placement, Stackup, Track};
        use crate::rules::netclass::{NetClass, NetClassAssignment, NetClassId, NetClassSpec};
        use crate::rules::signal::{DiffPair, DiffPairId, SignalRules};
        use crate::units::PointNm;
        use crate::{PackageTerminalId, PadId, TerminalId};

        let engine = Engine::demo()?;
        let mut project = engine.project().clone();
        project.tracks.clear();
        project.vias.clear();
        project.fills.clear();
        project.keepouts.clear();
        project.board_size = pt([55.0, 40.0]);
        project.stackup = Stackup::preset(4)?;
        project.rules = crate::rules::ProjectRules {
            profile: Some(crate::rules::fixtures::jlcpcb_example()?),
            ..Default::default()
        };

        let pnm = |x: f64, y: f64| PointNm::from_mm_f64_rounded([x, y]).unwrap_or_default();
        let base_inst = project.instances[0].clone();
        let base_phys = base_inst.physical.ok_or("demo instance has no physical")?;
        let base_fp = project
            .library
            .footprints
            .iter()
            .find(|f| f.id == base_phys.footprint)
            .ok_or("missing base footprint")?
            .clone();
        let base_bind = project
            .library
            .bindings
            .iter()
            .find(|b| b.id == base_phys.binding)
            .ok_or("missing base binding")?
            .clone();
        let smd_tpl = base_fp.definition.pads[0].clone();
        let make_smd = |id: u32, num: &str, term: u32, x: f64, y: f64| -> Pad {
            let mut p = smd_tpl.clone();
            p.id = PadId(id);
            p.number = num.into();
            p.terminal = Some(PackageTerminalId(term));
            p.kind = PadKind::Smd;
            p.position = pnm(x, y);
            p.shape = PadShape::Rect {
                size: pnm(0.60, 0.40),
            };
            p.hole = None;
            p
        };

        // 2-pad SMD footprint carrying DP (y = -0.5) and DN (y = +0.5).
        let mut dp_fp = base_fp.clone();
        dp_fp.id = DefinitionId(870);
        dp_fp.definition.pads = vec![
            make_smd(1, "1", 1, 0.0, -0.5),
            make_smd(2, "2", 2, 0.0, 0.5),
        ];
        let mut dp_bind = base_bind.clone();
        dp_bind.id = DefinitionId(871);
        dp_bind.definition.footprints[0].id = DefinitionId(870);
        dp_bind.definition.mappings = vec![
            TerminalMap {
                package_terminal: PackageTerminalId(1),
                terminal: TerminalId(1),
                pin_delay: None,
            },
            TerminalMap {
                package_terminal: PackageTerminalId(2),
                terminal: TerminalId(2),
                pin_delay: None,
            },
        ];
        project.library.footprints.push(dp_fp);
        project.library.bindings.push(dp_bind);
        if let Some(comp) = project
            .library
            .components
            .iter_mut()
            .find(|c| c.id == base_inst.component.id)
            && let Some(mut bref) = comp.definition.implementations.first().copied()
        {
            bref.id = DefinitionId(871);
            comp.definition.implementations.push(bref);
        }

        let make_inst = |id: u64, designator: &str| {
            let mut inst = base_inst.clone();
            inst.id = id;
            inst.designator = designator.into();
            let mut phys = base_phys;
            phys.footprint = DefinitionId(870);
            phys.binding = DefinitionId(871);
            inst.physical = Some(phys);
            inst
        };
        let make_place = |instance: u64, x: f64, y: f64| Placement {
            instance,
            position: pt([x, y]),
            rotation_mdeg: mdeg(0.0),
            layer: Layer::Top,
            locked: true,
            fill_override: Default::default(),
            pad_fill_overrides: Default::default(),
        };
        *project.instances = vec![make_inst(970, "J1"), make_inst(971, "U1")];
        *project.placements = vec![make_place(970, 12.0, 20.0), make_place(971, 38.0, 20.0)];

        let (dp_net, dn_net, blocker_net, gnd_net) = (1, 2, 3, 4);
        *project.nets = vec![
            Net {
                id: dp_net,
                name: "USB_DP".into(),
                terminals: vec![
                    Endpoint {
                        instance: 970,
                        terminal: TerminalId(1),
                    },
                    Endpoint {
                        instance: 971,
                        terminal: TerminalId(1),
                    },
                ],
            },
            Net {
                id: dn_net,
                name: "USB_DN".into(),
                terminals: vec![
                    Endpoint {
                        instance: 970,
                        terminal: TerminalId(2),
                    },
                    Endpoint {
                        instance: 971,
                        terminal: TerminalId(2),
                    },
                ],
            },
            Net {
                id: blocker_net,
                name: "WALL".into(),
                terminals: Vec::new(),
            },
            Net {
                id: gnd_net,
                name: "GND".into(),
                terminals: Vec::new(),
            },
        ];
        project.fills.push(Fill {
            id: 995,
            name: "In1_GND".into(),
            net: Some(gnd_net),
            layer: CopperLayer::Inner(1),
            region: FillRegion::Drawn,
            outline: Outline {
                start: pt([1.0, 1.0]),
                segments: vec![
                    Segment::Line {
                        to: pt([54.0, 1.0]),
                    },
                    Segment::Line {
                        to: pt([54.0, 39.0]),
                    },
                    Segment::Line {
                        to: pt([1.0, 39.0]),
                    },
                    Segment::Line { to: pt([1.0, 1.0]) },
                ],
            },
            priority: 0,
            settings: FillSettings::default(),
            locked: false,
            computed: None,
        });

        let usb_class = NetClass::from_spec(
            NetClassId(0),
            NetClassSpec {
                name: "USB".into(),
                track_width_nm: Some(nm(0.20)),
                track_width_min_nm: Some(nm(0.10)),
                clearance_nm: Some(nm(0.127)),
                diff_pair_width_nm: Some(nm(0.20)),
                diff_pair_gap_nm: Some(nm(0.12)),
                via_drill_nm: Some(nm(0.30)),
                via_diameter_nm: Some(nm(0.60)),
                signal: SignalRules {
                    diff_impedance: Some(90.0),
                    impedance_tolerance: Some(10.0),
                    pair_max_uncoupled_nm: Some(nm(3.0)),
                    pair_max_skew_nm: Some(nm(0.2)),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let pair = DiffPair {
            id: DiffPairId(0),
            name: "USB_D".into(),
            positive: dp_net,
            negative: dn_net,
            target: None,
            endpoints: None,
        };
        project.rules.net_classes = vec![usb_class];
        project.rules.assignments = vec![
            NetClassAssignment {
                net: dp_net,
                class: NetClassId(0),
            },
            NetClassAssignment {
                net: dn_net,
                class: NetClassId(0),
            },
        ];
        project.rules.diff_pairs = vec![pair.clone()];

        // 1. `route_single_net_connect` refuses inter-component routing of a
        //    registered diff-pair half (both whole-net and explicit from/to).
        let mut single_try = project.clone();
        let whole_err = route_connect(
            &mut single_try,
            &RouteConnectRequest {
                net: Some(dp_net),
                ..Default::default()
            },
        );
        match whole_err {
            Err(Error::Invalid(msg)) => {
                assert!(
                    msg.contains("\"pair\": 0"),
                    "expected error instructing caller to use pair id 0, got: {msg}"
                );
            }
            other => {
                return Err(format!(
                    "expected Err(Error::Invalid) for diff-pair half net, got {other:?}"
                )
                .into());
            }
        }
        let explicit_err = route_connect(
            &mut single_try,
            &RouteConnectRequest {
                net: Some(dn_net),
                from: Some(Endpoint {
                    instance: 970,
                    terminal: TerminalId(2),
                }),
                to: Some(Endpoint {
                    instance: 971,
                    terminal: TerminalId(2),
                }),
                ..Default::default()
            },
        );
        assert!(
            matches!(explicit_err, Err(Error::Invalid(_))),
            "expected Err(Error::Invalid) for explicit inter-component diff-pair half, got {explicit_err:?}"
        );

        // 2. `pair_impedance_defects` flags split-layer uncoupled trunks against
        //    `pair_max_uncoupled`, while NOT rejecting pre-tune skew on a cleanly
        //    coupled route.
        let mut split_layer = project.clone();
        *split_layer.tracks = vec![
            Track {
                id: 9001,
                net: dp_net,
                start: pt([12.0, 19.5]),
                end: pt([38.0, 19.5]),
                width_nm: nm(0.20),
                layer: CopperLayer::Inner(1),
                arc: None,
                teardrop: None,
                locked: false,
            },
            Track {
                id: 9002,
                net: dn_net,
                start: pt([12.0, 20.5]),
                end: pt([38.0, 20.5]),
                width_nm: nm(0.20),
                layer: CopperLayer::Top,
                arc: None,
                teardrop: None,
                locked: false,
            },
        ];
        assert!(
            pair_impedance_defects(&split_layer, &pair) > 0,
            "split-layer 100% uncoupled pair must report > 0 defects"
        );

        // Clean coupled pair on Top with 1.0 mm intentional skew (> pair_max_skew 0.2 mm)
        // must still score 0 pre-tune defects so skew matching can run after routing.
        let (pw, pg) = crate::layout::impedance::pair_width_gap(&project, dp_net, CopperLayer::Top);
        let pitch = pw + pg;
        let mut coupled_skewed = project.clone();
        *coupled_skewed.tracks = vec![
            Track {
                id: 9010,
                net: dp_net,
                start: pt([12.0, 19.5]),
                end: pt([13.0, 20.0 - 0.5 * pitch]),
                width_nm: nm(pw),
                layer: CopperLayer::Top,
                arc: None,
                teardrop: None,
                locked: false,
            },
            Track {
                id: 9011,
                net: dp_net,
                start: pt([13.0, 20.0 - 0.5 * pitch]),
                end: pt([37.0, 20.0 - 0.5 * pitch]),
                width_nm: nm(pw),
                layer: CopperLayer::Top,
                arc: None,
                teardrop: None,
                locked: false,
            },
            Track {
                id: 9012,
                net: dp_net,
                start: pt([37.0, 20.0 - 0.5 * pitch]),
                end: pt([38.0, 19.5]),
                width_nm: nm(pw),
                layer: CopperLayer::Top,
                arc: None,
                teardrop: None,
                locked: false,
            },
            Track {
                id: 9013,
                net: dn_net,
                start: pt([12.0, 20.5]),
                end: pt([13.0, 20.0 + 0.5 * pitch]),
                width_nm: nm(pw),
                layer: CopperLayer::Top,
                arc: None,
                teardrop: None,
                locked: false,
            },
            Track {
                id: 9014,
                net: dn_net,
                start: pt([13.0, 20.0 + 0.5 * pitch]),
                end: pt([37.0, 20.0 + 0.5 * pitch]),
                width_nm: nm(pw),
                layer: CopperLayer::Top,
                arc: None,
                teardrop: None,
                locked: false,
            },
            Track {
                id: 9015,
                net: dn_net,
                start: pt([37.0, 20.0 + 0.5 * pitch]),
                end: pt([38.0, 20.5]),
                width_nm: nm(pw),
                layer: CopperLayer::Top,
                arc: None,
                teardrop: None,
                locked: false,
            },
        ];
        assert_eq!(
            pair_impedance_defects(&coupled_skewed, &pair),
            0,
            "cleanly coupled pair within pair_max_uncoupled must score 0 defects"
        );

        // 3. Step 3 never silently lays uncoupled inter-component trunks when
        //    coupled routing is blocked: build a locked wall on Top spanning the
        //    board height with only a single-trace-wide slit (`max_vias: Some(0)`).
        let mut blocked = project.clone();
        // Wall tracks at x = 25.0 (width 0.40 mm), leaving a 0.60 mm center-to-center
        // slit (clear opening ~0.20 mm? Make opening 0.55 mm clear: enough for one
        // 0.20 mm trace + 2*0.127 mm = 0.454 mm, too narrow for a coupled pair!).
        // Top wall: y = 0.5..19.525, Bottom wall: y = 20.475..39.5 (center gap 0.95 mm,
        // edge-to-edge gap = 0.95 - 0.40 = 0.55 mm).
        *blocked.tracks = vec![
            Track {
                id: 9100,
                net: blocker_net,
                start: pt([25.0, 0.5]),
                end: pt([25.0, 19.525]),
                width_nm: nm(0.40),
                layer: CopperLayer::Top,
                arc: None,
                teardrop: None,
                locked: true,
            },
            Track {
                id: 9101,
                net: blocker_net,
                start: pt([25.0, 20.475]),
                end: pt([25.0, 39.5]),
                width_nm: nm(0.40),
                layer: CopperLayer::Top,
                arc: None,
                teardrop: None,
                locked: true,
            },
        ];
        let rep = route_connect(
            &mut blocked,
            &RouteConnectRequest {
                pair: Some(pair.id),
                max_vias: Some(0),
                ..Default::default()
            },
        )?;
        assert!(
            !rep.routed && rep.connections_remaining > 0 && rep.blocked.is_some(),
            "blocked coupled pair must stay open/Blocked instead of falling back to single-ended: {rep:?}"
        );
        // Neither half may have been silently bridged across the single-trace slit.
        let graph = crate::layout::CopperGraph::of(&blocked);
        let dp_open = graph.airwires().iter().any(|(a, _)| a.net == dp_net);
        let dn_open = graph.airwires().iter().any(|(a, _)| a.net == dn_net);
        assert!(
            dp_open && dn_open,
            "Step 3 must NEVER silently lay an uncoupled inter-component trunk (dp_open={dp_open}, dn_open={dn_open}, tracks={:?})",
            blocked
                .tracks
                .iter()
                .filter(|t| t.net == dp_net || t.net == dn_net)
                .collect::<Vec<_>>()
        );
        Ok(())
    }
}
