//! Labels and power ports attached to pins place themselves: on the pin's
//! end, facing away from the symbol on every side and through every
//! rotation and mirror, clear of symbol bodies and of each other on a
//! dense pin row (docs/schematic-capture.md, "Labels").
use super::support::*;
use crate::geometry::{Bounds, Point};
use crate::ids::GraphicId;
use crate::library::{Fill, Rotation, TextMetric, graphics::body_rect};
use crate::model::{LabelKind, PortShape, PowerStyle};
use crate::schematic::{SchematicCommand as C, WireTarget, labels, placed_unit, scene};
use crate::{Engine, Error, Id, Operation, Outcome, Result, SheetId};

/// The fixture body every pin points into, mm.
const BODY: Bounds = Bounds {
    min: [-3.0, -3.0],
    max: [3.0, 3.0],
};

/// Twelve passive terminals, three on each side of a 6 mm body at the
/// 2.5 mm module: 1–3 left, 4–6 right, 7–9 top, 10–12 bottom.
fn four_sides(engine: &mut Engine) -> Result<Fixture> {
    let rows = [-2.5, 0.0, 2.5];
    let mut pins: Vec<(u32, Point)> = Vec::new();
    let sides: [fn(f64) -> Point; 4] = [|r| [-5.0, r], |r| [5.0, r], |r| [r, 5.0], |r| [r, -5.0]];
    for (side, at) in sides.iter().enumerate() {
        for (i, r) in rows.iter().enumerate() {
            pins.push(((side * 3 + i + 1) as u32, at(*r)));
        }
    }
    let names: Vec<String> = (1..=12).map(|i| format!("P{i}")).collect();
    let designations: Vec<String> = (1..=12).map(|i| i.to_string()).collect();
    let spec = Spec {
        name: "Four sides",
        terminals: names
            .iter()
            .enumerate()
            .map(|(i, n)| (i as u32 + 1, n.as_str(), passive()))
            .collect(),
        units: vec![(1, "A", pins)],
        package: designations
            .iter()
            .enumerate()
            .map(|(i, d)| (i as u32 + 1, d.as_str()))
            .collect(),
        mapping: (1..=12).map(|i| (i, i)).collect(),
        physical: true,
    };
    let f = draft(engine, &spec)?;
    let body = body_rect(GraphicId(0), BODY)?;
    with(engine, f.symbol, symbol_body, |s| {
        let id = GraphicId(s.next_local);
        s.next_local += 1;
        if let Some(unit) = s.units.first_mut() {
            unit.graphics
                .push(crate::library::Graphic { id, ..body.clone() });
        }
    })?;
    publish(engine, f.all())?;
    Ok(f)
}

fn place(engine: &mut Engine, f: &Fixture, designator: &str, at: Point) -> Result<Id> {
    let sheet = engine.project().sheets.first();
    match apply(
        engine,
        Operation::Instance(crate::InstanceCommand::Place(
            crate::instances::NewInstance {
                sheet: Some(sheet),
                component: f.r1(),
                designator: Some(designator.into()),
                properties: vec![],
                representation: Some(f.symbol),
                unit: Some(crate::UnitId(1)),
                position: Some(pt(at)),
                physical: Some(f.physical()),
            },
        )),
    )? {
        Outcome::InstancePlaced { instance, .. } => Ok(instance),
        other => Err(Error::Invalid(format!("unexpected {other:?}"))),
    }
}

fn run(engine: &mut Engine, command: C) -> Result<Outcome> {
    apply(engine, Operation::Schematic(command))
}

fn attach(engine: &mut Engine, name: &str, kind: LabelKind, instance: Id, t: u32) -> Result<Id> {
    // Placed where a client might put it, off to the right: the label
    // places itself regardless.
    let at = crate::schematic::pin_position(engine.project(), ep(instance, t))
        .ok_or_else(|| Error::Invalid("pin".into()))?;
    match run(
        engine,
        C::PlaceLabel {
            sheet: None,
            name: name.into(),
            kind,
            position: pt([at[0] + 5.0, at[1]]),
            rotation: Rotation::R0,
            attach: Some(WireTarget::Terminal(ep(instance, t))),
        },
    )? {
        Outcome::LabelPlaced { label } => Ok(label),
        other => Err(Error::Invalid(format!("unexpected {other:?}"))),
    }
}

/// Each label kind on each side: a dense row of three per side.
fn kinds() -> [LabelKind; 4] {
    [
        LabelKind::Global {
            shape: PortShape::Bidirectional,
        },
        LabelKind::Local,
        LabelKind::Power {
            style: PowerStyle::Ground,
        },
        LabelKind::Power {
            style: PowerStyle::Bar,
        },
    ]
}

fn overlap(a: &Bounds, b: &Bounds) -> bool {
    a.min[0] < b.max[0] && b.min[0] < a.max[0] && a.min[1] < b.max[1] && b.min[1] < a.max[1]
}

/// Every stroke and text box of a drawing.
fn ink(d: &scene::Drawing, m: TextMetric) -> Vec<Bounds> {
    d.strokes
        .iter()
        .map(|s| s.shape.bounds(s.width))
        .chain(d.texts.iter().map(|t| t.bounds(m)))
        .collect()
}

