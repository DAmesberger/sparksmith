//! Signal-only hypergraph community clustering, canonical datasheet hardware
//! motif detection/sub-layout, and deterministic Fiduccia-Mattheyses multi-sheet
//! partitioning for publication-grade schematics.
//!
//! All data structures use `BTreeMap`/`BTreeSet` and deterministic tie-breaking
//! so repeated runs produce bit-exact identical communities and coordinates.
use super::auto_layout::{
    COMPANION_GAP_MM, GRID_MM, NetInfo, PassiveOrientation, PlacementPoseMap, SYMBOL_MARGIN_MM,
    ZERO_NM, bounds_overlap, choose_passive_rotation, component_text_haystack,
    desired_passive_orientation, has_any, is_connector_prefix, is_passive_two_pin, placed_unit_at,
    snap_mm, snap_point_grid, translate_bounds, unit_full_bounds,
};
use super::{PlacedUnit, Result, labels};
use crate::geometry::{Bounds, Point};
use crate::ids::{Id, SheetId};
use crate::instances;
use crate::library::Rotation;
use crate::model::Project;
use std::collections::{BTreeMap, BTreeSet};

/// High-fanout net degree cutoff for excluding global buses/rails from local
/// community clustering.
const HIGH_FANOUT_CUTOFF: usize = 6;

/// Canonical datasheet hardware motif recognized before general clustering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum HardwareMotifKind {
    /// Buck / Boost / LDO power stage:
    /// `VIN caps` left -> `Converter IC` -> `SW -> Inductor -> VOUT` right,
    /// feedback divider tucked underneath, `GND` down.
    PowerStage {
        converter: Id,
        input_caps: Vec<Id>,
        inductor: Option<Id>,
        catch_diode: Option<Id>,
        fb_top: Option<Id>,
        fb_bot: Option<Id>,
        output_caps: Vec<Id>,
    },
    /// MCU + Crystal + Load Caps + Symmetric Vertical Decoupling Comb (`+VDD`
    /// top rail / `GND` bottom rail).
    McuCoreWithComb {
        mcu: Id,
        crystal: Option<Id>,
        load_caps: Vec<Id>,
        decap_comb: Vec<Id>,
    },
    /// Differential transceiver / PHY + twin series resistors + ESD + connector
    /// arranged in parallel horizontal lanes (`DP/DM`, `CAN_H/L`, `RS485_A/B`).
    DiffPairLane {
        transceiver: Option<Id>,
        series_p: Option<Id>,
        series_n: Option<Id>,
        esd: Option<Id>,
        connector: Option<Id>,
        pair_name: String,
    },
}

/// One detected hardware motif with its member set and readable title.
#[derive(Clone, Debug)]
pub(super) struct DetectedMotif {
    pub kind: HardwareMotifKind,
    pub members: BTreeSet<Id>,
    pub name: String,
}

/// Area and membership descriptor for Fiduccia-Mattheyses multi-sheet cutting.
#[derive(Clone, Debug)]
pub(super) struct CommunitySlice {
    pub index: usize,
    pub instances: BTreeSet<Id>,
    pub area_mm2: f64,
    /// Preferred left-to-right rank so FM preserves natural flow across sheets.
    pub rank: usize,
}

