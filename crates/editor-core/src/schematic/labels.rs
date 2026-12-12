//! Net labels and power ports: placing, moving, editing and removing them.
//! A label is a connection point wires end on; its name joins it to other
//! labels by its kind's scope (`nets`). Renaming a net that labels name
//! renames those labels ([`super::rename_net`]).
//!
//! A label attached to a pin places itself: until a person moves or turns
//! it, a label whose only wire goes to a pin on its sheet sits on that pin's
//! end ([`anchor`]) and faces away from the symbol ([`outward`],
//! [`auto_rotation`]), except that a power port on a horizontal pin stands
//! upright where it has room; [`super::scene::sheet_labels`] draws it clear of
//! symbols and other labels. Nothing of that placement is stored.
use super::wiring::{self, WirePoint, WireTarget};
use super::{PlacedUnit, Result, conflict, connect, invalid, not_found, placed_unit};
use crate::diagnostics::Error;
use crate::geometry::{Bounds, Point};
use crate::ids::{Endpoint, Id, SheetId, TerminalId};
use crate::instances;
use crate::library::Rotation;
use crate::model::{Junction, Label, LabelKind, PowerStyle, Project, WireEnd};
use crate::nets;
use crate::units::{NM_PER_MM, Nm, PointNm};
use std::collections::BTreeSet;

/// Maximum pins one `schematic.connect_net_label` call may attach at once.
pub const MAX_CONNECT_LABEL_PINS: usize = 64;
/// Default outward stub length from a pin end: 2.54 mm (100 mil grid pitch).
pub const DEFAULT_STUB_NM: i64 = 2_540_000;
/// Maximum allowed outward stub length: 100 mm.
pub const MAX_STUB_NM: i64 = 100 * NM_PER_MM;

pub(super) fn check_name(name: &str) -> Result<()> {
    if nets::name_valid(name) {
        Ok(())
    } else {
        Err(invalid("Label names must be 1–64 bytes without spaces."))
    }
}

pub(super) fn check_sheet(project: &Project, sheet: SheetId) -> Result<()> {
    project
        .sheet(sheet)
        .map(|_| ())
        .ok_or_else(|| not_found("Unknown sheet."))
}

/// What `label.place` puts down.
pub struct NewLabel {
    pub sheet: SheetId,
    pub name: String,
    pub kind: LabelKind,
    pub position: PointNm,
    pub rotation: Rotation,
    pub attach: Option<WireTarget>,
}

/// What `schematic.connect_net_label` attaches to one or more pins.
pub struct ConnectNetLabel<'a> {
    pub sheet: Option<SheetId>,
    pub name: &'a str,
    pub kind: LabelKind,
    pub pins: &'a [Endpoint],
    pub stub: Option<Nm>,
}

/// Attach a net label or power port directly to every pin in `request.pins`
/// without requiring sheet coordinates. Each pin is validated up front so
/// any error leaves `project` untouched; pins that already carry a matching
/// label on their sheet are skipped idempotently.
pub fn connect_net_label(project: &mut Project, request: ConnectNetLabel<'_>) -> Result<()> {
    let planned = plan_connect_net_label(project, &request)?;
    for new_label in planned {
        place(project, new_label)?;
    }
    Ok(())
}

/// Whether `connect_net_label` would change nothing on `project` (after
/// validating every parameter and pin).
pub fn connect_net_label_restates(
    project: &Project,
    request: &ConnectNetLabel<'_>,
) -> Result<bool> {
    Ok(plan_connect_net_label(project, request)?.is_empty())
}

