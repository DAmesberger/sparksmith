//! Sheets, the hierarchy and sheet furniture: adding, renaming, ordering
//! and deleting sheets; sheet symbols and their pins; notes, lines and
//! rectangles; title-block properties; moving a unit to another sheet.
use super::labels::{check_name, check_sheet, detach_point};
use super::{Result, conflict, invalid, not_found};
use crate::diagnostics::Error;
use crate::ids::{Id, SheetId, printable};
use crate::model::{
    BusKind, LabelKind, Paper, PaperOrientation, PortShape, Project, ProjectProperties, Sheet,
    SheetDrawing, SheetItem, SheetPin, SheetSide, SheetSymbol, WireEnd,
};
use crate::nets;
use crate::units::{NM_PER_MM, Nm, PointNm};
use std::collections::BTreeSet;

/// Longest sheet name, in bytes.
pub const MAX_SHEET_NAME: usize = 64;
/// Longest note, in bytes.
pub const MAX_NOTE: usize = 4096;
/// Note cap heights, in nm (0.5–50 mm).
pub const NOTE_HEIGHT_NM: (i64, i64) = (NM_PER_MM / 2, 50 * NM_PER_MM);
/// Sheet symbol sides, in nm (5–2000 mm).
pub const SYMBOL_SIZE_NM: (i64, i64) = (5 * NM_PER_MM, 2000 * NM_PER_MM);
/// Spacing of pins [`sync_pins`] adds, in nm (5 mm).
pub const PIN_PITCH_NM: i64 = 5 * NM_PER_MM;

fn check_sheet_name(project: &Project, name: &str, except: Option<SheetId>) -> Result<()> {
    if !printable(name) || name.len() > MAX_SHEET_NAME {
        return Err(invalid(
            "Sheet names must be 1–64 bytes without control characters.",
        ));
    }
    if project
        .sheets
        .list
        .iter()
        .any(|s| Some(s.id) != except && s.name.trim().to_lowercase() == name.trim().to_lowercase())
    {
        return Err(conflict("Another sheet already uses this name."));
    }
    Ok(())
}

/// The name a new sheet gets when none is given: the first free "Sheet n"
/// from one past the sheet count, so a third sheet is "Sheet 3" whatever
/// the first two are called.
pub fn default_sheet_name(project: &Project) -> String {
    let count = project.sheets.list.len();
    let next = count.saturating_add(1);
    let taken: BTreeSet<String> = project
        .sheets
        .list
        .iter()
        .map(|s| s.name.trim().to_lowercase())
        .collect();
    // Each sheet takes at most one name, so one of the next `count + 1`
    // numbers is free.
    (next..=next.saturating_add(count))
        .map(|n| format!("Sheet {n}"))
        .find(|name| !taken.contains(&name.trim().to_lowercase()))
        .unwrap_or_else(|| "Sheet".into())
}

/// Append a sheet. Its name defaults to the first free "Sheet n".
pub fn add(
    project: &mut Project,
    name: Option<String>,
    paper: Option<Paper>,
    orientation: Option<PaperOrientation>,
) -> Result<SheetId> {
    let name = name.unwrap_or_else(|| default_sheet_name(project));
    check_sheet_name(project, &name, None)?;
    let id = SheetId(project.sheets.next);
    project.sheets.next = project
        .sheets
        .next
        .checked_add(1)
        .ok_or_else(|| Error::Limit("sheet identity space exhausted".into()))?;
    project.sheets.list.push(Sheet {
        id,
        name,
        paper: paper.unwrap_or_default(),
        orientation: orientation.unwrap_or_default(),
    });
    Ok(id)
}

fn sheet_mut(project: &mut Project, id: SheetId) -> Result<&mut Sheet> {
    project
        .sheets
        .list
        .iter_mut()
        .find(|s| s.id == id)
        .ok_or_else(|| not_found("Unknown sheet."))
}

pub fn rename(project: &mut Project, id: SheetId, name: String) -> Result<()> {
    check_sheet_name(project, &name, Some(id))?;
    sheet_mut(project, id)?.name = name;
    Ok(())
}

pub fn set_page(
    project: &mut Project,
    id: SheetId,
    paper: Paper,
    orientation: PaperOrientation,
) -> Result<()> {
    let sheet = sheet_mut(project, id)?;
    sheet.paper = paper;
    sheet.orientation = orientation;
    Ok(())
}