/// Detect canonical hardware motifs on `sheet_instances` (excluding rigid blocks).
///
/// Only claims instances that are not already in a different explicit `Block`
/// from the motif's primary anchor so user-defined blocks are never fractured.
pub(super) fn detect_hardware_motifs(
    project: &Project,
    sheet_instances: &BTreeSet<Id>,
    rigid_instances: &BTreeSet<Id>,
    net_infos: &[NetInfo],
) -> Vec<DetectedMotif> {
    let mut claimed: BTreeSet<Id> = rigid_instances.clone();
    let mut motifs = Vec::new();

    // Index nets touching each instance: `(net_idx, is_power, is_ground)`.
    let mut nets_of_inst: BTreeMap<Id, Vec<usize>> = BTreeMap::new();
    for (ni, net) in net_infos.iter().enumerate() {
        let mut seen = BTreeSet::new();
        for ep in &net.sheet_terminals {
            if seen.insert(ep.instance) {
                nets_of_inst.entry(ep.instance).or_default().push(ni);
            }
        }
    }

    let same_or_free_block = |anchor: Id, cand: Id| -> bool {
        let b_anchor = instances::blocks::block_of(project, anchor).map(|b| b.id);
        let b_cand = instances::blocks::block_of(project, cand).map(|b| b.id);
        match (b_anchor, b_cand) {
            (Some(a), Some(b)) => a == b,
            (Some(_), None) | (None, None) => true,
            (None, Some(_)) => false,
        }
    };

    // -----------------------------------------------------------------------
    // 1. Power Stage Motifs (Buck / Boost / LDO)
    // -----------------------------------------------------------------------
    for &inst_id in sheet_instances {
        if claimed.contains(&inst_id) {
            continue;
        }
        let Some(inst) = project.drawing_instance(inst_id) else {
            continue;
        };
        let (prefix, hay, pin_names) = component_text_haystack(project, inst);
        let is_ic = matches!(prefix.as_str(), "U" | "IC" | "VR" | "REG" | "PS");
        let pin_set: BTreeSet<&str> = pin_names.iter().map(String::as_str).collect();
        let has_reg_pins = (pin_set.contains("VIN") || pin_set.contains("IN"))
            && (pin_set.contains("SW")
                || pin_set.contains("LX")
                || pin_set.contains("VOUT")
                || pin_set.contains("OUT")
                || pin_set.contains("FB")
                || pin_set.contains("ADJ"));
        let is_reg = is_ic
            && (has_any(
                &hay,
                &[
                    "buck",
                    "boost",
                    "ldo",
                    "regulator",
                    "converter",
                    "pmic",
                    "dcdc",
                    "tps",
                    "lm25",
                    "mp15",
                    "ams1117",
                ],
            ) || has_reg_pins);
        if !is_reg {
            continue;
        }

        let Some(conv_nets) = nets_of_inst.get(&inst_id) else {
            continue;
        };

        // Find SW net, FB net, VIN net, and VOUT net.
        let mut sw_net: Option<usize> = None;
        let mut fb_net: Option<usize> = None;
        let mut vin_net: Option<usize> = None;
        let mut vout_net: Option<usize> = None;

        for &ni in conv_nets {
            let net = &net_infos[ni];
            let up = net.label_name.to_ascii_uppercase();
            if !net.is_power
                && (up == "SW" || up == "LX" || up.ends_with("_SW") || up.contains("BUCK_SW"))
            {
                sw_net = Some(ni);
            } else if !net.is_power
                && (up == "FB" || up == "VFB" || up == "ADJ" || up.ends_with("_FB"))
            {
                fb_net = Some(ni);
            }
        }
        // Also inspect converter's own terminal names to identify VIN / SW / FB / VOUT nets.
        if let Some(comp) = project.library.component(inst.component) {
            for term in &comp.definition.terminals {
                let t_up = term.name.trim().to_ascii_uppercase();
                let ep = crate::ids::Endpoint {
                    instance: inst_id,
                    terminal: term.id,
                };
                let net_idx = net_infos
                    .iter()
                    .position(|n| n.sheet_terminals.contains(&ep));
                let Some(ni) = net_idx else {
                    continue;
                };
                if sw_net.is_none() && (t_up == "SW" || t_up == "LX" || t_up == "PH") {
                    sw_net = Some(ni);
                } else if fb_net.is_none() && (t_up == "FB" || t_up == "VFB" || t_up == "ADJ") {
                    fb_net = Some(ni);
                } else if vin_net.is_none() && (t_up == "VIN" || t_up == "IN" || t_up == "PVIN") {
                    vin_net = Some(ni);
                } else if vout_net.is_none()
                    && (t_up == "VOUT" || t_up == "OUT" || t_up == "REG_OUT")
                {
                    vout_net = Some(ni);
                }
            }
        }

        let mut inductor: Option<Id> = None;
        let mut catch_diode: Option<Id> = None;
        if let Some(sni) = sw_net {
            for ep in &net_infos[sni].sheet_terminals {
                if ep.instance == inst_id
                    || claimed.contains(&ep.instance)
                    || !same_or_free_block(inst_id, ep.instance)
                {
                    continue;
                }
                let Some(c_inst) = project.drawing_instance(ep.instance) else {
                    continue;
                };
                let (cp, ch, _) = component_text_haystack(project, c_inst);
                if inductor.is_none()
                    && (cp == "L" || has_any(&ch, &["inductor", "choke"]))
                    && is_passive_two_pin(project, c_inst)
                {
                    inductor = Some(ep.instance);
                    // Derive VOUT net from the inductor's other terminal!
                    if vout_net.is_none()
                        && let Some(l_nets) = nets_of_inst.get(&ep.instance)
                    {
                        vout_net = l_nets
                            .iter()
                            .copied()
                            .find(|&ni| ni != sni && !net_infos[ni].is_ground);
                    }
                } else if catch_diode.is_none()
                    && (cp == "D" || has_any(&ch, &["diode", "schottky"]))
                    && is_passive_two_pin(project, c_inst)
                {
                    catch_diode = Some(ep.instance);
                }
            }
        }

        let mut fb_top: Option<Id> = None;
        let mut fb_bot: Option<Id> = None;
        if let Some(fni) = fb_net {
            for ep in &net_infos[fni].sheet_terminals {
                if ep.instance == inst_id
                    || claimed.contains(&ep.instance)
                    || !same_or_free_block(inst_id, ep.instance)
                {
                    continue;
                }
                let Some(c_inst) = project.drawing_instance(ep.instance) else {
                    continue;
                };
                if !is_passive_two_pin(project, c_inst) {
                    continue;
                }
                let c_nets = nets_of_inst
                    .get(&ep.instance)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let to_gnd = c_nets.iter().any(|&ni| net_infos[ni].is_ground);
                if to_gnd && fb_bot.is_none() {
                    fb_bot = Some(ep.instance);
                } else if !to_gnd && fb_top.is_none() {
                    fb_top = Some(ep.instance);
                }
            }
        }

        // Collect input caps (bridging VIN <-> GND) and output caps (bridging VOUT <-> GND)
        // belonging to the same block or explicitly companion_of the converter.
        let mut input_caps = Vec::new();
        let mut output_caps = Vec::new();
        let conv_block = instances::blocks::block_of(project, inst_id).map(|b| b.id);
        for &cid in sheet_instances {
            if cid == inst_id
                || claimed.contains(&cid)
                || Some(cid) == inductor
                || Some(cid) == catch_diode
                || Some(cid) == fb_top
                || Some(cid) == fb_bot
            {
                continue;
            }
            let Some(c_inst) = project.drawing_instance(cid) else {
                continue;
            };
            let (cp, ch, _) = component_text_haystack(project, c_inst);
            if !(cp == "C" || has_any(&ch, &["cap"])) || !is_passive_two_pin(project, c_inst) {
                continue;
            }
            let c_block = instances::blocks::block_of(project, cid).map(|b| b.id);
            let explicit_owner = c_inst.companion_of.is_some_and(|t| t.instance == inst_id);
            let same_block = conv_block.is_some() && conv_block == c_block;
            let unblocked_near =
                conv_block.is_none() && c_block.is_none() && c_inst.companion_of.is_none();
            if !(explicit_owner || same_block || unblocked_near) {
                continue;
            }
            let c_nets = nets_of_inst.get(&cid).map(Vec::as_slice).unwrap_or(&[]);
            if !c_nets.iter().any(|&ni| net_infos[ni].is_ground) {
                continue;
            }
            if vin_net.is_some_and(|vni| c_nets.contains(&vni))
                && (explicit_owner || same_block || input_caps.len() < 2)
            {
                input_caps.push(cid);
            } else if vout_net.is_some_and(|oni| c_nets.contains(&oni))
                && (explicit_owner || same_block || output_caps.len() < 2)
            {
                output_caps.push(cid);
            }
        }

        // Only emit PowerStage motif when at least 1 supporting passive exists.
        let support_count = usize::from(inductor.is_some())
            + usize::from(catch_diode.is_some())
            + usize::from(fb_top.is_some())
            + usize::from(fb_bot.is_some())
            + input_caps.len()
            + output_caps.len();
        if support_count == 0 {
            continue;
        }

        let mut members = BTreeSet::new();
        members.insert(inst_id);
        members.extend(input_caps.iter().copied());
        members.extend(inductor);
        members.extend(catch_diode);
        members.extend(fb_top);
        members.extend(fb_bot);
        members.extend(output_caps.iter().copied());
        claimed.extend(members.iter().copied());

        motifs.push(DetectedMotif {
            name: format!("Power Stage ({})", inst.designator),
            kind: HardwareMotifKind::PowerStage {
                converter: inst_id,
                input_caps,
                inductor,
                catch_diode,
                fb_top,
                fb_bot,
                output_caps,
            },
            members,
        });
    }

    // -----------------------------------------------------------------------
    // 2. MCU + Crystal + Symmetric Decoupling Comb Motifs
    // -----------------------------------------------------------------------
    for &inst_id in sheet_instances {
        if claimed.contains(&inst_id) {
            continue;
        }
        let Some(inst) = project.drawing_instance(inst_id) else {
            continue;
        };
        let (prefix, hay, _) = component_text_haystack(project, inst);
        let pin_count = project.library.component(inst.component).map_or(0, |c| {
            c.definition
                .terminals
                .iter()
                .filter(|t| t.is_electrical())
                .count()
        });
        let is_mcu = (matches!(prefix.as_str(), "U" | "IC") && pin_count >= 6)
            || has_any(
                &hay,
                &[
                    "mcu",
                    "stm32",
                    "esp32",
                    "rp2040",
                    "nrf",
                    "cpu",
                    "fpga",
                    "microcontroller",
                ],
            );
        if !is_mcu {
            continue;
        }

        let mcu_block = instances::blocks::block_of(project, inst_id).map(|b| b.id);
        let mcu_nets = nets_of_inst.get(&inst_id).map(Vec::as_slice).unwrap_or(&[]);

        // Find crystal connected via signal net to this MCU.
        let mut crystal: Option<Id> = None;
        for &ni in mcu_nets {
            let net = &net_infos[ni];
            if net.is_power || net.sheet_terminals.len() > 4 {
                continue;
            }
            for ep in &net.sheet_terminals {
                if ep.instance == inst_id
                    || claimed.contains(&ep.instance)
                    || !same_or_free_block(inst_id, ep.instance)
                {
                    continue;
                }
                let Some(c_inst) = project.drawing_instance(ep.instance) else {
                    continue;
                };
                let (cp, ch, _) = component_text_haystack(project, c_inst);
                if matches!(cp.as_str(), "Y" | "XTAL" | "OSC")
                    || c_inst.designator.to_ascii_uppercase().starts_with('Y')
                    || has_any(&ch, &["crystal", "xtal", "oscillator", "resonator"])
                {
                    crystal = Some(ep.instance);
                    break;
                }
            }
            if crystal.is_some() {
                break;
            }
        }

        // Find load capacitors tied to the crystal's signal nets and GND.
        let mut load_caps = Vec::new();
        if let Some(xtal_id) = crystal
            && let Some(x_nets) = nets_of_inst.get(&xtal_id)
        {
            for &ni in x_nets {
                let net = &net_infos[ni];
                if net.is_power {
                    continue;
                }
                for ep in &net.sheet_terminals {
                    if ep.instance == xtal_id
                        || ep.instance == inst_id
                        || claimed.contains(&ep.instance)
                        || load_caps.contains(&ep.instance)
                        || !same_or_free_block(inst_id, ep.instance)
                    {
                        continue;
                    }
                    let Some(c_inst) = project.drawing_instance(ep.instance) else {
                        continue;
                    };
                    let (cp, ch, _) = component_text_haystack(project, c_inst);
                    let c_nets = nets_of_inst
                        .get(&ep.instance)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    if (cp == "C" || has_any(&ch, &["cap"]))
                        && is_passive_two_pin(project, c_inst)
                        && c_nets.iter().any(|&cni| net_infos[cni].is_ground)
                    {
                        load_caps.push(ep.instance);
                    }
                }
            }
        }

        // Find symmetric decoupling capacitor bank (>= 1 explicit companion_of or same-block
        // supply-to-GND capacitors for this MCU).
        let mcu_supply_nets: BTreeSet<usize> = mcu_nets
            .iter()
            .copied()
            .filter(|&ni| net_infos[ni].is_power && !net_infos[ni].is_ground)
            .collect();
        let mut decap_comb = Vec::new();
        for &cid in sheet_instances {
            if cid == inst_id
                || claimed.contains(&cid)
                || Some(cid) == crystal
                || load_caps.contains(&cid)
            {
                continue;
            }
            let Some(c_inst) = project.drawing_instance(cid) else {
                continue;
            };
            let (cp, ch, _) = component_text_haystack(project, c_inst);
            if !(cp == "C" || has_any(&ch, &["cap"])) || !is_passive_two_pin(project, c_inst) {
                continue;
            }
            let c_nets = nets_of_inst.get(&cid).map(Vec::as_slice).unwrap_or(&[]);
            let has_gnd = c_nets.iter().any(|&ni| net_infos[ni].is_ground);
            let shares_supply = c_nets.iter().any(|ni| mcu_supply_nets.contains(ni));
            if !(has_gnd && shares_supply) {
                continue;
            }
            let explicit_owner = c_inst.companion_of.is_some_and(|t| t.instance == inst_id);
            let c_block = instances::blocks::block_of(project, cid).map(|b| b.id);
            let same_block = mcu_block.is_some() && mcu_block == c_block;
            let free_unowned =
                c_inst.companion_of.is_none() && c_block.is_none() && mcu_block.is_none();
            if explicit_owner || same_block || free_unowned {
                decap_comb.push(cid);
            }
        }
        decap_comb.sort_unstable();

        if crystal.is_none() && decap_comb.len() < 2 {
            continue;
        }

        let mut members = BTreeSet::new();
        members.insert(inst_id);
        members.extend(crystal);
        members.extend(load_caps.iter().copied());
        members.extend(decap_comb.iter().copied());
        claimed.extend(members.iter().copied());

        motifs.push(DetectedMotif {
            name: format!("MCU Core ({})", inst.designator),
            kind: HardwareMotifKind::McuCoreWithComb {
                mcu: inst_id,
                crystal,
                load_caps,
                decap_comb,
            },
            members,
        });
    }

    // -----------------------------------------------------------------------
    // 3. Diff-Pair / Transceiver + Series R + ESD + Connector Lanes
    // -----------------------------------------------------------------------
    let diff_pairs = detect_diff_pair_nets(net_infos);
    for (pair_name, p_ni, n_ni) in diff_pairs {
        let p_insts: BTreeSet<Id> = net_infos[p_ni]
            .sheet_terminals
            .iter()
            .map(|ep| ep.instance)
            .filter(|id| !claimed.contains(id))
            .collect();
        let n_insts: BTreeSet<Id> = net_infos[n_ni]
            .sheet_terminals
            .iter()
            .map(|ep| ep.instance)
            .filter(|id| !claimed.contains(id))
            .collect();

        let shared: Vec<Id> = p_insts.intersection(&n_insts).copied().collect();
        let mut transceiver: Option<Id> = None;
        let mut esd: Option<Id> = None;
        let mut connector: Option<Id> = None;

        for id in &shared {
            let Some(inst) = project.drawing_instance(*id) else {
                continue;
            };
            let (prefix, hay, _) = component_text_haystack(project, inst);
            if esd.is_none() && has_any(&hay, &["esd", "tvs", "usblc", "prtr", "sm712", "protect"])
            {
                esd = Some(*id);
            } else if connector.is_none()
                && is_connector_prefix(&prefix, &inst.designator.to_ascii_uppercase())
            {
                connector = Some(*id);
            } else if transceiver.is_none()
                && has_any(
                    &hay,
                    &["can", "rs485", "transceiver", "phy", "usb", "uart", "iso"],
                )
            {
                transceiver = Some(*id);
            }
        }

        // Look for symmetric twin 2-pin series resistors on P and N!
        let series_p = p_insts.iter().copied().find(|&id| {
            !n_insts.contains(&id)
                && project
                    .drawing_instance(id)
                    .is_some_and(|i| is_passive_two_pin(project, i))
        });
        let series_n = n_insts.iter().copied().find(|&id| {
            !p_insts.contains(&id)
                && project
                    .drawing_instance(id)
                    .is_some_and(|i| is_passive_two_pin(project, i))
        });

        let mut members = BTreeSet::new();
        members.extend(transceiver);
        members.extend(series_p);
        members.extend(series_n);
        members.extend(esd);
        members.extend(connector);

        if members.len() >= 2 {
            // Respect explicit block boundaries: only emit if all members share
            // a single block (or none).
            let distinct_blocks: BTreeSet<Id> = members
                .iter()
                .filter_map(|&id| instances::blocks::block_of(project, id).map(|b| b.id))
                .collect();
            if distinct_blocks.len() <= 1 {
                claimed.extend(members.iter().copied());
                motifs.push(DetectedMotif {
                    name: format!("{pair_name} Interface"),
                    kind: HardwareMotifKind::DiffPairLane {
                        transceiver,
                        series_p,
                        series_n,
                        esd,
                        connector,
                        pair_name,
                    },
                    members,
                });
            }
        }
    }

    motifs
}