fn plan_connect_net_label(
    project: &Project,
    request: &ConnectNetLabel<'_>,
) -> Result<Vec<NewLabel>> {
    check_name(request.name)?;
    if request.pins.is_empty() {
        return Err(invalid(
            "Specify at least one pin to attach a net label to.",
        ));
    }
    if request.pins.len() > MAX_CONNECT_LABEL_PINS {
        return Err(Error::Limit(format!(
            "Attach a net label to at most {MAX_CONNECT_LABEL_PINS} pins at once."
        )));
    }
    if let Some(sheet) = request.sheet {
        check_sheet(project, sheet)?;
    }
    let stub_nm = request.stub.map_or(DEFAULT_STUB_NM, Nm::get);
    if !(0..=MAX_STUB_NM).contains(&stub_nm) {
        return Err(invalid("Stub length must be between 0 mm and 100 mm."));
    }
    let stub_mm = stub_nm as f64 / NM_PER_MM as f64;

    let mut seen = BTreeSet::new();
    let mut planned = Vec::with_capacity(request.pins.len());
    for &endpoint in request.pins {
        let local_instance = project
            .sheet_binding(endpoint.instance)
            .map_or(endpoint.instance, |(_, local)| local);
        let instance = project
            .drawing_instance(local_instance)
            .ok_or_else(|| not_found("Unknown component instance."))?;
        let resolved = instances::resolve(&project.library, instance)?;
        let terminal = resolved
            .component
            .definition
            .terminal(endpoint.terminal)
            .ok_or_else(|| {
                not_found(&format!(
                    "{} has no terminal {}.",
                    instance.designator, endpoint.terminal
                ))
            })?;
        if !terminal.is_electrical() {
            return Err(conflict(&format!(
                "{}.",
                instances::unwireable(&instance.designator, &terminal.name)
            )));
        }
        let unit_id =
            instances::owning_unit(&resolved.symbol.definition, terminal.id).ok_or_else(|| {
                invalid(&format!(
                    "{}: terminal ‘{}’ has no pin in its representation.",
                    instance.designator, terminal.name
                ))
            })?;
        let all_occurrences: Vec<_> = project
            .occurrences_of(instance.id)
            .filter(|o| o.unit == unit_id)
            .collect();
        if all_occurrences.is_empty() {
            return Err(conflict(&format!(
                "Place {} before attaching a label to terminal ‘{}’.",
                instances::display_label(project, instance, unit_id),
                terminal.name
            )));
        }
        let occ = match request.sheet {
            Some(target_sheet) => {
                let mut on_sheet = all_occurrences
                    .into_iter()
                    .filter(|o| o.sheet == target_sheet);
                let first = on_sheet.next().ok_or_else(|| {
                    invalid(&format!(
                        "{} terminal ‘{}’ is not on the specified sheet.",
                        instance.designator, terminal.name
                    ))
                })?;
                if on_sheet.next().is_some() {
                    return Err(conflict(&format!(
                        "{} terminal ‘{}’ is placed more than once on that sheet.",
                        instance.designator, terminal.name
                    )));
                }
                first
            }
            None => {
                if all_occurrences.len() > 1 {
                    return Err(conflict(&format!(
                        "{} terminal ‘{}’ is placed on more than one sheet; specify a sheet.",
                        instance.designator, terminal.name
                    )));
                }
                all_occurrences[0]
            }
        };
        let normalized = Endpoint {
            instance: instance.id,
            terminal: terminal.id,
        };
        if !seen.insert(normalized) {
            continue;
        }
        if pin_has_label(project, occ.sheet, normalized, request.name, request.kind) {
            continue;
        }
        let unit = placed_unit(project, occ.id)?;
        let pin = unit
            .pins
            .iter()
            .find(|p| p.terminal == normalized.terminal)
            .ok_or_else(|| {
                invalid(&format!(
                    "{}: terminal ‘{}’ has no placed pin.",
                    instance.designator, terminal.name
                ))
            })?;
        let dir = outward(&unit, normalized.terminal).unwrap_or([1.0, 0.0]);
        let position =
            super::sheet_point([pin.end[0] + dir[0] * stub_mm, pin.end[1] + dir[1] * stub_mm])?;
        let rotation = connect_label_rotation(request.kind, dir);
        planned.push(NewLabel {
            sheet: occ.sheet,
            name: request.name.to_owned(),
            kind: request.kind,
            position,
            rotation,
            attach: Some(WireTarget::Terminal(normalized)),
        });
    }
    Ok(planned)
}

