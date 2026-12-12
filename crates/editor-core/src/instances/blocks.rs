//! Blocks: component instances that belong together in the whole design,
//! on the sheets and on the board (docs/design/layout-blocks.md). This is
//! their membership, slot-keyed blueprint matching, and Rhai formula rules.
//! What a block does on the board (its border, its move, its lock, and
//! blueprint capture/application) is `layout::blocks`.
//!
//! Each `block.*` command is one undo step.
pub mod matcher;
pub mod rules;

use crate::diagnostics::{Error, Result};
use crate::geometry::Point;
use crate::ids::{Id, SheetId};
use crate::model::Project;
use crate::model::block::LibraryBlockSnapshot;
use crate::model::block::{
    Block, BlockBlueprint, BlueprintRouteKind, BlueprintTerminal, MAX_BLOCK_NAME, MAX_SLOT_NAME,
    SheetBlockRegion,
};
use crate::units::PointNm;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub use matcher::{MatchReport, match_blueprint};
pub use rules::{
    BlueprintEvaluation, BlueprintRuleResult, BlueprintVerdictKind, ComputedSuggestion,
    MAX_BLUEPRINT_SCRIPT_BYTES, apply_suggested_values, evaluate_blueprint, evaluate_computes,
};

fn default_true() -> bool {
    true
}

#[allow(clippy::large_enum_variant)]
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
    /// Set or clear a block's slot-keyed placement, internal routing, and rule blueprint.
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
    /// Updates member placements via `slot_bindings` and `net_anchor` and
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
    /// Instantiate a saved reference-layout block snapshot in one atomic undo step.
    ///
    /// Imports its member definitions, de-duplicated instances, strictly
    /// internal schematic wiring, `SheetBlockRegion`, PCB `outline` and
    /// slot-keyed `BlockBlueprint`, with `slot_bindings` remapped onto the
    /// new members.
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
    /// Match a block's members onto its blueprint's semantic slots via schematic netlist topology.
    /// Commits the resolved `slot_bindings` in one undo step and returns the [`MatchReport`].
    #[serde(rename = "block.match_blueprint")]
    MatchBlueprint { id: Id },
    /// Manually bind or clear one semantic blueprint slot on a block.
    #[serde(rename = "block.set_slot_binding")]
    SetSlotBinding {
        id: Id,
        slot: String,
        #[serde(default)]
        instance: Option<Id>,
    },
    /// Set or reset one configurable SI design parameter on a block.
    #[serde(rename = "block.set_param")]
    SetParam {
        id: Id,
        name: String,
        #[serde(default)]
        value_si: Option<f64>,
    },
    /// Explicitly apply advisory blueprint compute suggestions to bound component instances.
    /// Never runs automatically; updates all differing slots when `slots` is empty.
    #[serde(rename = "block.apply_suggested_values")]
    ApplySuggestedValues {
        id: Id,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        slots: Vec<String>,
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
    MatchBlueprint "block.match_blueprint" Edit "Match blueprint slots from schematic" [since(15, 0), returns(block_matched)],
    SetSlotBinding "block.set_slot_binding" Edit "Bind a blueprint slot" [since(15, 0)],
    SetParam "block.set_param" Edit "Set a blueprint parameter" [since(15, 0)],
    ApplySuggestedValues "block.apply_suggested_values" Edit "Apply suggested blueprint values" [since(15, 0), returns(block_values_applied)],
});

/// The block `instance` is in.
pub fn block_of(project: &Project, instance: Id) -> Option<&Block> {
    project
        .blocks
        .iter()
        .find(|b| b.members.binary_search(&instance).is_ok())
}

/// Resolve the effective [`BlockBlueprint`] for `block`: own blueprint takes
/// precedence, otherwise its linked `template_block`'s blueprint.
pub fn effective_blueprint<'a>(
    project: &'a Project,
    block: &'a Block,
) -> Option<&'a BlockBlueprint> {
    if let Some(ref bp) = block.blueprint {
        return Some(bp);
    }
    let link = block.template.as_ref()?;
    project.block(link.template_block)?.blueprint.as_ref()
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

fn valid_identifier(text: &str, label: &str) -> Result<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(Error::Invalid(format!("{label} must not be empty")));
    }
    if trimmed.len() > MAX_SLOT_NAME {
        return Err(Error::Limit(format!(
            "{label} is at most {MAX_SLOT_NAME} bytes"
        )));
    }
    Ok(trimmed.to_owned())
}

