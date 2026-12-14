//! Schematic buses, 45-degree bus entries, project-level harness definitions,
//! and coordinate-free bus-member connections (`schematic.connect_bus_member`).
use super::labels::{self, DEFAULT_STUB_NM, MAX_CONNECT_LABEL_PINS, MAX_STUB_NM, NewLabel};
use super::wiring::WireTarget;
use super::{Result, conflict, invalid, not_found, placed_unit};
use crate::diagnostics::Error;
use crate::ids::{Endpoint, SheetId};
use crate::instances;
use crate::library::Rotation;
use crate::model::{
    Bus, BusEntry, BusEntryId, BusId, BusKind, HarnessDefinition, HarnessMember, HarnessMemberKind,
    LabelKind, Project, WireEnd,
};
use crate::nets;
use crate::units::{NM_PER_MM, Nm, PointNm};
use std::collections::BTreeSet;

/// Maximum vertices one bus polyline may have.
pub const MAX_BUS_POINTS: usize = 256;

/// Default 45-degree bus-entry leg size: 2.54 mm (100 mil grid pitch).
pub const DEFAULT_ENTRY_DELTA_NM: i64 = 2_540_000;

/// What `schematic.connect_bus_member` attaches to one or more pins.
pub struct ConnectBusMember<'a> {
    pub bus: BusId,
    pub member: &'a str,
    pub pins: &'a [Endpoint],
    pub stub: Option<Nm>,
}

fn check_bus_kind(kind: &BusKind) -> Result<()> {
    match kind {
        BusKind::Vector { base, start, end } => {
            if !nets::bus::valid_ident(base) {
                return Err(invalid(
                    "Bus base name must be 1–64 bytes without spaces or bus delimiters.",
                ));
            }
            let width = usize::from(start.abs_diff(*end))
                .checked_add(1)
                .ok_or_else(|| invalid("Bus width is out of range."))?;
            if width > nets::bus::MAX_BUS_WIDTH {
                return Err(Error::Limit(format!(
                    "A vector bus may have at most {} members.",
                    nets::bus::MAX_BUS_WIDTH
                )));
            }
            Ok(())
        }
        BusKind::Harness { name } => {
            if !nets::bus::valid_ident(name) {
                return Err(invalid(
                    "Harness name must be 1–64 bytes without spaces or delimiters.",
                ));
            }
            Ok(())
        }
    }
}

fn check_bus_points(points: &[PointNm]) -> Result<()> {
    if points.len() < 2 {
        return Err(invalid("A bus needs at least two points."));
    }
    if points.len() > MAX_BUS_POINTS {
        return Err(Error::Limit(format!(
            "A bus may have at most {MAX_BUS_POINTS} vertices."
        )));
    }
    if points.windows(2).any(|w| w[0] == w[1]) {
        return Err(invalid("Consecutive bus vertices must be distinct."));
    }
    Ok(())
}

fn check_entry_delta(at: PointNm, delta: PointNm) -> Result<PointNm> {
    let dx = delta.x_nm.get();
    let dy = delta.y_nm.get();
    if dx == 0 || dx.abs() != dy.abs() {
        return Err(invalid(
            "A bus entry must be a non-zero 45-degree diagonal (|dx| == |dy| > 0).",
        ));
    }
    let end_x = at
        .x_nm
        .get()
        .checked_add(dx)
        .and_then(|v| Nm::new(v).ok())
        .ok_or_else(|| invalid(super::POINT_RANGE))?;
    let end_y = at
        .y_nm
        .get()
        .checked_add(dy)
        .and_then(|v| Nm::new(v).ok())
        .ok_or_else(|| invalid(super::POINT_RANGE))?;
    Ok(PointNm {
        x_nm: end_x,
        y_nm: end_y,
    })
}

