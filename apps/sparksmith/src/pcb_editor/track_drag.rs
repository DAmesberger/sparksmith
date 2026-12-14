//! Dragging a track segment or interior trace corner with Select:
//! - Segment drag: the segment under the press moves along its normal with
//!   the pointer, its neighbours on the net follow, and other nets' copper
//!   is shoved live ([`router::drag::drag_plan`], in the router mode the
//!   Route tool's M chooses); a pair half's partner beside it moves too,
//!   drawn as dragged copper. With ⌥ held, a pair half moves alone
//!   (`PairDrag::Alone`).
//! - Corner drag: pressing near an interior trace corner or junction vertex
//!   drags that vertex to the pointer (snapped to the 0.5 mm grid, or free
//!   with ⌥/Alt held), keeping adjacent segments clean octilinear with live
//!   push-and-shove / walkaround ([`router::corner_drag::corner_drag_plan`]).
//!
//! Both previews are drawn from the committed board on every move, so shoved
//! copper springs back; a drag that stops short shows the warning ring.
//! Release sends the plan's edits as one `layout.route_apply` (one undo step
//! with every shoved item); Esc cancels.
use super::{BoardView, PcbEditor, PcbMode, Tool, group, menu};
use egui::{Pos2, Stroke};
use sparksmith_core::{
    Id, Operation, Point, Project,
    geometry::distance,
    layout::{
        LayoutCommand,
        connectivity::TrackEnd,
        router::{
            RoutePlan,
            corner_drag::{CornerDragRequest, TraceCorner, corner_drag_plan, trace_corner_at},
            drag::{MAX_DRAG_MM, PairDrag, TrackDragRequest, drag_plan},
        },
    },
};
use sparksmith_ui::theme::Tokens;
use std::collections::BTreeSet;
use std::rc::Rc;

/// Offsets are planned in steps of this, mm, so a pointer moving by less
/// than a step reuses the plan.
const STEP_MM: f64 = 0.01;
/// Screen-space reach in pixels for hitting a trace corner vertex handle.
const CORNER_REACH_PX: f32 = 8.0;
/// Radius in pixels of a drawn trace corner vertex handle.
const CORNER_HANDLE_PX: f32 = 4.0;

/// A track drag in progress.
#[derive(Clone, Debug)]
pub(super) struct TrackDrag {
    pub(super) track: Id,
    /// Where the press was, and the track's unit left normal.
    start: Point,
    normal: Point,
    /// The last plan, with the revision and request it was made for.
    pub(super) planned: Option<(u64, TrackDragRequest, Rc<RoutePlan>)>,
}

impl TrackDrag {
    /// A drag of `track` from `start`; `None` for a track too short to
    /// have a direction.
    pub(super) fn of(project: &Project, track: Id, start: Point) -> Option<Self> {
        let t = project.tracks.iter().find(|t| t.id == track)?;
        let ts = t.start_mm();
        let te = t.end_mm();
        let length = distance(ts, te);
        (length > 1e-9).then(|| Self {
            track,
            start,
            normal: [-(te[1] - ts[1]) / length, (te[0] - ts[0]) / length],
            planned: None,
        })
    }

    /// The pointer's offset along the normal, in plan steps.
    fn offset(&self, at: Point) -> f64 {
        let along =
            (at[0] - self.start[0]) * self.normal[0] + (at[1] - self.start[1]) * self.normal[1];
        ((along / STEP_MM).round() * STEP_MM).clamp(-MAX_DRAG_MM, MAX_DRAG_MM)
    }
}

impl PcbEditor {
    /// Plan the drag to the pointer `at` (once per revision and offset);
    /// `alone` (⌥ held) moves a pair half without its partner.
    pub(super) fn plan_track_drag(
        &mut self,
        project: &Project,
        revision: u64,
        at: Point,
        alone: bool,
    ) {
        let Some(drag) = &self.track_drag else {
            return;
        };
        let request = TrackDragRequest {
            track: drag.track,
            offset: drag.offset(at),
            posture: self.route.posture,
            mode: self.route.mode,
            move_vias: !self.route.vias_stay,
            pair: if alone {
                PairDrag::Alone
            } else {
                PairDrag::Together
            },
        };
        if drag
            .planned
            .as_ref()
            .is_some_and(|(r, q, _)| *r == revision && *q == request)
        {
            return;
        }
        let index = self.route_index(project, revision);
        let plan = Rc::new(drag_plan(project, &index, &request));
        if let Some(drag) = &mut self.track_drag {
            drag.planned = Some((revision, request, plan));
        }
    }

