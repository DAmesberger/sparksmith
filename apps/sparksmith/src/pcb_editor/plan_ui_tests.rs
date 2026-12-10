//! Headless canvas, Plan card, 3D peel overlay, hover rationale, and in-chat
//! proposal card tests for the Desktop Floorplan UI (`docs/design/autorouter.md` §3.5).
use super::floorplan_colors::FloorplanColorMode;
use super::floorplan_paint::ProposalPreview;
use super::{BoardView, PcbEditor, PcbMode, board_view, frame_view};
use crate::assistant::{Action as ChatAction, Assistant, Now};
use crate::workflow_cards::WorkflowCards;
use egui::{Event, Key, Modifiers, PointerButton, Pos2, Rect, Vec2};
use sparksmith_core::model::floorplan::{
    AreaMembers, AreaUse, CrossingPolicy, DecisionOutcome, FactRef, ProposalKind, ProposalOp,
    ProposalStatus, Rationale,
};
use sparksmith_core::plan::PlanCommand;
use sparksmith_core::plan::geometry::{
    edge_polyline_on_board, loop_polygon_on_board, polygon_area_mm2,
};
use sparksmith_core::plan::propose::apply_proposal_ops;
use sparksmith_core::units::{Length, Nm, PointMm, PointNm};
use sparksmith_core::{CopperLayer, Engine, Id, Operation};
use sparksmith_ui::fonts;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const SCREEN: Vec2 = egui::vec2(1000.0, 720.0);

fn pt(x: f64, y: f64) -> Result<PointMm, Box<dyn std::error::Error>> {
    Ok(PointMm(PointNm::from_mm_f64_rounded([x, y])?))
}

fn pt_nm(x: f64, y: f64) -> Result<PointNm, Box<dyn std::error::Error>> {
    Ok(PointNm::from_mm_f64_rounded([x, y])?)
}

struct FloorplanFixture {
    engine: Engine,
    left_id: Id,
    right_id: Id,
    shared_edge: Id,
    corridor_id: Id,
}

