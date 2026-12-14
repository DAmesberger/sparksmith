//! The Route tool's interactive route: continuous steps from a head that
//! follows each accepted step, postures, widths and via sizes from the
//! rules, layer changes through a via, and Backspace unwinding.
//!
//! Each click is one gesture and one undo step: the router's plan of the
//! step ([`router::plan`] in the mode M chooses: shove, walkaround or
//! ignore) goes to the engine as one `layout.route_apply`, with every
//! track and via it shoves. The preview draws the same plan, computed
//! once per revision and pointer position from the committed board, so
//! shoved copper springs back as the pointer moves away. The route
//! continues from where the plan ends (short of the pointer when no way
//! exists) once the engine has taken it (the next revision is exactly
//! that step); a refusal leaves the route as it was. Backspace sends one
//! `layout.route_apply` removing exactly the last step's tracks and via
//! and putting back what it shoved, and moves the head back. Any other
//! document change ends the route.
use super::{BoardInk, BoardView, PcbEditor, Tool, capsule};
use crate::commands::KeyDecl;
use crate::keys;
use egui::{Shape, Stroke};
use sparksmith_core::{
    CopperLayer, Id, Layer, Operation, Point, Project,
    diagnostics::ObjectRef,
    layout::{
        self, LayoutCommand, RouteEditSet, ViaRequest,
        pair::PairStepRequest,
        posture::{Posture, StepRequest},
        router::{self, PairPlan, RouteIndex, RouteMode, RoutePlan, RouteStepRequest},
    },
};
use std::cmp::Ordering;
use std::rc::Rc;

/// The Route tool's keys while the canvas is hovered. Each is a registry
/// command (`crate::commands::KeyDecl`), read through `crate::keys`, so a
/// rebinding changes the key itself. The Route card lists them, with the
/// Layout's layer keys (`LAYER_KEYS`: 1 to 9 and 0 change layer through a
/// via while routing).
pub const ROUTE_KEYS: &[KeyDecl] = &[
    KeyDecl::new(
        "route.click",
        "Click",
        "Corner; a pad or track of the net finishes",
    ),
    KeyDecl::new(
        "route.finish",
        "Enter",
        "Finish the route (or double-click)",
    ),
    KeyDecl::new(
        "route.end",
        "Esc",
        "End the route (or right-click); again: Select",
    ),
    KeyDecl::new("route.back", "Backspace", "Remove the last segment"),
    KeyDecl::new("route.via-next", "V", "Via to the next layer"),
    KeyDecl::new("route.via-previous", "Shift+V", "Via to the previous layer"),
    KeyDecl::new("route.posture", "/", "Next mode: 45°, 90°, free"),
    // F with any Shift: ⇧F must not also flip the board view.
    KeyDecl::new("route.flip", "F, Shift+F", "Flip the elbow corner"),
    KeyDecl::new("route.width-next", "W", "Next track width"),
    KeyDecl::new("route.width-previous", "Shift+W", "Previous track width"),
    KeyDecl::new("route.via-size-next", "D", "Next via size"),
    KeyDecl::new("route.via-size-previous", "Shift+D", "Previous via size"),
    KeyDecl::new(
        "route.pair",
        "P",
        "Pair routing on or off (a pad of a pair starts both halves)",
    ),
    KeyDecl::new(
        "route.router-mode-next",
        "M",
        "Next router: shove, walkaround, ignore",
    ),
    KeyDecl::new(
        "route.router-mode-previous",
        "Shift+M",
        "Previous router: ignore, walkaround, shove",
    ),
];

/// The keys the Route card lists: the Route tool's, with the Layout's
/// layer keys after the via keys.
pub(crate) fn route_key_table() -> Vec<KeyDecl> {
    let mut table = Vec::with_capacity(ROUTE_KEYS.len() + super::LAYER_KEYS.len());
    for decl in ROUTE_KEYS {
        table.push(*decl);
        if decl.id == "route.via-previous" {
            table.extend(super::LAYER_KEYS);
        }
    }
    table
}

/// The route in progress besides its head (`PcbEditor::route_start`) and
/// pending via, and the routing settings that outlive one route.
#[derive(Default)]
pub(super) struct RouteState {
    pub(super) posture: Posture,
    /// The elbow's corner flipped (`F`).
    pub(super) flipped: bool,
    /// The accepted steps of the route in progress, oldest first.
    pub(super) steps: Vec<Step>,
    /// A step or unwind sent to the engine, settled by the next sync.
    pub(super) commit: Option<Commit>,
    /// The via size chosen for a net while routing; the net class's
    /// otherwise.
    pub(super) via_size: Option<(Id, (f64, f64))>,
    /// A via size typed in the card that misses the rules: shown and
    /// marked, never used.
    pub(super) via_draft: Option<(f64, f64)>,
    /// Every key row in the card instead of the first eight.
    pub(super) keys_all: bool,
    /// Pair routing switched off (P): a pad of a pair routes one net.
    pub(super) single: bool,
    /// The differential pair being routed (`pair_tool`).
    pub(super) pair: Option<super::pair_tool::PairRoute>,
    /// What a step does about other nets' copper (M).
    pub(super) mode: RouteMode,
    /// Shoving leaves vias where they are.
    pub(super) vias_stay: bool,
    /// The router's index of the board, for one revision.
    pub(super) index: Option<(u64, Rc<RouteIndex>)>,
    /// The last step planned (the preview), with its inputs.
    pub(super) planned: Option<(PlanKey, Rc<Planned>)>,
    /// Revisions the fill worker made by storing fill copper (from, to):
    /// no track or via changed, so a route continues through them.
    pub(super) fill_stores: Vec<(u64, u64)>,
    /// A route just finished without Esc (Enter, double-click,
    /// right-click or a step onto the net's copper): the next Esc ends
    /// nothing and keeps Route; the one after leaves it.
    pub(super) ended: bool,
    /// Why the last click was refused or stopped short, for a toast.
    pub(super) refused: Option<String>,
}

/// What a planned step was planned from.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum PlanKey {
    Single(u64, RouteStepRequest),
    Pair(u64, Box<PairStepRequest>, RouteMode, bool),
}

/// A planned step: one net's, or a pair's.
#[derive(Clone, Debug)]
pub(super) enum Planned {
    Single(Box<RoutePlan>),
    Pair(Box<PairPlan>),
}

impl Planned {
    pub(super) fn edits(&self) -> &RouteEditSet {
        match self {
            Planned::Single(plan) => &plan.edits,
            Planned::Pair(plan) => &plan.step.edits,
        }
    }

