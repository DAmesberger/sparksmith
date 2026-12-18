//! Causal power-train flow optimization, switching hot-loop area minimization,
//! and exact Hungarian pin-pair decoupling affinity (`plan::power_flow`).
//!
//! Infers power chains structurally from net topology (`plan::profiles`),
//! pin electrical directions (`functions::Direction`), external mating ports,
//! and companion capacitor links (`plan::companion`) — strictly `no-builtin-data`
//! compliant with zero hardcoded MPN lookup tables.
use super::companion::{derive_companion_links, is_capacitor_instance};
use super::place::{LocalPartFootprint, Pose, is_placement_locked};
use super::profiles::{NetRole, compute_net_profiles};
use crate::diagnostics::Result;
use crate::functions::Direction;
use crate::geometry::{Point, distance};
use crate::ids::{Id, TerminalId};
use crate::instances;
use crate::layout::arrange::PartMove;
use crate::model::{Layer, Project};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Minimum forward step spacing (mm) encouraged along a causal power-train chain.
const MIN_STAGE_STEP_MM: f64 = 1.5;
/// Target radius (mm) for decoupling capacitors adjacent to their assigned IC power/GND pin pair.
const DECAP_TARGET_RADIUS_MM: f64 = 2.5;

/// Deterministic exact Kuhn-Munkres (Hungarian) minimum-cost bipartite matching.
///
/// Given a `rows × cols` matrix `cost` of integer `i64` micro-costs with
/// `rows <= cols`, returns a vector `assign` of length `rows` where `assign[r]`
/// is the unique column assigned to row `r` minimizing `sum_r cost[r][assign[r]]`.
///
/// When `rows > cols`, pads columns virtually with a high sentinel cost so every
/// row still receives a deterministic index (`< cols` for matched rows, or `usize::MAX`
/// if unmatched). Zero `unsafe`, zero panics, 100% deterministic.
pub fn hungarian_min_cost(cost: &[Vec<i64>]) -> Vec<usize> {
    let n_rows = cost.len();
    if n_rows == 0 {
        return Vec::new();
    }
    let n_cols = cost.iter().map(Vec::len).max().unwrap_or(0);
    if n_cols == 0 {
        return vec![usize::MAX; n_rows];
    }

    let dim = n_rows.max(n_cols);
    // Use a safe sentinel well below i64::MAX / 4 so additions never overflow.
    const INF: i64 = i64::MAX / 8;
    const PAD_COST: i64 = 1_000_000_000_000;

    let mut mat = vec![vec![PAD_COST; dim + 1]; dim + 1];
    for (r, row) in cost.iter().enumerate() {
        for (c, &val) in row.iter().enumerate() {
            mat[r + 1][c + 1] = val.clamp(-PAD_COST / 4, PAD_COST / 4);
        }
    }

    let mut u = vec![0i64; dim + 1];
    let mut v = vec![0i64; dim + 1];
    let mut p = vec![0usize; dim + 1];
    let mut way = vec![0usize; dim + 1];

    for i in 1..=dim {
        p[0] = i;
        let mut j0 = 0usize;
        let mut minv = vec![INF; dim + 1];
        let mut used = vec![false; dim + 1];

        loop {
            used[j0] = true;
            let i0 = p[j0];
            let mut delta = INF;
            let mut j1 = 0usize;
            for j in 1..=dim {
                if !used[j] {
                    let cur = mat[i0][j].saturating_sub(u[i0]).saturating_sub(v[j]);
                    if cur < minv[j] {
                        minv[j] = cur;
                        way[j] = j0;
                    }
                    if minv[j] < delta {
                        delta = minv[j];
                        j1 = j;
                    }
                }
            }
            for j in 0..=dim {
                if used[j] {
                    u[p[j]] = u[p[j]].saturating_add(delta);
                    v[j] = v[j].saturating_sub(delta);
                } else {
                    minv[j] = minv[j].saturating_sub(delta);
                }
            }
            j0 = j1;
            if p[j0] == 0 {
                break;
            }
        }

        loop {
            let j1 = way[j0];
            p[j0] = p[j1];
            j0 = j1;
            if j0 == 0 {
                break;
            }
        }
    }

    let mut row_to_col = vec![usize::MAX; n_rows];
    for (j, &r) in p.iter().enumerate().take(dim + 1).skip(1) {
        if r >= 1 && r <= n_rows && j <= n_cols {
            row_to_col[r - 1] = j - 1;
        }
    }
    row_to_col
}

/// Structural role of a component inside a board's causal power train.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PowerStageRole {
    InputConnector,
    Protection,
    Converter,
    Inductor,
    OutputBulkCap,
    DecouplingCap,
    Load,
}

impl PowerStageRole {
    /// Canonical monotonic rank along a power train (smaller = upstream).
    pub fn rank(self) -> u8 {
        match self {
            Self::InputConnector => 0,
            Self::Protection => 1,
            Self::Converter => 2,
            Self::Inductor => 3,
            Self::OutputBulkCap => 4,
            Self::DecouplingCap => 5,
            Self::Load => 6,
        }
    }
}

/// One component participating in a causal power-train chain.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PowerStageNode {
    pub instance: Id,
    pub designator: String,
    pub role: PowerStageRole,
    pub rail_nets: Vec<Id>,
    pub stage_rank: u8,
}

/// Directed power-flow edge `(upstream -> downstream)` weighted by rail current.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PowerFlowEdge {
    pub upstream: Id,
    pub downstream: Id,
    pub net: Id,
    /// Relative current weight (>= 1.0; proportional to `I_rail` when known).
    pub weight: f64,
}

/// One extracted causal power-train chain (`Input -> Protection -> Converter -> Inductor -> Caps -> Load`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PowerTrainChain {
    pub stages: Vec<PowerStageNode>,
    pub edges: Vec<PowerFlowEdge>,
    /// Preferred unit flow axis in board XY coordinates derived from locked anchors
    /// or input-to-load vector.
    pub flow_axis: [f64; 2],
}