/// What overlaps on `sheet`: a label's ink over a symbol body, or two
/// labels' ink over each other.
fn label_overlaps(project: &crate::Project, sheet: SheetId) -> Vec<String> {
    let m = scene::LABEL_METRIC;
    let bodies: Vec<(String, Bounds)> = project
        .occurrences
        .iter()
        .filter(|o| o.sheet == sheet)
        .filter_map(|o| {
            let unit = placed_unit(project, o.id).ok()?;
            let name = project
                .instance(o.instance)
                .map(|i| i.designator.clone())
                .unwrap_or_default();
            Some(
                unit.shapes
                    .into_iter()
                    .filter(|s| s.fill == Fill::Body)
                    .map(move |s| (name.clone(), s.shape.bounds(0.0)))
                    .collect::<Vec<_>>(),
            )
        })
        .flatten()
        .collect();
    let drawn = scene::sheet_labels(project, sheet);
    let name = |id: Id| {
        project
            .label(id)
            .map(|l| l.name.clone())
            .unwrap_or_default()
    };
    let mut found = Vec::new();
    for (i, (id, d)) in drawn.iter().enumerate() {
        let boxes = ink(d, m);
        for (designator, body) in &bodies {
            if boxes.iter().any(|b| overlap(b, body)) {
                found.push(format!("{} ({id}) over {designator}", name(*id)));
            }
        }
        for (other, e) in drawn.iter().skip(i + 1) {
            let theirs = ink(e, m);
            if boxes.iter().any(|b| theirs.iter().any(|t| overlap(b, t))) {
                found.push(format!(
                    "{} ({id}) over {} ({other})",
                    name(*id),
                    name(*other)
                ));
            }
        }
    }
    found
}

#[test]
fn labels_on_all_four_sides_face_away_and_clear_bodies_and_each_other() -> Result<()> {
    let mut engine = Engine::default();
    let f = four_sides(&mut engine)?;
    let orientations = [
        (Rotation::R0, false),
        (Rotation::R90, false),
        (Rotation::R180, true),
        (Rotation::R270, true),
    ];
    let mut placed = Vec::new();
    for (k, (rotation, mirror)) in orientations.iter().enumerate() {
        let u = place(
            &mut engine,
            &f,
            &format!("U{}", k + 1),
            [k as f64 * 40.0, 0.0],
        )?;
        let occurrence = engine
            .project()
            .occurrences_of(u)
            .next()
            .map(|o| o.id)
            .ok_or_else(|| Error::Invalid("occurrence".into()))?;
        run(
            &mut engine,
            C::OrientUnit {
                occurrence,
                rotation: *rotation,
                mirror: *mirror,
            },
        )?;
        for (side, kind) in kinds().into_iter().enumerate() {
            for i in 0..3 {
                let t = (side * 3 + i + 1) as u32;
                let id = attach(&mut engine, &format!("N{k}_{t}"), kind, u, t)?;
                placed.push((id, u, t));
            }
        }
    }
    let project = engine.project();
    let sheet = project.sheets.first();
    let overlaps = label_overlaps(project, sheet);
    assert!(overlaps.is_empty(), "{overlaps:#?}");
    // Each sits on its pin's end and lies beyond it, away from the body.
    let m = TextMetric::default();
    let drawn = scene::sheet_labels(project, sheet);
    for (id, u, t) in placed {
        let label = project
            .label(id)
            .ok_or_else(|| Error::Invalid("label".into()))?;
        assert!(!label.manual);
        let end = crate::schematic::pin_position(project, ep(u, t))
            .ok_or_else(|| Error::Invalid("pin".into()))?;
        assert_eq!(labels::anchor(project, label), end, "{}", label.name);
        let (_, d) =
            labels::pin_frame(project, label).ok_or_else(|| Error::Invalid("frame".into()))?;
        let body = project
            .occurrences_of(u)
            .next()
            .and_then(|o| placed_unit(project, o.id).ok())
            .and_then(|unit| unit.bounds(m))
            .ok_or_else(|| Error::Invalid("unit".into()))?;
        let centre = body.center();
        let inward = [centre[0] - end[0], centre[1] - end[1]];
        assert!(
            inward[0] * d[0] + inward[1] * d[1] < 0.0,
            "{} faces out",
            label.name
        );
        let drawing = drawn
            .iter()
            .find(|(l, _)| *l == id)
            .map(|(_, d)| d)
            .ok_or_else(|| Error::Invalid("drawn".into()))?;
        let extent = drawing
            .bounds(m)
            .ok_or_else(|| Error::Invalid("ink".into()))?;
        let c = extent.center();
        // A port standing upright on a horizontal pin lies across it.
        let upright = labels::current_rotation(project, id)? == Rotation::R0
            && matches!(label.kind, LabelKind::Power { .. })
            && d[0] != 0.0;
        assert!(
            upright || (c[0] - end[0]) * d[0] + (c[1] - end[1]) * d[1] > 0.5,
            "{} lies beyond its pin",
            label.name
        );
    }
    // The wire to each label has no length left to draw.
    let scene = scene::sheet_scene(project, sheet);
    assert!(scene.wires.is_empty(), "{:?}", scene.wires);
    Ok(())
}