/// Whether `endpoint` on `sheet` already has a wire directly to a label with
/// the exact same `name` and `kind`.
fn pin_has_label(
    project: &Project,
    sheet: SheetId,
    endpoint: Endpoint,
    name: &str,
    kind: LabelKind,
) -> bool {
    let pin_end = WireEnd::Terminal(endpoint);
    project.wires_at(pin_end).any(|wire| {
        let other = if wire.from == pin_end {
            wire.to
        } else {
            wire.from
        };
        other
            .label_id()
            .and_then(|id| project.label(id))
            .is_some_and(|l| l.sheet == sheet && l.name == name && l.kind == kind)
    })
}

/// Rotation for a label placed outward along `d`: non-power labels and
/// vertical-pin power ports face away from the symbol body; power ports on
/// horizontal pins stand upright (`R0`: ground down, supply up) while
/// `scene::sheet_labels` turns them along the pin on a crowded row.
fn connect_label_rotation(kind: LabelKind, d: Point) -> Rotation {
    if matches!(kind, LabelKind::Power { .. }) && d[0] != 0.0 {
        Rotation::R0
    } else {
        auto_rotation(kind, d)
    }
}

/// Place a label. Attached to a point on a wire, the label sits on that
/// point and splits the wire there (at a wire's end it is wired to that
/// end); attached to a terminal, junction, label or sheet pin, a wire joins
/// them. Unattached, it joins only by name.
pub fn place(project: &mut Project, new: NewLabel) -> Result<Id> {
    check_name(&new.name)?;
    check_sheet(project, new.sheet)?;
    let position = new.position;
    let bus = (!matches!(new.kind, LabelKind::Power { .. }))
        .then(|| nets::bus::infer_bus_kind(&new.name, &project.harnesses))
        .flatten();
    let id = project.allocate()?;
    let mut label = Label {
        id,
        sheet: new.sheet,
        name: new.name,
        kind: new.kind,
        position,
        rotation: new.rotation,
        // Attached to a pin, it places itself; anywhere else it stays
        // where it was put.
        manual: !matches!(new.attach, Some(WireTarget::Terminal(_))),
        bus,
    };
    match new.attach {
        Some(WireTarget::OnWire(point)) => {
            let (at, _, end) = wiring::on_path(project, point)?;
            let at = super::sheet_point(at)?;
            label.position = at;
            project.labels.push(label);
            match end {
                // The engine's tidy attaches a free end the label sits on.
                Some(WireEnd::Free(_)) => {}
                Some(end) => connect(project, WireTarget::Label(label_ref(id)), end.into())?,
                None => {
                    wiring::split(
                        project,
                        WirePoint {
                            wire: point.wire,
                            at,
                        },
                        Some(WireEnd::label(id)),
                    )?;
                }
            }
        }
        // On a wire's free end the label sits on that end, which the
        // engine's tidy then attaches to it.
        Some(WireTarget::Free(free)) => {
            label.position = free.free;
            project.labels.push(label);
        }
        Some(target) => {
            project.labels.push(label);
            connect(project, WireTarget::Label(label_ref(id)), target)?;
        }
        None => project.labels.push(label),
    }
    Ok(id)
}

fn label_ref(id: Id) -> crate::model::LabelRef {
    crate::model::LabelRef { label: id }
}

fn label_mut(project: &mut Project, id: Id) -> Result<&mut Label> {
    project
        .labels
        .iter_mut()
        .find(|l| l.id == id)
        .ok_or_else(|| not_found("Unknown label."))
}

/// Presentation: wires on the label follow it. Joins by name are unchanged.
/// A label that placed itself keeps the way it faced and stays where it is
/// put from now on.
pub fn move_to(project: &mut Project, id: Id, position: PointNm) -> Result<()> {
    let rotation = current_rotation(project, id)?;
    let label = label_mut(project, id)?;
    label.position = position;
    label.rotation = rotation;
    label.manual = true;
    Ok(())
}

