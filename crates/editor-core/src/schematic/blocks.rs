//! Schematic-side block operations (`block.instance_schematic`).
//!
//! Duplicates a block's schematic symbols, strictly internal wires, internal
//! junctions, and internal local labels onto a target sheet shifted by
//! `offset_nm` (renaming conflicting local labels cleanly and omitting wires
//! that leave the block), then creates a new linked [`Block`] with
//! `template: Some(BlockTemplateLink { template_block, auto_sync: true })`
//! and matching `slot_bindings` in one undo step.
use super::{Result, invalid, labels, wiring};
use crate::diagnostics::Error;
use crate::ids::{
    ComponentRef, DefinitionId, DefinitionKind, DefinitionRef, Endpoint, Id, PartRef, Revision,
    SheetId, SourceLineageId,
};
use crate::instances::{self, NewInstance};
use crate::library::bundle::Link;
use crate::library::import;
use crate::model::block::{Block, BlockTemplateLink, SheetBlockRegion};
use crate::model::{
    ComponentInstance, Corner, Junction, LabelKind, LabelRef, PhysicalChoice, Project,
    SymbolOccurrence, Wire, WireEnd,
};
use crate::units::PointNm;
use std::collections::{BTreeMap, BTreeSet};

fn shifted_point(p: PointNm, offset: PointNm) -> Result<PointNm> {
    let off = |_| invalid(super::POINT_RANGE);
    Ok(PointNm::new(
        p.x_nm.checked_add(offset.x_nm).map_err(off)?,
        p.y_nm.checked_add(offset.y_nm).map_err(off)?,
    ))
}

fn orient(project: &mut Project, occurrence: Id, like: &SymbolOccurrence) {
    if let Some(o) = project.occurrences.iter_mut().find(|o| o.id == occurrence) {
        o.rotation = like.rotation;
        o.mirror = like.mirror;
    }
}

/// Choose a unique local label name on `sheet` (avoiding collision with any
/// existing label on `sheet` and any already-chosen renamed label in this call).
fn unique_local_label_name(
    existing_on_sheet: &BTreeSet<String>,
    assigned: &BTreeSet<String>,
    original: &str,
) -> String {
    let base = original.trim();
    let lower = base.to_lowercase();
    if !existing_on_sheet.contains(&lower) && !assigned.contains(&lower) {
        return base.to_owned();
    }
    for n in 2..=10_000 {
        let cand = format!("{base}_{n}");
        let cand_lower = cand.to_lowercase();
        if !existing_on_sheet.contains(&cand_lower) && !assigned.contains(&cand_lower) {
            return cand;
        }
    }
    format!("{base}_copy")
}