/// High-`di/dt` switching hot loop around a converter switch node.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SwitchingHotLoop {
    pub converter: Id,
    pub switch_net: Id,
    pub members: Vec<Id>,
}

/// Exact pin-pair assignment binding a decoupling capacitor to a specific target
/// IC's `(power_pin, ground_pin)` pair.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DecouplingBinding {
    pub capacitor: Id,
    pub capacitor_designator: String,
    pub target_ic: Id,
    pub target_designator: String,
    pub power_net: Id,
    pub ground_net: Id,
    pub target_power_terminal: TerminalId,
    pub target_ground_terminal: Option<TerminalId>,
    /// Target pin-pair midpoint in target IC datum-local mm.
    pub target_local_anchor_mm: [f64; 2],
    /// Assigned cost in micrometres from Hungarian matching.
    pub assigned_distance_um: i64,
}

/// Complete structural power-flow and decoupling affinity analysis.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PowerFlowPlan {
    pub power_nets: BTreeSet<Id>,
    pub ground_nets: BTreeSet<Id>,
    pub roles: BTreeMap<Id, PowerStageRole>,
    pub chains: Vec<PowerTrainChain>,
    pub hot_loops: Vec<SwitchingHotLoop>,
    pub decoupling_bindings: Vec<DecouplingBinding>,
}

