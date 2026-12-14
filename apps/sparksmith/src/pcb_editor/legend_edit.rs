//! Manual editing and 2D canvas dragging of silkscreen component designators.
//!
//! A footprint designator's per-instance override (`TextPlacement`) lives in
//! the footprint's own axes so it turns and flips with the part. This module
//! converts cleanly between board coordinates (what the user sees and drags on
//! the 2D PCB canvas or edits in the Placement card) and footprint-local
//! offsets, hit-tests rendered silkscreen designators (including off-board
//! labels overhanging the board edge), and tracks live canvas drags that commit
//! as a single undoable `instance.set_text_placement`.
use super::{BoardView, PcbEditor, drawing_side, group, snap};
use egui::{Painter, Stroke};
use sparksmith_core::geometry::{Point, Transform2};
use sparksmith_core::ids::{GraphicId, Id};
use sparksmith_core::instances::text::{MAX_TEXT_OFFSET_MM, target};
use sparksmith_core::layout::{self, BoardDrawing, GraphicOwner, PlacedGraphic, PlacedItem};
use sparksmith_core::library::graphics::{Item, TextMetric};
use sparksmith_core::model::{Layer, TextPlacement};
use sparksmith_core::{InstanceCommand, Operation, Project};
use sparksmith_ui::theme::Tokens;

/// Footprint-local to board frame for one placed part's silkscreen designator.
#[derive(Clone, Copy, Debug)]
pub(super) struct DesignatorFrame {
    pub graphic: GraphicId,
    default_local: Point,
    transform: Transform2,
}

impl DesignatorFrame {
    /// Resolve the silkscreen designator frame of placed `instance`.
    pub(super) fn of(project: &Project, instance: Id) -> Option<Self> {
        let placement = project.placement_of(instance)?;
        let inst = project.instance(instance)?;
        let physical = sparksmith_core::instances::resolve(&project.library, inst)
            .ok()?
            .physical?;
        let footprint = &physical.footprint.definition;
        let graphic = target(project, instance, None).ok()?;
        let default_local = footprint.graphics.iter().find_map(|g| {
            (g.id == graphic)
                .then_some(&g.item)
                .and_then(|item| match item {
                    Item::Text(text) => Some(text.at.to_mm_f64()),
                    Item::Shape { .. } => None,
                })
        })?;
        let transform = layout::placement_transform(placement, &footprint.datum);
        Some(Self {
            graphic,
            default_local,
            transform,
        })
    }

    /// Board coordinates of the designator at footprint-local `offset` (mm).
    pub(super) fn board_position(&self, offset: Point) -> Point {
        clean_point(self.transform.apply([
            self.default_local[0] + offset[0],
            self.default_local[1] + offset[1],
        ]))
    }

    /// Footprint-local offset that places the designator at `board_pos` (mm).
    pub(super) fn offset_for_board(&self, board_pos: Point) -> Point {
        let local = self.transform.inverse().apply(board_pos);
        clean_point([
            local[0] - self.default_local[0],
            local[1] - self.default_local[1],
        ])
    }

    /// Footprint-local offset for `board_pos`, clamped to the core's valid range.
    pub(super) fn clamped_offset_for_board(&self, board_pos: Point) -> Point {
        let [dx, dy] = self.offset_for_board(board_pos);
        [
            dx.clamp(-MAX_TEXT_OFFSET_MM, MAX_TEXT_OFFSET_MM),
            dy.clamp(-MAX_TEXT_OFFSET_MM, MAX_TEXT_OFFSET_MM),
        ]
    }
}

/// A hit on a rendered silkscreen designator label on the 2D PCB canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LegendHit {
    pub instance: Id,
    pub graphic: GraphicId,
}

/// Live drag state while dragging a silkscreen designator on the 2D canvas.
#[derive(Clone, Debug)]
pub(super) struct LegendDrag {
    pub instance: Id,
    pub graphic: GraphicId,
    frame: DesignatorFrame,
    stored: TextPlacement,
    start_board: Point,
    grab: Point,
    current_board: Point,
}