/// Build a demo engine with two adjacent floorplan areas on Top sharing an
/// interior vertical edge at `x = 20 mm` (between `y = 2` and `y = 22`),
/// plus a narrow corridor for proposal tests.
fn floorplan_engine() -> Result<FloorplanFixture, Box<dyn std::error::Error>> {
    let mut engine = Engine::demo()?;
    let net_id = engine.project().nets.first().map(|n| n.id);
    let rationale = Rationale {
        summary: "Keep noisy switching supply on the left away from analog circuits.".into(),
        facts: net_id
            .into_iter()
            .map(|net| FactRef::NetProfile { net })
            .chain([FactRef::Rule {
                key: "min_clearance".into(),
            }])
            .collect(),
    };
    engine.apply(
        engine.revision(),
        Operation::Plan(PlanCommand::AreaAdd {
            layer: CopperLayer::Top,
            name: "Power stage".into(),
            points: vec![
                pt(2.0, 2.0)?,
                pt(20.0, 2.0)?,
                pt(20.0, 22.0)?,
                pt(2.0, 22.0)?,
            ],
            uses: vec![AreaUse::Parts],
            function: Some("power".into()),
            members: AreaMembers::default(),
            pour_net: None,
            purpose: "Input power and buck converter".into(),
            rationale: Some(rationale),
        }),
    )?;
    engine.apply(
        engine.revision(),
        Operation::Plan(PlanCommand::AreaAdd {
            layer: CopperLayer::Top,
            name: "Analog front end".into(),
            points: vec![
                pt(20.0, 2.0)?,
                pt(38.0, 2.0)?,
                pt(38.0, 22.0)?,
                pt(20.0, 22.0)?,
            ],
            uses: vec![AreaUse::Parts],
            function: Some("analog".into()),
            members: AreaMembers::default(),
            pour_net: None,
            purpose: "Low-noise sensor amplifier".into(),
            rationale: None,
        }),
    )?;
    engine.apply(
        engine.revision(),
        Operation::Plan(PlanCommand::CorridorAdd {
            layer: CopperLayer::Top,
            name: "SPI bus".into(),
            net_groups: Vec::new(),
            spine: vec![pt(6.0, 26.0)?, pt(34.0, 26.0)?],
            width: Length(Nm::from_mm_f64_rounded(1.5)?),
            start_order: Vec::new(),
            end_order: Vec::new(),
            reference_layer: None,
            crossing: CrossingPolicy::AllowByVia,
            fast_lane: false,
            rationale: Some(Rationale {
                summary: "Direct bus corridor below both areas.".into(),
                facts: vec![FactRef::Rule {
                    key: "bus_width".into(),
                }],
            }),
        }),
    )?;

    let lm = engine
        .project()
        .floorplan
        .layer(CopperLayer::Top)
        .ok_or("missing Top floorplan layer")?;
    let left_id = lm
        .areas
        .iter()
        .find(|a| a.name == "Power stage")
        .ok_or("missing left area")?
        .id;
    let right_id = lm
        .areas
        .iter()
        .find(|a| a.name == "Analog front end")
        .ok_or("missing right area")?
        .id;
    let shared_edge = lm
        .edges
        .iter()
        .find(|e| {
            let left_uses = lm
                .area(left_id)
                .is_some_and(|a| a.boundary.iter().any(|oe| oe.edge == e.id));
            let right_uses = lm
                .area(right_id)
                .is_some_and(|a| a.boundary.iter().any(|oe| oe.edge == e.id));
            left_uses && right_uses
        })
        .ok_or("missing shared edge between Power stage and Analog front end")?
        .id;
    let corridor_id = lm.corridors.first().ok_or("missing corridor")?.id;
    Ok(FloorplanFixture {
        engine,
        left_id,
        right_id,
        shared_edge,
        corridor_id,
    })
}

fn framed_editor(engine: &Engine) -> PcbEditor {
    let mut editor = PcbEditor::default();
    let board = engine.project().board_size;
    let rect = Rect::from_min_size(Pos2::ZERO, SCREEN);
    (editor.zoom, editor.pan) = frame_view(rect, board, [[0.0, 0.0], board], false);
    editor
}

fn canvas_step(
    ctx: &egui::Context,
    editor: &mut PcbEditor,
    engine: &Engine,
    events: Vec<Event>,
) -> (Option<Operation>, egui::FullOutput, BoardView) {
    let mut op = None;
    let mut at = Rect::NOTHING;
    let out = crate::test_frame::run(
        ctx,
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, SCREEN)),
            events,
            ..Default::default()
        },
        |ui| {
            at = ui.available_rect_before_wrap();
            op = editor.canvas(ui, engine);
        },
    );
    let view = board_view(
        at,
        engine.project().board_size,
        editor.zoom,
        editor.pan,
        editor.from_bottom,
    );
    (op, out, view)
}

fn area_mm2(engine: &Engine, area_id: Id) -> Option<f64> {
    let project = engine.project();
    let lm = project.floorplan.layer(CopperLayer::Top)?;
    let area = lm.area(area_id)?;
    let board = project.board();
    let ring = loop_polygon_on_board(&board, lm, &area.boundary)?;
    Some(polygon_area_mm2(&ring))
}