/// Analyze `project` structurally to extract causal power-train chains,
/// switching hot loops, and exact Hungarian pin-pair decoupling bindings.
pub fn analyze_power_flow(project: &Project) -> PowerFlowPlan {
    let mut plan = PowerFlowPlan::default();
    let profiles = compute_net_profiles(project);

    // 1. Identify power rails vs ground rails and per-net current weights.
    let mut rail_weight: BTreeMap<Id, f64> = BTreeMap::new();
    let mut net_is_power: BTreeSet<Id> = BTreeSet::new();
    let mut net_is_ground: BTreeSet<Id> = BTreeSet::new();
    let mut net_voltage_mv: BTreeMap<Id, i64> = BTreeMap::new();

    for np in &profiles.nets {
        let is_gnd_role = np.role.value == Some(NetRole::Ground);
        let is_pwr_role = np.role.value == Some(NetRole::Power);
        let name_upper = np.name.to_ascii_uppercase();
        let looks_gnd =
            is_gnd_role || is_ground_name(&name_upper) || np.voltage_mv.value == Some(0);
        let looks_pwr = is_pwr_role
            || np.voltage_mv.value.is_some_and(|v| v != 0)
            || np.pins.iter().any(|p| {
                matches!(
                    p.direction,
                    Some(Direction::PowerInput | Direction::PowerOutput)
                )
            });

        if looks_gnd {
            net_is_ground.insert(np.net);
        } else if looks_pwr {
            net_is_power.insert(np.net);
            if let Some(v) = np.voltage_mv.value {
                net_voltage_mv.insert(np.net, v);
            }
            let current_a = np
                .current_max_ua
                .value
                .map_or(0.5, |ua| (f64::from(ua) / 1_000_000.0).max(0.1));
            rail_weight.insert(np.net, (1.0 + current_a).clamp(1.0, 12.0));
        }
    }

    // Also include explicit floorplan power plans!
    for pr in &project.floorplan.power {
        net_is_power.insert(pr.net);
        if let Some(v) = pr.voltage_mv {
            net_voltage_mv.insert(pr.net, v);
        }
        if let Some(ret) = pr.return_net {
            net_is_ground.insert(ret);
        }
        rail_weight.entry(pr.net).or_insert(2.0);
    }

    // Build incidence: component -> connected nets & active pin directions.
    let mut inst_nets: BTreeMap<Id, Vec<(TerminalId, Id)>> = BTreeMap::new();
    let mut net_insts: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
    for net in &project.nets {
        let mut seen = BTreeSet::new();
        for ep in &net.terminals {
            inst_nets
                .entry(ep.instance)
                .or_default()
                .push((ep.terminal, net.id));
            if seen.insert(ep.instance) {
                net_insts.entry(net.id).or_default().push(ep.instance);
            }
        }
    }

    let mut inst_pin_dirs: BTreeMap<Id, BTreeMap<Id, Vec<Direction>>> = BTreeMap::new();
    for np in &profiles.nets {
        for pin in &np.pins {
            if let Some(dir) = pin.direction {
                inst_pin_dirs
                    .entry(pin.instance)
                    .or_default()
                    .entry(np.net)
                    .or_default()
                    .push(dir);
            }
        }
    }

    // 2. Classify power-train component roles purely structurally (zero MPN tables!).
    let companion_links = derive_companion_links(project);
    let decap_set: BTreeSet<Id> = companion_links
        .iter()
        .filter(|l| l.is_decoupling_check(project))
        .map(|l| l.instance)
        .collect();

    let mut roles: BTreeMap<Id, PowerStageRole> = BTreeMap::new();
    let mut switch_nets: BTreeSet<Id> = BTreeSet::new();

    for inst in &project.instances {
        let Some(terms) = inst_nets.get(&inst.id) else {
            continue;
        };
        let pwr_nets_of_inst: BTreeSet<Id> = terms
            .iter()
            .filter_map(|&(_, nid)| net_is_power.contains(&nid).then_some(nid))
            .collect();
        let touches_gnd = terms.iter().any(|&(_, nid)| net_is_ground.contains(&nid));

        if pwr_nets_of_inst.is_empty() && !decap_set.contains(&inst.id) {
            continue;
        }

        let resolved = instances::resolve(&project.library, inst).ok();
        let has_external_port = resolved
            .as_ref()
            .and_then(|r| r.physical.as_ref())
            .is_some_and(|p| p.package.definition.ports.iter().any(|pt| pt.external));
        let term_count = terms.len();
        let dirs = inst_pin_dirs.get(&inst.id);
        let has_pwr_in =
            dirs.is_some_and(|m| m.values().any(|ds| ds.contains(&Direction::PowerInput)));
        let has_pwr_out =
            dirs.is_some_and(|m| m.values().any(|ds| ds.contains(&Direction::PowerOutput)));

        let desig_upper = inst.designator.to_ascii_uppercase();
        let prefix_upper = resolved
            .as_ref()
            .map(|r| {
                r.component
                    .definition
                    .designator_prefix
                    .to_ascii_uppercase()
            })
            .unwrap_or_default();

        let comp_term_count = resolved
            .as_ref()
            .map_or(term_count, |r| r.component.definition.terminals.len());
        let role = if has_external_port || prefix_upper == "J" || desig_upper.starts_with('J') {
            PowerStageRole::InputConnector
        } else if is_capacitor_instance(project, inst) {
            if decap_set.contains(&inst.id) {
                PowerStageRole::DecouplingCap
            } else if touches_gnd && !pwr_nets_of_inst.is_empty() {
                PowerStageRole::OutputBulkCap
            } else {
                continue;
            }
        } else if (has_pwr_in && has_pwr_out)
            || (pwr_nets_of_inst.len() >= 2 && comp_term_count >= 3 && touches_gnd)
        {
            PowerStageRole::Converter
        } else if term_count == 2 && (prefix_upper == "L" || desig_upper.starts_with('L')) {
            PowerStageRole::Inductor
        } else if prefix_upper == "F"
            || prefix_upper == "D"
            || desig_upper.starts_with('F')
            || desig_upper.starts_with('D')
            || (term_count <= 3 && pwr_nets_of_inst.len() == 2 && !touches_gnd)
        {
            PowerStageRole::Protection
        } else if (has_pwr_in || comp_term_count >= 3) && !pwr_nets_of_inst.is_empty() {
            PowerStageRole::Load
        } else {
            continue;
        };

        roles.insert(inst.id, role);
    }

    // Detect switch nodes: nets connecting a `Converter` to an `Inductor` (even if
    // the switch net itself wasn't yet tagged `PowerGround`!).
    for (&inst_id, &role) in &roles {
        if role != PowerStageRole::Converter {
            continue;
        }
        if let Some(terms) = inst_nets.get(&inst_id) {
            for &(_, nid) in terms {
                if net_is_ground.contains(&nid) {
                    continue;
                }
                let touches_inductor = net_insts.get(&nid).is_some_and(|peers| {
                    peers
                        .iter()
                        .any(|pid| roles.get(pid) == Some(&PowerStageRole::Inductor))
                });
                if touches_inductor {
                    switch_nets.insert(nid);
                    net_is_power.insert(nid);
                    rail_weight.entry(nid).or_insert(4.0);
                }
            }
        }
    }

    // Promote 2-pin inductors connected to a converter switch net even if their
    // other side wasn't yet classified.
    for inst in &project.instances {
        if roles.contains_key(&inst.id) {
            continue;
        }
        let Some(terms) = inst_nets.get(&inst.id) else {
            continue;
        };
        if terms.len() == 2 && terms.iter().any(|&(_, nid)| switch_nets.contains(&nid)) {
            let desig_u = inst.designator.to_ascii_uppercase();
            if desig_u.starts_with('L') {
                roles.insert(inst.id, PowerStageRole::Inductor);
            }
        }
    }

    // 3. Build directed causal power-train edges `(u -> v)` where stage_rank(u) < stage_rank(v)
    //    (or upstream voltage > downstream voltage across converters/inductors/protection).
    let mut adj: BTreeMap<Id, Vec<PowerFlowEdge>> = BTreeMap::new();
    let mut in_deg: BTreeMap<Id, usize> = BTreeMap::new();
    for &id in roles.keys() {
        in_deg.insert(id, 0);
    }

    for &nid in &net_is_power {
        let Some(peers) = net_insts.get(&nid) else {
            continue;
        };
        let w = rail_weight.get(&nid).copied().unwrap_or(1.5);
        let staged: Vec<(Id, PowerStageRole)> = peers
            .iter()
            .filter_map(|&pid| roles.get(&pid).map(|&r| (pid, r)))
            .collect();

        for i in 0..staged.len() {
            for j in 0..staged.len() {
                if i == j {
                    continue;
                }
                let (u, ru) = staged[i];
                let (v, rv) = staged[j];
                // Skip decoupling caps in main chain edges (they bind via Hungarian pin-pair affinity!).
                if ru == PowerStageRole::DecouplingCap || rv == PowerStageRole::DecouplingCap {
                    continue;
                }
                // Check direct causal progression along power train stages.
                let forward = ru.rank() < rv.rank()
                    && (rv.rank() - ru.rank() <= 3
                        || (ru == PowerStageRole::InputConnector
                            && rv == PowerStageRole::Converter));
                if forward {
                    let edges_u = adj.entry(u).or_default();
                    if !edges_u.iter().any(|e| e.downstream == v && e.net == nid) {
                        edges_u.push(PowerFlowEdge {
                            upstream: u,
                            downstream: v,
                            net: nid,
                            weight: w,
                        });
                        *in_deg.entry(v).or_insert(0) += 1;
                    }
                }
            }
        }
    }

    // 4. Extract connected power-train chains starting from source roots (in_deg == 0).
    let mut roots: Vec<Id> = roles
        .iter()
        .filter(|&(id, role)| {
            *role != PowerStageRole::DecouplingCap && in_deg.get(id).copied().unwrap_or(0) == 0
        })
        .map(|(&id, _)| id)
        .collect();
    roots.sort_by_key(|&id| (roles.get(&id).map_or(99, |r| r.rank()), id));

    let mut visited_in_chain: BTreeSet<Id> = BTreeSet::new();
    for root in roots {
        if visited_in_chain.contains(&root) {
            continue;
        }
        let mut chain_nodes: BTreeSet<Id> = BTreeSet::new();
        let mut chain_edges: Vec<PowerFlowEdge> = Vec::new();
        let mut q: VecDeque<Id> = VecDeque::new();
        q.push_back(root);
        chain_nodes.insert(root);

        while let Some(u) = q.pop_front() {
            if let Some(es) = adj.get(&u) {
                for e in es {
                    chain_edges.push(e.clone());
                    if chain_nodes.insert(e.downstream) {
                        q.push_back(e.downstream);
                    }
                }
            }
        }

        if chain_nodes.len() < 2 || chain_edges.is_empty() {
            continue;
        }
        visited_in_chain.extend(chain_nodes.iter().copied());

        let mut stages: Vec<PowerStageNode> = chain_nodes
            .iter()
            .filter_map(|&id| {
                let role = *roles.get(&id)?;
                let desig = project
                    .instance(id)
                    .map_or_else(|| format!("#{id}"), |i| i.designator.clone());
                let rnets: Vec<Id> = inst_nets
                    .get(&id)
                    .map(|ts| {
                        let set: BTreeSet<Id> = ts
                            .iter()
                            .filter_map(|&(_, nid)| net_is_power.contains(&nid).then_some(nid))
                            .collect();
                        set.into_iter().collect()
                    })
                    .unwrap_or_default();
                Some(PowerStageNode {
                    instance: id,
                    designator: desig,
                    role,
                    rail_nets: rnets,
                    stage_rank: role.rank(),
                })
            })
            .collect();
        stages.sort_by_key(|s| (s.stage_rank, s.instance));

        let flow_axis = derive_chain_flow_axis(project, &stages);
        plan.chains.push(PowerTrainChain {
            stages,
            edges: chain_edges,
            flow_axis,
        });
    }

    // 5. Identify high-di/dt switching hot loops around each switch node.
    for &sw_net in &switch_nets {
        let Some(peers) = net_insts.get(&sw_net) else {
            continue;
        };
        let Some(&conv_id) = peers
            .iter()
            .find(|pid| roles.get(pid) == Some(&PowerStageRole::Converter))
        else {
            continue;
        };
        let mut members: BTreeSet<Id> = BTreeSet::new();
        members.insert(conv_id);
        for &pid in peers {
            if matches!(
                roles.get(&pid),
                Some(PowerStageRole::Inductor | PowerStageRole::Protection)
            ) {
                members.insert(pid);
            }
        }
        // Include input & output bulk caps on rails directly touching converter/inductor.
        let conv_rails: BTreeSet<Id> = inst_nets
            .get(&conv_id)
            .map(|ts| {
                ts.iter()
                    .filter_map(|&(_, nid)| net_is_power.contains(&nid).then_some(nid))
                    .collect()
            })
            .unwrap_or_default();
        for &rid in &conv_rails {
            if let Some(rpeers) = net_insts.get(&rid) {
                for &rp in rpeers {
                    if matches!(
                        roles.get(&rp),
                        Some(PowerStageRole::OutputBulkCap | PowerStageRole::DecouplingCap)
                    ) {
                        members.insert(rp);
                    }
                }
            }
        }
        if members.len() >= 2 {
            plan.hot_loops.push(SwitchingHotLoop {
                converter: conv_id,
                switch_net: sw_net,
                members: members.into_iter().collect(),
            });
        }
    }

    // 6. Solve exact Hungarian pin-pair decoupling bindings per target IC!
    plan.decoupling_bindings =
        solve_decoupling_bindings(project, &net_is_power, &net_is_ground, &inst_nets);
    plan.power_nets = net_is_power;
    plan.ground_nets = net_is_ground;
    plan.roles = roles;
    plan
}