/// Move a sheet to page `index` (from 0, clamped to the last page).
pub fn reorder(project: &mut Project, id: SheetId, index: usize) -> Result<()> {
    let from = project
        .sheets
        .list
        .iter()
        .position(|s| s.id == id)
        .ok_or_else(|| not_found("Unknown sheet."))?;
    let sheet = project.sheets.list.remove(from);
    let index = index.min(project.sheets.list.len());
    project.sheets.list.insert(index, sheet);
    Ok(())
}

/// Delete a sheet and everything drawn on it: its units return to
/// unplaced, its wires, junctions, labels, sheet symbols and furniture go,
/// and the sheet symbol that used it goes with its pins. Sheets its own
/// sheet symbols used remain available as definitions. The last sheet stays.
pub fn delete(project: &mut Project, id: SheetId) -> Result<()> {
    check_sheet(project, id)?;
    if project.sheets.list.len() <= 1 {
        return Err(conflict("A schematic keeps at least one sheet."));
    }
    // Wires on the sheet, and those on the pins of the symbol using it.
    let parent_pins: BTreeSet<WireEnd> = project
        .sheet_symbols
        .iter()
        .filter(|s| s.child == id)
        .flat_map(|s| s.pins.iter().map(|p| WireEnd::sheet_pin(p.id)))
        .collect();
    let doomed: BTreeSet<Id> = project
        .wires
        .iter()
        .filter(|w| w.sheet == id || parent_pins.contains(&w.from) || parent_pins.contains(&w.to))
        .map(|w| w.id)
        .collect();
    project.wires.retain(|w| !doomed.contains(&w.id));
    project.occurrences.retain(|o| o.sheet != id);
    project.junctions.retain(|j| j.sheet != id);
    project.labels.retain(|l| l.sheet != id);
    project.drawings.retain(|d| d.sheet != id);
    project.buses.retain(|b| b.sheet != id);
    project.bus_entries.retain(|e| e.sheet != id);
    project
        .sheet_symbols
        .retain(|s| s.sheet != id && s.child != id);
    project.sheets.list.retain(|s| s.id != id);
    project.sheets.definitions.remove(&id);
    Ok(())
}

fn check_size(size: PointNm) -> Result<()> {
    let ok = |v: Nm| (SYMBOL_SIZE_NM.0..=SYMBOL_SIZE_NM.1).contains(&v.get());
    if ok(size.x_nm) && ok(size.y_nm) {
        Ok(())
    } else {
        Err(invalid("Sheet symbols are 5–2000 mm on each side."))
    }
}

fn check_child(
    project: &Project,
    sheet: SheetId,
    child: SheetId,
    except: Option<Id>,
) -> Result<()> {
    check_sheet(project, child)?;
    let mut seen = BTreeSet::new();
    let mut pending = vec![child];
    while let Some(id) = pending.pop() {
        if id == sheet {
            return Err(conflict(
                "A sheet cannot contain itself or a sheet above it.",
            ));
        }
        if seen.insert(id) {
            pending.extend(
                project
                    .sheet_symbols
                    .iter()
                    .filter(|s| s.sheet == id && Some(s.id) != except)
                    .map(|s| s.child),
            );
        }
    }
    Ok(())
}

fn check_channel_name(name: &str) -> Result<()> {
    if !printable(name) || name.len() > MAX_SHEET_NAME {
        return Err(invalid(
            "Channel names must be 1–64 bytes without control characters.",
        ));
    }
    Ok(())
}

pub fn name_symbol(project: &mut Project, id: Id, name: String) -> Result<()> {
    check_channel_name(&name)?;
    symbol_mut(project, id)?.name = Some(name);
    Ok(())
}

/// What `sheet_symbol.place` puts down.
pub struct NewSheetSymbol {
    pub sheet: SheetId,
    /// An existing sheet to use; a new sheet when omitted.
    pub child: Option<SheetId>,
    /// Name of a new child definition, or the channel name of an existing one.
    pub name: Option<String>,
    pub position: PointNm,
    pub size: PointNm,
}