/// Find complementary differential net index pairs `(base_name, pos_net_idx, neg_net_idx)`.
fn detect_diff_pair_nets(net_infos: &[NetInfo]) -> Vec<(String, usize, usize)> {
    const SUFFIX_PAIRS: &[(&str, &str)] = &[
        ("_DP", "_DM"),
        ("_D+", "_D-"),
        ("D+", "D-"),
        ("_P", "_N"),
        ("_H", "_L"),
        ("_A", "_B"),
        ("+", "-"),
    ];
    let mut by_upper: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, net) in net_infos.iter().enumerate() {
        if !net.is_power && net.sheet_terminals.len() >= 2 && net.sheet_terminals.len() <= 6 {
            by_upper.insert(net.label_name.to_ascii_uppercase(), idx);
        }
    }
    let mut found = Vec::new();
    let mut used = BTreeSet::new();
    for (name, &pos_idx) in &by_upper {
        if used.contains(&pos_idx) {
            continue;
        }
        for &(pos_suf, neg_suf) in SUFFIX_PAIRS {
            if let Some(stem) = name.strip_suffix(pos_suf) {
                if stem.is_empty() {
                    continue;
                }
                let neg_name = format!("{stem}{neg_suf}");
                if let Some(&neg_idx) = by_upper.get(&neg_name)
                    && neg_idx != pos_idx
                    && !used.contains(&neg_idx)
                {
                    used.insert(pos_idx);
                    used.insert(neg_idx);
                    let clean_base = stem.trim_end_matches('_');
                    let label = if clean_base.is_empty() {
                        "DIFF".to_owned()
                    } else {
                        clean_base.to_owned()
                    };
                    found.push((label, pos_idx, neg_idx));
                    break;
                }
            }
        }
    }
    found
}

