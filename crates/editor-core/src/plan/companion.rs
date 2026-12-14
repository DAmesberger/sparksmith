//! Schematic companion metadata & automatic proximity pairing (`plan::companion`).
//!
//! Derives deterministic, read-only [`CompanionLink`] records connecting
//! bypass/decoupling capacitors, crystals/oscillators, and ESD/TVS diodes to
//! their parent ICs or edge connectors:
//!
//! 1. **Priority 1 — Explicit Companion Tag (`3.5 mm`):** Any part carrying
//!    `ComponentInstance::companion_of` (e.g. `"U1"` or `"U1:VDD"`) or an
//!    effective string property named `decouples`, `near`, or `companion_of`.
//! 2. **Priority 2 — Automatic Schematic-Sheet Proximity Fallback:**
//!    - Untagged 2-pin decoupling capacitors wired between a supply rail
//!      (`+3V3`, `+5V`, `VDD`, `VCC`, `AVDD`, `VBUS`, declared power rails, …)
//!      and ground (`GND`, `AGND`, `VSS`, `0V`, …) paired with the closest
//!      multi-pin IC (`>= 4` pins) sharing that supply rail on the same
//!      schematic sheet (fallback: sole IC on that rail), `<= 4.5 mm`.
//!    - Untagged 2-pin/4-pin crystals/oscillators wired to an IC's
//!      `XTAL`/`OSC`/`XI`/`XO` pins, `<= 5.0 mm`.
//!    - Untagged ESD/TVS diodes sharing a high-speed/USB/diff-pair net with an
//!      edge connector, `<= 6.0 mm`.
//!
//! Explicit user `PlacementIntent::Near` entries and locked placements are
//! never overwritten by callers consuming these links for placement synthesis.
use crate::geometry::{Point, Transform2, distance};
use crate::ids::{Id, SheetId, TerminalId};
use crate::instances;
use crate::model::floorplan::PlacementIntent;
use crate::model::{ComponentInstance, Layer, Project};
use crate::units::{Angle, Nm};
use std::collections::{BTreeMap, BTreeSet};

/// Synthetic `Near` distance limit for explicitly tagged companions (`3.5 mm`).
pub const EXPLICIT_COMPANION_MAX_NM: i64 = 3_500_000;
/// Synthetic `Near` distance limit for inferred decoupling capacitors (`4.5 mm`).
pub const INFERRED_DECOUPLING_MAX_NM: i64 = 4_500_000;
/// Synthetic `Near` distance limit for inferred crystals/oscillators (`5.0 mm`).
pub const INFERRED_CRYSTAL_MAX_NM: i64 = 5_000_000;
/// Synthetic `Near` distance limit for inferred ESD/TVS protection diodes (`6.0 mm`).
pub const INFERRED_ESD_MAX_NM: i64 = 6_000_000;
/// Maximum allowed distance from a decoupling cap to its parent IC pin in `plan.notes` (`6.0 mm`).
pub const DECOUPLING_NOTE_LIMIT_MM: f64 = 6.0;

/// How a [`CompanionLink`] was derived from schematic metadata or topology.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CompanionKind {
    /// Explicitly tagged via `ComponentInstance::companion_of` or a
    /// `decouples`/`near`/`companion_of` property.
    ExplicitTag,
    /// Untagged 2-pin capacitor wired between a supply rail and ground.
    InferredDecoupling,
    /// Untagged 2-pin/4-pin crystal/oscillator connected to an IC XTAL/OSC pin.
    InferredCrystal,
    /// Untagged ESD/TVS diode sharing a high-speed/USB net with an edge connector.
    InferredEsd,
}

/// One derived companion relationship between a passive/companion part and its parent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompanionLink {
    /// Companion instance ID (e.g. decoupling cap `C1`, crystal `Y1`, ESD diode `D1`).
    pub instance: Id,
    /// Parent target instance ID (e.g. IC `U1` or edge connector `J1`).
    pub target_instance: Id,
    /// Optional pin or rail name hint (e.g. `"VDD"`, `"+3V3"`, `"XTAL_IN"`).
    pub pin_hint: Option<String>,
    /// Shared supply or signal net linking the companion to its parent, when known.
    pub shared_net: Option<Id>,
    /// Synthetic maximum distance limit in nanometres.
    pub max_distance_nm: Nm,
    /// Classification of how this link was derived.
    pub kind: CompanionKind,
    /// Human-readable provenance string (zero Debug formatting).
    pub source: String,
}