#[test]
fn a_moved_or_turned_label_stays_where_a_person_put_it() -> Result<()> {
    let mut engine = Engine::default();
    let f = four_sides(&mut engine)?;
    let u = place(&mut engine, &f, "U1", [0.0, 0.0])?;
    let ground = LabelKind::Power {
        style: PowerStyle::Ground,
    };
    let moved = attach(&mut engine, "GND", ground, u, 1)?;
    let turned = attach(&mut engine, "SDA", LabelKind::Local, u, 4)?;
    // Pin 1 on the left, with other pins' text beside it.
    let project = engine.project();
    let before = project
        .label(moved)
        .ok_or_else(|| Error::Invalid("label".into()))?;
    let (_, d) =
        labels::pin_frame(project, before).ok_or_else(|| Error::Invalid("frame".into()))?;
    assert_eq!(d, [-1.0, 0.0]);
    let faced = labels::current_rotation(project, moved)?;
    // In line with pin 1, so its wire runs over no other pin (which would
    // connect to it).
    run(
        &mut engine,
        C::MoveLabel {
            label: moved,
            position: pt([-20.0, -2.5]),
        },
    )?;
    run(
        &mut engine,
        C::EditLabel {
            label: turned,
            name: None,
            kind: None,
            rotation: Some(Rotation::R90),
        },
    )?;
    let project = engine.project();
    let after = project
        .label(moved)
        .ok_or_else(|| Error::Invalid("label".into()))?;
    assert!(after.manual);
    assert_eq!(labels::anchor(project, after), [-20.0, -2.5]);
    assert_eq!(after.rotation, faced, "keeps the way it faced");
    let turned_label = project
        .label(turned)
        .ok_or_else(|| Error::Invalid("label".into()))?;
    assert!(turned_label.manual);
    assert_eq!(turned_label.rotation, Rotation::R90);
    let pin4 = crate::schematic::pin_position(project, ep(u, 4))
        .ok_or_else(|| Error::Invalid("pin".into()))?;
    assert_eq!(
        labels::anchor(project, turned_label),
        pin4,
        "stays on its pin"
    );
    // Moving the symbol leaves both where they were put.
    let occurrence = project
        .occurrences_of(u)
        .next()
        .map(|o| o.id)
        .ok_or_else(|| Error::Invalid("occurrence".into()))?;
    // Moved right by 10 mm, pin 1 would land on the SDA label left where
    // pin 4 was: GND and SDA would become one net, so that move is refused.
    let kept = Snapshot::of(&engine);
    let shorted = run(
        &mut engine,
        C::MoveUnit {
            occurrence,
            position: pt([10.0, 0.0]),
        },
    );
    assert!(
        matches!(&shorted, Err(Error::Conflict(m)) if m.starts_with("net.named_merge:")),
        "{shorted:?}"
    );
    kept.assert_kept(&engine, "a move that shorts GND to SDA");
    run(
        &mut engine,
        C::MoveUnit {
            occurrence,
            position: pt([0.0, 10.0]),
        },
    )?;
    let project = engine.project();
    assert_eq!(
        project.label(moved).map(|l| l.position),
        Some(pt([-20.0, -2.5]))
    );
    assert_eq!(project.label(turned).map(|l| l.position), Some(pt(pin4)));
    // The wire from the moved port to its pin is drawn again.
    let scene = scene::sheet_scene(project, project.sheets.first());
    assert_eq!(scene.wires.len(), 2);
    Ok(())
}

#[test]
fn a_self_placing_label_follows_its_pin_and_undo_restores_it() -> Result<()> {
    let mut engine = Engine::default();
    let f = four_sides(&mut engine)?;
    let u = place(&mut engine, &f, "U1", [0.0, 0.0])?;
    let id = attach(&mut engine, "EN", LabelKind::Local, u, 8)?;
    let occurrence = engine
        .project()
        .occurrences_of(u)
        .next()
        .map(|o| o.id)
        .ok_or_else(|| Error::Invalid("occurrence".into()))?;
    let anchor = |e: &Engine| {
        e.project()
            .label(id)
            .map(|l| labels::anchor(e.project(), l))
    };
    assert_eq!(anchor(&engine), Some([0.0, 5.0]));
    run(
        &mut engine,
        C::MoveUnit {
            occurrence,
            position: pt([10.0, -10.0]),
        },
    )?;
    assert_eq!(anchor(&engine), Some([10.0, -5.0]));
    engine.undo()?;
    assert_eq!(anchor(&engine), Some([0.0, 5.0]));
    // Nothing of the placement is stored: the label keeps the position it
    // was given and is not manual.
    let label = engine
        .project()
        .label(id)
        .ok_or_else(|| Error::Invalid("label".into()))?;
    assert_eq!(label.position, pt([5.0, 5.0]));
    assert!(!label.manual);
    Ok(())
}

