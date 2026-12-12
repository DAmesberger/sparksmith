//! Unit & interaction tests for Schematic dashed blocks, external port crossing
//! detection, whole-block drag, instancing, and the Block Inspector card.
use super::super::{Subject, Tool};
use super::*;
use egui::{Event, Key, Modifiers, PointerButton, Pos2, Rect, pos2, vec2};
use sparksmith_core::instances::blocks::BlockCommand;
use sparksmith_core::{Endpoint, Outcome, TerminalId};
use sparksmith_ui::fonts;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn frame(
    editor: &mut SchematicEditor,
    engine: &Engine,
    ctx: &egui::Context,
    events: Vec<Event>,
    modifiers: Modifiers,
) -> Option<Operation> {
    let mut sent = None;
    let mut all = vec![Event::ModifiersChanged(modifiers)];
    all.extend(events);
    crate::test_frame::run(
        ctx,
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 800.0))),
            events: all,
            ..Default::default()
        },
        |ui| sent = editor.canvas(ui, engine),
    );
    sent
}

fn button(at: Pos2, which: PointerButton, pressed: bool, modifiers: Modifiers) -> Event {
    Event::PointerButton {
        pos: at,
        button: which,
        pressed,
        modifiers,
    }
}

fn click(
    editor: &mut SchematicEditor,
    engine: &Engine,
    ctx: &egui::Context,
    at: Pos2,
) -> Vec<Operation> {
    let mut sent = Vec::new();
    for events in [
        vec![Event::PointerMoved(at)],
        vec![button(at, PointerButton::Primary, true, Modifiers::NONE)],
        vec![button(at, PointerButton::Primary, false, Modifiers::NONE)],
    ] {
        sent.extend(frame(editor, engine, ctx, events, Modifiers::NONE));
    }
    sent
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
        vec![button(from, PointerButton::Primary, true, Modifiers::NONE)],
        vec![Event::PointerMoved(from + (to - from) * 0.5)],
        vec![Event::PointerMoved(to)],
        vec![button(to, PointerButton::Primary, false, Modifiers::NONE)],
    ] {
        sent.extend(frame(editor, engine, ctx, events, Modifiers::NONE));
    }
    sent
}

fn press(key: Key) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    }
}

fn screen(p: Point) -> Pos2 {
    pos2(400.0 + p[0] as f32 * 12.0, 400.0 - p[1] as f32 * 12.0)
}

struct Sheet {
    editor: SchematicEditor,
    engine: Engine,
    ctx: egui::Context,
    r1: Id,
    r2: Id,
    r3: Id,
    internal_wire: Id,
    external_wire: Id,
}

impl Sheet {
    /// Demo sheet with R1 and R2 wired together (internal net), plus R3 at
    /// (30, 15) wired from R2 pin 2 (external net).
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let mut engine = Engine::demo()?;
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let r1 = engine.project().instances[0].id;
        let r2 = engine.project().instances[1].id;
        let internal_wire = engine.project().wires[0].id;

        let like = engine.project().instances[1].clone();
        let Outcome::InstancePlaced { instance: r3, .. } = engine.apply(
            engine.revision(),
            Operation::Instance(sparksmith_core::InstanceCommand::Place(
                sparksmith_core::instances::NewInstance {
                    sheet: None,
                    component: like.component,
                    designator: None,
                    properties: Vec::new(),
                    representation: Some(like.representation),
                    unit: Some(sparksmith_core::UnitId(1)),
                    position: Some(crate::schematic_editor::pt([30.0, 15.0])),
                    physical: like.physical,
                },
            )),
        )?
        else {
            return Err("failed to place R3".into());
        };

        let term = |instance, t| Endpoint {
            instance,
            terminal: TerminalId(t),
        };
        engine.apply(
            engine.revision(),
            Operation::Schematic(SchematicCommand::Connect {
                from: term(r2, 2).into(),
                to: term(r3, 1).into(),
            }),
        )?;
        let external_wire = engine
            .project()
            .wires
            .iter()
            .find(|w| w.id != internal_wire)
            .ok_or("no external wire")?
            .id;

        let mut editor = SchematicEditor::default();
        frame(&mut editor, &engine, &ctx, vec![], Modifiers::NONE);
        Ok(Self {
            editor,
            engine,
            ctx,
            r1,
            r2,
            r3,
            internal_wire,
            external_wire,
        })
    }

    /// Apply an operation the way `App::apply` does, including folding
    /// `pending_block_region` / `pending_follow_op` into the same undo step.
    fn apply_like_app(&mut self, op: Operation) -> Result<Outcome, Box<dyn std::error::Error>> {
        let outcome = self.engine.apply(self.engine.revision(), op)?;
        if let Outcome::BlockAdded { block } = outcome {
            if let Some(region) = self.editor.take_pending_block_region() {
                let rev = self.engine.revision();
                self.engine.apply(
                    rev,
                    Operation::Block(BlockCommand::SetSheetRegion {
                        id: block,
                        region: Some(region),
                    }),
                )?;
                self.engine.join_last_step(rev)?;
            }
            self.editor.select_block(block, self.engine.project());
        }
        if let Some(follow) = self.editor.take_pending_follow_op() {
            let rev = self.engine.revision();
            self.engine.apply(rev, follow)?;
            self.engine.join_last_step(rev)?;
        }
        frame(
            &mut self.editor,
            &self.engine,
            &self.ctx,
            vec![],
            Modifiers::NONE,
        );
        Ok(outcome)
    }
}

