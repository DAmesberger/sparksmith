use super::*;
use crate::layout::CopperGraph;
use crate::layout::LayoutCommand;
use crate::model::{Stackup, Track};
use crate::tests::support::{nm, pt};
use crate::{Engine, Operation, Outcome};

fn layout(engine: &mut Engine, command: LayoutCommand) -> Result<Outcome> {
    engine.apply(engine.revision(), Operation::Layout(command))
}

fn set_stackup(stackup: Stackup) -> LayoutCommand {
    LayoutCommand::EditStackup(crate::layout::restack::StackupEdit {
        stackup,
        moves: Vec::new(),
        removed: Vec::new(),
    })
}

#[test]
fn a_via_is_added_moved_tented_and_deleted_as_a_document_object() -> Result<()> {
    let mut engine = Engine::demo()?;
    let net = engine.project().nets[0].id;
    let Outcome::ViaAdded { via } = layout(
        &mut engine,
        LayoutCommand::AddVia {
            via: ViaRequest::fixture(net, [20.0, 20.0]),
        },
    )?
    else {
        return Err(Error::Invalid("no via outcome".into()));
    };
    assert_eq!(
        engine.project().via(via).map(|v| v.tenting),
        Some(ViaTenting::Both)
    );
    layout(
        &mut engine,
        LayoutCommand::MoveVia {
            id: via,
            position: [21.0, 20.0],
        },
    )?;
    layout(
        &mut engine,
        LayoutCommand::ViaEdit {
            ids: vec![via],
            drill_nm: None,
            diameter_nm: None,
            span: None,
            tenting: Some(ViaTenting::None),
            fill: None,
            backdrill: None,
        },
    )?;
    let moved = engine.project().via(via).cloned();
    assert_eq!(
        moved.map(|v| (v.position_mm(), v.tenting)),
        Some(([21.0, 20.0], ViaTenting::None))
    );
    layout(
        &mut engine,
        LayoutCommand::DeleteObjects {
            objects: crate::layout::several::Objects {
                vias: vec![via],
                ..Default::default()
            },
        },
    )?;
    assert!(engine.project().vias.is_empty());
    Ok(())
}

#[test]
fn invalid_vias_leave_the_document_unchanged() -> Result<()> {
    let mut engine = Engine::demo()?;
    let net = engine.project().nets[0].id;
    let before = engine.project().clone();
    let outside = ViaRequest::fixture(net, [0.1, 0.1]);
    let mut drill = ViaRequest::fixture(net, [20.0, 20.0]);
    drill.drill = drill.diameter;
    let mut blind = ViaRequest::fixture(net, [20.0, 20.0]);
    blind.span = ViaSpan::Blind {
        start_layer: CopperLayer::Top,
        end_layer: CopperLayer::Inner(1),
    };
    for via in [
        outside,
        drill,
        blind,
        ViaRequest::fixture(9_999, [20.0, 20.0]),
    ] {
        assert!(layout(&mut engine, LayoutCommand::AddVia { via }).is_err());
    }
    assert_eq!(engine.project(), &before);
    Ok(())
}

#[test]
fn the_stackup_is_set_and_checked_and_names_its_layers() -> Result<()> {
    let mut engine = Engine::demo()?;
    assert_eq!(engine.project().stackup, Stackup::default());
    let four = Stackup::preset(4)?;
    assert_eq!(
        four.layers(),
        [
            CopperLayer::Top,
            CopperLayer::Inner(1),
            CopperLayer::Inner(2),
            CopperLayer::Bottom
        ]
    );
    layout(&mut engine, set_stackup(four.clone()))?;
    assert_eq!(engine.project().stackup, four);
    let mut three = four.clone();
    three.copper.pop();
    assert!(layout(&mut engine, set_stackup(three)).is_err());
    assert_eq!(engine.project().stackup, four);
    Ok(())
}

/// Demo pads: R1 at (8, 8) and R2 at (16, 8) with pads at ±0.8 mm,
/// 1 × 1.4 mm; R1.2 (8.8, 8) and R2.1 (15.2, 8) share the net.
fn shared(engine: &Engine) -> Result<Id> {
    let r1 = crate::tests::support::by_designator(engine, "R1")?;
    engine
        .project()
        .net_of(crate::ids::Endpoint {
            instance: r1,
            terminal: crate::TerminalId(2),
        })
        .map(|n| n.id)
        .ok_or_else(|| Error::NotFound("shared net".into()))
}

fn other_net(engine: &Engine, net: Id) -> Result<Id> {
    engine
        .project()
        .nets
        .iter()
        .find(|n| n.id != net)
        .map(|n| n.id)
        .ok_or_else(|| Error::NotFound("other net".into()))
}

fn change(
    net: Id,
    layer: CopperLayer,
    start: Point,
    at: Point,
    to_layer: CopperLayer,
    end: Point,
) -> LayoutCommand {
    LayoutCommand::RouteLayerChange {
        request: LayerChangeRequest {
            request: crate::layout::RouteRequest {
                net,
                start,
                end: at,
                width: 0.3,
                layer,
            },
            via: ViaRequest::fixture(net, at),
            to_layer,
            end,
        },
    }
}

#[test]
fn a_layer_change_routes_through_a_via_and_joins_the_copper() -> Result<()> {
    let mut engine = Engine::demo()?;
    let net = shared(&engine)?;
    assert_eq!(crate::layout::airwires(engine.project()).len(), 1);
    let first = layout(
        &mut engine,
        change(
            net,
            CopperLayer::Top,
            [8.8, 8.0],
            [11.0, 10.0],
            CopperLayer::Bottom,
            [13.0, 10.0],
        ),
    )?;
    assert!(matches!(first, Outcome::ViaAdded { .. }));
    let one_via = engine.project().clone();
    assert_eq!((one_via.tracks.len(), one_via.vias.len()), (2, 1));
    assert_eq!(
        one_via.tracks.iter().map(|t| t.layer).collect::<Vec<_>>(),
        [CopperLayer::Top, CopperLayer::Bottom]
    );
    // Bottom copper does not reach R2's top pad yet.
    assert_eq!(crate::layout::airwires(&one_via).len(), 1);
    let Outcome::ViaAdded { via } = layout(
        &mut engine,
        change(
            net,
            CopperLayer::Bottom,
            [12.5, 10.0],
            [13.0, 10.0],
            CopperLayer::Top,
            [15.2, 8.0],
        ),
    )?
    else {
        return Err(Error::Invalid("no via outcome".into()));
    };
    assert!(crate::layout::airwires(engine.project()).is_empty());
    let findings = crate::layout::checks(engine.project(), engine.check_settings());
    assert!(findings.is_empty(), "{findings:#?}");
    // Without the second via the bottom run is cut off from R2 again.
    let mut cut = engine.project().clone();
    cut.vias.retain(|v| v.id != via);
    assert_eq!(crate::layout::airwires(&cut).len(), 1);
    // One undo step removes both tracks and the via.
    engine.undo()?;
    assert_eq!(engine.project(), &one_via);
    Ok(())
}