impl CompanionLink {
    /// Whether this link represents a decoupling/bypass capacitor relationship
    /// that should be audited by `plan.notes` against [`DECOUPLING_NOTE_LIMIT_MM`].
    pub fn is_decoupling_check(&self, project: &Project) -> bool {
        match self.kind {
            CompanionKind::InferredDecoupling => true,
            CompanionKind::ExplicitTag => project
                .instance(self.instance)
                .is_some_and(|inst| is_capacitor_instance(project, inst)),
            CompanionKind::InferredCrystal | CompanionKind::InferredEsd => false,
        }
    }
}

/// Derive all companion relationships in canonical instance-ID order.
///
/// Pure and 100% deterministic: iterates sorted `BTreeMap`/`BTreeSet` structures
/// only and breaks all distance ties by target `Id`.
pub fn derive_companion_links(project: &Project) -> Vec<CompanionLink> {
    if project.instances.is_empty() {
        return Vec::new();
    }

    // 1. Index instances by lowercase designator and collect schematic occurrences.
    let mut inst_by_des: BTreeMap<String, Id> = BTreeMap::new();
    let mut inst_by_id: BTreeMap<Id, &ComponentInstance> = BTreeMap::new();
    for inst in &project.instances {
        inst_by_id.insert(inst.id, inst);
        inst_by_des.insert(inst.designator.trim().to_ascii_lowercase(), inst.id);
    }

    let mut occs_by_inst: BTreeMap<Id, Vec<(SheetId, Point)>> = BTreeMap::new();
    for occ in &project.occurrences {
        occs_by_inst
            .entry(occ.instance)
            .or_default()
            .push((occ.sheet, occ.position.to_mm_f64()));
    }

    // 2. Collect explicit Edge-intent instances (helps identify edge connectors).
    let edge_instances: BTreeSet<Id> = project
        .floorplan
        .intents
        .iter()
        .filter_map(|intent| match intent {
            PlacementIntent::Edge { instance, .. } => Some(*instance),
            _ => None,
        })
        .collect();

    // 3. Collect declared power rails (excluding their return nets), diff-pair
    //    nets, and nets already explicitly routed via a floorplan corridor.
    let declared_power_rails: BTreeSet<Id> =
        project.floorplan.power.iter().map(|p| p.net).collect();
    let declared_return_nets: BTreeSet<Id> = project
        .floorplan
        .power
        .iter()
        .filter_map(|p| p.return_net)
        .collect();
    let mut diff_pair_nets: BTreeSet<Id> = BTreeSet::new();
    for dp in &project.rules.diff_pairs {
        diff_pair_nets.insert(dp.positive);
        diff_pair_nets.insert(dp.negative);
    }
    let mut corridor_nets: BTreeSet<Id> = BTreeSet::new();
    for lm in &project.floorplan.layers {
        for corr in &lm.corridors {
            corridor_nets.extend(super::place::expand_corridor_nets(project, corr));
        }
    }

    // 4. Index nets and per-instance terminal connections: (net_id, terminal_id, terminal_name).
    let mut net_name_by_id: BTreeMap<Id, &str> = BTreeMap::new();
    let mut insts_on_net: BTreeMap<Id, Vec<(Id, TerminalId, String)>> = BTreeMap::new();
    let mut nets_of_inst: BTreeMap<Id, Vec<(Id, TerminalId, String)>> = BTreeMap::new();

    for net in &project.nets {
        net_name_by_id.insert(net.id, net.name.as_str());
        for ep in &net.terminals {
            let term_name = inst_by_id
                .get(&ep.instance)
                .and_then(|inst| project.library.component(inst.component))
                .and_then(|comp| comp.definition.terminal(ep.terminal))
                .map(|t| t.name.clone())
                .unwrap_or_default();
            insts_on_net.entry(net.id).or_default().push((
                ep.instance,
                ep.terminal,
                term_name.clone(),
            ));
            nets_of_inst
                .entry(ep.instance)
                .or_default()
                .push((net.id, ep.terminal, term_name));
        }
    }

    // Precompute pin counts and role flags for every instance.
    let mut pin_counts: BTreeMap<Id, usize> = BTreeMap::new();
    let mut is_ic_map: BTreeMap<Id, bool> = BTreeMap::new();
    let mut is_conn_map: BTreeMap<Id, bool> = BTreeMap::new();
    for (&id, &inst) in &inst_by_id {
        let pins = electrical_pin_count(project, inst);
        pin_counts.insert(id, pins);
        let is_conn = is_connector_instance(project, inst, &edge_instances);
        is_conn_map.insert(id, is_conn);
        is_ic_map.insert(id, pins >= 4 && !is_conn);
    }

    let mut links: Vec<CompanionLink> = Vec::new();
    let mut sorted_ids: Vec<Id> = inst_by_id.keys().copied().collect();
    sorted_ids.sort_unstable();

    for id in sorted_ids {
        let Some(&inst) = inst_by_id.get(&id) else {
            continue;
        };

        // -------------------------------------------------------------------
        // Priority 1 — Explicit Companion Tag (`companion_of` or property)
        // -------------------------------------------------------------------
        let explicit_match: Option<(Id, Option<String>, String)> =
            if let Some(target) = inst.companion_of {
                inst_by_id
                    .get(&target.instance)
                    .filter(|_| target.instance != id)
                    .map(|target_inst| {
                        let pin_hint = target.terminal.and_then(|term_id| {
                            project
                                .library
                                .component(target_inst.component)
                                .and_then(|comp| comp.definition.terminal(term_id))
                                .map(|t| t.name.clone())
                        });
                        let label = match &pin_hint {
                            Some(pin) => format!("{}:{pin}", target_inst.designator),
                            None => target_inst.designator.clone(),
                        };
                        (target.instance, pin_hint, label)
                    })
            } else if let Some(raw_tag) = explicit_companion_field(project, inst)
                && let Some((target_des, pin_hint)) = parse_companion_field(&raw_tag)
                && let Some(&target_id) = inst_by_des.get(&target_des.to_ascii_lowercase())
                && target_id != id
            {
                Some((target_id, pin_hint.map(str::to_owned), raw_tag))
            } else {
                None
            };

        if let Some((target_id, pin_hint, raw_label)) = explicit_match {
            let shared_net = find_explicit_shared_net(
                id,
                target_id,
                pin_hint.as_deref(),
                &nets_of_inst,
                &net_name_by_id,
                &declared_power_rails,
                &declared_return_nets,
            );
            links.push(CompanionLink {
                instance: id,
                target_instance: target_id,
                pin_hint,
                shared_net,
                max_distance_nm: Nm::new(EXPLICIT_COMPANION_MAX_NM).unwrap_or(Nm::ZERO),
                kind: CompanionKind::ExplicitTag,
                source: format!("companion tag ({raw_label})"),
            });
            continue;
        }

        let pins = pin_counts.get(&id).copied().unwrap_or(0);
        let Some(inst_nets) = nets_of_inst.get(&id) else {
            continue;
        };

        // Collect unique connected net IDs for this instance.
        let mut unique_nets: Vec<Id> = inst_nets.iter().map(|(n, _, _)| *n).collect();
        unique_nets.sort_unstable();
        unique_nets.dedup();

        // -------------------------------------------------------------------
        // Priority 2a — Untagged 2-pin decoupling capacitor on supply + ground
        // -------------------------------------------------------------------
        if pins == 2 && unique_nets.len() == 2 && is_capacitor_instance(project, inst) {
            let n0 = unique_nets[0];
            let n1 = unique_nets[1];
            let name0 = net_name_by_id.get(&n0).copied().unwrap_or("");
            let name1 = net_name_by_id.get(&n1).copied().unwrap_or("");
            let g0 = is_ground_net(name0, &declared_return_nets, n0);
            let g1 = is_ground_net(name1, &declared_return_nets, n1);
            let s0 =
                !g0 && is_supply_net(name0, &declared_power_rails, n0, &insts_on_net, &is_ic_map);
            let s1 =
                !g1 && is_supply_net(name1, &declared_power_rails, n1, &insts_on_net, &is_ic_map);

            let supply_pair = if s0 && g1 {
                Some((n0, name0))
            } else if s1 && g0 {
                Some((n1, name1))
            } else {
                None
            };

            if let Some((supply_net, supply_name)) = supply_pair {
                // Collect multi-pin ICs sharing `supply_net`.
                let mut candidate_ics: Vec<Id> = insts_on_net
                    .get(&supply_net)
                    .into_iter()
                    .flatten()
                    .map(|(other_id, _, _)| *other_id)
                    .filter(|&other_id| {
                        other_id != id && is_ic_map.get(&other_id).copied().unwrap_or(false)
                    })
                    .collect();
                candidate_ics.sort_unstable();
                candidate_ics.dedup();

                if let Some(target_id) =
                    pick_closest_sheet_neighbor(id, &candidate_ics, &occs_by_inst, true)
                {
                    links.push(CompanionLink {
                        instance: id,
                        target_instance: target_id,
                        pin_hint: (!supply_name.is_empty()).then(|| supply_name.to_owned()),
                        shared_net: Some(supply_net),
                        max_distance_nm: Nm::new(INFERRED_DECOUPLING_MAX_NM).unwrap_or(Nm::ZERO),
                        kind: CompanionKind::InferredDecoupling,
                        source: format!("inferred decoupling on {supply_name}"),
                    });
                    continue;
                }
            }
        }

        // -------------------------------------------------------------------
        // Priority 2b — Untagged 2-pin/4-pin crystal/oscillator on XTAL/OSC pin
        // -------------------------------------------------------------------
        if (2..=4).contains(&pins) && is_crystal_instance(project, inst) {
            let mut xtal_candidates: Vec<(Id, Id, String)> = Vec::new();
            for &net_id in &unique_nets {
                let net_name = net_name_by_id.get(&net_id).copied().unwrap_or("");
                if is_ground_net(net_name, &declared_return_nets, net_id)
                    || is_supply_net(
                        net_name,
                        &declared_power_rails,
                        net_id,
                        &insts_on_net,
                        &is_ic_map,
                    )
                {
                    continue;
                }
                let net_looks_xtal = is_xtal_net_name(net_name);
                if let Some(peers) = insts_on_net.get(&net_id) {
                    for (peer_id, _, term_name) in peers {
                        if *peer_id == id || !is_ic_map.get(peer_id).copied().unwrap_or(false) {
                            continue;
                        }
                        if is_xtal_pin_name(term_name) || net_looks_xtal {
                            xtal_candidates.push((*peer_id, net_id, term_name.clone()));
                        }
                    }
                }
            }
            if !xtal_candidates.is_empty() {
                let mut candidate_ids: Vec<Id> =
                    xtal_candidates.iter().map(|(ic, _, _)| *ic).collect();
                candidate_ids.sort_unstable();
                candidate_ids.dedup();
                if let Some(target_id) =
                    pick_closest_sheet_neighbor(id, &candidate_ids, &occs_by_inst, true)
                    && let Some((_, xtal_net, pin_name)) =
                        xtal_candidates.iter().find(|(ic, _, _)| *ic == target_id)
                {
                    let target_des = inst_by_id
                        .get(&target_id)
                        .map_or("IC", |i| i.designator.as_str());
                    links.push(CompanionLink {
                        instance: id,
                        target_instance: target_id,
                        pin_hint: (!pin_name.is_empty()).then(|| pin_name.clone()),
                        shared_net: Some(*xtal_net),
                        max_distance_nm: Nm::new(INFERRED_CRYSTAL_MAX_NM).unwrap_or(Nm::ZERO),
                        kind: CompanionKind::InferredCrystal,
                        source: format!("inferred crystal for {target_des}"),
                    });
                    continue;
                }
            }
        }

        // -------------------------------------------------------------------
        // Priority 2c — Untagged ESD/TVS diode sharing HS/USB net with connector
        // -------------------------------------------------------------------
        // Skip when an explicit floorplan corridor already governs this diode's
        // inline placement along the high-speed path.
        if pins <= 8
            && is_esd_diode_instance(project, inst)
            && !unique_nets.iter().any(|n| corridor_nets.contains(n))
        {
            let mut conn_candidates: Vec<(Id, Id)> = Vec::new();
            for &net_id in &unique_nets {
                let net_name = net_name_by_id.get(&net_id).copied().unwrap_or("");
                if is_ground_net(net_name, &declared_return_nets, net_id) {
                    continue;
                }
                if !is_high_speed_or_usb_net(&diff_pair_nets, net_id, net_name) {
                    continue;
                }
                if let Some(peers) = insts_on_net.get(&net_id) {
                    for (peer_id, _, _) in peers {
                        if *peer_id != id && is_conn_map.get(peer_id).copied().unwrap_or(false) {
                            conn_candidates.push((*peer_id, net_id));
                        }
                    }
                }
            }
            if !conn_candidates.is_empty() {
                let mut candidate_ids: Vec<Id> = conn_candidates.iter().map(|(c, _)| *c).collect();
                candidate_ids.sort_unstable();
                candidate_ids.dedup();
                // Prefer connectors with explicit Edge intent or locked placement, then closest on sheet.
                let preferred: Vec<Id> = candidate_ids
                    .iter()
                    .copied()
                    .filter(|c| {
                        edge_instances.contains(c)
                            || project.placement_of(*c).is_some_and(|p| p.locked)
                    })
                    .collect();
                let pool = if preferred.is_empty() {
                    &candidate_ids
                } else {
                    &preferred
                };
                if let Some(target_id) = pick_closest_sheet_neighbor(id, pool, &occs_by_inst, true)
                    && let Some((_, hs_net)) = conn_candidates.iter().find(|(c, _)| *c == target_id)
                {
                    let target_des = inst_by_id
                        .get(&target_id)
                        .map_or("connector", |i| i.designator.as_str());
                    links.push(CompanionLink {
                        instance: id,
                        target_instance: target_id,
                        pin_hint: None,
                        shared_net: Some(*hs_net),
                        max_distance_nm: Nm::new(INFERRED_ESD_MAX_NM).unwrap_or(Nm::ZERO),
                        kind: CompanionKind::InferredEsd,
                        source: format!("inferred ESD protection for {target_des}"),
                    });
                }
            }
        }
    }

    links
}

