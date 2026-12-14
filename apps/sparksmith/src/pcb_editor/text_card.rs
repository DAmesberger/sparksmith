//! The Designator section of the Placement card: whether and where this part
//! prints its silkscreen designator. Visible and Turn commit on choice, Board
//! position and Offset (x and y together) commit on Enter or focus loss, and
//! Reset restores the footprint's default, each as one
//! `instance.set_text_placement` and one undo step.
use super::legend_edit::DesignatorFrame;
use super::placement_card::COORDINATE_LIMIT;
use super::{Field, PcbEditor, focus_within};
use crate::kit;
use crate::refusal::{self, Origin};
use egui::Ui;
use sparksmith_core::instances::text::MAX_TEXT_OFFSET_MM;
use sparksmith_core::library::graphics::Rotation;
use sparksmith_core::model::TextPlacement;
use sparksmith_core::{Id, InstanceCommand, Operation, Project};

fn turn_options() -> [(Rotation, String); 4] {
    [
        (Rotation::R0, "0°"),
        (Rotation::R90, "90°"),
        (Rotation::R180, "180°"),
        (Rotation::R270, "270°"),
    ]
    .map(|(turn, name)| (turn, name.to_owned()))
}

fn differs(a: [f64; 2], b: [f64; 2]) -> bool {
    (a[0] - b[0]).abs() > 1e-6 || (a[1] - b[1]).abs() > 1e-6
}

impl PcbEditor {
    /// DESIGNATOR, for a part whose footprint prints one on the silkscreen.
    pub(super) fn text_section(
        &mut self,
        ui: &mut Ui,
        project: &Project,
        instance: Id,
    ) -> Option<Operation> {
        let frame = DesignatorFrame::of(project, instance)?;
        let graphic = frame.graphic;
        let stored = project
            .instance(instance)?
            .text_placements
            .get(&graphic)
            .copied()
            .unwrap_or_default();
        let stored_offset_mm = stored.offset.to_mm_f64();
        let current_board = frame.board_position(stored_offset_mm);
        if self.sent.get(&Field::TextPosition) != Some(&self.text_position) {
            self.errors.0.remove(&Field::TextPosition);
        }
        if self.sent.get(&Field::TextOffset) != Some(&self.text_offset) {
            self.errors.0.remove(&Field::TextOffset);
        }
        let mut placement = None;
        let mut origin_field = Field::TextOffset;
        let mut reset = false;
        let mut focused = None;
        kit::section(ui, "pcb-text", "Designator", true, None, |ui| {
            let mut visible = !stored.hidden;
            if kit::check_row(ui, "Visible", &mut visible) && visible == stored.hidden {
                placement = Some(TextPlacement {
                    hidden: !visible,
                    ..stored
                });
            }
            let board_pos = ui.scope(|ui| {
                kit::pair_row(
                    ui,
                    "Board position",
                    &mut self.text_position,
                    "mm",
                    -COORDINATE_LIMIT..=COORDINATE_LIMIT,
                );
            });
            if let Some(message) = self.errors.0.get(&Field::TextPosition) {
                kit::field_error(ui, &board_pos.response, message, true);
            }
            let offset = ui.scope(|ui| {
                kit::pair_row(
                    ui,
                    "Offset",
                    &mut self.text_offset,
                    "mm",
                    -MAX_TEXT_OFFSET_MM..=MAX_TEXT_OFFSET_MM,
                );
            });
            if let Some(message) = self.errors.0.get(&Field::TextOffset) {
                kit::field_error(ui, &offset.response, message, true);
            }
            if focus_within(ui, board_pos.response.rect) {
                focused = Some(Field::TextPosition);
            } else if focus_within(ui, offset.response.rect) {
                focused = Some(Field::TextOffset);
            }
            let mut turn = stored.turn;
            if kit::choice_row(ui, "Turn", &mut turn, &turn_options()) && turn != stored.turn {
                placement = Some(TextPlacement { turn, ..stored });
            }
            if stored != TextPlacement::default() {
                let state = if stored.hidden {
                    "Hidden on this part"
                } else if differs(stored_offset_mm, [0.0, 0.0]) {
                    "Moved on this part"
                } else {
                    "Turned on this part"
                };
                reset = kit::summary_row(ui, state, Some("Reset"));
            }
        });
        if self.card_escape {
            match focused.or(self.text_editing) {
                Some(Field::TextPosition) => self.text_position = current_board,
                Some(Field::TextOffset) => self.text_offset = stored_offset_mm,
                _ => {}
            }
        }
        self.text_editing = focused;
        if focused.is_none() && placement.is_none() {
            if differs(self.text_position, current_board)
                && self.sent.get(&Field::TextPosition) != Some(&self.text_position)
            {
                self.sent.insert(Field::TextPosition, self.text_position);
                self.errors.0.remove(&Field::TextPosition);
                origin_field = Field::TextPosition;
                if let Ok(offset) = sparksmith_core::units::PointNm::from_mm_f64_rounded(
                    frame.offset_for_board(self.text_position),
                ) {
                    placement = Some(TextPlacement { offset, ..stored });
                }
            } else if differs(self.text_offset, stored_offset_mm)
                && self.sent.get(&Field::TextOffset) != Some(&self.text_offset)
            {
                self.sent.insert(Field::TextOffset, self.text_offset);
                self.errors.0.remove(&Field::TextOffset);
                origin_field = Field::TextOffset;
                if let Ok(offset) =
                    sparksmith_core::units::PointNm::from_mm_f64_rounded(self.text_offset)
                {
                    placement = Some(TextPlacement { offset, ..stored });
                }
            }
        }
        if !reset && placement.is_none() {
            return None;
        }
        refusal::mark(ui.ctx(), Origin::Field(origin_field.id()));
        Some(Operation::Instance(InstanceCommand::SetTextPlacement {
            instance,
            graphic: Some(graphic),
            placement: if reset { None } else { placement },
        }))
    }
}
