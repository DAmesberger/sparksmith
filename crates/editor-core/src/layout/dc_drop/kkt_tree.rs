//! Physics-aware Stage 1 Power Delivery Network (PDN) sizing (`D4` locked):
//!
//! 1. Derives per-branch currents $I_e$ along a deterministic `SupplySource -> LoadSink`
//!    rooted spanning tree from explicit floorplan power plans, component pin electrical
//!    declarations (`current_max_ua`), and net-profile overrides — never fabricating
//!    unverified currents.
//! 2. Computes exact **KKT area-minimizing IR-drop branch widths** on general rooted
//!    power trees in $O(|V|)$ closed form:
//!    - Bottom-up subtree factor $Q(u) = \sqrt{\sum_c (\ell_{u,c}\sqrt{I_{u,c}} + Q(c))^2}$,
//!    - Top-down exact width $w_e^{\text{KKT}} = \sqrt{I_e}\,\frac{\rho_s (\ell_e\sqrt{I_e} + Q(c))}{\Delta V_{\text{rem}}(u)}$.
//!
//!    Sheet resistance $\rho_s = \rho_{\text{Cu}}(T) / t_{\text{Cu}}$ is taken
//!    strictly from the board's [`crate::model::Stackup`] and IEC 60028 copper resistivity.
//! 3. Takes the maximum with the designer/profile-declared IPC-2152 [`crate::rules::current::CurrentRule`]
//!    table (`strict no-builtin-data`), emitting [`PdnDiagnosticKind::UnverifiedThermalCapacity`]
//!    whenever thermal ampacity cannot be verified from a sourced table.
//! 4. Sizes **parallel barrel via clusters** with clearance-respecting staggered hex
//!    placement and places adjacent **GND return vias** (flagging cross-plane transitions
//!    that require a nearby plane-to-plane decoupling capacitor).
use super::{
    COPPER_RESISTIVITY_OHM_MM, ViaBarrelSpec, discover_power_rails, stackup_foil_thickness_mm,
};
use crate::geometry::{Point, distance};
use crate::ids::Id;
use crate::instances;
use crate::layout::limits::BoardRules;
use crate::layout::{self, WorldPad};
use crate::model::board::flatten;
use crate::model::{CopperLayer, Project};
use crate::rules::CopperObject;
use crate::rules::current::{ThermalWidthLookup, resolve_effective_current_rule};
use crate::units::{Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// IEC 60028 linear temperature coefficient of annealed copper resistivity at 20 °C (1/K).
pub const COPPER_TEMP_COEFF_PER_K: f64 = 0.003_93;

/// Provenance of a power-tree branch current.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum BranchCurrentBasis {
    /// Derived by summing declared downstream load currents in the power tree.
    DeclaredLoadSum,
    /// Taken from an explicit [`crate::model::floorplan::PowerBranch`] declaration.
    DeclaredBranch,
    /// Bounded from a declared regulator / supply source `current_max_ua`.
    DeclaredSourceLimit,
    /// Taken from a net-profile or net-class electrical override.
    NetProfileDeclared,
    /// No current was declared anywhere on the rail or its loads (never fabricated).
    Unknown,
}

/// Structured diagnostic category emitted during Stage 1 PDN physics sizing.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PdnDiagnosticKind {
    /// Strict `D4` / `no-builtin-data` warning: branch carries current without a
    /// covering user/profile-declared IPC-2152 [`crate::rules::current::CurrentTable`].
    UnverifiedThermalCapacity,
    /// Branch or rail has no declared current; sized to rule minimum only.
    UnknownBranchCurrent,
    /// Stackup has no declared `barrel_plating` thickness for via-cluster drop math.
    MissingBarrelPlating,
    /// Bounded pad neckdown applied; its extra series resistance was counted in $\Delta V$.
    NeckdownResistanceNotice,
    /// Transition switches between distinct reference planes (e.g. `L2 GND` ↔ `L3 PWR`)
    /// and needs a nearby plane-to-plane decoupling capacitor for return current.
    PlaneTransitionDecouplingRecommended,
    /// Requested via cluster count could not be fully placed within clearance rules.
    ViaClusterCapacityShortfall,
}

/// One structured diagnostic emitted by Stage 1 PDN sizing or via planning.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PdnDiagnostic {
    pub kind: PdnDiagnosticKind,
    pub net: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_a: Option<f64>,
    pub message: String,
}

/// Supply source node on a power rail tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SupplySource {
    pub instance: Id,
    pub designator: String,
    pub position: PointNm,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_current_ua: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voltage_mv: Option<i64>,
}

/// Load sink node on a power rail tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LoadSink {
    pub instance: Id,
    pub designator: String,
    pub position: PointNm,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_ua: Option<u32>,
    pub source_note: String,
}

/// One directed edge in the rooted power distribution tree (`parent -> child`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PowerTreeEdge {
    pub index: usize,
    pub parent: usize,
    pub child: usize,
    pub from_pos: PointNm,
    pub to_pos: PointNm,
    pub length_nm: Nm,
    pub current_a: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_ua: Option<u64>,
    pub basis: BranchCurrentBasis,
    pub label: String,
}

/// Derived rooted `SupplySource -> LoadSink` power distribution tree for one rail.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PowerTree {
    pub net: Id,
    pub net_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voltage_mv: Option<i64>,
    pub sources: Vec<SupplySource>,
    pub sinks: Vec<LoadSink>,
    /// Tree vertices in index order (`0` is the primary root `SupplySource`).
    pub node_positions: Vec<PointNm>,
    pub node_labels: Vec<String>,
    pub edges: Vec<PowerTreeEdge>,
    pub total_current_a: f64,
    pub total_basis: BranchCurrentBasis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_net: Option<Id>,
}

/// Configuration for Stage 1 KKT IR-drop + IPC-2152 sizing and via clusters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KktTreeConfig {
    /// Target copper layer whose foil thickness comes from `project.stackup`.
    pub layer: CopperLayer,
    /// Explicit IR-drop budget in Volts (`None` derives `default_drop_fraction * V_rail`).
    pub delta_v_max_v: Option<f64>,
    /// Default fraction of nominal rail voltage allocated to copper IR drop (`0.02` = 2%).
    pub default_drop_fraction: f64,
    /// Fallback IR-drop budget (Volts) when neither `delta_v_max_v` nor rail `voltage_mv` is declared.
    pub fallback_drop_v: f64,
    /// Copper bulk resistivity at 20 °C, Ω·mm (default IEC 60028 [`COPPER_RESISTIVITY_OHM_MM`]).
    pub resistivity_ohm_mm: f64,
    /// Maximum allowed pad neckdown length (nm, default `1.5 mm`).
    pub max_neckdown_len_nm: Nm,
    /// Optional pad width constraint for bounded neckdown near fine pads (`None` = no neckdown).
    pub pad_neckdown_width_nm: Option<Nm>,
    /// Optional user/profile-declared per-via current budget in Amperes (strictly never hardcoded!).
    pub per_via_current_budget_a: Option<f64>,
    /// Maximum allowed voltage drop across a via-cluster transition, Volts (default `5 mV`).
    pub via_delta_v_max_v: f64,
    /// Branch current threshold (Amperes) above which missing IPC-2152 thermal tables emit
    /// [`PdnDiagnosticKind::UnverifiedThermalCapacity`].
    pub thermal_warning_threshold_a: f64,
}

impl Default for KktTreeConfig {
    fn default() -> Self {
        Self {
            layer: CopperLayer::Top,
            delta_v_max_v: None,
            default_drop_fraction: 0.02,
            fallback_drop_v: 0.05,
            resistivity_ohm_mm: COPPER_RESISTIVITY_OHM_MM,
            max_neckdown_len_nm: Nm::const_new(1_500_000),
            pad_neckdown_width_nm: None,
            per_via_current_budget_a: None,
            via_delta_v_max_v: 0.005,
            thermal_warning_threshold_a: 0.25,
        }
    }
}