/// Draw a sheet symbol for `child`, or for a new sheet appended to the
/// page order. Returns the symbol and its child sheet.
pub fn place_symbol(project: &mut Project, new: NewSheetSymbol) -> Result<(Id, SheetId)> {
    check_sheet(project, new.sheet)?;
    check_size(new.size)?;
    let (child, name) = match new.child {
        Some(child) => {
            if let Some(name) = &new.name {
                check_channel_name(name)?;
            }
            (child, new.name)
        }
        None => (add(project, new.name, None, None)?, None),
    };
    check_child(project, new.sheet, child, None)?;
    project.sheets.definitions.insert(child);
    let id = project.allocate()?;
    project.sheet_symbols.push(SheetSymbol {
        id,
        sheet: new.sheet,
        child,
        name,
        position: new.position,
        size: new.size,
        pins: Vec::new(),
    });
    Ok((id, child))
}

fn symbol_mut(project: &mut Project, id: Id) -> Result<&mut SheetSymbol> {
    project
        .sheet_symbols
        .iter_mut()
        .find(|s| s.id == id)
        .ok_or_else(|| not_found("Unknown sheet symbol."))
}

fn side_length(size: PointNm, side: SheetSide) -> Nm {
    match side {
        SheetSide::Left | SheetSide::Right => size.y_nm,
        SheetSide::Top | SheetSide::Bottom => size.x_nm,
    }
}

fn check_pins_fit(symbol: &SheetSymbol) -> Result<()> {
    for pin in &symbol.pins {
        if pin.offset_nm < Nm::ZERO || pin.offset_nm > side_length(symbol.size, pin.side) {
            return Err(invalid(
                "A sheet pin must lie on its side of the sheet symbol.",
            ));
        }
    }
    Ok(())
}

/// Move a sheet symbol; wires on its pins follow.
pub fn move_symbol(project: &mut Project, id: Id, position: PointNm) -> Result<()> {
    symbol_mut(project, id)?.position = position;
    Ok(())
}

/// Resize a sheet symbol; refused when a pin would leave its side.
pub fn resize_symbol(project: &mut Project, id: Id, size: PointNm) -> Result<()> {
    check_size(size)?;
    let symbol = symbol_mut(project, id)?;
    symbol.size = size;
    check_pins_fit(symbol)
}

/// Point a sheet symbol at another sheet.
pub fn set_child(project: &mut Project, id: Id, child: SheetId) -> Result<()> {
    let sheet = project
        .sheet_symbol(id)
        .map(|s| s.sheet)
        .ok_or_else(|| not_found("Unknown sheet symbol."))?;
    check_child(project, sheet, child, Some(id))?;
    project.sheets.definitions.insert(child);
    symbol_mut(project, id)?.child = child;
    Ok(())
}

/// Remove a sheet symbol. Its child definition stays in the project. Wires
/// on its pins stay joined to each other at junctions.
pub fn remove_symbol(project: &mut Project, id: Id) -> Result<()> {
    let symbol = project
        .sheet_symbol(id)
        .cloned()
        .ok_or_else(|| not_found("Unknown sheet symbol."))?;
    for pin in &symbol.pins {
        detach_point(
            project,
            WireEnd::sheet_pin(pin.id),
            symbol.sheet,
            symbol.pin_position(pin),
        )?;
    }
    project.sheet_symbols.retain(|s| s.id != id);
    Ok(())
}

fn check_pin_name(symbol: &SheetSymbol, name: &str, except: Option<Id>) -> Result<()> {
    check_name(name)?;
    if symbol
        .pins
        .iter()
        .any(|p| Some(p.id) != except && p.name.to_lowercase() == name.to_lowercase())
    {
        return Err(conflict(
            "This sheet symbol already has a pin of this name.",
        ));
    }
    Ok(())
}

/// What `sheet_pin.add` puts on a symbol's edge.
pub struct NewSheetPin {
    pub symbol: Id,
    pub name: String,
    pub shape: PortShape,
    pub side: SheetSide,
    pub offset: Nm,
}

pub fn add_pin(project: &mut Project, new: NewSheetPin) -> Result<Id> {
    let bus = nets::bus::infer_bus_kind(&new.name, &project.harnesses);
    add_pin_with_bus(project, new, bus)
}

fn add_pin_with_bus(project: &mut Project, new: NewSheetPin, bus: Option<BusKind>) -> Result<Id> {
    let symbol = project
        .sheet_symbol(new.symbol)
        .ok_or_else(|| not_found("Unknown sheet symbol."))?;
    check_pin_name(symbol, &new.name, None)?;
    let id = project.allocate()?;
    let symbol = symbol_mut(project, new.symbol)?;
    symbol.pins.push(SheetPin {
        id,
        name: new.name,
        shape: new.shape,
        side: new.side,
        offset_nm: new.offset,
        bus,
    });
    check_pins_fit(symbol)?;
    Ok(id)
}