/// Lay out a canonical datasheet hardware motif in deterministic local grid
/// coordinates with zero overlaps.
pub(super) fn layout_motif_template(
    project: &Project,
    sheet: SheetId,
    motif: &HardwareMotifKind,
    members: &BTreeSet<Id>,
    net_infos: &[NetInfo],
) -> Result<Option<(PlacementPoseMap, Bounds)>> {
    let mut poses: PlacementPoseMap = BTreeMap::new();
    let mut placed_boxes: Vec<Bounds> = Vec::new();
    let mut placed_units: BTreeMap<Id, PlacedUnit> = BTreeMap::new();

    let place_one = |inst_id: Id,
                     desired: Point,
                     rot_override: Option<Rotation>,
                     dirs: &[[f64; 2]],
                     poses: &mut PlacementPoseMap,
                     placed_boxes: &mut Vec<Bounds>,
                     placed_units: &mut BTreeMap<Id, PlacedUnit>|
     -> Result<Option<PlacedUnit>> {
        let occs: Vec<Id> = project
            .occurrences_of(inst_id)
            .filter(|o| o.sheet == sheet)
            .map(|o| o.id)
            .collect();
        let Some(&occ_id) = occs.first() else {
            return Ok(None);
        };
        if poses.contains_key(&occ_id) {
            return Ok(placed_units.get(&occ_id).cloned());
        }
        let orig = project.occurrence(occ_id);
        let rot = rot_override.unwrap_or_else(|| orig.map_or(Rotation::R0, |o| o.rotation));
        let mirror = if rot_override.is_some() {
            false
        } else {
            orig.is_some_and(|o| o.mirror)
        };
        let probe = placed_unit_at(project, occ_id, ZERO_NM, rot, mirror)?;
        let lb = unit_full_bounds(&probe, [0.0, 0.0]);
        let start = [snap_mm(desired[0], GRID_MM), snap_mm(desired[1], GRID_MM)];

        let is_free = |cand: Point, boxes: &[Bounds]| -> bool {
            let shifted = translate_bounds(lb, cand[0], cand[1]).inflated(SYMBOL_MARGIN_MM);
            boxes.iter().all(|b| !bounds_overlap(&shifted, b))
        };

        let mut chosen = None;
        if is_free(start, placed_boxes) {
            chosen = Some(start);
        } else {
            'search: for step in 1..=60 {
                let d = step as f64 * GRID_MM;
                for dir in dirs {
                    let cand = [
                        snap_mm(start[0] + dir[0] * d, GRID_MM),
                        snap_mm(start[1] + dir[1] * d, GRID_MM),
                    ];
                    if is_free(cand, placed_boxes) {
                        chosen = Some(cand);
                        break 'search;
                    }
                }
            }
        }
        let final_pt = chosen.unwrap_or([
            snap_mm(
                placed_boxes
                    .iter()
                    .map(|b| b.max[0])
                    .fold(start[0], f64::max)
                    + SYMBOL_MARGIN_MM * 2.0
                    - lb.min[0],
                GRID_MM,
            ),
            start[1],
        ]);
        let pos_nm = snap_point_grid(final_pt)?;
        let unit = placed_unit_at(project, occ_id, pos_nm, rot, mirror)?;
        let fb = unit_full_bounds(&unit, pos_nm.to_mm_f64());
        poses.insert(occ_id, (pos_nm, rot, mirror));
        placed_boxes.push(fb);
        placed_units.insert(occ_id, unit.clone());
        Ok(Some(unit))
    };

    let passive_rot = |inst_id: Id, parent: Option<Id>| -> Option<Rotation> {
        let occ = project.occurrences_of(inst_id).find(|o| o.sheet == sheet)?;
        let orient = desired_passive_orientation(project, inst_id, None, parent, net_infos)?;
        choose_passive_rotation(project, occ.id, orient)
    };

    match motif {
        HardwareMotifKind::PowerStage {
            converter,
            input_caps,
            inductor,
            catch_diode,
            fb_top,
            fb_bot,
            output_caps,
        } => {
            // 1. Place converter IC at origin.
            let Some(conv_unit) = place_one(
                *converter,
                [0.0, 0.0],
                None,
                &[[1.0, 0.0], [0.0, -1.0]],
                &mut poses,
                &mut placed_boxes,
                &mut placed_units,
            )?
            else {
                return Ok(None);
            };
            let conv_b = unit_full_bounds(&conv_unit, [0.0, 0.0]);

            // 2. Place input decoupling caps neatly to the LEFT of converter (vertical, VIN up / GND down).
            let mut left_x = conv_b.min[0] - COMPANION_GAP_MM;
            for &cap in input_caps {
                let rot = passive_rot(cap, Some(*converter));
                if let Some(u) = place_one(
                    cap,
                    [left_x - 5.08, conv_b.center()[1]],
                    rot,
                    &[[-1.0, 0.0], [0.0, -1.0], [0.0, 1.0]],
                    &mut poses,
                    &mut placed_boxes,
                    &mut placed_units,
                )? {
                    left_x = unit_full_bounds(&u, [0.0, 0.0]).min[0] - COMPANION_GAP_MM;
                }
            }

            // 3. Place inductor directly right of SW pin (horizontal: SW left -> VOUT right).
            let sw_pin = conv_unit.pins.iter().find(|p| {
                p.name
                    .as_ref()
                    .is_some_and(|t| matches!(t.text.to_ascii_uppercase().as_str(), "SW" | "LX"))
            });
            let sw_y = sw_pin.map_or(conv_b.max[1] - 5.08, |p| p.end[1]);
            let mut right_edge = conv_b.max[0];
            if let Some(ind_id) = *inductor {
                let rot = passive_rot(ind_id, Some(*converter));
                if let Some(u) = place_one(
                    ind_id,
                    [conv_b.max[0] + COMPANION_GAP_MM + 5.08, sw_y],
                    rot,
                    &[[1.0, 0.0], [0.0, 1.0], [0.0, -1.0]],
                    &mut poses,
                    &mut placed_boxes,
                    &mut placed_units,
                )? {
                    right_edge = unit_full_bounds(&u, [0.0, 0.0]).max[0];
                }
            }

            // 4. Catch diode below SW node.
            if let Some(diode_id) = *catch_diode {
                let rot = passive_rot(diode_id, Some(*converter));
                place_one(
                    diode_id,
                    [conv_b.max[0] + COMPANION_GAP_MM, sw_y - 12.7],
                    rot,
                    &[[0.0, -1.0], [1.0, 0.0], [-1.0, 0.0]],
                    &mut poses,
                    &mut placed_boxes,
                    &mut placed_units,
                )?;
            }

            // 5. Feedback divider tucked vertically underneath/right of FB pin.
            let fb_pin = conv_unit.pins.iter().find(|p| {
                p.name.as_ref().is_some_and(|t| {
                    matches!(t.text.to_ascii_uppercase().as_str(), "FB" | "VFB" | "ADJ")
                })
            });
            let fb_x = (right_edge + COMPANION_GAP_MM + 5.08).max(conv_b.max[0] + 15.24);
            let fb_y = fb_pin.map_or(conv_b.min[1], |p| p.end[1]);
            if let Some(top_id) = *fb_top {
                let rot = passive_rot(top_id, Some(*converter));
                place_one(
                    top_id,
                    [fb_x, fb_y + 7.62],
                    rot,
                    &[[1.0, 0.0], [0.0, 1.0], [0.0, -1.0]],
                    &mut poses,
                    &mut placed_boxes,
                    &mut placed_units,
                )?;
            }
            if let Some(bot_id) = *fb_bot {
                let rot = passive_rot(bot_id, Some(*converter));
                place_one(
                    bot_id,
                    [fb_x, fb_y - 7.62],
                    rot,
                    &[[0.0, -1.0], [1.0, 0.0], [-1.0, 0.0]],
                    &mut poses,
                    &mut placed_boxes,
                    &mut placed_units,
                )?;
            }

            // 6. Output bulk caps neatly to the RIGHT of the inductor/divider (vertical, VOUT up / GND down).
            let mut out_x = placed_boxes
                .iter()
                .map(|b| b.max[0])
                .fold(right_edge, f64::max)
                + COMPANION_GAP_MM;
            for &cap in output_caps {
                let rot = passive_rot(cap, Some(*converter));
                if let Some(u) = place_one(
                    cap,
                    [out_x + 5.08, sw_y - 5.08],
                    rot,
                    &[[1.0, 0.0], [0.0, -1.0], [0.0, 1.0]],
                    &mut poses,
                    &mut placed_boxes,
                    &mut placed_units,
                )? {
                    out_x = unit_full_bounds(&u, [0.0, 0.0]).max[0] + COMPANION_GAP_MM;
                }
            }
        }

        HardwareMotifKind::McuCoreWithComb {
            mcu,
            crystal,
            load_caps,
            decap_comb,
        } => {
            // 1. Place MCU at origin.
            let Some(mcu_unit) = place_one(
                *mcu,
                [0.0, 0.0],
                None,
                &[[1.0, 0.0], [0.0, -1.0]],
                &mut poses,
                &mut placed_boxes,
                &mut placed_units,
            )?
            else {
                return Ok(None);
            };
            let mcu_b = unit_full_bounds(&mcu_unit, [0.0, 0.0]);

            // 2. Bind Crystal tightly beside XTAL/OSC pins + load caps directly underneath.
            if let Some(xtal_id) = *crystal {
                let xtal_pin = mcu_unit.pins.iter().find(|p| {
                    p.name.as_ref().is_some_and(|t| {
                        let u = t.text.to_ascii_uppercase();
                        u.contains("XTAL") || u.contains("OSC") || u.contains("HSE")
                    })
                });
                let (desired_x, desired_y, dirs): (f64, f64, Vec<[f64; 2]>) =
                    if let Some(pp) = xtal_pin {
                        let out = labels::outward(&mcu_unit, pp.terminal).unwrap_or([-1.0, 0.0]);
                        if out[0] < -0.5 {
                            (
                                mcu_b.min[0] - COMPANION_GAP_MM - 7.62,
                                pp.end[1],
                                vec![[-1.0, 0.0], [0.0, -1.0], [0.0, 1.0]],
                            )
                        } else {
                            (
                                mcu_b.max[0] + COMPANION_GAP_MM + 7.62,
                                pp.end[1],
                                vec![[1.0, 0.0], [0.0, -1.0], [0.0, 1.0]],
                            )
                        }
                    } else {
                        (
                            mcu_b.min[0] - COMPANION_GAP_MM - 7.62,
                            mcu_b.center()[1],
                            vec![[-1.0, 0.0], [0.0, -1.0], [0.0, 1.0]],
                        )
                    };
                if let Some(xtal_u) = place_one(
                    xtal_id,
                    [desired_x, desired_y],
                    None,
                    &dirs,
                    &mut poses,
                    &mut placed_boxes,
                    &mut placed_units,
                )? {
                    let xb = unit_full_bounds(&xtal_u, [desired_x, desired_y]);
                    for (ci, &lc_id) in load_caps.iter().enumerate() {
                        let rot = passive_rot(lc_id, Some(xtal_id));
                        let pin_x = xtal_u
                            .pins
                            .get(ci)
                            .map_or(xb.center()[0] + (ci as f64 - 0.5) * 10.16, |p| p.end[0]);
                        place_one(
                            lc_id,
                            [pin_x, xb.min[1] - COMPANION_GAP_MM - 5.08],
                            rot,
                            &[[0.0, -1.0], [-1.0, 0.0], [1.0, 0.0]],
                            &mut poses,
                            &mut placed_boxes,
                            &mut placed_units,
                        )?;
                    }
                }
            }

            // 3. Arrange decoupling capacitor bank as a clean symmetric comb
            //    directly below the MCU: identical Y, uniform 12.7 mm pitch,
            //    supply pin UP (+VDD top rail) and GND pin DOWN (GND bottom rail)!
            if !decap_comb.is_empty() {
                let comb_y = snap_mm(mcu_b.min[1] - 15.24, GRID_MM);
                let pitch = 12.7;
                let total_w = (decap_comb.len().saturating_sub(1)) as f64 * pitch;
                let start_x = snap_mm(mcu_b.center()[0] - total_w * 0.5, GRID_MM);
                for (slot, &cap_id) in decap_comb.iter().enumerate() {
                    let rot = passive_rot(cap_id, Some(*mcu));
                    let cx = start_x + slot as f64 * pitch;
                    place_one(
                        cap_id,
                        [cx, comb_y],
                        rot,
                        &[[1.0, 0.0], [0.0, -1.0], [-1.0, 0.0]],
                        &mut poses,
                        &mut placed_boxes,
                        &mut placed_units,
                    )?;
                }
            }
        }

        HardwareMotifKind::DiffPairLane {
            transceiver,
            series_p,
            series_n,
            esd,
            connector,
            ..
        } => {
            // Left-to-right twin horizontal lanes:
            // Transceiver -> Series R_P / R_N (parallel twin lanes!) -> ESD -> Connector
            let mut cursor_x = 0.0;
            let mid_y = 0.0;
            if let Some(tx_id) = *transceiver
                && let Some(u) = place_one(
                    tx_id,
                    [cursor_x, mid_y],
                    None,
                    &[[1.0, 0.0], [0.0, -1.0]],
                    &mut poses,
                    &mut placed_boxes,
                    &mut placed_units,
                )?
            {
                cursor_x = unit_full_bounds(&u, [cursor_x, mid_y]).max[0] + COMPANION_GAP_MM;
            }

            // Parallel twin horizontal series resistors at y = +5.08 / -5.08!
            let lane_x = cursor_x + 5.08;
            let mut lane_right = cursor_x;
            for (opt_r, lane_y) in [(*series_p, mid_y + 5.08), (*series_n, mid_y - 5.08)] {
                if let Some(r_id) = opt_r {
                    let rot = project
                        .occurrences_of(r_id)
                        .find(|o| o.sheet == sheet)
                        .and_then(|occ| {
                            let inst = project.drawing_instance(r_id)?;
                            let comp = project.library.component(inst.component)?;
                            let elec: Vec<_> = comp
                                .definition
                                .terminals
                                .iter()
                                .filter(|t| t.is_electrical())
                                .map(|t| t.id)
                                .collect();
                            if elec.len() == 2 {
                                choose_passive_rotation(
                                    project,
                                    occ.id,
                                    PassiveOrientation::Horizontal {
                                        left: elec[0],
                                        right: elec[1],
                                    },
                                )
                            } else {
                                None
                            }
                        });
                    if let Some(u) = place_one(
                        r_id,
                        [lane_x, lane_y],
                        rot,
                        &[[1.0, 0.0], [0.0, 1.0], [0.0, -1.0]],
                        &mut poses,
                        &mut placed_boxes,
                        &mut placed_units,
                    )? {
                        lane_right = lane_right.max(unit_full_bounds(&u, [lane_x, lane_y]).max[0]);
                    }
                }
            }
            if series_p.is_some() || series_n.is_some() {
                cursor_x = lane_right + COMPANION_GAP_MM;
            }

            if let Some(esd_id) = *esd
                && let Some(u) = place_one(
                    esd_id,
                    [cursor_x + 5.08, mid_y],
                    None,
                    &[[1.0, 0.0], [0.0, -1.0]],
                    &mut poses,
                    &mut placed_boxes,
                    &mut placed_units,
                )?
            {
                cursor_x = unit_full_bounds(&u, [cursor_x, mid_y]).max[0] + COMPANION_GAP_MM;
            }

            if let Some(conn_id) = *connector {
                place_one(
                    conn_id,
                    [cursor_x + 7.62, mid_y],
                    None,
                    &[[1.0, 0.0], [0.0, -1.0]],
                    &mut poses,
                    &mut placed_boxes,
                    &mut placed_units,
                )?;
            }
        }
    }

    // Place any remaining member occurrences in `members` (e.g. extra unit of a
    // multi-unit IC or extra member pulled into the block).
    let mut right_cursor = placed_boxes
        .iter()
        .map(|b| b.max[0])
        .fold(0.0_f64, f64::max)
        + COMPANION_GAP_MM;
    for &id in members {
        for occ in project.occurrences_of(id).filter(|o| o.sheet == sheet) {
            if poses.contains_key(&occ.id) {
                continue;
            }
            let rot = passive_rot(id, None);
            if let Some(u) = place_one(
                id,
                [right_cursor + 5.08, 0.0],
                rot,
                &[[1.0, 0.0], [0.0, -1.0], [0.0, 1.0]],
                &mut poses,
                &mut placed_boxes,
                &mut placed_units,
            )? {
                right_cursor = unit_full_bounds(&u, [right_cursor, 0.0]).max[0] + COMPANION_GAP_MM;
            }
        }
    }

    if poses.is_empty() {
        return Ok(None);
    }
    let bounds = placed_boxes
        .into_iter()
        .reduce(Bounds::union)
        .unwrap_or_else(|| Bounds::point([0.0, 0.0]));
    Ok(Some((poses, bounds)))
}