/// Physics-sized width and IR-drop breakdown for one edge of a [`PowerTree`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct KktBranchSizing {
    pub edge_index: usize,
    pub label: String,
    pub from_pos: PointNm,
    pub to_pos: PointNm,
    pub length_nm: Nm,
    pub current_a: f64,
    pub basis: BranchCurrentBasis,
    /// Exact KKT IR-drop width (`Nm`) before IPC-2152 / rule-min clamping.
    pub kkt_width_nm: Nm,
    /// Minimum width (`Nm`) required by the user/profile IPC-2152 table, if verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipc_width_nm: Option<Nm>,
    /// Design-rule minimum track width (`Nm`) for this net class.
    pub min_rule_width_nm: Nm,
    /// Final width `max(kkt_width_nm, ipc_width_nm, min_rule_width_nm)`.
    pub final_width_nm: Nm,
    /// Optional bounded pad neckdown width (`Nm`) and length (`Nm`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub neckdown_width_nm: Option<Nm>,
    pub neckdown_len_nm: Nm,
    pub neckdown_resistance_ohm: f64,
    /// Realized IR drop across this branch (including any neckdown resistance), Volts.
    pub branch_drop_v: f64,
    /// `true` iff a user/profile [`crate::rules::current::CurrentTable`] verified `current_a`.
    pub thermal_verified: bool,
}

/// Complete Stage 1 PDN physics sizing plan for one power rail.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct KktTreePlan {
    pub net: Id,
    pub net_name: String,
    pub layer: CopperLayer,
    pub foil_thickness_nm: Nm,
    pub sheet_resistance_ohm_per_sq: f64,
    pub delta_v_budget_v: f64,
    pub worst_path_drop_v: f64,
    pub total_copper_area_mm2: f64,
    pub branches: Vec<KktBranchSizing>,
    pub diagnostics: Vec<PdnDiagnostic>,
}

/// Planned parallel barrel via cluster around a power transition anchor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ViaClusterPlan {
    pub net: Id,
    pub anchor: PointNm,
    pub from_layer: CopperLayer,
    pub to_layer: CopperLayer,
    pub current_a: f64,
    pub required_count: usize,
    pub placed_positions: Vec<PointNm>,
    pub drill_nm: Nm,
    pub diameter_nm: Nm,
    pub pitch_nm: Nm,
    pub single_barrel_ohm: f64,
    pub cluster_resistance_ohm: f64,
    pub cluster_drop_v: f64,
    pub diagnostics: Vec<PdnDiagnostic>,
}

/// Planned adjacent GND / return vias around a high-current or high-speed transition.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ReturnViaPlan {
    pub net: Id,
    pub return_net: Id,
    pub anchor: PointNm,
    pub from_layer: CopperLayer,
    pub to_layer: CopperLayer,
    pub positions: Vec<PointNm>,
    pub pitch_nm: Nm,
    pub diagnostics: Vec<PdnDiagnostic>,
}