/// Rename, change the kind of, or turn a label. A new name or kind may join
/// or split nets; routed nets are protected by the engine. A label that
/// placed itself and is turned stays on its pin's end, turned as asked,
/// from now on.
pub fn edit(
    project: &mut Project,
    id: Id,
    name: Option<String>,
    kind: Option<LabelKind>,
    rotation: Option<Rotation>,
) -> Result<()> {
    if let Some(name) = &name {
        check_name(name)?;
    }
    let at = match rotation {
        Some(_) => project.label(id).map(|l| anchor(project, l)),
        None => None,
    };
    let inferred_bus = if let Some(new_name) = &name {
        let effective_kind = kind.or_else(|| project.label(id).map(|l| l.kind));
        Some(
            effective_kind
                .filter(|k| !matches!(k, LabelKind::Power { .. }))
                .and_then(|_| nets::bus::infer_bus_kind(new_name, &project.harnesses)),
        )
    } else if matches!(kind, Some(LabelKind::Power { .. })) {
        Some(None)
    } else {
        None
    };
    let label = label_mut(project, id)?;
    if let Some(name) = name {
        label.name = name;
    }
    if let Some(kind) = kind {
        label.kind = kind;
    }
    if let Some(bus) = inferred_bus {
        label.bus = bus;
    }
    if let Some(rotation) = rotation {
        label.rotation = rotation;
        label.manual = true;
    }
    if let Some(at) = at {
        label.position = super::sheet_point(at)?;
    }
    // A power port's style is its net's: every port of the name draws
    // alike, so one change restyles them all.
    if let Some(LabelKind::Power { style }) = kind {
        let name = label.name.clone();
        for other in project.labels.iter_mut() {
            if other.name == name && matches!(other.kind, LabelKind::Power { .. }) {
                other.kind = LabelKind::Power { style };
            }
        }
    }
    Ok(())
}

/// The style the power ports named `name` draw in, if there are any.
pub fn power_style(project: &Project, name: &str) -> Option<crate::model::PowerStyle> {
    project.labels.iter().find_map(|l| match l.kind {
        LabelKind::Power { style } if l.name == name => Some(style),
        _ => None,
    })
}

/// The pin a label is attached to while it places itself: it is not
/// manual, and its only wire goes to a terminal drawn on its sheet.
pub fn attached_pin(project: &Project, label: &Label) -> Option<Endpoint> {
    if label.manual {
        return None;
    }
    let me = WireEnd::label(label.id);
    let mut wires = project.wires_at(me);
    let wire = wires.next()?;
    if wires.next().is_some() {
        return None;
    }
    let other = if wire.from == me { wire.to } else { wire.from };
    match other {
        WireEnd::Terminal(endpoint) if wiring::end_sheet(project, other) == Some(label.sheet) => {
            Some(endpoint)
        }
        _ => None,
    }
}

/// A label's connection point, where its wires end: its pin's end while it
/// places itself, else its stored position.
pub fn anchor(project: &Project, label: &Label) -> Point {
    attached_pin(project, label)
        .and_then(|e| super::pin_position(project, e))
        .unwrap_or_else(|| label.position.to_mm_f64())
}

/// The axis pointing away from a placed pin's symbol: from where the pin
/// meets the body to its end, so the occurrence's rotation and mirror are
/// already applied; from the body's centre for a pin of no length.
pub fn outward(unit: &PlacedUnit, terminal: TerminalId) -> Option<Point> {
    let pin = unit.pins.iter().find(|p| p.terminal == terminal)?;
    let mut d = [pin.end[0] - pin.body_end[0], pin.end[1] - pin.body_end[1]];
    if d[0].abs() < 1e-9 && d[1].abs() < 1e-9 {
        let body = unit
            .shapes
            .iter()
            .map(|s| s.shape.bounds(s.width))
            .reduce(Bounds::union)?;
        let c = body.center();
        d = [pin.end[0] - c[0], pin.end[1] - c[1]];
    }
    Some(if d[0].abs() >= d[1].abs() {
        [if d[0] < 0.0 { -1.0 } else { 1.0 }, 0.0]
    } else {
        [0.0, if d[1] < 0.0 { -1.0 } else { 1.0 }]
    })
}