/// Signal-only hypergraph clustering via deterministic modularity refinement.
///
/// Excludes global power/ground nets and high-fanout nets (`deg >= 6`), weights
/// each signal hyperedge by `w_role / (|e| - 1)`, and merges vertices into
/// cohesive functional communities bounded by `max_community_size`.
pub(super) fn cluster_signal_hypergraph(
    remaining: &BTreeSet<Id>,
    net_infos: &[NetInfo],
    max_community_size: usize,
) -> Vec<BTreeSet<Id>> {
    if remaining.is_empty() {
        return Vec::new();
    }
    let nodes: Vec<Id> = remaining.iter().copied().collect();
    let idx_of: BTreeMap<Id, usize> = nodes.iter().enumerate().map(|(i, &id)| (id, i)).collect();
    let n = nodes.len();
    let cap = max_community_size.max(2);

    // Build weighted undirected signal graph from hyperedges.
    let mut adj: Vec<BTreeMap<usize, f64>> = vec![BTreeMap::new(); n];
    let mut deg = vec![0.0_f64; n];
    let mut two_m = 0.0_f64;

    for net in net_infos {
        if net.is_power || net.is_ground {
            continue;
        }
        let fanout = net.sheet_terminals.len();
        if !(2..HIGH_FANOUT_CUTOFF).contains(&fanout) {
            continue;
        }
        let mut verts: Vec<usize> = net
            .sheet_terminals
            .iter()
            .filter_map(|ep| idx_of.get(&ep.instance).copied())
            .collect();
        verts.sort_unstable();
        verts.dedup();
        if verts.len() < 2 {
            continue;
        }

        let role_w = signal_net_role_weight(&net.label_name, fanout);
        let edge_w = role_w / (fanout - 1) as f64;
        for i in 0..verts.len() {
            for j in (i + 1)..verts.len() {
                let u = verts[i];
                let v = verts[j];
                *adj[u].entry(v).or_insert(0.0) += edge_w;
                *adj[v].entry(u).or_insert(0.0) += edge_w;
                deg[u] += edge_w;
                deg[v] += edge_w;
                two_m += 2.0 * edge_w;
            }
        }
    }

    // Initialize every vertex in its own community `0..n`.
    let mut comm: Vec<usize> = (0..n).collect();
    let mut comm_vol: Vec<f64> = deg.clone();
    let mut comm_size: Vec<usize> = vec![1; n];

    if two_m > 1e-9 {
        // Deterministic Louvain phase-1 modularity refinement sweeps.
        for _pass in 0..8 {
            let mut moved = false;
            for u in 0..n {
                if adj[u].is_empty() {
                    continue;
                }
                let cur_c = comm[u];
                let k_u = deg[u];

                // Sum edge weights from `u` to each neighboring community.
                let mut w_to_c: BTreeMap<usize, f64> = BTreeMap::new();
                for (&v, &w) in &adj[u] {
                    *w_to_c.entry(comm[v]).or_insert(0.0) += w;
                }
                let w_cur = w_to_c.get(&cur_c).copied().unwrap_or(0.0);
                let vol_cur_without = comm_vol[cur_c] - k_u;

                let mut best_c = cur_c;
                let mut best_gain = 1e-6_f64;

                for (&cand_c, &w_cand) in &w_to_c {
                    if cand_c == cur_c || comm_size[cand_c] >= cap {
                        continue;
                    }
                    // Exact modularity gain ΔQ for moving u from cur_c to cand_c:
                    let gain = (w_cand - w_cur) / two_m
                        - k_u * (comm_vol[cand_c] - vol_cur_without) / (two_m * two_m);
                    if gain > best_gain
                        || ((gain - best_gain).abs() <= 1e-9 && gain > 1e-6 && cand_c < best_c)
                    {
                        best_gain = gain;
                        best_c = cand_c;
                    }
                }

                if best_c != cur_c {
                    comm_vol[cur_c] -= k_u;
                    comm_size[cur_c] = comm_size[cur_c].saturating_sub(1);
                    comm[u] = best_c;
                    comm_vol[best_c] += k_u;
                    comm_size[best_c] += 1;
                    moved = true;
                }
            }
            if !moved {
                break;
            }
        }
    }

    let mut buckets: BTreeMap<usize, BTreeSet<Id>> = BTreeMap::new();
    for (u, &c) in comm.iter().enumerate() {
        buckets.entry(c).or_default().insert(nodes[u]);
    }
    let mut out: Vec<BTreeSet<Id>> = buckets.into_values().collect();
    out.sort_by_key(|s| s.iter().copied().next().unwrap_or(0));
    out
}