#[test]
fn drawn_dashed_area_encloses_symbols_and_creates_sheet_region() -> TestResult {
    let mut s = Sheet::new()?;
    // Arm Tool::BlockArea via the ribbon Block tool (nothing selected).
    assert!(s.editor.on_tool("block", &s.engine).is_none());
    assert_eq!(s.editor.tool, Tool::BlockArea);

    // Compute a rectangle around R1 and R2 that excludes R3 at (30, 15).
    let r1_pos = s
        .engine
        .project()
        .occurrences_of(s.r1)
        .next()
        .ok_or("no R1")?
        .position
        .to_mm_f64();
    let r2_pos = s
        .engine
        .project()
        .occurrences_of(s.r2)
        .next()
        .ok_or("no R2")?
        .position
        .to_mm_f64();
    let min_x = r1_pos[0].min(r2_pos[0]) - 8.0;
    let max_x = r1_pos[0].max(r2_pos[0]) + 8.0;
    let min_y = r1_pos[1].min(r2_pos[1]) - 8.0;
    let max_y = r1_pos[1].max(r2_pos[1]) + 8.0;

    let ops = drag(
        &mut s.editor,
        &s.engine,
        &s.ctx,
        screen([min_x, min_y]),
        screen([max_x, max_y]),
    );
    assert_eq!(
        ops.len(),
        1,
        "expected BlockCommand::Add from dragged dashed rect"
    );
    let Outcome::BlockAdded { block: block_id } = s.apply_like_app(ops[0].clone())? else {
        return Err("expected BlockAdded".into());
    };

    let block = s.engine.project().block(block_id).ok_or("block missing")?;
    assert!(block.members.contains(&s.r1));
    assert!(block.members.contains(&s.r2));
    assert!(
        !block.members.contains(&s.r3),
        "R3 outside drawn area must not join"
    );
    let region = block
        .sheet_region
        .as_ref()
        .ok_or("expected SheetBlockRegion")?;
    assert_eq!(region.sheet, s.editor.active_sheet());
    assert_eq!(region.outline.len(), 4);
    assert_eq!(s.editor.selected_block(), Some(block_id));
    assert_eq!(s.editor.tool, Tool::Select);

    // One undo removes the entire block + SheetBlockRegion cleanly.
    s.engine.undo()?;
    assert!(s.engine.project().blocks.is_empty());

    // Also test multi-click polygon closed by Enter.
    assert!(s.editor.on_tool("block", &s.engine).is_none());
    assert_eq!(s.editor.tool, Tool::BlockArea);
    for corner in [
        [min_x, min_y],
        [max_x, min_y],
        [max_x, max_y],
        [min_x, max_y],
    ] {
        let clicked = click(&mut s.editor, &s.engine, &s.ctx, screen(corner));
        assert!(clicked.is_empty());
    }
    let closed = frame(
        &mut s.editor,
        &s.engine,
        &s.ctx,
        vec![press(Key::Enter)],
        Modifiers::NONE,
    )
    .ok_or("Enter should close polygon and create block")?;
    let Outcome::BlockAdded { block: poly_id } = s.apply_like_app(closed)? else {
        return Err("expected BlockAdded from polygon".into());
    };
    let poly_block = s
        .engine
        .project()
        .block(poly_id)
        .ok_or("poly block missing")?;
    assert_eq!(poly_block.members.len(), 2);
    assert!(poly_block.sheet_region.is_some());
    Ok(())
}

#[test]
fn ribbon_block_button_immediately_groups_selected_symbols_with_region() -> TestResult {
    let mut s = Sheet::new()?;
    let mut grp = super::super::group::Group::default();
    grp.instances.insert(s.r1);
    grp.instances.insert(s.r2);
    s.editor.set_selection(grp, s.engine.project());

    // Ribbon exposes a visible Block button in the Create group.
    let ribbon = s.editor.ribbon(&s.engine);
    let create = ribbon
        .groups
        .iter()
        .find(|g| g.label == "Create")
        .ok_or("no Create group")?;
    assert!(
        create
            .tools
            .iter()
            .any(|t| t.id == "block" && t.label == "Block")
    );

    let op = s
        .editor
        .on_tool("block", &s.engine)
        .ok_or("expected immediate BlockCommand::Add for selected symbols")?;
    let Outcome::BlockAdded { block: block_id } = s.apply_like_app(op)? else {
        return Err("expected BlockAdded".into());
    };
    let block = s.engine.project().block(block_id).ok_or("missing block")?;
    assert!(block.members.contains(&s.r1));
    assert!(block.members.contains(&s.r2));
    assert!(block.sheet_region.is_some());

    // Single undo removes both block and SheetBlockRegion.
    s.engine.undo()?;
    assert!(s.engine.project().blocks.is_empty());
    Ok(())
}

