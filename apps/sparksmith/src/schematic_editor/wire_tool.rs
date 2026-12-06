//! The Wire tool's drawing (docs/schematic-wires.md, "Drawing"): a wire
//! starts on a pin, label, sheet pin, junction, free end, wire or empty
//! space, takes a corner at each click in empty space, and ends on a
//! connection point or with a free end. Nothing is committed while drawing;
//! the finished wire is one `wire.draw`, one undo step.
use super::*;
use crate::commands::KeyDecl;
use sparksmith_core::model::FreeEnd;
use sparksmith_core::schematic::wire_edit::{self, Bend};

/// The Wire tool's keys while a wire is in progress, handled by the canvas
/// (`crate::keys::pressed`).
pub const WIRE_KEYS: &[KeyDecl] = &[
    KeyDecl::new(
        "wire.click",
        "Click",
        "Corner; a pin, label, junction or wire ends the wire",
    ),
    KeyDecl::new(
        "wire.finish",
        "Enter",
        "End here with a free end (or double-click)",
    ),
    KeyDecl::new(
        "wire.end",
        "Esc",
        "End here; with no corner, cancel; again: Select",
    ),
    KeyDecl::new("wire.back", "Backspace", "Remove the last corner"),
    KeyDecl::new("wire.flip", "F", "Flip the elbow corner"),
    KeyDecl::new("wire.arc", "A", "Round new corners, or not"),
];

/// The radius the Wire tool rounds new corners by until the card changes it.
pub(super) const DEFAULT_RADIUS_MM: f64 = 2.5;

/// A drawn path's vertices with every corner rounded by `radius` (0: sharp),
/// each as large as fits: what `wire.draw` stores and the preview draws.
pub(super) fn rounded(vertices: &[Point], radius: f64) -> Vec<Bend> {
    let mut points = vertices.to_vec();
    points.dedup();
    let last = points.len().saturating_sub(1);
    let path: Vec<Bend> = points
        .iter()
        .enumerate()
        .map(|(i, &at)| Bend {
            at,
            radius: if i == 0 || i == last { 0.0 } else { radius },
        })
        .collect();
    wire_edit::fitted(&path)
}

/// `mm` rounded down to the micrometre, as [`wire_edit::fitted`] stores it.
pub(super) fn whole_micrometres(mm: f64) -> f64 {
    ((mm * 1000.0 + 1e-3).floor() / 1000.0).max(0.0)
}

/// Say that corners were rounded by less than the card's radius, because
/// that is the most their segments take: "Rounded with 1 mm, the most that
/// fits". Nothing when `radii` is empty.
pub(super) fn post_reduced(ctx: &egui::Context, radii: &[f64]) {
    let low = radii.iter().copied().reduce(f64::min);
    let high = radii.iter().copied().reduce(f64::max);
    let (Some(low), Some(high)) = (low, high) else {
        return;
    };
    let mm = |v: f64| {
        let text = format!("{v:.3}");
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    };
    let with = if high - low < 1e-9 {
        mm(low)
    } else {
        format!("{} to {}", mm(low), mm(high))
    };
    kit::toast::post(
        ctx,
        kit::severity::Level::Info,
        format!("Rounded with {with} mm, the most that fits"),
        Vec::new(),
    );
}

/// A refused wire whose engine text cannot be shown.
const WIRE_REFUSED: &str = "A wire cannot end there";

/// A wire being drawn: its start and the points fixed so far.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct WireDraft {
    pub(super) from: WireTarget,
    /// Where it starts on the sheet.
    pub(super) start: Point,
    /// Each click in empty space: its routed corners ending at the click point.
    pub(super) legs: Vec<Vec<Point>>,
}

/// The bend of the 90° elbow from `a` to `b`: horizontal first, or
/// vertical first when `flipped`.
pub(super) fn elbow(a: Point, b: Point, flipped: bool) -> Point {
    if flipped { [a[0], b[1]] } else { [b[0], a[1]] }
}

