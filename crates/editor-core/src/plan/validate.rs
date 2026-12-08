//! Floorplan structural and geometric validation.
//!
//! Called from `crate::validate::project_checks` on every commit and decode,
//! and from `crate::plan` commands to validate candidate edits.
use super::geometry::{
    edge_polyline_on_board, loop_polygon_on_board, point_inside_board, polygon_contains_inclusive,
    polygon_signed_area2, regions_overlap_interior, resolve_corner_on_board, segment_inside_board,
    segments_conflict,
};
use crate::diagnostics::{Error, Result};
use crate::ids::Id;
use crate::model::board::{EdgeName, SolvedBoard};
use crate::model::floorplan::{
    ALONG_PPM_MAX, CornerPosition, CorridorNetGroup, FactRef, Floorplan, LayerMap,
    MAX_AREAS_PER_LAYER, MAX_BENDS_PER_EDGE, MAX_BOUNDARY_EDGES, MAX_CORNERS_PER_LAYER,
    MAX_CORRIDORS_PER_LAYER, MAX_DECISIONS, MAX_EDGES_PER_LAYER, MAX_FACTS_PER_RATIONALE,
    MAX_HOLES_PER_AREA, MAX_INTENTS, MAX_LAYERS, MAX_NAME_LEN, MAX_POWER_BRANCHES, MAX_POWER_LOADS,
    MAX_POWER_RAILS, MAX_PROPOSALS, MAX_ROUGH_POSITIONS, MAX_SPINE_POINTS, MAX_TEXT_LEN,
    PlacementIntent, PlanArea, PlanCorridor, PlanEdge, PowerCarrier, PowerRailPlan, Rationale,
};
use crate::model::{CopperLayer, Project};
use crate::units::PointNm;
use std::collections::{BTreeMap, BTreeSet};

fn invalid(msg: impl Into<String>) -> Error {
    Error::Invalid(format!("plan: {}", msg.into()))
}

