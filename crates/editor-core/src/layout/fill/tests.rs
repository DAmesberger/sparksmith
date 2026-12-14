//! Copper fill computation, connectivity, checks, caching and scale.
//! Expected values come from the rules and the original showcase board,
//! measured independently of the fill code (exact segment distances).
use super::{FILL_CHORD_MM, FillCache, FillCommand, RefillTarget, compute_stale, inputs_key};
use crate::diagnostics::ObjectRef;
use crate::geometry::{Point, segment_distance, segments_cross};
use crate::ids::Id;
use crate::layout::{self, placed_pads};
use crate::library::{Outline, Segment};
use crate::model::fill::{
    FillSettings, FillSpec, Hatch, IslandRemoval, KeepoutLayers, KeepoutRules, KeepoutSpec,
    PadConnections,
};
use crate::model::{CopperLayer, Fill, Project};
use crate::rules::{CopperObject, NetClassSpec, PadConnection, RuleKey, RuleValue, RulesCommand};
use crate::{Engine, Operation, Outcome, Query, QueryResult, format};

type Fallible<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The showcase board without its pours: the expected values here were
/// measured on the board the fills are added to, so the showcase's own
/// bottom pour and ground plane are taken out first.
fn showcase() -> Fallible<Engine> {
    let mut file = Engine::showcase()?.to_file();
    file.project.fills.clear();
    Ok(Engine::from_file(file)?)
}

fn pt(p: Point) -> crate::units::PointNm {
    crate::units::PointNm::from_mm_f64_rounded(p).unwrap_or(crate::units::PointNm::ORIGIN)
}

fn nm(mm: f64) -> crate::units::Nm {
    crate::units::Nm::from_mm_f64_rounded(mm).unwrap_or(crate::units::Nm::ZERO)
}

fn deg_a(d: f64) -> crate::units::Angle {
    crate::units::Angle::from_degrees_f64_rounded(d).unwrap_or(crate::units::Angle::ZERO)
}

fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> Outline {
    Outline {
        start: pt([x0, y0]),
        segments: vec![
            Segment::Line { to: pt([x1, y0]) },
            Segment::Line { to: pt([x1, y1]) },
            Segment::Line { to: pt([x0, y1]) },
            Segment::Line { to: pt([x0, y0]) },
        ],
    }
}

fn net(engine: &Engine, name: &str) -> Fallible<Id> {
    Ok(engine
        .project()
        .nets
        .iter()
        .find(|n| n.name == name)
        .map(|n| n.id)
        .ok_or(format!("no net {name}"))?)
}

fn spec(net: Option<Id>, layer: CopperLayer, outline: Outline) -> FillSpec {
    FillSpec {
        region: crate::model::fill::FillRegion::Drawn,
        name: String::new(),
        net,
        layer,
        outline,
        priority: 0,
        settings: FillSettings::default(),
    }
}

fn add(engine: &mut Engine, spec: FillSpec) -> Fallible<Id> {
    match engine.apply(
        engine.revision(),
        Operation::Fill(FillCommand::Add {
            fill: Box::new(spec),
        }),
    )? {
        Outcome::FillAdded { fill } => Ok(fill),
        other => Err(format!("unexpected {other:?}").into()),
    }
}

fn refill(engine: &mut Engine) -> Fallible<()> {
    engine.apply(
        engine.revision(),
        Operation::Fill(FillCommand::Refill {
            target: RefillTarget::All,
        }),
    )?;
    Ok(())
}

fn fill(project: &Project, id: Id) -> Fallible<&Fill> {
    Ok(project.fill(id).ok_or("no fill")?)
}

/// The board copper the copper graph joins to an island of fill `id`.
fn joined_to(project: &Project, id: Id) -> Vec<ObjectRef> {
    use layout::connectivity::{CopperGraph, EdgeKind, ElementKind};
    let graph = CopperGraph::of(project);
    let kind = |v: usize| {
        let e = graph.vertices().get(v)?.element;
        Some(graph.elements().get(e)?.kind)
    };
    let mut out = Vec::new();
    for e in graph.edges().iter().filter(|e| e.kind == EdgeKind::Joint) {
        let (Some(a), Some(b)) = (kind(e.a), kind(e.b)) else {
            continue;
        };
        let other = match (a, b) {
            (ElementKind::Fill { fill, .. }, other) | (other, ElementKind::Fill { fill, .. })
                if fill == id =>
            {
                other
            }
            _ => continue,
        };
        let object = match other {
            ElementKind::Track { index } => project
                .tracks
                .get(index)
                .map(|t| ObjectRef::Track { id: t.id }),
            ElementKind::Via { index } => {
                project.vias.get(index).map(|v| ObjectRef::Via { id: v.id })
            }
            ElementKind::Pad { index } => graph.pads().get(index).map(|p| ObjectRef::Pad {
                instance: p.instance,
                pad: p.pad,
            }),
            ElementKind::Fill { .. } => None,
        };
        if let Some(o) = object
            && !out.contains(&o)
        {
            out.push(o);
        }
    }
    out
}

/// Whether fill copper lies at `radius` from `center` in direction `deg`.
fn copper_towards(f: &Fill, center: Point, radius: f64, deg: f64) -> bool {
    let (s, c) = deg.to_radians().sin_cos();
    inside(f, [center[0] + c * radius, center[1] + s * radius])
}

/// The relief spokes of `relief` around a via that carry fill copper,
/// probed halfway across the relief gap, and whether the gap between
/// every pair of neighbouring spokes is clear of copper.
fn via_relief(
    f: &Fill,
    via: &crate::model::Via,
    relief: crate::rules::ThermalRelief,
) -> (usize, bool) {
    let r = via.diameter_mm() / 2.0 + relief.gap_mm() / 2.0;
    let n = relief.spoke_count.max(1);
    let step = 360.0 / f64::from(n);
    let angle = |k: u32| relief.angle_deg() + step * f64::from(k);
    let pos = via.position_mm();
    let spokes = (0..n)
        .filter(|k| copper_towards(f, pos, r, angle(*k)))
        .count();
    let gaps = (0..n).all(|k| !copper_towards(f, pos, r, angle(k) + step / 2.0));
    (spokes, gaps)
}

/// A whole-board GND fill on `layer` of the showcase.
fn showcase_with(layer: CopperLayer) -> Fallible<(Engine, Id, Id)> {
    let mut engine = showcase()?;
    let gnd = net(&engine, "GND")?;
    let id = add(
        &mut engine,
        spec(Some(gnd), layer, rect(0.0, 0.0, 44.0, 28.0)),
    )?;
    refill(&mut engine)?;
    Ok((engine, id, gnd))
}

fn edges(fill: &Fill) -> Vec<(Point, Point)> {
    let mut out = Vec::new();
    for r in fill.computed.iter().flat_map(|c| &c.regions) {
        let outer = r.outer_mm();
        let holes = r.holes_mm();
        for ring in std::iter::once(&outer).chain(&holes) {
            for i in 0..ring.len() {
                out.push((ring[i], ring[(i + 1) % ring.len()]));
            }
        }
    }
    out
}

fn inside(fill: &Fill, p: Point) -> bool {
    fill.computed.iter().flat_map(|c| &c.regions).any(|r| {
        crate::geometry::polygon_contains(&r.outer_mm(), p)
            && !r
                .holes_mm()
                .iter()
                .any(|h| crate::geometry::polygon_contains(h, p))
    })
}

/// The exact gap from fill copper to segment `a`–`b` (0 when they cross or
/// the segment starts inside copper).
fn gap_to_segment(fill: &Fill, a: Point, b: Point) -> f64 {
    if inside(fill, a) {
        return 0.0;
    }
    edges(fill)
        .into_iter()
        .map(|(c, d)| {
            if segments_cross(a, b, c, d) {
                0.0
            } else {
                segment_distance(a, c, d)
                    .min(segment_distance(b, c, d))
                    .min(segment_distance(c, a, b))
                    .min(segment_distance(d, a, b))
            }
        })
        .fold(f64::INFINITY, f64::min)
}

/// Every other-net pad, via and track on the fill's layer keeps at least
/// `rule` from its copper (measured on their exact outlines).
fn assert_clear(project: &Project, f: &Fill, rule: impl Fn(CopperObject) -> f64) {
    let layers = project.stackup.layers();
    for v in &project.vias {
        if Some(v.net) != f.net && v.on(f.layer, &layers) {
            let pos = v.position_mm();
            let gap = gap_to_segment(f, pos, pos) - v.diameter_mm() / 2.0;
            assert!(gap >= rule(CopperObject::Via) - 1e-6, "via {}: {gap}", v.id);
        }
    }
    for t in &project.tracks {
        if Some(t.net) != f.net && t.layer == f.layer {
            let gap = gap_to_segment(f, t.start_mm(), t.end_mm()) - t.width_mm() / 2.0;
            assert!(
                gap >= rule(CopperObject::Track) - 1e-6,
                "track {}: {gap}",
                t.id
            );
        }
    }
    for pad in placed_pads(project) {
        if pad.net != f.net && pad.on_copper(f.layer) {
            // The flattened outline is inscribed in the true one, so the
            // true gap is at least this less the chord tolerance.
            let ring = pad.outline().flatten(FILL_CHORD_MM / 10.0);
            let gap = (0..ring.len())
                .map(|i| gap_to_segment(f, ring[i], ring[(i + 1) % ring.len()]))
                .fold(f64::INFINITY, f64::min);
            assert!(
                gap >= rule(CopperObject::Pad) - FILL_CHORD_MM / 10.0 - 1e-6,
                "pad {:?}: {gap}",
                pad.pad.id
            );
        }
    }
}

#[test]
fn a_ground_plane_keeps_the_rule_clearance_to_every_other_net() -> Fallible<()> {
    let (engine, id, _) = showcase_with(CopperLayer::Bottom)?;
    let project = engine.project();
    let f = fill(project, id)?;
    let copper = f.computed.as_ref().ok_or("not filled")?;
    assert!(!copper.regions.is_empty());
    assert_clear(project, f, |_| 0.2);
    // The board edge clearance is 0 by default: copper reaches the edge
    // but never leaves the board.
    for (a, _) in edges(f) {
        assert!(a[0] >= -1e-6 && a[1] >= -1e-6 && a[0] <= 44.0 + 1e-6 && a[1] <= 28.0 + 1e-6);
    }
    // Deterministic: computing again gives identical copper.
    assert_eq!(&super::compute(project, id)?, copper);
    Ok(())
}

#[test]
fn net_class_and_rule_clearances_widen_the_gap() -> Fallible<()> {
    let (mut engine, id, gnd) = showcase_with(CopperLayer::Bottom)?;
    let class = match engine.apply(
        engine.revision(),
        Operation::Rules(RulesCommand::AddNetClass {
            class: NetClassSpec {
                name: "Ground".into(),
                clearance_nm: Some(nm(0.5)),
                ..Default::default()
            },
        }),
    )? {
        Outcome::NetClassAdded { class } => class,
        other => return Err(format!("{other:?}").into()),
    };
    let before = inputs_key(engine.project(), id)?;
    engine.apply(
        engine.revision(),
        Operation::Rules(RulesCommand::AssignNets {
            nets: vec![gnd],
            class: Some(class),
        }),
    )?;
    assert_ne!(
        inputs_key(engine.project(), id)?,
        before,
        "the class makes it stale"
    );
    refill(&mut engine)?;
    assert_clear(engine.project(), fill(engine.project(), id)?, |_| 0.5);

    // A larger fill-to-track rule applies to tracks only.
    engine.apply(
        engine.revision(),
        Operation::Rules(RulesCommand::SetOverride {
            key: RuleKey::Clearance {
                a: CopperObject::Fill,
                b: CopperObject::Track,
            },
            value: RuleValue::Length(nm(0.8)),
        }),
    )?;
    refill(&mut engine)?;
    let p = engine.project();
    assert_clear(p, fill(p, id)?, |o| {
        if o == CopperObject::Track { 0.8 } else { 0.5 }
    });
    Ok(())
}

