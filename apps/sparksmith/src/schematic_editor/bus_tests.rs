//! Beta.2 QA shard 2 on the canvas: buses and bus entries are picked by a
//! click and by a rectangle and drawn in the accent only when selected;
//! the Bus tool bends off-axis ends once; B arms the Bus tool; a
//! rectangle is drawn by dragging.
use super::*;
use egui::{Event, Modifiers, PointerButton, pos2, vec2};
use sparksmith_core::{BusId, BusKind};
use sparksmith_ui::fonts;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// One canvas frame in an 800 x 800 canvas, whose centre is the sheet's
/// origin at 12 px/mm; the shapes it painted and the operation it sent.
fn frame(
    editor: &mut SchematicEditor,
    engine: &Engine,
    ctx: &egui::Context,
    events: Vec<Event>,
) -> (Vec<egui::Shape>, Option<Operation>) {
    let mut sent = None;
    let output = crate::test_frame::run(
        ctx,
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 800.0))),
            events,
            ..Default::default()
        },
        |ui| sent = editor.canvas(ui, engine),
    );
    fn flatten(shape: egui::Shape, out: &mut Vec<egui::Shape>) {
        match shape {
            egui::Shape::Vec(shapes) => shapes.into_iter().for_each(|s| flatten(s, out)),
            other => out.push(other),
        }
    }
    let mut shapes = Vec::new();
    for clipped in output.shapes {
        flatten(clipped.shape, &mut shapes);
    }
    (shapes, sent)
}

fn button(at: Pos2, pressed: bool) -> Event {
    Event::PointerButton {
        pos: at,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    }
}

fn click(editor: &mut SchematicEditor, engine: &Engine, ctx: &egui::Context, at: Pos2) {
    for events in [
        vec![Event::PointerMoved(at)],
        vec![button(at, true)],
        vec![button(at, false)],
    ] {
        frame(editor, engine, ctx, events);
    }
}

fn drag(
    editor: &mut SchematicEditor,
    engine: &Engine,
    ctx: &egui::Context,
    from: Pos2,
    to: Pos2,
) -> Vec<Operation> {
    let mut sent = Vec::new();
    for events in [
        vec![Event::PointerMoved(from)],
        vec![button(from, true)],
        vec![Event::PointerMoved(from + (to - from) * 0.5)],
        vec![Event::PointerMoved(to)],
        vec![button(to, false)],
    ] {
        sent.extend(frame(editor, engine, ctx, events).1);
    }
    sent
}

/// The screen point of a sheet point.
fn screen(p: Point) -> Pos2 {
    pos2(400.0 + p[0] as f32 * 12.0, 400.0 - p[1] as f32 * 12.0)
}

/// The colours of the wide strokes painted: the bus spine (9 px at
/// 12 px/mm), not wires or the page frame.
fn wide_inks(shapes: &[egui::Shape]) -> Vec<egui::Color32> {
    shapes
        .iter()
        .filter_map(|s| match s {
            egui::Shape::Path(p) if p.stroke.width >= 8.0 => match p.stroke.color {
                egui::epaint::ColorMode::Solid(c) => Some(c),
                _ => None,
            },
            egui::Shape::LineSegment { stroke, .. } if stroke.width >= 8.0 => Some(stroke.color),
            _ => None,
        })
        .collect()
}

/// The demo with a DATA[0..7] bus along y = -20 from x = -10 to 20 and one
/// entry tapping it at x = 0, clear of the demo's parts.
fn with_bus() -> Result<(Engine, BusId, sparksmith_core::BusEntryId), Box<dyn std::error::Error>> {
    let mut engine = Engine::demo()?;
    engine.apply(
        engine.revision(),
        Operation::Schematic(SchematicCommand::AddBus {
            sheet: None,
            points: vec![pt([-10.0, -20.0]), pt([20.0, -20.0])],
            label: Some("DATA[0..7]".into()),
            kind: BusKind::Vector {
                base: "DATA".into(),
                start: 0,
                end: 7,
            },
        }),
    )?;
    let bus = engine.project().buses.first().ok_or("no bus")?.id;
    engine.apply(
        engine.revision(),
        Operation::Schematic(SchematicCommand::AddBusEntry {
            bus,
            at: pt([-2.54, -22.54]),
            delta: pt([2.54, 2.54]),
            member: "DATA[0]".into(),
        }),
    )?;
    let entry = engine.project().bus_entries.first().ok_or("no entry")?.id;
    Ok((engine, bus, entry))
}

fn ctx() -> egui::Context {
    let ctx = egui::Context::default();
    fonts::setup_bundled_fonts(&ctx);
    ctx
}