    /// The tracks and vias the planned drag moves (the board draws them at
    /// their new places only).
    pub(super) fn track_drag_moved(&self, revision: u64) -> Option<(Vec<Id>, Vec<Id>)> {
        let (at, _, plan) = self.track_drag.as_ref()?.planned.as_ref()?;
        (*at == revision).then(|| (plan.shoved.clone(), plan.moved_vias.clone()))
    }

    /// Release: the planned edits as one `layout.route_apply`, or nothing
    /// when the drag moved nothing; then a toast says why, as the Route
    /// tool's refused click does.
    pub(super) fn finish_track_drag(
        &mut self,
        ctx: &egui::Context,
        revision: u64,
    ) -> Option<Operation> {
        let drag = self.track_drag.take()?;
        let (at, _, plan) = drag.planned?;
        if at != revision {
            return None;
        }
        if plan.edits.replace.is_empty() {
            if let Some(why) = &plan.blocked {
                crate::kit::toast::post(
                    ctx,
                    crate::kit::severity::Level::Warning,
                    format!("Can't drag the track: {why}"),
                    Vec::new(),
                );
            }
            return None;
        }
        Some(Operation::Layout(LayoutCommand::ApplyRoute {
            edits: plan.edits.clone(),
        }))
    }

    /// Whether a pair half is being dragged: the canvas hint names ⌥.
    pub(super) fn dragging_pair_half(&self, project: &Project) -> bool {
        self.track_drag.as_ref().is_some_and(|d| {
            project
                .tracks
                .iter()
                .find(|t| t.id == d.track)
                .is_some_and(|t| project.rules.pair_of(t.net).is_some())
        })
    }

    /// The planned drag's copper, drawn as the route preview draws a step.
    pub(super) fn paint_track_drag(
        &self,
        painter: &egui::Painter,
        view: BoardView,
        project: &Project,
        pointer: Point,
    ) {
        let Some((_, request, plan)) = self.track_drag.as_ref().and_then(|d| d.planned.as_ref())
        else {
            return;
        };
        let own = project
            .tracks
            .iter()
            .find(|t| Some(t.id) == self.track_drag.as_ref().map(|d| d.track))
            .map(|t| t.net);
        // A pair's halves move together: both are drawn as the dragged
        // copper, unless this half moves alone.
        let partner = own
            .filter(|_| request.pair == PairDrag::Together)
            .and_then(|net| project.rules.pair_of(net)?.partner(net));
        self.paint_plan(
            painter,
            view,
            project,
            super::route_tool::PlanLook {
                edits: &plan.edits,
                own: &|net| Some(net) == own || Some(net) == partner,
                own_as_new: true,
                layer: plan.end_layer,
                reached: plan.reached,
                end: plan.end,
                pointer,
                target_ring: false,
                note: plan.note.as_deref(),
            },
        );
    }

    /// Pick the closest visible, unlocked interior trace corner within
    /// [`CORNER_REACH_PX`] of screen position `at`. Active-layer corners
    /// come first, then selected tracks' corners, then nearest screen
    /// distance. Callers keep pads, vias, and ties higher priority.
    pub(super) fn pick_trace_corner(
        &self,
        project: &Project,
        view: BoardView,
        at: Pos2,
    ) -> Option<TraceCorner> {
        let layers = self.seen();
        let mut best: Option<(bool, bool, f32, TraceCorner)> = None;
        for track in &project.tracks {
            if track.locked
                || !layers.copper_layer(track.layer)
                || self.track_hidden(track.id)
                || !group::allows(&self.filter, group::Pick::Track(track.id))
            {
                continue;
            }
            let selected = self.track == Some(track.id) || self.group.tracks.contains(&track.id);
            for (end, pos) in [
                (TrackEnd::Start, track.start_mm()),
                (TrackEnd::End, track.end_mm()),
            ] {
                let dist = view.screen(pos).distance(at);
                if dist > CORNER_REACH_PX {
                    continue;
                }
                let Some(corner) = trace_corner_at(project, &self.graph, track.id, end) else {
                    continue;
                };
                let key = (corner.layer != self.layer, !selected, dist);
                let wins = best.as_ref().is_none_or(|(ol, os, od, _)| {
                    (key.0, key.1)
                        .cmp(&(*ol, *os))
                        .then_with(|| key.2.total_cmp(od))
                        .is_lt()
                });
                if wins {
                    best = Some((key.0, key.1, key.2, corner));
                }
            }
        }
        best.map(|(_, _, _, corner)| corner)
    }