#[test]
fn pads_vias_and_tracks_of_the_net_join_the_fill_with_their_connection_style() -> Fallible<()> {
    let (mut engine, id, gnd) = showcase_with(CopperLayer::Bottom)?;
    let p = engine.project();
    fill(p, id)?.computed.as_ref().ok_or("not filled")?;
    // Default: thermal reliefs with four spokes; every GND via joins.
    let joined = joined_to(p, id);
    let gnd_vias: Vec<_> = p.vias.iter().filter(|v| v.net == gnd).collect();
    assert!(
        gnd_vias
            .iter()
            .all(|v| joined.contains(&ObjectRef::Via { id: v.id })),
        "{joined:?}"
    );
    assert!(
        p.tracks
            .iter()
            .any(|t| t.net == gnd && joined.contains(&ObjectRef::Track { id: t.id }))
    );
    // A thermal relief leaves copper only in its spokes around a via: some
    // via has all four spokes, and no via has copper between its spokes.
    let f = fill(p, id)?;
    let t = p.rules.effective().fill.thermal;
    let reliefs: Vec<(usize, bool)> = gnd_vias.iter().map(|v| via_relief(f, v, t)).collect();
    assert!(reliefs.iter().any(|(s, _)| *s == 4), "{reliefs:?}");
    assert!(reliefs.iter().all(|(_, gaps)| *gaps), "{reliefs:?}");
    // The header's ground pin (through-hole) joins with spokes: copper
    // halfway across the relief gap along a spoke, none between spokes.
    let header = placed_pads(p)
        .into_iter()
        .find(|pad| pad.net == Some(gnd) && pad.pad.kind == crate::library::PadKind::PlatedThrough)
        .ok_or("no through-hole ground pin")?;
    assert!(joined.contains(&ObjectRef::Pad {
        instance: header.instance,
        pad: header.pad.id,
    }));
    let frame = header.pad_transform();
    let reach = header.pad.shape.extent();
    let centre = frame.apply([0.0, 0.0]);
    let outline = header.outline().flatten(0.001);
    // The distance from the centre to the pad's edge in direction `deg`.
    let edge = |deg: f64| {
        let (s, c) = deg.to_radians().sin_cos();
        let mut d = 0.0;
        while d < reach[0].hypot(reach[1])
            && crate::geometry::polygon_contains(&outline, [centre[0] + c * d, centre[1] + s * d])
        {
            d += 0.001;
        }
        d
    };
    let spoke = frame.rotation_deg + t.angle_deg();
    let at = |deg: f64| copper_towards(f, centre, edge(deg) + t.gap_mm() / 2.0, deg);
    let spokes = (0..t.spoke_count)
        .filter(|k| at(spoke + 360.0 * f64::from(*k) / f64::from(t.spoke_count)))
        .count();
    assert!(spokes >= 1, "the header pin has no spoke");
    let between = 180.0 / f64::from(t.spoke_count);
    assert!(
        (0..t.spoke_count)
            .all(|k| !at(spoke + between + 360.0 * f64::from(k) / f64::from(t.spoke_count))),
        "copper between the header pin's spokes"
    );
    // Every island of the fill joins copper of its net.
    assert!(
        !layout::checks(p, &Default::default())
            .iter()
            .any(|f| f.code == "fill.island_unconnected")
    );
    let via = (*gnd_vias.first().ok_or("no via")?).clone();

    // Solid vias flood; "none" clears them like another net and joins nothing.
    let mut edited = fill(engine.project(), id)?.clone();
    edited.settings.connections = PadConnections {
        via: Some(PadConnection::Solid),
        ..Default::default()
    };
    edit(&mut engine, edited.clone())?;
    let p = engine.project();
    let vpos = via.position_mm();
    assert!(inside(fill(p, id)?, vpos) || via.drill_mm() > 0.0);
    let ring = via.diameter_mm() / 2.0 + 0.01;
    assert!(inside(fill(p, id)?, [vpos[0] + ring, vpos[1]]));
    edited.settings.connections.via = Some(PadConnection::None);
    edit(&mut engine, edited)?;
    let p = engine.project();
    let f = fill(p, id)?;
    assert!(
        !joined_to(p, id)
            .iter()
            .any(|o| matches!(o, ObjectRef::Via { .. }))
    );
    assert_clear(p, f, |_| 0.2);
    let gap = gap_to_segment(f, vpos, vpos) - via.diameter_mm() / 2.0;
    assert!(gap >= 0.2 - 1e-6, "{gap}");
    Ok(())
}

fn edit(engine: &mut Engine, fill: Fill) -> Fallible<()> {
    engine.apply(
        engine.revision(),
        Operation::Fill(FillCommand::Edit {
            fill: Box::new(fill),
        }),
    )?;
    refill(engine)
}

#[test]
fn a_plane_connects_what_its_track_used_to() -> Fallible<()> {
    let engine = showcase()?;
    let gnd = net(&engine, "GND")?;
    let strap = engine
        .project()
        .tracks
        .iter()
        .find(|t| t.layer == CopperLayer::Inner(1) && t.net == gnd)
        .map(|t| t.id)
        .ok_or("no strap")?;
    // Without the strap (and the bottom ground tracks joining the two
    // vias) the ground net splits.
    let bottom: Vec<Id> = engine
        .project()
        .tracks
        .iter()
        .filter(|t| t.net == gnd && t.layer != CopperLayer::Top)
        .map(|t| t.id)
        .collect();
    let mut project = engine.project().clone();
    project
        .tracks
        .retain(|t| t.id != strap && !bottom.contains(&t.id));
    let split = layout::airwires(&project).len();
    assert!(split > 0, "removing ground tracks leaves airwires");
    // An inner ground plane joins them again, through the vias.
    let id = project.allocate()?;
    project.fills.push(Fill::from_spec(
        id,
        spec(Some(gnd), CopperLayer::Inner(1), rect(0.0, 0.0, 44.0, 28.0)),
    ));
    let copper = super::compute(&project, id)?;
    project.fills.retain(|f| f.id != id);
    let mut filled = project.clone();
    filled.fills.push(Fill {
        computed: Some(copper),
        ..Fill::from_spec(
            id,
            spec(Some(gnd), CopperLayer::Inner(1), rect(0.0, 0.0, 44.0, 28.0)),
        )
    });
    let after = layout::airwires(&filled).len();
    assert!(after < split, "{after} of {split}");
    let unrouted = |p: &Project| {
        layout::checks(p, &Default::default())
            .into_iter()
            .filter(|f| {
                f.code == "board.unrouted" && f.objects.contains(&ObjectRef::Net { id: gnd })
            })
            .count()
    };
    assert!(unrouted(&filled) < unrouted(&project));
    // Vias joined only by the plane are not dangling.
    assert!(
        layout::checks(&filled, &Default::default())
            .iter()
            .filter(|f| f.code == "board.via_dangling")
            .all(|f| !f.objects.contains(&ObjectRef::Net { id: gnd }))
    );
    // A joined via nudged (its tracks still reach it) makes the plane
    // stale: its joins stop counting at once, so the airwires the plane
    // closed are back before any refill.
    let mut moved = filled.clone();
    let via = moved
        .vias
        .iter_mut()
        .find(|v| v.net == gnd && v.position_mm() == [22.7, 18.5])
        .ok_or("strap via")?;
    let mut vp = via.position_mm();
    vp[0] += 0.02;
    via.position = pt(vp);
    assert!(super::is_stale(&moved, &moved.fills[moved.fills.len() - 1]));
    assert!(joined_to(&moved, id).is_empty(), "stale joins are dropped");
    assert!(!joined_to(&filled, id).is_empty());
    assert_eq!(layout::airwires(&moved).len(), split);
    Ok(())
}

#[test]
fn higher_priority_fills_claim_overlap_and_lower_ones_keep_clear() -> Fallible<()> {
    let mut engine = showcase()?;
    let (gnd, vcc) = (net(&engine, "GND")?, net(&engine, "VCC")?);
    let low = add(
        &mut engine,
        spec(Some(gnd), CopperLayer::Inner(2), rect(0.0, 0.0, 44.0, 28.0)),
    )?;
    let mut high = spec(
        Some(vcc),
        CopperLayer::Inner(2),
        rect(10.0, 5.0, 30.0, 20.0),
    );
    high.priority = 2;
    let high = add(&mut engine, high)?;
    refill(&mut engine)?;
    let p = engine.project();
    let (fl, fh) = (fill(p, low)?, fill(p, high)?);
    assert!(inside(fh, [20.5, 6.0]), "the higher fill holds its area");
    assert!(!inside(fl, [20.5, 6.0]));
    // The lower fill keeps the fill-to-fill clearance from the higher one.
    let gap = edges(fh)
        .into_iter()
        .map(|(a, b)| gap_to_segment(fl, a, b))
        .fold(f64::INFINITY, f64::min);
    assert!(gap >= 0.2 - 1e-6, "{gap}");
    // Changing only the higher fill makes the lower one stale too.
    let key = inputs_key(p, low)?;
    let mut moved = fh.clone();
    moved.outline = rect(12.0, 5.0, 30.0, 20.0);
    engine.apply(
        engine.revision(),
        Operation::Fill(FillCommand::Edit {
            fill: Box::new(moved),
        }),
    )?;
    assert_ne!(inputs_key(engine.project(), low)?, key);
    Ok(())
}

#[test]
fn islands_without_a_connection_are_removed_unless_kept() -> Fallible<()> {
    let mut engine = showcase()?;
    let gnd = net(&engine, "GND")?;
    // A corner of the top layer away from every ground object.
    let mut s = spec(Some(gnd), CopperLayer::Top, rect(40.0, 24.0, 44.0, 28.0));
    let id = add(&mut engine, s.clone())?;
    refill(&mut engine)?;
    let p = engine.project();
    let c = fill(p, id)?.computed.clone().ok_or("not filled")?;
    assert!(c.regions.is_empty() && c.removed_islands == 1, "{c:?}");
    assert!(
        layout::checks(p, &Default::default())
            .iter()
            .any(|f| f.code == "fill.empty")
    );
    // Kept on request, and then reported.
    s.settings.islands = IslandRemoval::Never;
    let kept = add(&mut engine, s)?;
    refill(&mut engine)?;
    let p = engine.project();
    assert_eq!(
        fill(p, kept)?.computed.as_ref().map(|c| c.regions.len()),
        Some(1)
    );
    assert!(
        layout::checks(p, &Default::default())
            .iter()
            .any(|f| f.code == "fill.island_unconnected"
                && f.objects.contains(&ObjectRef::Fill { id: kept }))
    );
    // A fill with no net keeps its islands.
    let none = add(
        &mut engine,
        spec(None, CopperLayer::Top, rect(40.0, 0.0, 44.0, 3.0)),
    )?;
    refill(&mut engine)?;
    assert!(
        !fill(engine.project(), none)?
            .computed
            .as_ref()
            .ok_or("not filled")?
            .regions
            .is_empty()
    );
    Ok(())
}

#[test]
fn copper_narrower_than_the_minimum_width_is_removed() -> Fallible<()> {
    let mut engine = showcase()?;
    let gnd = net(&engine, "GND")?;
    // A dumbbell: two pads of copper joined by a 0.15 mm neck.
    let outline = Outline {
        start: pt([36.0, 22.0]),
        segments: vec![
            Segment::Line {
                to: pt([38.0, 22.0]),
            },
            Segment::Line {
                to: pt([38.0, 24.0]),
            },
            Segment::Line {
                to: pt([40.0, 24.0]),
            },
            Segment::Line {
                to: pt([40.0, 22.0]),
            },
            Segment::Line {
                to: pt([42.0, 22.0]),
            },
            Segment::Line {
                to: pt([42.0, 24.15]),
            },
            Segment::Line {
                to: pt([36.0, 24.15]),
            },
            Segment::Line {
                to: pt([36.0, 22.0]),
            },
        ],
    };
    let mut s = spec(Some(gnd), CopperLayer::Top, outline);
    s.settings.islands = IslandRemoval::Never;
    s.settings.width_min_nm = Some(nm(0.1));
    let id = add(&mut engine, s.clone())?;
    refill(&mut engine)?;
    let thin = fill(engine.project(), id)?.clone();
    assert_eq!(thin.computed.as_ref().map(|c| c.regions.len()), Some(1));
    // A minimum width above the neck splits it into two islands.
    let mut wide = thin.clone();
    wide.settings.width_min_nm = Some(nm(0.3));
    let _ = s;
    edit(&mut engine, wide)?;
    let c = fill(engine.project(), id)?
        .computed
        .clone()
        .ok_or("not filled")?;
    assert_eq!(c.regions.len(), 2, "{:?}", c.regions.len());
    Ok(())
}

#[test]
fn keepouts_clear_fill_copper_and_flag_tracks() -> Fallible<()> {
    let mut engine = showcase()?;
    let gnd = net(&engine, "GND")?;
    let id = add(
        &mut engine,
        spec(Some(gnd), CopperLayer::Bottom, rect(0.0, 0.0, 44.0, 28.0)),
    )?;
    let Outcome::KeepoutAdded { keepout } = engine.apply(
        engine.revision(),
        Operation::Fill(FillCommand::AddKeepout {
            keepout: Box::new(KeepoutSpec {
                name: "Antenna".into(),
                outline: rect(38.0, 20.0, 44.0, 28.0),
                layers: KeepoutLayers::Only(vec![CopperLayer::Bottom]),
                forbid: KeepoutRules::default(),
            }),
        }),
    )?
    else {
        return Err("no keepout".into());
    };
    refill(&mut engine)?;
    let p = engine.project();
    assert!(!inside(fill(p, id)?, [41.0, 24.0]));
    assert!(inside(fill(p, id)?, [41.0, 18.0]) || inside(fill(p, id)?, [3.0, 26.0]));
    // A track through the keepout on its layer is a finding.
    let mut q = p.clone();
    let track = q.allocate()?;
    q.tracks.push(crate::model::Track {
        id: track,
        net: gnd,
        start: pt([37.0, 25.0]),
        end: pt([43.0, 25.0]),
        width_nm: nm(0.3),
        layer: CopperLayer::Bottom,
        arc: None,
        teardrop: None,
        locked: false,
    });
    let findings = layout::checks(&q, &Default::default());
    assert!(
        findings.iter().any(|f| f.code == "keepout.track"
            && f.objects.contains(&ObjectRef::Keepout { id: keepout }))
    );
    // The new track makes the fill stale, and stale copper is measured.
    assert!(findings.iter().any(|f| f.code == "fill.stale"));
    Ok(())
}