pub(crate) fn check_name(name: &str, what: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(invalid(format!("{what} must be non-empty printable text")));
    }
    if trimmed.len() > MAX_NAME_LEN {
        return Err(Error::Limit(format!(
            "plan: {what} is at most {MAX_NAME_LEN} bytes"
        )));
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn check_text(text: &str, what: &str) -> Result<()> {
    if text.len() > MAX_TEXT_LEN {
        return Err(Error::Limit(format!(
            "plan: {what} is at most {MAX_TEXT_LEN} bytes"
        )));
    }
    if text.chars().any(|c| c.is_control() && c != '\n') {
        return Err(invalid(format!("{what} contains control characters")));
    }
    Ok(())
}

pub(crate) fn check_rationale(project: &Project, rationale: &Rationale) -> Result<()> {
    if rationale.summary.trim().is_empty() {
        return Err(invalid("rationale summary cannot be empty"));
    }
    check_text(&rationale.summary, "rationale summary")?;
    if rationale.facts.len() > MAX_FACTS_PER_RATIONALE {
        return Err(Error::Limit(format!(
            "plan: rationale has at most {MAX_FACTS_PER_RATIONALE} facts"
        )));
    }
    for fact in &rationale.facts {
        match fact {
            FactRef::NetProfile { net } => {
                if project.net(*net).is_none() {
                    return Err(invalid(format!("rationale references unknown net {net}")));
                }
            }
            FactRef::Rule { key } => {
                check_name(key, "rationale rule key")?;
            }
            FactRef::PlanElement { id } => {
                if *id == 0 {
                    return Err(invalid("rationale plan element ID must be non-zero"));
                }
            }
            FactRef::PlanNote { note } => {
                check_text(note, "rationale note")?;
                if note.trim().is_empty() {
                    return Err(invalid("rationale note reference cannot be empty"));
                }
            }
            FactRef::Document { citation } => {
                check_text(citation, "rationale citation")?;
                if citation.trim().is_empty() {
                    return Err(invalid("rationale document citation cannot be empty"));
                }
            }
        }
    }
    Ok(())
}

/// Validate the entire floorplan stored on `project`.
pub fn validate(project: &Project) -> Result<()> {
    let fp: &Floorplan = &project.floorplan;
    if fp.is_empty() {
        return Ok(());
    }
    if fp.layers.len() > MAX_LAYERS {
        return Err(Error::Limit(format!("plan: at most {MAX_LAYERS} layers")));
    }
    let board = project.board();
    let mut seen_layers = BTreeSet::new();
    let mut all_area_ids = BTreeSet::new();
    for layer_map in &fp.layers {
        if !project.stackup.has(layer_map.layer) {
            return Err(invalid(format!(
                "layer {} does not exist in the board stackup",
                layer_map.layer.name()
            )));
        }
        if !seen_layers.insert(layer_map.layer) {
            return Err(invalid(format!(
                "duplicate layer map for {}",
                layer_map.layer.name()
            )));
        }
        validate_layer_map(project, &board, layer_map, false)?;
        for area in &layer_map.areas {
            all_area_ids.insert(area.id);
        }
    }

    validate_power(project, &fp.power, &all_area_ids)?;
    validate_intents(project, &board, &fp.intents, &all_area_ids)?;
    validate_rough_positions(project, &fp.rough_positions)?;
    validate_proposals_and_decisions(project, fp)?;
    Ok(())
}

/// Validate a single [`LayerMap`]. When `require_inside_board` is `true`, every
/// corner, bend, edge segment and corridor spine segment must lie inside or on
/// the boundary of `board` (enforced by all `plan.*` edit commands).
pub(crate) fn validate_layer_map(
    project: &Project,
    board: &SolvedBoard,
    layer: &LayerMap,
    require_inside_board: bool,
) -> Result<()> {
    if layer.corners.len() > MAX_CORNERS_PER_LAYER {
        return Err(Error::Limit(format!(
            "plan: at most {MAX_CORNERS_PER_LAYER} corners per layer"
        )));
    }
    if layer.edges.len() > MAX_EDGES_PER_LAYER {
        return Err(Error::Limit(format!(
            "plan: at most {MAX_EDGES_PER_LAYER} edges per layer"
        )));
    }
    if layer.areas.len() > MAX_AREAS_PER_LAYER {
        return Err(Error::Limit(format!(
            "plan: at most {MAX_AREAS_PER_LAYER} areas per layer"
        )));
    }
    if layer.corridors.len() > MAX_CORRIDORS_PER_LAYER {
        return Err(Error::Limit(format!(
            "plan: at most {MAX_CORRIDORS_PER_LAYER} corridors per layer"
        )));
    }

    // 1. Corners resolve cleanly and have distinct resolved coordinates.
    let mut corner_pts: BTreeMap<Id, PointNm> = BTreeMap::new();
    let mut seen_coords: BTreeMap<PointNm, Id> = BTreeMap::new();
    for c in &layer.corners {
        if let CornerPosition::BoardEdge { edge, along_ppm } = &c.position {
            if *along_ppm > ALONG_PPM_MAX {
                return Err(invalid(format!(
                    "corner {} along_ppm {along_ppm} exceeds {ALONG_PPM_MAX}",
                    c.id
                )));
            }
            if board.edge(&EdgeName(edge.clone())).is_none() {
                return Err(invalid(format!(
                    "corner {} references unknown board edge `{edge}`",
                    c.id
                )));
            }
        }
        let pt = resolve_corner_on_board(board, &c.position)
            .ok_or_else(|| invalid(format!("corner {} cannot be resolved on board", c.id)))?;
        if require_inside_board && !point_inside_board(board, pt) {
            return Err(invalid(format!(
                "corner {} lies outside the board outline",
                c.id
            )));
        }
        if let Some(other) = seen_coords.insert(pt, c.id) {
            return Err(Error::Conflict(format!(
                "plan: corner {} coincides with corner {}",
                c.id, other
            )));
        }
        corner_pts.insert(c.id, pt);
    }

    // 2. Edges have valid endpoints, non-degenerate segments, and no self-intersections.
    let mut edge_polys: Vec<(&PlanEdge, Vec<PointNm>)> = Vec::with_capacity(layer.edges.len());
    for edge in &layer.edges {
        if edge.start == edge.end {
            return Err(invalid(format!(
                "edge {} has identical start and end corner {}",
                edge.id, edge.start
            )));
        }
        if !corner_pts.contains_key(&edge.start) || !corner_pts.contains_key(&edge.end) {
            return Err(invalid(format!(
                "edge {} references an unknown corner on layer {}",
                edge.id,
                layer.layer.name()
            )));
        }
        if edge.bends.len() > MAX_BENDS_PER_EDGE {
            return Err(Error::Limit(format!(
                "plan: edge {} has more than {MAX_BENDS_PER_EDGE} bends",
                edge.id
            )));
        }
        let poly = edge_polyline_on_board(board, layer, edge)
            .ok_or_else(|| invalid(format!("edge {} cannot be resolved", edge.id)))?;
        for seg in poly.windows(2) {
            if seg[0] == seg[1] {
                return Err(invalid(format!(
                    "edge {} contains a zero-length segment",
                    edge.id
                )));
            }
            if require_inside_board && !segment_inside_board(board, seg[0], seg[1]) {
                return Err(invalid(format!(
                    "edge {} leaves the board outline",
                    edge.id
                )));
            }
        }
        // Check self-intersection within this edge polyline.
        let seg_count = poly.len() - 1;
        for i in 0..seg_count {
            for j in (i + 1)..seg_count {
                let adjacent = j == i + 1;
                if segments_conflict(poly[i], poly[i + 1], poly[j], poly[j + 1], adjacent) {
                    return Err(Error::Conflict(format!(
                        "plan: edge {} self-intersects",
                        edge.id
                    )));
                }
            }
        }
        edge_polys.push((edge, poly));
    }

    // 3. Pairwise edge conflict check: distinct edges may meet ONLY at shared corners.
    for i in 0..edge_polys.len() {
        let (e1, p1) = &edge_polys[i];
        let n1 = p1.len() - 1;
        for (e2, p2) in edge_polys.iter().skip(i + 1) {
            let n2 = p2.len() - 1;
            for s1 in 0..n1 {
                let a1 = p1[s1];
                let a2 = p1[s1 + 1];
                for s2 in 0..n2 {
                    let b1 = p2[s2];
                    let b2 = p2[s2 + 1];
                    // A shared endpoint is only legal if it is a corner endpoint of both edges.
                    let share_corner_ok = (s1 == 0 && s2 == 0 && e1.start == e2.start)
                        || (s1 == 0 && s2 + 1 == n2 && e1.start == e2.end)
                        || (s1 + 1 == n1 && s2 == 0 && e1.end == e2.start)
                        || (s1 + 1 == n1 && s2 + 1 == n2 && e1.end == e2.end);
                    if segments_conflict(a1, a2, b1, b2, share_corner_ok) {
                        return Err(Error::Conflict(format!(
                            "plan: edge {} crosses or overlaps edge {}",
                            e1.id, e2.id
                        )));
                    }
                }
            }
        }
    }

    // 4. Areas: valid loops, non-zero area, unique names, valid references, no overlap.
    type ResolvedAreaRings<'a> = (&'a PlanArea, Vec<PointNm>, Vec<Vec<PointNm>>);
    let mut area_names = BTreeSet::new();
    let mut resolved_areas: Vec<ResolvedAreaRings<'_>> = Vec::with_capacity(layer.areas.len());
    for area in &layer.areas {
        let name = check_name(&area.name, "area name")?;
        if name != area.name {
            return Err(invalid("area name must be trimmed"));
        }
        if !area_names.insert(name.to_lowercase()) {
            return Err(Error::Conflict(format!(
                "plan: duplicate area name `{}` on {}",
                area.name,
                layer.layer.name()
            )));
        }
        if area.boundary.is_empty() || area.boundary.len() > MAX_BOUNDARY_EDGES {
            return Err(invalid(format!(
                "area {} boundary must have 1..={MAX_BOUNDARY_EDGES} edges",
                area.id
            )));
        }
        let mut used_in_boundary = BTreeSet::new();
        for oe in &area.boundary {
            if !used_in_boundary.insert(oe.edge) {
                return Err(invalid(format!(
                    "area {} boundary repeats edge {}",
                    area.id, oe.edge
                )));
            }
        }
        let outer = loop_polygon_on_board(board, layer, &area.boundary).ok_or_else(|| {
            invalid(format!(
                "area {} boundary does not form a closed loop",
                area.id
            ))
        })?;
        if polygon_signed_area2(&outer) == 0 {
            return Err(invalid(format!("area {} has zero area", area.id)));
        }

        if area.holes.len() > MAX_HOLES_PER_AREA {
            return Err(Error::Limit(format!(
                "plan: area {} has more than {MAX_HOLES_PER_AREA} holes",
                area.id
            )));
        }
        let mut holes = Vec::with_capacity(area.holes.len());
        for hole_edges in &area.holes {
            let hole = loop_polygon_on_board(board, layer, hole_edges).ok_or_else(|| {
                invalid(format!("area {} hole does not form a closed loop", area.id))
            })?;
            if polygon_signed_area2(&hole) == 0 {
                return Err(invalid(format!("area {} has a zero-area hole", area.id)));
            }
            if !hole.iter().all(|&p| polygon_contains_inclusive(&outer, p)) {
                return Err(invalid(format!(
                    "area {} hole must lie inside its boundary",
                    area.id
                )));
            }
            holes.push(hole);
        }

        if area.uses.is_empty() {
            return Err(invalid(format!(
                "area {} must have at least one use",
                area.id
            )));
        }
        let mut seen_uses = BTreeSet::new();
        for u in &area.uses {
            if !seen_uses.insert(*u) {
                return Err(invalid(format!("area {} repeats a use", area.id)));
            }
        }
        if let Some(func) = &area.function {
            let trimmed = check_name(func, "area function")?;
            if trimmed != *func {
                return Err(invalid("area function must be trimmed"));
            }
        }
        for &part in &area.members.parts {
            if project.instance(part).is_none() {
                return Err(invalid(format!(
                    "area {} references unknown instance {part}",
                    area.id
                )));
            }
        }
        for &block in &area.members.blocks {
            if project.block(block).is_none() {
                return Err(invalid(format!(
                    "area {} references unknown block {block}",
                    area.id
                )));
            }
        }
        for &net in &area.members.nets {
            if project.net(net).is_none() {
                return Err(invalid(format!(
                    "area {} references unknown net {net}",
                    area.id
                )));
            }
        }
        for group in &area.members.groups {
            check_name(group, "area member group")?;
        }
        if let Some(pour_net) = area.pour_net
            && project.net(pour_net).is_none()
        {
            return Err(invalid(format!(
                "area {} references unknown pour_net {pour_net}",
                area.id
            )));
        }
        check_text(&area.purpose, "area purpose")?;
        if let Some(rationale) = &area.rationale {
            check_rationale(project, rationale)?;
        }
        resolved_areas.push((area, outer, holes));
    }

    // Non-overlapping areas on one layer (Decision 35).
    for i in 0..resolved_areas.len() {
        let (a1, o1, h1) = &resolved_areas[i];
        let set1: BTreeSet<Id> = a1.boundary.iter().map(|e| e.edge).collect();
        for (a2, o2, h2) in resolved_areas.iter().skip(i + 1) {
            let set2: BTreeSet<Id> = a2.boundary.iter().map(|e| e.edge).collect();
            if set1 == set2 || regions_overlap_interior(o1, h1, o2, h2) {
                return Err(Error::Conflict(format!(
                    "plan: area `{}` overlaps area `{}` on {}",
                    a1.name,
                    a2.name,
                    layer.layer.name()
                )));
            }
        }
    }

    // 5. Corridors.
    let mut corridor_names = BTreeSet::new();
    for corridor in &layer.corridors {
        validate_corridor(project, board, layer.layer, corridor, require_inside_board)?;
        if !corridor_names.insert(corridor.name.to_lowercase()) {
            return Err(Error::Conflict(format!(
                "plan: duplicate corridor name `{}` on {}",
                corridor.name,
                layer.layer.name()
            )));
        }
    }

    Ok(())
}

