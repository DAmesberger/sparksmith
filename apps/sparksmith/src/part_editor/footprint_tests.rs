//! Footprint tab behaviour: drawing and picking typed pads, grid drags,
//! pad tools, layer toggles and the inspector rows, each edit committed
//! once through the public `library.edit` command.
use super::footprint_canvas;
use super::*;
use crate::schematic_editor::{mdeg, nm, pt};
use sparksmith_core::library::{
    CornerMask, Hole, HoleShape, MaskRule, PadKind, PadShape, PasteRule,
};

const CANVAS: Rect = Rect {
    min: Pos2::ZERO,
    max: Pos2::new(600.0, 400.0),
};

fn button(pos: Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    }
}

/// One canvas frame over the whole 600 × 400 screen; the drawn texts.
fn canvas_frame(
    editor: &mut PartEditor,
    engine: &Engine,
    ctx: &egui::Context,
    events: Vec<egui::Event>,
) -> Vec<String> {
    let output = crate::test_frame::run(
        ctx,
        egui::RawInput {
            screen_rect: Some(CANVAS),
            events,
            ..Default::default()
        },
        |ui| {
            editor.canvas(ui, engine);
        },
    );
    let mut out = Vec::new();
    fn texts(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => out.push(text.galley.job.text.clone()),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| texts(s, out)),
            _ => {}
        }
    }
    for shape in &output.shapes {
        texts(&shape.shape, &mut out);
    }
    out
}

/// One inspector frame; the drawn texts.
fn inspector_frame(editor: &mut PartEditor, engine: &Engine, ctx: &egui::Context) -> Vec<String> {
    let output = crate::test_frame::run(
        ctx,
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(360.0, 4000.0))),
            ..Default::default()
        },
        |ui| {
            editor.inspector(ui, engine);
        },
    );
    let mut out = Vec::new();
    fn texts(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => out.push(text.galley.job.text.clone()),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| texts(s, out)),
            _ => {}
        }
    }
    for shape in &output.shapes {
        texts(&shape.shape, &mut out);
    }
    out
}

fn footprint_editor(
    ctx: &egui::Context,
    engine: &Engine,
) -> Result<PartEditor, Box<dyn std::error::Error>> {
    fonts::setup_bundled_fonts(ctx);
    let mut editor = PartEditor::default();
    editor.open_first(engine);
    editor.commit(ctx, engine);
    editor.on_tab("footprint");
    canvas_frame(&mut editor, engine, ctx, vec![]);
    Ok(editor)
}

fn pads(editor: &PartEditor) -> Vec<Pad> {
    editor
        .draft
        .as_ref()
        .map(|s| s.footprint.pads.clone())
        .unwrap_or_default()
}

fn click(editor: &mut PartEditor, engine: &Engine, ctx: &egui::Context, at: Pos2) {
    for events in [
        vec![egui::Event::PointerMoved(at)],
        vec![button(at, true)],
        vec![button(at, false)],
    ] {
        canvas_frame(editor, engine, ctx, events);
    }
}

/// Commit the working copy through the engine; returns whether an edit
/// was sent.
fn commit(
    editor: &mut PartEditor,
    engine: &mut Engine,
    ctx: &egui::Context,
) -> sparksmith_core::Result<bool> {
    let Some(operation) = editor.commit(ctx, engine) else {
        return Ok(false);
    };
    engine.apply(engine.revision(), operation)?;
    assert!(editor.commit(ctx, engine).is_none(), "sent once");
    Ok(true)
}

fn committed_pads(engine: &Engine, editor: &PartEditor) -> Option<Vec<Pad>> {
    let id = editor.draft.as_ref()?.ids.footprint;
    match &engine.drafts().get(id)?.definition {
        sparksmith_core::library::Definition::Footprint(f) => Some(f.pads.clone()),
        _ => None,
    }
}

/// Two fingers pan the footprint without zooming; a pinch zooms about the
/// pointer, which keeps its footprint point.
#[test]
fn two_fingers_pan_the_footprint_and_a_pinch_zooms_it() -> Result<(), Box<dyn std::error::Error>> {
    use crate::navigation::tests::swipe;
    let ctx = egui::Context::default();
    let engine = Engine::demo()?;
    let mut editor = footprint_editor(&ctx, &engine)?;
    let at = Pos2::new(380.0, 150.0);
    canvas_frame(
        &mut editor,
        &engine,
        &ctx,
        vec![egui::Event::PointerMoved(at)],
    );
    let before = editor.footprint_view.ok_or("not fitted")?;
    canvas_frame(
        &mut editor,
        &engine,
        &ctx,
        swipe(egui::vec2(-3.0, 5.0), egui::Modifiers::NONE, 3),
    );
    let panned = editor.footprint_view.ok_or("not fitted")?;
    assert_eq!(panned.scale, before.scale, "two fingers must not zoom");
    assert!((panned.pan - before.pan - egui::vec2(-9.0, 15.0)).length() < 1e-3);
    let local = |v: super::symbol_canvas::ViewState| (at - CANVAS.center() - v.pan) / v.scale;
    canvas_frame(&mut editor, &engine, &ctx, vec![egui::Event::Zoom(1.5)]);
    let zoomed = editor.footprint_view.ok_or("not fitted")?;
    assert!((zoomed.scale - 1.5 * panned.scale).abs() < 1e-3);
    assert!((local(zoomed) - local(panned)).length() < 1e-4);
    Ok(())
}