#[test]
fn stale_copper_is_checked_for_clearance() -> Fallible<()> {
    let (engine, id, _) = showcase_with(CopperLayer::Bottom)?;
    let mut p = engine.project().clone();
    let vcc = p
        .nets
        .iter()
        .find(|n| n.name == "VCC")
        .map(|n| n.id)
        .ok_or("vcc")?;
    let t = p.allocate()?;
    p.tracks.push(crate::model::Track {
        id: t,
        net: vcc,
        start: pt([40.0, 25.0]),
        end: pt([42.0, 25.0]),
        width_nm: nm(0.3),
        layer: CopperLayer::Bottom,
        arc: None,
        teardrop: None,
        locked: false,
    });
    assert!(super::is_stale(&p, fill(&p, id)?));
    let findings = layout::checks(&p, &Default::default());
    assert!(
        findings
            .iter()
            .any(|f| f.code == "fill.overlap" && f.objects.contains(&ObjectRef::Track { id: t })),
        "{findings:#?}"
    );
    Ok(())
}

/// A hole drilled through stale fill copper is reported: the header's
/// ground pin, joined to the GND fill, made a 3 mm unplated hole (wider
/// than its land and relief) without a refill. Its copper is gone, so only
/// the hole can say so.
#[test]
fn a_hole_through_stale_copper_is_reported() -> Fallible<()> {
    let (engine, id, gnd) = showcase_with(CopperLayer::Bottom)?;
    let mut p = engine.project().clone();
    let header = placed_pads(&p)
        .into_iter()
        .find(|pad| pad.net == Some(gnd) && pad.pad.kind == crate::library::PadKind::PlatedThrough)
        .ok_or("no through-hole ground pin")?;
    let object = ObjectRef::Pad {
        instance: header.instance,
        pad: header.pad.id,
    };
    let hits = |p: &Project| {
        layout::checks(p, &Default::default())
            .iter()
            .filter(|f| f.code == "fill.clearance" && f.objects.contains(&object))
            .count()
    };
    // Stale for an unrelated reason, the plated pin is still joined.
    let t = p.allocate()?;
    p.tracks.push(crate::model::Track {
        id: t,
        net: gnd,
        start: pt([1.0, 1.0]),
        end: pt([2.0, 1.0]),
        width_nm: nm(0.3),
        layer: CopperLayer::Bottom,
        arc: None,
        teardrop: None,
        locked: false,
    });
    assert!(super::is_stale(&p, fill(&p, id)?));
    assert_eq!(hits(&p), 0);
    for footprint in &mut p.library.footprints {
        for pad in &mut footprint.definition.pads {
            if pad.id == header.pad.id && pad.kind == crate::library::PadKind::PlatedThrough {
                pad.kind = crate::library::PadKind::NonPlatedHole;
                if let Some(hole) = &mut pad.hole {
                    hole.plated = false;
                    hole.shape = crate::library::HoleShape::Round {
                        diameter_nm: crate::tests::support::nm(3.0),
                    };
                }
            }
        }
    }
    assert_eq!(hits(&p), 1);
    Ok(())
}

#[test]
fn hatched_fills_keep_a_border_and_grid() -> Fallible<()> {
    let mut engine = showcase()?;
    let gnd = net(&engine, "GND")?;
    let solid = add(
        &mut engine,
        spec(Some(gnd), CopperLayer::Bottom, rect(0.0, 0.0, 44.0, 28.0)),
    )?;
    refill(&mut engine)?;
    let area = |f: &Fill| -> f64 {
        f.computed
            .iter()
            .flat_map(|c| &c.regions)
            .map(|r| {
                let mut region = vec![r.outer_mm()];
                region.extend(r.holes_mm());
                super::geom::region_area(&region)
            })
            .sum()
    };
    let full = area(fill(engine.project(), solid)?);
    let mut hatched = fill(engine.project(), solid)?.clone();
    hatched.settings.hatch = Some(Hatch {
        width_nm: nm(0.3),
        gap_nm: nm(0.7),
        angle_mdeg: deg_a(45.0),
    });
    edit(&mut engine, hatched)?;
    let h = area(fill(engine.project(), solid)?);
    assert!(h < full * 0.8 && h > full * 0.3, "{h} of {full}");
    assert_clear(engine.project(), fill(engine.project(), solid)?, |_| 0.2);
    Ok(())
}

/// `p`'s board as a solved sketch of `solved`.
fn with_solved_board(p: &mut Project, solved: crate::model::board::SolvedBoard) {
    use crate::library::footprint_source::{EvaluatorRef, SketchBlob, SolveSummary};
    use crate::model::board::{BoardShape, BoardSketch};
    let evaluator = EvaluatorRef {
        engine: "test".into(),
        rev: "0".into(),
    };
    p.board_shape = BoardShape::Sketch(Box::new(BoardSketch {
        evaluator: evaluator.clone(),
        sketch: SketchBlob("{}".into()),
        parameters: Vec::new(),
        cutouts: Vec::new(),
        holes: Vec::new(),
        edges: Vec::new(),
        next_feature: 3,
        solve: SolveSummary {
            evaluator,
            status: Default::default(),
            dof: 0,
            result_hash: String::new(),
        },
        solved,
        current: true,
        outline_fit_nm: nm(0.01),
        fault: None,
        idle: Vec::new(),
    }));
}

/// A fill computed up to a keepout shares the keepout's edges, and the
/// polygon arithmetic's rounding may leave it a fraction of a nanometre
/// inside along an edge: on a board with rounded corners, however tall, a
/// fresh fill is not reported in the wide keepout at its edge (a module's
/// antenna keep-out) that it was cut by.
#[test]
fn a_fresh_fill_is_never_reported_in_the_keepout_it_was_cut_by() -> Fallible<()> {
    use crate::model::board::SolvedBoard;
    let (engine, id, _) = showcase_with(CopperLayer::Bottom)?;
    let bulge = (std::f64::consts::FRAC_PI_8).tan();
    let (w, r) = (44.0, 1.5);
    let mut bad = Vec::new();
    for k in 0..80 {
        let h = 60.0 + 0.25 * f64::from(k);
        let mut p = engine.project().clone();
        p.board_size = pt([w, h]);
        let mut solved = SolvedBoard::rectangle(p.board_size);
        let arc = |from: Point, to: Point| -> Fallible<Segment> {
            Ok(Segment::Arc(crate::units::ArcNm::from_bulge_mm(
                from, to, bulge,
            )?))
        };
        solved.outer = Outline {
            start: pt([0.0, r]),
            segments: vec![
                arc([0.0, r], [r, 0.0])?,
                Segment::Line {
                    to: pt([w - r, 0.0]),
                },
                arc([w - r, 0.0], [w, r])?,
                Segment::Line { to: pt([w, h - r]) },
                arc([w, h - r], [w - r, h])?,
                Segment::Line { to: pt([r, h]) },
                arc([r, h], [0.0, h - r])?,
                Segment::Line { to: pt([0.0, r]) },
            ],
        };
        with_solved_board(&mut p, solved);
        if let Some(f) = p.fills.iter_mut().find(|f| f.id == id) {
            f.outline = rect(0.0, 0.0, w, h);
        }
        let keepout = p.allocate()?;
        p.keepouts.push(crate::model::Keepout {
            id: keepout,
            name: "Antenna".into(),
            outline: rect(9.0, h - 6.0, 31.0, h),
            layers: KeepoutLayers::Only(vec![CopperLayer::Bottom]),
            forbid: KeepoutRules::default(),
        });
        let copper = super::compute(&p, id)?;
        if let Some(f) = p.fills.iter_mut().find(|f| f.id == id) {
            f.computed = Some(copper);
        }
        if layout::checks(&p, &Default::default())
            .iter()
            .any(|f| f.code == "keepout.fill")
        {
            bad.push(h);
        }
    }
    assert!(bad.is_empty(), "reported on boards this tall, mm: {bad:?}");
    Ok(())
}

#[test]
fn cutouts_mounting_holes_and_edge_clearance_shape_the_fill() -> Fallible<()> {
    use crate::model::board::{
        BoardFeatureId, CutoutKind, SolvedBoard, SolvedCutout, SolvedMountingHole,
    };
    let (engine, id, _) = showcase_with(CopperLayer::Bottom)?;
    let mut p = engine.project().clone();
    let mut solved = SolvedBoard::rectangle(p.board_size);
    solved.cutouts.push(SolvedCutout {
        id: Some(BoardFeatureId(1)),
        kind: CutoutKind::Cutout,
        outline: rect(39.0, 22.0, 42.0, 26.0),
        curves: Vec::new(),
    });
    solved.holes.push(SolvedMountingHole {
        id: BoardFeatureId(2),
        at: pt([3.0, 25.0]),
        drill_nm: nm(3.2),
        plated: false,
        pad_diameter_nm: None,
    });
    with_solved_board(&mut p, solved);
    p.rules.overrides.push(crate::rules::RuleOverride {
        key: RuleKey::Clearance {
            a: CopperObject::Fill,
            b: CopperObject::BoardEdge,
        },
        value: RuleValue::Length(nm(0.5)),
    });
    let c = super::compute(&p, id)?;
    let mut f = fill(&p, id)?.clone();
    f.computed = Some(c);
    // Edge clearance: nothing within 0.5 mm of the outline or the cutout.
    for (a, _) in edges(&f) {
        assert!(a[0] >= 0.5 - 1e-6 && a[1] >= 0.5 - 1e-6);
        assert!(a[0] <= 43.5 + 1e-6 && a[1] <= 27.5 + 1e-6);
        // Distance to the cutout rectangle [39, 42] × [22, 26].
        let dx = (39.0 - a[0]).max(a[0] - 42.0).max(0.0);
        let dy = (22.0 - a[1]).max(a[1] - 26.0).max(0.0);
        assert!(dx.hypot(dy) >= 0.5 - 1e-6, "{a:?}");
    }
    assert!(!inside(&f, [40.5, 24.0]));
    // The mounting hole keeps the hole clearance (0.25 mm by default).
    let gap = gap_to_segment(&f, [3.0, 25.0], [3.0, 25.0]) - 1.6;
    assert!(gap >= 0.25 - 1e-6, "{gap}");
    Ok(())
}

/// A plated hole keeps the plated-hole clearance, an unplated one the
/// unplated-hole clearance (never the via hole's). Under the shipped JLCPCB
/// example a fill clears an unplated mounting hole by 0.2 mm ("NPTH to
/// Track") and the same hole plated by 0.35 mm ("PTH to Track", the
/// recommended value). A fill-to-via-hole override leaves the unplated
/// hole's gap alone; a fill-to-unplated-hole override moves it.
#[test]
fn a_fill_keeps_the_plated_hole_clearance_from_a_plated_hole() -> Fallible<()> {
    use crate::model::board::{BoardFeatureId, SolvedBoard, SolvedMountingHole};
    let (engine, id, _) = showcase_with(CopperLayer::Bottom)?;
    let mut gaps = Vec::new();
    let cases = [
        (false, None),
        (true, None),
        (false, Some(CopperObject::ViaHole)),
        (false, Some(CopperObject::NpthHole)),
    ];
    for (plated, set) in cases {
        let mut p = engine.project().clone();
        crate::rules::apply(
            &mut p.rules,
            RulesCommand::set_profile(crate::rules::fixtures::jlcpcb_example()?, false),
        )?;
        if let Some(b) = set {
            p.rules.overrides.push(crate::rules::RuleOverride {
                key: RuleKey::Clearance {
                    a: CopperObject::Fill,
                    b,
                },
                value: RuleValue::Length(nm(0.5)),
            });
        }
        let mut solved = SolvedBoard::rectangle(p.board_size);
        solved.holes.push(SolvedMountingHole {
            id: BoardFeatureId(2),
            at: pt([3.0, 25.0]),
            drill_nm: nm(3.2),
            plated,
            pad_diameter_nm: None,
        });
        with_solved_board(&mut p, solved);
        let mut f = fill(&p, id)?.clone();
        f.computed = Some(super::compute(&p, id)?);
        gaps.push(gap_to_segment(&f, [3.0, 25.0], [3.0, 25.0]) - 1.6);
    }
    let tolerance = FILL_CHORD_MM + 1e-6;
    let [unplated, plated, via_override, npth_override] = gaps[..] else {
        return Err("four fills".into());
    };
    assert!(
        unplated >= 0.2 - 1e-6 && unplated < 0.28 - tolerance,
        "{unplated}"
    );
    assert!(plated >= 0.35 - 1e-6, "{plated}");
    assert!((via_override - unplated).abs() < 1e-9, "{via_override}");
    assert!(npth_override >= 0.5 - 1e-6, "{npth_override}");
    Ok(())
}