/// e2e UX finding 11: a label and a power port on facing pins with too
/// little room between them for both ("SWCLKGND"). Neither may lie over
/// the other, a body or a pin; the one that cannot stand off along its
/// pin steps aside on a bent leader.
#[test]
fn facing_labels_without_room_between_them_do_not_overlap() -> Result<()> {
    for gap in [4.0, 6.0, 9.0] {
        let mut engine = Engine::default();
        let f = four_sides(&mut engine)?;
        // U1's right pins end at x = 5, U2's left pins at x = 5 + gap.
        let u1 = place(&mut engine, &f, "U1", [0.0, 0.0])?;
        let u2 = place(&mut engine, &f, "U2", [10.0 + gap, 0.0])?;
        let ground = LabelKind::Power {
            style: PowerStyle::Ground,
        };
        attach(&mut engine, "GND", ground, u1, 5)?;
        attach(&mut engine, "SWCLK", LabelKind::Local, u2, 2)?;
        attach(&mut engine, "SWDIO", LabelKind::Local, u2, 1)?;
        let project = engine.project();
        let sheet = project.sheets.first();
        let overlaps = label_overlaps(project, sheet);
        assert!(overlaps.is_empty(), "gap {gap}: {overlaps:#?}");
        // No label's ink lies on another pin's stub or end.
        let m = scene::LABEL_METRIC;
        let drawn = scene::sheet_labels(project, sheet);
        for o in &project.occurrences {
            let unit = placed_unit(project, o.id)?;
            for pin in &unit.pins {
                let stub = Bounds::point(pin.end).including(pin.body_end);
                for (id, d) in &drawn {
                    let label = project
                        .label(*id)
                        .ok_or_else(|| Error::Invalid("label".into()))?;
                    if labels::anchor(project, label) == pin.end {
                        continue;
                    }
                    assert!(
                        !ink(d, m).iter().any(|b| overlap(b, &stub)),
                        "gap {gap}: {} over a pin",
                        label.name
                    );
                }
            }
        }
    }
    Ok(())
}

/// One pin on each side of the 6 mm body: 1 left, 2 right, with room around.
fn two_sides(engine: &mut Engine) -> Result<Fixture> {
    let spec = Spec {
        name: "Two sides",
        terminals: vec![(1, "P1", passive()), (2, "P2", passive())],
        units: vec![(1, "A", vec![(1, [-5.0, 0.0]), (2, [5.0, 0.0])])],
        package: vec![(1, "1"), (2, "2")],
        mapping: vec![(1, 1), (2, 2)],
        physical: true,
    };
    let f = draft(engine, &spec)?;
    let body = body_rect(GraphicId(0), BODY)?;
    with(engine, f.symbol, symbol_body, |s| {
        let id = GraphicId(s.next_local);
        s.next_local += 1;
        if let Some(unit) = s.units.first_mut() {
            unit.graphics
                .push(crate::library::Graphic { id, ..body.clone() });
        }
    })?;
    publish(engine, f.all())?;
    Ok(f)
}

/// Run 3, finding 3: a port on a horizontal pin comes in upright on either
/// side of the symbol, a ground below the pin's end and a supply above it,
/// and a turn starts from that. With a neighbour's pin in the stem's way it
/// faces along its own pin; on a vertical pin it runs on along the pin.
#[test]
fn ports_on_horizontal_pins_stand_upright_where_they_have_room() -> Result<()> {
    let ground = LabelKind::Power {
        style: PowerStyle::Ground,
    };
    let supply = LabelKind::Power {
        style: PowerStyle::Bar,
    };
    for (kind, name, sign) in [(ground, "GND", -1.0), (supply, "+3V3", 1.0)] {
        for terminal in [1, 2] {
            let mut engine = Engine::default();
            let f = two_sides(&mut engine)?;
            let u = place(&mut engine, &f, "U1", [0.0, 0.0])?;
            let id = attach(&mut engine, name, kind, u, terminal)?;
            let project = engine.project();
            assert_eq!(labels::current_rotation(project, id)?, Rotation::R0);
            let end = crate::schematic::pin_position(project, ep(u, terminal))
                .ok_or_else(|| Error::Invalid("pin".into()))?;
            let drawn = scene::sheet_labels(project, project.sheets.first());
            let extent = drawn
                .iter()
                .find(|(l, _)| *l == id)
                .and_then(|(_, d)| d.bounds(TextMetric::default()))
                .ok_or_else(|| Error::Invalid("ink".into()))?;
            assert!(
                (extent.center()[1] - end[1]) * sign > 1.0,
                "{name} on pin {terminal}: {extent:?} from {end:?}"
            );
        }
    }
    // The middle pin of a row: the stem would cross the next pin.
    let mut engine = Engine::default();
    let f = four_sides(&mut engine)?;
    let u = place(&mut engine, &f, "U1", [0.0, 0.0])?;
    let id = attach(&mut engine, "GND", ground, u, 2)?;
    assert_eq!(
        labels::current_rotation(engine.project(), id)?,
        labels::auto_rotation(ground, [-1.0, 0.0])
    );
    // Pin 8 on top points up: the port continues up it, not over the body.
    let id = attach(&mut engine, "GND", ground, u, 8)?;
    assert_eq!(
        labels::current_rotation(engine.project(), id)?,
        labels::auto_rotation(ground, [0.0, 1.0])
    );
    Ok(())
}