#[test]
fn external_port_crossings_detect_external_wires_and_ignore_internal_nets() -> TestResult {
    let mut s = Sheet::new()?;
    // Create block {R1, R2} with a tight SheetBlockRegion enclosing R1 & R2 (excluding R3).
    let mut grp = super::super::group::Group::default();
    grp.instances.insert(s.r1);
    grp.instances.insert(s.r2);
    s.editor.set_selection(grp, s.engine.project());
    let op = s.editor.on_tool("block", &s.engine).ok_or("no add op")?;
    let Outcome::BlockAdded { block: block_id } = s.apply_like_app(op)? else {
        return Err("expected BlockAdded".into());
    };

    let project = s.engine.project();
    let block = project.block(block_id).ok_or("missing block")?;
    let sheet = s.editor.active_sheet();
    let ring = s
        .editor
        .block_sheet_polygon(project, block, sheet)
        .ok_or("missing block sheet polygon")?;

    let partition = classify_block_nets(project, block);
    let internal_net = *s
        .editor
        .wire_nets
        .get(&s.internal_wire)
        .ok_or("no internal wire net")?;
    let external_net = *s
        .editor
        .wire_nets
        .get(&s.external_wire)
        .ok_or("no external wire net")?;
    assert!(partition.internal_nets.contains(&internal_net));
    assert!(partition.external_port_nets.contains(&external_net));

    let crossings =
        find_external_port_crossings(project, block, sheet, &ring, &s.editor.wire_nets, &|_| None);
    assert!(
        !crossings.is_empty(),
        "external wire crossing dashed boundary must produce a port marker"
    );
    assert!(
        crossings.iter().all(|c| c.net_id == external_net),
        "only external_port_nets should produce port markers, got {crossings:?}"
    );
    assert!(
        !crossings.iter().any(|c| c.net_id == internal_net),
        "internal net must never produce an external port marker"
    );
    Ok(())
}

#[test]
fn instance_block_creates_linked_second_block_in_one_undo_step() -> TestResult {
    let mut s = Sheet::new()?;
    let mut grp = super::super::group::Group::default();
    grp.instances.insert(s.r1);
    grp.instances.insert(s.r2);
    s.editor.set_selection(grp, s.engine.project());
    let op = s.editor.on_tool("block", &s.engine).ok_or("no add op")?;
    let Outcome::BlockAdded { block: source_id } = s.apply_like_app(op)? else {
        return Err("expected BlockAdded".into());
    };
    assert_eq!(
        s.editor.subject(s.engine.project()),
        Subject::Block(source_id)
    );

    // Render the Schematic Block Inspector card and click "Instance block".
    let mut button_rect = None;
    crate::test_frame::run(
        &s.ctx,
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(320.0, 640.0))),
            ..Default::default()
        },
        |ui| {
            let _ = s.editor.inspector(ui, &s.engine);
        },
    );
    // Find and click "Instance block" via direct inspector pass using computed offset.
    let source = s
        .engine
        .project()
        .block(source_id)
        .ok_or("no source")?
        .clone();
    let offset_nm = s.editor.instance_offset_nm(
        s.engine.project(),
        &source,
        s.engine.drafts().grid.symbol_mm(),
    );
    assert_ne!(
        offset_nm,
        PointNm::ORIGIN,
        "instance should be offset beside source"
    );

    // Also drive the actual UI button click in the inspector footer.
    s.ctx.enable_accesskit();
    let mut instance_op = None;
    let out = crate::test_frame::run(
        &s.ctx,
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(320.0, 640.0))),
            ..Default::default()
        },
        |ui| {
            let _ = s.editor.inspector(ui, &s.engine);
        },
    );
    let mut saw_redraw = false;
    let mut saw_delete = false;
    if let Some(update) = out.platform_output.accesskit_update {
        for (_, node) in update.nodes {
            if node.label() == Some("Redraw boundary") {
                saw_redraw = true;
            }
            if node.label() == Some("Delete block") {
                saw_delete = true;
            }
            if node.label() == Some("Instance block")
                && let Some(b) = node.bounds()
            {
                button_rect = Some(Rect::from_min_max(
                    pos2(b.x0 as f32, b.y0 as f32),
                    pos2(b.x1 as f32, b.y1 as f32),
                ));
            }
        }
    }
    assert!(
        saw_redraw,
        "Redraw boundary button missing in Block Inspector card"
    );
    assert!(
        saw_delete,
        "Delete block button missing in Block Inspector card"
    );
    let rect = button_rect.ok_or("Instance block button not found in Block Inspector card")?;
    let center = rect.center();
    for ev in [
        vec![Event::PointerMoved(center)],
        vec![button(
            center,
            PointerButton::Primary,
            true,
            Modifiers::NONE,
        )],
        vec![button(
            center,
            PointerButton::Primary,
            false,
            Modifiers::NONE,
        )],
    ] {
        let _ = crate::test_frame::run(
            &s.ctx,
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(320.0, 640.0))),
                events: ev,
                ..Default::default()
            },
            |ui| {
                if let Some(op) = s.editor.inspector(ui, &s.engine) {
                    instance_op = Some(op);
                }
            },
        );
    }

    let op = instance_op.ok_or("clicking Instance block should emit InstanceSchematic")?;
    let rev_before = s.engine.revision();
    let Outcome::BlockAdded { block: inst_id } = s.apply_like_app(op)? else {
        return Err("expected BlockAdded from InstanceSchematic".into());
    };
    assert_ne!(inst_id, source_id);
    assert_eq!(s.engine.project().blocks.len(), 2);

    let inst_block = s
        .engine
        .project()
        .block(inst_id)
        .ok_or("instanced block missing")?;
    let link = inst_block
        .template
        .as_ref()
        .ok_or("expected BlockTemplateLink on instanced block")?;
    let src_block = s
        .engine
        .project()
        .block(source_id)
        .ok_or("source block missing")?;
    assert_eq!(link.template_block, source_id);
    assert!(link.auto_sync);
    assert_eq!(src_block.slot_bindings.len(), 2);
    assert_eq!(inst_block.slot_bindings.len(), 2);
    assert_eq!(
        src_block.slot_bindings.keys().collect::<Vec<_>>(),
        inst_block.slot_bindings.keys().collect::<Vec<_>>()
    );
    assert!(inst_block.sheet_region.is_some());

    // 1 single undo step restores the project completely.
    s.engine.undo()?;
    assert_eq!(s.engine.project().blocks.len(), 1);
    assert_eq!(s.engine.project().instances.len(), 3);
    assert_ne!(s.engine.revision(), rev_before);
    Ok(())
}