pub(crate) fn validate_corridor(
    project: &Project,
    board: &SolvedBoard,
    layer: CopperLayer,
    corridor: &PlanCorridor,
    require_inside_board: bool,
) -> Result<()> {
    let name = check_name(&corridor.name, "corridor name")?;
    if name != corridor.name {
        return Err(invalid("corridor name must be trimmed"));
    }
    if corridor.spine.len() < 2 || corridor.spine.len() > MAX_SPINE_POINTS {
        return Err(invalid(format!(
            "corridor {} spine must have 2..={MAX_SPINE_POINTS} points",
            corridor.id
        )));
    }
    for seg in corridor.spine.windows(2) {
        if seg[0] == seg[1] {
            return Err(invalid(format!(
                "corridor {} spine has consecutive identical points",
                corridor.id
            )));
        }
        if require_inside_board && !segment_inside_board(board, seg[0], seg[1]) {
            return Err(invalid(format!(
                "corridor {} spine leaves the board outline",
                corridor.id
            )));
        }
    }
    if corridor.width_nm.get() <= 0 {
        return Err(invalid(format!(
            "corridor {} width must be positive",
            corridor.id
        )));
    }
    for ng in &corridor.net_groups {
        validate_corridor_net_group(project, ng)?;
    }
    let mut seen_start = BTreeSet::new();
    for &net in &corridor.start_order {
        if project.net(net).is_none() {
            return Err(invalid(format!(
                "corridor {} start_order references unknown net {net}",
                corridor.id
            )));
        }
        if !seen_start.insert(net) {
            return Err(invalid(format!(
                "corridor {} start_order repeats net {net}",
                corridor.id
            )));
        }
    }
    let mut seen_end = BTreeSet::new();
    for &net in &corridor.end_order {
        if project.net(net).is_none() {
            return Err(invalid(format!(
                "corridor {} end_order references unknown net {net}",
                corridor.id
            )));
        }
        if !seen_end.insert(net) {
            return Err(invalid(format!(
                "corridor {} end_order repeats net {net}",
                corridor.id
            )));
        }
    }
    if let Some(ref_layer) = corridor.reference_layer {
        if !project.stackup.has(ref_layer) {
            return Err(invalid(format!(
                "corridor {} reference_layer {} does not exist in stackup",
                corridor.id,
                ref_layer.name()
            )));
        }
        if ref_layer == layer {
            return Err(invalid(format!(
                "corridor {} reference_layer cannot equal its own layer {}",
                corridor.id,
                layer.name()
            )));
        }
    }
    if let Some(rationale) = &corridor.rationale {
        check_rationale(project, rationale)?;
    }
    Ok(())
}