/// A power port's style is its name's: changing it on one port restyles
/// every port of that name in one step, and others stay.
#[test]
fn a_power_style_change_restyles_every_port_of_the_name() -> Result<()> {
    let mut engine = Engine::default();
    let f = four_sides(&mut engine)?;
    let u = place(&mut engine, &f, "U1", [0.0, 0.0])?;
    let ground = LabelKind::Power {
        style: PowerStyle::Ground,
    };
    let a = attach(&mut engine, "+3V3", ground, u, 1)?;
    let b = attach(&mut engine, "+3V3", ground, u, 4)?;
    let gnd = attach(&mut engine, "GND", ground, u, 10)?;
    assert_eq!(
        labels::power_style(engine.project(), "+3V3"),
        Some(PowerStyle::Ground)
    );
    let revision = engine.revision();
    run(
        &mut engine,
        C::EditLabel {
            label: a,
            name: None,
            kind: Some(LabelKind::Power {
                style: PowerStyle::Bar,
            }),
            rotation: None,
        },
    )?;
    assert_eq!(engine.revision(), revision + 1, "one step");
    let style = |e: &Engine, id: Id| e.project().label(id).map(|l| l.kind);
    let bar = Some(LabelKind::Power {
        style: PowerStyle::Bar,
    });
    assert_eq!((style(&engine, a), style(&engine, b)), (bar, bar));
    assert_eq!(style(&engine, gnd), Some(ground));
    engine.undo()?;
    assert_eq!(style(&engine, b), Some(ground));
    Ok(())
}

/// Regression for H15: Unicode case pairs (`Ω` / `ω`) and pre-existing `A~{id}`
/// labels must reconcile and pass `nets::validate` without deadlocking edits,
/// and sheet names must reject Unicode case collisions consistently.
#[test]
fn unicode_case_pairs_and_tilde_id_collisions_reconcile_and_validate() -> Result<()> {
    let mut engine = Engine::default();
    let f = four_sides(&mut engine)?;
    let u1 = place(&mut engine, &f, "U1", [20., 20.])?;
    // Two separate local nets whose names differ only by Unicode case (`Ω` vs `ω`),
    // plus a third net literally named `SIG~{id}`.
    let place_local = |engine: &mut Engine, pin: u32, name: &str| -> Result<()> {
        attach(engine, name, LabelKind::Local, u1, pin)?;
        Ok(())
    };
    place_local(&mut engine, 1, "Ω")?;
    place_local(&mut engine, 2, "ω")?;
    // Same global/local Unicode name merges cleanly and passes validation.
    assert!(crate::nets::validate(engine.project()).is_ok());

    // Pre-existing `SIG~{id}` label on another net must not deadlock reconciliation.
    let net_b = net_of(&engine, ep(u1, 4))?;
    let literal = format!("SIG~{net_b}");
    place_local(&mut engine, 3, &literal)?;
    assert!(crate::nets::validate(engine.project()).is_ok());
    // Sheet names must also reject Unicode case collisions consistently.
    apply(
        &mut engine,
        Operation::Schematic(C::AddSheet {
            name: Some("Ω".into()),
            paper: None,
            orientation: None,
        }),
    )?;
    let dup_sheet = apply(
        &mut engine,
        Operation::Schematic(C::AddSheet {
            name: Some("ω".into()),
            paper: None,
            orientation: None,
        }),
    );
    assert!(
        dup_sheet.is_err(),
        "Unicode case-colliding sheet name must be rejected by AddSheet"
    );
    Ok(())
}

#[test]
fn connect_net_label_single_pin_local_and_undo() -> Result<()> {
    let mut engine = Engine::default();
    let f = four_sides(&mut engine)?;
    let u1 = place(&mut engine, &f, "U1", [10.0, 20.0])?;
    let rev_before = engine.revision();

    // Exercise the wire schema with omitted optional fields (sheet, kind, stub).
    let cmd: C = serde_json::from_value(serde_json::json!({
        "command": "schematic.connect_net_label",
        "params": {
            "name": "I2C_SDA",
            "pins": [{"instance": u1, "terminal": 5}]
        }
    }))?;
    run(&mut engine, cmd)?;
    assert_eq!(engine.revision(), rev_before + 1);

    let project = engine.project();
    assert_eq!(project.labels.len(), 1);
    assert_eq!(project.wires.len(), 1);
    let label = &project.labels[0];
    assert_eq!(label.name, "I2C_SDA");
    assert_eq!(label.kind, LabelKind::Local);
    assert!(!label.manual);
    assert_eq!(label.rotation, Rotation::R0);
    // Pin 5 is on the right side of U1 at [15.0, 20.0]; default stub is 2.54 mm outward (+x).
    assert_eq!(label.position, pt([17.54, 20.0]));
    let net_id = net_of(&engine, ep(u1, 5))?;
    assert_eq!(project.net_name(net_id), "I2C_SDA");
    assert!(label_overlaps(project, project.sheets.first()).is_empty());

    // One undo step removes both wire and label.
    engine.undo()?;
    assert!(engine.project().labels.is_empty());
    assert!(engine.project().wires.is_empty());
    Ok(())
}