/// `block.instance_schematic`: duplicate `source_block`'s schematic symbols,
/// internal wires, and internal local labels onto `sheet` shifted by
/// `offset_nm`, creating a new linked `Block` with `auto_sync: true`.
pub fn instance_schematic(
    project: &mut Project,
    source_block: Id,
    sheet: SheetId,
    offset_nm: PointNm,
    name: Option<&str>,
) -> Result<Id> {
    let source = instances::blocks::find(project, source_block)?.clone();
    labels::check_sheet(project, sheet)?;

    let new_block_name = match name {
        Some(n) => instances::blocks::named(project, n, None)?,
        None => instances::blocks::free_instance_name(project, &source.name),
    };

    let source_members: BTreeSet<Id> = source.members.iter().copied().collect();

    // Determine the primary source sheet of `source_block`.
    let source_sheet = source
        .sheet_region
        .as_ref()
        .map(|r| r.sheet)
        .or_else(|| {
            source
                .members
                .iter()
                .find_map(|&m| project.occurrences_of(m).next().map(|o| o.sheet))
        })
        .unwrap_or(sheet);

    // Compute nets whose terminals ALL belong to `source_block`.
    let internal_nets: BTreeSet<Id> = project
        .nets
        .iter()
        .filter(|n| {
            !n.terminals.is_empty()
                && n.terminals
                    .iter()
                    .all(|ep| source_members.contains(&ep.instance))
        })
        .map(|n| n.id)
        .collect();

    // Snapshot source instances, occurrences, labels, junctions, and wires
    // before mutating `project`.
    let mut source_instances: Vec<(ComponentInstance, Vec<SymbolOccurrence>)> = Vec::new();
    for &src_id in &source.members {
        let inst = project
            .instance(src_id)
            .ok_or_else(|| invalid("A block member is missing from the project."))?
            .clone();
        let mut occs: Vec<SymbolOccurrence> = project
            .occurrences_of(src_id)
            .filter(|o| o.sheet == source_sheet)
            .cloned()
            .collect();
        if occs.is_empty() {
            occs = project.occurrences_of(src_id).cloned().collect();
        }
        source_instances.push((inst, occs));
    }

    // Identify local labels on `source_sheet` that belong strictly to internal
    // nets of `source_block` (or are directly wired only to `source_members`).
    let mut labels_wired_to_member: BTreeSet<Id> = BTreeSet::new();
    let mut labels_wired_to_external: BTreeSet<Id> = BTreeSet::new();
    for w in project.wires.iter().filter(|w| w.sheet == source_sheet) {
        let check_pair =
            |a: WireEnd, b: WireEnd, to_mem: &mut BTreeSet<Id>, to_ext: &mut BTreeSet<Id>| {
                if let WireEnd::Label(LabelRef { label }) = a {
                    match b {
                        WireEnd::Terminal(ep) if source_members.contains(&ep.instance) => {
                            to_mem.insert(label);
                        }
                        WireEnd::Terminal(_) | WireEnd::SheetPin(_) => {
                            to_ext.insert(label);
                        }
                        _ => {}
                    }
                }
            };
        check_pair(
            w.from,
            w.to,
            &mut labels_wired_to_member,
            &mut labels_wired_to_external,
        );
        check_pair(
            w.to,
            w.from,
            &mut labels_wired_to_member,
            &mut labels_wired_to_external,
        );
    }

    // Also identify which nets each label sits on via `wiring::wire_net` and
    // matching local label names on `source_sheet`. Never duplicate labels
    // whose net connects to external terminals (e.g. GND / +3V3 / VBUS), or
    // instancing onto a routed board would alter routed external copper.
    let internal_net_names: BTreeSet<String> = project
        .nets
        .iter()
        .filter(|n| internal_nets.contains(&n.id))
        .map(|n| n.name.to_lowercase())
        .collect();
    let external_net_names: BTreeSet<String> = project
        .nets
        .iter()
        .filter(|n| {
            n.terminals
                .iter()
                .any(|ep| !source_members.contains(&ep.instance))
        })
        .map(|n| n.name.to_lowercase())
        .collect();

    let mut internal_label_ids: BTreeSet<Id> = BTreeSet::new();
    let mut internal_labels = Vec::new();
    for lbl in project.labels.iter().filter(|l| l.sheet == source_sheet) {
        if lbl.kind != LabelKind::Local {
            continue;
        }
        if labels_wired_to_external.contains(&lbl.id) {
            continue;
        }
        let lower = lbl.name.to_lowercase();
        if external_net_names.contains(&lower) {
            continue;
        }
        let on_internal_net = internal_net_names.contains(&lower);
        let directly_internal = labels_wired_to_member.contains(&lbl.id);
        if on_internal_net || directly_internal {
            internal_label_ids.insert(lbl.id);
            let mut copied = lbl.clone();
            copied.position = super::sheet_point(labels::anchor(project, lbl))?;
            copied.rotation = labels::current_rotation(project, lbl.id)?;
            internal_labels.push(copied);
        }
    }

    // Classify junctions on `source_sheet`: a junction is external if any wire
    // path through junctions reaches an external terminal, non-internal label,
    // sheet pin, or free end.
    let sheet_wires: Vec<_> = project
        .wires
        .iter()
        .filter(|w| w.sheet == source_sheet)
        .cloned()
        .collect();

    let end_is_external = |end: WireEnd| -> bool {
        match end {
            WireEnd::Terminal(ep) => !source_members.contains(&ep.instance),
            WireEnd::Label(LabelRef { label }) => !internal_label_ids.contains(&label),
            WireEnd::Junction(_) => false,
            WireEnd::SheetPin(_) | WireEnd::Free(_) => true,
        }
    };

    let mut external_junctions: BTreeSet<Id> = BTreeSet::new();
    for w in &sheet_wires {
        if let WireEnd::Junction(j) = w.from
            && end_is_external(w.to)
        {
            external_junctions.insert(j.junction);
        }
        if let WireEnd::Junction(j) = w.to
            && end_is_external(w.from)
        {
            external_junctions.insert(j.junction);
        }
    }
    loop {
        let before = external_junctions.len();
        for w in &sheet_wires {
            if let (WireEnd::Junction(a), WireEnd::Junction(b)) = (w.from, w.to) {
                if external_junctions.contains(&a.junction) {
                    external_junctions.insert(b.junction);
                }
                if external_junctions.contains(&b.junction) {
                    external_junctions.insert(a.junction);
                }
            }
        }
        if external_junctions.len() == before {
            break;
        }
    }

    let end_is_internal = |end: WireEnd| -> bool {
        match end {
            WireEnd::Terminal(ep) => source_members.contains(&ep.instance),
            WireEnd::Label(LabelRef { label }) => internal_label_ids.contains(&label),
            WireEnd::Junction(j) => !external_junctions.contains(&j.junction),
            WireEnd::SheetPin(_) | WireEnd::Free(_) => false,
        }
    };

    let internal_wires: Vec<_> = sheet_wires
        .into_iter()
        .filter(|w| end_is_internal(w.from) && end_is_internal(w.to))
        .collect();

    let mut used_internal_junctions: BTreeSet<Id> = BTreeSet::new();
    for w in &internal_wires {
        if let WireEnd::Junction(j) = w.from {
            used_internal_junctions.insert(j.junction);
        }
        if let WireEnd::Junction(j) = w.to {
            used_internal_junctions.insert(j.junction);
        }
    }
    let internal_junctions: Vec<Junction> = project
        .junctions
        .iter()
        .filter(|j| j.sheet == source_sheet && used_internal_junctions.contains(&j.id))
        .cloned()
        .collect();

    // Existing label names on destination `sheet` for conflict-free renaming.
    let existing_label_names: BTreeSet<String> = project
        .labels
        .iter()
        .filter(|l| l.sheet == sheet)
        .map(|l| l.name.to_lowercase())
        .collect();

    // 1. Duplicate every member symbol onto `sheet` shifted by `offset_nm`.
    let mut member_map: BTreeMap<Id, Id> = BTreeMap::new();
    let mut copied_anchors = Vec::new();
    for (mut src_inst, occs) in source_instances {
        let src_id = src_inst.id;
        for (&group, usage) in &mut src_inst.ties {
            for (end, anchor) in std::mem::take(&mut usage.anchors) {
                copied_anchors.push((src_id, group, end, anchor));
            }
        }
        let new_id = if let Some((first, rest)) = occs.split_first() {
            let (id, occ_id) = instances::place(
                project,
                NewInstance {
                    component: src_inst.component,
                    designator: None,
                    properties: Vec::new(),
                    representation: Some(src_inst.representation),
                    unit: Some(first.unit),
                    position: Some(shifted_point(first.position, offset_nm)?),
                    physical: src_inst.physical,
                    sheet: Some(sheet),
                },
            )?;
            orient(project, occ_id, first);
            for unit in rest {
                let added = instances::add_occurrence(
                    project,
                    id,
                    unit.unit,
                    shifted_point(unit.position, offset_nm)?,
                    sheet,
                )?;
                orient(project, added, unit);
            }
            let instance = instances::instance_mut(project, id)?;
            let designator = std::mem::take(&mut instance.designator);
            *instance = ComponentInstance {
                board_only: false,
                ..src_inst.duplicate(id, designator)
            };
            instances::check_instance(project, id)?;
            id
        } else {
            // Board-only or off-sheet member with no schematic occurrences.
            let prefix = project
                .library
                .component(src_inst.component)
                .map(|c| c.definition.designator_prefix.clone())
                .unwrap_or_else(|| "U".to_owned());
            let designator = instances::next_designator(project, &prefix)?;
            let id = project.allocate()?;
            project.instances.push(src_inst.duplicate(id, designator));
            instances::check_instance(project, id)?;
            id
        };
        member_map.insert(src_id, new_id);
    }

    // Restore internal tie anchors remapped through `member_map`.
    let mut anchored = BTreeSet::new();
    for (src_owner, group, end, anchor) in copied_anchors {
        let (Some(&new_owner), Some(&new_target)) =
            (member_map.get(&src_owner), member_map.get(&anchor.instance))
        else {
            continue;
        };
        if let Some(usage) = instances::instance_mut(project, new_owner)?
            .ties
            .get_mut(&group)
        {
            usage.anchors.insert(
                end,
                crate::library::tie::Anchor {
                    instance: new_target,
                    ..anchor
                },
            );
            anchored.insert(new_owner);
        }
    }
    for owner in anchored {
        instances::check_instance(project, owner)?;
    }

    // 2. Duplicate internal local labels onto `sheet`, renaming conflicts consistently.
    let mut label_name_map: BTreeMap<String, String> = BTreeMap::new();
    let mut assigned_lower: BTreeSet<String> = BTreeSet::new();
    let mut new_labels: BTreeMap<Id, Id> = BTreeMap::new();
    for lbl in internal_labels {
        let key = lbl.name.to_lowercase();
        let target_name = if let Some(existing) = label_name_map.get(&key) {
            existing.clone()
        } else {
            let fresh = unique_local_label_name(&existing_label_names, &assigned_lower, &lbl.name);
            assigned_lower.insert(fresh.to_lowercase());
            label_name_map.insert(key, fresh.clone());
            fresh
        };
        let new_lbl_id = labels::place(
            project,
            labels::NewLabel {
                sheet,
                name: target_name,
                kind: lbl.kind,
                position: shifted_point(lbl.position, offset_nm)?,
                rotation: lbl.rotation,
                attach: None,
            },
        )?;
        if !lbl.manual
            && let Some(placed) = project.labels.iter_mut().find(|l| l.id == new_lbl_id)
        {
            placed.manual = false;
        }
        new_labels.insert(lbl.id, new_lbl_id);
    }

    // 3. Duplicate internal junctions onto `sheet` shifted by `offset_nm`.
    let mut new_junctions: BTreeMap<Id, Id> = BTreeMap::new();
    for j in internal_junctions {
        let jid = project.allocate()?;
        project.junctions.push(Junction {
            id: jid,
            sheet,
            position: shifted_point(j.position, offset_nm)?,
            placed: j.placed,
        });
        new_junctions.insert(j.id, jid);
    }

    // 4. Duplicate strictly internal wires onto `sheet` shifted by `offset_nm`.
    let remap_end = |end: WireEnd| -> Result<WireEnd> {
        match end {
            WireEnd::Terminal(ep) => {
                let &instance = member_map
                    .get(&ep.instance)
                    .ok_or_else(|| invalid("Internal wire references unmapped member."))?;
                Ok(WireEnd::Terminal(Endpoint {
                    instance,
                    terminal: ep.terminal,
                }))
            }
            WireEnd::Label(LabelRef { label }) => {
                let &id = new_labels
                    .get(&label)
                    .ok_or_else(|| invalid("Internal wire references unmapped label."))?;
                Ok(WireEnd::label(id))
            }
            WireEnd::Junction(j) => {
                let &id = new_junctions
                    .get(&j.junction)
                    .ok_or_else(|| invalid("Internal wire references unmapped junction."))?;
                Ok(WireEnd::junction(id))
            }
            WireEnd::SheetPin(_) | WireEnd::Free(_) => {
                Err(invalid("Unexpected external wire end in internal wire."))
            }
        }
    };
    for w in internal_wires {
        let from = remap_end(w.from)?;
        let to = remap_end(w.to)?;
        let corners: Vec<Corner> = w
            .corners
            .iter()
            .map(|c| {
                Ok(Corner {
                    at: shifted_point(c.at, offset_nm)?,
                    ..*c
                })
            })
            .collect::<Result<_>>()?;
        super::draw_wire(project, Some(sheet), from.into(), corners, to.into())?;
    }

    // Normalize wire topology on the target sheet.
    let _ = wiring::tidy(project);

    // 5. Translate optional `sheet_region` onto `sheet`.
    let new_sheet_region = match source.sheet_region {
        Some(r) => {
            let outline = r
                .outline
                .iter()
                .map(|&p| shifted_point(p, offset_nm))
                .collect::<Result<Vec<_>>>()?;
            Some(SheetBlockRegion { sheet, outline })
        }
        None => None,
    };

    // 6. Ensure every source member has a canonical slot binding so the template
    //    and its linked instance share identical semantic slot names without
    //    opaque member_map tables.
    let mut source_slots = source.slot_bindings.clone();
    let mut used_slots: BTreeSet<String> = source_slots.keys().cloned().collect();
    let mut bound_src_ids: BTreeSet<Id> = source_slots.values().copied().collect();
    for &src_id in &source.members {
        if !bound_src_ids.contains(&src_id) {
            let slot = instances::blocks::allocate_slot_name(project, src_id, &mut used_slots);
            source_slots.insert(slot, src_id);
            bound_src_ids.insert(src_id);
        }
    }
    let mut new_slot_bindings: BTreeMap<String, Id> = BTreeMap::new();
    for (slot, &src_id) in &source_slots {
        if let Some(&new_id) = member_map.get(&src_id) {
            new_slot_bindings.insert(slot.clone(), new_id);
        }
    }
    if let Ok(src_blk) = instances::blocks::edit(project, source_block) {
        src_blk.slot_bindings = source_slots;
    }

    // 7. Create the linked Block with `auto_sync: true`.
    let new_block_id = project.allocate()?;
    let mut new_members: Vec<Id> = member_map.values().copied().collect();
    new_members.sort_unstable();
    project.blocks.push(Block {
        id: new_block_id,
        name: new_block_name,
        members: new_members,
        locked: false,
        sheet_region: new_sheet_region,
        outline: Vec::new(),
        template: Some(BlockTemplateLink {
            template_block: source_block,
            auto_sync: true,
        }),
        blueprint: None,
        slot_bindings: new_slot_bindings,
        param_values: source.param_values.clone(),
    });

    Ok(new_block_id)
}