/// How a label of `kind` turns to face along the axis `d`: a flag or text
/// runs along it, and a supply port's bar or arrow or a ground's bars lie
/// beyond the pin's end.
pub fn auto_rotation(kind: LabelKind, d: Point) -> Rotation {
    // Quarter turns from +x to d.
    let turns: u8 = if d[0] > 0.5 {
        0
    } else if d[1] > 0.5 {
        1
    } else if d[0] < -0.5 {
        2
    } else {
        3
    };
    // Which way the drawing faces unturned, in quarter turns from +x: a
    // supply port up, a ground down, anything else along +x.
    let facing: u8 = match kind {
        LabelKind::Power {
            style: PowerStyle::Ground,
        } => 3,
        LabelKind::Power { .. } => 1,
        _ => 0,
    };
    match (turns + 4 - facing) % 4 {
        0 => Rotation::R0,
        1 => Rotation::R90,
        2 => Rotation::R180,
        _ => Rotation::R270,
    }
}

/// The pin end and outward axis of a label that places itself.
pub fn pin_frame(project: &Project, label: &Label) -> Option<(Point, Point)> {
    let endpoint = attached_pin(project, label)?;
    project
        .occurrences_of(endpoint.instance)
        .filter(|o| o.sheet == label.sheet)
        .find_map(|o| {
            let unit = placed_unit(project, o.id).ok()?;
            let pin = unit.pins.iter().find(|p| p.terminal == endpoint.terminal)?;
            Some((pin.end, outward(&unit, endpoint.terminal)?))
        })
}

/// The rotation a label is drawn with now.
pub fn current_rotation(project: &Project, id: Id) -> Result<Rotation> {
    let label = project
        .label(id)
        .ok_or_else(|| not_found("Unknown label."))?;
    Ok(match pin_frame(project, label) {
        Some((_, d)) => {
            super::scene::drawn_rotation(project, label).unwrap_or(auto_rotation(label.kind, d))
        }
        None => label.rotation,
    })
}

/// Remove a label. Wires on it stay joined to each other at a junction left
/// in its place; a single wire left dangling is removed with it.
pub fn remove(project: &mut Project, id: Id) -> Result<()> {
    let label = project
        .label(id)
        .cloned()
        .ok_or_else(|| not_found("Unknown label."))?;
    detach_point(
        project,
        WireEnd::label(id),
        label.sheet,
        anchor(project, &label),
    )?;
    project.labels.retain(|l| l.id != id);
    Ok(())
}

/// Hand the wires on `end` to a new junction at `position`, so removing a
/// label or sheet pin keeps the wires through it joined. The engine's tidy
/// then drops a junction left with one wire, and that wire.
pub(super) fn detach_point(
    project: &mut Project,
    end: WireEnd,
    sheet: SheetId,
    position: Point,
) -> Result<()> {
    if !project.wires.iter().any(|w| w.from == end || w.to == end) {
        return Ok(());
    }
    let position = super::sheet_point(position)?;
    let junction = project.allocate()?;
    project.junctions.push(Junction {
        id: junction,
        sheet,
        position,
        placed: false,
    });
    let to = WireEnd::junction(junction);
    for wire in &mut project.wires {
        if wire.from == end {
            wire.from = to;
        }
        if wire.to == end {
            wire.to = to;
        }
    }
    Ok(())
}

/// The labels and sheet pins that give `net` its current name; renaming
/// the net renames them. Refused when the net's name comes from no label.
pub(super) fn rename_sources(project: &mut Project, net: Id, name: &str) -> Result<bool> {
    if project.net(net).is_none() {
        return Err(not_found("Unknown net."));
    }
    let sources = nets::name_sources(project);
    let Some(sources) = sources.get(&net) else {
        return Ok(false);
    };
    let Some(first) = sources.first() else {
        return Ok(false);
    };
    // The winning name, unqualified: every source spelling it is renamed,
    // so the net keeps one name across its labels.
    let winning = first.name.to_lowercase();
    let mut renamed = false;
    for source in sources {
        if source.name.to_lowercase() != winning {
            continue;
        }
        match source.end {
            WireEnd::Label(l) => label_mut(project, l.label)?.name = name.to_owned(),
            WireEnd::SheetPin(p) => {
                if let Some(pin) = project
                    .sheet_symbols
                    .iter_mut()
                    .flat_map(|s| s.pins.iter_mut())
                    .find(|pin| pin.id == p.sheet_pin)
                {
                    pin.name = name.to_owned();
                }
            }
            _ => continue,
        }
        renamed = true;
    }
    Ok(renamed)
}