/// Derive a deterministic rooted `SupplySource -> LoadSink` [`PowerTree`] for
/// `rail_net` from floorplan power metadata, pin electrical ratings, and net
/// rules.
pub fn derive_rail_power_tree(project: &Project, rail_net: Id) -> Option<PowerTree> {
    let net = project.net(rail_net)?;
    let rail_plan = project.floorplan.power.iter().find(|r| r.net == rail_net);
    let all_pads = layout::pads(project);
    let net_pads: Vec<WorldPad> = all_pads.into_iter().filter(|p| p.net == rail_net).collect();

    let instance_pos_nm = |inst_id: Id| -> Option<PointNm> {
        let mut pts: Vec<Point> = net_pads
            .iter()
            .filter(|p| p.instance == inst_id)
            .map(|p| p.position)
            .collect();
        if !pts.is_empty() {
            pts.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
            let n = pts.len() as f64;
            let cx = pts.iter().map(|p| p[0]).sum::<f64>() / n;
            let cy = pts.iter().map(|p| p[1]).sum::<f64>() / n;
            return Some(mm_pt_to_nm([cx, cy]));
        }
        project
            .placements
            .iter()
            .find(|p| p.instance == inst_id)
            .map(|p| p.position)
    };

    let mut sources: Vec<SupplySource> = Vec::new();
    let mut sinks: Vec<LoadSink> = Vec::new();
    let mut source_ids: BTreeSet<Id> = BTreeSet::new();
    let mut sink_ids: BTreeSet<Id> = BTreeSet::new();
    let mut rail_voltage_mv = rail_plan.and_then(|p| p.voltage_mv);

    // 1. Authoritative floorplan power rail entries first.
    if let Some(plan) = rail_plan {
        if let Some(src_inst) = plan.source_instance
            && let Some(pos) = instance_pos_nm(src_inst)
        {
            let desig = project
                .instance(src_inst)
                .map_or_else(|| format!("inst#{src_inst}"), |i| i.designator.clone());
            sources.push(SupplySource {
                instance: src_inst,
                designator: desig,
                position: pos,
                max_current_ua: None,
                voltage_mv: plan.voltage_mv,
            });
            source_ids.insert(src_inst);
        }
        for load in &plan.loads {
            let Some(pos) = instance_pos_nm(load.instance) else {
                continue;
            };
            let desig = project.instance(load.instance).map_or_else(
                || format!("inst#{}", load.instance),
                |i| i.designator.clone(),
            );
            sinks.push(LoadSink {
                instance: load.instance,
                designator: desig,
                position: pos,
                current_ua: load.current_ua,
                source_note: if load.note.is_empty() {
                    "floorplan.power.loads".into()
                } else {
                    load.note.clone()
                },
            });
            sink_ids.insert(load.instance);
        }
    }

    // 2. Pin-level electrical declarations from resolved component library metadata.
    let mut inst_seen_in_net: BTreeMap<Id, Vec<crate::ids::TerminalId>> = BTreeMap::new();
    for ep in &net.terminals {
        inst_seen_in_net
            .entry(ep.instance)
            .or_default()
            .push(ep.terminal);
    }

    let mut derived_source_limit_ua: Option<u32> = None;
    for (inst_id, terms) in &inst_seen_in_net {
        let Some(inst) = project.instance(*inst_id) else {
            continue;
        };
        let Some(comp) = project.library.component(inst.component) else {
            continue;
        };
        let Ok(res) = instances::function_resolution(&project.library, inst) else {
            continue;
        };
        let Some(pos) = instance_pos_nm(*inst_id) else {
            continue;
        };

        let mut is_power_out = false;
        let mut is_power_in = false;
        let mut out_current_ua: Option<u32> = None;
        let mut in_current_ua: Option<u32> = None;
        let mut pin_v_mv: Option<i64> = None;
        let mut note = String::new();

        for &tid in terms {
            if inst.no_connect.contains(&tid) {
                continue;
            }
            let Some(term) = comp.definition.terminal(tid) else {
                continue;
            };
            let Some(active) = res.active(tid) else {
                continue;
            };
            let func_def = term.functions().and_then(|tf| tf.function(active.function));
            let elec = func_def.and_then(|f| f.electrical.as_ref());
            let dir_name = format!("{:?}", active.direction);
            if dir_name == "PowerOutput" {
                is_power_out = true;
                if let Some(ua) = elec.and_then(|e| e.current_max_ua) {
                    out_current_ua = Some(out_current_ua.map_or(ua, |cur| cur.max(ua)));
                }
                if let Some(v) = elec.and_then(|e| e.voltage_max_mv.or(e.voltage_min_mv)) {
                    pin_v_mv = Some(pin_v_mv.map_or(v, |cur| cur.max(v)));
                }
            } else if dir_name == "PowerInput" {
                is_power_in = true;
                if let Some(ua) = elec.and_then(|e| e.current_max_ua) {
                    in_current_ua = Some(in_current_ua.map_or(ua, |cur| cur.saturating_add(ua)));
                    note = format!("{}.{}", inst.designator, term.name);
                }
            }
        }

        if rail_voltage_mv.is_none() && pin_v_mv.is_some() {
            rail_voltage_mv = pin_v_mv;
        }
        if let Some(ua) = out_current_ua {
            derived_source_limit_ua = Some(derived_source_limit_ua.map_or(ua, |cur| cur.max(ua)));
        }

        if is_power_out {
            if let Some(existing) = sources.iter_mut().find(|s| s.instance == *inst_id) {
                if existing.max_current_ua.is_none() {
                    existing.max_current_ua = out_current_ua;
                }
                if existing.voltage_mv.is_none() {
                    existing.voltage_mv = pin_v_mv;
                }
            } else if !source_ids.contains(inst_id) {
                sources.push(SupplySource {
                    instance: *inst_id,
                    designator: inst.designator.clone(),
                    position: pos,
                    max_current_ua: out_current_ua,
                    voltage_mv: pin_v_mv,
                });
                source_ids.insert(*inst_id);
            }
        } else if is_power_in && !source_ids.contains(inst_id) && !sink_ids.contains(inst_id) {
            sinks.push(LoadSink {
                instance: *inst_id,
                designator: inst.designator.clone(),
                position: pos,
                current_ua: in_current_ua,
                source_note: if note.is_empty() {
                    inst.designator.clone()
                } else {
                    note
                },
            });
            sink_ids.insert(*inst_id);
        }
    }

    // 3. Deterministic fallback when sources or sinks were not tagged electrically:
    //    pick connector/regulator-like instance as source and remaining placed
    //    instances on the net as unknown-current sinks (never fabricating current!).
    if sources.is_empty() || sinks.is_empty() {
        let mut all_inst_nodes: Vec<(Id, String, PointNm)> = Vec::new();
        for &inst_id in inst_seen_in_net.keys() {
            if let Some(pos) = instance_pos_nm(inst_id) {
                let desig = project
                    .instance(inst_id)
                    .map_or_else(|| format!("inst#{inst_id}"), |i| i.designator.clone());
                all_inst_nodes.push((inst_id, desig, pos));
            }
        }
        all_inst_nodes.sort_by(|a, b| {
            source_designator_rank(&a.1)
                .cmp(&source_designator_rank(&b.1))
                .then(a.0.cmp(&b.0))
        });

        if sources.is_empty()
            && let Some((inst_id, desig, pos)) = all_inst_nodes.first().cloned()
        {
            sources.push(SupplySource {
                instance: inst_id,
                designator: desig,
                position: pos,
                max_current_ua: None,
                voltage_mv: rail_voltage_mv,
            });
            source_ids.insert(inst_id);
        }
        if sinks.is_empty() {
            for (inst_id, desig, pos) in all_inst_nodes {
                if !source_ids.contains(&inst_id) && !sink_ids.contains(&inst_id) {
                    sinks.push(LoadSink {
                        instance: inst_id,
                        designator: desig.clone(),
                        position: pos,
                        current_ua: None,
                        source_note: format!("{desig} (undeclared)"),
                    });
                    sink_ids.insert(inst_id);
                }
            }
        }
    }

    sources.sort_by_key(|s| s.instance);
    sinks.sort_by_key(|s| s.instance);
    if sources.is_empty() || sinks.is_empty() {
        return None;
    }

    // Build vertex list: node 0 is primary root source; nodes 1..=sinks.len() are load sinks.
    let mut node_positions: Vec<PointNm> = Vec::with_capacity(1 + sinks.len());
    let mut node_labels: Vec<String> = Vec::with_capacity(1 + sinks.len());
    node_positions.push(sources[0].position);
    node_labels.push(sources[0].designator.clone());
    for s in &sinks {
        node_positions.push(s.position);
        node_labels.push(s.designator.clone());
    }

    // Net-profile / net-class declared fallback current if individual sinks lack currents.
    let net_profile_ua = project
        .rules
        .net_profile(rail_net)
        .and_then(|p| p.current_max_ua)
        .or_else(|| {
            project
                .rules
                .class_of(rail_net, &net.name)
                .and_then(|cid| project.rules.class(cid))
                .and_then(|c| c.electrical.as_ref())
                .and_then(|e| e.current_max_ua)
        });
    let plan_branch_ua: Option<u64> = rail_plan.and_then(|plan| {
        let sum: u64 = plan
            .branches
            .iter()
            .filter_map(|b| b.current_ua)
            .fold(0u64, |acc, ua| acc.saturating_add(u64::from(ua)));
        (sum > 0).then_some(sum)
    });

    // Determine per-sink currents and provenance basis.
    let any_declared_sink = sinks.iter().any(|s| s.current_ua.is_some_and(|ua| ua > 0));
    let mut sink_currents_ua: Vec<Option<u64>> = vec![None; sinks.len()];
    let mut sink_basis: Vec<BranchCurrentBasis> = vec![BranchCurrentBasis::Unknown; sinks.len()];

    if any_declared_sink {
        for (i, s) in sinks.iter().enumerate() {
            if let Some(ua) = s.current_ua.filter(|&v| v > 0) {
                sink_currents_ua[i] = Some(u64::from(ua));
                sink_basis[i] = BranchCurrentBasis::DeclaredLoadSum;
            }
        }
    } else if let Some(total_ua) = plan_branch_ua {
        let share = (total_ua / sinks.len() as u64).max(1);
        for i in 0..sinks.len() {
            sink_currents_ua[i] = Some(share);
            sink_basis[i] = BranchCurrentBasis::DeclaredBranch;
        }
    } else if let Some(total_ua) = net_profile_ua.filter(|&v| v > 0) {
        let share = (u64::from(total_ua) / sinks.len() as u64).max(1);
        for i in 0..sinks.len() {
            sink_currents_ua[i] = Some(share);
            sink_basis[i] = BranchCurrentBasis::NetProfileDeclared;
        }
    } else if let Some(src_ua) = sources[0]
        .max_current_ua
        .or(derived_source_limit_ua)
        .filter(|&v| v > 0)
    {
        let share = (u64::from(src_ua) / sinks.len() as u64).max(1);
        for i in 0..sinks.len() {
            sink_currents_ua[i] = Some(share);
            sink_basis[i] = BranchCurrentBasis::DeclaredSourceLimit;
        }
    }

    // Build deterministic Prim Minimum Spanning Tree rooted at node 0 (`SupplySource`).
    let n = node_positions.len();
    let mut in_tree = vec![false; n];
    let mut parent = vec![usize::MAX; n];
    in_tree[0] = true;
    let mut tree_order = vec![0usize];

    for _ in 1..n {
        let mut best: Option<(i128, usize, usize)> = None; // (dist2_nm, parent, child)
        for (u, &u_in) in in_tree.iter().enumerate() {
            if !u_in {
                continue;
            }
            for (v, &v_in) in in_tree.iter().enumerate() {
                if v_in {
                    continue;
                }
                let d2 = dist2_nm(node_positions[u], node_positions[v]);
                let cand = (d2, u, v);
                if best.is_none_or(|b| cand < b) {
                    best = Some(cand);
                }
            }
        }
        let Some((_, u, v)) = best else {
            break;
        };
        in_tree[v] = true;
        parent[v] = u;
        tree_order.push(v);
    }

    // Propagate downstream currents bottom-up (reverse BFS / discovery order).
    let mut subtree_ua: Vec<Option<u64>> = vec![None; n];
    let mut subtree_basis: Vec<BranchCurrentBasis> = vec![BranchCurrentBasis::Unknown; n];
    for (si, &ua) in sink_currents_ua.iter().enumerate() {
        subtree_ua[si + 1] = ua;
        subtree_basis[si + 1] = sink_basis[si];
    }
    for &v in tree_order.iter().skip(1).rev() {
        let p = parent[v];
        if p == usize::MAX {
            continue;
        }
        if let Some(child_ua) = subtree_ua[v] {
            subtree_ua[p] = Some(subtree_ua[p].unwrap_or(0).saturating_add(child_ua));
            if subtree_basis[p] == BranchCurrentBasis::Unknown {
                subtree_basis[p] = subtree_basis[v];
            }
        }
    }

    let mut edges: Vec<PowerTreeEdge> = Vec::with_capacity(n.saturating_sub(1));
    for &v in tree_order.iter().skip(1) {
        let u = parent[v];
        if u == usize::MAX {
            continue;
        }
        let p0 = node_positions[u];
        let p1 = node_positions[v];
        let len_nm = Nm::try_new(isqrt_i128(dist2_nm(p0, p1)).max(1)).unwrap_or(Nm::const_new(1));
        let cur_ua = subtree_ua[v];
        let cur_a = cur_ua.map_or(0.0, |ua| (ua as f64) / 1_000_000.0);
        let idx = edges.len();
        edges.push(PowerTreeEdge {
            index: idx,
            parent: u,
            child: v,
            from_pos: p0,
            to_pos: p1,
            length_nm: len_nm,
            current_a: cur_a,
            current_ua: cur_ua,
            basis: subtree_basis[v],
            label: format!("{} -> {}", node_labels[u], node_labels[v]),
        });
    }

    let total_ua = subtree_ua[0].unwrap_or(0);
    let total_current_a = (total_ua as f64) / 1_000_000.0;
    let total_basis = subtree_basis[0];
    let return_net = rail_plan
        .and_then(|p| p.return_net)
        .or_else(|| find_board_gnd_net(project, rail_net));

    Some(PowerTree {
        net: rail_net,
        net_name: net.name.clone(),
        voltage_mv: rail_voltage_mv,
        sources,
        sinks,
        node_positions,
        node_labels,
        edges,
        total_current_a,
        total_basis,
        return_net,
    })
}