pub(crate) fn validate_corridor_net_group(
    project: &Project,
    group: &CorridorNetGroup,
) -> Result<()> {
    match group {
        CorridorNetGroup::Net { net } => {
            if project.net(*net).is_none() {
                return Err(invalid(format!("corridor references unknown net {net}")));
            }
        }
        CorridorNetGroup::DiffPair { pair } => {
            if !project.rules.diff_pairs.iter().any(|p| p.id == *pair) {
                return Err(invalid(format!(
                    "corridor references unknown differential pair {}",
                    pair.0
                )));
            }
        }
        CorridorNetGroup::LengthGroup { group } => {
            if !project.rules.length_groups.iter().any(|g| g.id == *group) {
                return Err(invalid(format!(
                    "corridor references unknown length group {}",
                    group.0
                )));
            }
        }
        CorridorNetGroup::NetClass { class } => {
            if !project.rules.net_classes.iter().any(|c| c.id == *class) {
                return Err(invalid(format!(
                    "corridor references unknown net class {}",
                    class.0
                )));
            }
        }
        CorridorNetGroup::Label { name } => {
            check_name(name, "corridor group label")?;
        }
    }
    Ok(())
}

pub(crate) fn validate_power_rail(
    project: &Project,
    rail: &PowerRailPlan,
    area_ids: &BTreeSet<Id>,
) -> Result<()> {
    if project.net(rail.net).is_none() {
        return Err(invalid(format!(
            "power rail references unknown net {}",
            rail.net
        )));
    }
    if let Some(src) = rail.source_instance
        && project.instance(src).is_none()
    {
        return Err(invalid(format!(
            "power rail {} source references unknown instance {src}",
            rail.net
        )));
    }
    if let Some(ret) = rail.return_net
        && project.net(ret).is_none()
    {
        return Err(invalid(format!(
            "power rail {} return_net references unknown net {ret}",
            rail.net
        )));
    }
    if rail.loads.len() > MAX_POWER_LOADS {
        return Err(Error::Limit(format!(
            "plan: power rail {} has more than {MAX_POWER_LOADS} loads",
            rail.net
        )));
    }
    for load in &rail.loads {
        if project.instance(load.instance).is_none() {
            return Err(invalid(format!(
                "power rail {} load references unknown instance {}",
                rail.net, load.instance
            )));
        }
        check_text(&load.note, "power load note")?;
    }
    if rail.branches.len() > MAX_POWER_BRANCHES {
        return Err(Error::Limit(format!(
            "plan: power rail {} has more than {MAX_POWER_BRANCHES} branches",
            rail.net
        )));
    }
    for branch in &rail.branches {
        check_name(&branch.name, "power branch name")?;
        check_name(&branch.from, "power branch from")?;
        check_name(&branch.to, "power branch to")?;
        match &branch.carrier {
            PowerCarrier::Track { width_nm, layer } => {
                if width_nm.get() <= 0 {
                    return Err(invalid(format!(
                        "power branch `{}` track width must be positive",
                        branch.name
                    )));
                }
                if !project.stackup.has(*layer) {
                    return Err(invalid(format!(
                        "power branch `{}` layer {} does not exist in stackup",
                        branch.name,
                        layer.name()
                    )));
                }
            }
            PowerCarrier::Pour { area } => {
                if !area_ids.contains(area) {
                    return Err(invalid(format!(
                        "power branch `{}` references unknown floorplan area {area}",
                        branch.name
                    )));
                }
            }
            PowerCarrier::Plane { layer } => {
                if !project.stackup.has(*layer) {
                    return Err(invalid(format!(
                        "power branch `{}` plane layer {} does not exist in stackup",
                        branch.name,
                        layer.name()
                    )));
                }
            }
        }
        if let Some(rationale) = &branch.rationale {
            check_rationale(project, rationale)?;
        }
    }
    for &tie in &rail.tie_instances {
        if project.instance(tie).is_none() {
            return Err(invalid(format!(
                "power rail {} references unknown tie instance {tie}",
                rail.net
            )));
        }
    }
    if let Some(rationale) = &rail.rationale {
        check_rationale(project, rationale)?;
    }
    Ok(())
}

