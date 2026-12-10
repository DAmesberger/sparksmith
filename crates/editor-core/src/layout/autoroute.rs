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
pub mod polish;
pub mod profile;
pub mod repair;
pub mod report;
pub mod strategy;
pub mod synth;
pub mod topo;
pub mod tune;
pub mod unroute;
pub mod wavefront;

pub use blueprint::BlockBlueprintAdherence;
pub use board::{
    AutorouteHooks, AutoroutePlan, AutorouteProgress, AutorouteReport, AutorouteStage,
    plan_autoroute, plan_autoroute_with_hooks, plan_autoroute_with_strategy_and_hooks,
};
pub use connect::{
    ConnectReport, RouteConnectRequest, diff_route_edits, plan_route_connect, route_connect,
};
pub use diagnostics::{
    BottleneckPart, CorridorTelemetry, LayerSaturation, PortalOverflow, RepairOption,
    ReturnPathBreak, ReturnPathBreakKind, RouteDiagnostics, build_diagnostics, diagnose_board,
};
pub use escape::{FanoutPadResult, FanoutPlan, FanoutReport, FanoutRequest, plan_fanout};
pub use floorplan::{
    FloorplanGuidance, FloorplanNetHint, RoutingTier, classify_routing_tiers,
    nets_leaving_floorplan_corridors,
};
pub use global::{
    AutorouteBrief, GlobalPlan, NetBrief, solve_global, solve_global_with_context,
    solve_global_with_wavefront,
};
pub use polish::{PolishReport, gloss_board};
pub use profile::RoutingProfile;
pub use repair::{
    BoardRepairSummary, BottleneckPortalCore, UnsatCore, WindowRepairOutcome,
    repair_unresolved_windows, solve_local_window,
};
pub use report::{
    NetRouteRow, NetRouteStatus, RouteReport, route_report, route_report_diagnosed,
    route_report_with_diagnostics,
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
mod tests {
    use super::*;
    use crate::layout::copper::BoardCopper;
    use crate::layout::{LayoutCommand, RouteRequest, ViaRequest};
    use crate::model::CopperLayer;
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
                    Operation::Layout(LayoutCommand::SetViaLock {
                        id: via_id,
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
                start: [11.5, 0.0],
                segments: vec![
                    crate::library::Segment::Line { to: [12.5, 0.0] },
                    crate::library::Segment::Line { to: [12.5, 40.0] },
                    crate::library::Segment::Line { to: [11.5, 40.0] },
                    crate::library::Segment::Line { to: [11.5, 0.0] },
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
                start: [11.5, 0.0],
                segments: vec![
                    crate::library::Segment::Line { to: [12.5, 0.0] },
                    crate::library::Segment::Line { to: [12.5, 40.0] },
                    crate::library::Segment::Line { to: [11.5, 40.0] },
                    crate::library::Segment::Line { to: [11.5, 0.0] },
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
}