/// Resolve matching target pad positions in datum-local mm coordinates on
/// `target_instance`'s footprint (e.g. its matching `VDD`, `+3V3`, or `XTAL`
/// pads) so placement pulls companions directly beside the matching pin(s).
pub fn target_local_pins_mm(
    project: &Project,
    target_instance: Id,
    pin_hint: Option<&str>,
    shared_net: Option<Id>,
) -> Vec<Point> {
    let Some(inst) = project.instance(target_instance) else {
        return Vec::new();
    };
    let Ok(resolved) = instances::resolve(&project.library, inst) else {
        return Vec::new();
    };
    let Some(physical) = resolved.physical else {
        return Vec::new();
    };
    let component = &resolved.component.definition;
    let footprint = &physical.footprint.definition;
    let binding = &physical.binding.definition;
    let datum = &footprint.datum;
    let to_datum =
        Transform2::translation([-datum.offset()[0], -datum.offset()[1]]).then(&Transform2 {
            translate: [0.0, 0.0],
            rotation_deg: -datum.rotation_deg(),
            mirror: false,
        });

    let mut term_by_pad_idx: Vec<(TerminalId, Point)> = Vec::new();
    for pad in &footprint.pads {
        if let Some(pkg_term) = pad.terminal
            && let Some(term_id) = binding.terminal_of(pkg_term)
        {
            term_by_pad_idx.push((term_id, to_datum.apply(pad.position())));
        }
    }
    if term_by_pad_idx.is_empty() {
        return Vec::new();
    }

    // 1. Match explicit pin hint against terminal names (exact first, then contains).
    let mut matched: Vec<Point> = Vec::new();
    if let Some(hint) = pin_hint.map(str::trim).filter(|s| !s.is_empty()) {
        for &(term_id, pt) in &term_by_pad_idx {
            if let Some(term) = component.terminal(term_id)
                && term.name.trim().eq_ignore_ascii_case(hint)
            {
                matched.push(pt);
            }
        }
        if matched.is_empty() {
            let hint_upper = hint.to_ascii_uppercase();
            for &(term_id, pt) in &term_by_pad_idx {
                if let Some(term) = component.terminal(term_id)
                    && term.name.to_ascii_uppercase().contains(&hint_upper)
                {
                    matched.push(pt);
                }
            }
        }
    }

    // 2. Match pads wired to `shared_net`.
    if matched.is_empty()
        && let Some(net_id) = shared_net
        && let Some(net) = project.nets.iter().find(|n| n.id == net_id)
    {
        let net_terms: BTreeSet<TerminalId> = net
            .terminals
            .iter()
            .filter(|ep| ep.instance == target_instance)
            .map(|ep| ep.terminal)
            .collect();
        for &(term_id, pt) in &term_by_pad_idx {
            if net_terms.contains(&term_id) {
                matched.push(pt);
            }
        }
    }

    matched.sort_by(|a, b| a[0].total_cmp(&b[0]).then_with(|| a[1].total_cmp(&b[1])));
    matched.dedup_by(|a, b| distance(*a, *b) < 1e-4);
    matched
}