fn validate_power(
    project: &Project,
    rails: &[PowerRailPlan],
    area_ids: &BTreeSet<Id>,
) -> Result<()> {
    if rails.len() > MAX_POWER_RAILS {
        return Err(Error::Limit(format!(
            "plan: at most {MAX_POWER_RAILS} power rails"
        )));
    }
    let mut seen_nets = BTreeSet::new();
    for rail in rails {
        if !seen_nets.insert(rail.net) {
            return Err(invalid(format!(
                "duplicate power plan for rail net {}",
                rail.net
            )));
        }
        validate_power_rail(project, rail, area_ids)?;
    }
    Ok(())
}

pub(crate) fn validate_intent(
    project: &Project,
    board: &SolvedBoard,
    intent: &PlacementIntent,
    area_ids: &BTreeSet<Id>,
) -> Result<()> {
    match intent {
        PlacementIntent::Edge {
            instance,
            edge,
            along_ppm,
            ..
        } => {
            if project.instance(*instance).is_none() {
                return Err(invalid(format!(
                    "edge intent references unknown instance {instance}"
                )));
            }
            if board.edge(&EdgeName(edge.clone())).is_none() {
                return Err(invalid(format!(
                    "edge intent references unknown board edge `{edge}`"
                )));
            }
            if let Some(ppm) = along_ppm
                && *ppm > ALONG_PPM_MAX
            {
                return Err(invalid(format!(
                    "edge intent along_ppm {ppm} exceeds {ALONG_PPM_MAX}"
                )));
            }
        }
        PlacementIntent::InArea { instance, area } => {
            if project.instance(*instance).is_none() {
                return Err(invalid(format!(
                    "in_area intent references unknown instance {instance}"
                )));
            }
            if !area_ids.contains(area) {
                return Err(invalid(format!(
                    "in_area intent references unknown floorplan area {area}"
                )));
            }
        }
        PlacementIntent::Near {
            instance,
            target_instance,
            max_distance_nm,
            source,
        } => {
            if project.instance(*instance).is_none() {
                return Err(invalid(format!(
                    "near intent references unknown instance {instance}"
                )));
            }
            if project.instance(*target_instance).is_none() {
                return Err(invalid(format!(
                    "near intent references unknown target instance {target_instance}"
                )));
            }
            if instance == target_instance {
                return Err(invalid("near intent cannot target the same instance"));
            }
            if let Some(d) = max_distance_nm
                && d.get() <= 0
            {
                return Err(invalid("near intent max_distance_nm must be positive"));
            }
            check_text(source, "near intent source")?;
        }
        PlacementIntent::Block { block, area } => {
            if project.block(*block).is_none() {
                return Err(invalid(format!(
                    "block intent references unknown block {block}"
                )));
            }
            if let Some(area) = area
                && !area_ids.contains(area)
            {
                return Err(invalid(format!(
                    "block intent references unknown floorplan area {area}"
                )));
            }
        }
        PlacementIntent::Side { instance, .. } | PlacementIntent::Orientation { instance, .. } => {
            if project.instance(*instance).is_none() {
                return Err(invalid(format!(
                    "placement intent references unknown instance {instance}"
                )));
            }
        }
    }
    Ok(())
}