/// The 3-tab switcher renders `Layout | Floorplan | 3D` in exact order and
/// switches modes cleanly while preserving backward-compatible `is_3d()` / `set_3d()`.
#[test]
fn ribbon_tabs_are_layout_floorplan_3d_in_order_and_switch_cleanly() -> TestResult {
    let fx = floorplan_engine()?;
    let engine = fx.engine;
    let mut editor = PcbEditor::default();

    let ribbon = editor.ribbon(&engine);
    let tab_ids: Vec<&str> = ribbon.tabs.iter().map(|t| t.id).collect();
    let tab_labels: Vec<&str> = ribbon.tabs.iter().map(|t| t.label).collect();
    assert_eq!(tab_ids, vec!["layout", "floorplan", "3d"]);
    assert_eq!(tab_labels, vec!["Layout", "Floorplan", "3D"]);
    assert_eq!(editor.mode(), PcbMode::Layout);
    assert!(!editor.is_floorplan());
    assert!(!editor.is_3d());

    editor.on_tab("floorplan");
    let ribbon_fp = editor.ribbon(&engine);
    assert_eq!(editor.mode(), PcbMode::Floorplan);
    assert!(editor.is_floorplan());
    assert!(!editor.is_3d());
    assert!(!ribbon_fp.tabs[0].active);
    assert!(ribbon_fp.tabs[1].active);
    assert!(!ribbon_fp.tabs[2].active);

    editor.on_tab("3d");
    assert_eq!(editor.mode(), PcbMode::ThreeD);
    assert!(editor.is_3d());
    assert!(!editor.is_floorplan());

    // Backward-compatible `set_3d(false)` returns to Layout.
    editor.set_3d(false);
    assert_eq!(editor.mode(), PcbMode::Layout);
    assert!(!editor.is_3d());
    Ok(())
}

/// Showing, hiding, hovering floorplan overlays, switching colour mode, and
/// toggling 3D peel overlays rebuilds ZERO geometry (revision & 3D `LayerView` unchanged).
#[test]
fn floorplan_overlays_and_hover_rebuild_zero_geometry() -> TestResult {
    let fx = floorplan_engine()?;
    let engine = fx.engine;
    let ctx = egui::Context::default();
    fonts::setup_bundled_fonts(&ctx);
    let mut editor = framed_editor(&engine);
    let (_, _, view) = canvas_step(&ctx, &mut editor, &engine, vec![]);

    let rev_before = engine.revision();
    let cached_rev_before = editor.cached_revision;
    let layer_view_before = editor.layer_view();

    // Default visibility: off in Layout, on in Floorplan, off in 3D.
    assert!(!editor.floorplan_overlay_shown(CopperLayer::Top));
    editor.set_mode(PcbMode::Floorplan);
    assert!(editor.floorplan_overlay_shown(CopperLayer::Top));

    // Toggle overlay off/on, switch colour mode, hover an area, switch to 3D and toggle 3D peel overlay.
    editor.set_floorplan_overlay(CopperLayer::Top, false);
    assert!(!editor.floorplan_overlay_shown(CopperLayer::Top));
    editor.set_floorplan_overlay(CopperLayer::Top, true);
    assert_eq!(editor.floorplan_color_mode(), FloorplanColorMode::Function);
    editor.toggle_floorplan_color_mode();
    assert_eq!(
        editor.floorplan_color_mode(),
        FloorplanColorMode::LayerPastel
    );
    editor.set_floorplan_color_mode(FloorplanColorMode::Function);
    assert_eq!(editor.floorplan_color_mode(), FloorplanColorMode::Function);

    let area_pos = view.screen([10.0, 12.0]);
    let (_, out, _) = canvas_step(
        &ctx,
        &mut editor,
        &engine,
        vec![Event::PointerMoved(area_pos)],
    );
    // Hovering an area in Floorplan mode shows its hover rationale card!
    let painted: Vec<String> = crate::kit::text::tests::painted(&out)
        .into_iter()
        .map(|(t, ..)| t)
        .collect();
    assert!(
        painted.iter().any(|t| t.contains("Power stage")),
        "hover rationale card should show hovered area title; got {painted:?}"
    );
    assert!(
        painted
            .iter()
            .any(|t| t.contains("Input power and buck converter")),
        "hover rationale card should show area purpose; got {painted:?}"
    );

    // Switch to 3D and toggle Top Plan overlay on independently of LayerView.
    editor.set_mode(PcbMode::ThreeD);
    editor.set_floorplan_overlay(CopperLayer::Top, true);
    assert_eq!(engine.revision(), rev_before);
    assert_eq!(editor.cached_revision, cached_rev_before);
    assert_eq!(
        editor.layer_view(),
        layer_view_before,
        "toggling Plan overlays must never mutate 3D LayerView or rebuild meshes"
    );
    Ok(())
}