    /// Whether a trace corner under `at` wins over `hit`: never steals pads,
    /// vias, ties, text, or keepouts, and a far-layer corner never steals a
    /// near-side part or block.
    pub(super) fn corner_hit_at(
        &self,
        project: &Project,
        view: BoardView,
        at: Pos2,
        hit: menu::Hit,
    ) -> Option<TraceCorner> {
        if matches!(
            hit,
            menu::Hit::Tie(..)
                | menu::Hit::Pad(..)
                | menu::Hit::Via(..)
                | menu::Hit::BoardText(..)
                | menu::Hit::Keepout(..)
        ) {
            return None;
        }
        let corner = self.pick_trace_corner(project, view, at)?;
        if !matches!(hit, menu::Hit::Track(..))
            && corner.layer != self.layer
            && matches!(hit, menu::Hit::Part(_) | menu::Hit::Block(_))
        {
            return None;
        }
        Some(corner)
    }

    /// Plan the active corner drag toward `at` (grid-snapped unless `free`
    /// is held via Alt/Option), cached per revision and request.
    pub(super) fn plan_corner_drag(
        &mut self,
        project: &Project,
        revision: u64,
        at: Point,
        free: bool,
    ) {
        let Some(drag) = &self.corner_drag else {
            return;
        };
        let target = if free {
            [
                (at[0] / STEP_MM).round() * STEP_MM,
                (at[1] / STEP_MM).round() * STEP_MM,
            ]
        } else {
            super::snap(at)
        };
        let request = CornerDragRequest {
            track: drag.corner.track,
            end: drag.corner.end,
            target,
            posture: self.route.posture,
            mode: self.route.mode,
            move_vias: !self.route.vias_stay,
        };
        if drag
            .planned
            .as_ref()
            .is_some_and(|(r, q, _)| *r == revision && *q == request)
        {
            return;
        }
        let index = self.route_index(project, revision);
        let plan = Rc::new(corner_drag_plan(project, &index, &request));
        if let Some(drag) = &mut self.corner_drag {
            drag.planned = Some((revision, request, plan));
        }
    }

    /// The tracks and vias the planned corner drag moves (hidden on the base
    /// board and drawn at their new places in the preview).
    pub(super) fn corner_drag_moved(&self, revision: u64) -> Option<(Vec<Id>, Vec<Id>)> {
        let (at, _, plan) = self.corner_drag.as_ref()?.planned.as_ref()?;
        (*at == revision).then(|| (plan.shoved.clone(), plan.moved_vias.clone()))
    }

    /// Release: commit the planned corner drag as one `layout.route_apply`
    /// (one undo step), or toast why when it could not move.
    pub(super) fn finish_corner_drag(
        &mut self,
        ctx: &egui::Context,
        revision: u64,
    ) -> Option<Operation> {
        let drag = self.corner_drag.take()?;
        let (at, _, plan) = drag.planned?;
        if at != revision {
            return None;
        }
        let empty = plan.edits.replace.is_empty()
            && plan.edits.add.is_empty()
            && plan.edits.remove.is_empty();
        if empty {
            if let Some(why) = plan.blocked.as_deref().filter(|w| !w.is_empty()) {
                crate::kit::toast::post(
                    ctx,
                    crate::kit::severity::Level::Warning,
                    format!("Can't drag the corner: {why}"),
                    Vec::new(),
                );
            }
            return None;
        }
        Some(Operation::Layout(LayoutCommand::ApplyRoute {
            edits: plan.edits.clone(),
        }))
    }