#[test]
fn invalid_layer_changes_leave_the_document_unchanged() -> Result<()> {
    let mut engine = Engine::demo()?;
    let net = shared(&engine)?;
    let other = other_net(&engine, net)?;
    let before = engine.project().clone();
    let mut displaced = change(
        net,
        CopperLayer::Top,
        [8.8, 8.0],
        [11.0, 10.0],
        CopperLayer::Bottom,
        [13.0, 10.0],
    );
    if let LayoutCommand::RouteLayerChange { request } = &mut displaced {
        request.via.position = [11.5, 10.0];
    }
    let mut foreign = change(
        net,
        CopperLayer::Top,
        [8.8, 8.0],
        [11.0, 10.0],
        CopperLayer::Bottom,
        [13.0, 10.0],
    );
    if let LayoutCommand::RouteLayerChange { request } = &mut foreign {
        request.via.net = other;
    }
    for command in [
        displaced,
        foreign,
        change(
            net,
            CopperLayer::Top,
            [8.8, 8.0],
            [11.0, 10.0],
            CopperLayer::Top,
            [13.0, 10.0],
        ),
        // The default stackup has no inner layers.
        change(
            net,
            CopperLayer::Top,
            [8.8, 8.0],
            [11.0, 10.0],
            CopperLayer::Inner(1),
            [13.0, 10.0],
        ),
    ] {
        assert!(layout(&mut engine, command).is_err());
    }
    assert_eq!(engine.project(), &before);
    Ok(())
}

#[test]
fn vias_and_routes_keep_clear_of_other_nets() -> Result<()> {
    let mut engine = Engine::demo()?;
    let net = shared(&engine)?;
    let other = other_net(&engine, net)?;
    let before = engine.project().clone();
    // R2.2 is at (16.8, 8) with its pad's top edge at y = 8.7.
    let close = ViaRequest::fixture(net, [16.8, 9.1]);
    assert!(matches!(
        layout(&mut engine, LayoutCommand::AddVia { via: close }),
        Err(Error::Conflict(_))
    ));
    assert_eq!(engine.project(), &before);
    layout(
        &mut engine,
        LayoutCommand::AddVia {
            via: ViaRequest::fixture(other, [30.0, 20.0]),
        },
    )?;
    let with_via = engine.project().clone();
    let past = crate::layout::RouteRequest {
        net,
        start: [25.0, 20.5],
        end: [35.0, 20.5],
        width: 0.3,
        layer: CopperLayer::Bottom,
    };
    assert!(matches!(
        layout(&mut engine, LayoutCommand::Route { request: past }),
        Err(Error::Conflict(_))
    ));
    assert_eq!(engine.project(), &with_via);
    Ok(())
}

#[test]
fn via_checks_report_ring_drill_and_hole_spacing() -> Result<()> {
    let mut engine = Engine::demo()?;
    let net = shared(&engine)?;
    let other = other_net(&engine, net)?;
    let mut add = |net, position: Point, drill, diameter| {
        let mut via = ViaRequest::fixture(net, position);
        via.drill = drill;
        via.diameter = diameter;
        layout(&mut engine, LayoutCommand::AddVia { via })
    };
    // A narrow ring.
    add(net, [30.0, 30.0], 0.35, 0.5)?;
    // Two vias whose drills are 0.2 mm apart.
    add(net, [40.0, 30.0], 0.3, 0.6)?;
    add(net, [40.5, 30.0], 0.3, 0.6)?;
    // Copper clear of a thin-ring via (0.22 mm), but its drill 0.24 mm
    // from the other net's via pad.
    add(net, [50.0, 30.0], 0.56, 0.6)?;
    add(other, [50.82, 30.0], 0.3, 0.6)?;
    let codes: Vec<String> = crate::layout::checks(engine.project(), engine.check_settings())
        .into_iter()
        .map(|f| f.code.to_string())
        .collect();
    for code in [
        "board.via_annular_ring",
        "board.via_hole_spacing",
        "board.via_drill_clearance",
        "board.via_dangling",
    ] {
        assert!(codes.iter().any(|c| c == code), "{code} in {codes:?}");
    }
    assert!(
        !codes
            .iter()
            .any(|c| c == "board.clearance" || c == "board.overlap"),
        "{codes:?}"
    );
    Ok(())
}

#[test]
fn a_stackup_change_cannot_drop_a_used_layer() -> Result<()> {
    let mut engine = Engine::demo()?;
    let net = shared(&engine)?;
    layout(&mut engine, set_stackup(Stackup::preset(4)?))?;
    layout(
        &mut engine,
        LayoutCommand::Route {
            request: crate::layout::RouteRequest {
                net,
                start: [20.0, 20.0],
                end: [30.0, 20.0],
                width: 0.3,
                layer: CopperLayer::Inner(2),
            },
        },
    )?;
    let before = engine.project().clone();
    let refused = layout(&mut engine, set_stackup(Stackup::default()));
    assert!(
        matches!(&refused, Err(Error::Conflict(m)) if m.contains("Inner 2")),
        "{refused:?}"
    );
    assert_eq!(engine.project(), &before);
    let track = before.tracks[0].id;
    layout(
        &mut engine,
        LayoutCommand::DeleteObjects {
            objects: crate::layout::several::Objects {
                tracks: vec![track],
                ..Default::default()
            },
        },
    )?;
    layout(&mut engine, set_stackup(Stackup::default()))?;
    assert_eq!(engine.project().stackup, Stackup::default());
    Ok(())
}

#[test]
fn the_board_cannot_shrink_past_a_via() -> Result<()> {
    let mut engine = Engine::demo()?;
    let net = shared(&engine)?;
    layout(
        &mut engine,
        LayoutCommand::AddVia {
            via: ViaRequest::fixture(net, [50.0, 30.0]),
        },
    )?;
    let before = engine.project().clone();
    assert!(
        engine
            .apply(
                engine.revision(),
                Operation::Board(crate::layout::outline::BoardCommand::SetRectangle {
                    size: [40.0, 40.0],
                }),
            )
            .is_err()
    );
    assert_eq!(engine.project(), &before);
    engine.apply(
        engine.revision(),
        Operation::Board(crate::layout::outline::BoardCommand::SetRectangle { size: [55.0, 35.0] }),
    )?;
    assert_eq!(engine.project().board_size_mm(), [55.0, 35.0]);
    Ok(())
}