/// Compute exact **KKT area-minimizing IR-drop branch widths** on `tree`, maxed
/// with the user/profile IPC-2152 [`crate::rules::current::CurrentRule`] table
/// (`D4` strict `no-builtin-data`), accounting for bounded pad neckdown and
/// emitting [`PdnDiagnosticKind::UnverifiedThermalCapacity`] whenever thermal
/// capacity cannot be verified from a sourced table.
pub fn size_rail_kkt_tree(
    project: &Project,
    tree: &PowerTree,
    config: &KktTreeConfig,
) -> KktTreePlan {
    let foil_mm = stackup_foil_thickness_mm(project, config.layer);
    let foil_nm = Nm::from_mm_f64_rounded(foil_mm).unwrap_or(Nm::const_new(35_000));
    let class = layout::net_class(project, tree.net);
    let min_rule_w_mm = project.rules.track_width_min(class).value.max(0.05);
    let min_rule_w_nm = Nm::from_mm_f64_rounded(min_rule_w_mm).unwrap_or(Nm::const_new(100_000));

    let profile_table = project
        .rules
        .profile
        .as_ref()
        .and_then(|p| p.current_table.as_ref());
    let eff_current_rule =
        resolve_effective_current_rule(project.rules.current.as_ref(), profile_table);

    // Adjust copper resistivity for declared temperature rise using IEC 60028 alpha_Cu.
    let rise_c = eff_current_rule
        .as_ref()
        .and_then(|r| r.rise_c)
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(0.0);
    let rho_eff = config.resistivity_ohm_mm * (1.0 + COPPER_TEMP_COEFF_PER_K * rise_c);
    let r_sq = rho_eff / foil_mm.max(1e-6);

    let delta_v_budget_v = config
        .delta_v_max_v
        .filter(|v| v.is_finite() && *v > 0.0)
        .or_else(|| {
            tree.voltage_mv
                .filter(|&mv| mv > 0)
                .map(|mv| ((mv as f64) / 1000.0) * config.default_drop_fraction.clamp(1e-4, 0.25))
        })
        .unwrap_or(config.fallback_drop_v)
        .max(1e-6);

    // Build adjacency list for rooted tree (`parent -> Vec<edge_idx>`).
    let n_nodes = tree.node_positions.len();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n_nodes];
    for e in &tree.edges {
        if e.parent < n_nodes {
            children[e.parent].push(e.index);
        }
    }

    // Bottom-up topological order from root `0`.
    let mut bfs_order = Vec::with_capacity(n_nodes);
    if n_nodes > 0 {
        bfs_order.push(0usize);
        let mut head = 0usize;
        while head < bfs_order.len() {
            let u = bfs_order[head];
            head += 1;
            for &ei in &children[u] {
                bfs_order.push(tree.edges[ei].child);
            }
        }
    }

    // Exact closed-form tree KKT bottom-up factor:
    //   Q(u) = sqrt( sum_{e=(u->c)} ( l_e * sqrt(I_e) + Q(c) )^2 )
    let mut q_node = vec![0.0_f64; n_nodes];
    let mut branch_factor = vec![0.0_f64; tree.edges.len()];
    for &u in bfs_order.iter().rev() {
        let mut sum_sq = 0.0_f64;
        for &ei in &children[u] {
            let e = &tree.edges[ei];
            let l_mm = e.length_nm.to_mm_f64().max(1e-6);
            let sqrt_i = e.current_a.max(0.0).sqrt();
            let b_e = l_mm * sqrt_i + q_node[e.child];
            branch_factor[ei] = b_e;
            sum_sq += b_e * b_e;
        }
        q_node[u] = sum_sq.sqrt();
    }

    // Top-down exact KKT drop allocation and width computation.
    let mut v_rem = vec![0.0_f64; n_nodes];
    if n_nodes > 0 {
        v_rem[0] = delta_v_budget_v;
    }
    let mut kkt_widths_mm = vec![0.0_f64; tree.edges.len()];
    for &u in &bfs_order {
        let rem_u = v_rem[u].max(1e-9);
        for &ei in &children[u] {
            let e = &tree.edges[ei];
            let l_mm = e.length_nm.to_mm_f64().max(1e-6);
            let i_e = e.current_a.max(0.0);
            let b_e = branch_factor[ei];
            if i_e > 0.0 && b_e > 0.0 {
                let term = l_mm * i_e.sqrt();
                let dv_e = rem_u * (term / b_e);
                v_rem[e.child] = (rem_u - dv_e).max(1e-9);
                kkt_widths_mm[ei] = (i_e.sqrt() * r_sq * b_e) / rem_u;
            } else {
                v_rem[e.child] = rem_u;
                kkt_widths_mm[ei] = 0.0;
            }
        }
    }

    let mut branches = Vec::with_capacity(tree.edges.len());
    let mut diagnostics = Vec::new();
    let mut total_area_mm2 = 0.0_f64;

    for e in &tree.edges {
        let l_mm = e.length_nm.to_mm_f64().max(1e-6);
        let kkt_w_nm = Nm::from_mm_f64_rounded(kkt_widths_mm[e.index]).unwrap_or(Nm::ZERO);

        // Strict D4 IPC-2152 lookup against user/profile table only.
        let mut ipc_width_nm: Option<Nm> = None;
        let mut thermal_verified = false;
        if e.basis == BranchCurrentBasis::Unknown || e.current_a <= 0.0 {
            diagnostics.push(PdnDiagnostic {
                kind: PdnDiagnosticKind::UnknownBranchCurrent,
                net: tree.net,
                branch_label: Some(e.label.clone()),
                current_a: None,
                message: format!(
                    "Power rail '{}' branch '{}' has no declared current; sized to minimum rule width only.",
                    tree.net_name, e.label
                ),
            });
        } else {
            let lookup = match &eff_current_rule {
                Some(rule) => rule.lookup_width_status(e.current_a, foil_nm),
                None => ThermalWidthLookup::UnverifiedMissingTable,
            };
            match lookup {
                ThermalWidthLookup::Verified {
                    required_width_nm, ..
                } => {
                    ipc_width_nm = Some(required_width_nm);
                    thermal_verified = true;
                }
                ThermalWidthLookup::UnverifiedMissingTable
                | ThermalWidthLookup::UnverifiedMissingRise
                | ThermalWidthLookup::UnverifiedExceedsTable { .. } => {
                    if e.current_a >= config.thermal_warning_threshold_a {
                        let reason = match lookup {
                            ThermalWidthLookup::UnverifiedMissingTable => {
                                "no user or profile IPC-2152 CurrentTable is declared".to_string()
                            }
                            ThermalWidthLookup::UnverifiedMissingRise => {
                                "CurrentTable is present but temperature rise (rise_c) is unset"
                                    .to_string()
                            }
                            ThermalWidthLookup::UnverifiedExceedsTable {
                                rise_c: r,
                                max_table_amperes,
                            } => match max_table_amperes {
                                Some(max_a) => format!(
                                    "branch current {:.3} A exceeds table max {:.3} A at {:.1} °C rise",
                                    e.current_a, max_a, r
                                ),
                                None => format!("CurrentTable has no rows at {:.1} °C rise", r),
                            },
                            _ => String::new(),
                        };
                        diagnostics.push(PdnDiagnostic {
                            kind: PdnDiagnosticKind::UnverifiedThermalCapacity,
                            net: tree.net,
                            branch_label: Some(e.label.clone()),
                            current_a: Some(e.current_a),
                            message: format!(
                                "UnverifiedThermalCapacity on '{}' branch '{}' ({:.3} A): {reason}.",
                                tree.net_name, e.label, e.current_a
                            ),
                        });
                    }
                }
                ThermalWidthLookup::InvalidInput => {}
            }
        }

        let final_w_nm = kkt_w_nm
            .max(ipc_width_nm.unwrap_or(Nm::ZERO))
            .max(min_rule_w_nm);
        let final_w_mm = final_w_nm.to_mm_f64().max(min_rule_w_mm);

        // Optional bounded pad neckdown (`L_neck <= max_neckdown_len_nm`), counting
        // exact neckdown series resistance in `branch_drop_v`.
        let mut neck_w_nm: Option<Nm> = None;
        let mut neck_len_nm = Nm::ZERO;
        let mut neck_r_ohm = 0.0_f64;
        let main_len_mm: f64;

        if let Some(pad_w_nm) = config.pad_neckdown_width_nm
            && pad_w_nm < final_w_nm
            && pad_w_nm >= min_rule_w_nm
            && config.max_neckdown_len_nm > Nm::ZERO
        {
            let bounded_neck = config
                .max_neckdown_len_nm
                .min(Nm::try_new(e.length_nm.get() / 2).unwrap_or(Nm::ZERO));
            if bounded_neck > Nm::ZERO {
                let nl_mm = bounded_neck.to_mm_f64();
                let nw_mm = pad_w_nm.to_mm_f64();
                neck_w_nm = Some(pad_w_nm);
                neck_len_nm = bounded_neck;
                neck_r_ohm = r_sq * nl_mm / nw_mm;
                main_len_mm = (l_mm - nl_mm).max(0.0);
                diagnostics.push(PdnDiagnostic {
                    kind: PdnDiagnosticKind::NeckdownResistanceNotice,
                    net: tree.net,
                    branch_label: Some(e.label.clone()),
                    current_a: Some(e.current_a),
                    message: format!(
                        "Applied bounded pad neckdown ({:.3} mm for {:.3} mm, +{:.2} mΩ) on '{}'.",
                        nw_mm,
                        nl_mm,
                        neck_r_ohm * 1000.0,
                        e.label
                    ),
                });
            } else {
                main_len_mm = l_mm;
            }
        } else {
            main_len_mm = l_mm;
        }

        let r_main = r_sq * main_len_mm / final_w_mm;
        let branch_drop_v = e.current_a * (r_main + neck_r_ohm);
        total_area_mm2 += main_len_mm * final_w_mm
            + neck_len_nm.to_mm_f64() * neck_w_nm.map_or(0.0, Nm::to_mm_f64);

        branches.push(KktBranchSizing {
            edge_index: e.index,
            label: e.label.clone(),
            from_pos: e.from_pos,
            to_pos: e.to_pos,
            length_nm: e.length_nm,
            current_a: e.current_a,
            basis: e.basis,
            kkt_width_nm: kkt_w_nm,
            ipc_width_nm,
            min_rule_width_nm: min_rule_w_nm,
            final_width_nm: final_w_nm,
            neckdown_width_nm: neck_w_nm,
            neckdown_len_nm: neck_len_nm,
            neckdown_resistance_ohm: neck_r_ohm,
            branch_drop_v,
            thermal_verified,
        });
    }

    // Compute actual worst root-to-leaf voltage drop across the sized tree.
    let mut cum_drop = vec![0.0_f64; n_nodes];
    let mut worst_path_drop_v = 0.0_f64;
    for &u in &bfs_order {
        for &ei in &children[u] {
            let c = tree.edges[ei].child;
            cum_drop[c] = cum_drop[u] + branches[ei].branch_drop_v;
            worst_path_drop_v = worst_path_drop_v.max(cum_drop[c]);
        }
    }

    KktTreePlan {
        net: tree.net,
        net_name: tree.net_name.clone(),
        layer: config.layer,
        foil_thickness_nm: foil_nm,
        sheet_resistance_ohm_per_sq: r_sq,
        delta_v_budget_v,
        worst_path_drop_v,
        total_copper_area_mm2: total_area_mm2,
        branches,
        diagnostics,
    }
}