    /// Tracks and vias the step moves (drawn at their new places only).
    pub(super) fn moved(&self) -> (&[Id], &[Id]) {
        match self {
            Planned::Single(plan) => (&plan.shoved, &plan.moved_vias),
            Planned::Pair(plan) => (&plan.shoved, &plan.moved_vias),
        }
    }

    pub(super) fn reached(&self) -> bool {
        match self {
            Planned::Single(plan) => plan.reached,
            Planned::Pair(plan) => plan.reached,
        }
    }

    /// A pair in the way that could not be shoved as one unit.
    pub(super) fn note(&self) -> Option<&str> {
        match self {
            Planned::Single(plan) => plan.note.as_deref(),
            Planned::Pair(plan) => plan.note.as_deref(),
        }
    }

    /// What the preview says at the pointer: a pair in the way that could
    /// not be shoved as one unit, else why the head stopped short. A step
    /// that stops short is never silent before the click (e2e run 13,
    /// finding 32: the reason showed only as a toast after it).
    pub(super) fn message(&self) -> Option<&str> {
        let blocked = match self {
            Planned::Single(plan) => plan.blocked.as_deref(),
            Planned::Pair(plan) => plan.blocked.as_deref(),
        };
        self.note()
            .or_else(|| (!self.reached()).then_some(blocked).flatten())
    }

    /// The track, via or pad the head stopped at, when it stopped short.
    pub(super) fn blocker(&self) -> Option<ObjectRef> {
        match self {
            Planned::Single(plan) => plan.blocker,
            Planned::Pair(plan) => plan.blocker,
        }
    }

    /// Where the head stops.
    pub(super) fn end(&self) -> Point {
        match self {
            Planned::Single(plan) => plan.end,
            Planned::Pair(plan) => plan.step.head.center,
        }
    }
}

/// What [`PcbEditor::paint_plan`] draws: a route step's or a track
/// drag's plan.
pub(super) struct PlanLook<'a> {
    pub(super) edits: &'a RouteEditSet,
    /// Whether a net is the one being routed or dragged.
    pub(super) own: &'a dyn Fn(Id) -> bool,
    /// Draw the own net's moved copper as added copper (a drag moves it).
    pub(super) own_as_new: bool,
    /// The layer drawn at full strength.
    pub(super) layer: CopperLayer,
    pub(super) reached: bool,
    /// Where the plan stops, and the pointer.
    pub(super) end: Point,
    pub(super) pointer: Point,
    /// Ring the pointer when the plan arrives.
    pub(super) target_ring: bool,
    pub(super) note: Option<&'a str>,
}

/// One accepted step: where it started and what it added.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Step {
    pub(super) from: Point,
    pub(super) layer: CopperLayer,
    pub(super) tracks: Vec<Id>,
    pub(super) vias: Vec<Id>,
    /// A pair step: the pair head before it and the tracks it extended.
    pub(super) pair: Option<super::pair_tool::PairUndo>,
    /// Puts back what the step shoved (`RoutePlan::undo`).
    pub(super) unshove: RouteEditSet,
}

pub(super) enum Commit {
    Step {
        revision: u64,
        /// The first identity the step can allocate.
        next_id: Id,
        from: Point,
        layer: CopperLayer,
        to: Point,
        finish: bool,
        /// Whether the step placed the pending via (a step stopped short
        /// of it keeps it pending).
        via_placed: bool,
        /// Puts back what the step shoved.
        unshove: Box<RouteEditSet>,
        /// A pair step: the head before and after it.
        pair: Option<Box<(super::pair_tool::PairUndo, layout::pair::PairHead)>>,
    },
    Unwind {
        revision: u64,
    },
}

/// The preset after (or, `back`, before) `current` in ascending `presets`,
/// wrapping; `None` without presets.
pub(super) fn cycle<T: Copy>(
    presets: &[T],
    current: T,
    back: bool,
    order: impl Fn(&T, &T) -> Ordering,
) -> Option<T> {
    if back {
        presets
            .iter()
            .rev()
            .find(|p| order(p, &current) == Ordering::Less)
            .or(presets.last())
            .copied()
    } else {
        presets
            .iter()
            .find(|p| order(p, &current) == Ordering::Greater)
            .or(presets.first())
            .copied()
    }
}

fn by_pad(a: &(f64, f64), b: &(f64, f64)) -> Ordering {
    let close = |x: f64, y: f64| (x - y).abs() < 1e-9;
    if close(a.1, b.1) && close(a.0, b.0) {
        Ordering::Equal
    } else {
        a.1.total_cmp(&b.1).then(a.0.total_cmp(&b.0))
    }
}

fn by_value(a: &f64, b: &f64) -> Ordering {
    if (a - b).abs() < 1e-9 {
        Ordering::Equal
    } else {
        a.total_cmp(b)
    }
}

/// What a click's plan owes the user: why nothing was added, or why the
/// step stopped short. `None` when it reached the click. A step that stopped
/// short commits the copper up to the obstacle (one undo step) and the
/// route goes on from its end, so the message says so.
pub(super) fn refusal(
    reached: bool,
    blocked: Option<&str>,
    edits: &RouteEditSet,
) -> Option<String> {
    if reached {
        return None;
    }
    let why = blocked.unwrap_or("no legal way to that point on this layer");
    Some(if edits.add.is_empty() && edits.vias.is_empty() {
        format!("Can't route there: {why}")
    } else {
        format!(
            "Route stopped short: {why}. The track ends there and the route goes on from its \
             end; Undo takes the step back."
        )
    })
}