/// The view draws every pad's number and picks a pad by its land: a
/// rotated pad is picked inside its turned outline, not its unturned box.
#[test]
fn the_footprint_view_draws_and_picks_pads_by_their_land() -> Result<(), Box<dyn std::error::Error>>
{
    let ctx = egui::Context::default();
    let engine = Engine::demo()?;
    let mut editor = footprint_editor(&ctx, &engine)?;
    // Turn pad 2 by 90° so its long side runs along x.
    let second = pads(&editor).get(1).cloned().ok_or("two pads")?;
    if let Some(set) = &mut editor.draft {
        let pad = &mut set.footprint.pads[1];
        pad.shape = PadShape::Rect {
            size: pt([0.6, 3.0]),
        };
        pad.rotation_mdeg = mdeg(90.0);
    }
    editor.footprint_view = None;
    let shown = canvas_frame(&mut editor, &engine, &ctx, vec![]);
    for number in ["1", "2"] {
        assert!(shown.iter().any(|t| t == number), "{number} in {shown:?}");
    }
    let at = |e: &PartEditor, p: Point| footprint_canvas::screen(e, CANVAS, p).ok_or("not fitted");
    // Inside the turned land, outside the unturned one: picks pad 2.
    let inside = at(&editor, [second.position()[0] + 1.2, second.position()[1]])?;
    click(&mut editor, &engine, &ctx, inside);
    assert_eq!(editor.selected_pad, Some(second.id));
    assert_eq!(editor.selected, Some(TerminalId(2)));
    // Inside the unturned box only: nothing is picked.
    let outside = at(&editor, [second.position()[0], second.position()[1] + 1.2])?;
    click(&mut editor, &engine, &ctx, outside);
    assert_eq!(editor.selected_pad, None);
    Ok(())
}

/// A drag moves the picked pad on the footprint grid and commits once,
/// as one undoable edit.
#[test]
fn dragging_a_pad_snaps_to_the_footprint_grid_and_commits_once()
-> Result<(), Box<dyn std::error::Error>> {
    let ctx = egui::Context::default();
    let mut engine = Engine::demo()?;
    let mut editor = footprint_editor(&ctx, &engine)?;
    let first = pads(&editor).first().cloned().ok_or("a pad")?;
    let at = |e: &PartEditor, p: Point| footprint_canvas::screen(e, CANVAS, p).ok_or("not fitted");
    let from = at(&editor, first.position.to_mm_f64())?;
    let to = at(
        &editor,
        [first.position()[0] - 0.413, first.position()[1] + 0.271],
    )?;
    for events in [
        vec![egui::Event::PointerMoved(from)],
        vec![button(from, true)],
        vec![egui::Event::PointerMoved(from + (to - from) * 0.5)],
        vec![egui::Event::PointerMoved(to)],
    ] {
        canvas_frame(&mut editor, &engine, &ctx, events);
    }
    assert!(
        editor.commit(&ctx, &engine).is_none(),
        "nothing commits mid-drag"
    );
    canvas_frame(&mut editor, &engine, &ctx, vec![button(to, false)]);
    let moved = pads(&editor).first().map(|p| p.position()).ok_or("a pad")?;
    let on_grid = |v: f64| ((v / 0.05).round() * 0.05 - v).abs() < 1e-9;
    assert!(on_grid(moved[0]) && on_grid(moved[1]), "{moved:?}");
    assert!(
        (moved[0] - (first.position()[0] - 0.4)).abs() < 0.051,
        "{moved:?}"
    );
    assert!(commit(&mut editor, &mut engine, &ctx)?);
    let stored = committed_pads(&engine, &editor).ok_or("committed")?;
    assert_eq!(stored[0].position(), moved);
    engine.undo()?;
    editor.commit(&ctx, &engine);
    assert_eq!(
        pads(&editor).first().map(|p| p.position),
        Some(first.position)
    );
    Ok(())
}