/// Match decoupling capacitors to exact `(VDD, GND)` pin pairs on their target
/// IC using the deterministic Hungarian minimum-cost bipartite matching solver.
fn solve_decoupling_bindings(
    project: &Project,
    power_nets: &BTreeSet<Id>,
    ground_nets: &BTreeSet<Id>,
    inst_nets: &BTreeMap<Id, Vec<(TerminalId, Id)>>,
) -> Vec<DecouplingBinding> {
    let links = derive_companion_links(project);
    let mut caps_by_target: BTreeMap<(Id, Id), Vec<Id>> = BTreeMap::new();

    for link in &links {
        if !link.is_decoupling_check(project) {
            continue;
        }
        // Find the power rail shared by `link.instance` and `link.target_instance`.
        let Some(cap_terms) = inst_nets.get(&link.instance) else {
            continue;
        };
        let pwr_net = link
            .shared_net
            .filter(|n| power_nets.contains(n))
            .or_else(|| {
                cap_terms
                    .iter()
                    .find_map(|&(_, nid)| power_nets.contains(&nid).then_some(nid))
            });
        if let Some(pn) = pwr_net {
            let entry = caps_by_target
                .entry((link.target_instance, pn))
                .or_default();
            if !entry.contains(&link.instance) {
                entry.push(link.instance);
            }
        }
    }

    let mut bindings = Vec::new();
    for ((target_id, power_net), mut caps) in caps_by_target {
        caps.sort_unstable();
        let Some(target_inst) = project.instance(target_id) else {
            continue;
        };
        let Some(target_pl) = project.placement_of(target_id) else {
            continue;
        };
        let Some(target_fp) = LocalPartFootprint::of(project, target_id) else {
            continue;
        };
        let Some(target_terms) = inst_nets.get(&target_id) else {
            continue;
        };

        // Resolve local pad positions for every power terminal and ground terminal on target IC.
        let pad_locals = local_pad_positions_by_terminal(project, target_id);
        let pwr_pins: Vec<(TerminalId, Point)> = target_terms
            .iter()
            .filter(|&&(_, nid)| nid == power_net)
            .filter_map(|&(tid, _)| pad_locals.get(&tid).map(|&pt| (tid, pt)))
            .collect();
        let gnd_pins: Vec<(TerminalId, Id, Point)> = target_terms
            .iter()
            .filter(|&&(_, nid)| ground_nets.contains(&nid))
            .filter_map(|&(tid, nid)| pad_locals.get(&tid).map(|&pt| (tid, nid, pt)))
            .collect();

        if pwr_pins.is_empty() {
            continue;
        }

        // For each power pin on the IC, pair it with its closest local GND pin to form
        // a supply+return decoupling slot!
        type DecapPinSlot = (TerminalId, Option<(TerminalId, Id)>, Point);
        let mut slots: Vec<DecapPinSlot> = Vec::new();
        for &(pt_id, pt_pos) in &pwr_pins {
            let nearest_gnd = gnd_pins
                .iter()
                .min_by(|a, b| distance(pt_pos, a.2).total_cmp(&distance(pt_pos, b.2)));
            let (gnd_info, anchor_local) = match nearest_gnd {
                Some(&(gt_id, g_net, g_pos)) => (
                    Some((gt_id, g_net)),
                    [0.5 * (pt_pos[0] + g_pos[0]), 0.5 * (pt_pos[1] + g_pos[1])],
                ),
                None => (None, pt_pos),
            };
            slots.push((pt_id, gnd_info, anchor_local));
        }

        let target_tr = LocalPartFootprint::pose_transform(
            target_pl.position_mm(),
            target_pl.rotation_mdeg,
            target_pl.layer,
        );
        // Ensure at least as many slots as caps (replicate power pin slots cyclically if needed).
        let base_slot_count = slots.len();
        while slots.len() < caps.len() {
            let idx = slots.len() % base_slot_count;
            slots.push(slots[idx]);
        }

        // Build integer micrometre cost matrix `cost[cap_idx][slot_idx]`.
        let mut cost: Vec<Vec<i64>> = Vec::with_capacity(caps.len());
        for &cap_id in &caps {
            let cap_pos = project
                .placement_of(cap_id)
                .map_or(target_pl.position_mm(), |p| p.position_mm());
            let mut row = Vec::with_capacity(slots.len());
            for &(_, _, anchor_local) in &slots {
                let anchor_world = target_tr.apply(anchor_local);
                let d_um = (distance(cap_pos, anchor_world) * 1000.0).round() as i64;
                row.push(d_um.max(0));
            }
            cost.push(row);
        }

        let assign = hungarian_min_cost(&cost);
        let fallback_gnd = gnd_pins.first().map_or(0, |&(_, nid, _)| nid);
        let _ = target_fp;

        for (ci, &cap_id) in caps.iter().enumerate() {
            let si = assign.get(ci).copied().unwrap_or(0);
            let Some(&(pt_id, gnd_info, anchor_local)) = slots.get(si) else {
                continue;
            };
            let cap_desig = project
                .instance(cap_id)
                .map_or_else(|| format!("#{cap_id}"), |i| i.designator.clone());
            let (target_ground_terminal, ground_net) = match gnd_info {
                Some((gt, gn)) => (Some(gt), gn),
                None => (None, fallback_gnd),
            };
            let assigned_distance_um = cost.get(ci).and_then(|r| r.get(si)).copied().unwrap_or(0);

            bindings.push(DecouplingBinding {
                capacitor: cap_id,
                capacitor_designator: cap_desig,
                target_ic: target_id,
                target_designator: target_inst.designator.clone(),
                power_net,
                ground_net,
                target_power_terminal: pt_id,
                target_ground_terminal,
                target_local_anchor_mm: anchor_local,
                assigned_distance_um,
            });
        }
    }

    bindings
}