#[test]
fn whole_block_drag_moves_members_and_region_while_rubber_banding_external_wire() -> TestResult {
    let mut s = Sheet::new()?;
    let mut grp = super::super::group::Group::default();
    grp.instances.insert(s.r1);
    grp.instances.insert(s.r2);
    s.editor.set_selection(grp, s.engine.project());
    let op = s.editor.on_tool("block", &s.engine).ok_or("no add op")?;
    let Outcome::BlockAdded { block: block_id } = s.apply_like_app(op)? else {
        return Err("expected BlockAdded".into());
    };

    let r1_before = s
        .engine
        .project()
        .occurrences_of(s.r1)
        .next()
        .ok_or("no R1")?
        .position
        .to_mm_f64();
    let r2_before = s
        .engine
        .project()
        .occurrences_of(s.r2)
        .next()
        .ok_or("no R2")?
        .position
        .to_mm_f64();
    let r3_before = s
        .engine
        .project()
        .occurrences_of(s.r3)
        .next()
        .ok_or("no R3")?
        .position
        .to_mm_f64();
    let region_before = s
        .engine
        .project()
        .block(block_id)
        .and_then(|b| b.sheet_region.clone())
        .ok_or("no sheet_region")?;

    // Grab the bottom edge midpoint of the block's dashed border and drag down by 10 mm.
    let grab = [
        (region_before.outline[0].to_mm_f64()[0] + region_before.outline[1].to_mm_f64()[0]) * 0.5,
        region_before.outline[0].to_mm_f64()[1],
    ];
    let drop_at = [grab[0], grab[1] - 10.0];
    let ops = drag(
        &mut s.editor,
        &s.engine,
        &s.ctx,
        screen(grab),
        screen(drop_at),
    );
    assert_eq!(
        ops.len(),
        1,
        "dragging block border should emit schematic.arrange"
    );
    s.apply_like_app(ops[0].clone())?;

    let r1_after = s
        .engine
        .project()
        .occurrences_of(s.r1)
        .next()
        .ok_or("no R1")?
        .position
        .to_mm_f64();
    let r2_after = s
        .engine
        .project()
        .occurrences_of(s.r2)
        .next()
        .ok_or("no R2")?
        .position
        .to_mm_f64();
    let r3_after = s
        .engine
        .project()
        .occurrences_of(s.r3)
        .next()
        .ok_or("no R3")?
        .position
        .to_mm_f64();
    assert!((r1_after[1] - (r1_before[1] - 10.0)).abs() < 1e-6);
    assert!((r2_after[1] - (r2_before[1] - 10.0)).abs() < 1e-6);
    assert_eq!(r3_after, r3_before, "external R3 must stay fixed");

    let region_after = s
        .engine
        .project()
        .block(block_id)
        .and_then(|b| b.sheet_region.clone())
        .ok_or("no sheet_region after move")?;
    assert!(
        (region_after.outline[0].to_mm_f64()[1] - (region_before.outline[0].to_mm_f64()[1] - 10.0))
            .abs()
            < 1e-6,
        "sheet_region must move together with the block"
    );

    // 1 undo restores both member symbols and sheet_region!
    s.engine.undo()?;
    let r1_undone = s
        .engine
        .project()
        .occurrences_of(s.r1)
        .next()
        .ok_or("no R1")?
        .position
        .to_mm_f64();
    assert_eq!(r1_undone, r1_before);
    assert_eq!(
        s.engine
            .project()
            .block(block_id)
            .and_then(|b| b.sheet_region.clone()),
        Some(region_before)
    );
    Ok(())
}

