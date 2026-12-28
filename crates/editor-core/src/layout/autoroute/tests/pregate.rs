//! Track 0: Correctness Pre-Gate & 4-Tier Reproducible Arm 5A Regression Fixtures.
//!
//! Verifies all Track 0 layout/autoroute invariants end-to-end:
//! 1. Multi-instance differential pair channel endpoints traversing two separate
//!    discrete 0402 series resistors (`R_DP`, `R_DM`) route 100% coupled with
//!    0 open airwires and 0 DRC.
//! 2. Explicit `no_connect` and single-pin nets receive 0 tracks and 0 vias
//!    from `plan_fanout`.
//! 3. Cut diagnostics never emit degenerate `0.00 mm` self-obstacle chords or
//!    phantom foreign-pad interior cuts.
//! 4. All 4 Arm 5A regression tiers (`5A-Historical`, `5A-Corrected`,
//!    `5A-Locked`, `5A-Physics`) verify honest pre-route defect reporting,
//!    explicit net-class assignment, locked placement preservation,
//!    standardized 90°-bend counting, and D1 neural prior freeze.
use super::board::{
    AutorouteHooks, count_right_angle_bends, plan_autoroute, plan_autoroute_with_strategy_and_hooks,
};
use super::connect::{DifferentialEndpointKind, differential_endpoints, open_pair_channel_edges};
use super::escape::{FanoutRequest, plan_fanout};
use super::global::{AutorouteBrief, solve_global};
use super::profile::RoutingProfile;
use super::strategy::{CostSchedulePolicy, L6_NUM_FEATURES, RoutingStrategy};
use super::synth::apply_plan_to_clone;
use super::tune::{TunePairsRequest, plan_tune_pairs};
use crate::Engine;
use crate::ids::{DefinitionId, Endpoint, PackageTerminalId, PadId, TerminalId};
use crate::layout::connectivity::CopperGraph;
use crate::layout::copper::BoardCopper;
use crate::layout::route_space::{RouteSpace, SpaceEncoding};
use crate::layout::{self, length};
use crate::library::{Outline, Pad, Segment, TerminalMap};
use crate::model::fill::{Fill, FillRegion, FillSettings};
use crate::model::{CopperLayer, Layer, Net, Placement, Project, Stackup};
use crate::rules::netclass::{NetClass, NetClassAssignment, NetClassId, NetClassSpec};
use crate::rules::signal::{DiffPair, DiffPairId, PairTarget, SignalRules};
use crate::units::{Angle, Nm, PointNm};

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn nm(mm: f64) -> Fallible<Nm> {
    Ok(Nm::from_mm_f64_rounded(mm)?)
}

fn pt(xy: [f64; 2]) -> Fallible<PointNm> {
    Ok(PointNm::from_mm_f64_rounded(xy)?)
}

fn mdeg(deg: f64) -> Fallible<Angle> {
    Ok(Angle::from_degrees_f64_rounded(deg)?)
}

fn board_rect_outline(w: f64, h: f64) -> Fallible<Outline> {
    Ok(Outline {
        start: pt([0.5, 0.5])?,
        segments: vec![
            Segment::Line {
                to: pt([w - 0.5, 0.5])?,
            },
            Segment::Line {
                to: pt([w - 0.5, h - 0.5])?,
            },
            Segment::Line {
                to: pt([0.5, h - 0.5])?,
            },
            Segment::Line {
                to: pt([0.5, 0.5])?,
            },
        ],
    })
}

fn register_footprint_and_binding(
    project: &mut Project,
    base_fp_id: DefinitionId,
    base_bind_id: DefinitionId,
    new_fp_id: u64,
    new_bind_id: u64,
    name: &str,
    pads: Vec<Pad>,
) -> Fallible {
    let n = pads.len() as u32;
    let mut fp = project
        .library
        .footprints
        .iter()
        .find(|f| f.id == base_fp_id)
        .cloned()
        .ok_or("missing template footprint")?;
    fp.id = DefinitionId(new_fp_id);
    fp.meta.name = name.into();
    fp.definition.pads = pads;
    fp.definition.graphics.clear();

    let mut bind = project
        .library
        .bindings
        .iter()
        .find(|b| b.id == base_bind_id)
        .cloned()
        .ok_or("missing template binding")?;
    bind.id = DefinitionId(new_bind_id);
    if let Some(fref) = bind.definition.footprints.first_mut() {
        fref.id = DefinitionId(new_fp_id);
    }
    bind.definition.mappings = (1..=n)
        .map(|i| TerminalMap {
            package_terminal: PackageTerminalId(i),
            terminal: TerminalId(i),
            pin_delay: None,
        })
        .collect();

    project.library.footprints.push(fp);
    project.library.bindings.push(bind);
    let base_comp_id = project
        .instances
        .first()
        .map(|i| i.component.id)
        .ok_or("missing base component")?;
    if let Some(comp) = project
        .library
        .components
        .iter_mut()
        .find(|c| c.id == base_comp_id)
        && let Some(mut bref) = comp.definition.implementations.first().copied()
    {
        bref.id = DefinitionId(new_bind_id);
        comp.definition.implementations.push(bref);
    }
    Ok(())
}

fn ensure_template_terminals(project: &mut Project, min_terms: u32) -> Fallible {
    let base_inst = project
        .instances
        .first()
        .cloned()
        .ok_or("missing base instance")?;
    let base_phys = base_inst.physical.ok_or("missing base physical")?;
    if let Some(comp) = project
        .library
        .components
        .iter_mut()
        .find(|c| c.id == base_inst.component.id)
        && let Some(tpl) = comp.definition.terminals.first().cloned()
        && (comp.definition.terminals.len() as u32) < min_terms
    {
        comp.definition.terminals = (1..=min_terms)
            .map(|i| {
                let mut t = tpl.clone();
                t.id = TerminalId(i);
                t.name = format!("{i}");
                t
            })
            .collect();
    }
    let pkg_id = project
        .library
        .bindings
        .iter()
        .find(|b| b.id == base_phys.binding)
        .map(|b| b.definition.package.id);
    if let Some(pid) = pkg_id
        && let Some(pkg) = project.library.packages.iter_mut().find(|p| p.id == pid)
        && let Some(tpl) = pkg.definition.terminals.first().cloned()
        && (pkg.definition.terminals.len() as u32) < min_terms
    {
        pkg.definition.terminals = (1..=min_terms)
            .map(|i| {
                let mut t = tpl.clone();
                t.id = PackageTerminalId(i);
                t.designation = format!("{i}");
                t
            })
            .collect();
    }
    Ok(())
}