/// Dragging a shared floorplan edge moves both adjacent areas in ONE
/// `PlanCommand` = ONE undo step, updates live `plan.notes` immediately,
/// and Esc cancels a drag cleanly without committing.
#[test]
fn dragging_shared_edge_moves_both_areas_in_one_undo_step_and_updates_notes() -> TestResult {
    let FloorplanFixture {
        mut engine,
        left_id,
        right_id,
        shared_edge,
        ..
    } = floorplan_engine()?;
    let ctx = egui::Context::default();
    fonts::setup_bundled_fonts(&ctx);
    let mut editor = framed_editor(&engine);
    editor.set_mode(PcbMode::Floorplan);

    let (_, _, view) = canvas_step(&ctx, &mut editor, &engine, vec![]);
    let left_before = area_mm2(&engine, left_id).ok_or("left area before")?;
    let right_before = area_mm2(&engine, right_id).ok_or("right area before")?;
    let total_before = left_before + right_before;

    let start_pos = view.screen([20.0, 12.0]);
    let drag_to = view.screen([24.0, 12.0]);

    // First verify Esc cancels an active drag without emitting an operation.
    let _ = canvas_step(
        &ctx,
        &mut editor,
        &engine,
        vec![
            Event::PointerMoved(start_pos),
            Event::PointerButton {
                pos: start_pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
    );
    let _ = canvas_step(
        &ctx,
        &mut editor,
        &engine,
        vec![Event::PointerMoved(drag_to)],
    );
    assert!(
        editor.floorplan.drag.is_some(),
        "shared edge drag should be active"
    );
    assert!(
        editor.floorplan.live_notes.is_some(),
        "live plan.notes should be evaluated during drag"
    );
    let (esc_op, _, _) = canvas_step(
        &ctx,
        &mut editor,
        &engine,
        vec![
            Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
            Event::PointerButton {
                pos: drag_to,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ],
    );
    assert!(esc_op.is_none(), "Esc must cancel drag without committing");
    assert!(editor.floorplan.drag.is_none());

    // Now perform the real drag and release to commit ONE PlanCommand::EdgeReshape.
    let _ = canvas_step(
        &ctx,
        &mut editor,
        &engine,
        vec![
            Event::PointerMoved(start_pos),
            Event::PointerButton {
                pos: start_pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
    );
    let _ = canvas_step(
        &ctx,
        &mut editor,
        &engine,
        vec![Event::PointerMoved(drag_to)],
    );
    let (commit_op, _, _) = canvas_step(
        &ctx,
        &mut editor,
        &engine,
        vec![Event::PointerButton {
            pos: drag_to,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
    );

    let op = commit_op.ok_or("expected EdgeReshape operation on drag release")?;
    assert!(
        matches!(
            op,
            Operation::Plan(PlanCommand::EdgeReshape {
                layer: CopperLayer::Top,
                edge,
                ref bends,
            }) if edge == shared_edge && !bends.is_empty()
        ),
        "expected EdgeReshape on shared edge {shared_edge}, got {op:?}"
    );

    let rev_before = engine.revision();
    engine.apply(rev_before, op)?;
    assert_eq!(
        engine.revision(),
        rev_before + 1,
        "shared edge drag must commit in exactly ONE undo step"
    );

    let left_after = area_mm2(&engine, left_id).ok_or("left area after")?;
    let right_after = area_mm2(&engine, right_id).ok_or("right area after")?;
    assert!(
        left_after > left_before + 10.0,
        "left area should grow when shared edge bends right ({left_before} -> {left_after})"
    );
    assert!(
        right_after < right_before - 10.0,
        "right area should shrink equally ({right_before} -> {right_after})"
    );
    assert!(
        ((left_after + right_after) - total_before).abs() < 0.05,
        "adjacent areas must share the moved edge with zero gap/overlap"
    );

    // Notes evaluator immediately reflects the new revision.
    let _notes = editor.floorplan_notes(engine.project(), engine.revision());
    assert_eq!(
        editor.floorplan.cached_notes.as_ref().map(|(r, _)| *r),
        Some(engine.revision())
    );

    // One undo restores both areas atomically.
    engine.undo()?;
    let left_undone = area_mm2(&engine, left_id).ok_or("left area after undo")?;
    let right_undone = area_mm2(&engine, right_id).ok_or("right area after undo")?;
    assert!((left_undone - left_before).abs() < 0.01);
    assert!((right_undone - right_before).abs() < 0.01);
    Ok(())
}

/// Locking an edge via Plan card / `EdgeLock` prevents dragging it.
#[test]
fn locking_edge_prevents_dragging_it() -> TestResult {
    let FloorplanFixture {
        mut engine,
        shared_edge,
        ..
    } = floorplan_engine()?;
    let ctx = egui::Context::default();
    fonts::setup_bundled_fonts(&ctx);
    let mut editor = framed_editor(&engine);
    editor.set_mode(PcbMode::Floorplan);

    // Select the shared edge and lock it via PlanCommand::EdgeLock (same op Plan card emits).
    let edge_sel = super::FloorplanSelection::Edge {
        layer: CopperLayer::Top,
        id: shared_edge,
    };
    editor.set_floorplan_selection(Some(edge_sel));
    assert_eq!(editor.floorplan_selection(), Some(edge_sel));

    // Verify Plan card renders the "Lock edge" checkbox when the edge is selected.
    let card_out = crate::test_frame::run(
        &ctx,
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(340.0, 720.0))),
            ..Default::default()
        },
        |ui| {
            let _ = editor.subject_slot(ui, &engine);
        },
    );
    let card_texts: Vec<String> = crate::kit::text::tests::painted(&card_out)
        .into_iter()
        .map(|(t, ..)| t)
        .collect();
    assert!(
        card_texts.iter().any(|t| t == "Lock edge"),
        "Plan card must show Lock edge toggle for selected edge; got {card_texts:?}"
    );

    engine.apply(
        engine.revision(),
        Operation::Plan(PlanCommand::EdgeLock {
            layer: CopperLayer::Top,
            edges: vec![shared_edge],
            locked: true,
        }),
    )?;

    let (_, _, view) = canvas_step(&ctx, &mut editor, &engine, vec![]);
    let start_pos = view.screen([20.0, 12.0]);
    let drag_to = view.screen([25.0, 12.0]);
    let _ = canvas_step(
        &ctx,
        &mut editor,
        &engine,
        vec![
            Event::PointerMoved(start_pos),
            Event::PointerButton {
                pos: start_pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
    );
    let _ = canvas_step(
        &ctx,
        &mut editor,
        &engine,
        vec![Event::PointerMoved(drag_to)],
    );
    assert!(
        editor.floorplan.drag.is_none(),
        "locked edge must never start a drag"
    );
    let (commit_op, _, _) = canvas_step(
        &ctx,
        &mut editor,
        &engine,
        vec![Event::PointerButton {
            pos: drag_to,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
    );
    assert!(commit_op.is_none(), "locked edge must emit no reshape op");
    Ok(())
}

/// Proposal preview reflects exact `PlanDiff` elements; in-chat proposal card
/// expands rationale on **Why?** with ZERO model call and commits **Accept** in
/// ONE undo step.
#[test]
fn proposal_preview_matches_diff_and_chat_card_why_and_accept_work() -> TestResult {
    let FloorplanFixture {
        mut engine,
        shared_edge,
        corridor_id,
        ..
    } = floorplan_engine()?;
    let new_spine = vec![pt_nm(6.0, 28.0)?, pt_nm(34.0, 28.0)?];
    let new_width = Nm::from_mm_f64_rounded(2.4)?;
    let ops = vec![
        ProposalOp::ReshapeCorridor {
            layer: CopperLayer::Top,
            corridor: corridor_id,
            spine: new_spine.clone(),
            width_nm: Some(new_width),
        },
        ProposalOp::ReshapeEdge {
            layer: CopperLayer::Top,
            edge: shared_edge,
            bends: vec![pt_nm(23.0, 12.0)?],
        },
    ];
    let rationale_text = "Widening SPI bus corridor clears the estimated 2.2 mm requirement.";
    engine.apply(
        engine.revision(),
        Operation::Plan(PlanCommand::Propose {
            kind: ProposalKind::ReshapeCorridor,
            summary: "Widen SPI bus corridor to 2.4 mm".into(),
            operations: ops.clone(),
            notes_answered: Vec::new(),
            rationale: Some(Rationale {
                summary: rationale_text.into(),
                facts: vec![FactRef::PlanElement { id: corridor_id }],
            }),
        }),
    )?;

    let proposal = engine
        .project()
        .floorplan
        .proposals
        .last()
        .ok_or("proposal missing")?
        .clone();
    assert_eq!(proposal.status, ProposalStatus::Open);

    // Compare ProposalPreview::from_proposal against ProposalPreview::from_diff on a fork.
    let mut forked = engine.project().clone();
    apply_proposal_ops(&mut forked, &ops)?;
    let from_prop = ProposalPreview::from_proposal(engine.project(), &proposal);
    let from_diff = ProposalPreview::from_diff(engine.project(), &forked);
    assert_eq!(from_prop.moved_corridors.len(), 1);
    assert_eq!(from_diff.moved_corridors.len(), 1);
    assert_eq!(
        from_prop.moved_corridors[0].corridor,
        from_diff.moved_corridors[0].corridor
    );
    assert_eq!(
        from_prop.moved_corridors[0].new_spine_mm,
        from_diff.moved_corridors[0].new_spine_mm
    );
    assert_eq!(from_prop.moved_edges.len(), 1);
    assert_eq!(from_diff.moved_edges.len(), 1);
    assert_eq!(from_prop.moved_edges[0].edge, from_diff.moved_edges[0].edge);

    // Render Assistant column headlessly and drive "Why?" and "Accept" via AccessKit.
    let ctx = egui::Context::default();
    fonts::setup_bundled_fonts(&ctx);
    ctx.enable_accesskit();
    let mut assistant = Assistant::default();
    assistant.open = true;
    let mut cards = WorkflowCards::default();
    let now = Now {
        content_revision: engine.content_revision(),
        revision: engine.revision(),
        undo_label: None,
        context: "PCB · Floorplan".into(),
        folder: None,
    };

    let run_chat = |assistant: &mut Assistant,
                    cards: &mut WorkflowCards,
                    engine: &Engine,
                    events: Vec<Event>| {
        let mut actions = Vec::new();
        let out = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(380.0, 720.0))),
                events,
                ..Default::default()
            },
            |ui| {
                actions = assistant.column(ui, &now, cards, engine);
            },
        );
        (actions, out)
    };

    // Settle layout & verify rationale is collapsed initially.
    let _ = run_chat(&mut assistant, &mut cards, &engine, vec![]);
    let (_, out) = run_chat(&mut assistant, &mut cards, &engine, vec![]);
    let texts_collapsed: Vec<String> = crate::kit::text::tests::painted(&out)
        .into_iter()
        .map(|(t, ..)| t)
        .collect();
    assert!(
        !texts_collapsed
            .iter()
            .any(|t| t.contains("Widening SPI bus corridor")),
        "rationale should start collapsed before clicking Why?"
    );

    // Find and click "Why?" button -> expands rationale locally with ZERO ChatAction / ZERO model call.
    let why_rect = crate::kit::text::tests::painted(&out)
        .into_iter()
        .find(|(t, ..)| t == "Why?")
        .map(|(_, r, ..)| r)
        .ok_or("Why? button missing on proposal card")?;
    let why_pos = why_rect.center();
    let (a1, _) = run_chat(
        &mut assistant,
        &mut cards,
        &engine,
        vec![
            Event::PointerMoved(why_pos),
            Event::PointerButton {
                pos: why_pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
    );
    let (a2, _) = run_chat(
        &mut assistant,
        &mut cards,
        &engine,
        vec![Event::PointerButton {
            pos: why_pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
    );
    assert!(
        a1.is_empty() && a2.is_empty(),
        "Why? must trigger ZERO model call or action"
    );
    assert!(assistant.proposal_why_expanded.contains(&proposal.id));
    assert_eq!(
        assistant.proposal_hovered,
        Some(proposal.id),
        "hovering proposal card must report proposal_hovered for canvas preview"
    );

    let (_, out_expanded) = run_chat(&mut assistant, &mut cards, &engine, vec![]);
    let texts_expanded: Vec<String> = crate::kit::text::tests::painted(&out_expanded)
        .into_iter()
        .map(|(t, ..)| t)
        .collect();
    assert!(
        texts_expanded
            .iter()
            .any(|t| t.contains("Widening SPI bus corridor")),
        "clicking Why? must display stored rationale; got {texts_expanded:?}"
    );

    // Click "Accept" -> emits ChatAction::ProposalAccept(proposal.id).
    let accept_rect = crate::kit::text::tests::painted(&out_expanded)
        .into_iter()
        .find(|(t, ..)| t == "Accept")
        .map(|(_, r, ..)| r)
        .ok_or("Accept button missing on proposal card")?;
    let accept_pos = accept_rect.center();
    let _ = run_chat(
        &mut assistant,
        &mut cards,
        &engine,
        vec![
            Event::PointerMoved(accept_pos),
            Event::PointerButton {
                pos: accept_pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
    );
    let (accept_actions, _) = run_chat(
        &mut assistant,
        &mut cards,
        &engine,
        vec![Event::PointerButton {
            pos: accept_pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
    );
    assert_eq!(
        accept_actions,
        vec![ChatAction::ProposalAccept(proposal.id)]
    );

    // Committing Accept takes ONE undo step and applies both operations atomically.
    let rev_before = engine.revision();
    engine.apply(
        rev_before,
        Operation::Plan(PlanCommand::Decide {
            proposal: proposal.id,
            outcome: DecisionOutcome::Accepted,
            replaced_by: None,
            by: "person".into(),
            note: String::new(),
        }),
    )?;
    assert_eq!(engine.revision(), rev_before + 1);
    let lm = engine
        .project()
        .floorplan
        .layer(CopperLayer::Top)
        .ok_or("Top layer missing")?;
    let corr = lm.corridor(corridor_id).ok_or("corridor missing")?;
    assert_eq!(corr.width_nm, new_width);
    assert_eq!(corr.spine, new_spine);
    let edge_poly = edge_polyline_on_board(
        &engine.project().board(),
        lm,
        lm.edge(shared_edge).ok_or("edge missing")?,
    )
    .ok_or("edge polyline missing")?;
    assert_eq!(
        edge_poly.len(),
        3,
        "shared edge should now carry the proposed bend"
    );

    // One undo reverts the accepted proposal atomically.
    engine.undo()?;
    let corr_after_undo = engine
        .project()
        .floorplan
        .layer(CopperLayer::Top)
        .and_then(|m| m.corridor(corridor_id))
        .ok_or("corridor missing after undo")?;
    assert_ne!(corr_after_undo.width_nm, new_width);
    Ok(())
}