#[test]
fn border_click_syncs_selection_and_redraw_and_delete_work() -> TestResult {
    let mut s = Sheet::new()?;
    let mut grp = super::super::group::Group::default();
    grp.instances.insert(s.r1);
    grp.instances.insert(s.r2);
    s.editor.set_selection(grp, s.engine.project());
    let op = s.editor.on_tool("block", &s.engine).ok_or("no add op")?;
    let Outcome::BlockAdded { block: block_id } = s.apply_like_app(op)? else {
        return Err("expected BlockAdded".into());
    };
    let _ = s.editor.take_block_sync();

    // Clear selection, then click the block's dashed border: selects Subject::Block
    // and raises the cross-probe signal for PCB.
    s.editor.select(None, None, s.engine.project());
    assert_eq!(s.editor.selected_block(), None);
    let region = s
        .engine
        .project()
        .block(block_id)
        .and_then(|b| b.sheet_region.clone())
        .ok_or("no sheet_region")?;
    let border_pt = [
        (region.outline[0].to_mm_f64()[0] + region.outline[1].to_mm_f64()[0]) * 0.5,
        region.outline[0].to_mm_f64()[1],
    ];
    let _ = click(&mut s.editor, &s.engine, &s.ctx, screen(border_pt));
    assert_eq!(s.editor.selected_block(), Some(block_id));
    assert_eq!(
        s.editor.subject(s.engine.project()),
        Subject::Block(block_id)
    );
    assert_eq!(s.editor.take_block_sync(), Some(block_id));

    // Selection coming from PCB updates Schematic without firing a loop back.
    s.editor.select(None, None, s.engine.project());
    s.editor
        .select_block_from_pcb(Some(block_id), s.engine.project());
    assert_eq!(s.editor.selected_block(), Some(block_id));
    assert_eq!(s.editor.take_block_sync(), None);

    // Redraw boundary: arm Tool::BlockArea for `block_id` and draw an L-shaped polygon.
    s.editor.blocks.redraw_block = Some(block_id);
    s.editor.tool = Tool::BlockArea;
    let l_shape = vec![
        [-20.0, -15.0],
        [20.0, -15.0],
        [20.0, 0.0],
        [5.0, 0.0],
        [5.0, 15.0],
        [-20.0, 15.0],
    ];
    let redraw_op = s
        .editor
        .finish_block_polygon(&s.ctx, &s.engine, l_shape)
        .ok_or("expected SetSheetRegion from redraw")?;
    s.apply_like_app(redraw_op)?;
    let updated_region = s
        .engine
        .project()
        .block(block_id)
        .and_then(|b| b.sheet_region.as_ref())
        .ok_or("updated sheet_region missing")?;
    assert_eq!(
        updated_region.outline.len(),
        6,
        "L-shaped polygon preserved"
    );

    // Delete key removes the block while keeping all parts on the sheet.
    let instances_before = s.engine.project().instances.len();
    let del_op = frame(
        &mut s.editor,
        &s.engine,
        &s.ctx,
        vec![press(Key::Delete)],
        Modifiers::NONE,
    )
    .ok_or("Delete key on selected block should emit BlockCommand::Delete")?;
    s.apply_like_app(del_op)?;
    assert!(s.engine.project().blocks.is_empty());
    assert_eq!(
        s.engine.project().instances.len(),
        instances_before,
        "parts stay on sheet after deleting block"
    );
    Ok(())
}