impl LegendDrag {
    /// Start dragging the designator named by `hit` from board point `grab`.
    pub(super) fn start(project: &Project, hit: LegendHit, grab: Point) -> Option<Self> {
        let frame = DesignatorFrame::of(project, hit.instance)?;
        if frame.graphic != hit.graphic {
            return None;
        }
        let stored = project
            .instance(hit.instance)?
            .text_placements
            .get(&hit.graphic)
            .copied()
            .unwrap_or_default();
        let start_board = frame.board_position(stored.offset.to_mm_f64());
        Some(Self {
            instance: hit.instance,
            graphic: hit.graphic,
            frame,
            stored,
            start_board,
            grab,
            current_board: start_board,
        })
    }

    /// Update the preview target to `cursor` snapped to the board grid.
    pub(super) fn update(&mut self, cursor: Point) {
        let raw = [
            self.start_board[0] + cursor[0] - self.grab[0],
            self.start_board[1] + cursor[1] - self.grab[1],
        ];
        self.current_board = snap(raw);
    }

    /// Board-space displacement from the graphic's stored position to the preview.
    pub(super) fn board_delta(&self) -> Point {
        [
            self.current_board[0] - self.start_board[0],
            self.current_board[1] - self.start_board[1],
        ]
    }

    /// Board-space preview centre of the dragged designator.
    pub(super) fn target_board(&self) -> Point {
        self.current_board
    }

    /// Whether `owner` is the graphic currently being dragged.
    pub(super) fn matches(&self, owner: GraphicOwner) -> bool {
        matches!(
            owner,
            GraphicOwner::Part { instance, graphic }
                if instance == self.instance && graphic == self.graphic
        )
    }

    /// Commit the drag as one undoable `instance.set_text_placement`, or `None`
    /// if the designator stayed where it started.
    pub(super) fn finish(self) -> Option<Operation> {
        let offset = self.frame.clamped_offset_for_board(self.current_board);
        let stored_mm = self.stored.offset.to_mm_f64();
        if (offset[0] - stored_mm[0]).abs() < 1e-6 && (offset[1] - stored_mm[1]).abs() < 1e-6 {
            return None;
        }
        let offset_nm = sparksmith_core::units::PointNm::from_mm_f64_rounded(offset).ok()?;
        let next = TextPlacement {
            offset: offset_nm,
            ..self.stored
        };
        let placement = (next != TextPlacement::default()).then_some(next);
        Some(Operation::Instance(InstanceCommand::SetTextPlacement {
            instance: self.instance,
            graphic: Some(self.graphic),
            placement,
        }))
    }
}

/// Round to nanometre precision (1e-6 mm) and clear `-0.0` so rotated transforms
/// never display or commit floating-point dust.
fn clean_point(p: Point) -> Point {
    let clean = |v: f64| {
        let rounded = (v * 1e6).round() / 1e6;
        if rounded == 0.0 { 0.0 } else { rounded }
    };
    [clean(p[0]), clean(p[1])]
}

impl PcbEditor {
    /// Board coordinates of `instance`'s silkscreen designator at `offset`.
    pub(super) fn designator_board_position(
        project: &Project,
        instance: Id,
        offset: Point,
    ) -> Option<Point> {
        Some(DesignatorFrame::of(project, instance)?.board_position(offset))
    }

    /// The visible silkscreen designator label under `at` (including labels
    /// overhanging outside the board outline). Prefers the already-selected
    /// part's label, then the near side, then the far side.
    pub(super) fn pick_designator(
        &self,
        project: &Project,
        at: Point,
        tolerance: f64,
        metric: TextMetric,
    ) -> Option<LegendHit> {
        let layers = self.seen();
        let near = if self.from_bottom {
            Layer::Bottom
        } else {
            Layer::Top
        };
        let matches_at = |graphic: &PlacedGraphic| -> Option<(LegendHit, Layer)> {
            let GraphicOwner::Part {
                instance,
                graphic: gid,
            } = graphic.owner
            else {
                return None;
            };
            if !matches!(graphic.layer, BoardDrawing::Silkscreen(_))
                || !layers.drawing(graphic.layer)
                || self.part_hidden(instance)
                || !group::allows(&self.filter, group::Pick::Part(instance))
            {
                return None;
            }
            let PlacedItem::Text(text) = &graphic.item else {
                return None;
            };
            if !text.bounds(metric).inflated(tolerance).contains(at) {
                return None;
            }
            if target(project, instance, None).ok() != Some(gid) {
                return None;
            }
            Some((
                LegendHit {
                    instance,
                    graphic: gid,
                },
                drawing_side(graphic.layer),
            ))
        };
        let mut best: Option<(u8, LegendHit)> = None;
        for graphic in self.graphics.iter().rev() {
            let Some((hit, side)) = matches_at(graphic) else {
                continue;
            };
            let rank = if self.instance == Some(hit.instance) {
                0
            } else if side == near {
                1
            } else {
                2
            };
            if best.is_none_or(|(best_rank, _)| rank < best_rank) {
                best = Some((rank, hit));
                if rank == 0 {
                    break;
                }
            }
        }
        best.map(|(_, hit)| hit)
    }