fn signal_net_role_weight(name: &str, fanout: usize) -> f64 {
    let up = name.to_ascii_uppercase();
    if up.contains("XTAL")
        || up.contains("OSC")
        || up.contains("HSE")
        || up == "FB"
        || up.ends_with("_FB")
    {
        16.0
    } else if up.ends_with("_DP")
        || up.ends_with("_DM")
        || up.contains("CAN_H")
        || up.contains("CAN_L")
        || up.contains("RS485")
    {
        15.0
    } else if fanout == 2 {
        12.0
    } else if up.starts_with("SPI")
        || up.starts_with("QSPI")
        || up.starts_with("I2C")
        || up.starts_with("UART")
        || up.starts_with("PWM")
        || up.starts_with("ADC")
    {
        8.0
    } else {
        3.0
    }
}

/// Derive a clean human-readable sheet/block title for a functional community.
pub(super) fn infer_community_name(
    project: &Project,
    block_id: Option<Id>,
    motif_name: Option<&str>,
    members: &BTreeSet<Id>,
) -> String {
    if let Some(bid) = block_id
        && let Some(block) = project.block(bid)
        && !block.name.trim().is_empty()
    {
        return block.name.clone();
    }
    if let Some(mn) = motif_name
        && !mn.trim().is_empty()
    {
        return mn.to_owned();
    }
    let mut hay = String::new();
    for &id in members {
        if let Some(inst) = project.drawing_instance(id) {
            let (_, h, _) = component_text_haystack(project, inst);
            hay.push(' ');
            hay.push_str(&h);
        }
    }
    if has_any(&hay, &["buck", "boost", "ldo", "power", "reg", "pmic"]) {
        "Power Stage".into()
    } else if has_any(&hay, &["mcu", "stm32", "esp32", "rp2040", "fpga", "cpu"]) {
        "MCU Core".into()
    } else if has_any(&hay, &["usb", "can", "rs485", "eth", "uart", "transceiver"]) {
        "Communications".into()
    } else if has_any(&hay, &["sensor", "imu", "adc", "dac", "temp", "opamp"]) {
        "Sensors & Analog".into()
    } else if has_any(
        &hay,
        &["flash", "eeprom", "sram", "sdram", "qspi", "memory"],
    ) {
        "Memory".into()
    } else if has_any(&hay, &["swd", "jtag", "debug", "header", "connector"]) {
        "Connectors & Debug".into()
    } else {
        "Subsystem".into()
    }
}