/// Under each test profile and the shipped example, a whole-board fill
/// stays that profile's edge clearance inside the rectangle. Under the first default
/// (0) the same fill reached the edge and the production check passed.
#[test]
fn the_fill_keeps_the_profile_edge() -> Fallible<()> {
    use crate::rules::fixtures;
    for profile in [
        fixtures::prototype()?,
        fixtures::fine()?,
        fixtures::jlcpcb_example()?,
    ] {
        let edge = profile
            .rules()
            .copper
            .clearance
            .get(CopperObject::Fill, CopperObject::BoardEdge);
        assert!(edge > 0.0, "{}", profile.id);
        let (engine, id, _) = showcase_with(CopperLayer::Bottom)?;
        let mut p = engine.project().clone();
        let [w, h] = p.board_size_mm();
        crate::rules::apply(
            &mut p.rules,
            crate::rules::RulesCommand::set_profile(profile.clone(), false),
        )?;
        let c = super::compute(&p, id)?;
        let mut f = fill(&p, id)?.clone();
        f.computed = Some(c);
        assert!(!edges(&f).is_empty(), "{}", profile.id);
        for (a, _) in edges(&f) {
            let gap = a[0].min(a[1]).min(w - a[0]).min(h - a[1]);
            assert!(gap >= edge - 1e-6, "{}: {a:?} is {gap}", profile.id);
        }
    }
    Ok(())
}

#[test]
fn the_cache_key_ignores_edits_out_of_reach() -> Fallible<()> {
    let mut engine = showcase()?;
    let gnd = net(&engine, "GND")?;
    let id = add(
        &mut engine,
        spec(Some(gnd), CopperLayer::Top, rect(30.0, 20.0, 44.0, 28.0)),
    )?;
    refill(&mut engine)?;
    let p = engine.project();
    let key = inputs_key(p, id)?;
    let mut q = p.clone();
    // A track far away on the same layer, and one under the fill on
    // another layer: the key holds.
    let far = q.allocate()?;
    q.tracks.push(crate::model::Track {
        id: far,
        net: gnd,
        start: pt([1.0, 1.0]),
        end: pt([3.0, 1.0]),
        width_nm: nm(0.3),
        layer: CopperLayer::Top,
        arc: None,
        teardrop: None,
        locked: false,
    });
    let under = q.allocate()?;
    q.tracks.push(crate::model::Track {
        id: under,
        net: gnd,
        start: pt([35.0, 25.0]),
        end: pt([40.0, 25.0]),
        width_nm: nm(0.3),
        layer: CopperLayer::Bottom,
        arc: None,
        teardrop: None,
        locked: false,
    });
    assert_eq!(inputs_key(&q, id)?, key);
    assert!(!super::is_stale(&q, fill(&q, id)?));
    // One inside it on its layer changes it.
    if let Some(t) = q.tracks.iter_mut().find(|t| t.id == under) {
        t.layer = CopperLayer::Top;
    }
    assert_ne!(inputs_key(&q, id)?, key);
    Ok(())
}

#[test]
fn store_commits_only_current_copper_and_refill_is_one_undo_step() -> Fallible<()> {
    let mut engine = showcase()?;
    let gnd = net(&engine, "GND")?;
    let id = add(
        &mut engine,
        spec(Some(gnd), CopperLayer::Bottom, rect(0.0, 0.0, 44.0, 28.0)),
    )?;
    let copper = super::compute(engine.project(), id)?;
    // Stale copper is refused and leaves the document.
    let mut stale = copper.clone();
    stale.key = "0000000000000000".into();
    let rev = engine.revision();
    assert!(
        engine
            .apply(
                rev,
                Operation::Fill(FillCommand::Store {
                    fill: id,
                    copper: Box::new(stale),
                }),
            )
            .is_err()
    );
    assert_eq!(engine.revision(), rev);
    engine.apply(
        rev,
        Operation::Fill(FillCommand::Store {
            fill: id,
            copper: Box::new(copper.clone()),
        }),
    )?;
    assert_eq!(fill(engine.project(), id)?.computed.as_ref(), Some(&copper));
    engine.undo()?;
    assert!(fill(engine.project(), id)?.computed.is_none());
    // fill.status reports staleness.
    let QueryResult::FillStatus(status) = engine.query(Query::FillStatus {})? else {
        return Err("status".into());
    };
    assert!(status.iter().all(|s| s.stale));
    // A host computes off-thread and stores derived copper without an
    // undo step.
    let mut cache = FillCache::default();
    let results = compute_stale(engine.project(), &mut cache)?;
    assert_eq!(results.len(), 1);
    assert_eq!(cache.len(), 1);
    let undo_before = engine.can_undo();
    let stored = engine.store_fills(engine.revision(), results)?;
    assert_eq!(stored, 1);
    assert_eq!(engine.can_undo(), undo_before);
    assert!(compute_stale(engine.project(), &mut cache)?.is_empty());
    Ok(())
}

#[test]
fn computed_copper_is_not_saved_and_refills_to_the_same_copper() -> Fallible<()> {
    let (engine, id, _) = showcase_with(CopperLayer::Bottom)?;
    let text = serde_json::to_string(&engine.to_file())?;
    assert!(!text.contains("\"computed\""));
    let file: format::EditorFile = serde_json::from_str(&text)?;
    let mut loaded = Engine::from_file(file)?;
    let f = fill(loaded.project(), id)?;
    assert!(f.computed.is_none() && super::is_stale(loaded.project(), f));
    // Refilling with unchanged inputs gives exactly the copper that was
    // there, and nothing is stale after it.
    assert_eq!(loaded.refill_stale()?, engine.project().fills.len());
    assert_eq!(fill(loaded.project(), id)?, fill(engine.project(), id)?);
    let mut cache = FillCache::default();
    assert!(compute_stale(loaded.project(), &mut cache)?.is_empty());
    assert_eq!(loaded.refill_stale()?, 0);
    Ok(())
}

/// A GND surface pad on the showcase's top layer, its centre and the fill
/// strip over it: tall enough to cover the pad, too thin for a via's four
/// spokes.
struct PadStrip {
    engine: Engine,
    gnd: Id,
    in_pad: Id,
    beside: Id,
    strip: Outline,
}

fn via_at(engine: &mut Engine, net: Id, at: Point) -> Fallible<Id> {
    match engine.apply(
        engine.revision(),
        Operation::Layout(layout::LayoutCommand::AddVia {
            via: layout::ViaRequest::fixture(net, at),
        }),
    )? {
        Outcome::ViaAdded { via } => Ok(via),
        other => Err(format!("{other:?}").into()),
    }
}

fn pad_strip() -> Fallible<PadStrip> {
    let mut engine = showcase()?;
    let gnd = net(&engine, "GND")?;
    // The widest room comes from a blank part of the board: a surface pad
    // placed there by hand would need a new footprint, so use a real one
    // and put the second via along the strip, outside the pad.
    let pad = placed_pads(engine.project())
        .into_iter()
        .find(|p| {
            p.net == Some(gnd)
                && p.pad.kind == crate::library::PadKind::Smd
                && CopperLayer::from(p.layer) == CopperLayer::Top
        })
        .ok_or("no GND surface pad")?;
    let center = pad.pad_transform().apply([0.0, 0.0]);
    let ring = pad.outline().flatten(FILL_CHORD_MM);
    let xs = ring.iter().map(|p| p[0]);
    let right = xs.clone().fold(f64::NEG_INFINITY, f64::max);
    let beside_at = [right + 1.0, center[1]];
    let in_pad = via_at(&mut engine, gnd, center)?;
    let beside = via_at(&mut engine, gnd, beside_at)?;
    let strip = rect(
        center[0] - 2.0,
        center[1] - 0.4,
        beside_at[0] + 2.0,
        center[1] + 0.4,
    );
    Ok(PadStrip {
        engine,
        gnd,
        in_pad,
        beside,
        strip,
    })
}

/// The strip fill on `layer` with the given connections: its vias thermal
/// with four spokes unless told otherwise.
fn strip_fill(
    fixture: &mut PadStrip,
    layer: CopperLayer,
    connections: PadConnections,
) -> Fallible<Id> {
    let mut s = spec(Some(fixture.gnd), layer, fixture.strip.clone());
    s.settings.connections = connections;
    s.settings.thermal = Some(STRIP_RELIEF);
    s.settings.width_min_nm = Some(nm(0.1));
    let id = add(&mut fixture.engine, s)?;
    refill(&mut fixture.engine)?;
    Ok(id)
}

/// Whether the copper graph joins via `via` to fill `fill_id`.
fn via_joined(project: &Project, fill_id: Id, via: Id) -> bool {
    joined_to(project, fill_id).contains(&ObjectRef::Via { id: via })
}

/// The strip fills' relief: four 0.3 mm spokes across a 0.25 mm gap.
const STRIP_RELIEF: crate::rules::ThermalRelief = crate::rules::ThermalRelief {
    spoke_width_nm: crate::units::Nm::const_new(300_000),
    spoke_count: 4,
    gap_nm: crate::units::Nm::const_new(250_000),
    angle_mdeg: crate::units::Angle::ZERO,
};

/// The other half of gap 17: a fill can join vias solidly. It leaves no
/// relief to starve, and the vias still join the fill's copper.
#[test]
fn a_fill_can_join_its_vias_solidly() -> Fallible<()> {
    let mut f = pad_strip()?;
    let id = strip_fill(
        &mut f,
        CopperLayer::Top,
        PadConnections {
            smd: Some(PadConnection::Thermal),
            through_hole: None,
            via: Some(PadConnection::Solid),
        },
    )?;
    let p = f.engine.project();
    for via in [f.in_pad, f.beside] {
        assert!(via_joined(p, id, via), "via {via} joins the copper");
    }
    // Solid copper runs up to the via's drill: 0.05 mm off its barrel is
    // copper on the 0.6 mm pad's ring, where a thermal would have a gap.
    let v = p.via(f.beside).ok_or("via")?;
    let vp = v.position_mm();
    let copper_at = [vp[0], vp[1] + v.drill_mm() / 2.0 + 0.05];
    assert!(inside(fill(p, id)?, copper_at));

    // Per fill: another fill's vias keep their thermals.
    let mut other = pad_strip()?;
    strip_fill(
        &mut other,
        CopperLayer::Top,
        PadConnections {
            smd: Some(PadConnection::Thermal),
            through_hole: None,
            via: Some(PadConnection::Thermal),
        },
    )?;
    let beside = other.beside;
    let other_id = other.engine.project().fills.last().ok_or("fill")?.id;
    let p = other.engine.project();
    let v = p.via(beside).ok_or("via")?;
    assert!(via_joined(p, other_id, beside));
    // A thermal relief: copper only along its spokes. The strip is 0.8 mm
    // tall, so only the two spokes along it reach copper.
    assert_eq!(
        via_relief(fill(p, other_id)?, v, STRIP_RELIEF),
        (2, true),
        "a thermal relief with its spokes along the strip"
    );
    Ok(())
}

/// The least gap from a fill's copper to tracks of the nets `pick` accepts.
fn track_gap(project: &Project, f: &Fill, pick: impl Fn(Id) -> bool) -> f64 {
    project
        .tracks
        .iter()
        .filter(|t| t.layer == f.layer && pick(t.net))
        .map(|t| gap_to_segment(f, t.start_mm(), t.end_mm()) - t.width_mm() / 2.0)
        .fold(f64::INFINITY, f64::min)
}

