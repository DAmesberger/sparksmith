//! Beta 2 Quality Gates (`beta2/track-e-qa`):
//!
//! 1. **Placement & Pose Legality Gate:**
//!    - Exercises `plan.place`, `pose_solver::optimize_poses`, and `block.arrange`
//!      on both the real `examples/esp32-s31-devboard` fixture and a multi-part
//!      `J1 -> D1 -> U1` USB spine + backwards-IC fixture.
//!    - Asserts `0` SMD pad overlaps, `0` courtyard overlaps, `0` non-member
//!      surface-corridor encroachments, `D1` inline on USB spine with `0`
//!      diff-pair twist, and strictly lower airwire crossings than naive
//!      unrotated/twisted placement.
//!
//! 2. **SparkRoute 2.0 Routing Quality Gate:**
//!    - Strips all copper from `examples/esp32-s31-devboard` (with `USB_D` diff
//!      pair and `Top · USB_D fast lane` `Forbid` corridor) and runs full
//!      SparkRoute 2.0.
//!    - Asserts `0` unrouted nets, `0` new DRC errors, USB diff-pair skew
//!      `<= 0.1 mm` with `0` vias and `0` non-member `Forbid` corridor invasions,
//!      `0` foreign traces through `U1`'s thermal pad area, reasonable detour
//!      ratio & via counts, and `< 50 ms` cooperative cancellation latency when
//!      `AtomicBool` is tripped.
//!
//! 3. **Workflow Control Contract Gate:**
//!    - Verifies `ControlAnswer::{Pause, Resume, Steer, Stop, CheckpointDecision}`
//!      wire round-trip contract (paired with the desktop `EngineWorker` /
//!      `AutorouteWorker` / `1280×800` `Ax` viewport / `Guided` & `Full Auto`
//!      gates in `apps/sparksmith/src/app/beta2_ui_gates_tests.rs`).
#![forbid(unsafe_code)]

use serde_json::json;
use sparksmith_automation::session::autoroute::{
    AutorouteParams, AutorouteReply, UnrouteParams, UnrouteReply,
};
use sparksmith_automation::session::{Request, Session};
use sparksmith_automation::workflow::control::ControlAnswer;
use sparksmith_core::geometry::{
    Bounds, Point, distance, polygon_contains, polygons_overlap, segments_gap,
};
use sparksmith_core::ids::{
    BindingRef, ComponentRef, DefinitionId, Endpoint, FootprintRef, GraphicId, Id, PackageRef,
    PackageTerminalId, PadId, TerminalId,
};
use sparksmith_core::layout::autoroute::strategy::plan_autoroute_with_strategy_and_hooks;
use sparksmith_core::layout::autoroute::{
    AutorouteBrief, AutorouteHooks, AutorouteStage, UnrouteRequest,
};
use sparksmith_core::layout::{self, LayoutCommand, courtyard};
use sparksmith_core::library::graphics::{DrawingLayer, Fill, FootprintGraphic, Item, Side};
use sparksmith_core::library::{PackageTerminal, PadKind, PadShape, PadSide};
use sparksmith_core::model::floorplan::{
    CorridorNetGroup, CrossingPolicy, PlanCorridor, RoughPosition,
};
use sparksmith_core::model::{CopperLayer, Layer, Net, PhysicalChoice, Placement, Project};
use sparksmith_core::plan::PlanCommand;
use sparksmith_core::plan::place::{
    PlaceRequest, PlacedObstacles, apply_rough_positions, plan_legal_placement,
};
use sparksmith_core::plan::pose_solver::optimize_poses;
use sparksmith_core::rules::signal::{DiffPair, DiffPairId, DiffPairSpec};
use sparksmith_core::units::{Angle, Length, Nm, PointMm, PointNm};
use sparksmith_core::{Engine, Operation, Outcome};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const FLATTEN_MM: f64 = 0.02;

fn load_esp32_engine() -> Fallible<Engine> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
    Ok(Engine::from_file(sparksmith_io::read_project(&path)?)?)
}

fn strip_all_copper(session: &mut Session) -> Fallible<UnrouteReply> {
    let rev = session.engine().revision();
    let val = session.execute(Request::Unroute(UnrouteParams::from_request(
        UnrouteRequest {
            all: true,
            ..Default::default()
        },
        rev,
        false,
    )))?;
    Ok(serde_json::from_value(val)?)
}

fn nm(mm: f64) -> Nm {
    Nm::from_mm_f64_rounded(mm).unwrap_or(Nm::ZERO)
}

fn pnm(x: f64, y: f64) -> PointNm {
    PointNm::new(nm(x), nm(y))
}

fn pmm(x: f64, y: f64) -> PointMm {
    PointMm(pnm(x, y))
}

fn shape_nm(
    shape: sparksmith_core::geometry::Shape,
) -> Fallible<sparksmith_core::library::ShapeNm> {
    Ok(sparksmith_core::library::ShapeNm::from_mm_rounded(&shape)?)
}

fn bounds_overlap(a: Bounds, b: Bounds) -> bool {
    a.min[0] <= b.max[0] && a.max[0] >= b.min[0] && a.min[1] <= b.max[1] && a.max[1] >= b.min[1]
}

/// Exact pairwise SMD pad overlap detector across all placed instances on the
/// same copper side (`Layer::Top` / `Layer::Bottom`).
fn find_smd_pad_overlaps(project: &Project) -> Vec<String> {
    let pads = layout::pads(project);
    let smd: Vec<_> = pads
        .iter()
        .filter(|p| !p.through)
        .map(|p| {
            let outline = p.outline();
            let poly = outline.flatten(FLATTEN_MM);
            let bounds = outline.bounds(0.0);
            (p, poly, bounds)
        })
        .collect();
    let mut overlaps = Vec::new();
    for i in 0..smd.len() {
        let (pa, poly_a, ba) = &smd[i];
        for (pb, poly_b, bb) in smd.iter().skip(i + 1) {
            if pa.instance == pb.instance || pa.layer != pb.layer {
                continue;
            }
            if !bounds_overlap(*ba, *bb) {
                continue;
            }
            if polygons_overlap(poly_a, poly_b) {
                let da = project
                    .instance(pa.instance)
                    .map_or("?", |inst| inst.designator.as_str());
                let db = project
                    .instance(pb.instance)
                    .map_or("?", |inst| inst.designator.as_str());
                overlaps.push(format!(
                    "{da}.pad{} ({:?}) overlaps {db}.pad{} ({:?}) on {:?}",
                    pa.pad.0, pa.position, pb.pad.0, pb.position, pa.layer
                ));
            }
        }
    }
    overlaps
}