/// Size and place a clearance-respecting staggered parallel via cluster around
/// `anchor` for a power transition carrying `current_a`.
pub fn plan_via_cluster(
    project: &Project,
    net: Id,
    anchor: PointNm,
    current_a: f64,
    from_layer: CopperLayer,
    to_layer: CopperLayer,
    config: &KktTreeConfig,
) -> ViaClusterPlan {
    let class = layout::net_class(project, net);
    let rules = BoardRules::of(project);
    let (drill_mm, diam_mm) = project.rules.via_size(class).value;
    let drill_nm = Nm::from_mm_f64_rounded(drill_mm).unwrap_or(Nm::const_new(300_000));
    let diam_nm = Nm::from_mm_f64_rounded(diam_mm).unwrap_or(Nm::const_new(600_000));

    let via_via_clr = rules.clearance(CopperObject::Via, Some(net), CopperObject::Via, Some(net));
    let hole_hole_clr = rules.clearance(
        CopperObject::ViaHole,
        Some(net),
        CopperObject::ViaHole,
        Some(net),
    );
    let pitch_mm = (diam_mm + via_via_clr).max(drill_mm + hole_hole_clr) + 0.02;
    let pitch_nm = Nm::from_mm_f64_rounded(pitch_mm).unwrap_or(Nm::const_new(850_000));

    let mut diagnostics = Vec::new();
    let plating_mm = match &project.stackup.barrel_plating {
        Some(bp) if bp.wall_nm > Nm::ZERO => bp.wall_nm.to_mm_f64(),
        _ => {
            diagnostics.push(PdnDiagnostic {
                kind: PdnDiagnosticKind::MissingBarrelPlating,
                net,
                branch_label: None,
                current_a: Some(current_a),
                message: "Stackup has no declared barrel_plating thickness; via barrel resistance uses nominal 20 µm fallback for drop sizing.".into(),
            });
            0.020
        }
    };

    let span_mm = layer_span_mm(project, from_layer, to_layer);
    let single_barrel_ohm = ViaBarrelSpec {
        count: 1,
        drill_mm,
        plating_mm,
        span_mm,
    }
    .resistance_ohm(config.resistivity_ohm_mm);

    let i_pos = current_a.max(0.0);
    let n_drop = if i_pos > 0.0 && single_barrel_ohm > 0.0 && config.via_delta_v_max_v > 0.0 {
        ((single_barrel_ohm * i_pos) / config.via_delta_v_max_v).ceil() as usize
    } else {
        1
    };
    let n_amp = match config.per_via_current_budget_a {
        Some(cap_a) if cap_a.is_finite() && cap_a > 0.0 && i_pos > 0.0 => {
            (i_pos / cap_a).ceil() as usize
        }
        _ => 1,
    };
    let required_count = n_drop.max(n_amp).clamp(1, 32);

    // Deterministic staggered hex/triangular lattice candidates around `anchor`.
    let anchor_mm = anchor.to_mm_f64();
    let mut candidates: Vec<(f64, PointNm)> = Vec::new();
    let rings = ((required_count as f64).sqrt().ceil() as i32 + 2).clamp(2, 6);
    let row_h = pitch_mm * (3.0_f64.sqrt() * 0.5);
    for ry in -rings..=rings {
        let x_shift = if ry.rem_euclid(2) == 1 {
            0.5 * pitch_mm
        } else {
            0.0
        };
        for rx in -rings..=rings {
            let pt = [
                anchor_mm[0] + rx as f64 * pitch_mm + x_shift,
                anchor_mm[1] + ry as f64 * row_h,
            ];
            let d = distance(anchor_mm, pt);
            candidates.push((d, mm_pt_to_nm(pt)));
        }
    }
    candidates.sort_by(|a, b| {
        a.0.total_cmp(&b.0)
            .then(a.1.x_nm.cmp(&b.1.x_nm))
            .then(a.1.y_nm.cmp(&b.1.y_nm))
    });

    let obstacles = ViaObstacleContext::of(project, net, diam_mm);
    let mut placed_positions: Vec<PointNm> = Vec::with_capacity(required_count);
    for (_, cand_nm) in candidates {
        if placed_positions.len() >= required_count {
            break;
        }
        let cand_mm = cand_nm.to_mm_f64();
        if placed_positions
            .iter()
            .any(|p| distance(p.to_mm_f64(), cand_mm) + 1e-6 < pitch_mm)
        {
            continue;
        }
        if obstacles.is_via_clear(cand_mm) {
            placed_positions.push(cand_nm);
        }
    }

    if placed_positions.len() < required_count {
        diagnostics.push(PdnDiagnostic {
            kind: PdnDiagnosticKind::ViaClusterCapacityShortfall,
            net,
            branch_label: None,
            current_a: Some(current_a),
            message: format!(
                "Via cluster requested {required_count} parallel vias at ({:.2}, {:.2}) mm, but only {} fit within board clearances.",
                anchor_mm[0],
                anchor_mm[1],
                placed_positions.len()
            ),
        });
    }

    let eff_count = placed_positions.len().max(1);
    let cluster_resistance_ohm = single_barrel_ohm / (eff_count as f64);
    let cluster_drop_v = i_pos * cluster_resistance_ohm;

    ViaClusterPlan {
        net,
        anchor,
        from_layer,
        to_layer,
        current_a: i_pos,
        required_count,
        placed_positions,
        drill_nm,
        diameter_nm: diam_nm,
        pitch_nm,
        single_barrel_ohm,
        cluster_resistance_ohm,
        cluster_drop_v,
        diagnostics,
    }
}