/// Remove consecutive duplicate points and redundant collinear middle vertices.
fn simplify_path(points: Vec<Point>) -> Vec<Point> {
    let mut dedup: Vec<Point> = Vec::with_capacity(points.len());
    for p in points {
        if dedup
            .last()
            .is_none_or(|prev| (prev[0] - p[0]).hypot(prev[1] - p[1]) > 1e-6)
        {
            dedup.push(p);
        }
    }
    let mut out: Vec<Point> = Vec::with_capacity(dedup.len());
    for p in dedup {
        while out.len() >= 2 {
            let a = out[out.len() - 2];
            let b = out[out.len() - 1];
            let ab = [b[0] - a[0], b[1] - a[1]];
            let bc = [p[0] - b[0], p[1] - b[1]];
            let cross = (ab[0] * bc[1] - ab[1] * bc[0]).abs();
            let dot = ab[0] * bc[0] + ab[1] * bc[1];
            if cross <= 1e-6 && dot >= 0.0 {
                out.pop();
            } else {
                break;
            }
        }
        out.push(p);
    }
    out
}

fn not_reversing(from: Point, next: Point, out: Point) -> bool {
    let v = [next[0] - from[0], next[1] - from[1]];
    let len = v[0].hypot(v[1]);
    len <= 1e-6 || (v[0] * out[0] + v[1] * out[1]) >= -1e-6 * len
}

fn hits_avoid_pin(pts: &[Point], a: Point, b: Point, avoid_pins: &[Point]) -> bool {
    use sparksmith_core::geometry::{distance, segment_distance};
    avoid_pins.iter().any(|&p| {
        distance(p, a) > 1e-6
            && distance(p, b) > 1e-6
            && pts
                .windows(2)
                .any(|s| segment_distance(p, s[0], s[1]) < 1e-6)
    })
}

fn valid_simple_l(
    a: Point,
    bend: Point,
    b: Point,
    out_a: Option<Point>,
    out_b: Option<Point>,
    avoid_pins: &[Point],
) -> Option<Vec<Point>> {
    let pts = simplify_path(vec![a, bend, b]);
    if pts.len() < 2 {
        return None;
    }
    let first_ok = out_a.is_none_or(|oa| not_reversing(pts[0], pts[1], oa));
    let last_ok = out_b.is_none_or(|ob| not_reversing(pts[pts.len() - 1], pts[pts.len() - 2], ob));
    (first_ok && last_ok && !hits_avoid_pin(&pts, a, b, avoid_pins)).then_some(pts)
}