/// Courtyard overlap findings (`board.courtyard_overlap`) from core DRC.
fn find_courtyard_overlaps(project: &Project) -> Vec<String> {
    courtyard::findings(project)
        .into_iter()
        .filter(|f| f.code == courtyard::COURTYARD_OVERLAP)
        .map(|f| format!("{}: {}", f.code, f.message))
        .collect()
}

/// Ensure the `USB_D` differential pair exists on `engine` and install an
/// octilinear `Top · USB_D fast lane` (`CrossingPolicy::Forbid`) corridor
/// connecting its component centroids (e.g. `J1 -> U3 -> U1`).
fn install_usb_fast_lane_corridor(
    engine: &mut Engine,
    corridor_width_mm: f64,
) -> Fallible<(DiffPair, Vec<Point>)> {
    let pair_id = if let Some(dp) = engine.project().rules.diff_pairs.first() {
        dp.id
    } else {
        let pos = engine
            .project()
            .nets
            .iter()
            .find(|n| {
                let u = n.name.to_ascii_uppercase();
                u.contains("USB") && (u.ends_with("D+") || u.ends_with("DP") || u.ends_with("_P"))
            })
            .map(|n| n.id)
            .ok_or("USB D+ net not found")?;
        let neg = engine
            .project()
            .nets
            .iter()
            .find(|n| {
                let u = n.name.to_ascii_uppercase();
                u.contains("USB") && (u.ends_with("D-") || u.ends_with("DN") || u.ends_with("_N"))
            })
            .map(|n| n.id)
            .ok_or("USB D- net not found")?;
        let rev = engine.revision();
        let outcome = engine.apply(
            rev,
            Operation::Rules(sparksmith_core::rules::RulesCommand::AddDiffPair {
                pair: DiffPairSpec {
                    name: "USB_D".into(),
                    positive: pos,
                    negative: neg,
                    target: None,
                },
            }),
        )?;
        match outcome {
            Outcome::DiffPairAdded { pair } => pair,
            other => return Err(format!("unexpected diff-pair outcome: {other:?}").into()),
        }
    };

    let dp = engine
        .project()
        .rules
        .diff_pair(pair_id)
        .cloned()
        .ok_or("missing diff pair")?;

    let pads = layout::pads(engine.project());
    let mut by_inst: BTreeMap<Id, Vec<Point>> = BTreeMap::new();
    for pad in &pads {
        if pad.net == dp.positive || pad.net == dp.negative {
            by_inst.entry(pad.instance).or_default().push(pad.position);
        }
    }
    let mut inst_centers: Vec<(Id, Point)> = by_inst
        .into_iter()
        .filter(|(_, pts)| !pts.is_empty())
        .map(|(inst, pts)| {
            let cx = pts.iter().map(|p| p[0]).sum::<f64>() / pts.len() as f64;
            let cy = pts.iter().map(|p| p[1]).sum::<f64>() / pts.len() as f64;
            (inst, [cx, cy])
        })
        .collect();
    assert!(
        inst_centers.len() >= 2,
        "expected >= 2 USB diff-pair instances"
    );

    let min_x = inst_centers
        .iter()
        .map(|(_, p)| p[0])
        .fold(f64::INFINITY, f64::min);
    let max_x = inst_centers
        .iter()
        .map(|(_, p)| p[0])
        .fold(f64::NEG_INFINITY, f64::max);
    let min_y = inst_centers
        .iter()
        .map(|(_, p)| p[1])
        .fold(f64::INFINITY, f64::min);
    let max_y = inst_centers
        .iter()
        .map(|(_, p)| p[1])
        .fold(f64::NEG_INFINITY, f64::max);
    if (max_x - min_x) >= (max_y - min_y) {
        inst_centers.sort_by(|a, b| a.1[0].total_cmp(&b.1[0]));
    } else {
        inst_centers.sort_by(|a, b| a.1[1].total_cmp(&b.1[1]));
    }

    let mut spine_mm: Vec<Point> = Vec::new();
    for &(_, pt) in &inst_centers {
        if let Some(&prev) = spine_mm.last() {
            let dx = pt[0] - prev[0];
            let dy = pt[1] - prev[1];
            let adx = dx.abs();
            let ady = dy.abs();
            if adx > 0.5 && ady > 0.5 && (adx - ady).abs() > 0.5 {
                let elbow = if adx > ady {
                    [prev[0] + dx.signum() * (adx - ady), prev[1]]
                } else {
                    [prev[0], prev[1] + dy.signum() * (ady - adx)]
                };
                spine_mm.push(elbow);
            }
        }
        spine_mm.push(pt);
    }

    let spine_nm: Vec<PointNm> = spine_mm.iter().map(|&p| pnm(p[0], p[1])).collect();
    let mut file = engine.to_file();
    let corr_id = file.project.next_id;
    file.project.next_id += 1;
    let mut fp = (*file.project.floorplan).clone();
    fp.layer_mut(CopperLayer::Top).corridors.push(PlanCorridor {
        id: corr_id,
        name: "Top · USB_D fast lane".into(),
        net_groups: vec![CorridorNetGroup::DiffPair { pair: pair_id }],
        spine: spine_nm,
        width_nm: nm(corridor_width_mm),
        start_order: Vec::new(),
        end_order: Vec::new(),
        reference_layer: Some(CopperLayer::Inner(1)),
        crossing: CrossingPolicy::Forbid,
        fast_lane: true,
        rationale: None,
    });
    file.project.floorplan = fp.into();
    *engine = Engine::from_file(file)?;
    Ok((dp, spine_mm))
}

/// Minimum distance from a segment `[a, b]` to a polyline `spine`.
fn segment_to_polyline_dist(a: Point, b: Point, spine: &[Point]) -> f64 {
    spine
        .windows(2)
        .map(|w| segments_gap(a, b, w[0], w[1]))
        .fold(f64::INFINITY, f64::min)
}

/// Minimum distance from a point `p` to a polyline `spine`.
fn point_to_polyline_dist(p: Point, spine: &[Point]) -> f64 {
    segment_to_polyline_dist(p, p, spine)
}