fn validate_intents(
    project: &Project,
    board: &SolvedBoard,
    intents: &[PlacementIntent],
    area_ids: &BTreeSet<Id>,
) -> Result<()> {
    if intents.len() > MAX_INTENTS {
        return Err(Error::Limit(format!(
            "plan: at most {MAX_INTENTS} placement intents"
        )));
    }
    for intent in intents {
        validate_intent(project, board, intent, area_ids)?;
    }
    Ok(())
}

fn validate_rough_positions(
    project: &Project,
    positions: &[crate::model::floorplan::RoughPosition],
) -> Result<()> {
    if positions.len() > MAX_ROUGH_POSITIONS {
        return Err(Error::Limit(format!(
            "plan: at most {MAX_ROUGH_POSITIONS} rough positions"
        )));
    }
    let mut seen = BTreeSet::new();
    for rp in positions {
        if project.instance(rp.instance).is_none() {
            return Err(invalid(format!(
                "rough position references unknown instance {}",
                rp.instance
            )));
        }
        if project.placement_of(rp.instance).is_some() {
            return Err(invalid(format!(
                "rough position exists for already-placed instance {}",
                rp.instance
            )));
        }
        if !seen.insert(rp.instance) {
            return Err(invalid(format!(
                "duplicate rough position for instance {}",
                rp.instance
            )));
        }
    }
    Ok(())
}