/// A step whose first leg doubles back over the last leg of the step
/// before (the elbow flipped between clicks) would leave the retraced
/// stretch as a spur that ends nowhere (live QA BUG-S4-02). The step
/// takes it out itself, in the same edit and undo step: the earlier leg
/// is shortened to where the new leg turns, or removed when the new leg
/// covers it (the new leg then starts at its far end). `unshove` gains
/// what puts the earlier leg back, so Backspace unwinds the step exactly.
fn trim_retrace(
    project: &Project,
    previous: &[Id],
    head: Point,
    edits: &mut RouteEditSet,
    unshove: &mut RouteEditSet,
) {
    const EPS: f64 = 1e-6;
    let Some(first) = edits.add.first().cloned() else {
        return;
    };
    let near = |a: Point, b: Point| (a[0] - b[0]).hypot(a[1] - b[1]) < EPS;
    if !near(first.start, head) {
        return;
    }
    let Some(track) = project.tracks.iter().find(|t| {
        previous.contains(&t.id)
            && !t.locked
            && t.net == first.net
            && t.layer == first.layer
            && (near(t.start_mm(), head) || near(t.end_mm(), head))
    }) else {
        return;
    };
    let far = if near(track.start_mm(), head) {
        track.end_mm()
    } else {
        track.start_mm()
    };
    let back = [far[0] - head[0], far[1] - head[1]];
    let leg = [first.end[0] - head[0], first.end[1] - head[1]];
    let (back_len, leg_len) = (back[0].hypot(back[1]), leg[0].hypot(leg[1]));
    if back_len < EPS || leg_len < EPS {
        return;
    }
    let cross = back[0] * leg[1] - back[1] * leg[0];
    let dot = back[0] * leg[0] + back[1] * leg[1];
    // Collinear (within EPS of the earlier leg's line) and the same way.
    if dot <= 0.0 || (cross / back_len).abs() > EPS {
        return;
    }
    if leg_len < back_len - EPS {
        // The new leg turns part-way back: the earlier leg ends there.
        let mut shortened = track.clone();
        if let Ok(end_nm) = sparksmith_core::units::PointNm::from_mm_f64_rounded(first.end) {
            if near(shortened.start_mm(), head) {
                shortened.start = end_nm;
            } else {
                shortened.end = end_nm;
            }
            edits.add.remove(0);
            edits.replace.push(shortened);
            unshove.replace.push(track.clone());
        }
    } else {
        // The new leg covers the earlier one: it goes, and the new leg
        // (if longer) starts where the earlier one started.
        edits.remove.push(track.id);
        unshove.restore.push(track.clone());
        if leg_len <= back_len + EPS {
            edits.add.remove(0);
        } else if let Some(leg) = edits.add.first_mut() {
            leg.start = far;
        }
    }
}

/// The point of the segment `a`–`b` nearest `p`.
fn nearest_on_segment(p: Point, a: Point, b: Point) -> Point {
    let d = [b[0] - a[0], b[1] - a[1]];
    let length = d[0] * d[0] + d[1] * d[1];
    if length <= 0.0 {
        return a;
    }
    let t = (((p[0] - a[0]) * d[0] + (p[1] - a[1]) * d[1]) / length).clamp(0.0, 1.0);
    [a[0] + d[0] * t, a[1] + d[1] * t]
}