/// The symbol holding pin `pin`.
fn pin_symbol(project: &Project, pin: Id) -> Result<Id> {
    project
        .sheet_pin(pin)
        .map(|(s, _)| s.id)
        .ok_or_else(|| not_found("Unknown sheet pin."))
}

/// Rename, reshape or move a pin along the symbol's edge. A new name joins
/// the hierarchical labels of that name on the child sheet instead.
pub fn edit_pin(
    project: &mut Project,
    pin: Id,
    name: Option<String>,
    shape: Option<PortShape>,
    side: Option<SheetSide>,
    offset: Option<Nm>,
) -> Result<()> {
    let symbol_id = pin_symbol(project, pin)?;
    if let Some(name) = &name
        && let Some(symbol) = project.sheet_symbol(symbol_id)
    {
        check_pin_name(symbol, name, Some(pin))?;
    }
    let inferred_bus = name
        .as_deref()
        .map(|n| nets::bus::infer_bus_kind(n, &project.harnesses));
    let symbol = symbol_mut(project, symbol_id)?;
    let item = symbol
        .pins
        .iter_mut()
        .find(|p| p.id == pin)
        .ok_or_else(|| not_found("Unknown sheet pin."))?;
    if let Some(name) = name {
        item.name = name;
    }
    if let Some(bus) = inferred_bus {
        item.bus = bus;
    }
    if let Some(shape) = shape {
        item.shape = shape;
    }
    if let Some(side) = side {
        item.side = side;
    }
    if let Some(offset) = offset {
        item.offset_nm = offset;
    }
    check_pins_fit(symbol)
}

/// Remove a pin; wires on it stay joined to each other at a junction.
pub fn remove_pin(project: &mut Project, pin: Id) -> Result<()> {
    let symbol_id = pin_symbol(project, pin)?;
    let (sheet, at) = project
        .sheet_pin(pin)
        .map(|(s, p)| (s.sheet, s.pin_position(p)))
        .ok_or_else(|| not_found("Unknown sheet pin."))?;
    detach_point(project, WireEnd::sheet_pin(pin), sheet, at)?;
    symbol_mut(project, symbol_id)?.pins.retain(|p| p.id != pin);
    Ok(())
}

/// Add a pin for every hierarchical label name on the child sheet that the
/// symbol has no pin for, down its left side 5 mm apart (growing the symbol
/// to fit), with the label's shape and bus kind. Existing pins matching a
/// child bus port update their bus kind to stay synchronized across sheets.
/// Returns the pins added, in name order.
pub fn sync_pins(project: &mut Project, symbol: Id) -> Result<Vec<Id>> {
    let item = project
        .sheet_symbol(symbol)
        .cloned()
        .ok_or_else(|| not_found("Unknown sheet symbol."))?;
    let mut wanted: Vec<(String, PortShape, Option<BusKind>)> = Vec::new();
    let mut seen: BTreeSet<String> = item.pins.iter().map(|p| p.name.to_lowercase()).collect();
    let mut seen_bus_keys: BTreeSet<String> = item
        .pins
        .iter()
        .filter_map(|p| p.bus.as_ref().map(BusKind::match_key))
        .collect();
    let mut labels: Vec<(String, PortShape, Option<BusKind>)> = project
        .labels
        .iter()
        .filter(|l| l.sheet == item.child)
        .filter_map(|l| match l.kind {
            LabelKind::Hierarchical { shape } => {
                let bus = l
                    .bus
                    .clone()
                    .or_else(|| nets::bus::infer_bus_kind(&l.name, &project.harnesses));
                Some((l.name.clone(), shape, bus))
            }
            _ => None,
        })
        .collect();
    labels.sort_by(|a, b| a.0.cmp(&b.0));

    // Propagate bus types onto existing pins that match by name or bus base key.
    {
        let sym_mut = symbol_mut(project, symbol)?;
        for (name, shape, bus) in &labels {
            if let Some(bus_kind) = bus {
                let key = bus_kind.match_key();
                if let Some(pin) = sym_mut.pins.iter_mut().find(|p| {
                    p.name.eq_ignore_ascii_case(name)
                        || p.bus
                            .as_ref()
                            .is_some_and(|existing| existing.match_key() == key)
                }) {
                    pin.name = name.clone();
                    pin.shape = *shape;
                    pin.bus = Some(bus_kind.clone());
                }
            }
        }
    }

    for (name, shape, bus) in labels {
        let bus_already_synced = bus
            .as_ref()
            .is_some_and(|b| seen_bus_keys.contains(&b.match_key()));
        if !bus_already_synced && seen.insert(name.to_lowercase()) {
            if let Some(b) = &bus {
                seen_bus_keys.insert(b.match_key());
            }
            wanted.push((name, shape, bus));
        }
    }
    let mut offset = item
        .pins
        .iter()
        .filter(|p| p.side == SheetSide::Left)
        .map(|p| p.offset_nm.get())
        .fold(0, i64::max);
    let mut added = Vec::with_capacity(wanted.len());
    let too_many = || Error::Limit("The sheet symbol cannot grow to fit every pin.".into());
    for (name, shape, bus) in wanted {
        // Offsets stay within the symbol's 2 m side: no overflow.
        offset += PIN_PITCH_NM;
        let needed = offset + PIN_PITCH_NM;
        if needed > SYMBOL_SIZE_NM.1 {
            return Err(too_many());
        }
        let current = project
            .sheet_symbol(symbol)
            .map_or(0, |s| s.size.y_nm.get());
        if needed > current {
            symbol_mut(project, symbol)?.size.y_nm = Nm::new(needed)?;
        }
        let offset = Nm::new(offset)?;
        added.push(add_pin_with_bus(
            project,
            NewSheetPin {
                symbol,
                name,
                shape,
                side: SheetSide::Left,
                offset,
            },
            bus,
        )?);
    }
    Ok(added)
}