fn check_harness_members(name: &str, members: &[HarnessMember]) -> Result<()> {
    if !nets::bus::valid_ident(name) {
        return Err(invalid(
            "Harness name must be 1–64 bytes without spaces or delimiters.",
        ));
    }
    if members.is_empty() {
        return Err(invalid("A harness definition needs at least one member."));
    }
    if members.len() > nets::bus::MAX_HARNESS_MEMBERS {
        return Err(Error::Limit(format!(
            "A harness definition may have at most {} members.",
            nets::bus::MAX_HARNESS_MEMBERS
        )));
    }
    let mut seen = BTreeSet::new();
    for member in members {
        if !nets::bus::valid_ident(&member.name) {
            return Err(invalid(
                "Harness member names must be 1–64 bytes without spaces or delimiters.",
            ));
        }
        if !seen.insert(member.name.to_lowercase()) {
            return Err(conflict("Harness member names must be unique."));
        }
        match &member.kind {
            HarnessMemberKind::Signal => {}
            HarnessMemberKind::Vector { start, end } => {
                let width = usize::from(start.abs_diff(*end))
                    .checked_add(1)
                    .ok_or_else(|| invalid("Harness vector member width is out of range."))?;
                if width > nets::bus::MAX_BUS_WIDTH {
                    return Err(Error::Limit(format!(
                        "A harness vector member may have at most {} signals.",
                        nets::bus::MAX_BUS_WIDTH
                    )));
                }
            }
            HarnessMemberKind::Harness { harness } => {
                if !nets::bus::valid_ident(harness) {
                    return Err(invalid(
                        "Nested harness names must be 1–64 bytes without spaces or delimiters.",
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Add a schematic bus spine on `sheet`.
pub fn add_bus(
    project: &mut Project,
    sheet: SheetId,
    points: Vec<PointNm>,
    label: Option<String>,
    kind: BusKind,
) -> Result<BusId> {
    labels::check_sheet(project, sheet)?;
    check_bus_points(&points)?;
    check_bus_kind(&kind)?;
    if let Some(text) = &label {
        labels::check_name(text)?;
    }
    let id = BusId(project.allocate()?);
    project.buses.push(Bus {
        id,
        sheet,
        points,
        label,
        kind,
    });
    Ok(id)
}

/// Remove a bus spine and any bus entries attached to it.
pub fn remove_bus(project: &mut Project, bus: BusId) -> Result<()> {
    if project.bus(bus).is_none() {
        return Err(not_found("Unknown bus."));
    }
    project.buses.retain(|b| b.id != bus);
    project.bus_entries.retain(|e| e.bus != bus);
    Ok(())
}

/// Place a 45-degree bus entry tapping `member` from `bus`.
pub fn add_bus_entry(
    project: &mut Project,
    bus: BusId,
    at: PointNm,
    delta: PointNm,
    member: String,
) -> Result<BusEntryId> {
    let bus_record = project
        .bus(bus)
        .cloned()
        .ok_or_else(|| not_found("Unknown bus."))?;
    check_entry_delta(at, delta)?;
    let trimmed = member.trim();
    labels::check_name(trimmed)?;
    let stored_member = nets::bus::resolve_bus_member(
        &bus_record.kind,
        bus_record.label.as_deref(),
        trimmed,
        &project.harnesses,
    )
    .unwrap_or_else(|| trimmed.to_owned());
    let id = BusEntryId(project.allocate()?);
    project.bus_entries.push(BusEntry {
        id,
        sheet: bus_record.sheet,
        at,
        delta,
        bus,
        member: stored_member,
    });
    Ok(id)
}

/// Remove a bus entry.
pub fn remove_bus_entry(project: &mut Project, entry: BusEntryId) -> Result<()> {
    if project.bus_entry(entry).is_none() {
        return Err(not_found("Unknown bus entry."));
    }
    project.bus_entries.retain(|e| e.id != entry);
    Ok(())
}

/// Define or update a project-level named harness definition.
pub fn define_harness(
    project: &mut Project,
    name: String,
    members: Vec<HarnessMember>,
) -> Result<()> {
    check_harness_members(&name, &members)?;
    if nets::bus::harness_has_cycle(&name, &members, &project.harnesses) {
        return Err(conflict(
            "A harness definition cannot reference itself directly or indirectly.",
        ));
    }
    let key = name.to_lowercase();
    if let Some(existing) = project
        .harnesses
        .iter_mut()
        .find(|h| h.name.to_lowercase() == key)
    {
        existing.name = name;
        existing.members = members;
    } else {
        project.harnesses.push(HarnessDefinition { name, members });
        project.harnesses.sort_by_key(|a| a.name.to_lowercase());
    }
    Ok(())
}

/// Remove a project-level named harness definition.
pub fn remove_harness(project: &mut Project, name: &str) -> Result<()> {
    let key = name.to_lowercase();
    let before = project.harnesses.len();
    project.harnesses.retain(|h| h.name.to_lowercase() != key);
    if project.harnesses.len() == before {
        return Err(not_found("Unknown harness definition."));
    }
    Ok(())
}

struct PlannedBusConnect {
    entry: Option<(BusId, PointNm, PointNm, String, NewLabel)>,
    pin_labels: Vec<NewLabel>,
}

/// Coordinate-free AI helper attaching pins to a bus member in one undo step.
pub fn connect_bus_member(project: &mut Project, request: ConnectBusMember<'_>) -> Result<()> {
    let planned = plan_connect_bus_member(project, &request)?;
    if let Some((bus, at, delta, member, tap_label)) = planned.entry {
        add_bus_entry(project, bus, at, delta, member)?;
        labels::place(project, tap_label)?;
    }
    for pin_label in planned.pin_labels {
        labels::place(project, pin_label)?;
    }
    Ok(())
}

/// Whether `connect_bus_member` would change nothing on `project` (after validation).
pub fn connect_bus_member_restates(
    project: &Project,
    request: &ConnectBusMember<'_>,
) -> Result<bool> {
    let planned = plan_connect_bus_member(project, request)?;
    Ok(planned.entry.is_none() && planned.pin_labels.is_empty())
}

fn plan_connect_bus_member(
    project: &Project,
    request: &ConnectBusMember<'_>,
) -> Result<PlannedBusConnect> {
    let bus = project
        .bus(request.bus)
        .ok_or_else(|| not_found("Unknown bus."))?;
    let canonical = nets::bus::resolve_bus_member(
        &bus.kind,
        bus.label.as_deref(),
        request.member,
        &project.harnesses,
    )
    .ok_or_else(|| {
        invalid(&format!(
            "‘{}’ is not a valid member of bus {}.",
            request.member,
            bus.label
                .as_deref()
                .map_or_else(|| bus.kind.display_name(), str::to_owned)
        ))
    })?;
    if request.pins.is_empty() {
        return Err(invalid(
            "Specify at least one pin to connect to a bus member.",
        ));
    }
    if request.pins.len() > MAX_CONNECT_LABEL_PINS {
        return Err(Error::Limit(format!(
            "Connect at most {MAX_CONNECT_LABEL_PINS} pins to a bus member at once."
        )));
    }
    let stub_nm = request.stub.map_or(DEFAULT_STUB_NM, Nm::get);
    if !(0..=MAX_STUB_NM).contains(&stub_nm) {
        return Err(invalid("Stub length must be between 0 mm and 100 mm."));
    }
    let stub_mm = stub_nm as f64 / NM_PER_MM as f64;

    let mut seen = BTreeSet::new();
    let mut pin_labels = Vec::with_capacity(request.pins.len());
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
        let occ = project
            .occurrences_of(instance.id)
            .find(|o| o.unit == unit_id && o.sheet == bus.sheet)
            .ok_or_else(|| {
                invalid(&format!(
                    "{} terminal ‘{}’ is not placed on the bus's sheet.",
                    instance.designator, terminal.name
                ))
            })?;
        let normalized = Endpoint {
            instance: instance.id,
            terminal: terminal.id,
        };
        if !seen.insert(normalized) {
            continue;
        }
        if pin_has_local_label(project, bus.sheet, normalized, &canonical) {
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
        let dir = labels::outward(&unit, normalized.terminal).unwrap_or([1.0, 0.0]);
        let position =
            super::sheet_point([pin.end[0] + dir[0] * stub_mm, pin.end[1] + dir[1] * stub_mm])?;
        let rotation = labels::auto_rotation(LabelKind::Local, dir);
        pin_labels.push(NewLabel {
            sheet: bus.sheet,
            name: canonical.clone(),
            kind: LabelKind::Local,
            position,
            rotation,
            attach: Some(WireTarget::Terminal(normalized)),
        });
    }

    // Check if the bus already has a BusEntry for this member with a matching local label on its tap.
    let has_entry = project.bus_entries.iter().any(|entry| {
        if entry.bus != bus.id {
            return false;
        }
        let matches_member = nets::bus::resolve_bus_member(
            &bus.kind,
            bus.label.as_deref(),
            &entry.member,
            &project.harnesses,
        )
        .is_some_and(|m| m.eq_ignore_ascii_case(&canonical));
        if !matches_member {
            return false;
        }
        let taps = nets::bus::entry_tap_points_nm(entry, bus);
        project.labels.iter().any(|l| {
            l.sheet == bus.sheet
                && l.bus.is_none()
                && l.name.eq_ignore_ascii_case(&canonical)
                && taps.iter().any(|&tap| {
                    nets::bus::point_near_point_nm(
                        [l.position.x_nm.get(), l.position.y_nm.get()],
                        tap,
                        nets::bus::BUS_SNAP_TOL_NM,
                    )
                })
        })
    });

    let entry = if has_entry {
        None
    } else {
        let existing_count = project
            .bus_entries
            .iter()
            .filter(|e| e.bus == bus.id)
            .count();
        let (at, delta) = pick_entry_placement(bus, existing_count)?;
        let tap_label = NewLabel {
            sheet: bus.sheet,
            name: canonical.clone(),
            kind: LabelKind::Local,
            position: at,
            rotation: Rotation::R0,
            attach: None,
        };
        Some((bus.id, at, delta, canonical, tap_label))
    };

    Ok(PlannedBusConnect { entry, pin_labels })
}

fn pin_has_local_label(project: &Project, sheet: SheetId, endpoint: Endpoint, name: &str) -> bool {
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
            .is_some_and(|l| {
                l.sheet == sheet
                    && l.bus.is_none()
                    && l.kind == LabelKind::Local
                    && l.name.eq_ignore_ascii_case(name)
            })
    })
}

/// Choose a clean 45-degree bus entry placement `(at, delta)` such that `at + delta`
/// lies on `bus`'s spine, spaced by 2.54 mm per existing entry.
fn pick_entry_placement(bus: &Bus, index: usize) -> Result<(PointNm, PointNm)> {
    let a = bus
        .points
        .first()
        .copied()
        .ok_or_else(|| invalid("Bus has no vertices."))?;
    let b = bus
        .points
        .get(1)
        .copied()
        .ok_or_else(|| invalid("Bus has fewer than two vertices."))?;
    let dx = b.x_nm.get() - a.x_nm.get();
    let dy = b.y_nm.get() - a.y_nm.get();
    let step = i64::try_from(index)
        .unwrap_or(0)
        .saturating_mul(DEFAULT_ENTRY_DELTA_NM);
    let spine = if dx.abs() >= dy.abs() {
        let len = dx.abs();
        let offset = if len == 0 { 0 } else { step.min(len) };
        let sx = if dx >= 0 {
            a.x_nm.get().saturating_add(offset)
        } else {
            a.x_nm.get().saturating_sub(offset)
        };
        let sy = if len == 0 {
            a.y_nm.get()
        } else {
            a.y_nm
                .get()
                .saturating_add(((i128::from(dy) * i128::from(offset)) / i128::from(len)) as i64)
        };
        PointNm {
            x_nm: Nm::new(sx)?,
            y_nm: Nm::new(sy)?,
        }
    } else {
        let len = dy.abs();
        let offset = if len == 0 { 0 } else { step.min(len) };
        let sy = if dy >= 0 {
            a.y_nm.get().saturating_add(offset)
        } else {
            a.y_nm.get().saturating_sub(offset)
        };
        let sx = if len == 0 {
            a.x_nm.get()
        } else {
            a.x_nm
                .get()
                .saturating_add(((i128::from(dx) * i128::from(offset)) / i128::from(len)) as i64)
        };
        PointNm {
            x_nm: Nm::new(sx)?,
            y_nm: Nm::new(sy)?,
        }
    };
    let delta = PointNm {
        x_nm: Nm::new(DEFAULT_ENTRY_DELTA_NM)?,
        y_nm: Nm::new(DEFAULT_ENTRY_DELTA_NM)?,
    };
    let at = PointNm {
        x_nm: Nm::new(spine.x_nm.get() - delta.x_nm.get())?,
        y_nm: Nm::new(spine.y_nm.get() - delta.y_nm.get())?,
    };
    Ok((at, delta))
}

/// Whole-document validation of buses, bus entries and harness definitions.
pub fn validate(project: &Project) -> Result<()> {
    let mut harness_names = BTreeSet::new();
    for harness in &project.harnesses {
        check_harness_members(&harness.name, &harness.members)?;
        if !harness_names.insert(harness.name.to_lowercase()) {
            return Err(invalid("Harness definition names must be unique."));
        }
        if nets::bus::harness_has_cycle(&harness.name, &harness.members, &project.harnesses) {
            return Err(invalid(
                "A harness definition cannot reference itself directly or indirectly.",
            ));
        }
    }
    for bus in &project.buses {
        labels::check_sheet(project, bus.sheet)?;
        check_bus_points(&bus.points)?;
        check_bus_kind(&bus.kind)?;
        if let Some(text) = &bus.label {
            labels::check_name(text)?;
        }
    }
    for entry in &project.bus_entries {
        labels::check_sheet(project, entry.sheet)?;
        let bus = project
            .bus(entry.bus)
            .ok_or_else(|| invalid("A bus entry references a missing bus."))?;
        if bus.sheet != entry.sheet {
            return Err(invalid(
                "A bus entry must lie on the same sheet as its bus.",
            ));
        }
        check_entry_delta(entry.at, entry.delta)?;
        labels::check_name(&entry.member)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::{FindingCode, Severity};
    use crate::erc;
    use crate::format;
    use crate::ids::TerminalId;
    use crate::instances::NewInstance;
    use crate::model::{FreeEnd, LabelKind, PortShape};
    use crate::schematic::{SchematicCommand as C, WireTarget};
    use crate::tests::support::{self, Spec, apply, component, passive};
    use crate::{Engine, InstanceCommand, Operation, Outcome};
    use serde_json::json;

    fn pt(x_mm: f64, y_mm: f64) -> PointNm {
        PointNm::from_mm_f64_rounded([x_mm, y_mm]).unwrap_or_default()
    }

    fn run(engine: &mut Engine, cmd: C) -> Result<Outcome> {
        apply(engine, Operation::Schematic(cmd))
    }

    /// Build a 12-pin passive connector/IC fixture for bus testing:
    /// terminals 1..=8 (D0..D7) and 9..=12 (SCK, MOSI, MISO, CS).
    fn bus_ic_fixture(engine: &mut Engine) -> Result<support::Fixture> {
        let names = [
            "D0", "D1", "D2", "D3", "D4", "D5", "D6", "D7", "SCK", "MOSI", "MISO", "CS",
        ];
        let terminals: Vec<(u32, &str, crate::library::TerminalClass)> = names
            .iter()
            .enumerate()
            .map(|(i, name)| ((i + 1) as u32, *name, passive()))
            .collect();
        let unit_pins: Vec<(u32, [f64; 2])> = (0..12)
            .map(|i| ((i + 1) as u32, [0.0, -(i as f64) * 5.0]))
            .collect();
        let pkg_terms: Vec<(u32, String)> = (1..=12).map(|i| (i, i.to_string())).collect();
        let pkg_refs: Vec<(u32, &str)> = pkg_terms.iter().map(|(i, s)| (*i, s.as_str())).collect();
        let mapping: Vec<(u32, u32)> = (1..=12).map(|i| (i, i)).collect();
        let units = vec![(1u32, "A", unit_pins)];
        component(
            engine,
            &Spec {
                name: "BusIC",
                terminals,
                units,
                package: pkg_refs,
                mapping,
                physical: true,
            },
        )
    }

    fn place_ic(
        engine: &mut Engine,
        fix: &support::Fixture,
        sheet: SheetId,
        at: PointNm,
    ) -> Result<crate::Id> {
        let out = apply(
            engine,
            Operation::Instance(InstanceCommand::Place(NewInstance {
                component: crate::ComponentRef::new(fix.component, crate::Revision::FIRST),
                designator: None,
                representation: Some(fix.symbol),
                physical: Some(crate::PhysicalChoice {
                    binding: fix.binding,
                    footprint: fix.footprint,
                }),
                sheet: Some(sheet),
                unit: None,
                position: Some(at),
                properties: Default::default(),
            })),
        )?;
        match out {
            Outcome::InstancePlaced { instance, .. } => Ok(instance),
            _ => Err(Error::Invalid("expected InstancePlaced".into())),
        }
    }

    #[test]
    fn multi_sheet_data_vector_and_spi_harness_extract_exact_flat_nets_and_pass_erc() -> Result<()>
    {
        let mut engine = Engine::default();
        let fix = bus_ic_fixture(&mut engine)?;

        // Define project-level harness SPI1{SCK,MOSI,MISO,CS}.
        run(
            &mut engine,
            C::DefineHarness {
                name: "SPI1".into(),
                members: vec![
                    HarnessMember::signal("SCK"),
                    HarnessMember::signal("MOSI"),
                    HarnessMember::signal("MISO"),
                    HarnessMember::signal("CS"),
                ],
            },
        )?;

        // Place U1 on Root Sheet 1 and create Child Sheet 2 via a sheet symbol.
        let root = SheetId::FIRST;
        let u1 = place_ic(&mut engine, &fix, root, pt(10.0, 40.0))?;
        let sym_out = run(
            &mut engine,
            C::PlaceSheetSymbol {
                sheet: Some(root),
                child: None,
                name: Some("Sub".into()),
                position: pt(80.0, 50.0),
                size: pt(30.0, 20.0),
            },
        )?;
        let (sheet_symbol, child) = match sym_out {
            Outcome::SheetSymbolPlaced { symbol, child } => (symbol, child),
            _ => return Err(Error::Invalid("expected SheetSymbolPlaced".into())),
        };
        let u2 = place_ic(&mut engine, &fix, child, pt(10.0, 40.0))?;

        // Child Sheet 2:
        // 1) DATA[0..7] bus spine + hierarchical bus label DATA[0..7] on the bus spine.
        run(
            &mut engine,
            C::AddBus {
                sheet: Some(child),
                points: vec![pt(40.0, 50.0), pt(40.0, 0.0)],
                label: Some("DATA[0..7]".into()),
                kind: BusKind::Vector {
                    base: "DATA".into(),
                    start: 0,
                    end: 7,
                },
            },
        )?;
        let child_data_bus = engine
            .project()
            .buses
            .last()
            .ok_or_else(|| Error::NotFound("child data bus".into()))?
            .id;
        run(
            &mut engine,
            C::PlaceLabel {
                sheet: Some(child),
                name: "DATA[0..7]".into(),
                kind: LabelKind::Hierarchical {
                    shape: PortShape::Bidirectional,
                },
                position: pt(40.0, 50.0),
                rotation: Rotation::R0,
                attach: None,
            },
        )?;
        // Connect U2 pins 1..=8 to DATA[0]..DATA[7] via coordinate-free ConnectBusMember.
        for i in 0..8u32 {
            let member = format!("DATA[{i}]");
            let cmd = C::ConnectBusMember {
                bus: child_data_bus,
                member: member.clone(),
                pins: vec![Endpoint {
                    instance: u2,
                    terminal: TerminalId(i + 1),
                }],
                stub: None,
            };
            assert!(!cmd.restates(engine.project())?);
            run(&mut engine, cmd.clone())?;
            // Idempotent on retry.
            assert!(cmd.restates(engine.project())?);
        }

        // 2) SPI1 harness bus on Child Sheet 2 + global bus label SPI1 on the bus spine.
        run(
            &mut engine,
            C::AddBus {
                sheet: Some(child),
                points: vec![pt(65.0, 50.0), pt(65.0, 10.0)],
                label: Some("SPI1".into()),
                kind: BusKind::Harness {
                    name: "SPI1".into(),
                },
            },
        )?;
        let child_spi_bus = engine
            .project()
            .buses
            .last()
            .ok_or_else(|| Error::NotFound("child spi bus".into()))?
            .id;
        run(
            &mut engine,
            C::PlaceLabel {
                sheet: Some(child),
                name: "SPI1".into(),
                kind: LabelKind::Global {
                    shape: PortShape::Bidirectional,
                },
                position: pt(65.0, 50.0),
                rotation: Rotation::R0,
                attach: None,
            },
        )?;
        // Connect U2 pins 9..=12 via explicit 45-degree AddBusEntry + direct wire to Free end.
        let spi_members = ["SCK", "MOSI", "MISO", "CS"];
        for (idx, short) in spi_members.iter().enumerate() {
            let y = 40.0 - (idx as f64) * 5.0;
            let entry_at = pt(62.46, y - 2.54);
            let delta = pt(2.54, 2.54);
            run(
                &mut engine,
                C::AddBusEntry {
                    bus: child_spi_bus,
                    at: entry_at,
                    delta,
                    member: (*short).into(),
                },
            )?;
            run(
                &mut engine,
                C::DrawWire {
                    sheet: Some(child),
                    from: WireTarget::Terminal(Endpoint {
                        instance: u2,
                        terminal: TerminalId(9 + idx as u32),
                    }),
                    corners: vec![],
                    to: WireTarget::Free(FreeEnd { free: entry_at }),
                },
            )?;
        }

        // Root Sheet 1:
        // Sync sheet pins -> propagates bus-typed DATA[0..7] sheet pin automatically!
        let synced = run(
            &mut engine,
            C::SyncSheetPins {
                symbol: sheet_symbol,
            },
        )?;
        let pin_ids = match synced {
            Outcome::SheetPinsAdded { pins } => pins,
            _ => return Err(Error::Invalid("expected SheetPinsAdded".into())),
        };
        assert_eq!(pin_ids.len(), 1);
        let (sym, data_pin) = engine
            .project()
            .sheet_pin(pin_ids[0])
            .ok_or_else(|| Error::NotFound("synced bus sheet pin".into()))?;
        assert_eq!(
            data_pin.bus,
            Some(BusKind::Vector {
                base: "DATA".into(),
                start: 0,
                end: 7,
            })
        );
        let pin_pos_mm = sym.pin_position(data_pin);

        // Place parent DATA[7..0] bus (descending syntax) touching the synced sheet pin.
        run(
            &mut engine,
            C::AddBus {
                sheet: Some(root),
                points: vec![pt(40.0, pin_pos_mm[1]), pt(pin_pos_mm[0], pin_pos_mm[1])],
                label: Some("DATA[7..0]".into()),
                kind: BusKind::Vector {
                    base: "DATA".into(),
                    start: 7,
                    end: 0,
                },
            },
        )?;
        let root_data_bus = engine
            .project()
            .buses
            .last()
            .ok_or_else(|| Error::NotFound("root data bus".into()))?
            .id;
        for i in 0..8u32 {
            run(
                &mut engine,
                C::ConnectBusMember {
                    bus: root_data_bus,
                    member: format!("DATA[{i}]"),
                    pins: vec![Endpoint {
                        instance: u1,
                        terminal: TerminalId(i + 1),
                    }],
                    stub: None,
                },
            )?;
        }

        // Place parent SPI1 harness bus + global bus label SPI1 and connect U1 pins 9..=12.
        run(
            &mut engine,
            C::AddBus {
                sheet: Some(root),
                points: vec![pt(50.0, 20.0), pt(50.0, -20.0)],
                label: Some("SPI1".into()),
                kind: BusKind::Harness {
                    name: "SPI1".into(),
                },
            },
        )?;
        let root_spi_bus = engine
            .project()
            .buses
            .last()
            .ok_or_else(|| Error::NotFound("root spi bus".into()))?
            .id;
        run(
            &mut engine,
            C::PlaceLabel {
                sheet: Some(root),
                name: "SPI1".into(),
                kind: LabelKind::Global {
                    shape: PortShape::Bidirectional,
                },
                position: pt(50.0, 20.0),
                rotation: Rotation::R0,
                attach: None,
            },
        )?;
        for (idx, short) in spi_members.iter().enumerate() {
            run(
                &mut engine,
                C::ConnectBusMember {
                    bus: root_spi_bus,
                    member: format!("SPI1.{short}"),
                    pins: vec![Endpoint {
                        instance: u1,
                        terminal: TerminalId(9 + idx as u32),
                    }],
                    stub: None,
                },
            )?;
        }

        // Verify all 12 flat nets extracted with exact names and terminal membership!
        let project = engine.project();
        for i in 0..8u32 {
            let expected_name = format!("DATA[{i}]");
            let net = project
                .nets
                .iter()
                .find(|n| n.name == expected_name)
                .ok_or_else(|| Error::NotFound(format!("missing net {expected_name}")))?;
            assert_eq!(net.terminals.len(), 2, "net {expected_name}");
            assert!(net.terminals.contains(&Endpoint {
                instance: u1,
                terminal: TerminalId(i + 1),
            }));
            // U2 is on a child sheet; verify its physical terminal is on the same net.
            assert!(
                net.terminals
                    .iter()
                    .any(|e| e.instance != u1 && e.terminal == TerminalId(i + 1)),
                "missing child terminal on {expected_name}"
            );
        }
        for (idx, short) in spi_members.iter().enumerate() {
            let expected_name = format!("SPI1.{short}");
            let net = project
                .nets
                .iter()
                .find(|n| n.name == expected_name)
                .ok_or_else(|| Error::NotFound(format!("missing net {expected_name}")))?;
            assert_eq!(net.terminals.len(), 2, "net {expected_name}");
            assert!(net.terminals.contains(&Endpoint {
                instance: u1,
                terminal: TerminalId(9 + idx as u32),
            }));
            assert!(
                net.terminals
                    .iter()
                    .any(|e| e.instance != u1 && e.terminal == TerminalId(9 + idx as u32)),
                "missing child terminal on {expected_name}"
            );
        }

        // ERC must report 0 errors (and 0 warnings).
        let findings = erc::checks(project);
        let errors: Vec<_> = findings
            .iter()
            .filter(|f| f.code.severity() == Severity::Error)
            .collect();
        assert!(errors.is_empty(), "unexpected ERC errors: {errors:?}");
        assert!(findings.is_empty(), "unexpected ERC findings: {findings:?}");
        Ok(())
    }

    #[test]
    fn negative_erc_triggers_all_four_bus_error_codes() -> Result<()> {
        let mut engine = Engine::default();
        let root = SheetId::FIRST;

        // 1) ErcBusUnconnected: floating bus spine with no entries, labels, pins or touching buses.
        run(
            &mut engine,
            C::AddBus {
                sheet: Some(root),
                points: vec![pt(0.0, 0.0), pt(20.0, 0.0)],
                label: Some("FLOAT[0..3]".into()),
                kind: BusKind::Vector {
                    base: "FLOAT".into(),
                    start: 0,
                    end: 3,
                },
            },
        )?;

        // 2) ErcBusMemberInvalid: BusEntry tapping DATA[9] from DATA[0..7].
        run(
            &mut engine,
            C::AddBus {
                sheet: Some(root),
                points: vec![pt(0.0, 20.0), pt(20.0, 20.0)],
                label: Some("DATA[0..7]".into()),
                kind: BusKind::Vector {
                    base: "DATA".into(),
                    start: 0,
                    end: 7,
                },
            },
        )?;
        let data_bus = engine
            .project()
            .buses
            .last()
            .ok_or_else(|| Error::NotFound("data bus".into()))?
            .id;
        run(
            &mut engine,
            C::AddBusEntry {
                bus: data_bus,
                at: pt(5.0, 17.46),
                delta: pt(2.54, 2.54),
                member: "DATA[9]".into(),
            },
        )?;

        // 3) ErcBusWidthMismatch: global bus label ADDR[0..7] vs ADDR[0..3] on a second sheet.
        run(
            &mut engine,
            C::AddSheet {
                name: Some("Page 2".into()),
                paper: None,
                orientation: None,
            },
        )?;
        let sheet2 = engine.project().sheets.list[1].id;
        run(
            &mut engine,
            C::AddBus {
                sheet: Some(root),
                points: vec![pt(0.0, 40.0), pt(20.0, 40.0)],
                label: Some("ADDR[0..7]".into()),
                kind: BusKind::Vector {
                    base: "ADDR".into(),
                    start: 0,
                    end: 7,
                },
            },
        )?;
        run(
            &mut engine,
            C::PlaceLabel {
                sheet: Some(root),
                name: "ADDR[0..7]".into(),
                kind: LabelKind::Global {
                    shape: PortShape::Bidirectional,
                },
                position: pt(0.0, 40.0),
                rotation: Rotation::R0,
                attach: None,
            },
        )?;
        run(
            &mut engine,
            C::AddBus {
                sheet: Some(sheet2),
                points: vec![pt(0.0, 40.0), pt(20.0, 40.0)],
                label: Some("ADDR[0..3]".into()),
                kind: BusKind::Vector {
                    base: "ADDR".into(),
                    start: 0,
                    end: 3,
                },
            },
        )?;
        run(
            &mut engine,
            C::PlaceLabel {
                sheet: Some(sheet2),
                name: "ADDR[0..3]".into(),
                kind: LabelKind::Global {
                    shape: PortShape::Bidirectional,
                },
                position: pt(0.0, 40.0),
                rotation: Rotation::R0,
                attach: None,
            },
        )?;

        // 4) ErcHarnessMismatch: bus referencing an undefined harness UART0.
        run(
            &mut engine,
            C::AddBus {
                sheet: Some(root),
                points: vec![pt(0.0, 60.0), pt(20.0, 60.0)],
                label: Some("UART0".into()),
                kind: BusKind::Harness {
                    name: "UART0".into(),
                },
            },
        )?;

        let findings = erc::checks(engine.project());
        let codes: BTreeSet<FindingCode> = findings.iter().map(|f| f.code).collect();
        assert!(
            codes.contains(&FindingCode::ErcBusUnconnected),
            "expected ErcBusUnconnected in {codes:?}"
        );
        assert!(
            codes.contains(&FindingCode::ErcBusMemberInvalid),
            "expected ErcBusMemberInvalid in {codes:?}"
        );
        assert!(
            codes.contains(&FindingCode::ErcBusWidthMismatch),
            "expected ErcBusWidthMismatch in {codes:?}"
        );
        assert!(
            codes.contains(&FindingCode::ErcHarnessMismatch),
            "expected ErcHarnessMismatch in {codes:?}"
        );
        Ok(())
    }

    #[test]
    fn undo_redo_json_round_trip_and_legacy_deserialization() -> Result<()> {
        let mut engine = Engine::default();

        // Capture tree before any bus/harness fields are populated.
        let legacy_tree = format::encode_tree(&engine.to_file())?;
        let legacy_text: String = legacy_tree
            .iter()
            .filter_map(|(_, b)| std::str::from_utf8(b.as_slice()).ok())
            .collect();
        assert!(!legacy_text.contains("\"buses\""));
        assert!(!legacy_text.contains("\"bus_entries\""));
        assert!(!legacy_text.contains("\"harnesses\""));
        let legacy_engine =
            Engine::from_file(format::decode_tree(&legacy_tree, format::LoadMode::Full)?)?;
        assert!(legacy_engine.project().buses.is_empty());
        assert!(legacy_engine.project().harnesses.is_empty());

        // Apply harness + bus + bus_entry through wire JSON commands.
        let wire_cmds = [
            json!({
                "editor": "Schematic",
                "operation": {
                    "command": "harness.define",
                    "params": {
                        "name": "SPI1",
                        "members": [
                            {"name": "SCK"},
                            {"name": "MOSI"},
                            {"name": "MISO"},
                            {"name": "CS"}
                        ]
                    }
                }
            }),
            json!({
                "editor": "Schematic",
                "operation": {
                    "command": "bus.add",
                    "params": {
                        "points": [[0.0, 0.0], [20.0, 0.0]],
                        "label": "SPI1",
                        "kind": {"type": "harness", "name": "SPI1"}
                    }
                }
            }),
        ];
        for raw in wire_cmds {
            let op: Operation = serde_json::from_value(raw)?;
            apply(&mut engine, op)?;
        }
        let bus_id = engine
            .project()
            .buses
            .first()
            .ok_or_else(|| Error::NotFound("bus".into()))?
            .id;
        let add_entry_op: Operation = serde_json::from_value(json!({
            "editor": "Schematic",
            "operation": {
                "command": "bus_entry.add",
                "params": {
                    "bus": bus_id.0,
                    "at": [2.46, -2.54],
                    "delta": [2.54, 2.54],
                    "member": "SCK"
                }
            }
        }))?;
        apply(&mut engine, add_entry_op)?;
        assert_eq!(engine.project().harnesses.len(), 1);
        assert_eq!(engine.project().buses.len(), 1);
        assert_eq!(engine.project().bus_entries.len(), 1);
        assert_eq!(engine.project().bus_entries[0].member, "SPI1.SCK");

        // Tree round-trip with bus + entry + harness populated.
        let reloaded = Engine::from_file(format::roundtrip_tree(&engine.to_file())?)?;
        assert_eq!(reloaded.project(), engine.project());

        // Undo all 3 steps and redo all 3 steps.
        engine.undo()?;
        assert!(engine.project().bus_entries.is_empty());
        engine.undo()?;
        assert!(engine.project().buses.is_empty());
        engine.undo()?;
        assert!(engine.project().harnesses.is_empty());

        engine.redo()?;
        assert_eq!(engine.project().harnesses.len(), 1);
        engine.redo()?;
        assert_eq!(engine.project().buses.len(), 1);
        engine.redo()?;
        assert_eq!(engine.project().bus_entries.len(), 1);

        // Remove entry, bus, harness via wire JSON commands.
        let entry_id = engine.project().bus_entries[0].id;
        let remove_cmds = [
            json!({
                "editor": "Schematic",
                "operation": {"command": "bus_entry.remove", "params": {"entry": entry_id.0}}
            }),
            json!({
                "editor": "Schematic",
                "operation": {"command": "bus.remove", "params": {"bus": bus_id.0}}
            }),
            json!({
                "editor": "Schematic",
                "operation": {"command": "harness.remove", "params": {"name": "SPI1"}}
            }),
        ];
        for raw in remove_cmds {
            let op: Operation = serde_json::from_value(raw)?;
            apply(&mut engine, op)?;
        }
        assert!(engine.project().bus_entries.is_empty());
        assert!(engine.project().buses.is_empty());
        assert!(engine.project().harnesses.is_empty());
        Ok(())
    }
}