/// Compute monotonic power-train alignment and decoupling-cap adjacency moves
/// for UNLOCKED components. Strictly preserves ALL `locked` placements (`0 nm / 0 mdeg`).
pub fn plan_power_flow_moves(project: &Project, plan: &PowerFlowPlan) -> Result<Vec<PartMove>> {
    let board = project.board();
    let bb = board.bounds();
    let mut target_pos_by_inst: BTreeMap<Id, (Point, f64, Layer)> = BTreeMap::new();

    // 1. Place unlocked decoupling caps tightly adjacent to their Hungarian-assigned
    //    IC `(power_pin, ground_pin)` midpoint!
    for binding in &plan.decoupling_bindings {
        if is_placement_locked(project, binding.capacitor) {
            continue;
        }
        let Some(cap_pl) = project.placement_of(binding.capacitor) else {
            continue;
        };
        let Some(ic_pl) = project.placement_of(binding.target_ic) else {
            continue;
        };
        let Some(ic_fp) = LocalPartFootprint::of(project, binding.target_ic) else {
            continue;
        };
        let Some(cap_fp) = LocalPartFootprint::of(project, binding.capacitor) else {
            continue;
        };

        let ic_tr = LocalPartFootprint::pose_transform(
            ic_pl.position_mm(),
            ic_pl.rotation_mdeg,
            ic_pl.layer,
        );
        let ic_center = ic_pl.position_mm();
        let anchor_world = ic_tr.apply(binding.target_local_anchor_mm);
        let mut dir = [
            anchor_world[0] - ic_center[0],
            anchor_world[1] - ic_center[1],
        ];
        let dlen = dir[0].hypot(dir[1]);
        if dlen > 1e-3 {
            dir = [dir[0] / dlen, dir[1] / dlen];
        } else {
            dir = [1.0, 0.0];
        }

        let cap_r = 0.5
            * (cap_fp.local_bounds.max[0] - cap_fp.local_bounds.min[0])
                .max(cap_fp.local_bounds.max[1] - cap_fp.local_bounds.min[1]);
        let ic_margin = 0.6;
        let _ = ic_fp;
        let step = (cap_r + ic_margin).clamp(1.0, DECAP_TARGET_RADIUS_MM);
        let desired = [
            (anchor_world[0] + dir[0] * step).clamp(bb.min[0] + 1.5, bb.max[0] - 1.5),
            (anchor_world[1] + dir[1] * step).clamp(bb.min[1] + 1.5, bb.max[1] - 1.5),
        ];
        if distance(cap_pl.position_mm(), desired) > 0.2 {
            target_pos_by_inst.insert(
                binding.capacitor,
                (desired, cap_pl.rotation_deg(), cap_pl.layer),
            );
        }
    }

    // 2. Enforce monotonic forward progression along each causal power-train chain
    //    for UNLOCKED stages whose current order is inverted relative to `flow_axis`!
    for chain in &plan.chains {
        let u = chain.flow_axis;
        let mut cur_proj: BTreeMap<Id, f64> = BTreeMap::new();
        for st in &chain.stages {
            if let Some(pl) = project.placement_of(st.instance) {
                let p = pl.position_mm();
                cur_proj.insert(st.instance, p[0] * u[0] + p[1] * u[1]);
            }
        }

        for edge in &chain.edges {
            let (Some(&pu), Some(&pv)) =
                (cur_proj.get(&edge.upstream), cur_proj.get(&edge.downstream))
            else {
                continue;
            };
            if pv >= pu + MIN_STAGE_STEP_MM {
                continue;
            }
            if is_placement_locked(project, edge.downstream) {
                continue;
            }
            let Some(pl_v) = project.placement_of(edge.downstream) else {
                continue;
            };
            let delta = (pu + MIN_STAGE_STEP_MM) - pv;
            let p_cur = target_pos_by_inst
                .get(&edge.downstream)
                .map_or(pl_v.position_mm(), |t| t.0);
            let next_p = [
                (p_cur[0] + u[0] * delta).clamp(bb.min[0] + 1.5, bb.max[0] - 1.5),
                (p_cur[1] + u[1] * delta).clamp(bb.min[1] + 1.5, bb.max[1] - 1.5),
            ];
            cur_proj.insert(edge.downstream, next_p[0] * u[0] + next_p[1] * u[1]);
            target_pos_by_inst.insert(edge.downstream, (next_p, pl_v.rotation_deg(), pl_v.layer));
        }
    }

    Ok(target_pos_by_inst
        .into_iter()
        .map(|(instance, (position, rotation_deg, layer))| PartMove {
            instance,
            position,
            rotation_deg,
            layer,
        })
        .collect())
}