/// Transform `local_pins` of a target part into world mm coordinates for a
/// given `(target_pos_mm, target_rot, target_side)`.
pub fn target_world_pins_mm(
    target_pos_mm: Point,
    target_rot: Angle,
    target_side: Layer,
    local_pins: &[Point],
) -> Vec<Point> {
    if local_pins.is_empty() {
        return Vec::new();
    }
    let tr = Transform2 {
        translate: target_pos_mm,
        rotation_deg: target_rot.to_degrees_f64(),
        mirror: target_side == Layer::Bottom,
    };
    local_pins.iter().map(|&p| tr.apply(p)).collect()
}

/// Distance from `part_pos_mm` to the nearest matching pin on the target part
/// (or to `target_pos_mm` when the target has no resolved matching pins).
pub fn distance_to_target_pin_or_center(
    part_pos_mm: Point,
    target_pos_mm: Point,
    target_rot: Angle,
    target_side: Layer,
    local_pins: &[Point],
) -> f64 {
    if local_pins.is_empty() {
        return distance(part_pos_mm, target_pos_mm);
    }
    let tr = Transform2 {
        translate: target_pos_mm,
        rotation_deg: target_rot.to_degrees_f64(),
        mirror: target_side == Layer::Bottom,
    };
    local_pins
        .iter()
        .map(|&p| distance(part_pos_mm, tr.apply(p)))
        .fold(f64::INFINITY, f64::min)
}