/// Gap 13 of the E2E log: a class's clearance to fills moves the pour away
/// from that class's copper, and leaves other nets and the class's tracks
/// and pads to their own clearances.
#[test]
fn a_class_fill_clearance_moves_the_pour_and_nothing_else() -> Fallible<()> {
    let (mut engine, id, gnd) = showcase_with(CopperLayer::Bottom)?;
    let project = engine.project();
    let chosen = project
        .tracks
        .iter()
        .find(|t| t.layer == CopperLayer::Bottom && t.net != gnd)
        .map(|t| t.net)
        .ok_or("no bottom track")?;
    let f = fill(project, id)?;
    let others_before = track_gap(project, f, |n| n != gnd && n != chosen);
    let tolerance = 0.03;
    assert!((track_gap(project, f, |n| n == chosen) - 0.2).abs() < tolerance);

    let class = match engine.apply(
        engine.revision(),
        Operation::Rules(RulesCommand::AddNetClass {
            class: NetClassSpec {
                name: "USB".into(),
                fill_clearance_nm: Some(nm(0.5)),
                ..Default::default()
            },
        }),
    )? {
        Outcome::NetClassAdded { class } => class,
        other => return Err(format!("{other:?}").into()),
    };
    engine.apply(
        engine.revision(),
        Operation::Rules(RulesCommand::AssignNets {
            nets: vec![chosen],
            class: Some(class),
        }),
    )?;
    refill(&mut engine)?;
    let project = engine.project();
    let f = fill(project, id)?;
    let gap = track_gap(project, f, |n| n == chosen);
    assert!(gap >= 0.5 - 1e-6, "{gap}");
    assert!(gap < 0.5 + tolerance, "{gap}");
    let others = track_gap(project, f, |n| n != gnd && n != chosen);
    assert!(
        (others - others_before).abs() < tolerance,
        "other nets keep their gap: {others} against {others_before}"
    );
    Ok(())
}

/// 10,000 through vias under a whole-board plane: the measured time of
/// one full fill is printed; the bound is generous for debug builds.
#[test]
fn a_large_board_fills_in_seconds() -> Fallible<()> {
    let mut project = showcase()?.project().clone();
    let gnd = project
        .nets
        .iter()
        .find(|n| n.name == "GND")
        .map(|n| n.id)
        .ok_or("gnd")?;
    let vcc = project
        .nets
        .iter()
        .find(|n| n.name == "VCC")
        .map(|n| n.id)
        .ok_or("vcc")?;
    project.board_size = pt([200.0, 200.0]);
    project.placements.clear();
    project.tracks.clear();
    project.vias.clear();
    for i in 0..100 {
        for j in 0..100 {
            let id = project.allocate()?;
            project.vias.push(crate::model::Via {
                id,
                net: if (i + j) % 2 == 0 { gnd } else { vcc },
                position: pt([1.0 + 1.98 * f64::from(i), 1.0 + 1.98 * f64::from(j)]),
                drill_nm: nm(0.3),
                diameter_nm: nm(0.6),
                span: crate::model::ViaSpan::Through,
                tenting: crate::model::ViaTenting::Both,
                fill: Default::default(),
                backdrill: None,
                locked: false,
            });
        }
    }
    let id = project.allocate()?;
    project.fills.push(Fill::from_spec(
        id,
        spec(Some(gnd), CopperLayer::Bottom, rect(0.0, 0.0, 200.0, 200.0)),
    ));
    let start = std::time::Instant::now();
    let copper = super::compute(&project, id)?;
    let full = start.elapsed();
    if let Some(f) = project.fills.iter_mut().find(|f| f.id == id) {
        f.computed = Some(copper.clone());
    }
    let joined = joined_to(&project, id)
        .iter()
        .filter(|o| matches!(o, ObjectRef::Via { .. }))
        .count();
    assert_eq!(joined, 5000);
    // Inputs keys of every fill are cheap enough to compute per revision.
    let start = std::time::Instant::now();
    let _ = inputs_key(&project, id)?;
    let key = start.elapsed();
    println!(
        "10k vias: fill {full:?}, key {key:?}, {} regions",
        copper.regions.len()
    );
    assert!(full.as_secs_f64() < 30.0, "{full:?}");
    Ok(())
}

/// `fill.store_all` commits a host's off-thread refill of several fills as
/// one undo step, and refuses the whole batch (storing nothing) when one
/// fill's copper is stale or a fill is gone.
#[test]
fn store_all_is_one_atomic_undo_step() -> Fallible<()> {
    use super::StoredFill;
    let mut engine = showcase()?;
    let gnd = net(&engine, "GND")?;
    let a = add(
        &mut engine,
        spec(Some(gnd), CopperLayer::Bottom, rect(0.0, 0.0, 44.0, 28.0)),
    )?;
    let b = add(
        &mut engine,
        spec(Some(gnd), CopperLayer::Inner(1), rect(0.0, 0.0, 44.0, 28.0)),
    )?;
    let fresh = super::refill(engine.project(), RefillTarget::All)?;
    let batch = |copper: &[(Id, crate::model::fill::FilledCopper)]| {
        Operation::Fill(FillCommand::StoreAll {
            fills: copper
                .iter()
                .map(|(fill, copper)| StoredFill {
                    fill: *fill,
                    copper: copper.clone(),
                })
                .collect(),
        })
    };
    let rev = engine.revision();
    let before = engine.to_file();
    let mut stale = fresh.clone();
    if let Some((_, c)) = stale.last_mut() {
        c.key = "0000000000000000".into();
    }
    assert!(engine.apply(rev, batch(&stale)).is_err());
    let mut gone = fresh.clone();
    gone.push((9999, fresh[0].1.clone()));
    assert!(engine.apply(rev, batch(&gone)).is_err());
    assert_eq!(engine.revision(), rev);
    assert_eq!(engine.to_file(), before);
    engine.apply(rev, batch(&fresh))?;
    for id in [a, b] {
        assert!(!super::is_stale(
            engine.project(),
            fill(engine.project(), id)?
        ));
    }
    engine.undo()?;
    assert_eq!(engine.to_file(), before);
    Ok(())
}

/// `fill.set_pad_override` on `instance` (the whole part, or one pad), then
/// a refill.
fn set_override(
    engine: &mut Engine,
    instance: Id,
    pad: Option<crate::ids::PadId>,
    settings: crate::model::fill::PadFillOverride,
) -> Fallible<()> {
    engine.apply(
        engine.revision(),
        Operation::Fill(FillCommand::SetPadOverride {
            instance,
            pad,
            settings,
        }),
    )?;
    refill(engine)
}

#[test]
fn part_and_pad_overrides_change_how_the_fill_joins_a_pad() -> Fallible<()> {
    use crate::model::fill::PadFillOverride;
    let (mut engine, id, gnd) = showcase_with(CopperLayer::Bottom)?;
    let pick = |p: &Project| {
        placed_pads(p).into_iter().find(|pad| {
            pad.net == Some(gnd) && pad.pad.kind == crate::library::PadKind::PlatedThrough
        })
    };
    let header = pick(engine.project()).ok_or("no through-hole ground pin")?;
    let (instance, pad) = (header.instance, header.pad.id);
    let t = engine.project().rules.effective().fill.thermal;
    let frame = header.pad_transform();
    let centre = frame.apply([0.0, 0.0]);
    let outline = header.outline().flatten(0.001);
    let reach = header.pad.shape.extent();
    let edge = |deg: f64| {
        let (s, c) = deg.to_radians().sin_cos();
        let mut d = 0.0;
        while d < reach[0].hypot(reach[1])
            && crate::geometry::polygon_contains(&outline, [centre[0] + c * d, centre[1] + s * d])
        {
            d += 0.001;
        }
        d
    };
    let between = frame.rotation_deg + t.angle_deg() + 180.0 / f64::from(t.spoke_count);
    let copper_at = |engine: &Engine, deg: f64, out: f64| -> Fallible<bool> {
        Ok(copper_towards(
            fill(engine.project(), id)?,
            centre,
            edge(deg) + out,
            deg,
        ))
    };
    // The fill's thermal relief: no copper between the spokes.
    assert!(!copper_at(&engine, between, t.gap_mm() / 2.0)?);
    let key = inputs_key(engine.project(), id)?;

    // The part's override: solid. Copper now meets the pad between spokes,
    // and the fill's copper went stale with the override.
    let solid = PadFillOverride {
        connection: Some(PadConnection::Solid),
        ..Default::default()
    };
    engine.apply(
        engine.revision(),
        Operation::Fill(FillCommand::SetPadOverride {
            instance,
            pad: None,
            settings: solid,
        }),
    )?;
    assert_ne!(inputs_key(engine.project(), id)?, key);
    refill(&mut engine)?;
    assert!(copper_at(&engine, between, t.gap_mm() / 2.0)?);
    assert!(joined_to(engine.project(), id).contains(&ObjectRef::Pad { instance, pad }));

    // The pad's own override wins: not joined, cleared at the clearance it
    // names (above the rule's).
    let none = PadFillOverride {
        connection: Some(PadConnection::None),
        clearance_nm: Some(crate::units::Nm::from_mm_f64_rounded(0.6)?),
        ..Default::default()
    };
    set_override(&mut engine, instance, Some(pad), none)?;
    assert!(!joined_to(engine.project(), id).contains(&ObjectRef::Pad { instance, pad }));
    for k in 0..16 {
        let deg = 22.5 * f64::from(k);
        assert!(!copper_at(&engine, deg, 0.55)?, "copper at {deg}°");
    }

    // Thermal again, with the spokes turned 45° and widened: copper where
    // the turned spokes run, none along the fill's own spoke directions.
    let turned = PadFillOverride {
        connection: Some(PadConnection::Thermal),
        spoke_angle_mdeg: Some(crate::units::Angle::from_degrees_f64_rounded(
            t.angle_deg() + 45.0,
        )?),
        spoke_width_nm: Some(crate::units::Nm::from_mm_f64_rounded(
            t.spoke_width_mm() * 1.5,
        )?),
        ..Default::default()
    };
    set_override(&mut engine, instance, Some(pad), turned)?;
    assert!(joined_to(engine.project(), id).contains(&ObjectRef::Pad { instance, pad }));
    let spoke = frame.rotation_deg + t.angle_deg() + 45.0;
    assert!(copper_at(&engine, spoke, t.gap_mm() / 2.0)?);
    assert!(!copper_at(&engine, spoke + 45.0, t.gap_mm() / 2.0)?);

    // Empty settings remove the override; out-of-bounds ones are refused.
    let bad = PadFillOverride {
        spoke_width_nm: Some(crate::units::Nm::ZERO),
        ..Default::default()
    };
    assert!(
        engine
            .apply(
                engine.revision(),
                Operation::Fill(FillCommand::SetPadOverride {
                    instance,
                    pad: Some(pad),
                    settings: bad,
                }),
            )
            .is_err()
    );
    set_override(&mut engine, instance, Some(pad), PadFillOverride::default())?;
    set_override(&mut engine, instance, None, PadFillOverride::default())?;
    let placement = engine
        .project()
        .placements
        .iter()
        .find(|p| p.instance == instance)
        .ok_or("no placement")?;
    assert!(placement.fill_override.is_empty() && placement.pad_fill_overrides.is_empty());
    assert!(!copper_at(&engine, between, t.gap_mm() / 2.0)?);
    Ok(())
}

/// A spoke must cross its relief gap to copper of the net. The fill's
/// edge runs just past the via's relief on the left and right, so the
/// copper there is too narrow to keep and those spokes would end in
/// nothing: they are removed. Up and down the fill goes on, and those
/// spokes stay.
#[test]
fn a_spoke_that_reaches_no_copper_is_removed() -> Fallible<()> {
    let mut f = pad_strip()?;
    let v = f.engine.project().via(f.beside).ok_or("via")?.clone();
    let ring = v.diameter_mm() / 2.0 + STRIP_RELIEF.gap_mm();
    let edge = ring + 0.05;
    let [x, y] = v.position_mm();
    let mut s = spec(
        Some(f.gnd),
        CopperLayer::Top,
        rect(x - edge, y - 3.0, x + edge, y + 3.0),
    );
    s.settings.connections = PadConnections {
        smd: Some(PadConnection::Thermal),
        through_hole: None,
        via: Some(PadConnection::Thermal),
    };
    s.settings.thermal = Some(STRIP_RELIEF);
    s.settings.width_min_nm = Some(nm(0.25));
    let id = add(&mut f.engine, s)?;
    refill(&mut f.engine)?;
    let p = f.engine.project();
    let fl = fill(p, id)?;
    let mid = v.diameter_mm() / 2.0 + STRIP_RELIEF.gap_mm() / 2.0;
    for deg in [90.0, 270.0] {
        assert!(
            copper_towards(fl, v.position_mm(), mid, deg),
            "spoke at {deg}°"
        );
    }
    for deg in [0.0, 180.0] {
        assert!(
            !copper_towards(fl, v.position_mm(), mid, deg),
            "no spoke at {deg}°"
        );
        assert!(
            !copper_towards(fl, v.position_mm(), ring + 0.025, deg),
            "no stub at {deg}°"
        );
    }
    assert!(via_joined(p, id, f.beside));
    // The fill records the two removed spokes with the via, and Issues
    // says so once, as information naming the via and the fill.
    let beside = ObjectRef::Via { id: f.beside };
    let removed = &fl.computed.as_ref().ok_or("not filled")?.removed_spokes;
    assert_eq!(
        removed
            .iter()
            .find(|r| r.object == beside)
            .map(|r| r.spokes),
        Some(2),
        "{removed:?}"
    );
    let me = ObjectRef::Fill { id };
    let told: Vec<_> = super::findings(p)
        .into_iter()
        .filter(|f| f.code == "fill.spokes_removed" && f.objects.contains(&beside))
        .collect();
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].objects, vec![beside, me]);
    assert_eq!(
        told[0].message,
        "GND fill on Top: 2 thermal spokes of a via removed; they would end without \
         reaching GND copper"
    );
    Ok(())
}