/// Plan adjacent GND / return-path stitching vias near a high-current or
/// high-speed layer transition via, and emit
/// [`PdnDiagnosticKind::PlaneTransitionDecouplingRecommended`] when `from_layer`
/// and `to_layer` reference distinct power/ground planes (e.g. `L1 -> L4` on a
/// 4L board with `L2 = GND`, `L3 = +3V3`).
#[allow(clippy::too_many_arguments)]
pub fn plan_return_vias(
    project: &Project,
    net: Id,
    return_net: Id,
    transition_anchor: PointNm,
    from_layer: CopperLayer,
    to_layer: CopperLayer,
    desired_count: usize,
    max_distance_nm: Nm,
) -> ReturnViaPlan {
    let rules = BoardRules::of(project);
    let class = layout::net_class(project, return_net);
    let (drill_mm, diam_mm) = project.rules.via_size(class).value;
    let via_via_clr = rules.clearance(
        CopperObject::Via,
        Some(return_net),
        CopperObject::Via,
        Some(net),
    );
    let hole_clr = rules.clearance(
        CopperObject::ViaHole,
        Some(return_net),
        CopperObject::ViaHole,
        Some(net),
    );
    let pitch_mm = (diam_mm + via_via_clr).max(drill_mm + hole_clr) + 0.02;
    let pitch_nm = Nm::from_mm_f64_rounded(pitch_mm).unwrap_or(Nm::const_new(850_000));
    let max_dist_mm = max_distance_nm.to_mm_f64().max(pitch_mm);

    let mut diagnostics = Vec::new();
    // Detect cross-plane transition (e.g. Top adjacent to L2 GND, Bottom adjacent to L3 +3V3).
    if let (Some(ref_from), Some(ref_to)) = (
        adjacent_plane_net(project, from_layer),
        adjacent_plane_net(project, to_layer),
    ) && ref_from != ref_to
    {
        diagnostics.push(PdnDiagnostic {
            kind: PdnDiagnosticKind::PlaneTransitionDecouplingRecommended,
            net,
            branch_label: None,
            current_a: None,
            message: format!(
                "Transition {} -> {} switches reference planes (net #{ref_from} -> net #{ref_to}); place a plane-to-plane decoupling capacitor near ({:.2}, {:.2}) mm.",
                from_layer.name(),
                to_layer.name(),
                transition_anchor.x_nm.to_mm_f64(),
                transition_anchor.y_nm.to_mm_f64(),
            ),
        });
    }

    let anchor_mm = transition_anchor.to_mm_f64();
    let obstacles = ViaObstacleContext::of(project, return_net, diam_mm);
    let target_count = desired_count.clamp(1, 4);

    // Search deterministic 8-direction rings around `transition_anchor` at multiples of `pitch_mm`.
    let dirs: [[f64; 2]; 8] = [
        [1.0, 0.0],
        [-1.0, 0.0],
        [0.0, 1.0],
        [0.0, -1.0],
        [
            std::f64::consts::FRAC_1_SQRT_2,
            std::f64::consts::FRAC_1_SQRT_2,
        ],
        [
            -std::f64::consts::FRAC_1_SQRT_2,
            std::f64::consts::FRAC_1_SQRT_2,
        ],
        [
            std::f64::consts::FRAC_1_SQRT_2,
            -std::f64::consts::FRAC_1_SQRT_2,
        ],
        [
            -std::f64::consts::FRAC_1_SQRT_2,
            -std::f64::consts::FRAC_1_SQRT_2,
        ],
    ];
    let mut positions = Vec::with_capacity(target_count);
    let max_rings = ((max_dist_mm / pitch_mm).floor() as usize).clamp(1, 5);
    for ring in 1..=max_rings {
        let r = ring as f64 * pitch_mm;
        if r > max_dist_mm + 1e-6 {
            break;
        }
        for d in dirs {
            if positions.len() >= target_count {
                break;
            }
            let cand_mm = [anchor_mm[0] + d[0] * r, anchor_mm[1] + d[1] * r];
            // Must clear the primary transition via AND previously placed return vias.
            if distance(cand_mm, anchor_mm) + 1e-6 < pitch_mm {
                continue;
            }
            if positions
                .iter()
                .any(|p: &PointNm| distance(p.to_mm_f64(), cand_mm) + 1e-6 < pitch_mm)
            {
                continue;
            }
            if obstacles.is_via_clear(cand_mm) {
                positions.push(mm_pt_to_nm(cand_mm));
            }
        }
        if positions.len() >= target_count {
            break;
        }
    }

    ReturnViaPlan {
        net,
        return_net,
        anchor: transition_anchor,
        from_layer,
        to_layer,
        positions,
        pitch_nm,
        diagnostics,
    }
}

/// Lightweight deterministic obstacle checker for via-cluster and return-via
/// placement (board outline clearance, keepouts, locked tracks, foreign pads/vias).
struct ViaObstacleContext {
    via_r: f64,
    edge_clr: f64,
    pad_clr: f64,
    via_clr: f64,
    track_clr: f64,
    board_bounds: Option<[Point; 2]>,
    foreign_pads: Vec<(Point, f64)>,
    foreign_vias: Vec<(Point, f64)>,
    locked_tracks: Vec<(Point, Point, f64, Id)>,
    net: Id,
}

impl ViaObstacleContext {
    fn of(project: &Project, net: Id, via_diam_mm: f64) -> Self {
        let rules = BoardRules::of(project);
        let via_r = 0.5 * via_diam_mm;
        let edge_clr = rules.clearance(CopperObject::Via, Some(net), CopperObject::BoardEdge, None);
        let pad_clr = rules.clearance(CopperObject::Via, Some(net), CopperObject::Pad, None);
        let via_clr = rules.clearance(CopperObject::Via, Some(net), CopperObject::Via, None);
        let track_clr = rules.clearance(CopperObject::Via, Some(net), CopperObject::Track, None);

        let outer = flatten(&project.board().outer, 0.25);
        let board_bounds = if outer.is_empty() {
            None
        } else {
            let mut min = [f64::INFINITY; 2];
            let mut max = [f64::NEG_INFINITY; 2];
            for p in outer {
                min[0] = min[0].min(p[0]);
                min[1] = min[1].min(p[1]);
                max[0] = max[0].max(p[0]);
                max[1] = max[1].max(p[1]);
            }
            Some([min, max])
        };

        let foreign_pads = layout::pads(project)
            .into_iter()
            .filter(|p| p.net != net)
            .map(|p| (p.position, 0.5 * p.size[0].hypot(p.size[1])))
            .collect();
        let foreign_vias = project
            .vias
            .iter()
            .filter(|v| v.net != net)
            .map(|v| (v.position_mm(), 0.5 * v.diameter_mm()))
            .collect();
        let locked_tracks = project
            .tracks
            .iter()
            .filter(|t| t.locked)
            .map(|t| (t.start_mm(), t.end_mm(), 0.5 * t.width_mm(), t.net))
            .collect();

        Self {
            via_r,
            edge_clr,
            pad_clr,
            via_clr,
            track_clr,
            board_bounds,
            foreign_pads,
            foreign_vias,
            locked_tracks,
            net,
        }
    }

    fn is_via_clear(&self, pt: Point) -> bool {
        if let Some([bmin, bmax]) = self.board_bounds {
            let margin = self.via_r + self.edge_clr;
            if pt[0] < bmin[0] + margin
                || pt[0] > bmax[0] - margin
                || pt[1] < bmin[1] + margin
                || pt[1] > bmax[1] - margin
            {
                return false;
            }
        }
        for &(p, pr) in &self.foreign_pads {
            if distance(pt, p) < self.via_r + pr + self.pad_clr {
                return false;
            }
        }
        for &(v, vr) in &self.foreign_vias {
            if distance(pt, v) < self.via_r + vr + self.via_clr {
                return false;
            }
        }
        for &(a, b, tr, tnet) in &self.locked_tracks {
            if tnet != self.net
                && point_to_segment_dist(pt, a, b) < self.via_r + tr + self.track_clr
            {
                return false;
            }
        }
        true
    }
}