/// Splitting a net offers for removal the vias of the copper that would
/// join pads now on different nets; a via joining no pad stays (slice 4 of
/// `docs/copper-graph.md`).
#[test]
fn electrical_changes_to_a_net_with_vias_are_reviewed_updates() -> Result<()> {
    use crate::updates::{ApplyUpdate, Change};
    let mut engine = Engine::demo()?;
    let net = shared(&engine)?;
    // R1.2 to R2.1 through two vias, as a layer change routes it.
    let mut routed = Vec::new();
    for command in [
        change(
            net,
            CopperLayer::Top,
            [8.8, 8.0],
            [11.0, 10.0],
            CopperLayer::Bottom,
            [13.0, 10.0],
        ),
        change(
            net,
            CopperLayer::Bottom,
            [12.5, 10.0],
            [13.0, 10.0],
            CopperLayer::Top,
            [15.2, 8.0],
        ),
    ] {
        let Outcome::ViaAdded { via } = layout(&mut engine, command)? else {
            return Err(Error::Invalid("no via outcome".into()));
        };
        routed.push(via);
    }
    let Outcome::ViaAdded { via: lone } = layout(
        &mut engine,
        LayoutCommand::AddVia {
            via: ViaRequest::fixture(net, [12.0, 20.0]),
        },
    )?
    else {
        return Err(Error::Invalid("no via outcome".into()));
    };
    let wire = engine.project().wires[0].id;
    let disconnect = crate::schematic::SchematicCommand::Disconnect { wire };
    let before = engine.project().clone();
    assert!(
        engine
            .apply(engine.revision(), Operation::Schematic(disconnect.clone()))
            .is_err()
    );
    assert_eq!(engine.project(), &before);
    let change = Change::Schematic {
        command: disconnect,
    };
    let plan = engine.preview_update(change.clone());
    assert_eq!(plan.conflicting_vias, routed);
    assert_eq!(plan.conflicting_tracks.len(), 4);
    let update = |remove| {
        Operation::Update(Box::new(ApplyUpdate {
            expected_revision: engine.revision(),
            change: change.clone(),
            remove_conflicting_tracks: remove,
            merge_named_nets: false,
        }))
    };
    let keep = update(false);
    let remove = update(true);
    assert!(engine.apply(engine.revision(), keep).is_err());
    engine.apply(engine.revision(), remove)?;
    assert!(engine.project().tracks.is_empty());
    assert_eq!(
        engine
            .project()
            .vias
            .iter()
            .map(|v| v.id)
            .collect::<Vec<_>>(),
        [lone]
    );
    Ok(())
}

#[test]
fn stackup_heights_stack_from_the_bottom_dielectric_face() -> Result<()> {
    let missing = || Error::Invalid("missing layer".into());
    let two = Stackup::default();
    assert_eq!(two.copper_span(CopperLayer::Bottom), Some((-0.035, 0.0)));
    let top = two.copper_span(CopperLayer::Top).ok_or_else(missing)?;
    // The 1.53 mm core of a 1.6 mm finished two-layer board.
    assert!((top.0 - 1.53).abs() < 1e-12 && (top.1 - 1.565).abs() < 1e-12);
    let four = Stackup::preset(4)?;
    let inner = four
        .copper_span(CopperLayer::Inner(2))
        .ok_or_else(missing)?;
    // Inner 2 lies on the bottom 0.2 mm prepreg.
    assert!(
        (inner.0 - 0.2).abs() < 1e-12 && (inner.1 - 0.235).abs() < 1e-12,
        "{inner:?}"
    );
    assert_eq!(four.copper_span(CopperLayer::Inner(3)), None);
    // 0.2 + 1.06 + 0.2 mm of dielectric and four 35 µm foils.
    assert!((four.thickness_mm() - 1.6).abs() < 1e-12);
    Ok(())
}

/// The showcase on four layers with `count` through vias on a 1.27 mm grid
/// below its parts, on two nets in pairs, and inner tracks joining pairs
/// until the board holds `tracks` tracks.
pub(crate) fn via_board(count: usize, tracks: usize) -> Result<Project> {
    let mut project = Engine::showcase()?.project().clone();
    project.stackup = Stackup::preset(4)?;
    let nets = [project.nets[0].id, project.nets[1].id];
    let columns = 100usize;
    let rows = count.div_ceil(columns);
    let [width, depth] = project.board_size_mm();
    project.board_size = pt([
        width.max(columns as f64 * 1.27 + 6.0),
        depth + rows as f64 * 1.27 + 4.0,
    ]);
    let mut wanted = tracks.saturating_sub(project.tracks.len());
    for k in 0..count {
        let position = [
            3.0 + (k % columns) as f64 * 1.27,
            depth + 2.0 + (k / columns) as f64 * 1.27,
        ];
        let net = nets[(k / 2) % 2];
        let id = project.allocate()?;
        project.vias.push(Via {
            id,
            net,
            position: pt(position),
            drill_nm: nm(0.3),
            diameter_nm: nm(0.6),
            span: ViaSpan::Through,
            tenting: if k % 2 == 0 {
                ViaTenting::Both
            } else {
                ViaTenting::None
            },
            fill: Default::default(),
            backdrill: None,
            locked: false,
        });
        if wanted > 0 && k % 2 == 0 {
            wanted -= 1;
            let id = project.allocate()?;
            project.tracks.push(Track {
                id,
                net,
                start: pt(position),
                end: pt([position[0] + 1.27, position[1]]),
                width_nm: nm(0.15),
                layer: CopperLayer::Inner(1 + u8::from(k % 4 == 0)),
                arc: None,
                teardrop: None,
                locked: false,
            });
        }
    }
    Ok(project)
}

fn engine_for(project: Project) -> Result<Engine> {
    let mut file = Engine::showcase()?.to_file();
    file.project = project;
    Engine::from_file(file)
}

/// Update PCB on the 10,000-via board: disconnecting a wire of a net with
/// 5,000 vias builds the updated board's copper graph once and previews
/// within a budget (slice 4 of `docs/copper-graph.md`).
#[test]
fn an_update_preview_on_ten_thousand_vias_stays_quick() -> Result<()> {
    use crate::updates::Change;
    use std::time::{Duration, Instant};
    let engine = engine_for(via_board(10_000, 2_000)?)?;
    let net = engine.project().nets[0].id;
    let wire = engine
        .project()
        .wires
        .iter()
        .find(|w| {
            [w.from, w.to].into_iter().any(|end| {
                end.terminal()
                    .and_then(|t| engine.project().net_of(t))
                    .is_some_and(|n| n.id == net)
            })
        })
        .map(|w| w.id)
        .ok_or_else(|| Error::NotFound("a wire on the first net".into()))?;
    let change = Change::Schematic {
        command: crate::schematic::SchematicCommand::Disconnect { wire },
    };
    let graph = engine.copper_graph();
    let pads = graph.pads().to_vec();
    let (mut build, mut preview) = (Duration::MAX, Duration::MAX);
    let mut plan = None;
    for _ in 0..5 {
        let start = Instant::now();
        let _ = CopperGraph::with_pads(engine.project(), pads.clone());
        build = build.min(start.elapsed());
        let start = Instant::now();
        plan = Some(engine.preview_update(change.clone()));
        preview = preview.min(start.elapsed());
    }
    eprintln!(
        "10,000 vias, 2,000 tracks: updated board's copper graph in {build:?}, \
         Update PCB preview (both graphs' checks included) in {preview:?}"
    );
    let plan = plan.ok_or_else(|| Error::NotFound("plan".into()))?;
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    eprintln!(
        "offered for removal: {} tracks, {} vias",
        plan.conflicting_tracks.len(),
        plan.conflicting_vias.len()
    );
    assert!(preview < Duration::from_secs(1), "preview took {preview:?}");
    Ok(())
}