#[test]
fn block_inspector_shows_smart_blueprint_sections_and_applies_suggestions_only_on_click()
-> TestResult {
    use sparksmith_core::model::block::{
        BlockBlueprint, BlueprintCompute, BlueprintParam, BlueprintRule, BlueprintSlot,
        BlueprintTopologyEdge, SlotRole,
    };

    let mut s = Sheet::new()?;
    let mut grp = super::super::group::Group::default();
    grp.instances.insert(s.r1);
    grp.instances.insert(s.r2);
    s.editor.set_selection(grp, s.engine.project());
    let op = s.editor.on_tool("block", &s.engine).ok_or("no add op")?;
    let Outcome::BlockAdded { block: block_id } = s.apply_like_app(op)? else {
        return Err("expected BlockAdded".into());
    };

    let bp = BlockBlueprint {
        source: Some("Synthetic UI Spec".into()),
        anchor_slot: Some("r_top".into()),
        slots: vec![
            BlueprintSlot {
                name: "r_top".into(),
                role: SlotRole::Resistor,
                optional: false,
                mpn_prefix: None,
                nominal_si: Some(10_000.0),
                package_hint: None,
            },
            BlueprintSlot {
                name: "r_bot".into(),
                role: SlotRole::Resistor,
                optional: false,
                mpn_prefix: None,
                nominal_si: Some(10_000.0),
                package_hint: None,
            },
        ],
        topology: vec![BlueprintTopologyEdge {
            from_slot: "r_top".into(),
            from_pin: "*".into(),
            to_slot: "r_bot".into(),
            to_pin: "*".into(),
            net_tag: Some("mid".into()),
        }],
        params: vec![BlueprintParam {
            name: "v_out".into(),
            label: "Output voltage".into(),
            unit: "V".into(),
            default_si: 5.0,
            min_si: Some(0.8),
            max_si: Some(12.0),
        }],
        rules: vec![BlueprintRule {
            id: "check_val".into(),
            summary: "Resistor ratio matches target".into(),
            script: r#"if bound("r_top") && value("r_top") < 40000.0 { forbid("Too low", ["r_top"]) } else { ok() }"#
                .into(),
            source: Some("p.14, Eq. 1".into()),
        }],
        computes: vec![BlueprintCompute {
            slot: "r_top".into(),
            label: "Top resistor".into(),
            unit: "Ω".into(),
            script: r#"snap_e96(param("v_out") * 10500.0)"#.into(),
            source: Some("p.14, Table 2".into()),
        }],
        ..Default::default()
    };
    s.apply_like_app(Operation::Block(BlockCommand::SetBlueprint {
        id: block_id,
        blueprint: Some(bp),
    }))?;

    s.ctx.enable_accesskit();
    let find_button =
        |editor: &mut SchematicEditor, engine: &Engine, ctx: &egui::Context, label: &str| {
            let out = crate::test_frame::run(
                ctx,
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(360.0, 1200.0))),
                    ..Default::default()
                },
                |ui| {
                    let _ = editor.inspector(ui, engine);
                },
            );
            let mut rect = None;
            if let Some(update) = out.platform_output.accesskit_update {
                for (_, node) in update.nodes {
                    if node.label() == Some(label)
                        && let Some(b) = node.bounds()
                    {
                        rect = Some(Rect::from_min_max(
                            pos2(b.x0 as f32, b.y0 as f32),
                            pos2(b.x1 as f32, b.y1 as f32),
                        ));
                    }
                }
            }
            rect
        };

    // 1. Click "Match from Schematic" button in Slot Bindings section.
    let match_rect = find_button(&mut s.editor, &s.engine, &s.ctx, "Match from Schematic")
        .ok_or("Match from Schematic button missing")?;
    let mut emitted = None;
    let center = match_rect.center();
    for ev in [
        vec![Event::PointerMoved(center)],
        vec![button(
            center,
            PointerButton::Primary,
            true,
            Modifiers::NONE,
        )],
        vec![button(
            center,
            PointerButton::Primary,
            false,
            Modifiers::NONE,
        )],
    ] {
        let _ = crate::test_frame::run(
            &s.ctx,
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(360.0, 1200.0))),
                events: ev,
                ..Default::default()
            },
            |ui| {
                if let Some(op) = s.editor.inspector(ui, &s.engine) {
                    emitted = Some(op);
                }
            },
        );
    }
    let match_op = emitted.ok_or("clicking Match from Schematic should emit MatchBlueprint")?;
    assert!(matches!(
        match_op,
        Operation::Block(BlockCommand::MatchBlueprint { id }) if id == block_id
    ));
    s.apply_like_app(match_op)?;
    assert_eq!(
        s.engine
            .project()
            .block(block_id)
            .ok_or("block")?
            .slot_bindings
            .len(),
        2
    );

    // 2. Verify "Apply Suggested Values" button exists and emits explicit ApplySuggestedValues.
    let apply_rect = find_button(&mut s.editor, &s.engine, &s.ctx, "Apply Suggested Values")
        .ok_or("Apply Suggested Values button missing")?;
    let mut apply_emitted = None;
    let ac = apply_rect.center();
    for ev in [
        vec![Event::PointerMoved(ac)],
        vec![button(ac, PointerButton::Primary, true, Modifiers::NONE)],
        vec![button(ac, PointerButton::Primary, false, Modifiers::NONE)],
    ] {
        let _ = crate::test_frame::run(
            &s.ctx,
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(360.0, 1200.0))),
                events: ev,
                ..Default::default()
            },
            |ui| {
                if let Some(op) = s.editor.inspector(ui, &s.engine) {
                    apply_emitted = Some(op);
                }
            },
        );
    }
    let apply_op =
        apply_emitted.ok_or("clicking Apply Suggested Values should emit ApplySuggestedValues")?;
    assert!(matches!(
        apply_op,
        Operation::Block(BlockCommand::ApplySuggestedValues { id, .. }) if id == block_id
    ));
    Ok(())
}

/// Beta.2 QA BUG-S3-05: on the dev board's crowded first sheet, Instance
/// block put the copy of a block of its regulator parts across the sheet's
/// border and over its title block, named "Block 1 2". The copy now lands
/// inside the frame, clear of the title block, every symbol and the source,
/// and is named "Block 2".
#[test]
fn an_instance_copy_lands_inside_the_frame_clear_of_the_title_block() -> TestResult {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith"
    );
    let mut engine = Engine::from_file(sparksmith_io::read_project(std::path::Path::new(path))?)?;
    let mut parts = Vec::new();
    for name in ["U2", "C1", "C2"] {
        parts.push(
            engine
                .project()
                .instance_by_designator(name)
                .ok_or(name)?
                .id,
        );
    }
    let sheet = engine
        .project()
        .occurrences_of(parts[0])
        .next()
        .ok_or("U2 is on no sheet")?
        .sheet;
    let Outcome::BlockAdded { block: source_id } = engine.apply(
        engine.revision(),
        Operation::Block(BlockCommand::Add { parts, name: None }),
    )?
    else {
        return Err("expected BlockAdded".into());
    };
    let ctx = egui::Context::default();
    fonts::setup_bundled_fonts(&ctx);
    let mut editor = SchematicEditor::default();
    frame(&mut editor, &engine, &ctx, vec![], Modifiers::NONE);
    editor.sheet = sheet;
    frame(&mut editor, &engine, &ctx, vec![], Modifiers::NONE);

    let project = engine.project();
    let source = project.block(source_id).ok_or("source")?.clone();
    let offset = editor
        .instance_offset_nm(project, &source, engine.drafts().grid.symbol_mm())
        .to_mm_f64();
    let src = ring_bounds(
        &editor
            .block_sheet_polygon(project, &source, sheet)
            .ok_or("no boundary")?,
    )
    .ok_or("no bounds")?;
    let copy = Bounds {
        min: [src.min[0] + offset[0], src.min[1] + offset[1]],
        max: [src.max[0] + offset[0], src.max[1] + offset[1]],
    };
    let page = project.sheet(sheet).ok_or("sheet")?;
    let [left, top] = page.top_left();
    let [w, h] = page.size_mm();
    let inner = schematic::scene::FRAME_INNER_MM;
    let [bw, bh] = schematic::scene::TITLE_BLOCK_MM;
    assert!(
        copy.min[0] >= left + inner - 1e-6
            && copy.max[0] <= left + w - inner + 1e-6
            && copy.min[1] >= top - h + inner - 1e-6
            && copy.max[1] <= top - inner + 1e-6,
        "the copy {copy:?} leaves the frame of {}",
        page.name
    );
    let title = Bounds {
        min: [left + w - inner - bw, top - h + inner],
        max: [left + w - inner, top - h + inner + bh],
    };
    assert!(
        !copy.intersects(&title),
        "the copy {copy:?} covers the title block"
    );
    assert!(!copy.intersects(&src), "the copy covers its source");
    for inst in &project.instances {
        if let Some(b) = editor.instance_sheet_bounds(project, inst.id, sheet) {
            assert!(
                !copy.intersects(&b),
                "the copy {copy:?} covers {} at {b:?}",
                inst.designator
            );
        }
    }

    let Outcome::BlockAdded { block: copy_id } = engine.apply(
        engine.revision(),
        Operation::Block(BlockCommand::InstanceSchematic {
            source_block: source_id,
            sheet,
            offset_nm: sheet_nm(offset).ok_or("offset")?,
            name: None,
        }),
    )?
    else {
        return Err("expected BlockAdded".into());
    };
    assert_eq!(
        (
            engine
                .project()
                .block(source_id)
                .ok_or("source")?
                .name
                .as_str(),
            engine.project().block(copy_id).ok_or("copy")?.name.as_str()
        ),
        ("Block 1", "Block 2")
    );
    Ok(())
}