/// Route an orthogonal leg from `a` to `b` that avoids reversing into a pin's
/// stub (`out_a` / `out_b`) or running over another pin in `avoid_pins`.
pub(super) fn route_leg(
    a: Point,
    out_a: Option<Point>,
    b: Point,
    out_b: Option<Point>,
    flipped: bool,
    avoid_pins: &[Point],
) -> Vec<Point> {
    if (b[0] - a[0]).hypot(b[1] - a[1]) <= 1e-6 {
        return vec![a, b];
    }
    if out_a.is_none() && out_b.is_none() {
        return simplify_path(vec![a, elbow(a, b, flipped), b]);
    }
    // 1. Prefer the user's single L-bend when it neither reverses into a pin's
    //    stub nor runs over another pin; fall back to the flipped L-bend first.
    if let Some(pts) = valid_simple_l(a, elbow(a, b, flipped), b, out_a, out_b, avoid_pins) {
        return pts;
    }
    if let Some(pts) = valid_simple_l(a, elbow(a, b, !flipped), b, out_a, out_b, avoid_pins) {
        return pts;
    }
    // 2. Step out along each pin's outward direction by one grid step so the
    //    wire never enters a stub or runs down a pin column.
    let stub = sparksmith_core::library::graphics::SHEET_GRID_MM;
    let start = out_a.map_or(a, |oa| [a[0] + oa[0] * stub, a[1] + oa[1] * stub]);
    let finish = out_b.map_or(b, |ob| [b[0] + ob[0] * stub, b[1] + ob[1] * stub]);
    let mut middle: Vec<Point> = Vec::new();
    let dx = finish[0] - start[0];
    let dy = finish[1] - start[1];
    let ok_mid = |bend: Point| -> bool {
        let pts = simplify_path(vec![start, bend, finish]);
        if pts.len() < 2 {
            return true;
        }
        let s_ok = out_a.is_none_or(|oa| not_reversing(pts[0], pts[1], oa));
        let f_ok = out_b.is_none_or(|ob| not_reversing(pts[pts.len() - 1], pts[pts.len() - 2], ob));
        s_ok && f_ok
    };
    if dx.hypot(dy) <= 1e-6 {
        // Steps meet at the same point.
    } else if dx.abs() <= 1e-6 || dy.abs() <= 1e-6 {
        // Collinear between `start` and `finish`. If heading straight reverses
        // back through `a` or `b`, jog perpendicularly by one grid step.
        let reverses_a = out_a.is_some_and(|oa| !not_reversing(start, finish, oa));
        let reverses_b = out_b.is_some_and(|ob| !not_reversing(finish, start, ob));
        if reverses_a || reverses_b {
            let axis = out_a.or(out_b).unwrap_or([1.0, 0.0]);
            let sign = if flipped { -1.0 } else { 1.0 };
            let perp = [-axis[1] * sign * stub, axis[0] * sign * stub];
            middle.push([start[0] + perp[0], start[1] + perp[1]]);
            middle.push([finish[0] + perp[0], finish[1] + perp[1]]);
        }
    } else {
        let b1 = elbow(start, finish, flipped);
        let b2 = elbow(start, finish, !flipped);
        if ok_mid(b1) {
            middle.push(b1);
        } else if ok_mid(b2) {
            middle.push(b2);
        } else {
            // Neither single L avoids reversing into a stub: route a Z-jog via
            // the midpoint along the axis perpendicular to `out_a` (or `out_b`).
            let axis = out_a.or(out_b).unwrap_or([1.0, 0.0]);
            if axis[0].abs() >= axis[1].abs() {
                let mid_y = (start[1] + finish[1]) * 0.5;
                middle.push([start[0], mid_y]);
                middle.push([finish[0], mid_y]);
            } else {
                let mid_x = (start[0] + finish[0]) * 0.5;
                middle.push([mid_x, start[1]]);
                middle.push([mid_x, finish[1]]);
            }
        }
    }
    let mut full = Vec::with_capacity(middle.len() + 4);
    full.push(a);
    if out_a.is_some() {
        full.push(start);
    }
    full.extend(middle);
    if out_b.is_some() {
        full.push(finish);
    }
    full.push(b);
    simplify_path(full)
}

/// Why a wire can't start on `pin` (device NC or reserved), in the
/// engine's wording for one that would end there; `None` when it can.
fn unwireable(
    project: &sparksmith_core::Project,
    pin: sparksmith_core::Endpoint,
) -> Option<String> {
    let instance = project.instance(pin.instance)?;
    let terminal = project
        .library
        .component(instance.component)?
        .definition
        .terminal(pin.terminal)?;
    (!terminal.is_electrical())
        .then(|| sparksmith_core::instances::unwireable(&instance.designator, &terminal.name))
}

impl WireDraft {
    /// The last fixed point.
    pub(super) fn last(&self) -> Point {
        self.legs
            .last()
            .and_then(|leg| leg.last().copied())
            .unwrap_or(self.start)
    }

    /// The fixed path, then the routed leg to `to`, leaving `from` along
    /// `out_from` (on the first leg) and arriving at `to` from `out_to`.
    pub(super) fn path_with_outward(
        &self,
        to: Point,
        out_from: Option<Point>,
        out_to: Option<Point>,
        flipped: bool,
        avoid_pins: &[Point],
    ) -> Vec<Point> {
        let mut path = vec![self.start];
        for leg in &self.legs {
            path.extend(leg.iter().copied());
        }
        let first_out = if self.legs.is_empty() { out_from } else { None };
        let tail = route_leg(self.last(), first_out, to, out_to, flipped, avoid_pins);
        path.extend(tail.into_iter().skip(1));
        simplify_path(path)
    }
}