fn check_item(item: &SheetItem) -> Result<()> {
    match item {
        SheetItem::Text {
            text, height_nm, ..
        } => {
            if text.trim().is_empty()
                || text.len() > MAX_NOTE
                || text.chars().any(|c| c.is_control() && c != '\n')
            {
                return Err(invalid(
                    "Notes are 1–4096 bytes; only line breaks may be control characters.",
                ));
            }
            if !(NOTE_HEIGHT_NM.0..=NOTE_HEIGHT_NM.1).contains(&height_nm.get()) {
                return Err(invalid("Note text is 0.5–50 mm high."));
            }
        }
        SheetItem::Line { from, to } => {
            if from == to {
                return Err(invalid("A line needs two different points."));
            }
        }
        SheetItem::Rect { min, max } => {
            if min.x_nm == max.x_nm || min.y_nm == max.y_nm {
                return Err(invalid("A rectangle needs a width and a height."));
            }
        }
    }
    Ok(())
}

pub fn add_drawing(project: &mut Project, sheet: SheetId, item: SheetItem) -> Result<Id> {
    check_sheet(project, sheet)?;
    check_item(&item)?;
    let id = project.allocate()?;
    project.drawings.push(SheetDrawing { id, sheet, item });
    Ok(id)
}

/// Replace a drawing's item (move, resize or retext it).
pub fn edit_drawing(project: &mut Project, id: Id, item: SheetItem) -> Result<()> {
    check_item(&item)?;
    project
        .drawings
        .iter_mut()
        .find(|d| d.id == id)
        .ok_or_else(|| not_found("Unknown drawing."))?
        .item = item;
    Ok(())
}

pub fn remove_drawing(project: &mut Project, id: Id) -> Result<()> {
    if project.drawing(id).is_none() {
        return Err(not_found("Unknown drawing."));
    }
    project.drawings.retain(|d| d.id != id);
    Ok(())
}

/// Longest title-block field, in bytes.
pub const MAX_PROPERTY: usize = 256;

/// Maximum custom title-block properties on one board.
pub const MAX_CUSTOM_PROPERTIES: usize = 64;

/// Validate title-block fields (shared by mutation and document validation).
pub fn check_properties(properties: &ProjectProperties) -> Result<()> {
    for field in [
        &properties.title,
        &properties.revision,
        &properties.date,
        &properties.author,
        &properties.company,
    ] {
        if field.len() > MAX_PROPERTY || field.chars().any(char::is_control) {
            return Err(invalid(
                "Title-block fields are at most 256 bytes without control characters.",
            ));
        }
    }
    if properties.custom.len() > MAX_CUSTOM_PROPERTIES {
        return Err(invalid(
            "Title-block custom properties may hold at most 64 entries.",
        ));
    }
    for (k, v) in &properties.custom {
        if k.trim().is_empty()
            || k.len() > MAX_PROPERTY
            || k.chars().any(char::is_control)
            || v.len() > MAX_PROPERTY
            || v.chars().any(char::is_control)
        {
            return Err(invalid(
                "Title-block custom keys must be non-empty and keys/values at most 256 bytes without control characters.",
            ));
        }
    }
    Ok(())
}