/// One inspector frame of a tall card with `events`: what it sent and
/// every accessibility node, named as the accessibility harness names it.
fn inspector_frame(
    s: &mut Sheet,
    events: Vec<Event>,
) -> (Option<Operation>, Vec<crate::app::ax_harness::Node>) {
    let mut sent = None;
    let out = crate::test_frame::run(
        &s.ctx,
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(420.0, 4000.0))),
            events,
            ..Default::default()
        },
        |ui| sent = s.editor.inspector(ui, &s.engine),
    );
    let nodes = out
        .platform_output
        .accesskit_update
        .as_ref()
        .map(crate::app::ax_harness::nodes)
        .unwrap_or_default();
    (sent, nodes)
}

/// Click at `at` over three frames; what the click sent.
fn click_at(s: &mut Sheet, at: Pos2) -> Option<Operation> {
    let mut sent = None;
    for events in [
        vec![Event::PointerMoved(at)],
        vec![button(at, PointerButton::Primary, true, Modifiers::NONE)],
        vec![button(at, PointerButton::Primary, false, Modifiers::NONE)],
    ] {
        if let (Some(op), _) = inspector_frame(s, events) {
            sent = Some(op);
        }
    }
    sent
}

/// Click the node named `label` on the card; what the click sent.
fn click_card(s: &mut Sheet, label: &str) -> Result<Option<Operation>, Box<dyn std::error::Error>> {
    let (_, nodes) = inspector_frame(s, Vec::new());
    let at = nodes
        .iter()
        .find(|n| n.name == label && n.rect.is_positive())
        .map(|n| n.center())
        .ok_or_else(|| format!("no {label} on the card"))?;
    Ok(click_at(s, at))
}

/// Click the text field named `label` and type `text` into it.
fn type_into(s: &mut Sheet, label: &str, text: &str) -> TestResult {
    use egui::accesskit::Role;
    let (_, nodes) = inspector_frame(s, Vec::new());
    let at = nodes
        .iter()
        .find(|n| {
            n.name == label
                && matches!(n.role, Role::TextInput | Role::MultilineTextInput)
                && n.rect.is_positive()
        })
        .map(|n| n.center())
        .ok_or_else(|| {
            let seen: Vec<String> = nodes
                .iter()
                .map(|n| format!("{:?} {}", n.role, n.name))
                .collect();
            format!("no {label} field on the card: {seen:?}")
        })?;
    let sent = click_at(s, at);
    assert!(sent.is_none(), "focusing {label} sent {sent:?}");
    let (sent, _) = inspector_frame(s, vec![Event::Text(text.to_owned())]);
    assert!(sent.is_none(), "typing into {label} sent {sent:?}");
    Ok(())
}