/// Every via of a 10,000-via, 2,000-track board is checked (the checks
/// compare only nearby copper, so nothing stops at a pair limit), within a
/// time budget; a fault among the last vias is still found; and an edit on
/// that board checks its clearance quickly.
#[test]
fn ten_thousand_vias_are_all_checked_within_a_budget() -> Result<()> {
    use std::time::{Duration, Instant};
    let mut project = via_board(10_000, 2_000)?;
    assert_eq!(project.tracks.len(), 2_000);
    // The last two vias: different nets, their pads overlapping and their
    // drills 0.2 mm apart.
    let n = project.vias.len();
    let nets = [project.nets[0].id, project.nets[1].id];
    if let Some([a, b]) = project.vias.get_mut(n - 2..) {
        a.net = nets[0];
        b.net = nets[1];
        let [ax, ay] = a.position_mm();
        b.position = pt([ax + 0.5, ay]);
    }
    let (first, last) = (project.vias[n - 2].id, project.vias[n - 1].id);
    let engine = engine_for(project)?;
    let project = engine.project();
    // Best of five: the machine is shared with other builds. The copper
    // graph's build, its connectivity findings and airwires are timed on
    // their own, then the whole board check (graph included).
    let mut best = [Duration::MAX; 4];
    let mut findings = Vec::new();
    for _ in 0..5 {
        let start = Instant::now();
        let graph = CopperGraph::of(project);
        let built = start.elapsed();
        let _ = graph.findings(project);
        let found = start.elapsed();
        let _ = graph.airwires();
        let wired = start.elapsed();
        findings = crate::layout::checks_on(
            project,
            &BoardCopper::of(project),
            &graph,
            &Default::default(),
        );
        let checked = start.elapsed();
        for (slot, time) in
            best.iter_mut()
                .zip([built, found - built, wired - found, checked - wired + built])
        {
            *slot = (*slot).min(time);
        }
    }
    let [build, connectivity, wires, checks] = best;
    eprintln!(
        "10,000 vias, 2,000 tracks: copper graph built in {build:?}, its findings in \
         {connectivity:?}, airwires in {wires:?}; board checks (graph included) in {checks:?}"
    );
    let best = checks + wires;
    assert!(
        !findings.iter().any(|f| f.code == "board.check_limit"),
        "the checks stopped at a limit"
    );
    let names = |code: &str, id: Id| {
        findings
            .iter()
            .any(|f| f.code == code && f.objects.contains(&ObjectRef::Via { id }))
    };
    let close = |id| names("board.clearance", id) || names("board.overlap", id);
    assert!(close(first) && close(last));
    assert!(names("board.via_hole_spacing", first) && names("board.via_hole_spacing", last));
    // Only the planted pair breaks a rule among the vias.
    let broken: Vec<&Finding> = findings
        .iter()
        .filter(|f| {
            matches!(
                f.code.as_str(),
                "board.clearance"
                    | "board.overlap"
                    | "board.via_hole_spacing"
                    | "board.via_drill_clearance"
            ) && f.objects.iter().any(|o| matches!(o, ObjectRef::Via { .. }))
        })
        .collect();
    assert!(
        broken
            .iter()
            .all(|f| f.objects.contains(&ObjectRef::Via { id: first })
                || f.objects.contains(&ObjectRef::Via { id: last })),
        "{broken:?}"
    );
    assert!(best < Duration::from_secs(1), "checks took {best:?}");
    // Edits on that board check clearance against nearby copper only: a
    // wider inner track passes, a via moved onto another net's is refused.
    let mut engine = engine;
    let track = engine
        .project()
        .tracks
        .iter()
        .find(|t| t.layer == CopperLayer::Inner(1))
        .map(|t| t.id)
        .ok_or_else(|| Error::NotFound("inner track".into()))?;
    // The board's own vias come after the showcase's.
    let base = engine.project().vias.len() - 10_000;
    let vias = &engine.project().vias;
    let (via, onto) = (vias[base].id, vias[base + 2].position_mm());
    let start = Instant::now();
    layout(
        &mut engine,
        LayoutCommand::SetTrack {
            id: track,
            width: Some(0.2),
            layer: None,
            teardrop: None,
        },
    )?;
    let refused = layout(
        &mut engine,
        LayoutCommand::MoveVia {
            id: via,
            position: [onto[0], onto[1] + 0.5],
        },
    );
    assert!(matches!(refused, Err(Error::Conflict(_))), "{refused:?}");
    let elapsed = start.elapsed();
    eprintln!("two edits on that board in {elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(1),
        "the edits took {elapsed:?}"
    );
    Ok(())
}

/// No cap on design size: a board past the former caps (16,384 vias,
/// 2,000 tracks, 10,000 objects a command) opens, is checked whole and
/// takes edits naming all of its copper at once.
#[test]
fn a_board_past_the_former_caps_opens_checks_and_edits() -> Result<()> {
    use crate::layout::several::Objects;
    let project = via_board(17_000, 2_500)?;
    assert!(project.vias.len() > 16_384 && project.tracks.len() > 2_000);
    let mut engine = engine_for(project)?;
    let findings = crate::layout::checks_with(
        engine.project(),
        &engine.copper_graph(),
        engine.check_settings(),
    );
    assert!(
        findings.iter().all(|f| f.code != "board.check_limit"),
        "the checks stopped at a limit"
    );
    let vias: Vec<Id> = engine.project().vias.iter().map(|v| v.id).collect();
    let tracks: Vec<Id> = engine.project().tracks.iter().map(|t| t.id).collect();
    let at = engine.revision();
    let before = engine.project().clone();
    engine.apply(
        at,
        Operation::Layout(LayoutCommand::LockObjects {
            objects: Objects {
                vias: vias.clone(),
                ..Default::default()
            },
            locked: true,
        }),
    )?;
    assert!(engine.project().vias.iter().all(|v| v.locked));
    // A board edit leaves the schematic and its nets as they were: not
    // derived again, and still shared with the step before.
    let after = engine.project();
    assert!(after.same_schematic(&before));
    assert!(crate::shared::Shared::ptr_eq(&after.nets, &before.nets));
    engine.undo()?;
    let at = engine.revision();
    engine.apply(
        at,
        Operation::Layout(LayoutCommand::DeleteObjects {
            objects: Objects {
                tracks,
                vias,
                ..Default::default()
            },
        }),
    )?;
    assert!(engine.project().tracks.is_empty() && engine.project().vias.is_empty());
    Ok(())
}

/// Run 10, finding 3: two vias whose drills are exactly the via hole
/// spacing apart (JLCPCB's 0.2 mm: 0.3 mm drills 0.5 mm apart) meet the
/// rule; drills are circles, measured exactly, not judged by their
/// flattened outlines. Drills just under it are reported with enough
/// decimals to read as under it.
#[test]
fn drills_exactly_at_the_hole_spacing_pass_and_closer_ones_read_as_closer() -> Result<()> {
    let mut engine = Engine::demo()?;
    engine.apply(
        engine.revision(),
        crate::Operation::Rules(crate::rules::RulesCommand::set_profile(
            crate::rules::fixtures::jlcpcb_example()?,
            false,
        )),
    )?;
    let net = shared(&engine)?;
    let mut add = |position: Point| {
        layout(
            &mut engine,
            LayoutCommand::AddVia {
                via: ViaRequest::fixture(net, position),
            },
        )
    };
    add([40.0, 30.0])?;
    add([40.5, 30.0])?;
    add([45.0, 30.0])?;
    add([45.4996, 30.0])?;
    let spacing: Vec<String> = crate::layout::checks(engine.project(), engine.check_settings())
        .into_iter()
        .filter(|f| f.code == "board.via_hole_spacing")
        .map(|f| f.message)
        .collect();
    assert_eq!(spacing.len(), 1, "{spacing:?}");
    assert!(
        spacing[0].contains("drills are 0.1996 mm apart; needs 0.2 mm"),
        "{spacing:?}"
    );
    Ok(())
}