    /// Paint circular vertex handles on selected tracks' draggable corners
    /// and highlight the hovered trace corner handle when idle in Select.
    pub(super) fn paint_corner_handles(
        &self,
        painter: &egui::Painter,
        view: BoardView,
        project: &Project,
        hovered_pointer: Option<Pos2>,
        tolerance: f64,
        metric: super::TextMetric,
    ) {
        if self.mode != PcbMode::Layout
            || self.tool != Tool::Select
            || self.drag.is_some()
            || self.track_drag.is_some()
            || self.corner_drag.is_some()
            || self.via_drag.is_some()
            || self.group_drag.is_some()
            || self.fill_drag.is_some()
            || self.blocks.outline_drag.is_some()
            || self.box_from.is_some()
        {
            return;
        }
        let t = Tokens::get();
        let layers = self.seen();
        let mut drawn: BTreeSet<(i64, i64)> = BTreeSet::new();
        let key = |p: Point| ((p[0] * 1e4).round() as i64, (p[1] * 1e4).round() as i64);

        // Selected track(s): crisp circular handles on every draggable corner.
        let selected_ids = self
            .track
            .into_iter()
            .chain(self.group.tracks.iter().copied());
        for id in selected_ids {
            let Some(track) = project.tracks.iter().find(|tr| tr.id == id) else {
                continue;
            };
            if track.locked
                || track.layer != self.layer
                || !layers.copper_layer(track.layer)
                || self.track_hidden(track.id)
            {
                continue;
            }
            for end in [TrackEnd::Start, TrackEnd::End] {
                if let Some(corner) = trace_corner_at(project, &self.graph, track.id, end)
                    && drawn.insert(key(corner.position))
                {
                    painter.circle(
                        view.screen(corner.position),
                        CORNER_HANDLE_PX,
                        t.panel,
                        Stroke::new(1.5, t.body_selected),
                    );
                }
            }
        }

        // Hovered trace corner handle (yields to pads/vias/ties).
        if let Some(pointer) = hovered_pointer {
            let at = view.world(pointer);
            let hit = self.hit_at(project, at, tolerance, metric);
            if let Some(corner) = self.corner_hit_at(project, view, pointer, hit) {
                let pos = view.screen(corner.position);
                painter.circle(
                    pos,
                    CORNER_HANDLE_PX + 1.0,
                    t.panel,
                    Stroke::new(2.0, t.accent),
                );
                painter.circle_filled(pos, 1.5, t.accent);
            }
        }
    }

    /// Concise refusal reason while an active corner drag is blocked or cannot
    /// reach the pointer (DRC / partner / obstacle / locked track).
    pub(super) fn corner_drag_blocked_reason(&self) -> Option<&str> {
        let (_, _, plan) = self.corner_drag.as_ref()?.planned.as_ref()?;
        if plan.reached {
            return None;
        }
        plan.note
            .as_deref()
            .or(plan.blocked.as_deref())
            .filter(|s| !s.is_empty())
    }

    /// Paint the planned corner drag preview copper and active vertex handle.
    pub(super) fn paint_corner_drag(
        &self,
        painter: &egui::Painter,
        view: BoardView,
        project: &Project,
        pointer: Point,
    ) {
        let Some(drag) = &self.corner_drag else {
            return;
        };
        let Some((_, _, plan)) = &drag.planned else {
            return;
        };
        let own = drag.corner.net;
        let note = self.corner_drag_blocked_reason().or(plan.note.as_deref());
        self.paint_plan(
            painter,
            view,
            project,
            super::route_tool::PlanLook {
                edits: &plan.edits,
                own: &|net| net == own,
                own_as_new: true,
                layer: plan.end_layer,
                reached: plan.reached,
                end: plan.end,
                pointer,
                target_ring: false,
                note,
            },
        );
        let t = Tokens::get();
        let stroke_color = if plan.reached { t.accent } else { t.warning };
        let pos = view.screen(plan.end);
        painter.circle(
            pos,
            CORNER_HANDLE_PX + 1.0,
            t.panel,
            Stroke::new(2.0, stroke_color),
        );
        painter.circle_filled(pos, 1.5, stroke_color);
    }
}

/// A trace corner drag in progress.
#[derive(Clone, Debug)]
pub(super) struct CornerDrag {
    pub(super) corner: TraceCorner,
    /// The last plan, with the revision and request it was made for.
    pub(super) planned: Option<(u64, CornerDragRequest, Rc<RoutePlan>)>,
}

impl CornerDrag {
    pub(super) fn of(corner: TraceCorner) -> Self {
        Self {
            corner,
            planned: None,
        }
    }
}