/// Beta.2 QA BUG-S3-02: a captured block's Parameters, Datasheet Checks,
/// Suggested Values and Apply Suggested Values were out of reach in the GUI
/// (nothing made parameters or checks). The Blueprint Rules section adds a
/// parameter, a check and a suggested-value formula, one undo step each;
/// the checks and the suggestion then show, and showing them changes no
/// part's value (no frame sends anything) until Apply Suggested Values is
/// clicked.
#[test]
fn blueprint_rules_are_authored_in_the_card_and_suggestions_change_nothing_until_applied()
-> TestResult {
    use sparksmith_core::instances::blocks::{BlueprintVerdictKind, evaluate_blueprint, matcher};
    use sparksmith_core::model::block::{BlockBlueprint, BlueprintSlot, SlotRole};

    let mut s = Sheet::new()?;
    let mut grp = super::super::group::Group::default();
    grp.instances.insert(s.r1);
    grp.instances.insert(s.r2);
    s.editor.set_selection(grp, s.engine.project());
    let op = s.editor.on_tool("block", &s.engine).ok_or("no add op")?;
    let Outcome::BlockAdded { block: block_id } = s.apply_like_app(op)? else {
        return Err("expected BlockAdded".into());
    };
    let slot = |name: &str| BlueprintSlot {
        name: name.into(),
        role: SlotRole::Resistor,
        optional: false,
        mpn_prefix: None,
        nominal_si: None,
        package_hint: None,
    };
    // As a capture leaves it: slots, no parameters, checks or formulas.
    s.apply_like_app(Operation::Block(BlockCommand::SetBlueprint {
        id: block_id,
        blueprint: Some(BlockBlueprint {
            anchor_slot: Some("r_top".into()),
            slots: vec![slot("r_top"), slot("r_bot")],
            ..Default::default()
        }),
    }))?;
    s.apply_like_app(Operation::Block(BlockCommand::MatchBlueprint {
        id: block_id,
    }))?;
    s.ctx.enable_accesskit();

    let opened = click_card(&mut s, "Blueprint Rules")?;
    assert!(opened.is_none());
    let add = |s: &mut Sheet, fields: &[(&str, &str)], button: &str| -> TestResult {
        for (label, text) in fields {
            type_into(s, label, text)?;
        }
        let op = click_card(s, button)?.ok_or_else(|| format!("{button} sent nothing"))?;
        assert!(
            matches!(op, Operation::Block(BlockCommand::SetBlueprint { id, blueprint: Some(_) }) if id == block_id),
            "{button} sent {op:?}"
        );
        let undo_before = s.engine.revision();
        s.apply_like_app(op)?;
        assert_eq!(s.engine.revision(), undo_before + 1, "one undo step");
        Ok(())
    };
    add(
        &mut s,
        &[
            ("Parameter name", "v_in"),
            ("Label", "Input voltage"),
            ("Unit", "V"),
            ("Default", "5"),
        ],
        "Add parameter",
    )?;
    add(
        &mut s,
        &[
            ("Check name", "top_value"),
            ("Summary", "Top resistor noted"),
            (
                "Check script",
                r#"if has_value("r_top") { warn("Top resistor is set", ["r_top"]) } else { ok() }"#,
            ),
        ],
        "Add check",
    )?;
    add(
        &mut s,
        &[
            ("Suggestion label", "Top resistor"),
            ("Suggestion unit", "Ω"),
            ("Formula", r#"snap_e24(param("v_in") * 10000.0)"#),
        ],
        "Add suggestion",
    )?;

    let project = s.engine.project();
    let block = project.block(block_id).ok_or("block")?;
    let bp = block.blueprint.as_ref().ok_or("blueprint")?;
    assert_eq!(bp.params.len(), 1);
    assert_eq!(bp.params[0].name, "v_in");
    assert!((bp.params[0].default_si - 5.0).abs() < 1e-12);
    assert_eq!(bp.rules.len(), 1);
    assert_eq!(bp.computes.len(), 1);
    assert_eq!(bp.computes[0].slot, "r_top", "the first slot is offered");
    let r_top = *block.slot_bindings.get("r_top").ok_or("r_top unbound")?;
    let eval = evaluate_blueprint(project, block);
    assert!(
        eval.rules
            .iter()
            .any(|r| r.id == "top_value" && r.kind == BlueprintVerdictKind::Warn),
        "{:?}",
        eval.rules
    );
    let suggestion = eval.suggestions.first().ok_or("no suggestion")?;
    assert_eq!(suggestion.instance, Some(r_top));
    assert!((suggestion.suggested_si - 51_000.0).abs() < 1e-6);
    assert!(suggestion.differs, "{suggestion:?}");

    // The card shows them all; frames with no click send nothing and
    // change nothing.
    let before = s.engine.project().clone();
    let value_of = |s: &Sheet| {
        s.engine
            .project()
            .instance(r_top)
            .and_then(|i| matcher::extract_primary_si(s.engine.project(), i))
    };
    let was = value_of(&s);
    for _ in 0..3 {
        let (sent, nodes) = inspector_frame(&mut s, Vec::new());
        assert!(sent.is_none(), "an idle frame sent {sent:?}");
        for label in [
            "Parameters",
            "Datasheet Checks",
            "Suggested Values",
            "Apply Suggested Values",
            "Input voltage",
        ] {
            assert!(
                nodes.iter().any(|n| n.name == label),
                "no {label} on the card"
            );
        }
    }
    assert_eq!(
        s.engine.project(),
        &before,
        "showing suggestions changed the project"
    );

    let op = click_card(&mut s, "Apply Suggested Values")?.ok_or("Apply sent nothing")?;
    assert!(matches!(
        op,
        Operation::Block(BlockCommand::ApplySuggestedValues { id, .. }) if id == block_id
    ));
    s.apply_like_app(op)?;
    let now = value_of(&s).ok_or("no value")?;
    assert!((now - 51_000.0).abs() < 1.0, "{was:?} -> {now}");
    Ok(())
}