/// Which net owns copper is one predicate (`Project::routed_nets`): vias
/// count as tracks do. Joining R1.1's net to R1.2's, the net with copper
/// keeps its ID and its copper, whether that copper is a lone via or a
/// track; with copper on both sides the older routed net survives and the
/// other side's copper is offered for removal.
#[test]
fn the_net_that_owns_copper_survives_a_merge_whether_via_or_track() -> Result<()> {
    use crate::tests::support::{by_designator, ep, net_of};
    use crate::updates::{ApplyUpdate, Change};
    let base = Engine::demo()?;
    let r1 = by_designator(&base, "R1")?;
    let (a, b) = (net_of(&base, ep(r1, 1))?, net_of(&base, ep(r1, 2))?);
    let (older, younger) = (a.min(b), a.max(b));
    let routed = base.project().routed_nets();
    assert!(!routed.contains(&older) && !routed.contains(&younger));
    let join = Change::Schematic {
        command: crate::schematic::SchematicCommand::Connect {
            from: ep(r1, 1).into(),
            to: ep(r1, 2).into(),
        },
    };
    let merged = |engine: &mut Engine| -> Result<Id> {
        let plan = engine.preview_update(join.clone());
        assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
        engine.apply(
            engine.revision(),
            Operation::Update(Box::new(ApplyUpdate {
                expected_revision: engine.revision(),
                change: join.clone(),
                remove_conflicting_tracks: true,
                merge_named_nets: false,
            })),
        )?;
        net_of(engine, ep(r1, 1))
    };
    let via_on = |engine: &mut Engine, net: Id, at: Point| -> Result<Id> {
        match layout(
            engine,
            LayoutCommand::AddVia {
                via: ViaRequest::fixture(net, at),
            },
        )? {
            Outcome::ViaAdded { via } => Ok(via),
            other => Err(Error::Invalid(format!("{other:?}"))),
        }
    };
    let track_on = |engine: &mut Engine, net: Id| -> Result<Id> {
        let before: Vec<Id> = engine.project().tracks.iter().map(|t| t.id).collect();
        layout(
            engine,
            LayoutCommand::Route {
                request: crate::layout::RouteRequest {
                    net,
                    start: [30.0, 30.0],
                    end: [34.0, 30.0],
                    width: 0.3,
                    layer: CopperLayer::Top,
                },
            },
        )?;
        engine
            .project()
            .tracks
            .iter()
            .map(|t| t.id)
            .find(|id| !before.contains(id))
            .ok_or_else(|| Error::NotFound("track".into()))
    };

    // A via-only younger net: the plan keeps its via, and so does the apply.
    let mut engine = base.fork();
    let via = via_on(&mut engine, younger, [30.0, 20.0])?;
    assert!(engine.project().routed_nets().contains(&younger));
    let plan = engine.preview_update(join.clone());
    assert!(
        plan.conflicting_vias.is_empty(),
        "{:?}",
        plan.conflicting_vias
    );
    assert_eq!(merged(&mut engine)?, younger);
    assert_eq!(engine.project().via(via).map(|v| v.net), Some(younger));

    // A routed younger net keeps its ID and track the same way.
    let mut engine = base.fork();
    let track = track_on(&mut engine, younger)?;
    assert_eq!(merged(&mut engine)?, younger);
    assert_eq!(
        engine
            .project()
            .tracks
            .iter()
            .find(|t| t.id == track)
            .map(|t| t.net),
        Some(younger)
    );

    // Copper on both sides: the older net survives with its via, and the
    // younger net's track is offered and removed.
    let mut engine = base.fork();
    let via = via_on(&mut engine, older, [30.0, 20.0])?;
    let track = track_on(&mut engine, younger)?;
    let plan = engine.preview_update(join.clone());
    assert_eq!(plan.conflicting_tracks, vec![track]);
    assert!(plan.conflicting_vias.is_empty());
    assert_eq!(merged(&mut engine)?, older);
    assert_eq!(engine.project().via(via).map(|v| v.net), Some(older));
    assert!(!engine.project().tracks.iter().any(|t| t.id == track));
    Ok(())
}

/// A moved via is refused against the copper within reach of it alone,
/// with the same answer as when every track, pad and via is measured:
/// a via of every net at many points of the routed showcase.
#[test]
fn a_moved_via_is_refused_as_against_every_object() -> Result<()> {
    let engine = Engine::showcase()?;
    let _context = engine.enter_context();
    let mut project = engine.project().clone();
    let nets: Vec<Id> = project.nets.iter().map(|n| n.id).collect();
    let id = project
        .vias
        .first()
        .map(|v| v.id)
        .ok_or(Error::NotFound("via".into()))?;
    let [w, h] = project.board_size_mm();
    let (mut refused, mut clear) = (0, 0);
    for k in 0..300u32 {
        let (x, y) = (f64::from(k % 20) / 20.0, f64::from(k / 20) / 15.0);
        if let Some(via) = project.vias.iter_mut().find(|v| v.id == id) {
            via.position = pt([1.0 + x * (w - 2.0), 1.0 + y * (h - 2.0)]);
            via.net = nets[k as usize % nets.len()];
        }
        let near = clearance_of(&project, id, false).map_err(|e| e.to_string());
        let every = clearance_of(&project, id, true).map_err(|e| e.to_string());
        assert_eq!(near, every, "position {k}");
        if near.is_err() {
            refused += 1
        } else {
            clear += 1
        }
    }
    assert!(
        refused > 30 && clear > 30,
        "{refused} refused, {clear} clear"
    );
    Ok(())
}