/// Synthesize a deterministic, unique slot name for `inst_id` within `used`
/// (used when capturing or instancing a block whose members are not yet bound).
pub fn allocate_slot_name(project: &Project, inst_id: Id, used: &mut BTreeSet<String>) -> String {
    let base = project
        .instance(inst_id)
        .map(|i| matcher::normalize_key(&i.designator))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("part_{inst_id}"));
    if used.insert(base.clone()) {
        return base;
    }
    for n in 2..=10_000 {
        let cand = format!("{base}_{n}");
        if used.insert(cand.clone()) {
            return cand;
        }
    }
    let fallback = format!("slot_{inst_id}");
    used.insert(fallback.clone());
    fallback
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
/// `"Buck 3"`, falling back to [`free_name`] if too long. A base that
/// already ends in a number counts on from it: an instance of "Block 1" is
/// "Block 2", not "Block 1 2" (Beta.2 QA BUG-S3-05).
pub(crate) fn free_instance_name(project: &Project, base: &str) -> String {
    let taken: BTreeSet<String> = project
        .blocks
        .iter()
        .map(|b| b.name.to_lowercase())
        .collect();
    let trimmed = base.trim();
    let (stem, first) = match trimmed.rsplit_once(' ') {
        Some((stem, number))
            if !stem.trim().is_empty()
                && !number.is_empty()
                && number.len() <= 6
                && number.bytes().all(|b| b.is_ascii_digit()) =>
        {
            let n: usize = number.parse().unwrap_or(1);
            (stem.trim_end(), n.saturating_add(1))
        }
        _ => (trimmed, 2),
    };
    let last = first
        .saturating_add(project.blocks.len())
        .saturating_add(10);
    for n in first..=last {
        let candidate = format!("{stem} {n}");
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

fn check_slot_ref(slot: &str, declared: &BTreeSet<&str>, label: &str) -> Result<()> {
    let trimmed = slot.trim();
    if trimmed.is_empty()
        || trimmed != slot
        || slot.len() > MAX_SLOT_NAME
        || slot.chars().any(char::is_control)
    {
        return Err(Error::Invalid(format!(
            "{label} references an invalid slot name '{slot}'"
        )));
    }
    if !declared.is_empty() && !declared.contains(slot) {
        return Err(Error::Invalid(format!(
            "{label} references undeclared slot '{slot}'"
        )));
    }
    Ok(())
}

fn validate_blueprint_terminal(
    term: &BlueprintTerminal,
    declared: &BTreeSet<&str>,
    label: &str,
) -> Result<()> {
    check_slot_ref(&term.slot, declared, label)?;
    if term.pad.trim().is_empty() {
        return Err(Error::Invalid(format!(
            "{label} terminal pad name must not be empty"
        )));
    }
    Ok(())
}

/// Validate a slot-keyed [`BlockBlueprint`].
pub(crate) fn validate_blueprint(bp: &BlockBlueprint) -> Result<()> {
    let mut declared: BTreeSet<&str> = BTreeSet::new();
    for slot in &bp.slots {
        let name = slot.name.as_str();
        if name.trim() != name
            || name.is_empty()
            || name.len() > MAX_SLOT_NAME
            || name.chars().any(char::is_control)
        {
            return Err(Error::Invalid(format!(
                "blueprint slot name '{name}' must be trimmed, non-empty, and printable"
            )));
        }
        if !declared.insert(name) {
            return Err(Error::Invalid(format!(
                "blueprint declares slot '{name}' more than once"
            )));
        }
        if let Some(nom) = slot.nominal_si
            && (!nom.is_finite() || nom <= 0.0)
        {
            return Err(Error::Invalid(format!(
                "blueprint slot '{name}' nominal_si must be positive and finite"
            )));
        }
    }

    if let Some(ref anchor) = bp.anchor_slot {
        check_slot_ref(anchor, &declared, "blueprint anchor_slot")?;
    }

    for edge in &bp.topology {
        check_slot_ref(&edge.from_slot, &declared, "blueprint topology from_slot")?;
        check_slot_ref(&edge.to_slot, &declared, "blueprint topology to_slot")?;
        if edge.from_pin.trim().is_empty() || edge.to_pin.trim().is_empty() {
            return Err(Error::Invalid(
                "blueprint topology edge pin names must not be empty".into(),
            ));
        }
    }

    let mut seen_params = BTreeSet::new();
    for p in &bp.params {
        let name = p.name.as_str();
        if name.trim() != name
            || name.is_empty()
            || name.len() > MAX_SLOT_NAME
            || name.chars().any(char::is_control)
        {
            return Err(Error::Invalid(format!(
                "blueprint parameter name '{name}' must be trimmed, non-empty, and printable"
            )));
        }
        if !seen_params.insert(name) {
            return Err(Error::Invalid(format!(
                "blueprint declares parameter '{name}' more than once"
            )));
        }
        if !p.default_si.is_finite() {
            return Err(Error::Invalid(format!(
                "blueprint parameter '{name}' default_si must be finite"
            )));
        }
        if let Some(lo) = p.min_si
            && !lo.is_finite()
        {
            return Err(Error::Invalid(format!(
                "blueprint parameter '{name}' min_si must be finite"
            )));
        }
        if let Some(hi) = p.max_si
            && !hi.is_finite()
        {
            return Err(Error::Invalid(format!(
                "blueprint parameter '{name}' max_si must be finite"
            )));
        }
        if let (Some(lo), Some(hi)) = (p.min_si, p.max_si)
            && lo > hi
        {
            return Err(Error::Invalid(format!(
                "blueprint parameter '{name}' min_si exceeds max_si"
            )));
        }
    }

    let mut seen_rules = BTreeSet::new();
    for rule in &bp.rules {
        let id = rule.id.trim();
        if id.is_empty() || id.len() > MAX_SLOT_NAME || id.chars().any(char::is_control) {
            return Err(Error::Invalid(
                "blueprint rule id must be non-empty and printable".into(),
            ));
        }
        if !seen_rules.insert(id) {
            return Err(Error::Invalid(format!(
                "blueprint declares rule '{id}' more than once"
            )));
        }
        if rule.script.trim().is_empty() {
            return Err(Error::Invalid(format!(
                "blueprint rule '{id}' script must not be empty"
            )));
        }
        if rule.script.len() > MAX_BLUEPRINT_SCRIPT_BYTES {
            return Err(Error::Limit(format!(
                "blueprint rule '{id}' script exceeds {MAX_BLUEPRINT_SCRIPT_BYTES} bytes"
            )));
        }
    }

    for compute in &bp.computes {
        check_slot_ref(&compute.slot, &declared, "blueprint compute")?;
        if compute.script.trim().is_empty() {
            return Err(Error::Invalid(format!(
                "blueprint compute for slot '{}' script must not be empty",
                compute.slot
            )));
        }
        if compute.script.len() > MAX_BLUEPRINT_SCRIPT_BYTES {
            return Err(Error::Limit(format!(
                "blueprint compute for slot '{}' script exceeds {MAX_BLUEPRINT_SCRIPT_BYTES} bytes",
                compute.slot
            )));
        }
    }

    let mut seen_placed = BTreeSet::new();
    for p in &bp.placements {
        check_slot_ref(&p.slot, &declared, "blueprint placement")?;
        if !seen_placed.insert(p.slot.as_str()) {
            return Err(Error::Invalid(format!(
                "blueprint placement lists slot '{}' more than once",
                p.slot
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
                validate_blueprint_terminal(anchor, &declared, "blueprint track")?;
            }
            BlueprintRouteKind::Pour => {
                validate_polygon_nm(&r.points, "blueprint pour")?;
                let Some(anchor) = &r.net_anchor else {
                    return Err(Error::Invalid(
                        "blueprint pour route requires a net_anchor terminal".into(),
                    ));
                };
                validate_blueprint_terminal(anchor, &declared, "blueprint pour")?;
            }
            BlueprintRouteKind::Keepout => {
                validate_polygon_nm(&r.points, "blueprint keepout")?;
                if let Some(anchor) = &r.net_anchor {
                    validate_blueprint_terminal(anchor, &declared, "blueprint keepout")?;
                }
            }
        }
    }

    for v in &bp.vias {
        validate_blueprint_terminal(&v.net_anchor, &declared, "blueprint via")?;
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
        check_slot_ref(&c.slot, &declared, "blueprint proximity slot")?;
        check_slot_ref(&c.near_slot, &declared, "blueprint proximity near_slot")?;
        if c.slot == c.near_slot {
            return Err(Error::Invalid(
                "blueprint proximity constraint must name two distinct slots".into(),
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

/// Drop slot bindings pointing at members no longer in `block.members`.
fn prune_bindings_to_members(block: &mut Block) {
    block
        .slot_bindings
        .retain(|_, inst_id| block.members.binary_search(inst_id).is_ok());
}

/// Drop template links referencing deleted blocks.
fn prune_template_links(project: &mut Project) {
    let existing: BTreeSet<Id> = project.blocks.iter().map(|b| b.id).collect();
    for block in project.blocks.iter_mut() {
        if let Some(ref link) = block.template
            && !existing.contains(&link.template_block)
        {
            block.template = None;
        }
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
        slot_bindings: BTreeMap::new(),
        param_values: BTreeMap::new(),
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
    prune_bindings_to_members(blk);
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

/// `block.set_blueprint`: sets or clears a block's slot-keyed blueprint.
pub fn set_blueprint(
    project: &mut Project,
    id: Id,
    blueprint: Option<BlockBlueprint>,
) -> Result<()> {
    find(project, id)?;
    if let Some(ref bp) = blueprint {
        validate_blueprint(bp)?;
    }
    edit(project, id)?.blueprint = blueprint;
    Ok(())
}

/// `block.match_blueprint`: runs the automatic netlist topology matcher on
/// `block` against its effective blueprint, stores the resulting
/// `slot_bindings`, and returns the [`MatchReport`].
pub fn match_and_bind_blueprint(project: &mut Project, id: Id) -> Result<MatchReport> {
    let block = find(project, id)?.clone();
    let bp = effective_blueprint(project, &block)
        .cloned()
        .ok_or_else(|| {
            Error::Conflict(format!(
                "Block {} has no blueprint or linked template blueprint to match",
                block.name
            ))
        })?;
    let report = match_blueprint(project, &block, &bp);
    edit(project, id)?.slot_bindings = report.bindings.clone();
    Ok(report)
}

/// `block.set_slot_binding`: manually bind `slot` to `instance` (or clear when `None`).
pub fn set_slot_binding(
    project: &mut Project,
    id: Id,
    slot: &str,
    instance: Option<Id>,
) -> Result<()> {
    let slot = valid_identifier(slot, "blueprint slot")?;
    let block = find(project, id)?;
    if let Some(inst_id) = instance
        && block.members.binary_search(&inst_id).is_err()
    {
        return Err(Error::Invalid(format!(
            "{} is not a member of block {}",
            part_name(project, inst_id),
            block.name
        )));
    }
    let blk = edit(project, id)?;
    match instance {
        Some(inst_id) => {
            // Keep slot bindings injective: unbind any other slot currently pointing at `inst_id`.
            blk.slot_bindings
                .retain(|k, &mut v| k == &slot || v != inst_id);
            blk.slot_bindings.insert(slot, inst_id);
        }
        None => {
            blk.slot_bindings.remove(&slot);
        }
    }
    Ok(())
}

/// `block.set_param`: set (or reset when `None`) one configurable SI parameter on a block.
pub fn set_param(project: &mut Project, id: Id, name: &str, value_si: Option<f64>) -> Result<()> {
    let name = valid_identifier(name, "blueprint parameter")?;
    let block = find(project, id)?.clone();
    if let Some(v) = value_si {
        if !v.is_finite() {
            return Err(Error::Invalid(format!(
                "parameter '{name}' value must be finite"
            )));
        }
        if let Some(bp) = effective_blueprint(project, &block)
            && let Some(param) = bp.params.iter().find(|p| p.name == name)
        {
            if let Some(lo) = param.min_si
                && v < lo
            {
                return Err(Error::Invalid(format!(
                    "parameter '{name}' value {v} is below minimum {lo}"
                )));
            }
            if let Some(hi) = param.max_si
                && v > hi
            {
                return Err(Error::Invalid(format!(
                    "parameter '{name}' value {v} exceeds maximum {hi}"
                )));
            }
        }
        edit(project, id)?.param_values.insert(name, v);
    } else {
        edit(project, id)?.param_values.remove(&name);
    }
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
        prune_bindings_to_members(block);
    }
    project.blocks.retain(|b| !b.members.is_empty());
    prune_template_links(project);
}

/// The blocks' invariants: named once each, with members that exist, in
/// identity order, each in one block, with valid optional outlines, sheet
/// regions, template links, slot bindings, parameter values, and blueprints.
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
            if project.block(link.template_block).is_none() {
                return invalid("a block template_block does not exist");
            }
        }
        let mut bound_instances = BTreeSet::new();
        for (slot, &inst_id) in &block.slot_bindings {
            if slot.trim() != slot
                || slot.is_empty()
                || slot.len() > MAX_SLOT_NAME
                || slot.chars().any(char::is_control)
            {
                return invalid("slot_bindings keys must be trimmed, non-empty, and printable");
            }
            if block.members.binary_search(&inst_id).is_err() {
                return invalid("slot_bindings target is not a member of this block");
            }
            if !bound_instances.insert(inst_id) {
                return invalid("slot_bindings maps two slots to the same member");
            }
        }
        for (param_name, &value) in &block.param_values {
            if param_name.trim() != param_name
                || param_name.is_empty()
                || param_name.len() > MAX_SLOT_NAME
                || param_name.chars().any(char::is_control)
            {
                return invalid("param_values keys must be trimmed, non-empty, and printable");
            }
            if !value.is_finite() {
                return invalid("param_values must be finite");
            }
        }
        if let Some(ref bp) = block.blueprint {
            validate_blueprint(bp)?;
        }
    }
    Ok(())
}