#[test]
fn connect_net_label_multi_pin_power_batch_and_single_undo() -> Result<()> {
    let mut engine = Engine::default();
    let f = four_sides(&mut engine)?;
    let u1 = place(&mut engine, &f, "U1", [0.0, 0.0])?;
    let c1 = place(&mut engine, &f, "C1", [30.0, 0.0])?;
    let j1 = place(&mut engine, &f, "J1", [60.0, 0.0])?;
    let rev_before = engine.revision();

    let ground = LabelKind::Power {
        style: PowerStyle::Ground,
    };
    run(
        &mut engine,
        C::ConnectNetLabel {
            sheet: None,
            name: "GND".into(),
            kind: ground,
            pins: vec![ep(u1, 11), ep(c1, 2), ep(j1, 5)],
            stub: None,
        },
    )?;
    assert_eq!(engine.revision(), rev_before + 1, "one atomic step");

    let project = engine.project();
    assert_eq!(project.labels.len(), 3);
    assert_eq!(project.wires.len(), 3);

    // All three pins share the single GND net.
    let n_u1 = net_of(&engine, ep(u1, 11))?;
    let n_c1 = net_of(&engine, ep(c1, 2))?;
    let n_j1 = net_of(&engine, ep(j1, 5))?;
    assert_eq!(n_u1, n_c1);
    assert_eq!(n_c1, n_j1);
    assert_eq!(project.net_name(n_u1), "GND");
    let net = project
        .net(n_u1)
        .ok_or_else(|| Error::Invalid("GND net".into()))?;
    assert_eq!(net.terminals.len(), 3);
    assert!(label_overlaps(project, project.sheets.first()).is_empty());

    // One undo removes all three power ports and their wires.
    engine.undo()?;
    assert!(engine.project().labels.is_empty());
    assert!(engine.project().wires.is_empty());
    Ok(())
}

#[test]
fn connect_net_label_places_outward_on_all_four_directions() -> Result<()> {
    let mut engine = Engine::default();
    let f = four_sides(&mut engine)?;
    let u1 = place(&mut engine, &f, "U1", [0.0, 0.0])?;

    // Pin 2 = left [-5, 0], pin 5 = right [5, 0], pin 8 = top [0, 5], pin 11 = bottom [0, -5].
    let cases = [
        (2u32, "SIG_L", [-7.54, 0.0], Rotation::R180),
        (5u32, "SIG_R", [7.54, 0.0], Rotation::R0),
        (8u32, "SIG_T", [0.0, 7.54], Rotation::R90),
        (11u32, "SIG_B", [0.0, -7.54], Rotation::R270),
    ];
    for (pin, name, expected_pos, expected_rot) in cases {
        run(
            &mut engine,
            C::ConnectNetLabel {
                sheet: None,
                name: name.into(),
                kind: LabelKind::Local,
                pins: vec![ep(u1, pin)],
                stub: None,
            },
        )?;
        let label = engine
            .project()
            .labels
            .iter()
            .find(|l| l.name == name)
            .ok_or_else(|| Error::Invalid("label".into()))?;
        assert_eq!(label.position, pt(expected_pos), "{name} outward position");
        assert_eq!(label.rotation, expected_rot, "{name} outward rotation");
    }

    // Power ports on horizontal & vertical pins of a second part:
    // custom stub = 5 mm, GND points down on bottom/horizontal, up on top; 3V3 points up on top/horizontal, down on bottom.
    let u2 = place(&mut engine, &f, "U2", [40.0, 0.0])?;
    let ground = LabelKind::Power {
        style: PowerStyle::Ground,
    };
    let supply = LabelKind::Power {
        style: PowerStyle::Bar,
    };
    let stub_5mm = Some(crate::units::Nm::from_mm_f64_rounded(5.0)?);
    run(
        &mut engine,
        C::ConnectNetLabel {
            sheet: None,
            name: "GND".into(),
            kind: ground,
            pins: vec![ep(u2, 2), ep(u2, 11)],
            stub: stub_5mm,
        },
    )?;
    run(
        &mut engine,
        C::ConnectNetLabel {
            sheet: None,
            name: "3V3".into(),
            kind: supply,
            pins: vec![ep(u2, 5), ep(u2, 8)],
            stub: stub_5mm,
        },
    )?;
    let project = engine.project();
    let label_on = |inst: Id, t: u32| -> Result<&crate::model::Label> {
        let end = ep(inst, t);
        project
            .labels
            .iter()
            .find(|l| labels::attached_pin(project, l) == Some(end))
            .ok_or_else(|| Error::Invalid("attached label".into()))
    };
    assert_eq!(label_on(u2, 2)?.position, pt([30.0, 0.0]));
    assert_eq!(label_on(u2, 2)?.rotation, Rotation::R0);
    assert_eq!(label_on(u2, 11)?.position, pt([40.0, -10.0]));
    assert_eq!(label_on(u2, 11)?.rotation, Rotation::R0);
    assert_eq!(label_on(u2, 5)?.position, pt([50.0, 0.0]));
    assert_eq!(label_on(u2, 5)?.rotation, Rotation::R0);
    assert_eq!(label_on(u2, 8)?.position, pt([40.0, 10.0]));
    assert_eq!(label_on(u2, 8)?.rotation, Rotation::R0);

    let overlaps = label_overlaps(project, project.sheets.first());
    assert!(overlaps.is_empty(), "{overlaps:#?}");
    Ok(())
}