fn adjacent_plane_net(project: &Project, layer: CopperLayer) -> Option<Id> {
    let layers = project.stackup.layers();
    let idx = layers.iter().position(|&l| l == layer)?;
    let neighbors = [
        idx.checked_sub(1).and_then(|i| layers.get(i).copied()),
        layers.get(idx + 1).copied(),
    ];
    for nb in neighbors.into_iter().flatten() {
        if let Some(fill) = project
            .fills
            .iter()
            .find(|f| f.layer == nb && f.net.is_some())
        {
            return fill.net;
        }
    }
    None
}

fn layer_span_mm(project: &Project, from: CopperLayer, to: CopperLayer) -> f64 {
    if let (Some((a0, a1)), Some((b0, b1))) = (
        project.stackup.copper_span(from),
        project.stackup.copper_span(to),
    ) {
        let ca = 0.5 * (a0 + a1);
        let cb = 0.5 * (b0 + b1);
        let span = (cb - ca).abs();
        if span.is_finite() && span > 0.01 {
            return span;
        }
    }
    project.stackup.thickness_mm().max(0.2)
}

fn find_board_gnd_net(project: &Project, exclude_net: Id) -> Option<Id> {
    for (id, name) in discover_power_rails(project) {
        if id == exclude_net {
            continue;
        }
        let u = name.trim().to_ascii_uppercase();
        if u == "GND" || u.ends_with("GND") || u.starts_with("GND") || u == "VSS" {
            return Some(id);
        }
    }
    None
}

fn source_designator_rank(desig: &str) -> u8 {
    let u = desig.trim().to_ascii_uppercase();
    if u.starts_with("VR") || u.starts_with("LDO") || u.starts_with("REG") {
        0
    } else if u.starts_with('J') || u.starts_with('P') {
        1
    } else if u.starts_with('U') {
        2
    } else {
        3
    }
}

fn mm_pt_to_nm(p: Point) -> PointNm {
    PointNm::new(
        Nm::from_mm_f64_rounded(p[0]).unwrap_or(Nm::ZERO),
        Nm::from_mm_f64_rounded(p[1]).unwrap_or(Nm::ZERO),
    )
}

fn dist2_nm(a: PointNm, b: PointNm) -> i128 {
    let dx = i128::from(a.x_nm.get()) - i128::from(b.x_nm.get());
    let dy = i128::from(a.y_nm.get()) - i128::from(b.y_nm.get());
    dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
}

fn isqrt_i128(v: i128) -> i64 {
    if v <= 0 {
        return 0;
    }
    let mut x = (v as f64).sqrt() as i128;
    while x.saturating_mul(x) > v {
        x -= 1;
    }
    while (x + 1).saturating_mul(x + 1) <= v {
        x += 1;
    }
    i64::try_from(x).unwrap_or(i64::MAX)
}

