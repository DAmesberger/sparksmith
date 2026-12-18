//! Several board objects selected in Layout and 3D: ⇧- or ⌘-click, the
//! selection rectangle, ⌘A and a Locate of several tracks, and what the
//! group does together. One object selected stays the single selection the
//! rest of the editor reads, so [`Group`] only ever holds two or more.
//! A group drag is one `layout.move_parts` (its selected tracks and vias
//! slide with the parts), Delete one
//! `layout.delete_objects`, Lock one `layout.lock_objects`, and align and
//! distribute one `layout.align` or `layout.distribute` (the registry's
//! `pcb.align-*` and `pcb.distribute-*` commands).
//!
//! The selection filter decides which kinds a click, a drag, the rectangle and ⌘A
//! may take. It is kept per user in the settings, so it outlasts the session.
//!
//! The rectangle follows Solidcraft's (`selection::BoxSel`), as the
//! schematic's does: left to right takes what is wholly inside, right to
//! left what it touches, and ⇧ adds.
use super::menu::Hit;
use super::{BoardView, PcbEditor, Placement, body_polygon, fill_paint, opposite};
use crate::commands::PcbArrange;
use crate::kit;
use egui::{Pos2, Ui};
use sparksmith_core::instances::blocks::BlockCommand;
use sparksmith_core::layout::arrange::{CopperMove, PartMove};
use sparksmith_core::layout::several::Objects;
use sparksmith_core::layout::{self, LayoutCommand};
use sparksmith_core::{Id, Operation, Point, Project};
use sparksmith_ui::selection::BoxSel;
use std::collections::BTreeSet;

/// The objects of a selection, by kind.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Group {
    pub parts: BTreeSet<Id>,
    pub tracks: BTreeSet<Id>,
    pub vias: BTreeSet<Id>,
    pub fills: BTreeSet<Id>,
    pub blocks: BTreeSet<Id>,
}

/// One selectable board object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pick {
    Part(Id),
    Track(Id),
    Via(Id),
    Fill(Id),
    Block(Id),
}

impl Pick {
    /// The object a click on `hit` selects (a pad selects its part).
    pub(super) fn of(hit: Hit) -> Option<Self> {
        match hit {
            Hit::Pad(id, _, _) | Hit::Part(id) | Hit::Tie(id, _) => Some(Self::Part(id)),
            Hit::Track(id, _) => Some(Self::Track(id)),
            Hit::Via(id, _) => Some(Self::Via(id)),
            Hit::Fill(id, _) => Some(Self::Fill(id)),
            Hit::Block(id) => Some(Self::Block(id)),
            // Sketch features are inspected individually; layout group commands
            // accept only parts, tracks, vias, fills and blocks.
            Hit::Hole(_) | Hit::Keepout(_) | Hit::BoardText(_) | Hit::Nothing => None,
        }
    }

    /// The object a click on a 3D body selects, as a Layout click on the
    /// same object does: a pad or a package selects its part.
    pub(super) fn of_body(s: &sparksmith_solidcraft::project::Source) -> Option<Self> {
        match (s.instance, s.via, s.fill, s.track) {
            (Some(id), ..) if s.pad.is_some() => Some(Self::Part(id)),
            (None, Some(id), ..) => Some(Self::Via(id)),
            (_, _, Some(id), _) => Some(Self::Fill(id)),
            (Some(id), ..) => Some(Self::Part(id)),
            (None, None, None, Some(id)) => Some(Self::Track(id)),
            _ => None,
        }
    }
}