impl SchematicEditor {
    /// The keyboard context: the Wire tool's own keys while it is armed.
    pub fn shortcut_context(&self) -> crate::commands::Context {
        match self.tool {
            Tool::Wire => crate::commands::Context::SchematicWire,
            _ => crate::commands::Context::Schematic,
        }
    }

    /// The Wire tool's keys. Esc with no wire in progress is left to
    /// `schematic.cancel` (Select).
    pub(super) fn wire_keys(&mut self, ctx: &egui::Context, engine: &Engine) -> Option<Operation> {
        if self.tool != Tool::Wire || ctx.egui_wants_keyboard_input() {
            return None;
        }
        if crate::keys::pressed(ctx, "wire.flip") {
            self.wire_flipped = !self.wire_flipped;
        }
        if crate::keys::pressed(ctx, "wire.arc") {
            self.wire_arc = !self.wire_arc;
        }
        self.wire.as_ref()?;
        if crate::keys::pressed(ctx, "wire.back") {
            if let Some(draft) = &mut self.wire
                && draft.legs.pop().is_none()
            {
                self.wire = None;
            }
            return None;
        }
        if crate::keys::pressed(ctx, "wire.finish") || crate::keys::pressed(ctx, "wire.end") {
            return self.end_wire_here(ctx, engine);
        }
        None
    }

    /// The outward unit vector of a pin target on the active sheet, pointing
    /// away from the symbol body along the pin's stub.
    pub(super) fn pin_outward(
        &self,
        project: &sparksmith_core::Project,
        target: WireTarget,
    ) -> Option<Point> {
        let WireTarget::Terminal(ep) = target else {
            return None;
        };
        for occ in project
            .occurrences
            .iter()
            .filter(|o| o.sheet == self.sheet && o.instance == ep.instance)
        {
            let placed =
                self.placed.get(&occ.id).cloned().or_else(|| {
                    schematic::placed_unit_in(project, occ.id, self.path.as_ref()).ok()
                });
            if let Some(placed) = placed
                && let Some(pin) = placed.pins.iter().find(|p| p.terminal == ep.terminal)
            {
                let out = pin.outward();
                if out[0].hypot(out[1]) > 0.5 {
                    return Some(out);
                }
            }
        }
        None
    }

    /// All pin tip positions on the active sheet, used by `route_leg` to avoid
    /// running down a pin column or over unrelated pins when leaving/entering a pin.
    pub(super) fn sheet_pin_positions(&self, project: &sparksmith_core::Project) -> Vec<Point> {
        let mut pins = Vec::new();
        for occ in project.occurrences.iter().filter(|o| o.sheet == self.sheet) {
            let placed =
                self.placed.get(&occ.id).cloned().or_else(|| {
                    schematic::placed_unit_in(project, occ.id, self.path.as_ref()).ok()
                });
            if let Some(placed) = placed {
                pins.extend(placed.pins.iter().map(|p| p.end));
            }
        }
        pins
    }

    /// End the wire at its last fixed point with a free end; with no corner
    /// fixed, drop it.
    pub(super) fn end_wire_here(
        &mut self,
        ctx: &egui::Context,
        engine: &Engine,
    ) -> Option<Operation> {
        let draft = self.wire.take()?;
        let mut corners: Vec<Point> = draft.legs.iter().flatten().copied().collect();
        let end = corners.pop()?;
        let to = WireTarget::Free(FreeEnd::new(end)?);
        self.send_wire(ctx, engine, &draft, corners, (to, end))
    }