/// The founder's condition on the spoke rule (15 November 2026): when a
/// fill removes a pad's thermal spokes because they would reach no copper
/// of its net, the person is told. The fill's edge runs just past the
/// GND pad's relief on its left and right; Issues lists one information
/// row naming the pad and the fill, counted with the others and waivable.
/// A fill that removes no spoke records none and says nothing.
#[test]
fn removed_spokes_are_reported_as_information() -> Fallible<()> {
    use crate::issues::{IssueScope, Severity};
    let mut f = pad_strip()?;
    let pad = placed_pads(f.engine.project())
        .into_iter()
        .find(|p| {
            p.net == Some(f.gnd)
                && p.pad.kind == crate::library::PadKind::Smd
                && CopperLayer::from(p.layer) == CopperLayer::Top
        })
        .ok_or("no GND surface pad")?;
    let ring = pad.outline().flatten(FILL_CHORD_MM);
    let (mut x0, mut x1) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut y0, mut y1) = (f64::INFINITY, f64::NEG_INFINITY);
    for q in &ring {
        (x0, x1) = (x0.min(q[0]), x1.max(q[0]));
        (y0, y1) = (y0.min(q[1]), y1.max(q[1]));
    }
    let center = pad.pad_transform().apply([0.0, 0.0]);
    let y = center[1];
    let edge = STRIP_RELIEF.gap_mm() + 0.05;
    let mut s = spec(
        Some(f.gnd),
        CopperLayer::Top,
        rect(x0 - edge, y - 3.0, x1 + edge, y + 3.0),
    );
    s.name = "Pour".into();
    s.settings.connections = PadConnections {
        smd: Some(PadConnection::Thermal),
        through_hole: None,
        via: Some(PadConnection::Solid),
    };
    s.settings.thermal = Some(STRIP_RELIEF);
    s.settings.width_min_nm = Some(nm(0.25));
    let id = add(&mut f.engine, s)?;
    refill(&mut f.engine)?;
    let me = ObjectRef::Pad {
        instance: pad.instance,
        pad: pad.pad.id,
    };
    let p = f.engine.project();
    // The spokes run along the board axes (the pad turns by quarter
    // turns); one is kept where copper lies halfway across its gap.
    let half = [(x1 - x0) / 2.0, (y1 - y0) / 2.0];
    let fl = fill(p, id)?;
    let kept = [0.0, 90.0, 180.0, 270.0]
        .into_iter()
        .zip([half[0], half[1], half[0], half[1]])
        .filter(|(deg, h)| copper_towards(fl, center, h + STRIP_RELIEF.gap_mm() / 2.0, *deg))
        .count();
    // The left and right ones end at the fill's edge.
    assert!(!copper_towards(
        fl,
        center,
        half[0] + STRIP_RELIEF.gap_mm() / 2.0,
        0.0
    ));
    assert!(!copper_towards(
        fl,
        center,
        half[0] + STRIP_RELIEF.gap_mm() / 2.0,
        180.0
    ));
    let lost = 4 - u32::try_from(kept)?;
    let removed = &fl.computed.as_ref().ok_or("not filled")?.removed_spokes;
    assert_eq!(
        removed.iter().find(|r| r.object == me).map(|r| r.spokes),
        Some(lost),
        "{removed:?}"
    );

    let issues = |engine: &Engine| -> Fallible<crate::issues::IssueReport> {
        match engine.query(Query::Issues {
            scope: IssueScope::All,
        })? {
            QueryResult::Issues(report) => Ok(report),
            other => Err(format!("{other:?}").into()),
        }
    };
    let report = issues(&f.engine)?;
    let rows: Vec<_> = report
        .rows
        .iter()
        .filter(|r| r.finding.code == "fill.spokes_removed" && r.finding.objects.contains(&me))
        .collect();
    assert_eq!(rows.len(), 1);
    let row = rows[0];
    let designator = &p.instance(pad.instance).ok_or("instance")?.designator;
    let number = &pad.pad.number;
    assert_eq!(row.severity, Severity::Info);
    assert_eq!(row.group.title, "Thermal spokes removed");
    assert_eq!(
        row.title,
        format!("Fill Pour: {lost} thermal spokes of {designator} pad {number} removed")
    );
    assert_eq!(
        row.finding.message,
        format!(
            "Fill Pour: {lost} thermal spokes of {designator} pad {number} removed; they would end \
             without reaching GND copper"
        )
    );
    assert_eq!(row.finding.objects, vec![me, ObjectRef::Fill { id }]);
    assert!(report.counts.info >= 1);
    // Information never holds back fabrication output.
    assert!(row.blocks().is_none());

    // Waived like any other finding: the row leaves Issues.
    let key = crate::model::production::waiver_key(&row.finding.code, &row.finding.objects);
    let info = report.counts.info;
    f.engine.apply(
        f.engine.revision(),
        Operation::Fabrication(crate::fabrication::preflight::FabricationCommand::Waive {
            keys: vec![key],
            reason: "checked".into(),
            profile: None,
        }),
    )?;
    let after = issues(&f.engine)?;
    assert!(
        !after
            .rows
            .iter()
            .any(|r| r.finding.code == "fill.spokes_removed" && r.finding.objects.contains(&me))
    );
    assert_eq!(after.counts.info, info - 1);

    // Solid pads lose no spokes: nothing recorded, nothing said.
    let mut solid = fill(f.engine.project(), id)?.clone();
    solid.settings.connections.smd = Some(PadConnection::Solid);
    edit(&mut f.engine, solid)?;
    let p = f.engine.project();
    assert!(
        fill(p, id)?
            .computed
            .as_ref()
            .ok_or("not filled")?
            .removed_spokes
            .is_empty()
    );
    assert!(
        !super::findings(p)
            .iter()
            .any(|f| f.code == "fill.spokes_removed")
    );
    Ok(())
}

/// A via's clearance is drawn as a polygon whose chords lie outside the
/// true circle, so the fill keeps the rule and reaches it where a chord
/// touches the circle.
#[test]
fn the_fill_follows_a_via_clearance_to_the_chord_tolerance() -> Fallible<()> {
    let mut f = pad_strip()?;
    let vcc = net(&f.engine, "VCC")?;
    let beside = f.engine.project().via(f.beside).ok_or("via")?.position_mm();
    // The first free place near the strip's via.
    let (at, other) = [[0.0, 2.0], [0.0, -2.0], [2.0, 0.0], [3.0, 0.0], [0.0, 3.0]]
        .into_iter()
        .map(|d| [beside[0] + d[0], beside[1] + d[1]])
        .find_map(|at| via_at(&mut f.engine, vcc, at).ok().map(|id| (at, id)))
        .ok_or("no free place for a via")?;
    let id = add(
        &mut f.engine,
        spec(
            Some(f.gnd),
            CopperLayer::Top,
            rect(at[0] - 2.0, at[1] - 1.5, at[0] + 2.0, at[1] + 1.5),
        ),
    )?;
    refill(&mut f.engine)?;
    let p = f.engine.project();
    let v = p.via(other).ok_or("via")?;
    let fl = fill(p, id)?;
    let vp = v.position_mm();
    let gap = gap_to_segment(fl, vp, vp) - v.diameter_mm() / 2.0;
    let rule = 0.2;
    assert!(gap >= rule - 1e-6, "gap {gap}");
    // The chords touch the true circle at their middles: no margin is
    // added on top of the circumscribed polygon.
    assert!(gap <= rule + FILL_CHORD_MM / 2.0, "gap {gap}");
    Ok(())
}

/// Which of a pad's four spoke directions from `first` (in the pad frame)
/// carry fill copper halfway across the relief gap `gap`, and whether
/// copper lies halfway between two of them.
fn pad_spokes(f: &Fill, pad: &layout::PlacedPad, gap: f64, first: f64) -> (usize, bool) {
    let frame = pad.pad_transform();
    let centre = frame.apply([0.0, 0.0]);
    let outline = pad.outline().flatten(0.001);
    let reach = pad.pad.shape.extent();
    let edge = |deg: f64| {
        let (s, c) = deg.to_radians().sin_cos();
        let mut d = 0.0;
        while d < reach[0].hypot(reach[1])
            && crate::geometry::polygon_contains(&outline, [centre[0] + c * d, centre[1] + s * d])
        {
            d += 0.001;
        }
        d
    };
    let at = |deg: f64| copper_towards(f, centre, edge(deg) + gap / 2.0, deg);
    let spoke = |k: u32| frame.rotation_deg + first + 90.0 * f64::from(k);
    let spokes = (0..4).filter(|k| at(spoke(*k))).count();
    let between = (0..4).any(|k| at(spoke(k) + 45.0));
    (spokes, between)
}

/// The founder's rule of 16 November 2026, as data: with the shipped
/// profiles' split (spokes at 0° on pads that are not round, 45° on round
/// pads and vias), round pads and vias turn their spokes by the round-pad
/// angle and every other pad keeps the plain angle. A fill's own relief
/// states one angle for all its pads, and a pad's override still wins.
#[test]
fn round_pads_and_vias_take_the_round_pad_spoke_angle() -> Fallible<()> {
    use crate::library::PadShape;
    use crate::model::fill::PadFillOverride;
    let (mut engine, id, gnd) = showcase_with(CopperLayer::Top)?;
    for (key, deg) in [
        (RuleKey::ThermalAngle, 0.0),
        (RuleKey::ThermalAngleRound, 45.0),
    ] {
        engine.apply(
            engine.revision(),
            Operation::Rules(RulesCommand::SetOverride {
                key,
                value: RuleValue::Angle(deg_a(deg)),
            }),
        )?;
    }
    refill(&mut engine)?;
    let p = engine.project();
    let rules = p.rules.effective();
    assert_eq!(rules.fill.thermal_angle_round_mdeg, Some(deg_a(45.0)));
    let t = rules.fill.thermal;
    let f = fill(p, id)?;
    let joined = joined_to(p, id);
    let thermal = |pad: &&layout::PlacedPad| {
        pad.net == Some(gnd)
            && pad.on_copper(CopperLayer::Top)
            && joined.contains(&ObjectRef::Pad {
                instance: pad.instance,
                pad: pad.pad.id,
            })
    };
    let pads = placed_pads(p);
    let round = pads
        .iter()
        .filter(thermal)
        .find(|pad| matches!(pad.pad.shape, PadShape::Circle { .. }))
        .ok_or("no round ground pad")?;
    let square = pads
        .iter()
        .filter(thermal)
        .find(|pad| !matches!(pad.pad.shape, PadShape::Circle { .. }))
        .ok_or("no ground pad that is not round")?;
    // The round pad: spokes at 45°, nothing along its axes.
    let (spokes, between) = pad_spokes(f, round, t.gap_mm(), 45.0);
    assert!(spokes >= 1 && !between, "round pad: {spokes} spokes");
    // The pad that is not round: spokes along its axes, nothing at 45°.
    let (spokes, between) = pad_spokes(f, square, t.gap_mm(), 0.0);
    assert!(spokes >= 1 && !between, "other pad: {spokes} spokes");
    // Vias are round: their spokes run at 45°.
    let diagonal = crate::rules::ThermalRelief {
        angle_mdeg: deg_a(45.0),
        ..t
    };
    let gnd_vias: Vec<_> = p.vias.iter().filter(|v| v.net == gnd).cloned().collect();
    let reliefs: Vec<(usize, bool)> = gnd_vias
        .iter()
        .map(|v| via_relief(f, v, diagonal))
        .collect();
    assert!(reliefs.iter().any(|(s, _)| *s == 4), "{reliefs:?}");
    assert!(reliefs.iter().all(|(_, gaps)| *gaps), "{reliefs:?}");
    let (round_instance, round_pad) = (round.instance, round.pad.id);

    // A pad's own override wins: the round pad's spokes along its axes.
    let along = PadFillOverride {
        spoke_angle_mdeg: Some(crate::units::Angle::from_degrees_f64_rounded(0.0)?),
        ..Default::default()
    };
    set_override(&mut engine, round_instance, Some(round_pad), along)?;
    let p = engine.project();
    let round = placed_pads(p)
        .into_iter()
        .find(|pad| pad.instance == round_instance && pad.pad.id == round_pad)
        .ok_or("round pad")?;
    let (spokes, between) = pad_spokes(fill(p, id)?, &round, t.gap_mm(), 0.0);
    assert!(spokes >= 1 && !between, "overridden pad: {spokes} spokes");

    // A fill's own relief states one angle for every pad and via.
    let mut edited = fill(engine.project(), id)?.clone();
    edited.settings.thermal = Some(t);
    edit(&mut engine, edited)?;
    let p = engine.project();
    let f = fill(p, id)?;
    let reliefs: Vec<(usize, bool)> = gnd_vias.iter().map(|v| via_relief(f, v, t)).collect();
    assert!(reliefs.iter().any(|(s, _)| *s == 4), "{reliefs:?}");
    assert!(reliefs.iter().all(|(_, gaps)| *gaps), "{reliefs:?}");
    Ok(())
}