    /// Paint a live guide from the owning part's centre to the designator's
    /// preview position while a silkscreen designator is being dragged.
    pub(super) fn paint_legend_drag(&self, painter: &Painter, view: BoardView, project: &Project) {
        let Some(drag) = &self.legend_drag else {
            return;
        };
        let Some(placement) = project.placement_of(drag.instance) else {
            return;
        };
        let color = Tokens::get().body_selected.gamma_multiply(0.75);
        let from = view.screen(placement.position_mm());
        let to = view.screen(drag.target_board());
        painter.line_segment([from, to], Stroke::new(1.0, color));
        painter.circle_filled(to, 2.5, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::ax_harness::{Fallible, Node, nodes};
    use crate::pcb_editor::raster_tests::view_of;
    use crate::refusal;
    use egui::accesskit::Role;
    use egui::{Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect};
    use sparksmith_core::fabrication::preflight;
    use sparksmith_core::layout::LayoutCommand;
    use sparksmith_core::library::graphics::Rotation;
    use sparksmith_core::{Engine, Project};
    use sparksmith_ui::fonts;

    const CARD: [f32; 2] = [320.0, 1200.0];
    const CANVAS: [f32; 2] = [900.0, 700.0];

    fn designator_at(project: &Project, instance: Id) -> Option<Point> {
        let gid = target(project, instance, None).ok()?;
        layout::placed_graphics(project).into_iter().find_map(|g| {
            let GraphicOwner::Part {
                instance: inst,
                graphic,
            } = g.owner
            else {
                return None;
            };
            if inst == instance && graphic == gid {
                match g.item {
                    PlacedItem::Text(text) => Some(text.at),
                    PlacedItem::Shape { .. } => None,
                }
            } else {
                None
            }
        })
    }

    fn legend_outside_for(engine: &Engine, instance: Id) -> Fallible<bool> {
        let report = preflight::report(
            engine.project(),
            engine.drafts(),
            None,
            engine.check_settings(),
        )?;
        Ok(report.items.iter().any(|item| {
            item.code == "fabrication.legend_outside"
                && item.objects.iter().any(
                    |o| matches!(o, sparksmith_core::ObjectRef::Instance { id } if *id == instance),
                )
        }))
    }

    /// Headless AccessKit driver for the Placement Inspector card (`subject_slot`).
    struct CardAx {
        ctx: egui::Context,
        editor: PcbEditor,
        engine: Engine,
        time: f64,
        nodes: Vec<Node>,
        texts: Vec<String>,
    }

    impl CardAx {
        fn new(engine: Engine, instance: Id) -> Self {
            sparksmith_ui::icon_svg::install();
            crate::kit::list::install();
            let ctx = egui::Context::default();
            fonts::setup_bundled_fonts(&ctx);
            ctx.enable_accesskit();
            let mut editor = PcbEditor::default();
            editor.set_selection(Some(instance), None, None);
            let mut this = Self {
                ctx,
                editor,
                engine,
                time: 0.0,
                nodes: Vec::new(),
                texts: Vec::new(),
            };
            this.settle();
            this
        }

        fn frame(&mut self, events: Vec<Event>) -> Fallible<Option<Operation>> {
            self.time += 0.25;
            let mut command = None;
            let output = crate::test_frame::run(
                &self.ctx,
                RawInput {
                    time: Some(self.time),
                    screen_rect: Some(Rect::from_min_size(
                        Pos2::ZERO,
                        egui::vec2(CARD[0], CARD[1]),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    command = self.editor.subject_slot(ui, &self.engine).output;
                    let _ = refusal::take_mark(ui.ctx());
                },
            );
            self.nodes = output
                .platform_output
                .accesskit_update
                .as_ref()
                .map(nodes)
                .unwrap_or_default();
            self.texts.clear();
            fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
                match shape {
                    egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
                    egui::Shape::Text(t) => out.push(t.galley.job.text.clone()),
                    _ => {}
                }
            }
            for clipped in &output.shapes {
                walk(&clipped.shape, &mut self.texts);
            }
            if let Some(op) = command.clone() {
                self.engine.apply(self.engine.revision(), op)?;
            }
            Ok(command)
        }

        fn settle(&mut self) {
            for _ in 0..3 {
                let _ = self.frame(vec![]);
            }
        }

        fn find(&self, role: Role, name: &str) -> Fallible<Node> {
            self.nodes
                .iter()
                .find(|n| n.role == role && n.name == name)
                .cloned()
                .ok_or_else(|| format!("no {role:?} named {name:?} in {:?}", self.nodes).into())
        }

        fn all(&self, role: Role, name: &str) -> Vec<&Node> {
            self.nodes
                .iter()
                .filter(|n| n.role == role && n.name == name)
                .collect()
        }

        fn has(&self, role: Role, name: &str) -> bool {
            self.nodes.iter().any(|n| n.role == role && n.name == name)
        }

        fn click_at(&mut self, pos: Pos2) -> Fallible {
            self.frame(vec![
                Event::PointerMoved(pos),
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ])?;
            self.frame(vec![Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }])?;
            self.settle();
            Ok(())
        }

        fn click(&mut self, role: Role, name: &str) -> Fallible {
            let pos = self.find(role, name)?.center();
            self.click_at(pos)
        }

        fn dropdown_for(&self, label: &str) -> Fallible<Pos2> {
            let row = self.find(Role::Label, label)?;
            self.nodes
                .iter()
                .find(|n| n.role == Role::ComboBox && (n.center().y - row.center().y).abs() < 6.0)
                .map(Node::center)
                .ok_or_else(|| format!("no dropdown for {label:?}").into())
        }

        fn key(&mut self, key: Key, modifiers: Modifiers) -> Fallible {
            self.frame(vec![Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }])?;
            self.frame(vec![Event::Key {
                key,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers,
            }])?;
            self.settle();
            Ok(())
        }

        fn type_text(&mut self, text: &str) -> Fallible {
            self.frame(vec![Event::Text(text.to_owned())])?;
            self.settle();
            Ok(())
        }
    }

    fn canvas_frame(
        editor: &mut PcbEditor,
        engine: &Engine,
        ctx: &egui::Context,
        events: Vec<Event>,
    ) -> Option<Operation> {
        let mut command = None;
        let _ = crate::test_frame::run(
            ctx,
            RawInput {
                screen_rect: Some(Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2(CANVAS[0], CANVAS[1]),
                )),
                events,
                ..Default::default()
            },
            |ui| command = editor.canvas(ui, engine),
        );
        command
    }