/// Check whether `inst` carries an explicit companion tag in an effective
/// component field named `decouples`, `near`, or `companion_of`.
fn explicit_companion_field(project: &Project, inst: &ComponentInstance) -> Option<String> {
    let effective = instances::effective_fields(&project.library, inst).ok()?;
    for field in effective {
        let key = field.label.trim().to_ascii_lowercase();
        if matches!(key.as_str(), "decouples" | "near" | "companion_of")
            && let Some(text) = field.text
        {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// Parse a free-form component field like `"U1"` or `"U1:VDD"` into
/// `(designator, optional_pin_hint)`.
fn parse_companion_field(raw: &str) -> Option<(&str, Option<&str>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((des, pin)) = trimmed.split_once(':') {
        let des = des.trim();
        let pin = pin.trim();
        if des.is_empty() || pin.is_empty() {
            return None;
        }
        Some((des, Some(pin)))
    } else {
        Some((trimmed, None))
    }
}

fn find_explicit_shared_net(
    inst_id: Id,
    target_id: Id,
    pin_hint: Option<&str>,
    nets_of_inst: &BTreeMap<Id, Vec<(Id, TerminalId, String)>>,
    net_name_by_id: &BTreeMap<Id, &str>,
    declared_power_rails: &BTreeSet<Id>,
    declared_return_nets: &BTreeSet<Id>,
) -> Option<Id> {
    let inst_nets: BTreeSet<Id> = nets_of_inst
        .get(&inst_id)
        .into_iter()
        .flatten()
        .map(|(n, _, _)| *n)
        .collect();
    let target_entries = nets_of_inst.get(&target_id)?;

    // 1. If pin_hint matches a target terminal name or net name, prefer that net.
    if let Some(hint) = pin_hint.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((net_id, _, _)) = target_entries
            .iter()
            .find(|(_, _, tname)| tname.trim().eq_ignore_ascii_case(hint))
        {
            return Some(*net_id);
        }
        if let Some((net_id, _, _)) = target_entries.iter().find(|(n, _, _)| {
            net_name_by_id
                .get(n)
                .is_some_and(|name| name.trim().eq_ignore_ascii_case(hint))
        }) {
            return Some(*net_id);
        }
    }

    // 2. Otherwise prefer a shared non-ground net (supply net first).
    let mut shared_supply = None;
    let mut shared_other = None;
    for &(net_id, _, _) in target_entries {
        if !inst_nets.contains(&net_id) {
            continue;
        }
        let name = net_name_by_id.get(&net_id).copied().unwrap_or("");
        if is_ground_net(name, declared_return_nets, net_id) {
            continue;
        }
        if declared_power_rails.contains(&net_id) || is_supply_net_name(name) {
            shared_supply.get_or_insert(net_id);
        } else {
            shared_other.get_or_insert(net_id);
        }
    }
    shared_supply.or(shared_other)
}

/// Pick the closest candidate sharing a schematic sheet with `instance`; if
/// none shares a sheet and `allow_sole_fallback` is true, fall back to the
/// unique candidate when `candidates.len() == 1`.
fn pick_closest_sheet_neighbor(
    instance: Id,
    candidates: &[Id],
    occs_by_inst: &BTreeMap<Id, Vec<(SheetId, Point)>>,
    allow_sole_fallback: bool,
) -> Option<Id> {
    if candidates.is_empty() {
        return None;
    }
    let mut best: Option<(f64, Id)> = None;
    if let Some(src_occs) = occs_by_inst.get(&instance) {
        for &cand in candidates {
            let Some(dst_occs) = occs_by_inst.get(&cand) else {
                continue;
            };
            let mut min_d = f64::INFINITY;
            for &(s_sheet, s_pt) in src_occs {
                for &(d_sheet, d_pt) in dst_occs {
                    if s_sheet == d_sheet {
                        min_d = min_d.min(distance(s_pt, d_pt));
                    }
                }
            }
            if min_d.is_finite() {
                let better = match best {
                    None => true,
                    Some((bd, bid)) => {
                        min_d < bd - 1e-6 || ((min_d - bd).abs() <= 1e-6 && cand < bid)
                    }
                };
                if better {
                    best = Some((min_d, cand));
                }
            }
        }
    }
    if let Some((_, id)) = best {
        return Some(id);
    }
    if allow_sole_fallback && candidates.len() == 1 {
        return Some(candidates[0]);
    }
    None
}

fn electrical_pin_count(project: &Project, inst: &ComponentInstance) -> usize {
    let Ok(resolved) = instances::resolve(&project.library, inst) else {
        return 0;
    };
    let term_count = resolved
        .component
        .definition
        .terminals
        .iter()
        .filter(|t| t.is_electrical())
        .count();
    let pad_count = resolved
        .physical
        .map_or(0, |p| p.footprint.definition.pads.len());
    term_count.max(pad_count)
}

pub(crate) fn is_capacitor_instance(project: &Project, inst: &ComponentInstance) -> bool {
    let des = inst.designator.trim().to_ascii_uppercase();
    if des.starts_with('C')
        && des
            .as_bytes()
            .get(1)
            .is_some_and(|b| b.is_ascii_digit() || *b == b'_')
    {
        return true;
    }
    if let Some(comp) = project.library.component(inst.component) {
        let name = comp.meta.name.to_ascii_lowercase();
        if name.contains("capacitor")
            || name.contains("mlcc")
            || name == "cap"
            || name.starts_with("cap ")
            || name.starts_with("cap_")
            || name.starts_with("cap-")
        {
            return true;
        }
    }
    false
}

fn is_crystal_instance(project: &Project, inst: &ComponentInstance) -> bool {
    let des = inst.designator.trim().to_ascii_uppercase();
    if ((des.starts_with('Y') || des.starts_with('X'))
        && des
            .as_bytes()
            .get(1)
            .is_some_and(|b| b.is_ascii_digit() || *b == b'_'))
        || des.starts_with("XTAL")
        || des.starts_with("OSC")
    {
        return true;
    }
    if let Some(comp) = project.library.component(inst.component) {
        let name = comp.meta.name.to_ascii_lowercase();
        if name.contains("crystal")
            || name.contains("xtal")
            || name.contains("oscillator")
            || name.contains("resonator")
        {
            return true;
        }
    }
    false
}

fn is_esd_diode_instance(project: &Project, inst: &ComponentInstance) -> bool {
    let des = inst.designator.trim().to_ascii_uppercase();
    if (des.starts_with('D')
        && des
            .as_bytes()
            .get(1)
            .is_some_and(|b| b.is_ascii_digit() || *b == b'_'))
        || des.starts_with("TVS")
        || des.starts_with("ESD")
    {
        return true;
    }
    if let Some(comp) = project.library.component(inst.component) {
        let name = comp.meta.name.to_ascii_lowercase();
        if name.contains("esd") || name.contains("tvs") {
            return true;
        }
    }
    false
}

fn is_connector_instance(
    project: &Project,
    inst: &ComponentInstance,
    edge_instances: &BTreeSet<Id>,
) -> bool {
    if edge_instances.contains(&inst.id) {
        return true;
    }
    let des = inst.designator.trim().to_ascii_uppercase();
    if ((des.starts_with('J') || des.starts_with('P'))
        && des
            .as_bytes()
            .get(1)
            .is_some_and(|b| b.is_ascii_digit() || *b == b'_'))
        || des.starts_with("CON")
        || des.starts_with("CN")
        || des.starts_with("USB")
        || des.starts_with("HDR")
    {
        return true;
    }
    if let Some(comp) = project.library.component(inst.component) {
        let name = comp.meta.name.to_ascii_lowercase();
        if name.contains("connector")
            || name.contains("receptacle")
            || name.contains("header")
            || name.contains("jack")
            || name.contains("usb")
        {
            return true;
        }
    }
    false
}

fn is_ground_net(name: &str, declared_return_nets: &BTreeSet<Id>, net_id: Id) -> bool {
    if declared_return_nets.contains(&net_id) {
        return true;
    }
    let u = name.trim().to_ascii_uppercase();
    if u.is_empty() {
        return false;
    }
    matches!(
        u.as_str(),
        "GND"
            | "AGND"
            | "DGND"
            | "PGND"
            | "SGND"
            | "CGND"
            | "EGND"
            | "FGND"
            | "VGND"
            | "GNDA"
            | "GNDD"
            | "GNDP"
            | "VSS"
            | "AVSS"
            | "DVSS"
            | "PVSS"
            | "0V"
            | "GROUND"
            | "COM"
    ) || u.starts_with("GND_")
        || u.ends_with("_GND")
        || u.starts_with("VSS_")
        || u.ends_with("_VSS")
        || u.starts_with("AGND_")
        || u.starts_with("DGND_")
        || u.starts_with("PGND_")
}

fn is_supply_net(
    name: &str,
    declared_power_rails: &BTreeSet<Id>,
    net_id: Id,
    insts_on_net: &BTreeMap<Id, Vec<(Id, TerminalId, String)>>,
    is_ic_map: &BTreeMap<Id, bool>,
) -> bool {
    if declared_power_rails.contains(&net_id) || is_supply_net_name(name) {
        return true;
    }
    // Also recognize unnamed/custom supply rails wired directly to an IC's power pin.
    insts_on_net.get(&net_id).is_some_and(|peers| {
        peers.iter().any(|(peer_id, _, term_name)| {
            is_ic_map.get(peer_id).copied().unwrap_or(false) && is_supply_pin_name(term_name)
        })
    })
}

fn is_supply_net_name(name: &str) -> bool {
    let u = name.trim().to_ascii_uppercase();
    if u.is_empty() {
        return false;
    }
    if (u.starts_with('+') || u.starts_with('-'))
        && u.as_bytes()
            .get(1)
            .is_some_and(|b| b.is_ascii_digit() || *b == b'V')
    {
        return true;
    }
    const PREFIXES: &[&str] = &[
        "VDD", "VCC", "VBUS", "VBAT", "VSYS", "VIN", "VOUT", "VREG", "VREF", "AVDD", "AVCC",
        "DVDD", "DVCC", "PVDD", "PVCC", "IOVDD", "VCORE", "VANA", "VDIG", "VEXT", "VUSB", "V3V3",
        "V5V", "V1V8", "V1V2", "V2V5", "V12V", "PWR",
    ];
    if PREFIXES.iter().any(|p| u.starts_with(p)) {
        return true;
    }
    // Numeric rail names such as "3V3", "3.3V", "5V", "1V8", "12V".
    let bytes = u.as_bytes();
    if bytes.first().is_some_and(u8::is_ascii_digit) && u.contains('V') {
        let rest_valid = u
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'V' || b == b'.' || b == b'_');
        if rest_valid {
            return true;
        }
    }
    false
}

fn is_supply_pin_name(name: &str) -> bool {
    let u = name.trim().to_ascii_uppercase();
    if u.is_empty() {
        return false;
    }
    const PREFIXES: &[&str] = &[
        "VDD", "VCC", "AVDD", "AVCC", "DVDD", "DVCC", "PVDD", "PVCC", "IOVDD", "VCORE", "VBAT",
        "VBUS", "VIN", "VOUT", "VREF", "VREG", "VSYS",
    ];
    PREFIXES.iter().any(|p| u.starts_with(p))
}

fn is_xtal_pin_name(name: &str) -> bool {
    let u = name.trim().to_ascii_uppercase();
    if u.is_empty() {
        return false;
    }
    matches!(
        u.as_str(),
        "XI" | "XO"
            | "XIN"
            | "XOUT"
            | "XTAL"
            | "XTAL1"
            | "XTAL2"
            | "XTAL_IN"
            | "XTAL_OUT"
            | "OSC"
            | "OSC1"
            | "OSC2"
            | "OSCIN"
            | "OSCOUT"
            | "OSC_IN"
            | "OSC_OUT"
            | "CLKIN"
            | "CLKOUT"
            | "HFXIN"
            | "HFXOUT"
            | "LFXIN"
            | "LFXOUT"
            | "HSE_IN"
            | "HSE_OUT"
            | "LSE_IN"
            | "LSE_OUT"
    ) || u.contains("XTAL")
        || u.contains("OSCIN")
        || u.contains("OSCOUT")
        || u.contains("OSC_IN")
        || u.contains("OSC_OUT")
}

fn is_xtal_net_name(name: &str) -> bool {
    let u = name.trim().to_ascii_uppercase();
    u.contains("XTAL")
        || u.contains("OSC_IN")
        || u.contains("OSC_OUT")
        || u.contains("OSCIN")
        || u.contains("OSCOUT")
        || u.contains("XIN")
        || u.contains("XOUT")
}

fn is_high_speed_or_usb_net(diff_pair_nets: &BTreeSet<Id>, net_id: Id, name: &str) -> bool {
    if diff_pair_nets.contains(&net_id) {
        return true;
    }
    let u = name.trim().to_ascii_uppercase();
    if u.is_empty() {
        return false;
    }
    if u.contains("USB")
        || u.contains("D+")
        || u.contains("D-")
        || u.contains("HDMI")
        || u.contains("ETH")
        || u.contains("MDI")
        || u.contains("RS485")
        || u.contains("CANH")
        || u.contains("CANL")
        || u.contains("SDIO")
        || u.contains("SWD")
        || u.contains("TX+")
        || u.contains("TX-")
        || u.contains("RX+")
        || u.contains("RX-")
        || u.contains("VBUS")
    {
        return true;
    }
    u.split(['_', '-', '/', ' '])
        .any(|tok| matches!(tok, "DP" | "DM" | "CC1" | "CC2" | "SBU1" | "SBU2"))
}