/// Pose-solver energy term for causal power-train monotonic flow, switching
/// hot-loop compactness, and Hungarian pin-pair decoupling proximity.
pub(crate) fn power_flow_pose_energy(
    plan: &PowerFlowPlan,
    poses: &BTreeMap<Id, Pose>,
    _footprints: &BTreeMap<Id, LocalPartFootprint>,
) -> f64 {
    let mut energy = 0.0;

    // 1. Causal power-train monotonic flow + current-weighted connectivity.
    for chain in &plan.chains {
        let u = chain.flow_axis;
        for edge in &chain.edges {
            let (Some(pu), Some(pv)) = (poses.get(&edge.upstream), poses.get(&edge.downstream))
            else {
                continue;
            };
            let a = pu.position.to_mm_f64();
            let b = pv.position.to_mm_f64();
            let proj_a = a[0] * u[0] + a[1] * u[1];
            let proj_b = b[0] * u[0] + b[1] * u[1];
            // Penalize backward (non-monotonic) power flow strongly!
            let backward = (proj_a + MIN_STAGE_STEP_MM - proj_b).max(0.0);
            energy += edge.weight * (15.0 * backward + 1.5 * distance(a, b));
        }
    }

    // 2. Switching hot-loop area & perimeter compactness.
    for hot in &plan.hot_loops {
        let pts: Vec<Point> = hot
            .members
            .iter()
            .filter_map(|id| poses.get(id).map(|p| p.position.to_mm_f64()))
            .collect();
        if pts.len() >= 2 {
            let mut min_x = f64::INFINITY;
            let mut max_x = f64::NEG_INFINITY;
            let mut min_y = f64::INFINITY;
            let mut max_y = f64::NEG_INFINITY;
            for p in &pts {
                min_x = min_x.min(p[0]);
                max_x = max_x.max(p[0]);
                min_y = min_y.min(p[1]);
                max_y = max_y.max(p[1]);
            }
            let w = max_x - min_x;
            let h = max_y - min_y;
            energy += 4.0 * (w + h) + 0.5 * (w * h);
        }
    }

    // 3. Exact pin-pair decoupling proximity.
    for binding in &plan.decoupling_bindings {
        let (Some(cap_pose), Some(ic_pose)) =
            (poses.get(&binding.capacitor), poses.get(&binding.target_ic))
        else {
            continue;
        };
        let ic_tr = LocalPartFootprint::pose_transform(
            ic_pose.position.to_mm_f64(),
            ic_pose.rotation,
            ic_pose.side,
        );
        let target_pt = ic_tr.apply(binding.target_local_anchor_mm);
        let d = distance(cap_pose.position.to_mm_f64(), target_pt);
        let excess = (d - DECAP_TARGET_RADIUS_MM).max(0.0);
        energy += 5.0 * d + 25.0 * excess;
    }

    energy
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn is_ground_name(upper: &str) -> bool {
    upper == "GND"
        || upper == "AGND"
        || upper == "DGND"
        || upper == "PGND"
        || upper == "VSS"
        || upper.ends_with("_GND")
        || upper.starts_with("GND_")
}

fn derive_chain_flow_axis(project: &Project, stages: &[PowerStageNode]) -> [f64; 2] {
    let first_pos = stages
        .first()
        .and_then(|s| project.placement_of(s.instance))
        .map(|p| p.position_mm());
    let last_pos = stages
        .last()
        .and_then(|s| project.placement_of(s.instance))
        .map(|p| p.position_mm());
    if let (Some(a), Some(b)) = (first_pos, last_pos) {
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        let len = dx.hypot(dy);
        if len > 1.0 {
            return [dx / len, dy / len];
        }
    }
    [1.0, 0.0]
}

fn local_pad_positions_by_terminal(project: &Project, instance: Id) -> BTreeMap<TerminalId, Point> {
    let mut map = BTreeMap::new();
    let Some(inst) = project.instance(instance) else {
        return map;
    };
    let Ok(resolved) = instances::resolve(&project.library, inst) else {
        return map;
    };
    let Some(physical) = resolved.physical else {
        return map;
    };
    let footprint = &physical.footprint.definition;
    let binding = &physical.binding.definition;
    let datum = &footprint.datum;
    let to_datum =
        crate::geometry::Transform2::translation([-datum.offset()[0], -datum.offset()[1]]).then(
            &crate::geometry::Transform2 {
                translate: [0.0, 0.0],
                rotation_deg: -datum.rotation_deg(),
                mirror: false,
            },
        );
    for pad in &footprint.pads {
        let Some(pkg_t) = pad.terminal else {
            continue;
        };
        let Some(comp_t) = binding.terminal_of(pkg_t) else {
            continue;
        };
        let center = pad.frame().then(&to_datum).apply([0.0, 0.0]);
        map.entry(comp_t).or_insert(center);
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use crate::functions::{Drive, Function, SignalKind, TerminalFunctions};
    use crate::ids::{DefinitionId, Endpoint, FunctionId, PackageTerminalId, PadId};
    use crate::library::{PackageTerminal, Terminal, TerminalClass, TerminalMap};
    use crate::model::{Net, Placement};
    use crate::units::{Angle, PointNm};

    #[test]
    fn hungarian_min_cost_finds_global_optimum_deterministically() {
        let cost = vec![
            vec![9, 2, 7, 8],
            vec![6, 4, 3, 7],
            vec![5, 8, 1, 8],
            vec![7, 6, 9, 4],
        ];
        let assign = hungarian_min_cost(&cost);
        assert_eq!(assign.len(), 4);
        let total: i64 = assign.iter().enumerate().map(|(r, &c)| cost[r][c]).sum();
        assert_eq!(total, 13);
        let unique: BTreeSet<usize> = assign.iter().copied().collect();
        assert_eq!(unique.len(), 4);
    }

    #[test]
    fn causal_power_train_extracts_chain_enforces_monotonic_flow_and_keeps_locked_fixed()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut proj = engine.project().clone();
        let base_inst = proj.instances.first().cloned().ok_or("demo instance")?;
        let base_phys = base_inst.physical.ok_or("demo physical")?;
        let tpl_comp = proj
            .library
            .components
            .iter()
            .find(|c| c.id == base_inst.component.id)
            .cloned()
            .ok_or("demo comp")?;
        let tpl_bind = proj
            .library
            .bindings
            .iter()
            .find(|b| b.id == base_phys.binding)
            .cloned()
            .ok_or("demo bind")?;
        let tpl_fp = proj
            .library
            .footprints
            .iter()
            .find(|f| f.id == base_phys.footprint)
            .cloned()
            .ok_or("demo fp")?;
        let tpl_pkg = proj
            .library
            .packages
            .iter()
            .find(|p| p.id == tpl_bind.definition.package.id)
            .cloned()
            .ok_or("demo pkg")?;
        let tpl_pad = tpl_fp.definition.pads.first().cloned().ok_or("demo pad")?;

        proj.instances.clear();
        proj.placements.clear();
        proj.nets.clear();
        proj.tracks.clear();
        proj.vias.clear();

        let mut add_part = |tag: u64,
                            desig: &str,
                            prefix: &str,
                            val: Option<&str>,
                            term_dirs: &[(u32, &str, Direction)],
                            pos: [f64; 2],
                            locked: bool|
         -> std::result::Result<Id, Box<dyn std::error::Error>> {
            let comp_id = DefinitionId(8000 + tag);
            let pkg_id = DefinitionId(8100 + tag);
            let fp_id = DefinitionId(8200 + tag);
            let bind_id = DefinitionId(8300 + tag);
            let inst_id = 4000 + tag;

            let mut comp = tpl_comp.clone();
            comp.id = comp_id;
            comp.meta.name = format!("Part_{desig}");
            comp.definition.designator_prefix = prefix.into();
            comp.definition.implementations = vec![crate::ids::BindingRef {
                id: bind_id,
                revision: tpl_bind.revision,
            }];
            comp.definition.terminals = term_dirs
                .iter()
                .map(|&(idx, tname, dir)| Terminal {
                    id: TerminalId(idx),
                    name: tname.into(),
                    class: TerminalClass::Electrical(TerminalFunctions {
                        functions: vec![Function {
                            id: FunctionId(1),
                            label: tname.into(),
                            direction: dir,
                            signal: SignalKind::Power,
                            drive: Drive::None,
                            resource_role: None,
                            mux: None,
                            mux_table: None,
                            source: None,
                            electrical: None,
                            output_enable: None,
                        }],
                        design_default: Some(FunctionId(1)),
                        gpio: None,
                        options: Vec::new(),
                    }),
                    note: None,
                })
                .collect();
            proj.library.components.push(comp);

            let mut pkg = tpl_pkg.clone();
            pkg.id = pkg_id;
            pkg.meta.name = format!("Pkg_{desig}");
            pkg.definition.terminals = term_dirs
                .iter()
                .map(|&(idx, _, _)| PackageTerminal {
                    id: PackageTerminalId(idx),
                    designation: format!("{idx}"),
                })
                .collect();
            proj.library.packages.push(pkg);

            let mut fp = tpl_fp.clone();
            fp.id = fp_id;
            fp.meta.name = format!("Fp_{desig}");
            fp.definition.package.id = pkg_id;
            fp.definition.pads = term_dirs
                .iter()
                .enumerate()
                .map(|(k, &(idx, _, _))| {
                    let mut p = tpl_pad.clone();
                    p.id = PadId(idx);
                    p.number = format!("{idx}");
                    p.terminal = Some(PackageTerminalId(idx));
                    p.position = PointNm::from_mm_f64_rounded([(k as f64 - 0.5) * 1.5, 0.0])
                        .unwrap_or_default();
                    p
                })
                .collect();
            proj.library.footprints.push(fp);

            let mut bind = tpl_bind.clone();
            bind.id = bind_id;
            bind.meta.name = format!("Bind_{desig}");
            bind.definition.component = comp_id;
            bind.definition.package.id = pkg_id;
            bind.definition.footprints = vec![crate::ids::FootprintRef {
                id: fp_id,
                revision: tpl_fp.revision,
            }];
            bind.definition.mappings = term_dirs
                .iter()
                .map(|&(idx, _, _)| TerminalMap {
                    package_terminal: PackageTerminalId(idx),
                    terminal: TerminalId(idx),
                    pin_delay: None,
                })
                .collect();
            proj.library.bindings.push(bind);

            let mut inst = base_inst.clone();
            inst.id = inst_id;
            inst.designator = desig.into();
            inst.component.id = comp_id;
            inst.physical = Some(crate::model::PhysicalChoice {
                binding: bind_id,
                footprint: fp_id,
            });
            inst.properties.clear();
            let _ = val;
            proj.instances.push(inst);
            proj.placements.push(Placement {
                instance: inst_id,
                position: PointNm::from_mm_f64_rounded(pos)?,
                rotation_mdeg: Angle::ZERO,
                layer: Layer::Top,
                locked,
                fill_override: Default::default(),
                pad_fill_overrides: Default::default(),
            });
            Ok(inst_id)
        };

        let j1 = add_part(
            1,
            "J1",
            "J",
            None,
            &[
                (1, "VIN", Direction::PowerOutput),
                (2, "GND", Direction::Passive),
            ],
            [5.0, 15.0],
            true,
        )?;
        let d1 = add_part(
            2,
            "D1",
            "D",
            None,
            &[(1, "A", Direction::Passive), (2, "K", Direction::Passive)],
            [11.0, 15.0],
            false,
        )?;
        let u1 = add_part(
            3,
            "U1",
            "U",
            None,
            &[
                (1, "VIN", Direction::PowerInput),
                (2, "SW", Direction::PowerOutput),
                (3, "GND", Direction::Passive),
            ],
            [18.0, 15.0],
            false,
        )?;
        let l1 = add_part(
            4,
            "L1",
            "L",
            Some("4.7uH"),
            &[(1, "1", Direction::Passive), (2, "2", Direction::Passive)],
            [10.0, 15.0],
            false,
        )?;
        let c1 = add_part(
            5,
            "C1",
            "C",
            Some("22uF"),
            &[(1, "1", Direction::Passive), (2, "2", Direction::Passive)],
            [14.0, 15.0],
            false,
        )?;
        let u2 = add_part(
            6,
            "U2",
            "U",
            None,
            &[
                (1, "VDD", Direction::PowerInput),
                (2, "GND", Direction::Passive),
                (3, "IO", Direction::Bidirectional),
            ],
            [42.0, 15.0],
            true,
        )?;

        proj.nets.extend([
            Net {
                id: 5001,
                name: "+12V_IN".into(),
                terminals: vec![
                    Endpoint {
                        instance: j1,
                        terminal: TerminalId(1),
                    },
                    Endpoint {
                        instance: d1,
                        terminal: TerminalId(1),
                    },
                    Endpoint {
                        instance: u1,
                        terminal: TerminalId(1),
                    },
                ],
            },
            Net {
                id: 5002,
                name: "SW_NODE".into(),
                terminals: vec![
                    Endpoint {
                        instance: u1,
                        terminal: TerminalId(2),
                    },
                    Endpoint {
                        instance: l1,
                        terminal: TerminalId(1),
                    },
                ],
            },
            Net {
                id: 5003,
                name: "+3V3".into(),
                terminals: vec![
                    Endpoint {
                        instance: l1,
                        terminal: TerminalId(2),
                    },
                    Endpoint {
                        instance: c1,
                        terminal: TerminalId(1),
                    },
                    Endpoint {
                        instance: u2,
                        terminal: TerminalId(1),
                    },
                ],
            },
            Net {
                id: 5004,
                name: "GND".into(),
                terminals: vec![
                    Endpoint {
                        instance: j1,
                        terminal: TerminalId(2),
                    },
                    Endpoint {
                        instance: d1,
                        terminal: TerminalId(2),
                    },
                    Endpoint {
                        instance: u1,
                        terminal: TerminalId(3),
                    },
                    Endpoint {
                        instance: c1,
                        terminal: TerminalId(2),
                    },
                    Endpoint {
                        instance: u2,
                        terminal: TerminalId(2),
                    },
                ],
            },
        ]);

        let original = proj.clone();
        let pf = analyze_power_flow(&proj);
        assert_eq!(pf.roles.get(&j1), Some(&PowerStageRole::InputConnector));
        assert_eq!(pf.roles.get(&d1), Some(&PowerStageRole::Protection));
        assert_eq!(pf.roles.get(&u1), Some(&PowerStageRole::Converter));
        assert_eq!(pf.roles.get(&l1), Some(&PowerStageRole::Inductor));
        assert_eq!(pf.roles.get(&u2), Some(&PowerStageRole::Load));
        assert!(
            !pf.chains.is_empty(),
            "expected extracted causal power-train chain"
        );
        assert!(
            !pf.hot_loops.is_empty(),
            "expected converter switching hot loop"
        );

        let moves = plan_power_flow_moves(&proj, &pf)?;
        for mv in &moves {
            if let Some(p) = proj
                .placements
                .iter_mut()
                .find(|p| p.instance == mv.instance)
            {
                p.position = PointNm::from_mm_f64_rounded(mv.position)?;
                p.rotation_mdeg = Angle::from_degrees_f64_rounded(mv.rotation_deg)?;
            }
        }
        crate::plan::route_loop::assert_locked_poses_unchanged(&original, &proj)?;
        let x_u1 = proj.placement_of(u1).ok_or("u1")?.position_mm()[0];
        let x_l1 = proj.placement_of(l1).ok_or("l1")?.position_mm()[0];
        assert!(
            x_l1 > x_u1,
            "inductor L1 (x={x_l1}) must be pushed downstream of converter U1 (x={x_u1})"
        );
        Ok(())
    }
}