impl PcbEditor {
    /// During a route, the nearest point within 8 pixels of `at` on a track
    /// of the routed net on the routing layer that this route did not add:
    /// a click just beside the track ends on it, not on the grid next to it.
    pub(super) fn net_track_point(
        &self,
        project: &Project,
        at: Point,
        scale: f32,
    ) -> Option<Point> {
        self.route_start?;
        let net = self.net?;
        let reach = f64::from(8.0 / scale);
        let own = |id: Id| self.route.steps.iter().any(|s| s.tracks.contains(&id));
        project
            .tracks
            .iter()
            .filter(|t| t.net == net && t.layer == self.layer && !own(t.id))
            .map(|t| nearest_on_segment(at, t.start_mm(), t.end_mm()))
            .map(|p| (p, sparksmith_core::geometry::distance(p, at)))
            .filter(|(_, d)| *d < reach)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(p, _)| p)
    }

    /// What a route's first click starts on, whatever net the card still
    /// shows: a pad on this layer, a via, a visible track (this layer's
    /// first) within 8 pixels, or a visible pad on another layer, which
    /// the route moves to. Its net, the head and the layer.
    pub(super) fn route_start_on(
        &self,
        project: &Project,
        at: Point,
        scale: f32,
    ) -> Option<(Id, Point, CopperLayer)> {
        if let Some(pad) = self.route_snap(at, scale)
            && let Some(net) = pad.net
        {
            return Some((net, pad.center(), self.layer));
        }
        if let Some(via) = self.pick_via(project, at, 0.0) {
            return Some((via.net, via.position_mm(), self.layer));
        }
        let reach = f64::from(8.0 / scale);
        let seen = self.seen();
        let track = project
            .tracks
            .iter()
            .filter(|t| seen.copper_layer(t.layer))
            .map(|t| {
                let s = t.start_mm();
                let e = t.end_mm();
                let end = [s, e]
                    .into_iter()
                    .find(|pt| sparksmith_core::geometry::distance(*pt, at) < reach);
                let on = end.unwrap_or_else(|| nearest_on_segment(at, s, e));
                (t, on, sparksmith_core::geometry::distance(on, at))
            })
            .filter(|(_, _, d)| *d < reach)
            .min_by(|a, b| {
                (a.0.layer != self.layer)
                    .cmp(&(b.0.layer != self.layer))
                    .then(a.2.total_cmp(&b.2))
            });
        if let Some((t, on, _)) = track {
            return Some((t.net, on, t.layer));
        }
        let pad = self.pick_pad(at, |p| seen.pad(p))?;
        let layer = self.stack.iter().copied().find(|l| pad.on_copper(*l))?;
        Some((pad.net?, pad.center(), layer))
    }

    /// Drop the route in progress: its head, pending via and steps. The
    /// tool, net and settings stay; the layer is the one the route's copper
    /// is on, not one a via still pending would have led to.
    pub(super) fn reset_route(&mut self) {
        self.route_start = None;
        if let Some((_, from)) = self.pending_via.take() {
            self.layer = from;
        }
        self.route.steps.clear();
        self.route.commit = None;
        self.route.pair = None;
        self.route.planned = None;
    }

    /// Finish the route where it is (Enter, double-click, Esc, right-click,
    /// or a step onto the net's copper): its accepted steps stay, a via
    /// still pending is dropped, and Route stays armed.
    pub(super) fn finish_route(&mut self) {
        self.reset_route();
        self.route.ended = true;
    }

    /// Settle a step or unwind sent last frame. Returns whether the
    /// project's current revision is exactly that change, so the route
    /// continues through it; a refused change (the same revision) leaves
    /// the route as it was.
    pub(super) fn settle_route(&mut self, project: &Project, revision: u64) -> bool {
        let Some(commit) = self.route.commit.take() else {
            return false;
        };
        let sent = match commit {
            Commit::Step { revision, .. } | Commit::Unwind { revision } => revision,
        };
        let revision = self.route_revision(sent, revision);
        if revision == sent || sent.checked_add(1) != Some(revision) {
            return false;
        }
        match commit {
            Commit::Step {
                next_id,
                from,
                layer,
                to,
                finish,
                via_placed,
                unshove,
                pair,
                ..
            } => {
                let tracks: Vec<Id> = project
                    .tracks
                    .iter()
                    .filter(|t| t.id >= next_id)
                    .map(|t| t.id)
                    .collect();
                let vias = project
                    .vias
                    .iter()
                    .filter(|v| v.id >= next_id)
                    .map(|v| v.id)
                    .collect();
                let undo = pair.map(|boxed| {
                    let (undo, after) = *boxed;
                    self.settle_pair(project, &tracks, after);
                    undo
                });
                self.route.steps.push(Step {
                    from,
                    layer,
                    tracks,
                    vias,
                    pair: undo,
                    unshove: *unshove,
                });
                if via_placed {
                    self.pending_via = None;
                }
                self.route_start = Some(to);
                if finish {
                    self.reset_route();
                    self.route.ended = true;
                }
            }
            Commit::Unwind { .. } => {
                if let Some(step) = self.route.steps.pop() {
                    self.route_start = Some(step.from);
                    self.layer = step.layer;
                    self.pending_via = None;
                    if let (Some(undo), Some(route)) = (step.pair, &mut self.route.pair) {
                        route.head = undo.head;
                        route.last = undo.last;
                    }
                }
            }
        }
        true
    }

    /// The fill worker stored fill copper, moving the document from
    /// `before` to `after`; a route in progress continues through it.
    pub fn fills_stored(&mut self, before: u64, after: u64) {
        if after > before {
            self.route.fill_stores.push((before, after));
        }
    }

    /// `revision` less the fill-store revisions made since `since`: the
    /// revision as far as tracks and vias are concerned.
    pub(super) fn route_revision(&self, since: u64, revision: u64) -> u64 {
        let stored: u64 = self
            .route
            .fill_stores
            .iter()
            .filter(|(before, after)| *before >= since && *after <= revision)
            .map(|(before, after)| after - before)
            .sum();
        revision.saturating_sub(stored)
    }

    /// The router's index of the board at `revision`, built once.
    pub(super) fn route_index(&mut self, project: &Project, revision: u64) -> Rc<RouteIndex> {
        match &self.route.index {
            Some((at, index)) if *at == revision => Rc::clone(index),
            _ => {
                let graph = self.revision_graph(project, revision);
                let index = Rc::new(RouteIndex::with_graph(project, graph));
                self.route.index = Some((revision, Rc::clone(&index)));
                index
            }
        }
    }

    /// The step to `end` as the router plans it in the current mode: the
    /// preview draws it and a click commits exactly it. Planned once per
    /// revision and input, so a still pointer costs nothing.
    pub(super) fn route_plan(
        &mut self,
        project: &Project,
        revision: u64,
        end: Point,
    ) -> Option<Rc<Planned>> {
        let mode = self.route.mode;
        let move_vias = !self.route.vias_stay;
        let key = if self.route.pair.is_some() {
            let request = self.pair_step(project, end)?;
            PlanKey::Pair(revision, Box::new(request), mode, move_vias)
        } else {
            let step = self.route_step(project, end)?;
            PlanKey::Single(revision, RouteStepRequest::of(&step, mode, move_vias))
        };
        if let Some((planned, plan)) = &self.route.planned
            && *planned == key
        {
            return Some(Rc::clone(plan));
        }
        let index = self.route_index(project, revision);
        let plan = Rc::new(match &key {
            PlanKey::Single(_, request) => {
                Planned::Single(Box::new(router::plan(project, &index, request)))
            }
            PlanKey::Pair(_, request, mode, move_vias) => Planned::Pair(Box::new(
                router::pair_plan(project, &index, request, *mode, *move_vias),
            )),
        });
        self.route.planned = Some((key, Rc::clone(&plan)));
        Some(plan)
    }

    /// The tracks and vias the previewed step moves: the board draws them
    /// at their new places only.
    pub(super) fn route_moved(&self, revision: u64) -> (Vec<Id>, Vec<Id>) {
        match &self.route.planned {
            Some((PlanKey::Single(at, _) | PlanKey::Pair(at, ..), plan))
                if *at == revision && self.route_start.is_some() =>
            {
                let (tracks, vias) = plan.moved();
                (tracks.to_vec(), vias.to_vec())
            }
            _ => (Vec::new(), Vec::new()),
        }
    }

    /// The live preview of the planned step to `end`: the copper it adds
    /// at its width on each layer, the copper it shoves where it goes
    /// (outlined in the accent), its vias, and where the head will be: the
    /// target ring when it arrives, a warning ring and line where it stops
    /// short. The same plan the click sends.
    pub(super) fn paint_route_preview(
        &self,
        painter: &egui::Painter,
        view: BoardView,
        project: &Project,
        end: Point,
    ) {
        let Some((_, plan)) = &self.route.planned else {
            return;
        };
        let own = |n: Id| {
            Some(n) == self.net
                || self
                    .route
                    .pair
                    .as_ref()
                    .is_some_and(|p| p.nets.contains(&n))
        };
        self.paint_plan(
            painter,
            view,
            project,
            PlanLook {
                edits: plan.edits(),
                own: &own,
                own_as_new: false,
                layer: self.layer,
                reached: plan.reached(),
                end: plan.end(),
                pointer: end,
                target_ring: true,
                note: plan.message(),
            },
        );
        if let Some(outline) = plan
            .blocker()
            .and_then(|blocker| self.blocker_outline(blocker))
        {
            let t = sparksmith_ui::theme::Tokens::get();
            let points = outline.into_iter().map(|p| view.screen(p)).collect();
            painter.add(Shape::closed_line(points, Stroke::new(2.0, t.warning)));
        }
    }

    /// The board outline of the track, via or pad a route step stopped at,
    /// ringed in the warning colour with the "Blocked by" refusal so the
    /// blocker shows even on a dim layer.
    pub(super) fn blocker_outline(&self, blocker: ObjectRef) -> Option<Vec<Point>> {
        let outline = match blocker {
            ObjectRef::Track { id } => self.layout_copper.track(id)?.to_vec(),
            ObjectRef::Via { id } => {
                let (center, r) = self.layout_copper.via_extent(id)?;
                (0..32)
                    .map(|i| {
                        let a = f64::from(i) * std::f64::consts::TAU / 32.0;
                        [center[0] + r * a.cos(), center[1] + r * a.sin()]
                    })
                    .collect()
            }
            ObjectRef::Pad { instance, pad } => self
                .board_pads
                .iter()
                .find(|b| b.placed.instance == instance && b.placed.pad.id == pad)?
                .outline
                .flatten(0.05),
            _ => return None,
        };
        (outline.len() > 2).then_some(outline)
    }

    /// A plan's copper over the board: what it adds in `preview_add`, the
    /// copper it moves at its new place outlined in the accent (its own
    /// net's in the selection colour, or as added copper with
    /// `own_as_new`), its vias, and the target ring where it arrives or a
    /// warning ring and line to the pointer where it stops short.
    pub(super) fn paint_plan(
        &self,
        painter: &egui::Painter,
        view: BoardView,
        project: &Project,
        look: PlanLook<'_>,
    ) {
        let PlanLook {
            edits,
            own,
            own_as_new,
            layer: current,
            reached,
            end: stop_at,
            pointer: end,
            target_ring,
            note,
        } = look;
        let t = sparksmith_ui::theme::Tokens::get();
        let scale = view.view.scale;
        let screen = |p: Point| view.screen(p);
        let ink = BoardInk::get();
        let colors = crate::palette::board();
        // Shoved copper on another layer (a moved via's tracks) is drawn as
        // its layer is: dimmed by the focus mode, or not at all.
        let near = if self.from_bottom {
            Layer::Bottom
        } else {
            Layer::Top
        };
        let share = |layer: CopperLayer| -> Option<f32> {
            if layer == current {
                Some(1.0)
            } else {
                self.look(layer, near).map(|look| look.shade)
            }
        };
        let leg = |start: Point, end: Point, width: f64, layer: CopperLayer, net: Id| {
            let Some(share) = share(layer) else {
                return;
            };
            let width = (width as f32 * scale).max(1.0);
            let color = ink.on_board(colors.copper_layer(layer), share);
            let (a, b) = (screen(start), screen(end));
            // Outlined round its edge, not along its centre: over a pour of
            // its own layer's colour the outline is what shows it moved.
            let outline = if own(net) { t.body_selected } else { t.accent };
            painter.add(Shape::convex_polygon(
                capsule(a, b, width / 2.0),
                color,
                Stroke::new(1.5, outline.gamma_multiply(share)),
            ));
        };
        // The copper the step adds, at its routed width in Solidcraft's
        // preview colour for what an operation adds (`preview_add`),
        // outlined: it reads over a pour of its own layer's colour too.
        let new_leg = |start: Point, end: Point, width: f64, layer: CopperLayer| {
            let Some(share) = share(layer) else {
                return;
            };
            let width = (width as f32 * scale).max(1.0);
            let (a, b) = (screen(start), screen(end));
            painter.add(Shape::convex_polygon(
                capsule(a, b, width / 2.0),
                t.preview_add.gamma_multiply(share),
                Stroke::new(1.0, t.body_selected.gamma_multiply(share)),
            ));
        };
        for r in &edits.add {
            new_leg(r.start, r.end, r.width, r.layer);
        }
        for track in &edits.replace {
            if own_as_new && own(track.net) {
                new_leg(
                    track.start_mm(),
                    track.end_mm(),
                    track.width_mm(),
                    track.layer,
                );
            } else {
                leg(
                    track.start_mm(),
                    track.end_mm(),
                    track.width_mm(),
                    track.layer,
                    track.net,
                );
            }
        }
        let via_ring = |at: Point, diameter: f64, drill: f64, fill, outline| {
            let at = screen(at);
            painter.circle(
                at,
                (diameter as f32 * scale / 2.0).max(4.0),
                fill,
                Stroke::new(1.0, outline),
            );
            painter.circle_filled(at, (drill as f32 * scale / 2.0).max(2.0), ink.drill);
        };
        for via in &edits.vias {
            via_ring(
                via.position,
                via.diameter,
                via.drill,
                t.body_selected,
                t.on_accent,
            );
        }
        for moved in &edits.move_vias {
            if let Some(via) = project.via(moved.id) {
                let fill = ink.on_board(colors.copper_layer(current), 1.0);
                via_ring(
                    moved.position,
                    via.diameter_mm(),
                    via.drill_mm(),
                    fill,
                    t.accent,
                );
            }
        }
        if reached {
            if target_ring {
                painter.circle_stroke(screen(end), 5.0, Stroke::new(1.5, t.body_selected));
            }
        } else {
            let stop = screen(stop_at);
            painter.circle_stroke(stop, 5.0, Stroke::new(1.5, t.warning));
            painter.line_segment([stop, screen(end)], Stroke::new(1.0, t.warning));
        }
        if let Some(note) = note {
            painter.text(
                screen(end) + egui::vec2(12.0, -12.0),
                egui::Align2::LEFT_BOTTOM,
                note,
                egui::FontId::proportional(t.font_label),
                t.warning,
            );
        }
    }

    /// Whether the vias the tools place are tented: the tool's own choice,
    /// else the rules' `tent vias`.
    pub(super) fn via_tented(&self, project: &Project) -> bool {
        self.via_tented
            .unwrap_or_else(|| !project.rules.effective().mask.via_tenting.is_none())
    }

    /// The via size a layer change places on the routed net: the size
    /// chosen while routing it, else its class's.
    pub(super) fn route_via_size(&self, project: &Project) -> (f64, f64) {
        self.route
            .via_size
            .filter(|(net, _)| Some(*net) == self.net)
            .map(|(_, size)| size)
            .unwrap_or_else(|| self.class_via_size(project))
    }

    /// The step from the route head to `to` with the current settings and
    /// pending via; `None` without a route or net.
    pub(super) fn route_step(&self, project: &Project, to: Point) -> Option<StepRequest> {
        let (head, net) = (self.route_start?, self.net?);
        let (drill, diameter) = self.route_via_size(project);
        Some(StepRequest {
            net,
            width: self.width,
            posture: self.route.posture,
            flipped: self.route.flipped,
            head,
            layer: self.pending_via.map_or(self.layer, |(_, from)| from),
            via: self.pending_via.map(|(at, _)| {
                (
                    ViaRequest {
                        drill,
                        diameter,
                        tenting: if self.via_tented(project) {
                            sparksmith_core::model::ViaTenting::Both
                        } else {
                            sparksmith_core::model::ViaTenting::None
                        },
                        fill: self.via_fill,
                        backdrill: None,
                        net,
                        position: at,
                        span: sparksmith_core::model::ViaSpan::Through,
                    },
                    self.layer,
                )
            }),
            to,
        })
    }

    /// A Route click at `at`: the first starts the route on the pad's net;
    /// later ones send the step there. A step onto a pad, track or via of
    /// the routed net (other than this route's own) finishes the route.
    pub(super) fn route_click(
        &mut self,
        project: &Project,
        revision: u64,
        at: Point,
        scale: f32,
    ) -> Option<Operation> {
        if self.route.commit.is_some() {
            return None;
        }
        // A pad of a differential pair starts both halves (`pair_tool`).
        if self.route_start.is_none() && self.pair_start(project, at, scale) {
            return None;
        }
        if self.route.pair.is_some() {
            return self.pair_click(project, revision, at, scale);
        }
        if self.route_start.is_none() {
            let start = self.route_start_on(project, at, scale);
            let head = match start {
                Some((net, head, layer)) => {
                    self.net = Some(net);
                    self.layer = layer;
                    self.route_highlight(self.net);
                    Some(head)
                }
                None => self.net.map(|_| self.route_point(project, at, scale)),
            };
            match head {
                Some(head) => {
                    self.follow_class_width(project);
                    self.route_start = Some(head);
                    self.route.steps.clear();
                }
                None => {
                    self.route.refused = Some(
                        "Can't start a route here: click a pad, track or via, or choose a Net"
                            .to_owned(),
                    );
                }
            }
            return None;
        }
        // A pad of the routed net with no copper on the routing layer (a top
        // pad clicked while routing on Inner 1) ends the route on it through
        // a via at the head, as the layer's key and a click on the pad do;
        // a via the step cannot place keeps the route on its layer and says
        // why. It was a corner under the pad before, silently (run 5, A15).
        if self.pending_via.is_none()
            && self.route_pad(project, at, scale).is_none()
            && let Some((_, layer)) = self.route_pad_elsewhere(at, scale)
        {
            self.change_layer_to(layer, None);
            if let Some(why) = self.refuse_layer_change(project) {
                self.route.refused = Some(why);
                return None;
            }
        }
        let snapped = self
            .route_pad(project, at, scale)
            .map(|p| (p.center(), p.net));
        let destination = snapped
            .map(|(c, _)| c)
            .unwrap_or_else(|| self.route_destination(project, at, scale));
        let net = self.net?;
        self.follow_class_width(project);
        let finish = snapped.is_some_and(|(_, n)| n == Some(net))
            || self.reaches_another_island(net, destination);
        let request = self.route_step(project, destination)?;
        let planned = self.route_plan(project, revision, destination)?;
        let Planned::Single(plan) = planned.as_ref() else {
            return None;
        };
        self.route.refused = refusal(plan.reached, plan.blocked.as_deref(), &plan.edits);
        if !plan.reached && !plan.via_placed {
            self.drop_layer_change();
        }
        if plan.edits.add.is_empty() && plan.edits.vias.is_empty() {
            if finish && plan.reached {
                self.finish_route();
            }
            return None;
        }
        let mut edits = plan.edits.clone();
        let mut unshove = plan.undo.clone();
        if let Some(last) = self.route.steps.last() {
            trim_retrace(
                project,
                &last.tracks,
                request.head,
                &mut edits,
                &mut unshove,
            );
        }
        self.route.commit = Some(Commit::Step {
            revision,
            next_id: project.next_id,
            from: request.head,
            layer: request.layer,
            to: plan.end,
            finish: finish && plan.reached,
            via_placed: plan.via_placed,
            unshove: Box::new(unshove),
            pair: None,
        });
        Some(Operation::Layout(LayoutCommand::ApplyRoute { edits }))
    }

    /// The islands of the route's copper at its head: its net's copper on
    /// the layer the head is on (before a pending via), on the editor's
    /// copper graph.
    fn head_islands(&self, net: Id) -> Vec<usize> {
        let layer = self.pending_via.map_or(self.layer, |(_, from)| from);
        self.route_start
            .map(|head| self.graph.islands_at(head, layer, net))
            .unwrap_or_default()
    }

    /// Whether `at` is on copper of `net` on the routing layer in another
    /// island than the route's head: a step there joins that copper.
    fn reaches_another_island(&self, net: Id, at: Point) -> bool {
        let head = self.head_islands(net);
        self.graph
            .islands_at(at, self.layer, net)
            .iter()
            .any(|i| !head.contains(i))
    }

    /// Backspace: drop a pending via, else unwind the last step (one
    /// `layout.route_apply` removing exactly its tracks and via), else end
    /// the route at its start.
    pub(super) fn route_back(&mut self, revision: u64) -> Option<Operation> {
        if self.route.commit.is_some() || self.route_start.is_none() {
            return None;
        }
        if let Some((_, from)) = self.pending_via.take() {
            self.layer = from;
            return None;
        }
        let Some(step) = self.route.steps.last() else {
            self.reset_route();
            return None;
        };
        // A pair step also gives back the previous tracks it extended;
        // a shoving step puts back what it shoved.
        let mut replace: Vec<_> = step
            .pair
            .as_ref()
            .map(|undo| undo.restore.clone())
            .unwrap_or_default();
        replace.extend(step.unshove.replace.iter().cloned());
        let edits = RouteEditSet {
            remove: step.tracks.clone(),
            remove_vias: step.vias.clone(),
            replace,
            restore: step.unshove.restore.clone(),
            move_vias: step.unshove.move_vias.clone(),
            ..Default::default()
        };
        self.route.commit = Some(Commit::Unwind { revision });
        Some(Operation::Layout(LayoutCommand::ApplyRoute { edits }))
    }

    /// Route on `layer`. During a route a via goes at `at` (the head when
    /// `None`), unless one is already pending or the head already joins
    /// both layers (a via or through-hole pad of the net there); back on
    /// the layer the pending via was reached on, no via.
    pub(super) fn change_layer_to(&mut self, layer: CopperLayer, at: Option<Point>) {
        if layer == self.layer || !self.stack.contains(&layer) {
            return;
        }
        if let (Some(head), None) = (self.route_start, self.pending_via) {
            let at = at.unwrap_or(head);
            let joined = at == head && self.head_spans_layers(head, layer);
            if !joined {
                self.pending_via = Some((at, self.layer));
            }
        }
        if self.pending_via.is_some_and(|(_, from)| from == layer) {
            self.pending_via = None;
        }
        self.layer = layer;
    }

    /// Refuses a layer change the net's class does not allow, and says
    /// which class: the route stays on its layer.
    pub(super) fn refuse_layer_change(&mut self, project: &Project) -> Option<String> {
        let (_, from) = self.pending_via?;
        let nets: Vec<Id> = match &self.route.pair {
            Some(pair) => pair.nets.to_vec(),
            None => self.net.into_iter().collect(),
        };
        let why = nets.into_iter().find_map(|net| {
            layout::via_class::check_change(project, net, self.layer, true).err()
        })?;
        self.pending_via = None;
        self.layer = from;
        Some(format!("{why}. The route stays on {}.", from.name()))
    }

    /// A step stopped before its layer change: the route stays on the layer
    /// its copper is on, and the refusal says so.
    pub(super) fn drop_layer_change(&mut self) {
        if let Some((_, from)) = self.pending_via.take() {
            self.layer = from;
            if let Some(why) = &mut self.route.refused {
                let stop = if why.ends_with('.') { "" } else { "." };
                why.push_str(&format!("{stop} The route stays on {}.", from.name()));
            }
        }
    }

    /// Whether copper of the routed net at `head` already joins the
    /// current layer and `layer`: one island has copper on both there.
    fn head_spans_layers(&self, head: Point, layer: CopperLayer) -> bool {
        let Some(net) = self.net else {
            return false;
        };
        let here = self.graph.islands_at(head, self.layer, net);
        self.graph
            .islands_at(head, layer, net)
            .iter()
            .any(|i| here.contains(i))
    }

    /// The Route tool's keys while the canvas is hovered and no field has
    /// the keyboard; returns an unwind Backspace sends.
    pub(super) fn route_keys(
        &mut self,
        ui: &egui::Ui,
        project: &Project,
        revision: u64,
        pointer: Option<Point>,
    ) -> Option<Operation> {
        if self.tool != Tool::Route || ui.ctx().egui_wants_keyboard_input() {
            return None;
        }
        let pressed = |id| keys::pressed(ui.ctx(), id);
        if pressed("route.finish") {
            self.finish_route();
        }
        if pressed("route.posture") {
            self.route.posture = self.route.posture.next();
        }
        if pressed("route.flip") {
            self.route.flipped = !self.route.flipped;
        }
        for (id, reverse) in [("route.width-next", false), ("route.width-previous", true)] {
            if pressed(id) {
                self.cycle_width(project, reverse);
            }
        }
        for (id, reverse) in [
            ("route.via-size-next", false),
            ("route.via-size-previous", true),
        ] {
            if pressed(id) {
                self.cycle_via_size(project, reverse);
            }
        }
        if pressed("route.pair") {
            self.route.single = !self.route.single;
        }
        if pressed("route.router-mode-next") {
            self.route.mode = self.route.mode.next();
        }
        if pressed("route.router-mode-previous") {
            self.route.mode = self.route.mode.previous();
        }
        for (id, reverse) in [("route.via-next", false), ("route.via-previous", true)] {
            if pressed(id) {
                self.next_layer(pointer, reverse);
            }
        }
        if pressed("route.back") {
            return self.route_back(revision);
        }
        None
    }

    /// V: the next copper layer of the stackup (Shift: the previous one),
    /// through a via at `at` during a route.
    pub(super) fn next_layer(&mut self, at: Option<Point>, reverse: bool) {
        let Some(index) = self.stack.iter().position(|l| *l == self.layer) else {
            self.layer = CopperLayer::Top;
            return;
        };
        let count = self.stack.len().max(1);
        let next = if reverse {
            (index + count - 1) % count
        } else {
            (index + 1) % count
        };
        if let Some(&layer) = self.stack.get(next) {
            self.change_layer_to(layer, at);
        }
    }

    /// W: the next track width preset of the routed net (Shift: the
    /// previous); it applies from the next step.
    pub(super) fn cycle_width(&mut self, project: &Project, back: bool) {
        let Some(net) = self.net.filter(|n| project.net(*n).is_some()) else {
            return;
        };
        self.follow_class_width(project);
        let presets = layout::route_widths(project, net);
        if let Some(width) = cycle(&presets, self.width, back, by_value) {
            self.width = width;
        }
    }

    /// D: the next via size preset of the routed net (Shift: the
    /// previous), for the next layer change.
    pub(super) fn cycle_via_size(&mut self, project: &Project, back: bool) {
        let Some(net) = self.net.filter(|n| project.net(*n).is_some()) else {
            return;
        };
        let presets = layout::via_sizes(project, net);
        if let Some(size) = cycle(&presets, self.route_via_size(project), back, by_pad) {
            self.route.via_size = Some((net, size));
            self.route.via_draft = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_cycle_both_ways_and_wrap() {
        let widths = [0.2, 0.3, 0.8];
        assert_eq!(cycle(&widths, 0.3, false, by_value), Some(0.8));
        assert_eq!(cycle(&widths, 0.8, false, by_value), Some(0.2));
        assert_eq!(cycle(&widths, 0.3, true, by_value), Some(0.2));
        assert_eq!(cycle(&widths, 0.2, true, by_value), Some(0.8));
        // A width typed between presets steps to the neighbours.
        assert_eq!(cycle(&widths, 0.25, false, by_value), Some(0.3));
        assert_eq!(cycle(&widths, 0.25, true, by_value), Some(0.2));
        assert_eq!(cycle::<f64>(&[], 0.25, true, by_value), None);
        assert_eq!(ROUTE_KEYS.len(), 15);
    }

    /// Demo run item 9: a step that stopped short says what it left: the
    /// track up to the obstacle, the route going on from its end, and how
    /// to take it back. A step that added nothing says it could not route.
    #[test]
    fn a_step_that_stopped_short_says_what_it_left() {
        let blocked = Some("Blocked by a track on GND");
        assert_eq!(refusal(true, blocked, &RouteEditSet::default()), None);
        let nothing = refusal(false, blocked, &RouteEditSet::default());
        assert_eq!(
            nothing.as_deref(),
            Some("Can't route there: Blocked by a track on GND")
        );
        let mut some = RouteEditSet::default();
        some.add.push(layout::RouteRequest {
            net: 1,
            start: [0.0, 0.0],
            end: [1.0, 0.0],
            width: 0.3,
            layer: CopperLayer::Top,
        });
        let said = refusal(false, blocked, &some).unwrap_or_default();
        assert!(said.starts_with("Route stopped short: Blocked by a track on GND."));
        assert!(said.contains("track ends there"), "{said}");
        assert!(said.contains("goes on from its end"), "{said}");
        assert!(said.contains("Undo takes the step back"), "{said}");
    }

    /// Demo run 3: the step being routed is previewed at its routed width in
    /// Solidcraft's added-geometry colour, not as a thin line or in its
    /// layer's copper colour (which a pour of that layer hides).
    #[test]
    fn the_routed_step_is_previewed_at_its_width() -> Result<(), Box<dyn std::error::Error>> {
        let engine = sparksmith_core::Engine::demo()?;
        let project = engine.project();
        let mut editor = PcbEditor {
            net: Some(1),
            route_start: Some([5.0, 5.0]),
            ..PcbEditor::default()
        };
        let step = editor.route_step(project, [10.0, 5.0]).ok_or("no step")?;
        let width = 0.5;
        let plan = RoutePlan {
            edits: RouteEditSet {
                add: vec![layout::RouteRequest {
                    start: [5.0, 5.0],
                    end: [10.0, 5.0],
                    width,
                    layer: CopperLayer::Top,
                    net: 1,
                }],
                ..RouteEditSet::default()
            },
            end: [10.0, 5.0],
            end_layer: CopperLayer::Top,
            reached: true,
            via_placed: false,
            used: RouteMode::Shove,
            shoved: vec![],
            moved_vias: vec![],
            undo: RouteEditSet::default(),
            blocked: None,
            blocker: None,
            detour_factor: 1.0,
            note: None,
        };
        editor.route.planned = Some((
            PlanKey::Single(0, RouteStepRequest::of(&step, RouteMode::Shove, true)),
            Rc::new(Planned::Single(Box::new(plan))),
        ));
        let ctx = egui::Context::default();
        let mut scale = 0.0;
        let output = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
            let view = super::super::board_view(
                rect,
                project.board_size.to_mm_f64(),
                1.0,
                egui::Vec2::ZERO,
                false,
            );
            scale = view.view.scale;
            editor.paint_route_preview(ui.painter(), view, project, [10.0, 5.0]);
        });
        let t = sparksmith_ui::theme::Tokens::get();
        let added: Vec<&egui::epaint::PathShape> = output
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                Shape::Path(p) if p.fill == t.preview_add => Some(p),
                _ => None,
            })
            .collect();
        assert_eq!(added.len(), 1, "one added leg");
        let across = added[0]
            .points
            .iter()
            .map(|p| p.y)
            .fold(f32::NEG_INFINITY, f32::max)
            - added[0]
                .points
                .iter()
                .map(|p| p.y)
                .fold(f32::INFINITY, f32::min);
        let expected = width as f32 * scale;
        assert!(expected > 2.0, "a visible width: {expected}");
        assert!((across - expected).abs() < 0.5, "{across} vs {expected}");
        Ok(())
    }

    /// Demo run item 9: a shove that moves a via moves its tracks on the
    /// other layer too; the preview draws those as their layer is drawn
    /// (dimmed), not as full-strength copper over the routed layer.
    #[test]
    fn shoved_copper_on_another_layer_is_previewed_dimmed() -> Result<(), Box<dyn std::error::Error>>
    {
        let engine = sparksmith_core::Engine::demo()?;
        let project = engine.project();
        let mut editor = PcbEditor {
            net: Some(1),
            route_start: Some([5.0, 5.0]),
            ..PcbEditor::default()
        };
        let step = editor.route_step(project, [10.0, 5.0]).ok_or("no step")?;
        let shoved = |layer| sparksmith_core::Track {
            id: 900,
            net: 2,
            start: sparksmith_core::units::PointNm::new(
                sparksmith_core::units::Nm::const_new(8_000_000),
                sparksmith_core::units::Nm::const_new(2_000_000),
            ),
            end: sparksmith_core::units::PointNm::new(
                sparksmith_core::units::Nm::const_new(8_000_000),
                sparksmith_core::units::Nm::const_new(20_000_000),
            ),
            width_nm: sparksmith_core::units::Nm::const_new(1_000_000),
            layer,
            arc: None,
            teardrop: None,
            locked: false,
        };
        let plan = |layer| RoutePlan {
            edits: RouteEditSet {
                replace: vec![shoved(layer)],
                ..RouteEditSet::default()
            },
            end: [10.0, 5.0],
            end_layer: CopperLayer::Top,
            reached: true,
            via_placed: false,
            used: RouteMode::Shove,
            shoved: vec![900],
            moved_vias: vec![],
            undo: RouteEditSet::default(),
            blocked: None,
            blocker: None,
            detour_factor: 1.0,
            note: None,
        };
        let colors = crate::palette::board();
        let ink = BoardInk::get();
        let fills = |editor: &mut PcbEditor, layer: CopperLayer| {
            editor.route.planned = Some((
                PlanKey::Single(0, RouteStepRequest::of(&step, RouteMode::Shove, true)),
                Rc::new(Planned::Single(Box::new(plan(layer)))),
            ));
            let ctx = egui::Context::default();
            let output = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
                let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
                let view = super::super::board_view(
                    rect,
                    project.board_size.to_mm_f64(),
                    1.0,
                    egui::Vec2::ZERO,
                    false,
                );
                editor.paint_route_preview(ui.painter(), view, project, [10.0, 5.0]);
            });
            output
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    Shape::Path(p) => Some((p.fill, p.stroke.clone())),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        // On the routed layer: full strength, outlined round its edge in the
        // accent, which reads over a pour of the layer's colour (demo runs 2
        // and 3: a centre line alone left the shove unseen).
        let full = ink.on_board(colors.copper_layer(CopperLayer::Top), 1.0);
        let t = sparksmith_ui::theme::Tokens::get();
        let drawn = fills(&mut editor, CopperLayer::Top);
        assert_eq!(drawn.len(), 1, "one shoved leg");
        let (fill, stroke) = &drawn[0];
        assert_eq!(*fill, full);
        assert!(stroke.width >= 1.5, "{stroke:?}");
        assert_eq!(stroke.color, egui::epaint::ColorMode::Solid(t.accent));
        let fills = |editor: &mut PcbEditor, layer: CopperLayer| {
            fills(editor, layer)
                .into_iter()
                .map(|(fill, _)| fill)
                .collect::<Vec<_>>()
        };
        // On the far layer: as the canvas draws that layer.
        let shade = editor
            .look(CopperLayer::Bottom, Layer::Top)
            .map(|l| l.shade)
            .ok_or("the bottom layer is drawn")?;
        assert!(shade < 1.0);
        let dimmed = ink.on_board(colors.copper_layer(CopperLayer::Bottom), shade);
        assert_eq!(fills(&mut editor, CopperLayer::Bottom), vec![dimmed]);
        Ok(())
    }
}