/// Every typed pad property the inspector edits commits through
/// `library.edit` and reloads unchanged: shape, rotation, kind, hole,
/// mask and paste.
#[test]
fn typed_pad_edits_round_trip_through_the_engine() -> Result<(), Box<dyn std::error::Error>> {
    let ctx = egui::Context::default();
    let mut engine = Engine::demo()?;
    let mut editor = footprint_editor(&ctx, &engine)?;
    if let Some(set) = &mut editor.draft {
        let pad = &mut set.footprint.pads[0];
        footprint_geometry::set_shape(
            pad,
            PadShape::RoundRect {
                size: pt([1.2, 1.6]),
                radius_ratio: 0.25,
                max_radius_nm: Some(nm(0.2)),
                corners: CornerMask {
                    top_left: true,
                    top_right: false,
                    bottom_right: false,
                    bottom_left: true,
                },
            },
        );
        pad.rotation_mdeg = pad.shape.canonical_rotation(mdeg(450.0));
        pad.mask = MaskRule::Expansion(nm(0.1));
        pad.paste = PasteRule::Reduction(nm(0.05));
        let pad = &mut set.footprint.pads[1];
        footprint_geometry::set_kind(pad, PadKind::PlatedThrough, None);
        footprint_geometry::set_shape(
            pad,
            PadShape::Oblong {
                size: pt([1.6, 2.4]),
            },
        );
        pad.hole = Some(Hole {
            shape: HoleShape::Slot {
                width_nm: nm(0.6),
                length_nm: nm(1.2),
                angle_mdeg: mdeg(90.0),
            },
            plated: true,
            offset: pt([0.0, 0.1]),
        });
        set.footprint.datum.rotation_mdeg = mdeg(90.0);
    }
    let edited = pads(&editor);
    assert_eq!(edited[0].rotation_deg(), 90.0, "450° is canonical 90°");
    assert!(commit(&mut editor, &mut engine, &ctx)?);
    assert_eq!(committed_pads(&engine, &editor), Some(edited.clone()));
    assert_eq!(
        pads(&editor),
        edited,
        "the working copy reloads what was stored"
    );
    // The inspector shows the typed rows of the selected pad; Mask and
    // paste opens on a click.
    editor.selected_pad = Some(edited[1].id);
    click_text(&mut editor, &engine, &ctx, "MASK AND PASTE")?;
    let shown = inspector_frame(&mut editor, &engine, &ctx);
    for text in [
        "Kind",
        "Plated through-hole",
        "Shape",
        "Oblong",
        "Hole",
        "Slot",
        "Mask",
        "Paste",
        "Plated",
        "All copper layers",
    ] {
        assert!(shown.iter().any(|t| t == text), "{text} in {shown:?}");
    }
    Ok(())
}

/// The Hole and Fiducial tools add pads that land no terminal, and a
/// copper pad for an already landed terminal lands none either; the pad
/// selector reaches them and Remove pad takes only the selected pad.
#[test]
fn pad_tools_add_terminal_less_pads_and_remove_the_selected_one()
-> Result<(), Box<dyn std::error::Error>> {
    let ctx = egui::Context::default();
    let mut engine = Engine::demo()?;
    let mut editor = footprint_editor(&ctx, &engine)?;
    let before = pads(&editor);
    editor.on_tool("pad-npth", &engine);
    editor.on_tool("pad-fiducial", &engine);
    editor.on_tool("pad-pth", &engine);
    let after = pads(&editor);
    assert_eq!(after.len(), before.len() + 3);
    let added = &after[before.len()..];
    assert_eq!(
        added
            .iter()
            .map(|p| (p.kind, p.terminal.is_some()))
            .collect::<Vec<_>>(),
        vec![
            (PadKind::NonPlatedHole, false),
            (PadKind::Fiducial, false),
            // The selected terminal already has a pad: the new copper pad
            // lands none rather than a second, inferred one.
            (PadKind::PlatedThrough, false),
        ]
    );
    assert_eq!(added[0].number, "MH1");
    assert_eq!(added[1].number, "FID1");
    assert!(
        before.iter().all(|p| p.number != added[2].number),
        "a new pad's number repeats no existing pad's"
    );
    // New pads land clear of the others.
    for pair in after.windows(2) {
        assert!(!pair[0].bounds().intersects(&pair[1].bounds()) || pair[0].id == pair[1].id);
    }
    assert!(commit(&mut editor, &mut engine, &ctx)?);
    assert_eq!(committed_pads(&engine, &editor), Some(after.clone()));
    // The hole is selectable from the inspector's pad list.
    editor.selected_pad = Some(added[0].id);
    let shown = inspector_frame(&mut editor, &engine, &ctx);
    assert!(
        shown.iter().any(|t| t == "MH1 · Non-plated hole"),
        "{shown:?}"
    );
    editor.on_tool("remove-pad", &engine);
    let left = pads(&editor);
    assert_eq!(left.len(), after.len() - 1);
    assert!(left.iter().all(|p| p.id != added[0].id));
    assert!(commit(&mut editor, &mut engine, &ctx)?);
    Ok(())
}

/// The ribbon's layer toggles show and hide the display-only overlays and
/// drawings; nothing in the document changes.
#[test]
fn layer_toggles_change_the_view_only() -> Result<(), Box<dyn std::error::Error>> {
    let ctx = egui::Context::default();
    let engine = Engine::demo()?;
    let mut editor = footprint_editor(&ctx, &engine)?;
    let selected = |editor: &mut PartEditor| {
        editor
            .ribbon(&engine)
            .groups
            .iter()
            .flat_map(|g| g.tools.iter())
            .find(|t| t.id == "fp-mask")
            .map(|t| t.selected)
    };
    assert_eq!(selected(&mut editor), Some(true));
    let draft = editor.draft.clone();
    editor.on_tool("fp-mask", &engine);
    assert_eq!(selected(&mut editor), Some(false));
    assert!(!editor.footprint_layers.mask);
    assert_eq!(editor.draft, draft);
    assert!(editor.commit(&ctx, &engine).is_none());
    Ok(())
}

