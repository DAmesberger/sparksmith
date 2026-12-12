//! Schematic-side block operations (`block.instance_schematic`).
//!
//! Duplicates a block's schematic symbols, strictly internal wires, internal
//! junctions, and internal local labels onto a target sheet shifted by
//! `offset_nm` (renaming conflicting local labels cleanly and omitting wires
//! that leave the block), then creates a new linked [`Block`] with
//! `template: Some(BlockTemplateLink { template_block, auto_sync: true })`
//! and matching `slot_bindings` in one undo step.
use super::{Result, invalid, labels, wiring};
use crate::ids::{Endpoint, Id, SheetId};
use crate::instances::{self, NewInstance};
use crate::model::block::{Block, BlockTemplateLink, SheetBlockRegion};
use crate::model::{
    ComponentInstance, Corner, Junction, LabelKind, LabelRef, Project, SymbolOccurrence, WireEnd,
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