#[test]
fn connect_net_label_error_atomicity_leaves_project_untouched() -> Result<()> {
    let mut engine = Engine::default();
    let nc_part = component(
        &mut engine,
        &Spec {
            name: "WithNc",
            terminals: vec![
                (1, "A", passive()),
                (2, "NC", crate::library::TerminalClass::DeviceNc),
            ],
            units: vec![(1, "A", vec![(1, [-5.0, 0.0]), (2, [5.0, 0.0])])],
            package: vec![(1, "1"), (2, "2")],
            mapping: vec![(1, 1), (2, 2)],
            physical: true,
        },
    )?;
    let x1 = place(&mut engine, &nc_part, "X1", [0.0, 0.0])?;
    let sheet2 = match run(
        &mut engine,
        C::AddSheet {
            name: Some("Power".into()),
            paper: None,
            orientation: None,
        },
    )? {
        Outcome::SheetAdded { sheet } => sheet,
        other => return Err(Error::Invalid(format!("unexpected {other:?}"))),
    };
    prime_history(&mut engine)?;
    let kept = Snapshot::of(&engine);

    // 1. Batch with valid first pin + unknown terminal on second pin fails atomically.
    let err = run(
        &mut engine,
        C::ConnectNetLabel {
            sheet: None,
            name: "SIG".into(),
            kind: LabelKind::Local,
            pins: vec![ep(x1, 1), ep(x1, 99)],
            stub: None,
        },
    );
    assert!(matches!(err, Err(Error::NotFound(_))), "{err:?}");
    let msg = err.err().map(|e| e.to_string()).unwrap_or_default();
    assert!(!msg.contains("TerminalId("), "plain English error: {msg}");
    kept.assert_kept(&engine, "unknown terminal");

    // 2. Batch with valid first pin + DeviceNc second pin fails atomically.
    let err = run(
        &mut engine,
        C::ConnectNetLabel {
            sheet: None,
            name: "SIG".into(),
            kind: LabelKind::Local,
            pins: vec![ep(x1, 1), ep(x1, 2)],
            stub: None,
        },
    );
    assert!(matches!(err, Err(Error::Conflict(_))), "{err:?}");
    kept.assert_kept(&engine, "device NC pin");

    // 3. Pin not on the explicitly specified sheet fails atomically.
    let err = run(
        &mut engine,
        C::ConnectNetLabel {
            sheet: Some(sheet2),
            name: "SIG".into(),
            kind: LabelKind::Local,
            pins: vec![ep(x1, 1)],
            stub: None,
        },
    );
    assert!(matches!(err, Err(Error::Invalid(_))), "{err:?}");
    kept.assert_kept(&engine, "wrong sheet");

    // 4. Empty pin list and negative stub fail atomically.
    let err = run(
        &mut engine,
        C::ConnectNetLabel {
            sheet: None,
            name: "SIG".into(),
            kind: LabelKind::Local,
            pins: vec![],
            stub: None,
        },
    );
    assert!(matches!(err, Err(Error::Invalid(_))), "{err:?}");
    kept.assert_kept(&engine, "empty pins");

    let err = run(
        &mut engine,
        C::ConnectNetLabel {
            sheet: None,
            name: "SIG".into(),
            kind: LabelKind::Local,
            pins: vec![ep(x1, 1)],
            stub: Some(crate::units::Nm::new(-1_000_000)?),
        },
    );
    assert!(matches!(err, Err(Error::Invalid(_))), "{err:?}");
    kept.assert_kept(&engine, "negative stub");
    Ok(())
}