/// Blocking findings come before lint and name pads by number; the
/// footprint's issue slot counts the blocker, and locating the issue
/// selects the pad it names on the Footprint tab.
#[test]
fn findings_are_grouped_and_locating_one_selects_the_pad() -> Result<(), Box<dyn std::error::Error>>
{
    let ctx = egui::Context::default();
    let mut engine = Engine::demo()?;
    let mut editor = footprint_editor(&ctx, &engine)?;
    let pad = {
        let set = editor.draft.as_mut().ok_or("draft")?;
        let pad = set.footprint.pads.first_mut().ok_or("a pad")?;
        pad.terminal = None;
        pad.number = "7".into();
        pad.id
    };
    assert!(commit(&mut editor, &mut engine, &ctx)?);
    let listed = editor.listed_findings(&engine);
    let blocking = listed.iter().take_while(|f| f.blocking).count();
    assert!(
        listed.iter().skip(blocking).all(|f| !f.blocking),
        "errors first"
    );
    let finding = listed
        .iter()
        .find(|f| f.blocking && f.text.starts_with("Pad 7 "))
        .ok_or("the pad's finding, by number")?
        .clone();
    let slot = editor
        .inspector_card(&engine)
        .issues
        .ok_or("an issue slot")?;
    assert!(slot.counts.error >= 1, "{slot:?}");
    editor.on_tab("symbol");
    editor.selected_pad = None;
    assert!(crate::issues::Locate::locate(
        &mut editor,
        &engine,
        &finding.objects
    ));
    assert_eq!(editor.selected_pad, Some(pad));
    assert!(editor.view == View::Footprint, "the Footprint tab");
    Ok(())
}