/// A moved via takes the track ends on it along; copper that cannot follow
/// (a locked track, a pad) refuses the move in words, nothing changed.
#[test]
fn a_moved_via_takes_its_tracks_or_is_refused() -> Result<()> {
    let mut engine = Engine::demo()?;
    let net = engine.project().nets[0].id;
    let at = [30.0, 25.0];
    layout(
        &mut engine,
        LayoutCommand::AddVia {
            via: ViaRequest::fixture(net, at),
        },
    )?;
    let via = engine.project().vias[0].id;
    for (layer, end) in [
        (CopperLayer::Top, [20.0, 25.0]),
        (CopperLayer::Bottom, [30.0, 35.0]),
    ] {
        layout(
            &mut engine,
            LayoutCommand::Route {
                request: RouteRequest {
                    net,
                    start: at,
                    end,
                    width: 0.3,
                    layer,
                },
            },
        )?;
    }
    let to = [30.5, 25.5];
    layout(
        &mut engine,
        LayoutCommand::MoveVia {
            id: via,
            position: to,
        },
    )?;
    let ends: Vec<Point> = engine
        .project()
        .tracks
        .iter()
        .map(Track::start_mm)
        .collect();
    assert_eq!(ends, [to, to], "both tracks followed");
    let track = engine.project().tracks[0].id;
    layout(
        &mut engine,
        LayoutCommand::LockObjects {
            objects: crate::layout::several::Objects {
                tracks: vec![track],
                ..Default::default()
            },
            locked: true,
        },
    )?;
    let before = engine.project().clone();
    let refused = layout(
        &mut engine,
        LayoutCommand::MoveVia {
            id: via,
            position: [32.0, 25.5],
        },
    );
    assert!(
        matches!(&refused, Err(Error::Conflict(m)) if m.contains("a track")),
        "{refused:?}"
    );
    assert_eq!(engine.project(), &before);

    // In a pad: the pad stays.
    let mut engine = Engine::demo()?;
    layout(&mut engine, LayoutCommand::Sync)?;
    let pad = crate::layout::pads(engine.project())
        .into_iter()
        .next()
        .ok_or_else(|| Error::NotFound("pad".into()))?;
    layout(
        &mut engine,
        LayoutCommand::AddVia {
            via: ViaRequest::fixture(pad.net, pad.position),
        },
    )?;
    let via = engine.project().vias[0].id;
    let refused = layout(
        &mut engine,
        LayoutCommand::MoveVia {
            id: via,
            position: [30.0, 30.0],
        },
    );
    assert!(
        matches!(&refused, Err(Error::Conflict(m)) if m.contains("a pad")),
        "{refused:?}"
    );
    Ok(())
}

/// Regression for H20: `layout.route_layer_change` must go through
/// `RouteEditSet.vias` so net-class `max_vias` and board outline bounds are
/// enforced just like `layout.add_via`.
#[test]
fn route_layer_change_enforces_max_vias_and_board_bounds() -> Result<()> {
    let mut engine = Engine::demo()?;
    let net = engine.project().nets[0].id;
    // Assign a net class with max_vias = 0 so any via on `net` is refused.
    let mut spec = crate::rules::NetClassSpec {
        name: "NoVias".into(),
        ..Default::default()
    };
    spec.vias = Some(crate::rules::netclass::ClassVias {
        spans: None,
        max: Some(0),
    });
    let outcome = engine.apply(
        engine.revision(),
        Operation::Rules(crate::rules::RulesCommand::AddNetClass { class: spec }),
    )?;
    let Outcome::NetClassAdded { class } = outcome else {
        return Err(Error::Invalid("expected NetClassAdded".into()));
    };
    engine.apply(
        engine.revision(),
        Operation::Rules(crate::rules::RulesCommand::AssignNets {
            nets: vec![net],
            class: Some(class),
        }),
    )?;
    let refused = layout(
        &mut engine,
        LayoutCommand::RouteLayerChange {
            request: LayerChangeRequest {
                request: RouteRequest {
                    net,
                    start: [15.0, 15.0],
                    end: [20.0, 15.0],
                    width: 0.25,
                    layer: CopperLayer::Top,
                },
                via: ViaRequest::fixture(net, [20.0, 15.0]),
                to_layer: CopperLayer::Bottom,
                end: [25.0, 15.0],
            },
        },
    );
    assert!(
        refused.is_err(),
        "route_layer_change must enforce max_vias = 0"
    );

    // Without max_vias, placing the via outside the board outline must still be refused.
    engine.apply(
        engine.revision(),
        Operation::Rules(crate::rules::RulesCommand::AssignNets {
            nets: vec![net],
            class: None,
        }),
    )?;
    let off_board = [engine.project().board_size_mm()[0] + 5.0, 15.0];
    let refused = layout(
        &mut engine,
        LayoutCommand::RouteLayerChange {
            request: LayerChangeRequest {
                request: RouteRequest {
                    net,
                    start: [15.0, 15.0],
                    end: off_board,
                    width: 0.25,
                    layer: CopperLayer::Top,
                },
                via: ViaRequest::fixture(net, off_board),
                to_layer: CopperLayer::Bottom,
                end: [25.0, 15.0],
            },
        },
    );
    assert!(
        refused.is_err(),
        "route_layer_change must refuse a via outside the board"
    );
    Ok(())
}

#[test]
fn via_span_serde_backwards_compatibility_and_hdi_variants() -> Result<()> {
    // 1. JSON without `span` deserializes to `ViaSpan::Through`.
    let legacy_no_span = r#"{
        "id": 7,
        "net": 1,
        "position": {"x_nm": 10000000, "y_nm": 20000000},
        "drill_nm": 300000,
        "diameter_nm": 600000,
        "tenting": "both",
        "locked": false
    }"#;
    let v: Via = serde_json::from_str(legacy_no_span).map_err(|e| Error::Invalid(e.to_string()))?;
    assert_eq!(v.span, ViaSpan::Through);

    // 2. JSON with `"span": "through"` stays byte-compatible on round-trip.
    let legacy_through = r#"{
        "id": 7,
        "net": 1,
        "position": {"x_nm": 10000000, "y_nm": 20000000},
        "drill_nm": 300000,
        "diameter_nm": 600000,
        "span": "through",
        "tenting": "both",
        "locked": false
    }"#;
    let v2: Via =
        serde_json::from_str(legacy_through).map_err(|e| Error::Invalid(e.to_string()))?;
    assert_eq!(v2, v);

    // 3. All HDI variants round-trip cleanly.
    for span in [
        ViaSpan::Through,
        ViaSpan::Blind {
            start_layer: CopperLayer::Top,
            end_layer: CopperLayer::Inner(2),
        },
        ViaSpan::Buried {
            start_layer: CopperLayer::Inner(1),
            end_layer: CopperLayer::Inner(4),
        },
        ViaSpan::Microvia {
            start_layer: CopperLayer::Top,
            end_layer: CopperLayer::Inner(1),
        },
    ] {
        let mut via = v.clone();
        via.span = span;
        let json = serde_json::to_string(&via).map_err(|e| Error::Invalid(e.to_string()))?;
        let back: Via = serde_json::from_str(&json).map_err(|e| Error::Invalid(e.to_string()))?;
        assert_eq!(back.span, span);
    }

    // 4. DesignRules without `hdi` deserializes to unset defaults and omits `hdi` when serialized.
    let default_rules = crate::rules::DesignRules::default();
    assert!(default_rules.hdi.is_unset());
    assert_eq!(default_rules.hdi.max_stacked_levels(), 2);
    let val = serde_json::to_value(&default_rules).map_err(|e| Error::Invalid(e.to_string()))?;
    assert!(
        val.get("hdi").is_none(),
        "unset HDI rules must be omitted to keep legacy JSON unchanged: {val}"
    );
    Ok(())
}