#[test]
fn connect_net_label_is_idempotent_on_retry() -> Result<()> {
    let mut engine = Engine::default();
    let f = four_sides(&mut engine)?;
    let u1 = place(&mut engine, &f, "U1", [0.0, 0.0])?;

    let cmd = C::ConnectNetLabel {
        sheet: None,
        name: "3V3".into(),
        kind: LabelKind::Power {
            style: PowerStyle::Bar,
        },
        pins: vec![ep(u1, 4), ep(u1, 5)],
        stub: None,
    };
    assert!(!cmd.restates(engine.project())?);
    run(&mut engine, cmd.clone())?;
    assert_eq!(engine.project().labels.len(), 2);
    assert_eq!(engine.project().wires.len(), 2);

    // Repeating the exact same command reports `restates == true` and mutates nothing.
    assert!(cmd.restates(engine.project())?);
    let mut clone = engine.project().clone();
    crate::schematic::apply(&mut clone, cmd.clone(), crate::EditPolicy::Direct)?;
    assert_eq!(&clone, engine.project(), "no labels, wires, or IDs changed");

    // Calling through the engine also creates zero duplicate labels or wires.
    let labels_before = engine.project().labels.clone();
    let wires_before = engine.project().wires.clone();
    run(&mut engine, cmd)?;
    assert_eq!(engine.project().labels, labels_before);
    assert_eq!(engine.project().wires, wires_before);

    // Partial overlap: pin 4 is skipped while pin 6 gets a new label.
    run(
        &mut engine,
        C::ConnectNetLabel {
            sheet: None,
            name: "3V3".into(),
            kind: LabelKind::Power {
                style: PowerStyle::Bar,
            },
            pins: vec![ep(u1, 4), ep(u1, 6)],
            stub: None,
        },
    )?;
    assert_eq!(engine.project().labels.len(), 3);
    assert_eq!(engine.project().wires.len(), 3);
    assert_eq!(net_of(&engine, ep(u1, 4))?, net_of(&engine, ep(u1, 6))?);
    Ok(())
}

/// Beta.2 QA BUG-S2-02: a power port put on a wire's free end sits on that
/// end and joins the wire, instead of being refused as a free end.
#[test]
fn a_port_on_a_free_wire_end_joins_the_wire() -> Result<()> {
    let mut engine = Engine::default();
    let f = four_sides(&mut engine)?;
    let u1 = place(&mut engine, &f, "U1", [0.0, 0.0])?;
    let pin = crate::schematic::pin_position(engine.project(), ep(u1, 5))
        .ok_or_else(|| Error::Invalid("pin".into()))?;
    let end = crate::model::FreeEnd::new([pin[0] + 10.0, pin[1]])
        .ok_or_else(|| Error::Invalid("free".into()))?;
    run(
        &mut engine,
        C::DrawWire {
            sheet: None,
            from: ep(u1, 5).into(),
            corners: vec![],
            to: WireTarget::Free(end),
        },
    )?;
    let Outcome::LabelPlaced { label } = run(
        &mut engine,
        C::PlaceLabel {
            sheet: None,
            name: "GND".into(),
            kind: LabelKind::Power {
                style: PowerStyle::Ground,
            },
            position: pt([pin[0] + 10.0, pin[1]]),
            rotation: Rotation::R0,
            attach: Some(WireTarget::Free(end)),
        },
    )?
    else {
        return Err(Error::Invalid("no label".into()));
    };
    let project = engine.project();
    assert_eq!(
        project.label(label).map(|l| l.position),
        Some(end.free),
        "the port sits on the free end"
    );
    assert!(
        project
            .wires
            .iter()
            .all(|w| !matches!(w.from, crate::WireEnd::Free(_))
                && !matches!(w.to, crate::WireEnd::Free(_))),
        "the wire's free end is attached"
    );
    let net = net_of(&engine, ep(u1, 5))?;
    assert_eq!(engine.project().net_name(net), "GND");
    Ok(())
}

/// Beta.2 QA BUG-S2-02: connecting to a free end is refused in plain
/// words, without command names.
#[test]
fn a_connect_to_a_free_end_is_refused_in_plain_words() -> Result<()> {
    let mut engine = Engine::default();
    let f = four_sides(&mut engine)?;
    let u1 = place(&mut engine, &f, "U1", [0.0, 0.0])?;
    let end =
        crate::model::FreeEnd::new([40.0, 0.0]).ok_or_else(|| Error::Invalid("free".into()))?;
    let refused = engine
        .apply(
            engine.revision(),
            Operation::Schematic(C::Connect {
                from: ep(u1, 5).into(),
                to: WireTarget::Free(end),
            }),
        )
        .err()
        .ok_or_else(|| Error::Invalid("connected to a free end".into()))?;
    let text = refused.to_string();
    assert!(
        !text.contains("schematic.") && !text.contains("wire.draw"),
        "{text}"
    );
    Ok(())
}

/// Beta.2 QA BUG-S2-05: a bus entry's member name keeps clear of its
/// 45-degree stroke, on either side of the bus.
#[test]
fn a_bus_entry_name_keeps_clear_of_its_stroke() -> Result<()> {
    let m = TextMetric::default();
    for dx in [2.54, -2.54] {
        let entry = crate::model::BusEntry {
            id: crate::model::BusEntryId(1),
            sheet: SheetId::FIRST,
            at: pt([0.0, 0.0]),
            delta: pt([dx, 2.54]),
            bus: crate::model::BusId(2),
            member: "DATA[0]".into(),
        };
        let drawing = scene::bus_entry(&entry);
        let text = drawing
            .texts
            .first()
            .ok_or_else(|| Error::Invalid("no name".into()))?
            .bounds(m);
        // The stroke runs from x = 0 towards `dx`; the name lies the other
        // way, with a gap.
        if dx > 0.0 {
            assert!(text.max[0] <= -0.4, "{text:?}");
        } else {
            assert!(text.min[0] >= 0.4, "{text:?}");
        }
    }
    Ok(())
}