/// One inspector frame with input; the drawn texts with their rects, and
/// the clipboard text the frame produced.
fn inspector_input(
    editor: &mut PartEditor,
    engine: &Engine,
    ctx: &egui::Context,
    events: Vec<egui::Event>,
) -> (Vec<(String, Rect)>, Vec<String>) {
    let output = crate::test_frame::run(
        ctx,
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(360.0, 4000.0))),
            events,
            ..Default::default()
        },
        |ui| {
            editor.inspector(ui, engine);
        },
    );
    fn texts(shape: &egui::Shape, out: &mut Vec<(String, Rect)>) {
        match shape {
            egui::Shape::Text(text) => out.push((
                text.galley.job.text.clone(),
                Rect::from_min_size(text.pos, text.galley.size()),
            )),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| texts(s, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for shape in &output.shapes {
        texts(&shape.shape, &mut out);
    }
    let copied = output
        .platform_output
        .commands
        .iter()
        .filter_map(|c| match c {
            egui::OutputCommand::CopyText(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    (out, copied)
}

/// One home for a problem: the card shows a pad's blocking finding only as
/// its issue slot's count, never as text, and locating the finding (what
/// an Issues row does, its rows being buttons) selects the pad on the
/// Footprint tab from any tab.
#[test]
fn a_finding_shows_as_the_slot_count_and_locates_its_pad() -> Result<(), Box<dyn std::error::Error>>
{
    let ctx = egui::Context::default();
    let mut engine = Engine::demo()?;
    let mut editor = footprint_editor(&ctx, &engine)?;
    let pad = {
        let set = editor.draft.as_mut().ok_or("draft")?;
        let pad = set.footprint.pads.first_mut().ok_or("a pad")?;
        pad.terminal = None;
        pad.number = "7".into();
        pad.id
    };
    assert!(commit(&mut editor, &mut engine, &ctx)?);
    let (shown, _) = inspector_input(&mut editor, &engine, &ctx, vec![]);
    assert!(
        !shown.iter().any(|(t, _)| t.starts_with("Pad 7 ")),
        "no finding text in the card: {shown:?}"
    );
    let objects = editor
        .listed_findings(&engine)
        .into_iter()
        .find(|f| f.blocking && f.text.starts_with("Pad 7 "))
        .ok_or("the pad's finding")?
        .objects;
    let slot = editor
        .inspector_card(&engine)
        .issues
        .ok_or("an issue slot")?;
    assert!(slot.counts.error >= 1, "{slot:?}");
    for tab in ["details", "symbol", "mapping", "model"] {
        editor.on_tab(tab);
        editor.selected_pad = None;
        assert!(crate::issues::Locate::locate(
            &mut editor,
            &engine,
            &objects
        ));
        assert_eq!(editor.selected_pad, Some(pad), "from {tab}");
        assert!(editor.view == View::Footprint, "the Footprint tab");
    }
    Ok(())
}

/// B-f: the Terminals list and the Pad card show one selection. With no
/// pad selected the card is the footprint's own; a terminal's row selects
/// its pad (the Pad card follows), and a terminal without a pad selects
/// only the terminal, never another terminal's pad.
#[test]
fn the_terminals_list_and_the_pad_card_agree() -> Result<(), Box<dyn std::error::Error>> {
    let ctx = egui::Context::default();
    let mut engine = Engine::demo()?;
    let mut editor = footprint_editor(&ctx, &engine)?;
    // Pad 2 lands no terminal; terminal 2 has no pad.
    let (first, second) = {
        let set = editor.draft.as_mut().ok_or("draft")?;
        let [a, b] = set.footprint.pads.as_mut_slice() else {
            return Err("two pads".into());
        };
        b.terminal = None;
        (a.id, b.id)
    };
    assert!(commit(&mut editor, &mut engine, &ctx)?);
    let set = editor.draft.as_ref().ok_or("draft")?;
    let names: Vec<(TerminalId, String)> = set
        .component
        .terminals
        .iter()
        .map(|t| (t.id, t.name.clone()))
        .collect();
    let [(one, one_name), (two, two_name)] = names.as_slice() else {
        return Err("two terminals".into());
    };
    // The unmapped pad selected on the canvas: its own card.
    editor.selected = Some(*one);
    editor.selected_pad = Some(second);
    assert_eq!(editor.inspected_pad(), Some(second));
    let (shown, _) = inspector_input(&mut editor, &engine, &ctx, vec![]);
    assert!(!shown.iter().any(|(t, _)| t == "TERMINALS"), "the Pad card");
    // Nothing selected: the footprint card and its Terminals list, each
    // row with the pads that land it.
    editor.selected_pad = None;
    assert_eq!(editor.inspected_pad(), None, "no pad is inferred");
    let (shown, _) = inspector_input(&mut editor, &engine, &ctx, vec![]);
    for text in ["FOOTPRINT", "TERMINALS", "no pad"] {
        assert!(shown.iter().any(|(t, _)| t == text), "{text} in {shown:?}");
    }
    let label = |shown: &[(String, Rect)], name: &str| {
        let below = shown.iter().find(|(t, _)| t == "TERMINALS")?.1.bottom();
        shown
            .iter()
            .find(|(t, r)| t == name && r.top() > below)
            .map(|(_, r)| r.center())
    };
    let at = label(&shown, one_name).ok_or("terminal 1's row")?;
    for events in [
        vec![egui::Event::PointerMoved(at)],
        vec![button(at, true)],
        vec![button(at, false)],
    ] {
        inspector_input(&mut editor, &engine, &ctx, events);
    }
    assert_eq!(editor.selected, Some(*one));
    assert_eq!(editor.inspected_pad(), Some(first), "its pad's card");
    // Terminal 2 has no pad: only the terminal is selected.
    editor.selected_pad = None;
    let (shown, _) = inspector_input(&mut editor, &engine, &ctx, vec![]);
    let at = label(&shown, two_name).ok_or("terminal 2's row")?;
    for events in [
        vec![egui::Event::PointerMoved(at)],
        vec![button(at, true)],
        vec![button(at, false)],
    ] {
        inspector_input(&mut editor, &engine, &ctx, events);
    }
    assert_eq!(editor.selected, Some(*two));
    assert_eq!(editor.inspected_pad(), None);
    // Remove pad has nothing to take.
    let before = pads(&editor);
    editor.on_tool("remove-pad", &engine);
    assert_eq!(pads(&editor), before);
    Ok(())
}

/// B-i: the Mapping canvas links mapped rows only; an unmapped row reads
/// "Unmapped" with no link drawn.
#[test]
fn the_mapping_canvas_draws_no_link_for_an_unmapped_row() -> Result<(), Box<dyn std::error::Error>>
{
    let ctx = egui::Context::default();
    let mut engine = Engine::demo()?;
    let mut editor = footprint_editor(&ctx, &engine)?;
    editor.on_tab("mapping");
    let links = |editor: &mut PartEditor, engine: &Engine| {
        let output = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(CANVAS),
                ..Default::default()
            },
            |ui| {
                editor.canvas(ui, engine);
            },
        );
        fn count(shape: &egui::Shape) -> usize {
            match shape {
                egui::Shape::LineSegment { .. } => 1,
                egui::Shape::Vec(shapes) => shapes.iter().map(count).sum(),
                _ => 0,
            }
        }
        output.shapes.iter().map(|s| count(&s.shape)).sum::<usize>()
    };
    let mapped = links(&mut editor, &engine);
    let set = editor.draft.as_mut().ok_or("draft")?;
    let terminals = set.package.terminals.len();
    let first = set
        .package
        .terminals
        .first()
        .ok_or("a package terminal")?
        .id;
    set.binding.mappings.retain(|m| m.package_terminal != first);
    assert!(commit(&mut editor, &mut engine, &ctx)?);
    let unmapped = links(&mut editor, &engine);
    assert!(mapped >= terminals, "{mapped} links for {terminals} rows");
    assert_eq!(unmapped, mapped - 1, "one link fewer");
    Ok(())
}

/// One inspector frame of `editor` with a click on the drawn text `text`.
fn click_text(
    editor: &mut PartEditor,
    engine: &Engine,
    ctx: &egui::Context,
    text: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let (shown, _) = inspector_input(editor, engine, ctx, vec![]);
    let at = shown
        .iter()
        .find(|(t, _)| t == text)
        .map(|(_, r)| r.center())
        .ok_or_else(|| {
            format!(
                "{text} in {:?}",
                shown.iter().map(|(t, _)| t).collect::<Vec<_>>()
            )
        })?;
    for events in [
        vec![egui::Event::PointerMoved(at)],
        vec![button(at, true)],
        vec![button(at, false)],
    ] {
        inspector_input(editor, engine, ctx, events);
    }
    Ok(())
}

/// One inspector frame; the operation it returned and the drawn texts.
fn inspector_op(
    editor: &mut PartEditor,
    engine: &Engine,
    ctx: &egui::Context,
    events: Vec<egui::Event>,
) -> (Option<Operation>, Vec<(String, Rect)>) {
    let mut operation = None;
    let output = crate::test_frame::run(
        ctx,
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(360.0, 1081.0))),
            events,
            ..Default::default()
        },
        |ui| {
            operation = editor.inspector(ui, engine);
        },
    );
    fn texts(shape: &egui::Shape, out: &mut Vec<(String, Rect)>) {
        match shape {
            egui::Shape::Text(text) => out.push((
                text.galley.job.text.clone(),
                Rect::from_min_size(text.pos, text.galley.size()),
            )),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| texts(s, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for shape in &output.shapes {
        texts(&shape.shape, &mut out);
    }
    (operation, out)
}

/// Click the button labelled `label` in the inspector; the operation the
/// release frame returned.
fn press(
    editor: &mut PartEditor,
    engine: &Engine,
    ctx: &egui::Context,
    label: &str,
) -> Result<Option<Operation>, Box<dyn std::error::Error>> {
    let (_, shown) = inspector_op(editor, engine, ctx, vec![]);
    let at = shown
        .iter()
        .find(|(t, _)| t == label)
        .map(|(_, r)| r.center())
        .ok_or_else(|| {
            format!(
                "{label} in {:?}",
                shown.iter().map(|(t, _)| t).collect::<Vec<_>>()
            )
        })?;
    inspector_op(editor, engine, ctx, vec![egui::Event::PointerMoved(at)]);
    inspector_op(editor, engine, ctx, vec![button(at, true)]);
    Ok(inspector_op(editor, engine, ctx, vec![button(at, false)]).0)
}

fn texts_of(shown: &[(String, Rect)]) -> Vec<&str> {
    shown.iter().map(|(t, _)| t.as_str()).collect()
}

/// Pads of a sketched footprint that land no terminal yet: the footprint
/// card offers Assign by
/// number, whose dialog lists each pad's terminal and sends one confirmed
/// `library.assign_terminals`, then closes with a toast.
#[test]
fn assign_by_number_is_a_dialog_with_one_command() -> Result<(), Box<dyn std::error::Error>> {
    use sparksmith_core::library::{Definition, DraftEdit};
    let ctx = egui::Context::default();
    let mut engine = Engine::demo()?;
    let mut editor = footprint_editor(&ctx, &engine)?;
    let set = editor.draft.as_ref().ok_or("draft")?;
    // A sketched footprint (the card counts unassigned pads only there)
    // whose pads land no terminal yet.
    let mut footprint = set.footprint.clone();
    footprint.source = Some(Box::default());
    for pad in &mut footprint.pads {
        pad.terminal = None;
    }
    let meta = engine
        .drafts()
        .get(set.ids.footprint)
        .ok_or("the footprint draft")?
        .meta
        .clone();
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Edit {
            edits: vec![DraftEdit {
                id: set.ids.footprint,
                meta,
                definition: Definition::Footprint(footprint),
            }],
        }),
    )?;
    editor.commit(&ctx, &engine);
    editor.selected_pad = None;
    let (_, shown) = inspector_op(&mut editor, &engine, &ctx, vec![]);
    assert!(
        texts_of(&shown).contains(&"2 pads unassigned"),
        "{:?}",
        texts_of(&shown)
    );
    assert!(press(&mut editor, &engine, &ctx, "Assign by number…")?.is_none());
    assert!(editor.template_picker.is_assigning());
    let (_, shown) = inspector_op(&mut editor, &engine, &ctx, vec![]);
    let texts = texts_of(&shown);
    for text in [
        "Assign pads by number",
        "Pad 1",
        "→ terminal 1",
        "Assign 2 pads",
    ] {
        assert!(texts.contains(&text), "{text} in {texts:?}");
    }
    let operation = press(&mut editor, &engine, &ctx, "Assign 2 pads")?.ok_or("sent")?;
    assert!(
        matches!(
            operation,
            Operation::Library(LibraryCommand::AssignTerminals { confirm: true, .. })
        ),
        "{operation:?}"
    );
    engine.apply(engine.revision(), operation)?;
    let _ = crate::kit::toast::take_posted(&ctx);
    editor.commit(&ctx, &engine);
    inspector_op(&mut editor, &engine, &ctx, vec![]);
    assert!(
        !editor.template_picker.is_assigning(),
        "closed once applied"
    );
    let posted = crate::kit::toast::take_posted(&ctx);
    assert!(
        posted.iter().any(|p| p.text == "Assigned 2 pads"),
        "{posted:?}"
    );
    assert!(
        committed_pads(&engine, &editor)
            .ok_or("pads")?
            .iter()
            .all(|p| p.terminal.is_some())
    );
    Ok(())
}

/// An armed sketch tool replaces Properties with its tool card (name, key,
/// its options and one hint); Done returns to Select and the card.
#[test]
fn an_armed_pad_tool_shows_its_tool_card() -> Result<(), Box<dyn std::error::Error>> {
    use super::footprint_tools::FootprintTool;
    use sparksmith_core::library::footprint_source::PadTemplate;
    let ctx = egui::Context::default();
    let engine = Engine::demo()?;
    let mut editor = footprint_editor(&ctx, &engine)?;
    if let Some(set) = &mut editor.draft {
        set.footprint.pads.clear();
    }
    editor.footprint_arm(FootprintTool::Pad(PadTemplate::Rect));
    assert_eq!(editor.footprint_subject(), crate::kit::card::Subject::Tool);
    let (_, shown) = inspector_op(&mut editor, &engine, &ctx, vec![]);
    let texts = texts_of(&shown);
    for text in ["Pad · rectangle", "N", "Done", "Kind", "Side", "Size"] {
        assert!(texts.contains(&text), "{text} in {texts:?}");
    }
    assert!(!texts.contains(&"FOOTPRINT"), "{texts:?}");
    press(&mut editor, &engine, &ctx, "Done")?;
    assert_eq!(editor.footprint_tool.armed(), FootprintTool::Select);
    assert_eq!(
        editor.footprint_subject(),
        crate::kit::card::Subject::Properties
    );
    Ok(())
}

/// The Mapping card is one table, designation and terminal, with no
/// internal "Package n" labels; the canvas still names pads by number.
#[test]
fn the_mapping_card_is_one_table() -> Result<(), Box<dyn std::error::Error>> {
    let ctx = egui::Context::default();
    let engine = Engine::demo()?;
    let mut editor = footprint_editor(&ctx, &engine)?;
    editor.on_tab("mapping");
    let (_, shown) = inspector_op(&mut editor, &engine, &ctx, vec![]);
    let texts = texts_of(&shown);
    for text in ["PACKAGE TERMINALS", "DESIGNATION", "TERMINAL"] {
        assert!(texts.contains(&text), "{text} in {texts:?}");
    }
    assert!(
        !texts.iter().any(|t| t.starts_with("Package ")),
        "{texts:?}"
    );
    Ok(())
}

/// R6-8: a long Mapping table shows eight rows, "8 of n" and "Show all ›"
/// (the Footprint card's terminal list), not a scroll box without a count;
/// Show all lists every row.
#[test]
fn a_long_mapping_table_is_bounded_with_show_all() -> Result<(), Box<dyn std::error::Error>> {
    let ctx = egui::Context::default();
    let engine = Engine::demo()?;
    let mut editor = footprint_editor(&ctx, &engine)?;
    let set = editor.draft.as_mut().ok_or("draft")?;
    let first = set
        .package
        .terminals
        .iter()
        .map(|t| t.id.0)
        .max()
        .unwrap_or(0);
    for n in 1..=12u32 {
        set.package
            .terminals
            .push(sparksmith_core::library::PackageTerminal {
                id: sparksmith_core::PackageTerminalId(first + n),
                designation: format!("X{n}"),
            });
    }
    let total = set.package.terminals.len();
    editor.on_tab("mapping");
    let (_, shown) = inspector_op(&mut editor, &engine, &ctx, vec![]);
    let texts = texts_of(&shown);
    let count = format!("8 of {total}");
    for text in [count.as_str(), "Show all \u{203a}"] {
        assert!(texts.contains(&text), "{text} in {texts:?}");
    }
    assert!(!texts.contains(&"X12"), "{texts:?}");
    press(&mut editor, &engine, &ctx, "Show all \u{203a}")?;
    let (_, shown) = inspector_op(&mut editor, &engine, &ctx, vec![]);
    let texts = texts_of(&shown);
    assert!(texts.contains(&"X12"), "{texts:?}");
    assert!(!texts.contains(&count.as_str()), "{texts:?}");
    Ok(())
}

/// Locate on the component's tabs: a pad shows the Footprint tab with it
/// selected, a package terminal shows the Mapping tab with its terminal,
/// the package itself the 3D tab; others are not this editor's.
#[test]
fn issues_locate_their_objects_on_the_component_tabs() -> Result<(), Box<dyn std::error::Error>> {
    use sparksmith_core::ObjectRef;
    let ctx = egui::Context::default();
    let engine = Engine::demo()?;
    let mut editor = footprint_editor(&ctx, &engine)?;
    let set = editor.draft.as_ref().ok_or("draft")?.clone();
    let pad = set.footprint.pads.get(1).ok_or("pad 2")?;
    let physical = set.package.terminals.get(1).ok_or("terminal 2")?;
    editor.on_tab("symbol");
    editor.selected_pad = None;
    assert!(editor.locate_footprint(&[ObjectRef::LibraryObject {
        definition: set.ids.footprint,
        local: pad.id.0,
    }]));
    assert!(editor.view == View::Footprint);
    assert_eq!(editor.selected_pad, Some(pad.id));
    let package_terminal = ObjectRef::LibraryObject {
        definition: set.ids.package,
        local: physical.id.0,
    };
    assert!(!editor.locate_footprint(std::slice::from_ref(&package_terminal)));
    editor.selected = None;
    assert!(editor.locate_mapping(&[package_terminal]));
    assert!(editor.view == View::Mapping);
    assert_eq!(editor.selected, set.binding.terminal_of(physical.id));
    assert!(editor.locate_model(&[ObjectRef::Definition {
        id: set.ids.package
    }]));
    assert!(editor.view == View::Model);
    let elsewhere = [ObjectRef::Net { id: 1 }];
    assert!(!editor.locate_footprint(&elsewhere));
    assert!(!editor.locate_mapping(&elsewhere));
    assert!(!editor.locate_model(&elsewhere));
    Ok(())
}

fn committed_footprint(
    engine: &Engine,
    editor: &PartEditor,
) -> Option<sparksmith_core::library::FootprintDefinition> {
    let id = editor.draft.as_ref()?.ids.footprint;
    match &engine.drafts().get(id)?.definition {
        sparksmith_core::library::Definition::Footprint(f) => Some(f.clone()),
        _ => None,
    }
}

/// Beta.2 QA BUG-S5-05: an explicit footprint had no way to draw or edit
/// its courtyard, silkscreen or assembly drawing, and those layers could
/// not be chosen. The Draw group draws a rectangle on the chosen layer,
/// picks a drawing, moves it to another layer and removes it, each change
/// committed once through `library.edit`.
#[test]
fn an_explicit_footprint_draws_and_edits_courtyard_silk_and_assembly()
-> Result<(), Box<dyn std::error::Error>> {
    use sparksmith_core::library::graphics::{DrawingLayer, Item};
    let ctx = egui::Context::default();
    let mut engine = Engine::demo()?;
    let mut editor = footprint_editor(&ctx, &engine)?;
    assert!(
        editor
            .draft
            .as_ref()
            .is_some_and(|s| s.footprint.source.is_none()),
        "the demo footprint is explicit"
    );
    let tools: Vec<(&str, bool)> = editor
        .ribbon(&engine)
        .groups
        .iter()
        .filter(|g| g.label == "Draw")
        .flat_map(|g| g.tools.iter().map(|t| (t.id, t.enabled)))
        .collect();
    for id in [
        "fp-draw-line",
        "fp-draw-rect",
        "fp-draw-on-silk",
        "fp-draw-on-courtyard",
        "fp-draw-on-assembly",
    ] {
        assert!(tools.contains(&(id, true)), "{id} in {tools:?}");
    }
    assert!(tools.contains(&("fp-draw-remove", false)), "{tools:?}");
    let before = editor
        .draft
        .as_ref()
        .map(|s| s.footprint.graphics.len())
        .unwrap_or_default();
    // A courtyard rectangle from two clicks, well outside the lands.
    editor.on_tool("fp-draw-on-courtyard", &engine);
    editor.on_tool("fp-draw-rect", &engine);
    let at = |e: &PartEditor, p: Point| footprint_canvas::screen(e, CANVAS, p).ok_or("not fitted");
    let lands = pads(&editor)
        .iter()
        .map(|p| p.bounds())
        .reduce(|a, b| a.union(b))
        .ok_or("pads")?;
    let grid = engine.drafts().grid.footprint_mm();
    let out = |v: f64, by: f64| ((v + by) / grid).round() * grid;
    let (a, b) = (
        [out(lands.min[0], -0.5), out(lands.min[1], -0.5)],
        [out(lands.max[0], 0.5), out(lands.max[1], 0.5)],
    );
    let (pa, pb) = (at(&editor, a)?, at(&editor, b)?);
    click(&mut editor, &engine, &ctx, pa);
    click(&mut editor, &engine, &ctx, pb);
    let graphics = editor
        .draft
        .as_ref()
        .map(|s| s.footprint.graphics.clone())
        .unwrap_or_default();
    assert_eq!(graphics.len(), before + 1, "{graphics:?}");
    let drawn = graphics.last().ok_or("drawn")?;
    assert_eq!(drawn.layer, DrawingLayer::Courtyard);
    let Item::Shape { shape, .. } = &drawn.item else {
        return Err("a shape".into());
    };
    assert!(shape.to_mm().is_closed(), "a courtyard is closed");
    let bounds = shape.to_mm().bounds(0.0);
    assert!(
        (bounds.size()[0] - (b[0] - a[0])).abs() < 1e-6,
        "{bounds:?}"
    );
    assert!(commit(&mut editor, &mut engine, &ctx)?);
    let stored = committed_footprint(&engine, &editor).ok_or("stored")?;
    assert!(
        stored
            .graphics
            .iter()
            .any(|g| g.id == drawn.id && g.layer == DrawingLayer::Courtyard)
    );
    // Pick it by its edge with no tool armed, move it to the silkscreen.
    editor.on_tool("fp-draw-rect", &engine);
    assert_eq!(editor.footprint_draw.tool, None, "a second press disarms");
    editor.footprint_draw.selected = None;
    let edge = at(&editor, [(a[0] + b[0]) / 2.0, b[1]])?;
    click(&mut editor, &engine, &ctx, edge);
    assert_eq!(editor.footprint_draw.selected, Some(drawn.id));
    editor.on_tool("fp-draw-on-silk", &engine);
    assert!(commit(&mut editor, &mut engine, &ctx)?);
    let stored = committed_footprint(&engine, &editor).ok_or("stored")?;
    assert!(
        stored
            .graphics
            .iter()
            .any(|g| g.id == drawn.id && g.layer == DrawingLayer::Silkscreen)
    );
    // Remove drawing takes it out.
    editor.on_tool("fp-draw-remove", &engine);
    assert!(commit(&mut editor, &mut engine, &ctx)?);
    let stored = committed_footprint(&engine, &editor).ok_or("stored")?;
    assert!(stored.graphics.iter().all(|g| g.id != drawn.id));
    assert_eq!(stored.graphics.len(), before);
    Ok(())
}