#[test]
fn hdi_layer_selective_clearance_and_stacked_microvia_drc() -> Result<()> {
    let mut engine = Engine::demo()?;
    layout(&mut engine, set_stackup(Stackup::preset(6)?))?;
    // Enable HDI rules on the 6-layer board.
    let mut rules = engine.project().rules.clone();
    rules.overrides.push(crate::rules::RuleOverride {
        key: RuleKey::AllowMicrovias,
        value: crate::rules::RuleValue::Flag(true),
    });
    rules.overrides.push(crate::rules::RuleOverride {
        key: RuleKey::AllowBlindBuriedVias,
        value: crate::rules::RuleValue::Flag(true),
    });
    rules.overrides.push(crate::rules::RuleOverride {
        key: RuleKey::MicroviaDrillMin,
        value: crate::rules::RuleValue::Length(nm(0.10)),
    });
    rules.overrides.push(crate::rules::RuleOverride {
        key: RuleKey::MicroviaDiameterMin,
        value: crate::rules::RuleValue::Length(nm(0.20)),
    });
    let mut file = engine.to_file();
    file.project.rules = rules;
    file.project.tracks.clear();
    file.project.vias.clear();
    let mut engine = Engine::from_file(file)?;
    let net_a = engine.project().nets[0].id;
    let net_b = engine.project().nets[1].id;

    // 1. Place a Top->Inner(1) blind microvia on net_a at (25, 25).
    layout(
        &mut engine,
        LayoutCommand::AddVia {
            via: ViaRequest {
                net: net_a,
                position: [25.0, 25.0],
                drill: 0.10,
                diameter: 0.22,
                span: ViaSpan::Microvia {
                    start_layer: CopperLayer::Top,
                    end_layer: CopperLayer::Inner(1),
                },
                tenting: ViaTenting::Both,
                fill: ViaFill::None,
                backdrill: None,
            },
        },
    )?;

    // 2. Place a track on Inner(3) (NOT spanned by the Top->Inner(1) microvia)
    //    on net_b directly underneath (25, 25) -> MUST have ZERO clearance/overlap/drill errors!
    layout(
        &mut engine,
        LayoutCommand::Route {
            request: RouteRequest {
                net: net_b,
                start: [20.0, 25.0],
                end: [30.0, 25.0],
                width: 0.25,
                layer: CopperLayer::Inner(3),
            },
        },
    )?;
    // 3. Place a disjoint-span microvia Inner(4)->Bottom on net_b at the EXACT SAME (25, 25)!
    layout(
        &mut engine,
        LayoutCommand::AddVia {
            via: ViaRequest {
                net: net_b,
                position: [25.0, 25.0],
                drill: 0.10,
                diameter: 0.22,
                span: ViaSpan::Microvia {
                    start_layer: CopperLayer::Inner(4),
                    end_layer: CopperLayer::Bottom,
                },
                tenting: ViaTenting::Both,
                fill: ViaFill::None,
                backdrill: None,
            },
        },
    )?;
    let drc_codes: Vec<_> = crate::layout::checks(engine.project(), &Default::default())
        .into_iter()
        .filter(|f| {
            matches!(
                f.code,
                FindingCode::BoardClearance
                    | FindingCode::BoardOverlap
                    | FindingCode::BoardViaDrillClearance
                    | FindingCode::BoardViaHoleSpacing
                    | FindingCode::BoardViaSpan
                    | FindingCode::BoardMicroviaStack
                    | FindingCode::BoardViaDrillSize
                    | FindingCode::BoardViaAnnularRing
            )
        })
        .collect();
    assert!(
        drc_codes.is_empty(),
        "non-overlapping HDI spans must not trigger clearance/hole errors: {drc_codes:?}"
    );

    // 4. Stack a second coaxial microvia Inner(1)->Inner(2) on net_a at (25, 25) -> depth 2 <= 2 OK!
    layout(
        &mut engine,
        LayoutCommand::AddVia {
            via: ViaRequest {
                net: net_a,
                position: [25.0, 25.0],
                drill: 0.10,
                diameter: 0.22,
                span: ViaSpan::Microvia {
                    start_layer: CopperLayer::Inner(1),
                    end_layer: CopperLayer::Inner(2),
                },
                tenting: ViaTenting::Both,
                fill: ViaFill::None,
                backdrill: None,
            },
        },
    )?;
    let stack2: Vec<_> = crate::layout::checks(engine.project(), &Default::default())
        .into_iter()
        .filter(|f| {
            matches!(
                f.code,
                FindingCode::BoardMicroviaStack | FindingCode::BoardViaHoleSpacing
            )
        })
        .collect();
    assert!(
        stack2.is_empty(),
        "2-level coaxial microvia stack must pass default limit 2: {stack2:?}"
    );

    // 5. Reject microvia spanning > 1 dielectric gap (Top -> Inner(2)).
    let multi_gap = layout(
        &mut engine,
        LayoutCommand::AddVia {
            via: ViaRequest {
                net: net_a,
                position: [32.0, 25.0],
                drill: 0.10,
                diameter: 0.22,
                span: ViaSpan::Microvia {
                    start_layer: CopperLayer::Top,
                    end_layer: CopperLayer::Inner(2),
                },
                tenting: ViaTenting::Both,
                fill: ViaFill::None,
                backdrill: None,
            },
        },
    );
    assert!(
        multi_gap.is_err(),
        "microvia spanning > 1 dielectric gap must be rejected"
    );

    // 6. Stack a 3rd coaxial microvia Inner(2)->Inner(3) on net_a at (35, 25) -> exceeds default limit 2!
    for (s, e) in [
        (CopperLayer::Top, CopperLayer::Inner(1)),
        (CopperLayer::Inner(1), CopperLayer::Inner(2)),
        (CopperLayer::Inner(2), CopperLayer::Inner(3)),
    ] {
        layout(
            &mut engine,
            LayoutCommand::AddVia {
                via: ViaRequest {
                    net: net_a,
                    position: [35.0, 25.0],
                    drill: 0.10,
                    diameter: 0.22,
                    span: ViaSpan::Microvia {
                        start_layer: s,
                        end_layer: e,
                    },
                    tenting: ViaTenting::Both,
                    fill: ViaFill::None,
                    backdrill: None,
                },
            },
        )?;
    }
    let stack3: Vec<_> = crate::layout::checks(engine.project(), &Default::default())
        .into_iter()
        .filter(|f| f.code == FindingCode::BoardMicroviaStack)
        .collect();
    assert_eq!(
        stack3.len(),
        1,
        "3-level coaxial microvia stack must report BoardMicroviaStack: {stack3:?}"
    );

    // 7. Aspect ratio limit on HDI via (`via_max_aspect_ratio = 0.5` on 0.2mm dielectric / 0.1mm drill = 2:1).
    let mut proj = engine.project().clone();
    proj.rules.overrides.push(crate::rules::RuleOverride {
        key: RuleKey::ViaMaxAspectRatio,
        value: crate::rules::RuleValue::Ratio(Some(0.5)),
    });
    let aspect_findings: Vec<_> = crate::layout::checks(&proj, &Default::default())
        .into_iter()
        .filter(|f| f.code == FindingCode::BoardViaAspectRatio)
        .collect();
    assert!(
        !aspect_findings.is_empty(),
        "excessive HDI via aspect ratio must report BoardViaAspectRatio"
    );
    Ok(())
}

