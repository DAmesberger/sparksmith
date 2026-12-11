//! Blocks: component instances that belong together in the whole design,
//! on the sheets and on the board (docs/design/layout-blocks.md). This is
//! their membership, which is explicit: a part joins or leaves only by a
//! command, never by where it lies. What a block does on the board (its
//! border, its move, its lock, and blueprint capture/application) is
//! `layout::blocks`.
//!
//! Each `block.*` command is one undo step.
use crate::diagnostics::{Error, Result};
use crate::geometry::Point;
use crate::ids::{Id, SheetId};
use crate::instances;
use crate::model::Project;
use crate::model::block::{
    Block, BlockBlueprint, BlueprintRouteKind, BlueprintTerminal, MAX_BLOCK_NAME, SheetBlockRegion,
};
use crate::schematic::blocks::LibraryBlockSnapshot;
use crate::units::PointNm;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "command", content = "params", deny_unknown_fields)]
pub enum BlockCommand {
    /// Make a block of `parts`: parts that belong together. Named "Block 1"
    /// (the first free number) unless `name` says. A part is in one block
    /// at most. The outcome names it (`Outcome::BlockAdded`).
    #[serde(rename = "block.add")]
    Add {
        parts: Vec<Id>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// Rename a block.
    #[serde(rename = "block.rename")]
    Rename { id: Id, name: String },
    /// Take parts into a block (`add`) and let parts go (`remove`), as one
    /// undo step. Nothing moves, on a sheet or on the board. A block keeps
    /// at least one part.
    #[serde(rename = "block.members")]
    Members {
        id: Id,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        add: Vec<Id>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        remove: Vec<Id>,
    },
    /// Delete blocks as one undo step. Their parts stay where they are and
    /// as they are.
    #[serde(rename = "block.delete")]
    Delete { ids: Vec<Id> },
    /// Move a block's placed parts as one on the board, as one undo step.
    /// Mirrored onto the other side (`flip`, left to right) and turned by
    /// `turn_deg` counter-clockwise about the middle of its border, then
    /// slid by `by` (mm). Explicit `outline` vertices transform together
    /// with the members. The attached copper is carried as by
    /// `layout.move_parts`. A locked block, or a part of it that is locked
    /// or held by its dimensions, refuses the whole move and is named.
    /// Symbols stay.
    #[serde(rename = "block.board_move")]
    BoardMove {
        id: Id,
        #[serde(default)]
        by: Point,
        #[serde(default)]
        turn_deg: f64,
        #[serde(default)]
        flip: bool,
    },
    /// Lock or unlock blocks on the board, as one undo step. While a block
    /// is locked nothing moves it or one of its parts there by hand; the
    /// parts' own locks stay as they are. Symbols are not locked.
    #[serde(rename = "block.board_lock")]
    BoardLock { ids: Vec<Id>, locked: bool },
    /// Set or clear a block's complex PCB polygon outline in integer nanometres.
    /// An empty `outline` clears the custom shape and reverts to the derived
    /// courtyard hull; `>= 3` vertices validates a simple polygon.
    #[serde(rename = "block.set_outline")]
    SetOutline {
        id: Id,
        #[serde(default)]
        outline: Vec<PointNm>,
    },
    /// Set or clear a block's schematic dashed boundary polygon on a sheet.
    #[serde(rename = "block.set_sheet_region")]
    SetSheetRegion {
        id: Id,
        #[serde(default)]
        region: Option<SheetBlockRegion>,
    },
    /// Set or clear a block's generic placement and strictly internal routing blueprint.
    #[serde(rename = "block.set_blueprint")]
    SetBlueprint {
        id: Id,
        #[serde(default)]
        blueprint: Option<BlockBlueprint>,
    },
    /// Snapshot a block's live relative placements and strictly internal copper into its blueprint.
    /// Excludes any track exiting the block boundary. When `sync_instances` is
    /// true, propagates placements and internal copper to every linked instance
    /// with `auto_sync == true`.
    #[serde(rename = "block.capture_blueprint")]
    CaptureBlueprint {
        id: Id,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(default)]
        sync_instances: bool,
    },
    /// Stamp a block's own or template blueprint at its live pose.
    /// Updates member placements via `member_map` and `net_anchor` and
    /// optionally stamps internal tracks, vias, pours, and keepouts.
    #[serde(rename = "block.apply_blueprint")]
    ApplyBlueprint {
        id: Id,
        #[serde(default = "default_true")]
        apply_routes: bool,
    },
    /// Duplicate a block's schematic symbols, internal wires, and local labels as a linked instance.
    /// Places the copy onto `sheet` shifted by `offset_nm`, omitting wires that
    /// leave the block, with `auto_sync: true` in one undo step.
    #[serde(rename = "block.instance_schematic")]
    InstanceSchematic {
        source_block: Id,
        sheet: SheetId,
        offset_nm: PointNm,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// Instantiate a saved reference-layout block snapshot (member definitions,
    /// de-duplicated instances, strictly internal schematic wiring, `SheetBlockRegion`,
    /// PCB `outline`, and remapped `BlockBlueprint`) in one atomic undo step.
    #[serde(rename = "block.instantiate_snapshot")]
    InstantiateSnapshot {
        snapshot: Box<LibraryBlockSnapshot>,
        sheet: SheetId,
        offset_nm: PointNm,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        board_offset_nm: Option<PointNm>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
}

// A new command chooses its permission class here. Who may edit the board
// decides over what a block does there.
declare_entries!(BlockCommand in project {
    Add "block.add" Edit "Make a block" [since(11, 0), returns(block_added)],
    Rename "block.rename" Edit "Rename a block" [since(11, 0)],
    Members "block.members" Edit "Change a block's parts" [since(11, 0)],
    Delete "block.delete" Edit "Delete blocks" [since(11, 0)],
    BoardMove "block.board_move" Edit "Move a block on the board" [in layout, since(5, 0)],
    BoardLock "block.board_lock" Edit "Lock or unlock blocks on the board" [in layout, since(5, 0)],
    SetOutline "block.set_outline" Edit "Set a block's PCB outline" [in layout, since(6, 0)],
    SetSheetRegion "block.set_sheet_region" Edit "Set a block's schematic boundary" [since(14, 0)],
    SetBlueprint "block.set_blueprint" Edit "Set a block's blueprint" [in layout, since(6, 0)],
    CaptureBlueprint "block.capture_blueprint" Edit "Capture a block's blueprint" [in layout, since(6, 0)],
    ApplyBlueprint "block.apply_blueprint" Edit "Apply a block's blueprint" [in layout, since(6, 0)],
    InstanceSchematic "block.instance_schematic" Edit "Instance a block on the schematic" [since(14, 0), returns(block_added)],
    InstantiateSnapshot "block.instantiate_snapshot" Edit "Instantiate a reference block snapshot" [since(14, 1), returns(block_added)],
});

/// The block `instance` is in.
pub fn block_of(project: &Project, instance: Id) -> Option<&Block> {
    project
        .blocks
        .iter()
        .find(|b| b.members.binary_search(&instance).is_ok())
}

/// The part by its designator, else by its ID.
fn part_name(project: &Project, id: Id) -> String {
    project
        .instance(id)
        .map_or_else(|| format!("part {id}"), |i| i.designator.clone())
}

pub(crate) fn find(project: &Project, id: Id) -> Result<&Block> {
    project
        .block(id)
        .ok_or_else(|| Error::NotFound(format!("unknown block {id}")))
}

pub(crate) fn edit(project: &mut Project, id: Id) -> Result<&mut Block> {
    project
        .blocks
        .iter_mut()
        .find(|b| b.id == id)
        .ok_or_else(|| Error::NotFound(format!("unknown block {id}")))
}

/// `name` as it is stored; refused when it is empty, too long, not
/// printable or another block's (`except` is the renamed one).
pub(crate) fn named(project: &Project, name: &str, except: Option<Id>) -> Result<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().any(char::is_control) {
        return Err(Error::Invalid("A block needs a name".into()));
    }
    if name.len() > MAX_BLOCK_NAME {
        return Err(Error::Limit(format!(
            "A block's name is at most {MAX_BLOCK_NAME} bytes"
        )));
    }
    if let Some(other) = project
        .blocks
        .iter()
        .find(|b| Some(b.id) != except && b.name.to_lowercase() == name.to_lowercase())
    {
        return Err(Error::Conflict(format!(
            "There is already a block {}",
            other.name
        )));
    }
    Ok(name.to_owned())
}

/// "Block 1", or the first number no block has.
pub(crate) fn free_name(project: &Project) -> String {
    let taken: BTreeSet<String> = project
        .blocks
        .iter()
        .map(|b| b.name.to_lowercase())
        .collect();
    (1..=project.blocks.len().saturating_add(1))
        .map(|n| format!("Block {n}"))
        .find(|name| !taken.contains(&name.to_lowercase()))
        .unwrap_or_default()
}

/// Choose a unique instanced block name based on `base`, e.g. `"Buck 2"`,
/// `"Buck 3"`, falling back to [`free_name`] if too long.
pub(crate) fn free_instance_name(project: &Project, base: &str) -> String {
    let taken: BTreeSet<String> = project
        .blocks
        .iter()
        .map(|b| b.name.to_lowercase())
        .collect();
    let trimmed = base.trim();
    for n in 2..=project.blocks.len().saturating_add(10) {
        let candidate = format!("{trimmed} {n}");
        if candidate.len() <= MAX_BLOCK_NAME && !taken.contains(&candidate.to_lowercase()) {
            return candidate;
        }
    }
    free_name(project)
}

/// Validate a simple, non-degenerate integer-nanometre polygon ring (`>= 3`
/// vertices, nonzero area, no duplicate adjacent vertices, no self-intersections).
/// Concave shapes (L-shapes, T-shapes, notches) are fully supported.
pub(crate) fn validate_polygon_nm(pts: &[PointNm], label: &str) -> Result<()> {
    if pts.len() < 3 {
        return Err(Error::Invalid(format!(
            "{label} requires at least 3 vertices"
        )));
    }
    let n = pts.len();
    for i in 0..n {
        if pts[i] == pts[(i + 1) % n] {
            return Err(Error::Invalid(format!(
                "{label} has consecutive duplicate vertices"
            )));
        }
    }
    // Signed double-area in i128 nm^2 so it cannot overflow.
    let mut area2: i128 = 0;
    for i in 0..n {
        let a = pts[i];
        let b = pts[(i + 1) % n];
        area2 += i128::from(a.x_nm.get()) * i128::from(b.y_nm.get())
            - i128::from(b.x_nm.get()) * i128::from(a.y_nm.get());
    }
    if area2 == 0 {
        return Err(Error::Invalid(format!(
            "{label} polygon is degenerate (zero area)"
        )));
    }
    // Exact integer segment-intersection test for non-adjacent edges.
    let orient = |p: PointNm, q: PointNm, r: PointNm| -> i8 {
        let v = i128::from(q.x_nm.get() - p.x_nm.get()) * i128::from(r.y_nm.get() - p.y_nm.get())
            - i128::from(q.y_nm.get() - p.y_nm.get()) * i128::from(r.x_nm.get() - p.x_nm.get());
        if v > 0 {
            1
        } else if v < 0 {
            -1
        } else {
            0
        }
    };
    let on_seg = |a: PointNm, b: PointNm, p: PointNm| -> bool {
        p.x_nm.get() >= a.x_nm.get().min(b.x_nm.get())
            && p.x_nm.get() <= a.x_nm.get().max(b.x_nm.get())
            && p.y_nm.get() >= a.y_nm.get().min(b.y_nm.get())
            && p.y_nm.get() <= a.y_nm.get().max(b.y_nm.get())
    };
    for i in 0..n {
        let a1 = pts[i];
        let a2 = pts[(i + 1) % n];
        for j in (i + 2)..n {
            if i == 0 && j == n - 1 {
                continue;
            }
            let b1 = pts[j];
            let b2 = pts[(j + 1) % n];
            let o1 = orient(a1, a2, b1);
            let o2 = orient(a1, a2, b2);
            let o3 = orient(b1, b2, a1);
            let o4 = orient(b1, b2, a2);
            let hits = (o1 != o2 && o3 != o4)
                || (o1 == 0 && on_seg(a1, a2, b1))
                || (o2 == 0 && on_seg(a1, a2, b2))
                || (o3 == 0 && on_seg(b1, b2, a1))
                || (o4 == 0 && on_seg(b1, b2, a2));
            if hits {
                return Err(Error::Invalid(format!(
                    "{label} polygon must not self-intersect"
                )));
            }
        }
    }
    Ok(())
}

fn validate_blueprint_terminal(
    project: &Project,
    block: &Block,
    term: &BlueprintTerminal,
    label: &str,
) -> Result<()> {
    if block.members.binary_search(&term.instance).is_err() {
        return Err(Error::Invalid(format!(
            "{label} references {} which is not a member of block {}",
            part_name(project, term.instance),
            block.name
        )));
    }
    if term.pad.trim().is_empty() {
        return Err(Error::Invalid(format!(
            "{label} terminal pad name must not be empty"
        )));
    }
    if let Some(inst) = project.instance(term.instance)
        && let Ok(resolved) = instances::resolve(&project.library, inst)
        && let Some(physical) = resolved.physical
        && !physical
            .footprint
            .definition
            .pads
            .iter()
            .any(|p| p.number == term.pad)
    {
        return Err(Error::Invalid(format!(
            "{label} references unknown pad `{}` on {}",
            term.pad, inst.designator
        )));
    }
    Ok(())
}

/// Validate a [`BlockBlueprint`] against `block` and `project`.
pub(crate) fn validate_blueprint(
    project: &Project,
    block: &Block,
    bp: &BlockBlueprint,
) -> Result<()> {
    if let Some(anchor) = bp.anchor
        && block.members.binary_search(&anchor).is_err()
    {
        return Err(Error::Invalid(format!(
            "blueprint anchor {} is not a member of block {}",
            part_name(project, anchor),
            block.name
        )));
    }
    let mut seen_placed = BTreeSet::new();
    for p in &bp.placements {
        if block.members.binary_search(&p.instance).is_err() {
            return Err(Error::Invalid(format!(
                "blueprint placement references {} which is not a member of block {}",
                part_name(project, p.instance),
                block.name
            )));
        }
        if !seen_placed.insert(p.instance) {
            return Err(Error::Invalid(format!(
                "blueprint lists {} more than once",
                part_name(project, p.instance)
            )));
        }
    }
    for r in &bp.routes {
        match r.kind {
            BlueprintRouteKind::Track => {
                if r.points.len() < 2 {
                    return Err(Error::Invalid(
                        "blueprint track route requires at least 2 points".into(),
                    ));
                }
                if r.width_nm.get() <= 0 {
                    return Err(Error::Invalid(
                        "blueprint track route width must be positive".into(),
                    ));
                }
                let Some(anchor) = &r.net_anchor else {
                    return Err(Error::Invalid(
                        "blueprint track route requires a net_anchor terminal".into(),
                    ));
                };
                validate_blueprint_terminal(project, block, anchor, "blueprint track")?;
            }
            BlueprintRouteKind::Pour => {
                validate_polygon_nm(&r.points, "blueprint pour")?;
                let Some(anchor) = &r.net_anchor else {
                    return Err(Error::Invalid(
                        "blueprint pour route requires a net_anchor terminal".into(),
                    ));
                };
                validate_blueprint_terminal(project, block, anchor, "blueprint pour")?;
            }
            BlueprintRouteKind::Keepout => {
                validate_polygon_nm(&r.points, "blueprint keepout")?;
                if let Some(anchor) = &r.net_anchor {
                    validate_blueprint_terminal(project, block, anchor, "blueprint keepout")?;
                }
            }
        }
    }
    for v in &bp.vias {
        validate_blueprint_terminal(project, block, &v.net_anchor, "blueprint via")?;
        if v.drill_nm.get() <= 0 {
            return Err(Error::Invalid(
                "blueprint via drill_nm must be positive".into(),
            ));
        }
        if v.diameter_nm.get() <= v.drill_nm.get() {
            return Err(Error::Invalid(
                "blueprint via diameter_nm must exceed drill_nm".into(),
            ));
        }
    }
    for c in &bp.constraints {
        if block.members.binary_search(&c.instance).is_err()
            || block.members.binary_search(&c.near_instance).is_err()
        {
            return Err(Error::Invalid(format!(
                "blueprint proximity constraint references a part outside block {}",
                block.name
            )));
        }
        if c.instance == c.near_instance {
            return Err(Error::Invalid(
                "blueprint proximity constraint must name two distinct members".into(),
            ));
        }
        if c.max_dist_nm.get() <= 0 {
            return Err(Error::Invalid(
                "blueprint proximity max_dist_nm must be positive".into(),
            ));
        }
    }
    Ok(())
}

/// Prune any blueprint entries referencing members no longer in `block.members`.
fn prune_blueprint_to_members(block: &mut Block) {
    let Some(bp) = block.blueprint.as_mut() else {
        return;
    };
    let has = |id: Id| block.members.binary_search(&id).is_ok();
    if let Some(anchor) = bp.anchor
        && !has(anchor)
    {
        bp.anchor = None;
    }
    bp.placements.retain(|p| has(p.instance));
    bp.routes
        .retain(|r| r.net_anchor.as_ref().is_none_or(|t| has(t.instance)));
    bp.vias.retain(|v| has(v.net_anchor.instance));
    bp.constraints
        .retain(|c| has(c.instance) && has(c.near_instance));
}

/// Prune template links across all blocks so no link references deleted blocks or members.
fn prune_template_links(project: &mut Project) {
    let members_by_block: std::collections::BTreeMap<Id, Vec<Id>> = project
        .blocks
        .iter()
        .map(|b| (b.id, b.members.clone()))
        .collect();
    for block in project.blocks.iter_mut() {
        let Some(link) = block.template.as_mut() else {
            continue;
        };
        let Some(tmpl_members) = members_by_block.get(&link.template_block) else {
            block.template = None;
            continue;
        };
        link.member_map.retain(|src, dst| {
            tmpl_members.binary_search(src).is_ok() && block.members.binary_search(dst).is_ok()
        });
    }
}

/// The named parts in identity order: each once, in the project, and in no
/// block but `own`.
fn members(project: &Project, parts: &[Id], own: Option<Id>) -> Result<BTreeSet<Id>> {
    let mut out = BTreeSet::new();
    for &id in parts {
        let Some(part) = project.instance(id) else {
            return Err(Error::NotFound(format!(
                "No component instance has ID {id}"
            )));
        };
        if !out.insert(id) {
            return Err(Error::Invalid(format!(
                "{} is named twice",
                part.designator
            )));
        }
        if let Some(block) = block_of(project, id).filter(|b| Some(b.id) != own) {
            return Err(Error::Conflict(format!(
                "{} is in the block {}; a part is in one block",
                part.designator, block.name
            )));
        }
    }
    Ok(out)
}

/// `block.add`: a block of `parts`, named "Block n" unless named.
pub fn add(project: &mut Project, name: Option<&str>, parts: &[Id]) -> Result<Id> {
    let members = members(project, parts, None)?;
    if members.is_empty() {
        return Err(Error::Invalid("A block needs at least one part".into()));
    }
    let name = match name {
        Some(name) => named(project, name, None)?,
        None => free_name(project),
    };
    let id = project.allocate()?;
    project.blocks.push(Block {
        id,
        name,
        members: members.into_iter().collect(),
        locked: false,
        sheet_region: None,
        outline: Vec::new(),
        template: None,
        blueprint: None,
    });
    Ok(id)
}

/// `block.rename`.
pub fn rename(project: &mut Project, id: Id, name: &str) -> Result<()> {
    find(project, id)?;
    let name = named(project, name, Some(id))?;
    edit(project, id)?.name = name;
    Ok(())
}

/// `block.members`: parts taken in and let go.
pub fn set_members(project: &mut Project, id: Id, take: &[Id], release: &[Id]) -> Result<()> {
    let block = find(project, id)?;
    if take.is_empty() && release.is_empty() {
        return Err(Error::Invalid("name at least one part".into()));
    }
    let mut next: BTreeSet<Id> = block.members.iter().copied().collect();
    for &part in release {
        if !next.remove(&part) {
            return Err(Error::Conflict(format!(
                "{} is not in the block {}",
                part_name(project, part),
                block.name
            )));
        }
    }
    next.extend(members(project, take, Some(id))?);
    if next.is_empty() {
        return Err(Error::Conflict(format!(
            "The block {} would have no part left; delete the block instead",
            block.name
        )));
    }
    let blk = edit(project, id)?;
    blk.members = next.into_iter().collect();
    prune_blueprint_to_members(blk);
    prune_template_links(project);
    Ok(())
}

/// `block.set_outline`: sets a complex PCB polygon outline (`>= 3` vertices)
/// or clears it back to the derived courtyard hull (`outline.is_empty()`).
pub fn set_outline(project: &mut Project, id: Id, outline: Vec<PointNm>) -> Result<()> {
    find(project, id)?;
    if !outline.is_empty() {
        validate_polygon_nm(&outline, "block outline")?;
    }
    edit(project, id)?.outline = outline;
    Ok(())
}

/// `block.set_sheet_region`: sets or clears a block's schematic dashed boundary.
pub fn set_sheet_region(
    project: &mut Project,
    id: Id,
    region: Option<SheetBlockRegion>,
) -> Result<()> {
    find(project, id)?;
    if let Some(ref r) = region {
        if project.sheets.get(r.sheet).is_none() {
            return Err(Error::NotFound(format!("unknown sheet {}", r.sheet)));
        }
        validate_polygon_nm(&r.outline, "block sheet region")?;
    }
    edit(project, id)?.sheet_region = region;
    Ok(())
}

/// `block.set_blueprint`: sets or clears a block's generic placement & internal
/// routing blueprint.
pub fn set_blueprint(
    project: &mut Project,
    id: Id,
    blueprint: Option<BlockBlueprint>,
) -> Result<()> {
    let block = find(project, id)?.clone();
    if let Some(ref bp) = blueprint {
        validate_blueprint(project, &block, bp)?;
    }
    edit(project, id)?.blueprint = blueprint;
    Ok(())
}

/// `block.delete`: the blocks go, their parts stay as they are.
pub fn delete(project: &mut Project, ids: &[Id]) -> Result<()> {
    named_once(project, ids)?;
    project.blocks.retain(|b| !ids.contains(&b.id));
    prune_template_links(project);
    Ok(())
}

/// Every named block once and present, and at least one.
pub(crate) fn named_once(project: &Project, ids: &[Id]) -> Result<()> {
    if ids.is_empty() {
        return Err(Error::Invalid("name at least one block".into()));
    }
    let mut seen = BTreeSet::new();
    for &id in ids {
        let block = find(project, id)?;
        if !seen.insert(id) {
            return Err(Error::Invalid(format!("{} is named twice", block.name)));
        }
    }
    Ok(())
}

/// Members that no longer exist leave their block, and a block left
/// without a member goes. Run after every edit of the schematic; leaves the
/// blocks untouched when nothing is dropped.
pub fn follow_instances(project: &mut Project) {
    let gone = |id: &Id| project.instance(*id).is_none();
    if !project.blocks.iter().any(|b| b.members.iter().any(gone)) {
        return;
    }
    let live: BTreeSet<Id> = project.instances.iter().map(|i| i.id).collect();
    for block in project.blocks.iter_mut() {
        block.members.retain(|id| live.contains(id));
        prune_blueprint_to_members(block);
    }
    project.blocks.retain(|b| !b.members.is_empty());
    prune_template_links(project);
}

/// The blocks' invariants: named once each, with members that exist, in
/// identity order, each in one block, with valid optional outlines, sheet
/// regions, template links, and blueprints.
pub(crate) fn check(project: &Project) -> Result<()> {
    let invalid = |why: &str| Err(Error::Invalid(format!("block: {why}")));
    let mut names = BTreeSet::new();
    let mut seen = BTreeSet::new();
    for block in project.blocks.iter() {
        let name = block.name.as_str();
        if name.trim() != name
            || name.is_empty()
            || name.len() > MAX_BLOCK_NAME
            || name.chars().any(char::is_control)
            || !names.insert(name.to_lowercase())
        {
            return invalid("block names are unique, trimmed and printable");
        }
        if block.members.is_empty() || !block.members.is_sorted_by(|a, b| a < b) {
            return invalid("a block lists its parts once each, in order, and has at least one");
        }
        for id in &block.members {
            if project.instance(*id).is_none() {
                return invalid("a block names a part that is not in the design");
            }
            if !seen.insert(*id) {
                return invalid("a part is in one block at most");
            }
        }
        if let Some(ref region) = block.sheet_region {
            if project.sheets.get(region.sheet).is_none() {
                return invalid("a block's sheet_region names an unknown sheet");
            }
            validate_polygon_nm(&region.outline, "block sheet_region")?;
        }
        if !block.outline.is_empty() {
            validate_polygon_nm(&block.outline, "block outline")?;
        }
        if let Some(ref link) = block.template {
            if link.template_block == block.id {
                return invalid("a block cannot be its own template");
            }
            let Some(tmpl) = project.block(link.template_block) else {
                return invalid("a block template_block does not exist");
            };
            let mut mapped_dsts = BTreeSet::new();
            for (&src, &dst) in &link.member_map {
                if tmpl.members.binary_search(&src).is_err() {
                    return invalid("template member_map source is not in template block");
                }
                if block.members.binary_search(&dst).is_err() {
                    return invalid("template member_map target is not in this block");
                }
                if !mapped_dsts.insert(dst) {
                    return invalid("template member_map maps two sources to the same member");
                }
            }
        }
        if let Some(ref bp) = block.blueprint {
            validate_blueprint(project, block, bp)?;
        }
    }
    Ok(())
}