    /// A Wire tool click at the snapped sheet point `at`, landing on
    /// `target` (a connection point, free end or wire) or in empty space.
    pub(super) fn wire_click(
        &mut self,
        ctx: &egui::Context,
        engine: &Engine,
        target: Option<(WireTarget, Point)>,
        at: Point,
    ) -> Option<Operation> {
        let Some(mut draft) = self.wire.take() else {
            // Start: on a target, or in empty space with a free end. A pin
            // that can never be wired refuses here, not at the wire's end.
            let (from, start) = match target {
                Some((WireTarget::Terminal(pin), _))
                    if let Some(why) = unwireable(engine.project(), pin) =>
                {
                    kit::toast::post(ctx, kit::severity::Level::Warning, why, Vec::new());
                    return None;
                }
                Some(hit) => hit,
                None => (WireTarget::Free(FreeEnd::new(at)?), at),
            };
            self.wire = Some(WireDraft {
                from,
                start,
                legs: Vec::new(),
            });
            return None;
        };
        let out_from = if draft.legs.is_empty() {
            self.pin_outward(engine.project(), draft.from)
        } else {
            None
        };
        let avoid_pins = self.sheet_pin_positions(engine.project());
        match target {
            // A target ends the wire there.
            Some((to, end)) => {
                if to == draft.from && draft.legs.is_empty() {
                    self.wire = Some(draft);
                    return None;
                }
                let out_to = self.pin_outward(engine.project(), to);
                let full =
                    draft.path_with_outward(end, out_from, out_to, self.wire_flipped, &avoid_pins);
                let corners = full
                    .get(1..full.len().saturating_sub(1))
                    .unwrap_or_default()
                    .to_vec();
                self.send_wire(ctx, engine, &draft, corners, (to, end))
            }
            // Empty space fixes the routed leg and continues from the click.
            None => {
                let last = draft.last();
                let fixed_corners: usize = draft.legs.iter().map(Vec::len).sum();
                if at != last && fixed_corners + 4 < schematic::MAX_CORNERS {
                    let leg: Vec<Point> =
                        route_leg(last, out_from, at, None, self.wire_flipped, &avoid_pins)
                            .into_iter()
                            .skip(1)
                            .collect();
                    if !leg.is_empty() {
                        draft.legs.push(leg);
                    }
                }
                self.wire = Some(draft);
                None
            }
        }
    }

    /// The finished wire as one `wire.draw`: applied at once, or reviewed
    /// when it touches routed copper or merges two named nets
    /// ([`Self::join`]). A wire that cannot exist (it ends on a pin the part
    /// leaves unconnected) has nothing to review: a toast says why and the
    /// drawing goes on. Cancelling a review goes back to the drawing too.
    fn send_wire(
        &mut self,
        ctx: &egui::Context,
        engine: &Engine,
        draft: &WireDraft,
        corners: Vec<Point>,
        (to, end): (WireTarget, Point),
    ) -> Option<Operation> {
        let mut vertices = vec![draft.start];
        vertices.extend(corners);
        vertices.push(end);
        let path = rounded(&vertices, self.new_radius());
        let command = SchematicCommand::DrawWire {
            sheet: Some(self.sheet),
            from: draft.from,
            corners: wire_edit::stored(
                path.get(1..path.len().saturating_sub(1))
                    .unwrap_or_default(),
            )
            .ok()?,
            to,
        };
        let plan = engine.preview_update(Change::Schematic { command });
        if let Some(blocker) = plan.blocker_lines.first() {
            kit::toast::post(
                ctx,
                kit::severity::Level::Warning,
                refusal::presentable(&blocker.detail).unwrap_or_else(|| WIRE_REFUSED.to_owned()),
                Vec::new(),
            );
            self.wire = Some(draft.clone());
            return None;
        }
        let radius = self.new_radius();
        let reduced: Vec<f64> = path
            .iter()
            .map(|c| c.radius)
            .filter(|&r| r > 0.0 && r < radius)
            .collect();
        let over = self.pins_run_over(engine.project(), &vertices);
        let operation = self.join(engine, plan, &over);
        if self.update.is_open() {
            self.wire_review = Some((draft.clone(), engine.revision()));
        }
        if operation.is_some() || self.update.is_open() {
            post_reduced(ctx, &reduced);
        }
        operation
    }