/// Without the round-pad angle (profiles written before it), every pad
/// and via keeps the one spoke angle, as before.
#[test]
fn without_a_round_pad_angle_every_pad_keeps_the_one_spoke_angle() -> Fallible<()> {
    let (engine, id, gnd) = showcase_with(CopperLayer::Bottom)?;
    let p = engine.project();
    let rules = p.rules.effective();
    assert_eq!(rules.fill.thermal_angle_round_mdeg, None);
    assert_eq!(
        RuleKey::ThermalAngleRound.get(&rules),
        RuleValue::Angle(rules.fill.thermal.angle_mdeg)
    );
    let t = rules.fill.thermal;
    let f = fill(p, id)?;
    let reliefs: Vec<(usize, bool)> = p
        .vias
        .iter()
        .filter(|v| v.net == gnd)
        .map(|v| via_relief(f, v, t))
        .collect();
    assert!(reliefs.iter().any(|(s, _)| *s == 4), "{reliefs:?}");
    assert!(reliefs.iter().all(|(_, gaps)| *gaps), "{reliefs:?}");
    Ok(())
}

/// A board without a fab profile has no clearances, so a host computes no
/// copper for its fills and stored copper is refused by name; a profile
/// lets both through (GUI check 1, K9).
#[test]
fn without_a_profile_no_fill_copper_is_computed_or_stored() -> Fallible<()> {
    let mut engine = Engine::profiled()?;
    let id = add(
        &mut engine,
        spec(None, CopperLayer::Top, rect(5.0, 5.0, 20.0, 20.0)),
    )?;
    let mut file = engine.to_file();
    file.project.rules = Default::default();
    let mut engine = Engine::from_file(file)?;
    let mut cache = FillCache::default();
    assert!(compute_stale(engine.project(), &mut cache)?.is_empty());
    assert_eq!(engine.refill_stale()?, 0);
    let copper = super::compute(engine.project(), id)?;
    let stores = [
        FillCommand::Store {
            fill: id,
            copper: Box::new(copper.clone()),
        },
        FillCommand::StoreAll {
            fills: vec![super::StoredFill { fill: id, copper }],
        },
        FillCommand::Refill {
            target: RefillTarget::All,
        },
    ];
    for store in stores {
        let refused = engine
            .apply(engine.revision(), Operation::Fill(store))
            .err()
            .ok_or("stored without a profile")?;
        // The sentence people see leaves the rule code out.
        assert_eq!(refused.rule(), Some("rules.no_fab_profile"), "{refused}");
    }
    assert!(fill(engine.project(), id)?.computed.is_none());
    engine.apply(
        engine.revision(),
        Operation::Rules(RulesCommand::set_profile(
            crate::rules::fixtures::jlcpcb_example()?,
            false,
        )),
    )?;
    assert_eq!(compute_stale(engine.project(), &mut cache)?.len(), 1);
    Ok(())
}

/// GUI check 1, K9: without a fab profile every clearance is 0, so a fill
/// would be poured up to other nets' copper. It is refused with the cause,
/// and one already on such a board is not poured.
#[test]
fn without_a_fab_profile_a_fill_is_refused_and_none_is_poured() -> Fallible<()> {
    let mut engine = showcase()?;
    let gnd = net(&engine, "GND")?;
    let drawn = || spec(Some(gnd), CopperLayer::Bottom, rect(2.0, 2.0, 20.0, 20.0));
    add(&mut engine, drawn())?;
    let copper = compute_stale(engine.project(), &mut FillCache::default())?;
    assert_eq!(copper.len(), 1, "poured with the profile");
    let mut file = engine.to_file();
    file.project.rules.profile = None;
    file.project
        .fills
        .iter_mut()
        .for_each(|f| f.computed = None);
    let mut engine = Engine::from_file(file)?;
    let poured = compute_stale(engine.project(), &mut FillCache::default())?;
    assert!(
        poured.is_empty(),
        "{} fills poured at no clearance",
        poured.len()
    );
    let before = engine.to_file();
    let refused = add(&mut engine, drawn()).err().ok_or("it was accepted")?;
    assert!(refused.to_string().contains("no fab profile"), "{refused}");
    for command in [
        FillCommand::Store {
            fill: copper[0].0,
            copper: Box::new(copper[0].1.clone()),
        },
        FillCommand::StoreAll {
            fills: vec![super::StoredFill {
                fill: copper[0].0,
                copper: copper[0].1.clone(),
            }],
        },
    ] {
        let refused = engine.apply(engine.revision(), Operation::Fill(command));
        let refused = refused.err().ok_or("stored without a profile")?;
        assert!(refused.to_string().contains("no fab profile"), "{refused}");
    }
    assert_eq!(engine.to_file(), before);
    Ok(())
}

/// Copper computed and stored in the background is no one's change: an edit,
/// undo, redo or join prepared before it still runs, with its one undo step;
/// after a real change the old revision is stale as ever.
#[test]
fn a_background_store_makes_no_caller_stale() -> Fallible<()> {
    let mut engine = showcase()?;
    let gnd = net(&engine, "GND")?;
    let drawn = |y: f64| spec(Some(gnd), CopperLayer::Bottom, rect(2.0, y, 20.0, y + 8.0));
    let before_any = engine.revision();
    add(&mut engine, drawn(2.0))?;
    let seen = engine.revision();
    assert_eq!(engine.refill_stale()?, 1);
    assert_eq!(engine.revision(), seen + 1, "stored as its own revision");
    assert_eq!(engine.content_revision(), seen);
    assert!(engine.still_at(seen) && engine.still_at(seen + 1));
    assert!(!engine.still_at(before_any) && !engine.still_at(seen + 2));

    // An edit prepared before the store, and the join with the step before.
    let second = Operation::Fill(FillCommand::Add {
        fill: Box::new(drawn(12.0)),
    });
    engine.apply(seen, second.clone())?;
    assert!(engine.apply(seen, second).is_err(), "a real change since");
    engine.join_last_step(seen)?;
    let joined = engine.revision();
    assert_eq!(engine.refill_stale()?, 1);

    // Undo and redo at the revision from before the store.
    engine.undo_at(joined)?;
    assert!(engine.project().fills.is_empty(), "the joined step, whole");
    let undone = engine.revision();
    engine.redo_at(undone)?;
    assert_eq!(engine.project().fills.len(), 2);
    assert!(engine.undo_at(joined).is_err(), "undone and redone since");
    Ok(())
}

/// A corner that goes into the board is rounded by chords when the board is
/// shrunk by the edge rule: the copper still keeps the whole rule from it.
#[test]
fn the_fill_keeps_the_edge_rule_from_a_corner_that_goes_in() -> Fallible<()> {
    let mut engine = showcase()?;
    let gnd = net(&engine, "GND")?;
    let id = add(
        &mut engine,
        spec(Some(gnd), CopperLayer::Bottom, rect(0.0, 0.0, 44.0, 28.0)),
    )?;
    let mut project = engine.project().clone();
    let mut solved = crate::model::SolvedBoard::rectangle(project.board_size);
    let corners = [[20.0, 26.5], [24.0, 26.5]];
    solved.outer = Outline {
        start: pt([0.0, 0.0]),
        segments: [
            [44.0, 0.0],
            [44.0, 28.0],
            [24.0, 28.0],
            corners[1],
            corners[0],
            [20.0, 28.0],
            [0.0, 28.0],
            [0.0, 0.0],
        ]
        .into_iter()
        .map(|to| Segment::Line { to: pt(to) })
        .collect(),
    };
    with_solved_board(&mut project, solved);
    let copper = super::compute(&project, id)?;
    if let Some(f) = project.fills.iter_mut().find(|f| f.id == id) {
        f.computed = Some(copper);
    }
    let rule = project
        .rules
        .effective()
        .copper
        .clearance
        .get(CopperObject::Fill, CopperObject::BoardEdge);
    let filled = fill(&project, id)?;
    for corner in corners {
        let gap = edges(filled)
            .into_iter()
            .map(|(a, b)| crate::geometry::segment_distance(corner, a, b))
            .fold(f64::INFINITY, f64::min);
        assert!(
            gap >= rule - 1e-6,
            "{gap} mm from {corner:?}, {rule} needed"
        );
        assert!(gap < rule + 0.02, "{gap} mm from {corner:?}");
    }
    let edge = |p: &Project| {
        layout::checks(p, &Default::default())
            .into_iter()
            .filter(|f| f.code == "fill.board_edge")
            .count()
    };
    assert_eq!(edge(&project), 0);
    // Copper stored before that, a few µm short of the rule here and along
    // the straight sides, under a key that is current: told, so it is
    // refilled before any file holds it. Chords are allowed for only where
    // the outline has arcs.
    if let Some(f) = project.fills.iter_mut().find(|f| f.id == id)
        && let Some(copper) = f.computed.as_mut()
    {
        let regions: Vec<super::geom::Region> = copper
            .regions
            .iter()
            .map(|r| std::iter::once(r.outer_mm()).chain(r.holes_mm()).collect())
            .collect();
        copper.regions = super::geom::offset(&regions, 0.008, FILL_CHORD_MM)
            .into_iter()
            .filter_map(super::region_to_filled)
            .collect();
    }
    let stored = project
        .fills
        .iter()
        .find(|f| f.id == id)
        .ok_or("the fill")?;
    assert!(!super::is_stale(&project, stored), "current");
    assert_eq!(edge(&project), 1);
    Ok(())
}

/// GUI run 3 (A21): after pours, Issues named every pad of a split net
/// "unrouted", pads the pour had joined too, while Layout's airwires showed
/// only the connections left. Both read the one copper graph; Issues now
/// names the pads the airwires join, so the two agree. The board here has
/// ground pours on both sides, so the through-hole header pin is in two
/// pours, with thermal spokes and the showcase's stitching vias.
#[test]
fn unrouted_pads_are_the_ones_the_airwires_join() -> Fallible<()> {
    use crate::issues::IssueScope;
    use std::collections::BTreeSet;
    // Pours on both sides over the left part of the board; the bare part
    // at the right keeps some ground copper apart. The first split (from
    // the left) that leaves the ground net in more than one island is used.
    let mut found = None;
    for split in [8.0, 12.0, 16.0, 20.0, 24.0, 28.0, 32.0, 36.0, 40.0] {
        // The ground net's tracks are taken out, so only the pours
        // (and the showcase's stitching vias) join its pads.
        let mut file = showcase()?.to_file();
        let gnd = file
            .project
            .nets
            .iter()
            .find(|n| n.name == "GND")
            .map(|n| n.id)
            .ok_or("no GND")?;
        file.project.tracks.retain(|t| t.net != gnd);
        let mut engine = Engine::from_file(file)?;
        for layer in [CopperLayer::Top, CopperLayer::Bottom] {
            add(
                &mut engine,
                spec(Some(gnd), layer, rect(0.0, 0.0, split, 28.0)),
            )?;
        }
        refill(&mut engine)?;
        let graph = layout::CopperGraph::of(engine.project());
        if graph.airwires().iter().any(|(a, _)| a.net == gnd) {
            found = Some((engine, gnd));
            break;
        }
    }
    let (engine, gnd) = found.ok_or("no split leaves the ground net apart")?;
    let p = engine.project();
    let graph = layout::CopperGraph::of(p);
    let ends: BTreeSet<_> = graph
        .airwires()
        .iter()
        .flat_map(|(a, b)| [(a.instance, a.pad), (b.instance, b.pad)])
        .collect();
    let named: BTreeSet<_> = layout::checks(p, &Default::default())
        .iter()
        .filter(|f| f.code == "board.unrouted")
        .filter_map(|f| {
            f.objects.iter().find_map(|o| match *o {
                ObjectRef::Pad { instance, pad } => Some((instance, pad)),
                _ => None,
            })
        })
        .collect();
    assert_eq!(named, ends, "Issues names exactly the airwires' pads");
    // A ground pad the pour joins and no airwire ends at is not unrouted.
    let gnd_pads: Vec<_> = graph.pads().iter().filter(|p| p.net == gnd).collect();
    let quiet = gnd_pads
        .iter()
        .filter(|p| !named.contains(&(p.instance, p.pad)))
        .count();
    assert!(
        quiet > 0,
        "every ground pad named although the pours join them"
    );
    assert!(
        gnd_pads
            .iter()
            .any(|p| named.contains(&(p.instance, p.pad))),
        "the bare strip keeps a ground pad apart from the pour"
    );
    // The Unrouted connections group is one row per net it counts, and
    // each row counts its own pads.
    let QueryResult::Issues(report) = engine.query(Query::Issues {
        scope: IssueScope::All,
    })?
    else {
        return Err("no report".into());
    };
    let rows: Vec<_> = report
        .rows
        .iter()
        .filter(|r| r.finding.code == "board.unrouted")
        .collect();
    let nets: BTreeSet<_> = graph
        .pads()
        .iter()
        .filter(|p| named.contains(&(p.instance, p.pad)))
        .map(|p| p.net)
        .collect();
    assert_eq!(rows.len(), nets.len());
    for row in rows {
        let pads = 1 + row.also.len();
        assert!(
            row.title.ends_with(&format!("{pads} pads unrouted")) || pads == 1,
            "{}",
            row.title
        );
    }
    Ok(())
}