#[test]
fn multi_span_excellon_and_odb_export_and_readback_parity() -> Result<()> {
    let mut engine = Engine::demo()?;
    layout(&mut engine, set_stackup(Stackup::preset(6)?))?;
    let mut file = engine.to_file();
    file.project
        .rules
        .overrides
        .push(crate::rules::RuleOverride {
            key: RuleKey::AllowMicrovias,
            value: crate::rules::RuleValue::Flag(true),
        });
    file.project
        .rules
        .overrides
        .push(crate::rules::RuleOverride {
            key: RuleKey::AllowBlindBuriedVias,
            value: crate::rules::RuleValue::Flag(true),
        });
    file.project
        .rules
        .overrides
        .push(crate::rules::RuleOverride {
            key: RuleKey::MicroviaDrillMin,
            value: crate::rules::RuleValue::Length(nm(0.10)),
        });
    file.project
        .rules
        .overrides
        .push(crate::rules::RuleOverride {
            key: RuleKey::MicroviaDiameterMin,
            value: crate::rules::RuleValue::Length(nm(0.20)),
        });
    let mut engine = Engine::from_file(file)?;
    let net = engine.project().nets[0].id;

    // Add through via + Top->Inner(1) microvia + Inner(1)->Inner(2) microvia + Inner(2)->Inner(4) buried via.
    for req in [
        ViaRequest {
            net,
            position: [15.0, 15.0],
            drill: 0.30,
            diameter: 0.60,
            span: ViaSpan::Through,
            tenting: ViaTenting::Both,
            fill: ViaFill::None,
            backdrill: None,
        },
        ViaRequest {
            net,
            position: [20.0, 15.0],
            drill: 0.10,
            diameter: 0.22,
            span: ViaSpan::Microvia {
                start_layer: CopperLayer::Top,
                end_layer: CopperLayer::Inner(1),
            },
            tenting: ViaTenting::Both,
            fill: ViaFill::None,
            backdrill: None,
        },
        ViaRequest {
            net,
            position: [22.0, 15.0],
            drill: 0.10,
            diameter: 0.22,
            span: ViaSpan::Microvia {
                start_layer: CopperLayer::Inner(1),
                end_layer: CopperLayer::Inner(2),
            },
            tenting: ViaTenting::Both,
            fill: ViaFill::None,
            backdrill: None,
        },
        ViaRequest {
            net,
            position: [25.0, 15.0],
            drill: 0.20,
            diameter: 0.45,
            span: ViaSpan::Buried {
                start_layer: CopperLayer::Inner(2),
                end_layer: CopperLayer::Inner(4),
            },
            tenting: ViaTenting::Both,
            fill: ViaFill::None,
            backdrill: None,
        },
    ] {
        layout(&mut engine, LayoutCommand::AddVia { via: req })?;
    }

    let snapshot = crate::fabrication::ProductionSnapshot::resolve(engine.project(), None)?;
    let mut opts = crate::fabrication::FabricationOptions::default();
    opts.outputs.odb = false;
    opts.outputs.drawings = false;
    let set = crate::fabrication::generate(&snapshot, &opts, &Default::default())?;
    let names: Vec<&str> = set.files.iter().map(|f| f.name.as_str()).collect();
    assert!(
        names.iter().any(|n| n.ends_with("-PTH.drl")),
        "expected -PTH.drl: {names:?}"
    );
    assert!(
        names.iter().any(|n| n.ends_with("-L1-L2-microvia.drl")),
        "expected -L1-L2-microvia.drl: {names:?}"
    );
    assert!(
        names.iter().any(|n| n.ends_with("-L2-L3-microvia.drl")),
        "expected -L2-L3-microvia.drl: {names:?}"
    );
    assert!(
        names.iter().any(|n| n.ends_with("-L3-L5-buried.drl")),
        "expected -L3-L5-buried.drl: {names:?}"
    );

    // Verify X2 FileFunction headers in each per-span Excellon file.
    let find_text = |suffix: &str| -> Result<String> {
        let bytes = &set
            .files
            .iter()
            .find(|f| f.name.ends_with(suffix))
            .ok_or_else(|| Error::Invalid(format!("missing {suffix}")))?
            .bytes;
        Ok(String::from_utf8_lossy(bytes).into_owned())
    };
    assert!(find_text("-PTH.drl")?.contains("TF.FileFunction,Plated,1,6,PTH"));
    assert!(find_text("-L1-L2-microvia.drl")?.contains("TF.FileFunction,Plated,1,2,Blind"));
    assert!(find_text("-L2-L3-microvia.drl")?.contains("TF.FileFunction,Plated,2,3,Buried"));
    assert!(find_text("-L3-L5-buried.drl")?.contains("TF.FileFunction,Plated,3,5,Buried"));

    // Verify internal ODB++ matrix START_NAME / END_NAME metadata for each drill layer.
    let stem = crate::fabrication::base_name(snapshot.project(), &opts)?;
    let odb_file =
        crate::fabrication::odb::archive_file(snapshot.project(), &set.identity, &opts, &stem)?;
    let archive = sparksmith_fabcheck::odb::parse_tgz(&odb_file.bytes)
        .map_err(|e| Error::Invalid(e.to_string()))?;
    let matrix_layer = |name: &str| {
        archive
            .matrix
            .layers
            .iter()
            .find(|l| l.name == name)
            .cloned()
    };
    let l_pth =
        matrix_layer("drill_pth").ok_or_else(|| Error::Invalid("missing drill_pth".into()))?;
    assert_eq!(
        (l_pth.start_name.as_str(), l_pth.end_name.as_str()),
        ("l1_top", "l6_bottom")
    );
    let l_m1 = matrix_layer("drill_l1_l2_microvia")
        .ok_or_else(|| Error::Invalid("missing drill_l1_l2_microvia".into()))?;
    assert_eq!(
        (l_m1.start_name.as_str(), l_m1.end_name.as_str()),
        ("l1_top", "l2_inner1")
    );
    let l_m2 = matrix_layer("drill_l2_l3_microvia")
        .ok_or_else(|| Error::Invalid("missing drill_l2_l3_microvia".into()))?;
    assert_eq!(
        (l_m2.start_name.as_str(), l_m2.end_name.as_str()),
        ("l2_inner1", "l3_inner2")
    );
    let l_bur = matrix_layer("drill_l3_l5_buried")
        .ok_or_else(|| Error::Invalid("missing drill_l3_l5_buried".into()))?;
    assert_eq!(
        (l_bur.start_name.as_str(), l_bur.end_name.as_str()),
        ("l3_inner2", "l5_inner4")
    );

    // Mandatory full readback verification passes with 0 mismatches!
    let pairs: Vec<(String, Vec<u8>)> = set
        .files
        .iter()
        .map(|f| (f.name.clone(), f.bytes.clone()))
        .collect();
    let mismatches = crate::fabrication::readback::check(
        &crate::fabrication::readback::Set {
            snapshot: &snapshot,
            options: &opts,
            identity: &set.identity,
            drawing: None,
        },
        &pairs,
        &mut |_| true,
    )?;
    assert!(
        mismatches.is_empty(),
        "HDI multi-span readback must pass cleanly: {mismatches:?}"
    );
    Ok(())
}