/// Partition functional communities into `num_sheets` balanced child sheets via
/// deterministic Fiduccia-Mattheyses (FM) gain refinement, minimizing inter-sheet
/// signal cuts and area imbalance.
///
/// Returns a vector of sheet indices `0..num_sheets` aligned with `slices`.
pub(super) fn partition_communities_fm(
    slices: &[CommunitySlice],
    net_infos: &[NetInfo],
    num_sheets: usize,
    max_sheet_area: f64,
) -> Vec<usize> {
    let k = num_sheets.max(2).min(slices.len().max(1));
    let n = slices.len();
    if n == 0 {
        return Vec::new();
    }
    if k <= 1 {
        return vec![0; n];
    }

    // Map each instance to its community slice index.
    let mut inst_to_slice: BTreeMap<Id, usize> = BTreeMap::new();
    for (si, slice) in slices.iter().enumerate() {
        for &id in &slice.instances {
            inst_to_slice.insert(id, si);
        }
    }

    // Build signal-only hyperedges between community slices: `(touched_slices, weight)`.
    let mut hyperedges: Vec<(Vec<usize>, f64)> = Vec::new();
    for net in net_infos {
        if net.is_power || net.is_ground {
            continue;
        }
        let mut touched: Vec<usize> = net
            .sheet_terminals
            .iter()
            .filter_map(|ep| inst_to_slice.get(&ep.instance).copied())
            .collect();
        touched.sort_unstable();
        touched.dedup();
        if touched.len() >= 2 {
            let w = if net.has_bus { 4.0 } else { 1.0 };
            hyperedges.push((touched, w));
        }
    }

    // Initial seed: sort communities by `(rank, index)` so left-to-right flow
    // flows naturally from Sheet 1 -> Sheet 2 -> ... -> Sheet K, balancing area.
    let mut sorted: Vec<usize> = (0..n).collect();
    sorted.sort_by_key(|&i| (slices[i].rank, slices[i].index));

    let total_area: f64 = slices.iter().map(|s| s.area_mm2).sum();
    let target_area = (total_area / k as f64).min(max_sheet_area * 0.85).max(1.0);

    let mut assign = vec![0usize; n];
    let mut sheet_area = vec![0.0_f64; k];
    let mut cur_sheet = 0usize;
    for (pos, &si) in sorted.iter().enumerate() {
        let remaining_slices = n.saturating_sub(pos);
        let remaining_sheets = k.saturating_sub(cur_sheet + 1);
        if cur_sheet + 1 < k
            && sheet_area[cur_sheet] > 0.0
            && (sheet_area[cur_sheet] + slices[si].area_mm2 > target_area * 1.15
                || remaining_slices <= remaining_sheets)
        {
            cur_sheet += 1;
        }
        assign[si] = cur_sheet;
        sheet_area[cur_sheet] += slices[si].area_mm2;
    }

    // Objective: cut weight + area overflow/imbalance penalty.
    let eval_obj = |part: &[usize], areas: &[f64]| -> f64 {
        let mut cut = 0.0;
        for (edge, w) in &hyperedges {
            let mut sheets_hit = BTreeSet::new();
            for &u in edge {
                sheets_hit.insert(part[u]);
            }
            if sheets_hit.len() > 1 {
                cut += w * (sheets_hit.len() - 1) as f64;
            }
        }
        let mut area_pen = 0.0;
        for &a in areas {
            if a <= 0.0 {
                area_pen += 50.0; // Avoid empty sheets.
            }
            if a > max_sheet_area {
                let over = (a - max_sheet_area) / max_sheet_area.max(1.0);
                area_pen += 200.0 * over * over + 40.0 * over;
            }
            let dev = (a - target_area) / target_area.max(1.0);
            area_pen += 2.0 * dev * dev;
        }
        cut + area_pen
    };

    // Deterministic Fiduccia-Mattheyses passes (move each unlocked slice once per pass,
    // keep the best prefix state).
    let mut best_assign = assign.clone();
    let mut best_obj = eval_obj(&assign, &sheet_area);

    for _pass in 0..6 {
        let mut locked = vec![false; n];
        let mut cur_part = best_assign.clone();
        let mut cur_areas = vec![0.0_f64; k];
        for (i, &p) in cur_part.iter().enumerate() {
            cur_areas[p] += slices[i].area_mm2;
        }
        let mut pass_improved = false;

        for _step in 0..n {
            let mut best_move: Option<(f64, usize, usize)> = None;
            for i in 0..n {
                if locked[i] {
                    continue;
                }
                let from_p = cur_part[i];
                // Never empty a sheet completely.
                if cur_part.iter().filter(|&&p| p == from_p).count() <= 1 {
                    continue;
                }
                for to_p in 0..k {
                    if to_p == from_p {
                        continue;
                    }
                    cur_part[i] = to_p;
                    cur_areas[from_p] -= slices[i].area_mm2;
                    cur_areas[to_p] += slices[i].area_mm2;
                    let obj = eval_obj(&cur_part, &cur_areas);
                    cur_areas[to_p] -= slices[i].area_mm2;
                    cur_areas[from_p] += slices[i].area_mm2;
                    cur_part[i] = from_p;

                    if best_move.is_none_or(|(bo, _, _)| obj < bo - 1e-6) {
                        best_move = Some((obj, i, to_p));
                    }
                }
            }
            let Some((obj, u, to_p)) = best_move else {
                break;
            };
            let from_p = cur_part[u];
            cur_part[u] = to_p;
            cur_areas[from_p] -= slices[u].area_mm2;
            cur_areas[to_p] += slices[u].area_mm2;
            locked[u] = true;

            if obj < best_obj - 1e-6 {
                best_obj = obj;
                best_assign.clone_from(&cur_part);
                pass_improved = true;
            }
        }
        if !pass_improved {
            break;
        }
    }

    best_assign
}