/// C1: a top-side SMD pad with a plated thermal via connects to a same-net
/// fill on the bottom and inner layers (the fill is not antipadded away from
/// the thermal via, nor dropped as an unconnected island), while another
/// net's fill still keeps the plated-hole clearance.
#[test]
fn smd_thermal_vias_join_same_net_bottom_and_inner_fills() -> Fallible<()> {
    use crate::library::{ApertureId, PadKind, PadVia};
    use crate::model::{Layer, Stackup};
    use crate::units::{Nm, PointNm};
    let mut file = showcase()?.to_file();
    file.project.stackup = Stackup::preset(4)?;
    let gnd = file
        .project
        .nets
        .iter()
        .find(|n| n.name == "GND")
        .map(|n| n.id)
        .ok_or("no GND")?;
    let other_net = file
        .project
        .nets
        .iter()
        .find(|n| n.id != gnd)
        .map(|n| n.id)
        .ok_or("no second net")?;
    file.project.tracks.clear();
    file.project.vias.clear();
    // Pick a top-side SMD pad on GND and give it a 0.3 mm thermal via at its centre.
    let target = placed_pads(&file.project)
        .into_iter()
        .find(|p| p.net == Some(gnd) && p.pad.kind == PadKind::Smd && p.layer == Layer::Top)
        .ok_or("no top SMD pad on GND")?;
    let target_instance = target.instance;
    let target_pad = target.pad.id;
    let centre = target.pad_transform().apply([0.0, 0.0]);
    let inst = file
        .project
        .instance(target_instance)
        .ok_or("no target instance")?;
    let target_fp = crate::instances::resolve(&file.project.library, inst)?
        .physical
        .ok_or("no physical")?
        .footprint
        .id;
    for fp in &mut file.project.library.footprints {
        if fp.id == target_fp
            && let Some(pad) = fp.definition.pads.iter_mut().find(|p| p.id == target_pad)
        {
            pad.vias.push(PadVia {
                id: ApertureId(1),
                at: PointNm::default(),
                drill_nm: Nm::from_mm_f64_rounded(0.3)?,
            });
        }
    }
    // Remove every other placement so only the target part sits in the fills.
    file.project
        .placements
        .retain(|p| p.instance == target_instance);
    let mut engine = Engine::from_file(file)?;
    let box_outline = rect(
        centre[0] - 2.0,
        centre[1] - 2.0,
        centre[0] + 2.0,
        centre[1] + 2.0,
    );
    let mut bottom_spec = spec(Some(gnd), CopperLayer::Bottom, box_outline.clone());
    bottom_spec.settings.islands = IslandRemoval::Unconnected;
    let bottom_id = add(&mut engine, bottom_spec)?;
    let mut inner_spec = spec(Some(gnd), CopperLayer::Inner(1), box_outline.clone());
    inner_spec.settings.islands = IslandRemoval::Unconnected;
    let inner_id = add(&mut engine, inner_spec)?;
    let mut other_spec = spec(Some(other_net), CopperLayer::Inner(2), box_outline);
    other_spec.settings.islands = IslandRemoval::Never;
    let other_id = add(&mut engine, other_spec)?;
    refill(&mut engine)?;

    let p = engine.project();
    let probe = [centre[0] + 0.20, centre[1]];
    let hole_gap = p
        .rules
        .clearance(
            crate::rules::ClearanceSide {
                object: CopperObject::Fill,
                class: None,
            },
            crate::rules::ClearanceSide {
                object: CopperObject::PthHole,
                class: None,
            },
        )
        .value;
    assert!(
        0.20 < 0.15 + hole_gap,
        "probe must sit inside the antipad clearance ({hole_gap} mm)"
    );
    for (label, id) in [("Bottom", bottom_id), ("Inner(1)", inner_id)] {
        let computed = fill(p, id)?
            .computed
            .as_ref()
            .ok_or("same-net fill not computed")?;
        assert!(
            !computed.regions.is_empty(),
            "{label} same-net fill must not be dropped as unconnected"
        );
        let idx = super::geom::RegionIndex::filled(&computed.regions);
        assert!(
            idx.region_at(probe).is_some(),
            "{label} same-net fill copper must reach the thermal via barrel at {probe:?}"
        );
        assert!(
            joined_to(p, id).contains(&ObjectRef::Pad {
                instance: target_instance,
                pad: target_pad,
            }),
            "copper graph must join {label} fill to the SMD pad via its thermal via"
        );
    }
    // Control: another net's fill on Inner(2) must still clear the thermal via.
    let other_computed = fill(p, other_id)?
        .computed
        .as_ref()
        .ok_or("other-net fill not computed")?;
    let other_idx = super::geom::RegionIndex::filled(&other_computed.regions);
    assert!(
        other_idx.region_at(probe).is_none(),
        "different-net fill must keep plated-hole clearance around the thermal via"
    );
    Ok(())
}

/// C15: fill computation caches `project.rules.effective()` in `Ctx::new`
/// instead of re-evaluating Rhai profile formulas on every clearance lookup.
#[test]
fn fill_compute_evaluates_rule_formulas_once_not_per_obstacle() -> Fallible<()> {
    let mut file = showcase()?.to_file();
    // Attach a profile formula (as shipped in jlcpcb-2-layer.json) and
    // override its input so every `project.rules.effective()` call invokes
    // `formula::evaluate`.
    if let Some(profile) = &mut file.project.rules.profile {
        profile.set(
            RuleKey::ViaDiameterDefault,
            crate::rules::RuleEntry::formula(
                "via_drill_default + 2.0 * via_annular_ring_min + 0.1",
                "test",
            ),
        )?;
    }
    file.project
        .rules
        .overrides
        .push(crate::rules::RuleOverride {
            key: RuleKey::ViaDrillDefault,
            value: RuleValue::Length(nm(0.35)),
        });
    let mut engine = Engine::from_file(file)?;
    let gnd = net(&engine, "GND")?;
    let [w, h] = engine.project().board_size_mm();
    let id = add(
        &mut engine,
        spec(Some(gnd), CopperLayer::Top, rect(0.0, 0.0, w, h)),
    )?;
    crate::rules::formula::reset_eval_count();
    let mut ctx = super::compute::Ctx::new(engine.project());
    let copper = ctx.copper(id)?;
    let evals = crate::rules::formula::eval_count();
    assert!(!copper.regions.is_empty(), "fill produced copper");
    assert_eq!(
        evals, 1,
        "expected exactly 1 Rhai formula evaluation in Ctx::new, got {evals}"
    );
    Ok(())
}

/// C16a: `RegionIndex::of_rings` rasterizes diagonal edges into the cells the
/// segment crosses (O(cols + rows)) rather than every cell of its AABB.
#[test]
fn region_index_diagonal_edges_use_linear_cells() {
    // 1 large diagonal triangle across [0, 100]² plus small notches to drive
    // grid resolution up toward 256×256.
    let mut outer: Vec<Point> = vec![[0.0, 0.0], [100.0, 0.0]];
    for k in 0..4000 {
        let t = k as f64 / 4000.0;
        outer.push([100.0 - 0.01 * (k % 2) as f64, 100.0 * t]);
    }
    // One long 45° diagonal closing edge from (100, 100) back to (0, 0).
    outer.push([100.0, 100.0]);
    let index = super::geom::RegionIndex::new(&[vec![outer]]);
    // With AABB insertion, the single diagonal edge (100,100)->(0,0) alone
    // inserts into cols*rows (~32×32 = 1024+ or 100×100 = 10,000+) cells.
    // On a 4,003-edge polygon (~32×32 grid = 1,024 cells), AABB puts ~1,024
    // entries for 1 diagonal; with 10 diagonal triangles across 100×100,
    // AABB blows up quadratically. Check both exact point queries and entry count.
    let mut regions = Vec::new();
    for k in 0..32 {
        let off = k as f64 * 0.1;
        // Each triangle has a long diagonal across the full 100x100 square.
        regions.push(vec![vec![
            [off, off],
            [100.0 - off, off],
            [100.0 - off, 100.0 - off],
        ]]);
    }
    // Add enough tiny triangles to force a fine grid (target = sqrt(edges/4) ~ 128).
    for k in 0..20_000 {
        let x = (k % 100) as f64;
        let y = (k / 100) as f64 * 0.5;
        regions.push(vec![vec![[x, y], [x + 0.02, y], [x, y + 0.02]]]);
    }
    let big = super::geom::RegionIndex::new(&regions);
    let entries = big.cell_entries();
    // 60,096 edges total. AABB inserts the 32 long diagonals into 32 * ~128 * ~128
    // ≈ 524,000+ cells! Linear slab traversal keeps total entries well under 150,000.
    assert!(
        entries < 150_000,
        "diagonal edges must use O(cols+rows) cells, not AABB O(cols*rows); got {entries} entries"
    );
    // Point-in-region queries still work accurately across the diagonal.
    assert_eq!(index.region_at([60.0, 20.0]), Some(0));
    assert_eq!(index.region_at([20.0, 60.0]), None);
    assert!(index.segment_distance([50.0, 50.0], [50.0, 50.0], 1.0) < 1e-6);
}

/// C16b: a dense hatch grid whose per-axis counts are within `MAX_HATCH_LINES`
/// but whose cell count exceeds `MAX_HATCH_CELLS` is rejected before unioning.
#[test]
fn dense_hatch_grid_is_rejected_before_union_blowup() -> Fallible<()> {
    let mut file = showcase()?.to_file();
    file.project.board_size = pt([500.0, 500.0]);
    file.project.board_shape = crate::model::BoardShape::Rectangle;
    let mut engine = Engine::from_file(file)?;
    let gnd = net(&engine, "GND")?;
    let mut s = spec(Some(gnd), CopperLayer::Bottom, rect(0.0, 0.0, 400.0, 400.0));
    // 400 mm / 0.2 mm = 2000 lines/axis (well below MAX_HATCH_LINES = 8192),
    // but 2000 × 2000 = 4,000,000 cells (> MAX_HATCH_CELLS = 262,144).
    s.settings.hatch = Some(Hatch {
        width_nm: nm(0.1),
        gap_nm: nm(0.1),
        angle_mdeg: deg_a(45.0),
    });
    let id = add(&mut engine, s)?;
    let mut ctx = super::compute::Ctx::new(engine.project());
    let err = ctx
        .copper(id)
        .err()
        .ok_or("expected dense hatch grid to fail with Limit")?;
    assert!(
        matches!(err, crate::diagnostics::Error::Limit(ref m) if m.starts_with("fill.limit:")),
        "expected fill.limit error, got {err:?}"
    );
    Ok(())
}

/// C16c: `Ctx::settle_with_limit` returns `Error::Limit` when mutually
/// dependent fills exceed the step cap instead of looping unboundedly.
#[test]
fn mutually_dependent_fills_hit_settle_step_limit() -> Fallible<()> {
    let mut engine = showcase()?;
    let gnd = net(&engine, "GND")?;
    let mut a = spec(Some(gnd), CopperLayer::Bottom, rect(2.0, 2.0, 20.0, 20.0));
    a.settings.islands = IslandRemoval::Unconnected;
    let id_a = add(&mut engine, a)?;
    let mut b = spec(Some(gnd), CopperLayer::Bottom, rect(15.0, 2.0, 35.0, 20.0));
    b.settings.islands = IslandRemoval::Unconnected;
    let _id_b = add(&mut engine, b)?;
    let mut ctx = super::compute::Ctx::new(engine.project());
    let err = ctx
        .settle_with_limit(id_a, 1)
        .err()
        .ok_or("expected settle_with_limit(1) to hit step limit for 2 cyclic fills")?;
    assert!(
        matches!(err, crate::diagnostics::Error::Limit(ref m) if m.starts_with("fill.limit:")),
        "expected fill.limit error, got {err:?}"
    );
    Ok(())
}