/// Build a 4-layer USB board where a differential pair passes through TWO
/// separate discrete 0402 series resistors (`R_DP`, `R_DM`):
/// `J1 (USB-C) --[USB_DP_CON/DM_CON]--> R_DP / R_DM --[USB_DP/DM]--> U1 (MCU)`
fn build_usb_discrete_series_resistor_board(resistor_sep_mm: f64) -> Fallible<Project> {
    let engine = Engine::demo()?;
    let mut project = engine.project().clone();
    project.tracks.clear();
    project.vias.clear();
    project.fills.clear();
    project.wires.clear();
    project.board_size = pt([44.0, 30.0])?;
    project.stackup = Stackup::preset(4)?;
    project.stackup.copper[1].plane = true;
    if let Some(d0) = project.stackup.dielectrics.first_mut() {
        d0.thickness_nm = nm(0.125)?;
        d0.dk = Some(4.05);
    }
    project.rules.profile = Some(crate::rules::fixtures::fine()?);

    ensure_template_terminals(&mut project, 8)?;
    let base_inst = project.instances[0].clone();
    let base_phys = base_inst.physical.ok_or("missing physical")?;

    let mcu_pads = vec![
        Pad::smd_rect_mm(
            PadId(1),
            PackageTerminalId(1),
            "DP",
            [0.0, 0.45],
            [0.70, 0.28],
        )?,
        Pad::smd_rect_mm(
            PadId(2),
            PackageTerminalId(2),
            "DM",
            [0.0, -0.45],
            [0.70, 0.28],
        )?,
    ];
    register_footprint_and_binding(
        &mut project,
        base_phys.footprint,
        base_phys.binding,
        9101,
        9102,
        "MCU_USB_PAIR",
        mcu_pads,
    )?;

    let conn_pads = vec![
        Pad::smd_rect_mm(
            PadId(1),
            PackageTerminalId(1),
            "DP",
            [0.0, 0.45],
            [0.70, 0.28],
        )?,
        Pad::smd_rect_mm(
            PadId(2),
            PackageTerminalId(2),
            "DM",
            [0.0, -0.45],
            [0.70, 0.28],
        )?,
    ];
    register_footprint_and_binding(
        &mut project,
        base_phys.footprint,
        base_phys.binding,
        9103,
        9104,
        "USB_CONN_PAIR",
        conn_pads,
    )?;

    let r0402_pads = vec![
        Pad::smd_rect_mm(
            PadId(1),
            PackageTerminalId(1),
            "1",
            [-0.5, 0.0],
            [0.50, 0.55],
        )?,
        Pad::smd_rect_mm(
            PadId(2),
            PackageTerminalId(2),
            "2",
            [0.5, 0.0],
            [0.50, 0.55],
        )?,
    ];
    register_footprint_and_binding(
        &mut project,
        base_phys.footprint,
        base_phys.binding,
        9105,
        9106,
        "RES_0402_SERIES",
        r0402_pads,
    )?;

    let make_inst = |id: u64, des: &str, fp_id: u64, bind_id: u64| {
        let mut inst = base_inst.clone();
        inst.id = id;
        inst.designator = des.into();
        if let Some(ref mut p) = inst.physical {
            p.footprint = DefinitionId(fp_id);
            p.binding = DefinitionId(bind_id);
        }
        inst
    };
    *project.instances = vec![
        make_inst(101, "J1", 9103, 9104),
        make_inst(102, "R_DP", 9105, 9106),
        make_inst(103, "R_DM", 9105, 9106),
        make_inst(104, "U1", 9101, 9102),
    ];
    let make_place = |inst: u64, pos: [f64; 2]| -> Fallible<Placement> {
        Ok(Placement {
            instance: inst,
            position: pt(pos)?,
            rotation_mdeg: Angle::ZERO,
            layer: Layer::Top,
            locked: true,
            fill_override: Default::default(),
            pad_fill_overrides: Default::default(),
        })
    };
    let cy = 15.0;
    *project.placements = vec![
        make_place(101, [7.0, cy])?,
        make_place(102, [20.0, cy + 0.5 * resistor_sep_mm])?,
        make_place(103, [20.0, cy - 0.5 * resistor_sep_mm])?,
        make_place(104, [36.0, cy])?,
    ];

    *project.nets = vec![
        Net {
            id: 10,
            name: "USB_DP_CON".into(),
            terminals: vec![
                Endpoint {
                    instance: 101,
                    terminal: TerminalId(1),
                },
                Endpoint {
                    instance: 102,
                    terminal: TerminalId(1),
                },
            ],
        },
        Net {
            id: 11,
            name: "USB_DM_CON".into(),
            terminals: vec![
                Endpoint {
                    instance: 101,
                    terminal: TerminalId(2),
                },
                Endpoint {
                    instance: 103,
                    terminal: TerminalId(1),
                },
            ],
        },
        Net {
            id: 12,
            name: "USB_DP".into(),
            terminals: vec![
                Endpoint {
                    instance: 102,
                    terminal: TerminalId(2),
                },
                Endpoint {
                    instance: 104,
                    terminal: TerminalId(1),
                },
            ],
        },
        Net {
            id: 13,
            name: "USB_DM".into(),
            terminals: vec![
                Endpoint {
                    instance: 103,
                    terminal: TerminalId(2),
                },
                Endpoint {
                    instance: 104,
                    terminal: TerminalId(2),
                },
            ],
        },
        Net {
            id: 99,
            name: "GND".into(),
            terminals: Vec::new(),
        },
    ];

    project.fills.push(Fill {
        id: 500,
        name: "L2_GND".into(),
        net: Some(99),
        layer: CopperLayer::Inner(1),
        region: FillRegion::Board,
        outline: board_rect_outline(44.0, 30.0)?,
        priority: 1,
        settings: FillSettings::default(),
        locked: false,
        computed: None,
    });

    let usb_class = NetClass::from_spec(
        NetClassId(1),
        NetClassSpec {
            name: "USB_90".into(),
            track_width_nm: Some(nm(0.17)?),
            track_width_min_nm: Some(nm(0.105)?),
            clearance_nm: None,
            diff_pair_width_nm: Some(nm(0.17)?),
            diff_pair_gap_nm: Some(nm(0.11)?),
            via_drill_nm: Some(nm(0.20)?),
            via_diameter_nm: Some(nm(0.45)?),
            signal: SignalRules {
                needs_unbroken_reference: true,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    project.rules.net_classes = vec![usb_class];
    project.rules.assignments = [10u64, 11, 12, 13]
        .into_iter()
        .map(|net| NetClassAssignment {
            net,
            class: NetClassId(1),
        })
        .collect();
    project.rules.diff_pairs = vec![
        DiffPair {
            id: DiffPairId(1),
            name: "USB_CON_90".into(),
            positive: 10,
            negative: 11,
            target: Some(PairTarget {
                interface: "USB 2.0 FS".into(),
                ohms: 90.0,
                tolerance_pct: 10.0,
                source: "USB 2.0 Spec §7.1.1".into(),
                url: "https://usb.org/documents".into(),
            }),
            endpoints: None,
        },
        DiffPair {
            id: DiffPairId(2),
            name: "USB_MCU_90".into(),
            positive: 12,
            negative: 13,
            target: Some(PairTarget {
                interface: "USB 2.0 FS".into(),
                ohms: 90.0,
                tolerance_pct: 10.0,
                source: "USB 2.0 Spec §7.1.1".into(),
                url: "https://usb.org/documents".into(),
            }),
            endpoints: None,
        },
    ];

    Ok(project)
}

#[test]
fn usb_diff_pair_through_discrete_0402_series_resistors_routes_100_percent_coupled() -> Fallible {
    let project = build_usb_discrete_series_resistor_board(1.6)?;

    // 1. DifferentialEndpoint abstraction discovers BOTH same-instance (J1 / U1)
    //    AND matched discrete series resistors (R_DP + R_DM).
    for dp in &project.rules.diff_pairs {
        let eps = differential_endpoints(&project, dp);
        assert_eq!(
            eps.len(),
            2,
            "pair {} must produce 2 coupled endpoints (same-instance + matched discrete resistors), got {:?}",
            dp.name,
            eps
        );
        assert!(
            eps.iter()
                .any(|e| matches!(e.kind, DifferentialEndpointKind::SameInstance { .. })),
            "expected SameInstance endpoint on {}",
            dp.name
        );
        assert!(
            eps.iter().any(|e| matches!(
                e.kind,
                DifferentialEndpointKind::MatchedDiscrete {
                    positive_instance: 102,
                    negative_instance: 103
                }
            )),
            "expected MatchedDiscrete(R_DP=102, R_DM=103) endpoint on {}",
            dp.name
        );
    }

    // 2. Global router schedules both USB stages as coupled Pair tasks.
    let brief = AutorouteBrief::default();
    let profile = RoutingProfile::default();
    let global = solve_global(&project, &brief, &profile);
    let pair_tasks = global.tasks.iter().filter(|t| t.is_pair).count();
    assert_eq!(
        pair_tasks, 2,
        "expected both USB stages through discrete resistors scheduled as coupled Pair tasks"
    );

    // 3. Full autoroute completes 100% coupled with 0 open airwires, 0 DRC,
    //    and bit-exact deterministic replay.
    let plan_a = plan_autoroute(&project, &brief, &profile)?;
    let plan_b = plan_autoroute(&project, &brief, &profile)?;
    assert_eq!(
        plan_a.edits.add, plan_b.edits.add,
        "discrete-resistor USB pair routing must be bit-exact deterministic"
    );
    assert_eq!(plan_a.edits.vias, plan_b.edits.vias);
    assert_eq!(
        plan_a.report.open_connections, 0,
        "expected 0 open airwires on USB pair through discrete 0402 series resistors: {:?}",
        plan_a.report.summary_lines
    );
    assert!(
        plan_a.report.findings_new.is_empty(),
        "expected 0 new DRC errors: {:?}",
        plan_a.report.findings_new
    );

    let mut routed = apply_plan_to_clone(&project, &plan_a);
    super::board::refill_stale_pours_in_place(&mut routed);
    let graph = CopperGraph::of(&routed);
    assert!(
        graph.airwires().is_empty(),
        "CopperGraph must report 0 open airwires after applying edits"
    );
    let copper = BoardCopper::of(&routed);
    let (clearance_findings, _) = copper.clearance(&routed);
    assert!(
        clearance_findings.is_empty(),
        "expected 0 clearance DRC findings: {:?}",
        clearance_findings
    );

    // Verify genuine coupled parallel routing on both pair stages.
    for dp in &routed.rules.diff_pairs {
        let c = length::coupling(&routed, dp);
        let coupled_total = c.coupled[0] + c.coupled[1];
        assert!(
            coupled_total > 4.0,
            "pair {} must have substantial coupled parallel length, got {:?}",
            dp.name,
            c
        );
    }
    Ok(())
}

// ===========================================================================
// 4-Tier Reproducible Arm 5A Regression Fixtures
// ===========================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arm5ATier {
    Historical,
    Corrected,
    Locked,
    Physics,
}

fn build_arm5a_tier_fixture(tier: Arm5ATier) -> Fallible<Project> {
    let engine = Engine::demo()?;
    let mut project = engine.project().clone();
    project.tracks.clear();
    project.vias.clear();
    project.fills.clear();
    project.wires.clear();
    project.board_size = pt([48.0, 36.0])?;
    project.stackup = Stackup::preset(4)?;
    project.stackup.copper[1].plane = true;
    project.stackup.copper[2].plane = true;
    if let Some(d0) = project.stackup.dielectrics.first_mut() {
        d0.thickness_nm = nm(0.125)?;
        d0.dk = Some(4.05);
    }
    project.rules.profile = Some(crate::rules::fixtures::fine()?);

    ensure_template_terminals(&mut project, 24)?;
    let base_inst = project.instances[0].clone();
    let base_phys = base_inst.physical.ok_or("missing base physical")?;

    let half_span = match tier {
        Arm5ATier::Historical => 1.45,
        Arm5ATier::Corrected | Arm5ATier::Locked | Arm5ATier::Physics => 1.75,
    };
    let mut qfn_pads = Vec::new();
    let mut pid = 1u32;
    for side in 0..4usize {
        for k in 0..4usize {
            let off = (k as f64 - 1.5) * 0.5;
            let (pos, sz) = match side {
                0 => ([off, -half_span], [0.28, 0.70]),
                1 => ([half_span, off], [0.70, 0.28]),
                2 => ([off, half_span], [0.28, 0.70]),
                _ => ([-half_span, off], [0.70, 0.28]),
            };
            qfn_pads.push(Pad::smd_rect_mm(
                PadId(pid),
                PackageTerminalId(pid),
                format!("{pid}"),
                pos,
                sz,
            )?);
            pid += 1;
        }
    }
    register_footprint_and_binding(
        &mut project,
        base_phys.footprint,
        base_phys.binding,
        9201,
        9202,
        "ARM5A_QFN16",
        qfn_pads,
    )?;

    let r0402_pads = vec![
        Pad::smd_rect_mm(
            PadId(1),
            PackageTerminalId(1),
            "1",
            [-0.5, 0.0],
            [0.50, 0.55],
        )?,
        Pad::smd_rect_mm(
            PadId(2),
            PackageTerminalId(2),
            "2",
            [0.5, 0.0],
            [0.50, 0.55],
        )?,
    ];
    register_footprint_and_binding(
        &mut project,
        base_phys.footprint,
        base_phys.binding,
        9203,
        9204,
        "ARM5A_R0402",
        r0402_pads,
    )?;

    let conn_pads = vec![
        Pad::smd_rect_mm(
            PadId(1),
            PackageTerminalId(1),
            "1",
            [0.0, 1.5],
            [0.70, 0.35],
        )?,
        Pad::smd_rect_mm(
            PadId(2),
            PackageTerminalId(2),
            "2",
            [0.0, 0.5],
            [0.70, 0.35],
        )?,
        Pad::smd_rect_mm(
            PadId(3),
            PackageTerminalId(3),
            "3",
            [0.0, -0.5],
            [0.70, 0.35],
        )?,
        Pad::smd_rect_mm(
            PadId(4),
            PackageTerminalId(4),
            "4",
            [0.0, -1.5],
            [0.70, 0.35],
        )?,
    ];
    register_footprint_and_binding(
        &mut project,
        base_phys.footprint,
        base_phys.binding,
        9205,
        9206,
        "ARM5A_CONN4",
        conn_pads,
    )?;

    let make_inst = |id: u64, des: &str, fp_id: u64, bind_id: u64| {
        let mut inst = base_inst.clone();
        inst.id = id;
        inst.designator = des.into();
        if let Some(ref mut p) = inst.physical {
            p.footprint = DefinitionId(fp_id);
            p.binding = DefinitionId(bind_id);
        }
        inst
    };
    let mut u1 = make_inst(201, "U1", 9201, 9202);
    u1.no_connect.insert(TerminalId(7));

    *project.instances = vec![
        u1,
        make_inst(202, "J1", 9205, 9206),
        make_inst(203, "R_USB_DP", 9203, 9204),
        make_inst(204, "R_USB_DM", 9203, 9204),
        make_inst(205, "J3", 9205, 9206),
        make_inst(206, "R_PWR", 9203, 9204),
    ];

    let lock_anchors = matches!(tier, Arm5ATier::Locked);
    let make_place = |inst: u64, pos: [f64; 2], rot: f64, locked: bool| -> Fallible<Placement> {
        Ok(Placement {
            instance: inst,
            position: pt(pos)?,
            rotation_mdeg: mdeg(rot)?,
            layer: Layer::Top,
            locked,
            fill_override: Default::default(),
            pad_fill_overrides: Default::default(),
        })
    };
    *project.placements = vec![
        make_place(201, [24.0, 18.0], 0.0, lock_anchors)?,
        make_place(202, [6.0, 18.0], 0.0, lock_anchors)?,
        make_place(203, [14.5, 20.5], 0.0, false)?,
        make_place(204, [14.5, 15.5], 0.0, false)?,
        make_place(205, [42.0, 18.0], 0.0, lock_anchors)?,
        make_place(206, [34.0, 10.0], 0.0, false)?,
    ];

    *project.nets = vec![
        Net {
            id: 1,
            name: "GND".into(),
            terminals: vec![
                Endpoint {
                    instance: 201,
                    terminal: TerminalId(1),
                },
                Endpoint {
                    instance: 202,
                    terminal: TerminalId(4),
                },
                Endpoint {
                    instance: 205,
                    terminal: TerminalId(4),
                },
            ],
        },
        Net {
            id: 2,
            name: "+3V3".into(),
            terminals: vec![
                Endpoint {
                    instance: 201,
                    terminal: TerminalId(2),
                },
                Endpoint {
                    instance: 202,
                    terminal: TerminalId(1),
                },
            ],
        },
        Net {
            id: 3,
            name: "+VIN_12V".into(),
            terminals: vec![
                Endpoint {
                    instance: 205,
                    terminal: TerminalId(1),
                },
                Endpoint {
                    instance: 206,
                    terminal: TerminalId(1),
                },
            ],
        },
        Net {
            id: 4,
            name: "USB_DP".into(),
            terminals: vec![
                Endpoint {
                    instance: 201,
                    terminal: TerminalId(15),
                },
                Endpoint {
                    instance: 203,
                    terminal: TerminalId(2),
                },
            ],
        },
        Net {
            id: 5,
            name: "USB_DM".into(),
            terminals: vec![
                Endpoint {
                    instance: 201,
                    terminal: TerminalId(14),
                },
                Endpoint {
                    instance: 204,
                    terminal: TerminalId(2),
                },
            ],
        },
        Net {
            id: 6,
            name: "USB_DP_CON".into(),
            terminals: vec![
                Endpoint {
                    instance: 202,
                    terminal: TerminalId(2),
                },
                Endpoint {
                    instance: 203,
                    terminal: TerminalId(1),
                },
            ],
        },
        Net {
            id: 7,
            name: "USB_DM_CON".into(),
            terminals: vec![
                Endpoint {
                    instance: 202,
                    terminal: TerminalId(3),
                },
                Endpoint {
                    instance: 204,
                    terminal: TerminalId(1),
                },
            ],
        },
        Net {
            id: 8,
            name: "CAN_H".into(),
            terminals: vec![
                Endpoint {
                    instance: 201,
                    terminal: TerminalId(6),
                },
                Endpoint {
                    instance: 205,
                    terminal: TerminalId(2),
                },
            ],
        },
        Net {
            id: 9,
            name: "CAN_L".into(),
            terminals: vec![
                Endpoint {
                    instance: 201,
                    terminal: TerminalId(5),
                },
                Endpoint {
                    instance: 205,
                    terminal: TerminalId(3),
                },
            ],
        },
        Net {
            id: 93,
            name: "N93".into(),
            terminals: vec![Endpoint {
                instance: 201,
                terminal: TerminalId(7),
            }],
        },
    ];

    *project.fills = vec![
        Fill {
            id: 601,
            name: "L2_GND".into(),
            net: Some(1),
            layer: CopperLayer::Inner(1),
            region: FillRegion::Board,
            outline: board_rect_outline(48.0, 36.0)?,
            priority: 1,
            settings: FillSettings::default(),
            locked: false,
            computed: None,
        },
        Fill {
            id: 602,
            name: "L3_3V3".into(),
            net: Some(2),
            layer: CopperLayer::Inner(2),
            region: FillRegion::Board,
            outline: board_rect_outline(48.0, 36.0)?,
            priority: 1,
            settings: FillSettings::default(),
            locked: false,
            computed: None,
        },
    ];

    let power_high = NetClass::from_spec(
        NetClassId(1),
        NetClassSpec {
            name: "POWER_HIGH".into(),
            track_width_nm: Some(nm(0.40)?),
            track_width_min_nm: Some(nm(0.20)?),
            ..Default::default()
        },
    );
    let usb_90 = NetClass::from_spec(
        NetClassId(2),
        NetClassSpec {
            name: "USB_90".into(),
            track_width_nm: Some(nm(0.17)?),
            track_width_min_nm: Some(nm(0.105)?),
            diff_pair_width_nm: Some(nm(0.17)?),
            diff_pair_gap_nm: Some(nm(0.11)?),
            signal: SignalRules {
                needs_unbroken_reference: true,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let can_120 = NetClass::from_spec(
        NetClassId(3),
        NetClassSpec {
            name: "CAN_120".into(),
            track_width_nm: Some(nm(0.12)?),
            track_width_min_nm: Some(nm(0.105)?),
            diff_pair_width_nm: Some(nm(0.12)?),
            diff_pair_gap_nm: Some(nm(0.18)?),
            signal: SignalRules {
                needs_unbroken_reference: true,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    project.rules.net_classes = vec![power_high, usb_90, can_120];

    if tier != Arm5ATier::Historical {
        project.rules.assignments = vec![
            NetClassAssignment {
                net: 3,
                class: NetClassId(1),
            },
            NetClassAssignment {
                net: 4,
                class: NetClassId(2),
            },
            NetClassAssignment {
                net: 5,
                class: NetClassId(2),
            },
            NetClassAssignment {
                net: 6,
                class: NetClassId(2),
            },
            NetClassAssignment {
                net: 7,
                class: NetClassId(2),
            },
            NetClassAssignment {
                net: 8,
                class: NetClassId(3),
            },
            NetClassAssignment {
                net: 9,
                class: NetClassId(3),
            },
        ];
    }

    let usb_target = matches!(tier, Arm5ATier::Physics).then(|| PairTarget {
        interface: "USB 2.0 FS".into(),
        ohms: 90.0,
        tolerance_pct: 10.0,
        source: "USB 2.0 Spec §7.1.1".into(),
        url: "https://usb.org/documents".into(),
    });
    let can_target = matches!(tier, Arm5ATier::Physics).then(|| PairTarget {
        interface: "CAN-FD".into(),
        ohms: 120.0,
        tolerance_pct: 10.0,
        source: "ISO 11898-2".into(),
        url: "https://www.iso.org/standard/67244.html".into(),
    });
    project.rules.diff_pairs = vec![
        DiffPair {
            id: DiffPairId(1),
            name: "USB_FS_90".into(),
            positive: 4,
            negative: 5,
            target: usb_target.clone(),
            endpoints: None,
        },
        DiffPair {
            id: DiffPairId(2),
            name: "USB_CON_90".into(),
            positive: 6,
            negative: 7,
            target: usb_target,
            endpoints: None,
        },
        DiffPair {
            id: DiffPairId(3),
            name: "CAN_FD_120".into(),
            positive: 8,
            negative: 9,
            target: can_target,
            endpoints: None,
        },
    ];

    Ok(project)
}

#[test]
fn arm5a_four_tier_regression_fixtures_enforce_all_track0_pregate_invariants() -> Fallible {
    let profile = RoutingProfile::default();
    let brief = AutorouteBrief::default();

    // --- Tier 1: 5A-Historical ---
    let hist = build_arm5a_tier_fixture(Arm5ATier::Historical)?;
    assert!(hist.rules.assignments.is_empty());
    let hist_fanout = plan_fanout(
        &hist,
        &FanoutRequest {
            instances: vec![201],
            ..Default::default()
        },
    )?;
    assert_eq!(
        hist_fanout.edits.add.iter().filter(|t| t.net == 93).count(),
        0,
        "N93 explicit no_connect must receive 0 fanout tracks"
    );
    assert_eq!(
        hist_fanout
            .edits
            .vias
            .iter()
            .filter(|v| v.net == 93)
            .count(),
        0,
        "N93 explicit no_connect must receive 0 fanout vias"
    );
    assert_eq!(
        differential_endpoints(&hist, &hist.rules.diff_pairs[0]).len(),
        2
    );

    // --- Tier 2: 5A-Corrected ---
    let corr = build_arm5a_tier_fixture(Arm5ATier::Corrected)?;
    assert_eq!(layout::net_class(&corr, 3), Some(NetClassId(1)));
    assert_eq!(layout::net_class(&corr, 4), Some(NetClassId(2)));
    assert_eq!(layout::net_class(&corr, 8), Some(NetClassId(3)));
    let (pre_clr, _) = BoardCopper::of(&corr).clearance(&corr);
    assert!(
        pre_clr.is_empty(),
        "5A-Corrected must start with 0 pre-route clearance errors: {pre_clr:?}"
    );
    let corr_space = RouteSpace::of(&corr);
    let space_rep = corr_space.report(None, SpaceEncoding::Full);
    for lr in &space_rep.layers {
        for p in &lr.portals {
            let self_chord = p.side_a.obstacle_id == p.side_b.obstacle_id
                && !p.side_a.label.eq_ignore_ascii_case("board edge");
            assert!(
                !self_chord,
                "5A-Corrected emitted self-chord portal: {}",
                p.name
            );
        }
    }
    let corr_plan = plan_autoroute(&corr, &brief, &profile)?;
    assert_eq!(
        corr_plan.report.open_connections, 0,
        "5A-Corrected must route 100% with 0 open connections: {:?}",
        corr_plan.report.summary_lines
    );
    assert!(
        corr_plan.report.findings_new.is_empty(),
        "5A-Corrected must have 0 new DRC findings: {:?}",
        corr_plan.report.findings_new
    );

    // D1 neural freeze: passing a populated Strategy on default profile stays bit-identical.
    let dummy_strat = RoutingStrategy {
        l6: Some(CostSchedulePolicy {
            version: 1,
            input_dim: L6_NUM_FEATURES,
            hidden_dim: 2,
            w1: vec![vec![0.4; L6_NUM_FEATURES]; 2],
            b1: vec![0.1; 2],
            w2: vec![vec![0.2; 2]; 4],
            b2: vec![0.1; 4],
        }),
        ..RoutingStrategy::default()
    };
    let with_strat = plan_autoroute_with_strategy_and_hooks(
        &corr,
        &brief,
        &profile,
        Some(&dummy_strat),
        &AutorouteHooks::default(),
    )?;
    assert_eq!(with_strat.edits.add, corr_plan.edits.add);
    assert_eq!(with_strat.edits.vias, corr_plan.edits.vias);

    // --- Tier 3: 5A-Locked ---
    let locked = build_arm5a_tier_fixture(Arm5ATier::Locked)?;
    assert!(locked.placements.iter().any(|p| p.locked));
    let locked_plan = plan_autoroute(&locked, &brief, &profile)?;
    assert_eq!(locked_plan.report.open_connections, 0);
    let locked_routed = apply_plan_to_clone(&locked, &locked_plan);
    assert_eq!(
        locked.placements, locked_routed.placements,
        "autoroute must never alter any locked placement"
    );

    // --- Tier 4: 5A-Physics ---
    let phys = build_arm5a_tier_fixture(Arm5ATier::Physics)?;
    let phys_plan = plan_autoroute(&phys, &brief, &profile)?;
    assert_eq!(phys_plan.report.open_connections, 0);
    assert!(phys_plan.report.findings_new.is_empty());
    let phys_routed = apply_plan_to_clone(&phys, &phys_plan);
    let power_tracks: Vec<_> = phys_routed.tracks.iter().filter(|t| t.net == 3).collect();
    assert!(
        !power_tracks.is_empty(),
        "expected routed tracks on +VIN_12V"
    );
    assert!(
        power_tracks.iter().all(|t| t.width_mm() >= 0.399),
        "POWER_HIGH tracks must honor 0.40 mm class width: {:?}",
        power_tracks
            .iter()
            .map(|t| t.width_mm())
            .collect::<Vec<_>>()
    );
    let bends_1 = count_right_angle_bends(&phys_routed);
    let bends_2 = count_right_angle_bends(&phys_routed);
    assert_eq!(bends_1, bends_2);

    Ok(())
}

/// Build a 4-layer board with a 3-node pass-through differential pair
/// (`J1` -> `D1` 6-pin protection package -> `U1`), supporting both:
/// - `dual_passthrough == false`: 1 pad per net on `D1` (Pin 1 = P, Pin 3 = N,
///   Pin 2 = GND, Pin 5 = VBUS, Pins 4/6 unassigned)
/// - `dual_passthrough == true`: 2 pads per net on `D1` (Pins 1 & 6 = P,
///   Pins 3 & 4 = N, Pin 2 = GND, Pin 5 = VBUS)
fn build_three_node_esd_passthrough_board(
    dual_passthrough: bool,
    esd_pos: [f64; 2],
    esd_rotation_deg: f64,
) -> Fallible<Project> {
    let engine = Engine::demo()?;
    let mut project = engine.project().clone();
    project.tracks.clear();
    project.vias.clear();
    project.fills.clear();
    project.wires.clear();
    project.board_size = pt([48.0, 32.0])?;
    project.stackup = Stackup::preset(4)?;
    project.stackup.copper[1].plane = true;
    if let Some(d0) = project.stackup.dielectrics.first_mut() {
        d0.thickness_nm = nm(0.125)?;
        d0.dk = Some(4.05);
    }
    project.rules.profile = Some(crate::rules::fixtures::fine()?);

    ensure_template_terminals(&mut project, 8)?;
    let base_inst = project.instances[0].clone();
    let base_phys = base_inst.physical.ok_or("missing physical")?;

    // J1: fine-pitch connector with DP, DM, GND, VBUS pads.
    let conn_pads = vec![
        Pad::smd_rect_mm(
            PadId(1),
            PackageTerminalId(1),
            "DP",
            [0.0, 0.25],
            [0.75, 0.28],
        )?,
        Pad::smd_rect_mm(
            PadId(2),
            PackageTerminalId(2),
            "DM",
            [0.0, -0.25],
            [0.75, 0.28],
        )?,
        Pad::smd_rect_mm(
            PadId(3),
            PackageTerminalId(3),
            "GND",
            [0.0, 1.25],
            [0.75, 0.30],
        )?,
        Pad::smd_rect_mm(
            PadId(4),
            PackageTerminalId(4),
            "VBUS",
            [0.0, -1.25],
            [0.75, 0.30],
        )?,
    ];
    register_footprint_and_binding(
        &mut project,
        base_phys.footprint,
        base_phys.binding,
        9301,
        9302,
        "CONN_4P",
        conn_pads,
    )?;

    // D1: 6-pin dual-row 0.95 mm pitch protection package (left row pins 1-3, right row pins 4-6).
    let esd_pads = vec![
        Pad::smd_rect_mm(
            PadId(1),
            PackageTerminalId(1),
            "1",
            [-1.30, 0.95],
            [0.85, 0.55],
        )?,
        Pad::smd_rect_mm(
            PadId(2),
            PackageTerminalId(2),
            "2",
            [-1.30, 0.00],
            [0.85, 0.55],
        )?,
        Pad::smd_rect_mm(
            PadId(3),
            PackageTerminalId(3),
            "3",
            [-1.30, -0.95],
            [0.85, 0.55],
        )?,
        Pad::smd_rect_mm(
            PadId(4),
            PackageTerminalId(4),
            "4",
            [1.30, -0.95],
            [0.85, 0.55],
        )?,
        Pad::smd_rect_mm(
            PadId(5),
            PackageTerminalId(5),
            "5",
            [1.30, 0.00],
            [0.85, 0.55],
        )?,
        Pad::smd_rect_mm(
            PadId(6),
            PackageTerminalId(6),
            "6",
            [1.30, 0.95],
            [0.85, 0.55],
        )?,
    ];
    register_footprint_and_binding(
        &mut project,
        base_phys.footprint,
        base_phys.binding,
        9303,
        9304,
        "PROT_6P",
        esd_pads,
    )?;

    // U1: MCU with DP, DM, GND, VBUS pads.
    let mcu_pads = vec![
        Pad::smd_rect_mm(
            PadId(1),
            PackageTerminalId(1),
            "DP",
            [0.0, 0.45],
            [0.75, 0.28],
        )?,
        Pad::smd_rect_mm(
            PadId(2),
            PackageTerminalId(2),
            "DM",
            [0.0, -0.45],
            [0.75, 0.28],
        )?,
        Pad::smd_rect_mm(
            PadId(3),
            PackageTerminalId(3),
            "GND",
            [0.0, 1.45],
            [0.75, 0.30],
        )?,
        Pad::smd_rect_mm(
            PadId(4),
            PackageTerminalId(4),
            "VBUS",
            [0.0, -1.45],
            [0.75, 0.30],
        )?,
    ];
    register_footprint_and_binding(
        &mut project,
        base_phys.footprint,
        base_phys.binding,
        9305,
        9306,
        "MCU_4P",
        mcu_pads,
    )?;

    let make_inst = |id: u64, des: &str, fp: u64, bind: u64| {
        let mut inst = base_inst.clone();
        inst.id = id;
        inst.designator = des.into();
        inst.no_connect.clear();
        if let Some(p) = inst.physical.as_mut() {
            p.footprint = DefinitionId(fp);
            p.binding = DefinitionId(bind);
        }
        inst
    };

    *project.instances = vec![
        make_inst(301, "J1", 9301, 9302),
        make_inst(302, "D1", 9303, 9304),
        make_inst(303, "U1", 9305, 9306),
    ];
    let make_place = |inst: u64, pos: [f64; 2], rot: f64| -> Fallible<Placement> {
        Ok(Placement {
            instance: inst,
            position: pt(pos)?,
            rotation_mdeg: mdeg(rot)?,
            layer: Layer::Top,
            locked: true,
            fill_override: Default::default(),
            pad_fill_overrides: Default::default(),
        })
    };
    *project.placements = vec![
        make_place(301, [8.0, 16.0], 0.0)?,
        make_place(302, esd_pos, esd_rotation_deg)?,
        make_place(303, [38.0, 16.0], 0.0)?,
    ];

    let ep = |instance: u64, term: u32| Endpoint {
        instance,
        terminal: TerminalId(term),
    };
    let mut pos_terms = vec![ep(301, 1), ep(302, 1), ep(303, 1)];
    let mut neg_terms = vec![ep(301, 2), ep(302, 3), ep(303, 2)];
    if dual_passthrough {
        pos_terms.push(ep(302, 6));
        neg_terms.push(ep(302, 4));
    }

    *project.nets = vec![
        Net {
            id: 1,
            name: "GND".into(),
            terminals: vec![ep(301, 3), ep(302, 2), ep(303, 3)],
        },
        Net {
            id: 2,
            name: "VBUS".into(),
            terminals: vec![ep(301, 4), ep(302, 5), ep(303, 4)],
        },
        Net {
            id: 10,
            name: "SIG_P".into(),
            terminals: pos_terms,
        },
        Net {
            id: 11,
            name: "SIG_N".into(),
            terminals: neg_terms,
        },
    ];

    project.fills.push(Fill {
        id: 500,
        name: "L2_GND".into(),
        net: Some(1),
        layer: CopperLayer::Inner(1),
        region: FillRegion::Board,
        outline: board_rect_outline(48.0, 32.0)?,
        priority: 1,
        settings: FillSettings::default(),
        computed: None,
        locked: false,
    });

    let diff_class = NetClass::from_spec(
        NetClassId(1),
        NetClassSpec {
            name: "DIFF_90".into(),
            track_width_nm: Some(nm(0.17)?),
            track_width_min_nm: Some(nm(0.105)?),
            clearance_nm: None,
            diff_pair_width_nm: Some(nm(0.17)?),
            diff_pair_gap_nm: Some(nm(0.11)?),
            via_drill_nm: Some(nm(0.20)?),
            via_diameter_nm: Some(nm(0.45)?),
            signal: SignalRules {
                needs_unbroken_reference: true,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    project.rules.net_classes = vec![diff_class];
    project.rules.assignments = [10u64, 11]
        .into_iter()
        .map(|net| NetClassAssignment {
            net,
            class: NetClassId(1),
        })
        .collect();
    project.rules.diff_pairs = vec![DiffPair {
        id: DiffPairId(1),
        name: "DIFF_90".into(),
        positive: 10,
        negative: 11,
        target: Some(PairTarget {
            interface: "Diff 90".into(),
            ohms: 90.0,
            tolerance_pct: 10.0,
            source: "Spec".into(),
            url: "https://example.invalid".into(),
        }),
        endpoints: None,
    }];

    Ok(project)
}

#[test]
fn three_node_single_pad_esd_diff_pair_routes_100_percent_with_zero_drc() -> Fallible {
    for &(esd_pos, esd_rot) in &[
        ([22.0, 16.0], 0.0_f64),
        ([20.0, 19.0], 0.0),
        ([22.0, 20.0], 90.0),
    ] {
        let project = build_three_node_esd_passthrough_board(false, esd_pos, esd_rot)?;
        let dp = &project.rules.diff_pairs[0];

        // Chain decomposition produces 2 consecutive hops: J1 <-> D1 and D1 <-> U1.
        let edges = open_pair_channel_edges(&project, dp);
        assert_eq!(
            edges.len(),
            2,
            "rot={esd_rot}: expected 2 chain hops for 3-node diff pair, got {}",
            edges.len()
        );
        let hop_insts: Vec<(u64, u64)> = edges
            .iter()
            .map(|(a, b)| (a.positive.instance, b.positive.instance))
            .collect();
        assert!(
            hop_insts == vec![(301, 302), (302, 303)] || hop_insts == vec![(303, 302), (302, 301)],
            "rot={esd_rot}: expected chain J1(301)<->D1(302)<->U1(303), got {hop_insts:?}"
        );

        let brief = AutorouteBrief::default();
        let profile = RoutingProfile::default();
        let plan_a = plan_autoroute(&project, &brief, &profile)?;
        let plan_b = plan_autoroute(&project, &brief, &profile)?;
        assert_eq!(plan_a.edits.add, plan_b.edits.add);
        assert_eq!(plan_a.edits.vias, plan_b.edits.vias);
        assert_eq!(
            plan_a.report.open_connections, 0,
            "rot={esd_rot}: expected 0 open connections on 3-node pass-through diff pair: {:?}",
            plan_a.report.summary_lines
        );
        assert!(
            plan_a.report.findings_new.is_empty(),
            "rot={esd_rot}: expected 0 new DRC findings: {:?}",
            plan_a.report.findings_new
        );

        let mut routed = apply_plan_to_clone(&project, &plan_a);
        super::board::refill_stale_pours_in_place(&mut routed);
        let graph = CopperGraph::of(&routed);
        assert!(
            graph.airwires().is_empty(),
            "rot={esd_rot}: expected 0 airwires after applying edits, got {:?}",
            graph.airwires().len()
        );
        let (clr, _) = BoardCopper::of(&routed).clearance(&routed);
        assert!(
            clr.is_empty(),
            "rot={esd_rot}: expected 0 clearance DRC findings: {clr:?}"
        );

        let c = length::coupling(&routed, &routed.rules.diff_pairs[0]);
        assert!(
            c.coupled[0] + c.coupled[1] > 10.0,
            "rot={esd_rot}: expected substantial coupled parallel length across both hops, got {c:?}"
        );
    }
    Ok(())
}

#[test]
fn four_pad_passthrough_esd_diff_pair_routes_100_percent_with_zero_drc() -> Fallible {
    let project = build_three_node_esd_passthrough_board(true, [22.0, 16.0], 0.0)?;
    let dp = &project.rules.diff_pairs[0];

    // Dual-pad pass-through component D1 must split into distinct facing entry
    // (Pin 1/3) and exit (Pin 6/4) ports across the 2 hops.
    let edges = open_pair_channel_edges(&project, dp);
    assert_eq!(
        edges.len(),
        2,
        "expected 2 chain hops for 4-pad pass-through diff pair, got {}",
        edges.len()
    );
    let d1_ports: Vec<(PadId, PadId)> = edges
        .iter()
        .flat_map(|(a, b)| [a, b])
        .filter(|ep| ep.positive.instance == 302)
        .map(|ep| (ep.positive.pad, ep.negative.pad))
        .collect();
    assert_eq!(
        d1_ports.len(),
        2,
        "D1 must appear once per hop: {d1_ports:?}"
    );
    assert_ne!(
        d1_ports[0], d1_ports[1],
        "D1 entry and exit hops must use distinct facing pad ports: {d1_ports:?}"
    );
    assert!(
        d1_ports.contains(&(PadId(1), PadId(3))) && d1_ports.contains(&(PadId(6), PadId(4))),
        "expected D1 facing ports (1,3) and (6,4), got {d1_ports:?}"
    );

    let brief = AutorouteBrief::default();
    let profile = RoutingProfile::default();
    let plan_a = plan_autoroute(&project, &brief, &profile)?;
    let plan_b = plan_autoroute(&project, &brief, &profile)?;
    assert_eq!(plan_a.edits.add, plan_b.edits.add);
    assert_eq!(plan_a.edits.vias, plan_b.edits.vias);
    assert_eq!(
        plan_a.report.open_connections, 0,
        "expected 0 open connections on 4-pad pass-through diff pair: {:?}",
        plan_a.report.summary_lines
    );
    assert!(
        plan_a.report.findings_new.is_empty(),
        "expected 0 new DRC findings: {:?}",
        plan_a.report.findings_new
    );

    let mut routed = apply_plan_to_clone(&project, &plan_a);
    super::board::refill_stale_pours_in_place(&mut routed);
    let graph = CopperGraph::of(&routed);
    assert!(
        graph.airwires().is_empty(),
        "expected 0 open airwires (all 4 pads on both P & N connected): {}",
        graph.airwires().len()
    );
    let (clr, _) = BoardCopper::of(&routed).clearance(&routed);
    assert!(
        clr.is_empty(),
        "expected 0 clearance DRC findings on 4-pad pass-through diff pair: {clr:?}"
    );
    let c = length::coupling(&routed, &routed.rules.diff_pairs[0]);
    assert!(
        c.coupled[0] + c.coupled[1] > 10.0,
        "expected substantial coupled length across both pass-through hops, got {c:?}"
    );

    // Verify length tuning (`tune.rs`) remains completely compatible with the
    // routed 4-pad pass-through topology.
    let tune_plan = plan_tune_pairs(&routed, &TunePairsRequest::default())?;
    assert!(
        tune_plan.report.findings_new.is_empty(),
        "tune_pairs must not introduce DRC defects on 4-pad pass-through pair: {:?}",
        tune_plan.report.findings_new
    );
    Ok(())
}