fn validate_proposals_and_decisions(project: &Project, fp: &Floorplan) -> Result<()> {
    if fp.proposals.len() > MAX_PROPOSALS {
        return Err(Error::Limit(format!(
            "plan: at most {MAX_PROPOSALS} proposals"
        )));
    }
    if fp.decisions.len() > MAX_DECISIONS {
        return Err(Error::Limit(format!(
            "plan: at most {MAX_DECISIONS} decisions"
        )));
    }
    let mut proposal_ids = BTreeSet::new();
    for p in &fp.proposals {
        if p.summary.trim().is_empty() {
            return Err(invalid(format!(
                "proposal {} summary cannot be empty",
                p.id
            )));
        }
        check_text(&p.summary, "proposal summary")?;
        for note in &p.notes_answered {
            check_text(note, "proposal note")?;
        }
        if let Some(rationale) = &p.rationale {
            check_rationale(project, rationale)?;
        }
        proposal_ids.insert(p.id);
    }
    for d in &fp.decisions {
        if !proposal_ids.contains(&d.proposal) {
            return Err(invalid(format!(
                "decision {} references unknown proposal {}",
                d.id, d.proposal
            )));
        }
        if let Some(rep) = d.replaced_by
            && !proposal_ids.contains(&rep)
        {
            return Err(invalid(format!(
                "decision {} replaced_by references unknown proposal {rep}",
                d.id
            )));
        }
        check_name(&d.by, "decision author")?;
        check_text(&d.note, "decision note")?;
    }
    Ok(())
}