pub use crate::model::block::LibraryBlockSnapshot;

/// Extract a self-contained [`LibraryBlockSnapshot`] from `source`.
///
/// When `block_selector` is `Some`, selects by case-insensitive block name (or
/// numeric block ID); when `None`, selects the sole block or the first block
/// carrying a [`BlockBlueprint`](crate::model::block::BlockBlueprint), falling back to the first block in `source`.
pub fn extract_library_block(
    source: &Project,
    source_name: &str,
    block_selector: Option<&str>,
) -> Result<LibraryBlockSnapshot> {
    if source.blocks.is_empty() {
        return Err(Error::NotFound(format!(
            "‘{source_name}’ holds no blocks to instantiate."
        )));
    }
    let block = match block_selector.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sel) => {
            let numeric = sel.parse::<Id>().ok();
            source
                .blocks
                .iter()
                .find(|b| b.name.eq_ignore_ascii_case(sel) || numeric == Some(b.id))
                .ok_or_else(|| {
                    let available: Vec<&str> =
                        source.blocks.iter().map(|b| b.name.as_str()).collect();
                    Error::NotFound(format!(
                        "‘{source_name}’ holds no block ‘{sel}’. Available: {}",
                        available.join(", ")
                    ))
                })?
        }
        None => {
            if source.blocks.len() == 1 {
                &source.blocks[0]
            } else {
                source
                    .blocks
                    .iter()
                    .find(|b| b.blueprint.is_some())
                    .unwrap_or(&source.blocks[0])
            }
        }
    }
    .clone();

    let source_members: BTreeSet<Id> = block.members.iter().copied().collect();
    if source_members.is_empty() {
        return Err(invalid("Library block has no members."));
    }

    let source_sheet = block
        .sheet_region
        .as_ref()
        .map(|r| r.sheet)
        .or_else(|| {
            block
                .members
                .iter()
                .find_map(|&m| source.occurrences_of(m).next().map(|o| o.sheet))
        })
        .unwrap_or(SheetId::FIRST);

    let mut instances = Vec::with_capacity(block.members.len());
    let mut occurrences = Vec::new();
    let mut roots: BTreeSet<DefinitionRef> = BTreeSet::new();
    for &src_id in &block.members {
        let inst = source
            .instance(src_id)
            .ok_or_else(|| invalid("A library block member is missing from its source project."))?
            .clone();
        roots.insert(DefinitionRef {
            kind: DefinitionKind::Component,
            id: inst.component.id,
            revision: inst.component.revision,
        });
        if let Some(part) = inst.part {
            roots.insert(DefinitionRef {
                kind: DefinitionKind::Part,
                id: part.id,
                revision: part.revision,
            });
        }
        let mut occs: Vec<SymbolOccurrence> = source
            .occurrences_of(src_id)
            .filter(|o| o.sheet == source_sheet)
            .cloned()
            .collect();
        if occs.is_empty() {
            occs = source.occurrences_of(src_id).cloned().collect();
        }
        occurrences.extend(occs);
        instances.push(inst);
    }

    // Build deterministic bundles and source DefinitionId -> SourceLineageId links.
    let mut bundles = Vec::with_capacity(roots.len());
    let mut lineage_map: BTreeMap<DefinitionId, SourceLineageId> = BTreeMap::new();
    for root in roots {
        let members = crate::library::bundle::closure(&source.library, root)?;
        for m in &members {
            if let std::collections::btree_map::Entry::Vacant(slot) = lineage_map.entry(m.id) {
                slot.insert(import::project_lineage_id(&source.library, m.kind, m.id)?);
            }
        }
        bundles.push(import::project_bundle(&source.library, root, source_name)?);
    }
    let lineages: Vec<Link> = lineage_map
        .into_iter()
        .map(|(local, lineage)| Link { local, lineage })
        .collect();

    // Extract strictly internal labels, junctions, and wires (same rules as instance_schematic).
    let internal_nets: BTreeSet<Id> = source
        .nets
        .iter()
        .filter(|n| {
            !n.terminals.is_empty()
                && n.terminals
                    .iter()
                    .all(|ep| source_members.contains(&ep.instance))
        })
        .map(|n| n.id)
        .collect();

    let mut labels_wired_to_member: BTreeSet<Id> = BTreeSet::new();
    let mut labels_wired_to_external: BTreeSet<Id> = BTreeSet::new();
    for w in source.wires.iter().filter(|w| w.sheet == source_sheet) {
        let check_pair =
            |a: WireEnd, b: WireEnd, to_mem: &mut BTreeSet<Id>, to_ext: &mut BTreeSet<Id>| {
                if let WireEnd::Label(LabelRef { label }) = a {
                    match b {
                        WireEnd::Terminal(ep) if source_members.contains(&ep.instance) => {
                            to_mem.insert(label);
                        }
                        WireEnd::Terminal(_) | WireEnd::SheetPin(_) => {
                            to_ext.insert(label);
                        }
                        _ => {}
                    }
                }
            };
        check_pair(
            w.from,
            w.to,
            &mut labels_wired_to_member,
            &mut labels_wired_to_external,
        );
        check_pair(
            w.to,
            w.from,
            &mut labels_wired_to_member,
            &mut labels_wired_to_external,
        );
    }

    let internal_net_names: BTreeSet<String> = source
        .nets
        .iter()
        .filter(|n| internal_nets.contains(&n.id))
        .map(|n| n.name.to_lowercase())
        .collect();
    let external_net_names: BTreeSet<String> = source
        .nets
        .iter()
        .filter(|n| {
            n.terminals
                .iter()
                .any(|ep| !source_members.contains(&ep.instance))
        })
        .map(|n| n.name.to_lowercase())
        .collect();

    let mut internal_label_ids: BTreeSet<Id> = BTreeSet::new();
    let mut internal_labels = Vec::new();
    for lbl in source.labels.iter().filter(|l| l.sheet == source_sheet) {
        if lbl.kind != LabelKind::Local || labels_wired_to_external.contains(&lbl.id) {
            continue;
        }
        let lower = lbl.name.to_lowercase();
        if external_net_names.contains(&lower) {
            continue;
        }
        if internal_net_names.contains(&lower) || labels_wired_to_member.contains(&lbl.id) {
            internal_label_ids.insert(lbl.id);
            let mut copied = lbl.clone();
            copied.position = super::sheet_point(labels::anchor(source, lbl))?;
            copied.rotation = labels::current_rotation(source, lbl.id)?;
            internal_labels.push(copied);
        }
    }

    let sheet_wires: Vec<Wire> = source
        .wires
        .iter()
        .filter(|w| w.sheet == source_sheet)
        .cloned()
        .collect();

    let end_is_external = |end: WireEnd| -> bool {
        match end {
            WireEnd::Terminal(ep) => !source_members.contains(&ep.instance),
            WireEnd::Label(LabelRef { label }) => !internal_label_ids.contains(&label),
            WireEnd::Junction(_) => false,
            WireEnd::SheetPin(_) | WireEnd::Free(_) => true,
        }
    };

    let mut external_junctions: BTreeSet<Id> = BTreeSet::new();
    for w in &sheet_wires {
        if let WireEnd::Junction(j) = w.from
            && end_is_external(w.to)
        {
            external_junctions.insert(j.junction);
        }
        if let WireEnd::Junction(j) = w.to
            && end_is_external(w.from)
        {
            external_junctions.insert(j.junction);
        }
    }
    loop {
        let before = external_junctions.len();
        for w in &sheet_wires {
            if let (WireEnd::Junction(a), WireEnd::Junction(b)) = (w.from, w.to) {
                if external_junctions.contains(&a.junction) {
                    external_junctions.insert(b.junction);
                }
                if external_junctions.contains(&b.junction) {
                    external_junctions.insert(a.junction);
                }
            }
        }
        if external_junctions.len() == before {
            break;
        }
    }

    let end_is_internal = |end: WireEnd| -> bool {
        match end {
            WireEnd::Terminal(ep) => source_members.contains(&ep.instance),
            WireEnd::Label(LabelRef { label }) => internal_label_ids.contains(&label),
            WireEnd::Junction(j) => !external_junctions.contains(&j.junction),
            WireEnd::SheetPin(_) | WireEnd::Free(_) => false,
        }
    };

    let internal_wires: Vec<Wire> = sheet_wires
        .into_iter()
        .filter(|w| end_is_internal(w.from) && end_is_internal(w.to))
        .collect();

    let mut used_internal_junctions: BTreeSet<Id> = BTreeSet::new();
    for w in &internal_wires {
        if let WireEnd::Junction(j) = w.from {
            used_internal_junctions.insert(j.junction);
        }
        if let WireEnd::Junction(j) = w.to {
            used_internal_junctions.insert(j.junction);
        }
    }
    let internal_junctions: Vec<Junction> = source
        .junctions
        .iter()
        .filter(|j| j.sheet == source_sheet && used_internal_junctions.contains(&j.id))
        .cloned()
        .collect();

    Ok(LibraryBlockSnapshot {
        bundles,
        lineages,
        block,
        instances,
        occurrences,
        wires: internal_wires,
        labels: internal_labels,
        junctions: internal_junctions,
    })
}