impl Group {
    pub fn len(&self) -> usize {
        self.parts.len()
            + self.tracks.len()
            + self.vias.len()
            + self.fills.len()
            + self.blocks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn set(&mut self, pick: Pick) -> (&mut BTreeSet<Id>, Id) {
        match pick {
            Pick::Part(id) => (&mut self.parts, id),
            Pick::Track(id) => (&mut self.tracks, id),
            Pick::Via(id) => (&mut self.vias, id),
            Pick::Fill(id) => (&mut self.fills, id),
            Pick::Block(id) => (&mut self.blocks, id),
        }
    }

    pub(super) fn insert(&mut self, pick: Pick) {
        let (set, id) = self.set(pick);
        set.insert(id);
    }

    pub(super) fn contains(&self, pick: Pick) -> bool {
        match pick {
            Pick::Part(id) => self.parts.contains(&id),
            Pick::Track(id) => self.tracks.contains(&id),
            Pick::Via(id) => self.vias.contains(&id),
            Pick::Fill(id) => self.fills.contains(&id),
            Pick::Block(id) => self.blocks.contains(&id),
        }
    }

    /// Add `pick`, or take it out when it is in.
    fn toggle(&mut self, pick: Pick) {
        let (set, id) = self.set(pick);
        if !set.remove(&id) {
            set.insert(id);
        }
    }

    fn picks(&self) -> Vec<Pick> {
        let parts = self.parts.iter().map(|&id| Pick::Part(id));
        let tracks = self.tracks.iter().map(|&id| Pick::Track(id));
        let vias = self.vias.iter().map(|&id| Pick::Via(id));
        let fills = self.fills.iter().map(|&id| Pick::Fill(id));
        let blocks = self.blocks.iter().map(|&id| Pick::Block(id));
        parts
            .chain(tracks)
            .chain(vias)
            .chain(fills)
            .chain(blocks)
            .collect()
    }

    /// The objects as the typed commands name them.
    pub(super) fn objects(&self) -> Objects {
        Objects {
            parts: self.parts.iter().copied().collect(),
            tracks: self.tracks.iter().copied().collect(),
            vias: self.vias.iter().copied().collect(),
            fills: self.fills.iter().copied().collect(),
        }
    }

    /// "2 parts, 3 tracks".
    pub fn summary(&self) -> String {
        let counts = [
            (self.parts.len(), "part", "parts"),
            (self.tracks.len(), "track", "tracks"),
            (self.vias.len(), "via", "vias"),
            (self.fills.len(), "fill", "fills"),
            (self.blocks.len(), "block", "blocks"),
        ];
        counts
            .into_iter()
            .filter(|(count, _, _)| *count > 0)
            .map(|(count, one, many)| format!("{count} {}", if count == 1 { one } else { many }))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Whether every object is locked.
    pub(super) fn all_locked(&self, project: &Project) -> bool {
        self.parts
            .iter()
            .all(|id| project.placement_of(*id).is_some_and(|p| p.locked))
            && self
                .tracks
                .iter()
                .all(|id| project.tracks.iter().any(|t| t.id == *id && t.locked))
            && self
                .vias
                .iter()
                .all(|id| project.vias.iter().any(|v| v.id == *id && v.locked))
            && self
                .fills
                .iter()
                .all(|id| project.fill(*id).is_some_and(|f| f.locked))
            && self
                .blocks
                .iter()
                .all(|id| project.block(*id).is_some_and(|b| b.locked))
    }

    /// Only what is still in `project`.
    fn existing(&self, project: &Project) -> Group {
        let mut kept = self.clone();
        kept.parts.retain(|id| project.placement_of(*id).is_some());
        kept.tracks
            .retain(|id| project.tracks.iter().any(|t| t.id == *id));
        kept.vias
            .retain(|id| project.vias.iter().any(|v| v.id == *id));
        kept.fills.retain(|id| project.fill(*id).is_some());
        kept.blocks.retain(|id| project.block(*id).is_some());
        kept
    }
}

/// Which kinds a click, the selection rectangle and ⌘A may select. Pads
/// select their part, so they go with Parts. Kept per user in the settings.
pub use sparksmith_io::settings::SelectionFilter as SelectFilter;

/// Whether `filter` lets a click select `pick`: the one rule a Layout
/// click, a 3D click, the rectangle and ⌘A all ask.
pub(super) fn allows(filter: &SelectFilter, pick: Pick) -> bool {
    match pick {
        Pick::Part(_) => filter.parts,
        Pick::Track(_) => filter.tracks,
        Pick::Via(_) => filter.vias,
        Pick::Fill(_) => filter.fills,
        Pick::Block(_) => filter.blocks,
    }
}

/// A drag of the group's parts, or of one block's: the poses they started at, where the
/// pointer took hold and how far the parts have come (on the grid).
#[derive(Clone, Debug)]
pub(super) struct GroupDrag {
    pub parts: Vec<Placement>,
    /// The block it drags, when it drags one block.
    pub block: Option<Id>,
    pub grab: Point,
    pub by: Point,
}

impl PcbEditor {
    /// What is selected, as a group of any size. A part a Locate selected
    /// with the inspected one is selected too.
    pub fn selected(&self) -> Group {
        if !self.group.is_empty() {
            return self.group.clone();
        }
        let mut group = Group::default();
        if let Some(id) = self.instance {
            group.parts.insert(id);
        }
        group.parts.extend(self.also.iter().copied());
        if let Some(id) = self.track {
            group.tracks.insert(id);
        }
        if let Some(id) = self.via {
            group.vias.insert(id);
        }
        if let Some(id) = self.fill {
            group.fills.insert(id);
        }
        if let Some(id) = self.block {
            group.blocks.insert(id);
        }
        group
    }

    /// Make `group` the selection: nothing, the single selection for one
    /// object (with its net lit, as a click does), or a group.
    pub(super) fn set_group(&mut self, group: Group, project: &Project) {
        self.set_selection(None, None, None);
        match group.picks()[..] {
            [] => {}
            [Pick::Part(id)] => self.set_selection(Some(id), None, None),
            [Pick::Track(id)] => {
                let net = project.tracks.iter().find(|t| t.id == id).map(|t| t.net);
                self.set_selection(None, Some(id), net);
            }
            [Pick::Via(id)] => {
                let net = project.vias.iter().find(|v| v.id == id).map(|v| v.net);
                self.select_via(id, net);
            }
            [Pick::Fill(id)] => {
                let net = project.fill(id).and_then(|f| f.net);
                self.select_fill(id, net);
            }
            [Pick::Block(id)] => self.select_block(id),
            _ => self.group = group,
        }
    }

    /// ⇧- or ⌘-click: add what `hit` names, or take it out. The filter
    /// decides what `hit` can be.
    pub(super) fn toggle_hit(&mut self, hit: Hit, project: &Project) {
        if let Some(pick) = Pick::of(hit) {
            self.toggle_pick(pick, project);
        }
    }

    fn toggle_pick(&mut self, pick: Pick, project: &Project) {
        let mut group = self.selected();
        group.toggle(pick);
        self.set_group(group, project);
    }

    /// A 3D pick with ⇧ or ⌘: add the object, or take it out. `along` is
    /// every body under the pointer, nearest first; the first the filter
    /// allows is the one ([`Self::selectable_body`]).
    pub fn toggle_picked(
        &mut self,
        along: &[&sparksmith_solidcraft::project::Source],
        project: &Project,
    ) {
        if let Some(pick) = self.selectable_body(along).and_then(Pick::of_body) {
            self.toggle_pick(pick, project);
        }
    }

    /// The first of `along` (the bodies under a 3D click, nearest first)
    /// the selection filter lets a click select. Kinds it leaves out pass
    /// the click on to what lies behind, as a Layout click passes them to
    /// what lies below ([`allows`] decides both).
    pub(super) fn selectable_body<'a>(
        &self,
        along: &[&'a sparksmith_solidcraft::project::Source],
    ) -> Option<&'a sparksmith_solidcraft::project::Source> {
        along
            .iter()
            .copied()
            .find(|s| s.hole.is_some() || Pick::of_body(s).is_some_and(|p| allows(&self.filter, p)))
    }

    /// Drop what the last edit, undo or redo took away.
    pub(super) fn prune_group(&mut self, project: &Project) {
        if self.group.is_empty() {
            return;
        }
        let kept = self.group.existing(project);
        if kept != self.group {
            self.set_group(kept, project);
        }
    }

    pub fn can_select_all(&self) -> Result<(), String> {
        if self.update.is_open() {
            return Err("Finish the review first".into());
        }
        if self.shape.active {
            return Err("Leave the board shape first".into());
        }
        Ok(())
    }

    /// ⌘A: everything the filter allows on the shown layers, in the Select
    /// tool.
    pub fn select_all(&mut self, project: &Project) {
        self.end_route();
        self.cancel_drag();
        let seen = self.seen();
        let f = self.filter;
        let group = Group {
            parts: project
                .placements
                .iter()
                .filter(|p| f.parts && !self.part_hidden(p.instance))
                .map(|p| p.instance)
                .collect(),
            tracks: project
                .tracks
                .iter()
                .filter(|t| f.tracks && seen.copper_layer(t.layer) && !self.track_hidden(t.id))
                .map(|t| t.id)
                .collect(),
            vias: project
                .vias
                .iter()
                .filter(|v| f.vias && seen.via(v, &self.stack) && !self.via_hidden(v.id))
                .map(|v| v.id)
                .collect(),
            fills: project
                .fills
                .iter()
                .filter(|fill| f.fills && self.fill_shown(fill))
                .map(|fill| fill.id)
                .collect(),
            blocks: self.blocks_taken(|_| true),
        };
        self.set_group(group, project);
    }

    /// What the rectangle `bx` takes: shown objects the filter allows.
    pub(super) fn box_pick(&self, project: &Project, view: BoardView, bx: &BoxSel) -> Group {
        let seen = self.seen();
        let f = self.filter;
        let screen = |points: &[Point]| -> Vec<Pos2> {
            let mut out: Vec<Pos2> = points.iter().map(|p| view.screen(*p)).collect();
            if let Some(first) = out.first().copied() {
                out.push(first);
            }
            out
        };
        let mut group = Group {
            blocks: self.blocks_taken(|ring| bx.takes(&screen(ring))),
            ..Group::default()
        };
        if f.parts {
            group.parts = project
                .placements
                .iter()
                .filter(|p| !self.part_hidden(p.instance))
                .filter(|p| body_polygon(project, p).is_some_and(|c| bx.takes(&screen(&c))))
                .map(|p| p.instance)
                .collect();
        }
        if f.tracks {
            group.tracks = project
                .tracks
                .iter()
                .filter(|t| seen.copper_layer(t.layer) && !self.track_hidden(t.id))
                .filter(|t| bx.takes(&[view.screen(t.start_mm()), view.screen(t.end_mm())]))
                .map(|t| t.id)
                .collect();
        }
        if f.vias {
            group.vias = project
                .vias
                .iter()
                .filter(|v| seen.via(v, &self.stack) && !self.via_hidden(v.id))
                .filter(|v| {
                    let Some((c, r)) = self.layout_copper.via_extent(v.id) else {
                        return false;
                    };
                    let square = [
                        [c[0] - r, c[1] - r],
                        [c[0] + r, c[1] - r],
                        [c[0] + r, c[1] + r],
                        [c[0] - r, c[1] + r],
                    ];
                    bx.takes(&screen(&square))
                })
                .map(|v| v.id)
                .collect();
        }
        if f.fills {
            group.fills = project
                .fills
                .iter()
                .filter(|fill| self.fill_shown(fill))
                .filter(|fill| bx.takes(&screen(&fill_paint::vertices(&fill.outline))))
                .map(|fill| fill.id)
                .collect();
        }
        group
    }

    /// The rectangle was let go: it replaces the selection, or adds to it
    /// with ⇧ or ⌘ held.
    pub(super) fn finish_box(&mut self, project: &Project, picked: Group, add: bool) {
        let mut group = if add {
            self.selected()
        } else {
            Group::default()
        };
        for pick in picked.picks() {
            group.insert(pick);
        }
        self.set_group(group, project);
    }

    /// What a press on `hit`, over `part`, takes hold of in the group: its
    /// name, when it is the group's.
    pub(super) fn grabbed(&self, project: &Project, hit: Hit, part: Option<Id>) -> Option<String> {
        if let Some(id) = part.filter(|id| self.group.parts.contains(id)) {
            return project.instance(id).map(|i| i.designator.clone());
        }
        match hit {
            Hit::Block(id) if self.group.blocks.contains(&id) => {
                project.block(id).map(|b| b.name.clone())
            }
            _ => None,
        }
    }

    /// Start dragging the group's parts from board point `at`. A part that
    /// cannot move says why first, in the engine's words, and nothing moves.
    pub(super) fn start_group_drag(&mut self, project: &Project, at: Point) -> Result<(), String> {
        let mut parts = Vec::new();
        for block in self.group.blocks.iter().filter_map(|id| project.block(*id)) {
            if let Some(error) =
                layout::blocks::move_refusal(project, block, "move", self.shape.evaluator)
            {
                return Err(crate::refusal::shown_error(&error));
            }
        }
        for id in self.group_parts(project) {
            if let Some(error) = layout::move_refusal(project, id, self.shape.evaluator) {
                return Err(crate::refusal::shown_error(&error));
            }
            if let Some(p) = project.placement_of(id) {
                parts.push(p.clone());
            }
        }
        self.group_drag = Some(GroupDrag {
            parts,
            block: None,
            grab: at,
            by: [0.0, 0.0],
        });
        Ok(())
    }

    /// The released group drag: one `layout.move_parts`, or nothing when
    /// the parts did not move.
    pub(super) fn finish_group_drag(&mut self) -> Option<Operation> {
        let drag = self.group_drag.take()?;
        if drag.by == [0.0, 0.0] {
            return None;
        }
        if let Some(id) = drag.block {
            let how = layout::blocks::BlockMove {
                by: drag.by,
                ..Default::default()
            };
            return Some(Operation::Block(how.command(id)));
        }
        let moves = drag
            .parts
            .iter()
            .map(|p| {
                let pos = p.position_mm();
                PartMove {
                    instance: p.instance,
                    position: [pos[0] + drag.by[0], pos[1] + drag.by[1]],
                    rotation_deg: p.rotation_deg(),
                    layer: p.layer,
                }
            })
            .collect();
        // The selected tracks and vias come along; the engine carries those
        // attached to a moved part with it and slides the rest.
        let copper =
            (!self.group.tracks.is_empty() || !self.group.vias.is_empty()).then(|| CopperMove {
                tracks: self.group.tracks.iter().copied().collect(),
                vias: self.group.vias.iter().copied().collect(),
                by: drag.by,
            });
        Some(Operation::Layout(LayoutCommand::MoveParts {
            moves,
            copper,
        }))
    }

    /// Flip every part of the group to the other side, in place: one
    /// `layout.move_parts`. Not with a block in it: a block flips as one.
    fn flip_group(&self, project: &Project) -> Option<Operation> {
        if !self.group.flips_by_part() {
            return None;
        }
        let moves: Vec<PartMove> = self
            .group
            .parts
            .iter()
            .filter_map(|id| project.placement_of(*id))
            .map(|p| PartMove {
                instance: p.instance,
                position: p.position_mm(),
                rotation_deg: self.flipped_rotation(project, p),
                layer: opposite(p.layer),
            })
            .collect();
        (!moves.is_empty()).then_some(Operation::Layout(LayoutCommand::MoveParts {
            moves,
            copper: None,
        }))
    }

    /// The group's Delete, when there is something to delete: its tracks,
    /// vias and fills, else its blocks. Parts stay, as they come from the
    /// schematic; the engine names them in its outcome, so the app says
    /// which were kept.
    pub(super) fn delete_group(&self) -> Option<Operation> {
        let objects = self.group.objects();
        let any =
            !(objects.tracks.is_empty() && objects.vias.is_empty() && objects.fills.is_empty());
        if any {
            return Some(Operation::Layout(LayoutCommand::DeleteObjects { objects }));
        }
        self.group_blocks()
            .map(|ids| Operation::Block(BlockCommand::Delete { ids }))
    }

    /// [`Self::delete_group`] to be sent: with copper and blocks both, the
    /// blocks go first in the same undo step.
    pub(super) fn take_group_delete(&mut self) -> Option<Operation> {
        let delete = self.delete_group()?;
        if matches!(delete, Operation::Layout(_)) {
            self.first = self
                .group_blocks()
                .map(|ids| Operation::Block(BlockCommand::Delete { ids }))
                .into_iter()
                .collect();
        }
        Some(delete)
    }

    /// Lock or unlock the whole group in one undo step.
    pub(super) fn take_group_lock(&mut self, locked: bool) -> Option<Operation> {
        let objects = self.group.objects();
        let blocks = self
            .group_blocks()
            .map(|ids| Operation::Block(BlockCommand::BoardLock { ids, locked }));
        if objects == Objects::default() {
            return blocks;
        }
        self.first = blocks.into_iter().collect();
        Some(Operation::Layout(LayoutCommand::LockObjects {
            objects,
            locked,
        }))
    }

    fn group_blocks(&self) -> Option<Vec<Id>> {
        let ids: Vec<Id> = self.group.blocks.iter().copied().collect();
        (!ids.is_empty()).then_some(ids)
    }

    /// The selected parts lined up or spaced (`pcb.align-*`,
    /// `pcb.distribute-*`); `Err` says why not.
    pub fn arrange(&self, how: PcbArrange) -> Result<Operation, String> {
        let instances: Vec<Id> = self.selected().parts.into_iter().collect();
        let fewest = match how {
            PcbArrange::Align(_) => 2,
            PcbArrange::Distribute(_) => 3,
        };
        if self.view_3d {
            return Err("Switch to the Layout view to use it".into());
        }
        if instances.len() < fewest {
            return Err(if fewest == 2 {
                "Select two or more parts".into()
            } else {
                "Select three or more parts".into()
            });
        }
        Ok(Operation::Layout(match how {
            PcbArrange::Align(to) => LayoutCommand::Align { instances, to },
            PcbArrange::Distribute(axis) => LayoutCommand::Distribute { instances, axis },
        }))
    }

    /// The card's body: what the group holds, its lock, and, for two or
    /// more parts, Arrange.
    pub(super) fn group_section(&mut self, ui: &mut Ui, project: &Project) -> Option<Operation> {
        let group = self.group.clone();
        let lock = kit::section(ui, "pcb-selection", "Selection", true, None, |ui| {
            kit::value_row(ui, "Holds", &group.summary());
            let mut locked = group.all_locked(project);
            kit::check_row(ui, "Locked", &mut locked).then_some(locked)
        })
        .flatten()
        .and_then(|locked| self.take_group_lock(locked));
        lock.or_else(|| self.arrange_section(ui))
    }

    /// ARRANGE: the selected parts lined up or spaced, the commands
    /// `pcb.align-*` and `pcb.distribute-*` the Command Palette runs too
    /// (QA Beta.2: they were reachable only there). Shown for two or more
    /// parts in Layout.
    fn arrange_section(&self, ui: &mut Ui) -> Option<Operation> {
        use sparksmith_core::layout::arrange::{AlignTo, Axis};
        use sparksmith_ui::ui_kit::{self, Button};
        if self.view_3d || self.selected().parts.len() < 2 {
            return None;
        }
        type Row<'a> = &'a [(&'a str, &'a str, PcbArrange)];
        let align: Row<'_> = &[
            ("Left", "pcb.align-left", PcbArrange::Align(AlignTo::Left)),
            (
                "Right",
                "pcb.align-right",
                PcbArrange::Align(AlignTo::Right),
            ),
            ("Top", "pcb.align-top", PcbArrange::Align(AlignTo::Top)),
            (
                "Bottom",
                "pcb.align-bottom",
                PcbArrange::Align(AlignTo::Bottom),
            ),
            (
                "H centres",
                "pcb.align-centres-x",
                PcbArrange::Align(AlignTo::CentreX),
            ),
            (
                "V centres",
                "pcb.align-centres-y",
                PcbArrange::Align(AlignTo::CentreY),
            ),
        ];
        let distribute: Row<'_> = &[
            (
                "Horizontally",
                "pcb.distribute-x",
                PcbArrange::Distribute(Axis::Horizontal),
            ),
            (
                "Vertically",
                "pcb.distribute-y",
                PcbArrange::Distribute(Axis::Vertical),
            ),
        ];
        let registry = crate::keys::registry(ui.ctx());
        let mut chosen = None;
        kit::section(ui, "pcb-arrange", "Arrange", true, None, |ui| {
            for (label, row) in [("Align", align), ("Distribute", distribute)] {
                kit::row(ui, label, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for (text, id, how) in row {
                            let ready = self.arrange(*how);
                            let title = registry.get(id).map_or(*text, |c| c.title.as_str());
                            let tip = crate::keys::labelled(ui.ctx(), title, id);
                            let response = ui
                                .add_enabled_ui(ready.is_ok(), |ui| {
                                    ui_kit::button(ui, *text, Button::Small)
                                })
                                .inner
                                .on_hover_text(tip)
                                .on_disabled_hover_text(
                                    ready.as_ref().err().cloned().unwrap_or_default(),
                                );
                            if response.clicked() {
                                chosen = ready.ok();
                            }
                        }
                    });
                });
            }
        });
        chosen
    }

    /// The card's footer: Flip for parts, Delete for copper.
    pub(super) fn group_footer(&mut self, ui: &mut Ui, project: &Project) -> Option<Operation> {
        use sparksmith_ui::ui_kit::{self, Button};
        let mut output = None;
        let delete = self.delete_group();
        if ui_kit::button(ui, "Delete", Button::Enabled(delete.is_some()))
            .on_hover_text("Delete the selected tracks, vias, fills and blocks; parts stay")
            .on_disabled_hover_text("Parts are removed on the schematic")
            .clicked()
        {
            output = self.take_group_delete();
        }
        let flip = self.flip_group(project);
        if ui_kit::button(ui, "Flip", Button::Enabled(flip.is_some()))
            .on_hover_text("Move the selected parts to the other side")
            .on_disabled_hover_text(if self.group.flips_by_part() {
                "Select parts to flip"
            } else {
                "A block flips on its own"
            })
            .clicked()
        {
            crate::refusal::name_action(ui.ctx(), "flip the parts".to_owned());
            output = flip;
        }
        // The parts as a block, or taken into the one that is selected too.
        if let Some((id, add)) = self.add_to_block() {
            let name = project.block(id).map_or("", |b| b.name.as_str());
            if ui_kit::button(ui, "Add to block", Button::Normal)
                .on_hover_text(format!("Take the selected parts into {name}"))
                .clicked()
            {
                output = Some(add);
            }
        } else if self.group.blocks.is_empty() {
            let make = self.make_block();
            let key = crate::keys::labelled(ui.ctx(), "Make block", "pcb.make-block");
            if ui_kit::button(ui, "Make block", Button::Enabled(make.is_ok()))
                .on_hover_text(key)
                .on_disabled_hover_text(make.as_ref().err().cloned().unwrap_or_default())
                .clicked()
            {
                output = make.ok();
            }
        }
        output
    }

    /// The selection filter's popover rows, beside the view popover.
    /// A kind switched off leaves the selection too: Delete, Rotate and Flip
    /// act on what is selected.
    pub fn filter_menu(&mut self, ui: &mut Ui, project: &Project) {
        let before = self.filter;
        kit::form(ui, |ui| {
            ui.set_width(sparksmith_ui::theme::Tokens::get().form_label_width * 2.4);
            kit::section(ui, "pcb-select-filter", "Select", true, None, |ui| {
                let f = &mut self.filter;
                kit::check(ui, "Parts and pads", &mut f.parts);
                kit::check(ui, "Tracks", &mut f.tracks);
                kit::check(ui, "Vias", &mut f.vias);
                kit::check(ui, "Fills", &mut f.fills);
                kit::check(ui, "Blocks", &mut f.blocks);
                let all = format!(
                    "Clicks, drags, the rectangle and {}+A take these",
                    crate::keys::COMMAND_KEY
                );
                kit::hint(ui, &all, "");
            });
        });
        if self.filter != before {
            self.deselect_filtered(project);
        }
    }

    /// Deselect what the filter leaves out.
    pub(super) fn deselect_filtered(&mut self, project: &Project) {
        let (f, all) = (self.filter, self.selected());
        let mut kept = all.clone();
        if !f.parts {
            kept.parts.clear();
        }
        if !f.tracks {
            kept.tracks.clear();
        }
        if !f.vias {
            kept.vias.clear();
        }
        if !f.fills {
            kept.fills.clear();
        }
        if !f.blocks {
            kept.blocks.clear();
        }
        if kept != all {
            self.set_group(kept, project);
        }
    }

    /// Whether the selection filter leaves some kind out (its button is
    /// outlined).
    pub fn filter_narrows(&self) -> bool {
        !self.filter.is_default()
    }

    /// The selection filter, which the app keeps in the user settings.
    pub fn filter(&self) -> SelectFilter {
        self.filter
    }

    /// The selection filter, for tests and the app.
    pub(crate) fn filter_mut(&mut self) -> &mut SelectFilter {
        &mut self.filter
    }
}

#[cfg(test)]
#[path = "group_tests.rs"]
mod tests;