/// Beta.2 QA BUG-S2-04: a click on the bus spine or on its name badge
/// selects the bus, a click on an entry selects the entry, and Delete
/// removes what is selected. The spine takes the accent only while
/// selected.
#[test]
fn a_click_selects_a_bus_or_its_entry_and_delete_removes_it() -> TestResult {
    let (engine, bus, entry) = with_bus()?;
    let ctx = ctx();
    let t = sparksmith_ui::theme::Tokens::get();
    let mut editor = SchematicEditor::default();
    let (shapes, _) = frame(&mut editor, &engine, &ctx, vec![]);
    let inks = wide_inks(&shapes);
    assert!(!inks.is_empty(), "no bus spine painted");
    assert!(
        inks.iter().all(|c| *c != t.accent),
        "an unselected bus is drawn as selected"
    );

    click(&mut editor, &engine, &ctx, screen([12.0, -20.0]));
    assert_eq!(editor.item, Some(Item::Bus(bus)), "a click on the spine");
    let (shapes, _) = frame(&mut editor, &engine, &ctx, vec![]);
    assert!(
        wide_inks(&shapes).contains(&t.accent),
        "selected, not shown"
    );

    editor.select_item(None, engine.project());
    let badge = sparksmith_core::schematic::scene::bus(engine.project().bus(bus).ok_or("bus")?)
        .texts
        .first()
        .ok_or("no badge")?
        .bounds(sparksmith_core::library::TextMetric::default());
    let centre = [
        (badge.min[0] + badge.max[0]) / 2.0,
        (badge.min[1] + badge.max[1]) / 2.0,
    ];
    click(&mut editor, &engine, &ctx, screen(centre));
    assert_eq!(editor.item, Some(Item::Bus(bus)), "a click on the badge");

    click(&mut editor, &engine, &ctx, screen([-1.27, -21.27]));
    assert_eq!(
        editor.item,
        Some(Item::BusEntry(entry)),
        "a click on the entry"
    );
    let (_, sent) = frame(
        &mut editor,
        &engine,
        &ctx,
        vec![Event::Key {
            key: egui::Key::Delete,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
    );
    assert!(
        matches!(
            sent,
            Some(Operation::Schematic(SchematicCommand::RemoveBusEntry { entry: e })) if e == entry
        ),
        "{sent:?}"
    );
    Ok(())
}

/// Beta.2 QA BUG-S2-04: a rectangle around the bus and its entry selects
/// the bus.
#[test]
fn a_rectangle_around_a_bus_selects_it() -> TestResult {
    let (engine, bus, _) = with_bus()?;
    let ctx = ctx();
    let mut editor = SchematicEditor::default();
    frame(&mut editor, &engine, &ctx, vec![]);
    drag(
        &mut editor,
        &engine,
        &ctx,
        screen([-15.0, -12.0]),
        screen([25.0, -28.0]),
    );
    assert_eq!(editor.item, Some(Item::Bus(bus)));
    Ok(())
}

/// Beta.2 QA BUG-S2-05: two clicks off one axis draw a bus with one
/// elbow, horizontal first; on one axis, a straight bus.
#[test]
fn the_bus_tool_bends_off_axis_ends_once() -> TestResult {
    let engine = Engine::demo()?;
    let mut editor = SchematicEditor::default();
    assert!(editor.on_tool("bus", &engine).is_none());
    assert!(
        editor
            .bus_tool_click(engine.project(), [0.0, 0.0])
            .is_none()
    );
    let Some(Operation::Schematic(SchematicCommand::AddBus { points, .. })) =
        editor.bus_tool_click(engine.project(), [30.0, 20.0])
    else {
        return Err("no bus".into());
    };
    assert_eq!(
        points,
        vec![pt([0.0, 0.0]), pt([30.0, 0.0]), pt([30.0, 20.0])]
    );
    assert!(
        editor
            .bus_tool_click(engine.project(), [0.0, 0.0])
            .is_none()
    );
    let Some(Operation::Schematic(SchematicCommand::AddBus { points, .. })) =
        editor.bus_tool_click(engine.project(), [30.0, 0.0])
    else {
        return Err("no bus".into());
    };
    assert_eq!(points, vec![pt([0.0, 0.0]), pt([30.0, 0.0])]);
    Ok(())
}

/// Beta.2 QA BUG-S2-05: B arms the Bus tool from the registry, as the
/// other placing tools' keys do.
#[test]
fn b_arms_the_bus_tool() -> TestResult {
    use crate::commands::{Action, Chord, Registry};
    use crate::shell::{RibbonEvent, Workspace};
    let registry = Registry::standard();
    let command = registry
        .for_tool(Workspace::Schematic, "bus")
        .ok_or("no bus command")?;
    assert_eq!(registry.chord(command), Some(Chord::key(egui::Key::B)));
    let Action::Ribbon(Workspace::Schematic, RibbonEvent::Tool(id)) = command.action else {
        return Err("not a tool".into());
    };
    let engine = Engine::demo()?;
    let mut editor = SchematicEditor::default();
    editor.on_tool(id, &engine);
    assert_eq!(editor.tool, Tool::Bus);
    assert!(
        registry
            .for_tool(Workspace::Schematic, "bus-entry")
            .is_some()
    );
    Ok(())
}

/// Beta.2 QA BUG-S2-03: dragging with the Rectangle tool draws the
/// rectangle from the press to the release.
#[test]
fn a_rectangle_is_drawn_by_dragging() -> TestResult {
    let engine = Engine::demo()?;
    let ctx = ctx();
    let mut editor = SchematicEditor::default();
    frame(&mut editor, &engine, &ctx, vec![]);
    assert!(editor.on_tool("draw-rect", &engine).is_none());
    let sent = drag(
        &mut editor,
        &engine,
        &ctx,
        screen([-10.0, -30.0]),
        screen([10.0, -40.0]),
    );
    let rect = sent.iter().find_map(|op| match op {
        Operation::Schematic(SchematicCommand::AddDrawing {
            item: sparksmith_core::SheetItem::Rect { min, max },
            ..
        }) => Some((min.to_mm_f64(), max.to_mm_f64())),
        _ => None,
    });
    let (min, max) = rect.ok_or_else(|| format!("no rectangle: {sent:?}"))?;
    let (x0, x1) = (min[0].min(max[0]), min[0].max(max[0]));
    let (y0, y1) = (min[1].min(max[1]), min[1].max(max[1]));
    assert!((x1 - x0 - 20.0).abs() < 1.5, "{min:?} {max:?}");
    assert!((y1 - y0 - 10.0).abs() < 1.5, "{min:?} {max:?}");
    Ok(())
}