    /// The pins on the sheet that a drawn path runs over between its ends,
    /// which join it: "R92 pin 1".
    fn pins_run_over(&self, project: &sparksmith_core::Project, path: &[Point]) -> Vec<String> {
        use sparksmith_core::geometry::{distance, segment_distance};
        let (Some(first), Some(last)) = (path.first(), path.last()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for occurrence in project.occurrences.iter().filter(|o| o.sheet == self.sheet) {
            let Some(instance) = project.drawing_instance(occurrence.instance) else {
                continue;
            };
            let Ok(resolved) = sparksmith_core::instances::resolve(&project.library, instance)
            else {
                continue;
            };
            let Some(unit) = resolved.symbol.definition.unit(occurrence.unit) else {
                continue;
            };
            for pin in &unit.pins {
                let end = Endpoint {
                    instance: instance.id,
                    terminal: pin.terminal,
                };
                let name = resolved
                    .component
                    .definition
                    .terminal(pin.terminal)
                    .map_or_else(|| pin.terminal.to_string(), |t| t.name.clone());
                let label = format!("{} pin {name}", instance.designator);
                if let Some(at) = schematic::pin_position(project, end)
                    && distance(at, *first) > 1e-6
                    && distance(at, *last) > 1e-6
                    && path
                        .windows(2)
                        .any(|s| segment_distance(at, s[0], s[1]) < 1e-6)
                    && !out.contains(&label)
                {
                    out.push(label);
                }
            }
        }
        out
    }

    /// The radius new corners get: the card's with arcs on (A), else 0.
    pub(super) fn new_radius(&self) -> f64 {
        if self.wire_arc { self.wire_radius } else { 0.0 }
    }

    /// Back to drawing the wire whose review was cancelled. A review that
    /// applied moved the revision, and the wire is done.
    pub(super) fn resume_wire(&mut self, engine: &Engine) {
        if self.update.is_open() {
            return;
        }
        if let Some((draft, revision)) = self.wire_review.take()
            && engine.still_at(revision)
        {
            self.tool = Tool::Wire;
            self.wire = Some(draft);
        }
    }

    /// The free wire ends drawn on the active sheet, as Wire tool targets.
    pub(super) fn free_targets(&self, project: &Project) -> Vec<(WireTarget, Point)> {
        project
            .wires
            .iter()
            .filter(|w| w.sheet == self.sheet)
            .flat_map(|w| [w.from, w.to])
            .filter_map(|end| match end {
                WireEnd::Free(f) => Some((WireTarget::Free(f), f.point())),
                _ => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod routing_tests {
    use super::*;

    #[test]
    fn route_leg_always_leaves_and_enters_pins_along_outward_direction() {
        // Two left-facing pins in one column (like U1 pins 1 and 3 with pin 2
        // at [10.0, 15.0] in between): must step left outside the column so it
        // never runs down pin 2.
        let path = route_leg(
            [10.0, 10.0],
            Some([-1.0, 0.0]),
            [10.0, 20.0],
            Some([-1.0, 0.0]),
            false,
            &[[10.0, 15.0]],
        );
        assert!(path.len() >= 4, "{path:?}");
        assert!(
            path[1][0] < 10.0 && (path[1][1] - 10.0).abs() < 1e-6,
            "{path:?}"
        );
        assert!(
            path[path.len() - 2][0] < 10.0 && (path[path.len() - 2][1] - 20.0).abs() < 1e-6,
            "{path:?}"
        );
        // Pin facing right -> target directly behind it on the left: must step
        // right and jog around rather than reversing along the pin stub.
        let behind = route_leg(
            [10.0, 10.0],
            Some([1.0, 0.0]),
            [0.0, 10.0],
            Some([-1.0, 0.0]),
            false,
            &[[5.0, 10.0]],
        );
        assert!(
            behind[1][0] > 10.0 && (behind[1][1] - 10.0).abs() < 1e-6,
            "{behind:?}"
        );
        assert!(
            behind.windows(2).all(|s| {
                let d = sparksmith_core::geometry::segment_distance([5.0, 10.0], s[0], s[1]);
                d > 1.0
            }),
            "must not cross back over pin stub / sibling pin: {behind:?}"
        );
    }
}