    fn canvas_drag(
        editor: &mut PcbEditor,
        engine: &Engine,
        ctx: &egui::Context,
        from: Pos2,
        to: Pos2,
    ) -> Option<Operation> {
        let mid = Pos2::new((from.x + to.x) * 0.5, (from.y + to.y) * 0.5);
        let mut last = None;
        for events in [
            vec![
                Event::PointerMoved(from),
                Event::PointerButton {
                    pos: from,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
            vec![Event::PointerMoved(mid)],
            vec![Event::PointerMoved(to)],
            vec![Event::PointerButton {
                pos: to,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }],
        ] {
            let op = canvas_frame(editor, engine, ctx, events);
            last = last.or(op);
        }
        last
    }

    #[test]
    fn designator_frame_roundtrips_board_and_offset_on_rotations_and_sides() -> Fallible {
        let mut engine = Engine::demo()?;
        let id = engine
            .project()
            .placements
            .iter()
            .find(|p| target(engine.project(), p.instance, None).is_ok())
            .map(|p| p.instance)
            .ok_or("no part with silkscreen designator")?;
        for layer in [Layer::Top, Layer::Bottom] {
            for rot in [0.0, 90.0, 180.0, 270.0] {
                let placement = engine.project().placement_of(id).cloned().ok_or("placed")?;
                engine.apply(
                    engine.revision(),
                    Operation::Layout(LayoutCommand::MoveParts {
                        moves: vec![sparksmith_core::layout::arrange::PartMove {
                            instance: id,
                            position: placement.position_mm(),
                            rotation_deg: rot,
                            layer,
                        }],
                        copper: None,
                    }),
                )?;
                let frame = DesignatorFrame::of(engine.project(), id).ok_or("frame")?;
                let target_board = [17.25, 23.75];
                let offset = frame.offset_for_board(target_board);
                let roundtrip = frame.board_position(offset);
                assert!(
                    (roundtrip[0] - target_board[0]).abs() < 1e-5
                        && (roundtrip[1] - target_board[1]).abs() < 1e-5,
                    "{layer:?} {rot}°: {roundtrip:?} vs {target_board:?}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn inspector_controls_visibility_board_position_turn_and_reset() -> Fallible {
        let engine = Engine::demo()?;
        let id = engine
            .project()
            .placements
            .iter()
            .find(|p| target(engine.project(), p.instance, None).is_ok())
            .map(|p| p.instance)
            .ok_or("no part with silkscreen designator")?;
        let gid = target(engine.project(), id, None)?;
        let mut ax = CardAx::new(engine, id);

        // The Designator section exposes Visible, Board position, Offset, and Turn.
        assert!(ax.texts.iter().any(|t| t == "DESIGNATOR"), "{:?}", ax.texts);
        let vis = ax.find(Role::CheckBox, "Visible")?;
        assert_eq!(vis.toggled, Some(true));
        assert_eq!(ax.all(Role::TextInput, "Board position").len(), 2);
        assert_eq!(ax.all(Role::TextInput, "Offset").len(), 2);
        let _ = ax.dropdown_for("Turn")?;
        assert!(!ax.has(Role::Button, "Reset"), "no override yet");

        // Toggle Visible off: hides designator on silkscreen and keeps it out of fallback labels.
        let rev = ax.engine.revision();
        ax.click(Role::CheckBox, "Visible")?;
        assert_eq!(ax.engine.revision(), rev + 1);
        let stored = ax
            .engine
            .project()
            .instance(id)
            .and_then(|i| i.text_placements.get(&gid))
            .copied()
            .ok_or("stored hidden placement")?;
        assert!(stored.hidden);
        assert!(designator_at(ax.engine.project(), id).is_none());
        assert!(
            ax.editor.labelled.contains(&id),
            "hidden designator must not trigger fallback label"
        );
        assert_eq!(ax.find(Role::CheckBox, "Visible")?.toggled, Some(false));

        // Toggle Visible back on.
        ax.click(Role::CheckBox, "Visible")?;
        assert!(designator_at(ax.engine.project(), id).is_some());

        // Edit Board position X via keyboard and commit with Enter.
        let pos_x = ax
            .all(Role::TextInput, "Board position")
            .first()
            .map(|n| n.center())
            .ok_or("no Board position X input")?;
        let before = designator_at(ax.engine.project(), id).ok_or("visible")?;
        let target_x = (before[0] + 3.5).round();
        ax.click_at(pos_x)?;
        ax.key(Key::A, Modifiers::COMMAND)?;
        ax.type_text(&format!("{target_x}"))?;
        ax.key(Key::Enter, Modifiers::NONE)?;
        let after = designator_at(ax.engine.project(), id).ok_or("visible after move")?;
        assert!(
            (after[0] - target_x).abs() < 1e-4 && (after[1] - before[1]).abs() < 1e-4,
            "moved board pos: {after:?} vs target x={target_x}, y={}",
            before[1]
        );

        // Change Turn to 90°.
        let turn_combo = ax.dropdown_for("Turn")?;
        ax.click_at(turn_combo)?;
        ax.click(Role::Button, "90°")?;
        let turned = ax
            .engine
            .project()
            .instance(id)
            .and_then(|i| i.text_placements.get(&gid))
            .copied()
            .ok_or("stored turn")?;
        assert_eq!(turned.turn, Rotation::R90);

        // Reset restores default position, turn, and visibility in one step.
        let rev_before_reset = ax.engine.revision();
        ax.click(Role::Button, "Reset")?;
        assert_eq!(ax.engine.revision(), rev_before_reset + 1);
        assert!(
            ax.engine
                .project()
                .instance(id)
                .is_some_and(|i| !i.text_placements.contains_key(&gid))
        );
        assert!(!ax.has(Role::Button, "Reset"));

        // Undo brings the customized placement back and the card follows the document.
        ax.engine.undo()?;
        ax.settle();
        assert_eq!(
            ax.engine
                .project()
                .instance(id)
                .and_then(|i| i.text_placements.get(&gid))
                .map(|p| p.turn),
            Some(Rotation::R90)
        );
        Ok(())
    }

    #[test]
    fn dragging_off_board_designator_moves_it_onto_board_and_clears_preflight() -> Fallible {
        let mut engine = Engine::showcase()?;
        let id = engine
            .project()
            .placements
            .iter()
            .find(|p| target(engine.project(), p.instance, None).is_ok())
            .map(|p| p.instance)
            .ok_or("no placed part with designator")?;
        let gid = target(engine.project(), id, None)?;
        let part_pos_before = engine
            .project()
            .placement_of(id)
            .map(|p| p.position_mm())
            .ok_or("placed")?;
        let frame = DesignatorFrame::of(engine.project(), id).ok_or("frame")?;
        let board_size = engine.project().board_size.to_mm_f64();
        // Place the designator outside the left board edge so preflight warns.
        let off_board = [-2.5, board_size[1] * 0.5];
        engine.apply(
            engine.revision(),
            Operation::Instance(InstanceCommand::SetTextPlacement {
                instance: id,
                graphic: Some(gid),
                placement: Some(TextPlacement {
                    offset: sparksmith_core::units::PointNm::from_mm_f64_rounded(
                        frame.offset_for_board(off_board),
                    )?,
                    turn: Rotation::R0,
                    hidden: false,
                }),
            }),
        )?;
        // Lock the component itself to prove designator dragging still works.
        engine.apply(
            engine.revision(),
            Operation::Layout(LayoutCommand::LockObjects {
                objects: sparksmith_core::layout::several::Objects {
                    parts: vec![id],
                    ..Default::default()
                },
                locked: true,
            }),
        )?;
        assert!(
            legend_outside_for(&engine, id)?,
            "off-board designator should trigger fabrication.legend_outside"
        );

        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        editor.set_selection(None, None, None);
        canvas_frame(&mut editor, &engine, &ctx, vec![]);

        let view = view_of(&editor, &engine);
        let from_world = designator_at(engine.project(), id).ok_or("off-board text")?;
        let to_world = [board_size[0] * 0.5, board_size[1] * 0.5];
        let op = canvas_drag(
            &mut editor,
            &engine,
            &ctx,
            view.screen(from_world),
            view.screen(to_world),
        );
        let Some(op @ Operation::Instance(InstanceCommand::SetTextPlacement { .. })) = op else {
            return Err(format!("expected SetTextPlacement from legend drag, got {op:?}").into());
        };
        let rev = engine.revision();
        engine.apply(rev, op)?;
        assert_eq!(engine.revision(), rev + 1, "one undo step");
        // The component body itself stayed locked in place.
        assert_eq!(
            engine.project().placement_of(id).map(|p| p.position_mm()),
            Some(part_pos_before)
        );
        // The designator moved onto the board near the drop target.
        let landed = designator_at(engine.project(), id).ok_or("moved text")?;
        assert!(
            (landed[0] - to_world[0]).abs() <= 1.0 && (landed[1] - to_world[1]).abs() <= 1.0,
            "expected designator near {to_world:?}, got {landed:?}"
        );
        // The off-board legend preflight warning is resolved!
        assert!(
            !legend_outside_for(&engine, id)?,
            "moving designator onto board should clear fabrication.legend_outside"
        );

        // Unlocking and dragging a part by its body still moves the part body.
        engine.apply(
            engine.revision(),
            Operation::Layout(LayoutCommand::LockObjects {
                objects: sparksmith_core::layout::several::Objects {
                    parts: vec![id],
                    ..Default::default()
                },
                locked: false,
            }),
        )?;
        canvas_frame(&mut editor, &engine, &ctx, vec![]);
        let body_op = canvas_drag(
            &mut editor,
            &engine,
            &ctx,
            view.screen(part_pos_before),
            view.screen([part_pos_before[0] + 4.0, part_pos_before[1] + 2.0]),
        );
        assert!(
            matches!(
                body_op,
                Some(Operation::Layout(LayoutCommand::MoveParts { ref moves, .. }))
                    if moves.len() == 1 && moves[0].instance == id
            ),
            "normal body drag still moves component: {body_op:?}"
        );
        Ok(())
    }
}