pub fn set_properties(project: &mut Project, properties: ProjectProperties) -> Result<()> {
    check_properties(&properties)?;
    project.properties = properties;
    Ok(())
}

/// Name the project: trimmed, not empty, at most [`MAX_PROPERTY`] bytes (the
/// bound a saved project is validated against), without control characters.
pub fn rename_project(project: &mut Project, name: &str) -> Result<()> {
    let name = name.trim();
    if name.is_empty() || name.len() > MAX_PROPERTY || name.chars().any(char::is_control) {
        return Err(invalid(
            "project.name: a project name is 1 to 256 bytes without control characters.",
        ));
    }
    name.clone_into(&mut project.name);
    Ok(())
}

/// Move a unit to another sheet. Refused while wires touch its terminals,
/// because a wire cannot cross sheets: connect across sheets with labels.
pub fn move_unit_to_sheet(
    project: &mut Project,
    occurrence: Id,
    sheet: SheetId,
    position: PointNm,
) -> Result<()> {
    check_sheet(project, sheet)?;
    let item = project
        .occurrence(occurrence)
        .cloned()
        .ok_or_else(|| not_found("Unknown symbol occurrence."))?;
    if !super::unit_wires(project, &item)?.is_empty() {
        return Err(conflict(
            "This unit is wired. Disconnect it first, then join the sheets with labels.",
        ));
    }
    let o = project
        .occurrences
        .iter_mut()
        .find(|o| o.id == occurrence)
        .ok_or_else(|| not_found("Unknown symbol occurrence."))?;
    o.sheet = sheet;
    o.position = position;
    Ok(())
}

/// Sheets, sheet symbols, pins, labels and drawings: references,
/// unique names and an acyclic hierarchy with validated occurrence bindings.
pub(super) fn validate(project: &Project) -> Result<()> {
    let sheets = &project.sheets;
    if sheets.list.is_empty() {
        return Err(invalid("A schematic has at least one sheet."));
    }
    let mut ids = BTreeSet::new();
    let mut names = BTreeSet::new();
    for sheet in &sheets.list {
        if sheet.id.0 == 0 || sheet.id.0 >= sheets.next || !ids.insert(sheet.id) {
            return Err(invalid("Sheet identities must be allocated and unique."));
        }
        if !printable(&sheet.name)
            || sheet.name.len() > MAX_SHEET_NAME
            || !names.insert(sheet.name.trim().to_lowercase())
        {
            return Err(invalid("Sheet names must be valid and unique."));
        }
    }
    let known = |s: SheetId| ids.contains(&s);
    if !project.occurrences.iter().all(|o| known(o.sheet))
        || !project.junctions.iter().all(|j| known(j.sheet))
        || !project.labels.iter().all(|l| known(l.sheet))
        || !project.drawings.iter().all(|d| known(d.sheet))
    {
        return Err(invalid("An object is on a missing sheet."));
    }
    for label in &project.labels {
        if !crate::nets::name_valid(&label.name) {
            return Err(invalid("A label has an invalid name."));
        }
    }
    for drawing in &project.drawings {
        check_item(&drawing.item)?;
    }

    for symbol in &project.sheet_symbols {
        if !known(symbol.sheet) || !known(symbol.child) {
            return Err(invalid("A sheet symbol references a missing sheet."));
        }
        if !sheets.definitions.contains(&symbol.child) {
            return Err(invalid("A sheet symbol must reference a child definition."));
        }
        if let Some(name) = &symbol.name {
            check_channel_name(name)?;
        }
        check_size(symbol.size)?;
        check_pins_fit(symbol)?;
        let mut pin_names = BTreeSet::new();
        for pin in &symbol.pins {
            if !crate::nets::name_valid(&pin.name) || !pin_names.insert(pin.name.to_lowercase()) {
                return Err(invalid(
                    "Sheet pin names must be valid and unique per symbol.",
                ));
            }
        }
    }
    super::hierarchy::validate(project)
}