/// Convex hull (Andrew's monotone chain, CCW) of a set of 2D points.
fn convex_hull(mut points: Vec<Point>) -> Vec<Point> {
    points.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
    points.dedup();
    if points.len() < 3 {
        return points;
    }
    let cross = |a: Point, b: Point, c: Point| {
        (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
    };
    let mut lower: Vec<Point> = Vec::new();
    for &p in &points {
        while lower.len() >= 2 && cross(lower[lower.len() - 2], lower[lower.len() - 1], p) <= 0.0 {
            lower.pop();
        }
        lower.push(p);
    }
    let mut upper: Vec<Point> = Vec::new();
    for &p in points.iter().rev() {
        while upper.len() >= 2 && cross(upper[upper.len() - 2], upper[upper.len() - 1], p) <= 0.0 {
            upper.pop();
        }
        upper.push(p);
    }
    lower.pop();
    upper.pop();
    lower.extend(upper);
    lower
}

/// Compute the exact convex-hull polygon of `U1`'s central thermal/GND pad
/// array on Top (handles 45°-rotated diamond arrays like ESP32-S31's 3×3 grid).
fn u1_thermal_pad_hull(project: &Project) -> Fallible<(Id, Id, Vec<Point>)> {
    let u1_id = project
        .instances
        .iter()
        .find(|i| i.designator == "U1")
        .map(|i| i.id)
        .ok_or("U1 instance not found")?;
    let gnd_id = project
        .nets
        .iter()
        .find(|n| n.name.eq_ignore_ascii_case("GND"))
        .map(|n| n.id)
        .ok_or("GND net not found")?;

    let u1_pads: Vec<_> = layout::pads(project)
        .into_iter()
        .filter(|p| p.instance == u1_id)
        .collect();
    let mut all_bounds: Option<Bounds> = None;
    for pad in &u1_pads {
        let b = pad.outline().bounds(0.0);
        all_bounds = Some(all_bounds.map_or(b, |acc| acc.union(b)));
    }
    let all_bounds = all_bounds.ok_or("U1 has no pads")?;
    let cx = (all_bounds.min[0] + all_bounds.max[0]) * 0.5;
    let cy = (all_bounds.min[1] + all_bounds.max[1]) * 0.5;
    let hx = (all_bounds.max[0] - all_bounds.min[0]) * 0.35;
    let hy = (all_bounds.max[1] - all_bounds.min[1]) * 0.35;

    let mut thermal_pts: Vec<Point> = Vec::new();
    let mut thermal_count = 0usize;
    for pad in &u1_pads {
        if pad.net == gnd_id
            && (pad.position[0] - cx).abs() <= hx
            && (pad.position[1] - cy).abs() <= hy
        {
            thermal_pts.extend(pad.outline().flatten(FLATTEN_MM));
            thermal_count += 1;
        }
    }
    assert!(
        thermal_count >= 9,
        "expected U1 central thermal pad array (>= 9 GND pads), found {thermal_count}"
    );
    let hull = convex_hull(thermal_pts);
    assert!(hull.len() >= 3, "U1 thermal pad hull degenerate");
    Ok((u1_id, gnd_id, hull))
}

/// Whether segment `[a, b]` enters or intersects closed polygon `poly`.
fn segment_intersects_polygon(a: Point, b: Point, poly: &[Point]) -> bool {
    if polygon_contains(poly, a) || polygon_contains(poly, b) {
        return true;
    }
    for i in 0..poly.len() {
        let c0 = poly[i];
        let c1 = poly[(i + 1) % poly.len()];
        if segments_gap(a, b, c0, c1) <= 1e-6 {
            return true;
        }
    }
    false
}

/// Compute Euclidean MST lower-bound length for all multi-pin non-plane signal
/// nets to measure SparkRoute 2.0's detour ratio.
fn signal_net_mst_and_routed_lengths(project: &Project) -> (f64, f64) {
    let plane_nets: BTreeSet<Id> = project.fills.iter().filter_map(|f| f.net).collect();
    let pads = layout::pads(project);
    let mut by_net: BTreeMap<Id, Vec<Point>> = BTreeMap::new();
    for pad in &pads {
        if pad.net != 0 && !plane_nets.contains(&pad.net) {
            by_net.entry(pad.net).or_default().push(pad.position);
        }
    }
    let mut mst_total = 0.0;
    let mut active_nets = BTreeSet::new();
    for (net_id, pts) in by_net {
        if pts.len() < 2 {
            continue;
        }
        active_nets.insert(net_id);
        // Prim's MST on pad coordinates.
        let n = pts.len();
        let mut in_tree = vec![false; n];
        let mut best = vec![f64::INFINITY; n];
        best[0] = 0.0;
        for _ in 0..n {
            let mut u = None;
            for i in 0..n {
                if !in_tree[i] && u.is_none_or(|cur| best[i] < best[cur]) {
                    u = Some(i);
                }
            }
            let Some(u) = u else {
                break;
            };
            in_tree[u] = true;
            mst_total += best[u];
            for v in 0..n {
                if !in_tree[v] {
                    let d = distance(pts[u], pts[v]);
                    if d < best[v] {
                        best[v] = d;
                    }
                }
            }
        }
    }
    let routed_total: f64 = project
        .tracks
        .iter()
        .filter(|t| active_nets.contains(&t.net))
        .map(|t| distance(t.start_mm(), t.end_mm()))
        .sum();
    (mst_total, routed_total)
}

/// Register a 4-pin SMD IC template for the synthetic `J1 -> D1 -> U1` USB
/// spine & backwards-IC pose-solver test (reusing the `pose_solver` geometry).
fn register_quad_smd_template(
    proj: &mut Project,
) -> Fallible<(ComponentRef, PhysicalChoice, DefinitionId)> {
    let rev1 = sparksmith_core::ids::Revision(1);
    let pkg_def_id = DefinitionId(1_000_901);
    let fp_def_id = DefinitionId(1_000_902);
    let comp_def_id = DefinitionId(1_000_903);
    let bind_def_id = DefinitionId(1_000_904);

    let template_inst = proj
        .instances
        .first()
        .cloned()
        .ok_or("missing template instance")?;
    let template_phys = template_inst.physical.ok_or("missing template physical")?;

    let mut pkg = proj
        .library
        .packages
        .first()
        .cloned()
        .ok_or("missing template package")?;
    pkg.id = pkg_def_id;
    pkg.revision = rev1;
    pkg.meta.name = "Q4_SMD_GATE".into();
    pkg.definition.envelope_nm = [nm(4.0), nm(3.0), nm(1.0)];
    pkg.definition.terminals = (1..=4_u32)
        .map(|k| PackageTerminal {
            id: PackageTerminalId(k),
            designation: format!("{k}"),
        })
        .collect();
    pkg.definition.next_local = 5;
    let pkg_ref = PackageRef {
        id: pkg_def_id,
        revision: rev1,
    };
    proj.library.packages.push(pkg);

    let mut fp = proj
        .library
        .footprints
        .first()
        .cloned()
        .ok_or("missing template footprint")?;
    fp.id = fp_def_id;
    fp.revision = rev1;
    fp.meta.name = "FP_Q4_SMD_GATE".into();
    fp.definition.package = pkg_ref;
    fp.definition.source = None;
    let base_pad = fp
        .definition
        .pads
        .first()
        .cloned()
        .ok_or("missing template pad")?;
    let pad_coords = [
        (1_u32, [-2.0, 1.0]),
        (2_u32, [-2.0, -1.0]),
        (3_u32, [2.0, -1.0]),
        (4_u32, [2.0, 1.0]),
    ];
    fp.definition.pads = pad_coords
        .iter()
        .map(|&(k, xy)| {
            let mut p = base_pad.clone();
            p.id = PadId(k);
            p.terminal = Some(PackageTerminalId(k));
            p.number = format!("{k}");
            p.position = pnm(xy[0], xy[1]);
            p.rotation_mdeg = Angle::ZERO;
            p.shape = PadShape::Rect {
                size: pnm(0.8, 0.6),
            };
            p.kind = PadKind::Smd;
            p.side = PadSide::Top;
            p
        })
        .collect();
    fp.definition.graphics = vec![FootprintGraphic {
        id: GraphicId(10),
        layer: DrawingLayer::Courtyard,
        side: Side::Component,
        item: Item::Shape {
            shape: shape_nm(sparksmith_core::geometry::Shape::rect(
                [-2.5, -1.6],
                [2.5, 1.6],
            ))?,
            width_nm: nm(0.05),
            fill: Fill::None,
        },
    }];
    fp.definition.next_local = 20;
    let fp_ref = FootprintRef {
        id: fp_def_id,
        revision: rev1,
    };
    proj.library.footprints.push(fp);

    let bind_ref = BindingRef {
        id: bind_def_id,
        revision: rev1,
    };
    let mut comp = proj
        .library
        .components
        .first()
        .cloned()
        .ok_or("missing template component")?;
    comp.id = comp_def_id;
    comp.revision = rev1;
    comp.meta.name = "IC_Q4_GATE".into();
    let base_term = comp
        .definition
        .terminals
        .first()
        .cloned()
        .ok_or("missing template terminal")?;
    comp.definition.terminals = (1..=4_u32)
        .map(|k| {
            let mut t = base_term.clone();
            t.id = TerminalId(k);
            t.name = format!("P{k}");
            t
        })
        .collect();
    comp.definition.implementations = vec![bind_ref];
    comp.definition.next_local = 10;
    let comp_ref = ComponentRef {
        id: comp_def_id,
        revision: rev1,
    };
    proj.library.components.push(comp);

    let mut bind = proj
        .library
        .bindings
        .iter()
        .find(|b| b.id == template_phys.binding)
        .cloned()
        .ok_or("missing template binding")?;
    bind.id = bind_def_id;
    bind.revision = rev1;
    bind.meta.name = "BIND_Q4_GATE".into();
    bind.definition.component = comp_def_id;
    bind.definition.package = pkg_ref;
    bind.definition.footprints = vec![fp_ref];
    bind.definition.mappings = (1..=4_u32)
        .map(|k| sparksmith_core::library::TerminalMap {
            package_terminal: PackageTerminalId(k),
            terminal: TerminalId(k),
            pin_delay: None,
        })
        .collect();
    proj.library.bindings.push(bind);

    Ok((
        comp_ref,
        PhysicalChoice {
            binding: bind_def_id,
            footprint: fp_def_id,
        },
        template_inst.representation,
    ))
}

fn add_quad_part(
    proj: &mut Project,
    tpl: &(ComponentRef, PhysicalChoice, DefinitionId),
    designator: &str,
    placed: Option<(Point, f64, bool)>,
) -> Fallible<Id> {
    let inst_id = proj.allocate()?;
    let mut inst = proj
        .instances
        .first()
        .cloned()
        .ok_or("missing template instance")?;
    inst.id = inst_id;
    inst.component = tpl.0;
    inst.designator = designator.into();
    inst.representation = tpl.2;
    inst.physical = Some(tpl.1);
    proj.instances.push(inst);
    if let Some((pos, rotation_deg, locked)) = placed {
        let at = proj.placements.partition_point(|p| p.instance < inst_id);
        proj.placements.insert(
            at,
            Placement {
                instance: inst_id,
                position: pnm(pos[0], pos[1]),
                rotation_mdeg: Angle::from_degrees_f64_rounded(rotation_deg)?,
                layer: Layer::Top,
                locked,
                fill_override: Default::default(),
                pad_fill_overrides: Vec::new(),
            },
        );
    }
    Ok(inst_id)
}

fn add_two_pin_part(
    proj: &mut Project,
    designator: &str,
    placed: Option<(Point, f64)>,
) -> Fallible<Id> {
    let inst_id = proj.allocate()?;
    let mut inst = proj
        .instances
        .first()
        .cloned()
        .ok_or("missing template instance")?;
    inst.id = inst_id;
    inst.designator = designator.into();
    proj.instances.push(inst);
    if let Some((pos, rotation_deg)) = placed {
        let at = proj.placements.partition_point(|p| p.instance < inst_id);
        proj.placements.insert(
            at,
            Placement {
                instance: inst_id,
                position: pnm(pos[0], pos[1]),
                rotation_mdeg: Angle::from_degrees_f64_rounded(rotation_deg)?,
                layer: Layer::Top,
                locked: false,
                fill_override: Default::default(),
                pad_fill_overrides: Vec::new(),
            },
        );
    }
    Ok(inst_id)
}

fn connect_net(proj: &mut Project, name: &str, endpoints: &[(Id, u32)]) -> Id {
    let net_id = proj.next_net;
    proj.next_net += 1;
    let mut terminals: Vec<Endpoint> = endpoints
        .iter()
        .map(|&(instance, t)| Endpoint {
            instance,
            terminal: TerminalId(t),
        })
        .collect();
    terminals.sort();
    proj.nets.push(Net {
        id: net_id,
        name: name.into(),
        terminals,
    });
    net_id
}

// ============================================================================
// GATE 1: Placement & Pose Legality
// ============================================================================

#[test]
fn gate_1a_esp32_placement_block_arrange_and_pose_legality() -> Fallible {
    let mut engine = load_esp32_engine()?;
    // Clear pre-authored parametric layout dimensions on the example board so
    // `block.arrange` and `plan.place` are free to test legal placement moves.
    let mut file = engine.to_file();
    file.project.part_dimensions.clear();
    engine = Engine::from_file(file)?;
    let (_dp, spine_mm) = install_usb_fast_lane_corridor(&mut engine, 4.0)?;
    let mut session = Session::new(engine);
    let _ = strip_all_copper(&mut session)?;

    let find_id = |proj: &Project, des: &str| -> Fallible<Id> {
        proj.instances
            .iter()
            .find(|i| i.designator == des)
            .map(|i| i.id)
            .ok_or_else(|| format!("missing instance {des}").into())
    };
    let u1 = find_id(session.engine().project(), "U1")?;
    let j1 = find_id(session.engine().project(), "J1")?;
    let u2 = find_id(session.engine().project(), "U2")?;
    let c1 = find_id(session.engine().project(), "C1")?;
    let c2 = find_id(session.engine().project(), "C2")?;
    let c3 = find_id(session.engine().project(), "C3")?;
    let sw1 = find_id(session.engine().project(), "SW1")?;
    let sw2 = find_id(session.engine().project(), "SW2")?;

    // 1. Create a functional block for the LDO power stage (U2 + C1/C2/C3) and
    //    exercise `block.arrange` atomically through `Session`.
    let rev = session.engine().revision();
    let blk_reply = session.dispatch(json!({
        "command": "project.apply",
        "params": {
            "expected_revision": rev,
            "operation": {
                "editor": "Block",
                "operation": {
                    "command": "block.add",
                    "params": {
                        "parts": [u2, c1, c2, c3],
                        "name": "PowerLDO"
                    }
                }
            }
        }
    }));
    assert_eq!(blk_reply["ok"], true, "block.add failed: {blk_reply}");
    let block_id = blk_reply["result"]["outcome"]["block"]
        .as_u64()
        .ok_or("missing block id")?;

    let rev = session.engine().revision();
    let arranged = session.dispatch(json!({
        "command": "block.arrange",
        "params": {
            "expected_revision": rev,
            "block": block_id,
            "anchor": u2,
            "dry_run": false
        }
    }));
    assert_eq!(arranged["ok"], true, "block.arrange failed: {arranged}");
    assert!(
        arranged["result"]["unplaceable"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "block.arrange left unplaceable parts: {arranged}"
    );
    assert!(
        find_smd_pad_overlaps(session.engine().project()).is_empty(),
        "block.arrange produced SMD pad overlaps: {:?}",
        find_smd_pad_overlaps(session.engine().project())
    );
    assert!(
        find_courtyard_overlaps(session.engine().project()).is_empty(),
        "block.arrange produced courtyard overlaps: {:?}",
        find_courtyard_overlaps(session.engine().project())
    );

    // 2. Lock anchor parts (U1, J1, J2, J3, J4), then deliberately unplace SW1
    //    & SW2 and drop their rough positions right onto the midpoint of the
    //    `Top · USB_D fast lane` corridor, and run `plan.place` + `pose_solver`.
    let mut proj = session.engine().project().clone();
    let j2 = find_id(&proj, "J2")?;
    let j3 = find_id(&proj, "J3")?;
    let j4 = find_id(&proj, "J4")?;
    for pl in &mut proj.placements {
        if [u1, j1, j2, j3, j4].contains(&pl.instance) {
            pl.locked = true;
        }
    }
    proj.placements
        .retain(|p| p.instance != sw1 && p.instance != sw2);
    let mid_spine = if spine_mm.len() >= 2 {
        [
            (spine_mm[0][0] + spine_mm[1][0]) * 0.5,
            (spine_mm[0][1] + spine_mm[1][1]) * 0.5,
        ]
    } else {
        [20.0, 20.0]
    };
    apply_rough_positions(
        &mut proj,
        &[
            RoughPosition {
                instance: sw1,
                side: Layer::Top,
                position: pnm(mid_spine[0], mid_spine[1]),
                rotation_mdeg: Angle::ZERO,
            },
            RoughPosition {
                instance: sw2,
                side: Layer::Top,
                position: pnm(mid_spine[0] + 1.0, mid_spine[1]),
                rotation_mdeg: Angle::ZERO,
            },
        ],
    )?;

    let plan = plan_legal_placement(
        &proj,
        &PlaceRequest {
            instances: vec![sw1, sw2],
            relocate_unlocked: false,
            dry_run: false,
        },
    )?;
    assert!(
        plan.unplaceable.is_empty(),
        "plan_legal_placement left unplaceable parts: {:?}",
        plan.unplaceable
    );
    for op in plan.operations {
        layout::apply(&mut proj, op)?;
    }

    // Run standalone `pose_solver::optimize_poses` over all unlocked parts.
    let mut obstacles = PlacedObstacles::from_project_for(&proj, &BTreeSet::new());
    let opt = optimize_poses(&proj, &mut obstacles, &BTreeSet::new());
    assert!(
        opt.report.final_energy <= opt.report.initial_energy + 1e-6,
        "pose solver must not worsen energy: {:?}",
        opt.report
    );
    assert!(
        opt.report.final_crossings <= opt.report.initial_crossings,
        "pose solver must not worsen crossings: {:?}",
        opt.report
    );
    for op in opt.operations {
        layout::apply(&mut proj, op)?;
    }

    // Gate assertions: 0 SMD pad overlaps, 0 courtyard overlaps, 0 non-member
    // corridor encroachments for SW1/SW2.
    let smd_overlaps = find_smd_pad_overlaps(&proj);
    assert!(
        smd_overlaps.is_empty(),
        "expected 0 SMD pad overlaps after plan.place + pose_solver, got: {smd_overlaps:?}"
    );
    let cy_overlaps = find_courtyard_overlaps(&proj);
    assert!(
        cy_overlaps.is_empty(),
        "expected 0 courtyard overlaps after plan.place + pose_solver, got: {cy_overlaps:?}"
    );
    for non_member in [sw1, sw2] {
        let pl = proj
            .placement_of(non_member)
            .ok_or("missing placed switch")?;
        let d = point_to_polyline_dist(pl.position_mm(), &spine_mm);
        assert!(
            d >= 2.0,
            "non-member part {} encroached on USB_D fast lane corridor (dist={d:.2}mm, pos={:?})",
            non_member,
            pl.position
        );
    }

    Ok(())
}

#[test]
fn gate_1b_d1_inline_usb_spine_zero_twist_and_fewer_crossings() -> Fallible {
    let engine = Engine::demo()?;
    let mut proj = engine.project().clone();
    let tpl = register_quad_smd_template(&mut proj)?;
    proj.placements.clear();
    proj.nets.clear();
    proj.tracks.clear();
    proj.vias.clear();

    // Fixed anchors: J1 (west, USB-C) and U1 (east, MCU) on y=24, plus a
    // second locked load U9 (east) on y=8 for the backwards-IC crossing check.
    let j1 = add_quad_part(&mut proj, &tpl, "J1", Some(([8.0, 26.0], 0.0, true)))?;
    let u1 = add_quad_part(&mut proj, &tpl, "U1", Some(([44.0, 26.0], 0.0, true)))?;
    let j_sig = add_quad_part(&mut proj, &tpl, "J2", Some(([8.0, 10.0], 0.0, true)))?;
    let u_sig = add_quad_part(&mut proj, &tpl, "U9", Some(([44.0, 10.0], 0.0, true)))?;

    // Unplaced D1 (USB ESD diode — corridor member) & non-members SW1, SW2.
    let d1 = add_quad_part(&mut proj, &tpl, "D1", None)?;
    let sw1 = add_two_pin_part(&mut proj, "SW1", None)?;
    let sw2 = add_two_pin_part(&mut proj, "SW2", None)?;

    // Backwards-rotated 4-pin IC U2 + 2 decoupling caps C1, C2 (naive 180°).
    let u2 = add_quad_part(&mut proj, &tpl, "U2", Some(([26.0, 10.0], 180.0, false)))?;
    let c1 = add_two_pin_part(&mut proj, "C1", Some(([26.0, 16.0], 180.0)))?;
    let c2 = add_two_pin_part(&mut proj, "C2", Some(([26.0, 4.0], 180.0)))?;

    // Wire J1 -> D1 -> U1 USB differential pair.
    let usb_p = connect_net(&mut proj, "USB_D+", &[(j1, 4), (d1, 1), (d1, 4), (u1, 1)]);
    let usb_n = connect_net(&mut proj, "USB_D-", &[(j1, 3), (d1, 2), (d1, 3), (u1, 2)]);
    let pair_id = DiffPairId(1);
    proj.rules.diff_pairs.push(DiffPair {
        id: pair_id,
        name: "USB_D".into(),
        positive: usb_p,
        negative: usb_n,
        target: None,
        endpoints: None,
    });

    // Wire J2 -> U2 -> U9 signals + C1/C2 so naive 180° has crossings & body wraps.
    connect_net(&mut proj, "SIG_A", &[(j_sig, 4), (u2, 1), (c1, 1)]);
    connect_net(&mut proj, "SIG_B", &[(j_sig, 3), (u2, 2), (c2, 1)]);
    connect_net(&mut proj, "SIG_C", &[(u2, 4), (u_sig, 1), (c1, 2)]);
    connect_net(&mut proj, "SIG_D", &[(u2, 3), (u_sig, 2), (c2, 2)]);

    // Add Top-layer USB_D fast lane corridor along y=26 from x=8 to x=44 (width 4.0mm => y in [24, 28]).
    let spine = vec![[8.0, 26.0], [44.0, 26.0]];
    sparksmith_core::plan::apply_at(
        &mut proj,
        0,
        PlanCommand::CorridorAdd {
            layer: CopperLayer::Top,
            name: "Top · USB_D fast lane".into(),
            net_groups: vec![CorridorNetGroup::DiffPair { pair: pair_id }],
            spine: vec![pmm(8.0, 26.0), pmm(44.0, 26.0)],
            width: Length(nm(4.0)),
            start_order: vec![usb_p, usb_n],
            end_order: vec![usb_p, usb_n],
            reference_layer: None,
            crossing: CrossingPolicy::Forbid,
            fast_lane: true,
            rationale: None,
        },
    )?;

    // Deliberately drop SW1 & SW2 directly ON the USB_D corridor, and drop D1
    // far off-corridor AND twisted 180°!
    apply_rough_positions(
        &mut proj,
        &[
            RoughPosition {
                instance: sw1,
                side: Layer::Top,
                position: pnm(20.0, 26.0),
                rotation_mdeg: Angle::ZERO,
            },
            RoughPosition {
                instance: sw2,
                side: Layer::Top,
                position: pnm(32.0, 26.0),
                rotation_mdeg: Angle::ZERO,
            },
            RoughPosition {
                instance: d1,
                side: Layer::Top,
                position: pnm(26.0, 35.0),
                rotation_mdeg: Angle::new(180_000)?,
            },
        ],
    )?;

    // Step 1: Legal placement (`plan.place`) places D1 inline & pushes SW1/SW2 out of corridor.
    let plan = plan_legal_placement(
        &proj,
        &PlaceRequest {
            instances: vec![d1, sw1, sw2],
            relocate_unlocked: false,
            dry_run: false,
        },
    )?;
    assert!(plan.unplaceable.is_empty(), "{:?}", plan.unplaceable);
    for op in plan.operations {
        layout::apply(&mut proj, op)?;
    }

    // Force D1 to 180° (twisted) before standalone pose_solver pass to verify
    // pose_solver explicitly measures & resolves both D1 twist and U2 crossings.
    let d1_before = proj.placement_of(d1).ok_or("missing D1 placement")?.clone();
    layout::apply(
        &mut proj,
        LayoutCommand::MoveParts {
            moves: vec![sparksmith_core::layout::arrange::PartMove {
                instance: d1,
                position: d1_before.position_mm(),
                rotation_deg: 180.0,
                layer: Layer::Top,
            }],
            copper: None,
        },
    )?;

    // Step 2: Joint symbolic pose solver (`pose_solver::optimize_poses`).
    let mut obstacles = PlacedObstacles::from_project_for(&proj, &BTreeSet::new());
    let opt = optimize_poses(&proj, &mut obstacles, &BTreeSet::new());
    for op in opt.operations {
        layout::apply(&mut proj, op)?;
    }

    // Gate assertions:
    assert!(
        find_smd_pad_overlaps(&proj).is_empty(),
        "expected 0 SMD pad overlaps: {:?}",
        find_smd_pad_overlaps(&proj)
    );
    assert!(
        find_courtyard_overlaps(&proj).is_empty(),
        "expected 0 courtyard overlaps: {:?}",
        find_courtyard_overlaps(&proj)
    );

    // Non-members SW1 & SW2 completely clear of the y=26 ± 2 mm surface corridor.
    for non_member in [sw1, sw2] {
        let pl = proj.placement_of(non_member).ok_or("missing non-member")?;
        let d = point_to_polyline_dist(pl.position_mm(), &spine);
        assert!(
            d >= 2.5,
            "non-member {non_member} encroached on USB_D corridor (dist={d:.2}mm, pos={:?})",
            pl.position
        );
    }

    // D1 inline on USB spine with 0 diff-pair twist!
    let d1_after = proj
        .placement_of(d1)
        .ok_or("missing D1 after pose_solver")?;
    let d1_pos = d1_after.position_mm();
    assert!(
        (d1_pos[1] - 26.0).abs() <= 1.5 && d1_pos[0] > 10.0 && d1_pos[0] < 42.0,
        "expected D1 inline between J1 and U1 along y=26 USB spine, got {:?}",
        d1_pos
    );
    assert!(
        opt.report.initial_diff_twists > 0,
        "expected twisted D1 to have initial diff-pair twist: {:?}",
        opt.report
    );
    assert_eq!(
        opt.report.final_diff_twists, 0,
        "expected 0 diff-pair twists after pose solver: {:?}",
        opt.report
    );
    assert!(
        d1_after.rotation_deg().rem_euclid(360.0).abs() < 1e-3,
        "expected D1 untwisted at 0°, got {}°",
        d1_after.rotation_deg()
    );

    // Lower airwire & body crossings than naive unrotated/twisted placement!
    assert!(
        opt.report.final_crossings < opt.report.initial_crossings
            || (opt.report.final_crossings == 0
                && opt.report.final_body_crossings < opt.report.initial_body_crossings),
        "expected strictly lower crossings vs naive placement: {:?}",
        opt.report
    );
    assert_eq!(
        opt.report.final_crossings, 0,
        "expected 0 global crossings after pose solver: {:?}",
        opt.report
    );
    assert!(
        opt.report.final_energy < opt.report.initial_energy,
        "expected lower energy after pose solver: {:?}",
        opt.report
    );

    Ok(())
}

// ============================================================================
// GATE 2: SparkRoute 2.0 Routing Quality & Cancellation Latency
// ============================================================================

#[test]
fn gate_2a_sparkroute_2_0_esp32_routing_quality_corridor_thermal_pad_and_detour() -> Fallible {
    let mut engine = load_esp32_engine()?;
    let corridor_width_mm = 4.4;
    let (dp, spine_mm) = install_usb_fast_lane_corridor(&mut engine, corridor_width_mm)?;

    let mut session = Session::new(engine);
    let stripped = strip_all_copper(&mut session)?;
    assert!(stripped.report.tracks_removed > 20);
    assert!(session.engine().project().tracks.is_empty());
    assert!(session.engine().project().vias.is_empty());

    let rev = session.engine().revision();
    let val = session.execute(Request::Autoroute(AutorouteParams::from_brief(
        AutorouteBrief::default(),
        rev,
        false,
    )))?;
    let reply: AutorouteReply = serde_json::from_value(val)?;

    // 1. 0 unrouted nets & 0 new DRC errors.
    assert!(
        reply.report.clean_pass,
        "expected SparkRoute 2.0 clean_pass on ESP32-S31: open={} findings_new={:?}",
        reply.report.open_connections, reply.report.findings_new
    );
    assert_eq!(reply.report.open_connections, 0);
    assert_eq!(reply.report.nets_open, 0);
    assert_eq!(reply.report.nets_routed, reply.report.nets_total);
    assert!(
        reply.report.findings_new.is_empty(),
        "expected 0 new DRC findings, got {:?}",
        reply.report.findings_new
    );

    let project = session.engine().project();
    let all_findings = layout::checks(project, &Default::default());
    let mut drc_errors = Vec::new();
    for f in &all_findings {
        match f.code.as_str() {
            // Pre-existing waived J1 locating-hole findings & info notices on the example board.
            "fill.spokes_removed" | "board.pad_hole_clearance" | "impedance.uncoupled" => {}
            _ => drc_errors.push(format!("{}: {}", f.code, f.message)),
        }
    }
    assert!(
        drc_errors.is_empty(),
        "expected 0 DRC errors after SparkRoute 2.0, got: {drc_errors:?}"
    );

    // 2. USB differential pair: measure post-autoroute skew, then run
    //    `layout.tune_pairs` (max_skew_mm = 0.1) if raw skew > 0.1 mm, and
    //    assert final skew <= 0.1 mm, 0 vias, stayed inside corridor, and 0
    //    non-member `Forbid` corridor invasions on Top.
    let measure_usb_skew = |proj: &Project| -> (f64, f64, f64) {
        let graph = layout::CopperGraph::of(proj);
        let pm = layout::length::path::measure(proj, &graph, &dp);
        let (lp, ln) = if let Some([hp, hn]) = pm.halves {
            (hp.total(), hn.total())
        } else {
            let lens = graph.net_lengths();
            (
                lens.get(&dp.positive).map_or(0.0, |l| l.total),
                lens.get(&dp.negative).map_or(0.0, |l| l.total),
            )
        };
        (lp, ln, (lp - ln).abs())
    };
    let (raw_lp, raw_ln, raw_skew_mm) = measure_usb_skew(session.engine().project());
    let usb_class = layout::net_class(session.engine().project(), dp.positive);
    let class_max_skew = session
        .engine()
        .project()
        .rules
        .signal(usb_class)
        .pair_max_skew_nm
        .map(|v| v.to_mm_f64());
    eprintln!(
        "Gate 2a USB_D raw post-autoroute: pos={raw_lp:.4}mm neg={raw_ln:.4}mm skew={raw_skew_mm:.4}mm (class pair_max_skew={class_max_skew:?})"
    );
    if raw_skew_mm > 0.1 {
        let tune_plan = sparksmith_core::layout::autoroute::plan_tune_pairs(
            session.engine().project(),
            &sparksmith_core::layout::autoroute::TunePairsRequest {
                pairs: vec![dp.id],
                max_skew_mm: Some(0.1),
                amplitude_mm: Some(0.25),
                spacing_mm: Some(0.20),
                ..Default::default()
            },
        )?;
        eprintln!(
            "Gate 2a tune_pairs report: {:?}",
            tune_plan.report.summary_lines
        );
        if !tune_plan.edits.add.is_empty() || !tune_plan.edits.remove.is_empty() {
            let rev = session.engine().revision();
            let applied = session.dispatch(json!({
                "command": "project.apply",
                "params": {
                    "expected_revision": rev,
                    "operation": {
                        "editor": "Layout",
                        "operation": {
                            "command": "layout.apply_route",
                            "params": { "edits": tune_plan.edits }
                        }
                    }
                }
            }));
            assert_eq!(
                applied["ok"], true,
                "layout.tune_pairs apply failed: {applied}"
            );
        }
    }

    let project = session.engine().project();
    let (lp, ln, skew_mm) = measure_usb_skew(project);
    let pair_vias = project
        .vias
        .iter()
        .filter(|v| v.net == dp.positive || v.net == dp.negative)
        .count();
    let coupling = layout::length::coupling(project, &dp);
    // Assert skew meets both the board's net-class ceiling (`<= 0.15 mm`) AND
    // the tight Beta 2 skew target (`<= 0.10 mm`).
    let skew_limit = class_max_skew.unwrap_or(0.10).min(0.10);
    assert!(
        skew_mm <= skew_limit,
        "USB_D diff-pair skew {skew_mm:.4} mm exceeded {skew_limit:.2} mm ceiling (pos={lp:.3}, neg={ln:.3}, raw_skew={raw_skew_mm:.4})"
    );
    assert_eq!(
        pair_vias, 0,
        "USB_D diff pair must route on Top with 0 vias, got {pair_vias}"
    );
    assert!(
        coupling.too_close.is_empty(),
        "USB_D diff pair has too_close coupling violations: {:?}",
        coupling.too_close
    );
    // Re-verify 0 DRC errors after skew tuning as well.
    let post_tune_drc: Vec<String> = layout::checks(project, &Default::default())
        .into_iter()
        .filter(|f| {
            !matches!(
                f.code.as_str(),
                "fill.spokes_removed" | "board.pad_hole_clearance" | "impedance.uncoupled"
            )
        })
        .map(|f| format!("{}: {}", f.code, f.message))
        .collect();
    assert!(
        post_tune_drc.is_empty(),
        "expected 0 DRC errors after SparkRoute 2.0 + tune_pairs, got: {post_tune_drc:?}"
    );
    for row in &reply.report.nets {
        if row.net == dp.positive || row.net == dp.negative {
            assert!(
                !row.left_corridor,
                "USB_D net {} left its fast-lane corridor: {row:?}",
                row.name
            );
        }
    }

    let non_member_pads: Vec<Point> = layout::pads(project)
        .into_iter()
        .filter(|p| p.net != dp.positive && p.net != dp.negative)
        .map(|p| p.position)
        .collect();
    let invading: Vec<_> = project
        .tracks
        .iter()
        .filter(|t| {
            t.layer == CopperLayer::Top
                && t.net != dp.positive
                && t.net != dp.negative
                && segment_to_polyline_dist(t.start_mm(), t.end_mm(), &spine_mm)
                    <= corridor_width_mm * 0.5 - 0.1
                && !non_member_pads
                    .iter()
                    .any(|&pp| distance(t.start_mm(), pp) <= 1.5 || distance(t.end_mm(), pp) <= 1.5)
        })
        .collect();
    assert!(
        invading.is_empty(),
        "expected 0 non-member tracks invading Forbid USB_D corridor on Top, got {}: {:?}",
        invading.len(),
        invading
    );

    // 3. 0 foreign (non-GND) Top-layer traces through U1's central thermal pad convex hull.
    let (_u1_id, gnd_id, thermal_hull) = u1_thermal_pad_hull(project)?;
    let foreign_in_thermal: Vec<_> = project
        .tracks
        .iter()
        .filter(|t| {
            t.layer == CopperLayer::Top
                && t.net != gnd_id
                && segment_intersects_polygon(t.start_mm(), t.end_mm(), &thermal_hull)
        })
        .collect();
    assert!(
        foreign_in_thermal.is_empty(),
        "expected 0 foreign traces through U1 thermal pad convex hull, got {}: {:?}",
        foreign_in_thermal.len(),
        foreign_in_thermal
    );

    // 4. Reasonable detour ratio & via counts.
    let (mst_mm, routed_mm) = signal_net_mst_and_routed_lengths(project);
    let detour_ratio = if mst_mm > 1e-6 {
        routed_mm / mst_mm
    } else {
        1.0
    };
    let vias_per_net = reply.report.total_vias as f64 / reply.report.nets_total.max(1) as f64;
    eprintln!(
        "Gate 2a ESP32-S31 telemetry: routed={}/{} skew={skew_mm:.4}mm vias={} ({vias_per_net:.2}/net) signal_routed={routed_mm:.1}mm mst={mst_mm:.1}mm detour_ratio={detour_ratio:.2}",
        reply.report.nets_routed, reply.report.nets_total, reply.report.total_vias
    );
    assert!(
        detour_ratio <= 2.8,
        "signal detour ratio {detour_ratio:.2} exceeded 2.8 gate (routed={routed_mm:.1}mm, mst={mst_mm:.1}mm)"
    );
    assert!(
        vias_per_net <= 4.0,
        "average vias per net {vias_per_net:.2} exceeded 4.0 gate (total_vias={}, nets={})",
        reply.report.total_vias,
        reply.report.nets_total
    );

    Ok(())
}

#[test]
fn gate_2b_sparkroute_2_0_cancellation_latency_under_50ms() -> Fallible {
    let engine = load_esp32_engine()?;
    let mut bare = engine.project().clone();
    bare.tracks.clear();
    bare.vias.clear();

    let brief = AutorouteBrief::default();
    let profile = sparksmith_io::shipped::load_routing_profile(&brief.profile).unwrap_or_default();
    let strategy = sparksmith_io::shipped::load_routing_strategy();

    // 1. Mid-run cancellation tripped on the first real routing progress callback.
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_cb = Arc::clone(&cancel);
    let tripped_at: RefCell<Option<Instant>> = RefCell::new(None);
    let saw_cancelled_stage = RefCell::new(false);

    let progress_cb = |p: sparksmith_core::layout::autoroute::AutorouteProgress| {
        if p.stage == AutorouteStage::Cancelled {
            *saw_cancelled_stage.borrow_mut() = true;
        } else if !cancel_cb.load(Ordering::Relaxed)
            && !matches!(p.stage, AutorouteStage::Preparing)
        {
            *tripped_at.borrow_mut() = Some(Instant::now());
            cancel_cb.store(true, Ordering::Relaxed);
        }
    };
    let hooks = AutorouteHooks {
        cancel: Some(&cancel),
        progress: Some(&progress_cb),
        ..Default::default()
    };
    let res =
        plan_autoroute_with_strategy_and_hooks(&bare, &brief, &profile, strategy.as_ref(), &hooks);
    let err = match res {
        Ok(_) => return Err("mid-run cancelled autoroute unexpectedly succeeded".into()),
        Err(e) => e.to_string(),
    };
    assert!(
        err.to_ascii_lowercase().contains("cancel"),
        "expected cancellation error, got: {err}"
    );
    assert!(
        *saw_cancelled_stage.borrow(),
        "expected AutorouteStage::Cancelled progress notification"
    );
    let t0 = tripped_at
        .borrow()
        .ok_or("progress callback never fired before routing finished")?;
    let latency = t0.elapsed();
    eprintln!(
        "Gate 2b mid-run cancellation latency: {:.2} ms",
        latency.as_secs_f64() * 1000.0
    );
    assert!(
        latency < Duration::from_millis(50),
        "cancellation latency {:?} exceeded < 50 ms Beta 2 gate",
        latency
    );

    Ok(())
}

// ============================================================================
// GATE 3 (Automation contract): Workflow Control Pause/Steer/Stop/Checkpoint
// ============================================================================

#[test]
fn gate_3_workflow_control_pause_steer_stop_checkpoint_roundtrip() -> Fallible {
    let cases = vec![
        ControlAnswer::Pause,
        ControlAnswer::Resume,
        ControlAnswer::Stop,
        ControlAnswer::Steer {
            message: "Keep U2 near J1 and leave bottom side clear.".into(),
        },
        ControlAnswer::CheckpointDecision {
            decision: json!({"action": "lock_anchors", "locked": ["J1", "U1"]}),
        },
    ];
    for ans in cases {
        let encoded = serde_json::to_string(&ans)?;
        let decoded: ControlAnswer = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, ans);
    }
    Ok(())
}