fn point_to_segment_dist(p: Point, a: Point, b: Point) -> f64 {
    let vx = b[0] - a[0];
    let vy = b[1] - a[1];
    let len2 = vx * vx + vy * vy;
    if len2 <= 1e-12 {
        return distance(p, a);
    }
    let t = (((p[0] - a[0]) * vx + (p[1] - a[1]) * vy) / len2).clamp(0.0, 1.0);
    distance(p, [a[0] + t * vx, a[1] + t * vy])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use crate::model::floorplan::{PowerLoad, PowerRailPlan};
    use crate::model::{CopperLayer, Stackup};
    use crate::rules::current::{CurrentPoint, CurrentRule, CurrentTable};

    type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn synthetic_two_branch_tree(net: Id) -> PowerTree {
        // Root at (0, 0) -> Junction at (10, 0) carrying 5 A:
        //   Branch A: (10, 0) -> (30, 0), length 20 mm, 4 A
        //   Branch B: (10, 0) -> (10, 20), length 20 mm, 1 A
        let p0 = mm_pt_to_nm([0.0, 0.0]);
        let p1 = mm_pt_to_nm([10.0, 0.0]);
        let p2 = mm_pt_to_nm([30.0, 0.0]);
        let p3 = mm_pt_to_nm([10.0, 20.0]);
        PowerTree {
            net,
            net_name: "+5V_PWR".into(),
            voltage_mv: Some(5_000),
            sources: vec![SupplySource {
                instance: 1,
                designator: "U_REG".into(),
                position: p0,
                max_current_ua: Some(6_000_000),
                voltage_mv: Some(5_000),
            }],
            sinks: vec![
                LoadSink {
                    instance: 2,
                    designator: "U_HIGH".into(),
                    position: p2,
                    current_ua: Some(4_000_000),
                    source_note: "test".into(),
                },
                LoadSink {
                    instance: 3,
                    designator: "U_LOW".into(),
                    position: p3,
                    current_ua: Some(1_000_000),
                    source_note: "test".into(),
                },
            ],
            node_positions: vec![p0, p1, p2, p3],
            node_labels: vec![
                "U_REG".into(),
                "JUNC".into(),
                "U_HIGH".into(),
                "U_LOW".into(),
            ],
            edges: vec![
                PowerTreeEdge {
                    index: 0,
                    parent: 0,
                    child: 1,
                    from_pos: p0,
                    to_pos: p1,
                    length_nm: Nm::const_new(10_000_000),
                    current_a: 5.0,
                    current_ua: Some(5_000_000),
                    basis: BranchCurrentBasis::DeclaredLoadSum,
                    label: "U_REG -> JUNC".into(),
                },
                PowerTreeEdge {
                    index: 1,
                    parent: 1,
                    child: 2,
                    from_pos: p1,
                    to_pos: p2,
                    length_nm: Nm::const_new(20_000_000),
                    current_a: 4.0,
                    current_ua: Some(4_000_000),
                    basis: BranchCurrentBasis::DeclaredLoadSum,
                    label: "JUNC -> U_HIGH".into(),
                },
                PowerTreeEdge {
                    index: 2,
                    parent: 1,
                    child: 3,
                    from_pos: p1,
                    to_pos: p3,
                    length_nm: Nm::const_new(20_000_000),
                    current_a: 1.0,
                    current_ua: Some(1_000_000),
                    basis: BranchCurrentBasis::DeclaredLoadSum,
                    label: "JUNC -> U_LOW".into(),
                },
            ],
            total_current_a: 5.0,
            total_basis: BranchCurrentBasis::DeclaredLoadSum,
            return_net: None,
        }
    }

    #[test]
    fn kkt_tree_satisfies_sqrt_current_law_exact_budget_and_d4_unverified_warning() -> Fallible {
        let engine = Engine::demo()?;
        let mut project = engine.project().clone();
        project.rules.current = None;
        if let Some(prof) = &mut project.rules.profile {
            prof.current_table = None;
        }
        let tree = synthetic_two_branch_tree(100);
        let cfg = KktTreeConfig {
            delta_v_max_v: Some(0.050), // 50 mV exact drop budget
            ..Default::default()
        };

        // 1. Without a user CurrentTable, D4 requires UnverifiedThermalCapacity diagnostics!
        let plan_unverified = size_rail_kkt_tree(&project, &tree, &cfg);
        assert_eq!(plan_unverified.branches.len(), 3);
        assert!(
            plan_unverified
                .diagnostics
                .iter()
                .filter(|d| d.kind == PdnDiagnosticKind::UnverifiedThermalCapacity)
                .count()
                == 3,
            "all 3 high-current branches must emit UnverifiedThermalCapacity when no IPC table exists: {:?}",
            plan_unverified.diagnostics
        );
        // Exact KKT optimality: worst root-to-leaf path drop matches 50 mV budget within 0.1%.
        assert!(
            (plan_unverified.worst_path_drop_v - 0.050).abs() < 1e-4,
            "KKT worst path drop {:.6} V must equal 0.050 V budget",
            plan_unverified.worst_path_drop_v
        );
        // On equal-length parallel sibling leaf branches sharing the same remaining
        // budget `DeltaV_rem`, exact KKT gives `w_i = rho_s * I_i * L / DeltaV_rem`,
        // so `w_high / w_low = I_high / I_low = 4.0`!
        let w_high = plan_unverified.branches[1].kkt_width_nm.to_mm_f64();
        let w_low = plan_unverified.branches[2].kkt_width_nm.to_mm_f64();
        let par_ratio = w_high / w_low;
        assert!(
            (par_ratio - 4.0).abs() < 0.01,
            "expected exact I_high/I_low = 4.0 KKT width ratio on parallel leaf branches, got {par_ratio:.4} (w_high={w_high:.3}, w_low={w_low:.3})"
        );
        // Trunk carrying 5 A must be wider than 4 A branch!
        assert!(
            plan_unverified.branches[0].kkt_width_nm > plan_unverified.branches[1].kkt_width_nm
        );

        // Verify the classic KKT `w_e ∝ sqrt(I_e)` law on a 2-segment series chain:
        // Root -> Mid (10 mm, 4 A: 3 A local + 1 A downstream) -> Leaf (10 mm, 1 A).
        let series_tree = PowerTree {
            net: 101,
            net_name: "+5V_CHAIN".into(),
            voltage_mv: Some(5_000),
            sources: tree.sources.clone(),
            sinks: tree.sinks.clone(),
            node_positions: vec![
                mm_pt_to_nm([0.0, 0.0]),
                mm_pt_to_nm([10.0, 0.0]),
                mm_pt_to_nm([20.0, 0.0]),
            ],
            node_labels: vec!["U_REG".into(), "U_MID".into(), "U_LEAF".into()],
            edges: vec![
                PowerTreeEdge {
                    index: 0,
                    parent: 0,
                    child: 1,
                    from_pos: mm_pt_to_nm([0.0, 0.0]),
                    to_pos: mm_pt_to_nm([10.0, 0.0]),
                    length_nm: Nm::const_new(10_000_000),
                    current_a: 4.0,
                    current_ua: Some(4_000_000),
                    basis: BranchCurrentBasis::DeclaredLoadSum,
                    label: "U_REG -> U_MID".into(),
                },
                PowerTreeEdge {
                    index: 1,
                    parent: 1,
                    child: 2,
                    from_pos: mm_pt_to_nm([10.0, 0.0]),
                    to_pos: mm_pt_to_nm([20.0, 0.0]),
                    length_nm: Nm::const_new(10_000_000),
                    current_a: 1.0,
                    current_ua: Some(1_000_000),
                    basis: BranchCurrentBasis::DeclaredLoadSum,
                    label: "U_MID -> U_LEAF".into(),
                },
            ],
            total_current_a: 4.0,
            total_basis: BranchCurrentBasis::DeclaredLoadSum,
            return_net: None,
        };
        let series_plan = size_rail_kkt_tree(&project, &series_tree, &cfg);
        let w_s0 = series_plan.branches[0].kkt_width_nm.to_mm_f64();
        let w_s1 = series_plan.branches[1].kkt_width_nm.to_mm_f64();
        let series_ratio = w_s0 / w_s1;
        assert!(
            (series_ratio - 2.0).abs() < 0.01,
            "expected exact sqrt(4/1) = 2.0 KKT width ratio on series chain, got {series_ratio:.4} (w0={w_s0:.3}, w1={w_s1:.3})"
        );
        assert!(
            (series_plan.worst_path_drop_v - 0.050).abs() < 1e-4,
            "series KKT drop {:.6} V must equal 0.050 V budget",
            series_plan.worst_path_drop_v
        );

        // 2. With a user-declared IPC-2152 table, widths max with the table and diagnostics clear!
        project.rules.current = Some(CurrentRule {
            rise_c: Some(10.0),
            table: Some(CurrentTable {
                source: "Test user IPC-2152 excerpt".into(),
                edition: "2009".into(),
                figure: "Synthetic".into(),
                rows: vec![
                    CurrentPoint {
                        rise_c: 10.0,
                        area_um2: 50_000,
                        amperes: 1.5,
                    },
                    CurrentPoint {
                        rise_c: 10.0,
                        area_um2: 180_000,
                        amperes: 4.5,
                    },
                    CurrentPoint {
                        rise_c: 10.0,
                        area_um2: 260_000,
                        amperes: 6.0,
                    },
                ],
            }),
        });
        let plan_verified = size_rail_kkt_tree(&project, &tree, &cfg);
        assert!(
            plan_verified
                .diagnostics
                .iter()
                .all(|d| d.kind != PdnDiagnosticKind::UnverifiedThermalCapacity),
            "verified table must clear UnverifiedThermalCapacity: {:?}",
            plan_verified.diagnostics
        );
        assert!(plan_verified.branches.iter().all(|b| b.thermal_verified));
        // 5 A branch requires >= 260_000 um^2 / 35 um = 7.4286 mm!
        assert!(
            plan_verified.branches[0].final_width_nm >= Nm::const_new(7_428_000),
            "final width must max with user IPC-2152 table, got {:?}",
            plan_verified.branches[0].final_width_nm
        );
        Ok(())
    }

    #[test]
    fn parallel_via_cluster_and_adjacent_gnd_return_vias_respect_clearances() -> Fallible {
        let engine = Engine::demo()?;
        let mut project = engine.project().clone();
        project.tracks.clear();
        project.vias.clear();
        project.stackup = Stackup::preset(4)?;
        let rail_net = project.nets[0].id;
        let gnd_net = project.nets[1].id;

        let cfg = KktTreeConfig {
            per_via_current_budget_a: Some(1.5),
            via_delta_v_max_v: 0.002, // 2 mV max via drop
            ..Default::default()
        };
        let cluster = plan_via_cluster(
            &project,
            rail_net,
            mm_pt_to_nm([25.0, 20.0]),
            6.0,
            CopperLayer::Top,
            CopperLayer::Bottom,
            &cfg,
        );
        assert!(
            cluster.required_count >= 4,
            "6 A at 1.5 A/via requires >= 4 parallel vias, got {}",
            cluster.required_count
        );
        assert_eq!(cluster.placed_positions.len(), cluster.required_count);
        assert!(
            cluster.cluster_drop_v <= cfg.via_delta_v_max_v + 1e-6,
            "cluster drop {:.5} V must stay within {:.5} V budget",
            cluster.cluster_drop_v,
            cfg.via_delta_v_max_v
        );
        // Verify all placed vias respect pitch clearance pairwise.
        let min_pitch = cluster.pitch_nm.to_mm_f64();
        for i in 0..cluster.placed_positions.len() {
            for j in (i + 1)..cluster.placed_positions.len() {
                let d = distance(
                    cluster.placed_positions[i].to_mm_f64(),
                    cluster.placed_positions[j].to_mm_f64(),
                );
                assert!(
                    d + 1e-6 >= min_pitch,
                    "via pair ({i},{j}) spacing {d:.4} mm < pitch {min_pitch:.4} mm"
                );
            }
        }

        // Adjacent GND return vias around transition.
        let ret = plan_return_vias(
            &project,
            rail_net,
            gnd_net,
            mm_pt_to_nm([25.0, 20.0]),
            CopperLayer::Top,
            CopperLayer::Bottom,
            2,
            Nm::const_new(3_000_000),
        );
        assert_eq!(ret.positions.len(), 2);
        for p in &ret.positions {
            let d = distance(p.to_mm_f64(), [25.0, 20.0]);
            assert!(d + 1e-6 >= ret.pitch_nm.to_mm_f64());
            assert!(d <= 3.0 + 1e-6);
        }
        Ok(())
    }

    #[test]
    fn derive_rail_power_tree_reads_floorplan_power_loads_deterministically() -> Fallible {
        let engine = Engine::demo()?;
        let mut project = engine.project().clone();
        let net = project
            .nets
            .iter()
            .find(|n| n.terminals.len() >= 2)
            .ok_or("no 2-terminal net")?;
        let net_id = net.id;
        let src_inst = net.terminals[0].instance;
        let load_inst = net.terminals[1].instance;
        project.floorplan.power.push(PowerRailPlan {
            net: net_id,
            source_instance: Some(src_inst),
            voltage_mv: Some(3_300),
            loads: vec![PowerLoad {
                instance: load_inst,
                current_ua: Some(1_200_000),
                note: "MCU core".into(),
            }],
            branches: Vec::new(),
            return_net: None,
            tie_instances: Vec::new(),
            rationale: None,
        });

        let tree_a = derive_rail_power_tree(&project, net_id).ok_or("failed to derive tree")?;
        let tree_b = derive_rail_power_tree(&project, net_id).ok_or("failed to derive tree")?;
        assert_eq!(tree_a, tree_b);
        assert_eq!(tree_a.edges.len(), 1);
        assert!((tree_a.total_current_a - 1.2).abs() < 1e-9);
        assert_eq!(tree_a.total_basis, BranchCurrentBasis::DeclaredLoadSum);
        Ok(())
    }
}