/// Remap a snapshot block's slot bindings onto the freshly instantiated
/// members. The [`BlockBlueprint`](crate::model::block::BlockBlueprint) itself is slot-keyed and carries no
/// instance ids, so it is copied verbatim; only `slot_bindings` (slot name ->
/// member instance) needs translating. A binding whose source member was not
/// instantiated is dropped rather than left pointing at a foreign instance.
fn remap_slot_bindings(
    bindings: &BTreeMap<String, Id>,
    member_map: &BTreeMap<Id, Id>,
) -> BTreeMap<String, Id> {
    bindings
        .iter()
        .filter_map(|(slot, src)| member_map.get(src).map(|&id| (slot.clone(), id)))
        .collect()
}

/// `block.instantiate_snapshot` / `block.instantiate_from_library`: import a
/// [`LibraryBlockSnapshot`]'s member definitions, place fresh de-duplicated
/// component instances and strictly internal schematic wiring onto `sheet`
/// shifted by `offset_nm`, preserve its `SheetBlockRegion`, PCB `outline`
/// (optionally shifted by `board_offset_nm`), slot-keyed [`BlockBlueprint`](crate::model::block::BlockBlueprint)
/// and `param_values`, with `slot_bindings` remapped onto the new members.
pub fn instantiate_from_library(
    project: &mut Project,
    snapshot: &LibraryBlockSnapshot,
    sheet: SheetId,
    offset_nm: PointNm,
    board_offset_nm: Option<PointNm>,
    name: Option<&str>,
) -> Result<Id> {
    labels::check_sheet(project, sheet)?;
    if snapshot.block.members.is_empty() || snapshot.instances.is_empty() {
        return Err(invalid("Library block snapshot contains no members."));
    }

    let new_block_name = match name {
        Some(n) => instances::blocks::named(project, n, None)?,
        None => {
            if instances::blocks::named(project, &snapshot.block.name, None).is_ok() {
                snapshot.block.name.trim().to_owned()
            } else {
                instances::blocks::free_instance_name(project, &snapshot.block.name)
            }
        }
    };

    // 1. Import all definition bundles into `project.library` and build source -> target maps.
    let src_to_source_lineage: BTreeMap<DefinitionId, SourceLineageId> = snapshot
        .lineages
        .iter()
        .map(|l| (l.local, l.lineage))
        .collect();
    let mut rev_map: BTreeMap<(SourceLineageId, Revision), DefinitionRef> = BTreeMap::new();
    let mut lineage_map: BTreeMap<SourceLineageId, DefinitionId> = BTreeMap::new();
    {
        let mut library = std::mem::take(&mut project.library);
        let mut allocate = || project.allocate().map(DefinitionId);
        let mut import_res = Ok(());
        for bundle in &snapshot.bundles {
            match import::import(&mut library, bundle, &mut allocate) {
                Ok(report) => {
                    for imported in report.revisions {
                        rev_map.insert(
                            (
                                imported.record.origin.lineage,
                                imported.record.origin.revision,
                            ),
                            imported.record.local,
                        );
                        lineage_map
                            .insert(imported.record.origin.lineage, imported.record.local.id);
                    }
                }
                Err(err) => {
                    import_res = Err(err);
                    break;
                }
            }
        }
        project.library = library;
        import_res?;
    }

    let remap_lineage = |src_id: DefinitionId| -> Result<DefinitionId> {
        let sl = src_to_source_lineage.get(&src_id).ok_or_else(|| {
            Error::Invalid(format!(
                "Library block definition {} is missing from snapshot lineages.",
                src_id
            ))
        })?;
        lineage_map.get(sl).copied().ok_or_else(|| {
            Error::Invalid(format!("Library block lineage {} was not imported.", sl))
        })
    };
    let remap_rev = |src_id: DefinitionId, src_rev: Revision| -> Result<DefinitionRef> {
        let sl = src_to_source_lineage.get(&src_id).ok_or_else(|| {
            Error::Invalid(format!(
                "Library block definition {} is missing from snapshot lineages.",
                src_id
            ))
        })?;
        rev_map.get(&(*sl, src_rev)).copied().ok_or_else(|| {
            Error::Invalid(format!(
                "Library block revision {} {} was not imported.",
                sl, src_rev
            ))
        })
    };

    // Index occurrences by source instance id.
    let mut occs_by_instance: BTreeMap<Id, Vec<&SymbolOccurrence>> = BTreeMap::new();
    for occ in &snapshot.occurrences {
        occs_by_instance.entry(occ.instance).or_default().push(occ);
    }

    // 2. Place every member with fresh refdes and remapped definitions.
    let mut member_map: BTreeMap<Id, Id> = BTreeMap::new();
    let mut copied_anchors = Vec::new();
    for src in &snapshot.instances {
        let mut remapped = src.clone();
        let src_id = remapped.id;
        for (&group, usage) in &mut remapped.ties {
            for (end, anchor) in std::mem::take(&mut usage.anchors) {
                copied_anchors.push((src_id, group, end, anchor));
            }
        }
        let comp_ref = remap_rev(remapped.component.id, remapped.component.revision)?;
        remapped.component = ComponentRef::new(comp_ref.id, comp_ref.revision);
        remapped.representation = remap_lineage(remapped.representation)?;
        if let Some(phys) = remapped.physical {
            remapped.physical = Some(PhysicalChoice {
                binding: remap_lineage(phys.binding)?,
                footprint: remap_lineage(phys.footprint)?,
            });
        }
        if let Some(part) = remapped.part {
            let p_ref = remap_rev(part.id, part.revision)?;
            remapped.part = Some(PartRef::new(p_ref.id, p_ref.revision));
        }
        let mut remapped_props = BTreeMap::new();
        for (field_id, val) in std::mem::take(&mut remapped.properties) {
            remapped_props.insert(remap_lineage(field_id)?, val);
        }
        remapped.properties = remapped_props;

        let occs = occs_by_instance
            .get(&src_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let new_id = if let Some((first, rest)) = occs.split_first() {
            let (id, occ_id) = instances::place(
                project,
                NewInstance {
                    component: remapped.component,
                    designator: None,
                    properties: Vec::new(),
                    representation: Some(remapped.representation),
                    unit: Some(first.unit),
                    position: Some(shifted_point(first.position, offset_nm)?),
                    physical: remapped.physical,
                    sheet: Some(sheet),
                },
            )?;
            orient(project, occ_id, first);
            for unit in rest {
                let added = instances::add_occurrence(
                    project,
                    id,
                    unit.unit,
                    shifted_point(unit.position, offset_nm)?,
                    sheet,
                )?;
                orient(project, added, unit);
            }
            let instance = instances::instance_mut(project, id)?;
            let designator = std::mem::take(&mut instance.designator);
            *instance = ComponentInstance {
                board_only: false,
                ..remapped.duplicate(id, designator)
            };
            instances::check_instance(project, id)?;
            id
        } else {
            let prefix = project
                .library
                .component(remapped.component)
                .map(|c| c.definition.designator_prefix.clone())
                .unwrap_or_else(|| "U".to_owned());
            let designator = instances::next_designator(project, &prefix)?;
            let id = project.allocate()?;
            project.instances.push(remapped.duplicate(id, designator));
            instances::check_instance(project, id)?;
            id
        };
        member_map.insert(src_id, new_id);
    }

    // Restore internal tie anchors remapped through `member_map`.
    let mut anchored = BTreeSet::new();
    for (src_owner, group, end, anchor) in copied_anchors {
        let (Some(&new_owner), Some(&new_target)) =
            (member_map.get(&src_owner), member_map.get(&anchor.instance))
        else {
            continue;
        };
        if let Some(usage) = instances::instance_mut(project, new_owner)?
            .ties
            .get_mut(&group)
        {
            usage.anchors.insert(
                end,
                crate::library::tie::Anchor {
                    instance: new_target,
                    ..anchor
                },
            );
            anchored.insert(new_owner);
        }
    }
    for owner in anchored {
        instances::check_instance(project, owner)?;
    }

    // 3. Duplicate internal local labels onto `sheet` with conflict-free naming.
    let existing_label_names: BTreeSet<String> = project
        .labels
        .iter()
        .filter(|l| l.sheet == sheet)
        .map(|l| l.name.to_lowercase())
        .collect();
    let mut label_name_map: BTreeMap<String, String> = BTreeMap::new();
    let mut assigned_lower: BTreeSet<String> = BTreeSet::new();
    let mut new_labels: BTreeMap<Id, Id> = BTreeMap::new();
    for lbl in &snapshot.labels {
        let key = lbl.name.to_lowercase();
        let target_name = if let Some(existing) = label_name_map.get(&key) {
            existing.clone()
        } else {
            let fresh = unique_local_label_name(&existing_label_names, &assigned_lower, &lbl.name);
            assigned_lower.insert(fresh.to_lowercase());
            label_name_map.insert(key, fresh.clone());
            fresh
        };
        let new_lbl_id = labels::place(
            project,
            labels::NewLabel {
                sheet,
                name: target_name,
                kind: lbl.kind,
                position: shifted_point(lbl.position, offset_nm)?,
                rotation: lbl.rotation,
                attach: None,
            },
        )?;
        if !lbl.manual
            && let Some(placed) = project.labels.iter_mut().find(|l| l.id == new_lbl_id)
        {
            placed.manual = false;
        }
        new_labels.insert(lbl.id, new_lbl_id);
    }

    // 4. Duplicate internal junctions onto `sheet` shifted by `offset_nm`.
    let mut new_junctions: BTreeMap<Id, Id> = BTreeMap::new();
    for j in &snapshot.junctions {
        let jid = project.allocate()?;
        project.junctions.push(Junction {
            id: jid,
            sheet,
            position: shifted_point(j.position, offset_nm)?,
            placed: j.placed,
        });
        new_junctions.insert(j.id, jid);
    }

    // 5. Duplicate strictly internal wires onto `sheet` shifted by `offset_nm`.
    let remap_end = |end: WireEnd| -> Result<WireEnd> {
        match end {
            WireEnd::Terminal(ep) => {
                let &instance = member_map
                    .get(&ep.instance)
                    .ok_or_else(|| invalid("Library block wire references unmapped member."))?;
                Ok(WireEnd::Terminal(Endpoint {
                    instance,
                    terminal: ep.terminal,
                }))
            }
            WireEnd::Label(LabelRef { label }) => {
                let &id = new_labels
                    .get(&label)
                    .ok_or_else(|| invalid("Library block wire references unmapped label."))?;
                Ok(WireEnd::label(id))
            }
            WireEnd::Junction(j) => {
                let &id = new_junctions
                    .get(&j.junction)
                    .ok_or_else(|| invalid("Library block wire references unmapped junction."))?;
                Ok(WireEnd::junction(id))
            }
            WireEnd::SheetPin(_) | WireEnd::Free(_) => {
                Err(invalid("Unexpected external wire end in library block."))
            }
        }
    };
    for w in &snapshot.wires {
        let from = remap_end(w.from)?;
        let to = remap_end(w.to)?;
        let corners: Vec<Corner> = w
            .corners
            .iter()
            .map(|c| {
                Ok(Corner {
                    at: shifted_point(c.at, offset_nm)?,
                    ..*c
                })
            })
            .collect::<Result<_>>()?;
        super::draw_wire(project, Some(sheet), from.into(), corners, to.into())?;
    }
    let _ = wiring::tidy(project);

    // 6. Translate `sheet_region`, PCB `outline`, and remap `BlockBlueprint`.
    let new_sheet_region = match &snapshot.block.sheet_region {
        Some(r) => {
            let outline = r
                .outline
                .iter()
                .map(|&p| shifted_point(p, offset_nm))
                .collect::<Result<Vec<_>>>()?;
            Some(SheetBlockRegion { sheet, outline })
        }
        None => None,
    };
    let board_shift = board_offset_nm.unwrap_or(PointNm::ORIGIN);
    let new_outline: Vec<PointNm> = snapshot
        .block
        .outline
        .iter()
        .map(|&p| shifted_point(p, board_shift))
        .collect::<Result<Vec<_>>>()?;
    let new_blueprint = snapshot.block.blueprint.clone();
    let new_slot_bindings = remap_slot_bindings(&snapshot.block.slot_bindings, &member_map);

    let new_block_id = project.allocate()?;
    let mut new_members: Vec<Id> = member_map.values().copied().collect();
    new_members.sort_unstable();
    project.blocks.push(Block {
        id: new_block_id,
        name: new_block_name,
        members: new_members,
        locked: false,
        sheet_region: new_sheet_region,
        outline: new_outline,
        template: None,
        blueprint: new_blueprint,
        slot_bindings: new_slot_bindings,
        param_values: snapshot.block.param_values.clone(),
    });

    Ok(new_block_id)
}
